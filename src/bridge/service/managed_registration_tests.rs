use super::*;
use crate::platform;
use crate::{app_server::ManagedGuard, bridge::backend::ManagedBindings};

#[path = "managed_resume_tests.rs"]
mod managed_resume_tests;

fn project_version(fixture: &Fixture) {
    let source = fs::read_to_string(&fixture.config).unwrap();
    let source = source
        .replace("schema_version = 1", "schema_version = 2")
        .replace(
            "[workspaces.alpha]\n",
            "[workspaces.alpha]\nproject_id = \"project-alpha\"\n",
        )
        .replace(
            "[workspaces.beta]\n",
            "[workspaces.beta]\nproject_id = \"project-beta\"\n",
        );
    fs::write(&fixture.config, source).unwrap();
}

async fn start(fixture: &Fixture, hooks: TestHooks) -> Service {
    start_with_bindings(fixture, hooks, bindings(fixture)).await
}

async fn start_with_bindings(
    fixture: &Fixture,
    hooks: TestHooks,
    binding: ManagedBindings,
) -> Service {
    start_with_bindings_at(fixture, hooks, binding, "start managed fixture").await
}

async fn start_with_bindings_at(
    fixture: &Fixture,
    hooks: TestHooks,
    binding: ManagedBindings,
    phase: &str,
) -> Service {
    start_with_guard(fixture, hooks, binding, phase, Arc::new(|_| Ok(()))).await
}

async fn start_with_guard(
    fixture: &Fixture,
    hooks: TestHooks,
    binding: ManagedBindings,
    phase: &str,
    guard: ManagedGuard,
) -> Service {
    let home = fixture.root.join("codex-home");
    let workspace = fixture.root.join("alpha");
    fs::write(workspace.join("case"), "managed_registration").unwrap();
    let executor = AppServerExecutor::for_managed_fixture(
        Runtime {
            executable: "/usr/bin/python3".into(),
            home: home.clone(),
            codex_home: home.clone(),
            temp: home.clone(),
            path: vec![],
            stop_grace: Duration::from_millis(250),
        },
        Compatibility {
            probe: true,
            new_turn: true,
            resume: true,
            managed_resume: true,
            account: AccountCapabilities {
                read: true,
                rate_limits: false,
                login_start: false,
                login_cancel: false,
                logout: false,
            },
        },
        guard,
    );
    Service::start_inner(
        Config::load(&fixture.config).unwrap(),
        ExecutionBackend::ManagedFixture(Box::new(executor), Some(binding)),
        hooks,
    )
    .await
    .unwrap_or_else(|error| panic!("{phase}: {error:?}"))
}

fn bindings(fixture: &Fixture) -> ManagedBindings {
    let home = fixture.root.join("codex-home");
    ManagedBindings {
        codex_home_identity: platform::identity(&home).unwrap(),
        codex_home: home,
        program: "/usr/bin/python3".into(),
        launcher: None,
        settings_sha256: [7; 32],
    }
}

fn gate(
    at: RegistrationCheckpoint,
) -> (
    TestHooks,
    oneshot::Receiver<()>,
    sync_channel::SyncSender<()>,
) {
    let (entered, waiting) = oneshot::channel();
    let (release, blocked) = sync_channel::sync_channel(1);
    let entered = Mutex::new(Some(entered));
    let hooks = TestHooks {
        registration_checkpoint: Some(Box::new(move |checkpoint| {
            if checkpoint == at
                && let Some(entered) = entered.lock().unwrap().take()
            {
                entered.send(()).unwrap();
                blocked.recv_timeout(LIMIT).unwrap();
            }
        })),
        ..TestHooks::default()
    };
    (hooks, waiting, release)
}

fn turn_requested(fixture: &Fixture) -> PathBuf {
    fixture.root.join("alpha/turn_requested")
}

