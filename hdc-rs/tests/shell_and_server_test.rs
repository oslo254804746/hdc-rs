use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hdc_rs::protocol::{ChannelHandShake, PacketCodec};
use hdc_rs::{
    ensure_server_running, ensure_server_running_with_timeout, HdcClient, HdcError, HdcShellSession,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hdc_rs_{}_{}_{}", prefix, std::process::id(), seq));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Complete an HDC server-side channel handshake and return the connect key
/// echoed by the client.
async fn server_handshake(
    stream: &mut TcpStream,
    codec: &mut PacketCodec,
    channel_id: u32,
) -> String {
    let mut handshake = ChannelHandShake::default();
    handshake.banner[..8].copy_from_slice(b"OHOS HDC");
    handshake.set_channel_id(channel_id);
    codec
        .write_packet(stream, &handshake.to_bytes_without_version())
        .await
        .unwrap();

    let reply = codec.read_packet(stream).await.unwrap();
    let client_hs = ChannelHandShake::from_bytes(&reply).unwrap();
    client_hs.verify_banner().unwrap();
    client_hs.get_connect_key()
}

/// Assert the peer closes its TCP connection cleanly (EOF or reset) within `wait`.
async fn assert_peer_closes(stream: &mut TcpStream, wait: Duration) {
    let mut buf = [0u8; 16];
    let res = tokio::time::timeout(wait, stream.read(&mut buf)).await;
    match res {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(n)) => panic!("expected peer to close channel, but received {n} unexpected bytes"),
        Err(_) => panic!("timed out waiting {wait:?} for peer to close channel"),
    }
}

/// Pick an ephemeral loopback address that is currently unbound and outside the
/// OS dynamic ephemeral port range (`32768..=65535`) so parallel tests calling
/// `bind("127.0.0.1:0")` or `connect()` cannot steal the port before the mock
/// server binds it.
fn reserve_unused_loopback_addr() -> SocketAddr {
    static NEXT_PORT_OFFSET: AtomicUsize = AtomicUsize::new(0);
    let pid_base = (std::process::id() as usize).wrapping_mul(37) % 10_000;
    for _ in 0..512 {
        let step = NEXT_PORT_OFFSET.fetch_add(1, Ordering::Relaxed);
        let port = 20_000 + ((pid_base + step) % 11_000) as u16;
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            return listener.local_addr().unwrap();
        }
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

/// Create a cross-platform mock HDC executable script in `dir`.
fn write_mock_hdc_script(dir: &Path, name: &str, body_windows: &str, body_unix: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = body_unix;
        let path = dir.join(format!("{name}.cmd"));
        fs::write(&path, body_windows).unwrap();
        path
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = body_windows;
        let path = dir.join(format!("{name}.sh"));
        fs::write(&path, body_unix).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }
}

// ============================================================================
// Group A: `shell_with_timeout` and 30s default `shell()`
// ============================================================================

