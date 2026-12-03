//! Long-lived, timeout-free streaming HDC shell session.
//!
//! Designed for HarmonyOS foreground processes such as `SP_daemon -editorServer:<token>`
//! that must remain open for hours without idle read timeouts and without blocking or
//! invalidating the control [`crate::HdcClient`] connection.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{watch, Mutex};
use tokio::time::timeout;
use tracing::{debug, info};

use crate::client::{connect_and_handshake, Utf8StreamDecoder, DEFAULT_CONNECT_TIMEOUT};
use crate::error::{HdcError, Result};
use crate::protocol::{PacketCodec, MAX_PACKET_SIZE, PACKET_LENGTH_SIZE};

fn format_shell_command(cmd: &str) -> (String, bool) {
    if cmd.trim().is_empty() {
        ("shell".to_string(), true)
    } else {
        (format!("shell {}", cmd), false)
    }
}

/// Cancel-safe incremental HDC length-prefixed packet reader.
///
/// Unlike `AsyncReadExt::read_exact`, this state machine tracks partial header
/// and payload progress across polls, so cancelling a read inside
/// `tokio::select!` never loses bytes or desynchronizes packet framing.
enum FrameReadState {
    ReadingLen {
        buf: [u8; PACKET_LENGTH_SIZE],
        filled: usize,
    },
    ReadingPayload {
        buf: Vec<u8>,
        filled: usize,
    },
}

struct FrameReader {
    state: FrameReadState,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            state: FrameReadState::ReadingLen {
                buf: [0u8; PACKET_LENGTH_SIZE],
                filled: 0,
            },
        }
    }

    async fn read_packet<S>(&mut self, stream: &mut S) -> Result<Vec<u8>>
    where
        S: AsyncReadExt + Unpin,
    {
        loop {
            match &mut self.state {
                FrameReadState::ReadingLen { buf, filled } => {
                    let n = stream.read(&mut buf[*filled..]).await?;
                    if n == 0 {
                        if *filled == 0 {
                            return Err(HdcError::ConnectionClosed);
                        }
                        return Err(HdcError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "truncated HDC packet length prefix",
                        )));
                    }
                    *filled += n;
                    if *filled == PACKET_LENGTH_SIZE {
                        let packet_len = u32::from_be_bytes(*buf) as usize;
                        if packet_len == 0 {
                            *filled = 0;
                            debug!("Received zero-length shell packet");
                            return Ok(Vec::new());
                        }
                        if packet_len > MAX_PACKET_SIZE {
                            *filled = 0;
                            return Err(HdcError::Protocol(format!(
                                "Packet size {} exceeds maximum {}",
                                packet_len, MAX_PACKET_SIZE
                            )));
                        }
                        self.state = FrameReadState::ReadingPayload {
                            buf: vec![0u8; packet_len],
                            filled: 0,
                        };
                    }
                }
                FrameReadState::ReadingPayload { buf, filled } => {
                    let n = stream.read(&mut buf[*filled..]).await?;
                    if n == 0 {
                        return Err(HdcError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "truncated HDC packet payload",
                        )));
                    }
                    *filled += n;
                    if *filled == buf.len() {
                        let completed = std::mem::replace(
                            &mut self.state,
                            FrameReadState::ReadingLen {
                                buf: [0u8; PACKET_LENGTH_SIZE],
                                filled: 0,
                            },
                        );
                        if let FrameReadState::ReadingPayload { buf, .. } = completed {
                            debug!("Decoded shell packet: size={}", buf.len());
                            return Ok(buf);
                        }
                    }
                }
            }
        }
    }
}

fn close_halves_immediately(reader: Option<OwnedReadHalf>, writer: Option<OwnedWriteHalf>) {
    match (reader, writer) {
        (Some(read_half), Some(write_half)) => {
            if let Ok(stream) = read_half.reunite(write_half) {
                if let Ok(std_stream) = stream.into_std() {
                    let _ = std_stream.shutdown(std::net::Shutdown::Both);
                }
            }
        }
        (reader, writer) => {
            drop(reader);
            drop(writer);
        }
    }
}

