"""Bounded capture and teardown for Unix-only synthetic test subprocesses."""
import os
import queue
import select
import selectors
import signal
import subprocess
import sys
import threading
import time

from process_group import group_stopped, leader_exited, require_group_support

WINDOW = 32 * 1024
MAX_LINE = 512 * 1024
POLL = 0.025


class Capture:
    def __init__(self):
        self._head = bytearray()
        self._tail = bytearray()
        self._total = 0
        self._lock = threading.Lock()

    def append(self, chunk):
        with self._lock:
            self._total += len(chunk)
            prefix = min(len(chunk), WINDOW - len(self._head))
            self._head.extend(chunk[:prefix])
            self._tail.extend(chunk[prefix:])
            del self._tail[:max(0, len(self._tail) - WINDOW)]

    def diagnostic(self):
        with self._lock:
            skipped = self._total - len(self._head) - len(self._tail)
            marker = f"\n[omitted {skipped} bytes]\n".encode() if skipped else b""
            return bytes(self._head) + marker + bytes(self._tail)

    def exact(self):
        with self._lock:
            if self._total > len(self._head) + len(self._tail):
                raise CaptureOverflow(f"complete output exceeds {2 * WINDOW} bytes ({self._total} bytes received)")
            return bytes(self._head) + bytes(self._tail)


class CaptureOverflow(RuntimeError):
    pass


class CaptureTimeout(RuntimeError):
    pass


class CaptureCleanupError(RuntimeError):
    pass


