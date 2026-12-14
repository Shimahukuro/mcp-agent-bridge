"""Regression checks for positive-control gating and canary diagnostics."""

from pathlib import Path
from subprocess import CompletedProcess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import codex_mcp_client as fixture


def passed_observations():
    return b"".join(f"{key}=allowed\n".encode() for key in fixture.CANARY_FIELDS)


class SandboxCanaryTest(unittest.TestCase):
    def test_failed_positive_control_skips_sandbox(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "alpha").mkdir()
            (root / "codex-home" / "tmp").mkdir(parents=True)
            output = passed_observations().replace(b"tmp_write=allowed", b"tmp_write=denied")
            result = CompletedProcess([], 0, output, b"")
            with patch.object(fixture.socket, "socket"), patch.object(
                fixture, "run_captured", return_value=result
            ) as runner:
                with self.assertRaisesRegex(AssertionError, "positive control failed for read-only"):
                    fixture.check_sandbox_profiles(Path("/unused/codex"), root, {})
                runner.assert_called_once()
                self.assertEqual(runner.call_args.args[0][0], "/bin/sh")

    def test_missing_fixture_is_a_command_error(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            command = ["/bin/sh", "-c", fixture.CANARY_SCRIPT, "synthetic-check",
                       str(root), str(root), str(root), "read-only", "0"]
            result = fixture.run_captured(command, cwd=root, timeout=5)
            with self.assertRaisesRegex(AssertionError, "workspace_read.*No such file or directory"):
                fixture.canary_observations(result)

    def test_invalid_observations_are_rejected(self):
        good = passed_observations()
        for bad in (good + b"loopback=allowed\n", good.split(b"loopback=")[0],
                    good.replace(b"loopback=allowed", b"loopback=unknown")):
            with self.subTest(output=bad):
                with self.assertRaises(AssertionError):
                    fixture.canary_observations(CompletedProcess([], 0, bad, b""))


if __name__ == "__main__":
    unittest.main()
