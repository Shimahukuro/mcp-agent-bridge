//! Best-effort lock telemetry shared with the setup executable.
use crate::platform::FileIdentity;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod files;

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;

const MAX_RECORD_BYTES: usize = 4096;
const QUEUE_CAPACITY: usize = 64;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static LOGGER: OnceLock<Option<Recorder>> = OnceLock::new();

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LockTarget {
    Database,
    Authentication,
}

// Darwin ABI values from <sys/fcntl.h> in the macOS 27.2 SDK. The pinned
// libc crate does not expose these Darwin flags.
#[cfg(target_os = "macos")]
const LOCK_CLOSE_ON_OPEN: libc::c_int = libc::O_CLOEXEC | 0x0800_0000; // O_CLOFORK
#[cfg(target_os = "macos")]
const FD_CLOFORK: libc::c_int = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockProtectionFailure {
    ProtectedOpen,
    ReadCloseFlags,
    MissingCloseFlags,
}

#[derive(Debug)]
pub struct LockOpenError {
    pub io: io::Error,
    pub protection: Option<LockProtectionFailure>,
}

impl From<io::Error> for LockOpenError {
    fn from(io: io::Error) -> Self {
        Self {
            io,
            protection: None,
        }
    }
}

pub fn lock_io_guidance(
    kind: io::ErrorKind,
    protection: Option<LockProtectionFailure>,
) -> &'static str {
    use LockProtectionFailure::*;

    match (kind, protection) {
        (_, Some(MissingCloseFlags)) => {
            "The lock descriptor is missing required close-on-exec or close-on-fork flags. Check your macOS version and CPU against the documented validation environment."
        }
        (_, Some(ReadCloseFlags)) => {
            "Could not read the lock descriptor flags (F_GETFD). Check the OS error and the documented macOS requirements."
        }
        (io::ErrorKind::PermissionDenied, _) => "Check the lock path, ownership and permissions.",
        (_, Some(ProtectedOpen)) => {
            "Could not open the DB lock with close-on-exec and close-on-fork protection. The cause is undetermined. Check the lock path, permissions and documented macOS requirements."
        }
        _ => "Check the lock path, ownership, permissions and any reported OS error.",
    }
}

#[cfg(target_os = "macos")]
fn verify_lock_close_flags(file: &File) -> Result<(), LockOpenError> {
    use std::os::fd::AsRawFd;

    // SAFETY: file owns a live descriptor, and F_GETFD takes no third argument.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(LockOpenError {
            io: io::Error::last_os_error(),
            protection: Some(LockProtectionFailure::ReadCloseFlags),
        });
    }
    let required = libc::FD_CLOEXEC | FD_CLOFORK;
    if flags & required != required {
        return Err(LockOpenError {
            io: io::Error::new(
                io::ErrorKind::Unsupported,
                "lock descriptor requires close-on-exec and close-on-fork",
            ),
            protection: Some(LockProtectionFailure::MissingCloseFlags),
        });
    }
    Ok(())
}

