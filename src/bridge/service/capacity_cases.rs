use super::*;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::Write,
    os::fd::{AsRawFd, FromRawFd},
};

const BEFORE: &str = "old__";
const AFTER: &str = "added";

struct WidePaths {
    parents: Vec<(File, CString)>,
    leaf: File,
    prefix: String,
}

impl WidePaths {
    fn new(root: &Path) -> Self {
        let mut parent = File::open(root).unwrap();
        let mut parents = Vec::new();
        let names: Vec<_> = (0..4)
            .map(|index| format!("{index}{}", "a".repeat(249)))
            .collect();
        for name in &names {
            let name = CString::new(name.as_str()).unwrap();
            // SAFETY: fd and the single NUL-terminated component remain valid.
            assert_eq!(
                unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) },
                0
            );
            // SAFETY: same inputs as above and successful openat transfers fd ownership.
            let child = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            assert!(child >= 0, "{}", std::io::Error::last_os_error());
            parents.push((parent, name));
            parent = unsafe { File::from_raw_fd(child) };
        }
        Self {
            parents,
            leaf: parent,
            prefix: names.join("/"),
        }
    }

    fn name(generation: &str, index: usize) -> CString {
        CString::new(format!("{generation}{index:015}")).unwrap()
    }

    fn path(&self, generation: &str, index: usize) -> String {
        format!(
            "{}/{}",
            self.prefix,
            Self::name(generation, index).to_str().unwrap()
        )
    }

    fn write(&self, generation: &str, index: usize, content: &[u8]) {
        let name = Self::name(generation, index);
        // SAFETY: this is the private directory descriptor and one valid component.
        let fd = unsafe {
            libc::openat(
                self.leaf.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: successful openat transfers fd ownership.
        unsafe { File::from_raw_fd(fd) }.write_all(content).unwrap();
    }

    fn remove(&self, generation: &str, index: usize) {
        Self::unlink(&self.leaf, &Self::name(generation, index), 0);
    }

    fn unlink(parent: &File, name: &CStr, flag: i32) {
        // SAFETY: fd and component remain valid. All entries are synthetic.
        let result = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flag) };
        if result != 0 && !std::thread::panicking() {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::NotFound
            );
        }
    }
}

impl Drop for WidePaths {
    fn drop(&mut self) {
        for generation in [BEFORE, AFTER] {
            for index in 0..1000 {
                self.remove(generation, index);
            }
        }
        for (parent, name) in self.parents.iter().rev() {
            Self::unlink(parent, name, libc::AT_REMOVEDIR);
        }
    }
}

fn configured_artifacts(fixture: &Fixture, paths: &[String]) {
    let source = fs::read_to_string(&fixture.config).unwrap();
    let release = if paths.is_empty() {
        "result_text = true\nartifact_metadata = true".to_owned()
    } else {
        format!(
            "result_text = true\nartifact_metadata = true\nartifact_content = true\nartifact_content_paths = {}",
            serde_json::to_string(paths).unwrap()
        )
    };
    fs::write(
        &fixture.config,
        source
            .replace("result_text = true", &release)
            .replace("[storage]", "[storage]\nmax_bytes = 67108864"),
    )
    .unwrap();
}