#[tokio::test]
async fn shell_with_timeout_completes_real_over_5s_command_and_reconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        // Conn 1: initial HdcClient::connect
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut c1 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s1, &mut c1, 1).await, "");

        // Conn 2: connect_device("DEV-SLOW-5S") -> shell_with_timeout("slow-cmd")
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut c2 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s2, &mut c2, 2).await, "DEV-SLOW-5S");
        let cmd = c2.read_packet(&mut s2).await.unwrap();
        assert_eq!(cmd, b"shell slow-cmd");

        // Stay silent for >5s (exceeding the legacy hardcoded 5s limit)
        tokio::time::sleep(Duration::from_millis(5200)).await;
        c2.write_packet(&mut s2, b"done-after-5.2s\n")
            .await
            .unwrap();
        drop(s2);

        // Conn 3: automatic post-shell reconnect to "DEV-SLOW-5S", then follow-up shell
        let (mut s3, _) = listener.accept().await.unwrap();
        let mut c3 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s3, &mut c3, 3).await, "DEV-SLOW-5S");
        let cmd2 = c3.read_packet(&mut s3).await.unwrap();
        assert_eq!(cmd2, b"shell echo followup");
        c3.write_packet(&mut s3, b"followup\n").await.unwrap();
        drop(s3);

        // Conn 4: automatic reconnect after follow-up shell
        let (mut s4, _) = listener.accept().await.unwrap();
        let mut c4 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s4, &mut c4, 4).await, "DEV-SLOW-5S");
    });

    let mut client = HdcClient::connect(&addr).await.unwrap();
    client.connect_device("DEV-SLOW-5S").await.unwrap();

    let started = Instant::now();
    let out = client
        .shell_with_timeout("slow-cmd", Duration::from_secs(10))
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(out, "done-after-5.2s\n");
    assert!(
        elapsed >= Duration::from_secs(5),
        "expected >5s elapsed, got {elapsed:?}"
    );
    assert!(client.is_connected(), "client must reconnect after shell");

    let out2 = client.shell("echo followup").await.unwrap();
    assert_eq!(out2, "followup\n");
    assert!(client.is_connected());

    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn shell_default_timeout_survives_25s_and_times_out_past_30s() {
    // Part 1: Default `shell()` survives 25s of silence (well past legacy 5s limit).
    let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = listener1.local_addr().unwrap().to_string();
    let (seen_tx1, mut seen_rx1) = oneshot::channel();
    let (release_tx1, release_rx1) = oneshot::channel();

    let server1 = tokio::spawn(async move {
        let (mut s, _) = listener1.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let cmd = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(cmd, b"shell slow-25s");
        seen_tx1.send(()).unwrap();
        let _ = release_rx1.await;
        codec.write_packet(&mut s, b"ok-at-25s").await.unwrap();
    });

    let mut client1 = HdcClient::connect(&addr1).await.unwrap();
    let mut fut1 = Box::pin(client1.shell("slow-25s"));
    tokio::select! {
        res = &mut fut1 => panic!("shell returned early: {res:?}"),
        _ = &mut seen_rx1 => {}
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(25)).await;
    tokio::time::resume();
    release_tx1.send(()).unwrap();
    assert_eq!(fut1.await.unwrap(), "ok-at-25s");
    server1.await.unwrap();

    // Part 2: Default `shell()` times out after 30s and invalidates channel.
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap().to_string();
    let (seen_tx2, mut seen_rx2) = oneshot::channel();
    let (release_tx2, release_rx2) = oneshot::channel();

    let server2 = tokio::spawn(async move {
        let (mut s, _) = listener2.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 2).await;
        let cmd = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(cmd, b"shell hung-31s");
        seen_tx2.send(()).unwrap();
        let _ = release_rx2.await;
    });

    let mut client2 = HdcClient::connect(&addr2).await.unwrap();
    let mut fut2 = Box::pin(client2.shell("hung-31s"));
    tokio::select! {
        res = &mut fut2 => panic!("shell returned early: {res:?}"),
        _ = &mut seen_rx2 => {}
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();

    let err = fut2.await.unwrap_err();
    assert!(
        matches!(err, HdcError::Timeout),
        "expected Timeout, got {err:?}"
    );
    assert!(!client2.is_connected());
    assert!(matches!(
        client2.read_response().await,
        Err(HdcError::NotConnected)
    ));
    let _ = release_tx2.send(());
    server2.await.unwrap();
}

#[tokio::test]
async fn shell_with_timeout_enforces_total_budget_even_with_periodic_frames() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let cmd = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(cmd, b"shell drip-forever");

        for _ in 0..30 {
            if codec.write_packet(&mut s, b"tick\n").await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    });

    let mut client = HdcClient::connect(&addr).await.unwrap();
    let started = Instant::now();
    let err = client
        .shell_with_timeout("drip-forever", Duration::from_millis(300))
        .await
        .unwrap_err();
    let elapsed = started.elapsed();

    assert!(
        matches!(err, HdcError::Timeout),
        "expected Timeout, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "total timeout was not bounded: {elapsed:?}"
    );
    assert!(!client.is_connected());
    server.await.unwrap();
}

#[tokio::test]
async fn shell_with_timeout_preserves_raw_prefix_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let _ = codec.read_packet(&mut s).await.unwrap();
        // Starts with KernelChannelClose (2u16 LE), must be preserved verbatim.
        codec
            .write_packet(&mut s, &[0x02, 0x00, b'o', b'k'])
            .await
            .unwrap();
    });

    let mut client = HdcClient::connect(&addr).await.unwrap();
    let output = client
        .shell_with_timeout("cat raw", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(output.as_bytes(), &[0x02, 0x00, b'o', b'k']);
    server.await.unwrap();
}

// ============================================================================
// Group B: Long-lived timeout-free `HdcShellSession` (>5.5s real idle window)
//          + concurrent parent `HdcClient` independence
// ============================================================================