impl LockTarget {
    /// Opens a business lock file. The caller checks the path's owner and permissions.
    pub fn open_file(self, path: &Path, create: bool) -> Result<File, LockOpenError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(create);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
            #[cfg(target_os = "macos")]
            let flags = if self == Self::Database {
                flags | LOCK_CLOSE_ON_OPEN
            } else {
                flags
            };
            options.mode(0o600).custom_flags(flags);
        }
        let file = options.open(path).map_err(|io| LockOpenError {
            io,
            protection: (cfg!(target_os = "macos") && self == Self::Database)
                .then_some(LockProtectionFailure::ProtectedOpen),
        })?;
        #[cfg(target_os = "macos")]
        if self == Self::Database {
            verify_lock_close_flags(&file)?;
        }
        Ok(file)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockOperation {
    Serve,
    ConfirmRecovery,
    GenerateConfig,
    UpdateConfig,
    AuthStatus,
    AuthLogin,
    AuthRepairPermissions,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Program {
    McpAgentBridge,
    McpAgentBridgeSetup,
}

impl LockOperation {
    fn program(self) -> Program {
        match self {
            Self::Serve | Self::ConfirmRecovery => Program::McpAgentBridge,
            _ => Program::McpAgentBridgeSetup,
        }
    }

    pub fn begin(self) -> Operation {
        Operation {
            kind: self,
            id: next_id(),
            recorder: LOGGER.get_or_init(Recorder::start).as_ref(),
        }
    }
}

pub struct Operation {
    kind: LockOperation,
    id: u64,
    recorder: Option<&'static Recorder>,
}

pub enum LockError<E> {
    Open(E),
    Acquire(TryLockError),
}

impl Operation {
    pub fn acquire<E>(
        &self,
        path: &Path,
        target: LockTarget,
        open: impl FnOnce() -> Result<File, E>,
    ) -> Result<LockGuard, LockError<E>> {
        let mut attempt = Attempt {
            id: next_id(),
            operation: self.kind,
            operation_id: self.id,
            target,
            path: PathBuf::new(),
            identity: None,
        };
        let file = match open() {
            Ok(file) => file,
            Err(error) => {
                self.emit(attempt, Event::OpenFailed, Timestamp::now(), None);
                return Err(LockError::Open(error));
            }
        };
        let result = file.try_lock();
        let acquired = Instant::now();
        let at = Timestamp::now();
        attempt.path = path.into();
        attempt.identity = file_identity(&file);
        match result {
            Ok(()) => {
                self.emit(attempt.clone(), Event::Acquired, at, None);
                Ok(LockGuard {
                    file: Some(file),
                    attempt: Some(attempt),
                    recorder: self.recorder,
                    acquired,
                })
            }
            Err(error) => {
                let event = match &error {
                    TryLockError::WouldBlock => Event::Contended,
                    TryLockError::Error(error) => Event::LockError {
                        os_code: error.raw_os_error(),
                    },
                };
                self.emit(attempt, event, at, None);
                Err(LockError::Acquire(error))
            }
        }
    }

    fn emit(&self, attempt: Attempt, event: Event, at: Timestamp, held_us: Option<u64>) {
        if let Some(recorder) = self.recorder {
            recorder.record(attempt, event, at, held_us);
        }
    }
}

pub struct LockGuard {
    file: Option<File>,
    attempt: Option<Attempt>,
    recorder: Option<&'static Recorder>,
    acquired: Instant,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Close our descriptor before observing the duration. Other descriptors
        // may still refer to the lock, so this does not assert an OS unlock.
        drop(self.file.take());
        if let (Some(recorder), Some(attempt)) = (self.recorder, self.attempt.take()) {
            let closed = Instant::now();
            recorder.record(
                attempt,
                Event::Closed,
                Timestamp::now(),
                closed
                    .duration_since(self.acquired)
                    .as_micros()
                    .try_into()
                    .ok(),
            );
        }
    }
}

