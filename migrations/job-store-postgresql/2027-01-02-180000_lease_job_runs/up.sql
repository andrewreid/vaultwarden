-- A claim from before leases has no expiry. Its worker can still be at work, so it gets one lease from now.
UPDATE job_runs SET lease_expires_at = clock_timestamp() + INTERVAL '60 seconds'
    WHERE outcome IS NULL AND lease_expires_at IS NULL;

-- A claim that can't expire could never be taken over.
ALTER TABLE job_runs ADD CONSTRAINT job_runs_current_lease CHECK (outcome IS NOT NULL OR lease_expires_at IS NOT NULL);

-- Finished runs stay, so the few current ones need an index to be found by. It leaves out the expiry, so that a renewal
-- doesn't have to change it.
CREATE INDEX job_runs_current ON job_runs (job) WHERE outcome IS NULL;

-- A short name for a run, as an advisory lock has no room for its identity. See `end_handlers`.
ALTER TABLE job_runs ADD COLUMN id INTEGER GENERATED ALWAYS AS IDENTITY UNIQUE;
