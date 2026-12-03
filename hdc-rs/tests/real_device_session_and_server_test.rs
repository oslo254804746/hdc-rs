//! Real-device integration validation for host server auto-start, shell timeouts,
//! connection self-healing, long-lived `HdcShellSession` streaming, `SP_daemon`
//! telemetry collection, and synchronous `blocking` wrappers.
//!
//! All tests are marked `#[ignore]` so offline `cargo test --workspace` runs
//! remain completely hermetic.
//!
//! Required environment variable:
//! - `HDC_TEST_DEVICE_ID`: target device connect key (never hardcoded)
//!
//! Optional environment variable:
//! - `HDC_TEST_SERVER_ADDR`: host HDC server socket address (default `127.0.0.1:8710`)

use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hdc_rs::{ensure_server_running, HdcClient, HdcError, HdcShellSession};
use tokio::net::TcpStream;
use tokio::sync::RwLock;

static INIT_LOGGER_ONCE: Once = Once::new();
static SERVER_GATE: OnceLock<RwLock<()>> = OnceLock::new();

fn init_logger() {
    INIT_LOGGER_ONCE.call_once(|| {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let _ = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_level(true))
            .try_init();
    });
}

fn server_gate() -> &'static RwLock<()> {
    SERVER_GATE.get_or_init(|| RwLock::new(()))
}

fn unique_run_tag(prefix: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX_EPOCH")
        .as_millis();
    format!("{prefix}_{}_{}", std::process::id(), millis)
}

#[derive(Clone, Debug)]
struct RealDeviceEnv {
    server_addr: String,
    socket_addr: SocketAddr,
    device_id: String,
}

impl RealDeviceEnv {
    fn load() -> Self {
        init_logger();
        let server_addr =
            std::env::var("HDC_TEST_SERVER_ADDR").unwrap_or_else(|_| "127.0.0.1:8710".to_string());
        let socket_addr: SocketAddr = server_addr.parse().unwrap_or_else(|err| {
            panic!("HDC_TEST_SERVER_ADDR ('{server_addr}') must be a valid SocketAddr: {err}")
        });
        let device_id = std::env::var("HDC_TEST_DEVICE_ID").unwrap_or_else(|_| {
            panic!("HDC_TEST_DEVICE_ID is required for ignored real-device tests")
        });
        assert!(
            !device_id.trim().is_empty(),
            "HDC_TEST_DEVICE_ID must not be empty"
        );

        Self {
            server_addr,
            socket_addr,
            device_id,
        }
    }

    async fn connected_client(&self) -> HdcClient {
        ensure_server_running(None, self.socket_addr)
            .await
            .expect("ensure_server_running failed before client connect");
        wait_for_target_listed(self, Duration::from_secs(10)).await;
        let mut client = HdcClient::connect(&self.server_addr)
            .await
            .unwrap_or_else(|e| panic!("failed to connect to {}: {}", self.server_addr, e));
        client
            .connect_device(&self.device_id)
            .await
            .unwrap_or_else(|e| panic!("failed to select device {}: {}", self.device_id, e));
        client
    }
}

fn run_host_hdc_kill(addr: SocketAddr) {
    let mut cmd = Command::new("hdc");
    if addr.port() == hdc_rs::server::DEFAULT_HDC_SERVER_PORT && addr.ip().is_loopback() {
        cmd.arg("kill");
    } else {
        cmd.args(["-s", &addr.to_string(), "kill"]);
    }
    cmd.env("OHOS_HDC_SERVER_PORT", addr.port().to_string());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let status = cmd.status().expect("failed to execute `hdc kill` on host");
    assert!(
        status.success(),
        "`hdc kill` exited with non-zero status: {status}"
    );
}

