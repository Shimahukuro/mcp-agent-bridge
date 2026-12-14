"""Regression checks for independently selected acceptance modes."""
from contextlib import ExitStack, redirect_stderr
from io import StringIO
from pathlib import Path
from subprocess import CompletedProcess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import codex_mcp_client as fixture


class AcceptanceModesTest(unittest.TestCase):
    def test_dispatch_runs_only_the_selected_check(self):
        commands = {
            "mock": "check",
            "managed-preflight": "check_managed_preflight",
            "sandbox-canaries": "check_r19",
            "executable-substitution": "check_executable_substitution",
        }
        for mode, selected in commands.items():
            with self.subTest(mode=mode), ExitStack() as stack:
                stack.enter_context(patch.object(fixture.sys, "platform", "darwin"))
                stack.enter_context(patch.object(fixture.platform, "machine", return_value="arm64"))
                checks = {name: stack.enter_context(patch.object(fixture, name))
                          for name in commands.values()}
                args = [mode, "/usr/bin/true"]
                expected = (Path("/usr/bin/true"),)
                if mode != "executable-substitution":
                    args.extend(["--codex", "/usr/bin/false"])
                    expected = (Path("/usr/bin/false"), *expected)
                fixture.main(args)
                for name, check in checks.items():
                    if name == selected:
                        check.assert_called_once()
                        self.assertEqual(check.call_args.args[:-1], expected)
                    else:
                        check.assert_not_called()

    def test_missing_cli_fails_before_fixture_preparation(self):
        with TemporaryDirectory() as directory:
            absent = str(Path(directory) / "missing")
            with patch.object(fixture.sys, "platform", "darwin"), patch.object(
                fixture.platform, "machine", return_value="arm64"
            ), patch.object(fixture.bridge_stdio, "synthetic_directory") as prepare, redirect_stderr(
                StringIO()
            ) as stderr, self.assertRaises(SystemExit) as error:
                fixture.main(["managed-preflight", "/usr/bin/true", "--codex", absent])
            self.assertEqual(error.exception.code, 2)
            self.assertIn("requires an existing approved CLI", stderr.getvalue())
            prepare.assert_not_called()

    def test_fixed_cli_checks_version_at_the_supplied_path(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            cli = root / "unused"
            cli.write_bytes(b"\xcf\xfa\xed\xfe")
            env = {"PATH": "/usr/bin:/bin"}
            with patch.object(fixture, "run_captured", return_value=CompletedProcess(
                [], 0, b"codex-cli 0.171.0-alpha.13.2\n", b""
            )) as run, self.assertRaisesRegex(RuntimeError, "require Codex CLI 0.159.2"):
                fixture.check_fixed_cli(cli, root, env)
            run.assert_called_once_with([str(cli), "--version"], env=env, cwd=root,
                                        timeout=15, check=True)


if __name__ == "__main__":
    unittest.main()
