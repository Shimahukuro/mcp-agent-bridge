use super::*;

fn invalidate(id: &str) -> Request {
    Request::InvalidateSession(id.into())
}

fn jobs(fixture: &Fixture) -> Vec<String> {
    fixture
        .db()
        .prepare(
            "SELECT json_array(id, state, parent_job_id, session_id, prompt, final_response,
                               execution_report, created_at, started_at, finished_at)
             FROM jobs ORDER BY seq",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn migrates_v4_and_invalidates_only_resume_eligibility_across_restart() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let id = start_with_saved_thread(&fixture).await;
    let original = session(&fixture, &id);
    let v4_jobs = jobs(&fixture);
    // Remove the additive structures to reconstruct this synthetic v4 database.
    fixture
        .db()
        .execute_batch("DROP TABLE session_invalidations; ALTER TABLE sessions DROP COLUMN resume_idle_days; PRAGMA user_version=4;")
        .unwrap();

    let service = start(&fixture, TestHooks::default()).await;
    assert_eq!(fixture.count("PRAGMA user_version"), 6);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    assert_eq!(session(&fixture, &id), original);
    assert_eq!(jobs(&fixture), v4_jobs);
    let key = Uuid::new_v4().to_string();
    let child = accept(&service.client, resume(&id, Some(&key), None)).await;
    status(&service.client, &child, "completed").await;
    assert_eq!(
        service.client.request(invalidate(&child)).await,
        Err(ApiError::NotFound)
    );
    let completed_jobs = jobs(&fixture);
    fs::remove_file(turn_requested(&fixture)).unwrap();
    fs::remove_file(fixture.root.join("alpha/version_started")).unwrap();

    let recorded = service.client.request(invalidate(&id)).await.unwrap();
    assert_eq!(recorded["session_id"], id);
    assert_eq!(recorded["state"], "invalidated");
    assert_eq!(recorded["reason"], "manual");
    assert!(recorded["invalidated_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        service.client.request(invalidate(&id)).await.unwrap(),
        recorded
    );
    assert_eq!(
        session(&fixture, &id),
        (child.clone(), original.1.clone(), false)
    );
    assert_eq!(jobs(&fixture), completed_jobs);
    shutdown(service, Stop::ServerStopped).await.unwrap();

    let service = start(&fixture, TestHooks::default()).await;
    assert_eq!(
        service.client.request(invalidate(&id)).await.unwrap(),
        recorded
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        1
    );
    assert_eq!(
        service.client.request(resume(&child, None, None)).await,
        Err(ApiError::SessionUnavailable)
    );
    // The earlier job remains available to a request replay.
    assert_eq!(
        accept(&service.client, resume(&id, Some(&key), None)).await,
        child
    );
    assert_eq!(jobs(&fixture), completed_jobs);
    assert!(!turn_requested(&fixture).exists());
    assert!(!fixture.root.join("alpha/version_started").exists());
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn rejects_invalidation_while_the_session_has_a_queued_or_running_job() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let id = start_with_saved_thread(&fixture).await;
    let service = start(&fixture, TestHooks::default()).await;
    let hold = fixture.root.join("alpha/hold_initialize");
    fs::write(&hold, "").unwrap();
    fs::write(fixture.root.join("alpha/resume_mode"), "hold").unwrap();
    let running = submit(&service.client, "alpha").await;
    wait_for(&fixture.root.join("alpha/initialize_waiting")).await;
    assert_eq!(
        service.client.request(invalidate(&running)).await,
        Err(ApiError::SessionBusy)
    );
    let child = accept(&service.client, resume(&id, None, None)).await;
    assert_eq!(fixture.read(&child).0, "queued");
    assert_eq!(
        service.client.request(invalidate(&id)).await,
        Err(ApiError::SessionBusy)
    );
    assert!(available(&fixture, &id));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );

    fs::remove_file(hold).unwrap();
    service
        .client
        .request(Request::Cancel(running.clone()))
        .await
        .unwrap();
    status(&service.client, &running, "cancelled").await;
    wait_for(&fixture.root.join("alpha/resumed")).await;
    assert_eq!(fixture.read(&child).0, "running");
    assert_eq!(
        service.client.request(invalidate(&id)).await,
        Err(ApiError::SessionBusy)
    );
    service
        .client
        .request(Request::Cancel(child.clone()))
        .await
        .unwrap();
    status(&service.client, &child, "cancelled").await;
    assert_eq!(
        service.client.request(invalidate(&id)).await,
        Err(ApiError::SessionUnavailable)
    );
    assert!(!available(&fixture, &id));
    assert!(!turn_requested(&fixture).exists());
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn checks_cancelling_reservations_in_the_write_transaction() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let id = start_with_saved_thread(&fixture).await;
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
                    parent_id: &id,
                    session_id: &id,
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
    let running = store.job(&child).unwrap().unwrap();
    store
        .set_state(&running, State::Cancelling, Some("USER_CANCELLED"))
        .unwrap();
    assert!(matches!(
        store
            .invalidate_session(&id, &id, InvalidationReason::Manual, &config.storage, &[])
            .unwrap(),
        Invalidation::Busy
    ));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
}

#[tokio::test]
async fn rejects_invisible_or_replaced_workspace() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let id = start_with_saved_thread(&fixture).await;
    let service = start(&fixture, TestHooks::default()).await;
    let workspace = fixture.root.join("alpha");
    let original = fixture.root.join("old-alpha");
    fs::rename(&workspace, &original).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&workspace)
        .unwrap();
    assert_eq!(
        service.client.request(invalidate(&id)).await,
        Err(ApiError::NotFound)
    );
    fs::remove_dir(&workspace).unwrap();
    fs::rename(original, workspace).unwrap();
    assert!(available(&fixture, &id));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn rolls_back_eligibility_when_invalidation_record_fails() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let id = start_with_saved_thread(&fixture).await;
    let original = session(&fixture, &id);
    fixture.trigger("BEFORE INSERT ON session_invalidations");
    let service = start(&fixture, TestHooks::default()).await;
    assert_eq!(
        service.client.request(invalidate(&id)).await,
        Err(ApiError::StorageUnavailable)
    );
    timeout(LIMIT, service.exited.cancelled()).await.unwrap();
    assert!(shutdown(service, Stop::ServerStopped).await.is_err());
    assert_eq!(session(&fixture, &id), original);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
}

#[tokio::test]
async fn capacity_refusal_does_not_change_the_session_and_replay_needs_no_write() {
    let fixture = Fixture::new_for_backend(15, "app-server");
    let id = start_with_saved_thread(&fixture).await;
    let service = start(&fixture, TestHooks::default()).await;
    let max = Config::load(&fixture.config).unwrap().storage.max_bytes;
    let pressure = fixture.root.join("data/logs/capacity-pressure");
    let fill = || fs::File::create(&pressure).unwrap().set_len(max).unwrap();
    fill();
    assert_eq!(
        service.client.request(invalidate(&id)).await,
        Err(ApiError::StorageUnavailable)
    );
    assert!(available(&fixture, &id));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        0
    );
    fs::remove_file(&pressure).unwrap();

    let recorded = service.client.request(invalidate(&id)).await.unwrap();
    fill();
    assert_eq!(
        service.client.request(invalidate(&id)).await.unwrap(),
        recorded
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_invalidations"),
        1
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();
}
