ALTER TABLE job_runs DROP COLUMN id;
DROP INDEX job_runs_current;
ALTER TABLE job_runs DROP CONSTRAINT job_runs_current_lease;
DELETE FROM job_store_migrations WHERE version = '20270102180000';
