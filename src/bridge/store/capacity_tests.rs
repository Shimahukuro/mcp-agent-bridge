use super::*;
use crate::bridge::artifacts::Record;

fn fixture_collection() -> ArtifactCollection {
    let mut changes = Vec::new();
    for row in 0..2000 {
        let content = (1000..1032).contains(&row).then(|| "x".repeat(64 * 1024));
        let path = format!("{row:04}/{}", "a".repeat(1019));
        changes.push(Change {
            path,
            kind: if row < 1000 { "deleted" } else { "added" },
            record: (row >= 1000).then(|| Record {
                size: content.as_ref().map_or(0, |text| text.len() as u64),
                modified_at: "2026-11-29T00:00:00.000Z".into(),
                sha256: "55".repeat(32),
                content,
            }),
        });
    }
    ArtifactCollection {
        partial: false,
        changes,
    }
}

fn legacy_schema(connection: &Connection, page_size: u64, encoding: &str) {
    connection
        .pragma_update(None, "encoding", encoding)
        .unwrap();
    connection
        .pragma_update(None, "page_size", page_size as i64)
        .unwrap();
    connection
        .execute_batch(include_str!("../schema.sql"))
        .unwrap();
    connection
        .execute_batch(include_str!("../schema-v2-to-v3.sql"))
        .unwrap();
    connection.execute_batch(
        "INSERT INTO jobs (id,workspace_id,workspace_path,workspace_identity,profile,scope,state,
         created_at,queue_deadline_ms,timeout_seconds)
         VALUES ('capacity-baseline','workspace','/synthetic/workspace','{}','read-only','{}',
         'running','2026-11-29T00:00:00.000Z',0,600);"
    ).unwrap();
}

fn in_memory_baseline(page_size: u64, encoding: &str) -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    legacy_schema(&connection, page_size, encoding);
    connection
}

const BASELINE_JOB_ID: &str = "capacity-baseline";

fn baseline_job(connection: &Connection) -> Job {
    connection
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),
            [BASELINE_JOB_ID],
            Job::read,
        )
        .unwrap()
}

fn page_count(connection: &Connection) -> u64 {
    connection
        .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))
        .unwrap() as u64
}

