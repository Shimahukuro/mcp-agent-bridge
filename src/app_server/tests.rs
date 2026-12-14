use super::*;
use crate::executor::{MAX_PROMPT_BYTES, MockExecutor};
use std::{
    fs::{self, DirBuilder},
    io::{Read, Seek, Write},
    os::unix::fs::DirBuilderExt,
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::time::{sleep, timeout};

struct Fixture {
    root: PathBuf,
    stop_fixture: bool,
}

impl Fixture {
    fn new(case: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir();
        let root = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate =
                directory.join(format!("mcp-bridge-fixture-{}-{id}", std::process::id()));
            match DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("could not create fixture: {error}"),
            }
        };
        for path in ["workspace", "home", "codex-home", "tmp"] {
            fs::create_dir(root.join(path)).unwrap();
        }
        let fixture = Self {
            root: root.canonicalize().unwrap(),
            stop_fixture: case == "managed_guard_delay",
        };
        fs::write(fixture.workspace().join("case"), case).unwrap();
        fixture
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }

    fn runtime(&self) -> Runtime {
        Runtime {
            executable: "/usr/bin/python3".into(),
            home: self.root.join("home"),
            codex_home: self.root.join("codex-home"),
            temp: self.root.join("tmp"),
            path: vec![],
            stop_grace: Duration::from_millis(200),
        }
    }

    fn executor(&self) -> AppServerExecutor {
        let mut executor = AppServerExecutor::new(self.runtime(), compatibility()).unwrap();
        executor.fixture =
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app_server.py"));
        executor
    }

    fn managed_executor(&self, guard: ManagedGuard) -> AppServerExecutor {
        AppServerExecutor::for_managed_fixture(self.runtime(), compatibility(), guard)
    }

    fn request(&self) -> ExecutionRequest {
        ExecutionRequest {
            scope: ExecutionScope {
                workspace: self.workspace(),
                permission_profile: "fixture-profile".into(),
                allow_read: true,
                allow_write: false,
                allow_agent_network: false,
                allow_model_submission: true,
                configuration_generation: 1,
                authentication_generation: 1,
            },
            session: SessionTarget::New,
            prompt: "synthetic work".into(),
            timeout: Duration::from_secs(5),
        }
    }

    async fn wait_for_marker(&self, name: &str) {
        timeout(Duration::from_secs(4), async {
            while !self.workspace().join(name).exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture did not reach expected state");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.stop_fixture && std::thread::panicking() {
            let Some(evidence) = std::env::var_os("BRIDGE_TEST_EVIDENCE") else {
                eprintln!(
                    "failing synthetic App Server fixture retained at {}",
                    self.root.display()
                );
                return;
            };
            match crate::test_evidence::preserve(
                &self.root,
                Path::new(&evidence),
                &[
                    "workspace/case",
                    "workspace/app_started",
                    "workspace/version_started",
                    "workspace/guard_child_pid",
                    "workspace/guard_child_stopped_ns",
                    "workspace/guard_child_trace.jsonl",
                    "workspace/guard_observation.json",
                    "workspace/turn_requested",
                ],
            ) {
                Ok(path) => eprintln!(
                    "preserved failing synthetic App Server fixture at {}",
                    path.display()
                ),
                Err(error) => {
                    eprintln!(
                        "evidence preservation failed ({error}); original retained at {}",
                        self.root.display()
                    );
                    return;
                }
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn compatibility() -> Compatibility {
    Compatibility {
        probe: true,
        new_turn: true,
        resume: true,
        managed_resume: false,
        account: AccountCapabilities {
            read: true,
            rate_limits: true,
            login_start: true,
            login_cancel: true,
            logout: true,
        },
    }
}

#[tokio::test]
async fn losing_registration_confirmation_keeps_turn_unsent() {
    let fixture = Fixture::new("managed_success");
    let executor = fixture.managed_executor(Arc::new(|_| Ok(())));
    let (registrar, registration) = oneshot::channel();
    let request = fixture.request();
    let worker = tokio::spawn(async move {
        executor
            .execute_turn(
                request,
                Cancellation::default(),
                Some(ManagedTurn::New(registrar)),
            )
            .await
    });
    let ThreadRegistration { session, committed } = timeout(Duration::from_secs(4), registration)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.thread_id(), "fixture-thread");
    assert!(!fixture.workspace().join("turn_requested").exists());
    drop(committed);
    let report = timeout(Duration::from_secs(4), worker)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.error, Some(ExecutionError::StorageUnavailable));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    assert!(!fixture.workspace().join("turn_requested").exists());
}

#[tokio::test]
async fn common_contract_and_mock() {
    let fixture = Fixture::new("success");
    let mock = MockExecutor {
        latency: Duration::ZERO,
        output: Ok("mock".into()),
    };
    let request = fixture.request();
    let result = mock.execute(request.clone(), Cancellation::default()).await;
    assert_eq!(result.state, ExecutionState::Completed);
    assert_eq!(result.text.as_deref(), Some("mock"));
    let mut followup = request.clone();
    followup.session = SessionTarget::Resume(result.session.unwrap());
    let resumed = mock.execute(followup, Cancellation::default()).await;
    assert_eq!(resumed.thread_id, result.thread_id);
    assert_ne!(resumed.turn_id, result.turn_id);
    let mut invalid = request.clone();
    invalid.prompt = "あ".repeat(MAX_PROMPT_BYTES / 3 + 1);
    assert_eq!(
        mock.execute(invalid, Cancellation::default()).await.error,
        Some(ExecutionError::InvalidPrompt)
    );
    let mut invalid = request.clone();
    invalid.timeout = Duration::ZERO;
    assert_eq!(
        mock.execute(invalid, Cancellation::default()).await.error,
        Some(ExecutionError::InvalidTimeout)
    );
    let slow = MockExecutor {
        latency: Duration::from_secs(1),
        output: Ok("mock".into()),
    };
    let mut short = request.clone();
    short.timeout = Duration::from_millis(1);
    assert_eq!(
        slow.execute(short, Cancellation::default()).await.state,
        ExecutionState::TimedOut
    );
    let cancel = Cancellation::default();
    cancel.cancel();
    assert_eq!(
        slow.execute(request, cancel).await.state,
        ExecutionState::Cancelled
    );
}

#[tokio::test]
async fn early_notifications_inverse_rpc_and_resume() {
    let fixture = Fixture::new("success");
    let executor = fixture.executor();
    let report = executor
        .execute(fixture.request(), Cancellation::default())
        .await;
    assert_eq!(
        report.state,
        ExecutionState::Completed,
        "{:?}",
        report.error
    );
    assert_eq!(report.text.as_deref(), Some("synthetic response"));
    assert_eq!(report.version.as_deref(), Some("9.42.0-fixture"));
    assert_eq!(report.diagnostics.rejected_requests, 1);
    assert_eq!(report.diagnostics.ignored_notifications, 1);
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    let mut followup = fixture.request();
    followup.session = SessionTarget::Resume(report.session.unwrap());
    let mut changed = followup.clone();
    changed.scope.configuration_generation += 1;
    assert_eq!(
        executor
            .execute(changed, Cancellation::default())
            .await
            .error,
        Some(ExecutionError::SessionMismatch)
    );
    assert!(!fixture.workspace().join("resumed").exists());
    let resumed = executor.execute(followup, Cancellation::default()).await;
    assert_eq!(resumed.state, ExecutionState::Completed);
    assert!(fixture.workspace().join("resumed").exists());

    let mut followup = fixture.request();
    followup.session = SessionTarget::Resume(resumed.session.unwrap());
    fs::rename(fixture.workspace(), fixture.root.join("old-workspace")).unwrap();
    fs::create_dir(fixture.workspace()).unwrap();
    let report = executor.execute(followup, Cancellation::default()).await;
    assert_eq!(report.error, Some(ExecutionError::SessionMismatch));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::NotStarted);
}

#[tokio::test]
async fn real_executor_is_probe_only() {
    let fixture = Fixture::new("success");
    let executor = AppServerExecutor::new(fixture.runtime(), compatibility()).unwrap();
    let report = executor
        .execute(fixture.request(), Cancellation::default())
        .await;
    assert_eq!(report.error, Some(ExecutionError::LiveUnavailable));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::NotStarted);
    let executor = fixture.executor();
    let report = executor
        .probe(fixture.request().scope, Duration::from_secs(5))
        .await;
    assert_eq!(report.error, None);
    assert!(report.thread_verified);
    assert_eq!(report.authentication, Some(Authentication::ChatGpt));
    assert!(!fixture.workspace().join("turn_requested").exists());
    let fixture = Fixture::new("unauthenticated");
    let report = fixture
        .executor()
        .probe(fixture.request().scope, Duration::from_secs(5))
        .await;
    assert!(report.thread_verified);
    assert_eq!(report.authentication, Some(Authentication::Absent));
    assert_eq!(
        report.rate_limits,
        Some(RateLimitsProbe::UnavailableWithoutAuthentication(-32600))
    );
}