/// Allow the CLI to drain queued diagnostics after its business locks are closed.
/// The worker may be stalled in filesystem I/O or writing a client's stderr.
pub fn flush() {
    if let Some(Some(recorder)) = LOGGER.get() {
        recorder.flush(Duration::from_millis(100));
    }
}

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
struct Attempt {
    id: u64,
    operation: LockOperation,
    operation_id: u64,
    target: LockTarget,
    path: PathBuf,
    identity: Option<FileIdentity>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct Timestamp {
    unix_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable: Option<Reason>,
}

impl Timestamp {
    fn now() -> Self {
        let unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| duration.as_micros().try_into().ok());
        Self {
            unix_us,
            unavailable: unix_us.is_none().then_some(Reason::ClockUnavailable),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Reason {
    ClockUnavailable,
    EntropyUnavailable,
    ProcessNotFound,
    ProcessQueryDenied,
    ProcessStartUnavailable,
    UnsupportedPlatform,
    FileNotOpened,
    FileIdentityUnavailable,
    DirectoryUnavailable,
    UnsafeFile,
    TargetChanged,
    RecordMissing,
    OtherAttempt,
    InvalidRecord,
    RecordTooLarge,
    DiagnosticLockContended,
    DiagnosticIoError,
    Superseded,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProcessStart {
    UnixUs(u64),
    #[cfg(target_os = "linux")]
    LinuxBoot {
        id: [u8; 16],
        ticks: u64,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct Process {
    pid: u32,
    instance_id: Option<[u8; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instance_id_unavailable: Option<Reason>,
    started_at: Option<ProcessStart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_unavailable: Option<Reason>,
}

impl Process {
    fn current() -> Self {
        let pid = std::process::id();
        let mut id = [0; 16];
        let instance_id = getrandom::fill(&mut id)
            .ok()
            .map(|_| *uuid::Builder::from_random_bytes(id).as_uuid().as_bytes());
        let start = process_start(pid);
        Self {
            pid,
            instance_id,
            instance_id_unavailable: instance_id.is_none().then_some(Reason::EntropyUnavailable),
            started_at: start.ok(),
            start_unavailable: start.err(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Acquired,
    Closed,
    Contended,
    OpenFailed,
    LockError { os_code: Option<i32> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    version: u8,
    #[serde(flatten)]
    event: Event,
    at: Timestamp,
    program: Program,
    operation: LockOperation,
    operation_id: u64,
    attempt_id: u64,
    process: Process,
    target: LockTarget,
    file_id: Option<FileIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id_unavailable: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    held_us: Option<u64>,
}

impl Record {
    fn new(
        attempt: &Attempt,
        event: Event,
        at: Timestamp,
        process: Process,
        held_us: Option<u64>,
    ) -> Self {
        Self {
            version: 1,
            event,
            at,
            program: attempt.operation.program(),
            operation: attempt.operation,
            operation_id: attempt.operation_id,
            attempt_id: attempt.id,
            process,
            target: attempt.target,
            file_id: attempt.identity,
            file_id_unavailable: attempt.identity.is_none().then_some(
                if event == Event::OpenFailed {
                    Reason::FileNotOpened
                } else {
                    Reason::FileIdentityUnavailable
                },
            ),
            held_us,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn same_attempt(&self, other: &Self) -> bool {
        self.file_id.is_some()
            && self.file_id == other.file_id
            && self.target == other.target
            && self.process.instance_id.is_some()
            && self.process == other.process
            && self.attempt_id == other.attempt_id
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CandidateStatus {
    RecordedAcquirer,
    DifferentFile,
    RecordedAfterContention,
    HandleClosedBeforeContention,
    ProcessStartMismatch,
    ProcessUnverified,
    Unavailable,
}

#[derive(Serialize)]
struct Observation {
    read_at: Timestamp,
    status: CandidateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Reason>,
    recorded_acquirer: Option<Record>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_close: Option<Record>,
    #[serde(skip_serializing_if = "Option::is_none")]
    close_record_unavailable: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_checked_at: Option<Timestamp>,
}

impl Observation {
    fn unavailable(reason: Reason) -> Self {
        Self {
            read_at: Timestamp::now(),
            status: CandidateStatus::Unavailable,
            reason: Some(reason),
            recorded_acquirer: None,
            recorded_close: None,
            close_record_unavailable: None,
            process_checked_at: None,
        }
    }
}

#[derive(Serialize)]
struct Diagnostic<'a> {
    diagnostic: &'static str,
    #[serde(flatten)]
    record: &'a Record,
    #[serde(skip_serializing_if = "Option::is_none")]
    holder_observation: Option<&'a Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    persistence_unavailable: Option<Reason>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped_events: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>, Reason> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| Reason::InvalidRecord)?;
    if bytes.len() >= MAX_RECORD_BYTES {
        return Err(Reason::RecordTooLarge);
    }
    bytes.push(b'\n');
    Ok(bytes)
}

struct Pending {
    attempt: Attempt,
    event: Event,
    at: Timestamp,
    held_us: Option<u64>,
}

enum Message {
    Record(Pending),
    Flush(SyncSender<()>),
}

struct Recorder {
    sender: SyncSender<Message>,
    dropped: std::sync::Arc<AtomicU64>,
}

impl Recorder {
    fn start() -> Option<Self> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let dropped = std::sync::Arc::new(AtomicU64::new(0));
        let pending_drops = dropped.clone();
        std::thread::Builder::new()
            .name("bridge-lock-diagnostics".into())
            .spawn(move || {
                let process = Process::current();
                let mut stderr = diagnostic_stderr();
                while let Ok(message) = receiver.recv() {
                    match message {
                        Message::Record(event) => {
                            let skipped = pending_drops.swap(0, Ordering::Relaxed);
                            write_diagnostic(event, process, skipped, stderr.as_mut());
                        }
                        Message::Flush(done) => {
                            let _ = done.try_send(());
                        }
                    }
                }
            })
            .ok()?;
        Some(Self { sender, dropped })
    }

    fn record(&self, attempt: Attempt, event: Event, at: Timestamp, held_us: Option<u64>) {
        let message = Message::Record(Pending {
            attempt,
            event,
            at,
            held_us,
        });
        if self.sender.try_send(message).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&self, limit: Duration) {
        let (sender, receiver) = mpsc::sync_channel(1);
        if self.sender.try_send(Message::Flush(sender)).is_ok() {
            let _ = receiver.recv_timeout(limit);
        }
    }
}

fn write_diagnostic(
    pending: Pending,
    process: Process,
    dropped_events: u64,
    stderr: Option<&mut File>,
) {
    let record = Record::new(
        &pending.attempt,
        pending.event,
        pending.at,
        process,
        pending.held_us,
    );
    let (observation, failure) = persist(&pending.attempt.path, &record);
    let diagnostic = Diagnostic {
        diagnostic: "bridge_lock",
        record: &record,
        holder_observation: observation.as_ref(),
        persistence_unavailable: failure,
        dropped_events,
    };
    if let Some(stderr) = stderr
        && let Ok(bytes) = encode(&diagnostic)
    {
        let _ = stderr.write_all(&bytes);
    }
}

// A blocked client pipe can stall this worker, but it never holds Rust's
// stderr mutex or a business lock.
#[cfg(unix)]
fn diagnostic_stderr() -> Option<File> {
    use std::os::fd::AsFd;
    io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .ok()
        .map(File::from)
}

#[cfg(windows)]
fn diagnostic_stderr() -> Option<File> {
    use std::os::windows::io::AsHandle;
    io::stderr()
        .as_handle()
        .try_clone_to_owned()
        .ok()
        .map(File::from)
}

#[cfg(not(any(unix, windows)))]
fn diagnostic_stderr() -> Option<File> {
    None
}

fn persist(path: &Path, record: &Record) -> (Option<Observation>, Option<Reason>) {
    if matches!(record.event, Event::OpenFailed | Event::LockError { .. }) {
        return (None, None);
    }
    let result = match record.file_id {
        Some(identity) => save(path, identity, record),
        None => (None, Some(Reason::FileIdentityUnavailable)),
    };
    if record.event == Event::Contended && result.0.is_none() {
        return (result.1.map(Observation::unavailable), result.1);
    }
    result
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn save(
    path: &Path,
    identity: FileIdentity,
    record: &Record,
) -> (Option<Observation>, Option<Reason>) {
    match files::Directory::open(path, identity) {
        Ok(directory) => directory.record(record),
        Err(reason) => (None, Some(reason)),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn save(_: &Path, _: FileIdentity, _: &Record) -> (Option<Observation>, Option<Reason>) {
    (None, Some(Reason::UnsupportedPlatform))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn file_identity(file: &File) -> Option<FileIdentity> {
    file.metadata()
        .ok()
        .map(|meta| FileIdentity::from_unix_metadata(&meta))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn file_identity(_: &File) -> Option<FileIdentity> {
    None
}

#[cfg(target_os = "macos")]
fn process_start(pid: u32) -> Result<ProcessStart, Reason> {
    use std::mem::{MaybeUninit, size_of};
    let pid = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or(Reason::ProcessNotFound)?;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is writable storage for PROC_PIDTBSDINFO of the specified size.
    let count = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        return Err(if count <= 0 {
            process_error(&io::Error::last_os_error())
        } else {
            Reason::ProcessStartUnavailable
        });
    }
    // SAFETY: proc_pidinfo filled the entire proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    info.pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|us| us.checked_add(info.pbi_start_tvusec))
        .filter(|us| *us != 0)
        .map(ProcessStart::UnixUs)
        .ok_or(Reason::ProcessStartUnavailable)
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Result<ProcessStart, Reason> {
    use std::io::Read;
    static BOOT: OnceLock<Result<[u8; 16], Reason>> = OnceLock::new();
    let boot = BOOT.get_or_init(|| {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|error| process_error(&error))?;
        Ok(*uuid::Uuid::parse_str(id.trim())
            .map_err(|_| Reason::ProcessStartUnavailable)?
            .as_bytes())
    });
    let mut stat = Vec::new();
    File::open(format!("/proc/{pid}/stat"))
        .and_then(|file| file.take(4096).read_to_end(&mut stat))
        .map_err(|error| process_error(&error))?;
    // The comm field is parenthesized and may contain spaces or right parentheses.
    let ticks = stat
        .rsplit(|byte| *byte == b')')
        .next()
        .and_then(|fields| {
            fields
                .split(|byte| byte.is_ascii_whitespace())
                .filter(|field| !field.is_empty())
                .nth(19)
        })
        .and_then(|field| std::str::from_utf8(field).ok())
        .and_then(|field| field.parse().ok())
        .ok_or(Reason::ProcessStartUnavailable)?;
    Ok(ProcessStart::LinuxBoot {
        id: (*boot)?,
        ticks,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn process_error(error: &io::Error) -> Reason {
    match error.kind() {
        io::ErrorKind::NotFound => Reason::ProcessNotFound,
        io::ErrorKind::PermissionDenied => Reason::ProcessQueryDenied,
        _ if error.raw_os_error() == Some(libc::ESRCH) => Reason::ProcessNotFound,
        _ => Reason::ProcessStartUnavailable,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_start(_: u32) -> Result<ProcessStart, Reason> {
    Err(Reason::UnsupportedPlatform)
}
