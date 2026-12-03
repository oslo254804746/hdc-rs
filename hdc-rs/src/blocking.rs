//! Blocking (synchronous) API for HDC client
//!
//! This module provides a synchronous wrapper around the async HDC client,
//! suitable for use in synchronous contexts or FFI bindings (like PyO3).
//!
//! # Example
//!
//! ```no_run
//! use hdc_rs::blocking::HdcClient;
//!
//! let mut client = HdcClient::connect("127.0.0.1:8710")?;
//! let devices = client.list_targets()?;
//! println!("Devices: {:?}", devices);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::Mutex;

use crate::{app::InstallOptions, app::UninstallOptions, file::FileTransferOptions, Result};

/// Ensure that a host HDC server is reachable at `addr`, starting it if needed.
///
/// Blocking wrapper around [`crate::ensure_server_running`].
pub fn ensure_server_running(hdc_bin: Option<&Path>, addr: SocketAddr) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(crate::HdcError::Io)?;
    runtime.block_on(crate::ensure_server_running(hdc_bin, addr))
}

/// Ensure that a host HDC server is reachable at `addr` with an explicit startup
/// wait timeout.
///
/// Blocking wrapper around [`crate::ensure_server_running_with_timeout`].
pub fn ensure_server_running_with_timeout(
    hdc_bin: Option<&Path>,
    addr: SocketAddr,
    startup_timeout: Duration,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(crate::HdcError::Io)?;
    runtime.block_on(crate::ensure_server_running_with_timeout(
        hdc_bin,
        addr,
        startup_timeout,
    ))
}

/// Blocking (synchronous) timeout-free streaming HDC shell session.
///
/// Wraps [`crate::HdcShellSession`] for synchronous Rust callers and FFI
/// bindings such as PyO3. Supports calling `write_stdin`, `kill`, or `close`
/// from one thread while another thread is blocked in `read_chunk`,
/// `read_text_chunk`, or `next_line`.
pub struct HdcShellSession {
    inner: Arc<Mutex<crate::HdcShellSession>>,
    writer: Arc<Mutex<Option<OwnedWriteHalf>>>,
    kill_handle: crate::HdcShellKillHandle,
    closed: Arc<AtomicBool>,
    channel_id: u32,
    address: String,
    connect_key: Option<String>,
    command: String,
    interactive: bool,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl HdcShellSession {
    fn from_async(runtime: Arc<tokio::runtime::Runtime>, session: crate::HdcShellSession) -> Self {
        let writer = session.writer_handle();
        let kill_handle = session.kill_handle();
        let closed = session.closed_flag();
        let channel_id = session.channel_id();
        let address = session.address().to_string();
        let connect_key = session.connect_key().map(str::to_string);
        let command = session.command().to_string();
        let interactive = session.is_interactive();

        Self {
            inner: Arc::new(Mutex::new(session)),
            writer,
            kill_handle,
            closed,
            channel_id,
            address,
            connect_key,
            command,
            interactive,
            runtime,
        }
    }

    /// Open a standalone streaming shell session without an existing client.
    pub fn open(addr: &str, connect_key: Option<&str>, command: &str) -> Result<Self> {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(crate::HdcError::Io)?,
        );
        let session = runtime.block_on(crate::HdcShellSession::open(addr, connect_key, command))?;
        Ok(Self::from_async(runtime, session))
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

    /// Original shell command string passed when opening this session.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Returns `true` if this session was opened in interactive PTY mode (`cmd == ""`).
    pub fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// Returns `true` once the session has reached EOF, failed, or been closed/killed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Read the next non-empty raw binary chunk with zero idle read timeout.
    pub fn read_chunk(&self) -> Result<Option<Vec<u8>>> {
        self.runtime
            .block_on(async { self.inner.lock().await.read_chunk().await })
    }

    /// Alias for [`Self::read_chunk`].
    pub fn next_chunk(&self) -> Result<Option<Vec<u8>>> {
        self.read_chunk()
    }

    /// Read the next decoded UTF-8 text chunk with zero idle read timeout.
    pub fn read_text_chunk(&self) -> Result<Option<String>> {
        self.runtime
            .block_on(async { self.inner.lock().await.read_text_chunk().await })
    }

    /// Read the next UTF-8 line with zero idle read timeout.
    pub fn next_line(&self) -> Result<Option<String>> {
        self.runtime
            .block_on(async { self.inner.lock().await.next_line().await })
    }

    /// Write raw stdin bytes to the remote shell channel.
    ///
    /// Requires an interactive shell session opened with an empty command (`""`).
    /// Safe to invoke concurrently while another thread is blocked reading output.
    pub fn write_stdin(&self, data: &[u8]) -> Result<()> {
        self.runtime.block_on(crate::shell::write_stdin_to_half(
            &self.writer,
            &self.closed,
            self.interactive,
            data,
        ))
    }

    /// Gracefully close the shell session and unblock any active reader thread.
    pub fn close(&self) -> Result<()> {
        self.kill_handle.kill();
        self.runtime.block_on(async {
            if let Some(mut writer) = self.writer.lock().await.take() {
                let _ = writer.shutdown().await;
            }
            self.inner.lock().await.close().await
        })
    }

    /// Forcefully terminate the shell session and unblock any active reader thread.
    pub fn kill(&self) -> Result<()> {
        self.kill_handle.kill();
        self.runtime.block_on(async {
            if let Some(mut writer) = self.writer.lock().await.take() {
                let _ = writer.shutdown().await;
            }
            self.inner.lock().await.kill().await
        })
    }
}

impl Drop for HdcShellSession {
    fn drop(&mut self) {
        self.kill_handle.kill();
        if let Ok(mut guard) = self.writer.try_lock() {
            drop(guard.take());
        }
    }
}

/// Blocking HDC client
///
/// This is a synchronous wrapper around the async [`crate::HdcClient`].
/// It creates a tokio runtime internally to execute async operations.
pub struct HdcClient {
    inner: crate::HdcClient,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl HdcClient {
    /// Connect to HDC server
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let client = HdcClient::connect("127.0.0.1:8710")?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn connect(addr: &str) -> Result<Self> {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(crate::HdcError::Io)?,
        );

        let inner = runtime.block_on(crate::HdcClient::connect(addr))?;

        Ok(Self { inner, runtime })
    }