#[tokio::test]
async fn rejects_missing_capabilities_and_policy_before_turn() {
    let fixture = Fixture::new("success");
    let mut executor = fixture.executor();
    let mut request = fixture.request();
    request.scope.allow_model_submission = false;
    let report = executor.execute(request, Cancellation::default()).await;
    assert_eq!(report.error, Some(ExecutionError::PermissionMismatch));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::NotStarted);
    executor.compatibility.new_turn = false;
    let report = executor
        .execute(fixture.request(), Cancellation::default())
        .await;
    assert_eq!(report.error, Some(ExecutionError::MissingCapability));
    for case in [
        "api_key",
        "profile_denied",
        "wrong_profile",
        "wrong_provider",
    ] {
        let fixture = Fixture::new(case);
        let report = fixture
            .executor()
            .execute(fixture.request(), Cancellation::default())
            .await;
        assert_eq!(
            report.error,
            Some(ExecutionError::PermissionMismatch),
            "{case}"
        );
        assert!(!fixture.workspace().join("turn_requested").exists());
    }
}

#[tokio::test]
async fn detects_rpc_and_transport_failures() {
    for (case, error) in [
        ("malformed", ExecutionError::InvalidFrame),
        ("missing_init", ExecutionError::InvalidFrame),
        ("wrong_rpc_id", ExecutionError::UnexpectedResponse),
        ("duplicate_rpc_id", ExecutionError::InvalidFrame),
        ("wrong_turn", ExecutionError::UnexpectedResponse),
        ("duplicate", ExecutionError::UnexpectedResponse),
        ("remote_error", ExecutionError::RemoteError(-32603)),
        ("disconnect", ExecutionError::Disconnected),
        ("crash", ExecutionError::Disconnected),
        ("late_crash", ExecutionError::ProcessFailed),
        ("oversized_frame", ExecutionError::OutputLimit),
        ("oversized_stderr", ExecutionError::OutputLimit),
        ("oversized_result", ExecutionError::OutputLimit),
        ("failed_turn", ExecutionError::TurnFailed),
    ] {
        let fixture = Fixture::new(case);
        let report = fixture
            .executor()
            .execute(fixture.request(), Cancellation::default())
            .await;
        assert_eq!(report.error, Some(error), "{case}");
        assert_eq!(report.state, ExecutionState::Failed, "{case}");
        assert_eq!(
            report.diagnostics.process.cleanup,
            CleanupState::Confirmed,
            "{case}"
        );
        if case == "crash" {
            assert_eq!(report.diagnostics.process.exit_code, Some(23));
        }
    }
}

