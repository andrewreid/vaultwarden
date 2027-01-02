ALTER TABLE job_runs
    ADD COLUMN retry_at TIMESTAMPTZ,
    DROP CONSTRAINT job_runs_outcome_check,
    ADD CONSTRAINT job_runs_outcome_check CHECK (outcome IN ('completed', 'failed', 'superseded')),
    ADD CONSTRAINT job_runs_retry_pending CHECK (retry_at IS NULL OR outcome IS NULL);

-- Upgrade with coordinated workers stopped. The newest unfinished scan covers the work of older scans.
WITH ranked AS (
    SELECT id, row_number() OVER (PARTITION BY job ORDER BY occurrence DESC) AS position
    FROM job_runs
    WHERE partition IS NULL AND outcome IS NULL
)
UPDATE job_runs SET outcome = 'superseded', finished_at = clock_timestamp()
FROM ranked WHERE job_runs.id = ranked.id AND ranked.position > 1;

CREATE UNIQUE INDEX job_runs_one_open_scan ON job_runs (job) WHERE partition IS NULL AND outcome IS NULL;

-- The key identifies the deleted file or the exact approved recovery and recipient role.
CREATE TABLE job_pending_effects (
    kind TEXT COLLATE "C" NOT NULL CHECK (kind IN ('send-file', 'attachment-file', 'timeout-grantor', 'timeout-grantee', 'incomplete-2fa', 'emergency-reminder')),
    subject TEXT COLLATE "C" NOT NULL,
    object TEXT COLLATE "C" NOT NULL,
    version TIMESTAMP NOT NULL,
    counterpart TEXT,
    access_type INTEGER,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    first_attempt_at TIMESTAMPTZ,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 3),
    PRIMARY KEY (kind, subject, object, version)
);
