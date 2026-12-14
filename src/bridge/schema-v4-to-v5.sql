CREATE TABLE session_invalidations (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    reason TEXT NOT NULL CHECK (reason = 'manual'),
    invalidated_at TEXT NOT NULL
) STRICT;
