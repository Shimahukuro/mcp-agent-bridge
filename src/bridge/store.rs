use super::{
    artifacts::Change,
    backend::ManagedBindings,
    config::{MAX_SESSION_IDLE_DAYS, Storage, Workspace, overlaps, private_file},
    lock_diagnostics::{LockError, LockGuard, LockOperation, LockTarget},
    startup::{Stage, StartupError},
    types::{State, utc_now, utc_string},
};
use crate::{
    app_server::valid_thread_id,
    executor::{
        Backend, CleanupState, ExecutionReport, ExecutionScope, MAX_RESULT_BYTES, Session,
        TurnConclusion,
    },
    platform::{self, FileIdentity},
};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    str::FromStr,
};

use time::{SignedDuration, UtcDateTime, format_description::well_known::Rfc3339};

mod artifact_payload;
mod capacity;

pub(super) const VERSION: i64 = 6;
const MAX_LOG_ENTRIES: usize = 8192;
const MANAGED_HANDLE_VERSION: u8 = 1;
const MAX_MANAGED_HANDLE_BYTES: u64 = 32 * 1024;
const JOB_COLUMNS: &str = "id, workspace_id, workspace_path, workspace_identity, profile, state, created_at, started_at, finished_at, failure_code, seq, parent_job_id, session_id";

type DbResult<T> = rusqlite::Result<T>;

pub struct Store {
    db: Connection,
    digest_key: [u8; 32],
    path: PathBuf,
    identity: FileIdentity,
    managed: bool,
    _lock: LockGuard,
    #[cfg(test)]
    pub(super) fail_finish_ioerr: bool,
}

#[derive(Serialize, Deserialize)]
struct ManagedHandle {
    format_version: u8,
    #[serde(flatten)]
    session: Session,
    binding: ManagedBindings,
    database: PathBuf,
    database_identity: FileIdentity,
    project_id: Option<String>,
}

pub struct NewJob<'a> {
    pub id: &'a str,
    pub request_id: Option<&'a str>,
    pub digest: Option<&'a [u8]>,
    pub workspace_id: &'a str,
    pub workspace: &'a Workspace,
    pub profile: &'a str,
    pub scope: &'a ExecutionScope,
    pub timeout_seconds: u64,
    pub queue_deadline_ms: i64,
    pub prompt: Option<&'a str>,
    pub resume: Option<ResumeReservation<'a>>,
}

pub struct ResumeReservation<'a> {
    pub parent_id: &'a str,
    pub session_id: &'a str,
}

pub struct Job {
    pub id: String,
    pub workspace_id: String,
    pub path: PathBuf,
    pub identity: String,
    pub profile: String,
    pub state: State,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub failure: Option<String>,
    pub seq: i64,
    pub parent_id: Option<String>,
    pub session_id: Option<String>,
}

impl Job {
    pub fn reference(&self) -> Value {
        json!({"job_id": self.id, "status": self.state.as_str()})
    }

    pub fn summary(&self) -> Value {
        json!({
            "job_id": self.id, "status": self.state.as_str(),
            "workspace_id": self.workspace_id, "execution_profile": self.profile,
            "parent_job_id": self.parent_id, "created_at": self.created_at, "started_at": self.started_at,
            "finished_at": self.finished_at, "failure_code": self.failure
        })
    }

    fn read(row: &Row<'_>) -> DbResult<Self> {
        let state: String = row.get(5)?;
        Ok(Self {
            id: row.get(0)?,
            workspace_id: row.get(1)?,
            path: PathBuf::from(row.get::<_, String>(2)?),
            identity: row.get(3)?,
            profile: row.get(4)?,
            state: State::from_str(&state).map_err(|_| rusqlite::Error::InvalidQuery)?,
            created_at: row.get(6)?,
            started_at: row.get(7)?,
            finished_at: row.get(8)?,
            failure: row.get(9)?,
            seq: row.get(10)?,
            parent_id: row.get(11)?,
            session_id: row.get(12)?,
        })
    }
}

pub(super) enum StartOutcome {
    Running,
    QueueTimedOut,
}

pub(super) enum EnqueueOutcome {
    Queued,
    SessionExpired,
}

pub(super) enum InvalidationReason {
    Manual,
    Expired,
}

impl InvalidationReason {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Expired => "expired",
        }
    }
}

pub(super) enum Invalidation {
    Recorded {
        reason: String,
        invalidated_at: String,
    },
    Busy,
    Unavailable,
    StorageUnavailable,
}

pub struct SavedResult {
    pub text: Option<String>,
    pub exit_kind: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

pub struct ArtifactContent {
    pub path: String,
    pub sha256: String,
    pub text: String,
}

pub struct ArtifactCollection {
    pub partial: bool,
    pub changes: Vec<Change>,
}

pub struct Finish<'a> {
    pub artifacts: Option<&'a ArtifactCollection>,
    pub state: State,
    pub reason: Option<&'static str>,
    pub report: Option<&'a ExecutionReport>,
    pub retain_result: bool,
    pub retain_events: bool,
    pub block: bool,
    pub stop_reason: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Capacity {
    Normal,
    Warning,
    Full,
    Unknown,
}

impl Capacity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Full => "full",
            Self::Unknown => "unknown",
        }
    }
}