#[tokio::test]
async fn protocol_interruption_and_workspace_exclusion() {
    let fixture = Fixture::new("wait");
    let executor = fixture.executor();
    let token = Cancellation::default();
    let (report, ()) = tokio::join!(executor.execute(fixture.request(), token.clone()), async {
        fixture.wait_for_marker("started").await;
        let concurrent = executor
            .execute(fixture.request(), Cancellation::default())
            .await;
        assert_eq!(concurrent.error, Some(ExecutionError::Busy));
        token.cancel();
    });
    assert_eq!(report.state, ExecutionState::Cancelled);
    assert!(report.diagnostics.interrupt_requested);
    assert!(report.diagnostics.interrupt_confirmed);
    assert_eq!(
        report.diagnostics.process.stop_method,
        StopMethod::StdinClosed
    );
    assert!(report.session.is_none());
    let fixture = Fixture::new("interrupted");
    let report = fixture
        .executor()
        .execute(fixture.request(), Cancellation::default())
        .await;
    assert_eq!(report.state, ExecutionState::Interrupted);
}

#[tokio::test]
async fn deadline_and_early_cancellation() {
    let fixture = Fixture::new("timed_out");
    let mut request = fixture.request();
    request.timeout = Duration::from_millis(700);
    let report = fixture
        .executor()
        .execute(request, Cancellation::default())
        .await;
    assert_eq!(report.state, ExecutionState::TimedOut);
    assert!(report.diagnostics.interrupt_confirmed);
    for (case, marker) in [
        ("hang_start", "turn_requested"),
        ("hang_version", "started"),
    ] {
        let fixture = Fixture::new(case);
        let executor = fixture.executor();
        let token = Cancellation::default();
        let (report, ()) =
            tokio::join!(executor.execute(fixture.request(), token.clone()), async {
                fixture.wait_for_marker(marker).await;
                token.cancel();
            });
        assert_eq!(report.state, ExecutionState::Cancelled, "{case}");
        assert!(!report.diagnostics.interrupt_requested);
        assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    }
}

#[tokio::test]
async fn uses_forced_os_fallback_when_interrupt_is_unanswered() {
    let fixture = Fixture::new("force");
    let executor = fixture.executor();
    let token = Cancellation::default();
    let (report, ()) = tokio::join!(executor.execute(fixture.request(), token.clone()), async {
        fixture.wait_for_marker("started").await;
        token.cancel();
    });
    assert_eq!(report.state, ExecutionState::Cancelled);
    assert!(report.diagnostics.interrupt_requested);
    assert!(!report.diagnostics.interrupt_confirmed);
    assert_eq!(report.diagnostics.process.stop_method, StopMethod::Forced);
    assert_eq!(report.diagnostics.process.signal, Some(libc::SIGKILL));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
}

