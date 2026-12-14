#![cfg(unix)]

#[path = "support/capture.rs"]
mod capture;

use std::{
    fs, io,
    os::fd::AsRawFd,
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};

fn run_scenario(scenario: &str) {
    let output = capture::run(
        Command::new("/usr/bin/python3")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args([
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/bridge_stdio.py"
                ),
                env!("CARGO_BIN_EXE_mcp-agent-bridge"),
                scenario,
            ]),
        Duration::from_secs(60),
        Duration::from_secs(2),
    )
    .expect("start Python MCP fixture");
    assert!(output.succeeded(), "{scenario}\n{}", output.diagnostic());
}

#[test]
fn config_t01() {
    run_scenario("test_config");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn lock_diagnostics_and_immediate_restart() {
    run_scenario("test_lock_diagnostics_and_immediate_restart");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn approved_cli_launch() {
    run_scenario("test_approved_cli");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn managed_settings_0_172_0() {
    run_scenario("test_managed_settings_0_172_0");
}

#[test]
fn workspace_t02() {
    run_scenario("test_workspace");
}

#[test]
fn asynchronous_queue_t05() {
    run_scenario("test_queue");
}

#[test]
fn deadlines_t05() {
    run_scenario("test_deadlines");
}

#[test]
fn storage_t08() {
    run_scenario("test_storage");
}

#[test]
fn mcp_t14() {
    run_scenario("test_protocol");
}

#[test]
fn mcp_tool_argument_validation_v01() {
    run_scenario("test_tool_argument_validation");
}

#[test]
fn disconnect_and_restart_t07_t12() {
    run_scenario("test_disconnect_and_restart");
}

#[test]
fn release_and_model_t17() {
    run_scenario("test_release");
}

#[test]
fn backpressure_and_supervisor_failure_t07() {
    run_scenario("test_backpressure_and_supervisor_failure");
}

#[test]
fn request_cancellation_and_max_prompt_t14() {
    run_scenario("test_request_cancellation_and_max_prompt");
}

#[test]
fn r25_drains_large_stdout_and_stderr_without_waiting_for_exit() {
    let script = r#"
import os, threading
def flood(fd, label):
    os.write(fd, label + b' head\n')
    for _ in range(384):
        data = memoryview(b'x' * 4096)
        while data:
            data = data[os.write(fd, data):]
    os.write(fd, label + b' tail\n')
error = threading.Thread(target=flood, args=(2, b'stderr'))
error.start()
flood(1, b'stdout')
error.join()
"#;
    let result = capture::run(
        Command::new("/usr/bin/python3").args(["-c", script]),
        Duration::from_secs(12),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(result.succeeded(), "{}", result.diagnostic());
    for (label, captured) in [("stdout", &result.stdout), ("stderr", &result.stderr)] {
        assert_eq!(captured.total, 384 * 4096 + 2 * (label.len() + 6));
        let text = captured.diagnostic();
        assert!(text.starts_with(&format!("{label} head")));
        assert!(text.ends_with(&format!("{label} tail\n")));
        assert!(text.contains("[omitted "));
        assert!(text.len() < 66 * 1024);
    }
}

#[test]
fn r25_times_out_after_leader_exit_when_descendant_keeps_the_pipes() {
    let script = r#"
import os, time
reader, writer = os.pipe()
if os.fork() == 0:
    os.close(reader)
    os.write(1, b'descendant stdout\n')
    os.write(2, b'descendant stderr\n')
    os.write(writer, b'1')
    os.close(writer)
    time.sleep(30)
    os._exit(99)
os.close(writer)
assert os.read(reader, 1) == b'1'
os.write(1, b'leader exiting\n')
os._exit(0)
"#;
    let start = Instant::now();
    let result = capture::run(
        Command::new("/usr/bin/python3").args(["-c", script]),
        Duration::from_secs(4),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(result.timed_out, "{}", result.diagnostic());
    assert!(
        result.group_signal.as_ref().is_some_and(Result::is_ok),
        "{}",
        result.diagnostic()
    );
    assert!(
        result.pipes_closed && result.status.is_some_and(|status| status.success()),
        "{}",
        result.diagnostic()
    );
    assert!(result.stdout.diagnostic().contains("leader exiting"));
    assert!(result.stdout.diagnostic().contains("descendant stdout"));
    assert!(result.stderr.diagnostic().contains("descendant stderr"));
    assert!(start.elapsed() < Duration::from_secs(6));
}

#[test]
fn r25_shared_group_is_stopped_after_inner_capture_times_out() {
    assert_group_cleanup("shared-timeout", 23);
}

#[test]
fn r25_successful_runner_stops_descendant_even_after_outer_pipes_close() {
    assert_group_cleanup("outer-eof", 0);
}

fn assert_group_cleanup(scenario: &str, expected_status: i32) {
    // A live descendant holds this lease even after closing every capture fd.
    // A dead process releases it even on a host that retains orphan zombies.
    struct Lease(PathBuf);
    impl Drop for Lease {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let lease =
        Lease(std::env::temp_dir().join(format!("mcp-bridge-r25-{}.lock", uuid::Uuid::new_v4())));
    let file = fs::File::create_new(&lease.0).unwrap();
    let script = r#"
import fcntl, os, sys, time
from process_capture import CaptureTimeout, run_captured

mode, lease = sys.argv[1:3]

def descendant():
    reader, writer = os.pipe()
    if os.fork() == 0:
        os.close(reader)
        with open(lease, 'rb') as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            for fd in (0, 1, 2):
                os.close(fd)
            os.write(writer, b'1')
            os.close(writer)
            time.sleep(8)
        os._exit(99)
    os.close(writer)
    assert os.read(reader, 1) == b'1'
    os.close(reader)

def assert_live():
    with open(lease, 'rb') as probe:
        try:
            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
    raise AssertionError('synthetic descendant never held the lease')

if mode == 'inner':
    descendant()
    print('inner started descendant', flush=True)
    time.sleep(8)
elif mode == 'shared-timeout':
    try:
        run_captured([sys.executable, '-c', sys.argv[3], 'inner', lease], timeout=2, own_group=False)
    except CaptureTimeout as error:
        assert 'reaped=True, pipes finished=True' in str(error)
        assert 'inner started descendant' in str(error)
        assert_live()
        print('inner timed out and reaped; descendant still live', flush=True)
        sys.exit(23)
    raise AssertionError('missing inner timeout')
else:
    descendant()
    print('outer closing pipes', flush=True)
    os.close(1)
    os.close(2)
    time.sleep(0.15)
    assert_live()
    os._exit(0)
"#;
    let started = Instant::now();
    let result = capture::run(
        Command::new("/usr/bin/python3")
            .env(
                "PYTHONPATH",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"),
            )
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args(["-c", script, scenario, lease.0.to_str().unwrap(), script]),
        Duration::from_secs(6),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(
        result.pipes_closed && !result.timed_out,
        "{}",
        result.diagnostic()
    );
    assert!(
        result.group_signal.as_ref().is_some_and(Result::is_ok),
        "{}",
        result.diagnostic()
    );
    assert_eq!(
        result.status.and_then(|status| status.code()),
        Some(expected_status),
        "{}",
        result.diagnostic()
    );
    let marker = if expected_status == 0 {
        "outer closing pipes"
    } else {
        "inner timed out and reaped; descendant still live"
    };
    assert!(
        result.stdout.diagnostic().contains(marker),
        "{}",
        result.diagnostic()
    );
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        // SAFETY: file is open and only this fixture uses the unique lease path.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
        assert!(
            Instant::now() < until,
            "descendant retained lease after group cleanup\n{}",
            result.diagnostic()
        );
        thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "R25 {scenario}: group_stop=ok direct_exit={expected_status} outer_eof=true descendant_lease=released elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

#[test]
fn resume_and_history_t05_t15() {
    run_scenario("test_resume_and_history_after_restart");
}

#[test]
fn resume_timeout_is_not_retriable_t07_t15() {
    run_scenario("test_resume_timeout_invalidates_parent");
}

#[test]
fn offline_confirmed_recovery_t07_t12() {
    run_scenario("test_offline_confirmed_recovery");
}

#[test]
fn recovery_rejections_preserve_db_r37() {
    run_scenario("test_recovery_rejections_preserve_db");
}

#[test]
fn recovery_audit_rollback_and_individual_release_r37() {
    run_scenario("test_recovery_audit_rollback_and_individual_release");
}

#[test]
fn mock_turn_identity_after_restart_r32() {
    run_scenario("test_mock_turn_identity_after_restart");
}

#[test]
fn all_tool_annotations_r33() {
    run_scenario("test_all_tool_annotations");
}
