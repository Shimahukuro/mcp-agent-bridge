use super::{
    CandidateStatus, Diagnostic, Event, FileIdentity, MAX_RECORD_BYTES, Observation, Reason,
    Record, Timestamp, encode, process_start,
};
use crate::bridge::config::{private_dir, private_file};
use std::{
    ffi::{CStr, CString},
    fs::{File, TryLockError},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
};

const SAFE_OPEN: libc::c_int = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
const DIRECTORY: libc::c_int = SAFE_OPEN | libc::O_RDONLY | libc::O_DIRECTORY;
const ACQUIRED: &CStr = c"acquired.json";
const CLOSED: &CStr = c"closed.json";
const CONTENDED: &CStr = c"contended.json";
const TEMP: &CStr = c".record.tmp";
const GATE: &CStr = c".write.lock";

pub(super) struct Directory {
    fd: File,
    path: PathBuf,
}

impl Directory {
    pub(super) fn open(lock: &Path, identity: FileIdentity) -> Result<Self, Reason> {
        let parent_path = lock.parent().ok_or(Reason::DirectoryUnavailable)?;
        private_dir(parent_path).map_err(|_| Reason::DirectoryUnavailable)?;
        let parent = open_directory(parent_path).map_err(classify)?;
        verify_directory(&parent, parent_path)?;
        let lock_name = lock.file_name().ok_or(Reason::DirectoryUnavailable)?;
        let name = CString::new(lock_name.as_bytes()).map_err(|_| Reason::UnsafeFile)?;
        // Opening a separate descriptor for identification does not take the business lock.
        let current = open_at(&parent, &name, SAFE_OPEN | libc::O_RDONLY).map_err(classify)?;
        let metadata = current.metadata().map_err(classify)?;
        if !metadata.is_file() || FileIdentity::from_unix_metadata(&metadata) != identity {
            return Err(Reason::TargetChanged);
        }
        drop(current);

        let mut name = lock_name.to_os_string();
        name.push(".diag");
        let name_c = CString::new(name.as_bytes()).map_err(|_| Reason::UnsafeFile)?;
        // SAFETY: parent is a live descriptor and name_c is a single NUL-terminated component.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(classify(error));
            }
        }

        let path = parent_path.join(name);
        let fd = open_at(&parent, &name_c, DIRECTORY).map_err(classify)?;
        verify_directory(&fd, &path)?;
        Ok(Self { fd, path })
    }

    pub(super) fn record(&self, record: &Record) -> (Option<Observation>, Option<Reason>) {
        let (name, observation) = match record.event {
            Event::Acquired => (ACQUIRED, None),
            Event::Closed => (CLOSED, None),
            Event::Contended => (CONTENDED, Some(self.observe(record))),
            _ => return (None, None),
        };
        let bytes = if let Some(observation) = &observation {
            encode(&Diagnostic {
                diagnostic: "bridge_lock",
                record,
                holder_observation: Some(observation),
                persistence_unavailable: None,
                dropped_events: 0,
            })
        } else {
            encode(record)
        };
        let failure = bytes
            .and_then(|bytes| self.publish(name, record, &bytes))
            .err();
        (observation, failure)
    }

    fn observe(&self, contention: &Record) -> Observation {
        let acquired = self.read_record(ACQUIRED);
        let at = Timestamp::now();
        let candidate = match acquired {
            Ok(record) if record.event == Event::Acquired => record,
            Ok(_) => return Observation::unavailable(Reason::InvalidRecord),
            Err(reason) => return Observation::unavailable(reason),
        };
        let prior_close = self.read_record(CLOSED);
        let closed = prior_close
            .as_ref()
            .ok()
            .filter(|record| record.event == Event::Closed && candidate.same_attempt(record));
        let mut observation = Observation {
            read_at: at,
            status: CandidateStatus::RecordedAcquirer,
            reason: None,
            recorded_close: closed.cloned(),
            close_record_unavailable: match &prior_close {
                Ok(record) if record.event != Event::Closed => Some(Reason::InvalidRecord),
                Ok(_) if closed.is_none() => Some(Reason::OtherAttempt),
                Ok(_) => None,
                Err(reason) => Some(*reason),
            },
            recorded_acquirer: None,
            process_checked_at: None,
        };
        match candidate.event_relation(contention, closed) {
            Some((status, reason)) => {
                observation.status = status;
                observation.reason = reason;
            }
            None => {
                let start = process_start(candidate.process.pid);
                observation.process_checked_at = Some(Timestamp::now());
                (observation.status, observation.reason) =
                    compare_process(candidate.process, start);
            }
        }
        observation.recorded_acquirer = Some(candidate);
        observation
    }

    fn read_record(&self, name: &CStr) -> Result<Record, Reason> {
        let file = self.open_private(name, libc::O_RDONLY).map_err(classify)?;
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(classify)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(Reason::RecordTooLarge);
        }
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| Reason::InvalidRecord)?;
        if record.version != 1 {
            return Err(Reason::InvalidRecord);
        }
        Ok(record)
    }

    fn publish(&self, name: &CStr, record: &Record, bytes: &[u8]) -> Result<(), Reason> {
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(Reason::RecordTooLarge);
        }
        let gate = self.open_gate().map_err(classify)?;
        if gate.metadata().map_err(classify)?.len() != 0 {
            return Err(Reason::UnsafeFile);
        }
        gate.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => Reason::DiagnosticLockContended,
            TryLockError::Error(error) => classify(error),
        })?;

        if self
            .read_record(name)
            .is_ok_and(|previous| previous.newer_than(record))
        {
            return Err(Reason::Superseded);
        }
        self.remove_temp()?;
        // Validate an existing destination without following symbolic links.
        match self.open_private(name, libc::O_RDONLY) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(classify(error)),
        }
        let result = self.write_temporary(name, bytes);
        if result.is_err() {
            let _ = self.remove_temp();
        }
        result
    }

    fn write_temporary(&self, name: &CStr, bytes: &[u8]) -> Result<(), Reason> {
        let mut file = self
            .open_private(TEMP, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
            .map_err(classify)?;
        file.write_all(bytes).map_err(classify)?;
        drop(file);
        let fd = self.fd.as_raw_fd();
        // SAFETY: both names are fixed entries relative to the live directory FD.
        if unsafe { libc::renameat(fd, TEMP.as_ptr(), fd, name.as_ptr()) } != 0 {
            return Err(classify(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn remove_temp(&self) -> Result<(), Reason> {
        match self.open_private(TEMP, libc::O_RDONLY) {
            Ok(_) => {
                // SAFETY: TEMP is a fixed entry relative to the live directory FD.
                if unsafe { libc::unlinkat(self.fd.as_raw_fd(), TEMP.as_ptr(), 0) } != 0 {
                    return Err(classify(io::Error::last_os_error()));
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(classify(error)),
        }
    }

    pub(super) fn open_gate(&self) -> io::Result<File> {
        let flags = libc::O_RDWR | libc::O_CREAT;
        #[cfg(target_os = "macos")]
        let flags = flags | super::LOCK_CLOSE_ON_OPEN;
        let gate = self.open_private(GATE, flags)?;
        #[cfg(target_os = "macos")]
        super::verify_lock_close_flags(&gate).map_err(|error| error.io)?;
        Ok(gate)
    }

    fn open_private(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let file = open_at(&self.fd, name, SAFE_OPEN | flags)?;
        let path = self.path.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        private_file(&path).map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))?;
        let metadata = same_opened_file(&file, &path)?;
        if !metadata.is_file() || metadata.mode() & 0o7777 != 0o600 || metadata.nlink() != 1 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
}

impl Record {
    fn newer_than(&self, other: &Self) -> bool {
        self.file_id.is_some()
            && self.file_id == other.file_id
            && self.target == other.target
            && self.event == other.event
            && match (self.at.unix_us, other.at.unix_us) {
                (Some(a), Some(b)) => a > b,
                _ => false,
            }
    }

    fn event_relation(
        &self,
        contention: &Self,
        closed: Option<&Self>,
    ) -> Option<(CandidateStatus, Option<Reason>)> {
        if self.file_id != contention.file_id || self.target != contention.target {
            return Some((CandidateStatus::DifferentFile, Some(Reason::TargetChanged)));
        }
        let (Some(acquired), Some(contended)) = (self.at.unix_us, contention.at.unix_us) else {
            return Some((
                CandidateStatus::ProcessUnverified,
                Some(Reason::ClockUnavailable),
            ));
        };
        if acquired > contended {
            return Some((CandidateStatus::RecordedAfterContention, None));
        }
        if closed
            .and_then(|record| record.at.unix_us)
            .is_some_and(|time| time < contended)
        {
            return Some((CandidateStatus::HandleClosedBeforeContention, None));
        }
        None
    }
}

fn compare_process(
    process: super::Process,
    actual: Result<super::ProcessStart, Reason>,
) -> (CandidateStatus, Option<Reason>) {
    match (process.started_at, actual) {
        (Some(expected), Ok(observed)) if expected == observed => {
            (CandidateStatus::RecordedAcquirer, None)
        }
        (Some(_), Ok(_)) => (CandidateStatus::ProcessStartMismatch, None),
        (_, Err(reason)) => (CandidateStatus::ProcessUnverified, Some(reason)),
        (None, Ok(_)) => (
            CandidateStatus::ProcessUnverified,
            process
                .start_unavailable
                .or(Some(Reason::ProcessStartUnavailable)),
        ),
    }
}

fn verify_directory(file: &File, path: &Path) -> Result<(), Reason> {
    private_dir(path).map_err(|_| Reason::UnsafeFile)?;
    let metadata = same_opened_file(file, path).map_err(classify)?;
    if !metadata.is_dir() {
        return Err(Reason::UnsafeFile);
    }
    Ok(())
}

fn same_opened_file(file: &File, path: &Path) -> io::Result<std::fs::Metadata> {
    let opened = file.metadata()?;
    let current = path.symlink_metadata()?;
    if current.file_type().is_symlink()
        || opened.dev() != current.dev()
        || opened.ino() != current.ino()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(opened)
}

fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY)
        .open("/")?;
    for part in parts {
        let Component::Normal(part) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        directory = open_at(&directory, &CString::new(part.as_bytes())?, DIRECTORY)?;
    }
    Ok(directory)
}

fn open_at(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: the directory descriptor and C string remain valid through openat.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
            0o600 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn classify(error: io::Error) -> Reason {
    match error.kind() {
        io::ErrorKind::NotFound => Reason::RecordMissing,
        io::ErrorKind::PermissionDenied => Reason::UnsafeFile,
        _ if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            Reason::UnsafeFile
        }
        _ => Reason::DiagnosticIoError,
    }
}
