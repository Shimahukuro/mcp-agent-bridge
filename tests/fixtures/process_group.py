"""Observe a test-owned Unix process group before reaping its leader."""
import errno
import os
import sys
import time


if sys.platform == "darwin":
    import ctypes as C

    # Darwin's sys/proc_info.h. Python exposes waitid on macOS from 3.13.
    _SHORT_BSD_INFO = 13
    _ZOMBIE = 5

    class _ProcInfo(C.Structure):
        _fields_ = [(name, C.c_uint32) for name in ("pid", "ppid", "pgid", "state")] + [
            ("comm", C.c_char * 16), ("flags_and_ids", C.c_uint32 * 8),
        ]

    _libproc = C.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    _libproc.proc_pidinfo.argtypes = [C.c_int, C.c_int, C.c_uint64, C.c_void_p, C.c_int]
    _libproc.proc_pidinfo.restype = C.c_int
    _libproc.proc_listpgrppids.argtypes = [C.c_int, C.c_void_p, C.c_int]
    _libproc.proc_listpgrppids.restype = C.c_int

    def _proc_info(pid):
        info = _ProcInfo()
        C.set_errno(0)
        size = _libproc.proc_pidinfo(pid, _SHORT_BSD_INFO, 1, C.byref(info), C.sizeof(info))
        if size == C.sizeof(info):
            return info
        if size == 0 and C.get_errno() == errno.ESRCH:
            return None
        raise OSError("cannot inspect process state")


def require_group_support():
    if sys.platform == "darwin" or (sys.platform == "linux" and hasattr(os, "waitid")):
        return
    raise OSError("process group observation unavailable")


def leader_exited(pid):
    """The supplied PID is the direct, still-unreaped child of this runner."""
    if hasattr(os, "waitid"):
        return os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None
    info = _proc_info(pid)
    if info is None or info.ppid != os.getpid() or info.pgid != pid:
        raise ChildProcessError("group leader is no longer owned")
    return info.state == _ZOMBIE


def group_stopped(pgid, until):
    if sys.platform == "darwin":
        pids = (C.c_int * 1024)()
        count = _libproc.proc_listpgrppids(pgid, pids, C.sizeof(pids))
        if not 0 < count < len(pids):
            raise OSError("cannot verify the entire Darwin process group")
        for pid in pids[:count]:
            if time.monotonic() >= until:
                return False
            info = _proc_info(pid)
            if info is not None and info.pgid == pgid and info.state != _ZOMBIE:
                return False
        return True

    # Linux killpg(..., 0) includes zombies. Check live members while the
    # leader still pins the numeric group, even if the container retains zombies.
    with os.scandir("/proc") as processes:
        for process in processes:
            if time.monotonic() >= until:
                return False
            if not process.name.isdecimal():
                continue
            try:
                if os.getpgid(int(process.name)) != pgid:
                    continue
                with open(process.path + "/stat", "rb") as report:
                    _, delimiter, fields = report.read(4096).rpartition(b") ")
            except (FileNotFoundError, ProcessLookupError):
                continue
            fields = fields.split()
            if not delimiter or len(fields) < 3:
                raise OSError("cannot verify Linux process state")
            if int(fields[2]) == pgid and fields[0] not in (b"Z", b"X"):
                return False
    return True
