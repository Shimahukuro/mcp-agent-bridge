CREATE TABLE sessions (
    id TEXT PRIMARY KEY REFERENCES jobs(id),
    head_job_id TEXT NOT NULL UNIQUE REFERENCES jobs(id),
    handle TEXT NOT NULL CHECK (json_valid(handle)),
    available INTEGER NOT NULL CHECK (available IN (0, 1))
) STRICT;

ALTER TABLE jobs ADD COLUMN parent_job_id TEXT REFERENCES jobs(id);
ALTER TABLE jobs ADD COLUMN session_id TEXT REFERENCES sessions(id);
CREATE UNIQUE INDEX jobs_session_reservation ON jobs(session_id)
    WHERE session_id IS NOT NULL AND state IN ('queued', 'running', 'cancelling');

CREATE TABLE workspace_recoveries (
    job_id TEXT PRIMARY KEY REFERENCES jobs(id),
    blocked_at TEXT NOT NULL,
    recovered_at TEXT NOT NULL
) STRICT;

CREATE TABLE artifact_collections (
    job_id TEXT PRIMARY KEY REFERENCES jobs(id),
    state TEXT NOT NULL CHECK (state IN ('complete', 'partial'))
) STRICT;

CREATE TABLE artifacts (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    job_id TEXT NOT NULL REFERENCES artifact_collections(job_id),
    path TEXT NOT NULL,
    change TEXT NOT NULL CHECK (change IN ('added', 'modified', 'deleted')),
    size INTEGER,
    mtime TEXT,
    sha256 TEXT,
    content TEXT,
    UNIQUE (job_id, path),
    CHECK (
        (change = 'deleted' AND size IS NULL AND mtime IS NULL AND sha256 IS NULL AND content IS NULL)
        OR
        (change != 'deleted' AND size IS NOT NULL AND mtime IS NOT NULL AND sha256 IS NOT NULL)
    )
) STRICT;

CREATE INDEX artifacts_job_pagination ON artifacts(job_id, seq);
