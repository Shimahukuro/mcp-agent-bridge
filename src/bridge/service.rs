use super::{
    artifacts,
    backend::ExecutionBackend,
    config::{Config, Logs, Profile, Workspace, valid_id},
    startup::{Stage, StartupError},
    store::{
        ArtifactCollection, Capacity, EnqueueOutcome, Finish, Invalidation, InvalidationReason,
        Job, NewJob, ResumeReservation, StartOutcome, Store,
    },
    types::{
        ApiError, ArtifactPage, ArtifactRef, JobPage, LogPage, Page, Resume, State, Submit,
        unix_millis, utc_now, validate_uuid,
    },
};
use crate::app_server::{ManagedTurn, ThreadRegistration};
use crate::executor::{
    Backend, Cancellation, CleanupState, ExecutionError, ExecutionReport, ExecutionRequest,
    ExecutionScope, ExecutionState, Session, SessionTarget,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::Duration,
};
use time::UtcDateTime;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const REQUEST_DOMAIN: &[u8] = b"submit\0";
const RESUME_DOMAIN: &[u8] = b"resume\0";
const ARTIFACT_CURSOR_DOMAIN: &[u8] = b"artifacts\0";
const JOB_CURSOR_DOMAIN: &[u8] = b"list_jobs\0";
const CURSOR_DOMAIN: &[u8] = b"list_workspaces\0";
const CURSOR_LIFETIME_SECONDS: i64 = 300;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

type Reply = Result<Value, ApiError>;

pub enum Request {
    Health,
    Workspaces(Page),
    Submit(Submit),
    Resume(Resume),
    InvalidateSession(String),
    Jobs(JobPage),
    Artifacts(ArtifactPage),
    ArtifactContent(ArtifactRef),
    Status(String),
    Result(String),
    Cancel(String),
    Log(LogPage),
}

struct Envelope {
    request: Request,
    reply: oneshot::Sender<Reply>,
}

#[derive(Clone)]
pub struct Client {
    sender: mpsc::Sender<Envelope>,
    execution_stop: Arc<Mutex<ExecutionStop>>,
}

impl Client {
    pub async fn request(&self, request: Request) -> Reply {
        let (reply, receive) = oneshot::channel();
        let permit = self
            .sender
            .reserve()
            .await
            .map_err(|_| ApiError::ShuttingDown)?;
        if let Request::Cancel(id) = &request {
            // The active managed job may be waiting on the synchronous
            // registration commit. Signal its worker without waiting for SQLite.
            let mut stop = self.execution_stop.lock().expect("stop control");
            if stop
                .current
                .as_ref()
                .and_then(|job| job.registration_job.as_deref())
                == Some(id)
            {
                stop.request(Stop::Cancelled);
            }
        }
        permit.send(Envelope { request, reply });
        receive.await.unwrap_or(Err(ApiError::ShuttingDown))
    }
}

pub struct Service {
    pub client: Client,
    shutdown: oneshot::Sender<Stop>,
    done: oneshot::Receiver<bool>,
    pub exited: CancellationToken,
    execution_stop: Arc<Mutex<ExecutionStop>>,
    thread: thread::JoinHandle<()>,
}

impl Service {
    pub async fn start(config: Config, backend: ExecutionBackend) -> Result<Self, StartupError> {
        Self::start_inner(
            config,
            backend,
            #[cfg(test)]
            TestHooks::default(),
        )
        .await
    }

    async fn start_inner(
        config: Config,
        backend: ExecutionBackend,
        #[cfg(test)] hooks: TestHooks,
    ) -> Result<Self, StartupError> {
        let (start, started) = oneshot::channel();
        let (sender, incoming) = mpsc::channel(64);
        let (shutdown, stopping) = oneshot::channel();
        let (finish, done) = oneshot::channel();
        let exited = CancellationToken::new();
        let exit_guard = exited.clone().drop_guard();
        let execution_stop = Arc::new(Mutex::new(ExecutionStop::default()));
        let shared_stop = Arc::clone(&execution_stop);
        let thread = thread::Builder::new()
            .name("bridge-jobs".into())
            .spawn(move || {
                let _exit_guard = exit_guard;
                let prepare = || {
                    let execution_runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .thread_name("bridge-executor")
                        .enable_all()
                        .build()
                        .map_err(|error| Stage::ExecutorRuntime.io(error))?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| Stage::ManagerRuntime.io(error))?;
                    let store = Store::open(&config.storage, backend.name())?;
                    Ok((execution_runtime, runtime, store))
                };
                let (execution_runtime, runtime, store) = match prepare() {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let _ = start.send(Err(error));
                        return;
                    }
                };
                #[cfg(test)]
                let store = {
                    let mut store = store;
                    store.fail_finish_ioerr = hooks.fail_finish_ioerr;
                    if let Some(timeout) = hooks.storage_busy_timeout {
                        store
                            .set_busy_timeout_for_test(timeout)
                            .expect("test SQLite busy timeout");
                    }
                    store
                };
                let mut manager = Manager {
                    store,
                    config,
                    execution: execution_runtime.handle().clone(),
                    execution_stop: shared_stop,
                    #[cfg(test)]
                    hooks,
                    backend: Arc::new(backend),
                    pending: HashMap::new(),
                    active: None,
                    cursor_generation: Uuid::new_v4(),
                    capacity: Capacity::Normal,
                    last_version: None,
                    storage_fault: false,
                };
                if start.send(Ok(())).is_ok() {
                    let ok = runtime.block_on(manager.run(incoming, stopping)).is_ok();
                    // Drop the database and lock before telling the main thread to exit.
                    drop(manager);
                    let _ = finish.send(ok);
                }
            })
            .map_err(|error| Stage::ManagerThread.io(error))?;
        let ready = started
            .await
            .unwrap_or_else(|_| Err(Stage::StartupNotification.rejected("readiness_not_reported")));
        if let Err(error) = ready {
            let _ = thread.join();
            return Err(error);
        }
        Ok(Self {
            client: Client {
                sender,
                execution_stop: Arc::clone(&execution_stop),
            },
            shutdown,
            done,
            exited,
            execution_stop,
            thread,
        })
    }

    pub async fn shutdown(self, stop: Stop) -> Result<(), ()> {
        self.execution_stop
            .lock()
            .expect("stop control")
            .shutdown(stop);
        let _ = self.shutdown.send(stop);
        let ok = self.done.await.unwrap_or(false);
        self.thread.join().map_err(|_| ())?;
        ok.then_some(()).ok_or(())
    }
}

#[derive(Default)]
struct ExecutionStop {
    shutdown: Option<Stop>,
    current: Option<CurrentStop>,
}

struct CurrentStop {
    execution: Cancellation,
    registration_job: Option<String>,
    collection: Option<Cancellation>,
    reason: Option<Stop>,
    user_cancelled: bool,
}

impl ExecutionStop {
    fn register(&mut self, execution: Cancellation, registration_job: Option<String>) {
        self.current = Some(CurrentStop {
            execution,
            registration_job,
            collection: None,
            reason: None,
            user_cancelled: false,
        });
        if let Some(cause) = self.shutdown {
            self.request(cause);
        }
    }

    fn request(&mut self, cause: Stop) -> Option<Stop> {
        let current = self.current.as_mut()?;
        if let Some(collection) = &current.collection {
            if cause == Stop::Cancelled {
                collection.cancel();
            }
            return None;
        }
        // A user request also stops a later collection, even when another
        // request already won the executor stop reason.
        current.user_cancelled |= cause == Stop::Cancelled;
        let selected = *current.reason.get_or_insert(cause);
        current.execution.cancel();
        Some(selected)
    }

