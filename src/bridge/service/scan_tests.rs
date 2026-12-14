use super::*;
use crate::executor::StopMethod;

struct ReadGate {
    hook: artifacts::ScanHook,
    entered: oneshot::Receiver<(Cancellation, Instant)>,
    release: sync_channel::Sender<()>,
}

fn read_gate() -> ReadGate {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = sync_channel::channel();
    let gate = Mutex::new((Some(entered_tx), release_rx));
    let hook = Arc::new(move |cancel, deadline| {
        let mut gate = gate.lock().unwrap();
        if let Some(entered) = gate.0.take() {
            entered.send((cancel, deadline)).ok().unwrap();
            gate.1.recv_timeout(LIMIT).unwrap();
        }
    });
    ReadGate {
        hook,
        entered,
        release,
    }
}

fn fixture() -> Fixture {
    let fixture = Fixture::new(5);
    let original = fs::read_to_string(&fixture.config).unwrap();
    fs::write(
        &fixture.config,
        original.replace(
            "result_text = true",
            "result_text = true\nartifact_metadata = true",
        ),
    )
    .unwrap();
    fs::write(fixture.root.join("alpha/data.txt"), "synthetic data").unwrap();
    fixture
}

#[tokio::test]
async fn cancel_during_pre_scan_prevents_executor_dispatch() {
    let fixture = fixture();
    let ReadGate {
        hook,
        entered,
        release,
    } = read_gate();
    let (service, mut runs) = fixture
        .service(TestHooks {
            before_scan_read: Some(hook),
            ..TestHooks::default()
        })
        .await;
    let id = submit(&service.client, "alpha").await;
    let (cancellation, _) = timeout(LIMIT, entered).await.unwrap().unwrap();
    let acknowledgement = service
        .client
        .request(Request::Cancel(id.clone()))
        .await
        .unwrap();
    assert_eq!(acknowledgement["status"], "cancelling");
    assert!(cancellation.is_cancelled());
    release.send(()).unwrap();
    status(&service.client, &id, "cancelled").await;
    assert!(matches!(
        runs.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(
        fixture.read(&id),
        ("cancelled".into(), None, Some("USER_CANCELLED".into()))
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn pre_scan_deadline_prevents_executor_dispatch_while_manager_is_busy() {
    let fixture = fixture();
    let ReadGate {
        hook,
        entered,
        release,
    } = read_gate();
    let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
    let (manager_entered, manager_waiting) = oneshot::channel();
    let (manager_release, manager_release_rx) = sync_channel::channel();
    let mut manager_entered = Some(manager_entered);
    let (service, mut runs) = fixture
        .service(TestHooks {
            before_scan_read: Some(hook),
            after_execute: Some(finished_tx),
            before_dispatch: Some(Box::new(move |request| {
                if matches!(request, Request::Health)
                    && let Some(entered) = manager_entered.take()
                {
                    entered.send(()).unwrap();
                    manager_release_rx.recv_timeout(LIMIT).unwrap();
                }
            })),
            ..TestHooks::default()
        })
        .await;
    let Request::Submit(mut request) = submit_request("alpha", None) else {
        unreachable!()
    };
    request.timeout_seconds = Some(2);
    let accepted = service
        .client
        .request(Request::Submit(request))
        .await
        .unwrap();
    let id = accepted["job_id"].as_str().unwrap();
    let (cancellation, deadline) = timeout(LIMIT, entered).await.unwrap().unwrap();
    let client = service.client.clone();
    let health = tokio::spawn(async move { client.request(Request::Health).await });
    timeout(LIMIT, manager_waiting).await.unwrap().unwrap();
    sleep_until(deadline).await;
    assert!(!cancellation.is_cancelled());
    release.send(()).unwrap();
    assert_eq!(
        timeout(LIMIT, finished_rx.recv()).await.unwrap(),
        Some(ExecutionState::TimedOut)
    );
    assert!(matches!(
        runs.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    manager_release.send(()).unwrap();
    health.await.unwrap().unwrap();
    let saved = status(&service.client, id, "timed_out").await;
    assert_eq!(saved["failure_code"], "EXECUTION_TIMEOUT");
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

async fn interrupt_confirmed_post_scan(cause: Stop) {
    let fixture = fixture();
    let ReadGate {
        hook,
        entered,
        release,
    } = read_gate();
    let root = fixture.root.join("alpha");
    fs::write(root.join("removed.txt"), "before execution").unwrap();
    let (service, mut runs) = fixture
        .service(TestHooks {
            after_scan_read: Some(hook),
            ..TestHooks::default()
        })
        .await;
    let id = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    let executor_cancellation = run.cancellation.clone();
    fs::remove_file(root.join("removed.txt")).unwrap();
    let mut confirmed = report(ExecutionState::Completed);
    confirmed.diagnostics.process.stop_method = StopMethod::Terminated;
    confirmed.diagnostics.process.exit_code = Some(0);
    assert!(run.finish.send(confirmed).is_ok());
    let (collection_cancellation, _) = timeout(LIMIT, entered).await.unwrap().unwrap();
    match cause {
        Stop::Cancelled => {
            let response = service
                .client
                .request(Request::Cancel(id.clone()))
                .await
                .unwrap();
            assert_eq!(response["status"], "running");
            timeout(LIMIT, collection_cancellation.cancelled())
                .await
                .unwrap();
            assert!(!executor_cancellation.is_cancelled());
            release.send(()).unwrap();
            status(&service.client, &id, "completed").await;
            shutdown(service, Stop::ServerStopped).await.unwrap();
        }
        Stop::ServerStopped => {
            let stopping = tokio::spawn(shutdown(service, cause));
            timeout(LIMIT, collection_cancellation.cancelled())
                .await
                .unwrap();
            assert!(!executor_cancellation.is_cancelled());
            release.send(()).unwrap();
            stopping.await.unwrap().unwrap();
        }
        _ => unreachable!(),
    }
    assert_eq!(fixture.read(&id), ("completed".into(), None, None));
    assert_eq!(
        fixture.count("SELECT count(*) FROM job_transitions WHERE state='cancelling'"),
        0
    );
    assert_eq!(fixture.count("SELECT count(*) FROM workspace_blocks"), 0);
    let saved: String = fixture
        .db()
        .query_row(
            "SELECT execution_report FROM jobs WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["executor_state"], "Completed");
    assert_eq!(saved["diagnostics"]["process"]["cleanup"], "Confirmed");
    assert_eq!(saved["diagnostics"]["process"]["stop_method"], "Terminated");
    assert_eq!(saved["diagnostics"]["process"]["exit_code"], 0);

    let (reopened, _runs) = fixture.service(TestHooks::default()).await;
    let result = reopened
        .client
        .request(Request::Result(id.clone()))
        .await
        .unwrap();
    assert_eq!(result["final_response"], "confirmed result");
    let artifacts = reopened
        .client
        .request(Request::Artifacts(ArtifactPage {
            job_id: id,
            cursor: None,
            limit: 20,
        }))
        .await
        .unwrap();
    assert_eq!(artifacts["collection"], "unavailable");
    assert_eq!(artifacts["items"], json!([]));
    shutdown(reopened, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn cancel_post_scan_preserves_executor_result_and_cleanup() {
    interrupt_confirmed_post_scan(Stop::Cancelled).await;
}

#[tokio::test]
async fn shutdown_post_scan_preserves_executor_result_and_cleanup() {
    interrupt_confirmed_post_scan(Stop::ServerStopped).await;
}

fn collection_gate(
    target: CollectionCheckpoint,
) -> (
    CollectionHook,
    oneshot::Receiver<()>,
    sync_channel::Sender<()>,
) {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = sync_channel::channel();
    let gate = Mutex::new((Some(entered_tx), release_rx));
    let hook = Arc::new(move |checkpoint| {
        if checkpoint == target {
            let mut gate = gate.lock().unwrap();
            if let Some(entered) = gate.0.take() {
                entered.send(()).unwrap();
                gate.1.recv_timeout(LIMIT).unwrap();
            }
        }
    });
    (hook, entered, release)
}

fn completed_with_reap() -> ExecutionReport {
    let mut confirmed = report(ExecutionState::Completed);
    confirmed.diagnostics.process.stop_method = StopMethod::Terminated;
    confirmed.diagnostics.process.exit_code = Some(0);
    confirmed
}

async fn check_handoff_after_restart(
    fixture: &Fixture,
    id: &str,
    reason: Option<&str>,
    keep_artifacts: bool,
) {
    let (service, _runs) = fixture.service(TestHooks::default()).await;
    let result = service
        .client
        .request(Request::Result(id.into()))
        .await
        .unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["final_response"], "confirmed result");
    assert_eq!(
        fixture.read(id),
        ("completed".into(), None, reason.map(str::to_owned))
    );

    let saved: String = fixture
        .db()
        .query_row(
            "SELECT execution_report FROM jobs WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["executor_state"], "Completed");
    assert_eq!(saved["diagnostics"]["process"]["cleanup"], "Confirmed");
    assert_eq!(saved["diagnostics"]["process"]["stop_method"], "Terminated");
    assert_eq!(saved["diagnostics"]["process"]["exit_code"], 0);
    assert_eq!(fixture.count("SELECT count(*) FROM workspace_blocks"), 0);
    assert_eq!(
        fixture.count("SELECT count(*) FROM job_transitions WHERE state='cancelling'"),
        i64::from(reason.is_some())
    );

    let artifacts = service
        .client
        .request(Request::Artifacts(ArtifactPage {
            job_id: id.into(),
            cursor: None,
            limit: 20,
        }))
        .await
        .unwrap();
    shutdown(service, Stop::ServerStopped).await.unwrap();
    if keep_artifacts {
        assert_eq!(artifacts["collection"], "complete");
        let items = artifacts["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["path"], "data.txt");
        assert_eq!(items[0]["change"], "deleted");
    } else {
        assert_eq!(artifacts["collection"], "unavailable");
        assert_eq!(artifacts["items"], json!([]));
        assert_eq!(
            fixture.count("SELECT count(*) FROM artifact_collections"),
            0
        );
        assert_eq!(fixture.count("SELECT count(*) FROM artifact_payloads"), 0);
    }
}

async fn submit_with_executor_deadline(client: &Client) -> String {
    let Request::Submit(mut request) = submit_request("alpha", None) else {
        unreachable!()
    };
    request.timeout_seconds = Some(2);
    timeout(LIMIT, client.request(Request::Submit(request)))
        .await
        .unwrap()
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .into()
}

async fn cancel_before_collection(deadline_first: bool) {
    let fixture = fixture();
    let (hook, entered, release) = collection_gate(CollectionCheckpoint::BeforeScan);
    let (service, mut runs) = fixture
        .service(TestHooks {
            collection_checkpoint: Some(hook),
            ..TestHooks::default()
        })
        .await;
    let (id, reason) = if deadline_first {
        (
            submit_with_executor_deadline(&service.client).await,
            "EXECUTION_TIMEOUT",
        )
    } else {
        (submit(&service.client, "alpha").await, "USER_CANCELLED")
    };
    let run = running(&mut runs).await;
    if deadline_first {
        timeout(LIMIT, run.cancellation.cancelled()).await.unwrap();
    }
    fs::remove_file(fixture.root.join("alpha/data.txt")).unwrap();
    assert!(run.finish.send(completed_with_reap()).is_ok());
    // The Executor has returned; collection has yet to register its token.
    timeout(LIMIT, entered).await.unwrap().unwrap();
    let response = service
        .client
        .request(Request::Cancel(id.clone()))
        .await
        .unwrap();
    assert_eq!(response["status"], "cancelling");
    release.send(()).unwrap();

    status(&service.client, &id, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
    check_handoff_after_restart(&fixture, &id, Some(reason), false).await;
}

#[tokio::test]
async fn r35_01_carries_user_cancel_from_before_collection() {
    cancel_before_collection(false).await;
}

#[tokio::test]
async fn r35_01_carries_user_cancel_before_collection_after_deadline() {
    cancel_before_collection(true).await;
}

#[tokio::test]
async fn r35_01_user_cancel_while_collecting_keeps_initial_deadline() {
    let fixture = fixture();
    fs::write(fixture.root.join("alpha/removed.txt"), "synthetic data").unwrap();
    let ReadGate {
        hook,
        entered,
        release,
    } = read_gate();
    let (service, mut runs) = fixture
        .service(TestHooks {
            after_scan_read: Some(hook),
            ..TestHooks::default()
        })
        .await;
    let id = submit_with_executor_deadline(&service.client).await;
    let run = running(&mut runs).await;
    timeout(LIMIT, run.cancellation.cancelled()).await.unwrap();
    fs::remove_file(fixture.root.join("alpha/removed.txt")).unwrap();
    assert!(run.finish.send(completed_with_reap()).is_ok());

    let (collection, _) = timeout(LIMIT, entered).await.unwrap().unwrap();
    assert!(
        !collection.is_cancelled(),
        "execution deadline must not cancel collection"
    );
    let response = service
        .client
        .request(Request::Cancel(id.clone()))
        .await
        .unwrap();
    assert_eq!(response["status"], "cancelling");
    let cancelled_while_gated = collection.is_cancelled();
    release.send(()).unwrap();

    status(&service.client, &id, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
    check_handoff_after_restart(&fixture, &id, Some("EXECUTION_TIMEOUT"), false).await;
    assert!(cancelled_while_gated);
}

#[tokio::test]
async fn r35_01_cancel_after_scan_before_finalization_discards_candidate() {
    let fixture = fixture();
    let (hook, entered, release) = collection_gate(CollectionCheckpoint::CandidateReady);
    let (service, mut runs) = fixture
        .service(TestHooks {
            collection_checkpoint: Some(hook),
            ..TestHooks::default()
        })
        .await;
    let id = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    let executor = run.cancellation.clone();
    fs::remove_file(fixture.root.join("alpha/data.txt")).unwrap();
    assert!(run.finish.send(completed_with_reap()).is_ok());

    timeout(LIMIT, entered).await.unwrap().unwrap();
    let response = service
        .client
        .request(Request::Cancel(id.clone()))
        .await
        .unwrap();
    assert_eq!(response["status"], "running");
    assert!(!executor.is_cancelled());
    release.send(()).unwrap();

    status(&service.client, &id, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
    check_handoff_after_restart(&fixture, &id, None, false).await;
}

#[tokio::test]
async fn r35_01_shutdown_after_finalization_preserves_candidate() {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

    let fixture = fixture();
    let (hook, entered, release) = collection_gate(CollectionCheckpoint::BeforeCommit);
    let (service, mut runs) = fixture
        .service(TestHooks {
            collection_checkpoint: Some(hook),
            ..TestHooks::default()
        })
        .await;
    let id = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    fs::remove_file(fixture.root.join("alpha/data.txt")).unwrap();
    assert!(run.finish.send(completed_with_reap()).is_ok());

    timeout(LIMIT, entered).await.unwrap().unwrap();
    // The first poll delivers shutdown synchronously to the shared control
    // while the manager is gated after finalization and before SQLite writes.
    let mut stopping = Box::pin(service.shutdown(Stop::ServerStopped));
    poll_fn(|context| {
        assert!(stopping.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    release.send(()).unwrap();
    timeout(LIMIT, stopping).await.unwrap().unwrap();
    check_handoff_after_restart(&fixture, &id, None, true).await;
}