pub(crate) async fn write_stdin_to_half(
    writer: &Arc<Mutex<Option<OwnedWriteHalf>>>,
    closed: &AtomicBool,
    interactive: bool,
    data: &[u8],
) -> Result<()> {
    if closed.load(Ordering::SeqCst) {
        return Err(HdcError::ConnectionClosed);
    }
    if !interactive {
        return Err(HdcError::Protocol(
            "write_stdin requires an interactive shell session opened with an empty command (\"\"); \
             HDC 'shell <cmd>' channels do not forward stdin"
                .to_string(),
        ));
    }

    let mut guard = writer.lock().await;
    if closed.load(Ordering::SeqCst) {
        return Err(HdcError::ConnectionClosed);
    }

    let stream = guard.as_mut().ok_or(HdcError::ConnectionClosed)?;
    if data.is_empty() {
        return Ok(());
    }

    let codec = PacketCodec::new();
    for chunk in data.chunks(MAX_PACKET_SIZE) {
        codec.write_packet(stream, chunk).await?;
    }
    Ok(())
}

/// Cloneable cancellation handle for interrupting an active [`HdcShellSession`].
///
/// Calling [`Self::kill`] signals any parked read on the session to wake up
/// immediately and tear down the underlying HDC channel.
#[derive(Clone, Debug)]
pub struct HdcShellKillHandle {
    shutdown_tx: watch::Sender<bool>,
    closed: Arc<AtomicBool>,
}

impl HdcShellKillHandle {
    /// Signal the associated [`HdcShellSession`] to stop immediately.
    pub fn kill(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
    }

    /// Returns `true` if the associated session has already been closed or killed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// Timeout-free long-lived streaming HDC shell session.
///
/// Each session owns an **independent** TCP connection and HDC channel handshake,
/// so keeping a foreground command alive for hours never blocks, consumes, or
/// invalidates an existing [`crate::HdcClient`].
///
/// Reads (`read_chunk`, `next_chunk`, `read_text_chunk`, `next_line`) have **zero
/// idle timeout**: as long as the socket has not reached EOF and the caller has
/// not closed/killed/dropped the session, idle sessions remain alive indefinitely.
pub struct HdcShellSession {
    reader: Option<OwnedReadHalf>,
    writer: Arc<Mutex<Option<OwnedWriteHalf>>>,
    address: String,
    connect_key: Option<String>,
    channel_id: u32,
    command: String,
    interactive: bool,
    frame_reader: FrameReader,
    utf8_decoder: Utf8StreamDecoder,
    text_buf: String,
    eof_reached: bool,
    eof_flushed: bool,
    closed: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
}

impl HdcShellSession {
    /// Open an independent streaming shell session directly against `addr`.
    ///
    /// Performs a fresh TCP connect, HDC channel handshake (binding `connect_key`
    /// when provided), and dispatches `shell <cmd>` (or interactive `shell` when
    /// `cmd` is empty/whitespace).
    pub async fn open(
        addr: impl Into<String>,
        connect_key: Option<&str>,
        cmd: &str,
    ) -> Result<Self> {
        let address = addr.into();
        let (full_cmd, interactive) = format_shell_command(cmd);
        info!(
            "Opening streaming shell session on {} (device={:?}, interactive={}): {}",
            address, connect_key, interactive, full_cmd
        );

        let (mut stream, channel_id) = connect_and_handshake(&address, connect_key).await?;
        let _ = stream.set_nodelay(true);

        let codec = PacketCodec::new();
        timeout(
            DEFAULT_CONNECT_TIMEOUT,
            codec.write_packet(&mut stream, full_cmd.as_bytes()),
        )
        .await
        .map_err(|_| HdcError::Timeout)??;

        let (read_half, write_half) = stream.into_split();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        Ok(Self {
            reader: Some(read_half),
            writer: Arc::new(Mutex::new(Some(write_half))),
            address,
            connect_key: connect_key.map(str::to_string),
            channel_id,
            command: cmd.to_string(),
            interactive,
            frame_reader: FrameReader::new(),
            utf8_decoder: Utf8StreamDecoder::default(),
            text_buf: String::new(),
            eof_reached: false,
            eof_flushed: false,
            closed: Arc::new(AtomicBool::new(false)),
            shutdown_tx,
            shutdown_rx,
        })
    }

