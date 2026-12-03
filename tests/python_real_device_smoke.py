"""
Python real-device smoke test for hdc-rs (hdc_rs_py).

This script is opt-in through HDC_TEST_DEVICE_ID. It creates a fresh client
for each one-shot terminal task and cleans temporary host files, the remote
test file, and any port mappings in a finally block.
"""

import hashlib
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

try:
    import hdc_rs_py
    from hdc_rs_py import HdcClient, ensure_server_running
except ImportError as err:
    print(f"FAILED to import hdc_rs_py: {err}", file=sys.stderr)
    sys.exit(1)


def required_env(name):
    value = os.environ.get(name)
    if not value or not value.strip():
        raise RuntimeError(
            f"{name} is required for the real-device smoke test; refusing a personal-device default"
        )
    return value


SERVER_ADDR = os.environ.get("HDC_TEST_SERVER_ADDR", "127.0.0.1:8710")
DEVICE_ID = required_env("HDC_TEST_DEVICE_ID")
REMOTE_DIR = os.environ.get(
    "HDC_TEST_REMOTE_DIR", "/data/local/tmp/hdc-rs-v020-real"
)
SHELL_STATUS_MARKER = "HDC_PY_SHELL_RC:"


def shell_quote(value):
    """Quote one dynamic argument for the device-side POSIX shell."""
    if any(char in value for char in ("\r", "\n", "\x00")):
        raise ValueError("shell argument contains a control character")
    return "'" + value.replace("'", "'\\''") + "'"


def assert_command_ok(label, response):
    if response.lstrip().startswith("[Fail]"):
        raise AssertionError(f"{label} failed: {response}")


def shell_command_with_status(command):
    """Append an unambiguous exit-status marker to a device shell command."""
    return (
        f'{command}; rc=$?; printf \'\\n{SHELL_STATUS_MARKER}%s\\n\' "$rc"'
    )


def shell_output_and_status(response, label):
    """Separate command output from the explicit device-shell exit status."""
    output, status_text = response.rsplit(SHELL_STATUS_MARKER, 1)
    try:
        status = int(status_text.strip())
    except ValueError as error:
        raise RuntimeError(
            f"{label} returned an invalid shell status marker: {response!r}"
        ) from error
    return output, status


def checked_shell(client, command, label):
    """Run a shell command and reject nonzero status or HDC failure text."""
    response = client.shell(shell_command_with_status(command))
    output, status = shell_output_and_status(response, label)
    if status != 0:
        raise RuntimeError(f"{label} failed (status {status}): {output}")
    assert_command_ok(label, output)
    return output


def new_client():
    return HdcClient(SERVER_ADDR)


def new_connected_client():
    client = new_client()
    client.connect_device(DEVICE_ID)
    return client


def cleanup_remote_file(remote_file, errors):
    if remote_file is None:
        return
    try:
        client = new_connected_client()
        checked_shell(
            client,
            f"rm -f {shell_quote(remote_file)}",
            "remote smoke-file cleanup",
        )
    except Exception as exc:  # best effort, reported after the smoke body
        errors.append(f"remote file cleanup failed: {exc}")


def cleanup_forward_tasks(forward_tasks, errors):
    for task in forward_tasks:
        try:
            response = new_client().fport_remove(task)
            assert_command_ok(f"forward cleanup ({task})", response)
        except Exception as exc:  # best effort, reported after the smoke body
            errors.append(f"forward cleanup failed for {task}: {exc}")


def parse_host_port(addr):
    host, port_str = addr.rsplit(":", 1)
    return host, int(port_str)


def pick_free_local_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def run_host_hdc_kill(addr):
    host, port = parse_host_port(addr)
    args = ["hdc"]
    if not (port == 8710 and host in ("127.0.0.1", "localhost")):
        args.extend(["-s", addr])
    args.append("kill")
    env = os.environ.copy()
    env["OHOS_HDC_SERVER_PORT"] = str(port)
    kwargs = {
        "env": env,
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "check": True,
    }
    if os.name == "nt":
        kwargs["creationflags"] = 0x08000000  # CREATE_NO_WINDOW
    subprocess.run(args, **kwargs)


