CREATE TABLE job_schedule_cursors (
    job TEXT COLLATE "C" PRIMARY KEY,
    evaluated_through TIMESTAMPTZ NOT NULL
);

CREATE TABLE job_runs (
    job TEXT COLLATE "C" NOT NULL,
    occurrence TIMESTAMPTZ NOT NULL,
    partition TEXT COLLATE "C",
    owner UUID NOT NULL,
    generation BIGINT NOT NULL DEFAULT 1 CHECK (generation > 0),
    claimed_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    lease_expires_at TIMESTAMPTZ,
    outcome TEXT CHECK (outcome IN ('completed', 'failed')),
    finished_at TIMESTAMPTZ,
    CHECK ((outcome IS NULL) = (finished_at IS NULL))
);

-- A missing partition is distinct from every named partition, including the empty name.
-- This expression index also works before PostgreSQL 15 introduced NULLS NOT DISTINCT.
CREATE UNIQUE INDEX job_runs_identity ON job_runs
    (job, occurrence, (partition IS NULL), (COALESCE(partition, '')));