    // Use the same lock as request() for the executor dispatch decision after
    // the pre-scan. Stops arriving after admission use the executor's token.
    fn execution_budget(&self, deadline: Instant) -> Result<Duration, ExecutionState> {
        let current = self.current.as_ref().expect("active job");
        if current.execution.is_cancelled() {
            return Err(ExecutionState::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ExecutionState::TimedOut);
        }
        Ok(remaining)
    }

    fn begin_collection(&mut self, collection: Cancellation) {
        let current = self.current.as_mut().expect("active job");
        if self.shutdown.is_some() || current.user_cancelled {
            collection.cancel();
        }
        current.collection = Some(collection);
    }

    fn shutdown(&mut self, cause: Stop) {
        let cause = *self.shutdown.get_or_insert(cause);
        if let Some(collection) = self
            .current
            .as_ref()
            .and_then(|current| current.collection.as_ref())
        {
            collection.cancel();
        } else {
            self.request(cause);
        }
    }

    fn finish(&mut self) -> (Option<Stop>, bool) {
        // Called under the same lock as cancellation, immediately before
        // the manager commits. Later requests cannot change this job.
        self.current.take().map_or((None, false), |current| {
            (
                current.reason,
                current.collection.is_some_and(|token| token.is_cancelled()),
            )
        })
    }
}

struct Pending {
    profile: Profile,
    prompt: String,
    timeout: Duration,
    deadline: Instant,
}

struct Active {
    job: Job,
    deadline: Option<Instant>,
    stop: Option<Stop>,
    worker: JoinHandle<RunResult>,
    registration: Option<oneshot::Receiver<ThreadRegistration>>,
}

struct RunResult {
    report: ExecutionReport,
    artifacts: Option<ArtifactCollection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    Deadline,
    ClientDisconnected,
    ServerStopped,
    Storage,
    CliRevoked,
}

impl Stop {
    fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "USER_CANCELLED",
            Self::Deadline => "EXECUTION_TIMEOUT",
            Self::ClientDisconnected => "CLIENT_DISCONNECTED",
            Self::ServerStopped => "SERVER_STOPPED",
            Self::Storage => "STORAGE_UNAVAILABLE",
            Self::CliRevoked => "ISOLATION_UNAVAILABLE",
        }
    }

    fn final_state(
        report: Option<&ExecutionReport>,
        stop: Option<Stop>,
    ) -> (State, Option<&'static str>, bool) {
        let Some(report) = report.filter(|report| {
            report.diagnostics.process.cleanup != CleanupState::Unconfirmed
                && !matches!(
                    report.error,
                    Some(ExecutionError::CleanupUnconfirmed | ExecutionError::WorkspaceBlocked)
                )
        }) else {
            return (State::Interrupted, Some("CLEANUP_UNCONFIRMED"), true);
        };

        // Completed and Failed are authoritative even when a stop raced with the
        // turn. TimedOut already carries the Executor's own deadline decision.
        let (state, reason) = if report.state == ExecutionState::Cancelled {
            stop.map_or_else(|| outcome(report), Stop::outcome)
        } else {
            outcome(report)
        };
        (state, reason, false)
    }

    fn outcome(self) -> (State, Option<&'static str>) {
        match self {
            Self::Cancelled => (State::Cancelled, None),
            Self::Deadline => (State::TimedOut, Some("EXECUTION_TIMEOUT")),
            Self::ClientDisconnected => (State::Interrupted, Some("CLIENT_DISCONNECTED")),
            Self::ServerStopped => (State::Interrupted, Some("SERVER_STOPPED")),
            Self::Storage => (State::Interrupted, Some("STORAGE_UNAVAILABLE")),
            Self::CliRevoked => (State::Interrupted, Some("ISOLATION_UNAVAILABLE")),
        }
    }
}

#[cfg(test)]
type DispatchHook = Box<dyn FnMut(&Request) + Send>;
#[cfg(test)]
type PlanHook = Box<dyn FnMut(&str, Instant) + Send>;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CollectionCheckpoint {
    BeforeScan,
    CandidateReady,
    BeforeCommit,
}

#[cfg(test)]
type CollectionHook = Arc<dyn Fn(CollectionCheckpoint) + Send + Sync>;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistrationCheckpoint {
    BeforeCommit,
    AfterCommit,
}

#[cfg(test)]
type RegistrationHook = Box<dyn Fn(RegistrationCheckpoint) + Send>;

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    registration_checkpoint: Option<RegistrationHook>,
    after_plan: Option<PlanHook>,
    before_dispatch: Option<DispatchHook>,
    after_dispatch: Option<Box<dyn FnMut() + Send>>,
    after_execute: Option<mpsc::UnboundedSender<ExecutionState>>,
    before_scan_read: Option<artifacts::ScanHook>,
    after_scan_read: Option<artifacts::ScanHook>,
    collection_checkpoint: Option<CollectionHook>,
    fail_finish_ioerr: bool,
    storage_busy_timeout: Option<Duration>,
    expiry_clock: Option<Arc<dyn Fn() -> UtcDateTime + Send + Sync>>,
    after_start_commit: Option<Box<dyn Fn() + Send>>,
}

struct Manager {
    store: Store,
    config: Config,
    backend: Arc<ExecutionBackend>,
    pending: HashMap<String, Pending>,
    active: Option<Active>,
    cursor_generation: Uuid,
    capacity: Capacity,
    last_version: Option<String>,
    execution: tokio::runtime::Handle,
    execution_stop: Arc<Mutex<ExecutionStop>>,
    #[cfg(test)]
    hooks: TestHooks,
    storage_fault: bool,
}

impl Manager {
    async fn run(
        &mut self,
        mut requests: mpsc::Receiver<Envelope>,
        mut shutdown: oneshot::Receiver<Stop>,
    ) -> Result<(), ()> {
        let stopped = self.drive(&mut requests, &mut shutdown).await;
        requests.close();
        let cause = stopped.unwrap_or(Stop::Storage);
        // Notify the independent worker before any shutdown storage I/O.
        self.execution_stop
            .lock()
            .expect("stop control")
            .shutdown(cause);
        let active_result = if let Some(mut active) = self.active.take() {
            let transitioned = self.request_stop(&mut active, cause);
            let report = (&mut active.worker).await;
            let finished = self.finish(active, report);
            transitioned.and(finished)
        } else {
            Ok(())
        };
        let queued = self.store.interrupt_unfinished(cause.code(), false);
        self.pending.clear();
        queued.map_err(|_| ())?;
        active_result?;
        stopped.map(|_| ())
    }