async fn wait_until_port_closed(addr: SocketAddr, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        let probe =
            tokio::time::timeout(Duration::from_millis(150), TcpStream::connect(addr)).await;
        if !matches!(probe, Ok(Ok(_))) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "HDC server at {addr} still accepted TCP connections {max_wait:?} after `hdc kill`"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

async fn wait_for_target_listed(
    env: &RealDeviceEnv,
    max_wait: Duration,
) -> (Vec<String>, Duration) {
    let started = Instant::now();
    let deadline = started + max_wait;
    loop {
        let mut client = HdcClient::connect(&env.server_addr)
            .await
            .expect("HdcClient::connect failed after server cold start");
        let targets = client
            .list_targets()
            .await
            .expect("list_targets failed after server cold start");

        let mut v_client = HdcClient::connect(&env.server_addr)
            .await
            .expect("HdcClient::connect failed for verbose target check");
        let verbose = v_client
            .list_targets_verbose()
            .await
            .expect("list_targets_verbose failed after server cold start");
        let is_connected = verbose
            .lines()
            .any(|line| line.contains(&env.device_id) && line.contains("Connected"));

        if targets.iter().any(|t| t == &env.device_id) && is_connected {
            return (targets, started.elapsed());
        }
        assert!(
            Instant::now() < deadline,
            "target {} did not reach Connected state within {:?} after HDC cold start (targets={:?}, verbose={:?})",
            env.device_id,
            max_wait,
            targets,
            verbose
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

// ============================================================================
// 1. Host `ensure_server_running`: warm probe & cold-start auto-launch
// ============================================================================

#[tokio::test]
#[ignore = "requires real HDC device"]
async fn real_device_ensure_server_running_warm_and_cold_start() {
    let env = RealDeviceEnv::load();
    let _exclusive_guard = server_gate().write().await;

    // Ensure server is up first so the warm check always measures a live server.
    ensure_server_running(None, env.socket_addr)
        .await
        .expect("initial ensure_server_running failed");

    // 1a. Warm probe: millisecond-level Ok(()) when server is already listening.
    let warm_start = Instant::now();
    ensure_server_running(None, env.socket_addr)
        .await
        .expect("warm ensure_server_running failed");
    let warm_elapsed = warm_start.elapsed();
    println!(
        "[TELEMETRY] ensure_server_running warm probe: {:?} (addr={})",
        warm_elapsed, env.socket_addr
    );
    assert!(
        warm_elapsed < Duration::from_millis(250),
        "warm probe took unexpectedly long: {warm_elapsed:?}"
    );

    // 1b. Cold-start auto-launch: stop server via `hdc kill`, verify port closed,
    // then auto-launch via `ensure_server_running(None, addr)` and reconnect device.
    run_host_hdc_kill(env.socket_addr);
    wait_until_port_closed(env.socket_addr, Duration::from_secs(5)).await;

    let cold_start = Instant::now();
    ensure_server_running(None, env.socket_addr)
        .await
        .expect("cold-start ensure_server_running failed");
    let cold_elapsed = cold_start.elapsed();

    let (targets, usb_ready_elapsed) = wait_for_target_listed(&env, Duration::from_secs(10)).await;
    assert!(targets.iter().any(|t| t == &env.device_id));

    let mut client = HdcClient::connect(&env.server_addr)
        .await
        .expect("HdcClient::connect after cold start failed");
    client
        .connect_device(&env.device_id)
        .await
        .expect("connect_device after cold start failed");

    let model = client
        .shell("param get const.product.model")
        .await
        .expect("shell query after cold start failed");
    let os_ver = client
        .shell("param get const.ohos.fullname")
        .await
        .expect("OS fullname query after cold start failed");

    // Re-measure warm probe after cold-start recovery.
    let warm_after_start = Instant::now();
    ensure_server_running(None, env.socket_addr)
        .await
        .expect("post-cold-start warm probe failed");
    let warm_after_elapsed = warm_after_start.elapsed();

    println!(
        "[TELEMETRY] cold start server ready: {:?}, USB target enumerated: {:?}, post-start warm probe: {:?}, model='{}', os='{}'",
        cold_elapsed,
        usb_ready_elapsed,
        warm_after_elapsed,
        model.trim(),
        os_ver.trim()
    );
    assert!(!model.trim().is_empty(), "device model must not be empty");
}

// ============================================================================
// 2. `shell()` 30s default, `shell_with_timeout`, and connection self-healing
// ============================================================================

#[tokio::test]
#[ignore = "requires real HDC device"]
async fn real_device_shell_long_commands_timeout_and_auto_reconnect() {
    let env = RealDeviceEnv::load();
    let _shared_guard = server_gate().read().await;
    let mut client = env.connected_client().await;

    // 2a. Default `shell()` (30s default timeout) survives >6s silent command.
    let t1 = Instant::now();
    let out_default = client
        .shell("sleep 6; echo DONE_AFTER_6S")
        .await
        .expect("default shell() timed out or failed on 6s command");
    let elapsed_default = t1.elapsed();
    assert!(
        elapsed_default >= Duration::from_millis(5800),
        "sleep 6 returned too early: {elapsed_default:?}"
    );
    assert!(
        out_default.contains("DONE_AFTER_6S"),
        "unexpected output: {out_default:?}"
    );
    assert!(
        client.is_connected(),
        "client must remain connected after shell()"
    );

    // 2b. Explicit `shell_with_timeout(..., 15s)` on >6s command + large read-only dumps.
    let t2 = Instant::now();
    let out_15s = client
        .shell_with_timeout("sleep 6; echo DONE_EXPLICIT_15S", Duration::from_secs(15))
        .await
        .expect("shell_with_timeout(15s) failed on 6s command");
    let elapsed_15s = t2.elapsed();
    assert!(elapsed_15s >= Duration::from_millis(5800));
    assert!(out_15s.contains("DONE_EXPLICIT_15S"));

    let t_ps = Instant::now();
    let ps_out = client
        .shell_with_timeout("ps -ef", Duration::from_secs(15))
        .await
        .expect("ps -ef failed");
    let ps_elapsed = t_ps.elapsed();
    let ps_lines = ps_out.lines().count();
    assert!(
        ps_lines > 30,
        "expected >30 lines from `ps -ef`, got {ps_lines}"
    );

    let t_dump = Instant::now();
    let dump_out = client
        .shell_with_timeout(
            "hidumper -s AbilityManagerService -a -a",
            Duration::from_secs(15),
        )
        .await
        .expect("hidumper AbilityManagerService failed");
    let dump_elapsed = t_dump.elapsed();
    assert!(
        dump_out.contains("AbilityManagerService") && dump_out.len() > 512,
        "unexpected hidumper output length={}",
        dump_out.len()
    );

    // 2c. Precise timeout interruption (800ms on `sleep 3`) + immediate auto-reconnect
    // on the SAME `HdcClient` instance.
    let sleep_tag = unique_run_tag("TIMEOUT_SLEEP3");
    let t_timeout = Instant::now();
    let timeout_res = client
        .shell_with_timeout(
            &format!("sh -c 'sleep 3; echo {sleep_tag}'"),
            Duration::from_millis(800),
        )
        .await;
    let timeout_elapsed = t_timeout.elapsed();
    assert!(
        matches!(timeout_res, Err(HdcError::Timeout)),
        "expected HdcError::Timeout, got {timeout_res:?}"
    );
    assert!(
        timeout_elapsed >= Duration::from_millis(700)
            && timeout_elapsed < Duration::from_millis(2200),
        "expected ~800ms timeout interruption, got {timeout_elapsed:?}"
    );

    let t_recover = Instant::now();
    let model = client
        .shell("param get const.product.model")
        .await
        .expect("same HdcClient failed to auto-reconnect after shell_with_timeout Timeout");
    let recover_elapsed = t_recover.elapsed();
    assert!(
        !model.trim().is_empty(),
        "recovered model query returned empty"
    );
    assert!(
        client.is_connected(),
        "client must be connected after self-healing shell() call"
    );

    // Wait for the short `sleep 3` process on the device to finish naturally and verify cleanup.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let residual = client
        .shell(&format!(
            "ps -ef | grep '{sleep_tag}' | grep -v grep || true"
        ))
        .await
        .expect("residual process check failed");
    assert!(
        residual.trim().is_empty(),
        "temporary sleep process still present: {residual}"
    );

    println!(
        "[TELEMETRY] shell(6s)={:?}, shell_with_timeout(6s,15s)={:?}, ps_ef=({} lines, {}B, {:?}), hidumper=({}B, {:?}), timeout(800ms)={:?}, self_heal_model=('{}', {:?})",
        elapsed_default,
        elapsed_15s,
        ps_lines,
        ps_out.len(),
        ps_elapsed,
        dump_out.len(),
        dump_elapsed,
        timeout_elapsed,
        model.trim(),
        recover_elapsed
    );
}

// ============================================================================
// 3A & 3B. `HdcShellSession` isolation, >6s silent idle keepalive, UTF-8 & binary
// ============================================================================

#[tokio::test]
#[ignore = "requires real HDC device"]
async fn real_device_shell_session_isolation_idle_utf8_and_raw_binary() {
    let env = RealDeviceEnv::load();
    let _shared_guard = server_gate().read().await;
    let mut parent = env.connected_client().await;

    let cmd_lines =
        "sh -c 'printf \"STAGE1:鸿蒙流式传输验证-🚀\\n\"; sleep 6; printf \"STAGE2:静默六秒后恢复正常-中文UTF8无乱码\\n\"'";
    let cmd_text =
        "sh -c 'printf \"CHUNK1:跨包中文验证-你好鸿蒙🎯|\"; sleep 6; printf \"CHUNK2:静默保活成功✅\"'";

    let mut session_lines = parent
        .spawn_shell(cmd_lines)
        .await
        .expect("parent.spawn_shell failed");
    assert!(
        parent.is_connected(),
        "spawn_shell must not consume or invalidate parent HdcClient"
    );
    assert!(!session_lines.is_interactive());

    let mut session_text =
        HdcClient::open_shell_stream(&env.server_addr, Some(&env.device_id), cmd_text)
            .await
            .expect("HdcClient::open_shell_stream failed");

    // Read initial stage from both sessions before the >6s silent window.
    let first_line = session_lines
        .next_line()
        .await
        .expect("reading first line failed");
    assert_eq!(first_line.as_deref(), Some("STAGE1:鸿蒙流式传输验证-🚀"));

    let mut collected_text = session_text
        .read_text_chunk()
        .await
        .expect("reading first text chunk failed")
        .expect("expected first text chunk");
    assert!(collected_text.contains("CHUNK1:跨包中文验证-你好鸿蒙🎯|"));

    // Park both sessions across a >6s silent idle gap while parent runs interleaved short commands.
    let idle_started = Instant::now();
    let lines_task = tokio::spawn(async move {
        let second = session_lines.next_line().await.unwrap();
        let eof = session_lines.next_line().await.unwrap();
        (session_lines, second, eof)
    });
    let text_task = tokio::spawn(async move {
        let mut tail = String::new();
        while let Some(chunk) = session_text.read_text_chunk().await.unwrap() {
            tail.push_str(&chunk);
        }
        (session_text, tail)
    });

    for seq in 1..=3 {
        tokio::time::sleep(Duration::from_millis(1400)).await;
        let out = parent
            .shell(&format!("echo CTRL_ISOLATION_PING_{seq}"))
            .await
            .unwrap_or_else(|e| panic!("interleaved parent shell #{seq} failed: {e}"));
        assert!(
            out.contains(&format!("CTRL_ISOLATION_PING_{seq}")),
            "unexpected parent shell #{seq} output: {out:?}"
        );
        assert!(parent.is_connected());
    }

    let (session_lines, second_line, eof_line) = lines_task.await.unwrap();
    let (session_text, rest_text) = text_task.await.unwrap();
    let idle_total = idle_started.elapsed();

    assert!(
        idle_total >= Duration::from_millis(5500),
        "expected >5.5s silent keepalive window, got {idle_total:?}"
    );
    assert_eq!(
        second_line.as_deref(),
        Some("STAGE2:静默六秒后恢复正常-中文UTF8无乱码")
    );
    assert_eq!(eof_line, None);
    assert!(session_lines.is_closed());

    collected_text.push_str(&rest_text);
    assert_eq!(
        collected_text,
        "CHUNK1:跨包中文验证-你好鸿蒙🎯|CHUNK2:静默保活成功✅"
    );
    assert!(
        !collected_text.contains('\u{FFFD}'),
        "UTF-8 stream contained replacement character: {collected_text:?}"
    );
    assert!(session_text.is_closed());

    // Raw binary stream including leading [0x02, 0x00] (KernelChannelClose LE bytes) and NUL/0xFF.
    let mut session_bin = parent
        .spawn_shell("printf '\\x02\\x00\\xde\\xad\\xbe\\xef\\x00\\xffRAW_BIN_END'")
        .await
        .expect("spawn_shell for raw binary failed");
    let mut raw_bytes = Vec::new();
    while let Some(chunk) = session_bin
        .read_chunk()
        .await
        .expect("read_chunk failed on raw binary stream")
    {
        assert!(
            !chunk.is_empty(),
            "read_chunk must skip empty keepalive frames"
        );
        raw_bytes.extend_from_slice(&chunk);
    }
    assert_eq!(
        raw_bytes,
        b"\x02\x00\xde\xad\xbe\xef\x00\xffRAW_BIN_END".to_vec()
    );
    assert_eq!(session_bin.next_chunk().await.unwrap(), None);

    // Parent control client remains completely healthy after all streaming sessions finish.
    let final_ping = parent
        .shell("echo PARENT_STILL_HEALTHY")
        .await
        .expect("final parent shell check failed");
    assert!(final_ping.contains("PARENT_STILL_HEALTHY"));

    println!(
        "[TELEMETRY] session idle keepalive window={:?}, utf8_chars={}, raw_bin_bytes={}",
        idle_total,
        collected_text.chars().count(),
        raw_bytes.len()
    );
}

// ============================================================================
// 3C. Bidirectional `write_stdin` & active termination (`kill` / `kill_handle` / `close` / `Drop`)
// ============================================================================

#[tokio::test]
#[ignore = "requires real HDC device"]
async fn real_device_shell_session_stdin_and_termination_lifecycle() {
    let env = RealDeviceEnv::load();
    let _shared_guard = server_gate().read().await;
    let mut client = env.connected_client().await;

    // 1. Non-interactive command session must reject `write_stdin` safely with Protocol error.
    let mut non_interactive = client.spawn_shell("cat").await.unwrap();
    assert!(!non_interactive.is_interactive());
    let guard_err = non_interactive.write_stdin(b"hello\n").await.unwrap_err();
    assert!(
        matches!(guard_err, HdcError::Protocol(_)),
        "expected Protocol error for non-interactive write_stdin, got {guard_err:?}"
    );
    non_interactive.close().await.unwrap();

    // 2. Interactive session (`""`) running `sh -c 'read line; echo "ACK:$line"'` via write_stdin.
    let t_stdin = Instant::now();
    let mut interactive = client.spawn_shell("").await.unwrap();
    assert!(interactive.is_interactive());

    interactive
        .write_stdin(b"stty -echo\nsh -c 'read line; printf \"ACK:%s\\n\" \"$line\"'\n")
        .await
        .expect("write_stdin command setup failed");
    tokio::time::sleep(Duration::from_millis(150)).await;
    interactive
        .write_stdin("鸿蒙双向输入验证_OK\nexit\n".as_bytes())
        .await
        .expect("write_stdin payload failed");

    let mut ack_lines = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = interactive.next_line().await.unwrap() {
            ack_lines.push(line);
        }
    })
    .await
    .expect("timed out waiting for interactive read-echo session to finish");
    assert!(
        ack_lines.iter().any(|l| l == "ACK:鸿蒙双向输入验证_OK"),
        "expected 'ACK:鸿蒙双向输入验证_OK' in lines, got: {ack_lines:?}"
    );
    assert!(interactive.is_closed());
    let stdin_elapsed = t_stdin.elapsed();

    // 3. Interactive `cat` stdin roundtrip + Ctrl-D EOF + explicit `close()`.
    let mut cat_session = HdcShellSession::open(&env.server_addr, Some(&env.device_id), "")
        .await
        .unwrap();
    cat_session
        .write_stdin(b"stty -echo\ncat\n")
        .await
        .expect("starting cat via write_stdin failed");
    tokio::time::sleep(Duration::from_millis(150)).await;
    cat_session
        .write_stdin(b"CAT_ROUNDTRIP_ALPHA\nCAT_ROUNDTRIP_BETA\n\x04")
        .await
        .expect("writing lines to cat failed");

    let mut saw_alpha = false;
    let mut saw_beta = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(saw_alpha && saw_beta) {
            let line = cat_session
                .next_line()
                .await
                .unwrap()
                .expect("cat session closed before delivering echoed lines");
            if line == "CAT_ROUNDTRIP_ALPHA" {
                saw_alpha = true;
            }
            if line == "CAT_ROUNDTRIP_BETA" {
                saw_beta = true;
            }
        }
    })
    .await
    .expect("timed out waiting for cat echo lines");
    cat_session.close().await.unwrap();
    cat_session.close().await.unwrap(); // idempotent
    assert!(cat_session.is_closed());

    // 4. Active termination via `kill()`, `kill_handle().kill()`, and `Drop` — verifying
    // both immediate reader wakeup and SIGHUP cleanup of foreground PTY child processes.
    let tag_kill = unique_run_tag("TERM_KILL");
    let tag_handle = unique_run_tag("TERM_HANDLE");
    let tag_drop = unique_run_tag("TERM_DROP");

    // 4a. `kill()`
    let mut s_kill = client.spawn_shell("").await.unwrap();
    s_kill
        .write_stdin(
            format!("stty -echo\nsh -c 'printf \"RDY:%s\\n\" \"{tag_kill}\"; sleep 30'\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    wait_for_ready_marker(&mut s_kill, &format!("RDY:{tag_kill}")).await;
    s_kill.kill().await.unwrap();
    assert!(s_kill.is_closed());
    assert_eq!(s_kill.next_line().await.unwrap(), None);

    // 4b. `kill_handle().kill()` unblocking parked reader
    let mut s_handle = client.spawn_shell("").await.unwrap();
    s_handle
        .write_stdin(
            format!("stty -echo\nsh -c 'printf \"RDY:%s\\n\" \"{tag_handle}\"; sleep 30'\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    wait_for_ready_marker(&mut s_handle, &format!("RDY:{tag_handle}")).await;
    let handle = s_handle.kill_handle();
    let reader = tokio::spawn(async move { s_handle.next_line().await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!reader.is_finished(), "reader should be parked on sleep 30");
    let t_unblock = Instant::now();
    handle.kill();
    let parked_res = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("kill_handle().kill() did not unblock parked next_line()")
        .unwrap()
        .unwrap();
    let unblock_elapsed = t_unblock.elapsed();
    assert_eq!(parked_res, None);
    assert!(handle.is_closed());

    // 4c. `Drop`
    {
        let mut s_drop = client.spawn_shell("").await.unwrap();
        s_drop
            .write_stdin(
                format!("stty -echo\nsh -c 'printf \"RDY:%s\\n\" \"{tag_drop}\"; sleep 30'\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        wait_for_ready_marker(&mut s_drop, &format!("RDY:{tag_drop}")).await;
    }

    // Give hdcd PTY SIGHUP propagation a short moment, then verify zero residual processes.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let ps_check = client
        .shell(&format!(
            "ps -ef | grep -E '{tag_kill}|{tag_handle}|{tag_drop}' | grep -v grep || true"
        ))
        .await
        .expect("ps -ef cleanup verification failed");
    assert!(
        ps_check.trim().is_empty(),
        "expected all terminated PTY child processes to exit, found: {ps_check}"
    );

    println!(
        "[TELEMETRY] interactive write_stdin roundtrip={:?}, kill_handle unblock={:?}",
        stdin_elapsed, unblock_elapsed
    );
}

async fn wait_for_ready_marker(session: &mut HdcShellSession, marker: &str) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let line = session
                .next_line()
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("session closed before emitting {marker}"));
            if line == marker {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {marker}"));
}

// ============================================================================
// 3D. HarmonyOS `SP_daemon` real-device telemetry streaming & cleanup
// ============================================================================

#[tokio::test]
#[ignore = "requires real HDC device"]
async fn real_device_sp_daemon_streaming_and_cleanup() {
    let env = RealDeviceEnv::load();
    let _shared_guard = server_gate().read().await;
    let mut client = env.connected_client().await;

    let probe = client
        .shell("if [ -x /system/bin/SP_daemon ]; then echo /system/bin/SP_daemon; else command -v SP_daemon || true; fi")
        .await
        .expect("probing SP_daemon failed");
    let sp_path = probe.trim();
    assert!(
        !sp_path.is_empty(),
        "SP_daemon binary was not found on target device"
    );

    // 1. Bounded collection (`SP_daemon -N 3 -c`) streaming real CPU metrics to natural EOF.
    let t_bounded = Instant::now();
    let mut session = client
        .spawn_shell("SP_daemon -N 3 -c")
        .await
        .expect("spawn_shell(SP_daemon -N 3 -c) failed");

    let mut total_lines = 0usize;
    let mut cpu_samples = 0usize;
    let mut finished_banner = false;

    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(line) = session.next_line().await.unwrap() {
            total_lines += 1;
            if line.contains("TotalcpuUsage=") {
                cpu_samples += 1;
            }
            if line.contains("command exec finished!") {
                finished_banner = true;
            }
        }
    })
    .await
    .expect("SP_daemon -N 3 -c timed out");
    let bounded_elapsed = t_bounded.elapsed();

    assert!(
        cpu_samples >= 3,
        "expected >=3 TotalcpuUsage samples from `SP_daemon -N 3 -c`, got {cpu_samples} (total_lines={total_lines})"
    );
    assert!(
        finished_banner,
        "expected `command exec finished!` banner from `SP_daemon -N 3 -c`"
    );
    assert!(session.is_closed());

    // 2. Foreground multi-second collection (`SP_daemon -N 25 -c`) interrupted via `kill()`
    // and verified to leave zero residual test-spawned `SP_daemon -N 25 -c` processes.
    let mut fg_session = client
        .spawn_shell("SP_daemon -N 25 -c")
        .await
        .expect("spawn_shell(SP_daemon -N 25 -c) failed");

    let mut fg_samples = 0usize;
    tokio::time::timeout(Duration::from_secs(10), async {
        while fg_samples < 2 {
            let line = fg_session
                .next_line()
                .await
                .unwrap()
                .expect("SP_daemon -N 25 -c exited prematurely");
            if line.contains("TotalcpuUsage=") {
                fg_samples += 1;
            }
        }
    })
    .await
    .expect("timed out waiting for initial SP_daemon -N 25 -c samples");

    fg_session.kill().await.unwrap();
    assert!(fg_session.is_closed());

    // Poll up to 4s for `SP_daemon -N 25 -c` to exit on broken output pipe; if still alive,
    // clean up our exact `-N 25 -c` child and fail if cleanup couldn't remove it.
    let cleanup_deadline = Instant::now() + Duration::from_secs(4);
    let mut exited_naturally = false;
    while Instant::now() < cleanup_deadline {
        let check = client
            .shell("ps -ef | grep 'SP_daemon -N 25 -c' | grep -v grep || true")
            .await
            .unwrap();
        if check.trim().is_empty() {
            exited_naturally = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    if !exited_naturally {
        let _ = client
            .shell("pkill -f 'SP_daemon -N 25 -c' 2>/dev/null || true")
            .await;
    }

    let final_check = client
        .shell("ps -ef | grep 'SP_daemon -N 25 -c' | grep -v grep || true")
        .await
        .unwrap();
    assert!(
        final_check.trim().is_empty(),
        "residual test SP_daemon process still running: {final_check}"
    );

    println!(
        "[TELEMETRY] SP_daemon path='{}', N=3 samples={} lines={} elapsed={:?}, N=25 killed exited_naturally={}",
        sp_path, cpu_samples, total_lines, bounded_elapsed, exited_naturally
    );
}

// ============================================================================
// 4A. Synchronous `hdc_rs::blocking` real-device end-to-end validation
// ============================================================================

#[cfg(feature = "blocking")]
#[test]
#[ignore = "requires real HDC device"]
fn real_device_blocking_new_capabilities() {
    use std::sync::Arc;

    let env = RealDeviceEnv::load();
    let _shared_guard = server_gate().blocking_read();

    // 1. Blocking `ensure_server_running`
    let t_probe = Instant::now();
    hdc_rs::blocking::ensure_server_running(None, env.socket_addr)
        .expect("blocking::ensure_server_running failed");
    let probe_elapsed = t_probe.elapsed();

    // 2. Blocking `HdcClient` timeout + self-healing auto-reconnect on the same instance
    let mut client =
        hdc_rs::blocking::HdcClient::connect(&env.server_addr).expect("blocking connect failed");
    client
        .connect_device(&env.device_id)
        .expect("blocking connect_device failed");

    let blk_sleep_tag = unique_run_tag("BLK_SLEEP2");
    let err = client
        .shell_with_timeout(
            &format!("sh -c 'sleep 2; echo {blk_sleep_tag}'"),
            Duration::from_millis(600),
        )
        .unwrap_err();
    assert!(
        matches!(err, HdcError::Timeout),
        "expected Timeout from blocking::shell_with_timeout, got {err:?}"
    );

    let model = client
        .shell("param get const.product.model")
        .expect("blocking HdcClient must auto-reconnect after shell_with_timeout Timeout");
    assert!(!model.trim().is_empty());

    // 3. Blocking `spawn_shell` interactive stdin + cross-thread `kill()` unblocking reader
    let blk_pty_tag = unique_run_tag("BLK_PTY");
    let session = Arc::new(
        client
            .spawn_shell("")
            .expect("blocking spawn_shell(\"\") failed"),
    );
    assert!(session.is_interactive());
    assert_eq!(session.connect_key(), Some(env.device_id.as_str()));

    let reader_session = Arc::clone(&session);
    let expected_ack = format!("BLK_ACK:{blk_pty_tag}");
    let expected_ack_clone = expected_ack.clone();
    let reader_thread = std::thread::spawn(move || {
        let mut seen_ack = false;
        while let Some(line) = reader_session.next_line().unwrap() {
            if line == expected_ack_clone {
                seen_ack = true;
                break;
            }
        }
        // Next read blocks until main thread calls `session.kill()`
        let after_kill = reader_session.next_line().unwrap();
        (seen_ack, after_kill)
    });

    std::thread::sleep(Duration::from_millis(120));
    session
        .write_stdin(
            b"stty -echo\nsh -c 'read line; printf \"BLK_ACK:%s\\n\" \"$line\"; sleep 20'\n",
        )
        .expect("blocking write_stdin command failed");
    std::thread::sleep(Duration::from_millis(150));
    session
        .write_stdin(format!("{blk_pty_tag}\n").as_bytes())
        .expect("blocking write_stdin payload failed");

    std::thread::sleep(Duration::from_millis(400));
    session.kill().expect("blocking session.kill() failed");

    let (seen_ack, after_kill) = reader_thread.join().expect("reader thread panicked");
    assert!(
        seen_ack,
        "blocking reader thread did not observe {expected_ack}"
    );
    assert_eq!(after_kill, None);
    assert!(session.is_closed());

    // 4. Standalone `blocking::HdcClient::open_shell_stream`
    let standalone = hdc_rs::blocking::HdcClient::open_shell_stream(
        &env.server_addr,
        Some(&env.device_id),
        "printf 'BLK_STREAM_1\\nBLK_STREAM_2\\n'",
    )
    .expect("blocking open_shell_stream failed");
    assert_eq!(
        standalone.next_line().unwrap().as_deref(),
        Some("BLK_STREAM_1")
    );
    assert_eq!(
        standalone.next_line().unwrap().as_deref(),
        Some("BLK_STREAM_2")
    );
    assert_eq!(standalone.next_line().unwrap(), None);

    // Wait for the 2s sleep from step 2 to finish and verify clean process table.
    std::thread::sleep(Duration::from_millis(1600));
    let ps_clean = client
        .shell(&format!(
            "ps -ef | grep -E '{blk_sleep_tag}|{blk_pty_tag}' | grep -v grep || true"
        ))
        .expect("blocking cleanup check failed");
    assert!(
        ps_clean.trim().is_empty(),
        "unexpected residual blocking test process: {ps_clean}"
    );

    println!(
        "[TELEMETRY] blocking probe={:?}, model='{}', cross-thread stdin+kill OK",
        probe_elapsed,
        model.trim()
    );
}