#[tokio::test]
async fn quarantines_a_workspace_when_a_group_member_remains() {
    let fixture = Fixture::new("residual");
    let executor = fixture.executor();
    let report = executor
        .execute(fixture.request(), Cancellation::default())
        .await;
    // This process is spawned by the test fixture, remains alive for only five
    // seconds and keeps its original PGID. End it promptly once observed.
    let pid: libc::pid_t = fs::read_to_string(fixture.workspace().join("descendant"))
        .unwrap()
        .parse()
        .unwrap();
    if unsafe { libc::getpgid(pid) }
        == report.diagnostics.process.isolation_id.unwrap() as libc::pid_t
    {
        // SAFETY: pid belongs to the test's known, still-running descendant.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert_eq!(report.state, ExecutionState::Interrupted);
    assert_eq!(report.error, Some(ExecutionError::CleanupUnconfirmed));
    assert_eq!(
        report.diagnostics.process.cleanup,
        CleanupState::Unconfirmed
    );
    let retry = executor
        .execute(fixture.request(), Cancellation::default())
        .await;
    assert_eq!(retry.error, Some(ExecutionError::WorkspaceBlocked));
}

#[tokio::test]
async fn reports_successful_turn_and_forced_shutdown_separately() {
    let fixture = Fixture::new("late_hang");
    let report = fixture
        .executor()
        .execute(fixture.request(), Cancellation::default())
        .await;
    if let Some(trace) = &report.diagnostics.stop_trace {
        eprintln!("R26-02 forced control {}", trace.evidence());
    }
    assert_eq!(report.state, ExecutionState::Failed);
    assert_eq!(report.error, Some(ExecutionError::ProcessFailed));
    assert_eq!(report.turn_conclusion, Some(TurnConclusion::Completed));
    assert_eq!(report.text.as_deref(), Some("synthetic response"));
    assert!(report.session.is_none());
    assert_eq!(report.diagnostics.process.stop_method, StopMethod::Forced);
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    assert_eq!(report.diagnostics.process.signal, Some(libc::SIGKILL));
}

#[tokio::test]
async fn usage_probe_checks_auth_and_retains_only_quota_fields() {
    let fixture = Fixture::new("usage");
    let report = fixture
        .executor()
        .probe_usage(fixture.request().scope, Duration::from_secs(4))
        .await;
    assert_eq!(report.error, None);
    assert_eq!(report.authentication, Some(Authentication::ChatGpt));
    let usage = report.usage.unwrap();
    assert_eq!(usage.ordinary_usage_allowed, Some(true));
    assert_eq!(usage.limits.primary.as_ref().unwrap().used_percent, 11);
    assert!(
        !serde_json::to_string(&usage)
            .unwrap()
            .contains("synthetic-secret")
    );
    assert!(!fixture.workspace().join("turn_requested").exists());

    for case in ["api_key", "unauthenticated"] {
        let fixture = Fixture::new(case);
        let report = fixture
            .executor()
            .probe_usage(fixture.request().scope, Duration::from_secs(4))
            .await;
        assert_eq!(report.error, Some(ExecutionError::PermissionMismatch));
        assert!(report.usage.is_none());
    }
}

fn trial_fixture(
    fixture: &Fixture,
    action: TrialAction,
) -> (AppServerExecutor, ExecutionRequest, TrialPermit) {
    let mut executor = fixture.executor().for_trial();
    executor.runtime.stop_grace = Duration::from_secs(5);
    let mut request = fixture.request();
    request.timeout = Duration::from_secs(120);
    let permit = TrialPermit {
        scope: request.scope.clone(),
        prompt: request.prompt.clone(),
        expected_version: "9.42.0-fixture",
        deadline: Instant::now() + Duration::from_secs(600),
        resume: false,
        action,
        observation: None,
        used: Arc::default(),
    };
    (executor, request, permit)
}

#[tokio::test]
async fn trial_permit_locks_scope_prompt_and_single_attempt() {
    let fixture = Fixture::new("canary");
    let (executor, request, mut permit) = trial_fixture(&fixture, TrialAction::Observe);
    permit.observation = Some(CanaryObservation {
        workspace: fixture.workspace(),
        command: "/bin/sh ./trial-check.sh ro trial-output.txt 8123".into(),
        markers: &["INPUT_OK"],
    });
    let armed = executor.with_trial_permit(permit.clone());

    let mut changed = request.clone();
    changed.scope.allow_agent_network = true;
    assert_eq!(
        armed.execute(changed, Cancellation::default()).await.error,
        Some(ExecutionError::TrialRejected)
    );
    let mut changed = request.clone();
    changed.prompt.push_str(" changed");
    assert_eq!(
        armed.execute(changed, Cancellation::default()).await.error,
        Some(ExecutionError::TrialRejected)
    );
    let mut changed = request.clone();
    changed.scope.allow_model_submission = false;
    assert_eq!(
        armed.execute(changed, Cancellation::default()).await.error,
        Some(ExecutionError::PermissionMismatch)
    );
    assert!(!fixture.workspace().join("turn_requested").exists());

    let mut expired = permit.clone();
    expired.deadline = Instant::now();
    let report = executor
        .with_trial_permit(expired)
        .execute(request.clone(), Cancellation::default())
        .await;
    assert_eq!(report.error, Some(ExecutionError::TrialRejected));

    let report = armed
        .execute(request.clone(), Cancellation::default())
        .await;
    assert_eq!(report.state, ExecutionState::Completed);
    assert!(report.diagnostics.execution_conditions_verified);
    let evidence = serde_json::to_string(&report.events).unwrap();
    assert!(evidence.contains("INPUT_OK"));
    assert!(!evidence.contains("synthetic-secret-output"));
    assert!(fixture.workspace().join("turn_requested").exists());
    assert_eq!(
        armed.execute(request, Cancellation::default()).await.error,
        Some(ExecutionError::TrialRejected)
    );
}

#[tokio::test]
async fn trial_abort_actions_use_the_same_executor() {
    for action in [TrialAction::Interrupt, TrialAction::ForceStop] {
        let fixture = Fixture::new("trial_stop");
        let (executor, request, permit) = trial_fixture(&fixture, action);
        let report = executor
            .with_trial_permit(permit)
            .execute(request, Cancellation::default())
            .await;
        assert!(report.turn_id.is_some());
        assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
        match action {
            TrialAction::Interrupt => {
                assert_eq!(report.state, ExecutionState::Cancelled);
                assert_eq!(report.turn_conclusion, Some(TurnConclusion::Interrupted));
                assert!(report.diagnostics.interrupt_confirmed);
            }
            TrialAction::ForceStop => {
                assert_eq!(report.error, Some(ExecutionError::ProcessFailed));
                assert_eq!(report.diagnostics.process.stop_method, StopMethod::Forced);
                assert_eq!(report.diagnostics.process.signal, Some(libc::SIGKILL));
            }
            TrialAction::Observe => unreachable!(),
        }
    }
}

use crate::executor::{InterruptFallback, InterruptReply};

async fn interrupt_case(case: &str) -> ExecutionReport {
    let fixture = Fixture::new(case);
    let executor = fixture.executor();
    let cancellation = Cancellation::default();
    let (report, ()) = tokio::join!(
        executor.execute(fixture.request(), cancellation.clone()),
        async {
            fixture.wait_for_marker("turn_requested").await;
            cancellation.cancel();
        }
    );
    report
}

#[tokio::test]
async fn traces_success_in_both_reply_and_notification_orders() {
    for (case, terminal_first) in [
        ("interrupt_terminal_first", true),
        ("interrupt_reply_first", false),
    ] {
        let report = interrupt_case(case).await;
        assert_eq!(report.state, ExecutionState::Cancelled, "{case}");
        assert_eq!(report.turn_conclusion, Some(TurnConclusion::Interrupted));
        assert!(report.diagnostics.interrupt_confirmed);
        assert_eq!(
            report.diagnostics.process.stop_method,
            StopMethod::StdinClosed
        );
        let trace = report.diagnostics.interrupt.unwrap();
        let rpc = trace.rpc.unwrap();
        let terminal = trace.terminals.last().unwrap();
        assert_eq!(rpc.reply, Some(InterruptReply::Accepted));
        assert!(trace.start_reply_correlated && trace.clock_origin_unix_ms.is_some());
        assert!(trace.requested_us <= rpc.send_started_us);
        assert!(rpc.send_started_us <= rpc.send_finished_us.unwrap());
        assert!(rpc.send_finished_us <= rpc.reply_us);
        assert_eq!(
            terminal.received_us <= rpc.reply_us.unwrap(),
            terminal_first,
            "{case}"
        );
        assert_eq!(terminal.thread_matches, Some(true));
        assert_eq!(terminal.turn_matches, Some(true));
        assert!(trace.fallback.is_none());
        assert!(trace.process_stop_started_us <= trace.process_stop_finished_us);
    }
}

#[tokio::test]
async fn traces_distinct_interrupt_failures_and_fallback() {
    let cases = [
        (
            "interrupt_rejected",
            Some(InterruptReply::Rejected(-32600)),
            InterruptStage::Terminal,
            InterruptFailure::Error(ExecutionError::RemoteError(-32600)),
        ),
        (
            "interrupt_bad_result",
            Some(InterruptReply::Invalid),
            InterruptStage::Reply,
            InterruptFailure::Error(ExecutionError::InvalidFrame),
        ),
        (
            "interrupt_bad_terminal",
            Some(InterruptReply::Accepted),
            InterruptStage::Terminal,
            InterruptFailure::Error(ExecutionError::InvalidFrame),
        ),
        (
            "interrupt_wrong_turn",
            Some(InterruptReply::Accepted),
            InterruptStage::Terminal,
            InterruptFailure::Error(ExecutionError::UnexpectedResponse),
        ),
        (
            "interrupt_wrong_thread",
            Some(InterruptReply::Accepted),
            InterruptStage::Terminal,
            InterruptFailure::TimedOut,
        ),
        (
            "interrupt_disconnect_reply",
            None,
            InterruptStage::Reply,
            InterruptFailure::Disconnected,
        ),
        (
            "interrupt_disconnect_terminal",
            Some(InterruptReply::Accepted),
            InterruptStage::Terminal,
            InterruptFailure::Disconnected,
        ),
        (
            "interrupt_no_reply",
            None,
            InterruptStage::Reply,
            InterruptFailure::TimedOut,
        ),
        (
            "interrupt_no_terminal",
            Some(InterruptReply::Accepted),
            InterruptStage::Terminal,
            InterruptFailure::TimedOut,
        ),
    ];
    for (case, reply, stage, reason) in cases {
        let report = interrupt_case(case).await;
        assert_eq!(report.state, ExecutionState::Cancelled, "{case}");
        assert!(!report.diagnostics.interrupt_confirmed, "{case}");
        assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
        let trace = report.diagnostics.interrupt.unwrap();
        let serialized = serde_json::to_string(&trace).unwrap();
        assert!(!serialized.contains("synthetic-secret-detail"));
        assert_eq!(trace.rpc.unwrap().reply, reply, "{case}");
        let InterruptFallback {
            stage: actual_stage,
            reason: actual_reason,
            ..
        } = trace.fallback.unwrap();
        assert_eq!((actual_stage, actual_reason), (stage, reason), "{case}");
        match case {
            "interrupt_bad_terminal" => assert!(!trace.terminals[0].parsed),
            "interrupt_wrong_turn" => assert_eq!(trace.terminals[0].turn_matches, Some(false)),
            "interrupt_wrong_thread" => assert_eq!(trace.terminals[0].thread_matches, Some(false)),
            _ => {}
        }
    }
    let report = interrupt_case("interrupt_bad_reply_id").await;
    let trace = report.diagnostics.interrupt.unwrap();
    let rpc = trace.rpc.unwrap();
    assert_eq!(rpc.reply, Some(InterruptReply::UnexpectedId(rpc.id + 1)));
    assert_eq!(trace.fallback.unwrap().stage, InterruptStage::Reply);
}

#[tokio::test]
async fn pending_start_is_correlated_before_interrupting() {
    for case in ["start_reply_valid", "start_reply_mismatch"] {
        let fixture = Fixture::new(case);
        let executor = fixture.executor();
        let cancellation = Cancellation::default();
        let (report, ()) = tokio::join!(
            executor.execute(fixture.request(), cancellation.clone()),
            async {
                fixture.wait_for_marker("turn_requested").await;
                cancellation.cancel();
                fs::write(fixture.workspace().join("send_start_reply"), "").unwrap();
            }
        );
        let trace = report.diagnostics.interrupt.unwrap();
        assert!(trace.waited_for_start_reply);
        if case == "start_reply_valid" {
            assert!(trace.start_reply_correlated);
            assert!(report.diagnostics.interrupt_confirmed);
            assert_eq!(report.turn_conclusion, Some(TurnConclusion::Interrupted));
            assert!(trace.fallback.is_none());
        } else {
            assert!(!trace.start_reply_correlated);
            assert!(!report.diagnostics.interrupt_requested);
            assert_eq!(report.turn_conclusion, None);
            assert_eq!(trace.fallback.unwrap().stage, InterruptStage::StartReply);
            assert_eq!(trace.terminals[0].turn_matches, Some(false));
        }
    }
}

#[tokio::test]
async fn normal_terminal_wins_a_cancel_race_even_after_rpc_rejection() {
    let report = interrupt_case("interrupt_normal_race").await;
    assert_eq!(report.state, ExecutionState::Completed);
    assert!(report.session.is_some());
    assert_eq!(report.turn_conclusion, Some(TurnConclusion::Completed));
    assert!(!report.diagnostics.interrupt_confirmed);
    let trace = report.diagnostics.interrupt.unwrap();
    assert_eq!(
        trace.rpc.unwrap().reply,
        Some(InterruptReply::Rejected(-32600))
    );
    assert!(trace.fallback.is_none());
}

#[tokio::test]
async fn synchronized_trial_requires_the_matching_running_command() {
    for (case, action) in [
        ("interrupt_sync", TrialAction::Interrupt),
        ("interrupt_sync", TrialAction::ForceStop),
        ("interrupt_sync_wrong", TrialAction::Interrupt),
    ] {
        let fixture = Fixture::new(case);
        let (executor, request, mut permit) = trial_fixture(&fixture, action);
        permit.observation = Some(CanaryObservation {
            workspace: fixture.workspace(),
            command: "/bin/sleep 60".into(),
            markers: &[],
        });
        let report = executor
            .with_trial_permit(permit)
            .execute(request, Cancellation::default())
            .await;
        if case == "interrupt_sync_wrong" {
            assert!(
                report
                    .events
                    .contains(&crate::executor::WorkEvent::UnexpectedToolStarted)
            );
            assert_eq!(report.error, Some(ExecutionError::PermissionMismatch));
            assert!(!report.diagnostics.interrupt_requested);
        } else {
            assert!(
                report
                    .events
                    .contains(&crate::executor::WorkEvent::CanaryCommandStarted)
            );
            assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
            if matches!(action, TrialAction::Interrupt) {
                assert!(report.diagnostics.interrupt_confirmed);
                assert_eq!(
                    report.diagnostics.interrupt.unwrap().trigger,
                    InterruptTrigger::Trial
                );
            } else {
                assert_eq!(report.diagnostics.process.stop_method, StopMethod::Forced);
            }
        }
    }
}

#[tokio::test]
async fn confirmed_interrupt_does_not_hide_unconfirmed_recovery() {
    let fixture = Fixture::new("interrupt_residual");
    let executor = fixture.executor();
    let token = Cancellation::default();
    let (report, ()) = tokio::join!(executor.execute(fixture.request(), token.clone()), async {
        fixture.wait_for_marker("turn_requested").await;
        token.cancel();
    });
    let pid: libc::pid_t = fs::read_to_string(fixture.workspace().join("descendant"))
        .unwrap()
        .parse()
        .unwrap();
    if unsafe { libc::getpgid(pid) }
        == report.diagnostics.process.isolation_id.unwrap() as libc::pid_t
    {
        // The synthetic fixture created this same-group process for this test.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert!(report.diagnostics.interrupt_confirmed);
    assert_eq!(report.turn_conclusion, Some(TurnConclusion::Interrupted));
    assert_eq!(report.state, ExecutionState::Interrupted);
    assert_eq!(report.error, Some(ExecutionError::CleanupUnconfirmed));
    assert_eq!(
        report.diagnostics.process.cleanup,
        CleanupState::Unconfirmed
    );
    let retry = executor
        .execute(fixture.request(), Cancellation::default())
        .await;
    assert_eq!(retry.error, Some(ExecutionError::WorkspaceBlocked));
}

#[tokio::test]
async fn managed_checks_guard_spawn_and_turn_boundaries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for denied_at in [1, 2, 3, 4] {
        let fixture = Fixture::new("managed_success");
        let invocations = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&invocations);
        let executor = fixture.managed_executor(Arc::new(move |_| {
            if count.fetch_add(1, Ordering::SeqCst) + 1 == denied_at {
                Err(ExecutionError::InvalidScope)
            } else {
                Ok(())
            }
        }));
        let report = timeout(
            Duration::from_secs(12),
            executor.execute(fixture.request(), Cancellation::default()),
        )
        .await
        .unwrap();
        assert_eq!(invocations.load(Ordering::SeqCst), denied_at.min(3));
        assert_eq!(
            fixture.workspace().join("version_started").exists(),
            denied_at >= 2
        );
        assert_eq!(
            fixture.workspace().join("app_started").exists(),
            denied_at >= 3
        );
        assert_eq!(
            fixture.workspace().join("turn_requested").exists(),
            denied_at == 4
        );
        if denied_at == 4 {
            assert_eq!(report.state, ExecutionState::Completed);
            assert!(report.diagnostics.execution_conditions_verified);
        } else {
            assert_eq!(report.error, Some(ExecutionError::InvalidScope));
            assert!(!report.diagnostics.execution_conditions_verified);
        }
        if denied_at > 1 {
            assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
        }
    }
}