    async fn drive(
        &mut self,
        requests: &mut mpsc::Receiver<Envelope>,
        shutdown: &mut oneshot::Receiver<Stop>,
    ) -> Result<Stop, ()> {
        loop {
            match shutdown.try_recv() {
                Ok(cause) => return Ok(cause),
                Err(oneshot::error::TryRecvError::Closed) => return Ok(Stop::ClientDisconnected),
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            self.expire_queue()?;
            if self.active.is_none() {
                self.start_next()?;
            }
            let queue_deadline = self.next_queue_wake();
            let execution_deadline = self
                .active
                .as_ref()
                .filter(|active| active.stop.is_none())
                .and_then(|active| active.deadline);
            let deadline = queue_deadline.into_iter().chain(execution_deadline).min();
            let (worker, registration) = self.active.as_mut().map_or((None, None), |active| {
                (Some(&mut active.worker), active.registration.as_mut())
            });
            tokio::select! {
                biased;
                cause = &mut *shutdown => return Ok(cause.unwrap_or(Stop::ClientDisconnected)),
                report = wait_for_active(worker) => {
                    let mut active = self.active.take().expect("active job");
                    if active.stop.is_none()
                        && report.as_ref().is_ok_and(|result| result.report.state == ExecutionState::TimedOut)
                    {
                        let stopped = self.request_stop(&mut active, Stop::Deadline);
                        let finished = self.finish(active, report);
                        stopped.and(finished)?;
                    } else {
                        self.finish(active, report)?;
                    }
                }
                _ = wait_until(deadline) => {
                    if let Some(mut active) = self.active.take() {
                        let stopped = if execution_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            active.deadline = None;
                            self.request_stop(&mut active, Stop::Deadline)
                        } else {
                            Ok(())
                        };
                        self.active = Some(active);
                        stopped?;
                    }
                }
                registration = wait_for_registration(registration) => {
                    self.active.as_mut().expect("active registration").registration = None;
                    if let Ok(registration) = registration {
                        self.register_thread(registration)?;
                    }
                }
                envelope = requests.recv() => {
                    let Some(envelope) = envelope else { return Ok(Stop::ClientDisconnected); };
                    #[cfg(test)]
                    if let Some(before) = &mut self.hooks.before_dispatch {
                        before(&envelope.request);
                    }
                    if !envelope.reply.is_closed() {
                        let response = self.handle(envelope.request);
                        if self.backend.cli_revoked() && let Some(mut active) = self.active.take() {
                            let stopped = self.request_stop(&mut active, Stop::CliRevoked);
                            self.active = Some(active);
                            stopped?;
                        }
                        #[cfg(test)]
                        if let Some(after) = &mut self.hooks.after_dispatch {
                            after();
                        }
                        let _ = envelope.reply.send(response);
                        if self.storage_fault { return Err(()); }
                    }
                }
            }
        }
    }