#[tokio::test]
async fn spawn_shell_and_open_shell_stream_survive_real_idle_over_5_5s_while_parent_runs_commands()
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (release_tx1, release_rx1) = oneshot::channel::<()>();
    let (release_tx2, release_rx2) = oneshot::channel::<()>();
    let (closed_tx1, closed_rx1) = oneshot::channel::<()>();
    let (closed_tx2, closed_rx2) = oneshot::channel::<()>();

    let (shutdown_server_tx, mut shutdown_server_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let release_rx1 = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx1)));
        let release_rx2 = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx2)));
        let closed_tx1 = std::sync::Arc::new(tokio::sync::Mutex::new(Some(closed_tx1)));
        let closed_tx2 = std::sync::Arc::new(tokio::sync::Mutex::new(Some(closed_tx2)));
        let mut next_channel_id = 10u32;
        let mut connection_tasks = Vec::new();

        loop {
            let (mut stream, _) = tokio::select! {
                _ = &mut shutdown_server_rx => break,
                res = listener.accept() => match res {
                    Ok(pair) => pair,
                    Err(_) => break,
                },
            };
            let chan_id = next_channel_id;
            next_channel_id += 1;

            let release_rx1 = std::sync::Arc::clone(&release_rx1);
            let release_rx2 = std::sync::Arc::clone(&release_rx2);
            let closed_tx1 = std::sync::Arc::clone(&closed_tx1);
            let closed_tx2 = std::sync::Arc::clone(&closed_tx2);

            connection_tasks.push(tokio::spawn(async move {
                let mut codec = PacketCodec::new();
                let connect_key = server_handshake(&mut stream, &mut codec, chan_id).await;

                let first_cmd = match codec.read_packet(&mut stream).await {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                    Err(HdcError::ConnectionClosed) => return,
                    Err(_) => return,
                };

                if first_cmd == "shell SP_daemon -editorServer:tok_spawn" {
                    assert_eq!(connect_key, "HARMONY-DEV-001");
                    let rx = release_rx1.lock().await.take().unwrap();
                    let closed_tx = closed_tx1.lock().await.take().unwrap();
                    codec
                        .write_packet(&mut stream, b"SP_daemon spawned ready\n")
                        .await
                        .unwrap();
                    let _ = rx.await;
                    codec
                        .write_packet(&mut stream, b"spawn-heartbeat-after-idle\n")
                        .await
                        .unwrap();
                    assert_peer_closes(&mut stream, Duration::from_secs(5)).await;
                    let _ = closed_tx.send(());
                } else if first_cmd == "shell SP_daemon -editorServer:tok_standalone" {
                    assert_eq!(connect_key, "HARMONY-DEV-001");
                    let rx = release_rx2.lock().await.take().unwrap();
                    let closed_tx = closed_tx2.lock().await.take().unwrap();
                    codec
                        .write_packet(&mut stream, b"SP_daemon standalone ready\n")
                        .await
                        .unwrap();
                    let _ = rx.await;
                    codec
                        .write_packet(&mut stream, b"standalone-heartbeat-after-idle\n")
                        .await
                        .unwrap();
                    assert_peer_closes(&mut stream, Duration::from_secs(5)).await;
                    let _ = closed_tx.send(());
                } else if let Some(rest) = first_cmd.strip_prefix("shell echo ") {
                    assert_eq!(connect_key, "HARMONY-DEV-001");
                    let reply = format!("{rest}\n");
                    codec
                        .write_packet(&mut stream, reply.as_bytes())
                        .await
                        .unwrap();
                } else {
                    panic!("unexpected command on mock server: {first_cmd}");
                }
            }));
        }

        for task in connection_tasks {
            task.await.unwrap();
        }
    });

    let mut parent = HdcClient::connect(&addr).await.unwrap();
    parent.connect_device("HARMONY-DEV-001").await.unwrap();
    assert_eq!(parent.connect_key(), Some("HARMONY-DEV-001"));

    // 1. Spawn via parent.spawn_shell() — must NOT invalidate or consume parent!
    let mut spawned = parent
        .spawn_shell("SP_daemon -editorServer:tok_spawn")
        .await
        .unwrap();
    assert!(
        parent.is_connected(),
        "spawn_shell must not invalidate parent HdcClient"
    );
    assert_eq!(spawned.connect_key(), Some("HARMONY-DEV-001"));
    assert_eq!(spawned.command(), "SP_daemon -editorServer:tok_spawn");

    // 2. Open standalone via HdcClient::open_shell_stream()
    let mut standalone = HdcClient::open_shell_stream(
        &addr,
        Some("HARMONY-DEV-001"),
        "SP_daemon -editorServer:tok_standalone",
    )
    .await
    .unwrap();
    assert_eq!(standalone.connect_key(), Some("HARMONY-DEV-001"));

    // Read initial banners from both long-lived sessions
    assert_eq!(
        spawned.next_line().await.unwrap().as_deref(),
        Some("SP_daemon spawned ready")
    );
    assert_eq!(
        standalone.next_line().await.unwrap().as_deref(),
        Some("SP_daemon standalone ready")
    );

    // Now park BOTH streaming sessions in `next_line()` across a >5.5s REAL elapsed
    // completely silent idle window, while `parent` concurrently executes normal short
    // shell commands without interference.
    let idle_start = Instant::now();
    let reader1 = tokio::spawn(async move {
        let line = spawned.next_line().await.unwrap();
        (spawned, line)
    });
    let reader2 = tokio::spawn(async move {
        let line = standalone.next_line().await.unwrap();
        (standalone, line)
    });

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(parent.shell("echo ping-1").await.unwrap(), "ping-1\n");
    assert!(parent.is_connected());

    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert_eq!(parent.shell("echo ping-2").await.unwrap(), "ping-2\n");
    assert!(parent.is_connected());

    tokio::time::sleep(Duration::from_millis(2600)).await;
    let idle_elapsed = idle_start.elapsed();
    assert!(
        idle_elapsed >= Duration::from_millis(5500),
        "idle window must exceed 5.5s real elapsed, got {idle_elapsed:?}"
    );
    assert!(
        !reader1.is_finished() && !reader2.is_finished(),
        "idle streaming sessions must stay alive without timing out"
    );

    // Deliver output after >5.5s silence and verify both sessions receive it intact
    release_tx1.send(()).unwrap();
    release_tx2.send(()).unwrap();

    let (mut spawned, line1) = reader1.await.unwrap();
    let (mut standalone, line2) = reader2.await.unwrap();
    assert_eq!(line1.as_deref(), Some("spawn-heartbeat-after-idle"));
    assert_eq!(line2.as_deref(), Some("standalone-heartbeat-after-idle"));

    // Run one more short command on parent, then terminate both streaming sessions
    assert_eq!(
        parent.shell("echo ping-final").await.unwrap(),
        "ping-final\n"
    );
    spawned.close().await.unwrap();
    standalone.kill().await.unwrap();

    closed_rx1.await.unwrap();
    closed_rx2.await.unwrap();
    drop(parent);
    let _ = shutdown_server_tx.send(());
    server.await.unwrap();
}