fn available(fixture: &Fixture, id: &str) -> bool {
    fixture
        .db()
        .query_row("SELECT available FROM sessions WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
}

#[tokio::test]
async fn commit_precedes_turn_and_duplicate_thread_is_rejected() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    project_version(&fixture);
    let (hooks, waiting, release) = gate(RegistrationCheckpoint::BeforeCommit);
    let service = start(&fixture, hooks).await;
    let id = submit(&service.client, "alpha").await;
    timeout(LIMIT, waiting).await.unwrap().unwrap();
    assert_eq!(fixture.count("SELECT COUNT(*) FROM sessions"), 0);
    assert!(!turn_requested(&fixture).exists());
    release.send(()).unwrap();
    status(&service.client, &id, "completed").await;
    assert!(turn_requested(&fixture).exists());
    assert!(available(&fixture, &id));
    let (head, handle): (String, String) = fixture
        .db()
        .query_row(
            "SELECT head_job_id, handle FROM sessions WHERE id=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let handle: Value = serde_json::from_str(&handle).unwrap();
    assert_eq!(head, id);
    assert_eq!(handle["format_version"], 1);
    assert_eq!(handle["thread_id"], "fixture-thread");
    assert_eq!(handle["project_id"], "project-alpha");
    assert_eq!(handle["version"], "0.159.2");
    assert_eq!(
        handle["binding"]["codex_home"],
        json!(fixture.root.join("codex-home"))
    );
    assert_eq!(handle["database"], json!(fixture.root.join("data/jobs.db")));
    assert_eq!(
        handle["scope"]["permission_profile"],
        "bridge-alpha-read-only"
    );
    assert!(handle["origin"].is_null());
    fs::remove_file(turn_requested(&fixture)).unwrap();
    let duplicate = submit(&service.client, "alpha").await;
    status(&service.client, &duplicate, "failed").await;
    assert_eq!(
        fixture.read(&duplicate).1.as_deref(),
        Some("SESSION_UNAVAILABLE")
    );
    assert!(!turn_requested(&fixture).exists());
    assert_eq!(fixture.count("SELECT COUNT(*) FROM sessions"), 1);
    assert!(available(&fixture, &id));
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn storage_failure_refuses_first_turn() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    fixture.trigger("BEFORE INSERT ON sessions");
    let service = start(&fixture, TestHooks::default()).await;
    let id = submit(&service.client, "alpha").await;
    timeout(LIMIT, service.exited.cancelled()).await.unwrap();
    assert_eq!(fixture.read(&id).1.as_deref(), Some("STORAGE_UNAVAILABLE"));
    assert!(!turn_requested(&fixture).exists());
    assert_eq!(fixture.count("SELECT COUNT(*) FROM sessions"), 0);
    assert_eq!(fixture.count("SELECT COUNT(*) FROM workspace_blocks"), 0);
    assert!(shutdown(service, Stop::ServerStopped).await.is_err());
}

#[tokio::test]
async fn cancellation_and_deadline_reap_while_commit_acknowledgment_is_held() {
    for cancel in [true, false] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        project_version(&fixture);
        let (hooks, waiting, release) = gate(RegistrationCheckpoint::AfterCommit);
        let service = start(&fixture, hooks).await;
        let Request::Submit(mut input) = submit_request("alpha", None) else {
            unreachable!()
        };
        input.timeout_seconds = Some(if cancel { 10 } else { 3 });
        let id = service
            .client
            .request(Request::Submit(input))
            .await
            .unwrap()["job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        timeout(LIMIT, waiting).await.unwrap().unwrap();
        assert!(!available(&fixture, &id));
        let pid: libc::pid_t = fs::read_to_string(fixture.root.join("alpha/app_pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(pid > 1);
        let cancel_task = cancel.then(|| {
            let client = service.client.clone();
            let id = id.clone();
            tokio::spawn(async move { client.request(Request::Cancel(id)).await })
        });
        timeout(Duration::from_secs(5), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("App Server stops before releasing the database acknowledgement");
        assert!(!turn_requested(&fixture).exists());
        release.send(()).unwrap();
        status(
            &service.client,
            &id,
            if cancel { "cancelled" } else { "timed_out" },
        )
        .await;
        if let Some(task) = cancel_task {
            task.await.unwrap().unwrap();
        }
        assert!(!available(&fixture, &id));
        assert_eq!(fixture.count("SELECT COUNT(*) FROM workspace_blocks"), 0);
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn only_qualified_terminal_transactions_enable_managed_handles() {
    for outcome in ["legacy", "turn_failed", "finish_write_failed"] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        if outcome != "legacy" {
            project_version(&fixture);
        }
        let service = start(
            &fixture,
            TestHooks {
                fail_finish_ioerr: outcome == "finish_write_failed",
                ..TestHooks::default()
            },
        )
        .await;
        if outcome == "turn_failed" {
            fs::write(
                fixture.root.join("alpha/case"),
                "managed_registration_failed",
            )
            .unwrap();
        }
        let id = submit(&service.client, "alpha").await;
        if outcome == "finish_write_failed" {
            timeout(LIMIT, service.exited.cancelled()).await.unwrap();
            assert_eq!(fixture.read(&id).0, "running");
        } else {
            status(
                &service.client,
                &id,
                if outcome == "legacy" {
                    "completed"
                } else {
                    "failed"
                },
            )
            .await;
        }
        assert!(turn_requested(&fixture).exists());
        assert!(!available(&fixture, &id));
        assert_eq!(fixture.count("PRAGMA user_version"), 6);
        let shutdown_result = shutdown(service, Stop::ServerStopped).await;
        assert_eq!(shutdown_result.is_err(), outcome == "finish_write_failed");
    }
}

#[test]
fn project_settings_are_explicit_and_compatible_with_v1() {
    let fixture = Fixture::new(15);
    assert!(Config::load(&fixture.config).is_ok());
    let v1 = fs::read_to_string(&fixture.config).unwrap();
    fs::write(
        &fixture.config,
        v1.replace("schema_version = 1", "schema_version = 2"),
    )
    .unwrap();
    assert!(Config::load(&fixture.config).is_err());
    fs::write(&fixture.config, &v1).unwrap();
    project_version(&fixture);
    let v2 = fs::read_to_string(&fixture.config).unwrap();
    assert!(Config::load(&fixture.config).is_ok());
    for invalid in [
        v2.replace("schema_version = 2", "schema_version = 1"),
        v2.replace("project-alpha", "Invalid Project"),
    ] {
        fs::write(&fixture.config, invalid).unwrap();
        assert!(Config::load(&fixture.config).is_err());
    }
}

#[test]
fn unconfirmed_cleanup_keeps_managed_session_unavailable() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    project_version(&fixture);
    let config = Config::load(&fixture.config).unwrap();
    let workspace = &config.workspaces["alpha"];
    let scope = workspace.scope("alpha", Profile::ReadOnly).unwrap();
    let mut store = Store::open(&config.storage, "app-server").unwrap();
    let id = Uuid::new_v4().to_string();
    store
        .enqueue(
            NewJob {
                id: &id,
                request_id: None,
                digest: None,
                workspace_id: "alpha",
                workspace,
                profile: "read-only",
                scope: &scope,
                timeout_seconds: 10,
                queue_deadline_ms: unix_millis(utc_now()) + 10_000,
                prompt: None,
                resume: None,
            },
            None,
            utc_now,
        )
        .unwrap();
    assert!(matches!(
        store
            .start(&store.job(&id).unwrap().unwrap(), Instant::now() + LIMIT)
            .unwrap(),
        StartOutcome::Running
    ));
    let job = store.job(&id).unwrap().unwrap();
    let session = Session {
        thread_id: "fixture-thread".into(),
        scope,
        backend: Backend::AppServer,
        version: "0.159.2".into(),
        origin: None,
    };
    assert!(
        store
            .register_managed_thread(
                &job,
                &session,
                &bindings(&fixture),
                workspace.project_id.clone(),
                None,
            )
            .unwrap()
    );

    let mut report = ExecutionReport::new(Backend::AppServer, ExecutionState::Completed);
    report.version = Some(session.version.clone());
    report.thread_id = Some(session.thread_id().to_owned());
    report.session = Some(session);
    report.turn_conclusion = Some(TurnConclusion::Completed);
    report.diagnostics.execution_conditions_verified = true;
    report.diagnostics.process.cleanup = CleanupState::Unconfirmed;
    let (state, reason, block) = Stop::final_state(Some(&report), None);
    assert_eq!(
        (state, reason, block),
        (State::Interrupted, Some("CLEANUP_UNCONFIRMED"), true)
    );
    store
        .finish(
            &job,
            Finish {
                state,
                reason,
                report: Some(&report),
                artifacts: None,
                retain_result: true,
                retain_events: true,
                block,
                stop_reason: None,
            },
        )
        .unwrap();

    assert_eq!(fixture.read(&id).0, "interrupted");
    assert_eq!(fixture.read(&id).1.as_deref(), Some("CLEANUP_UNCONFIRMED"));
    assert!(!available(&fixture, &id));
    assert!(store.blocked("alpha", workspace).unwrap());
}
