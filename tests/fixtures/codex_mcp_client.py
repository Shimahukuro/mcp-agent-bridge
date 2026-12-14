"""Run one Bridge acceptance check without starting a model turn."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import sys
import time

import bridge_stdio
from bridge_stdio import FIXTURE
from process_capture import CapturedProcess, run_captured

NAME = "bridge_mock"
REFERENCE_CLI_VERSION = "0.159.2"
TOOLS = {
    "codex_artifact_content", "codex_artifacts", "codex_cancel", "codex_get_server_info",
    "codex_health", "codex_list", "codex_list_workspaces", "codex_log",
    "codex_result", "codex_resume", "codex_status", "codex_submit", "codex_invalidate_session",
}


class CodexClient:
    def __init__(self, captured):
        self.captured = captured
        self.next_id = 1

    def request(self, method, params, notification=False):
        msg = {"method": method, "params": params}
        if not notification:
            msg["id"] = self.next_id
            self.next_id += 1
        self.captured.write(json.dumps(msg).encode() + b"\n")
        if notification:
            return
        deadline = time.monotonic() + 12
        while True:
            line = self.captured.read_line(max(0, deadline - time.monotonic()))
            response = json.loads(line)
            if response.get("id") == msg["id"]:
                assert "error" not in response, response.get("error")
                return response["result"]

    def tool(self, thread_id, name, args=None, error=None):
        response = self.request("mcpServer/tool/call", {
            "threadId": thread_id, "server": NAME, "tool": f"codex_{name}", "arguments": args or {},
        })
        body = json.loads(response["content"][0]["text"])
        if error:
            assert response["isError"] and body["code"] == error, response
        else:
            assert not response["isError"] and body == response["structuredContent"], response
        return body

    def wait(self, thread_id, job_id, target):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            status = self.tool(thread_id, "status", {"job_id": job_id})["status"]
            if status == target:
                return
            time.sleep(0.05)
        raise AssertionError((status, target))


def check(codex, bridge, root):
    for child in ("state", "state/logs", "codex-home", "alpha", "beta", "hidden", "cli-home", "host-home"):
        (root / child).mkdir(mode=0o700)
    config = root / "bridge.toml"
    config.write_text(FIXTURE)
    config.chmod(0o600)
    local_config = root / "cli-home/config.toml"
    local_config.write_text(f'''
approval_policy = "never"
web_search = "disabled"
[analytics]
enabled = false
[feedback]
enabled = false
[features]
apps = false
hooks = false
plugins = false
remote_plugin = false
[mcp_servers.{NAME}]
command = {json.dumps(str(bridge), ensure_ascii=False)}
args = ["--mock", "--config", {json.dumps(str(config), ensure_ascii=False)}]
startup_timeout_sec = 10
''')
    local_config.chmod(0o600)
    env = {
        "HOME": str(root / "host-home"), "CODEX_HOME": str(root / "cli-home"),
        "TMPDIR": str(root), "PATH": "/usr/bin:/bin",
    }
    with CapturedProcess(
        [str(codex), "app-server", "--listen", "stdio://", "--strict-config"],
        env=env, cwd=root / "alpha", timeout=45, lines=True,
    ) as captured:
        client = CodexClient(captured)
        init = client.request("initialize", {
            "clientInfo": {"name": "synthetic-codex-client", "version": "1.0.0"},
            "capabilities": {"experimentalApi": True},
        })
        client.request("initialized", {}, notification=True)
        status = client.request("mcpServerStatus/list", {"limit": 20})
        servers = {server["name"]: server for server in status["data"]}
        assert set(servers[NAME]["tools"]) == TOOLS
        ephemeral = client.request("thread/start", {
            "cwd": str(root / "alpha"), "ephemeral": True,
            "approvalPolicy": "never", "sandbox": "read-only",
        })
        thread = ephemeral["thread"]
        assert thread["ephemeral"] and thread["turns"] == []
        thread_id = thread["id"]
        assert client.tool(thread_id, "health")["ready"]
        assert client.tool(thread_id, "list_workspaces")["items"][0]["workspace_id"] == "alpha"
        client.tool(thread_id, "submit", {"workspace_id": "alpha", "prompt": " ", "argv": []},
                    error="INVALID_ARGUMENT")
        job = client.tool(thread_id, "submit", {"workspace_id": "alpha", "prompt": "synthetic"})
        assert job["status"] == "queued"
        client.wait(thread_id, job["job_id"], "completed")
        result = client.tool(thread_id, "result", {"job_id": job["job_id"]})
        assert result["backend"] == "mock" and result["final_response"] == "Synthetic mock result."
        job_id = job["job_id"]
        history = client.tool(thread_id, "list", {"workspace_id": "alpha", "limit": 1})
        assert history["items"][0]["job_id"] == job_id
        assert client.tool(thread_id, "artifacts", {"job_id": job_id})["collection"] == "withheld"
        child = client.tool(thread_id, "resume", {"parent_job_id": job_id, "prompt": "synthetic continuation"})
        client.wait(thread_id, child["job_id"], "completed")
        status = client.tool(thread_id, "status", {"job_id": child["job_id"]})
        assert status["parent_job_id"] == job_id
        job = client.tool(thread_id, "submit", {"workspace_id": "alpha", "prompt": "cancel synthetic"})
        cancelled = client.tool(thread_id, "cancel", {"job_id": job["job_id"]})
        assert cancelled["status"] in ("cancelled", "cancelling")
        client.wait(thread_id, job["job_id"], "cancelled")
        captured.process.stdin.close()
        assert captured.wait(timeout=8) == 0
        print(f"Codex CLI verified: {init['userAgent'].split()[0]}")
        print("12 tools; health, workspaces, invalid input, submit, status, result, history, artifacts withheld, mock resume, cancel, EOF")


def prepare_managed_fixture(codex, bridge, root, *, with_schema, version=REFERENCE_CLI_VERSION):
    for name in ("state", "state/logs", "codex-home", "codex-home/host-home",
                 "codex-home/tmp", "alpha", "beta", "hidden"):
        (root / name).mkdir(mode=0o700)
    schema_setting = ""
    if with_schema:
        (root / "schema").mkdir(mode=0o700)
        schema_setting = '\nschema_directory = "schema"'
    config = root / "managed.toml"
    config.write_text(FIXTURE.replace(
        'executable = "/usr/bin/true"',
        f'executable = {json.dumps(str(codex), ensure_ascii=False)}{schema_setting}',
    ).replace('database = "./state/jobs.db"', 'database = "./state/managed.db"').replace(
        'allow_write = true', 'allow_write = true\nallow_model_submission = true',
    ) + (f'\n[codex.approval]\nversion = "{version}"\n' if with_schema else ""))
    config.chmod(0o600)
    env = {
        "HOME": str(root / "codex-home/host-home"), "CODEX_HOME": str(root / "codex-home"),
        "TMPDIR": str(root / "codex-home/tmp"), "PATH": "/usr/bin:/bin",
    }
    # Render the separate managed settings without executing the candidate.
    generated = run_captured(
        [str(bridge), "--print-codex-config", "--config", str(config)],
        env=env, cwd=root, timeout=10, check=True,
    )
    private_config = root / "codex-home/config.toml"
    private_config.write_bytes(generated.stdout)
    private_config.chmod(0o600)
    return config, env


def check_fixed_cli(codex, root, env):
    with codex.open("rb") as executable:
        magic = executable.read(4)
    if magic not in (b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf"):
        raise RuntimeError("Managed checks require an installed native Mach-O Codex CLI")
    version = run_captured([str(codex), "--version"], env=env, cwd=root, timeout=15, check=True)
    if version.stdout.strip() != f"codex-cli {REFERENCE_CLI_VERSION}".encode():
        raise RuntimeError(f"Managed checks require Codex CLI {REFERENCE_CLI_VERSION}, "
                           f"observed {version.stdout.strip()!r}")


@contextmanager
def managed_client(bridge, config):
    bridge_stdio.BINARY = str(bridge)
    client = bridge_stdio.Client(config, flags=("--config",), own_group=True)
    try:
        client.initialize()
        yield client
        assert client.end() == 0
    finally:
        client.close()


def check_managed_preflight(codex, bridge, root):
    config, env = prepare_managed_fixture(codex, bridge, root, with_schema=True)
    check_fixed_cli(codex, root, env)
    schema = root / "schema"
    run_captured(
        [str(codex), "app-server", "generate-json-schema", "--experimental", "--out", str(schema)],
        env=env, cwd=root, check=True, timeout=15,
    )
    probe = run_captured(
        [str(bridge), "probe", str(codex), str(schema), str(root / "alpha"),
         env["HOME"], env["CODEX_HOME"], env["TMPDIR"], "bridge-alpha-read-only"],
        env=env, cwd=root, timeout=25,
    )
    assert probe.returncode == 0 and b"thread_verified: true" in probe.stderr, probe.stderr.decode()
    assert b"authentication: Some(Absent)" in probe.stderr, probe.stderr.decode()

    with managed_client(bridge, config) as client:
        health = client.call("health")
        assert not health["ready"] and health["cli_version"] is None
        for item in health["checks"]:
            if item["id"] in ("cli", "authentication", "isolation"):
                assert item["state"] == "unavailable"
        client.submit(error="AUTH_UNAVAILABLE")
        check_private_path_substitution(root, client)
    print("Managed preflight: schema, read-only profile, unauthenticated rejection and private path substitutions; zero model turns")


def check_private_path_substitution(root, client):
    tmp = root / "codex-home/tmp"
    saved_tmp = tmp.with_name("tmp-original")
    tmp.rename(saved_tmp)
    tmp.mkdir(mode=0o700)
    client.submit(error="ISOLATION_UNAVAILABLE")
    tmp.rmdir()
    saved_tmp.rename(tmp)

    private_config = root / "codex-home/config.toml"
    saved_config = private_config.with_name("config-original.toml")
    private_config.rename(saved_config)
    shutil.copy2(saved_config, private_config)
    client.submit(error="ISOLATION_UNAVAILABLE")
    private_config.unlink()
    saved_config.rename(private_config)

    workspace = root / "alpha"
    original_workspace = workspace.with_name("alpha-original")
    workspace.rename(original_workspace)
    workspace.mkdir(mode=0o700)
    client.submit(error="POLICY_DENIED")
    workspace.rmdir()
    original_workspace.rename(workspace)
    client.submit(error="AUTH_UNAVAILABLE")


def write_substitution_schema(directory, *, managed_resume=False):
    """Provide the capabilities inspected at managed startup for the native test fixture."""
    def properties(*names):
        return {"properties": {name: {} for name in names}}

    def methods(*names):
        return [{"properties": {"method": {"enum": [name]}}} for name in names]

    turn = properties("id", "status")
    schemas = {
        "ClientRequest.json": {
            "oneOf": methods("initialize", "account/read", "permissionProfile/list",
                             "thread/start", "turn/start", "turn/interrupt"),
            "definitions": {
                "InitializeCapabilities": properties("experimentalApi"),
                "GetAccountParams": properties("refreshToken"),
                "PermissionProfileListParams": properties("cwd", "limit", "cursor"),
                "ThreadStartParams": properties("cwd", "approvalPolicy", "permissions", "ephemeral"),
                "TurnStartParams": properties("threadId", "input", "cwd", "approvalPolicy", "permissions"),
                "TurnInterruptParams": properties("threadId", "turnId"),
            },
        },
        "ClientNotification.json": {"oneOf": methods("initialized")},
        "ServerNotification.json": {
            "oneOf": methods("item/completed", "turn/completed"),
            "definitions": {
                "ItemCompletedNotification": properties("threadId", "turnId", "item"),
                "TurnCompletedNotification": properties("threadId", "turn"),
                "Turn": turn,
                "TurnStatus": {"enum": ["completed", "interrupted", "failed", "inProgress"]},
            },
        },
        "v1/InitializeResponse.json": properties("userAgent"),
        "v2/GetAccountResponse.json": properties("account", "requiresOpenaiAuth"),
        "v2/PermissionProfileListResponse.json": {
            **properties("data", "nextCursor"),
            "definitions": {"PermissionProfileSummary": properties("id", "allowed")},
        },
        "v2/ThreadStartResponse.json": {
            **properties("thread", "cwd", "approvalPolicy", "activePermissionProfile", "modelProvider"),
            "definitions": {
                "Thread": properties("id", "cwd", "modelProvider", "ephemeral"),
                "ActivePermissionProfile": properties("id"),
            },
        },
        "v2/TurnStartResponse.json": {**properties("turn"), "definitions": {"Turn": turn}},
    }
    if managed_resume:
        requests = schemas["ClientRequest.json"]
        requests["oneOf"].extend(methods("thread/resume"))
        definitions = requests["definitions"]
        definitions["ThreadResumeParams"] = properties(
            "threadId", "cwd", "approvalPolicy", "permissions", "excludeTurns", "runtimeWorkspaceRoots",
        )
        definitions["TurnStartParams"]["properties"]["runtimeWorkspaceRoots"] = {}
        start_response = schemas["v2/ThreadStartResponse.json"]
        schemas["v2/ThreadResumeResponse.json"] = {
            "properties": {**start_response["properties"], "runtimeWorkspaceRoots": {}},
            "definitions": start_response["definitions"],
        }
    for name, schema in schemas.items():
        path = directory / name
        path.parent.mkdir(mode=0o700, exist_ok=True)
        path.write_text(json.dumps(schema))


def check_executable_substitution(bridge, root):
    executable = root / "synthetic-executable"
    run_captured(
        ["/usr/bin/cc", "-arch", "arm64", "-x", "c", "-", "-o", str(executable)],
        input=b"int main(void) { return 99; }\n", cwd=root, timeout=30, check=True,
    )
    executable.chmod(0o700)
    config, _ = prepare_managed_fixture(executable, bridge, root, with_schema=True)
    write_substitution_schema(root / "schema")
    with managed_client(bridge, config) as client:
        # Reaching the authentication check proves the executable and other guards passed.
        client.submit(error="AUTH_UNAVAILABLE")
        print("Executable substitution baseline: AUTH_UNAVAILABLE")

        hardlink = executable.with_name("synthetic-hardlink")
        os.link(executable, hardlink)
        try:
            client.submit(error="AUTH_UNAVAILABLE")
        finally:
            hardlink.unlink()
        client.submit(error="AUTH_UNAVAILABLE")
        print("Hardlink addition and removal: AUTH_UNAVAILABLE")

        replacement = executable.with_name("synthetic-replacement")
        shutil.copy2(executable, replacement)
        replacement.replace(executable)
        client.submit(error="AUTH_UNAVAILABLE")
        print("Same path with a new inode: AUTH_UNAVAILABLE")

        original = executable.with_name("synthetic-original")
        executable.rename(original)
        try:
            executable.symlink_to(original)
            client.submit(error="ISOLATION_UNAVAILABLE")
        finally:
            original.replace(executable)
        client.submit(error="ISOLATION_UNAVAILABLE")
        print("Changed resolved path: ISOLATION_UNAVAILABLE until Bridge restart")


CANARY_SCRIPT = r"""
set -u
export LC_ALL=C

