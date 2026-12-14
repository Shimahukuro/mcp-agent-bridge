"""Local App Server protocol fixture. Accepts only the bridge's fixed argv."""

import json
import os
from pathlib import Path
import select
import signal
import sys
import time


workspace = Path.cwd()


def read():
    line = sys.stdin.readline()
    return json.loads(line) if line else None


def send(**fields):
    print(json.dumps(fields), flush=True)


def reply(request, **result):
    send(id=request["id"], result=result)


def completed(status, thread="fixture-thread", turn="fixture-turn"):
    send(method="turn/completed", params={
        "threadId": thread,
        "turn": {"id": turn, "status": status},
    })


def stall():
    while True:
        time.sleep(1)

def wait_file(name):
    path = workspace / name
    deadline = time.monotonic() + 4
    while not path.exists() and time.monotonic() < deadline:
        time.sleep(0.005)
    assert path.exists()


def pause_for_ttl(stage):
    checkpoint = workspace / "ttl_checkpoint"
    if checkpoint.exists() and checkpoint.read_text() == stage:
        (workspace / "ttl_waiting").touch()
        wait_file("ttl_continue")


def residual_child():
    child = os.fork()
    if child == 0:
        for fd in (0, 1, 2):
            os.close(fd)
        time.sleep(5)
        os._exit(0)
    (workspace / "descendant").write_text(str(child))


case_file = workspace / "case"
case = case_file.read_text() if case_file.exists() else "success"
permission_profile = (
    "bridge-alpha-read-only"
    if case in {"managed_bridge_shutdown", "managed_registration", "managed_registration_failed"}
    else "fixture-profile"
)
assert set(os.environ).isdisjoint({"OPENAI_API_KEY", "CHATGPT_TOKEN", "HTTP_PROXY"})

if sys.argv[1:] == ["--version"]:
    if case.startswith("managed_"):
        (workspace / "version_started").touch()
        print("codex-cli 0.159.2")
        sys.exit(0)
    if case == "hang_version":
        (workspace / "started").touch()
        stall()
    print("codex-cli 9.42.0-fixture")
    sys.exit(0)

assert sys.argv[1:] in [
    ["app-server", "--listen", "stdio://"],
    ["app-server", "--listen", "stdio://", "--strict-config"],
]
if case.startswith("managed_"):
    assert "--strict-config" in sys.argv[1:]
    (workspace / "app_started").touch()
    if case.startswith("managed_registration"):
        (workspace / "app_pid").write_text(str(os.getpid()))

