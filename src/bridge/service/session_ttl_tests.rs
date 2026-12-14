use super::*;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use time::{SignedDuration, format_description::well_known::Rfc3339};

fn config_idle(fixture: &Fixture, days: &str) {
    let source = fs::read_to_string(&fixture.config).unwrap();
    let (prefix, tail) = source.split_once("\n[codex]").unwrap();
    let cleaned = prefix.split("\n[sessions]").next().unwrap();
    fs::write(
        &fixture.config,
        format!("{cleaned}\n[sessions]\nidle_days = {days}\n\n[codex]{tail}"),
    )
    .unwrap();
}

fn date(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text, &Rfc3339).unwrap()
}

fn date_from_millis(milliseconds: i64) -> UtcDateTime {
    UtcDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000).unwrap()
}

fn clock(now: UtcDateTime) -> (Arc<AtomicI64>, TestHooks) {
    let current = Arc::new(AtomicI64::new(unix_millis(now)));
    let shared = Arc::clone(&current);
    let hooks = TestHooks {
        expiry_clock: Some(Arc::new(move || {
            date_from_millis(shared.load(Ordering::SeqCst))
        })),
        ..TestHooks::default()
    };
    (current, hooks)
}

fn set_time(clock: &AtomicI64, time: UtcDateTime) {
    clock.store(unix_millis(time), Ordering::SeqCst);
}

fn set_head_time(fixture: &Fixture, id: &str) -> UtcDateTime {
    fixture
        .db()
        .execute(
            "UPDATE jobs SET finished_at='2025-06-01T10:11:12.000Z' WHERE id=?1",
            [id],
        )
        .unwrap();
    date("2025-06-02T10:11:12.000Z")
}

