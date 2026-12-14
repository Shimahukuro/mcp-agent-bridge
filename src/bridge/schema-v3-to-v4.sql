-- Legacy collections remain in artifacts so their IDs and snapshots retain
-- their existing meaning. New collections write a bounded payload rather
-- than duplicating unbounded-in-count B-tree writes for the relative paths.
CREATE TABLE artifact_payloads (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES artifact_collections(job_id),
    metadata BLOB NOT NULL CHECK (length(metadata) BETWEEN 2 AND 5120002),
    snapshots BLOB NOT NULL CHECK (length(snapshots) <= 2097152)
) STRICT;
