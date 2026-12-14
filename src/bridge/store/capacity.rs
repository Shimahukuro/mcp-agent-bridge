//! Admission estimates for the pinned SQLite pager and Bridge write shapes.
use super::{Capacity, DbResult, artifact_payload::MAX_METADATA_BYTES};
use crate::bridge::artifacts::MAX_SNAPSHOT_BYTES_PER_JOB;
use rusqlite::{Connection, Error};

const JOB_ROW_BYTES: u64 = 256 * 1024;
const DISK_MARGIN: u64 = 1024 * 1024;
const MAX_BTREE_DEPTH: u64 = 20;
const MAX_JOURNAL_SECTOR: u64 = 64 * 1024;

#[derive(Default)]
pub(super) struct Jobs {
    pub managed: bool,
    pub new: u64,
    pub queued: u64,
    pub running: u64,
    pub cancelling: u64,
    pub artifacts: u64,
    pub session_invalidation: bool,
}

pub(super) struct History {
    jobs: u64,
    transitions: u64,
}

impl History {
    pub(super) fn measure(db: &Connection) -> DbResult<Self> {
        // Each endpoint is an independent indexed rowid lookup. Using a
        // span avoids scanning historical rows, and gaps only raise the bound.
        let bounds = db.query_row(
            "SELECT (SELECT min(seq) FROM jobs), (SELECT max(seq) FROM jobs),
                    (SELECT min(seq) FROM job_transitions),
                    (SELECT max(seq) FROM job_transitions)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        Ok(Self {
            jobs: row_bound(bounds.0, bounds.1)?,
            transitions: row_bound(bounds.2, bounds.3)?,
        })
    }

    fn projected_records(&self, pending: &Jobs) -> u64 {
        let changes = pending
            .new
            .saturating_mul(4)
            .saturating_add(pending.queued.saturating_mul(3))
            .saturating_add(pending.running.saturating_mul(2))
            .saturating_add(pending.cancelling);
        self.jobs
            .saturating_add(pending.new)
            .max(self.transitions.saturating_add(changes))
            .max(1)
    }
}

fn row_bound(first: Option<i64>, last: Option<i64>) -> DbResult<u64> {
    match (first, last) {
        (None, None) => Ok(0),
        (Some(first), Some(last)) if first <= last => Ok(last.abs_diff(first).saturating_add(1)),
        _ => Err(Error::InvalidQuery),
    }
}

pub(super) struct Budget {
    pub logical: u64,
    pub disk: u64,
    #[cfg(test)]
    pub growth: u64,
}

impl Budget {
    pub(super) fn classify(self, limit: u64, warn: u64, free: u64) -> Capacity {
        if self.logical >= limit || free < self.disk {
            Capacity::Full
        } else if self.logical.saturating_mul(100) >= limit.saturating_mul(warn) {
            Capacity::Warning
        } else {
            Capacity::Normal
        }
    }
}

pub(super) fn budget(
    page_size: u64,
    db: u64,
    used: u64,
    limit: u64,
    jobs: &Jobs,
    history: &History,
    text_scale: u64,
) -> Budget {
    // Every tree we mutate holds at most one entry per job or transition.
    // Nonempty leaves and at least two children per interior page bound
    // the number of B-tree levels; sqlite_schema (virtual root) is untouched.
    let leaves = (limit / page_size).min(history.projected_records(jobs));
    let depth = u64::from(u64::BITS - leaves.leading_zeros()).min(MAX_BTREE_DEPTH);
    // balance_nonroot reuses nOld siblings and has at most NB+2=5 outputs.
    // Ordinary parent pages have at least two children. Charge two extra
    // pages for balance_deeper and its exceptional one-child redistribution.
    let per_tree_op = 3 * depth + 2;
    // SQLite supports up to 255 reserved bytes in a page header and at least
    // 480 usable bytes. Each overflow page then uses four bytes for the link.
    let usable = page_size.saturating_sub(255).max(480);
    let overflow = usable - 4;
    let job_row = (JOB_ROW_BYTES * text_scale).div_ceil(overflow);
    // Future row/short-index edits and large job-row rewrites, respectively.
    // The full path includes enqueue, running, one cancelling write, and
    // finish. Per-state charging excludes operations already in "used".
    let future = [
        (jobs.new, 42_u64, 6_u64),
        (jobs.queued, 35, 5),
        (jobs.running, 25, 4),
        (jobs.cancelling, 17, 3),
    ];
    let mut pages = 0_u64;
    for (count, tree_ops, row_writes) in future {
        let per_job = tree_ops * per_tree_op + row_writes * job_row;
        pages = pages.saturating_add(count.saturating_mul(per_job));
    }
    if jobs.managed {
        // One sessions insert and one availability update, including two short
        // unique indexes and the bounded handle payload. Charge even if a
        // running job has already committed its registration.
        let count = jobs
            .new
            .saturating_add(jobs.queued)
            .saturating_add(jobs.running);
        let handle_pages = (super::MAX_MANAGED_HANDLE_BYTES * text_scale).div_ceil(overflow);
        pages = pages.saturating_add(count.saturating_mul(6 * per_tree_op + 2 * handle_pages));
    }
    if jobs.session_invalidation {
        // Updating a session can rewrite its bounded handle and two indexes.
        // The small invalidation record adds its own table and primary index.
        let handle_pages = (super::MAX_MANAGED_HANDLE_BYTES * text_scale).div_ceil(overflow);
        pages = pages.saturating_add(5 * per_tree_op + handle_pages + 1);
    }
    // One collection and one payload insertion, each in a rowid table plus
    // its short job_id index. Long paths and snapshots are payload bytes,
    // not one index insert per artifact.
    let bytes = (MAX_METADATA_BYTES + MAX_SNAPSHOT_BYTES_PER_JOB + 512) as u64;
    let artifact_pages = bytes.div_ceil(overflow) + 4 * per_tree_op;
    pages = pages.saturating_add(jobs.artifacts.saturating_mul(artifact_pages));
    if pages > 0 {
        // Reserve possible pointer-map pages in an auto-vacuum DB and one
        // pending-byte page. No credit is taken for historical freelist pages.
        pages = pages.saturating_add(pages.div_ceil(usable / 5 + 1).saturating_add(2));
    }
    let growth = pages.saturating_mul(page_size);
    let projected_db = db.saturating_add(growth);
    // A rollback journal in DELETE mode can contain original images of
    // historical pages. With cache spill disabled and no attached DB or
    // savepoints, allow a record (page, number, checksum) per projected page
    // and two maximum-size SQLite sectors for header/alignment. The physical
    // check also allows rewriting the projected DB on copy-on-write storage.
    let journal = (projected_db / page_size)
        .saturating_mul(page_size + 8)
        .saturating_add(2 * MAX_JOURNAL_SECTOR);
    Budget {
        logical: used.saturating_add(growth),
        disk: projected_db
            .saturating_add(journal)
            .saturating_add(DISK_MARGIN),
        #[cfg(test)]
        growth,
    }
}
