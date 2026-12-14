CREATE TABLE bridge_instance (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    backend TEXT NOT NULL CHECK (backend IN ('mock', 'app-server')),
    digest_key BLOB NOT NULL CHECK (length(digest_key) = 32)
) STRICT;

CREATE TABLE jobs (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    request_id TEXT UNIQUE,
    request_digest BLOB CHECK (
        (request_id IS NULL AND request_digest IS NULL) OR
        (request_id IS NOT NULL AND request_digest IS NOT NULL AND length(request_digest) = 32)
    ),
    workspace_id TEXT NOT NULL,
    workspace_path TEXT NOT NULL,
    workspace_identity TEXT NOT NULL,
    profile TEXT NOT NULL CHECK (profile IN ('read-only', 'workspace-write')),
    scope TEXT NOT NULL CHECK (json_valid(scope)),
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'running', 'cancelling', 'completed', 'failed',
        'cancelled', 'timed_out', 'interrupted'
    )),
    created_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT,
    queue_deadline_ms INTEGER NOT NULL,
    timeout_seconds INTEGER NOT NULL CHECK (timeout_seconds BETWEEN 1 AND 3600),
    stop_reason TEXT,
    failure_code TEXT,
    prompt TEXT,
    final_response TEXT,
    execution_report TEXT CHECK (execution_report IS NULL OR json_valid(execution_report)),
    CHECK ((state IN ('queued', 'running', 'cancelling')) = (finished_at IS NULL))
) STRICT;

CREATE INDEX jobs_state_fifo ON jobs(state, seq);

CREATE TABLE job_transitions (
    seq INTEGER PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id),
    timestamp TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT
) STRICT;

CREATE INDEX job_transitions_job ON job_transitions(job_id, seq);

CREATE TABLE workspace_blocks (
    job_id TEXT PRIMARY KEY REFERENCES jobs(id),
    workspace_id TEXT NOT NULL,
    workspace_path TEXT NOT NULL,
    workspace_identity TEXT NOT NULL,
    blocked_at TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason = 'CLEANUP_UNCONFIRMED')
) STRICT;
