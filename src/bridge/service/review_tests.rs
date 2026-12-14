use super::*;

#[path = "managed_registration_tests.rs"]
mod managed_registration_tests;
use crate::app_server::{AccountCapabilities, AppServerExecutor, Compatibility, Runtime};
use crate::bridge::backend::ControlledRun;
use crate::bridge::startup::Detail;
use crate::executor::TurnConclusion;
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc as sync_channel,
    },
};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(12);

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    evidence: Option<PathBuf>,
}

impl Fixture {
    fn new(queue_seconds: u64) -> Self {
        Self::new_for_backend(queue_seconds, "mock")
    }

    fn new_for_backend(queue_seconds: u64, backend: &str) -> Self {
        let evidence = std::env::var_os("BRIDGE_TEST_EVIDENCE").map(PathBuf::from);
        let root = Path::new("/tmp")
            .canonicalize()
            .unwrap()
            .join(format!("bridge-review-{}", Uuid::new_v4()));
        let mut dirs = fs::DirBuilder::new();
        dirs.mode(0o700).create(&root).unwrap();
        for directory in ["data", "data/logs", "alpha", "beta", "codex-home"] {
            dirs.create(root.join(directory)).unwrap();
        }
        let config = root.join("bridge.toml");
        let allow_model_submission = backend == "app-server";
        fs::write(
            &config,
            format!(
                r#"
schema_version = 1
[codex]
executable = "/usr/bin/true"
home = "codex-home"
[jobs]
queue_timeout_seconds = {queue_seconds}
[storage]
database = "data/jobs.db"
log_directory = "data/logs"
[workspaces.alpha]
path = "alpha"
allow_model_submission = {allow_model_submission}
[workspaces.alpha.release]
result_text = true
[workspaces.beta]
path = "beta"
allow_model_submission = {allow_model_submission}
"#
            ),
        )
        .unwrap();
        let fixture = Self {
            root,
            config,
            evidence,
        };
        let config = Config::load(&fixture.config).unwrap();
        Store::open(&config.storage, backend).expect("initial store");
        fixture
    }

    fn db(&self) -> Connection {
        Connection::open(self.root.join("data/jobs.db")).unwrap()
    }

    async fn service(&self, hooks: TestHooks) -> (Service, mpsc::UnboundedReceiver<ControlledRun>) {
        self.service_at("fixture startup", hooks).await
    }

    async fn service_at(
        &self,
        phase: &str,
        hooks: TestHooks,
    ) -> (Service, mpsc::UnboundedReceiver<ControlledRun>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let service = timeout(
            LIMIT,
            Service::start_inner(
                Config::load(&self.config).unwrap(),
                ExecutionBackend::Controlled(tx),
                hooks,
            ),
        )
        .await
        .unwrap_or_else(|error| panic!("{phase}: {error}"))
        .unwrap_or_else(|error| panic!("{phase}: {error}"));
        (service, rx)
    }

    fn trigger(&self, event: &str) {
        self.db().execute_batch(&format!(
            "CREATE TRIGGER fault {event} BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;"
        )).unwrap();
    }