async fn max_artifacts_in_service(page_size: i64, history: bool) {
    let fixture = Fixture::new(30);
    fixture
        .db()
        .execute_batch(&format!("PRAGMA page_size={page_size}; VACUUM;"))
        .unwrap();
    assert_eq!(
        fixture
            .db()
            .pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))
            .unwrap(),
        page_size
    );
    let workspace = fixture.root.join("alpha");
    let files = WidePaths::new(&workspace);
    let allowed: Vec<_> = (0..32).map(|index| files.path(AFTER, index)).collect();
    assert!(allowed.iter().all(|path| path.len() == 1024));
    configured_artifacts(&fixture, &allowed);
    if history {
        let (service, mut runs) = fixture.service(TestHooks::default()).await;
        let previous = submit(&service.client, "alpha").await;
        let history_run = running(&mut runs).await;
        fs::write(workspace.join("history.txt"), "synthetic").unwrap();
        history_run
            .finish
            .send(report(ExecutionState::Completed))
            .ok()
            .unwrap();
        status(&service.client, &previous, "completed").await;
        shutdown(service, Stop::ServerStopped).await.unwrap();
        fs::remove_file(workspace.join("history.txt")).unwrap();
    }

    for index in 0..1000 {
        files.write(BEFORE, index, b"removed");
    }
    let (service, mut runs) = fixture.service(TestHooks::default()).await;
    let job = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    let queued = submit(&service.client, "beta").await;
    let second_queued = submit(&service.client, "beta").await;
    assert_eq!(fixture.read(&queued).0, "queued");
    assert_eq!(fixture.read(&second_queued).0, "queued");
    let before = fixture
        .db()
        .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))
        .unwrap();
    let snapshot = vec![b'x'; 64 * 1024];
    for index in 0..1000 {
        files.remove(BEFORE, index);
        let content: &[u8] = if index < 32 { &snapshot } else { b"metadata" };
        files.write(AFTER, index, content);
    }
    assert!(run.finish.send(report(ExecutionState::Completed)).is_ok());
    status(&service.client, &job, "completed").await;
    let (stored_length, stored_body, additions, removals, max_path): (i64, i64, i64, i64, i64) =
        fixture
            .db()
            .query_row(
                "SELECT length(CAST(p.metadata AS BLOB)), length(p.snapshots),
                    count(*) FILTER (WHERE json_extract(a.value,'$.change')='added'),
                    count(*) FILTER (WHERE json_extract(a.value,'$.change')='deleted'),
                    max(length(CAST(json_extract(a.value,'$.path') AS BLOB)))
             FROM artifact_payloads AS p, json_each(p.metadata) AS a WHERE p.job_id=?1",
                [&job],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
    assert_eq!(
        (stored_body, additions, removals, max_path),
        (2 * 1024 * 1024, 1000, 1000, 1024)
    );
    let after = fixture
        .db()
        .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))
        .unwrap();
    eprintln!(
        "R34 service page_size={page_size} history={history} DB growth={} metadata={stored_length} snapshots={stored_body}",
        (after - before) * page_size
    );

    let summary = service
        .client
        .request(Request::Artifacts(ArtifactPage {
            job_id: job.clone(),
            cursor: None,
            limit: 1,
        }))
        .await
        .unwrap();
    assert_eq!(summary["collection"], "complete");
    assert_eq!(summary["items"][0]["path"], allowed[0]);
    assert!(summary["next_cursor"].is_string());
    let artifact_id = summary["items"][0]["artifact_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let content = service
        .client
        .request(Request::ArtifactContent(ArtifactRef {
            job_id: job,
            artifact_id,
        }))
        .await
        .unwrap();
    assert_eq!(content["text"].as_str().unwrap().as_bytes(), snapshot);
    for queued in [queued, second_queued] {
        assert!(
            running(&mut runs)
                .await
                .finish
                .send(report(ExecutionState::Completed))
                .is_ok()
        );
        status(&service.client, &queued, "completed").await;
    }
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[tokio::test]
async fn maximum_artifact_collection_is_admitted_and_commits_on_multiple_page_sizes() {
    for (size, history) in [(1024, false), (4096, true), (8192, false)] {
        max_artifacts_in_service(size, history).await;
    }
}

#[tokio::test]
async fn capacity_refusal_and_artifact_write_fault_remain_fail_closed() {
    let fixture = Fixture::new(5);
    configured_artifacts(&fixture, &[]);
    let log = fixture.root.join("data/logs/capacity-limit");
    File::create(&log)
        .unwrap()
        .set_len(63 * 1024 * 1024)
        .unwrap();
    let (service, mut runs) = fixture
        .service(TestHooks {
            fail_finish_ioerr: true,
            ..TestHooks::default()
        })
        .await;
    assert_eq!(
        service.client.request(submit_request("alpha", None)).await,
        Err(ApiError::StorageUnavailable)
    );
    assert_eq!(fixture.count("SELECT count(*) FROM jobs"), 0);
    assert!(runs.try_recv().is_err());
    fs::remove_file(log).unwrap();
    let job = submit(&service.client, "alpha").await;
    let run = running(&mut runs).await;
    fs::write(fixture.root.join("alpha/artifact"), "synthetic").unwrap();
    assert!(run.finish.send(report(ExecutionState::Completed)).is_ok());
    timeout(LIMIT, service.exited.cancelled()).await.unwrap();
    assert!(shutdown(service, Stop::ServerStopped).await.is_err());
    assert_eq!(fixture.read(&job).0, "running");
    assert_eq!(
        fixture.count("SELECT count(*) FROM artifact_collections"),
        0
    );
    assert_eq!(fixture.count("SELECT count(*) FROM artifact_payloads"), 0);
    let (service, _runs) = fixture.service(TestHooks::default()).await;
    assert_eq!(fixture.read(&job).0, "interrupted");
    assert_eq!(fixture.count("SELECT count(*) FROM workspace_blocks"), 1);
    assert_eq!(
        service.client.request(submit_request("alpha", None)).await,
        Err(ApiError::IsolationUnavailable)
    );
    shutdown(service, Stop::ServerStopped).await.unwrap();
}

#[test]
fn migration_preserves_legacy_artifact_ids_and_snapshots() {
    let fixture = Fixture::new(5);
    let mut config = Config::load(&fixture.config).unwrap();
    config.storage.database = fixture.root.join("data/legacy-artifacts.db");
    {
        let db = Connection::open(&config.storage.database).unwrap();
        fs::set_permissions(&config.storage.database, fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(include_str!("../schema.sql")).unwrap();
        db.execute_batch(include_str!("../schema-v2-to-v3.sql"))
            .unwrap();
        db.execute_batch(
            "PRAGMA user_version=3;
             INSERT INTO bridge_instance VALUES (1,'mock',zeroblob(32));
             INSERT INTO jobs (id,workspace_id,workspace_path,workspace_identity,profile,scope,
                 state,created_at,finished_at,queue_deadline_ms,timeout_seconds)
                 VALUES ('old','alpha','/synthetic','{}','read-only','{}','completed',
                 '2026-11-29T00:00:00.000Z','2026-11-29T00:00:00.000Z',0,1);
             INSERT INTO artifact_collections VALUES ('old','complete');
             INSERT INTO artifacts (id,job_id,path,change,size,mtime,sha256,content)
                 VALUES ('original-id','old','original.txt','added',7,
                 '2026-11-29T00:00:00.000Z','original-sha','fixture');",
        )
        .unwrap();
    }
    let store = Store::open(&config.storage, "mock").unwrap();
    assert_eq!(
        store.collection("old").unwrap().as_deref(),
        Some("complete")
    );
    let legacy = store.artifacts("old", 0, 1).unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].1["artifact_id"], "original-id");
    let saved = store
        .artifact_content("old", "original-id")
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            saved.path.as_str(),
            saved.sha256.as_str(),
            saved.text.as_str()
        ),
        ("original.txt", "original-sha", "fixture")
    );
    let db = Connection::open(&config.storage.database).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        6
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM artifact_payloads", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}
