use super::*;
use std::{
    fs::{self, DirBuilder, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
    sync::Arc,
};

struct Fixture {
    root: PathBuf,
    lock: PathBuf,
    identity: FileIdentity,
}

impl Fixture {
    fn new() -> Self {
        let root = Path::new("/tmp")
            .canonicalize()
            .unwrap()
            .join(format!("bridge-lock-test-{}", uuid::Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let lock = root.join("jobs.db.lock");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock)
            .unwrap();
        Self {
            root,
            lock,
            identity: file_identity(&file).unwrap(),
        }
    }

    fn diagnostic(&self, name: &str) -> PathBuf {
        let directory = self.root.join("jobs.db.lock.diag");
        if name.is_empty() {
            directory
        } else {
            directory.join(name)
        }
    }

    fn directory(&self) -> files::Directory {
        files::Directory::open(&self.lock, self.identity).unwrap()
    }

    fn attempt(&self, id: u64) -> Attempt {
        Attempt {
            id,
            operation: LockOperation::Serve,
            operation_id: 1,
            target: LockTarget::Database,
            path: self.lock.clone(),
            identity: Some(self.identity),
        }
    }

    fn record(&self, id: u64, event: Event, micros: u64) -> Record {
        Record::new(
            &self.attempt(id),
            event,
            Timestamp {
                unix_us: Some(micros),
                unavailable: None,
            },
            Process::current(),
            None,
        )
    }

    fn private_bytes(&self, name: &str, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(self.diagnostic(name))
            .unwrap();
        file.write_all(bytes).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn preserves_the_observed_acquirer_after_close_and_new_acquisition() {
    let fixture = Fixture::new();
    let directory = fixture.directory();
    let acquire = fixture.record(11, Event::Acquired, 10);
    let contention = fixture.record(12, Event::Contended, 20);
    let mut closed = acquire.clone();
    closed.event = Event::Closed;
    closed.at.unix_us = Some(30);
    closed.held_us = Some(20);
    assert_eq!(directory.record(&acquire).1, None);
    let (observation, failure) = directory.record(&contention);
    assert_eq!(failure, None);
    let observation = observation.unwrap();
    assert_eq!(observation.recorded_acquirer.unwrap().attempt_id, 11);
    assert_eq!(observation.status, CandidateStatus::RecordedAcquirer);
    let path = fixture.diagnostic("contended.json");
    let captured = fs::read(&path).unwrap();
    assert_eq!(directory.record(&closed).1, None);
    assert_eq!(
        directory.record(&fixture.record(13, Event::Acquired, 40)).1,
        None
    );
    assert_eq!(fs::read(path).unwrap(), captured);
    let record: serde_json::Value = serde_json::from_slice(&captured).unwrap();
    assert_eq!(record["event"], "contended");
    assert_eq!(
        record["holder_observation"]["recorded_acquirer"]["attempt_id"],
        11
    );
}

#[test]
fn differentiates_missing_later_closed_and_pid_reused_records() {
    let fixture = Fixture::new();
    let directory = fixture.directory();
    let contention = fixture.record(15, Event::Contended, 100);
    let observation = directory.record(&contention).0.unwrap();
    assert_eq!(observation.reason, Some(Reason::RecordMissing));

    let mut holder = fixture.record(10, Event::Acquired, 110);
    assert_eq!(directory.record(&holder).1, None);
    assert_eq!(
        directory.record(&contention).0.unwrap().status,
        CandidateStatus::RecordedAfterContention
    );

    // Change the identity of a new attempt so a retained higher timestamp
    // cannot supersede the test of a stale record belonging to another file.
    let mut other = holder.clone();
    other.file_id = None;
    fixture.private_bytes("acquired.json", &encode(&other).unwrap());
    assert_eq!(
        directory.record(&contention).0.unwrap().status,
        CandidateStatus::DifferentFile
    );

    holder.at.unix_us = Some(20);
    match holder
        .process
        .started_at
        .as_mut()
        .expect("synthetic host start time")
    {
        ProcessStart::UnixUs(us) => *us += 1,
        #[cfg(target_os = "linux")]
        ProcessStart::LinuxBoot { ticks, .. } => *ticks += 1,
    }
    assert_eq!(directory.record(&holder).1, None);
    assert_eq!(
        directory.record(&contention).0.unwrap().status,
        CandidateStatus::ProcessStartMismatch
    );

    let mut closed = holder.clone();
    closed.event = Event::Closed;
    closed.at.unix_us = Some(80);
    closed.held_us = Some(60);
    assert_eq!(directory.record(&closed).1, None);
    let observation = directory.record(&contention).0.unwrap();
    assert_eq!(
        observation.status,
        CandidateStatus::HandleClosedBeforeContention
    );
    assert_eq!(
        observation.recorded_close.unwrap().attempt_id,
        holder.attempt_id
    );
}

#[test]
fn late_publication_does_not_replace_a_newer_record() {
    let fixture = Fixture::new();
    let directory = fixture.directory();
    let new = fixture.record(12, Event::Acquired, 20);
    let old = fixture.record(11, Event::Acquired, 10);
    assert_eq!(directory.record(&new).1, None);
    assert_eq!(directory.record(&old).1, Some(Reason::Superseded));
    let saved: Record =
        serde_json::from_slice(&fs::read(fixture.diagnostic("acquired.json")).unwrap()).unwrap();
    assert_eq!(saved.attempt_id, 12);
}

#[test]
fn incomplete_write_stays_invisible_and_diagnostic_gate_never_waits() {
    let fixture = Fixture::new();
    let directory = fixture.directory();
    let holder = fixture.record(10, Event::Acquired, 10);
    assert_eq!(directory.record(&holder).1, None);
    let gate = OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.diagnostic(".write.lock"))
        .unwrap();
    gate.try_lock().unwrap();
    fixture.private_bytes(".record.tmp", b"{");
    let contention = fixture.record(11, Event::Contended, 20);
    let (observation, failure) = directory.record(&contention);
    assert_eq!(failure, Some(Reason::DiagnosticLockContended));
    assert_eq!(
        observation.unwrap().recorded_acquirer.unwrap().attempt_id,
        10
    );
    assert!(!fixture.diagnostic("contended.json").exists());
    drop(gate);
    assert_eq!(directory.record(&contention).1, None);
    assert!(!fixture.diagnostic(".record.tmp").exists());
    assert_eq!(fs::read_dir(fixture.diagnostic("")).unwrap().count(), 3);
}

#[cfg(target_os = "macos")]
#[test]
fn database_and_diagnostic_locks_require_both_descriptor_flags() {
    use std::os::fd::AsRawFd;

    let fixture = Fixture::new();
    let database = LockTarget::Database
        .open_file(&fixture.lock, false)
        .unwrap();
    let gate = fixture.directory().open_gate().unwrap();
    verify_lock_close_flags(&database).unwrap();
    verify_lock_close_flags(&gate).unwrap();

    let only_exec = File::open(&fixture.lock).unwrap();
    assert_eq!(
        verify_lock_close_flags(&only_exec).unwrap_err().io.kind(),
        io::ErrorKind::Unsupported,
    );

    // SAFETY: this test-only duplicate owns a live descriptor. Remove CLOEXEC
    // to exercise the other missing flag without changing either opened lock.
    let only_fork = database.try_clone().unwrap();
    assert_eq!(
        unsafe { libc::fcntl(only_fork.as_raw_fd(), libc::F_SETFD, FD_CLOFORK) },
        0,
    );
    // SAFETY: the test descriptor is still owned by only_fork.
    let flags = unsafe { libc::fcntl(only_fork.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    assert_eq!(flags & (libc::FD_CLOEXEC | FD_CLOFORK), FD_CLOFORK);
    assert_eq!(
        verify_lock_close_flags(&only_fork).unwrap_err().io.kind(),
        io::ErrorKind::Unsupported,
    );
}

#[test]
fn checks_corrupt_oversized_and_unprotected_diagnostics() {
    let fixture = Fixture::new();
    let directory = fixture.directory();
    let contention = fixture.record(11, Event::Contended, 20);
    fixture.private_bytes("acquired.json", b"{");
    assert_eq!(
        directory.record(&contention).0.unwrap().reason,
        Some(Reason::InvalidRecord)
    );
    fixture.private_bytes("acquired.json", &vec![b' '; MAX_RECORD_BYTES + 1]);
    assert_eq!(
        directory.record(&contention).0.unwrap().reason,
        Some(Reason::RecordTooLarge)
    );
    assert!(matches!(
        encode(&"x".repeat(MAX_RECORD_BYTES)),
        Err(Reason::RecordTooLarge)
    ));

    let protected = fixture.root.join("outside");
    fs::write(&protected, b"unchanged").unwrap();
    fs::remove_file(fixture.diagnostic("contended.json")).unwrap();
    symlink(&protected, fixture.diagnostic("contended.json")).unwrap();
    assert_eq!(directory.record(&contention).1, Some(Reason::UnsafeFile));
    assert_eq!(fs::read(protected).unwrap(), b"unchanged");

    fs::set_permissions(fixture.diagnostic(""), fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(
        directory.record(&fixture.record(12, Event::Acquired, 30)).1,
        Some(Reason::UnsafeFile)
    );
    let guard = LockOperation::Serve
        .begin()
        .acquire(&fixture.lock, LockTarget::Database, || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fixture.lock)
        });
    assert!(guard.is_ok());
    drop(guard);
    flush();
    fs::set_permissions(fixture.diagnostic(""), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn diagnostic_directory_rejects_symlink_and_replaced_target() {
    let fixture = Fixture::new();
    let unrelated = fixture.root.join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    symlink(&unrelated, fixture.diagnostic("")).unwrap();
    assert!(matches!(
        files::Directory::open(&fixture.lock, fixture.identity),
        Err(Reason::UnsafeFile)
    ));
    assert_eq!(fs::read_dir(unrelated).unwrap().count(), 0);

    fs::rename(&fixture.lock, fixture.root.join("original.lock")).unwrap();
    fs::write(&fixture.lock, b"other file").unwrap();
    assert!(matches!(
        files::Directory::open(&fixture.lock, fixture.identity),
        Err(Reason::TargetChanged)
    ));
}

#[test]
fn dropping_one_local_handle_does_not_release_an_inherited_lock() {
    let fixture = Fixture::new();
    let operation = LockOperation::Serve.begin();
    let attempt = || {
        operation.acquire(&fixture.lock, LockTarget::Database, || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fixture.lock)
        })
    };
    let Ok(guard) = attempt() else {
        panic!("first acquisition failed")
    };
    let duplicate = guard.file.as_ref().unwrap().try_clone().unwrap();
    assert!(matches!(
        attempt(),
        Err(LockError::Acquire(TryLockError::WouldBlock))
    ));
    drop(guard);
    assert!(matches!(
        attempt(),
        Err(LockError::Acquire(TryLockError::WouldBlock))
    ));
    drop(duplicate);
    let next = attempt();
    assert!(next.is_ok());
    drop(next);
    flush();
}

#[test]
fn full_queue_drops_events_and_flush_remains_bounded() {
    let fixture = Fixture::new();
    let (sender, _receiver) = mpsc::sync_channel(1);
    let recorder = Recorder {
        sender,
        dropped: Arc::new(AtomicU64::new(0)),
    };
    recorder.record(fixture.attempt(1), Event::Acquired, Timestamp::now(), None);
    recorder.record(fixture.attempt(2), Event::Contended, Timestamp::now(), None);
    assert_eq!(recorder.dropped.load(Ordering::Relaxed), 1);
    recorder.flush(Duration::from_millis(10));
}