// ============================================================================
// Group C: UTF-8 split decoding, raw binary, stdin, cancel-safety, termination
// ============================================================================

#[tokio::test]
async fn shell_session_decodes_split_multibyte_utf8_text_chunks_and_eof_tail() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let cmd = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(cmd, b"shell utf8-stream");

        // Split 3-byte '中' (E4 B8 AD) and 4-byte '🚀' (F0 9F 9A 80), invalid byte 0xFF,
        // and incomplete trailing byte 0xE4 right before EOF.
        let frames: &[&[u8]] = &[
            &[0xE4, 0xB8],
            &[0xAD, 0xF0, 0x9F],
            &[0x9A, 0x80],
            &[0xFF, b'o', b'k'],
            &[0xE4],
        ];
        for frame in frames {
            codec.write_packet(&mut s, frame).await.unwrap();
        }
    });

    let mut session = HdcClient::open_shell_stream(&addr, None, "utf8-stream")
        .await
        .unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = session.read_text_chunk().await.unwrap() {
        assert!(
            !chunk.is_empty(),
            "read_text_chunk must not emit empty strings"
        );
        chunks.push(chunk);
    }

    assert_eq!(chunks.concat(), "中🚀\u{FFFD}ok\u{FFFD}");
    assert!(session.is_closed());
    assert_eq!(session.read_text_chunk().await.unwrap(), None);
    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_next_line_handles_crlf_lf_split_utf8_and_trailing_partial_line() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let _ = codec.read_packet(&mut s).await.unwrap();

        let frames: &[&[u8]] = &[
            b"alpha\r\nbe",
            b"ta-\xe4\xb8",
            b"\xad\ngamma\r\nfinal-no-newline",
        ];
        for frame in frames {
            codec.write_packet(&mut s, frame).await.unwrap();
        }
    });

    let mut session = HdcShellSession::open(&addr, None, "lines").await.unwrap();
    let mut lines = Vec::new();
    while let Some(line) = session.next_line().await.unwrap() {
        lines.push(line);
    }
    assert_eq!(lines, vec!["alpha", "beta-中", "gamma", "final-no-newline"]);
    assert_eq!(session.next_line().await.unwrap(), None);
    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_reads_raw_binary_chunks_skips_empty_frames_and_preserves_opcodes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let _ = codec.read_packet(&mut s).await.unwrap();

        codec.write_packet(&mut s, &[]).await.unwrap();
        codec
            .write_packet(&mut s, &[0x02, 0x00, 0xDE, 0xAD, 0xBE, 0xEF])
            .await
            .unwrap();
        codec.write_packet(&mut s, &[]).await.unwrap();
        codec
            .write_packet(&mut s, &[0x09, 0x00, 0xFF, 0x00])
            .await
            .unwrap();
    });

    let mut session = HdcClient::open_shell_stream(&addr, None, "cat /bin/blob")
        .await
        .unwrap();
    assert_eq!(
        session.read_chunk().await.unwrap(),
        Some(vec![0x02, 0x00, 0xDE, 0xAD, 0xBE, 0xEF])
    );
    assert_eq!(
        session.next_chunk().await.unwrap(),
        Some(vec![0x09, 0x00, 0xFF, 0x00])
    );
    assert_eq!(session.read_chunk().await.unwrap(), None);
    assert!(session.is_closed());
    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_writes_framed_stdin_and_rejects_after_close() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        assert_eq!(server_handshake(&mut s, &mut codec, 7).await, "DEV-STDIN");

        // Empty cmd opens interactive "shell" without trailing space.
        let open_cmd = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(open_cmd, b"shell");

        let in1 = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(in1, b"echo hi\n");
        codec.write_packet(&mut s, b"hi\n").await.unwrap();

        let in2 = codec.read_packet(&mut s).await.unwrap();
        assert_eq!(in2, b"\x03");

        assert_peer_closes(&mut s, Duration::from_secs(3)).await;
    });

    let mut session = HdcClient::open_shell_stream(&addr, Some("DEV-STDIN"), "")
        .await
        .unwrap();
    assert_eq!(session.channel_id(), 7);

    session.write_stdin(b"echo hi\n").await.unwrap();
    assert_eq!(session.next_line().await.unwrap().as_deref(), Some("hi"));

    session.write_stdin(b"\x03").await.unwrap();
    session.close().await.unwrap();
    // Idempotent close
    session.close().await.unwrap();
    assert!(session.is_closed());

    let err = session.write_stdin(b"after-close\n").await.unwrap_err();
    assert!(matches!(err, HdcError::ConnectionClosed));

    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_close_kill_drop_and_kill_handle_cleanly_shutdown_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        for idx in 0..4u32 {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut codec = PacketCodec::new();
            server_handshake(&mut s, &mut codec, 100 + idx).await;
            let _ = codec.read_packet(&mut s).await.unwrap();
            assert_peer_closes(&mut s, Duration::from_secs(3)).await;
        }
    });

    // 1. Explicit close()
    let mut s1 = HdcClient::open_shell_stream(&addr, None, "sleep 3600")
        .await
        .unwrap();
    s1.close().await.unwrap();
    assert!(s1.is_closed());
    assert_eq!(s1.read_chunk().await.unwrap(), None);

    // 2. Explicit kill() (idempotent)
    let mut s2 = HdcClient::open_shell_stream(&addr, None, "sleep 3600")
        .await
        .unwrap();
    s2.kill().await.unwrap();
    s2.kill().await.unwrap();
    assert!(s2.is_closed());
    assert_eq!(s2.next_line().await.unwrap(), None);

    // 3. Drop cleanup without explicit close/kill
    {
        let _s3 = HdcClient::open_shell_stream(&addr, None, "sleep 3600")
            .await
            .unwrap();
    }

    // 4. External kill_handle() unblocking an active parked read
    let mut s4 = HdcClient::open_shell_stream(&addr, None, "sleep 3600")
        .await
        .unwrap();
    let handle = s4.kill_handle();
    let reader = tokio::spawn(async move { s4.next_line().await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!reader.is_finished());
    handle.kill();
    assert!(handle.is_closed());
    let read_res = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("reader did not unblock after kill_handle.kill()")
        .unwrap();
    assert_eq!(read_res.unwrap(), None);

    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_read_chunk_is_cancel_safe_mid_packet() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 1).await;
        let _ = codec.read_packet(&mut s).await.unwrap();

        let encoded = codec.encode(b"hello-world").unwrap();
        // Send length header (4 bytes) + first 2 payload bytes, pause, then rest.
        s.write_all(&encoded[..6]).await.unwrap();
        s.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        s.write_all(&encoded[6..]).await.unwrap();
        s.flush().await.unwrap();
    });

    let mut session = HdcClient::open_shell_stream(&addr, None, "partial")
        .await
        .unwrap();

    // Cancel read_chunk twice mid-packet via tokio::select!
    for _ in 0..2 {
        tokio::select! {
            chunk = session.read_chunk() => {
                panic!("did not expect full chunk yet: {chunk:?}");
            }
            _ = tokio::time::sleep(Duration::from_millis(30)) => {}
        }
    }

    let chunk = session.read_chunk().await.unwrap();
    assert_eq!(chunk.as_deref(), Some(b"hello-world".as_slice()));
    assert_eq!(session.read_chunk().await.unwrap(), None);
    server.await.unwrap();
}