#[tokio::test]
async fn managed_third_guard_cancellation_reaps_before_release() {
    observe_third_managed_guard(InterruptTrigger::Cancellation).await;
}

#[tokio::test]
async fn managed_third_guard_deadline_reaps_before_release() {
    observe_third_managed_guard(InterruptTrigger::Deadline).await;
}

struct GuardGate {
    cancellation: Cancellation,
    release: std::sync::mpsc::SyncSender<()>,
}

impl Drop for GuardGate {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let _ = self.release.try_send(());
    }
}

fn absent(target: libc::pid_t) -> bool {
    // SAFETY: signal zero queries the known synthetic PID or PGID.
    (unsafe { libc::kill(target, 0) == -1 })
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn sample_process(file: &mut fs::File, origin: Instant) -> Value {
    let status = file.rewind().and_then(|()| {
        let mut status = String::new();
        file.take(16 * 1024).read_to_string(&mut status)?;
        Ok(status)
    });
    match status {
        Ok(text) => {
            let fields: serde_json::Map<_, _> = text
                .lines()
                .filter_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    matches!(
                        key,
                        "State" | "SigPnd" | "ShdPnd" | "SigBlk" | "SigIgn" | "SigCgt"
                    )
                    .then(|| (key.to_owned(), json!(value.trim())))
                })
                .collect();
            json!({"controller_elapsed_us": origin.elapsed().as_micros() as u64, "status": fields})
        }
        Err(error) => {
            json!({"controller_elapsed_us": origin.elapsed().as_micros() as u64, "errno": error.raw_os_error()})
        }
    }
}

