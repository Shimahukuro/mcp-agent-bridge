use super::{ArtifactCollection, ArtifactContent, DbResult, Job};
use crate::bridge::artifacts::{
    MAX_FILE_BYTES, MAX_FILES, MAX_PATH_BYTES, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_BYTES_PER_JOB,
};
use rusqlite::{Connection, Error, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) const MAX_CHANGES: usize = 2 * MAX_FILES;
pub(super) const MAX_METADATA_BYTES: usize = 2 + MAX_CHANGES * (2 * MAX_PATH_BYTES + 512);

#[derive(Serialize, Deserialize)]
struct StoredArtifact {
    id: String,
    path: String,
    change: String,
    size: Option<u64>,
    mtime: Option<String>,
    sha256: Option<String>,
    snapshot: Option<(usize, usize)>,
}

impl StoredArtifact {
    fn metadata(&self) -> Value {
        json!({
            "artifact_id": self.id,
            "path": self.path,
            "change": self.change,
            "size_bytes": self.size,
            "mtime": self.mtime,
            "sha256": self.sha256,
        })
    }
}

pub(super) fn save(
    tx: &Transaction<'_>,
    job: &Job,
    collection: &ArtifactCollection,
) -> DbResult<()> {
    let (metadata, snapshots) = encode(collection)?;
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
    tx.execute(
        "INSERT INTO artifact_payloads (job_id, metadata, snapshots) VALUES (?1, ?2, ?3)",
        params![job.id, metadata, snapshots],
    )?;
    Ok(())
}

fn encode(collection: &ArtifactCollection) -> DbResult<(Vec<u8>, Vec<u8>)> {
    if collection.changes.len() > MAX_CHANGES {
        return Err(Error::InvalidQuery);
    }
    let mut entries = Vec::with_capacity(collection.changes.len());
    let mut ids = HashSet::with_capacity(collection.changes.len());
    let mut snapshots = Vec::new();
    let mut previous = "";
    for change in &collection.changes {
        let path = change.path.as_str();
        if path <= previous
            || path.len() > MAX_PATH_BYTES
            || path.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(Error::InvalidQuery);
        }
        previous = path;
        let id = Uuid::new_v4().to_string();
        if !ids.insert(id.clone()) {
            return Err(Error::InvalidQuery);
        }
        let (size, mtime, sha256, snapshot) = match (&change.record, change.kind) {
            (None, "deleted") => (None, None, None, None),
            (Some(record), "added" | "modified") => {
                if record.size > MAX_FILE_BYTES
                    || record.modified_at.len() > 64
                    || record.sha256.len() != 64
                    || !record.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(Error::InvalidQuery);
                }
                let snapshot = if let Some(content) = &record.content {
                    if content.len() > MAX_SNAPSHOT_BYTES
                        || snapshots.len() + content.len() > MAX_SNAPSHOT_BYTES_PER_JOB
                    {
                        return Err(Error::InvalidQuery);
                    }
                    let start = snapshots.len();
                    snapshots.extend_from_slice(content.as_bytes());
                    Some((start, content.len()))
                } else {
                    None
                };
                (
                    Some(record.size),
                    Some(record.modified_at.clone()),
                    Some(record.sha256.clone()),
                    snapshot,
                )
            }
            _ => return Err(Error::InvalidQuery),
        };
        entries.push(StoredArtifact {
            id,
            path: path.to_owned(),
            change: change.kind.to_owned(),
            size,
            mtime,
            sha256,
            snapshot,
        });
    }
    let metadata = serde_json::to_vec(&entries).map_err(|_| Error::InvalidQuery)?;
    if metadata.len() > MAX_METADATA_BYTES {
        return Err(Error::InvalidQuery);
    }
    Ok((metadata, snapshots))
}

fn metadata(db: &Connection, job_id: &str) -> DbResult<Option<Vec<StoredArtifact>>> {
    let json: Option<Option<Vec<u8>>> = db
        .query_row(
            "SELECT CASE WHEN length(metadata)<=?2 THEN metadata END
             FROM artifact_payloads WHERE job_id=?1",
            params![job_id, MAX_METADATA_BYTES as i64],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| {
        let entries: Vec<StoredArtifact> =
            serde_json::from_slice(&json.ok_or(Error::InvalidQuery)?)
                .map_err(|_| Error::InvalidQuery)?;
        if entries.len() > MAX_CHANGES {
            return Err(Error::InvalidQuery);
        }
        Ok(entries)
    })
    .transpose()
}

pub(super) fn page(
    db: &Connection,
    job_id: &str,
    after: i64,
    limit: u32,
) -> DbResult<Option<Vec<(i64, Value)>>> {
    Ok(metadata(db, job_id)?.map(|entries| {
        entries
            .iter()
            .enumerate()
            .skip(usize::try_from(after).unwrap_or(usize::MAX))
            .take(limit as usize + 1)
            .map(|(index, entry)| (index as i64 + 1, entry.metadata()))
            .collect()
    }))
}

pub(super) fn content(
    db: &Connection,
    job_id: &str,
    artifact_id: &str,
) -> DbResult<Option<Option<ArtifactContent>>> {
    let Some(entries) = metadata(db, job_id)? else {
        return Ok(None);
    };
    let Some(entry) = entries.into_iter().find(|entry| entry.id == artifact_id) else {
        return Ok(Some(None));
    };
    let Some(((start, length), sha256)) = entry.snapshot.zip(entry.sha256) else {
        return Ok(Some(None));
    };
    if length > MAX_SNAPSHOT_BYTES
        || start > MAX_SNAPSHOT_BYTES_PER_JOB
        || start + length > MAX_SNAPSHOT_BYTES_PER_JOB
    {
        return Err(Error::InvalidQuery);
    }
    let bytes: Vec<u8> = db.query_row(
        "SELECT substr(snapshots, ?2, ?3) FROM artifact_payloads WHERE job_id=?1",
        params![job_id, (start + 1) as i64, length as i64],
        |row| row.get(0),
    )?;
    if bytes.len() != length {
        return Err(Error::InvalidQuery);
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::InvalidQuery)?;
    Ok(Some(Some(ArtifactContent {
        path: entry.path,
        sha256,
        text,
    })))
}