    fn register_thread(&mut self, registration: ThreadRegistration) -> Result<(), ()> {
        let ThreadRegistration { session, committed } = registration;
        let active = self.active.as_ref().expect("active registration");
        if active.stop.is_some() || committed.is_closed() {
            return Ok(());
        }
        if active
            .deadline
            .is_none_or(|deadline| Instant::now() >= deadline)
        {
            let mut active = self.active.take().expect("active registration");
            let stopped = self.request_stop(&mut active, Stop::Deadline);
            self.active = Some(active);
            return stopped;
        }
        #[cfg(test)]
        if let Some(checkpoint) = &self.hooks.registration_checkpoint {
            checkpoint(RegistrationCheckpoint::BeforeCommit);
        }
        let bindings = self
            .backend
            .managed_bindings()
            .expect("managed registration");
        let project_id = self.config.workspaces[&active.job.workspace_id]
            .project_id
            .clone();
        let (result, storage_fault) = match self.store.register_managed_thread(
            &active.job,
            &session,
            bindings,
            project_id,
            self.config.sessions.idle_days,
        ) {
            Ok(true) => (Ok(()), false),
            Ok(false) => (Err(ExecutionError::SessionMismatch), false),
            Err(_) => (Err(ExecutionError::StorageUnavailable), true),
        };
        #[cfg(test)]
        if result.is_ok()
            && let Some(checkpoint) = &self.hooks.registration_checkpoint
        {
            checkpoint(RegistrationCheckpoint::AfterCommit);
        }
        let mut stop = self.execution_stop.lock().expect("stop control");
        // The manager's original deadline also covers time spent inside the
        // commit, independently of the executor's cancellation-aware wait.
        if active
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            stop.request(Stop::Deadline);
        }
        let current = stop.current.as_mut().expect("active registration");
        if !current.execution.is_cancelled() {
            let _ = committed.send(result);
        }
        current.registration_job = None;
        if storage_fault { Err(()) } else { Ok(()) }
    }

    fn handle(&mut self, request: Request) -> Reply {
        match request {
            Request::Health => Ok(self.health()),
            Request::Workspaces(page) => self.workspaces(page),
            Request::Submit(input) => self.admit(input, None),
            Request::Resume(input) => self.resume(input),
            Request::InvalidateSession(id) => self.invalidate_session(&id),
            Request::Jobs(page) => self.jobs(page),
            Request::Artifacts(page) => self.artifacts(page),
            Request::ArtifactContent(reference) => self.artifact_content(reference),
            Request::Status(id) => self.job_status(&id),
            Request::Result(id) => self.result(&id),
            Request::Cancel(id) => self.cancel(&id),
            Request::Log(page) => self.logs(page),
        }
    }

    fn artifact_workspaces(&self) -> Vec<&str> {
        self.config
            .workspaces
            .iter()
            .filter(|(_, workspace)| workspace.release.artifact_metadata)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    fn measure(&mut self, new_job_artifacts: Option<bool>) -> Capacity {
        let capacity = self.store.capacity(
            &self.config.storage,
            new_job_artifacts,
            &self.artifact_workspaces(),
        );
        if capacity != self.capacity {
            match capacity {
                Capacity::Normal => {}
                Capacity::Warning => eprintln!("Bridge storage capacity warning"),
                Capacity::Full => eprintln!("Bridge storage capacity exhausted"),
                Capacity::Unknown => eprintln!("Bridge storage capacity unavailable"),
            }
            self.capacity = capacity;
        }
        capacity
    }

    fn health(&mut self) -> Value {
        let artifacts_enabled = self
            .config
            .workspaces
            .values()
            .any(|workspace| workspace.release.artifact_metadata);
        let capacity = self.measure(Some(artifacts_enabled));
        let storage_ok = !matches!(capacity, Capacity::Full | Capacity::Unknown);
        let (backend_ready, [cli, auth, isolation]) = self.backend.checks();
        json!({
            "ready": storage_ok && backend_ready,
            "cli_version": self.last_version,
            "storage_capacity": capacity.as_str(),
            "checks": [
                {"id":"configuration", "state":"ok"},
                {"id":"storage", "state":if storage_ok {"ok"} else {"unavailable"}},
                cli, auth, isolation,
                {"id":"resume", "state":if self.backend.resume_enabled() {"ok"} else {"disabled"}},
                {"id":"invalidate_session", "state":if self.backend.session_invalidation_enabled(&self.config) {"ok"} else {"disabled"}},
            ],
        })
    }

    fn workspaces(&self, page: Page) -> Reply {
        validate_limit(page.limit)?;
        let offset = page
            .cursor
            .as_deref()
            .map(|cursor| self.read_cursor(cursor))
            .transpose()?
            .unwrap_or(0);
        let mut visible = self
            .config
            .workspaces
            .iter()
            .filter(|(_, workspace)| workspace.allow_read)
            .skip(offset);
        let items: Vec<_> = visible
            .by_ref()
            .take(page.limit as usize)
            .map(|(id, ws)| {
                let mut profiles = vec![Profile::ReadOnly];
                if ws.allow_write {
                    profiles.push(Profile::WorkspaceWrite);
                }
                json!({
                    "workspace_id": id,
                    "allowed_profiles": profiles,
                    "model_submission_allowed": ws.allow_model_submission,
                    "release": ws.release,
                })
            })
            .collect();
        let next = visible.next().map(|_| self.cursor(offset + items.len()));
        Ok(json!({"items": items, "next_cursor": next}))
    }

    fn cursor(&self, offset: usize) -> String {
        let mut bytes = Vec::from(self.cursor_generation.as_bytes());
        bytes.extend((offset as u64).to_be_bytes());
        bytes.extend((utc_now().unix_timestamp() + CURSOR_LIFETIME_SECONDS).to_be_bytes());
        bytes.extend(self.store.sign(CURSOR_DOMAIN, &bytes));
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn read_cursor(&self, cursor: &str) -> Result<usize, ApiError> {
        let error = ApiError::CursorInvalid;
        if cursor.len() > 100 {
            return Err(error);
        }
        let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| error)?;
        let bytes: [u8; 64] = bytes.try_into().map_err(|_| error)?;
        let (payload, signature) = bytes.split_at(32);
        if &payload[..16] != self.cursor_generation.as_bytes()
            || !self
                .store
                .check_signature(CURSOR_DOMAIN, payload, signature)
        {
            return Err(error);
        }
        let expires = i64::from_be_bytes(payload[24..32].try_into().expect("fixed cursor"));
        if utc_now().unix_timestamp() >= expires {
            return Err(error);
        }
        let offset = u64::from_be_bytes(payload[16..24].try_into().expect("fixed cursor"));
        usize::try_from(offset).map_err(|_| error)
    }

    fn jobs(&self, page: JobPage) -> Reply {
        validate_limit(page.limit)?;
        let mut visible = Vec::new();
        for (id, workspace) in &self.config.workspaces {
            if workspace.readable() && page.workspace_id.as_ref().is_none_or(|filter| filter == id)
            {
                visible.push(json!([
                    id,
                    workspace.path,
                    serde_json::to_string(&workspace.identity()).expect("workspace identity")
                ]));
            }
        }
        if page.workspace_id.is_some() && visible.is_empty() {
            if page.workspace_id.as_deref().is_some_and(|id| !valid_id(id)) {
                return Err(ApiError::InvalidArgument);
            }
            return Err(ApiError::WorkspaceUnknown);
        }
        let filter = json!([page.workspace_id, page.status.map(State::as_str)]).to_string();
        let before = page
            .cursor
            .as_deref()
            .map(|cursor| self.read_position(cursor, JOB_CURSOR_DOMAIN, &filter))
            .transpose()?
            .unwrap_or(i64::MAX);
        let mut jobs = self
            .store
            .listed_jobs(
                &json!(visible).to_string(),
                page.workspace_id.as_deref(),
                page.status,
                before,
                page.limit,
            )
            .map_err(storage_error)?;
        let next = if jobs.len() > page.limit as usize {
            jobs.pop();
            jobs.last()
                .map(|job| self.position(job.seq, JOB_CURSOR_DOMAIN, &filter))
        } else {
            None
        };
        let items: Vec<_> = jobs.iter().map(Job::summary).collect();
        Ok(json!({"items": items, "next_cursor": next}))
    }

    fn position(&self, position: i64, domain: &[u8], filter: &str) -> String {
        let mut bytes = Vec::from(self.cursor_generation.as_bytes());
        bytes.extend(position.to_be_bytes());
        bytes.extend((utc_now().unix_timestamp() + CURSOR_LIFETIME_SECONDS).to_be_bytes());
        let mut authenticated = bytes.clone();
        authenticated.extend(filter.as_bytes());
        bytes.extend(self.store.sign(domain, &authenticated));
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn read_position(&self, cursor: &str, domain: &[u8], filter: &str) -> Result<i64, ApiError> {
        let error = ApiError::CursorInvalid;
        if cursor.len() > 100 {
            return Err(error);
        }
        let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| error)?;
        let bytes: [u8; 64] = bytes.try_into().map_err(|_| error)?;
        let (payload, signature) = bytes.split_at(32);
        let mut authenticated = payload.to_vec();
        authenticated.extend(filter.as_bytes());
        let expires = i64::from_be_bytes(payload[24..32].try_into().expect("fixed cursor"));
        let position = i64::from_be_bytes(payload[16..24].try_into().expect("fixed cursor"));
        if &payload[..16] != self.cursor_generation.as_bytes()
            || !self
                .store
                .check_signature(domain, &authenticated, signature)
            || utc_now().unix_timestamp() >= expires
            || position < 1
        {
            return Err(error);
        }
        Ok(position)
    }

    fn invalidate_session(&mut self, id: &str) -> Reply {
        if !self.backend.session_invalidation_enabled(&self.config) {
            return Err(ApiError::CapabilityUnavailable);
        }
        let creator = self.visible_job(id)?;
        if creator.parent_id.is_some() || creator.session_id.is_some() {
            return Err(ApiError::NotFound);
        }
        if self.store.session_busy(id).map_err(storage_error)? {
            return Err(ApiError::SessionBusy);
        }
        let head = self
            .store
            .session_head(id)
            .map_err(storage_error)?
            .ok_or(ApiError::NotFound)?;
        let parent = self.visible_job(&head)?;
        let workspace = self.check_visibility(&parent)?;
        if self
            .store
            .blocked(&parent.workspace_id, workspace)
            .map_err(storage_error)?
        {
            return Err(ApiError::IsolationUnavailable);
        }
        let profile = Profile::parse(&parent.profile).ok_or(ApiError::StorageUnavailable)?;
        let scope = workspace
            .scope(&parent.workspace_id, profile)
            .map_err(|_| ApiError::SessionUnavailable)?;
        let (Some(binding), Some(version)) = (
            self.backend.managed_bindings(),
            self.backend.managed_resume_version(),
        ) else {
            return Err(ApiError::CapabilityUnavailable);
        };
        if parent.state != State::Completed
            || !self
                .store
                .managed_session_at(&parent, workspace, &scope, binding, version)
                .map_err(storage_error)?
                .is_some_and(|(session_id, _, _)| session_id == id)
        {
            return Err(ApiError::SessionUnavailable);
        }

        let reason = if self
            .store
            .resume_expiry(&head)
            .map_err(storage_error)?
            .is_some_and(|expiry| self.expiry_now() >= expiry)
        {
            InvalidationReason::Expired
        } else {
            InvalidationReason::Manual
        };
        let saved = self.store.invalidate_session(
            id,
            &head,
            reason,
            &self.config.storage,
            &self.artifact_workspaces(),
        );
        match self.record_write(saved)? {
            Invalidation::Recorded {
                reason,
                invalidated_at,
            } => Ok(json!({
                "session_id": id, "state": if reason == "expired" {"expired"} else {"invalidated"},
                "reason": reason, "invalidated_at": invalidated_at,
            })),
            Invalidation::Busy => Err(ApiError::SessionBusy),
            Invalidation::Unavailable => Err(ApiError::SessionUnavailable),
            Invalidation::StorageUnavailable => Err(ApiError::StorageUnavailable),
        }
    }

    fn resume(&mut self, input: Resume) -> Reply {
        if !self.backend.resume_enabled() {
            return Err(ApiError::CapabilityUnavailable);
        }
        let parent = self.visible_job(&input.parent_job_id)?;
        let profile = Profile::parse(&parent.profile).ok_or(ApiError::StorageUnavailable)?;
        let job = Submit {
            workspace_id: parent.workspace_id.clone(),
            execution_profile: profile,
            prompt: input.prompt,
            timeout_seconds: input.timeout_seconds,
            request_id: input.request_id,
        };
        self.admit(job, Some(parent))
    }

    fn resume_session(
        &self,
        parent: &Job,
        scope: &ExecutionScope,
        reservation: Option<&str>,
    ) -> Result<(String, Session, bool), ApiError> {
        if parent.state != State::Completed {
            return Err(ApiError::InvalidState);
        }
        let session = if self.backend.kind() == Backend::Mock {
            self.store
                .session_at(&parent.id)
                .map_err(storage_error)?
                .filter(|(_, session, _)| session.mock_resume_matches(scope))
        } else {
            let (Some(binding), Some(version)) = (
                self.backend.managed_bindings(),
                self.backend.managed_resume_version(),
            ) else {
                return Err(ApiError::CapabilityUnavailable);
            };
            let workspace = self.check_visibility(parent)?;
            self.store
                .managed_session_at(parent, workspace, scope, binding, version)
                .map_err(storage_error)?
        };
        let (id, session, available) = session.ok_or(ApiError::SessionUnavailable)?;
        if reservation.is_some_and(|reserved| id != reserved) {
            return Err(ApiError::SessionUnavailable);
        }
        Ok((id, session, available))
    }

    fn admit(&mut self, input: Submit, parent: Option<Job>) -> Reply {
        let seconds = input
            .timeout_seconds
            .unwrap_or(self.config.jobs.default_timeout_seconds);
        if !valid_id(&input.workspace_id)
            || input.prompt.trim().is_empty()
            || input.prompt.contains('\0')
            || input.prompt.len() > self.config.jobs.max_prompt_bytes
            || !(1..=self.config.jobs.max_timeout_seconds).contains(&seconds)
        {
            return Err(ApiError::InvalidArgument);
        }
        let (domain, request_bytes) = if let Some(parent) = &parent {
            (RESUME_DOMAIN, json!([parent.id, input.prompt, seconds]))
        } else {
            (
                REQUEST_DOMAIN,
                json!([
                    input.workspace_id,
                    input.execution_profile,
                    input.prompt,
                    seconds
                ]),
            )
        };
        let request_bytes = request_bytes.to_string();
        let digest = if let Some(request_id) = &input.request_id {
            validate_uuid(request_id)?;
            if let Some((job, original)) = self
                .store
                .previous_request(request_id)
                .map_err(storage_error)?
            {
                self.check_visibility(&job)?;
                if !self
                    .store
                    .check_signature(domain, request_bytes.as_bytes(), &original)
                {
                    return Err(ApiError::RequestConflict);
                }
                return Ok(job.reference());
            }
            Some(self.store.sign(domain, request_bytes.as_bytes()))
        } else {
            None
        };
        let workspace = self
            .config
            .workspaces
            .get(&input.workspace_id)
            .ok_or(ApiError::WorkspaceUnknown)?;
        self.backend.check_managed_available()?;
        let scope = workspace
            .scope(&input.workspace_id, input.execution_profile)
            .map_err(|_| ApiError::PolicyDenied)?;
        if self
            .store
            .blocked(&input.workspace_id, workspace)
            .map_err(storage_error)?
        {
            return Err(ApiError::IsolationUnavailable);
        }
        let artifact_metadata = workspace.release.artifact_metadata;
        let reserved = parent
            .as_ref()
            .map(|parent| self.resume_session(parent, &scope, None))
            .transpose()?;
        let mut resume_expires_at = None;
        if let Some((parent, (id, _, available))) = parent.as_ref().zip(reserved.as_ref()) {
            resume_expires_at = self
                .store
                .resume_expiry(&parent.id)
                .map_err(storage_error)?;
            self.check_resume_admission(parent, id, *available, resume_expires_at)?;
        }
        self.backend
            .check(&self.config.workspaces[&input.workspace_id])?;
        if self.store.queued_count().map_err(storage_error)? >= self.config.jobs.max_queued as i64 {
            return Err(ApiError::QueueFull);
        }
        if matches!(
            self.measure(Some(artifact_metadata)),
            Capacity::Full | Capacity::Unknown
        ) {
            return Err(ApiError::StorageUnavailable);
        }
        let workspace = &self.config.workspaces[&input.workspace_id];
        let id = Uuid::new_v4().to_string();
        let queue_timeout = self.config.jobs.queue_timeout_seconds;
        let new = NewJob {
            id: &id,
            request_id: input.request_id.as_deref(),
            digest: digest.as_ref().map(<[u8; 32]>::as_slice),
            workspace_id: &input.workspace_id,
            workspace,
            profile: input.execution_profile.as_str(),
            scope: &scope,
            timeout_seconds: seconds,
            queue_deadline_ms: unix_millis(utc_now()) + (queue_timeout * 1000) as i64,
            prompt: self
                .config
                .storage
                .retain_prompt
                .then_some(input.prompt.as_str()),
            resume: parent
                .as_ref()
                .zip(reserved.as_ref())
                .map(|(parent, (id, _, _))| ResumeReservation {
                    parent_id: &parent.id,
                    session_id: id,
                }),
        };
        #[cfg(test)]
        let expiry_clock = self.hooks.expiry_clock.clone();
        let saved = self.store.enqueue(new, resume_expires_at, || {
            #[cfg(test)]
            if let Some(clock) = &expiry_clock {
                return clock();
            }
            utc_now()
        });
        if let EnqueueOutcome::SessionExpired = self.record_write(saved)? {
            if let Some((parent, (id, _, available))) = parent.as_ref().zip(reserved.as_ref()) {
                self.record_expired_session(parent, id, *available);
            }
            return Err(ApiError::SessionUnavailable);
        }
        self.pending.insert(
            id.clone(),
            Pending {
                profile: input.execution_profile,
                prompt: input.prompt,
                timeout: Duration::from_secs(seconds),
                deadline: Instant::now() + Duration::from_secs(queue_timeout),
            },
        );
        Ok(json!({"job_id": id, "status": State::Queued.as_str()}))
    }

    fn expiry_now(&self) -> UtcDateTime {
        #[cfg(test)]
        if let Some(clock) = &self.hooks.expiry_clock {
            return clock();
        }
        utc_now()
    }

    fn check_resume_admission(
        &mut self,
        parent: &Job,
        id: &str,
        available: bool,
        expires_at: Option<UtcDateTime>,
    ) -> Result<(), ApiError> {
        if expires_at.is_some_and(|expiry| self.expiry_now() >= expiry) {
            self.record_expired_session(parent, id, available);
            return Err(ApiError::SessionUnavailable);
        }
        if self.store.session_busy(id).map_err(storage_error)? {
            return Err(ApiError::SessionBusy);
        }
        if !available {
            return Err(ApiError::SessionUnavailable);
        }
        Ok(())
    }

    fn record_expired_session(&mut self, parent: &Job, id: &str, available: bool) {
        if available {
            let saved = self.store.invalidate_session(
                id,
                &parent.id,
                InvalidationReason::Expired,
                &self.config.storage,
                &self.artifact_workspaces(),
            );
            let _ = self.record_write(saved);
        }
    }

    fn job_status(&self, id: &str) -> Reply {
        let job = self.visible_job(id)?;
        let mut summary = job.summary();
        let workspace = self.check_visibility(&job)?;
        let eligible = if job.state == State::Completed
            && let (Some(binding), Some(version)) = (
                self.backend.managed_bindings(),
                self.backend.managed_resume_version(),
            )
            && let Some(profile) = Profile::parse(&job.profile)
            && let Ok(scope) = workspace.scope(&job.workspace_id, profile)
        {
            !self
                .store
                .blocked(&job.workspace_id, workspace)
                .map_err(storage_error)?
                && self
                    .store
                    .managed_session_at(&job, workspace, &scope, binding, version)
                    .map_err(storage_error)?
                    .is_some()
        } else {
            false
        };
        if let Some(status) = self
            .store
            .session_status(&job, self.expiry_now(), eligible)
            .map_err(storage_error)?
        {
            summary["resume_eligibility"] = status;
        }
        Ok(summary)
    }

    fn check_visibility(&self, job: &Job) -> Result<&Workspace, ApiError> {
        let workspace = self
            .config
            .workspaces
            .get(&job.workspace_id)
            .ok_or(ApiError::NotFound)?;
        if workspace.path != job.path
            || serde_json::to_string(&workspace.identity()).expect("workspace identity")
                != job.identity
            || !workspace.readable()
        {
            return Err(ApiError::NotFound);
        }
        Ok(workspace)
    }

    fn visible_job(&self, id: &str) -> Result<Job, ApiError> {
        validate_uuid(id)?;
        let job = self
            .store
            .job(id)
            .map_err(storage_error)?
            .ok_or(ApiError::NotFound)?;
        self.check_visibility(&job)?;
        Ok(job)
    }

    fn artifacts(&self, page: ArtifactPage) -> Reply {
        validate_limit(page.limit)?;
        let job = self.visible_job(&page.job_id)?;
        if !job.state.terminal() {
            return Err(ApiError::InvalidState);
        }
        let workspace = self.check_visibility(&job)?;
        if !workspace.release.artifact_metadata {
            return Ok(json!({
                "job_id": job.id, "collection": "withheld", "attribution": "unverified",
                "items": [], "next_cursor": null,
            }));
        }
        let after = page
            .cursor
            .as_deref()
            .map(|cursor| self.read_position(cursor, ARTIFACT_CURSOR_DOMAIN, &job.id))
            .transpose()?
            .unwrap_or(0);
        let collection = self.store.collection(&job.id).map_err(storage_error)?;
        // A quoted 1024-byte path can expand in both structured and text output.
        let limit = page.limit.min(32);
        let mut rows = self
            .store
            .artifacts(&job.id, after, limit)
            .map_err(storage_error)?;
        let next = if rows.len() > limit as usize {
            rows.pop();
            rows.last()
                .map(|(seq, _)| self.position(*seq, ARTIFACT_CURSOR_DOMAIN, &job.id))
        } else {
            None
        };
        let items: Vec<_> = rows.into_iter().map(|(_, value)| value).collect();
        Ok(json!({
            "job_id": job.id, "collection": collection.as_deref().unwrap_or("unavailable"),
            "attribution": "unverified", "items": items, "next_cursor": next,
        }))
    }

    fn artifact_content(&self, reference: ArtifactRef) -> Reply {
        validate_uuid(&reference.artifact_id)?;
        let job = self.visible_job(&reference.job_id)?;
        if !job.state.terminal() {
            return Err(ApiError::InvalidState);
        }
        let release = &self.check_visibility(&job)?.release;
        if !release.artifact_content || !release.artifact_metadata {
            return Err(ApiError::ReleaseDisabled);
        }
        let content = self
            .store
            .artifact_content(&job.id, &reference.artifact_id)
            .map_err(storage_error)?
            .ok_or(ApiError::ContentUnavailable)?;
        if !release.artifact_content_paths.contains(&content.path) {
            return Err(ApiError::ContentUnavailable);
        }
        let text = redact(&content.text).ok_or(ApiError::ContentUnavailable)?;
        Ok(json!({
            "job_id": job.id, "artifact_id": reference.artifact_id,
            "redacted": text != content.text, "text": text, "original_sha256": content.sha256,
        }))
    }

    fn result(&self, id: &str) -> Reply {
        let job = self.visible_job(id)?;
        if !job.state.terminal() {
            return Err(ApiError::InvalidState);
        }
        let workspace = self.check_visibility(&job)?;
        let saved = self.store.saved_result(&job).map_err(storage_error)?;
        let (release, text) = if !workspace.release.result_text {
            ("withheld", None)
        } else if let Some(text) = saved.text {
            match redact(&text) {
                Some(text) => ("released", Some(text)),
                None => ("withheld", None),
            }
        } else {
            ("unavailable", None)
        };
        let exit_kind = saved
            .exit_kind
            .as_deref()
            .unwrap_or(if job.started_at.is_some() {
                "unknown"
            } else {
                "not_started"
            });
        Ok(json!({
            "job_id": job.id, "status": job.state.as_str(), "exit_kind": exit_kind,
            "exit_code": saved.exit_code, "signal": saved.signal, "backend": self.backend.name(),
            "failure_code": job.failure, "release": release, "final_response": text, "task_success": null,
        }))
    }

    fn logs(&self, page: LogPage) -> Reply {
        validate_limit(page.limit)?;
        if page.after_seq > MAX_SAFE_INTEGER {
            return Err(ApiError::InvalidArgument);
        }
        let job = self.visible_job(&page.job_id)?;
        if self.check_visibility(&job)?.release.logs == Logs::Disabled {
            return Err(ApiError::ReleaseDisabled);
        }
        let mut items = self
            .store
            .logs(&job, page.after_seq, page.limit)
            .map_err(storage_error)?;
        let has_more = items.len() > page.limit as usize;
        items.truncate(page.limit as usize);
        let next = items
            .last()
            .and_then(|item| item["seq"].as_u64())
            .unwrap_or(page.after_seq);
        Ok(
            json!({"items": items, "next_after_seq": next, "has_more": has_more, "truncated": false}),
        )
    }

    fn cancel(&mut self, id: &str) -> Reply {
        let mut job = self.visible_job(id)?;
        match job.state {
            State::Queued => {
                let saved = self.store.set_state(&job, State::Cancelled, None);
                self.record_write(saved)?;
                self.pending.remove(id);
                job.state = State::Cancelled;
            }
            State::Running | State::Cancelling => {
                if self
                    .active
                    .as_ref()
                    .is_none_or(|active| active.job.id != job.id)
                {
                    return Err(ApiError::Internal);
                }
                let mut active = self.active.take().expect("checked active job");
                let result = self.request_stop(&mut active, Stop::Cancelled);
                job.state = active.job.state;
                self.active = Some(active);
                if result.is_err() {
                    self.storage_fault = true;
                    return Err(ApiError::StorageUnavailable);
                }
            }
            _ => {}
        }
        Ok(job.reference())
    }

    fn record_write<T>(&mut self, result: rusqlite::Result<T>) -> Result<T, ApiError> {
        result.map_err(|error| {
            self.storage_fault = true;
            storage_error(error)
        })
    }

    fn next_queue_wake(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }

    fn expire_queue(&mut self) -> Result<(), ()> {
        let now = Instant::now();
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| now >= pending.deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            let job = self.store.job(&id).map_err(|_| ())?.ok_or(())?;
            self.store
                .set_state(&job, State::TimedOut, Some("QUEUE_TIMEOUT"))
                .map_err(|_| ())?;
            self.pending.remove(&id);
        }
        Ok(())
    }

    fn start_next(&mut self) -> Result<(), ()> {
        while let Some(mut job) = self.store.next().map_err(|_| ())? {
            let pending = self.pending.remove(&job.id).ok_or(())?;
            let check = self.plan(&job, pending.profile);
            #[cfg(test)]
            if let Some(after_plan) = &mut self.hooks.after_plan {
                after_plan(&job.id, pending.deadline);
            }
            if Instant::now() >= pending.deadline {
                self.store
                    .set_state(&job, State::TimedOut, Some("QUEUE_TIMEOUT"))
                    .map_err(|_| ())?;
                continue;
            }
            if self
                .execution_stop
                .lock()
                .expect("stop control")
                .shutdown
                .is_some()
            {
                return Ok(());
            }
            let (scope, session) = match check {
                Ok(plan) => plan,
                Err(error) => {
                    let reason = match error {
                        ApiError::ModelSubmissionDisabled => "MODEL_SUBMISSION_DISABLED",
                        ApiError::AuthUnavailable => "AUTH_UNAVAILABLE",
                        ApiError::CapabilityUnavailable => "CAPABILITY_UNAVAILABLE",
                        ApiError::IsolationUnavailable => "ISOLATION_UNAVAILABLE",
                        ApiError::StorageUnavailable => "STORAGE_UNAVAILABLE",
                        ApiError::SessionUnavailable => "SESSION_UNAVAILABLE",
                        _ => "POLICY_DENIED",
                    };
                    self.store
                        .set_state(&job, State::Failed, Some(reason))
                        .map_err(|_| ())?;
                    continue;
                }
            };
            match self.store.start(&job, pending.deadline).map_err(|_| ())? {
                StartOutcome::Running => {}
                StartOutcome::QueueTimedOut => continue,
            }
            job.state = State::Running;
            #[cfg(test)]
            if let Some(after_commit) = &self.hooks.after_start_commit {
                after_commit();
            }
            // COMMIT itself may have blocked after the final in-transaction check.
            if Instant::now() >= pending.deadline {
                self.store
                    .set_state(&job, State::TimedOut, Some("QUEUE_TIMEOUT"))
                    .map_err(|_| ())?;
                continue;
            }
            let artifact_plan = self
                .config
                .workspaces
                .get(&job.workspace_id)
                .filter(|workspace| workspace.release.artifact_metadata)
                .map(|workspace| {
                    (
                        workspace.identity(),
                        workspace.release.artifact_content_paths.clone(),
                    )
                });
            let mut request = ExecutionRequest {
                scope,
                session,
                prompt: pending.prompt,
                timeout: pending.timeout,
            };
            let deadline = Instant::now() + pending.timeout;
            let cancellation = Cancellation::default();
            let (managed_turn, registration) = if self.backend.managed_bindings().is_some() {
                match &request.session {
                    SessionTarget::New => {
                        let (sender, receiver) = oneshot::channel();
                        (Some(ManagedTurn::New(sender)), Some(receiver))
                    }
                    SessionTarget::Resume(_) => (Some(ManagedTurn::Resume), None),
                }
            } else {
                (None, None)
            };
            self.execution_stop.lock().expect("stop control").register(
                cancellation.clone(),
                registration.as_ref().map(|_| job.id.clone()),
            );
            let worker = self.execution.spawn({
                let backend = Arc::clone(&self.backend);
                let control = Arc::clone(&self.execution_stop);
                #[cfg(test)]
                let after_execute = self.hooks.after_execute.clone();
                #[cfg(test)]
                let (before_scan_read, after_scan_read) = (
                    self.hooks.before_scan_read.clone(),
                    self.hooks.after_scan_read.clone(),
                );
                #[cfg(test)]
                let collection_checkpoint = self.hooks.collection_checkpoint.clone();
                async move {
                    let workspace = request.scope.workspace.clone();
                    let before = artifact_plan.as_ref().and_then(|(identity, _)| {
                        let scan = artifacts::ScanControl::new(&cancellation, Some(deadline));
                        #[cfg(test)]
                        let scan = scan.with_hook(before_scan_read.as_ref());
                        artifacts::capture(&workspace, *identity, &[], &scan).ok()
                    });
                    let budget = control
                        .lock()
                        .expect("stop control")
                        .execution_budget(deadline);
                    let report = match budget {
                        Ok(remaining) => {
                            request.timeout = remaining;
                            backend.execute(request, cancellation, managed_turn).await
                        }
                        Err(state) => ExecutionReport::new(backend.kind(), state),
                    };
                    let artifacts = before
                        .zip(artifact_plan)
                        .filter(|_| {
                            report.diagnostics.process.cleanup == CleanupState::Confirmed
                                || (report.backend == Backend::Mock
                                    && report.state == ExecutionState::Completed)
                        })
                        .and_then(|(before, (identity, paths))| {
                            #[cfg(test)]
                            if let Some(checkpoint) = &collection_checkpoint {
                                checkpoint(CollectionCheckpoint::BeforeScan);
                            }
                            let cancellation = Cancellation::default();
                            control
                                .lock()
                                .expect("stop control")
                                .begin_collection(cancellation.clone());
                            let scan = artifacts::ScanControl::new(&cancellation, None);
                            #[cfg(test)]
                            let scan = scan.with_hook(after_scan_read.as_ref());
                            // An interrupted traversal has no trustworthy absence
                            // information, so discard it rather than publishing a diff.
                            let after =
                                artifacts::capture(&workspace, identity, &paths, &scan).ok()?;
                            let (mut partial, mut changes) = artifacts::changes(before, after);
                            let count = changes.len();
                            changes.retain(|change| {
                                redact(&change.path).as_ref() == Some(&change.path)
                            });
                            partial |= count != changes.len();
                            Some(ArtifactCollection { partial, changes })
                        });
                    #[cfg(test)]
                    if artifacts.is_some()
                        && let Some(checkpoint) = &collection_checkpoint
                    {
                        checkpoint(CollectionCheckpoint::CandidateReady);
                    }
                    #[cfg(test)]
                    if let Some(after) = after_execute {
                        let _ = after.send(report.state);
                    }
                    RunResult { report, artifacts }
                }
            });
            self.active = Some(Active {
                job,
                deadline: Some(deadline),
                stop: None,
                worker,
                registration,
            });
            break;
        }
        Ok(())
    }

    fn plan(
        &mut self,
        job: &Job,
        profile: Profile,
    ) -> Result<(ExecutionScope, SessionTarget), ApiError> {
        self.backend.check_managed_available()?;
        let workspace = self.check_visibility(job)?;
        if self
            .store
            .blocked(&job.workspace_id, workspace)
            .map_err(storage_error)?
        {
            return Err(ApiError::IsolationUnavailable);
        }
        let scope = workspace
            .scope(&job.workspace_id, profile)
            .map_err(|_| ApiError::PolicyDenied)?;
        self.backend.check(workspace)?;
        if matches!(self.measure(None), Capacity::Full | Capacity::Unknown) {
            return Err(ApiError::StorageUnavailable);
        }
        let session = match (&job.session_id, &job.parent_id) {
            (None, None) => SessionTarget::New,
            (Some(id), Some(parent)) if self.backend.resume_enabled() => {
                let parent = self.visible_job(parent)?;
                let (_, session, available) = self.resume_session(&parent, &scope, Some(id))?;
                if !available {
                    return Err(ApiError::SessionUnavailable);
                }
                SessionTarget::Resume(session)
            }
            _ => return Err(ApiError::SessionUnavailable),
        };
        Ok((scope, session))
    }

    fn request_stop(&mut self, active: &mut Active, cause: Stop) -> Result<(), ()> {
        if active.stop.is_some() && cause != Stop::Cancelled {
            return Ok(());
        }
        let selected = self
            .execution_stop
            .lock()
            .expect("stop control")
            .request(cause);
        if let Some(cause) = selected.filter(|_| active.stop.is_none()) {
            active.stop = Some(cause);
            self.store
                .set_state(&active.job, State::Cancelling, Some(cause.code()))
                .map_err(|_| ())?;
            active.job.state = State::Cancelling;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        active: Active,
        report: Result<RunResult, tokio::task::JoinError>,
    ) -> Result<(), ()> {
        let (stop, collection_cancelled) =
            self.execution_stop.lock().expect("stop control").finish();
        let result = report.ok();
        let report = result.as_ref().map(|result| &result.report);
        let stop = stop.or(active.stop).or_else(|| {
            report
                .is_some_and(|report| report.state == ExecutionState::TimedOut)
                .then_some(Stop::Deadline)
        });
        #[cfg(test)]
        if result
            .as_ref()
            .is_some_and(|result| result.artifacts.is_some())
            && let Some(checkpoint) = &self.hooks.collection_checkpoint
        {
            checkpoint(CollectionCheckpoint::BeforeCommit);
        }
        let (state, reason, block) = Stop::final_state(report, stop);
        if let Some(report) = report.filter(|report| report.backend == Backend::AppServer) {
            self.last_version.clone_from(&report.version);
        }
        self.store
            .finish(
                &active.job,
                Finish {
                    state,
                    reason,
                    report,
                    artifacts: result
                        .as_ref()
                        .and_then(|result| result.artifacts.as_ref())
                        .filter(|_| !block && !collection_cancelled),
                    retain_result: self.config.storage.retain_result,
                    retain_events: self.config.storage.retain_jsonl,
                    block,
                    stop_reason: stop.map(Stop::code),
                },
            )
            .map_err(|_| ())
    }
}