    /// Server address this session connected to.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Target device connect key bound during handshake, if any.
    pub fn connect_key(&self) -> Option<&str> {
        self.connect_key.as_deref()
    }

    /// HDC channel ID assigned by the server for this session.
    pub fn channel_id(&self) -> u32 {
        self.channel_id
    }

    /// Original shell command string passed when opening the session.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Returns `true` if this session was opened in interactive PTY mode (`cmd == ""`).
    ///
    /// Upstream HarmonyOS `HdcServer` and `hdcd` only forward [`Self::write_stdin`]
    /// packets on interactive `shell` channels (`CMD_SHELL_INIT`).
    pub fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// Returns `true` once the session has reached EOF, failed, or been closed/killed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Create a cloneable [`HdcShellKillHandle`] that can cancel this session from
    /// another task or thread.
    pub fn kill_handle(&self) -> HdcShellKillHandle {
        HdcShellKillHandle {
            shutdown_tx: self.shutdown_tx.clone(),
            closed: Arc::clone(&self.closed),
        }
    }

    #[cfg(feature = "blocking")]
    pub(crate) fn writer_handle(&self) -> Arc<Mutex<Option<OwnedWriteHalf>>> {
        Arc::clone(&self.writer)
    }

    #[cfg(feature = "blocking")]
    pub(crate) fn closed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.closed)
    }

    async fn finish_local_close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let reader = self.reader.take();
        let writer = self.writer.lock().await.take();
        close_halves_immediately(reader, writer);
    }

    /// Read the next non-empty raw binary payload chunk from the shell channel.
    ///
    /// Waits indefinitely with **zero idle timeout** until data arrives, the
    /// remote process exits (returning `Ok(None)`), the session is closed/killed
    /// (returning `Ok(None)`), or a transport/protocol error occurs.
    ///
    /// Zero-length keepalive frames are skipped automatically. Raw payload bytes
    /// are preserved verbatim (including payloads starting with `[0x02, 0x00]`).
    /// This method is cancel-safe for use in `tokio::select!`.
    pub async fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if self.closed.load(Ordering::SeqCst) || *self.shutdown_rx.borrow() {
                self.finish_local_close().await;
                return Ok(None);
            }

            let Some(reader) = self.reader.as_mut() else {
                self.closed.store(true, Ordering::SeqCst);
                return Ok(None);
            };

            let shutdown_rx = &mut self.shutdown_rx;
            let frame_reader = &mut self.frame_reader;

            let read_result = tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    let _ = changed;
                    None
                }
                res = frame_reader.read_packet(reader) => Some(res),
            };

            match read_result {
                None => {
                    self.eof_flushed = true;
                    self.finish_local_close().await;
                    return Ok(None);
                }
                Some(Ok(data)) if data.is_empty() => continue,
                Some(Ok(data)) => return Ok(Some(data)),
                Some(Err(HdcError::ConnectionClosed)) => {
                    self.eof_reached = true;
                    self.finish_local_close().await;
                    return Ok(None);
                }
                Some(Err(error)) => {
                    self.eof_flushed = true;
                    self.finish_local_close().await;
                    return Err(error);
                }
            }
        }
    }

    /// Alias for [`Self::read_chunk`].
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        self.read_chunk().await
    }

    async fn read_decoded_chunk_from_wire(&mut self) -> Result<Option<String>> {
        let mut out = String::new();
        loop {
            if let Some(raw) = self.read_chunk().await? {
                self.utf8_decoder.push_to_string(&raw, &mut out);
                if !out.is_empty() {
                    return Ok(Some(out));
                }
                // Packet ended inside a multi-byte UTF-8 sequence; read next packet.
                continue;
            }

            if self.eof_reached && !self.eof_flushed {
                self.eof_flushed = true;
                self.utf8_decoder.finish_to_string(&mut out);
                if !out.is_empty() {
                    return Ok(Some(out));
                }
            }
            return Ok(None);
        }
    }

    /// Read the next decoded UTF-8 text chunk from the shell channel.
    ///
    /// Reuses [`Utf8StreamDecoder`] so multi-byte UTF-8 code points split across
    /// HDC packet boundaries are reassembled cleanly without corruption. Invalid
    /// byte sequences are replaced with U+FFFD (`\u{FFFD}`), and an incomplete
    /// trailing sequence at EOF is flushed once before returning `Ok(None)`.
    pub async fn read_text_chunk(&mut self) -> Result<Option<String>> {
        if !self.text_buf.is_empty() {
            return Ok(Some(std::mem::take(&mut self.text_buf)));
        }
        self.read_decoded_chunk_from_wire().await
    }

    /// Read the next line of UTF-8 text from the shell channel.
    ///
    /// Lines are delimited by `'\n'`; trailing `'\n'` and any preceding `'\r'`
    /// bytes (including HarmonyOS `hdcd` PTY `"\r\r\n"` line endings) are stripped.
    /// Multi-byte UTF-8 sequences split across HDC packet boundaries are decoded
    /// incrementally via [`Utf8StreamDecoder`]. Returns `Ok(None)` at EOF or
    /// after closure.
    pub async fn next_line(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(newline_pos) = self.text_buf.find('\n') {
                let raw_line = &self.text_buf[..newline_pos];
                let line = raw_line.trim_end_matches('\r').to_string();
                self.text_buf.drain(..=newline_pos);
                return Ok(Some(line));
            }

            match self.read_decoded_chunk_from_wire().await? {
                Some(chunk) => self.text_buf.push_str(&chunk),
                None => {
                    if !self.text_buf.is_empty() {
                        let tail = std::mem::take(&mut self.text_buf);
                        return Ok(Some(tail.trim_end_matches('\r').to_string()));
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// Write raw bytes to the remote shell channel's stdin, framed as HDC
    /// length-prefixed channel packet(s).
    ///
    /// Requires an interactive shell session opened with an empty command (`""`),
    /// as HarmonyOS `HdcServer` only forwards `CMD_SHELL_DATA` stdin frames in
    /// interactive `shell` mode. Payloads larger than [`MAX_PACKET_SIZE`] are
    /// automatically split into valid packet chunks. Returns
    /// [`HdcError::ConnectionClosed`] if the session has already been closed or
    /// killed, or [`HdcError::Protocol`] if opened with a non-empty command.
    pub async fn write_stdin(&mut self, data: &[u8]) -> Result<()> {
        write_stdin_to_half(&self.writer, &self.closed, self.interactive, data).await
    }

    /// Gracefully shut down and close the shell session.
    ///
    /// Idempotent: calling `close()` multiple times returns `Ok(())`.
    pub async fn close(&mut self) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        self.eof_flushed = true;
        let _ = self.shutdown_tx.send(true);
        self.text_buf.clear();

        if let Some(mut writer) = self.writer.lock().await.take() {
            if let Err(err) = writer.shutdown().await {
                debug!("Ignoring error while shutting down shell session: {}", err);
            }
        }
        self.reader = None;
        Ok(())
    }

    /// Forcefully terminate the shell session by immediately shutting down both
    /// directions of the underlying TCP socket and releasing the channel.
    ///
    /// Idempotent: calling `kill()` multiple times returns `Ok(())`.
    pub async fn kill(&mut self) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        self.eof_flushed = true;
        let _ = self.shutdown_tx.send(true);
        self.text_buf.clear();

        let reader = self.reader.take();
        let writer = self.writer.lock().await.take();
        close_halves_immediately(reader, writer);
        Ok(())
    }
}

impl Drop for HdcShellSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);

        let reader = self.reader.take();
        let writer = self
            .writer
            .try_lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if reader.is_some() || writer.is_some() {
            debug!("HdcShellSession dropped, shutting down channel");
            close_halves_immediately(reader, writer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_shell_commands_for_non_empty_and_interactive_mode() {
        assert_eq!(format_shell_command(""), ("shell".to_string(), true));
        assert_eq!(format_shell_command("   "), ("shell".to_string(), true));
        assert_eq!(
            format_shell_command("SP_daemon -editorServer:tok123"),
            ("shell SP_daemon -editorServer:tok123".to_string(), false)
        );
    }
}