// ============================================================================
// Group D: `blocking` module tests (feature = "blocking")
// ============================================================================

#[cfg(feature = "blocking")]
#[tokio::test]
async fn blocking_client_shell_with_timeout_and_concurrent_session_io() {
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        // Conn 1: blocking::HdcClient::connect
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut c1 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s1, &mut c1, 1).await, "");

        // Conn 2: connect_device("BLK-DEV") + shell_with_timeout ok
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut c2 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s2, &mut c2, 2).await, "BLK-DEV");
        assert_eq!(c2.read_packet(&mut s2).await.unwrap(), b"shell quick");
        c2.write_packet(&mut s2, b"quick-ok\n").await.unwrap();
        drop(s2);

        // Conn 3: auto-reconnect after shell_with_timeout
        let (mut s3, _) = listener.accept().await.unwrap();
        let mut c3 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s3, &mut c3, 3).await, "BLK-DEV");

        // Conn 4: spawn_shell (independent interactive connection while Conn 3 stays open!)
        let (mut s4, _) = listener.accept().await.unwrap();
        let mut c4 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s4, &mut c4, 4).await, "BLK-DEV");
        assert_eq!(c4.read_packet(&mut s4).await.unwrap(), b"shell");

        // Wait for stdin from another thread while reader thread is already blocked!
        let stdin_msg = c4.read_packet(&mut s4).await.unwrap();
        assert_eq!(stdin_msg, b"ping-stdin\n");
        c4.write_packet(&mut s4, b"pong-stdout\n").await.unwrap();

        // Remain silent until killed by another thread.
        assert_peer_closes(&mut s4, Duration::from_secs(5)).await;

        // Conn 3 still usable for shell_with_timeout timeout test!
        assert_eq!(c3.read_packet(&mut s3).await.unwrap(), b"shell hung");
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Conn 5: standalone blocking::HdcClient::open_shell_stream
        let (mut s5, _) = listener.accept().await.unwrap();
        let mut c5 = PacketCodec::new();
        assert_eq!(
            server_handshake(&mut s5, &mut c5, 5).await,
            "BLK-STANDALONE"
        );
        assert_eq!(
            c5.read_packet(&mut s5).await.unwrap(),
            b"shell echo standalone"
        );
        c5.write_packet(&mut s5, b"standalone-ok\n").await.unwrap();
        drop(s5);
    });

    let addr_for_blocking = addr.clone();
    tokio::task::spawn_blocking(move || {
        let mut client = hdc_rs::blocking::HdcClient::connect(&addr_for_blocking).unwrap();
        client.connect_device("BLK-DEV").unwrap();

        let out = client
            .shell_with_timeout("quick", Duration::from_secs(5))
            .unwrap();
        assert_eq!(out, "quick-ok\n");

        let session = Arc::new(client.spawn_shell("").unwrap());
        assert_eq!(session.connect_key(), Some("BLK-DEV"));
        assert!(session.is_interactive());

        // Thread 1 blocks in next_line() while Thread 2 writes stdin and later kills.
        let reader_session = Arc::clone(&session);
        let reader_thread = std::thread::spawn(move || {
            let first = reader_session.next_line().unwrap();
            let second = reader_session.next_line().unwrap();
            (first, second)
        });

        std::thread::sleep(Duration::from_millis(80));
        session.write_stdin(b"ping-stdin\n").unwrap();

        std::thread::sleep(Duration::from_millis(80));
        session.kill().unwrap();

        let (first, second) = reader_thread.join().unwrap();
        assert_eq!(first.as_deref(), Some("pong-stdout"));
        assert_eq!(second, None);
        assert!(session.is_closed());

        // Parent client's control connection must still work after spawn_shell + kill.
        let err = client
            .shell_with_timeout("hung", Duration::from_millis(120))
            .unwrap_err();
        assert!(matches!(err, HdcError::Timeout));

        // Standalone blocking open_shell_stream works without an HdcClient.
        let standalone = hdc_rs::blocking::HdcClient::open_shell_stream(
            &addr_for_blocking,
            Some("BLK-STANDALONE"),
            "echo standalone",
        )
        .unwrap();
        assert_eq!(standalone.connect_key(), Some("BLK-STANDALONE"));
        assert_eq!(
            standalone.next_line().unwrap().as_deref(),
            Some("standalone-ok")
        );
        assert_eq!(standalone.next_line().unwrap(), None);
        assert!(standalone.is_closed());
    })
    .await
    .unwrap();

    server.await.unwrap();
}

