"""Run setup commands on macOS using a synthetic Codex CLI and disposable data.

Build the release binaries first as described in the manual, then run
python3 -B scripts/tests/test_setup.py. No real login or model is used.
Pass PreflightTests to run just the pre-build checks without either binary.
"""
import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unicodedata
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "tests" / "fixtures"))
import bridge_stdio
from codex_mcp_client import write_substitution_schema

SCRIPT = ROOT / "scripts" / "setup.sh"
SUPPORT = ROOT / "target" / "release" / "mcp-agent-bridge-setup"
FAKE_CLI = r"""
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int exists(const char *home, const char *name) {
    char path[PATH_MAX];
    snprintf(path, sizeof path, "%s/%s", home, name);
    return access(path, F_OK) == 0;
}

int main(int argc, char **argv) {
    const char *home = getenv("CODEX_HOME");
    const char *host = getenv("HOME");
    const char *tmp = getenv("TMPDIR");
    char expected[PATH_MAX], path[PATH_MAX];
    if (!home || !host || !tmp || getenv("OPENAI_API_KEY") || argc < 2) return 20;
    snprintf(expected, sizeof expected, "%s/host-home", home);
    if (strcmp(expected, host) != 0) return 21;
    snprintf(expected, sizeof expected, "%s/tmp", home);
    if (strcmp(expected, tmp) != 0) return 22;
    if (strstr(argv[1], ".js")) { argv++; argc--; }
    if (strcmp(argv[1], "--version") == 0) {
        puts("codex-cli 0.172.0");
        return 0;
    }
    if (strcmp(argv[1], "app-server") == 0 && argc == 6) {
        const char *out = argv[5];
        if (exists(home, "fail-schema") || exists(home, "interrupt-schema") ||
            exists(home, "partial-schema")) {
            snprintf(path, sizeof path, "%s/ClientRequest.json", out);
            FILE *file = fopen(path, "w");
            if (!file) return 23;
            fputs("{}", file);
            fclose(file);
            if (exists(home, "interrupt-schema")) sleep(20);
            return exists(home, "partial-schema") ? 0 : 24;
        }
        execl("/bin/cp", "cp", "-R", SYNTHETIC_SCHEMA "/.", out, (char *)NULL);
        return 25;
    }
    if (strcmp(argv[1], "login") == 0 && argc == 3) {
        if (!exists(home, "auth.json")) return 26;
        if (exists(home, "pause-status")) {
            snprintf(path, sizeof path, "%s/status-entered", home);
            close(open(path, O_CREAT | O_WRONLY, 0600));
            for (int count = 0; count < 400 && exists(home, "pause-status"); count++) usleep(10000);
        }
        if (exists(home, "api-key-status")) {
            fputs("API key configured: synthetic-secret\n", stderr);
            return 0;
        }
        fputs("Logged in using ChatGPT\n", stderr);
        return 0;
    }
    if (strcmp(argv[1], "login") == 0 && argc == 2) {
        snprintf(path, sizeof path, "%s/auth.json", home);
        int fd = open(path, O_CREAT | O_WRONLY | O_EXCL, 0600);
        if (fd < 0) return 27;
        const char *fixture = "{\"token\":\"synthetic-secret\"}\n";
        ssize_t written = write(fd, fixture, strlen(fixture));
        close(fd);
        if (written != (ssize_t)strlen(fixture)) return 28;
        puts(fixture);  /* setup must keep raw CLI output private. */
        return 0;
    }
    return 29;
}
"""


class PreflightTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory(prefix="bridge preflight tests ")
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        tools = self.root / "tools"
        tools.mkdir()
        self.scratch = self.root / "temporary files"
        self.scratch.mkdir()
        self.script = self.root / "scripts" / "setup.sh"
        self.script.parent.mkdir()
        shutil.copy2(SCRIPT, self.script)
        self.env = {
            "PATH": str(tools),
            "TMPDIR": str(self.scratch),
            "CODEX_HOME": str(self.root / "existing codex home"),
            "OPENAI_API_KEY": "synthetic-secret",
        }
        self.tool("cat", "exec /bin/cat \"$@\"")
        self.platform("Darwin", "arm64")
        self.tool("rustc", 'test "$1" = --version && test "$RUSTUP_AUTO_INSTALL" = 0 && echo "rustc 1.99.1"')
        self.tool("cargo", """
            if [ "$1" = --version ]; then echo "cargo 1.99.1"; exit; fi
            test "$*" = "check --offline" &&
                test "$RUSTUP_AUTO_INSTALL" = 0 &&
                test "$CARGO_HOME" = "$PWD/cargo" &&
                test "$CARGO_TARGET_DIR" = "$PWD/target" &&
                /usr/bin/grep -q 'edition = "2024"' Cargo.toml &&
                test -f src/main.rs
        """)
        self.tool("xcode-select", 'test "$1" = -p')
        self.tool("cc", """
            if [ "$1" = --version ]; then echo "Apple clang version 21.0.0"; exit; fi
            test "$*" = "check.c -o check-c" &&
                /usr/bin/grep -q '#include <stdlib.h>' check.c &&
                /usr/bin/touch check-c && /bin/chmod +x check-c
        """)

    def tool(self, name, source, interpreter="/bin/sh", directory=None):
        path = (directory or self.root / "tools") / name
        path.write_text(f"#!{interpreter}\n{source}\n")
        path.chmod(0o700)
        return path

    def platform(self, os_name, arch):
        self.tool("uname", f'case "$1" in -s) echo {os_name};; -m) echo {arch};; esac')

    def launchers(self, npm=False):
        codex_kind = "Node.js script executable, ASCII text" if npm else "Mach-O 64-bit executable arm64"
        self.tool("file", f"""
            case "$2" in */codex) echo '{codex_kind}';; */node) echo 'Mach-O 64-bit executable arm64';; esac
        """)
        isolated = """
            test -z "${OPENAI_API_KEY-}" &&
                test "$HOME" = "$PWD/home" &&
                test "$CODEX_HOME" = "$PWD/codex" &&
                test "$TMPDIR" = "$PWD" || exit 1
        """
        if npm:
            launcher = self.tool("codex", "console.log('synthetic fixture');", "/usr/bin/env node")
            self.tool("node", isolated + f"""
                if [ "$*" = --version ]; then echo 'v26.14.0'; exit; fi
                test "$1" = "{launcher}" && test "$2" = --version && echo 'codex-cli 0.174.0'
            """)
        else:
            self.tool("codex", isolated + 'test "$*" = --version && echo "codex-cli 0.174.0"')

    def command(self, *args, code=0, cwd=None):
        self.assertFalse((self.root / "target").exists())
        result = subprocess.run(
            [self.script, *args], cwd=cwd or self.root, env=self.env, capture_output=True, text=True, timeout=15,
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, code, output)
        self.assertNotIn("synthetic-secret", output)
        self.assertEqual(list(self.scratch.iterdir()), [])
        return output

    def test_mock_checks_build_tools_without_codex_or_node(self):
        output = self.command("preflight", "--mock")
        for expected in ("Bash", "Rust 2024 Edition", "Apple clang", "省略", "合格"):
            self.assertIn(expected, output)

    def test_normal_requires_codex_and_reports_missing_build_tools(self):
        for name in ("rustc", "cargo", "cc"):
            (self.root / "tools" / name).unlink()
        output = self.command("preflight", code=1)
        for expected in ("Codex CLI が PATH にありません", "Rust を起動", "Cargo を起動", "C のコンパイル"):
            self.assertIn(expected, output)
        self.assertNotIn("合格", output)

    def test_broken_versions_and_compile_failures(self):
        self.tool("rustc", "exit 1")
        self.tool("cargo", "echo not-a-cargo-version")
        self.tool("cc", "exit 1")
        output = self.command("preflight", "--mock", code=1)
        for expected in ("Rust を起動", "Cargo を起動", "C のコンパイル"):
            self.assertIn(expected, output)

    def test_version_does_not_replace_edition_or_toolchain_check(self):
        self.tool("cargo", '[ "$*" = --version ] && echo "cargo 1.75.0"')
        self.tool("xcode-select", "exit 1")
        output = self.command("preflight", "--mock", code=1)
        self.assertIn("Rust 2024 Edition の型検査に失敗", output)
        self.assertIn("C のコンパイル", output)

    def test_rustup_uses_source_override_and_honors_environment(self):
        toolchains = self.root / "fixture toolchains"
        (self.root / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "override"\n')
        for name, version in (("default", "1.75.0"), ("override", "1.99.1")):
            bin_dir = toolchains / name / "bin"
            bin_dir.mkdir(parents=True)
            self.tool("rustc", f'test "$1" = --version && echo "rustc {version}"', directory=bin_dir)
            self.tool("cargo", f'''
                if [ "$1" = --version ]; then echo "cargo {version}"; exit; fi
                test "$*" = "check --offline" &&
                    test "$RUSTUP_AUTO_INSTALL" = 0 &&
                    test "$CARGO_HOME" = "$PWD/cargo" &&
                    test "$CARGO_TARGET_DIR" = "$PWD/target" &&
                    test "$RUSTC" = "{bin_dir}/rustc" &&
                    /usr/bin/grep -q 'edition = "2024"' Cargo.toml &&
                    test "{name}" = override
            ''', directory=bin_dir)
        self.tool("rustup", f'''
            test "$RUSTUP_AUTO_INSTALL" = 0 || exit 10
            channel=${{RUSTUP_TOOLCHAIN:-default}}
            if [ -z "${{RUSTUP_TOOLCHAIN-}}" ] && [ -f rust-toolchain.toml ]; then channel=override; fi
            tool=${{0##*/}}
            if [ "$tool" = rustup ]; then
                test "$1" = which || exit 11
                tool=$2
            fi
            program="{toolchains}/$channel/bin/$tool"
            test -x "$program" || exit 12
            if [ "${{0##*/}}" = rustup ]; then printf '%s\\n' "$program"; else exec "$program" "$@"; fi
        ''')
        for name in ("rustc", "cargo"):
            shim = self.root / "tools" / name
            shim.unlink()
            shim.symlink_to("rustup")
        other = self.root / "other directory"
        other.mkdir()
        output = self.command("preflight", "--mock", cwd=other)
        self.assertIn("rustc 1.99.1", output)
        self.assertIn("cargo 1.99.1", output)

        self.env["RUSTUP_TOOLCHAIN"] = "default"
        output = self.command("preflight", "--mock", code=1)
        self.assertIn("cargo 1.75.0", output)
        self.assertIn("Rust 2024 Edition の型検査に失敗", output)

        self.env["RUSTUP_TOOLCHAIN"] = "uninstalled"
        output = self.command("preflight", "--mock", code=1)
        self.assertIn("Rust を起動", output)
        self.assertIn("Cargo を起動", output)

    def test_unsupported_os_and_cpu(self):
        for os_name, arch, expected in (("Linux", "arm64", "OS は"), ("Darwin", "x86_64", "CPU は")):
            with self.subTest(os_name=os_name, arch=arch):
                self.platform(os_name, arch)
                output = self.command("preflight", "--mock", code=1)
                self.assertIn(expected, output)
                self.assertNotIn("Rust 2024 Edition", output)

    def test_os_or_cpu_detection_failure(self):
        self.tool("uname", "exit 1")
        self.assertIn("確認不能", self.command("preflight", code=1))

    def test_native_accepts_unverified_cli_version_without_node(self):
        self.launchers()
        output = self.command("preflight")
        self.assertIn("Codex CLI 0.174.0（版表示を確認）", output)
        self.assertNotIn("Node.js", output)
        self.assertIn("ネイティブ版では --node", self.command("preflight", "--node", "unused", code=1))

    def test_npm_requires_working_node(self):
        self.launchers(npm=True)
        self.assertIn("Node.js v26.14.0", self.command("preflight"))
        self.tool("node", "exit 1")
        self.assertIn("Node.js の実行", self.command("preflight", code=1))
        (self.root / "tools" / "node").unlink()
        self.assertIn("Node.js が PATH にありません", self.command("preflight", code=1))
        self.assertIn("省略", self.command("preflight", "--mock"))

    def test_explicit_cli_and_node_with_shebangless_symlink_target(self):
        custom = self.root / "explicit route"
        custom.mkdir()
        launcher = custom / "launcher.mjs"
        launcher.write_text("console.log('codex-cli 0.174.0');\n")
        entry = custom / "codex"
        entry.symlink_to(launcher.name)
        node = self.tool("custom-node", f'''
            if [ "$*" = --version ]; then echo 'v26.14.0'; exit; fi
            test "$1" = "{launcher}" && test "$2" = --version && echo 'codex-cli 0.174.0'
        ''', directory=custom)
        self.tool("file", """
            case "$2" in *.mjs|*/codex) echo 'ASCII text';; */custom-node) echo 'Mach-O 64-bit executable arm64';; esac
        """)
        self.assertIn("Codex CLI が PATH にありません", self.command("preflight", code=1))
        self.assertIn("Node.js が PATH にありません", self.command("preflight", "--codex", str(entry), code=1))
        options = ("--codex", str(entry), "--node", str(node))
        self.assertIn("Codex CLI 0.174.0", self.command("preflight", *options))

        # An executable link on PATH should work with no --codex override.
        launcher.chmod(0o700)
        (self.root / "tools" / "codex").symlink_to(entry)
        self.assertIn("Codex CLI 0.174.0", self.command("preflight", "--node", str(node)))

        launcher.write_text("#!/bin/sh\nexit 0\n")
        self.assertIn("形式を確認できません", self.command("preflight", *options, code=1))

    def test_wrapper_and_invalid_cli_version_are_rejected(self):
        self.launchers()
        self.tool("codex", "echo unexpected-output")
        self.assertIn("版を取得できません", self.command("preflight", code=1))
        self.tool("file", "echo 'POSIX shell script text executable'")
        self.assertIn("形式を確認できません", self.command("preflight", code=1))

    def test_help_and_invalid_arguments(self):
        self.assertIn("setup.sh preflight [--codex FILE] [--node FILE]", self.command("--help"))
        self.assertIn("setup.sh preflight --mock", self.command("preflight", "--help"))
        for options in (("--config", "ignored"), ("--mock", "--mock"), ("unknown",),
                        ("--codex",), ("--mock", "--node", "node"), ("--codex", "a", "--codex", "b")):
            with self.subTest(options=options):
                self.assertIn("setup.sh preflight", self.command("preflight", *options, code=2))


class SetupTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if sys.platform != "darwin":
            raise unittest.SkipTest("macOS is required")
        cls.work = tempfile.TemporaryDirectory(
            prefix="bridge setup tests ", dir=os.environ.get("MCP_SETUP_TEST_TMPDIR", "/private/tmp"),
        )
        cls.addClassCleanup(cls.work.cleanup)
        cls.base = Path(cls.work.name)
        fixture = cls.base / "synthetic schema"
        fixture.mkdir(mode=0o700)
        saved_umask = os.umask(0o077)
        try:
            write_substitution_schema(fixture)
        finally:
            os.umask(saved_umask)
        cls.cli = cls.base / "fake CLI"
        subprocess.run(
            ["/usr/bin/cc", "-Wall", "-Wextra", "-Werror",
             f'-DSYNTHETIC_SCHEMA="{fixture}"', "-x", "c", "-", "-o", str(cls.cli)],
            input=FAKE_CLI, text=True, check=True,
        )

    def setUp(self):
        self.workdir = self.base / self._testMethodName
        self.workdir.mkdir(mode=0o700)
        self.dest = self.workdir / "managed install"
        self.config = self.dest / "config.toml"
        self.private = self.dest / "private"
        self.home = self.private / "codex-home"
        self.schema = self.private / "app-server-schema"
        self.settings = self.home / "config.toml"
        self.auth = self.home / "auth.json"

    def command(self, *args, code=0, contains=None, env=None):
        result = subprocess.run(
            [str(SCRIPT), *map(str, args)], cwd=self.workdir, text=True,
            capture_output=True, timeout=15, env=env,
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, code, output)
        if contains:
            self.assertIn(contains, output)
        self.assertNotIn("synthetic-secret", output)
        return result.stdout

    def install(self):
        self.command("install", "--dest", self.dest, contains="配置しました")

    def set_routes(self, cli=None, node=None):
        # Literal strings preserve spaces; quoted table keys and comments
        # exercise the TOML parser rather than a line-oriented extractor.
        cli = cli or self.cli
        settings = self.config.read_text().replace(
            'executable = "/absolute/path/to/codex"', f"executable = '{cli}' # test",
        ).replace("[codex.approval]", '[codex."approval"]')
        if node:
            settings = settings.replace('version = "0.172.0"', f"version = '0.172.0'\ninterpreter = '{node}'")
        self.config.write_text(settings)

    def prepare_schema(self):
        self.install()
        self.set_routes()
        self.command("generate-schema", "--config", self.config, contains="保存しました")

    def prepare_settings(self):
        self.prepare_schema()
        self.command("generate-config", "--config", self.config, contains="保存しました")

    def wait_lock_record(self, directory, operation):
        path = directory / "acquired.json"
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if path.exists():
                record = json.loads(path.read_text())
                if record["operation"] == operation:
                    return record
            time.sleep(0.01)
        self.fail(f"no acquisition record for {operation}")

    def test_help_arguments_and_missing_binary(self):
        self.command("--help", contains="generate-schema")
        self.command("auth", "--help", contains="--login")
        self.command("install", "--dest", code=2)
        self.command("generate-config", "--config", "file", "--check", "--update", code=2)
        self.command("install", "--dest", self.dest, "--binary", self.workdir / "absent", code=1,
                     contains="ビルド済みの Bridge")
        self.assertFalse(self.dest.exists())
        self.command("install", "--dest", self.dest, "--binary", "/usr/bin/true", code=1,
                     contains="実行ファイルとして確認できません")
        self.assertFalse(self.dest.exists())

    def test_layout_resume_and_separate_mock(self):
        self.install()
        self.assertFalse(list(self.workdir.glob("managed install.setup.*")))
        original = self.config.read_bytes()
        self.assertEqual(stat.S_IMODE(self.config.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.home.stat().st_mode), 0o700)
        self.command("install", "--dest", self.dest, contains="配置済み")
        self.assertEqual(self.config.read_bytes(), original)
        self.command("setup-mock", "--dest", self.dest, code=1, contains="種類")
        mock = self.workdir / "isolated mock"
        out = self.command("setup-mock", "--dest", mock, contains="--mock")
        self.assertIn(str(mock / "config.toml"), out)
        self.assertIn("schema_version = 2", (mock / "config.toml").read_text())
        self.assertTrue((mock / "workspaces" / "audit").is_dir())
        self.assertFalse((mock / "private" / "codex-home" / "auth.json").exists())
        self.command("setup-mock", "--dest", mock, contains="配置済み")
        with patch.object(bridge_stdio, "BINARY", str(mock / "bin" / "mcp-agent-bridge")):
            client = bridge_stdio.Client(mock / "config.toml", cwd=self.workdir)
            self.addCleanup(client.close)
            client.initialize()
            self.assertTrue(client.call("health")["ready"])
            job = client.submit(workspace="sandbox")["job_id"]
            client.wait(job, {"completed"})
            result = client.call("result", {"job_id": job})
            self.assertEqual(result["backend"], "mock")
            self.assertEqual(result["final_response"], "Synthetic mock result.")
            self.assertEqual(client.end(), 0)

    def test_partial_install_and_unsafe_paths(self):
        self.dest.mkdir(mode=0o700)
        sentinel = self.dest / "config.toml"
        sentinel.write_text("untouched\n")
        self.command("install", "--dest", self.dest, code=1, contains="配置完了")
        self.assertEqual(sentinel.read_text(), "untouched\n")
        linked = self.workdir / "linked"
        linked.symlink_to(self.dest, target_is_directory=True)
        self.command("install", "--dest", linked, code=1, contains="リンク")
        shared = self.workdir / "shared"
        shared.mkdir(mode=0o777)
        shared.chmod(0o777)
        self.command("install", "--dest", shared / "install", code=1, contains="安全でない")
        self.assertFalse((shared / "install").exists())

    def test_cli_discovery_native_npm_and_shell_wrapper(self):
        self.install()
        bindir = self.workdir / "fake bin"
        bindir.mkdir(mode=0o700)
        (bindir / "codex").symlink_to(self.cli)
        env = dict(os.environ, PATH=f'{bindir}:{os.environ["PATH"]}', OPENAI_API_KEY="synthetic-secret")
        self.command("check-codex", "--config", self.config, contains="ネイティブ版", env=env)
        self.command("check-codex", "--config", self.config, "--codex", "fake bin/codex",
                     contains=str(bindir / "codex"), env=env)
        launcher = bindir / "npm launcher.js"
        launcher.write_text("#!/usr/bin/env node\n")
        self.command("check-codex", "--config", self.config, "--codex", launcher,
                     "--node", self.cli, contains="interpreter =", env=env)
        wrapper = bindir / "shell wrapper.js"
        wrapper.write_text("#!/bin/sh\nexit 0\n")
        self.command("check-codex", "--config", self.config, "--codex", wrapper,
                     "--node", self.cli, code=1, contains="起動形式")
        hop = self.dest / "workspaces" / "sandbox" / "CLI hop"
        hop.symlink_to(self.cli)
        outside_link = bindir / "outside link"
        outside_link.symlink_to(hop)
        self.command("check-codex", "--config", self.config, "--codex", outside_link,
                     code=1, contains="Workspace")
        self.set_routes(launcher, self.cli)
        self.command("generate-schema", "--config", self.config, contains="保存しました")

    def test_schema_failed_partial_invalid_version_and_reuse(self):
        self.install()
        self.set_routes()
        saved = self.config.read_text()
        self.config.write_text(saved.replace("0.172.0", "0.999.0"))
        self.command("generate-schema", "--config", self.config, code=1, contains="実測版")
        self.config.write_text(saved)
        for mode, message in (("fail-schema", "生成できません"), ("partial-schema", "機械可読スキーマ")):
            marker = self.home / mode
            marker.touch()
            self.command("generate-schema", "--config", self.config, code=1, contains=message)
            self.assertFalse(self.schema.exists())
            self.assertFalse(list(self.private.glob("app-server-schema.setup.*")))
            marker.unlink()
        self.command("generate-schema", "--config", self.config, contains="保存しました")
        original = (self.schema / "ClientRequest.json").read_bytes()
        self.command("generate-schema", "--config", self.config, contains="生成済み")
        self.assertEqual((self.schema / "ClientRequest.json").read_bytes(), original)
        (self.schema / ".bridge-schema").write_text("other route\n")
        self.command("generate-schema", "--config", self.config, code=1, contains="保持")
        self.assertEqual((self.schema / "ClientRequest.json").read_bytes(), original)

    def test_interrupted_schema_can_restart_in_new_shell(self):
        self.install()
        self.set_routes()
        marker = self.home / "interrupt-schema"
        marker.touch()
        proc = subprocess.Popen(
            [SCRIPT, "generate-schema", "--config", self.config], cwd=self.workdir,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
        )
        try:
            limit = time.monotonic() + 5
            while not list(self.private.glob("app-server-schema.setup.*/schema/ClientRequest.json")):
                if proc.poll() is not None or time.monotonic() > limit:
                    self.fail("synthetic schema did not reach the write")
                time.sleep(0.01)
            os.killpg(proc.pid, signal.SIGTERM)
            proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0)
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
            proc.communicate(timeout=5)
        self.assertFalse(self.schema.exists())
        self.assertFalse(list(self.private.glob("app-server-schema.setup.*")))
        marker.unlink()
        self.command("generate-schema", "--config", self.config, contains="保存しました")

    def test_config_creation_update_busy_and_render_failure(self):
        self.prepare_schema()
        self.command("generate-config", "--config", self.config, "--check", code=1)
        self.assertFalse(self.settings.exists())
        self.command("generate-config", "--config", self.config, contains="保存しました")
        original = self.settings.read_bytes()
        identity = self.settings.stat().st_ino
        self.command("generate-config", "--config", self.config, "--check", contains="確認")
        self.command("generate-config", "--config", self.config, contains="確認")
        self.assertEqual(self.settings.stat().st_ino, identity)
        saved = self.config.read_text()
        self.config.write_text("unexpected_key = true\n" + saved)
        self.command("generate-config", "--config", self.config, "--update", code=1, contains="生成できません")
        self.assertEqual(self.settings.read_bytes(), original)
        new_workspace = self.dest / "workspaces" / "extra"
        new_workspace.mkdir(mode=0o700)
        self.config.write_text(saved + '\n[workspaces.extra]\npath = "./workspaces/extra"\nproject_id = "extra"\n')
        self.command("generate-config", "--config", self.config, code=1, contains="保持")
        with (self.private / "data" / "jobs.db.lock").open("r+") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.command("generate-config", "--config", self.config, "--update", code=1, contains="ロック")
            self.assertEqual(self.settings.read_bytes(), original)
        self.command("generate-config", "--config", self.config, "--update", contains="保存しました")
        self.assertIn(str(new_workspace).encode(), self.settings.read_bytes())

    def test_auth_explicit_login_resume_permissions_and_no_output_leak(self):
        self.prepare_settings()
        self.command("auth", "--config", self.config, code=1, contains="auth.json がありません")
        self.assertFalse(self.auth.exists())
        self.command("auth", "--config", self.config, "--login", contains="権限 (0600)")
        content = self.auth.read_bytes()
        self.command("auth", "--config", self.config, "--status", contains="ChatGPT 認証")
        self.command("auth", "--config", self.config, "--login", code=1, contains="すでに")
        self.assertEqual(self.auth.read_bytes(), content)
        marker = self.home / "api-key-status"
        marker.touch()
        self.command("auth", "--config", self.config, "--status", code=1, contains="保持")
        marker.unlink()
        self.auth.chmod(0o644)
        self.command("auth", "--config", self.config, "--status", code=1, contains="権限")
        self.command("auth", "--config", self.config, "--repair-permissions", contains="0600")
        self.assertEqual(self.auth.read_bytes(), content)
        self.assertEqual(stat.S_IMODE(self.auth.stat().st_mode), 0o600)

    def test_toml_injection_and_links_never_write_to_external_files(self):
        self.prepare_settings()
        saved = self.config.read_text()
        target = self.workdir / "outside config"
        target.write_text("unchanged\n")
        self.settings.unlink()
        self.settings.symlink_to(target)
        self.command("generate-config", "--config", self.config, "--update", code=1, contains="リンク")
        self.assertEqual(target.read_text(), "unchanged\n")
        self.settings.unlink()
        self.command("generate-config", "--config", self.config)
        self.auth.symlink_to(target)
        self.command("auth", "--config", self.config, "--repair-permissions", code=1, contains="リンク")
        self.command("auth", "--config", self.config, "--login", code=1, contains="すでに")
        self.assertEqual(target.read_text(), "unchanged\n")
        injection = self.workdir / "shell-sentinel"
        self.config.write_text(saved.replace(f"'{self.cli}'", f"'$(touch {injection})'"))
        self.command("generate-schema", "--config", self.config, code=1, contains="起動経路")
        self.assertFalse(injection.exists())
        self.config.write_text(saved.replace('"./private/codex-home"', f"'{self.workdir}'"))
        self.command("auth", "--config", self.config, "--login", code=1, contains="private/")

    def test_case_aliases_cover_workspaces_routes_and_management_paths(self):
        self.install()
        alias = self.dest / "PRIVATE"
        if not alias.exists() or not alias.samefile(self.private):
            self.skipTest("requires a case-insensitive test volume")
        # The candidate schema leaf does not exist, but its physical parent does.
        self.set_routes()
        saved = self.config.read_text()
        self.config.write_text(saved.replace('"./private/', '"./PRIVATE/'))
        self.command("generate-schema", "--config", self.config, contains="保存しました")
        self.command("install", "--dest", self.dest.with_name("MANAGED INSTALL"), contains="配置済み")
        self.config.write_text(saved.replace('"./workspaces/sandbox"', '"./PRIVATE/data/logs"'))
        self.command("check-codex", "--config", self.config, code=1, contains="重なっています")
        for old, new in (
            ('"./private/app-server-schema"', '"./PRIVATE/CODEX-HOME/child"'),
            ('"./private/data/jobs.db"', '"./PRIVATE/CODEX-HOME/jobs.db"'),
            ('"./private/data/logs"', '"./PRIVATE/DATA"'),
        ):
            with self.subTest(path=old):
                self.config.write_text(saved.replace(old, new))
                self.command("generate-schema", "--config", self.config, code=1, contains="分けてください")
        self.config.write_text(saved)
        hop = self.dest / "workspaces" / "sandbox" / "alias-cli"
        hop.symlink_to(self.cli)
        alias_hop = self.dest / "workspaces" / "SANDBOX" / hop.name
        self.command("check-codex", "--config", self.config, "--codex", alias_hop,
                     code=1, contains="Workspace")
        launcher = self.workdir / "launcher.js"
        launcher.write_text("#!/usr/bin/env node\n")
        self.command("check-codex", "--config", self.config, "--codex", launcher, "--node", alias_hop,
                     code=1, contains="Workspace")
        alternate_cli = self.cli.with_name(self.cli.name.swapcase())
        self.assertTrue(alternate_cli.samefile(self.cli))
        self.command("check-codex", "--config", self.config, "--codex", alternate_cli,
                     contains=f'executable = "{self.cli}"')
        self.config.write_text(saved.replace(str(self.cli), str(alternate_cli)))
        self.command("generate-schema", "--config", self.config, code=1, contains="実際の表記")

    def test_distinct_case_sensitive_siblings(self):
        lower = self.workdir / "workspace"
        upper = self.workdir / "WORKSPACE"
        lower.mkdir(mode=0o700)
        if upper.exists():
            self.skipTest("requires a case-sensitive test volume")
        upper.mkdir(mode=0o700)
        self.assertFalse(lower.samefile(upper))
        self.install()
        # The helper may accept distinct directories even though the core
        # deliberately applies a conservative case-folded prefix check.
        config = self.config.read_text().replace('"./workspaces/sandbox"', f'"{lower}"')
        self.config.write_text(config + f'\n[workspaces.distinct]\npath = "{upper}"\nproject_id = "distinct"\n')
        result = subprocess.run([SUPPORT, "route", self.config, self.cli, "", ""], capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_unicode_alias_cannot_register_the_same_workspace_twice(self):
        self.install()
        self.set_routes()
        name = "Café"
        alternate = unicodedata.normalize("NFD", name)
        parent = self.dest / "workspaces"
        original = parent / name
        original.mkdir(mode=0o700)
        alias = parent / alternate
        if not alias.exists() or not alias.samefile(original):
            self.skipTest("requires a normalization-insensitive test volume")
        self.config.write_text(
            self.config.read_text().replace('"./workspaces/sandbox"', f'"./workspaces/{name}"')
            + f'\n[workspaces.alias]\npath = "./workspaces/{alternate}"\nproject_id = "alias"\n'
        )
        self.command("check-codex", "--config", self.config, code=1, contains="重なっています")

    def test_bridge_process_locks_all_auth_modes_and_settings_update(self):
        self.prepare_settings()
        with patch.object(bridge_stdio, "BINARY", str(self.dest / "bin" / "mcp-agent-bridge")):
            client = bridge_stdio.Client(self.config, flags=("--config",), cwd=self.workdir)
            self.addCleanup(client.close)
            client.initialize()
            diagnostic_dir = self.private / "data/jobs.db.lock.diag"
            owner = self.wait_lock_record(diagnostic_dir, "serve")
            self.command("generate-config", "--config", self.config, "--check")
            for mode in ("--status", "--login", "--repair-permissions"):
                self.command("auth", "--config", self.config, mode, code=1, contains="jobs.db.lock")
                self.assertFalse(self.auth.exists())
            self.command("generate-config", "--config", self.config, "--update", code=1, contains="jobs.db.lock")
            contender = json.loads((diagnostic_dir / "contended.json").read_text())
            self.assertEqual(contender["operation"], "update_config")
            self.assertEqual(contender["holder_observation"]["recorded_acquirer"], owner)
            self.assertEqual(contender["holder_observation"]["status"], "recorded_acquirer")
            self.assertEqual(client.end(), 0)
        self.command("auth", "--config", self.config, "--login", contains="0600")

    def test_auth_status_excludes_settings_update_with_same_or_different_db(self):
        self.prepare_settings()
        self.command("auth", "--config", self.config, "--login")
        pause = self.home / "pause-status"
        pause.touch()
        alternate = self.dest / "alternate.toml"
        alternate.write_text(self.config.read_text().replace("/jobs.db", "/alternate.db"))
        proc = subprocess.Popen([SCRIPT, "auth", "--config", self.config, "--status"],
                                cwd=self.workdir, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 3
            while not (self.home / "status-entered").exists():
                self.assertTrue(proc.poll() is None and time.monotonic() < deadline)
                time.sleep(0.01)
            auth_diagnostic = self.home / ".bridge-auth.lock.diag"
            owner = self.wait_lock_record(auth_diagnostic, "auth_status")
            self.command("generate-config", "--config", self.config, "--update", code=1, contains="jobs.db.lock")
            self.command("generate-config", "--config", alternate, "--update", code=1, contains=".bridge-auth.lock")
            contender = json.loads((auth_diagnostic / "contended.json").read_text())
            alternate_diagnostic = self.private / "data/alternate.db.lock.diag"
            acquired = json.loads((alternate_diagnostic / "acquired.json").read_text())
            closed = json.loads((alternate_diagnostic / "closed.json").read_text())
            self.assertEqual(contender["holder_observation"]["recorded_acquirer"], owner)
            self.assertEqual(contender["operation_id"], acquired["operation_id"])
            self.assertEqual(contender["process"], acquired["process"])
            self.assertNotEqual(contender["attempt_id"], acquired["attempt_id"])
            self.assertEqual(acquired["attempt_id"], closed["attempt_id"])
            self.assertEqual(closed["operation_id"], acquired["operation_id"])
        finally:
            pause.unlink()
            _, stderr = proc.communicate(timeout=8)
        self.assertEqual(proc.returncode, 0, stderr)
        self.command("generate-config", "--config", alternate, "--update")

    def test_core_rejects_bad_config_before_generating_or_changing_auth(self):
        self.install()
        original = self.config.read_text()
        for invalid in (
            original.replace("schema_version = 2", "schema_version = 3"),
            original.replace('project_id = "sandbox"', '# missing v2 project_id'),
            "unexpected_key = true\n" + original,
        ):
            self.config.write_text(invalid)
            self.command("generate-schema", "--config", self.config, code=1, contains="Bridge が専用設定を生成できません")
            self.assertFalse(self.schema.exists())
            self.assertFalse(list(self.dest.glob(".preflight.*")))
        self.config.write_text(original)
        self.set_routes()
        self.command("generate-schema", "--config", self.config)
        saved = self.config.read_text()
        self.config.write_text("unexpected_key = true\n" + saved)
        self.command("generate-config", "--config", self.config, code=1, contains="生成できません")
        self.command("auth", "--config", self.config, "--login", code=1, contains="生成できません")
        self.assertFalse((self.private / "data" / "jobs.db.lock").exists())
        self.assertFalse(self.auth.exists())

    def test_v1_preflight_accepts_core_defaults_and_an_absent_schema(self):
        self.install()
        config = self.config.read_text().replace("schema_version = 2", "schema_version = 1")
        config = config.replace('project_id = "sandbox"\n', "")
        config = config.replace("default_timeout_seconds = 600\n", "")
        config = config.replace("max_bytes = 1073741824\n", "")
        self.config.write_text(config)
        self.command("check-codex", "--config", self.config, "--codex", self.cli, contains="ネイティブ版")
        self.assertFalse(self.schema.exists())
        self.assertEqual(self.config.read_text(), config)
        self.assertFalse(list(self.dest.glob(".preflight.*")))

    def test_support_error_after_complete_nul_output_is_detected(self):
        self.install()
        self.set_routes()
        copy = self.workdir / "shim"
        (copy / "scripts").mkdir(parents=True)
        script = copy / "scripts" / "setup.sh"
        shutil.copy2(SCRIPT, script)
        bin_dir = copy / "target" / "release"
        bin_dir.mkdir(parents=True)
        shim = r'''
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let status = std::process::Command::new(std::env::var_os("REAL_SUPPORT").unwrap())
        .args(&args).status().unwrap();
    if status.success() && args.first() == std::env::var_os("FAIL_FIELDS").as_ref() {
        std::process::exit(99);
    }
    std::process::exit(status.code().unwrap_or(1));
}
'''
        subprocess.run(["rustc", "--edition=2024", "-o", bin_dir / SUPPORT.name, "-"],
                       input=shim, text=True, check=True)
        for step, message in (("context", "設定を読み込めません"), ("configured-route", "起動経路を確認できません")):
            env = dict(os.environ, REAL_SUPPORT=str(SUPPORT), FAIL_FIELDS=step)
            result = subprocess.run([script, "generate-schema", "--config", self.config],
                                    env=env, cwd=self.workdir, capture_output=True, text=True, timeout=15)
            self.assertEqual(result.returncode, 1)
            self.assertIn(message, result.stderr)
            self.assertFalse(self.schema.exists())

    def test_exclusive_publication_preserves_existing_destination(self):
        prepared = self.workdir / "prepared"
        prepared.mkdir(mode=0o700)
        (prepared / "new").touch()
        self.dest.mkdir(mode=0o700)
        sentinel = self.dest / "original"
        sentinel.write_text("retained")
        result = subprocess.run([SUPPORT, "publish", prepared, self.dest], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sentinel.read_text(), "retained")
        self.assertTrue((prepared / "new").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
