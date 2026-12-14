"""Regression tests for the Python subprocess capture used by the MCP fixtures."""
import fcntl
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from process_capture import (
    CapturedProcess, CaptureCleanupError, CaptureOverflow, CaptureTimeout, WINDOW, run_captured,
)


class ProcessCaptureTest(unittest.TestCase):
    def test_drains_both_streams_with_bounded_diagnostics(self):
        script = r"""
import os, threading
def flood(fd):
    for _ in range(384):
        pending = memoryview(b'x' * 4096)
        while pending:
            pending = pending[os.write(fd, pending):]
thread = threading.Thread(target=flood, args=(2,))
os.write(1, b'stdout head\n')
os.write(2, b'stderr head\n')
thread.start()
flood(1)
thread.join()
os.write(1, b'stdout tail\n')
os.write(2, b'stderr tail\n')
"""
        with CapturedProcess([sys.executable, "-c", script], timeout=12) as process:
            self.assertEqual(process.wait(), 0, process.diagnostic())
            previews = (process.stdout.diagnostic(), process.stderr.diagnostic())
        for label, capture in zip((b"stdout", b"stderr"), previews):
            self.assertTrue(capture.startswith(label + b" head\n"))
            self.assertTrue(capture.endswith(label + b" tail\n"))
            self.assertIn(b"[omitted", capture)
            self.assertLess(len(capture), 2 * WINDOW + 100)

    def test_complete_output_rejects_overflow_that_hides_a_middle_marker(self):
        marker = b"synthetic/internal/path"
        script = "import sys; sys.stdout.buffer.write(bytes.fromhex(sys.argv[1]))"
        small = b"prefix " + marker + b" suffix"
        self.assertIn(marker, run_captured([sys.executable, "-c", script, small.hex()], timeout=5).stdout)
        script = """
import sys
stream = getattr(sys, sys.argv[1]).buffer
window = int(sys.argv[2])
stream.write(b'x' * window + bytes.fromhex(sys.argv[3]) + b'y' * window)
"""
        for stream in ("stdout", "stderr"):
            with self.subTest(stream=stream):
                with self.assertRaisesRegex(CaptureOverflow, f"{stream}: complete output exceeds") as error:
                    run_captured([sys.executable, "-c", script, stream, str(WINDOW), marker.hex()], timeout=5)
                diagnostic = str(error.exception).encode()
                self.assertIn(f"[omitted {len(marker)} bytes]".encode(), diagnostic)
                self.assertNotIn(marker, diagnostic)

    def test_kills_pipe_holders_after_direct_child_exits(self):
        script = r"""
import os, time
reader, writer = os.pipe()
if os.fork() == 0:
    os.close(reader)
    os.write(2, b'descendant has stderr\n')
    os.write(writer, b'1')
    os.close(writer)
    time.sleep(30)
    os._exit(99)
os.close(writer)
assert os.read(reader, 1) == b'1'
os.write(1, b'leader exiting\n')
os._exit(0)
"""
        started = time.monotonic()
        with self.assertRaises(CaptureTimeout) as error:
            run_captured([sys.executable, "-c", script], timeout=4)
        self.assertLess(time.monotonic() - started, 6)
        message = str(error.exception)
        self.assertIn("group signalled=True, status=0, reaped=True, pipes finished=True", message)
        self.assertIn("leader exiting", message)
        self.assertIn("descendant has stderr", message)

    def test_owned_group_after_normal_exit(self):
        self.check_owned_group("0")

    def test_owned_group_after_failed_exit(self):
        self.check_owned_group("23")

    def test_owned_group_after_timeout(self):
        self.check_owned_group("timeout")

    def check_owned_group(self, mode):
        script = r"""
import fcntl, os, sys, time
mode, path = sys.argv[1:]
reader, writer = os.pipe()
if os.fork() == 0:
    os.close(reader)
    with open(path, 'rb') as lease:
        fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        for fd in (0, 1, 2):
            os.close(fd)
        os.write(writer, b'1')
        os.close(writer)
        time.sleep(8)
    os._exit(99)
os.close(writer)
assert os.read(reader, 1) == b'1'
with open(path, 'rb') as probe:
    try:
        fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print('descendant holds lease', flush=True)
    else:
        raise AssertionError('descendant did not hold lease')
if mode == 'timeout':
    os.close(1)
    os.close(2)
    time.sleep(8)
else:
    os._exit(int(mode))
"""
        with tempfile.NamedTemporaryFile() as lease:
            argv = [sys.executable, "-c", script, mode, lease.name]
            started = time.monotonic()
            if mode == "timeout":
                with self.assertRaises(CaptureTimeout) as error:
                    run_captured(argv, timeout=3)
                self.assertIn("group confirmed=True", str(error.exception))
                self.assertIn("reaped=True", str(error.exception))
                self.assertIn("descendant holds lease", str(error.exception))
            else:
                result = run_captured(argv, timeout=3)
                self.assertEqual(result.returncode, int(mode))
                self.assertEqual(result.stdout, b"descendant holds lease\n")
            self.assertLess(time.monotonic() - started, 4)
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_unconfirmed_group_fails_even_when_leader_exits_successfully(self):
        with patch("process_capture.group_stopped", return_value=False):
            with self.assertRaisesRegex(CaptureCleanupError, "group stop unconfirmed"):
                run_captured([sys.executable, "-c", "pass"], timeout=1)


if __name__ == "__main__":
    unittest.main()