// ============================================================================
// Group E: `ensure_server_running` health check & cold-start tests
// ============================================================================

#[tokio::test]
async fn ensure_server_running_returns_ok_immediately_when_already_listening() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Passing a nonexistent binary proves no subprocess is spawned when reachable.
    ensure_server_running(Some(Path::new("/definitely/missing/hdc-binary")), addr)
        .await
        .unwrap();

    drop(listener);
}

#[tokio::test]
async fn ensure_server_running_cold_starts_via_mock_script_and_polls_until_ready() {
    let temp = TempDirGuard::new("cold_start");
    let addr = reserve_unused_loopback_addr();
    let tmp_marker = temp.path().join("invoked.tmp");
    let final_marker = temp.path().join("invoked.txt");

    let win_script = format!(
        "@echo off\r\n> \"{}\" echo ARGS=%* PORT=%OHOS_HDC_SERVER_PORT%\r\nmove /Y \"{}\" \"{}\" >nul\r\nexit /b 0\r\n",
        tmp_marker.display(),
        tmp_marker.display(),
        final_marker.display(),
    );
    let unix_script = format!(
        "#!/bin/sh\nprintf 'ARGS=%s PORT=%s\\n' \"$*\" \"$OHOS_HDC_SERVER_PORT\" > \"{}\"\nmv \"{}\" \"{}\"\nexit 0\n",
        tmp_marker.display(),
        tmp_marker.display(),
        final_marker.display(),
    );

    let script_path =
        write_mock_hdc_script(temp.path(), "mock_hdc_start", &win_script, &unix_script);

    // Background mock daemon starter: once our mock `hdc` script runs and drops the
    // trigger file, wait 150ms (forcing multiple poll retries) and bind `addr`,
    // keeping the listener alive across multiple probes until `shutdown_tx` fires.
    let marker_watch = final_marker.clone();
    let (ready_tx, ready_rx) = oneshot::channel();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let mock_daemon = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker_watch.exists() {
            assert!(
                Instant::now() < deadline,
                "mock hdc script was never invoked"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let listener = TcpListener::bind(addr).await.unwrap();
        let _ = ready_tx.send(());
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                res = listener.accept() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
    });

    ensure_server_running_with_timeout(Some(&script_path), addr, Duration::from_secs(5))
        .await
        .unwrap();

    ready_rx.await.unwrap();
    let _ = shutdown_tx.send(());
    let recorded = fs::read_to_string(&final_marker).unwrap();
    assert!(
        recorded.contains("-s")
            && recorded.contains(&addr.to_string())
            && recorded.contains("start"),
        "unexpected mock hdc args: {recorded}"
    );
    assert!(
        recorded.contains(&format!("PORT={}", addr.port())),
        "expected OHOS_HDC_SERVER_PORT={}, got: {recorded}",
        addr.port()
    );

    mock_daemon.await.unwrap();
}