impl Store {
    pub fn open(storage: &Storage, backend: &str) -> Result<Self, StartupError> {
        use Stage::{DatabaseMigration, DatabaseOpen, DatabaseSchema, JobRecovery};
        let path = &storage.database;
        let lock = lock_database(path, true, LockOperation::Serve)?;
        // Refuse unsafe sidecars before SQLite can open a hot journal.
        for suffix in ["-journal", "-wal", "-shm"] {
            let sidecar = sidecar(path, suffix);
            match sidecar.symlink_metadata() {
                Ok(_) => {
                    private_file(&sidecar).map_err(|_| DatabaseOpen.rejected("unsafe_sidecar"))?
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(DatabaseOpen.io(error)),
            }
        }
        open_private(path, true).map_err(|error| DatabaseOpen.io(error))?;
        let identity = platform::identity(path).map_err(|error| DatabaseOpen.io(error))?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| DatabaseOpen.sqlite(error))?;
        db.busy_timeout(std::time::Duration::from_millis(250))
            .map_err(|error| DatabaseOpen.sqlite(error))?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF; PRAGMA cache_spill=OFF;")
            .map_err(|error| DatabaseOpen.sqlite(error))?;
        let mode: String = db
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .map_err(|error| DatabaseOpen.sqlite(error))?;
        if mode != "delete" {
            return Err(DatabaseOpen.rejected("unsupported_journal_mode"));
        }
        let page_size: i64 = db
            .pragma_query_value(None, "page_size", |row| row.get(0))
            .map_err(|error| DatabaseOpen.sqlite(error))?;
        db.pragma_update(None, "max_page_count", storage.max_bytes as i64 / page_size)
            .map_err(|error| DatabaseOpen.sqlite(error))?;
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|error| DatabaseSchema.sqlite(error))?;
        if version == 0 {
            let count: i64 = db
                .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            if count != 0 {
                return Err(DatabaseSchema.rejected("unversioned_schema_is_not_empty"));
            }
            let mut key = [0; 32];
            getrandom::fill(&mut key)
                .map_err(|_| DatabaseSchema.rejected("entropy_unavailable"))?;
            let tx = db
                .transaction()
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.execute_batch(include_str!("schema.sql"))
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.execute_batch(include_str!("schema-v2-to-v3.sql"))
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.execute_batch(include_str!("schema-v3-to-v4.sql"))
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.execute_batch(include_str!("schema-v4-to-v5.sql"))
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.execute_batch(include_str!("schema-v5-to-v6.sql"))
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.execute(
                "INSERT INTO bridge_instance VALUES (1, ?1, ?2)",
                params![backend, &key[..]],
            )
            .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.pragma_update(None, "user_version", VERSION)
                .map_err(|error| DatabaseSchema.sqlite(error))?;
            tx.commit().map_err(|error| DatabaseSchema.sqlite(error))?;
        } else if !matches!(version, 1..=VERSION) {
            return Err(DatabaseSchema.rejected("unsupported_schema_version"));
        }
        let (stored_backend, key): (String, Vec<u8>) = db
            .query_row(
                "SELECT backend, digest_key FROM bridge_instance WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| DatabaseSchema.sqlite(error))?;
        let key = key
            .try_into()
            .map_err(|_| DatabaseSchema.rejected("invalid_digest_key"))?;
        if stored_backend != backend {
            return Err(DatabaseSchema.rejected("backend_mismatch"));
        }
        if (1..VERSION).contains(&version) {
            migrate(&mut db, version).map_err(|error| DatabaseMigration.sqlite(error))?;
        }
        let mut store = Self {
            db,
            digest_key: key,
            path: path.clone(),
            identity,
            managed: backend == "app-server",
            _lock: lock,
            #[cfg(test)]
            fail_finish_ioerr: false,
        };
        store
            .interrupt_unfinished("SERVER_INTERRUPTED", true)
            .map_err(|error| JobRecovery.sqlite(error))?;
        Ok(store)
    }

