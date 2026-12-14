use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

#[path = "session_invalidation_tests.rs"]
mod session_invalidation_tests;
#[path = "session_ttl_tests.rs"]
mod session_ttl_tests;

fn resume(parent: &str, key: Option<&str>, seconds: Option<u64>) -> Request {
    Request::Resume(Resume {
        parent_job_id: parent.into(),
        prompt: "synthetic".into(),
        request_id: key.map(str::to_owned),
        timeout_seconds: seconds,
    })
}

async fn accept(client: &Client, request: Request) -> String {
    client.request(request).await.unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn session(fixture: &Fixture, id: &str) -> (String, String, bool) {
    fixture
        .db()
        .query_row(
            "SELECT head_job_id, handle, available FROM sessions WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn set_handle(fixture: &Fixture, id: &str, handle: &str) {
    fixture
        .db()
        .execute("UPDATE sessions SET handle=?2 WHERE id=?1", [id, handle])
        .unwrap();
}

async fn start_with_saved_thread(fixture: &Fixture) -> String {
    project_version(fixture);
    let service = start_with_bindings_at(
        fixture,
        TestHooks::default(),
        bindings(fixture),
        "initial startup before saving the parent thread",
    )
    .await;
    let parent = submit(&service.client, "alpha").await;
    status(&service.client, &parent, "completed").await;
    assert!(available(fixture, &parent));
    shutdown(service, Stop::ServerStopped).await.unwrap();
    for file in ["turn_requested", "version_started"] {
        fs::remove_file(fixture.root.join("alpha").join(file)).unwrap();
    }
    parent
}

async fn wait_for(path: &Path) {
    timeout(LIMIT, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}

async fn send_mcp(stream: &mut BufReader<DuplexStream>, message: Value) {
    let mut encoded = serde_json::to_vec(&message).unwrap();
    encoded.push(b'\n');
    stream.write_all(&encoded).await.unwrap();
}

async fn receive_mcp(stream: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    let bytes = timeout(LIMIT, stream.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(bytes, 0);
    serde_json::from_str(&line).unwrap()
}

async fn connect_mcp(client: Client) -> (BufReader<DuplexStream>, JoinHandle<()>) {
    let (server, stream) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(crate::bridge::mcp::serve_test(client, server));
    let mut stream = BufReader::new(stream);
    send_mcp(
        &mut stream,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "bridge-test", "version": "1"}
            }
        }),
    )
    .await;
    assert_eq!(
        receive_mcp(&mut stream).await["result"]["protocolVersion"],
        "2025-11-25"
    );
    send_mcp(
        &mut stream,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    (stream, server)
}

async fn mcp_tool(stream: &mut BufReader<DuplexStream>, name: &str, arguments: Value) -> Value {
    send_mcp(
        stream,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }),
    )
    .await;
    let reply = receive_mcp(stream).await;
    assert_eq!(reply["id"], 2, "{reply}");
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{reply}");
    result["structuredContent"].clone()
}