#[tokio::test]
async fn ensure_server_running_returns_structured_error_for_missing_binary_and_nonzero_exit() {
    let addr = reserve_unused_loopback_addr();

    // 1. Missing executable
    let err = ensure_server_running_with_timeout(
        Some(Path::new("/definitely/missing/hdc-binary-xyz")),
        addr,
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, HdcError::ServerStartFailed { ref addr, .. } if !addr.is_empty()),
        "expected ServerStartFailed, got {err:?}"
    );

    // 2. Non-zero exit code from mock script
    let temp = TempDirGuard::new("fail_exit");
    let script_path = write_mock_hdc_script(
        temp.path(),
        "mock_hdc_fail",
        "@echo off\r\nexit /b 7\r\n",
        "#!/bin/sh\nexit 7\n",
    );

    let started = Instant::now();
    let err = ensure_server_running_with_timeout(Some(&script_path), addr, Duration::from_secs(5))
        .await
        .unwrap_err();
    let elapsed = started.elapsed();

    assert!(
        matches!(err, HdcError::ServerStartFailed { .. }),
        "expected ServerStartFailed on non-zero exit, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "non-zero exit should fail fast rather than waiting full timeout: {elapsed:?}"
    );
}

#[tokio::test]
async fn ensure_server_running_returns_structured_timeout_when_port_never_opens() {
    let temp = TempDirGuard::new("start_timeout");
    let addr = reserve_unused_loopback_addr();
    let script_path = write_mock_hdc_script(
        temp.path(),
        "mock_hdc_noop",
        "@echo off\r\nexit /b 0\r\n",
        "#!/bin/sh\nexit 0\n",
    );

    let budget = Duration::from_millis(300);
    let err = ensure_server_running_with_timeout(Some(&script_path), addr, budget)
        .await
        .unwrap_err();

    match err {
        HdcError::ServerStartTimeout {
            addr: err_addr,
            timeout,
        } => {
            assert_eq!(err_addr, addr.to_string());
            assert_eq!(timeout, budget);
        }
        other => panic!("expected ServerStartTimeout, got {other:?}"),
    }
}

#[cfg(feature = "blocking")]
#[tokio::test]
async fn blocking_ensure_server_running_succeeds_when_listening() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::task::spawn_blocking(move || {
        hdc_rs::blocking::ensure_server_running(Some(Path::new("/nonexistent/hdc")), addr).unwrap();
    })
    .await
    .unwrap();

    drop(listener);
}

// ============================================================================
// Group F: Real-device protocol regression tests (offline loopback)
// ============================================================================

