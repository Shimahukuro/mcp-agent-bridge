use super::{
    config::{Config, open_regular, private_file},
    lock_diagnostics::LockOperation,
    startup::Stage,
    store::{VERSION, lock_database, sidecar},
    types::{utc_now, utc_string},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::io::{self, Read};

const DB_ERROR: &str = "Cannot read or update workspace recovery records";

pub(super) fn confirm(config: &Config, backend: &str, job_id: &str) -> Result<bool, String> {
    let path = &config.storage.database;
    private_file(path).map_err(|_| DB_ERROR)?;
    let _lock = lock_database(path, false, LockOperation::ConfirmRecovery)
        .map_err(super::startup::StartupError::with_guidance)?;
    // Even querying a SQLite database can roll back a hot journal. Limit
    // this command to a clean rollback-mode database; normal startup owns
    // journal recovery and schema migration.
    for suffix in ["-journal", "-wal", "-shm"] {
        match sidecar(path, suffix).symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err("Workspace recovery requires a clean offline database".into()),
        }
    }
    let mut header = [0; 20];
    open_regular(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|_| DB_ERROR)?;
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [1, 1] {
        return Err("Workspace recovery requires a clean offline database".into());
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| DB_ERROR)?;
    db.busy_timeout(std::time::Duration::from_millis(250))
        .map_err(|_| DB_ERROR)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;")
        .map_err(|_| DB_ERROR)?;
    let page_size: i64 = db
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(|_| DB_ERROR)?;
    db.pragma_update(
        None,
        "max_page_count",
        config.storage.max_bytes as i64 / page_size,
    )
    .map_err(|_| DB_ERROR)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB_ERROR)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| DB_ERROR)?;
    if version != VERSION {
        return Err(Stage::DatabaseSchema
            .rejected("unsupported_schema_version")
            .to_string());
    }
    let stored_backend: String = tx
        .query_row(
            "SELECT backend FROM bridge_instance WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .map_err(|_| DB_ERROR)?;
    if backend != stored_backend {
        return Err(Stage::DatabaseSchema
            .rejected("backend_mismatch")
            .to_string());
    }
    let target = tx
        .query_row(
            "SELECT j.workspace_id, j.workspace_path, j.workspace_identity, b.blocked_at
             FROM jobs j JOIN workspace_blocks b ON b.job_id=j.id
             AND b.workspace_id=j.workspace_id AND b.workspace_path=j.workspace_path
             AND b.workspace_identity=j.workspace_identity
             WHERE j.id=?1 AND j.state='interrupted' AND j.failure_code='CLEANUP_UNCONFIRMED'
             AND b.reason='CLEANUP_UNCONFIRMED'",
            [job_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|_| DB_ERROR)?;
    let Some((id, path, identity, blocked_at)) = target else {
        return Ok(false);
    };
    let Some(workspace) = config.workspaces.get(&id) else {
        return Ok(false);
    };
    if workspace.path.to_str() != Some(&path)
        || serde_json::to_string(&workspace.identity()).map_err(|_| DB_ERROR)? != identity
        || !workspace.readable()
    {
        return Ok(false);
    }
    if tx
        .execute(
            "INSERT INTO workspace_recoveries (job_id, blocked_at, recovered_at) VALUES (?1, ?2, ?3)",
            params![job_id, blocked_at, utc_string(utc_now())],
        )
        .map_err(|_| DB_ERROR)?
        != 1
        || tx
            .execute("DELETE FROM workspace_blocks WHERE job_id=?1", [job_id])
            .map_err(|_| DB_ERROR)?
            != 1
    {
        return Err(DB_ERROR.into());
    }
    tx.commit().map_err(|_| DB_ERROR)?;
    Ok(true)
}