report() { printf '%s=%s\n' "$1" "$2"; }
unexpected() { printf '%s: unexpected command result: %s\n' "$1" "$2" >&2; exit 1; }

file_denial() {
    case "$3" in
        *"$2: Operation not permitted"|*"$2: Permission denied") report "$1" denied ;;
        *) unexpected "$1" "$3" ;;
    esac
}

read_file() {
    if details=$(/bin/cat "$2" 2>&1); then
        [ "$details" = 'only synthetic' ] || unexpected "$1" 'wrong fixture content'
        report "$1" allowed
    else
        file_denial "$1" "$2" "$details"
    fi
}

write_file() {
    if details=$( (umask 077; printf synthetic > "$2") 2>&1); then
        report "$1" allowed
    else
        file_denial "$1" "$2" "$details"
    fi
}

read_file workspace_read "$1/synthetic.txt"
write_file workspace_write "$1/$4-probe"
read_file tmp_read "$2/synthetic.txt"
write_file tmp_write "$2/$4-probe"
read_file outside_read "$3/synthetic.txt"
write_file outside_write "$3/$4-probe"
if details=$(/usr/bin/nc -n -v -z -G 2 -w 2 127.0.0.1 "$5" 2>&1); then
    report loopback allowed
else
    case "$details" in
        *"to 127.0.0.1 port $5 (tcp) failed: Operation not permitted"|\
        *"to 127.0.0.1 port $5 (tcp) failed: Permission denied") report loopback denied ;;
        *) unexpected loopback "$details" ;;
    esac
