mod compatibility;
mod interrupt;
mod rpc;
mod turn;
mod validation;

pub use compatibility::{AccountCapabilities, Compatibility};

use crate::{
    executor::{
        Backend, Cancellation, CleanupState, Diagnostics, ExecutionError, ExecutionReport,
        ExecutionRequest, ExecutionScope, ExecutionState, Executor, InterruptFailure,
        InterruptStage, InterruptTrigger, Session, SessionOrigin, SessionTarget, StopMethod,
        TurnConclusion,
    },
    platform,
    process::Process,
};
use interrupt::{Target, TraceClock, interrupt};
use rpc::{Incoming, Rpc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Command,
    sync::{Mutex, oneshot},
    time::{Instant, sleep_until, timeout_at},
};
pub(crate) use turn::valid_id as valid_thread_id;
use turn::{Turn, TurnEvents, TurnStatus, valid_id};
use validation::ManagedValidation;

#[cfg(all(test, unix))]
use turn::CanaryObservation;

const BACKEND: Backend = Backend::AppServer;
const MAX_PROFILE_PAGES: usize = 16;
pub(crate) fn valid_cli_version(value: &str) -> bool {
    value.len() <= 64
        && value.bytes().any(|c| c.is_ascii_digit())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
}

#[derive(Clone)]
pub struct Runtime {
    pub executable: PathBuf,
    pub home: PathBuf,
    pub codex_home: PathBuf,
    pub temp: PathBuf,
    pub path: Vec<PathBuf>,
    pub stop_grace: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authentication {
    ChatGpt,
    ApiKey,
    Absent,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitsProbe {
    UnavailableWithoutAuthentication(i64),
    Responded,
    Unsupported,
}

#[derive(Debug, Default)]
pub struct ProbeReport {
    pub version: Option<String>,
    pub authentication: Option<Authentication>,
    pub requires_openai_auth: Option<bool>,
    pub rate_limits: Option<RateLimitsProbe>,
    pub usage: Option<UsageSnapshot>,
    pub thread_verified: bool,
    pub error: Option<ExecutionError>,
    pub diagnostics: Diagnostics,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub ordinary_usage_allowed: Option<bool>,
    #[serde(rename = "rateLimits")]
    pub limits: UsageLimits,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimits {
    pub primary: Option<UsageWindow>,
    pub secondary: Option<UsageWindow>,
    pub spend_control_reached: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub used_percent: i32,
    pub window_duration_mins: Option<i64>,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum TrialAction {
    #[default]
    Observe,
    #[cfg(all(test, unix))]
    Interrupt,
    #[cfg(all(test, unix))]
    ForceStop,
}

#[cfg(all(test, unix))]
#[derive(Clone)]
pub(crate) struct TrialPermit {
    pub scope: ExecutionScope,
    pub prompt: String,
    pub expected_version: &'static str,
    pub deadline: Instant,
    pub resume: bool,
    pub action: TrialAction,
    pub observation: Option<CanaryObservation>,
    pub used: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone)]
pub struct AppServerExecutor {
    runtime: Runtime,
    compatibility: Compatibility,
    blocked: Arc<Mutex<HashSet<PathBuf>>>,
    #[cfg(all(test, unix))]
    trial: Option<TrialPermit>,
    strict_config: bool,
    managed: Option<Arc<ManagedValidation>>,
    managed_launch: Option<ManagedLaunch>,
    output_limit: usize,
    #[cfg(test)]
    fixture: Option<PathBuf>,
}

pub(crate) type ManagedGuard =
    Arc<dyn Fn(&ExecutionScope) -> Result<(), ExecutionError> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ManagedLaunch {
    pub script: Option<PathBuf>,
    pub version: String,
    pub revoked: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) enum ManagedTurn {
    New(oneshot::Sender<ThreadRegistration>),
    Resume,
}

pub(crate) struct ThreadRegistration {
    pub session: Session,
    pub committed: oneshot::Sender<Result<(), ExecutionError>>,
}

impl AppServerExecutor {
    pub fn new(runtime: Runtime, compatibility: Compatibility) -> Result<Self, ExecutionError> {
        runtime.validate()?;
        Ok(Self {
            runtime,
            compatibility,
            blocked: Arc::default(),
            #[cfg(all(test, unix))]
            trial: None,
            strict_config: false,
            managed: None,
            managed_launch: None,
            output_limit: crate::process::MAX_OUTPUT,
            #[cfg(test)]
            fixture: None,
        })
    }

    pub(crate) fn for_managed_stdio(
        runtime: Runtime,
        compatibility: Compatibility,
        launch: ManagedLaunch,
        output_limit: usize,
        guard: ManagedGuard,
    ) -> Result<Self, ExecutionError> {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err(ExecutionError::UnsupportedPlatform);
        }
        if !compatibility.new_turn {
            return Err(ExecutionError::MissingCapability);
        }
        let mut executor = Self::new(runtime, compatibility)?;
        executor.managed = Some(Arc::new(ManagedValidation::new(guard)?));
        executor.managed_launch = Some(launch);
        executor.strict_config = true;
        executor.output_limit = output_limit;
        Ok(executor)
    }

    pub(crate) fn managed_resume_version(&self) -> Option<&str> {
        self.managed_launch
            .as_ref()
            .filter(|_| self.compatibility.managed_resume)
            .map(|launch| launch.version.as_str())
    }

    pub(crate) fn managed_available(&self) -> Result<(), ExecutionError> {
        if self
            .managed_launch
            .as_ref()
            .is_some_and(|launch| launch.revoked.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err(ExecutionError::ManagedIsolationUnavailable);
        }
        self.managed
            .as_ref()
            .ok_or(ExecutionError::LiveUnavailable)?
            .available()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn for_managed_fixture(
        runtime: Runtime,
        compatibility: Compatibility,
        guard: ManagedGuard,
    ) -> Self {
        let mut executor = Self::new(runtime, compatibility).unwrap();
        executor.managed = Some(Arc::new(ManagedValidation::new(guard).unwrap()));
        executor.managed_launch = Some(ManagedLaunch {
            script: None,
            version: "0.159.2".into(),
            revoked: Arc::default(),
        });
        executor.strict_config = true;
        executor.fixture =
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app_server.py"));
        executor
    }

    #[cfg(all(test, unix))]
    pub(crate) fn for_trial(mut self) -> Self {
        self.strict_config = true;
        self
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_trial_permit(&self, permit: TrialPermit) -> Self {
        Self {
            trial: Some(permit),
            ..self.clone()
        }
    }

    /// Runs the deployed CLI through initialization, account status and an ephemeral thread.
    /// The probe never sends a prompt or starts a turn.
    pub async fn probe(&self, scope: ExecutionScope, limit: Duration) -> ProbeReport {
        self.run_probe(scope, limit, false).await
    }

    /// Reads ChatGPT usage through a probe. No turn is started.
    pub async fn probe_usage(&self, scope: ExecutionScope, limit: Duration) -> ProbeReport {
        self.run_probe(scope, limit, true).await
    }

    async fn run_probe(
        &self,
        scope: ExecutionScope,
        limit: Duration,
        read_usage: bool,
    ) -> ProbeReport {
        let executor = self.clone();
        match tokio::spawn(async move { executor.probe_inner(scope, limit, read_usage).await })
            .await
        {
            Ok(report) => report,
            Err(_) => ProbeReport::failed(ExecutionError::Internal),
        }
    }

    async fn probe_inner(
        &self,
        mut scope: ExecutionScope,
        limit: Duration,
        read_usage: bool,
    ) -> ProbeReport {
        if !self.compatibility.probe || (read_usage && !self.compatibility.account.rate_limits) {
            return ProbeReport::failed(ExecutionError::MissingCapability);
        }
        if limit.is_zero() || limit > Duration::from_secs(60) {
            return ProbeReport::failed(ExecutionError::InvalidTimeout);
        }
        if let Err(error) = self.prepare_scope(&mut scope) {
            return ProbeReport::failed(error);
        }
        let mut blocked = match self.lock_workspace(&scope) {
            Ok(guard) => guard,
            Err(error) => return ProbeReport::failed(error),
        };
        let deadline = Instant::now() + limit;
        let mut report = ProbeReport::default();
        let mut rpc = match self
            .open(
                &scope,
                deadline,
                &Cancellation::default(),
                &mut report.version,
                &mut report.diagnostics,
            )
            .await
        {
            Ok(rpc) => rpc,
            Err(error) => {
                report.error = Some(error);
                block_unconfirmed(&scope, &report.diagnostics, &mut blocked);
                return report;
            }
        };
        let result = timeout_at(deadline, async {
            let account = initialize(&mut rpc).await?;
            report.authentication = Some(account.authentication());
            report.requires_openai_auth = Some(account.requires_openai_auth);
            if read_usage {
                if account.authentication() != Authentication::ChatGpt
                    || !account.requires_openai_auth
                {
                    return Err(ExecutionError::PermissionMismatch);
                }
                report.usage = Some(
                    rpc.request("account/rateLimits/read", Value::Null, ignore)
                        .await?,
                );
            }
            if account.authentication() == Authentication::Absent
                && self.compatibility.account.rate_limits
            {
                report.rate_limits = Some(
                    match rpc
                        .request::<Value>("account/rateLimits/read", Value::Null, ignore)
                        .await
                    {
                        Ok(_) => RateLimitsProbe::Responded,
                        Err(ExecutionError::RemoteError(-32601)) => RateLimitsProbe::Unsupported,
                        Err(ExecutionError::RemoteError(code)) => {
                            RateLimitsProbe::UnavailableWithoutAuthentication(code)
                        }
                        Err(error) => return Err(error),
                    },
                );
            }
            if matches!(
                account.authentication(),
                Authentication::ApiKey | Authentication::Other
            ) {
                return Err(ExecutionError::PermissionMismatch);
            }
            verify_profile(&mut rpc, &scope).await?;
            open_thread(
                &mut rpc,
                &scope,
                &SessionTarget::New,
                true,
                account.authentication(),
                None,
            )
            .await?;
            report.thread_verified = true;
            Ok(())
        })
        .await;
        let result = result.unwrap_or(Err(ExecutionError::DeadlineExceeded));
        report.error = result.err();
        report.diagnostics = self.cleanup(&mut rpc, result.is_ok()).await;
        let issue = stop_issue(&rpc, &report.diagnostics, result.is_ok());
        report.error = issue.or(report.error);
        block_unconfirmed(&scope, &report.diagnostics, &mut blocked);
        report
    }

    async fn execute_inner(
        &self,
        mut request: ExecutionRequest,
        cancellation: Cancellation,
        managed_turn: Option<ManagedTurn>,
    ) -> ExecutionReport {
        if let Err(error) = self.prepare_scope(&mut request.scope) {
            return ExecutionReport::failed(BACKEND, error);
        }
        if !self.compatibility.new_turn
            || (matches!(&request.session, SessionTarget::Resume(_)) && !self.compatibility.resume)
        {
            return ExecutionReport::failed(BACKEND, ExecutionError::MissingCapability);
        }
        let mut blocked = match self.lock_workspace(&request.scope) {
            Ok(guard) => guard,
            Err(error) => return ExecutionReport::failed(BACKEND, error),
        };
        // Only the legacy trial uses executable identity to match a resume.
        let origin = if managed_turn.is_some() {
            None
        } else {
            match self.origin(&request.scope) {
                Ok(origin) => Some(origin),
                Err(error) => return ExecutionReport::failed(BACKEND, error),
            }
        };
        if matches!(&request.session, SessionTarget::Resume(session) if session.origin != origin) {
            return ExecutionReport::failed(BACKEND, ExecutionError::SessionMismatch);
        }
        let clock = TraceClock::new();
        let deadline = Instant::now() + request.timeout;
        let mut report = ExecutionReport::new(BACKEND, ExecutionState::Failed);
        if cancellation.is_cancelled() {
            report.state = ExecutionState::Cancelled;
            note_before_turn(
                &mut report.diagnostics,
                clock,
                InterruptTrigger::Cancellation,
                false,
            );
            return report;
        }

        // Version detection owns a child too, so its cleanup is always awaited.
        let mut rpc = match self
            .open(
                &request.scope,
                deadline,
                &cancellation,
                &mut report.version,
                &mut report.diagnostics,
            )
            .await
        {
            Ok(rpc) => rpc,
            Err(error) => {
                let outcome = match error {
                    ExecutionError::DeadlineExceeded => Outcome::TimedOut,
                    ExecutionError::CancellationRequested => Outcome::Cancelled,
                    error => Outcome::Error(error),
                };
                if let Some(trigger) = stop_trigger(&outcome) {
                    note_before_turn(&mut report.diagnostics, clock, trigger, false);
                }
                apply_outcome(&mut report, outcome);
                block_unconfirmed(&request.scope, &report.diagnostics, &mut blocked);
                return report;
            }
        };
        let version = report
            .version
            .as_deref()
            .expect("version checked")
            .to_owned();
        #[cfg(all(test, unix))]
        let parameters = self
            .trial
            .as_ref()
            .map_or_else(TurnParameters::default, |permit| TurnParameters {
                action: permit.action,
                observation: permit.observation.clone(),
                expected_version: Some(permit.expected_version),
            });
        #[cfg(not(all(test, unix)))]
        let parameters = TurnParameters::default();
        let outcome = run_request(
            &mut rpc,
            &request,
            &version,
            origin,
            TurnControl {
                deadline,
                cancellation: &cancellation,
                interrupt_grace: self.runtime.stop_grace,
                parameters,
                managed: self.managed.as_deref(),
                managed_turn,
            },
            &mut report,
        )
        .await;
        let graceful = matches!(outcome, Outcome::Terminal(_))
            || (matches!(outcome, Outcome::Cancelled | Outcome::TimedOut)
                && rpc.diagnostics.interrupt_confirmed);
        report.diagnostics = self.cleanup(&mut rpc, graceful).await;
        apply_outcome(&mut report, outcome);
        if let Some(issue) = stop_issue(&rpc, &report.diagnostics, graceful) {
            apply_outcome(&mut report, Outcome::Error(issue));
        }
        block_unconfirmed(&request.scope, &report.diagnostics, &mut blocked);
        report
    }

    fn command(&self, workspace: &Path) -> Result<Command, ExecutionError> {
        let mut command = Command::new(&self.runtime.executable);
        if let Some(script) = self
            .managed_launch
            .as_ref()
            .and_then(|launch| launch.script.as_ref())
        {
            command.arg(script);
        }
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            command.arg(fixture);
        }
        command
            .env_clear()
            .current_dir(workspace)
            .env("HOME", &self.runtime.home)
            .env("CODEX_HOME", &self.runtime.codex_home);
        #[cfg(test)]
        if self.fixture.is_some() && std::env::var_os("BRIDGE_TEST_MARKERS").is_some() {
            command.env("BRIDGE_TEST_MARKERS", "1");
        }
        if !self.runtime.path.is_empty() {
            let path = std::env::join_paths(&self.runtime.path)
                .map_err(|_| ExecutionError::InvalidScope)?;
            command.env("PATH", path);
        }
        #[cfg(unix)]
        command.env("TMPDIR", &self.runtime.temp);
        #[cfg(windows)]
        command
            .env("USERPROFILE", &self.runtime.home)
            .env("TEMP", &self.runtime.temp)
            .env("TMP", &self.runtime.temp);
        Ok(command)
    }

    fn prepare_scope(&self, scope: &mut ExecutionScope) -> Result<(), ExecutionError> {
        scope.validate()?;
        scope.workspace =
            std::fs::canonicalize(&scope.workspace).map_err(|_| ExecutionError::InvalidScope)?;
        if !scope.workspace.is_dir() {
            return Err(ExecutionError::InvalidScope);
        }
        for protected in [
            &self.runtime.home,
            &self.runtime.codex_home,
            &self.runtime.temp,
            &self.runtime.executable,
        ]
        .into_iter()
        .chain(&self.runtime.path)
        {
            let protected =
                std::fs::canonicalize(protected).map_err(|_| ExecutionError::InvalidScope)?;
            if protected.starts_with(&scope.workspace) || scope.workspace.starts_with(&protected) {
                return Err(ExecutionError::InvalidScope);
            }
        }
        scope.validate()
    }

    fn origin(&self, scope: &ExecutionScope) -> Result<SessionOrigin, ExecutionError> {
        let workspace =
            platform::identity(&scope.workspace).map_err(|_| ExecutionError::InvalidScope)?;
        let executable = platform::identity(&self.runtime.executable)
            .map_err(|_| ExecutionError::LaunchFailed)?;
        Ok(SessionOrigin {
            workspace,
            executable,
        })
    }

    fn lock_workspace(
        &self,
        scope: &ExecutionScope,
    ) -> Result<tokio::sync::MutexGuard<'_, HashSet<PathBuf>>, ExecutionError> {
        let guard = self.blocked.try_lock().map_err(|_| ExecutionError::Busy)?;
        if guard
            .iter()
            .any(|path| path.starts_with(&scope.workspace) || scope.workspace.starts_with(path))
        {
            return Err(ExecutionError::WorkspaceBlocked);
        }
        Ok(guard)
    }

    async fn open(
        &self,
        scope: &ExecutionScope,
        deadline: Instant,
        cancellation: &Cancellation,
        version: &mut Option<String>,
        diagnostics: &mut Diagnostics,
    ) -> Result<Rpc, ExecutionError> {
        if let Some(validate) = &self.managed {
            check_managed(validate, scope, deadline, cancellation).await?;
        }
        let mut command = self.command(&scope.workspace)?;
        let mut process = Process::spawn(command.arg("--version"), self.output_limit)?;
        let output = match wait_step(process.receive(), deadline, cancellation).await {
            Ok(output) => Ok(output),
            Err(Outcome::Error(error)) => Err(error),
            Err(Outcome::Cancelled) => Err(ExecutionError::CancellationRequested),
            Err(_) => Err(ExecutionError::DeadlineExceeded),
        };
        let stop = process.stop(self.runtime.stop_grace, output.is_ok()).await;
        diagnostics.process = stop;
        (diagnostics.stdout_bytes, diagnostics.stderr_bytes) = process.output_bytes();
        if stop.cleanup != CleanupState::Confirmed {
            return Err(ExecutionError::CleanupUnconfirmed);
        }
        let output = output?;
        if let Some(error) = process.output_fault() {
            return Err(error);
        }
        if stop.exit_code != Some(0) {
            return Err(ExecutionError::ProcessFailed);
        }
        let text = std::str::from_utf8(&output).map_err(|_| ExecutionError::MissingCapability)?;
        let cli = text
            .trim()
            .strip_prefix("codex-cli ")
            .filter(|value| valid_cli_version(value))
            .ok_or(ExecutionError::MissingCapability)?;
        *version = Some(cli.into());
        if cancellation.is_cancelled() {
            return Err(ExecutionError::CancellationRequested);
        }
        if Instant::now() >= deadline {
            return Err(ExecutionError::DeadlineExceeded);
        }
        if let Some(launch) = &self.managed_launch
            && cli != launch.version
        {
            launch
                .revoked
                .store(true, std::sync::atomic::Ordering::Release);
            return Err(ExecutionError::MissingCapability);
        }
        let mut command = self.command(&scope.workspace)?;
        command.args(["app-server", "--listen", "stdio://"]);
        if self.strict_config {
            command.arg("--strict-config");
        }
        let remaining = if let Some(validate) = &self.managed {
            check_managed(validate, scope, deadline, cancellation).await?;
            self.output_limit
                .checked_sub(diagnostics.stdout_bytes + diagnostics.stderr_bytes)
                .filter(|remaining| *remaining > 0)
                .ok_or(ExecutionError::OutputLimit)?
        } else {
            self.output_limit
        };
        let mut rpc = Rpc::new(Process::spawn(&mut command, remaining)?);
        if self.managed.is_some() {
            rpc.diagnostics.stdout_bytes = diagnostics.stdout_bytes;
            rpc.diagnostics.stderr_bytes = diagnostics.stderr_bytes;
        }
        Ok(rpc)
    }

    async fn cleanup(&self, rpc: &mut Rpc, graceful: bool) -> Diagnostics {
        if let Some(trace) = &mut rpc.diagnostics.interrupt {
            trace.process_stop_started_us = Some(rpc.clock.us());
        }
        rpc.diagnostics.process = rpc.process.stop(self.runtime.stop_grace, graceful).await;
        #[cfg(test)]
        {
            rpc.diagnostics.stop_trace = rpc.process.stop_trace.take();
        }
        if let Some(trace) = &mut rpc.diagnostics.interrupt {
            trace.process_stop_finished_us = Some(rpc.clock.us());
            let process = &rpc.diagnostics.process;
            if trace.fallback.is_none()
                && graceful
                && (process.stop_method != StopMethod::StdinClosed || process.exit_code != Some(0))
            {
                trace.fallback = Some(rpc.clock.fallback(
                    InterruptStage::ProcessShutdown,
                    InterruptFailure::AbnormalShutdown,
                ));
            }
        }
        let (stdout, stderr) = rpc.process.output_bytes();
        rpc.diagnostics.stdout_bytes += stdout;
        rpc.diagnostics.stderr_bytes += stderr;
        rpc.diagnostics.clone()
    }
}

impl Runtime {
    fn validate(&self) -> Result<(), ExecutionError> {
        #[cfg(windows)]
        if !self
            .executable
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(ExecutionError::InvalidScope);
        }
        if !self.executable.is_absolute()
            || !self.executable.is_file()
            || [&self.home, &self.codex_home, &self.temp]
                .iter()
                .any(|path| !path.is_absolute() || !path.is_dir())
            || self
                .path
                .iter()
                .any(|path| !path.is_absolute() || !path.is_dir())
            || self.stop_grace.is_zero()
            || self.stop_grace > Duration::from_secs(30)
        {
            return Err(ExecutionError::InvalidScope);
        }
        Ok(())
    }
}

impl Executor for AppServerExecutor {
    async fn execute(
        &self,
        request: ExecutionRequest,
        cancellation: Cancellation,
    ) -> ExecutionReport {
        self.execute_turn(request, cancellation, None).await
    }
}

impl AppServerExecutor {
    pub(crate) async fn execute_turn(
        &self,
        request: ExecutionRequest,
        cancellation: Cancellation,
        managed_turn: Option<ManagedTurn>,
    ) -> ExecutionReport {
        if let Err(error) = request.validate() {
            return ExecutionReport::failed(BACKEND, error);
        }
        #[cfg(test)]
        let fixture = self.fixture.is_some();
        #[cfg(not(test))]
        let fixture = false;
        #[cfg(all(test, unix))]
        let permit = self.trial.as_ref();
        #[cfg(not(all(test, unix)))]
        let permit: Option<()> = None;
        if permit.is_none() && !fixture && self.managed.is_none() {
            return ExecutionReport::failed(BACKEND, ExecutionError::LiveUnavailable);
        }
        if self.managed.is_some() {
            match (&request.session, &managed_turn) {
                (SessionTarget::New, Some(ManagedTurn::New(_))) => {}
                (SessionTarget::New, None) if fixture => {}
                (SessionTarget::New, None) => {
                    return ExecutionReport::failed(BACKEND, ExecutionError::StorageUnavailable);
                }
                (SessionTarget::Resume(_), Some(ManagedTurn::Resume))
                    if self.managed_resume_version().is_some() => {}
                _ => return ExecutionReport::failed(BACKEND, ExecutionError::MissingCapability),
            }
        } else if managed_turn.is_some() {
            return ExecutionReport::failed(BACKEND, ExecutionError::MissingCapability);
        }
        if !request.scope.allow_model_submission {
            return ExecutionReport::failed(BACKEND, ExecutionError::PermissionMismatch);
        }
        if self.managed.is_some()
            && let Err(error) = self.managed_available()
        {
            return ExecutionReport::failed(BACKEND, error);
        }
        #[cfg(all(test, unix))]
        if let Some(permit) = permit
            && (permit.scope != request.scope
                || permit.prompt != request.prompt
                || permit.resume != matches!(request.session, SessionTarget::Resume(_))
                || request.timeout != Duration::from_secs(120)
                || self.runtime.stop_grace != Duration::from_secs(5)
                || Instant::now() + request.timeout + self.runtime.stop_grace * 5
                    >= permit.deadline
                || permit.used.swap(true, std::sync::atomic::Ordering::AcqRel))
        {
            return ExecutionReport::failed(BACKEND, ExecutionError::TrialRejected);
        }
        let executor = self.clone();
        match tokio::spawn(async move {
            executor
                .execute_inner(request, cancellation, managed_turn)
                .await
        })
        .await
        {
            Ok(report) => report,
            Err(_) if self.managed.is_some() => {
                let mut report =
                    ExecutionReport::failed(BACKEND, ExecutionError::CleanupUnconfirmed);
                report.state = ExecutionState::Interrupted;
                report.diagnostics.process.cleanup = CleanupState::Unconfirmed;
                report
            }
            Err(_) => ExecutionReport::failed(BACKEND, ExecutionError::Internal),
        }
    }
}

impl ProbeReport {
    fn failed(error: ExecutionError) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

fn block_unconfirmed(
    scope: &ExecutionScope,
    diagnostics: &Diagnostics,
    blocked: &mut HashSet<PathBuf>,
) {
    if diagnostics.process.cleanup == CleanupState::Unconfirmed {
        blocked.insert(scope.workspace.clone());
    }
}

fn stop_issue(rpc: &Rpc, diagnostics: &Diagnostics, graceful: bool) -> Option<ExecutionError> {
    if diagnostics.process.cleanup != CleanupState::Confirmed {
        return Some(ExecutionError::CleanupUnconfirmed);
    }
    if graceful
        && (diagnostics.process.stop_method != StopMethod::StdinClosed
            || diagnostics.process.exit_code != Some(0))
    {
        return Some(ExecutionError::ProcessFailed);
    }
    rpc.process.output_fault()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Init {
    user_agent: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountReply {
    requires_openai_auth: bool,
    // Null is permitted by the schema. Ignore account email, plan and any additional data.
    account: Option<Account>,
}

#[derive(Deserialize)]
struct Account {
    #[serde(rename = "type")]
    kind: String,
}

impl AccountReply {
    fn authentication(&self) -> Authentication {
        match self.account.as_ref().map(|account| account.kind.as_str()) {
            None => Authentication::Absent,
            Some("apiKey") => Authentication::ApiKey,
            Some("chatgpt") => Authentication::ChatGpt,
            Some(_) => Authentication::Other,
        }
    }
}

async fn initialize(rpc: &mut Rpc) -> Result<AccountReply, ExecutionError> {
    let result: Init = rpc
        .request(
            "initialize",
            json!({
                "clientInfo": {"name": "mcp-agent-bridge", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
            ignore,
        )
        .await?;
    if result.user_agent.is_empty() {
        return Err(ExecutionError::MissingCapability);
    }
    rpc.notify("initialized").await?;
    rpc.request("account/read", json!({"refreshToken": false}), ignore)
        .await
}

fn ignore(_: &str, _: Value) -> Result<bool, ExecutionError> {
    Ok(false)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profiles {
    data: Vec<Profile>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Profile {
    id: String,
    allowed: bool,
}

async fn verify_profile(rpc: &mut Rpc, scope: &ExecutionScope) -> Result<(), ExecutionError> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    for _ in 0..MAX_PROFILE_PAGES {
        let result: Profiles = rpc
            .request(
                "permissionProfile/list",
                json!({"cwd": scope.workspace, "limit": 100, "cursor": cursor}),
                ignore,
            )
            .await?;
        for profile in result.data {
            if profile.id == scope.permission_profile {
                return if profile.allowed {
                    Ok(())
                } else {
                    Err(ExecutionError::PermissionMismatch)
                };
            }
        }
        let Some(next) = result.next_cursor else {
            return Err(ExecutionError::PermissionMismatch);
        };
        if next.len() > 1024 || !seen.insert(next.clone()) {
            return Err(ExecutionError::InvalidFrame);
        }
        cursor = Some(next);
    }
    Err(ExecutionError::OutputLimit)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadResponse {
    thread: Thread,
    cwd: PathBuf,
    approval_policy: String,
    active_permission_profile: Option<ProfileId>,
    model_provider: String,
    runtime_workspace_roots: Option<Vec<PathBuf>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    cwd: PathBuf,
    model_provider: String,
    ephemeral: bool,
}

#[derive(Deserialize)]
struct ProfileId {
    id: String,
}

async fn open_thread(
    rpc: &mut Rpc,
    scope: &ExecutionScope,
    target: &SessionTarget,
    ephemeral: bool,
    auth: Authentication,
    managed: Option<&ManagedValidation>,
) -> Result<String, ExecutionError> {
    let mut params = json!({"cwd": scope.workspace, "approvalPolicy": "never", "permissions": scope.permission_profile});
    let managed_resume = managed.is_some() && matches!(target, SessionTarget::Resume(_));
    let method = match target {
        SessionTarget::New => {
            params["ephemeral"] = json!(ephemeral);
            "thread/start"
        }
        SessionTarget::Resume(session) => {
            params["threadId"] = json!(session.thread_id);
            params["excludeTurns"] = json!(true);
            if managed_resume {
                params["runtimeWorkspaceRoots"] = json!([scope.workspace]);
            }
            "thread/resume"
        }
    };
    let response: ThreadResponse = rpc.request(method, params, ignore).await?;
    let workspace = scope.workspace.clone();
    let cwd = response.cwd;
    let thread_cwd = response.thread.cwd;
    let roots = response.runtime_workspace_roots;
    let check_directories = move || {
        let roots_match = !managed_resume
            || matches!(roots.as_deref(), Some([root]) if same_directory(root, &workspace));
        if same_directory(&cwd, &workspace)
            && same_directory(&thread_cwd, &workspace)
            && roots_match
        {
            Ok(())
        } else {
            Err(ExecutionError::PermissionMismatch)
        }
    };
    if let Some(managed) = managed {
        managed.inspect(check_directories).await?;
    } else {
        check_directories()?;
    }
    if response.approval_policy != "never"
        || response
            .active_permission_profile
            .as_ref()
            .map(|profile| profile.id.as_str())
            != Some(&scope.permission_profile)
        || response.model_provider != "openai"
        || response.thread.model_provider != "openai"
        || response.thread.ephemeral != ephemeral
        || (!ephemeral && auth != Authentication::ChatGpt)
    {
        return Err(ExecutionError::PermissionMismatch);
    }
    if !valid_id(&response.thread.id)
        || matches!(target, SessionTarget::Resume(session) if session.thread_id != response.thread.id)
    {
        return Err(ExecutionError::SessionMismatch);
    }
    Ok(response.thread.id)
}

fn same_directory(path: &Path, canonical: &Path) -> bool {
    path.is_absolute() && std::fs::canonicalize(path).is_ok_and(|path| path == canonical)
}

#[derive(Deserialize)]
struct TurnReply {
    turn: Turn,
}

enum Outcome {
    Terminal(TurnStatus),
    Cancelled,
    TimedOut,
    Error(ExecutionError),
}

fn apply_outcome(report: &mut ExecutionReport, outcome: Outcome) {
    report.state = match outcome {
        Outcome::Terminal(TurnStatus::Completed) => ExecutionState::Completed,
        Outcome::Terminal(TurnStatus::Interrupted)
        | Outcome::Error(ExecutionError::CleanupUnconfirmed) => ExecutionState::Interrupted,
        Outcome::Terminal(_) | Outcome::Error(_) => ExecutionState::Failed,
        Outcome::Cancelled => ExecutionState::Cancelled,
        Outcome::TimedOut => ExecutionState::TimedOut,
    };
    report.error = match outcome {
        Outcome::Terminal(TurnStatus::Failed | TurnStatus::InProgress) => {
            Some(ExecutionError::TurnFailed)
        }
        Outcome::Error(error) => Some(error),
        _ => None,
    };
    if report.state != ExecutionState::Completed {
        report.session = None;
        if report.turn_conclusion != Some(TurnConclusion::Completed) {
            report.text = None;
        }
    }
}

struct TurnControl<'a> {
    deadline: Instant,
    cancellation: &'a Cancellation,
    interrupt_grace: Duration,
    parameters: TurnParameters,
    managed: Option<&'a ManagedValidation>,
    managed_turn: Option<ManagedTurn>,
}

#[derive(Default)]
struct TurnParameters {
    action: TrialAction,
    observation: Option<turn::CanaryObservation>,
    expected_version: Option<&'static str>,
}

async fn run_request(
    rpc: &mut Rpc,
    request: &ExecutionRequest,
    version: &str,
    origin: Option<SessionOrigin>,
    control: TurnControl<'_>,
    report: &mut ExecutionReport,
) -> Outcome {
    let TurnControl {
        deadline,
        cancellation,
        interrupt_grace,
        parameters,
        managed,
        managed_turn,
    } = control;
    let setup = async {
        if parameters
            .expected_version
            .is_some_and(|expected| expected != version)
        {
            return Err(ExecutionError::MissingCapability);
        }
        if let SessionTarget::Resume(session) = &request.session
            && !session.matches(&request.scope, BACKEND, version)
        {
            return Err(ExecutionError::SessionMismatch);
        }
        let account = initialize(rpc).await?;
        if managed.is_some()
            && (account.authentication() != Authentication::ChatGpt
                || !account.requires_openai_auth)
        {
            return Err(ExecutionError::AuthenticationUnavailable);
        }
        if account.authentication() != Authentication::ChatGpt
            || (parameters.expected_version.is_some() && !account.requires_openai_auth)
            || !request.scope.allow_model_submission
        {
            return Err(ExecutionError::PermissionMismatch);
        }
        verify_profile(rpc, &request.scope).await?;
        open_thread(
            rpc,
            &request.scope,
            &request.session,
            false,
            account.authentication(),
            managed,
        )
        .await
    };
    let thread_id = match wait_step(setup, deadline, cancellation).await {
        Ok(id) => id,
        Err(outcome) => {
            if let Some(trigger) = stop_trigger(&outcome) {
                let pending_write = rpc.write_pending();
                note_before_turn(&mut rpc.diagnostics, rpc.clock, trigger, pending_write);
            }
            return outcome;
        }
    };
    let mut params = json!({"threadId": thread_id, "input": [{"type": "text", "text": request.prompt, "text_elements": []}],
        "cwd": request.scope.workspace, "approvalPolicy": "never", "permissions": request.scope.permission_profile});
    if matches!(managed_turn, Some(ManagedTurn::Resume)) {
        params["runtimeWorkspaceRoots"] = json!([request.scope.workspace]);
    }
    let start = async {
        let session = Session {
            thread_id: thread_id.clone(),
            scope: request.scope.clone(),
            backend: BACKEND,
            version: version.into(),
            origin,
        };
        if let Some(ManagedTurn::New(registrar)) = managed_turn {
            wait_step(
                async {
                    let (committed, confirmation) = oneshot::channel();
                    registrar
                        .send(ThreadRegistration {
                            session: session.clone(),
                            committed,
                        })
                        .map_err(|_| ExecutionError::StorageUnavailable)?;
                    confirmation
                        .await
                        .map_err(|_| ExecutionError::StorageUnavailable)?
                },
                deadline,
                cancellation,
            )
            .await?;
        }
        if let Some(managed) = managed {
            wait_guard(managed, &request.scope, deadline, cancellation).await?;
        }
        report.thread_id = Some(thread_id.clone());
        rpc.diagnostics.execution_conditions_verified = true;
        report.session = Some(session);
        let start_id = rpc.reserve_id();
        wait_step(
            rpc.send_request(start_id, "turn/start", params),
            deadline,
            cancellation,
        )
        .await
        .map(|()| start_id)
    }
    .await;
    let start_id = match start {
        Ok(id) => id,
        Err(outcome) => {
            if let Some(trigger) = stop_trigger(&outcome) {
                let pending_write = rpc.write_pending();
                note_before_turn(&mut rpc.diagnostics, rpc.clock, trigger, pending_write);
            }
            return outcome;
        }
    };
    #[cfg(all(test, unix))]
    let synchronized = parameters.observation.is_some();
    let mut events = TurnEvents::new(
        thread_id.clone(),
        parameters.observation,
        parameters.expected_version.is_some(),
        rpc.clock,
    );
    let reply = match wait_step(
        rpc.await_reply::<TurnReply>(start_id, |method, params| events.receive(method, params)),
        deadline,
        cancellation,
    )
    .await
    {
        Ok(reply) => reply,
        Err(outcome) => {
            let outcome = finish_stop(
                rpc,
                &mut events,
                &thread_id,
                Target::PendingStart(start_id),
                outcome,
                interrupt_grace,
                false,
            )
            .await;
            events.finish(report);
            return outcome;
        }
    };
    if let Err(error) = validate_start(&mut events, &reply) {
        events.terminal = None;
        events.finish(report);
        return Outcome::Error(error);
    }
    let turn_id = reply.turn.id;
    let (outcome, trial) = match parameters.action {
        TrialAction::Observe => (
            match wait_step(wait_terminal(rpc, &mut events), deadline, cancellation).await {
                Ok(status) => Outcome::Terminal(status),
                Err(outcome) => outcome,
            },
            false,
        ),
        #[cfg(all(test, unix))]
        action => {
            let ready = if synchronized {
                wait_step(wait_for_command(rpc, &mut events), deadline, cancellation).await
            } else if events.terminal.is_none() {
                Ok(())
            } else {
                Err(Outcome::Error(ExecutionError::UnexpectedResponse))
            };
            match (ready, action) {
                (Err(outcome), _) => (outcome, false),
                (Ok(()), TrialAction::Interrupt) => (Outcome::Cancelled, true),
                (Ok(()), TrialAction::ForceStop) => {
                    let error = rpc
                        .process
                        .inject_failure()
                        .err()
                        .unwrap_or(ExecutionError::ProcessFailed);
                    (Outcome::Error(error), false)
                }
                _ => unreachable!(),
            }
        }
    };
    let outcome = finish_stop(
        rpc,
        &mut events,
        &thread_id,
        Target::Active(turn_id),
        outcome,
        interrupt_grace,
        trial,
    )
    .await;
    events.finish(report);
    outcome
}

fn validate_start(events: &mut TurnEvents, reply: &TurnReply) -> Result<(), ExecutionError> {
    let correlated = events.correlate(&reply.turn.id);
    for observation in &mut events.terminals {
        if observation.thread_matches == Some(true) && observation.turn_matches.is_none() {
            observation.turn_matches = Some(correlated.is_ok());
        }
    }
    correlated?;
    if reply.turn.status != TurnStatus::InProgress && events.terminal != Some(reply.turn.status) {
        return Err(ExecutionError::UnexpectedResponse);
    }
    Ok(())
}

fn stop_trigger(outcome: &Outcome) -> Option<InterruptTrigger> {
    match outcome {
        Outcome::Cancelled => Some(InterruptTrigger::Cancellation),
        Outcome::TimedOut => Some(InterruptTrigger::Deadline),
        _ => None,
    }
}

fn note_before_turn(
    diagnostics: &mut Diagnostics,
    clock: TraceClock,
    trigger: InterruptTrigger,
    partial: bool,
) {
    let mut trace = clock.trace(trigger);
    trace.fallback = Some(clock.fallback(
        InterruptStage::BeforeTurn,
        if partial {
            InterruptFailure::PartialWrite
        } else {
            InterruptFailure::TurnNotStarted
        },
    ));
    diagnostics.interrupt = Some(trace);
}

async fn finish_stop(
    rpc: &mut Rpc,
    events: &mut TurnEvents,
    thread_id: &str,
    target: Target,
    outcome: Outcome,
    grace: Duration,
    trial: bool,
) -> Outcome {
    let Some(cause) = stop_trigger(&outcome) else {
        return outcome;
    };
    match interrupt(
        rpc,
        events,
        thread_id,
        target,
        if trial {
            InterruptTrigger::Trial
        } else {
            cause
        },
        grace,
    )
    .await
    {
        Some(status @ (TurnStatus::Completed | TurnStatus::Failed)) => Outcome::Terminal(status),
        Some(TurnStatus::Interrupted) if !rpc.diagnostics.interrupt_confirmed => {
            Outcome::Terminal(TurnStatus::Interrupted)
        }
        _ => outcome,
    }
}

#[cfg(all(test, unix))]
async fn wait_for_command(rpc: &mut Rpc, events: &mut TurnEvents) -> Result<(), ExecutionError> {
    loop {
        if events.unexpected_tool {
            return Err(ExecutionError::PermissionMismatch);
        }
        if events.terminal.is_some() {
            return Err(ExecutionError::UnexpectedResponse);
        }
        if events.command_started {
            return Ok(());
        }
        turn_notification(rpc, events).await?;
    }
}

async fn wait_terminal(
    rpc: &mut Rpc,
    events: &mut TurnEvents,
) -> Result<TurnStatus, ExecutionError> {
    loop {
        if let Some(status) = events.terminal {
            return Ok(status);
        }
        turn_notification(rpc, events).await?;
    }
}

async fn turn_notification(rpc: &mut Rpc, events: &mut TurnEvents) -> Result<(), ExecutionError> {
    match rpc.next().await? {
        Incoming::Reply(..) => return Err(ExecutionError::UnexpectedResponse),
        Incoming::Notification(method, params) => {
            if !events.receive(&method, params)? {
                rpc.diagnostics.ignored_notifications += 1;
            }
        }
    }
    Ok(())
}

async fn wait_step<T>(
    step: impl Future<Output = Result<T, ExecutionError>>,
    deadline: Instant,
    cancellation: &Cancellation,
) -> Result<T, Outcome> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(Outcome::Cancelled),
        _ = sleep_until(deadline) => Err(Outcome::TimedOut),
        result = step => result.map_err(Outcome::Error),
    }
}

async fn check_managed(
    managed: &ManagedValidation,
    scope: &ExecutionScope,
    deadline: Instant,
    cancellation: &Cancellation,
) -> Result<(), ExecutionError> {
    match wait_guard(managed, scope, deadline, cancellation).await {
        Ok(()) => Ok(()),
        Err(Outcome::Cancelled) => Err(ExecutionError::CancellationRequested),
        Err(Outcome::TimedOut) => Err(ExecutionError::DeadlineExceeded),
        Err(Outcome::Error(error)) => Err(error),
        Err(Outcome::Terminal(_)) => unreachable!("validation cannot conclude a turn"),
    }
}

async fn wait_guard(
    managed: &ManagedValidation,
    scope: &ExecutionScope,
    deadline: Instant,
    cancellation: &Cancellation,
) -> Result<(), Outcome> {
    let result = wait_step(managed.check(scope), deadline, cancellation).await;
    // Recheck at the boundary even if the result raced the timer or cancel signal.
    if cancellation.is_cancelled() {
        return Err(Outcome::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Outcome::TimedOut);
    }
    result
}

#[cfg(all(test, unix))]
mod tests;
