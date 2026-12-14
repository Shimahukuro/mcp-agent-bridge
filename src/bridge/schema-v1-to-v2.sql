-- Existing rows must pass the same predicate before installing these guards.
CREATE TRIGGER jobs_digest_insert BEFORE INSERT ON jobs
WHEN NOT ((NEW.request_id IS NULL AND NEW.request_digest IS NULL) OR
          (NEW.request_id IS NOT NULL AND NEW.request_digest IS NOT NULL AND length(NEW.request_digest) = 32))
BEGIN
    SELECT RAISE(ABORT, 'invalid request digest');
END;

CREATE TRIGGER jobs_digest_update BEFORE UPDATE OF request_id, request_digest ON jobs
WHEN NOT ((NEW.request_id IS NULL AND NEW.request_digest IS NULL) OR
          (NEW.request_id IS NOT NULL AND NEW.request_digest IS NOT NULL AND length(NEW.request_digest) = 32))
BEGIN
    SELECT RAISE(ABORT, 'invalid request digest');
END;
