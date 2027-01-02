-- Drain coordinated workers and pending effects before rollback.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM job_pending_effects) THEN
        RAISE EXCEPTION 'Drain pending job effects before rolling back';
    END IF;
END $$;

DROP TABLE job_pending_effects;
DROP INDEX job_runs_one_open_scan;

UPDATE job_runs SET outcome = 'failed' WHERE outcome = 'superseded';
UPDATE job_runs SET lease_expires_at = retry_at WHERE retry_at IS NOT NULL;
ALTER TABLE job_runs
    DROP CONSTRAINT job_runs_retry_pending,
    DROP CONSTRAINT job_runs_outcome_check,
    DROP COLUMN retry_at,
    ADD CONSTRAINT job_runs_outcome_check CHECK (outcome IN ('completed', 'failed'));

DELETE FROM job_store_migrations WHERE version = '20270103120000';