    pub fn sign(&self, domain: &[u8], bytes: &[u8]) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.digest_key).expect("valid HMAC key");
        mac.update(domain);
        mac.update(bytes);
        mac.finalize().into_bytes().into()
    }

    pub fn check_signature(&self, domain: &[u8], bytes: &[u8], signature: &[u8]) -> bool {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.digest_key).expect("valid HMAC key");
        mac.update(domain);
        mac.update(bytes);
        mac.verify_slice(signature).is_ok()
    }

    pub fn previous_request(&self, id: &str) -> DbResult<Option<(Job, Vec<u8>)>> {
        self.db
            .query_row(
                &format!("SELECT {JOB_COLUMNS}, request_digest FROM jobs WHERE request_id=?1"),
                [id],
                |row| Ok((Job::read(row)?, row.get(13)?)),
            )
            .optional()
    }

    pub fn job(&self, id: &str) -> DbResult<Option<Job>> {
        self.db
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),
                [id],
                Job::read,
            )
            .optional()
    }

    pub fn listed_jobs(
        &self,
        visibility: &str,
        workspace: Option<&str>,
        state: Option<State>,
        before: i64,
        limit: u32,
    ) -> DbResult<Vec<Job>> {
        let mut statement = self.db.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs
             WHERE seq < ?1 AND (?2 IS NULL OR workspace_id = ?2) AND (?3 IS NULL OR state = ?3)
             AND EXISTS (SELECT 1 FROM json_each(?4)
                         WHERE value ->> 0 = workspace_id AND value ->> 1 = workspace_path
                         AND value ->> 2 = workspace_identity)
             ORDER BY seq DESC LIMIT ?5"
        ))?;
        statement
            .query_map(
                params![
                    before,
                    workspace,
                    state.map(State::as_str),
                    visibility,
                    limit + 1
                ],
                Job::read,
            )?
            .collect()
    }

    fn session_row(&self, parent_id: &str) -> DbResult<Option<(String, String, bool)>> {
        self.db
            .query_row(
                "SELECT id, handle, available FROM sessions WHERE head_job_id=?1",
                [parent_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()
    }

    pub fn session_at(&self, parent_id: &str) -> DbResult<Option<(String, Session, bool)>> {
        self.session_row(parent_id)?
            .map(|(id, handle, available)| {
                let handle =
                    serde_json::from_str(&handle).map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok((id, handle, available))
            })
            .transpose()
    }

    pub fn managed_session_at(
        &self,
        parent: &Job,
        workspace: &Workspace,
        scope: &ExecutionScope,
        binding: &ManagedBindings,
        version: &str,
    ) -> DbResult<Option<(String, Session, bool)>> {
        if !self.managed || !self.database_is_current() {
            return Ok(None);
        }
        let Some((id, handle, available)) = self.session_row(&parent.id)? else {
            return Ok(None);
        };
        let Some(saved) = decode_managed_handle(&handle) else {
            return Ok(None);
        };
        if saved.project_id.is_none()
            || saved.project_id != workspace.project_id
            || saved.database != self.path
            || saved.database_identity != self.identity
            || saved.binding != *binding
            || !saved.session.matches(scope, Backend::AppServer, version)
        {
            return Ok(None);
        }
        if parent.id != id
            && (parent.session_id.as_deref() != Some(id.as_str()) || parent.parent_id.is_none())
        {
            return Ok(None);
        }
        let Some(creator) = self.job(&id)? else {
            return Ok(None);
        };
        if creator.state != State::Completed
            || creator.parent_id.is_some()
            || creator.session_id.is_some()
            || creator.workspace_id != parent.workspace_id
            || creator.path != parent.path
            || creator.identity != parent.identity
            || creator.profile != parent.profile
        {
            return Ok(None);
        }
        Ok(Some((id, saved.session, available)))
    }

    fn database_is_current(&self) -> bool {
        private_file(&self.path).is_ok()
            && platform::identity(&self.path).ok() == Some(self.identity)
    }

    pub fn session_busy(&self, session_id: &str) -> DbResult<bool> {
        session_busy(&self.db, session_id)
    }

    pub(super) fn resume_expiry(&self, head: &str) -> DbResult<Option<UtcDateTime>> {
        if self.managed {
            resume_expiry(&self.db, head)
        } else {
            Ok(None)
        }
    }

    pub(super) fn session_status(
        &self,
        head: &Job,
        now: UtcDateTime,
        eligible: bool,
    ) -> DbResult<Option<Value>> {
        if !self.managed {
            return Ok(None);
        }
        let Some((id, available, reason, invalidated_at)) = self
            .db
            .query_row(
                "SELECT s.id, s.available, i.reason, i.invalidated_at
             FROM sessions s LEFT JOIN session_invalidations i ON i.session_id=s.id
             WHERE s.head_job_id=?1",
                [&head.id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        let expiry = if head.state == State::Completed {
            self.resume_expiry(&head.id)?
        } else {
            None
        };
        let busy = self.session_busy(&id)?;
        let state = match reason.as_deref() {
            Some("manual") => "invalidated",
            Some("expired") => "expired",
            Some(_) => return Err(rusqlite::Error::InvalidQuery),
            None if !available && busy => "running",
            None if available && expiry.is_some_and(|expiry| now >= expiry) => "expired",
            None if available && busy => "reserved",
            None if available && eligible => "available",
            None => "unavailable",
        };
        Ok(Some(json!({
            "state": state, "expires_at": expiry.map(utc_string),
            "invalidation_reason": reason, "invalidated_at": invalidated_at,
        })))
    }

    pub(super) fn session_head(&self, id: &str) -> DbResult<Option<String>> {
        self.db
            .query_row(
                "SELECT head_job_id FROM sessions WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
    }

    pub(super) fn invalidate_session(
        &self,
        id: &str,
        head: &str,
        reason: InvalidationReason,
        storage: &Storage,
        artifact_workspaces: &[&str],
    ) -> DbResult<Invalidation> {
        if !self.managed || !self.database_is_current() {
            return Ok(Invalidation::StorageUnavailable);
        }
        // The supervisor is the only writer. Use the same connection to
        // assess capacity and record the transition inside this transaction.
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let available: Option<bool> = tx
            .query_row(
                "SELECT available FROM sessions WHERE id=?1 AND head_job_id=?2",
                params![id, head],
                |row| row.get(0),
            )
            .optional()?;
        let Some(available) = available else {
            return Ok(Invalidation::Unavailable);
        };
        if session_busy(&tx, id)? {
            return Ok(Invalidation::Busy);
        }
        let recorded = tx
            .query_row(
                "SELECT reason, invalidated_at FROM session_invalidations WHERE session_id=?1",
                [id],
                |row| {
                    Ok(Invalidation::Recorded {
                        reason: row.get(0)?,
                        invalidated_at: row.get(1)?,
                    })
                },
            )
            .optional()?;
        if let Some(recorded) = recorded {
            if available {
                return Err(rusqlite::Error::InvalidQuery);
            }
            return Ok(recorded);
        }
        if !available {
            return Ok(Invalidation::Unavailable);
        }
        if !matches!(
            self.check_capacity(storage, None, artifact_workspaces, true),
            Ok(Capacity::Normal | Capacity::Warning)
        ) {
            return Ok(Invalidation::StorageUnavailable);
        }

        let recorded = record_session_invalidation(&tx, id, head, reason, true)?;
        tx.commit()?;
        Ok(recorded)
    }

    pub fn next(&self) -> DbResult<Option<Job>> {
        self.db
            .query_row(
                &format!(
                    "SELECT {JOB_COLUMNS} FROM jobs WHERE state='queued' ORDER BY seq LIMIT 1"
                ),
                [],
                Job::read,
            )
            .optional()
    }

    #[cfg(test)]
    pub(super) fn freeze_page_count(&self) -> DbResult<()> {
        let pages: i64 = self
            .db
            .pragma_query_value(None, "page_count", |row| row.get(0))?;
        self.db.pragma_update(None, "max_page_count", pages)
    }

    pub fn queued_count(&self) -> DbResult<i64> {
        self.db.query_row(
            "SELECT count(*) FROM jobs WHERE state='queued'",
            [],
            |row| row.get(0),
        )
    }

    #[cfg(test)]
    pub(super) fn set_busy_timeout_for_test(&self, timeout: std::time::Duration) -> DbResult<()> {
        self.db.busy_timeout(timeout)
    }

    pub fn blocked(&self, id: &str, workspace: &Workspace) -> DbResult<bool> {
        let identity = serde_json::to_string(&workspace.identity()).expect("workspace identity");
        let mut statement = self.db.prepare(
            "SELECT workspace_id, workspace_path, workspace_identity FROM workspace_blocks",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (blocked_id, path, blocked_identity) = row?;
            if id == blocked_id
                || identity == blocked_identity
                || overlaps(Path::new(&path), &workspace.path)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn enqueue(
        &mut self,
        new: NewJob<'_>,
        expires_at: Option<UtcDateTime>,
        now: impl FnOnce() -> UtcDateTime,
    ) -> DbResult<EnqueueOutcome> {
        let at = utc_string(utc_now());
        let scope = serde_json::to_string(new.scope).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let identity =
            serde_json::to_string(&new.workspace.identity()).expect("workspace identity");
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO jobs (id, request_id, request_digest, workspace_id, workspace_path,
             workspace_identity, profile, scope, state, created_at, queue_deadline_ms,
             timeout_seconds, prompt, parent_job_id, session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                new.id,
                new.request_id,
                new.digest,
                new.workspace_id,
                new.workspace.path.to_str(),
                identity,
                new.profile,
                scope,
                at,
                new.queue_deadline_ms,
                new.timeout_seconds as i64,
                new.prompt,
                new.resume.as_ref().map(|resume| resume.parent_id),
                new.resume.as_ref().map(|resume| resume.session_id)
            ],
        )?;
        append_transition(&tx, new.id, State::Queued, &at, None)?;
        // The sampled admission time remains authoritative through COMMIT.
        if expires_at.is_some_and(|expiry| now() >= expiry) {
            tx.rollback()?;
            return Ok(EnqueueOutcome::SessionExpired);
        }
        tx.commit()?;
        Ok(EnqueueOutcome::Queued)
    }

    pub fn set_state(&mut self, job: &Job, state: State, reason: Option<&str>) -> DbResult<()> {
        let tx = self.db.transaction()?;
        transition(&tx, job, state, reason)?;
        tx.commit()
    }

    pub(super) fn start(
        &self,
        job: &Job,
        deadline: tokio::time::Instant,
    ) -> DbResult<StartOutcome> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        if tokio::time::Instant::now() >= deadline {
            transition(&tx, job, State::TimedOut, Some("QUEUE_TIMEOUT"))?;
            tx.commit()?;
            return Ok(StartOutcome::QueueTimedOut);
        }
        if let (Some(session), Some(parent)) = (&job.session_id, &job.parent_id)
            && tx.execute(
                "UPDATE sessions SET available=0 WHERE id=?1 AND head_job_id=?2 AND available=1",
                params![session, parent],
            )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        transition(&tx, job, State::Running, None)?;
        if tokio::time::Instant::now() >= deadline {
            tx.rollback()?;
            let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
            transition(&tx, job, State::TimedOut, Some("QUEUE_TIMEOUT"))?;
            tx.commit()?;
            return Ok(StartOutcome::QueueTimedOut);
        }
        tx.commit()?;
        Ok(StartOutcome::Running)
    }

    pub fn register_managed_thread(
        &mut self,
        job: &Job,
        session: &Session,
        binding: &ManagedBindings,
        project_id: Option<String>,
        resume_idle_days: Option<u32>,
    ) -> DbResult<bool> {
        if !self.managed
            || session.backend != Backend::AppServer
            || session.origin.is_some()
            || job.parent_id.is_some()
            || job.session_id.is_some()
            || job.state != State::Running
            || job.path != session.scope.workspace
            || !self.database_is_current()
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let handle = serde_json::to_string(&ManagedHandle {
            format_version: MANAGED_HANDLE_VERSION,
            session: session.clone(),
            binding: binding.clone(),
            database: self.path.clone(),
            database_identity: self.identity,
            project_id,
        })
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
        if handle.len() as u64 > MAX_MANAGED_HANDLE_BYTES {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let scope: String = tx.query_row(
            "SELECT scope FROM jobs WHERE id=?1 AND state='running' AND session_id IS NULL",
            [&job.id],
            |row| row.get(0),
        )?;
        if serde_json::from_str::<ExecutionScope>(&scope).ok().as_ref() != Some(&session.scope) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let duplicate: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 OR
             (json_extract(handle, '$.backend')='AppServer'
              AND json_extract(handle, '$.thread_id')=?2))",
            params![job.id, session.thread_id()],
            |row| row.get(0),
        )?;
        if duplicate {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO sessions (id, head_job_id, handle, available, resume_idle_days)
             VALUES (?1, ?1, ?2, 0, ?3)",
            params![job.id, handle, resume_idle_days],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn finish(&mut self, job: &Job, finished: Finish<'_>) -> DbResult<()> {
        if self.managed && job.session_id.is_some() && !self.database_is_current() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let tx = self.db.transaction()?;
        if finished.block {
            block(&tx, job)?;
        }
        transition(&tx, job, finished.state, finished.reason)?;
        if let Some(artifacts) = finished.artifacts {
            artifact_payload::save(&tx, job, artifacts)?;
        }
        if let Some(stop) = finished.stop_reason {
            tx.execute(
                "UPDATE jobs SET stop_reason=?2 WHERE id=?1 AND stop_reason IS NULL",
                params![job.id, stop],
            )?;
        }
        if let Some(report) = finished.report {
            if finished.state == State::Completed
                && let Some(session) = &report.session
            {
                match report.backend {
                    Backend::Mock => save_mock_session(&tx, job, report, session)?,
                    Backend::AppServer
                        if report.turn_conclusion == Some(TurnConclusion::Completed)
                            && report.diagnostics.process.cleanup == CleanupState::Confirmed
                            && report.diagnostics.execution_conditions_verified
                            && report.version.as_deref() == Some(session.version.as_str())
                            && report.thread_id.as_deref() == Some(session.thread_id()) =>
                    {
                        make_managed_session_available(&tx, job, session)?;
                    }
                    Backend::AppServer => {}
                }
            }
            let text = report
                .text
                .as_deref()
                .filter(|text| finished.retain_result && text.len() <= MAX_RESULT_BYTES);
            let process = report.diagnostics.process;
            let (exit_kind, exit_code, signal) = if report.turn_conclusion.is_some()
                || matches!(report.backend, crate::executor::Backend::Mock)
            {
                ("not_applicable", None, None)
            } else if process.cleanup == crate::executor::CleanupState::NotStarted {
                ("not_started", None, None)
            } else if let Some(code) = process.exit_code {
                ("code", Some(code), None)
            } else if let Some(signal) = process.signal {
                ("signal", None, Some(signal))
            } else {
                ("unknown", None, None)
            };
            let events = finished.retain_events.then_some(&report.events);
            let mock_turn_id = report
                .turn_id
                .as_deref()
                .filter(|_| report.backend == crate::executor::Backend::Mock);
            let record = json!({
                "backend": report.backend, "version": report.version, "exit_kind": exit_kind,
                "executor_state": report.state, "error": report.error,
                "exit_code": exit_code, "signal": signal,
                "turn_conclusion": report.turn_conclusion, "events": events,
                "diagnostics": report.diagnostics, "mock_turn_id": mock_turn_id,
            });
            tx.execute(
                "UPDATE jobs SET final_response=?2, execution_report=?3 WHERE id=?1",
                params![job.id, text, record.to_string()],
            )?;
        }
        #[cfg(test)]
        if std::mem::take(&mut self.fail_finish_ioerr) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_WRITE),
                None,
            ));
        }
        tx.commit()
    }

    pub fn saved_result(&self, job: &Job) -> DbResult<SavedResult> {
        self.db.query_row(
            "SELECT final_response, json_extract(execution_report, '$.exit_kind'),
                json_extract(execution_report, '$.exit_code'),
                json_extract(execution_report, '$.signal') FROM jobs WHERE id=?1",
            [&job.id],
            |row| {
                Ok(SavedResult {
                    text: row.get(0)?,
                    exit_kind: row.get(1)?,
                    exit_code: row.get(2)?,
                    signal: row.get(3)?,
                })
            },
        )
    }

    pub fn collection(&self, job_id: &str) -> DbResult<Option<String>> {
        self.db
            .query_row(
                "SELECT state FROM artifact_collections WHERE job_id=?1",
                [job_id],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn artifacts(&self, job_id: &str, after: i64, limit: u32) -> DbResult<Vec<(i64, Value)>> {
        if let Some(page) = artifact_payload::page(&self.db, job_id, after, limit)? {
            return Ok(page);
        }
        let mut statement = self.db.prepare(
            "SELECT seq, id, path, change, size, mtime, sha256 FROM artifacts
             WHERE job_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
        )?;
        statement
            .query_map(params![job_id, after, limit + 1], |row| {
                Ok((
                    row.get(0)?,
                    json!({
                        "artifact_id": row.get::<_, String>(1)?,
                        "path": row.get::<_, String>(2)?,
                        "change": row.get::<_, String>(3)?,
                        "size_bytes": row.get::<_, Option<i64>>(4)?,
                        "mtime": row.get::<_, Option<String>>(5)?,
                        "sha256": row.get::<_, Option<String>>(6)?,
                    }),
                ))
            })?
            .collect()
    }

    pub fn artifact_content(
        &self,
        job_id: &str,
        artifact_id: &str,
    ) -> DbResult<Option<ArtifactContent>> {
        if let Some(content) = artifact_payload::content(&self.db, job_id, artifact_id)? {
            return Ok(content);
        }
        self.db.query_row(
            "SELECT path, sha256, content FROM artifacts WHERE job_id=?1 AND id=?2 AND content IS NOT NULL",
            params![job_id, artifact_id],
            |row| Ok(ArtifactContent {
                path: row.get(0)?,
                sha256: row.get(1)?,
                text: row.get(2)?,
            }),
        ).optional()
    }

    pub fn logs(&self, job: &Job, after: u64, limit: u32) -> DbResult<Vec<Value>> {
        let mut statement = self.db.prepare(
            "SELECT seq, timestamp, state FROM job_transitions WHERE job_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
        )?;
        statement
            .query_map(params![job.id, after as i64, limit + 1], |row| {
                let state: String = row.get(2)?;
                let code = match state.as_str() {
                    "queued" => "QUEUED",
                    "running" => "RUNNING",
                    "cancelling" => "CANCELLING",
                    _ => "TERMINAL",
                };
                Ok(json!({
                    "seq": row.get::<_, i64>(0)?, "timestamp": row.get::<_, String>(1)?,
                    "code": code, "count": 1, "excerpt": null,
                }))
            })?
            .collect()
    }

    pub fn interrupt_unfinished(&mut self, reason: &'static str, startup: bool) -> DbResult<()> {
        let tx = self.db.transaction()?;
        let filter = if startup {
            "state IN ('queued','running','cancelling')"
        } else {
            "state='queued'"
        };
        let jobs = {
            let mut statement =
                tx.prepare(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE {filter}"))?;
            statement
                .query_map([], Job::read)?
                .collect::<DbResult<Vec<_>>>()?
        };
        for job in jobs {
            let reason = if job.state != State::Queued {
                block(&tx, &job)?;
                "CLEANUP_UNCONFIRMED"
            } else {
                reason
            };
            transition(&tx, &job, State::Interrupted, Some(reason))?;
        }
        tx.commit()
    }

    pub fn capacity(
        &self,
        storage: &Storage,
        new_job_artifacts: Option<bool>,
        artifact_workspaces: &[&str],
    ) -> Capacity {
        self.check_capacity(storage, new_job_artifacts, artifact_workspaces, false)
            .unwrap_or(Capacity::Unknown)
    }

    fn check_capacity(
        &self,
        storage: &Storage,
        new_job_artifacts: Option<bool>,
        artifact_workspaces: &[&str],
        session_invalidation: bool,
    ) -> Result<Capacity, ()> {
        let mut jobs = capacity::Jobs {
            managed: self.managed,
            new: u64::from(new_job_artifacts.is_some()),
            artifacts: u64::from(new_job_artifacts == Some(true)),
            session_invalidation,
            ..capacity::Jobs::default()
        };
        let mut statement = self
            .db
            .prepare(
                "SELECT workspace_id, state, count(*) FROM jobs
             WHERE state IN ('queued','running','cancelling') GROUP BY workspace_id, state",
            )
            .map_err(|_| ())?;
        let mut rows = statement.query([]).map_err(|_| ())?;
        while let Some(row) = rows.next().map_err(|_| ())? {
            let workspace: String = row.get(0).map_err(|_| ())?;
            let state: String = row.get(1).map_err(|_| ())?;
            let count = u64::try_from(row.get::<_, i64>(2).map_err(|_| ())?).map_err(|_| ())?;
            match state.as_str() {
                "queued" => jobs.queued = jobs.queued.saturating_add(count),
                "running" => jobs.running = jobs.running.saturating_add(count),
                "cancelling" => jobs.cancelling = jobs.cancelling.saturating_add(count),
                _ => return Err(()),
            }
            if artifact_workspaces.contains(&workspace.as_str()) {
                jobs.artifacts = jobs.artifacts.saturating_add(count);
            }
        }
        let db = fs::metadata(&self.path).map_err(|_| ())?.len();
        let mut used =
            db.saturating_add(directory_bytes(&storage.log_directory, storage.max_bytes)?);
        for suffix in ["-journal", "-wal", "-shm", ".lock"] {
            match fs::symlink_metadata(sidecar(&self.path, suffix)) {
                Ok(metadata) if metadata.is_file() => used = used.saturating_add(metadata.len()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(()),
            }
        }
        let page_size = self
            .db
            .pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))
            .map_err(|_| ())? as u64;
        if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
            return Err(());
        }
        let encoding: String = self
            .db
            .pragma_query_value(None, "encoding", |row| row.get(0))
            .map_err(|_| ())?;
        let text_scale = match encoding.as_str() {
            "UTF-8" => 1,
            "UTF-16le" | "UTF-16be" => 2,
            _ => return Err(()),
        };
        let history = capacity::History::measure(&self.db).map_err(|_| ())?;
        Ok(capacity::budget(
            page_size,
            db,
            used,
            storage.max_bytes,
            &jobs,
            &history,
            text_scale,
        )
        .classify(
            storage.max_bytes,
            storage.warn_capacity_percent,
            free_bytes(&self.path)?,
        ))
    }
}

fn resume_expiry(db: &Connection, head: &str) -> DbResult<Option<UtcDateTime>> {
    let settings: Option<(i64, Option<String>)> = db
        .query_row(
            "SELECT s.resume_idle_days, j.finished_at
             FROM sessions s JOIN jobs j ON j.id=s.head_job_id
             WHERE s.head_job_id=?1 AND s.resume_idle_days IS NOT NULL",
            [head],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    settings
        .map(|(days, finished_at)| resume_deadline(days, finished_at.as_deref()))
        .transpose()
}

fn resume_deadline(days: i64, finished_at: Option<&str>) -> DbResult<UtcDateTime> {
    let invalid = rusqlite::Error::InvalidQuery;
    let finished_at = finished_at.ok_or(rusqlite::Error::InvalidQuery)?;
    if !(1..=i64::from(MAX_SESSION_IDLE_DAYS)).contains(&days) {
        return Err(invalid);
    }
    // Preserve resume deadlines from DBs written before the chrono-to-time
    // migration. Chrono preserved second 60, and adding positive whole days
    // used second 59 with the original fractional part. Time's RFC 3339 parser
    // normalizes leap seconds it accepts, so parsing second 60 directly could
    // change the deadline. Apply the old convention only to this calculation.
    let arithmetic_start = if finished_at.get(17..19) == Some("60") {
        let mut text = finished_at.to_owned();
        text.replace_range(17..19, "59");
        Cow::Owned(text)
    } else {
        Cow::Borrowed(finished_at)
    };
    let start = UtcDateTime::parse(&arithmetic_start, &Rfc3339)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !(1..=9999).contains(&start.year()) || utc_string(start) != arithmetic_start {
        return Err(invalid);
    }
    start
        .checked_add(SignedDuration::days(days))
        .filter(|end| (1..=9999).contains(&end.year()))
        .ok_or(invalid)
}

fn session_busy(db: &Connection, session_id: &str) -> DbResult<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs
         WHERE session_id=?1 AND state IN ('queued','running','cancelling')) OR
         EXISTS(SELECT 1 FROM jobs
         WHERE id=?1 AND state IN ('queued','running','cancelling'))",
        [session_id],
        |row| row.get(0),
    )
}