    /// Get the configured HDC server address.
    pub fn address(&self) -> &str {
        self.inner.address()
    }

    /// Get the currently selected device connect key, if any.
    pub fn connect_key(&self) -> Option<&str> {
        self.inner.connect_key()
    }

    /// List all connected devices.
    ///
    /// This one-shot task disconnects the client before returning. Create a
    /// fresh client before issuing another terminal task.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// for device in devices {
    ///     println!("Device: {}", device);
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn list_targets(&mut self) -> Result<Vec<String>> {
        self.runtime.block_on(self.inner.list_targets())
    }

    /// List all connected devices with verbose upstream output.
    ///
    /// This one-shot task disconnects the client before returning. Create a
    /// fresh client before issuing another terminal task.
    pub fn list_targets_verbose(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.list_targets_verbose())
    }

    /// Check HDC server version/state. The client is disconnected on return.
    pub fn check_server(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.check_server())
    }

    /// Get HDC version information. The client is disconnected on return.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// println!("{}", client.version()?);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn version(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.version())
    }

    /// Get HDC help text. The client is disconnected on return.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// println!("{}", client.help(false)?);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn help(&mut self, verbose: bool) -> Result<String> {
        self.runtime.block_on(self.inner.help(verbose))
    }

    /// Ask the HDC server to discover targets. The client is disconnected on return.
    pub fn discover(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.discover())
    }

    /// Check target device state. The client is disconnected on return.
    pub fn check_device(&mut self, connect_key: Option<&str>) -> Result<String> {
        self.runtime.block_on(self.inner.check_device(connect_key))
    }

    /// Connect to a target by connect key, such as `host:port`.
    pub fn target_connect(&mut self, key: &str) -> Result<String> {
        self.runtime.block_on(self.inner.target_connect(key))
    }

    /// Disconnect a target by connect key.
    pub fn target_disconnect(&mut self, key: &str) -> Result<String> {
        self.runtime.block_on(self.inner.target_disconnect(key))
    }

    /// Select any available target.
    pub fn connect_any(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.connect_any())
    }

    /// Reconnect the current or specified target.
    pub fn reconnect_target(&mut self, connect_key: Option<&str>) -> Result<String> {
        self.runtime
            .block_on(self.inner.reconnect_target(connect_key))
    }

    /// Mount the target filesystem.
    pub fn target_mount(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.target_mount())
    }

    /// Boot the target, optionally using an upstream boot mode.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::TargetBootMode;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.target_boot(Some(TargetBootMode::Recovery))?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn target_boot(&mut self, mode: Option<crate::device::TargetBootMode>) -> Result<String> {
        self.runtime.block_on(self.inner.target_boot(mode))
    }

    /// Switch daemon privilege mode.
    pub fn smode(&mut self, enable_root: bool) -> Result<String> {
        self.runtime.block_on(self.inner.smode(enable_root))
    }

    /// Switch daemon transport mode.
    pub fn tmode(&mut self, mode: crate::device::TargetMode) -> Result<String> {
        self.runtime.block_on(self.inner.tmode(mode))
    }

    /// Connect to a specific device
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// if !devices.is_empty() {
    ///     let mut client = HdcClient::connect("127.0.0.1:8710")?;
    ///     client.connect_device(&devices[0])?;
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn connect_device(&mut self, device_id: &str) -> Result<()> {
        self.runtime.block_on(self.inner.connect_device(device_id))
    }

    /// Execute a shell command on the device
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let output = client.shell("ls -l")?;
    /// println!("Output: {}", output);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn shell(&mut self, command: &str) -> Result<String> {
        self.runtime.block_on(self.inner.shell(command))
    }

    /// Execute a shell command on the device with an explicit total timeout.
    pub fn shell_with_timeout(&mut self, command: &str, timeout: Duration) -> Result<String> {
        self.runtime
            .block_on(self.inner.shell_with_timeout(command, timeout))
    }

    /// Spawn an independent, timeout-free streaming shell session targeting this
    /// client's server address and selected device (`connect_key`).
    ///
    /// Does not block, consume, or invalidate this control client's connection.
    pub fn spawn_shell(&self, command: &str) -> Result<HdcShellSession> {
        let session = self.runtime.block_on(self.inner.spawn_shell(command))?;
        Ok(HdcShellSession::from_async(
            Arc::clone(&self.runtime),
            session,
        ))
    }

    /// Open a standalone, timeout-free streaming shell session directly against
    /// `addr` without needing an existing [`HdcClient`].
    pub fn open_shell_stream(
        addr: &str,
        connect_key: Option<&str>,
        command: &str,
    ) -> Result<HdcShellSession> {
        HdcShellSession::open(addr, connect_key, command)
    }

    /// Create a forward port mapping (local -> device)
    ///
    /// This task drains its channel and disconnects the client on return.
    /// Create a fresh client before issuing another terminal task.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::forward::ForwardNode;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let local = ForwardNode::Tcp(8080);
    /// let remote = ForwardNode::Tcp(8080);
    /// let result = client.fport(local, remote)?;
    /// println!("Forward result: {}", result);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn fport(
        &mut self,
        local: crate::forward::ForwardNode,
        remote: crate::forward::ForwardNode,
    ) -> Result<String> {
        self.runtime.block_on(self.inner.fport(local, remote))
    }

    /// Create a reverse port mapping (device -> local)
    ///
    /// This task drains its channel and disconnects the client on return.
    /// Create a fresh client before issuing another terminal task.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::forward::ForwardNode;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let remote = ForwardNode::Tcp(9090);
    /// let local = ForwardNode::Tcp(9090);
    /// let result = client.rport(remote, local)?;
    /// println!("Reverse forward result: {}", result);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn rport(
        &mut self,
        remote: crate::forward::ForwardNode,
        local: crate::forward::ForwardNode,
    ) -> Result<String> {
        self.runtime.block_on(self.inner.rport(remote, local))
    }

    /// List all forward/reverse tasks using `fport ls`.
    pub fn fport_list(&mut self) -> Result<Vec<String>> {
        self.runtime.block_on(self.inner.fport_list())
    }

    /// Remove a forward port mapping
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// // Remove forward using task string (e.g., "tcp:8080 tcp:8080")
    /// client.fport_remove("tcp:8080 tcp:8080")?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn fport_remove(&mut self, task_str: &str) -> Result<String> {
        self.runtime.block_on(self.inner.fport_remove(task_str))
    }

    /// Install an application on the device
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::app::InstallOptions;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let packages = vec!["app.hap"];
    /// let options = InstallOptions::new();
    /// let result = client.install(&packages, options)?;
    /// println!("Install result: {}", result);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn install(&mut self, packages: &[&str], options: InstallOptions) -> Result<String> {
        self.runtime.block_on(self.inner.install(packages, options))
    }

    /// Uninstall an application from the device
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::app::UninstallOptions;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let options = UninstallOptions::new();
    /// let result = client.uninstall("com.example.app", options)?;
    /// println!("Uninstall result: {}", result);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn uninstall(&mut self, package: &str, options: UninstallOptions) -> Result<String> {
        self.runtime
            .block_on(self.inner.uninstall(package, options))
    }

    /// Send a file to the device
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::file::FileTransferOptions;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let options = FileTransferOptions::default();
    /// let result = client.file_send("local.txt", "/data/local/tmp/remote.txt", options)?;
    /// println!("Transfer result: {}", result);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn file_send(
        &mut self,
        local_path: &str,
        remote_path: &str,
        options: FileTransferOptions,
    ) -> Result<String> {
        self.runtime
            .block_on(self.inner.file_send(local_path, remote_path, options))
    }

    /// Receive a file from the device
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    /// use hdc_rs::file::FileTransferOptions;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// let options = FileTransferOptions::default();
    /// let result = client.file_recv("/data/local/tmp/remote.txt", "local.txt", options)?;
    /// println!("Transfer result: {}", result);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn file_recv(
        &mut self,
        remote_path: &str,
        local_path: &str,
        options: FileTransferOptions,
    ) -> Result<String> {
        self.runtime
            .block_on(self.inner.file_recv(remote_path, local_path, options))
    }

    /// Get device logs (hilog) with buffering
    ///
    /// Captures for at most two seconds, ending earlier after 500 ms without a
    /// complete packet once output has arrived. The channel closes on return.
    /// Use [`Self::hilog_stream`] for continuous output.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// // Get all logs
    /// let logs = client.hilog(None)?;
    /// println!("Logs: {}", logs);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn hilog(&mut self, args: Option<&str>) -> Result<String> {
        self.runtime.block_on(self.inner.hilog(args))
    }

    /// Wait for a device to be connected
    ///
    /// This will block until a device is found.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    ///
    /// // Wait for a device
    /// let device = client.wait_for_device()?;
    /// println!("Device found: {}", device);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn wait_for_device(&mut self) -> Result<String> {
        self.runtime.block_on(self.inner.wait_for_device())
    }

    /// Stream device logs (hilog) with callback
    ///
    /// This method continuously streams logs from the device and calls the callback
    /// function for each log chunk received. The callback should return `true` to
    /// continue streaming or `false` to stop.
    ///
    /// # Arguments
    /// * `args` - Optional hilog command arguments (e.g., "-t MyTag" for filtering)
    /// * `callback` - Function called for each log chunk. Return `true` to continue, `false` to stop.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// let devices = client.list_targets()?;
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    /// client.connect_device(&devices[0])?;
    ///
    /// // Stream all logs
    /// client.hilog_stream(None, |log_chunk| {
    ///     print!("{}", log_chunk);
    ///     true // Continue streaming
    /// })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn hilog_stream<F>(&mut self, args: Option<&str>, callback: F) -> Result<()>
    where
        F: FnMut(&str) -> bool,
    {
        self.runtime
            .block_on(self.inner.hilog_stream(args, callback))
    }

    /// List debug/JDWP process identifiers.
    pub fn jpid(&mut self) -> Result<Vec<String>> {
        self.runtime.block_on(self.inner.jpid())
    }

    /// Track debug/JDWP process changes.
    pub fn track_jpid<F>(
        &mut self,
        include_release: bool,
        pid_only: bool,
        callback: F,
    ) -> Result<()>
    where
        F: FnMut(&str) -> bool,
    {
        self.runtime
            .block_on(self.inner.track_jpid(include_release, pid_only, callback))
    }

    /// Monitor device list changes with callback
    ///
    /// This function continuously polls the device list and calls the callback
    /// when changes are detected. The callback should return `true` to continue
    /// monitoring or `false` to stop.
    ///
    /// Note: HDC doesn't have a native "track-devices" command like adb,
    /// so this implementation uses polling to detect changes.
    ///
    /// # Arguments
    /// * `interval` - Polling interval in seconds (recommended: 1-3 seconds)
    /// * `callback` - Function called when device list changes. Return `true` to continue, `false` to stop.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use hdc_rs::blocking::HdcClient;
    ///
    /// let mut client = HdcClient::connect("127.0.0.1:8710")?;
    ///
    /// // Monitor device changes every 2 seconds
    /// client.monitor_devices(2, |devices| {
    ///     println!("Device list changed:");
    ///     for device in devices {
    ///         println!("  - {}", device);
    ///     }
    ///     true // Continue monitoring
    /// })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn monitor_devices<F>(&mut self, interval_secs: u64, callback: F) -> Result<()>
    where
        F: FnMut(&[String]) -> bool,
    {
        let interval = std::time::Duration::from_secs(interval_secs);
        self.runtime
            .block_on(self.inner.monitor_devices(interval, callback))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore] // Requires HDC server running
    fn test_blocking_client_creation() {
        let result = HdcClient::connect("127.0.0.1:8710");
        assert!(result.is_ok());
    }

    #[test]
    #[ignore] // Requires HDC server running
    fn test_blocking_list_targets() {
        let mut client = HdcClient::connect("127.0.0.1:8710").unwrap();
        let result = client.list_targets();
        assert!(result.is_ok());
    }
}