class CapturedProcess:
    def __init__(self, argv, *, timeout, cwd=None, env=None, own_group=True, lines=False):
        self.deadline = time.monotonic() + timeout
        self.work_deadline = self.deadline - min(1.0, timeout / 4)
        self.own_group = own_group
        if own_group:
            require_group_support()
        self.process = subprocess.Popen(
            argv, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, bufsize=0, start_new_session=own_group,
        )
        self.stdout = Capture()
        self.stderr = Capture()
        self.lines = queue.Queue(maxsize=16) if lines else None
        self.line_problem = None
        self.read_problem = None
        self.finished = threading.Event()
        self.halt = threading.Event()
        self.pause = threading.Event()
        self.paused = threading.Event()
        self.group_signalled = False
        self.group_confirmed = False
        self.group_problem = None
        self.reader = threading.Thread(target=self._read, daemon=True)
        try:
            os.set_blocking(self.process.stdin.fileno(), False)
            self.reader.start()
        except BaseException:
            try:
                self._kill()
                until = min(self.deadline, time.monotonic() + 1)
                self._wait(until)
            finally:
                for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
                    stream.close()
            raise

    def _read(self):
        pending = bytearray()
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(self.process.stdout, selectors.EVENT_READ, self.stdout)
                selector.register(self.process.stderr, selectors.EVENT_READ, self.stderr)
                while selector.get_map() and not self.halt.is_set():
                    if self.pause.is_set() and not self.paused.is_set():
                        if self.process.stdout in selector.get_map():
                            selector.unregister(self.process.stdout)
                        self.paused.set()
                    for key, _ in selector.select(POLL):
                        chunk = os.read(key.fd, 8192)
                        if not chunk:
                            selector.unregister(key.fd)
                            continue
                        key.data.append(chunk)
                        if key.data is self.stdout and self.lines is not None and not self.line_problem:
                            pending.extend(chunk)
                            while (newline := pending.find(b"\n")) >= 0:
                                if newline >= MAX_LINE:
                                    self.line_problem = "protocol output frame exceeds 512 KiB"
                                    break
                                try:
                                    self.lines.put_nowait(bytes(pending[:newline + 1]))
                                except queue.Full:
                                    self.line_problem = "protocol output queue is full"
                                    break
                                del pending[:newline + 1]
                            if len(pending) >= MAX_LINE:
                                self.line_problem = "protocol output frame exceeds 512 KiB"
                            if self.line_problem:
                                pending.clear()
                if pending:
                    self.line_problem = "incomplete protocol output frame"
        except (OSError, ValueError) as error:
            self.read_problem = str(error)
        finally:
            self.finished.set()

    def diagnostic(self):
        return ("stdout:\n" + self.stdout.diagnostic().decode(errors="replace")
                + "\nstderr:\n" + self.stderr.diagnostic().decode(errors="replace"))

    def read_line(self, timeout):
        until = min(self.work_deadline, time.monotonic() + timeout)
        while True:
            if self.line_problem or self.read_problem:
                raise RuntimeError(f"{self.line_problem or self.read_problem}\n{self.diagnostic()}")
            if self.finished.is_set() and self.lines.empty():
                raise RuntimeError(f"child stdout closed\n{self.diagnostic()}")
            remaining = until - time.monotonic()
            if remaining <= 0:
                raise CaptureTimeout(f"protocol output deadline exceeded\n{self.diagnostic()}")
            try:
                return self.lines.get(timeout=min(POLL, remaining))
            except queue.Empty:
                pass

    def write(self, data):
        fd = self.process.stdin.fileno()
        pending = memoryview(data)
        while pending:
            remaining = self.work_deadline - time.monotonic()
            if remaining <= 0:
                raise CaptureTimeout(f"protocol input deadline exceeded\n{self.diagnostic()}")
            if select.select([], [fd], [], min(POLL, remaining))[1]:
                try:
                    pending = pending[os.write(fd, pending):]
                except BlockingIOError:
                    pass

    def stop_reading_stdout(self):
        self.pause.set()
        until = min(self.work_deadline, time.monotonic() + 2)
        while not (self.paused.is_set() or self.finished.is_set()):
            if time.monotonic() >= until:
                raise CaptureTimeout("failed to pause stdout capture")
            self.paused.wait(POLL)

    def _wait(self, until):
        while True:
            try:
                if self.group_problem is not None:
                    return None
                if self.read_problem:
                    self._kill()
                if self.own_group and self.process.returncode is None:
                    if self.finished.is_set() and not self.group_signalled and leader_exited(self.process.pid):
                        self._kill()
                    if self.group_signalled and not self.group_confirmed:
                        self.group_confirmed = group_stopped(self.process.pid, until)
            except OSError as error:
                self.group_problem = error
                return None
            if self.group_confirmed or (not self.own_group and (self.finished.is_set() or self.group_signalled)):
                status = self.process.poll()
                if self.finished.is_set() and status is not None:
                    return status
            remaining = until - time.monotonic()
            if remaining <= 0:
                return None
            time.sleep(min(POLL, remaining))

    def _kill(self):
        if self.group_signalled or self.group_problem is not None:
            return
        if self.process.returncode is not None:
            if self.own_group:
                self.group_problem = CaptureCleanupError("group leader was already reaped")
            return
        try:
            if self.own_group:
                # Verify ownership without allowing Popen to reap the leader.
                leader_exited(self.process.pid)
                os.killpg(self.process.pid, signal.SIGKILL)
            else:
                # The surrounding Rust runner owns the shared group.
                self.process.kill()
        except ProcessLookupError:
            pass
        except PermissionError as error:
            if not (self.own_group and sys.platform == "darwin"):
                self.group_problem = error
                return
            # Darwin can return EPERM for zombie-only groups. The group still
            # has to pass independent verification before reaping the leader.
        except OSError as error:
            self.group_problem = error
            return
        self.group_signalled = True

    def wait(self, timeout=None):
        until = self.work_deadline
        if timeout is not None:
            until = min(until, time.monotonic() + timeout)
        status = self._wait(until)
        if self.group_problem is not None:
            raise CaptureCleanupError(f"process group cleanup failed: {self.group_problem}\n{self.diagnostic()}")
        if status is None:
            self._kill()
            status = self._wait(min(self.deadline, time.monotonic() + 1))
            raise CaptureTimeout(
                f"child deadline exceeded (group signalled={self.group_signalled if self.own_group else 'outer runner'}, "
                f"status={status}, reaped={self.process.returncode is not None}, "
                f"pipes finished={self.finished.is_set()}, "
                f"group confirmed={self.group_confirmed if self.own_group else 'outer runner'})\n{self.diagnostic()}"
            )
        if self.read_problem or self.line_problem:
            raise RuntimeError(f"{self.read_problem or self.line_problem}\n{self.diagnostic()}")
        return status

    def close(self):
        self._kill()
        until = min(self.deadline, time.monotonic() + 1)
        self._wait(until - 2 * POLL)
        if self.own_group and not self.group_confirmed:
            # The run has failed and will never signal this ID again. Reap an
            # already exited direct child even when group verification failed.
            self.group_problem = self.group_problem or CaptureCleanupError("group stop unconfirmed")
            self.process.poll()
        self.halt.set()
        self.reader.join(max(0, until - time.monotonic()))
        if not self.reader.is_alive():
            for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
                stream.close()
        if self.group_problem is not None:
            raise CaptureCleanupError(f"process group cleanup failed: {self.group_problem}\n{self.diagnostic()}")
        if self.process.returncode is None or self.reader.is_alive():
            raise CaptureTimeout(f"child cleanup incomplete\n{self.diagnostic()}")

    def __enter__(self):
        return self

    def __exit__(self, *exception):
        self.close()


def run_captured(argv, *, timeout, cwd=None, env=None, input=None, check=False, own_group=True):
    """Return complete output within the capture limit, or fail with diagnostics."""
    with CapturedProcess(argv, timeout=timeout, cwd=cwd, env=env, own_group=own_group) as captured:
        if input:
            captured.write(input)
        captured.process.stdin.close()
        status = captured.wait()
        if check and status:
            raise RuntimeError(f"command exited with status {status}\n{captured.diagnostic()}")
        outputs = []
        for name, stream in (("stdout", captured.stdout), ("stderr", captured.stderr)):
            try:
                outputs.append(stream.exact())
            except CaptureOverflow as error:
                raise CaptureOverflow(f"{name}: {error}\n{captured.diagnostic()}") from error
        return subprocess.CompletedProcess(argv, status, *outputs)
