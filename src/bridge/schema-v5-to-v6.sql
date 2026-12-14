ALTER TABLE sessions ADD COLUMN resume_idle_days INTEGER
    CHECK (resume_idle_days BETWEEN 1 AND 36500);

ALTER TABLE session_invalidations RENAME TO session_invalidations_v5;
CREATE TABLE session_invalidations (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id),
    reason TEXT NOT NULL CHECK (reason IN ('manual', 'expired')),
    invalidated_at TEXT NOT NULL
) STRICT;
INSERT INTO session_invalidations SELECT session_id, reason, invalidated_at
    FROM session_invalidations_v5;
DROP TABLE session_invalidations_v5;
