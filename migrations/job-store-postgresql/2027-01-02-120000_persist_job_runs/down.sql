DROP TABLE job_runs;
DROP TABLE job_schedule_cursors;
DELETE FROM job_store_migrations WHERE version = '20270102120000';
