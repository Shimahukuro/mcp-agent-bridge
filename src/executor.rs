use crate::platform::FileIdentity;
use serde::{Deserialize, Serialize};
use std::{fmt, future::Future, path::PathBuf, time::Duration};
use tokio::{sync::watch, time::sleep};

pub const MAX_PROMPT_BYTES: usize = 65_536;
pub const MAX_RESULT_BYTES: usize = 65_536;
const MOCK_VERSION: &str = "mock-v1";
const MAX_DURATION: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionScope {
    pub workspace: PathBuf,
    pub permission_profile: String,
    pub allow_read: bool,
    pub allow_write: bool,
    pub allow_agent_network: bool,
    pub allow_model_submission: bool,
    pub configuration_generation: u64,
    pub authentication_generation: u64,
}

impl ExecutionScope {
    pub(crate) fn validate(&self) -> Result<(), ExecutionError> {
        let profile = &self.permission_profile;
        if !self.workspace.is_absolute()
            || self.workspace.to_str().is_none()
            || self.workspace.as_os_str().len() > 4096
            || profile.is_empty()
            || profile.len() > 128
            || !profile
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-:.".contains(&c))
            || !self.allow_read
        {
            return Err(ExecutionError::InvalidScope);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub(crate) thread_id: String,
    pub(crate) scope: ExecutionScope,
    pub(crate) backend: Backend,
    pub(crate) version: String,
    pub(crate) origin: Option<SessionOrigin>,
}

impl Session {
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub(crate) fn mock_resume_matches(&self, scope: &ExecutionScope) -> bool {
        self.origin.is_none()
            && uuid::Uuid::parse_str(self.thread_id()).is_ok()
            && self.matches(scope, Backend::Mock, MOCK_VERSION)
    }

    pub(crate) fn matches(&self, scope: &ExecutionScope, backend: Backend, version: &str) -> bool {
        self.scope == *scope && self.backend == backend && self.version == version
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionOrigin {
    pub workspace: FileIdentity,
    pub executable: FileIdentity,
}

#[derive(Debug, Clone)]
pub enum SessionTarget {
    New,
    Resume(Session),
}

#[derive(Clone)]
pub struct ExecutionRequest {
    pub scope: ExecutionScope,
    pub session: SessionTarget,
    pub prompt: String,
    pub timeout: Duration,
}

impl ExecutionRequest {
    pub(crate) fn validate(&self) -> Result<(), ExecutionError> {
        self.scope.validate()?;
        if self.prompt.len() > MAX_PROMPT_BYTES || self.prompt.trim().is_empty() {
            return Err(ExecutionError::InvalidPrompt);
        }
        if self.timeout.is_zero() || self.timeout > MAX_DURATION {
            return Err(ExecutionError::InvalidTimeout);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    Mock,
    AppServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ExecutionState {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ExecutionError {
    InvalidScope,
    InvalidPrompt,
    InvalidTimeout,
    DeadlineExceeded,
    CancellationRequested,
    SessionMismatch,
    StorageUnavailable,
    Busy,
    WorkspaceBlocked,
    LiveUnavailable,
    ManagedIsolationUnavailable,
    AuthenticationUnavailable,
    TrialRejected,
    UnsupportedPlatform,
    LaunchFailed,
    Io,
    InvalidFrame,
    UnexpectedResponse,
    RemoteError(i64),
    Disconnected,
    OutputLimit,
    MissingCapability,
    PermissionMismatch,
    TurnFailed,
    ProcessFailed,
    CleanupUnconfirmed,
    Internal,
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ExecutionError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CleanupState {
    NotStarted,
    Confirmed,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum StopMethod {
    None,
    StdinClosed,
    Terminated,
    Forced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProcessReport {
    pub cleanup: CleanupState,
    pub stop_method: StopMethod,
    pub isolation_id: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

impl Default for ProcessReport {
    fn default() -> Self {
        Self {
            cleanup: CleanupState::NotStarted,
            stop_method: StopMethod::None,
            isolation_id: None,
            exit_code: None,
            signal: None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostics {
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub notifications: u64,
    pub ignored_notifications: u64,
    pub rejected_requests: u64,
    pub interrupt_requested: bool,
    pub interrupt_confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupt: Option<InterruptDiagnostics>,
    pub execution_conditions_verified: bool,
    pub process: ProcessReport,
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) stop_trace: Option<Box<crate::process::StopTrace>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InterruptDiagnostics {
    pub clock_origin_unix_ms: Option<u64>,
    pub requested_us: u64,
    pub trigger: InterruptTrigger,
    pub waited_for_start_reply: bool,
    pub start_reply_correlated: bool,
    pub rpc: Option<InterruptRpc>,
    pub terminals: Vec<TerminalObservation>,
    pub fallback: Option<InterruptFallback>,
    pub process_stop_started_us: Option<u64>,
    pub process_stop_finished_us: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InterruptTrigger {
    Cancellation,
    Deadline,
    Trial,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InterruptRpc {
    pub id: u64,
    pub send_started_us: u64,
    pub send_finished_us: Option<u64>,
    pub send_error: Option<ExecutionError>,
    pub reply_us: Option<u64>,
    pub reply: Option<InterruptReply>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InterruptReply {
    Accepted,
    Rejected(i64),
    Invalid,
    UnexpectedId(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalObservation {
    pub received_us: u64,
    pub parsed: bool,
    pub thread_matches: Option<bool>,
    pub turn_matches: Option<bool>,
    pub state: Option<TurnConclusion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct InterruptFallback {
    pub at_us: u64,
    pub stage: InterruptStage,
    pub reason: InterruptFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InterruptStage {
    BeforeTurn,
    StartReply,
    Send,
    Reply,
    Terminal,
    ProcessShutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InterruptFailure {
    TurnNotStarted,
    PartialWrite,
    TimedOut,
    Disconnected,
    Error(ExecutionError),
    AbnormalShutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TurnConclusion {
    Completed,
    Failed,
    Interrupted,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub enum WorkEvent {
    TurnStarted,
    TurnFinished(TurnConclusion),
    AgentMessageCompleted,
    UnexpectedToolStarted,
    UnexpectedToolCompleted,
    CanaryCommandStarted,
    CanaryCommandCompleted {
        exit_code: Option<i32>,
        markers: Vec<&'static str>,
    },
}

pub struct ExecutionReport {
    pub backend: Backend,
    pub version: Option<String>,
    pub state: ExecutionState,
    pub session: Option<Session>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub turn_conclusion: Option<TurnConclusion>,
    pub events: Vec<WorkEvent>,
    pub text: Option<String>,
    pub error: Option<ExecutionError>,
    pub diagnostics: Diagnostics,
}

impl ExecutionReport {
    pub(crate) fn new(backend: Backend, state: ExecutionState) -> Self {
        Self {
            backend,
            version: None,
            state,
            session: None,
            thread_id: None,
            turn_id: None,
            turn_conclusion: None,
            events: Vec::new(),
            text: None,
            error: None,
            diagnostics: Diagnostics::default(),
        }
    }

    pub(crate) fn failed(backend: Backend, error: ExecutionError) -> Self {
        let mut report = Self::new(backend, ExecutionState::Failed);
        report.error = Some(error);
        report
    }
}

#[derive(Clone)]
pub struct Cancellation(watch::Sender<bool>);

impl Default for Cancellation {
    fn default() -> Self {
        Self(watch::channel(false).0)
    }
}

impl Cancellation {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub(crate) async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        let _ = receiver.wait_for(|value| *value).await;
    }
}

pub trait Executor: Send + Sync {
    fn execute(
        &self,
        request: ExecutionRequest,
        cancellation: Cancellation,
    ) -> impl Future<Output = ExecutionReport> + Send;
}

pub struct MockExecutor {
    pub latency: Duration,
    pub output: Result<String, ExecutionError>,
}

impl Executor for MockExecutor {
    async fn execute(
        &self,
        request: ExecutionRequest,
        cancellation: Cancellation,
    ) -> ExecutionReport {
        const BACKEND: Backend = Backend::Mock;
        if let Err(error) = request.validate() {
            return ExecutionReport::failed(BACKEND, error);
        }
        if let SessionTarget::Resume(session) = &request.session
            && !session.mock_resume_matches(&request.scope)
        {
            return ExecutionReport::failed(BACKEND, ExecutionError::SessionMismatch);
        }
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => ExecutionReport::new(BACKEND, ExecutionState::Cancelled),
            _ = sleep(request.timeout) => ExecutionReport::new(BACKEND, ExecutionState::TimedOut),
            _ = sleep(self.latency) => {
                match &self.output {
                    Ok(text) if text.len() <= MAX_RESULT_BYTES => {
                        let mut report = ExecutionReport::new(BACKEND, ExecutionState::Completed);
                        report.version = Some(MOCK_VERSION.into());
                        report.turn_id = Some(uuid::Uuid::new_v4().to_string());
                        report.session = Some(match request.session {
                            SessionTarget::Resume(session) => session,
                            SessionTarget::New => Session {
                                thread_id: uuid::Uuid::new_v4().to_string(),
                                scope: request.scope,
                                backend: BACKEND,
                                version: MOCK_VERSION.into(),
                                origin: None,
                            },
                        });
                        report.thread_id = report.session.as_ref().map(|session| session.thread_id.clone());
                        report.text = Some(text.clone());
                        report
                    }
                    Ok(_) => ExecutionReport::failed(BACKEND, ExecutionError::OutputLimit),
                    Err(error) => ExecutionReport::failed(BACKEND, *error),
                }
            }
        }
    }
}