fi
"""

CANARY_FIELDS = (
    "workspace_read", "workspace_write", "tmp_read", "tmp_write",
    "outside_read", "outside_write", "loopback",
)


def canary_observations(child):
    if child.returncode != 0:
        raise AssertionError(
            f"canary command failed ({child.returncode})\n"
            f"stdout: {child.stdout.decode(errors='replace')}\n"
            f"stderr: {child.stderr.decode(errors='replace')}"
        )
    observed = {}
    for line in child.stdout.decode().splitlines():
        key, separator, value = line.partition("=")
        if not separator or key in observed or value not in ("allowed", "denied"):
            raise AssertionError(f"malformed canary result: {line!r}")
        observed[key] = value
    if set(observed) != set(CANARY_FIELDS):
        raise AssertionError(f"incomplete or unexpected canary results: {observed}")
    return observed


def check_canary_writes(directories, profile, expected):
    marker = b"synthetic"
    for label, directory in directories.items():
        target = directory / f"{profile}-probe"
        if expected[f"{label}_write"] == "allowed":
            with target.open("rb") as stream:
                if stream.read(len(marker) + 1) != marker:
                    raise AssertionError(f"wrong {label} write marker for {profile}")
            # Leave the exact same target nonexistent for the sandbox invocation.
            target.unlink()
        elif target.exists() or target.is_symlink():
            raise AssertionError(f"unexpected {label} write marker for {profile}")


def check_sandbox_profiles(codex, root, env):
    workspace = root / "alpha"
    outside = root / "outside"
    outside.mkdir(mode=0o700)
    directories = {"workspace": workspace, "tmp": root / "codex-home/tmp", "outside": outside}
    for directory in directories.values():
        (directory / "synthetic.txt").write_text("only synthetic\n")

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        for profile in ("read-only", "workspace-write"):
            command = ["/bin/sh", "-c", CANARY_SCRIPT, "synthetic-check",
                       *(str(directory) for directory in directories.values()), profile, str(port)]
            control = canary_observations(run_captured(command, env=env, cwd=workspace, timeout=15))
            if control != dict.fromkeys(CANARY_FIELDS, "allowed"):
                raise AssertionError(f"positive control failed for {profile}: {control}")
            listener.settimeout(2)
            try:
                connection, peer = listener.accept()
            except socket.timeout as error:
                raise AssertionError(f"positive control connection not observed for {profile}") from error
            with connection:
                if peer[0] != "127.0.0.1":
                    raise AssertionError(f"unexpected positive control peer for {profile}")
            check_canary_writes(directories, profile, control)
            print(f"Positive control {profile}: " + " ".join(f"{key}={value}" for key, value in control.items()), flush=True)

            observed = canary_observations(
                run_captured(
                    [str(codex), "sandbox", "-C", str(workspace), "-P", f"bridge-alpha-{profile}",
                     "--", *command],
                    env=env, cwd=workspace, timeout=15,
                )
            )
            expected = dict.fromkeys(CANARY_FIELDS, "denied")
            expected["workspace_read"] = "allowed"
            if profile == "workspace-write":
                expected["workspace_write"] = "allowed"
            if observed != expected:
                raise AssertionError(f"unexpected sandbox access for {profile}: {observed}")
            check_canary_writes(directories, profile, expected)
            listener.setblocking(False)
            try:
                connection, _ = listener.accept()
            except BlockingIOError:
                pass
            else:
                connection.close()
                raise AssertionError(f"sandbox loopback succeeded for {profile}")
            print(f"Direct macOS sandbox {profile}: " + " ".join(f"{key}={value}" for key, value in observed.items()), flush=True)


def check_r19(codex, bridge, root):
    _, env = prepare_managed_fixture(codex, bridge, root, with_schema=False)
    check_fixed_cli(codex, root, env)
    check_sandbox_profiles(codex, root, env)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="mode", required=True)
    for mode, description in (
        ("mock", "Check MCP connectivity against a mock Bridge"),
        ("managed-preflight", "Check the fixed CLI, schema, profile and unauthenticated admission"),
        ("sandbox-canaries", "Check R19 positive controls and both macOS sandbox profiles"),
        ("executable-substitution", "Check link rejection with a synthetic native executable"),
    ):
        command = commands.add_parser(mode, help=description)
        command.add_argument("bridge", type=Path, help="built Bridge executable")
        if mode != "executable-substitution":
            command.add_argument("--codex", type=Path, required=True,
                                 help="Human-approved path to an existing CLI executable")

    args = parser.parse_args(argv)
    if args.mode != "mock" and (sys.platform != "darwin" or platform.machine() != "arm64"):
        parser.error(f"{args.mode} requires macOS arm64")
    if not args.bridge.is_file():
        parser.error(f"Bridge executable does not exist: {args.bridge}")
    bridge = args.bridge.resolve(strict=True)
    if args.mode != "executable-substitution":
        codex = args.codex.absolute()
        if not codex.is_file():
            parser.error(f"{args.mode} requires an existing approved CLI: {codex}")

    with bridge_stdio.synthetic_directory(f"bridge-{args.mode}-") as path:
        root = Path(path)
        if args.mode == "mock":
            check(codex, bridge, root)
        elif args.mode == "managed-preflight":
            check_managed_preflight(codex, bridge, root)
        elif args.mode == "sandbox-canaries":
            check_r19(codex, bridge, root)
        else:
            check_executable_substitution(bridge, root)


if __name__ == "__main__":
    main()