    fn read(&self, job: &str) -> (String, Option<String>, Option<String>) {
        self.db()
            .query_row(
                "SELECT state, failure_code, stop_reason FROM jobs WHERE id=?1",
                [job],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(evidence) = &self.evidence
            && std::thread::panicking()
        {
            match crate::test_evidence::preserve(
                &self.root,
                evidence,
                &[
                    "bridge.toml",
                    "data/jobs.db",
                    "data/jobs.db-journal",
                    "data/jobs.db-wal",
                    "data/jobs.db-shm",
                    "data/jobs.db.lock",
                    "alpha/guard_child_pid",
                    "alpha/guard_child_stopped_ns",
                    "alpha/guard_child_trace.jsonl",
                    "alpha/turn_requested",
                ],
            ) {
                Ok(destination) => eprintln!(
                    "preserved failing synthetic fixture at {}",
                    destination.display()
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

fn submit_request(workspace: &str, id: Option<String>) -> Request {
    Request::Submit(Submit {
        workspace_id: workspace.into(),
        execution_profile: Profile::ReadOnly,
        prompt: "synthetic".into(),
        timeout_seconds: None,
        request_id: id,
    })
}

async fn submit(client: &Client, workspace: &str) -> String {
    timeout(LIMIT, client.request(submit_request(workspace, None)))
        .await
        .unwrap()
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .into()
}

async fn running(runs: &mut mpsc::UnboundedReceiver<ControlledRun>) -> ControlledRun {
    timeout(LIMIT, runs.recv())
        .await
        .unwrap()
        .expect("executor started")
}

async fn status(client: &Client, id: &str, target: &str) -> Value {
    timeout(LIMIT, async {
        loop {
            let value = client.request(Request::Status(id.into())).await.unwrap();
            if value["status"] == target {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("state transition")
}

async fn shutdown(service: Service, stop: Stop) -> Result<(), ()> {
    timeout(LIMIT, service.shutdown(stop)).await.unwrap()
}

fn report(state: ExecutionState) -> ExecutionReport {
    let mut report = ExecutionReport::new(Backend::Mock, state);
    report.diagnostics.process.cleanup = CleanupState::Confirmed;
    match state {
        ExecutionState::Completed => {
            report.turn_conclusion = Some(TurnConclusion::Completed);
            report.text = Some("confirmed result".into());
        }
        ExecutionState::Failed => {
            report.turn_conclusion = Some(TurnConclusion::Failed);
            report.error = Some(ExecutionError::TurnFailed);
        }
        _ => {}
    }
    report
}

async fn startup_error(config: Config) -> StartupError {
    let (tx, _rx) = mpsc::unbounded_channel();
    let attempted = timeout(
        LIMIT,
        Service::start(config, ExecutionBackend::Controlled(tx)),
    )
    .await
    .expect("startup timed out");
    match attempted {
        Err(error) => error,
        Ok(service) => {
            let _ = shutdown(service, Stop::ServerStopped).await;
            panic!("service incorrectly reported readiness");
        }
    }
}

#[tokio::test]
async fn startup_distinguishes_lock_open_schema_and_migration() {
    let fixture = Fixture::new(5);
    let config = || Config::load(&fixture.config).unwrap();
    let storage = config().storage;
    let locked = Store::open(&storage, "mock").unwrap();
    assert_eq!(
        startup_error(config()).await,
        Stage::StorageLock.rejected("lock_contended")
    );
    drop(locked);

    let checked = config();
    fs::set_permissions(&storage.database, fs::Permissions::from_mode(0o644)).unwrap();
    let error = startup_error(checked).await;
    assert_eq!(error.stage, Stage::DatabaseOpen);
    assert_eq!(
        error.detail,
        Detail::Io(std::io::ErrorKind::PermissionDenied, None)
    );
    fs::set_permissions(&storage.database, fs::Permissions::from_mode(0o600)).unwrap();

    fixture
        .db()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert_eq!(
        startup_error(config()).await,
        Stage::DatabaseSchema.rejected("unsupported_schema_version")
    );

    // Present a v1 version with the v2 trigger already installed. Migration
    // hits a real SQLite DDL error and must leave the version and rows intact.
    fixture
        .db()
        .execute_batch(
            "CREATE TRIGGER jobs_digest_insert BEFORE INSERT ON jobs BEGIN SELECT 1; END;
         PRAGMA user_version=1;",
        )
        .unwrap();
    let error = startup_error(config()).await;
    assert_eq!(error.stage, Stage::DatabaseMigration);
    assert_eq!(
        error.detail,
        Detail::Sqlite {
            primary: 1,
            extended: 1
        }
    );
    assert_eq!(
        fixture
            .db()
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn startup_recovery_preserves_numeric_codes_without_exposing_sqlite_message() {
    let fixture = Fixture::new(5);
    let config = Config::load(&fixture.config).unwrap();
    let workspace = &config.workspaces["alpha"];
    let scope = workspace.scope("alpha", Profile::ReadOnly).unwrap();
    let mut store = Store::open(&config.storage, "mock").unwrap();
    store
        .enqueue(
            NewJob {
                resume: None,
                id: "recovery-case",
                request_id: None,
                digest: None,
                workspace_id: "alpha",
                workspace,
                profile: "read-only",
                scope: &scope,
                timeout_seconds: 10,
                queue_deadline_ms: 0,
                prompt: Some("synthetic prompt"),
            },
            None,
            utc_now,
        )
        .unwrap();
    drop(store);
    fixture
        .db()
        .execute_batch(
            "CREATE TRIGGER startup_fault BEFORE UPDATE ON jobs BEGIN
         SELECT RAISE(ABORT, 'synthetic private marker /internal/path'); END;",
        )
        .unwrap();
    let error = startup_error(config).await;
    assert_eq!(error.stage, Stage::JobRecovery);
    assert_eq!(
        error.detail,
        Detail::Sqlite {
            primary: rusqlite::ffi::SQLITE_CONSTRAINT,
            extended: rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER,
        }
    );
    assert_eq!(
        error.to_string(),
        "Bridge startup failed [stage=job_recovery sqlite_primary=19 sqlite_extended=1811]"
    );
    assert_eq!(fixture.read("recovery-case").0, "queued");
    assert_eq!(fixture.count("SELECT count(*) FROM job_transitions"), 1);
}

#[tokio::test]
async fn managed_bridge_shutdown_reaps_child_before_releasing_validator() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let workspace = fixture.root.join("alpha");
    fs::write(workspace.join("case"), "managed_bridge_shutdown").unwrap();
    let (entered, mut gate_entered) = mpsc::channel(1);
    let (release, gate) = sync_channel::sync_channel(1);
    let gate = Mutex::new(gate);
    let calls = AtomicUsize::new(0);
    let guard_dropped = CancellationToken::new();
    let guard_owner = guard_dropped.clone().drop_guard();
    let executor = AppServerExecutor::for_managed_fixture(
        Runtime {
            executable: "/usr/bin/python3".into(),
            home: fixture.root.join("codex-home"),
            codex_home: fixture.root.join("codex-home"),
            temp: fixture.root.join("codex-home"),
            path: vec![],
            stop_grace: Duration::from_secs(1),
        },
        Compatibility {
            probe: true,
            new_turn: true,
            resume: false,
            managed_resume: false,
            account: AccountCapabilities {
                read: true,
                rate_limits: false,
                login_start: false,
                login_cancel: false,
                logout: false,
            },
        },
        Arc::new(move |_| {
            let _keep_alive = &guard_owner;
            if calls.fetch_add(1, Ordering::Relaxed) == 2 {
                entered.try_send(()).unwrap();
                gate.lock()
                    .unwrap()
                    .recv_timeout(LIMIT)
                    .map_err(|_| ExecutionError::Internal)?;
            }
            Ok(())
        }),
    );
    let service = timeout(
        LIMIT,
        Service::start(
            Config::load(&fixture.config).unwrap(),
            ExecutionBackend::ManagedFixture(Box::new(executor), None),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let id = submit(&service.client, "alpha").await;
    timeout(Duration::from_secs(5), gate_entered.recv())
        .await
        .unwrap()
        .unwrap();
    let pid = fs::read_to_string(workspace.join("guard_child_pid"))
        .unwrap()
        .parse::<libc::pid_t>()
        .unwrap();
    assert!(pid > 1);
    let rejected = timeout(
        Duration::from_secs(2),
        service.client.request(submit_request("alpha", None)),
    )
    .await
    .unwrap();
    assert!(matches!(rejected, Err(ApiError::IsolationUnavailable)));
    fs::rename(fixture.root.join("beta"), fixture.root.join("beta-moved")).unwrap();
    let rejected = timeout(
        Duration::from_secs(2),
        service.client.request(submit_request("beta", None)),
    )
    .await
    .unwrap();
    assert!(matches!(rejected, Err(ApiError::IsolationUnavailable)));
    let stopping = Instant::now();
    timeout(
        Duration::from_secs(4),
        service.shutdown(Stop::ServerStopped),
    )
    .await
    .unwrap()
    .unwrap();
    let stopped_after = stopping.elapsed();
    assert!(!guard_dropped.is_cancelled());
    let record: String = fixture
        .db()
        .query_row(
            "SELECT execution_report FROM jobs WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    let diagnostics = &record["diagnostics"];
    let process = &diagnostics["process"];
    assert_eq!(process["cleanup"], "Confirmed", "{record}");
    match process["stop_method"].as_str() {
        Some("Terminated") => {
            assert_eq!(record["exit_code"], 0, "{record}");
            assert!(
                workspace.join("guard_child_stopped_ns").exists(),
                "{record}"
            );
        }
        Some("Forced") => assert_eq!(record["signal"], libc::SIGKILL, "{record}"),
        _ => panic!("expected group stop, got {record}"),
    }
    for target in [pid, -pid] {
        // SAFETY: signal zero queries the known synthetic child or its group.
        assert_eq!(unsafe { libc::kill(target, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
    assert_eq!(
        fixture.read(&id),
        (
            "interrupted".into(),
            Some("SERVER_STOPPED".into()),
            Some("SERVER_STOPPED".into())
        )
    );
    let release_after = stopping.elapsed();
    release.try_send(()).unwrap();
    timeout(Duration::from_secs(2), guard_dropped.cancelled())
        .await
        .unwrap();
    assert!(!workspace.join("turn_requested").exists());
    let interrupt = &diagnostics["interrupt"];
    let stop_started = interrupt["process_stop_started_us"].as_u64().unwrap();
    let stop_finished = interrupt["process_stop_finished_us"].as_u64().unwrap();
    assert!(stop_started <= stop_finished, "{record}");
    eprintln!(
        "R26 Bridge shutdown: request_us=0 shutdown_and_reap_us={} gate_release_us={} rpc_process_stop_started_us={stop_started} rpc_process_stop_finished_us={stop_finished} stop_method={} cleanup=Confirmed refused_while_busy=ISOLATION_UNAVAILABLE turn_start=absent",
        stopped_after.as_micros(),
        release_after.as_micros(),
        process["stop_method"],
    );
}

#[test]
fn terminal_matrix_and_cleanup_priority() {
    for stop in [
        Stop::Cancelled,
        Stop::Deadline,
        Stop::ClientDisconnected,
        Stop::ServerStopped,
        Stop::Storage,
        Stop::CliRevoked,
    ] {
        for (state, expected) in [
            (ExecutionState::Completed, (State::Completed, None)),
            (ExecutionState::Failed, (State::Failed, Some("CLI_FAILED"))),
            (
                ExecutionState::TimedOut,
                (State::TimedOut, Some("EXECUTION_TIMEOUT")),
            ),
            (ExecutionState::Interrupted, (State::Interrupted, None)),
            (ExecutionState::Cancelled, stop.outcome()),
        ] {
            let mut result = report(state);
            assert_eq!(
                Stop::final_state(Some(&result), Some(stop)),
                (expected.0, expected.1, false)
            );
            result.diagnostics.process.cleanup = CleanupState::Unconfirmed;
            assert_eq!(
                Stop::final_state(Some(&result), Some(stop)),
                (State::Interrupted, Some("CLEANUP_UNCONFIRMED"), true)
            );
        }
        assert_eq!(
            Stop::final_state(None, Some(stop)),
            (State::Interrupted, Some("CLEANUP_UNCONFIRMED"), true)
        );
    }
    for (error, code) in [
        (
            ExecutionError::ManagedIsolationUnavailable,
            "ISOLATION_UNAVAILABLE",
        ),
        (ExecutionError::MissingCapability, "CAPABILITY_UNAVAILABLE"),
    ] {
        let mut result = report(ExecutionState::Failed);
        result.error = Some(error);
        assert_eq!(
            Stop::final_state(Some(&result), None),
            (State::Failed, Some(code), false)
        );
    }
}

#[tokio::test]
async fn durable_cancel_race_keeps_turn_completion_and_failure() {
    let fixture = Fixture::new(5);
    let (service, mut runs) = fixture.service(TestHooks::default()).await;
    for (terminal, state, failure) in [
        (ExecutionState::Completed, "completed", None),
        (ExecutionState::Failed, "failed", Some("CLI_FAILED")),
    ] {
        let id = submit(&service.client, "alpha").await;
        let run = running(&mut runs).await;
        let cancelled = service
            .client
            .request(Request::Cancel(id.clone()))
            .await
            .unwrap();
        assert_eq!(cancelled["status"], "cancelling");
        timeout(LIMIT, run.cancellation.cancelled()).await.unwrap();
        run.finish.send(report(terminal)).ok().unwrap();
        status(&service.client, &id, state).await;
        assert_eq!(
            fixture.read(&id),
            (
                state.into(),
                failure.map(str::to_owned),
                Some("USER_CANCELLED".into())
            )
        );
        let saved = service.client.request(Request::Result(id)).await.unwrap();
        assert_eq!(saved["status"], state);
        if terminal == ExecutionState::Completed {
            assert_eq!(saved["final_response"], "confirmed result");
        }
    }
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn queue_expiry_during_revalidation_skips_multiple_jobs() {
    let fixture = Fixture::new(1);
    let mut plans = 0;
    let hooks = TestHooks {
        after_plan: Some(Box::new(move |_, deadline| {
            plans += 1;
            if plans >= 2 {
                // Wait for the exact deadline of this candidate, so the
                // exclusion is independent of scheduling on the test host.
                while Instant::now() < deadline {
                    thread::sleep(deadline.saturating_duration_since(Instant::now()));
                }
            }
        })),
        ..TestHooks::default()
    };
    let (service, mut runs) = fixture.service(hooks).await;
    let first = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    let queued = [
        submit(&service.client, "alpha").await,
        submit(&service.client, "beta").await,
    ];
    run.finish
        .send(report(ExecutionState::Completed))
        .ok()
        .unwrap();
    status(&service.client, &first, "completed").await;
    for id in queued {
        let result = status(&service.client, &id, "timed_out").await;
        assert_eq!(result["failure_code"], "QUEUE_TIMEOUT");
        assert!(result["started_at"].is_null());
    }
    assert!(runs.try_recv().is_err());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn real_sqlite_statement_failures_stop_acceptance_and_recover() {
    for (trigger, initial, expects_block) in [
        (
            "BEFORE INSERT ON job_transitions WHEN NEW.state='queued'",
            None,
            false,
        ),
        (
            "BEFORE INSERT ON job_transitions WHEN NEW.state='running'",
            None,
            false,
        ),
        (
            "BEFORE INSERT ON job_transitions WHEN NEW.state='cancelling'",
            Some(ExecutionState::Cancelled),
            false,
        ),
        (
            "BEFORE UPDATE OF final_response ON jobs",
            Some(ExecutionState::Completed),
            true,
        ),
        (
            "BEFORE INSERT ON workspace_blocks",
            Some(ExecutionState::Interrupted),
            true,
        ),
    ] {
        let fixture = Fixture::new(5);
        fixture.trigger(trigger);
        let (service, mut runs) = fixture.service(TestHooks::default()).await;
        let accepted = timeout(LIMIT, service.client.request(submit_request("alpha", None)))
            .await
            .unwrap();
        let id = accepted
            .as_ref()
            .ok()
            .map(|value| value["job_id"].as_str().unwrap().to_owned());
        if let Some(terminal) = initial {
            let run = running(&mut runs).await;
            submit(&service.client, "beta").await;
            let mut result = report(terminal);
            if terminal == ExecutionState::Cancelled {
                assert_eq!(
                    service
                        .client
                        .request(Request::Cancel(id.clone().unwrap()))
                        .await,
                    Err(ApiError::StorageUnavailable)
                );
                timeout(LIMIT, run.cancellation.cancelled()).await.unwrap();
            }
            if terminal == ExecutionState::Interrupted {
                result.diagnostics.process.cleanup = CleanupState::Unconfirmed;
            }
            run.finish.send(result).ok().unwrap();
        }
        timeout(LIMIT, service.exited.cancelled()).await.unwrap();
        assert_eq!(shutdown(service, Stop::Storage).await, Err(()));
        assert!(runs.try_recv().is_err());
        assert_eq!(fixture.count("SELECT count(*) FROM workspace_blocks"), 0);
        assert_eq!(
            fixture.count(
                "SELECT count(*) FROM jobs WHERE workspace_id='beta' AND started_at IS NOT NULL"
            ),
            0
        );
        if trigger.contains("state='queued'") {
            assert_eq!(accepted, Err(ApiError::StorageUnavailable));
            assert_eq!(fixture.count("SELECT count(*) FROM jobs"), 0);
        }
        if trigger.contains("state='running'") {
            assert_eq!(
                fixture.count("SELECT count(*) FROM jobs WHERE started_at IS NOT NULL"),
                0
            );
        }
        if expects_block {
            assert_eq!(fixture.read(id.as_deref().unwrap()).0, "running");
        }
        fixture.db().execute_batch("DROP TRIGGER fault").unwrap();
        let (service, mut runs) = fixture.service(TestHooks::default()).await;
        if expects_block {
            assert_eq!(
                fixture.read(id.as_deref().unwrap()).1.as_deref(),
                Some("CLEANUP_UNCONFIRMED")
            );
            assert_eq!(
                service.client.request(submit_request("alpha", None)).await,
                Err(ApiError::IsolationUnavailable)
            );
        } else if initial.is_some() {
            assert_eq!(
                fixture.read(id.as_deref().unwrap()),
                ("cancelled".into(), None, Some("USER_CANCELLED".into()))
            );
        }
        assert!(runs.try_recv().is_err());
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn injected_ioerr_rolls_back_terminal_and_quarantines_on_restart() {
    let fixture = Fixture::new(5);
    let (service, mut runs) = fixture
        .service_at(
            "initial startup",
            TestHooks {
                fail_finish_ioerr: true,
                ..TestHooks::default()
            },
        )
        .await;
    eprintln!("R31 initial startup: ready");
    let id = submit(&service.client, "alpha").await;
    running(&mut runs)
        .await
        .finish
        .send(report(ExecutionState::Completed))
        .ok()
        .unwrap();
    timeout(LIMIT, service.exited.cancelled()).await.unwrap();
    assert_eq!(shutdown(service, Stop::Storage).await, Err(()));
    eprintln!("R31 injected terminal-write fault: manager thread joined");
    assert_eq!(fixture.read(&id).0, "running");
    assert_eq!(
        fixture.count("SELECT count(*) FROM jobs WHERE final_response IS NOT NULL"),
        0
    );
    let (service, _) = fixture
        .service_at("restart after injected I/O error", TestHooks::default())
        .await;
    eprintln!("R31 restart after injected I/O error: ready");
    assert_eq!(fixture.read(&id).1.as_deref(), Some("CLEANUP_UNCONFIRMED"));
    assert_eq!(fixture.count("SELECT count(*) FROM workspace_blocks"), 1);
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[test]
fn real_sqlite_full_aborts_admission_without_partial_record() {
    use rusqlite::ErrorCode;
    let fixture = Fixture::new(5);
    let config = Config::load(&fixture.config).unwrap();
    let mut store = Store::open(&config.storage, "mock").ok().unwrap();
    store.freeze_page_count().unwrap();
    let workspace = &config.workspaces["alpha"];
    let scope = workspace.scope("alpha", Profile::ReadOnly).unwrap();
    let prompt = "x".repeat(crate::executor::MAX_PROMPT_BYTES);
    let result = store.enqueue(
        NewJob {
            resume: None,
            id: "sqlite-full",
            request_id: None,
            digest: None,
            workspace_id: "alpha",
            workspace,
            profile: "read-only",
            scope: &scope,
            timeout_seconds: 1,
            queue_deadline_ms: 0,
            prompt: Some(&prompt),
        },
        None,
        utc_now,
    );
    assert!(
        matches!(result, Err(rusqlite::Error::SqliteFailure(error, _)) if error.code == ErrorCode::DiskFull)
    );
    assert_eq!(fixture.count("SELECT count(*) FROM jobs"), 0);
    assert_eq!(fixture.count("SELECT count(*) FROM job_transitions"), 0);
}

#[tokio::test]
async fn transport_shutdown_and_executor_progress_during_synchronous_manager_io() {
    let fixture = Fixture::new(5);
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = sync_channel::channel();
    let mut entered = Some(entered_tx);
    let hooks = TestHooks {
        before_dispatch: Some(Box::new(move |request| {
            if matches!(request, Request::Health)
                && let Some(entered) = entered.take()
            {
                entered.send(()).unwrap();
                release_rx.recv_timeout(LIMIT).unwrap();
            }
        })),
        ..TestHooks::default()
    };
    let (service, mut runs) = fixture.service(hooks).await;
    let id = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    assert_eq!(run.request.prompt, "synthetic");
    let client = service.client.clone();
    let health = tokio::spawn(async move { client.request(Request::Health).await });
    timeout(LIMIT, entered_rx).await.unwrap().unwrap();
    let closing = tokio::spawn(shutdown(service, Stop::ClientDisconnected));
    // Manager remains blocked on the gate. The cancellation reaches the
    // worker independently of any DB operation or health response.
    timeout(LIMIT, run.cancellation.cancelled()).await.unwrap();
    run.finish
        .send(report(ExecutionState::Cancelled))
        .ok()
        .unwrap();
    assert!(!health.is_finished());
    release_tx.send(()).unwrap();
    closing.await.unwrap().unwrap();
    assert_eq!(
        fixture.read(&id),
        (
            "interrupted".into(),
            Some("CLIENT_DISCONNECTED".into()),
            Some("CLIENT_DISCONNECTED".into())
        )
    );
}

#[tokio::test]
async fn admission_request_cancelled_before_dispatch_or_after_commit() {
    for after_commit in [false, true] {
        let fixture = Fixture::new(5);
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = sync_channel::channel();
        let mut entered = Some(entered_tx);
        let mut gate = move || {
            if let Some(entered) = entered.take() {
                entered.send(()).unwrap();
                release_rx.recv_timeout(LIMIT).unwrap();
            }
        };
        let hooks = if after_commit {
            TestHooks {
                after_dispatch: Some(Box::new(gate)),
                ..TestHooks::default()
            }
        } else {
            TestHooks {
                before_dispatch: Some(Box::new(move |request| {
                    if matches!(request, Request::Submit(_)) {
                        gate();
                    }
                })),
                ..TestHooks::default()
            }
        };
        let (service, mut runs) = fixture.service(hooks).await;
        let request_id = Uuid::new_v4().to_string();
        let client = service.client.clone();
        let original_id = request_id.clone();
        let original = tokio::spawn(async move {
            client
                .request(submit_request("alpha", Some(original_id)))
                .await
        });
        timeout(LIMIT, entered_rx).await.unwrap().unwrap();
        original.abort();
        assert!(original.await.unwrap_err().is_cancelled());
        assert_eq!(
            fixture.count("SELECT count(*) FROM jobs"),
            i64::from(after_commit)
        );
        release_tx.send(()).unwrap();
        let replay = timeout(
            LIMIT,
            service
                .client
                .request(submit_request("alpha", Some(request_id))),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(fixture.count("SELECT count(*) FROM jobs"), 1);
        running(&mut runs)
            .await
            .finish
            .send(report(ExecutionState::Completed))
            .ok()
            .unwrap();
        status(
            &service.client,
            replay["job_id"].as_str().unwrap(),
            "completed",
        )
        .await;
        assert!(runs.try_recv().is_err());
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[test]
fn digest_constraints_and_nondestructive_v1_migration() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new(5);
    let mut config = Config::load(&fixture.config).unwrap();
    #[rustfmt::skip]
    let pairs: [(Option<&str>, Option<usize>, bool); 6] = [
        (None, None, true),
        (Some("request"), Some(32), true),
        (Some("request"), None, false),
        (None, Some(32), false),
        (Some("request"), Some(31), false),
        (Some("request"), Some(33), false),
    ];
    let insert = |db: &Connection, id: &str, request_id, digest: Option<usize>| {
        db.execute(
            "INSERT INTO jobs (id, request_id, request_digest, workspace_id, workspace_path, workspace_identity,
                profile, scope, state, created_at, queue_deadline_ms, timeout_seconds, finished_at)
                VALUES (?1, ?2, ?3, 'alpha', '/synthetic', '{}', 'read-only', '{}',
                    'completed', '2026-11-27T00:00:00Z', 0, 1, '2026-11-27T00:00:00Z')",
            rusqlite::params![id, request_id, digest.map(|size| vec![1u8; size])],
        )
    };
    let check = |db: &Connection| {
        for (index, (key, size, accepted)) in pairs.iter().copied().enumerate() {
            let id = format!("case-{index}");
            assert_eq!(insert(db, &id, key, size).is_ok(), accepted);
        }
        assert!(
            db.execute("UPDATE jobs SET request_digest=NULL WHERE id='case-1'", [])
                .is_err()
        );
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            6
        );
    };
    check(&fixture.db());

    config.storage.database = fixture.root.join("data/legacy.db");
    let legacy = || Connection::open(&config.storage.database).unwrap();
    let db = legacy();
    fs::set_permissions(&config.storage.database, fs::Permissions::from_mode(0o600)).unwrap();
    let base = include_str!("../schema.sql").replace(
        "request_id IS NOT NULL AND request_digest IS NOT NULL AND length",
        "request_id IS NOT NULL AND length",
    );
    db.execute_batch(&base).unwrap();
    db.execute(
        "INSERT INTO bridge_instance VALUES (1, 'mock', zeroblob(32))",
        [],
    )
    .unwrap();
    db.pragma_update(None, "user_version", 1).unwrap();
    insert(&db, "kept", Some("kept-key"), Some(32)).unwrap();
    db.execute("INSERT INTO job_transitions (job_id, timestamp, state) VALUES ('kept', 'fixture', 'completed')", []).unwrap();
    db.execute("INSERT INTO workspace_blocks VALUES ('kept', 'alpha', '/synthetic', '{}', 'fixture', 'CLEANUP_UNCONFIRMED')", []).unwrap();
    insert(&db, "invalid-legacy", Some("broken-key"), None).unwrap();
    assert!(Store::open(&config.storage, "mock").is_err());
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        2
    );
    // Correct this synthetic row explicitly, as an operator would after an
    // investigation. Migration itself must never delete or repair it.
    db.execute(
        "UPDATE jobs SET request_digest=zeroblob(32) WHERE id='invalid-legacy'",
        [],
    )
    .unwrap();
    drop(Store::open(&config.storage, "mock").ok().unwrap());
    check(&db);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM job_transitions WHERE job_id='kept'",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM workspace_blocks WHERE job_id='kept'",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT hex(digest_key) FROM bridge_instance", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "0".repeat(64)
    );
}

#[tokio::test]
async fn executor_deadline_runs_while_storage_actor_is_blocked() {
    use crate::executor::MockExecutor;
    let fixture = Fixture::new(5);
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = sync_channel::channel();
    let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
    let mut entered = Some(entered_tx);
    let hooks = TestHooks {
        before_dispatch: Some(Box::new(move |request| {
            if matches!(request, Request::Health)
                && let Some(entered) = entered.take()
            {
                entered.send(()).unwrap();
                release_rx.recv_timeout(LIMIT).unwrap();
            }
        })),
        after_execute: Some(finished_tx),
        ..TestHooks::default()
    };
    let service = Service::start_inner(
        Config::load(&fixture.config).unwrap(),
        ExecutionBackend::Mock(MockExecutor {
            latency: LIMIT,
            output: Ok("synthetic".into()),
        }),
        hooks,
    )
    .await
    .ok()
    .unwrap();
    let Request::Submit(mut request) = submit_request("alpha", None) else {
        unreachable!()
    };
    request.timeout_seconds = Some(1);
    let job = service
        .client
        .request(Request::Submit(request))
        .await
        .unwrap();
    let id = job["job_id"].as_str().unwrap();
    status(&service.client, id, "running").await;
    let client = service.client.clone();
    let health = tokio::spawn(async move { client.request(Request::Health).await });
    timeout(LIMIT, entered_rx).await.unwrap().unwrap();
    assert_eq!(
        timeout(LIMIT, finished_rx.recv()).await.unwrap(),
        Some(ExecutionState::TimedOut)
    );
    assert!(!health.is_finished());
    assert_eq!(fixture.read(id).0, "running");
    release_tx.send(()).unwrap();
    status(&service.client, id, "timed_out").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[test]
fn representative_max_text_job_fits_logical_reservation_in_fresh_database() {
    use crate::executor::{MAX_PROMPT_BYTES, MAX_RESULT_BYTES, WorkEvent};
    let fixture = Fixture::new(5);
    let config = Config::load(&fixture.config).unwrap();
    let mut store = Store::open(&config.storage, "mock").expect("reopen capacity test store");
    let page_bytes = || fixture.count("PRAGMA page_size") * fixture.count("PRAGMA page_count");
    let before = page_bytes();
    let workspace = &config.workspaces["alpha"];
    let scope = workspace.scope("alpha", Profile::ReadOnly).unwrap();
    let prompt = "x".repeat(MAX_PROMPT_BYTES);
    store
        .enqueue(
            NewJob {
                resume: None,
                id: "budget",
                request_id: Some("request"),
                digest: Some(&[0; 32]),
                workspace_id: "alpha",
                workspace,
                profile: "read-only",
                scope: &scope,
                timeout_seconds: 1,
                queue_deadline_ms: 0,
                prompt: Some(&prompt),
            },
            None,
            utc_now,
        )
        .unwrap();
    let job = store.job("budget").unwrap().unwrap();
    assert!(matches!(
        store.start(&job, Instant::now() + LIMIT).unwrap(),
        StartOutcome::Running
    ));
    let mut result = report(ExecutionState::Completed);
    result.text = Some("x".repeat(MAX_RESULT_BYTES));
    result.events = (0..256).map(|_| WorkEvent::AgentMessageCompleted).collect();
    store
        .finish(
            &store.job("budget").unwrap().unwrap(),
            Finish {
                artifacts: None,
                state: State::Completed,
                reason: None,
                report: Some(&result),
                retain_result: true,
                retain_events: true,
                block: false,
                stop_reason: None,
            },
        )
        .unwrap();
    let delta = page_bytes() - before;
    eprintln!(
        "Fresh SQLite data growth with maximum prompt and result and 256 typed events: {delta} bytes"
    );
    assert!(delta > (MAX_PROMPT_BYTES + MAX_RESULT_BYTES) as i64);
    assert!(delta < 512 * 1024);
}

#[tokio::test]
async fn artifacts_are_snapshotted_and_republished_only_for_current_allowlist() {
    let fixture = Fixture::new(5);
    let original = fs::read_to_string(&fixture.config).unwrap();
    let with_artifacts = original.replace(
        "result_text = true",
        "result_text = true\nartifact_metadata = true\nartifact_content = true\nartifact_content_paths = [\"output.txt\"]",
    );
    fs::write(&fixture.config, &with_artifacts).unwrap();
    let root = fixture.root.join("alpha");
    fs::write(root.join("output.txt"), "old").unwrap();
    fs::write(root.join("old.txt"), "removed").unwrap();
    let (service, mut runs) = fixture.service(TestHooks::default()).await;
    let job = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    // Controlled has not received the execution until the before-scan exits.
    fs::write(root.join("output.txt"), "safe sk-example_fake\n").unwrap();
    fs::write(root.join("new.txt"), "metadata only").unwrap();
    fs::remove_file(root.join("old.txt")).unwrap();
    assert!(run.finish.send(report(ExecutionState::Completed)).is_ok());
    status(&service.client, &job, "completed").await;
    let request = |cursor, limit| {
        Request::Artifacts(ArtifactPage {
            job_id: job.clone(),
            cursor,
            limit,
        })
    };
    let result = service.client.request(request(None, 2)).await.unwrap();
    assert_eq!(result["collection"], "complete");
    assert_eq!(result["attribution"], "unverified");
    assert_eq!(result["items"][0]["path"], "new.txt");
    assert_eq!(result["items"][0]["change"], "added");
    assert_eq!(result["items"][1]["path"], "old.txt");
    assert_eq!(result["items"][1]["change"], "deleted");
    assert!(result["items"][1]["sha256"].is_null());
    let cursor = result["next_cursor"].as_str().unwrap().to_owned();
    let result = service
        .client
        .request(request(Some(cursor), 2))
        .await
        .unwrap();
    let item = &result["items"][0];
    assert_eq!(item["path"], "output.txt");
    assert_eq!(item["change"], "modified");
    let id = item["artifact_id"].as_str().unwrap();
    let get = |artifact_id: &str| {
        Request::ArtifactContent(ArtifactRef {
            job_id: job.clone(),
            artifact_id: artifact_id.to_owned(),
        })
    };
    fs::write(root.join("output.txt"), "changed outside the job").unwrap();
    let saved = service.client.request(get(id)).await.unwrap();
    assert_eq!(saved["text"], "safe [REDACTED]\n");
    assert_eq!(saved["redacted"], true);
    assert_eq!(saved["original_sha256"], item["sha256"]);
    shutdown(service, Stop::ServerStopped).await.unwrap();

    fs::write(
        &fixture.config,
        with_artifacts.replace("output.txt", "different.txt"),
    )
    .unwrap();
    let (service, _runs) = fixture.service(TestHooks::default()).await;
    assert_eq!(
        service.client.request(get(id)).await,
        Err(ApiError::ContentUnavailable)
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();

    fs::write(&fixture.config, original).unwrap();
    let (service, _runs) = fixture.service(TestHooks::default()).await;
    let hidden = service.client.request(request(None, 20)).await.unwrap();
    assert_eq!(hidden["collection"], "withheld");
    assert_eq!(hidden["items"], json!([]));
    assert_eq!(
        service.client.request(get(id)).await,
        Err(ApiError::ReleaseDisabled)
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[test]
fn migrates_v2_jobs_without_manufacturing_session_handles() {
    let fixture = Fixture::new(5);
    let mut config = Config::load(&fixture.config).unwrap();
    config.storage.database = fixture.root.join("data/v2.db");
    {
        let db = Connection::open(&config.storage.database).unwrap();
        fs::set_permissions(&config.storage.database, fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(include_str!("../schema.sql")).unwrap();
        db.execute_batch(
            "PRAGMA user_version=2;
             INSERT INTO bridge_instance VALUES (1, 'mock', zeroblob(32));
             INSERT INTO jobs (id, workspace_id, workspace_path, workspace_identity, profile, scope,
                 state, created_at, queue_deadline_ms, timeout_seconds, finished_at)
             VALUES ('old', 'alpha', '/synthetic', '{}', 'read-only', '{}',
                 'completed', '2026-11-28T00:00:00Z', 0, 1, '2026-11-28T00:00:00Z');",
        )
        .unwrap();
    }
    let store = Store::open(&config.storage, "mock").unwrap();
    let old = store.job("old").unwrap().unwrap();
    assert_eq!(old.state, State::Completed);
    assert!(old.parent_id.is_none() && old.session_id.is_none());
    assert!(store.session_at("old").unwrap().is_none());
    let db = Connection::open(&config.storage.database).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        6
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "scan_tests.rs"]
mod scan_tests;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "capacity_cases.rs"]
mod capacity_cases;