#[test]
fn legacy_artifact_capacity_bundled_sqlite() {
    let collection = fixture_collection();
    eprintln!("R34 SQLite {}", rusqlite::version());
    for size in [1024, 4096, 8192] {
        let mut db = in_memory_baseline(size, "UTF-8");
        let job = baseline_job(&db);
        let before = page_count(&db);
        let tx = db.transaction().unwrap();
        save_artifacts(&tx, &job, &collection).unwrap();
        tx.commit().unwrap();
        let growth = (page_count(&db) - before) * size;
        eprintln!("R34 legacy page_size={size} growth={growth}");
        if size == 4096 {
            assert!(growth > 6_815_744);
        }
    }
    struct SyntheticDb(PathBuf);
    impl Drop for SyntheticDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root =
        SyntheticDb(std::env::temp_dir().join(format!("bridge-r34-{}", uuid::Uuid::new_v4())));
    let mut directory = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory.create(&root.0).unwrap();
    let path = root.0.join("legacy.db");
    drop(open_private(&path, true).unwrap());
    let mut db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")
        .unwrap();
    legacy_schema(&db, 4096, "UTF-8");
    let job = baseline_job(&db);
    let before = page_count(&db);
    let on_disk = fs::metadata(&path).unwrap().len();
    db.pragma_update(None, "max_page_count", (before + 1664) as i64)
        .unwrap();
    let tx = db.transaction().unwrap();
    let failure = save_artifacts(&tx, &job, &collection).unwrap_err();
    assert_eq!(
        failure.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
    drop(tx);
    for table in ["artifacts", "artifact_collections"] {
        let count: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
    assert_eq!(page_count(&db), before);
    assert_eq!(fs::metadata(&path).unwrap().len(), on_disk);
    assert!(!sidecar(&path, "-journal").exists());
    eprintln!(
        "R34 legacy file, DELETE/FULL, 4096 bytes/page, 6.5 MiB cap: SQLITE_FULL, no rows, no growth after rollback"
    );
}

// Retain the v3 write path as the bundled SQLite comparison fixture.

fn save_artifacts(
    tx: &Transaction<'_>,
    job: &Job,
    collection: &ArtifactCollection,
) -> DbResult<()> {
    tx.execute(
        "INSERT INTO artifact_collections VALUES (?1, ?2)",
        params![
            job.id,
            if collection.partial {
                "partial"
            } else {
                "complete"
            }
        ],
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO artifacts (id, job_id, path, change, size, mtime, sha256, content)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for change in &collection.changes {
        let record = change.record.as_ref();
        let size = record
            .map(|record| i64::try_from(record.size))
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        insert.execute(params![
            uuid::Uuid::new_v4().to_string(),
            job.id,
            change.path,
            change.kind,
            size,
            record.map(|record| record.modified_at.as_str()),
            record.map(|record| record.sha256.as_str()),
            record.and_then(|record| record.content.as_deref()),
        ])?;
    }
    Ok(())
}

#[test]
fn compact_payload_fits_page_budget_with_worst_escaping_and_existing_history() {
    for (size, encoding, text_scale) in [
        (512, "UTF-8", 1),
        (1024, "UTF-8", 1),
        (4096, "UTF-8", 1),
        (4096, "UTF-16le", 2),
        (8192, "UTF-8", 1),
        (65_536, "UTF-8", 1),
    ] {
        let mut db = in_memory_baseline(size, encoding);
        db.execute_batch(
            "INSERT INTO jobs (id, workspace_id, workspace_path, workspace_identity, profile,
             scope, state, created_at, finished_at, queue_deadline_ms, timeout_seconds)
             VALUES ('history','workspace','/synthetic/workspace','{}','read-only','{}',
             'completed','2026-11-29T00:00:00.000Z','2026-11-29T00:00:00.000Z',0,600);",
        )
        .unwrap();
        let mut sample = fixture_collection();
        // Quotes require double-width JSON escaping but keep the existing
        // 1024-byte relative-path policy and the scan's ordinal ordering.
        for item in &mut sample.changes {
            item.path = item.path.replace('a', "\"");
        }
        let legacy = db
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id='history'"),
                [],
                Job::read,
            )
            .unwrap();
        let tx = db.transaction().unwrap();
        save_artifacts(&tx, &legacy, &sample).unwrap();
        tx.commit().unwrap();
        db.execute_batch(include_str!("../schema-v3-to-v4.sql"))
            .unwrap();

        let job = baseline_job(&db);
        let before = page_count(&db);
        let logical = before * size;
        let limit = 1024 * 1024 * 1024;
        let pending = capacity::Jobs {
            managed: false,
            new: 1,
            queued: 2,
            running: 1,
            cancelling: 0,
            artifacts: 4,
            ..capacity::Jobs::default()
        };
        let history = capacity::History::measure(&db).unwrap();
        let budget = capacity::budget(
            size, logical, logical, limit, &pending, &history, text_scale,
        );
        let one_running = capacity::budget(
            size,
            logical,
            logical,
            limit,
            &capacity::Jobs {
                running: 1,
                artifacts: 1,
                ..capacity::Jobs::default()
            },
            &history,
            text_scale,
        );
        assert!(budget.growth > one_running.growth);
        assert!(one_running.disk > one_running.growth + logical);
        assert!(matches!(
            capacity::budget(
                size, logical, logical, limit, &pending, &history, text_scale
            )
            .classify(limit, 80, budget.disk - 1),
            Capacity::Full
        ));
        assert!(!matches!(
            capacity::budget(
                size, logical, logical, limit, &pending, &history, text_scale
            )
            .classify(limit, 80, budget.disk),
            Capacity::Full
        ));
        db.pragma_update(
            None,
            "max_page_count",
            (before + one_running.growth / size) as i64,
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        artifact_payload::save(&tx, &job, &sample).unwrap();
        tx.commit().unwrap();
        let growth = (page_count(&db) - before) * size;
        eprintln!(
            "R34 compact escaped and reused page_size={size} encoding={encoding} reserved={} growth={growth} disk_guard={}",
            one_running.growth, one_running.disk
        );
        assert!(growth < one_running.growth);
        assert_eq!(
            artifact_payload::page(&db, BASELINE_JOB_ID, 1999, 2)
                .unwrap()
                .unwrap()[0]
                .0,
            2000
        );
    }
}

#[test]
fn projected_capacity_uses_history_rowid_bounds_and_future_transitions() {
    let db = in_memory_baseline(4096, "UTF-8");
    let limit = 64 * 1024 * 1024;
    let pending = capacity::Jobs {
        new: 1,
        queued: 9,
        running: 1,
        ..capacity::Jobs::default()
    };
    let used = page_count(&db) * 4096;
    let measured = || {
        let history = capacity::History::measure(&db).unwrap();
        capacity::budget(4096, used, used, limit, &pending, &history, 1)
    };
    let empty_transitions = measured();
    assert!(!matches!(
        measured().classify(limit, 80, u64::MAX),
        Capacity::Full
    ));

    db.execute_batch(
        "INSERT INTO job_transitions(seq,job_id,timestamp,state)
         VALUES (-5000,'capacity-baseline','fixture','queued'),
                (5000,'capacity-baseline','fixture','running');",
    )
    .unwrap();
    let sparse = measured();
    assert!(sparse.growth > empty_transitions.growth);

    db.execute_batch(
        "INSERT INTO job_transitions(seq,job_id,timestamp,state)
         VALUES (-9223372036854775808,'capacity-baseline','fixture','cancelling'),
                (9223372036854775807,'capacity-baseline','fixture','interrupted');",
    )
    .unwrap();
    assert!(measured().growth >= sparse.growth);
}

#[test]
fn invalidation_reserves_growth_and_disk_without_crediting_released_capacity() {
    let db = in_memory_baseline(4096, "UTF-8");
    let history = capacity::History::measure(&db).unwrap();
    let used = page_count(&db) * 4096;
    let limit = 64 * 1024 * 1024;
    let budget = |session_invalidation| {
        let pending = capacity::Jobs {
            managed: true,
            queued: 1,
            session_invalidation,
            ..capacity::Jobs::default()
        };
        capacity::budget(4096, used, used, limit, &pending, &history, 1)
    };
    let prior = budget(false);
    let with_invalidation = budget(true);
    assert!(with_invalidation.logical > prior.logical);
    let free = prior.disk;
    assert!(!matches!(prior.classify(limit, 80, free), Capacity::Full));
    assert!(matches!(
        with_invalidation.classify(limit, 80, free),
        Capacity::Full
    ));
}