async fn wait_for_active(
    worker: Option<&mut JoinHandle<RunResult>>,
) -> Result<RunResult, tokio::task::JoinError> {
    match worker {
        Some(worker) => worker.await,
        None => std::future::pending().await,
    }
}

async fn wait_for_registration(
    registration: Option<&mut oneshot::Receiver<ThreadRegistration>>,
) -> Result<ThreadRegistration, oneshot::error::RecvError> {
    match registration {
        Some(registration) => registration.await,
        None => std::future::pending().await,
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn storage_error(_: rusqlite::Error) -> ApiError {
    ApiError::StorageUnavailable
}

fn validate_limit(limit: u32) -> Result<(), ApiError> {
    if (1..=100).contains(&limit) {
        Ok(())
    } else {
        Err(ApiError::InvalidArgument)
    }
}

fn outcome(report: &ExecutionReport) -> (State, Option<&'static str>) {
    use ExecutionError as E;
    let code = match report.error {
        Some(E::LaunchFailed) => Some("SPAWN_FAILED"),
        Some(E::InvalidFrame | E::UnexpectedResponse) => Some("EVENT_INVALID"),
        Some(E::OutputLimit) => Some("OUTPUT_LIMIT"),
        Some(E::PermissionMismatch | E::InvalidScope) => Some("POLICY_DENIED"),
        Some(E::SessionMismatch) => Some("SESSION_UNAVAILABLE"),
        Some(E::StorageUnavailable) => Some("STORAGE_UNAVAILABLE"),
        Some(E::AuthenticationUnavailable) => Some("AUTH_UNAVAILABLE"),
        Some(E::UnsupportedPlatform | E::ManagedIsolationUnavailable) => {
            Some("ISOLATION_UNAVAILABLE")
        }
        Some(E::MissingCapability | E::LiveUnavailable) => Some("CAPABILITY_UNAVAILABLE"),
        Some(_) => Some("CLI_FAILED"),
        None => None,
    };
    match report.state {
        ExecutionState::Completed => (State::Completed, None),
        ExecutionState::Cancelled => (State::Cancelled, code),
        ExecutionState::TimedOut => (State::TimedOut, Some("EXECUTION_TIMEOUT")),
        ExecutionState::Failed => (State::Failed, code.or(Some("CLI_FAILED"))),
        ExecutionState::Interrupted => (State::Interrupted, code),
    }
}

fn redact(text: &str) -> Option<String> {
    static SECRETS: OnceLock<Regex> = OnceLock::new();
    let cleaned: String = text.chars().filter(|&ch| {
        (!ch.is_control() || matches!(ch, '\t' | '\n'))
            && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }).collect();
    let searchable = cleaned.to_ascii_uppercase();
    if searchable.contains("-----BEGIN") && searchable.contains("PRIVATE KEY-----") {
        return None;
    }
    let secrets = SECRETS.get_or_init(|| Regex::new(
        r#"(?i)\b(?:sk-[a-z0-9_-]{8,}|gh[pousr]_[a-z0-9_]{8,}|github_pat_[a-z0-9_]{8,}|(?:akia|asia)[a-z0-9]{16}|bearer[ \t]+[a-z0-9._~+/=-]+|eyj[a-z0-9_-]+\.[a-z0-9_-]+\.[a-z0-9_-]+|(?:api[_ -]?key|password|access[_ -]?token|refresh[_ -]?token)["']?[ \t]*[:=][ \t]*["']?[^"'\s,;}]+)"#
    ).expect("fixed secret patterns"));
    let redacted = secrets.replace_all(&cleaned, "[REDACTED]");
    (redacted.len() <= crate::executor::MAX_RESULT_BYTES).then(|| redacted.into_owned())
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn result_redacts_known_secret_formats_and_controls() {
        assert_eq!(
            redact("ok\x1b Bearer test.synthetic sk-example_fake\n").unwrap(),
            "ok [REDACTED] [REDACTED]\n"
        );
        assert!(
            redact("-----BEGIN PRIVATE KEY-----\nfixture\n-----END PRIVATE KEY-----").is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unconfirmed_executor_report_blocks_workspace_in_same_run_and_after_restart() {
        use super::{
            ApiError, Config, ExecutionBackend, ExecutionError, Profile, Request, Service, Stop,
            Submit,
        };
        use crate::executor::MockExecutor;
        use std::{
            fs,
            os::unix::fs::DirBuilderExt,
            path::{Path, PathBuf},
            time::Duration,
        };
        use uuid::Uuid;

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Fixture(
            Path::new("/tmp")
                .canonicalize()
                .unwrap()
                .join(Uuid::new_v4().to_string()),
        );
        let mut directories = fs::DirBuilder::new();
        directories.mode(0o700);
        directories.create(&root.0).unwrap();
        for dir in ["storage", "storage/logs", "codex-home", "workspace"] {
            directories.create(root.0.join(dir)).unwrap();
        }
        let settings = root.0.join("bridge.toml");
        fs::write(
            &settings,
            r#"
schema_version = 1
[codex]
executable = "/usr/bin/true"
home = "codex-home"
[storage]
database = "storage/jobs.db"
log_directory = "storage/logs"
[workspaces.synthetic]
path = "workspace"
"#,
        )
        .unwrap();

        fn submit() -> Request {
            Request::Submit(Submit {
                workspace_id: "synthetic".into(),
                execution_profile: Profile::ReadOnly,
                prompt: "Synthetic prompt".into(),
                timeout_seconds: None,
                request_id: None,
            })
        }

        let service = Service::start(
            Config::load(&settings).unwrap(),
            ExecutionBackend::Mock(MockExecutor {
                latency: Duration::from_millis(1),
                output: Err(ExecutionError::CleanupUnconfirmed),
            }),
        )
        .await
        .unwrap();
        let accepted = service.client.request(submit()).await.unwrap();
        let id = accepted["job_id"].as_str().unwrap().to_owned();
        let interrupted = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = service
                    .client
                    .request(Request::Status(id.clone()))
                    .await
                    .unwrap();
                if status["status"] == "interrupted" {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(interrupted["failure_code"], "CLEANUP_UNCONFIRMED");
        assert_eq!(
            service.client.request(submit()).await,
            Err(ApiError::IsolationUnavailable)
        );
        service.shutdown(Stop::ServerStopped).await.unwrap();

        let config = Config::load(&settings).unwrap();
        let mock = ExecutionBackend::prepare(&config, true).unwrap();
        let service = Service::start(config, mock).await.unwrap();
        assert_eq!(
            service.client.request(submit()).await,
            Err(ApiError::IsolationUnavailable)
        );
        let persisted = service.client.request(Request::Status(id)).await.unwrap();
        assert_eq!(persisted, interrupted);
        service.shutdown(Stop::ServerStopped).await.unwrap();
    }
}

#[cfg(all(test, unix))]
mod review_tests;