fn stored_days(fixture: &Fixture, id: &str) -> Option<u32> {
    fixture
        .db()
        .query_row(
            "SELECT resume_idle_days FROM sessions WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

async fn view(client: &Client, id: &str) -> Value {
    let row = client.request(Request::Status(id.into())).await.unwrap();
    assert_eq!(row["status"], "completed");
    row["resume_eligibility"].clone()
}

fn assert_no_dispatch(fixture: &Fixture) {
    assert!(!turn_requested(fixture).exists());
    assert!(!fixture.root.join("alpha/version_started").exists());
    assert!(!fixture.root.join("alpha/resumed").exists());
}

async fn hold_execution_slot(fixture: &Fixture, client: &Client) -> String {
    fs::write(fixture.root.join("alpha/hold_initialize"), "").unwrap();
    let blocker = submit(client, "alpha").await;
    wait_for(&fixture.root.join("alpha/initialize_waiting")).await;
    blocker
}

#[test]
fn settings_default_and_bounds() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    assert_eq!(
        Config::load(&fixture.config).unwrap().sessions.idle_days,
        None
    );
    config_idle(&fixture, "1");
    assert!(Config::load(&fixture.config).is_err());
    project_version(&fixture);
    assert_eq!(
        Config::load(&fixture.config).unwrap().sessions.idle_days,
        Some(1)
    );
    config_idle(&fixture, "36500");
    assert_eq!(
        Config::load(&fixture.config).unwrap().sessions.idle_days,
        Some(36_500)
    );
    for invalid in ["0", "-1", "36501", "1.5", "\"1\""] {
        config_idle(&fixture, invalid);
        assert!(Config::load(&fixture.config).is_err(), "{invalid}");
    }
}

#[tokio::test]
async fn stored_leap_second_keeps_resume_boundary_and_original_finish_time() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let stored = "2016-12-31T23:59:60.123Z";
    fixture
        .db()
        .execute(
            "UPDATE jobs SET finished_at=?1 WHERE id=?2",
            rusqlite::params![stored, root],
        )
        .unwrap();
    let end = date("2017-01-01T23:59:59.123Z");
    let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    for (offset, expected) in [(-1, "available"), (0, "expired"), (1, "expired")] {
        set_time(&now, end + SignedDuration::milliseconds(offset));
        let status = view(&service.client, &root).await;
        assert_eq!(status["state"], expected);
        assert_eq!(status["expires_at"], "2017-01-01T23:59:59.123Z");
    }
    set_time(&now, end);
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    let after: String = fixture
        .db()
        .query_row("SELECT finished_at FROM jobs WHERE id=?1", [&root], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(after, stored);
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
    assert_no_dispatch(&fixture);
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn boundary_status_is_read_only_and_refusal_persists_across_restart() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let original = session(&fixture, &root);
    let end = set_head_time(&fixture, &root);
    let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    let status = view(&service.client, &root).await;
    assert_eq!(status["state"], "available");
    assert_eq!(status["expires_at"], crate::bridge::types::utc_string(end));
    assert!(status["invalidated_at"].is_null());
    assert_eq!(stored_days(&fixture, &root), Some(1));

    set_time(&now, end);
    let status = view(&service.client, &root).await;
    assert_eq!(status["state"], "expired");
    assert!(status["invalidation_reason"].is_null() && status["invalidated_at"].is_null());
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    assert_eq!(session(&fixture, &root), original);
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    let status = view(&service.client, &root).await;
    assert_eq!(status["invalidation_reason"], "expired");
    assert!(status["invalidated_at"].is_string());
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
    assert_no_dispatch(&fixture);
    shutdown(service, Stop::ServerStopped).await.unwrap();

    config_idle(&fixture, "36500");
    let (now, hooks) = clock(end + SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    assert_eq!(view(&service.client, &root).await, status);
    assert_eq!(stored_days(&fixture, &root), Some(1));
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    let response = service
        .client
        .request(Request::InvalidateSession(root.clone()))
        .await
        .unwrap();
    assert_eq!(response["state"], "expired");
    assert_eq!(response["invalidated_at"], status["invalidated_at"]);

    set_time(&now, end - SignedDuration::milliseconds(1));
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert_eq!(view(&service.client, &root).await, status);
    assert_eq!(
        service
            .client
            .request(Request::InvalidateSession(root.clone()))
            .await
            .unwrap(),
        response
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        1
    );
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
    assert_no_dispatch(&fixture);
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn v5_migration_keeps_existing_sessions_unlimited_and_preserves_manual_records() {
    for invalidated in [false, true] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        let root = start_with_saved_thread(&fixture).await;
        let mut saved = None;
        if invalidated {
            let service = start(&fixture, TestHooks::default()).await;
            saved = Some(
                service
                    .client
                    .request(Request::InvalidateSession(root.clone()))
                    .await
                    .unwrap(),
            );
            shutdown(service, Stop::ServerStopped).await.unwrap();
        }
        let before = session(&fixture, &root);
        let old_job = fixture.read(&root);
        fixture
            .db()
            .execute_batch(
                "ALTER TABLE sessions DROP COLUMN resume_idle_days;
             ALTER TABLE session_invalidations RENAME TO newer;",
            )
            .unwrap();
        fixture
            .db()
            .execute_batch(include_str!("../schema-v4-to-v5.sql"))
            .unwrap();
        fixture
            .db()
            .execute_batch(
                "INSERT INTO session_invalidations SELECT * FROM newer;
             DROP TABLE newer; PRAGMA user_version=5;",
            )
            .unwrap();

        config_idle(&fixture, "1");
        let service = start(&fixture, TestHooks::default()).await;
        assert_eq!(fixture.count("PRAGMA user_version"), 6);
        assert_eq!(session(&fixture, &root), before);
        assert_eq!(fixture.read(&root), old_job);
        assert_eq!(stored_days(&fixture, &root), None);
        assert!(view(&service.client, &root).await["expires_at"].is_null());
        if let Some(recorded) = saved {
            assert_eq!(
                service
                    .client
                    .request(Request::InvalidateSession(root))
                    .await
                    .unwrap(),
                recorded
            );
        } else {
            let child = accept(&service.client, resume(&root, None, None)).await;
            status(&service.client, &child, "completed").await;
            assert!(view(&service.client, &child).await["expires_at"].is_null());
            assert_eq!(stored_days(&fixture, &root), None);
        }
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn only_successful_resume_renews_expiry_and_idempotency_survives_expiration() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let original_end = set_head_time(&fixture, &root);
    config_idle(&fixture, "7");
    let (now, hooks) = clock(original_end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    let key = Uuid::new_v4().to_string();
    assert_eq!(
        view(&service.client, &root).await["expires_at"],
        crate::bridge::types::utc_string(original_end)
    );
    let child = accept(&service.client, resume(&root, Some(&key), None)).await;
    let report = status(&service.client, &child, "completed").await;
    let new_end = date(report["finished_at"].as_str().unwrap()) + SignedDuration::days(1);
    assert_eq!(
        view(&service.client, &child).await["expires_at"],
        crate::bridge::types::utc_string(new_end)
    );
    assert_eq!(stored_days(&fixture, &root), Some(1));
    assert!(view(&service.client, &root).await.is_null());
    set_time(&now, new_end);
    assert_eq!(
        service.client.request(resume(&child, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert_eq!(
        accept(&service.client, resume(&root, Some(&key), None)).await,
        child
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();

    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    fs::write(fixture.root.join("alpha/resume_mode"), "bad_id").unwrap();
    let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    let child = accept(&service.client, resume(&root, None, None)).await;
    status(&service.client, &child, "failed").await;
    set_time(&now, end);
    let state = view(&service.client, &root).await;
    assert_eq!(state["expires_at"], crate::bridge::types::utc_string(end));
    assert_eq!(state["state"], "unavailable");
    assert!(state["invalidated_at"].is_null());
    assert!(!turn_requested(&fixture).exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn waiting_resume_survives_expiration_and_renews_the_next_head() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let (now, hooks) = clock(end - SignedDuration::milliseconds(5));
    let service = start(&fixture, hooks).await;
    let blocker = hold_execution_slot(&fixture, &service.client).await;
    let key = Uuid::new_v4().to_string();
    let child = accept(&service.client, resume(&root, Some(&key), None)).await;
    assert_eq!(fixture.read(&child).0, "queued");
    assert_eq!(view(&service.client, &root).await["state"], "reserved");

    set_time(&now, end);
    let reserved = session(&fixture, &root);
    let before = fixture.read(&child);
    let eligibility = view(&service.client, &root).await;
    assert_eq!(eligibility["state"], "expired");
    assert!(eligibility["invalidation_reason"].is_null());
    assert!(eligibility["invalidated_at"].is_null());
    assert_eq!(session(&fixture, &root), reserved);
    assert_eq!(fixture.read(&child), before);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );

    assert_eq!(fixture.read(&blocker).0, "running");
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert_eq!(
        service
            .client
            .request(Request::InvalidateSession(root.clone()))
            .await,
        Err(ApiError::SessionBusy)
    );
    assert_eq!(session(&fixture, &root), reserved);
    let replay = service
        .client
        .request(resume(&root, Some(&key), None))
        .await
        .unwrap();
    assert_eq!(replay, json!({"job_id": child, "status": "queued"}));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 3);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    assert!(!turn_requested(&fixture).exists());
    assert!(!fixture.root.join("alpha/resumed").exists());

    fs::remove_file(fixture.root.join("alpha/hold_initialize")).unwrap();
    service
        .client
        .request(Request::Cancel(blocker))
        .await
        .unwrap();
    let job = status(&service.client, &child, "completed").await;
    assert!(job["failure_code"].is_null());
    assert!(fixture.root.join("alpha/resumed").exists());
    assert!(turn_requested(&fixture).exists());
    let eligibility = view(&service.client, &child).await;
    let renewed_expiry = date(job["finished_at"].as_str().unwrap()) + SignedDuration::days(1);
    assert_eq!(eligibility["state"], "available");
    assert_eq!(
        eligibility["expires_at"],
        crate::bridge::types::utc_string(renewed_expiry)
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    let next = accept(&service.client, resume(&child, None, None)).await;
    status(&service.client, &next, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn cancelled_waiting_resume_remains_unavailable_at_or_after_expiry() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    hold_execution_slot(&fixture, &service.client).await;
    let child = accept(&service.client, resume(&root, None, None)).await;
    assert_eq!(fixture.read(&child).0, "queued");
    set_time(&now, end);

    let cancelled = service
        .client
        .request(Request::Cancel(child.clone()))
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs WHERE session_id IS NOT NULL AND state IN ('queued', 'running', 'cancelling')"), 0);
    assert_eq!(view(&service.client, &root).await["state"], "expired");
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert!(!turn_requested(&fixture).exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn clock_correction_allows_a_new_request_after_cancel_without_invalidation() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let before_end = end - SignedDuration::milliseconds(1);
    let (now, hooks) = clock(before_end);
    let service = start(&fixture, hooks).await;
    let blocker = hold_execution_slot(&fixture, &service.client).await;
    let request_id = Uuid::new_v4().to_string();
    let child = accept(&service.client, resume(&root, Some(&request_id), None)).await;
    assert_eq!(fixture.read(&child).0, "queued");
    set_time(&now, end);
    let eligibility = view(&service.client, &root).await;
    assert_eq!(eligibility["state"], "expired");
    assert!(eligibility["invalidation_reason"].is_null());
    assert_eq!(
        service
            .client
            .request(Request::Cancel(child.clone()))
            .await
            .unwrap()["status"],
        "cancelled"
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM jobs WHERE session_id IS NOT NULL AND state IN ('queued', 'running', 'cancelling')"),
        0
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );

    set_time(&now, before_end);
    assert_eq!(view(&service.client, &root).await["state"], "available");
    let replay = service
        .client
        .request(resume(&root, Some(&request_id), None))
        .await
        .unwrap();
    assert_eq!(replay, json!({"job_id": child, "status": "cancelled"}));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 3);
    let new_request_id = Uuid::new_v4().to_string();
    let accepted = service
        .client
        .request(resume(&root, Some(&new_request_id), None))
        .await
        .unwrap();
    assert_eq!(accepted["status"], "queued");
    let new_job = accepted["job_id"].as_str().unwrap();
    assert_ne!(new_job, child);
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 4);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );

    fs::remove_file(fixture.root.join("alpha/hold_initialize")).unwrap();
    service
        .client
        .request(Request::Cancel(blocker))
        .await
        .unwrap();
    status(&service.client, new_job, "completed").await;
    assert_eq!(fixture.read(&child).0, "cancelled");
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn startup_interrupts_an_expired_waiting_resume_without_replaying_it() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let (now, mut hooks) = clock(end - SignedDuration::milliseconds(1));
    let db_path = fixture.root.join("data/jobs.db");
    let snapshot_path = db_path.clone();
    let (saved, snapshot) = oneshot::channel();
    let mut saved = Some(saved);
    hooks.after_dispatch = Some(Box::new(move || {
        if let Some(saved) = saved.take() {
            let _ = saved.send(fs::read(&snapshot_path).unwrap());
        }
    }));
    let service = start(&fixture, hooks).await;
    let hold = fixture.root.join("alpha/hold_initialize");
    fs::write(&hold, "").unwrap();
    let key = Uuid::new_v4().to_string();
    let child = accept(&service.client, resume(&root, Some(&key), None)).await;
    let snapshot = timeout(LIMIT, snapshot).await.unwrap().unwrap();
    set_time(&now, end);
    shutdown(service, Stop::ServerStopped).await.unwrap();
    fs::remove_file(hold).unwrap();
    // Restore the committed database before shutdown updated the unfinished job.
    fs::write(&db_path, snapshot).unwrap();
    assert_eq!(fixture.read(&child).0, "queued");

    let (_, hooks) = clock(end);
    let service = start(&fixture, hooks).await;
    let interrupted = status(&service.client, &child, "interrupted").await;
    assert_eq!(interrupted["failure_code"], "SERVER_INTERRUPTED");
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    let replay = service
        .client
        .request(resume(&root, Some(&key), None))
        .await
        .unwrap();
    assert_eq!(replay, json!({"job_id": child, "status": "interrupted"}));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 2);
    assert!(!fixture.root.join("alpha/resumed").exists());
    assert!(!turn_requested(&fixture).exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn final_admission_clock_controls_the_commit_boundary() {
    for accepted in [false, true] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        config_idle(&fixture, "1");
        let root = start_with_saved_thread(&fixture).await;
        let end = set_head_time(&fixture, &root);
        let before_end = end - SignedDuration::milliseconds(1);
        let reads = Arc::new(AtomicUsize::new(0));
        let clock_reads = Arc::clone(&reads);
        let db_path = fixture.root.join("data/jobs.db");
        let hooks = TestHooks {
            expiry_clock: Some(Arc::new(move || {
                match clock_reads.fetch_add(1, Ordering::SeqCst) {
                    0 => before_end,
                    1 => {
                        let probe = Connection::open(&db_path).unwrap();
                        probe.busy_timeout(Duration::ZERO).unwrap();
                        assert!(matches!(
                            probe.execute_batch("BEGIN IMMEDIATE"),
                            Err(rusqlite::Error::SqliteFailure(error, _))
                                if error.code == rusqlite::ErrorCode::DatabaseBusy
                        ));
                        if accepted { before_end } else { end }
                    }
                    _ => end,
                }
            })),
            ..TestHooks::default()
        };
        let service = start(&fixture, hooks).await;
        let original_transitions = fixture.count("SELECT COUNT(*) FROM job_transitions");
        let reply = service.client.request(resume(&root, None, None)).await;
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        if accepted {
            let reply = reply.unwrap();
            assert_eq!(reply["status"], "queued");
            let id = reply["job_id"].as_str().unwrap();
            status(&service.client, id, "completed").await;
            assert!(turn_requested(&fixture).exists());
        } else {
            assert_eq!(reply, Err(ApiError::SessionUnavailable));
            assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
            assert_eq!(
                fixture.count("SELECT COUNT(*) FROM job_transitions"),
                original_transitions
            );
            assert_eq!(view(&service.client, &root).await["state"], "expired");
            assert_no_dispatch(&fixture);
        }
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn expiration_while_admission_commit_is_waiting_allows_the_job() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let before_end = end - SignedDuration::milliseconds(1);
    let (now, mut hooks) = clock(before_end);
    let admission_clock = hooks.expiry_clock.take().unwrap();
    let reads = AtomicUsize::new(0);
    let (sampled, sample) = oneshot::channel();
    let sampled = Mutex::new(Some(sampled));
    hooks.expiry_clock = Some(Arc::new(move || {
        let time = admission_clock();
        if reads.fetch_add(1, Ordering::SeqCst) == 1 {
            sampled.lock().unwrap().take().unwrap().send(time).unwrap();
        }
        time
    }));
    hooks.storage_busy_timeout = Some(LIMIT);
    let service = start(&fixture, hooks).await;
    let blocker = hold_execution_slot(&fixture, &service.client).await;
    let reader = fixture.db();
    reader.execute_batch("BEGIN").unwrap();
    let committed_jobs: i64 = reader
        .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
        .unwrap();

    let client = service.client.clone();
    let parent = root.clone();
    let request = tokio::spawn(async move { client.request(resume(&parent, None, None)).await });
    assert_eq!(timeout(LIMIT, sample).await.unwrap().unwrap(), before_end);
    // With the rollback journal, COMMIT waits for the existing reader and blocks new readers.
    timeout(LIMIT / 2, async {
        loop {
            let probe = fixture.db();
            probe.busy_timeout(Duration::ZERO).unwrap();
            match probe.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get::<_, i64>(0)) {
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::DatabaseBusy =>
                {
                    break;
                }
                Ok(count) => assert_eq!(count, committed_jobs),
                result => panic!("could not observe the commit wait: {result:?}"),
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(!request.is_finished());
    set_time(&now, end);
    reader.execute_batch("COMMIT").unwrap();

    let accepted = timeout(LIMIT, request).await.unwrap().unwrap().unwrap();
    assert_eq!(accepted["status"], "queued");
    let id = accepted["job_id"].as_str().unwrap();
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM jobs"),
        committed_jobs + 1
    );
    let (reserved, initial_state): (String, String) = fixture
        .db()
        .query_row(
            "SELECT j.session_id, t.state FROM jobs j JOIN job_transitions t ON t.job_id=j.id
         WHERE j.id=?1 AND j.state='queued'",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(reserved, root);
    assert_eq!(initial_state, "queued");
    fs::remove_file(fixture.root.join("alpha/hold_initialize")).unwrap();
    service
        .client
        .request(Request::Cancel(blocker))
        .await
        .unwrap();
    status(&service.client, id, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn failed_admission_commit_leaves_no_job_reservation_or_transition() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    fixture
        .db()
        .execute_batch(
            "CREATE TABLE commit_fault (
             job_id TEXT REFERENCES jobs(id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER reject_resume_on_commit AFTER INSERT ON jobs
         WHEN NEW.session_id IS NOT NULL
         BEGIN
             INSERT INTO commit_fault VALUES ('missing-job');
         END;",
        )
        .unwrap();
    let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    let original_session = session(&fixture, &root);
    let transitions = fixture.count("SELECT COUNT(*) FROM job_transitions");
    let key = Uuid::new_v4().to_string();
    assert_eq!(
        service
            .client
            .request(resume(&root, Some(&key), None))
            .await,
        Err(ApiError::StorageUnavailable)
    );
    assert!(shutdown(service, Stop::ServerStopped).await.is_err());
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM job_transitions"),
        transitions
    );
    assert_eq!(fixture.count("SELECT COUNT(*) FROM commit_fault"), 0);
    assert_eq!(session(&fixture, &root), original_session);
    assert_no_dispatch(&fixture);

    fixture
        .db()
        .execute_batch("DROP TRIGGER reject_resume_on_commit;")
        .unwrap();
    let (_, hooks) = clock(date_from_millis(now.load(Ordering::SeqCst)));
    let service = start(&fixture, hooks).await;
    let child = accept(&service.client, resume(&root, Some(&key), None)).await;
    status(&service.client, &child, "completed").await;
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn expiration_after_running_commit_allows_dispatch() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let (now, mut hooks) = clock(end - SignedDuration::milliseconds(1));
    hooks.after_start_commit = Some(Box::new(move || set_time(&now, end)));
    let service = start(&fixture, hooks).await;
    let child = accept(&service.client, resume(&root, None, None)).await;
    let job = status(&service.client, &child, "completed").await;
    assert!(job["failure_code"].is_null());
    assert!(job["started_at"].is_string());
    assert!(turn_requested(&fixture).exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn expiration_during_artifact_preparation_allows_dispatch() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let source = fs::read_to_string(&fixture.config).unwrap();
    fs::write(
        &fixture.config,
        source.replace(
            "[workspaces.alpha.release]",
            "[workspaces.alpha.release]\nartifact_metadata = true",
        ),
    )
    .unwrap();
    let (now, mut hooks) = clock(end - SignedDuration::milliseconds(1));
    let scan_clock = Arc::clone(&now);
    hooks.before_scan_read = Some(Arc::new(move |_, _| set_time(&scan_clock, end)));
    let service = start(&fixture, hooks).await;
    let child = accept(&service.client, resume(&root, None, None)).await;
    let job = status(&service.client, &child, "completed").await;
    assert!(job["failure_code"].is_null());
    assert_eq!(now.load(Ordering::SeqCst), unix_millis(end));
    assert!(turn_requested(&fixture).exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn expiration_does_not_interrupt_the_cli_protocol() {
    for stage in ["initialize", "resume", "before_turn", "working"] {
        let fixture = Fixture::new_for_backend(15, "app-server");
        config_idle(&fixture, "1");
        let root = start_with_saved_thread(&fixture).await;
        let end = set_head_time(&fixture, &root);
        let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
        let workspace = fixture.root.join("alpha");
        let service = if stage == "before_turn" {
            let guard_clock = Arc::clone(&now);
            let resumed = workspace.join("resumed");
            let turn = turn_requested(&fixture);
            start_with_guard(
                &fixture,
                hooks,
                bindings(&fixture),
                stage,
                Arc::new(move |_| {
                    if resumed.exists() {
                        assert!(!turn.exists());
                        set_time(&guard_clock, end);
                    }
                    Ok(())
                }),
            )
            .await
        } else {
            fs::write(workspace.join("ttl_checkpoint"), stage).unwrap();
            start(&fixture, hooks).await
        };
        let child = accept(&service.client, resume(&root, None, None)).await;
        if stage != "before_turn" {
            wait_for(&workspace.join("ttl_waiting")).await;
            assert_eq!(fixture.read(&child).0, "running", "{stage}");
            assert_eq!(
                workspace.join("resumed").exists(),
                stage != "initialize",
                "{stage}"
            );
            assert_eq!(
                turn_requested(&fixture).exists(),
                stage == "working",
                "{stage}"
            );
            set_time(&now, end);
            fs::write(workspace.join("ttl_continue"), "").unwrap();
        }
        let completed = status(&service.client, &child, "completed").await;
        assert_eq!(now.load(Ordering::SeqCst), unix_millis(end), "{stage}");
        assert!(completed["failure_code"].is_null(), "{stage}");
        assert!(turn_requested(&fixture).exists(), "{stage}");
        shutdown(service, Stop::ServerStopped).await.unwrap();
    }
}

#[tokio::test]
async fn capacity_and_failed_expiration_write_never_allow_a_turn() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let (_, hooks) = clock(end);
    let service = start(&fixture, hooks).await;
    let pressure = fixture.root.join("data/logs/capacity-pressure");
    let max = Config::load(&fixture.config).unwrap().storage.max_bytes;
    fs::File::create(&pressure).unwrap().set_len(max).unwrap();
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert!(available(&fixture, &root));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    fs::remove_file(pressure).unwrap();

    fixture.trigger("BEFORE INSERT ON session_invalidations");
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    timeout(LIMIT, service.exited.cancelled()).await.unwrap();
    assert!(shutdown(service, Stop::ServerStopped).await.is_err());
    assert!(available(&fixture, &root));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    assert_no_dispatch(&fixture);
}

#[tokio::test]
async fn manual_invalidation_survives_expiration_and_clock_correction() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let end = set_head_time(&fixture, &root);
    let (now, hooks) = clock(end - SignedDuration::milliseconds(1));
    let service = start(&fixture, hooks).await;
    let before = service
        .client
        .request(Request::InvalidateSession(root.clone()))
        .await
        .unwrap();
    assert_eq!(before["reason"], "manual");
    set_time(&now, end);
    assert_eq!(
        service
            .client
            .request(Request::InvalidateSession(root.clone()))
            .await
            .unwrap(),
        before
    );
    let actual = view(&service.client, &root).await;
    assert_eq!(actual["state"], "invalidated");
    assert_eq!(actual["invalidation_reason"], "manual");
    assert_eq!(actual["invalidated_at"], before["invalidated_at"]);

    set_time(&now, end - SignedDuration::milliseconds(1));
    assert_eq!(
        service.client.request(resume(&root, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert_eq!(view(&service.client, &root).await, actual);
    assert_eq!(
        service
            .client
            .request(Request::InvalidateSession(root.clone()))
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        1
    );
    assert_eq!(fixture.count("SELECT COUNT(*) FROM jobs"), 1);
    assert_no_dispatch(&fixture);
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn corrupt_or_overflowing_finished_at_refuses_resume() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    config_idle(&fixture, "1");
    let root = start_with_saved_thread(&fixture).await;
    let service = start(&fixture, TestHooks::default()).await;
    for bad in [
        "invalid",
        "2025-06-01T10:11:12+00:00",
        "9999-12-31T23:59:59.999Z",
    ] {
        fixture
            .db()
            .execute("UPDATE jobs SET finished_at=?1 WHERE id=?2", [bad, &root])
            .unwrap();
        assert_eq!(
            service.client.request(resume(&root, None, None)).await,
            Err(ApiError::StorageUnavailable),
            "{bad}"
        );
    }
    assert_no_dispatch(&fixture);
    shutdown(service, Stop::ServerStopped).await.unwrap();
}