#[tokio::test]
async fn shell_with_timeout_self_heals_and_reconnects_on_next_shell_after_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        // Conn 1: HdcClient::connect
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut c1 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s1, &mut c1, 1).await, "");

        // Conn 2: connect_device("DEV-RECOVER") + timed-out shell_with_timeout("sleep 3")
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut c2 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s2, &mut c2, 2).await, "DEV-RECOVER");
        assert_eq!(c2.read_packet(&mut s2).await.unwrap(), b"shell sleep 3");
        assert_peer_closes(&mut s2, Duration::from_secs(2)).await;

        // Conn 3: automatic reconnect on the next shell() call on the SAME client
        let (mut s3, _) = listener.accept().await.unwrap();
        let mut c3 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s3, &mut c3, 3).await, "DEV-RECOVER");
        assert_eq!(
            c3.read_packet(&mut s3).await.unwrap(),
            b"shell param get const.product.model"
        );
        c3.write_packet(&mut s3, b"SGT-AL10\n").await.unwrap();
        drop(s3);

        // Conn 4: post-shell reconnect leaving client ready
        let (mut s4, _) = listener.accept().await.unwrap();
        let mut c4 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s4, &mut c4, 4).await, "DEV-RECOVER");
    });

    let mut client = HdcClient::connect(&addr).await.unwrap();
    client.connect_device("DEV-RECOVER").await.unwrap();

    let err = client
        .shell_with_timeout("sleep 3", Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(
        matches!(err, HdcError::Timeout),
        "expected Timeout, got {err:?}"
    );
    assert_eq!(client.connect_key(), Some("DEV-RECOVER"));

    let model = client
        .shell("param get const.product.model")
        .await
        .expect("same HdcClient must auto-reconnect after shell_with_timeout Timeout");
    assert_eq!(model.trim(), "SGT-AL10");
    assert!(client.is_connected());

    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_rejects_write_stdin_on_non_interactive_command_channel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        assert_eq!(server_handshake(&mut s, &mut codec, 11).await, "DEV-GUARD");
        assert_eq!(codec.read_packet(&mut s).await.unwrap(), b"shell cat");
        // Ensure no stray packet was written before client closes.
        assert_peer_closes(&mut s, Duration::from_secs(2)).await;
    });

    let mut session = HdcClient::open_shell_stream(&addr, Some("DEV-GUARD"), "cat")
        .await
        .unwrap();
    assert!(!session.is_interactive());

    let err = session.write_stdin(b"hello\n").await.unwrap_err();
    assert!(
        matches!(err, HdcError::Protocol(ref msg) if msg.contains("interactive")),
        "expected Protocol error rejecting non-interactive write_stdin, got {err:?}"
    );

    session.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn shell_session_next_line_strips_hdcd_pty_double_cr_lf() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut codec = PacketCodec::new();
        server_handshake(&mut s, &mut codec, 12).await;
        assert_eq!(codec.read_packet(&mut s).await.unwrap(), b"shell");
        codec
            .write_packet(&mut s, b"echo ACK:ok\r\r\nACK:ok\r\n$ exit\r\r\n")
            .await
            .unwrap();
    });

    let mut session = HdcShellSession::open(&addr, None, "").await.unwrap();
    assert!(session.is_interactive());

    let mut lines = Vec::new();
    while let Some(line) = session.next_line().await.unwrap() {
        lines.push(line);
    }
    assert_eq!(lines, vec!["echo ACK:ok", "ACK:ok", "$ exit"]);
    server.await.unwrap();
}

#[tokio::test]
async fn shell_with_timeout_retries_transient_e000004_channel_establishing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let server = tokio::spawn(async move {
        // Conn 1: HdcClient::connect
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut c1 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s1, &mut c1, 1).await, "");

        // Conn 2: connect_device("DEV-E000004") -> returns E000004 while USB session warms up
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut c2 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s2, &mut c2, 2).await, "DEV-E000004");
        assert_eq!(c2.read_packet(&mut s2).await.unwrap(), b"shell echo ready");
        c2.write_packet(
            &mut s2,
            b"[Fail][E000004]:The communication channel is being established.\r\nPlease wait for several seconds and try again.\r\n",
        )
        .await
        .unwrap();
        drop(s2);

        // Conn 3: transparent retry after ~100ms succeeds
        let (mut s3, _) = listener.accept().await.unwrap();
        let mut c3 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s3, &mut c3, 3).await, "DEV-E000004");
        assert_eq!(c3.read_packet(&mut s3).await.unwrap(), b"shell echo ready");
        c3.write_packet(&mut s3, b"ready\n").await.unwrap();
        drop(s3);

        // Conn 4: post-shell reconnect
        let (mut s4, _) = listener.accept().await.unwrap();
        let mut c4 = PacketCodec::new();
        assert_eq!(server_handshake(&mut s4, &mut c4, 4).await, "DEV-E000004");
    });

    let mut client = HdcClient::connect(&addr).await.unwrap();
    client.connect_device("DEV-E000004").await.unwrap();

    let out = client
        .shell_with_timeout("echo ready", Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(out, "ready\n");
    assert!(client.is_connected());

    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn ensure_server_running_deduplicates_concurrent_cold_starts_for_same_addr() {
    let temp = TempDirGuard::new("dedup_cold_start");
    let addr = reserve_unused_loopback_addr();
    let log_file = temp.path().join("spawns.log");

    let win_script = format!(
        "@echo off\r\n>> \"{}\" echo SPAWN\r\nexit /b 0\r\n",
        log_file.display()
    );
    let unix_script = format!(
        "#!/bin/sh\necho SPAWN >> \"{}\"\nexit 0\n",
        log_file.display()
    );
    let script_path =
        write_mock_hdc_script(temp.path(), "mock_hdc_dedup", &win_script, &unix_script);

    let log_watch = log_file.clone();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let mock_daemon = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !log_watch.exists() {
            assert!(Instant::now() < deadline, "mock script never ran");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(180)).await;
        let listener = TcpListener::bind(addr).await.unwrap();
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                res = listener.accept() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut handles = Vec::new();
    for _ in 0..4 {
        let script = script_path.clone();
        handles.push(tokio::spawn(async move {
            ensure_server_running_with_timeout(Some(&script), addr, Duration::from_secs(5))
                .await
                .unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let _ = shutdown_tx.send(());
    mock_daemon.await.unwrap();

    let count = fs::read_to_string(&log_file).unwrap().lines().count();
    assert_eq!(
        count, 1,
        "expected concurrent cold-start callers to spawn `hdc start` exactly once, got {count}"
    );
}