// The caller owns the exclusion, eligibility and capacity checks.
fn record_session_invalidation(
    tx: &Transaction<'_>,
    id: &str,
    head: &str,
    reason: InvalidationReason,
    was_available: bool,
) -> DbResult<Invalidation> {
    let invalidated_at = utc_string(utc_now());
    let reason = reason.as_str();
    if tx.execute(
        "UPDATE sessions SET available=0 WHERE id=?1 AND head_job_id=?2 AND available=?3",
        params![id, head, was_available],
    )? != 1
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute(
        "INSERT INTO session_invalidations (session_id, reason, invalidated_at)
         VALUES (?1, ?2, ?3)",
        params![id, reason, &invalidated_at],
    )?;
    Ok(Invalidation::Recorded {
        reason: reason.into(),
        invalidated_at,
    })
}

fn save_mock_session(
    tx: &Transaction<'_>,
    job: &Job,
    report: &ExecutionReport,
    session: &Session,
) -> DbResult<()> {
    if report.backend != crate::executor::Backend::Mock
        || report.version.as_deref() != Some(session.version.as_str())
        || report.thread_id.as_deref() != Some(session.thread_id())
    {
        return Ok(());
    }
    let scope: String = tx.query_row("SELECT scope FROM jobs WHERE id=?1", [&job.id], |row| {
        row.get(0)
    })?;
    let scope = serde_json::from_str(&scope).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !session.mock_resume_matches(&scope) {
        return Ok(());
    }
    let handle = serde_json::to_string(session).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if let Some(id) = &job.session_id {
        tx.execute(
            "UPDATE sessions SET head_job_id=?2, available=1
             WHERE id=?1 AND head_job_id=?3 AND handle=?4 AND available=0",
            params![id, job.id, job.parent_id, handle],
        )?;
    } else {
        tx.execute(
            "INSERT INTO sessions (id, head_job_id, handle, available)
             VALUES (?1, ?1, ?2, 1)",
            params![job.id, handle],
        )?;
    }
    Ok(())
}

