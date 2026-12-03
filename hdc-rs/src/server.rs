//! Host HDC server health check and auto-start helpers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{timeout, Instant};
use tracing::{debug, info};

use crate::error::{HdcError, Result};

fn cold_start_lock_for(addr: SocketAddr) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<SocketAddr, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(addr)
            .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
    )
}

/// Default TCP port used by the host HDC server (`127.0.0.1:8710`).
pub const DEFAULT_HDC_SERVER_PORT: u16 = 8710;

/// Default maximum time to wait for `hdc start` to open the server port.
pub const DEFAULT_SERVER_START_TIMEOUT: Duration = Duration::from_secs(10);

const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const POLL_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const INITIAL_POST_SPAWN_DELAY: Duration = Duration::from_millis(50);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Probe whether a TCP listener is accepting connections at `addr`.
async fn probe_server(addr: SocketAddr, probe_timeout: Duration) -> bool {
    match timeout(probe_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => {
            drop(stream);
            true
        }
        _ => false,
    }
}

/// Build the `hdc start` command for `addr`.
///
/// Always configures `OHOS_HDC_SERVER_PORT` to match `addr.port()`. For the
/// standard loopback default port (`8710`), uses `hdc start` for maximum
/// compatibility across HDC versions; for custom addresses or ports, passes
/// `-s <addr> start`. On Windows, sets `CREATE_NO_WINDOW` to prevent flashing a
/// console window in GUI applications.
pub(crate) fn build_start_command(hdc_bin: Option<&Path>, addr: SocketAddr) -> Command {
    let mut cmd = match hdc_bin {
        Some(path) => Command::new(path),
        None => Command::new("hdc"),
    };

    if addr.port() == DEFAULT_HDC_SERVER_PORT && addr.ip().is_loopback() {
        cmd.arg("start");
    } else {
        cmd.args(["-s", &addr.to_string(), "start"]);
    }

    cmd.env("OHOS_HDC_SERVER_PORT", addr.port().to_string());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    cmd
}

/// Ensure that a host HDC server is reachable at `addr`, starting it if needed.
///
/// First probes `addr` via TCP connect. If the server is already listening,
/// returns `Ok(())` immediately without spawning any process. Otherwise,
/// launches `hdc_bin` (or `"hdc"` from `PATH` when `None`) with `hdc start`
/// (or `hdc -s <addr> start` for non-default addresses/ports) and polls until
/// `addr` accepts connections or [`DEFAULT_SERVER_START_TIMEOUT`] elapses.
pub async fn ensure_server_running(hdc_bin: Option<&Path>, addr: SocketAddr) -> Result<()> {
    ensure_server_running_with_timeout(hdc_bin, addr, DEFAULT_SERVER_START_TIMEOUT).await
}

/// Ensure that a host HDC server is reachable at `addr`, using an explicit
/// startup wait budget if the server must be started.
pub async fn ensure_server_running_with_timeout(
    hdc_bin: Option<&Path>,
    addr: SocketAddr,
    startup_timeout: Duration,
) -> Result<()> {
    if probe_server(addr, PROBE_CONNECT_TIMEOUT).await {
        debug!("HDC server already listening at {}", addr);
        return Ok(());
    }

    let deadline = Instant::now() + startup_timeout;
    let addr_lock = cold_start_lock_for(addr);
    let _guard = match timeout(
        deadline.saturating_duration_since(Instant::now()),
        addr_lock.lock(),
    )
    .await
    {
        Ok(guard) => guard,
        Err(_) => {
            return Err(HdcError::ServerStartTimeout {
                addr: addr.to_string(),
                timeout: startup_timeout,
            });
        }
    };

    // Re-probe after acquiring the per-address cold-start lock so concurrent callers
    // reuse a server just started by another task instead of spawning duplicate daemons.
    let reprobe_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(PROBE_CONNECT_TIMEOUT);
    if !reprobe_budget.is_zero() && probe_server(addr, reprobe_budget).await {
        debug!(
            "HDC server became ready at {} while waiting on start lock",
            addr
        );
        return Ok(());
    }
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(HdcError::ServerStartTimeout {
            addr: addr.to_string(),
            timeout: startup_timeout,
        });
    }

    let bin_display = hdc_bin
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "hdc".to_string());

    info!(
        "HDC server not reachable at {}; starting via '{}'",
        addr, bin_display
    );

    let mut cmd = build_start_command(hdc_bin, addr);
    let mut child = cmd.spawn().map_err(|err| HdcError::ServerStartFailed {
        addr: addr.to_string(),
        reason: format!("failed to spawn '{}': {}", bin_display, err),
    })?;

    let mut child_exited = false;

    // Give the freshly spawned `hdc start` launcher a short head start before
    // the first TCP connect probe so Windows loopback SYN retries do not stall
    // immediately against a port that has not been bound yet.
    let initial_wait = deadline
        .saturating_duration_since(Instant::now())
        .min(INITIAL_POST_SPAWN_DELAY);
    if !initial_wait.is_zero() {
        tokio::time::sleep(initial_wait).await;
    }

    loop {
        if !child_exited {
            match child.try_wait() {
                Ok(Some(status)) => {
                    child_exited = true;
                    if !status.success() {
                        // Re-probe once in case another caller started the server concurrently.
                        if probe_server(addr, POLL_CONNECT_TIMEOUT).await {
                            info!("HDC server became ready at {}", addr);
                            return Ok(());
                        }
                        return Err(HdcError::ServerStartFailed {
                            addr: addr.to_string(),
                            reason: format!("'{}' exited with status {}", bin_display, status),
                        });
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    debug!("Unable to query '{}' exit status: {}", bin_display, err);
                    child_exited = true;
                }
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }

        let probe_wait = remaining.min(POLL_CONNECT_TIMEOUT);
        if probe_server(addr, probe_wait).await {
            info!("HDC server is ready at {}", addr);
            return Ok(());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(POLL_INTERVAL)).await;
    }

    // One final short probe right at the deadline boundary.
    if probe_server(addr, POLL_CONNECT_TIMEOUT.min(Duration::from_millis(100))).await {
        info!("HDC server is ready at {}", addr);
        return Ok(());
    }

    Err(HdcError::ServerStartTimeout {
        addr: addr.to_string(),
        timeout: startup_timeout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn start_command_uses_plain_start_for_default_loopback_port() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_HDC_SERVER_PORT);
        let cmd = build_start_command(None, addr);
        assert_eq!(cmd.get_program(), OsStr::new("hdc"));
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(args, vec![OsStr::new("start")]);
        let port_env = cmd
            .get_envs()
            .find(|(k, _)| *k == OsStr::new("OHOS_HDC_SERVER_PORT"))
            .and_then(|(_, v)| v);
        assert_eq!(port_env, Some(OsStr::new("8710")));
    }

    #[test]
    fn start_command_uses_dash_s_and_env_for_custom_port() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18710);
        let custom_bin = Path::new("/opt/harmony/hdc");
        let cmd = build_start_command(Some(custom_bin), addr);
        assert_eq!(cmd.get_program(), OsStr::new("/opt/harmony/hdc"));
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("-s"),
                OsStr::new("127.0.0.1:18710"),
                OsStr::new("start"),
            ]
        );
        let port_env = cmd
            .get_envs()
            .find(|(k, _)| *k == OsStr::new("OHOS_HDC_SERVER_PORT"))
            .and_then(|(_, v)| v);
        assert_eq!(port_env, Some(OsStr::new("18710")));
    }
}