def wait_until_port_closed(addr, timeout_secs=5.0):
    host, port = parse_host_port(addr)
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.15):
                pass
        except OSError:
            return
        time.sleep(0.08)
    raise AssertionError(f"HDC server at {addr} still listening after `hdc kill`")


def wait_for_target_listed(device_id, timeout_secs=10.0):
    deadline = time.monotonic() + timeout_secs
    last_targets = []
    last_verbose = ""
    while time.monotonic() < deadline:
        last_targets = new_client().list_targets()
        last_verbose = new_client().list_targets_verbose()
        is_connected = any(
            device_id in line and "Connected" in line
            for line in last_verbose.splitlines()
        )
        if device_id in last_targets and is_connected:
            return last_targets
        time.sleep(0.15)
    raise AssertionError(
        f"Device {device_id} did not reach Connected state after cold start; "
        f"targets={last_targets}, verbose={last_verbose!r}"
    )


def run_smoke():
    print(f"=== Starting Python real device smoke test on device: {DEVICE_ID} ===")
    remote_file = None
    forward_tasks = []
    test_error = None
    cleanup_errors = []
    temp_workspace = tempfile.mkdtemp(prefix="hdc_py_smoke_")

    try:
        ensure_server_running(None, SERVER_ADDR, timeout_secs=10.0)
        wait_for_target_listed(DEVICE_ID, timeout_secs=10.0)

        # 1. Server one-shots
        print("[1/10] Testing server one-shots: version, list_targets, check_server...")
        c_ver = new_client()
        ver = c_ver.version()
        assert "Ver:" in ver, f"Unexpected version: {ver}"
        print(f"  Version: {ver.strip()}")

        c_list = new_client()
        targets = c_list.list_targets()
        assert DEVICE_ID in targets, f"Device {DEVICE_ID} not found in targets: {targets}"
        print(f"  Found targets: {targets}")

        c_srv = new_client()
        srv = c_srv.check_server()
        assert srv, "check_server returned empty string"
        print(f"  check_server: {srv.strip()}")

        # 2. Connect + shell
        print("[2/10] Testing connect + consecutive shell calls...")
        c_sh = new_connected_client()
        out1 = checked_shell(c_sh, "echo PY_SHELL_TOKEN_1", "shell 1")
        assert "PY_SHELL_TOKEN_1" in out1, f"shell 1 failed: {out1}"
        out2 = checked_shell(c_sh, "echo PY_SHELL_TOKEN_2", "shell 2")
        assert "PY_SHELL_TOKEN_2" in out2, f"shell 2 failed: {out2}"
        print("  Consecutive shell calls succeeded")

        # 3. Small file roundtrip
        print("[3/10] Testing file send/recv roundtrip with SHA-256 verification...")
        c_setup = new_connected_client()
        checked_shell(
            c_setup,
            f"mkdir -p {shell_quote(REMOTE_DIR)}",
            "remote test directory setup",
        )

        run_id = int(time.time() * 1000)
        remote_file = f"{REMOTE_DIR}/py_smoke_{run_id}.txt"
        local_src = os.path.join(temp_workspace, "source.txt")
        local_dst = os.path.join(temp_workspace, "destination.txt")

        test_content = b"PYTHON_SMOKE_TEST_PAYLOAD_" + str(run_id).encode() + b"\n"
        with open(local_src, "wb") as file_handle:
            file_handle.write(test_content)
        src_hash = hashlib.sha256(test_content).hexdigest()

        c_send = new_connected_client()
        send_res = c_send.file_send(local_src, remote_file)
        assert_command_ok("file_send", send_res)

        c_recv = new_connected_client()
        recv_res = c_recv.file_recv(remote_file, local_dst)
        assert_command_ok("file_recv", recv_res)

        with open(local_dst, "rb") as file_handle:
            dst_content = file_handle.read()
        dst_hash = hashlib.sha256(dst_content).hexdigest()
        assert src_hash == dst_hash, f"SHA-256 mismatch: {src_hash} != {dst_hash}"
        assert dst_content == test_content, "file roundtrip payload differs despite matching hash"
        print(f"  File roundtrip SHA-256 verified: {src_hash}")

        # 4. Port forward control plane. Rust's ignored acceptance tests cover
        # raw fport/rport payloads; this smoke keeps Python's control checks.
        print("[4/10] Testing fport and rport create/list/remove...")
        base_port = 40000 + (run_id % 15000)
        local_port = pick_free_local_port()
        remote_port = base_port + 1
        fport_task = f"tcp:{local_port} tcp:{remote_port}"
        existing_tasks = new_client().fport_list()
        if any(
            f"tcp:{local_port}" in item and f"tcp:{remote_port}" in item
            for item in existing_tasks
        ):
            raise RuntimeError(
                f"prerequisite failed: fport task already exists for {fport_task}; refusing to remove an existing mapping"
            )

        c_fp = new_connected_client()
        fp_res = c_fp.fport(f"tcp:{local_port}", f"tcp:{remote_port}")
        assert_command_ok("fport", fp_res)
        forward_tasks.append(fport_task)

        c_ls = new_client()
        fport_list = c_ls.fport_list()
        assert any(
            f"tcp:{local_port}" in item and f"tcp:{remote_port}" in item
            for item in fport_list
        ), f"Task not in list: {fport_list}"

        c_rm = new_client()
        rm_res = c_rm.fport_remove(fport_task)
        assert_command_ok("fport_remove", rm_res)
        remaining_tasks = new_client().fport_list()
        assert not any(
            f"tcp:{local_port}" in item and f"tcp:{remote_port}" in item
            for item in remaining_tasks
        ), f"fport task still listed after removal: {remaining_tasks}"
        forward_tasks.remove(fport_task)

        r_remote = base_port + 2
        r_local = pick_free_local_port()
        rport_task = f"tcp:{r_remote} tcp:{r_local}"
        existing_tasks = new_client().fport_list()
        if any(
            f"tcp:{r_remote}" in item and f"tcp:{r_local}" in item
            for item in existing_tasks
        ):
            raise RuntimeError(
                f"prerequisite failed: rport task already exists for {rport_task}; refusing to remove an existing mapping"
            )

        c_rp = new_connected_client()
        rp_res = c_rp.rport(f"tcp:{r_remote}", f"tcp:{r_local}")
        assert_command_ok("rport", rp_res)
        forward_tasks.append(rport_task)

        c_ls2 = new_client()
        fport_list2 = c_ls2.fport_list()
        assert any(
            f"tcp:{r_remote}" in item
            and f"tcp:{r_local}" in item
            and "[Reverse]" in item
            for item in fport_list2
        ), f"Reverse task not in list: {fport_list2}"

        c_rm2 = new_client()
        rm_res2 = c_rm2.fport_remove(rport_task)
        assert_command_ok("rport remove", rm_res2)
        remaining_tasks = new_client().fport_list()
        assert not any(
            f"tcp:{r_remote}" in item and f"tcp:{r_local}" in item
            for item in remaining_tasks
        ), f"rport task still listed after removal: {remaining_tasks}"
        forward_tasks.remove(rport_task)
        print("  Forward and reverse port control plane verified")

        # 5. hilog stream callback stop
        print("[5/10] Testing hilog_stream stop on callback...")
        c_hl = new_connected_client()
        hl_called = [0]

        def hilog_cb(line):
            del line
            hl_called[0] += 1
            return False  # stop immediately

        c_hl.hilog_stream(hilog_cb)
        assert hl_called[0] == 1, (
            "hilog callback must be called exactly once when it stops the stream; "
            f"got {hl_called[0]}"
        )
        print("  hilog_stream stopped successfully after one callback")

        # 6. JDWP jpid
        print("[6/10] Testing jpid...")
        c_jpid = new_connected_client()
        pids = c_jpid.jpid()
        assert pids, "jpid returned empty list"
        assert all(pid.strip().isdigit() for pid in pids), (
            f"Non-numeric PID in jpid: {pids}"
        )
        print(f"  jpid returned {len(pids)} PIDs, all numeric")

        # 7. ensure_server_running warm probe + cold-start auto-launch
        print("[7/10] Testing ensure_server_running warm probe and cold-start auto-launch...")
        t_warm = time.perf_counter()
        ensure_server_running(None, SERVER_ADDR, timeout_secs=5.0)
        warm_ms = (time.perf_counter() - t_warm) * 1000.0
        assert warm_ms < 250.0, f"Warm probe unexpectedly slow: {warm_ms:.2f}ms"

        run_host_hdc_kill(SERVER_ADDR)
        wait_until_port_closed(SERVER_ADDR)

        t_cold = time.perf_counter()
        ensure_server_running(None, SERVER_ADDR, timeout_secs=10.0)
        cold_ms = (time.perf_counter() - t_cold) * 1000.0
        targets_after_cold = wait_for_target_listed(DEVICE_ID, timeout_secs=10.0)
        assert DEVICE_ID in targets_after_cold
        print(
            f"  ensure_server_running warm={warm_ms:.2f}ms, cold_start={cold_ms:.2f}ms"
        )

        # 8. shell(cmd, timeout_secs=...) >6s survival, timeout interruption & auto-reconnect
        print("[8/10] Testing shell timeout_secs (>6s, 0.8s timeout, and auto-reconnect)...")
        c_timeout = new_connected_client()

        try:
            c_timeout.shell("echo bad", timeout_secs=-1.0)
            raise AssertionError("negative timeout_secs must raise ValueError")
        except ValueError:
            pass

        t_long = time.perf_counter()
        long_out = c_timeout.shell(
            "sleep 6; echo PY_LONG_SHELL_OK", timeout_secs=15.0
        )
        long_secs = time.perf_counter() - t_long
        assert long_secs >= 5.8, f"sleep 6 finished too early: {long_secs:.2f}s"
        assert "PY_LONG_SHELL_OK" in long_out, f"unexpected long shell output: {long_out!r}"

        py_sleep_tag = f"PY_SLEEP3_{run_id}"
        t_intr = time.perf_counter()
        try:
            c_timeout.shell(
                f"sh -c 'sleep 3; echo {py_sleep_tag}'", timeout_secs=0.8
            )
            raise AssertionError("expected RuntimeError on 0.8s shell timeout")
        except RuntimeError as exc:
            assert "timed out" in str(exc).lower(), f"unexpected timeout error: {exc}"
        intr_secs = time.perf_counter() - t_intr
        assert 0.7 <= intr_secs < 2.2, (
            f"expected ~0.8s timeout interruption, got {intr_secs:.2f}s"
        )

        # Immediately call shell() on the SAME HdcClient instance to verify auto-reconnect
        t_heal = time.perf_counter()
        model_out = c_timeout.shell("param get const.product.model")
        heal_ms = (time.perf_counter() - t_heal) * 1000.0
        assert model_out.strip(), "recovered model query returned empty output"
        time.sleep(2.5)
        residual_sleep = c_timeout.shell(
            f"ps -ef | grep '{py_sleep_tag}' | grep -v grep || true"
        )
        assert not residual_sleep.strip(), f"residual sleep process: {residual_sleep}"
        print(
            f"  long_shell={long_secs:.2f}s, timeout_intr={intr_secs:.2f}s, "
            f"auto_reconnect={heal_ms:.1f}ms (model={model_out.strip()})"
        )

        # 9. HdcShellSession (`spawn_shell` & `open_shell_stream` with context manager)
        print("[9/10] Testing spawn_shell/open_shell_stream (`with` context, >6s idle, UTF-8/raw/stdin/SP_daemon)...")
        c_parent = new_connected_client()
        stream_cmd = (
            "sh -c 'printf \"PY_STAGE1:鸿蒙Python流式🚀\\n\"; "
            "sleep 6; "
            "printf \"PY_STAGE2:静默六秒保活成功\\n\"'"
        )
        t_idle = time.perf_counter()
        with c_parent.spawn_shell(stream_cmd) as session:
            assert not session.is_interactive
            assert session.connect_key == DEVICE_ID
            line1 = session.next_line()
            assert line1 == "PY_STAGE1:鸿蒙Python流式🚀", f"unexpected line1: {line1!r}"

            # Interleave short control command on parent HdcClient while stream is open
            ping_out = c_parent.shell("echo PY_PARENT_ISOLATED_OK")
            assert "PY_PARENT_ISOLATED_OK" in ping_out

            line2 = session.next_line()
            assert line2 == "PY_STAGE2:静默六秒保活成功", f"unexpected line2: {line2!r}"
            assert session.next_line() is None
        idle_secs = time.perf_counter() - t_idle
        assert idle_secs >= 5.8, f"expected >5.8s idle window, got {idle_secs:.2f}s"
        assert session.is_closed()

        # Raw binary stream via standalone open_shell_stream
        with HdcClient.open_shell_stream(
            SERVER_ADDR,
            DEVICE_ID,
            "printf '\\x02\\x00\\xde\\xad\\xbe\\xefPY_RAW_OK'",
        ) as raw_sess:
            chunks = []
            while True:
                chunk = raw_sess.read_chunk()
                if chunk is None:
                    break
                chunks.append(chunk)
            assert b"".join(chunks) == b"\x02\x00\xde\xad\xbe\xefPY_RAW_OK"
        assert raw_sess.is_closed()

        # Interactive write_stdin + `with` context auto-close cleaning up PTY child
        with c_parent.spawn_shell("") as pty_sess:
            assert pty_sess.is_interactive
            pty_sess.write_stdin(
                b"stty -echo\nsh -c 'read line; printf \"PY_ACK:%s\\n\" \"$line\"'\n"
            )
            time.sleep(0.15)
            pty_sess.write_stdin("你好Python双向流\nexit\n".encode("utf-8"))
            seen_lines = []
            while True:
                line = pty_sess.next_line()
                if line is None:
                    break
                seen_lines.append(line)
            assert "PY_ACK:你好Python双向流" in seen_lines, (
                f"missing PY_ACK in {seen_lines!r}"
            )
        assert pty_sess.is_closed()

        ctx_kill_tag = f"PY_CTX_CLOSE_{run_id}"
        with c_parent.spawn_shell("") as ctx_sess:
            ctx_sess.write_stdin(
                f"stty -echo\nsh -c 'printf \"RDY:%s\\n\" \"{ctx_kill_tag}\"; sleep 30'\n".encode(
                    "utf-8"
                )
            )
            while True:
                line = ctx_sess.next_line()
                assert line is not None, "ctx_sess closed before READY marker"
                if line == f"RDY:{ctx_kill_tag}":
                    break
        assert ctx_sess.is_closed()
        time.sleep(0.6)
        ctx_residual = c_parent.shell(
            f"ps -ef | grep '{ctx_kill_tag}' | grep -v grep || true"
        )
        assert not ctx_residual.strip(), (
            f"context-manager close left PTY child alive: {ctx_residual}"
        )

        # SP_daemon lightweight CPU telemetry stream via Python HdcShellSession
        sp_samples = 0
        with c_parent.spawn_shell("SP_daemon -N 2 -c") as sp_sess:
            while True:
                line = sp_sess.next_line()
                if line is None:
                    break
                if "TotalcpuUsage=" in line:
                    sp_samples += 1
        assert sp_samples >= 2, f"expected >=2 SP_daemon CPU samples, got {sp_samples}"
        sp_residual = c_parent.shell(
            "ps -ef | grep 'SP_daemon -N 2 -c' | grep -v grep || true"
        )
        assert not sp_residual.strip(), f"residual SP_daemon process: {sp_residual}"
        print(
            f"  spawn_shell idle={idle_secs:.2f}s, raw+stdin+context_close OK, SP_daemon samples={sp_samples}"
        )

    except Exception as exc:
        test_error = exc
    finally:
        cleanup_forward_tasks(forward_tasks, cleanup_errors)
        cleanup_remote_file(remote_file, cleanup_errors)
        shutil.rmtree(temp_workspace, ignore_errors=True)

    if cleanup_errors:
        cleanup_message = "; ".join(cleanup_errors)
        if test_error is None:
            raise AssertionError(cleanup_message)
        raise AssertionError(f"{test_error}; {cleanup_message}") from test_error
    if test_error is not None:
        raise test_error
    print("[10/10] Python real device smoke test: ALL PASS!")


if __name__ == "__main__":
    try:
        run_smoke()
    except Exception as exc:
        print(f"FAILED: {exc}", file=sys.stderr)
        sys.exit(1)
