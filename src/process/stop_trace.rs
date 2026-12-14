use super::{CleanupState, ExitStatus, Instant, StopMethod, io};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Status {
    Running,
    Reaped {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Deadline,
    OsError {
        kind: &'static str,
        errno: Option<i32>,
    },
}

impl Status {
    pub(super) fn reaped(status: ExitStatus) -> Self {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        Self::Reaped {
            code: status.code(),
            #[cfg(unix)]
            signal: status.signal(),
            #[cfg(not(unix))]
            signal: None,
        }
    }

    pub(super) fn error(error: &io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::Interrupted => "interrupted",
            io::ErrorKind::PermissionDenied => "permission_denied",
            io::ErrorKind::Unsupported => "unsupported",
            _ => "other",
        };
        Self::OsError {
            kind,
            errno: error.raw_os_error(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Operation {
    Confirmed,
    Absent,
    OsError { errno: Option<i32> },
}

impl Operation {
    pub(super) fn from(result: &io::Result<bool>) -> Self {
        match result {
            Ok(true) => Self::Confirmed,
            Ok(false) => Self::Absent,
            Err(error) => Self::OsError {
                errno: error.raw_os_error(),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Event {
    StopStarted {
        grace_us: u64,
        graceful: bool,
    },
    TryWait(Status),
    WaitStarted,
    WaitFinished(Status),
    SignalStarted {
        force: bool,
    },
    SignalFinished {
        force: bool,
        result: Operation,
        absent_errno: Option<i32>,
    },
    StartKillStarted,
    StartKillFinished(Operation),
    DirectReaped(Status),
    Boundary {
        empty: Option<bool>,
        errno: Option<i32>,
        stdout_done: bool,
        stderr_done: bool,
    },
    ForceAfterReap(Operation),
    StopFinished {
        cleanup: CleanupState,
        method: StopMethod,
        stdout_done: bool,
        stderr_done: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Entry {
    elapsed_us: u64,
    event: Event,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StopTrace {
    origin: Instant,
    events: [Option<Entry>; 24],
    count: usize,
    omitted: usize,
}

impl StopTrace {
    pub(super) fn new() -> Self {
        Self {
            origin: Instant::now(),
            events: [None; 24],
            count: 0,
            omitted: 0,
        }
    }

    pub(super) fn record(&mut self, event: Event) {
        let Some(destination) = self.events.get_mut(self.count) else {
            self.omitted = self.omitted.saturating_add(1);
            return;
        };
        *destination = Some(Entry {
            elapsed_us: self.origin.elapsed().as_micros() as u64,
            event,
        });
        self.count += 1;
    }

    #[cfg(unix)]
    pub(crate) fn evidence(&self) -> serde_json::Value {
        serde_json::json!({ "events": self.events[..self.count], "omitted": self.omitted })
    }
}
