"""Drive the installed stdio executable with synthetic requests and a private temporary DB."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import signal
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import unittest
import uuid

from process_capture import CapturedProcess, run_captured

BINARY = None
FIXTURE = """schema_version = 1

[codex]
executable = "/usr/bin/true"
home = "./codex-home"

[jobs]
max_queued = 3
default_timeout_seconds = 10
queue_timeout_seconds = 5
max_prompt_bytes = 128

[storage]
database = "./state/jobs.db"
log_directory = "./state/logs"
max_bytes = 67108864

[workspaces.alpha]
path = "./alpha"
allow_write = true

[workspaces.alpha.release]
result_text = true
logs = "summary"

[workspaces.beta]
path = "./beta"

[workspaces.hidden]
path = "./hidden"
allow_read = false
"""


class Client:
    metadata = {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "bridge-fixture", "version": "1"},
    }

    def __init__(self, config, flags=("--mock", "--config"), cwd="/", own_group=False):
        self.captured = CapturedProcess(
            [BINARY, *flags, str(config)], timeout=55, cwd=cwd, own_group=own_group, lines=True,
        )
        self.process = self.captured.process
        self.next_id = 1
        self.inline = False

    def stop_reading(self):
        self.captured.stop_reading_stdout()

    def close_response_pipe(self):
        self.stop_reading()
        self.process.stdout.close()

    def close(self):
        self.captured.close()

    def write(self, packet):
        self.captured.write(json.dumps(packet).encode() + b"\n")

    def receive(self):
        response = json.loads(self.captured.read_line(timeout=7))
        assert response["jsonrpc"] == "2.0", response
        return response

    def rpc(self, method, params=None):
        request_id = self.next_id
        self.next_id += 1
        packet = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if self.inline:
            params = {**(params or {}), "_meta": self.metadata}
        if params is not None:
            packet["params"] = params
        self.write(packet)
        response = self.receive()
        assert response["id"] == request_id, response
        return response

    def initialize(self, revision="2025-11-25"):
        response = self.rpc("initialize", {
            "protocolVersion": revision, "capabilities": {},
            "clientInfo": {"name": "bridge-fixture", "version": "1"},
        })
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return response["result"]

    def call(self, name, args=None, error=None):
        params = {"name": f"codex_{name}"}
        if args is not None:
            params["arguments"] = args
        result = self.rpc("tools/call", params)["result"]
        text = json.loads(result["content"][0]["text"])
        if error:
            assert result["isError"] and "structuredContent" not in result, result
            assert text["code"] == error, text
        else:
            assert not result.get("isError") and result["structuredContent"] == text, result
        return text

    def submit(self, workspace="alpha", prompt="synthetic prompt", error=None, **fields):
        return self.call("submit", {"workspace_id": workspace, "prompt": prompt, **fields}, error)

    def wait(self, job_id, states):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            status = self.call("status", {"job_id": job_id})
            if status["status"] in states:
                return status
            time.sleep(0.025)
        raise AssertionError((job_id, status, states))

    def end(self):
        self.process.stdin.close()
        return self.captured.wait(timeout=7)


class EvidencePreservationError(RuntimeError):
    pass


def preserve_fixture(root, evidence):
    staging = None
    try:
        staging = Path(tempfile.mkdtemp(dir=evidence, prefix=f".{root.name}.partial-"))
        candidates = [(root / name, False) for name in ("config.toml", "bridge.toml", "managed.toml")]
        for directory in (root / "state", root / "codex-home"):
            try:
                mode = directory.lstat().st_mode
            except FileNotFoundError:
                continue
            if not stat.S_ISDIR(mode):
                raise OSError(f"unexpected synthetic fixture directory: {directory.name}")
            if directory.name == "state":
                candidates.extend((entry, True) for entry in directory.iterdir() if ".db" in entry.name)
            else:
                candidates.append((directory / "config.toml", False))
        for source, discovered in candidates:
            try:
                mode = source.lstat().st_mode
            except FileNotFoundError:
                if discovered:
                    raise
                continue
            if not stat.S_ISREG(mode):
                raise OSError(f"unexpected synthetic fixture file: {source.name}")
            saved = staging / source.relative_to(root)
            saved.parent.mkdir(exist_ok=True, mode=0o700)
            saved.touch(mode=0o600, exist_ok=False)
            shutil.copyfile(source, saved)
            saved.chmod(0o600)
        notice = staging / "COPY-NOTICE.txt"
        notice.touch(mode=0o600, exist_ok=False)
        notice.write_text("Raw fixture files. SQLite transactional consistency is unverified.\n")
        staging.rename(evidence / root.name)
    except OSError as error:
        raise EvidencePreservationError(
            f"evidence preservation failed ({error}); original retained at {root}; "
            f"incomplete copy: {staging if staging is not None else 'none'}"
        ) from error


@contextmanager
def synthetic_directory(prefix):
    evidence = os.environ.get("BRIDGE_TEST_EVIDENCE")
    root = Path(tempfile.mkdtemp(dir=Path("/tmp").resolve(), prefix=prefix))
    try:
        yield str(root)
    finally:
        if evidence:
            # A failed copy raises before removal. If the body raised, Python
            # keeps that exception in the chain. unittest records cleanup
            # errors separately from the body failure.
            preserve_fixture(root, Path(evidence))
        shutil.rmtree(root)


class Bridge(unittest.TestCase):
    def setUp(self):
        temporary = synthetic_directory("bridge-test-")
        self.root = Path(temporary.__enter__())
        self.addCleanup(temporary.__exit__, None, None, None)
        for relative in ["state", "state/logs", "codex-home", "alpha", "beta", "hidden"]:
            (self.root / relative).mkdir(mode=0o700)
        self.path = self.root / "config.toml"
        self.db = self.root / "state/jobs.db"
        self.configure()

    def configure(self, text=FIXTURE):
        self.path.write_text(text)
        self.path.chmod(0o600)

    def client(self, flags=("--mock", "--config"), initialize=True, cwd="/"):
        client = Client(self.path, flags, cwd)
        self.addCleanup(client.close)
        if initialize:
            self.assertEqual(client.initialize()["protocolVersion"], "2025-11-25")
        return client

    def query(self, sql, params=()):
        with sqlite3.connect(self.db) as db:
            return db.execute(sql, params).fetchall()

    def reject_start(self, args, diagnostic=None):
        result = run_captured(
            [BINARY, *map(str, args)], input=b"", timeout=5, own_group=False, cwd=self.root
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")
        self.assertNotIn(str(self.root).encode(), result.stderr)
        if diagnostic:
            self.assertIn(diagnostic, result.stderr)

    def test_lock_diagnostics_and_immediate_restart(self):
        directory = self.db.with_suffix(".db.lock.diag")

        def read(name):
            return json.loads((directory / name).read_text())

        def wait_acquired(pid):
            limit = time.monotonic() + 5
            while time.monotonic() < limit:
                if (directory / "acquired.json").exists():
                    record = read("acquired.json")
                    if record["process"]["pid"] == pid:
                        return record
                time.sleep(0.01)
            self.fail("no acquisition for the running bridge")

        def rejected():
            result = run_captured(
                [BINARY, "--mock", "--config", str(self.path)], input=b"",
                timeout=5, own_group=False, cwd=self.root,
            )
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stdout, b"")
            self.assertIn(
                b"Bridge startup failed [stage=storage_lock reason=lock_contended]",
                result.stderr.splitlines(),
            )
            self.assertIn(b"Wait for the Bridge or maintenance operation", result.stderr)
            self.assertIn(b"This error is on stderr.", result.stderr)
            self.assertNotIn(str(self.root).encode(), result.stderr)
            record = read("contended.json")
            diagnostic = next(json.loads(line) for line in result.stderr.splitlines()
                              if line.startswith(b'{"diagnostic":"bridge_lock"'))
            self.assertEqual(record, diagnostic)
            return record

        client = self.client()
        owner = wait_acquired(client.process.pid)
        collision = rejected()
        observation = collision["holder_observation"]
        self.assertEqual(observation["status"], "recorded_acquirer")
        self.assertEqual(observation["recorded_acquirer"], owner)
        self.assertGreaterEqual(observation["read_at"]["unix_us"], collision["at"]["unix_us"])
        self.assertNotEqual(collision["process"]["instance_id"], owner["process"]["instance_id"])
        self.assertEqual(client.end(), 0)
        closed = read("closed.json")
        self.assertEqual(closed["attempt_id"], owner["attempt_id"])
        self.assertEqual(closed["process"], owner["process"])
        self.assertGreaterEqual(closed["held_us"], 0)
        for _ in range(4):
            restarted = self.client()
            self.assertEqual(restarted.end(), 0)
        self.assertEqual(read("contended.json"), collision)
        self.assertEqual(set(path.name for path in directory.iterdir()),
                         {".write.lock", "acquired.json", "closed.json", "contended.json"})
        self.assertTrue(all(path.stat().st_size <= 4096 for path in directory.iterdir()))

        # A forced termination leaves acquisition metadata. A distinct process
        # can hold the real lock while the retained owner's PID is already gone.
        interrupted = self.client()
        abandoned = wait_acquired(interrupted.process.pid)
        interrupted.process.kill()
        self.assertNotEqual(interrupted.captured.wait(timeout=8), 0)
        self.assertNotEqual(read("closed.json")["process"], abandoned["process"])

        import fcntl
        with self.db.with_suffix(".db.lock").open("r+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            # Explicitly pass the FD to a synthetic exec. The child's reference
            # keeps flock alive after this process closes its copy.
            child = subprocess.Popen(
                [sys.executable, "-B", "-c", "import sys; sys.stdin.buffer.read()"],
                stdin=subprocess.PIPE, pass_fds=(lock.fileno(),), cwd=self.root,
            )
        try:
            inherited = rejected()["holder_observation"]
            self.assertEqual(inherited["recorded_acquirer"], abandoned)
            self.assertEqual(inherited["status"], "process_unverified")
            self.assertEqual(inherited["reason"], "process_not_found")
        finally:
            child.communicate(timeout=5)
        self.assertEqual(child.returncode, 0)
        self.assertEqual(self.client().end(), 0)

        lock_path = self.db.with_suffix(".db.lock")
        lock_path.chmod(0o644)
        try:
            unsafe_lock = run_captured(
                [BINARY, "--mock", "--config", str(self.path)], input=b"",
                timeout=5, own_group=False, cwd=self.root,
            )
            self.assertEqual(unsafe_lock.returncode, 1)
            self.assertEqual(unsafe_lock.stdout, b"")
            self.assertIn(
                b"Bridge startup failed [stage=storage_lock io_kind=PermissionDenied]",
                unsafe_lock.stderr.splitlines(),
            )
            self.assertIn(b"Check the lock path, ownership and permissions.", unsafe_lock.stderr)
            self.assertNotIn(b"close-on-fork", unsafe_lock.stderr)
            self.assertNotIn(str(self.root).encode(), unsafe_lock.stderr)
            event = next(json.loads(line) for line in unsafe_lock.stderr.splitlines()
                         if line.startswith(b'{"diagnostic":"bridge_lock"'))
            self.assertEqual(event["event"], "open_failed")
            self.assertEqual(event["file_id_unavailable"], "file_not_opened")
        finally:
            lock_path.chmod(0o600)

    def test_config(self):
        for args in [[], ["--mock"], ["--config"], ["-c", "absent.toml"],
                     ["-c", self.path, "--config", self.path], ["--config", ""]]:
            self.reject_start(args)
        for text in [
            FIXTURE.replace('executable = "/usr/bin/true"', 'executable = "missing-cli"'),
            FIXTURE.replace("schema_version = 1", "schema_version = 1\nnew_key = false"),
            FIXTURE.replace("schema_version = 1", "schema_version = 1\nschema_version = 1"),
            FIXTURE.replace("max_queued = 3", 'max_queued = "3"'),
            FIXTURE.replace("max_queued = 3", "max_queued = 129"),
            FIXTURE.replace("max_queued = 3", "max_concurrent = 2"),
            FIXTURE.replace("max_queued = 3", "default_timeout_seconds = 1\nmax_timeout_seconds = 0"),
            FIXTURE.replace("[codex]", "[codex]\nallow_api_key_auth = true"),
            FIXTURE + "\n[security]\nallow_full_access = true",
            FIXTURE.replace("allow_write = true", "allow_write = true\nallow_read = false"),
            FIXTURE.replace("result_text = true", "artifact_content = true"),
            FIXTURE.replace("result_text = true", 'artifact_metadata = true\nartifact_content = true\nartifact_content_paths = ["../private"]'),
            FIXTURE.replace("result_text = true", 'artifact_metadata = true\nartifact_content = true\nartifact_content_paths = ["NUL.md"]'),
            FIXTURE.replace("[storage]", "[storage]\nretain_result = false"),
            FIXTURE.replace("[storage]", "[storage]\nauto_delete = true\nretention_days = 1"),
        ]:
            self.configure(text)
            self.reject_start(["--mock", "--config", self.path])
        self.configure()
        result = Client(Path("config.toml"), ("--mock", "-c"), self.root)
        self.addCleanup(result.close)
        result.initialize()
        self.assertTrue(result.call("health")["ready"])
        self.assertEqual(result.end(), 0)
        cli = self.client()
        self.assertEqual(cli.call("get_server_info")["transport"], "stdio")
        self.assertEqual(cli.end(), 0)

    @unittest.skipUnless(sys.platform == "darwin" and os.uname().machine == "arm64",
                         "managed mode requires macOS arm64")
    def test_managed_settings_0_172_0(self):
        from codex_mcp_client import (
            managed_client, prepare_managed_fixture, write_substitution_schema,
        )

        root = self.root / "managed-settings"
        root.mkdir(mode=0o700)
        bridge = Path(BINARY)
        # A system executable stands in for the approved path. Admission must
        # stop before spawning it because the isolated HOME has no auth.json.
        config, env = prepare_managed_fixture(
            Path("/bin/sh"), bridge, root, with_schema=True, version="0.172.0",
        )
        write_substitution_schema(root / "schema")
        settings_path = root / "codex-home/config.toml"
        settings = settings_path.read_text()
        agents = "[agents]\nenabled = false\n\n"
        self.assertIn(agents, settings)
        for version in ("0.159.2", "0.172.1"):
            other_version_config = root / f"bridge-{version}.toml"
            other_version_config.write_text(
                config.read_text().replace('version = "0.172.0"', f'version = "{version}"'),
            )
            other_version_config.chmod(0o600)
            rendered = run_captured(
                [str(bridge), "--print-codex-config", "--config", str(other_version_config)],
                cwd=root, env=env, timeout=10, check=True,
            ).stdout.decode()
            self.assertEqual(rendered, settings.replace(agents, "", 1), version)

        invalid_settings = {
            "missing agents table": settings.replace(agents, "", 1),
            "missing agents.enabled": settings.replace(agents, "[agents]\n\n", 1),
            "agents enabled": settings.replace(agents, "[agents]\nenabled = true\n\n", 1),
            "conflicting agents.enabled": "agents.enabled = true\n" + settings,
        }
        for feature in ("multi_agent", "multi_agent_v2"):
            disabled = f"{feature} = false\n"
            self.assertIn(disabled, settings)
            invalid_settings[f"missing {feature}"] = settings.replace(disabled, "", 1)
            invalid_settings[f"enabled {feature}"] = settings.replace(disabled, f"{feature} = true\n", 1)
            invalid_settings[f"conflicting {feature}"] = settings.replace(
                disabled, f"{disabled}{feature} = true\n", 1,
            )
        for name, invalid in invalid_settings.items():
            with self.subTest(startup=name):
                self.assertNotEqual(invalid, settings)
                settings_path.write_text(invalid)
                self.reject_start(["--config", config], b"Managed Codex runtime configuration is invalid")

        settings_path.write_text(settings)
        with managed_client(bridge, config) as client:
            client.submit(error="AUTH_UNAVAILABLE")
            for name, invalid in invalid_settings.items():
                with self.subTest(admission=name):
                    settings_path.write_text(invalid)
                    client.submit(error="ISOLATION_UNAVAILABLE")
            settings_path.write_text(settings)
            client.submit(error="AUTH_UNAVAILABLE")

    @unittest.skipUnless(sys.platform == "darwin", "managed mode requires macOS arm64")
    def test_approved_cli(self):
        import platform
        from codex_mcp_client import (
            managed_client, prepare_managed_fixture, write_substitution_schema,
        )

        if platform.machine() != "arm64":
            self.skipTest("managed mode requires macOS arm64")
        root = self.root / "managed-case"
        root.mkdir(mode=0o700)
        install = root / "install"
        install.mkdir(mode=0o775)
        package = install / "package"
        package.mkdir()
        bin_path = install / "bin"
        bin_path.mkdir()
        bin_path.chmod(0o775)
        entry = bin_path / "codex-fixture"
        entry.symlink_to("../package/launcher.sh")
        launcher = package / "launcher.sh"
        launcher.write_text('exec /bin/sh "${0%/*}/server.sh" "$@"\n')
        server = package / "server.sh"
        original = '''if [ "$1" = --version ]; then
    printf 'codex-cli 9.42.0-fixture\\n'
    exit 0
fi
[ "$*" = 'app-server --listen stdio:// --strict-config' ] || exit 10
printf '%s\\n' "$$" > app-started
while IFS= read -r line; do :; done
'''
        server.write_text(original)
        bridge = Path(BINARY)
        config, _ = prepare_managed_fixture(
            entry, bridge, root, with_schema=True, version="9.43.0-fixture",
        )
        write_substitution_schema(root / "schema")
        approved = config.read_text() + 'interpreter = "/bin/sh"\n'
        blocked = b"Managed Codex runtime configuration is invalid"
        for path in (root / "missing", package, launcher):
            # An interpreter must exist, be a file and be executable.
            config.write_text(approved.replace('"/bin/sh"', json.dumps(str(path))))
            self.reject_start(["--config", config], blocked)
        config.write_text(approved)
        for area in ("alpha", "state"):
            redirect = root / area / "redirect"
            redirect.symlink_to(package)
            entry.unlink()
            entry.symlink_to(f"../../{area}/redirect/launcher.sh")
            self.assertEqual(entry.resolve(), launcher)
            self.reject_start(["--config", config], blocked)
            redirect.unlink()
        entry.unlink()
        entry.symlink_to("../package/launcher.sh")
        self.assertFalse((root / "state/managed.db").exists())

        def install_state():
            snapshot = {}
            for path in [install, *install.rglob("*")]:
                meta = path.lstat()
                contents = (os.readlink(path) if stat.S_ISLNK(meta.st_mode) else
                            path.read_bytes() if stat.S_ISREG(meta.st_mode) else None)
                snapshot[path] = (meta.st_mode, meta.st_uid, meta.st_gid, meta.st_ino,
                                  meta.st_mtime_ns, meta.st_ctime_ns, contents)
            return snapshot

        auth = root / "codex-home/auth.json"
        auth.touch(mode=0o600)  # Metadata gate only. The synthetic child does not read it.
        marker = root / "alpha/app-started"
        before = install_state()
        resume_args = {"parent_job_id": str(uuid.uuid4()), "prompt": "synthetic resume"}
        with managed_client(bridge, config) as client:
            self.assertFalse(client.call("get_server_info")["resume_enabled"])
            checks = {item["id"]: item["state"] for item in client.call("health")["checks"]}
            self.assertEqual(checks["resume"], "disabled")
            client.call("resume", resume_args, error="CAPABILITY_UNAVAILABLE")
            client.submit(error="INVALID_ARGUMENT", executable=str(server))
            job = client.submit()["job_id"]
            status = client.wait(job, {"failed"})
            self.assertEqual(status["failure_code"], "CAPABILITY_UNAVAILABLE")
            self.assertEqual(client.call("health")["cli_version"], "9.42.0-fixture")
            self.assertFalse(marker.exists())
            client.submit(error="ISOLATION_UNAVAILABLE")
        self.assertEqual(install_state(), before)

        approved = approved.replace('"9.43.0-fixture"', '"9.42.0-fixture"')
        config.write_text(approved)
        schema = root / "schema/ClientRequest.json"
        schema_bytes = schema.read_bytes()
        schema.write_bytes(schema_bytes.replace(b'"turn/start"', b'"turn/unavailable"'))
        self.reject_start(["--config", config], blocked)
        schema.write_bytes(schema_bytes + b"\n")  # Formatting does not change the required capabilities.
        with managed_client(bridge, config) as client:
            job = client.submit()["job_id"]
            deadline = time.monotonic() + 5
            while not marker.exists() and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertTrue(marker.exists(), "synthetic App Server did not start")
            pid = int(marker.read_text())
            self.assertEqual(install_state(), before)
            entry.unlink()
            entry.symlink_to("../package/server.sh")
            redirected = install_state()
            client.submit(error="ISOLATION_UNAVAILABLE")
            status = client.wait(job, {"interrupted"})
            self.assertEqual(status["failure_code"], "ISOLATION_UNAVAILABLE")
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)
            self.assertEqual(install_state(), redirected)
            entry.unlink()
            entry.symlink_to("../package/launcher.sh")
            restored = install_state()
            client.submit(error="ISOLATION_UNAVAILABLE")
        self.assertEqual(install_state(), restored)
        auth.unlink()
        write_substitution_schema(root / "schema", managed_resume=True)
        with managed_client(bridge, config) as client:
            self.assertTrue(client.call("get_server_info")["resume_enabled"])
            checks = {item["id"]: item["state"] for item in client.call("health")["checks"]}
            self.assertEqual(checks["resume"], "ok")
            self.assertEqual(checks["invalidate_session"], "disabled")
            self.assertFalse(client.call("get_server_info")["invalidate_session_enabled"])
            client.call("invalidate_session", {"session_id": resume_args["parent_job_id"]},
                        error="CAPABILITY_UNAVAILABLE")
            client.call("resume", resume_args, error="NOT_FOUND")
            client.submit(error="AUTH_UNAVAILABLE")
        self.assertEqual(config.read_text(), approved)

        with_project = approved.replace("schema_version = 1", "schema_version = 2")
        for workspace in ("alpha", "beta", "hidden"):
            section = f"[workspaces.{workspace}]\n"
            with_project = with_project.replace(section, section + f'project_id = "{workspace}"\n')
        self.assertNotEqual(with_project, approved)
        config.write_text(with_project)
        with managed_client(bridge, config) as client:
            info = client.call("get_server_info")
            self.assertEqual(info["tool_schema_version"], 4)
            self.assertTrue(info["invalidate_session_enabled"])
            checks = {item["id"]: item["state"] for item in client.call("health")["checks"]}
            self.assertEqual(checks["invalidate_session"], "ok")
            client.call("invalidate_session", {"session_id": "invalid"}, error="INVALID_ARGUMENT")
            client.call("invalidate_session", {"session_id": resume_args["parent_job_id"]},
                        error="NOT_FOUND")
            client.call("invalidate_session", {"session_id": resume_args["parent_job_id"], "path": "/tmp"},
                        error="INVALID_ARGUMENT")
        self.assertEqual(install_state(), restored)

    def test_workspace(self):
        for path in ["./alpha", "./state", "./codex-home", "./alpha/inner"]:
            (self.root / "alpha/inner").mkdir(exist_ok=True)
            self.configure(FIXTURE.replace('path = "./beta"', f'path = "{path}"'))
            self.reject_start(["--mock", "-c", self.path])
        (self.root / "linked").symlink_to(self.root / "beta")
        self.configure(FIXTURE.replace('path = "./beta"', 'path = "./linked"'))
        self.reject_start(["--mock", "-c", self.path])
        self.configure(FIXTURE.replace('path = "./beta"', 'path = "./ALPHA"'))
        self.reject_start(["--mock", "-c", self.path])
        self.configure()
        rendered = run_captured(
            [BINARY, "--print-codex-config", "-c", str(self.path)],
            input=b"", timeout=5, own_group=False, check=True,
        ).stdout.decode()
        self.assertIn("bridge-alpha-workspace-write", rendered)
        self.assertIn("bridge-beta-read-only", rendered)
        self.assertNotIn("bridge-beta-workspace-write", rendered)
        self.assertIn(str(self.root / "alpha"), rendered)
        self.assertIn("enabled = false", rendered)
        cli = self.client()
        self.assertEqual([x["workspace_id"] for x in cli.call("list_workspaces")["items"]], ["alpha", "beta"])
        cli.submit(workspace="../alpha", error="INVALID_ARGUMENT")
        cli.submit(workspace="unregistered", error="WORKSPACE_UNKNOWN")
        cli.submit(workspace="hidden", error="POLICY_DENIED")
        cli.submit(workspace="beta", execution_profile="workspace-write", error="POLICY_DENIED")
        for key in ["cwd", "argv", "env", "sandbox", "session_id"]:
            cli.submit(error="INVALID_ARGUMENT", **{key: "arbitrary"})
        first = cli.submit()
        cli.wait(first["job_id"], {"running"})
        queued = cli.submit(workspace="beta")
        (self.root / "beta").rename(self.root / "beta-original")
        (self.root / "beta").mkdir(mode=0o700)
        cli.call("status", {"job_id": queued["job_id"]}, "NOT_FOUND")
        cli.submit(workspace="beta", error="POLICY_DENIED")
        cli.wait(first["job_id"], {"completed"})
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            row = self.query("SELECT state, failure_code FROM jobs WHERE id=?", (queued["job_id"],))
            if row[0][0] == "failed":
                break
            time.sleep(0.05)
        self.assertEqual(row, [("failed", "POLICY_DENIED")])
        self.assertEqual(cli.end(), 0)

    def test_queue(self):
        self.configure(FIXTURE.replace("max_queued = 3", "max_queued = 1"))
        cli = self.client()
        request = str(uuid.uuid4())
        start = time.monotonic()
        first = cli.submit(request_id=request)
        self.assertEqual(first["status"], "queued")
        self.assertLess(time.monotonic() - start, 1)
        ident = first["job_id"]
        cli.wait(ident, {"running"})
        cli.call("result", {"job_id": ident}, "INVALID_STATE")
        repeat = cli.submit(request_id=request, execution_profile="read-only", timeout_seconds=10)
        self.assertEqual(repeat, {"job_id": ident, "status": "running"})
        cli.submit(request_id=request, prompt="different", error="REQUEST_CONFLICT")
        second = cli.submit()
        self.assertEqual(cli.call("status", {"job_id": second["job_id"]})["status"], "queued")
        self.assertTrue(cli.submit(error="QUEUE_FULL")["retryable"])
        self.assertEqual(cli.call("cancel", {"job_id": second["job_id"]})["status"], "cancelled")
        self.assertEqual(cli.call("cancel", {"job_id": second["job_id"]})["status"], "cancelled")
        third = cli.submit(workspace="beta")
        self.assertEqual(cli.call("status", {"job_id": third["job_id"]})["status"], "queued")
        self.assertEqual(cli.call("cancel", {"job_id": ident})["status"], "cancelling")
        cli.wait(ident, {"cancelled"})
        cli.wait(third["job_id"], {"completed"})
        self.assertEqual(cli.call("cancel", {"job_id": third["job_id"]})["status"], "completed")
        rows = self.query("SELECT state FROM job_transitions WHERE job_id=? ORDER BY seq", (ident,))
        self.assertEqual(rows, [("queued",), ("running",), ("cancelling",), ("cancelled",)])
        self.assertEqual(cli.end(), 0)
        cli = self.client()
        self.assertEqual(cli.submit(request_id=request), {"job_id": ident, "status": "cancelled"})
        self.assertEqual(cli.end(), 0)

        self.configure()
        cli = self.client()
        ids = [cli.submit(workspace=ws)["job_id"] for ws in ["alpha", "alpha", "beta"]]
        cli.wait(ids[-1], {"completed"})
        rows = self.query(
            "SELECT job_id, state FROM job_transitions WHERE job_id IN (?, ?, ?) "
            "AND state IN ('running', 'completed') ORDER BY seq", ids
        )
        self.assertEqual(rows, [(ident, state) for ident in ids for state in ("running", "completed")])
        self.assertEqual(cli.end(), 0)

    def test_deadlines(self):
        self.configure(FIXTURE.replace("queue_timeout_seconds = 5", "queue_timeout_seconds = 1"))
        cli = self.client()
        first = cli.submit()
        cli.wait(first["job_id"], {"running"})
        second = cli.submit()
        outcome = cli.wait(second["job_id"], {"timed_out"})
        self.assertEqual(outcome["failure_code"], "QUEUE_TIMEOUT")
        self.assertIsNone(outcome["started_at"])
        cli.wait(first["job_id"], {"completed"})
        third = cli.submit(timeout_seconds=1)
        self.assertEqual(cli.wait(third["job_id"], {"timed_out"})["failure_code"], "EXECUTION_TIMEOUT")
        self.assertEqual(self.query(
            "SELECT state FROM job_transitions WHERE job_id=? ORDER BY seq", (third["job_id"],)
        ), [("queued",), ("running",), ("cancelling",), ("timed_out",)])
        self.assertEqual(cli.end(), 0)

    def test_storage(self):
        self.configure(FIXTURE.replace("[storage]", "[storage]\nretain_prompt = false"))
        cli = self.client()
        self.reject_start(["--mock", "-c", self.path])
        self.assertEqual(self.db.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.db.with_suffix(".db.lock").stat().st_mode & 0o777, 0o600)
        log = self.root / "state/logs/reservation.synthetic"
        with log.open("wb") as handle:
            handle.truncate(53 * 1024 * 1024)
        log.chmod(0o600)
        self.assertEqual(cli.call("health")["storage_capacity"], "warning")
        request = str(uuid.uuid4())
        job = cli.submit(request_id=request)
        cli.wait(job["job_id"], {"completed"})
        self.assertEqual(self.query("SELECT prompt, final_response FROM jobs"), [(None, "Synthetic mock result.")])
        self.assertIsNotNone(self.query("SELECT execution_report FROM jobs")[0][0])
        with log.open("r+b") as handle:
            handle.truncate(64 * 1024 * 1024 - 250 * 1024)
        self.assertEqual(cli.call("health")["storage_capacity"], "full")
        cli.submit(error="STORAGE_UNAVAILABLE")
        self.assertEqual(cli.submit(request_id=request)["job_id"], job["job_id"])
        self.assertEqual(len(self.query("SELECT id FROM jobs")), 1)
        self.assertEqual(cli.end(), 0)
        self.assertIn(b"capacity warning", cli.captured.stderr.exact())
        self.reject_start(["-c", self.path], b"stage=database_schema reason=backend_mismatch")
        with sqlite3.connect(self.db) as db:
            db.execute("PRAGMA user_version = 99")
        self.reject_start(["--mock", "-c", self.path], b"stage=database_schema reason=unsupported_schema_version")
        self.assertEqual(self.query("SELECT id FROM jobs"), [(job["job_id"],)])
        with sqlite3.connect(self.db) as db:
            db.execute("PRAGMA user_version = 6")
        (self.root / "state").chmod(0o755)
        self.reject_start(["--mock", "-c", self.path])
        (self.root / "state").chmod(0o700)
        if sys.platform == "darwin":
            priv = self.root / "codex-home"
            run_captured(["/bin/chmod", "+a", "everyone allow list", str(priv)], check=True, timeout=5, own_group=False)
            self.reject_start(["--mock", "-c", self.path])
            run_captured(["/bin/chmod", "-N", str(priv)], check=True, timeout=5, own_group=False)
        cli = self.client()
        self.assertEqual(cli.end(), 0)

    def test_protocol(self):
        cli = self.client()
        reply = cli.rpc("tools/list")["result"]
        self.assertEqual({tool["name"] for tool in reply["tools"]},
                         {f"codex_{name}" for name in (
                             "submit", "status", "result", "cancel", "log", "get_server_info",
                             "health", "list_workspaces", "list", "resume", "artifacts", "artifact_content",
                             "invalidate_session",
                         )})
        for tool in reply["tools"]:
            self.assertFalse(tool["inputSchema"]["additionalProperties"])
            self.assertEqual(tool["outputSchema"]["type"], "object")
        self.assertEqual(cli.call("get_server_info")["protocol_versions"], ["2025-11-25", "2026-07-28"])
        self.assertIn("error", cli.rpc("tools/call", {"name": "unregistered"}))
        self.assertIn("error", cli.rpc("unknown/method"))
        cli.call("status", {"job_id": "bad UUID"}, "INVALID_ARGUMENT")
        cli.call("status", {"job_id": str(uuid.uuid4())}, "NOT_FOUND")
        cli.call("get_server_info", {"extra": True}, "INVALID_ARGUMENT")
        for prompt in ["  ", "nul\x00", "界" * 43]:
            cli.submit(prompt=prompt, error="INVALID_ARGUMENT")
        cli.submit(timeout_seconds=None, error="INVALID_ARGUMENT")
        cli.submit(timeout_seconds=3601, error="INVALID_ARGUMENT")
        cli.submit(request_id=str(uuid.uuid4()).upper(), error="INVALID_ARGUMENT")
        first_page = cli.call("list_workspaces", {"limit": 1})
        self.assertEqual(first_page["items"][0]["workspace_id"], "alpha")
        cursor = first_page["next_cursor"]
        self.assertEqual(cli.call("list_workspaces", {"cursor": cursor})["items"][0]["workspace_id"], "beta")
        cli.call("list_workspaces", {"cursor": "A" + cursor}, "CURSOR_INVALID")
        cli.call("list_workspaces", {"limit": 0}, "INVALID_ARGUMENT")
        limit = 512 * 1024
        for size in (limit - 1, limit, limit + 1):
            frame = b'{"jsonrpc":"2.0","id":1000,"method":"ping","padding":"'
            suffix = b'"}\n'
            frame += b"x" * (size - len(frame) - len(suffix)) + suffix
            self.assertEqual(len(frame), size)
            cli.captured.write(frame)
            if size <= limit:
                self.assertEqual(cli.receive()["id"], 1000)
            else:
                # The next valid request must keep its own ID.
                self.assertIn("result", cli.rpc("ping"))
        cli.write({"jsonrpc": "2.0", "id": 1001, "method": ["invalid-method-shape"]})
        self.assertIn("error", cli.receive())
        self.assertEqual(cli.end(), 0)
        cli = self.client(initialize=False)
        self.assertEqual(cli.initialize("2026-07-28")["protocolVersion"], "2025-11-25")
        cli.call("list_workspaces", {"cursor": cursor}, "CURSOR_INVALID")
        self.assertEqual(cli.end(), 0)
        cli = self.client(initialize=False)
        cli.inline = True
        self.assertIn("result", cli.rpc("server/discover"))
        self.assertIn("tools", cli.rpc("tools/list")["result"])
        job = cli.submit()
        completed = cli.wait(job["job_id"], {"completed"})
        self.assertEqual(completed["job_id"], job["job_id"])
        self.assertEqual(cli.call("result", {"job_id": job["job_id"]})["final_response"], "Synthetic mock result.")
        self.assertEqual(cli.end(), 0)

    def test_tool_argument_validation(self):
        state_counts = """SELECT
            (SELECT COUNT(*) FROM jobs),
            (SELECT COUNT(*) FROM job_transitions),
            (SELECT COUNT(*) FROM sessions),
            (SELECT COUNT(*) FROM session_invalidations),
            (SELECT COUNT(*) FROM artifacts),
            (SELECT COUNT(*) FROM workspace_recoveries)"""
        for revision in ("2025-11-25", "2026-07-28"):
            with self.subTest(revision=revision):
                cli = self.client(initialize=False)
                if revision == "2026-07-28":
                    cli.inline = True
                    discovery = cli.rpc("server/discover")["result"]
                    self.assertIn(revision, discovery["supportedVersions"])
                else:
                    self.assertEqual(cli.initialize(revision)["protocolVersion"], revision)

                self.assertIn("ready", cli.call("health"))
                self.assertIn("ready", cli.call("health", {}))
                initial = self.query(state_counts)
                self.assertEqual(initial, [(0, 0, 0, 0, 0, 0)])
                for arguments in (None, [], "invalid", 123, False):
                    with self.subTest(arguments=arguments):
                        response = cli.rpc("tools/call", {
                            "name": "codex_submit", "arguments": arguments,
                        })
                        self.assertEqual(response["error"]["code"], -32602)
                        self.assertNotIn("result", response)
                        self.assertIn("ready", cli.call("health"))

                cli.call("submit", {"workspace_id": "alpha"}, "INVALID_ARGUMENT")
                cli.call("submit", {"workspace_id": "alpha", "prompt": 123}, "INVALID_ARGUMENT")
                for field in ("request_id", "timeout_seconds", "prompt"):
                    with self.subTest(field=field):
                        fields = {"workspace_id": "alpha", "prompt": "synthetic"}
                        fields[field] = None
                        cli.call("submit", fields, "INVALID_ARGUMENT")

                page = cli.call("list")
                self.assertEqual(page["items"], [])
                self.assertIsNone(page["next_cursor"])
                self.assertEqual(self.query(state_counts), initial)
                self.assertEqual(cli.end(), 0)

    def test_disconnect_and_restart(self):
        cli = self.client()
        first = cli.submit()["job_id"]
        cli.wait(first, {"running"})
        second = cli.submit()["job_id"]
        self.assertEqual(cli.end(), 0)
        for ident in [first, second]:
            self.assertEqual(self.query("SELECT state, failure_code FROM jobs WHERE id=?", (ident,)),
                             [("interrupted", "CLIENT_DISCONNECTED")])
        self.assertEqual(self.query("SELECT * FROM workspace_blocks"), [])
        cli = self.client()
        broken_job = cli.submit()["job_id"]
        cli.wait(broken_job, {"running"})
        # Close only the consumer end. The next response observes EPIPE.
        cli.close_response_pipe()
        cli.write({"jsonrpc": "2.0", "id": 809, "method": "ping"})
        self.assertEqual(cli.captured.wait(timeout=6), 0)
        self.assertEqual(self.query("SELECT state, failure_code FROM jobs WHERE id=?", (broken_job,)),
                         [("interrupted", "CLIENT_DISCONNECTED")])
        cli = self.client()
        stopped_job = cli.submit()["job_id"]
        cli.wait(stopped_job, {"running"})
        cli.process.send_signal(signal.SIGTERM)
        self.assertEqual(cli.captured.wait(timeout=6), 0)
        self.assertEqual(self.query("SELECT state, failure_code FROM jobs WHERE id=?", (stopped_job,)),
                         [("interrupted", "SERVER_STOPPED")])
        cli = self.client()
        gone = cli.submit()["job_id"]
        cli.wait(gone, {"running"})
        queued = cli.submit(workspace="beta")["job_id"]
        cli.process.kill()
        cli.captured.wait(timeout=7)
        cli = self.client()
        self.assertEqual(cli.call("status", {"job_id": gone})["failure_code"], "CLEANUP_UNCONFIRMED")
        self.assertEqual(cli.call("status", {"job_id": queued})["failure_code"], "SERVER_INTERRUPTED")
        cli.submit(error="ISOLATION_UNAVAILABLE")
        another = cli.submit(workspace="beta")["job_id"]
        cli.wait(another, {"completed"})
        self.assertEqual(cli.end(), 0)
        cli = self.client()
        cli.submit(error="ISOLATION_UNAVAILABLE")
        self.assertEqual(self.query("SELECT job_id, reason FROM workspace_blocks"), [(gone, "CLEANUP_UNCONFIRMED")])
        self.assertEqual(cli.end(), 0)

    def test_resume_and_history_after_restart(self):
        cli = self.client()
        self.assertTrue(cli.call("get_server_info")["resume_enabled"])
        original = cli.submit()["job_id"]
        cli.wait(original, {"completed"})
        self.assertEqual(cli.end(), 0)

        cli = self.client()
        blocker = cli.submit(workspace="beta")["job_id"]
        cli.wait(blocker, {"running"})
        saved = {"parent_job_id": original, "prompt": "continue synthetic",
                 "request_id": str(uuid.uuid4())}
        queued = cli.call("resume", saved)["job_id"]
        self.assertEqual(cli.call("resume", saved)["job_id"], queued)
        self.assertTrue(cli.call("resume", {**saved, "request_id": str(uuid.uuid4())},
                                 "SESSION_BUSY")["retryable"])
        cli.call("resume", {**saved, "prompt": "other input"}, "REQUEST_CONFLICT")
        cli.call("cancel", {"job_id": queued})
        self.assertEqual(cli.call("status", {"job_id": queued})["status"], "cancelled")

        arguments = {**saved, "request_id": str(uuid.uuid4())}
        resumed = cli.call("resume", arguments)["job_id"]
        self.assertEqual(cli.wait(resumed, {"completed"})["parent_job_id"], original)
        self.assertEqual(cli.call("resume", arguments)["job_id"], resumed)
        cli.call("resume", {**saved, "request_id": str(uuid.uuid4())}, "SESSION_UNAVAILABLE")
        fields = {"workspace_id": "alpha", "status": "completed", "limit": 1}
        first = cli.call("list", fields)
        self.assertEqual([row["job_id"] for row in first["items"]], [resumed])
        cursor = first["next_cursor"]
        self.assertIsNotNone(cursor)
        self.assertEqual([row["job_id"] for row in cli.call(
            "list", {**fields, "cursor": cursor})["items"]], [original])
        cli.call("list", {**fields, "status": "cancelled", "cursor": cursor}, "CURSOR_INVALID")
        cli.call("list", {"workspace_id": "hidden"}, "WORKSPACE_UNKNOWN")
        self.assertEqual(cli.end(), 0)

        self.configure(FIXTURE.replace("allow_write = true",
                                       "allow_write = true\nallow_model_submission = true"))
        cli = self.client()
        cli.call("list", {**fields, "cursor": cursor}, "CURSOR_INVALID")
        cli.call("resume", {"parent_job_id": resumed, "prompt": "changed scope"}, "SESSION_UNAVAILABLE")
        self.assertEqual(self.query("SELECT count(*) FROM jobs"), [(4,)])
        self.assertEqual(cli.end(), 0)

    def test_resume_timeout_invalidates_parent(self):
        cli = self.client()
        original = cli.submit()["job_id"]
        cli.wait(original, {"completed"})
        request = {"parent_job_id": original, "prompt": "bounded attempt", "timeout_seconds": 1}
        child = cli.call("resume", request)["job_id"]
        cli.wait(child, {"running"})
        self.assertEqual(cli.wait(child, {"timed_out"})["failure_code"], "EXECUTION_TIMEOUT")
        self.assertEqual(cli.end(), 0)

        cli = self.client()
        cli.call("resume", request, "SESSION_UNAVAILABLE")
        cli.call("resume", {**request, "parent_job_id": child}, "INVALID_STATE")
        self.assertEqual(self.query("SELECT parent_job_id, state FROM jobs ORDER BY seq"),
                         [(None, "completed"), (original, "timed_out")])
        self.assertEqual(cli.end(), 0)

    def test_offline_confirmed_recovery(self):
        cli = self.client()
        orphan = cli.submit()["job_id"]
        cli.wait(orphan, {"running"})
        command = [BINARY, "confirm-recovery", "--mock", "-c", str(self.path), "--confirmed-job", orphan]
        locked = run_captured(command, timeout=5, own_group=False)
        self.assertNotEqual(locked.returncode, 0)
        self.assertIn(b"lock_contended", locked.stderr)
        if sys.platform == "darwin" or sys.platform.startswith("linux"):
            path = self.db.with_suffix(".db.lock.diag") / "contended.json"
            record = json.loads(path.read_text())
            self.assertEqual(record["operation"], "confirm_recovery")
            self.assertEqual(record["target"], "database")
        cli.process.kill()
        self.assertNotEqual(cli.captured.wait(timeout=7), 0)

        cli = self.client()
        cli.submit(error="ISOLATION_UNAVAILABLE")
        running_block = self.query("SELECT job_id, blocked_at FROM workspace_blocks")
        self.assertEqual([row[0] for row in running_block], [orphan])
        self.assertEqual(cli.end(), 0)

        result = run_captured(command, timeout=5, own_group=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        if sys.platform == "darwin" or sys.platform.startswith("linux"):
            directory = self.db.with_suffix(".db.lock.diag")
            acquired = json.loads((directory / "acquired.json").read_text())
            closed = json.loads((directory / "closed.json").read_text())
            self.assertEqual(acquired["operation"], "confirm_recovery")
            self.assertEqual(acquired["process"], closed["process"])
            self.assertEqual(acquired["attempt_id"], closed["attempt_id"])
        self.assertEqual(self.query("SELECT job_id, blocked_at FROM workspace_recoveries"), running_block)
        self.assertEqual(self.query("SELECT count(*) FROM workspace_blocks"), [(0,)])
        self.assertNotEqual(run_captured(command, timeout=5, own_group=False).returncode, 0)

        cli = self.client()
        self.assertEqual(cli.call("status", {"job_id": orphan})["failure_code"], "CLEANUP_UNCONFIRMED")
        subsequent = cli.submit()["job_id"]
        cli.wait(subsequent, {"completed"})
        self.assertEqual(self.query("SELECT count(*) FROM jobs"), [(2,)])
        self.assertEqual(cli.end(), 0)

    def recover(self, job, mock=True):
        args = [BINARY, "confirm-recovery"]
        if mock:
            args.append("--mock")
        return run_captured(
            [*args, "-c", str(self.path), "--confirmed-job", job], timeout=5, own_group=False,
        )

    def recovery_state(self):
        return {
            entry.name: entry.read_bytes()
            for entry in (self.root / "state").iterdir()
            if entry.is_file()
        }

    def arrange_blocked_jobs(self, count):
        client = self.client()
        jobs = []
        for _ in range(count + 1):
            job = client.submit()["job_id"]
            client.wait(job, {"completed"})
            jobs.append(job)
        self.assertEqual(client.end(), 0)
        with sqlite3.connect(self.db) as db:
            for job in jobs[:count]:
                db.execute(
                    "UPDATE jobs SET state='interrupted', failure_code='CLEANUP_UNCONFIRMED' WHERE id=?",
                    (job,),
                )
                db.execute(
                    "INSERT INTO workspace_blocks "
                    "SELECT id, workspace_id, workspace_path, workspace_identity, finished_at, failure_code "
                    "FROM jobs WHERE id=?", (job,),
                )
        return jobs

    def test_recovery_rejections_preserve_db(self):
        blocked, completed = self.arrange_blocked_jobs(1)
        with sqlite3.connect(self.db) as db:
            db.execute(
                "UPDATE jobs SET state='queued', finished_at=NULL WHERE id=?", (completed,),
            )
        expected = self.recovery_state()

        def reject(job=blocked, mock=True, diagnosis=b"No eligible workspace block"):
            result = self.recover(job, mock)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(diagnosis, result.stderr)
            self.assertEqual(result.stdout, b"")
            self.assertEqual(self.recovery_state(), expected)

        reject("bad-id")
        reject(str(uuid.uuid4()))
        reject(completed)
        reject(mock=False, diagnosis=b"backend_mismatch")
        start, alpha_and_rest = FIXTURE.split("[workspaces.alpha]\n", 1)
        _, other_workspaces = alpha_and_rest.split("[workspaces.beta]\n", 1)
        no_alpha = start + "[workspaces.beta]\n" + other_workspaces
        self.configure(no_alpha)
        reject()
        self.configure(no_alpha + '\n[workspaces.alpha]\npath="./alpha"\nallow_read=false\n')
        reject()
        self.configure(FIXTURE)
        old = self.root / "alpha.original"
        (self.root / "alpha").rename(old)
        (self.root / "alpha").mkdir(mode=0o700)
        reject()
        (self.root / "alpha").rmdir()
        old.rename(self.root / "alpha")

        journal = self.db.with_name(self.db.name + "-journal")
        journal.write_bytes(b"synthetic sidecar")
        journal.chmod(0o600)
        expected = self.recovery_state()
        reject(diagnosis=b"clean offline database")
        journal.unlink()

        with sqlite3.connect(self.db) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode=WAL").fetchone(), ("wal",))
        db.close()
        self.assertEqual(self.db.read_bytes()[18:20], b"\x02\x02")
        self.assertFalse(self.db.with_name(self.db.name + "-wal").exists())
        expected = self.recovery_state()
        reject(diagnosis=b"clean offline database")

        legacy = self.db.with_name("r37-legacy.db")
        ddl = (Path(__file__).resolve().parents[2] / "src/bridge/schema.sql").read_text()
        with sqlite3.connect(legacy) as db:
            db.executescript(ddl)
            db.execute("INSERT INTO bridge_instance VALUES (1, 'mock', zeroblob(32))")
            db.execute("PRAGMA user_version=2")
        db.close()
        legacy.chmod(0o600)
        legacy.with_suffix(".db.lock").touch(mode=0o600)
        self.configure(FIXTURE.replace("jobs.db", legacy.name))
        expected = self.recovery_state()
        reject(diagnosis=b"unsupported_schema_version")

        # The normal startup path remains responsible for migrating this DB.
        client = self.client()
        self.assertEqual(client.end(), 0)
        with sqlite3.connect(legacy) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (6,))
        db.close()

    def test_recovery_audit_rollback_and_individual_release(self):
        first, second, completed = self.arrange_blocked_jobs(2)
        result = self.recover(completed)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"No eligible workspace block", result.stderr)
        blocks = self.query("SELECT job_id, blocked_at FROM workspace_blocks ORDER BY job_id")

        for operation, table in (("INSERT", "workspace_recoveries"), ("DELETE", "workspace_blocks")):
            with sqlite3.connect(self.db) as db:
                db.execute(
                    f"CREATE TRIGGER fail_recovery BEFORE {operation} ON {table} "
                    "BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END"
                )
            before = self.recovery_state()
            result = self.recover(first)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"Cannot read or update workspace recovery records", result.stderr)
            self.assertEqual(self.recovery_state(), before)
            self.assertEqual(self.query("SELECT job_id, blocked_at FROM workspace_blocks ORDER BY job_id"), blocks)
            self.assertEqual(self.query("SELECT count(*) FROM workspace_recoveries"), [(0,)])
            with sqlite3.connect(self.db) as db:
                db.execute("DROP TRIGGER fail_recovery")

        result = self.recover(first)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.query("SELECT job_id, blocked_at FROM workspace_recoveries"),
                         [row for row in blocks if row[0] == first])
        self.assertEqual(self.query("SELECT job_id, blocked_at FROM workspace_blocks"),
                         [row for row in blocks if row[0] == second])
        self.assertEqual(self.query("SELECT state FROM jobs WHERE id=?", (first,)), [("interrupted",)])
        client = self.client()
        client.submit(error="ISOLATION_UNAVAILABLE")
        self.assertEqual(client.end(), 0)

    def test_mock_turn_identity_after_restart(self):
        client = self.client()
        first = client.submit()["job_id"]
        client.wait(first, {"completed"})
        self.assertEqual(client.end(), 0)

        def identifiers(job):
            [(thread, turn)] = self.query(
                "SELECT json_extract(s.handle, '$.thread_id'), "
                "json_extract(j.execution_report, '$.mock_turn_id') "
                "FROM jobs j JOIN sessions s ON s.head_job_id=j.id WHERE j.id=?", (job,),
            )
            self.assertEqual(str(uuid.UUID(thread)), thread)
            self.assertEqual(str(uuid.UUID(turn)), turn)
            return thread, turn

        thread, turn = identifiers(first)
        # A Phase 3 record from before R32 has no private mock turn field.
        # The session handle itself is the persisted format already in use.
        with sqlite3.connect(self.db) as db:
            db.execute(
                "UPDATE jobs SET execution_report=json_remove(execution_report, '$.mock_turn_id') "
                "WHERE id=?", (first,),
            )

        client = self.client()
        second = client.call("resume", {"parent_job_id": first, "prompt": "continue synthetic"})["job_id"]
        self.assertNotEqual(first, second)
        self.assertEqual(client.wait(second, {"completed"})["parent_job_id"], first)
        self.assertEqual(client.end(), 0)
        resumed_thread, resumed_turn = identifiers(second)
        self.assertEqual(resumed_thread, thread)
        self.assertNotEqual(resumed_turn, turn)

    def test_all_tool_annotations(self):
        client = self.client()
        tools = {item["name"]: item["annotations"]
                 for item in client.rpc("tools/list")["result"]["tools"]}
        read = {"readOnlyHint": True, "openWorldHint": False}
        start = {"readOnlyHint": False, "destructiveHint": True,
                 "idempotentHint": False, "openWorldHint": True}
        cancel = {"readOnlyHint": False, "destructiveHint": False,
                  "idempotentHint": True, "openWorldHint": False}
        expected = {f"codex_{name}": read for name in (
            "get_server_info", "health", "list_workspaces", "status", "result",
            "list", "log", "artifacts", "artifact_content",
        )}
        expected.update(
            codex_submit=start, codex_resume=start, codex_cancel=cancel,
            codex_invalidate_session={**cancel, "destructiveHint": True},
        )
        self.assertFalse(client.call("get_server_info")["invalidate_session_enabled"])
        client.call("invalidate_session", {"session_id": str(uuid.uuid4())}, error="CAPABILITY_UNAVAILABLE")
        self.assertEqual(tools, expected)
        self.assertEqual(client.end(), 0)

    def test_request_cancellation_and_max_prompt(self):
        self.configure(FIXTURE.replace("max_prompt_bytes = 128", "max_prompt_bytes = 65536"))
        cli = self.client()
        catalog = {item["name"]: item for item in cli.rpc("tools/list")["result"]["tools"]}
        declared = catalog["codex_submit"]["inputSchema"]
        self.assertEqual(declared["properties"]["prompt"]["maxLength"], 65536)
        self.assertEqual(set(declared["required"]), {"workspace_id", "prompt"})
        self.assertEqual(set(catalog["codex_submit"]["outputSchema"]["required"]), {"job_id", "status"})
        maximum = "界" * 21845 + "x"
        self.assertEqual(len(maximum.encode()), 65536)
        key = str(uuid.uuid4())
        args = {"workspace_id": "alpha", "prompt": maximum, "request_id": key}
        original = 3001
        cli.write({"jsonrpc": "2.0", "id": original, "method": "tools/call",
                   "params": {"name": "codex_submit", "arguments": args}})
        deadline = time.monotonic() + 8
        rows = []
        while time.monotonic() < deadline:
            rows = self.query("SELECT id FROM jobs WHERE request_id=?", (key,))
            if rows:
                break
            time.sleep(0.02)
        self.assertEqual(len(rows), 1)
        # At this synchronization point the commit has succeeded. The client
        # discards any original response and sends cancellation for its RPC ID.
        cli.write({"jsonrpc": "2.0", "method": "notifications/cancelled",
                   "params": {"requestId": original, "reason": "fixture response lost"}})
        replay_id = 3002
        cli.write({"jsonrpc": "2.0", "id": replay_id, "method": "tools/call",
                   "params": {"name": "codex_submit", "arguments": args}})
        for _ in range(2):
            reply = cli.receive()
            if reply.get("id") == replay_id:
                break
            self.assertEqual(reply.get("id"), original)
        body = reply["result"]["structuredContent"]
        self.assertEqual(str(uuid.UUID(body["job_id"])), rows[0][0])
        self.assertIn(body["status"], ("queued", "running", "completed"))
        self.assertEqual(self.query("SELECT count(*) FROM jobs WHERE request_id=?", (key,)), [(1,)])
        cli.submit(prompt=maximum + "x", error="INVALID_ARGUMENT")
        cli.wait(body["job_id"], {"completed"})
        self.assertEqual(cli.end(), 0)

    def test_backpressure_and_supervisor_failure(self):
        self.configure(FIXTURE.replace("max_queued = 3", "max_queued = 12")
                       .replace("queue_timeout_seconds = 5", "queue_timeout_seconds = 30"))
        cli = self.client()
        first = cli.submit()["job_id"]
        cli.wait(first, {"running"})
        rest = [cli.submit()["job_id"] for _ in range(10)]
        cli.stop_reading()
        self.assertFalse(cli.process.stdout.closed)
        for request in range(2000, 2064):
            cli.write({"jsonrpc": "2.0", "id": request, "method": "tools/list"})
        self.assertEqual(cli.captured.wait(timeout=14), 0)
        self.assertEqual(self.query("SELECT state FROM jobs WHERE id=?", (first,)), [("completed",)])
        self.assertEqual(self.query("SELECT count(*) FROM jobs WHERE id IN (%s) AND failure_code='CLIENT_DISCONNECTED'" %
                                    ",".join("?" for _ in rest), rest)[0][0] > 0, True)
        self.assertEqual(self.query("SELECT count(*) FROM workspace_blocks"), [(0,)])

        cli = self.client()
        with sqlite3.connect(self.db) as db:
            db.execute("CREATE TRIGGER integration_fault BEFORE INSERT ON jobs "
                       "BEGIN SELECT RAISE(ABORT, 'synthetic DB failure'); END;")
        cli.write({"jsonrpc": "2.0", "id": 80, "method": "tools/call", "params": {
            "name": "codex_submit", "arguments": {"workspace_id": "alpha", "prompt": "fault"},
        }})
        self.assertNotEqual(cli.captured.wait(timeout=8), 0)
        self.assertIn(b"Job supervisor stopped", cli.captured.stderr.exact())
        self.assertEqual(self.query("SELECT count(*) FROM jobs"), [(len(rest) + 1,)])

    def test_release(self):
        self.configure(FIXTURE.replace('path = "./beta"', 'path = "./beta"\nallow_agent_network = true'))
        cli = self.client()
        cli.submit(workspace="beta", error="ISOLATION_UNAVAILABLE")
        self.assertEqual(cli.end(), 0)
        self.configure(FIXTURE)
        cli = self.client()
        released = cli.submit(execution_profile="workspace-write")["job_id"]
        withheld = cli.submit(workspace="beta")["job_id"]
        cli.wait(released, {"completed"})
        cli.wait(withheld, {"completed"})
        self.assertEqual(cli.call("result", {"job_id": released})["release"], "released")
        hidden = cli.call("result", {"job_id": withheld})
        self.assertEqual(hidden["release"], "withheld")
        self.assertIsNone(hidden["final_response"])
        self.assertEqual(self.query("SELECT final_response FROM jobs WHERE id=?", (withheld,)), [("Synthetic mock result.",)])
        page = cli.call("log", {"job_id": released, "limit": 2})
        self.assertEqual([row["code"] for row in page["items"]], ["QUEUED", "RUNNING"])
        self.assertTrue(page["has_more"])
        self.assertEqual(cli.call("log", {"job_id": released, "after_seq": page["next_after_seq"]})["items"][0]["code"], "TERMINAL")
        cli.call("log", {"job_id": withheld}, "RELEASE_DISABLED")
        self.assertEqual(cli.end(), 0)
        self.configure(FIXTURE.replace("result_text = true", "result_text = false").replace(
            "[storage]", "[storage]\nretain_result = false").replace('logs = "summary"', 'logs = "disabled"'))
        cli = self.client()
        self.assertEqual(cli.call("result", {"job_id": released})["release"], "withheld")
        cli.call("log", {"job_id": released}, "RELEASE_DISABLED")
        new = cli.submit()["job_id"]
        cli.wait(new, {"completed"})
        self.assertEqual(self.query("SELECT final_response FROM jobs WHERE id=?", (new,)), [(None,)])
        self.assertEqual(self.query("SELECT final_response FROM jobs WHERE id=?", (released,)), [("Synthetic mock result.",)])
        self.assertEqual(cli.end(), 0)
        live = FIXTURE.replace("./state/jobs.db", "./state/managed.db")
        self.configure(live)
        cli = self.client(flags=("-c",))
        self.assertFalse(cli.call("health")["ready"])
        cli.submit(error="MODEL_SUBMISSION_DISABLED")
        self.assertEqual(cli.end(), 0)
        self.configure(live.replace("allow_write = true", "allow_write = true\nallow_model_submission = true"))
        cli = self.client(flags=("-c",))
        cli.submit(error="CAPABILITY_UNAVAILABLE")
        self.assertEqual(cli.end(), 0)
        with sqlite3.connect(self.root / "state/managed.db") as db:
            self.assertEqual(db.execute("SELECT count(*) FROM jobs").fetchone(), (0,))


if __name__ == "__main__":
    BINARY = sys.argv.pop(1)
    unittest.main(defaultTest=None if len(sys.argv) > 1 else "Bridge",
                  argv=[sys.argv[0], *(f"Bridge.{name}" for name in sys.argv[1:])])