fn decode_managed_handle(handle: &str) -> Option<ManagedHandle> {
    if handle.len() as u64 > MAX_MANAGED_HANDLE_BYTES {
        return None;
    }
    let saved: ManagedHandle = serde_json::from_str(handle).ok()?;
    (saved.format_version == MANAGED_HANDLE_VERSION
        && saved.session.backend == Backend::AppServer
        && saved.session.origin.is_none()
        && valid_thread_id(saved.session.thread_id()))
    .then_some(saved)
}

fn make_managed_session_available(
    tx: &Transaction<'_>,
    job: &Job,
    session: &Session,
) -> DbResult<()> {
    let (id, old_head) = match (job.session_id.as_deref(), job.parent_id.as_deref()) {
        (None, None) => (job.id.as_str(), job.id.as_str()),
        (Some(id), Some(parent)) => (id, parent),
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let handle = tx
        .query_row(
            "SELECT handle FROM sessions WHERE id=?1 AND head_job_id=?2 AND available=0",
            params![id, old_head],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(handle) = handle else {
        return if job.session_id.is_some() {
            Err(rusqlite::Error::InvalidQuery)
        } else {
            Ok(())
        };
    };
    let saved = decode_managed_handle(&handle).ok_or(rusqlite::Error::InvalidQuery)?;
    if saved.session != *session {
        return Err(rusqlite::Error::InvalidQuery);
    }
    // V1 can establish origin, but has no explicit Project for managed resume.
    if saved.project_id.is_some() {
        if tx.execute(
            "UPDATE sessions SET head_job_id=?3, available=1
             WHERE id=?1 AND head_job_id=?2 AND available=0",
            params![id, old_head, job.id],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
    } else if job.session_id.is_some() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn migrate(db: &mut Connection, version: i64) -> DbResult<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if version == 1 {
        let invalid: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs
         WHERE NOT ((request_id IS NULL AND request_digest IS NULL) OR
                    (request_id IS NOT NULL AND request_digest IS NOT NULL AND length(request_digest) = 32)))",
        [], |row| row.get(0),
    )?;
        if invalid {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.execute_batch(include_str!("schema-v1-to-v2.sql"))?;
    }
    if version <= 2 {
        tx.execute_batch(include_str!("schema-v2-to-v3.sql"))?;
    }
    if version <= 3 {
        tx.execute_batch(include_str!("schema-v3-to-v4.sql"))?;
    }
    if version <= 4 {
        tx.execute_batch(include_str!("schema-v4-to-v5.sql"))?;
    }
    tx.execute_batch(include_str!("schema-v5-to-v6.sql"))?;
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()
}

fn transition(tx: &Transaction<'_>, job: &Job, next: State, reason: Option<&str>) -> DbResult<()> {
    if !job.state.permits(next) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let at = utc_string(utc_now());
    let changed = tx.execute(
        "UPDATE jobs SET state=?3,
         started_at=CASE WHEN ?3='running' THEN ?4 ELSE started_at END,
         finished_at=CASE WHEN ?5 THEN ?4 ELSE NULL END,
         stop_reason=CASE WHEN ?3='cancelling' THEN ?6
                          WHEN ?2='queued' AND ?3='cancelled' THEN 'USER_CANCELLED'
                          ELSE stop_reason END,
         failure_code=CASE WHEN ?5 THEN ?6 ELSE NULL END WHERE id=?1 AND state=?2",
        params![
            job.id,
            job.state.as_str(),
            next.as_str(),
            at,
            next.terminal(),
            reason
        ],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    append_transition(tx, &job.id, next, &at, reason)
}

fn append_transition(
    tx: &Transaction<'_>,
    id: &str,
    next: State,
    at: &str,
    reason: Option<&str>,
) -> DbResult<()> {
    tx.execute(
        "INSERT INTO job_transitions(job_id,timestamp,state,reason) VALUES (?1,?2,?3,?4)",
        params![id, at, next.as_str(), reason],
    )?;
    Ok(())
}

fn block(tx: &Transaction<'_>, job: &Job) -> DbResult<()> {
    tx.execute(
        "INSERT INTO workspace_blocks VALUES (?1, ?2, ?3, ?4, ?5, 'CLEANUP_UNCONFIRMED')",
        params![
            job.id,
            job.workspace_id,
            job.path.to_str(),
            job.identity,
            utc_string(utc_now())
        ],
    )?;
    Ok(())
}

pub(super) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut file = path.as_os_str().to_owned();
    file.push(suffix);
    file.into()
}

pub(super) fn lock_database(
    database: &Path,
    create: bool,
    operation: LockOperation,
) -> Result<LockGuard, StartupError> {
    let stage = Stage::StorageLock;
    let path = sidecar(database, ".lock");
    operation
        .begin()
        .acquire(&path, LockTarget::Database, || {
            validate_private_open(&path, || LockTarget::Database.open_file(&path, create))
        })
        .map_err(|error| match error {
            LockError::Acquire(fs::TryLockError::WouldBlock) => stage.rejected("lock_contended"),
            LockError::Open(error) => stage.lock_open(error),
            LockError::Acquire(fs::TryLockError::Error(error)) => stage.io(error),
        })
}

fn open_private(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    validate_private_open(path, || options.open(path))
}

fn validate_private_open<E: From<io::Error>>(
    path: &Path,
    open: impl FnOnce() -> Result<File, E>,
) -> Result<File, E> {
    match path.symlink_metadata() {
        Ok(_) => {
            private_file(path).map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = open()?;
    private_file(path).map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))?;
    Ok(file)
}

fn directory_bytes(path: &Path, max: u64) -> Result<u64, ()> {
    let mut dirs = vec![path.to_path_buf()];
    let mut entries = 0;
    let mut total = 0_u64;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).map_err(|_| ())? {
            entries += 1;
            if entries > MAX_LOG_ENTRIES {
                return Err(());
            }
            let meta = entry.map_err(|_| ())?.path();
            let stat = fs::symlink_metadata(&meta).map_err(|_| ())?;
            if stat.is_dir() {
                dirs.push(meta);
            } else if stat.is_file() {
                total = total.saturating_add(stat.len());
            } else {
                return Err(());
            }
            if total >= max {
                return Ok(total);
            }
        }
    }
    Ok(total)
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> Result<u64, ()> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| ())?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(());
    }
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_bavail as u128 * stat.f_frsize as u128).min(u128::from(u64::MAX)) as u64)
}

#[cfg(not(unix))]
fn free_bytes(_: &Path) -> Result<u64, ()> {
    Err(())
}

#[cfg(test)]
mod capacity_tests;
#[cfg(test)]
mod date_tests;

#[cfg(all(test, unix))]
mod sqlite_contract_tests;