#[tokio::test]
async fn mcp_exposes_managed_resume_results_and_safe_failure_codes() {
    for (mode, release, expected, turn_sent) in [
        ("secret_result", true, "completed", true),
        ("secret_result", false, "completed", true),
        ("rpc_error", true, "failed", false),
        ("turn_error", true, "failed", true),
    ] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        let parent = start_with_saved_thread(&fixture).await;
        if !release {
            let config = fs::read_to_string(&fixture.config).unwrap();
            fs::write(
                &fixture.config,
                config.replace("result_text = true", "result_text = false"),
            )
            .unwrap();
        }
        fs::write(fixture.root.join("alpha/resume_mode"), mode).unwrap();
        let service = start(&fixture, TestHooks::default()).await;
        let (mut mcp, server) = connect_mcp(service.client.clone()).await;
        let accepted = mcp_tool(
            &mut mcp,
            "codex_resume",
            json!({
                "parent_job_id": parent, "prompt": "synthetic"
            }),
        )
        .await;
        let id = accepted["job_id"].as_str().unwrap();
        assert_eq!(accepted["status"], "queued");
        status(&service.client, id, expected).await;
        let public_status = mcp_tool(&mut mcp, "codex_status", json!({"job_id": id})).await;
        let result = mcp_tool(&mut mcp, "codex_result", json!({"job_id": id})).await;
        assert_eq!(public_status["status"], expected, "{mode}");
        assert_eq!(result["status"], expected, "{mode}");
        assert!(fixture.root.join("alpha/resumed").exists(), "{mode}");
        assert_eq!(turn_requested(&fixture).exists(), turn_sent, "{mode}");
        if expected == "failed" {
            assert_eq!(public_status["failure_code"], "CLI_FAILED");
            assert_eq!(result["failure_code"], "CLI_FAILED");
            assert!(result["final_response"].is_null());
            assert!(!public_status.to_string().contains("private"));
            assert!(!result.to_string().contains("private"));
            assert!(!available(&fixture, &parent));
        } else if release {
            assert_eq!(result["release"], "released");
            assert_eq!(result["final_response"], "synthetic response [REDACTED]");
        } else {
            assert_eq!(result["release"], "withheld");
            assert!(result["final_response"].is_null());
        }
        drop(mcp);
        timeout(LIMIT, server).await.unwrap().unwrap();
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn mcp_keeps_historical_session_expiration_records_queryable() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let parent = start_with_saved_thread(&fixture).await;
    let id = Uuid::new_v4().to_string();
    let config = Config::load(&fixture.config).unwrap();
    let workspace = &config.workspaces["alpha"];
    let scope = workspace.scope("alpha", Profile::ReadOnly).unwrap();
    let mut store = Store::open(&config.storage, "app-server").unwrap();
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
                queue_deadline_ms: 0,
                prompt: None,
                resume: Some(ResumeReservation {
                    parent_id: &parent,
                    session_id: &parent,
                }),
            },
            None,
            utc_now,
        )
        .unwrap();
    let job = store.job(&id).unwrap().unwrap();
    store
        .set_state(&job, State::TimedOut, Some("SESSION_EXPIRED"))
        .unwrap();
    drop(store);
    let timestamp = "2025-06-02T10:11:12.000Z";
    let db = fixture.db();
    db.execute("UPDATE sessions SET available=0 WHERE id=?1", [&parent])
        .unwrap();
    db.execute(
        "INSERT INTO session_invalidations (session_id, reason, invalidated_at) VALUES (?1, 'expired', ?2)",
        [&parent, timestamp],
    ).unwrap();
    drop(db);

    let service = start(&fixture, TestHooks::default()).await;
    let (mut mcp, server) = connect_mcp(service.client.clone()).await;
    for tool in ["codex_status", "codex_result"] {
        let response = mcp_tool(&mut mcp, tool, json!({"job_id": id})).await;
        assert_eq!(response["status"], "timed_out");
        assert_eq!(response["failure_code"], "SESSION_EXPIRED");
    }
    let response = mcp_tool(&mut mcp, "codex_status", json!({"job_id": parent})).await;
    assert_eq!(response["resume_eligibility"]["state"], "expired");
    assert_eq!(
        response["resume_eligibility"]["invalidation_reason"],
        "expired"
    );
    assert_eq!(response["resume_eligibility"]["invalidated_at"], timestamp);
    let schema: Value =
        serde_json::from_str(include_str!("../../../schema/mcp-schema.json")).unwrap();
    assert!(
        schema["$defs"]["failureCode"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("SESSION_EXPIRED"))
    );
    drop(mcp);
    timeout(LIMIT, server).await.unwrap().unwrap();
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn keeps_creation_provenance_and_advances_head_after_restart() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let parent = start_with_saved_thread(&fixture).await;
    let (_, provenance, _) = session(&fixture, &parent);
    let service = start(&fixture, TestHooks::default()).await;
    let key = Uuid::new_v4().to_string();
    let child = accept(&service.client, resume(&parent, Some(&key), None)).await;
    status(&service.client, &child, "completed").await;
    assert!(fixture.root.join("alpha/resumed").exists());
    assert!(turn_requested(&fixture).exists());
    assert_eq!(
        session(&fixture, &parent),
        (child.clone(), provenance.clone(), true)
    );
    assert_eq!(
        accept(&service.client, resume(&parent, Some(&key), None)).await,
        child
    );
    assert_eq!(
        service
            .client
            .request(resume(&parent, Some(&key), Some(2)))
            .await,
        Err(ApiError::RequestConflict)
    );
    assert_eq!(
        service.client.request(resume(&parent, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 2);
    let next = accept(&service.client, resume(&child, None, None)).await;
    status(&service.client, &next, "completed").await;
    assert_eq!(session(&fixture, &parent), (next, provenance, true));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM sessions"), 1);
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn rejects_invalid_provenance_and_current_bindings_before_spawn() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let parent = start_with_saved_thread(&fixture).await;
    let (_, saved, _) = session(&fixture, &parent);
    let service = start_with_bindings_at(
        &fixture,
        TestHooks::default(),
        bindings(&fixture),
        "restart before testing invalid saved provenance",
    )
    .await;
    for (pointer, value) in [
        ("/format_version", json!(2)),
        ("/project_id", json!("other-project")),
        ("/version", json!("0.170.0")),
        ("/scope/permission_profile", json!("other-profile")),
        ("/database", json!("/private/tmp/different/jobs.db")),
        ("/thread_id", json!("")),
    ] {
        let mut changed: Value = serde_json::from_str(&saved).unwrap();
        *changed.pointer_mut(pointer).unwrap() = value;
        set_handle(&fixture, &parent, &changed.to_string());
        assert_eq!(
            service.client.request(resume(&parent, None, None)).await,
            Err(ApiError::SessionUnavailable),
            "{pointer}"
        );
        assert_eq!(
            service
                .client
                .request(Request::InvalidateSession(parent.clone()))
                .await,
            Err(ApiError::SessionUnavailable),
            "{pointer}"
        );
    }
    set_handle(&fixture, &parent, &saved);
    shutdown(service, Stop::ServerStopped).await.unwrap();

    let mut changed = bindings(&fixture);
    changed.settings_sha256 = [8; 32];
    let service = start_with_bindings_at(
        &fixture,
        TestHooks::default(),
        changed,
        "restart with changed configuration fingerprint",
    )
    .await;
    assert_eq!(
        service.client.request(resume(&parent, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert!(available(&fixture, &parent));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
    assert!(!fixture.root.join("alpha/version_started").exists());
    assert!(!turn_requested(&fixture).exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn releases_waiting_reservations_and_checks_provenance_at_dispatch() {
    let fixture = Fixture::new_for_backend(2, "app-server");
    let parent = start_with_saved_thread(&fixture).await;
    let (_, provenance, _) = session(&fixture, &parent);
    let service = start(&fixture, TestHooks::default()).await;
    let hold = fixture.root.join("alpha/hold_initialize");
    fs::write(&hold, "").unwrap();
    let running = submit(&service.client, "alpha").await;
    wait_for(&fixture.root.join("alpha/initialize_waiting")).await;

    let key = Uuid::new_v4().to_string();
    let waiting = accept(&service.client, resume(&parent, Some(&key), None)).await;
    assert_eq!(
        accept(&service.client, resume(&parent, Some(&key), None)).await,
        waiting
    );
    assert_eq!(
        service.client.request(resume(&parent, None, None)).await,
        Err(ApiError::SessionBusy)
    );
    service
        .client
        .request(Request::Cancel(waiting.clone()))
        .await
        .unwrap();
    status(&service.client, &waiting, "cancelled").await;
    assert!(available(&fixture, &parent));

    let expiring = accept(&service.client, resume(&parent, None, None)).await;
    assert_eq!(
        status(&service.client, &expiring, "timed_out").await["failure_code"],
        "QUEUE_TIMEOUT"
    );
    assert!(available(&fixture, &parent));

    let checking = accept(&service.client, resume(&parent, None, None)).await;
    set_handle(&fixture, &parent, "{}");
    fs::remove_file(hold).unwrap();
    service
        .client
        .request(Request::Cancel(running.clone()))
        .await
        .unwrap();
    status(&service.client, &running, "cancelled").await;
    assert_eq!(
        status(&service.client, &checking, "failed").await["failure_code"],
        "SESSION_UNAVAILABLE"
    );
    assert!(available(&fixture, &parent));
    assert!(!fixture.root.join("alpha/resumed").exists());
    assert!(!turn_requested(&fixture).exists());

    set_handle(&fixture, &parent, &provenance);
    let next = accept(&service.client, resume(&parent, None, None)).await;
    status(&service.client, &next, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn rejects_resume_response_mismatch_without_turn_or_restoring_head() {
    for mode in ["bad_id", "bad_roots", "missing_roots", "bad_profile"] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        let parent = start_with_saved_thread(&fixture).await;
        let (_, provenance, _) = session(&fixture, &parent);
        fs::write(fixture.root.join("alpha/resume_mode"), mode).unwrap();
        let service = start(&fixture, TestHooks::default()).await;
        let child = accept(&service.client, resume(&parent, None, None)).await;
        status(&service.client, &child, "failed").await;
        assert!(fixture.root.join("alpha/resumed").exists(), "{mode}");
        assert!(!turn_requested(&fixture).exists(), "{mode}");
        assert_eq!(
            session(&fixture, &parent),
            (parent.clone(), provenance, false)
        );
        assert_eq!(
            service.client.request(resume(&parent, None, None)).await,
            Err(ApiError::SessionUnavailable),
            "{mode}"
        );
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn cancel_or_timeout_during_resume_leaves_old_head_unavailable() {
    for (cancel, target, reason) in [
        (true, "cancelled", "USER_CANCELLED"),
        (false, "timed_out", "EXECUTION_TIMEOUT"),
    ] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        let parent = start_with_saved_thread(&fixture).await;
        fs::write(fixture.root.join("alpha/resume_mode"), "hold").unwrap();
        let service = start(&fixture, TestHooks::default()).await;
        let child = accept(&service.client, resume(&parent, None, Some(3))).await;
        wait_for(&fixture.root.join("alpha/resumed")).await;
        assert_eq!(fixture.read(&child).0, "running");
        assert!(!available(&fixture, &parent));
        if cancel {
            service
                .client
                .request(Request::Cancel(child.clone()))
                .await
                .unwrap();
        }
        status(&service.client, &child, target).await;
        let (_, failure, stop) = fixture.read(&child);
        if cancel {
            assert!(failure.is_none());
            assert_eq!(stop.as_deref(), Some(reason));
        } else {
            assert_eq!(failure.as_deref(), Some(reason));
        }
        assert!(!turn_requested(&fixture).exists());
        let (head, _, available) = session(&fixture, &parent);
        assert_eq!(head, parent);
        assert!(!available);
        assert_eq!(fixture.count("SELECT COUNT(*) FROM workspace_blocks"), 0);
        let pid: libc::pid_t = fs::read_to_string(fixture.root.join("alpha/app_pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(pid > 1);
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn rolls_back_new_head_when_terminal_write_fails() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let parent = start_with_saved_thread(&fixture).await;
    let (_, provenance, _) = session(&fixture, &parent);
    let service = start(
        &fixture,
        TestHooks {
            fail_finish_ioerr: true,
            ..TestHooks::default()
        },
    )
    .await;
    let child = accept(&service.client, resume(&parent, None, None)).await;
    timeout(LIMIT, service.exited.cancelled()).await.unwrap();
    assert!(turn_requested(&fixture).exists());
    assert_eq!(fixture.read(&child).0, "running");
    assert_eq!(
        session(&fixture, &parent),
        (parent.clone(), provenance.clone(), false)
    );
    assert!(shutdown(service, Stop::ServerStopped).await.is_err());

    let service = start(&fixture, TestHooks::default()).await;
    assert_eq!(fixture.read(&child).0, "interrupted");
    assert_eq!(
        fixture.read(&child).1.as_deref(),
        Some("CLEANUP_UNCONFIRMED")
    );
    assert_eq!(fixture.count("SELECT COUNT(*) FROM workspace_blocks"), 1);
    assert_eq!(
        service
            .client
            .request(Request::InvalidateSession(parent.clone()))
            .await,
        Err(ApiError::IsolationUnavailable)
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    assert_eq!(session(&fixture, &parent), (parent, provenance, false));
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn keeps_resumed_session_unavailable_and_blocks_workspace_when_cleanup_is_unconfirmed() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let parent = start_with_saved_thread(&fixture).await;
    let (_, provenance, _) = session(&fixture, &parent);
    let config = Config::load(&fixture.config).unwrap();
    let workspace = &config.workspaces["alpha"];
    let scope = workspace.scope("alpha", Profile::ReadOnly).unwrap();
    let mut store = Store::open(&config.storage, "app-server").unwrap();
    let child = Uuid::new_v4().to_string();
    store
        .enqueue(
            NewJob {
                id: &child,
                request_id: None,
                digest: None,
                workspace_id: "alpha",
                workspace,
                profile: "read-only",
                scope: &scope,
                timeout_seconds: 10,
                queue_deadline_ms: unix_millis(utc_now()) + 10_000,
                prompt: None,
                resume: Some(ResumeReservation {
                    parent_id: &parent,
                    session_id: &parent,
                }),
            },
            None,
            utc_now,
        )
        .unwrap();
    assert!(matches!(
        store
            .start(&store.job(&child).unwrap().unwrap(), Instant::now() + LIMIT)
            .unwrap(),
        StartOutcome::Running
    ));
    assert!(!available(&fixture, &parent));
    let job = store.job(&child).unwrap().unwrap();
    let mut report = ExecutionReport::new(Backend::AppServer, ExecutionState::Completed);
    report.version = Some("0.159.2".into());
    report.thread_id = Some("fixture-thread".into());
    report.session = Some(Session {
        thread_id: "fixture-thread".into(),
        scope,
        backend: Backend::AppServer,
        version: "0.159.2".into(),
        origin: None,
    });
    report.turn_conclusion = Some(TurnConclusion::Completed);
    report.diagnostics.execution_conditions_verified = true;
    report.diagnostics.process.cleanup = CleanupState::Unconfirmed;
    let (state, reason, block) = Stop::final_state(Some(&report), None);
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
    assert_eq!(fixture.read(&child).0, "interrupted");
    assert_eq!(
        fixture.read(&child).1.as_deref(),
        Some("CLEANUP_UNCONFIRMED")
    );
    assert_eq!(session(&fixture, &parent), (parent, provenance, false));
    assert!(store.blocked("alpha", workspace).unwrap());
}