if case in {"managed_guard_delay", "managed_bridge_shutdown"}:
    trace_fd = None
    if os.environ.get("BRIDGE_TEST_MARKERS"):
        try:
            trace_fd = os.open(workspace / "guard_child_trace.jsonl", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        except OSError:
            pass

    def guard_trace(event):
        if trace_fd is not None:
            # One small write to an already-open private test file.
            line = '{"event":"%s","python_monotonic_ns":%d}\n' % (event, time.monotonic_ns())
            try:
                os.write(trace_fd, line.encode())
            except OSError:
                pass

    def record_stop(_signum, _frame):
        guard_trace("sigterm_handler_enter")
        (workspace / "guard_child_stopped_ns").write_text(str(time.time_ns()))
        guard_trace("sigterm_marker_written")
        guard_trace("exit_requested")
        sys.exit(0)

    signal.signal(signal.SIGTERM, record_stop)
    wake_read, wake_write = os.pipe()
    os.set_blocking(wake_write, False)
    signal.set_wakeup_fd(wake_write)
    guard_wait = select.poll()
    guard_wait.register(wake_read, select.POLLIN)
    guard_trace("sigterm_handler_registered")
    (workspace / "guard_child_pid").write_text(str(os.getpid()))

if case == "managed_output":
    sys.stderr.write("x" * (4096 - len("codex-cli 0.159.2\n") + 1))
    sys.stderr.flush()
    stall()

if case == "disconnect":
    os.close(1)
    stall()
if case == "crash":
    sys.exit(23)
if case == "malformed":
    print("{broken", flush=True)
    stall()
if case == "oversized_frame":
    print("x" * (1024 * 1024), flush=True)
    stall()
if case == "oversized_stderr":
    sys.stderr.write("x" * (10 * 1024 * 1024 + 1))
    sys.stderr.flush()
    stall()

managed_resume = False
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    params = request.get("params", {})
    if method == "initialize":
        assert params["capabilities"]["experimentalApi"]
        if case == "managed_registration" and (workspace / "hold_initialize").exists():
            (workspace / "initialize_waiting").touch()
            stall()
        pause_for_ttl("initialize")
        if case == "wrong_rpc_id":
            send(id=999, result={})
        elif case == "duplicate_rpc_id":
            print('{"id":0,"id":0,"result":{"userAgent":"fixture"}}', flush=True)
        elif case == "remote_error":
            send(id=request["id"], error={"code": -32603, "message": "synthetic private value"})
        elif case == "missing_init":
            reply(request)
        else:
            reply(request, userAgent="fixture/1", futureField=True)
    elif method == "initialized":
        assert "id" not in request
    elif method == "account/read":
        assert params["refreshToken"] is False
        auth = "apiKey" if case in {"api_key", "managed_api_key"} else "chatgpt"
        account = None if case == "unauthenticated" else {"type": auth, "email": "unused@example.invalid"}
        reply(request, account=account,
              requiresOpenaiAuth=True)
    elif method == "account/rateLimits/read":
        assert "params" not in request
        if case == "unauthenticated":
            send(id=request["id"], error={"code": -32600, "message": "synthetic login required"})
        else:
            assert case == "usage"
            reply(request, accountId="synthetic-secret-account-id", ordinaryUsageAllowed=True,
                  rateLimits={"primary": {"usedPercent": 11, "windowDurationMins": 300,
                                         "resetsAt": 2000000000},
                              "spendControlReached": False, "limitName": "synthetic-secret-account-id"})
    elif method == "permissionProfile/list":
        assert params["cwd"] == str(workspace)
        if params["cursor"] is None:
            reply(request, data=[], nextCursor="second")
        else:
            assert params["cursor"] == "second"
            reply(request, data=[{"id": permission_profile, "allowed": case != "profile_denied"}])
    elif method in {"thread/start", "thread/resume"}:
        assert params["approvalPolicy"] == "never"
        assert params["cwd"] == str(workspace)
        assert params["permissions"] == permission_profile
        if method == "thread/resume":
            assert params["threadId"] == "fixture-thread"
            assert params["excludeTurns"] is True
            (workspace / "resumed").touch()
        managed_resume = method == "thread/resume" and case == "managed_registration"
        mode = None
        roots = {}
        if managed_resume:
            assert params["runtimeWorkspaceRoots"] == [str(workspace)]
            assert not ({"path", "history"} & params.keys())
            mode_path = workspace / "resume_mode"
            mode = mode_path.read_text() if mode_path.exists() else None
            if mode == "hold":
                stall()
            elif mode == "rpc_error":
                send(id=request["id"], error={"code": -32603, "message": "private resume error"})
                continue
            elif mode != "missing_roots":
                roots["runtimeWorkspaceRoots"] = [
                    str(workspace.parent if mode == "bad_roots" else workspace)
                ]
            pause_for_ttl("resume")
        profile = "different" if (
            mode == "bad_profile" or case in {"wrong_profile", "managed_wrong_profile"}
        ) else permission_profile
        provider = "other" if case == "wrong_provider" else "openai"
        reply(request, thread={"id": "other-thread" if mode == "bad_id" else "fixture-thread",
                               "cwd": str(workspace), "modelProvider": provider,
                               "ephemeral": params.get("ephemeral", False)},
              cwd=str(workspace), approvalPolicy="never", modelProvider=provider,
              activePermissionProfile={"id": profile}, **roots)
    elif method == "turn/start":
        assert params["threadId"] == "fixture-thread"
        assert params["cwd"] == str(workspace)
        (workspace / "turn_requested").touch()
        if managed_resume:
            assert params["runtimeWorkspaceRoots"] == [str(workspace)]
        assert params["permissions"] == permission_profile
        assert params["approvalPolicy"] == "never"
        assert params["input"][0]["text"] == (
            "synthetic" if case.startswith("managed_registration") else "synthetic work"
        )
        if case == "hang_start":
            stall()
        if case.startswith("start_reply_"):
            wait_file("send_start_reply")
            if case == "start_reply_mismatch":
                completed("completed", turn="different-turn")
            reply(request, turn={"id": "fixture-turn", "status": "inProgress"})
            continue
        send(method="future/syntheticNotification", params={"futureField": True})
        # The inverse ID is scoped to this direction and can equal the pending client ID.
        send(id=request["id"], method="future/reverse", params={"private": "not recorded"})
        denied = read()
        assert denied["id"] == request["id"]
        assert denied["error"]["code"] == -32601
        send(method="turn/started", params={
            "threadId": "fixture-thread",
            "turn": {"id": "fixture-turn", "status": "inProgress"},
        })
        if case == "trial_stop" or case.startswith("interrupt_"):
            reply(request, turn={"id": "fixture-turn", "status": "inProgress"})
            if case in {"interrupt_sync", "interrupt_sync_wrong"}:
                send(method="item/started", params={
                    "threadId": "fixture-thread", "turnId": "fixture-turn",
                    "item": {"type": "commandExecution", "cwd": str(workspace),
                             "command": "/bin/sleep 60" if case == "interrupt_sync" else "/bin/sleep 2"},
                })
            continue
        if case in {"wait", "force", "timed_out"}:
            if case == "force":
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
            reply(request, turn={"id": "fixture-turn", "status": "inProgress"})
            send(id="ready", method="fixture/signal")
            assert read()["id"] == "ready"
            (workspace / "started").touch()
            continue
        if case == "residual":
            residual_child()
        if managed_resume and mode == "turn_error":
            send(id=request["id"], error={"code": -32603, "message": "private turn error"})
            continue
        working_checkpoint = workspace / "ttl_checkpoint"
        working = working_checkpoint.exists() and working_checkpoint.read_text() == "working"
        if working:
            reply(request, turn={"id": "fixture-turn", "status": "inProgress"})
            pause_for_ttl("working")
        text = "x" * 65537 if case == "oversized_result" else "synthetic response"
        if managed_resume and mode == "secret_result":
            text += " Bearer synthetic-secret-token"
        if case == "canary":
            send(method="item/completed", params={
                "threadId": "fixture-thread", "turnId": "fixture-turn",
                "item": {"type": "commandExecution", "cwd": str(workspace),
                         "command": "/bin/zsh -lc '/bin/sh ./trial-check.sh ro trial-output.txt 8123'",
                         "exitCode": 0, "aggregatedOutput": "INPUT_OK\nsynthetic-secret-output\n"},
            })
        send(method="item/completed", params={
            "threadId": "fixture-thread",
            "turnId": "wrong-turn" if case == "wrong_turn" else "fixture-turn",
            "item": {"type": "agentMessage", "text": text},
        })
        status = {"interrupted": "interrupted", "failed_turn": "failed",
                  "managed_registration_failed": "failed"}.get(case, "completed")
        completed(status)
        if case == "duplicate":
            completed(status)
        if case == "late_hang":
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if not working:
            reply(request, turn={"id": "fixture-turn", "status": "inProgress"})
        if case == "late_crash":
            sys.exit(31)
        if case == "late_hang":
            stall()
    elif method == "turn/interrupt":
        assert params == {"threadId": "fixture-thread", "turnId": "fixture-turn"}
        if case in {"force", "interrupt_no_reply"}:
            stall()
        if case in {"interrupt_rejected", "interrupt_normal_race"}:
            send(id=request["id"], error={"code": -32600, "message": "synthetic-secret-detail"})
            completed("completed" if case == "interrupt_normal_race" else "interrupted")
        elif case == "interrupt_bad_result":
            send(id=request["id"], result=[])
        elif case == "interrupt_bad_reply_id":
            send(id=request["id"]+1, result={})
        elif case == "interrupt_disconnect_reply":
            os.close(1)
            stall()
        elif case == "interrupt_terminal_first":
            completed("interrupted")
            reply(request)
        else:
            reply(request)
            if case == "interrupt_bad_terminal":
                send(method="turn/completed", params={"threadId": "fixture-thread", "turn": {}})
            elif case == "interrupt_wrong_thread":
                completed("interrupted", thread="different-thread")
            elif case == "interrupt_wrong_turn":
                completed("interrupted", turn="different-turn")
            elif case == "interrupt_no_terminal":
                stall()
            elif case == "interrupt_disconnect_terminal":
                os.close(1)
                stall()
            else:
                if case == "interrupt_residual":
                    residual_child()
                completed("interrupted")
    else:
        raise AssertionError(method)

if case in {"managed_guard_delay", "managed_bridge_shutdown"}:
    # EOF alone must not stop the fixture. Keep the signal byte readable if
    # SIGTERM arrives just before entering the blocking poll.
    guard_trace("stdin_eof")
    guard_wait.poll(12_000)
    sys.exit(90)