fn record_guard_observation(fixture: &Fixture, observation: &Value) {
    if let Err(error) =
        crate::test_evidence::private_file(&fixture.workspace().join("guard_observation.json"))
            .and_then(|mut file| writeln!(file, "{observation}"))
    {
        eprintln!("could not store synthetic stop diagnostics ({error})");
    }
    eprintln!("R26-02 {observation}");
}

fn guard_markers(fixture: &Fixture) -> Option<String> {
    let path = fixture.workspace().join("guard_child_trace.jsonl");
    let mut markers = String::new();
    fs::File::open(path)
        .ok()?
        .take(4096)
        .read_to_string(&mut markers)
        .ok()?;
    Some(markers)
}

async fn observe_third_managed_guard(trigger: InterruptTrigger) {
    use std::{
        sync::{Mutex as StdMutex, mpsc::sync_channel},
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    let fixture = Fixture::new("managed_guard_delay");
    let next = Fixture::new("managed_success");
    let child_stopped = fixture.workspace().join("guard_child_stopped_ns");
    let mut request = fixture.request();
    request.timeout = Duration::from_secs(3);
    let budget = request.timeout;
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel(3);
    let (release_tx, release_rx) = sync_channel(1);
    let release_rx = StdMutex::new(release_rx);
    let calls = AtomicU64::new(0);
    let next_workspace = next.workspace();
    let executor = fixture.managed_executor(Arc::new(move |scope| {
        let call = calls.fetch_add(1, Ordering::Relaxed) + 1;
        if call <= 3 {
            entered_tx.try_send((call, Instant::now())).unwrap();
        }
        if call == 3 {
            release_rx
                .lock()
                .expect("test guard")
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| ExecutionError::Internal)?;
        }
        if scope.workspace == next_workspace {
            assert_eq!(call, 4);
            return Err(ExecutionError::InvalidScope);
        }
        Ok(())
    }));

    // Keep the stimulus clock and sender off the Executor worker. A third
    // guard blocking that worker must not block the test's cancellation or
    // timer. The production Executor also has one Tokio worker.
    let cancellation = Cancellation::default();
    let gate = GuardGate {
        cancellation: cancellation.clone(),
        release: release_tx,
    };
    let worker_cancellation = cancellation.clone();
    let origin = Instant::now();
    let (report_tx, mut report_rx) = tokio::sync::oneshot::channel();
    let worker_executor = executor.clone();
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("test Executor runtime");
        let report = runtime.block_on(worker_executor.execute(request, worker_cancellation));
        drop(runtime);
        let observed = Instant::now();
        let _ = report_tx.send((report, observed));
    });
    let mut first = None;
    let mut third = None;
    for expected in 1..=3 {
        let (call, at) = timeout(Duration::from_secs(6), entered_rx.recv())
            .await
            .expect("guard did not reach synchronization point")
            .expect("guard channel closed");
        assert_eq!(call, expected);
        if call == 1 {
            first = Some(at);
        }
        if call == 3 {
            third = Some(at);
        }
    }
    let third = third.unwrap();
    let pid: libc::pid_t = fs::read_to_string(fixture.workspace().join("guard_child_pid"))
        .expect("App Server had already replied to thread/start")
        .parse()
        .expect("synthetic PID");
    assert!(pid > 1);

    let before_stop = executor.managed_available();
    let sample = cfg!(target_os = "linux") && std::env::var_os("BRIDGE_TEST_PROC_SAMPLE").is_some();
    let mut samples = Vec::new();
    // Keep the same procfs handle throughout sampling so a recycled numeric
    // PID cannot cause us to sample a different process.
    let mut proc_status = if sample {
        match fs::File::open(format!("/proc/{pid}/status")) {
            Ok(mut file) => {
                samples.push(sample_process(&mut file, origin));
                Some(file)
            }
            Err(error) => {
                samples.push(json!({"open_errno": error.raw_os_error()}));
                None
            }
        }
    } else {
        None
    };
    let (trigger_at, expected_state) = match trigger {
        InterruptTrigger::Cancellation => {
            let at = Instant::now();
            cancellation.cancel();
            (at, ExecutionState::Cancelled)
        }
        InterruptTrigger::Deadline => {
            // The Executor sets its actual deadline before the first guard.
            // Therefore it has expired by this externally observed bound.
            let at = first.unwrap() + budget;
            sleep_until(at).await;
            (at, ExecutionState::TimedOut)
        }
        InterruptTrigger::Trial => unreachable!("only cancellation and deadline are tested"),
    };
    let collected = timeout(Duration::from_secs(4), async {
        if let Some(file) = &mut proc_status {
            while samples.len() < 24 {
                tokio::select! {
                    biased;
                    result = &mut report_rx => return result,
                    _ = sleep(Duration::from_millis(20)) => samples.push(sample_process(file, origin)),
                }
            }
        }
        (&mut report_rx).await
    }).await;
    let (report, collected_at) = match collected {
        Ok(Ok(report)) => report,
        failed => {
            drop(gate);
            let problem = if failed.is_err() {
                "report_timeout"
            } else {
                "report_channel_closed"
            };
            record_guard_observation(
                &fixture,
                &json!({ "trigger": trigger, "report_error": problem, "proc_samples": samples }),
            );
            if failed.is_err() {
                let _ = timeout(Duration::from_secs(2), &mut report_rx).await;
            }
            panic!("App Server cleanup must finish with the guard held");
        }
    };
    let pid_absent = absent(pid);
    let group_absent = absent(-pid);
    let turn_before_release = fixture.workspace().join("turn_requested").exists();
    let stopped_unix_ns = fs::read_to_string(&child_stopped)
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    let busy_after_stop = executor.managed_available();

    let denied = timeout(
        Duration::from_secs(1),
        executor.execute(next.request(), Cancellation::default()),
    )
    .await
    .unwrap();
    let busy_before_release = executor.managed_available();
    let denied_spawned = next.workspace().join("version_started").exists();
    let release_at = Instant::now();
    let release_unix_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    record_guard_observation(
        &fixture,
        &json!({
            "trigger": trigger, "pid": pid, "controller_guard_enter_us": (third - origin).as_micros() as u64,
            "controller_trigger_or_deadline_bound_us": (trigger_at - origin).as_micros() as u64,
            "controller_report_us": (collected_at - origin).as_micros() as u64,
            "controller_before_release_us": (release_at - origin).as_micros() as u64,
            "wall_before_release_ns": release_unix_ns, "wall_sigterm_ns": stopped_unix_ns,
            "pid_absent": pid_absent, "pgid_absent": group_absent, "turn_before_release": turn_before_release,
            "busy_before_stop": before_stop == Err(ExecutionError::Busy), "busy_after_stop": busy_after_stop == Err(ExecutionError::Busy),
            "busy_before_release": busy_before_release == Err(ExecutionError::Busy), "denied": denied.error,
            "state": report.state, "error": report.error, "diagnostics": report.diagnostics,
        "stop_trace": report.diagnostics.stop_trace.as_ref().map(|trace| trace.evidence()),
        "python_markers": guard_markers(&fixture), "proc_samples": samples,
        }),
    );
    gate.release.try_send(()).unwrap();
    timeout(Duration::from_secs(2), async {
        while executor.managed_available() == Err(ExecutionError::Busy) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("guard release did not return capacity");
    let next_report = timeout(
        Duration::from_secs(3),
        executor.execute(next.request(), Cancellation::default()),
    )
    .await
    .unwrap();
    eprintln!(
        "R26-02 after release trigger={trigger:?} turn_seen={} next_error={:?}",
        fixture.workspace().join("turn_requested").exists(),
        next_report.error
    );
    assert_eq!(next_report.error, Some(ExecutionError::InvalidScope));
    assert!(!next.workspace().join("version_started").exists());
    assert!(!fixture.workspace().join("turn_requested").exists());
    assert_eq!(report.state, expected_state, "{:#?}", report.diagnostics);
    assert_eq!(report.error, None);
    assert!(report.turn_id.is_none());
    assert!(!turn_before_release);
    assert_eq!(report.diagnostics.process.isolation_id, Some(pid as u32));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    assert!(pid_absent && group_absent);
    assert_eq!(before_stop, Err(ExecutionError::Busy));
    assert_eq!(busy_after_stop, Err(ExecutionError::Busy));
    assert_eq!(busy_before_release, Err(ExecutionError::Busy));
    assert_eq!(denied.error, Some(ExecutionError::Busy));
    assert!(!denied_spawned);
    let trace = report.diagnostics.interrupt.expect("interrupt trace");
    let stop_started = trace.process_stop_started_us.unwrap();
    let stop_finished = trace.process_stop_finished_us.unwrap();
    assert_eq!(trace.trigger, trigger);
    assert!(trace.rpc.is_none());
    let fallback = trace.fallback.unwrap();
    assert_eq!(fallback.stage, InterruptStage::BeforeTurn);
    assert_eq!(fallback.reason, InterruptFailure::TurnNotStarted);
    assert!(trace.requested_us <= stop_started && stop_started <= stop_finished);
    assert_eq!(
        report.diagnostics.process.stop_method,
        StopMethod::Terminated
    );
    assert_eq!(report.diagnostics.process.exit_code, Some(0));
    let stopped_unix_ns = stopped_unix_ns.expect("synthetic App Server acknowledged SIGTERM");
    assert!(stopped_unix_ns < release_unix_ns);
    eprintln!(
        "R26 {trigger:?}: guard_3_enter_us={} stop_request_or_expiry_bound_us={} guard_release_us={} cleanup_observed_us={} guard_release_unix_ns={release_unix_ns} child_sigterm_unix_ns={stopped_unix_ns} rpc_origin_unix_ms={:?} rpc_stop_observed_us={} rpc_process_stop_started_us={stop_started} rpc_process_stop_finished_us={stop_finished} cleanup=Confirmed turn_start=absent occupied_run=Busy next_scope=InvalidScope",
        (third - origin).as_micros(),
        (trigger_at - origin).as_micros(),
        (release_at - origin).as_micros(),
        (collected_at - origin).as_micros(),
        trace.clock_origin_unix_ms,
        trace.requested_us,
    );
}

#[tokio::test]
async fn managed_validator_panic_stops_app_server_and_disables_further_runs() {
    let fixture = Fixture::new("managed_guard_delay");
    let calls = AtomicU64::new(0);
    let executor = fixture.managed_executor(Arc::new(move |_| {
        assert_ne!(
            calls.fetch_add(1, Ordering::Relaxed),
            2,
            "synthetic guard panic"
        );
        Ok(())
    }));
    let report = timeout(
        Duration::from_secs(6),
        executor.execute(fixture.request(), Cancellation::default()),
    )
    .await
    .unwrap();
    let pid = report
        .diagnostics
        .process
        .isolation_id
        .map(|pid| pid as libc::pid_t);
    record_guard_observation(
        &fixture,
        &json!({
            "trigger": "validator_panic", "pid_absent": pid.map(absent), "pgid_absent": pid.map(|pid| absent(-pid)),
            "term_marker": fixture.workspace().join("guard_child_stopped_ns").exists(),
            "turn_seen": fixture.workspace().join("turn_requested").exists(), "diagnostics": report.diagnostics,
            "stop_trace": report.diagnostics.stop_trace.as_ref().map(|trace| trace.evidence()),
            "python_markers": guard_markers(&fixture),
        }),
    );
    assert_eq!(
        report.error,
        Some(ExecutionError::ManagedIsolationUnavailable)
    );
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    assert!(fixture.workspace().join("guard_child_stopped_ns").exists());
    assert!(!fixture.workspace().join("turn_requested").exists());
    timeout(Duration::from_secs(2), async {
        while executor.managed_available() == Err(ExecutionError::Busy) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        executor.managed_available(),
        Err(ExecutionError::ManagedIsolationUnavailable)
    );
    let retry = timeout(
        Duration::from_secs(2),
        executor.execute(fixture.request(), Cancellation::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        retry.error,
        Some(ExecutionError::ManagedIsolationUnavailable)
    );
    assert!(retry.diagnostics.process.isolation_id.is_none());
}

#[tokio::test]
async fn managed_auth_profile_and_model_policy_guard_the_turn() {
    for (case, allow_model, expected_error) in [
        (
            "managed_api_key",
            true,
            ExecutionError::AuthenticationUnavailable,
        ),
        (
            "managed_wrong_profile",
            true,
            ExecutionError::PermissionMismatch,
        ),
        ("managed_success", false, ExecutionError::PermissionMismatch),
    ] {
        let fixture = Fixture::new(case);
        let executor = fixture.managed_executor(Arc::new(|_| Ok(())));
        let mut request = fixture.request();
        request.scope.allow_model_submission = allow_model;
        let report = timeout(
            Duration::from_secs(12),
            executor.execute(request, Cancellation::default()),
        )
        .await
        .unwrap();
        assert_eq!(report.error, Some(expected_error));
        assert!(!fixture.workspace().join("turn_requested").exists());
        assert_eq!(
            fixture.workspace().join("version_started").exists(),
            allow_model
        );
    }
}

#[tokio::test]
async fn managed_output_limit_combines_version_and_app_server_and_confirms_cleanup() {
    let fixture = Fixture::new("managed_output");
    let mut executor = fixture.managed_executor(Arc::new(|_| Ok(())));
    executor.output_limit = 4096;
    let report = timeout(
        Duration::from_secs(12),
        executor.execute(fixture.request(), Cancellation::default()),
    )
    .await
    .unwrap();
    assert_eq!(report.error, Some(ExecutionError::OutputLimit));
    assert_eq!(report.diagnostics.process.cleanup, CleanupState::Confirmed);
    assert_eq!(report.diagnostics.stdout_bytes, "codex-cli 0.159.2\n".len());
    assert!(report.diagnostics.stderr_bytes < 4096);
    assert_eq!(
        report.diagnostics.stderr_bytes + report.diagnostics.stdout_bytes,
        4097
    );
    assert!(!fixture.workspace().join("turn_requested").exists());
}
