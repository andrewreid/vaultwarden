//! Shared scheduling and claims on the admitted PostgreSQL writer.

use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, TimeDelta, TimeZone, Utc};
use diesel::{
    OptionalExtension, QueryableByName, RunQueryDsl,
    connection::SimpleConnection,
    pg::{PgConnection, sql_state},
    result::QueryResult,
    sql_query,
    sql_types::{Array, BigInt, Bool, Double, Integer, Nullable, Text, Timestamptz},
};
use job_scheduler_ng::Schedule;
use rocket::http::Status;
use uuid::Uuid;

use super::{
    Claim, Job, JobStore, JobStoreError, Lease, Run, ScheduledJob,
    lease::{LeaseTimes, MAX_ATTEMPT, TIMES},
};
use crate::{
    Error,
    db::{
        DbConnInner, DbPool,
        bootstrap::{self, Incompatible, MigrationError, Turns},
    },
    provider::{Capability, INSTANCE_ID},
};

#[cfg(test)]
use diesel::Connection;
#[cfg(test)]
mod tests;

struct Migration {
    version: &'static str,
    sql: &'static str,
}

/// In the order in which they are applied. A migration that was released stays as it is.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: "20270102120000",
        sql: include_str!("../../migrations/job-store-postgresql/2027-01-02-120000_persist_job_runs/up.sql"),
    },
    Migration {
        version: "20270102180000",
        sql: include_str!("../../migrations/job-store-postgresql/2027-01-02-180000_lease_job_runs/up.sql"),
    },
    Migration {
        version: "20270103120000",
        sql: include_str!("../../migrations/job-store-postgresql/2027-01-03-120000_bound_job_attempts/up.sql"),
    },
];

const MAX_GENERATIONS: i64 = 3;

/// Apply only after core migrations and only for a selected PostgreSQL job store.
/// A separate version table keeps standalone and older core migration readers independent.
pub(crate) fn migrate(conn: &mut DbConnInner) -> Result<(), MigrationError> {
    migrate_to(conn, MIGRATIONS)
}

/// Applies what is missing of a list in one transaction, so either all of it is stored or nothing. A build refuses a
/// database that has a version which its own list doesn't, whether that is from a newer build or another one.
fn migrate_to(conn: &mut DbConnInner, migrations: &[Migration]) -> Result<(), MigrationError> {
    let mut turns = Turns::new(bootstrap::MIGRATION_WAIT, Incompatible::Refuse);
    bootstrap::exclusively(conn, &mut turns, |conn| {
        #[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
        let DbConnInner::Postgresql(conn) = conn else {
            return Err(MigrationError::Failed("PostgreSQL jobs require PostgreSQL".to_owned()));
        };
        let step = |conn: &mut PgConnection| -> Result<(), MigrationError> {
            #[derive(QueryableByName)]
            struct Version {
                #[diesel(sql_type = Text)]
                version: String,
            }
            let failed = |_| MigrationError::Failed("PostgreSQL job schema migration failed".to_owned());
            conn.batch_execute("CREATE TABLE IF NOT EXISTS job_store_migrations (version TEXT PRIMARY KEY)")
                .map_err(failed)?;
            let applied: Vec<_> = sql_query("SELECT version FROM job_store_migrations ORDER BY version")
                .load::<Version>(conn)
                .map_err(failed)?
                .into_iter()
                .map(|row| row.version)
                .collect();
            let unknown: Vec<_> =
                applied.iter().filter(|version| !migrations.iter().any(|m| m.version == *version)).cloned().collect();
            if !unknown.is_empty() {
                return Err(MigrationError::Unknown(unknown));
            }
            for migration in migrations.iter().filter(|m| !applied.iter().any(|version| version == m.version)) {
                conn.batch_execute(migration.sql).map_err(failed)?;
                sql_query("INSERT INTO job_store_migrations (version) VALUES ($1)")
                    .bind::<Text, _>(migration.version)
                    .execute(conn)
                    .map_err(failed)?;
            }
            Ok(())
        };
        step(conn)
    })
}

/// PostgreSQL ends a transaction in which nothing happens for this long. Nothing in those of a job waits for anything else
/// than the database, so its worker hangs or is gone. This is for the locks that the transaction has besides that on its
/// run, which `take_over` sees to. It ends with the transaction.
const IDLE_LIMIT: &str = "SET LOCAL idle_in_transaction_session_timeout = '10s'";

/// The transactions of the store itself are short, and wait for a lock on one row. So none of them keeps a run or the
/// cursor of a job for longer than these.
const LIMITS: &str = "SET LOCAL idle_in_transaction_session_timeout = '10s'; SET LOCAL lock_timeout = '10s'";

/// Marks the transaction of a handler with its run, by an advisory lock that ends with it. Its class is the OID of the table,
/// as the schemas of a database can each have one, and each of them counts its runs on its own.
const MARK: &str = ", pg_advisory_xact_lock_shared('job_runs'::regclass::oid::integer, id) AS mark";

#[derive(Clone)]
pub(crate) struct PostgresJobStore {
    pool: DbPool,
    owner: Uuid,
    times: LeaseTimes,
}

impl PostgresJobStore {
    pub(crate) const CAPABILITIES: &'static [Capability] =
        &[Capability::Durable, Capability::Shared, Capability::Conditional, Capability::Fenced];

    pub(super) fn new(pool: DbPool) -> Self {
        Self {
            pool,
            owner: *INSTANCE_ID,
            times: TIMES,
        }
    }

    async fn claim_due(&self, job: Job, schedule: &Schedule) -> Result<Option<Claim>, JobStoreError> {
        let (owner, length) = (self.owner, self.times.length);
        let (inserted, taken) = self
            .transaction(|conn| {
                let cursor = sql_query(
                    "SELECT evaluated_through, clock_timestamp() AS observed_at
                   FROM job_schedule_cursors WHERE job = $1 FOR UPDATE SKIP LOCKED",
                )
                .bind::<Text, _>(job.key())
                .get_result::<Cursor>(conn)
                .optional()?;
                let Some(cursor) = cursor else {
                    // On the first poll, establish a starting time. A locked cursor or another
                    // process initializing it is also a no-op.
                    sql_query(
                        "INSERT INTO job_schedule_cursors (job, evaluated_through)
                     VALUES ($1, clock_timestamp()) ON CONFLICT (job) DO NOTHING",
                    )
                    .bind::<Text, _>(job.key())
                    .execute(conn)?;
                    return Ok((None, None));
                };
                if let Some(expired) = first_expired(conn, job, &[], true)? {
                    let taken = replace_expired(conn, job, expired, owner, length)?;
                    return Ok((None, taken));
                }
                if sql_query("SELECT 1 FROM job_runs WHERE job = $1 AND partition IS NULL AND outcome IS NULL")
                    .bind::<Text, _>(job.key())
                    .execute(conn)?
                    != 0
                {
                    return Ok((None, None));
                }
                let Some(occurrence) = due(schedule, &cursor) else {
                    return Ok((None, None));
                };
                let claim = insert_claim(
                    conn,
                    Run {
                        job,
                        occurrence,
                        partition: None,
                    },
                    owner,
                    length,
                )?;
                // Even if the occurrence was already recorded, the cursor can move past it.
                sql_query("UPDATE job_schedule_cursors SET evaluated_through = $2 WHERE job = $1")
                    .bind::<Text, _>(job.key())
                    .bind::<Timestamptz, _>(cursor.observed_at)
                    .execute(conn)?;
                Ok((claim, None))
            })
            .await?;
        Ok(inserted.or_else(|| taken.and_then(|taken| taken.claim(job))))
    }

    async fn finish(&self, claim: Claim, outcome: &'static str) -> Result<(), JobStoreError> {
        self.update_held(&claim, |conn, job, occurrence, partition| {
            sql_query(
                "UPDATE job_runs SET outcome = $4, finished_at = clock_timestamp()
                  WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3",
            )
            .bind::<Text, _>(job)
            .bind::<Timestamptz, _>(occurrence)
            .bind::<Nullable<Text>, _>(partition)
            .bind::<Text, _>(outcome)
            .execute(conn)
        })
        .await
    }

    /// Writes to the run of a claim, in the transaction that first makes sure that it is still held
    async fn update_held(
        &self,
        claim: &Claim,
        write: impl FnOnce(&mut PgConnection, &str, DateTime<Utc>, Option<&str>) -> QueryResult<usize> + Send,
    ) -> Result<(), JobStoreError> {
        let (owner, run) = (self.owner, &claim.run);
        let held = self
            .transaction(move |conn| {
                if !lock_held(conn, run, owner, claim.generation, "FOR NO KEY UPDATE", "")? {
                    return Ok(false);
                }
                write(conn, run.job.key(), run.occurrence, run.partition.as_deref()).map(|rows| rows == 1)
            })
            .await?;
        if held {
            Ok(())
        } else {
            Err(JobStoreError::Stale)
        }
    }

    async fn transaction<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut PgConnection) -> QueryResult<T> + Send,
    ) -> Result<T, JobStoreError> {
        let conn = self.pool.get().await.map_err(|_| JobStoreError::Unavailable)?;
        conn.run(move |conn| {
            // Admission will require a PostgreSQL pool. Refuse a mismatched pool even if called
            // directly and never fall back to the local store.
            #[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
            let DbConnInner::Postgresql(conn) = conn else {
                return Err(JobStoreError::Unavailable);
            };
            let mut reached_commit = false;
            conn.build_transaction()
                .read_committed()
                .run(|conn| {
                    conn.batch_execute(LIMITS)?;
                    let value = operation(conn)?;
                    reached_commit = true;
                    Ok::<_, diesel::result::Error>(value)
                })
                .map_err(|error| {
                    if reached_commit {
                        JobStoreError::Ambiguous
                    } else {
                        classify(error)
                    }
                })
        })
        .await
    }
}

impl JobStore for PostgresJobStore {
    fn capabilities(&self) -> &'static [Capability] {
        Self::CAPABILITIES
    }

    fn poll(
        &self,
        scheduled: &mut ScheduledJob,
        _now: impl FnOnce() -> DateTime<Utc>,
    ) -> Option<impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send + 'static> {
        let store = self.clone();
        let job = scheduled.job;
        let schedule = std::sync::Arc::clone(&scheduled.schedule);
        Some(async move { store.claim_due(job, &schedule).await })
    }

    async fn claim(&self, run: Run) -> Result<Option<Claim>, JobStoreError> {
        let (owner, length) = (self.owner, self.times.length);
        self.transaction(move |conn| insert_claim(conn, run, owner, length)).await
    }

    fn lease(&self, claim: &Claim, requested: Instant) -> Option<Lease> {
        Some(Lease::new(claim, self.owner, self.times, requested))
    }

    async fn renew(&self, claim: &Claim) -> Result<(), JobStoreError> {
        let length = self.times.length.as_secs_f64();
        self.update_held(claim, |conn, job, occurrence, partition| {
            sql_query(
                "UPDATE job_runs SET lease_expires_at = LEAST(
                    clock_timestamp() + make_interval(secs => $4), claimed_at + make_interval(secs => $5))
                  WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3",
            )
            .bind::<Text, _>(job)
            .bind::<Timestamptz, _>(occurrence)
            .bind::<Nullable<Text>, _>(partition)
            .bind::<Double, _>(length)
            .bind::<Double, _>(MAX_ATTEMPT.as_secs_f64())
            .execute(conn)
        })
        .await
    }

    async fn complete(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.finish(claim, "completed").await
    }

    async fn fail(&self, claim: Claim) -> Result<(), JobStoreError> {
        if claim.generation >= MAX_GENERATIONS {
            return self.finish(claim, "failed").await;
        }
        let delay = if claim.generation == 1 {
            15.0
        } else {
            30.0
        };
        self.update_held(&claim, |conn, job, occurrence, partition| {
            sql_query(
                "UPDATE job_runs SET retry_at = clock_timestamp() + make_interval(secs => $4)
                  WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3",
            )
            .bind::<Text, _>(job)
            .bind::<Timestamptz, _>(occurrence)
            .bind::<Nullable<Text>, _>(partition)
            .bind::<Double, _>(delay)
            .execute(conn)
        })
        .await
    }

    /// Takes the run that expired first, and ends what still works on it. So an earlier holder can't keep a run for longer
    /// than its claim lasts, whatever state it is in, and runs that expire later don't come first. If one can't be taken, the
    /// next one is, as it would otherwise be in the way of all the others.
    #[cfg(test)]
    async fn recover(&self, job: Job) -> Result<Option<Claim>, JobStoreError> {
        let (owner, length) = (self.owner, self.times.length);
        let (taken, failed) = self
            .transaction(move |conn| {
                let (mut tried, mut failed) = (Vec::new(), None);
                while let Some(expired) = first_expired(conn, job, &tried, false)? {
                    let taken = conn.transaction(|conn| replace_expired(conn, job, expired, owner, length));
                    match taken {
                        Ok(taken) => return Ok((taken, None)),
                        Err(error) => {
                            let error = classify(error);
                            warn!("Could not take over scheduled job {job:?} of {}: {error:?}", expired.occurrence);
                            tried.push(expired.id);
                            failed.get_or_insert(error);
                        }
                    }
                }
                Ok((None, failed))
            })
            .await?;
        if let Some(error) = failed {
            return Err(error);
        }
        Ok(taken.and_then(|taken| taken.claim(job)))
    }
}

/// The transaction was rolled back. This says whether that can pass on its own.
fn classify(error: diesel::result::Error) -> JobStoreError {
    if let diesel::result::Error::DatabaseError(_, info) = &error
        && info.sqlstate() == Some(sql_state::INSUFFICIENT_PRIVILEGE)
    {
        return JobStoreError::NotPermitted;
    }
    if Error::auth_storage(error).get_code() == Status::ServiceUnavailable.code {
        JobStoreError::Unavailable
    } else {
        JobStoreError::Failed
    }
}

/// Lets a transaction of a handler write, if its claim is the current one and hasn't expired. The claim then can't be
/// taken over before the transaction ends, so that what it writes is stored under this claim or not at all. The lock is
/// one that doesn't get in the way of a renewal in the meantime. The transaction is marked, for `end_handlers` to find it.
pub(crate) fn hold(conn: &mut DbConnInner, lease: &Lease) -> QueryResult<bool> {
    #[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
    let DbConnInner::Postgresql(conn) = conn else {
        return Ok(false);
    };
    conn.batch_execute(IDLE_LIMIT)?;
    lock_held(conn, lease.run(), lease.owner(), lease.generation(), "FOR KEY SHARE", MARK)
}

/// Before a connection of a handler goes back to the pool, where a request can get it. `end_handlers` may have found a
/// transaction that has ended since, and close the session only now. It has the run locked meanwhile, and this waits for
/// that lock. So the session is closed by the time that this returns, or it won't be.
pub(crate) fn let_go(conn: &mut DbConnInner, lease: &Lease) {
    #[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
    let DbConnInner::Postgresql(conn) = conn else {
        return;
    };
    let run = lease.run();
    let waited = sql_query(
        "SELECT 1 FROM job_runs WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3 FOR SHARE",
    )
    .bind::<Text, _>(run.job.key())
    .bind::<Timestamptz, _>(run.occurrence)
    .bind::<Nullable<Text>, _>(&run.partition)
    .execute(conn);
    if waited.is_err() {
        // Most likely it is closed already. If not, such as after a timeout that the operator has set, it still can be. So
        // this does it now, and the pool drops it.
        drop(sql_query("SELECT pg_catalog.pg_terminate_backend(pg_backend_pid())").execute(conn));
    }
}

/// Locks the run of a claim, and tells whether this claim is the current one. The lock can take a while, so the clock is
/// read after it, outside of the query that gets it. This is what makes a claim valid, for whatever it is used.
fn lock_held(
    conn: &mut PgConnection,
    run: &Run,
    owner: Uuid,
    generation: i64,
    lock: &str,
    mark: &str,
) -> QueryResult<bool> {
    #[derive(QueryableByName)]
    struct Held {
        #[diesel(sql_type = Bool)]
        held: bool,
    }
    let held = sql_query(format!(
        "WITH claim AS MATERIALIZED (
             SELECT id, lease_expires_at FROM job_runs
              WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3
                AND owner = $4::uuid AND generation = $5 AND outcome IS NULL AND retry_at IS NULL {lock})
         SELECT lease_expires_at > clock_timestamp() AS held{mark} FROM claim"
    ))
    .bind::<Text, _>(run.job.key())
    .bind::<Timestamptz, _>(run.occurrence)
    .bind::<Nullable<Text>, _>(&run.partition)
    .bind::<Text, _>(owner.to_string())
    .bind::<BigInt, _>(generation)
    .get_result::<Held>(conn)
    .optional()?;
    Ok(held.is_some_and(|row| row.held))
}

#[derive(Clone, Copy, QueryableByName)]
struct Expired {
    #[diesel(sql_type = Integer)]
    id: i32,
    #[cfg_attr(not(test), allow(dead_code, reason = "used in recovery fixture diagnostics"))]
    #[diesel(sql_type = Timestamptz)]
    occurrence: DateTime<Utc>,
    #[diesel(sql_type = Bool)]
    was_released: bool,
}

/// Locks the run of this job that is the first to have expired, but for those that were tried. This doesn't wait for
/// handlers, but for a renewal that is under way, and keeps any other out. So if the claim has expired once this has the
/// lock, it has for good.
fn first_expired(
    conn: &mut PgConnection,
    job: Job,
    tried: &[i32],
    unpartitioned: bool,
) -> QueryResult<Option<Expired>> {
    sql_query(
        "SELECT id, occurrence, retry_at IS NOT NULL AS was_released FROM job_runs
          WHERE job = $1 AND outcome IS NULL AND COALESCE(retry_at, lease_expires_at) <= clock_timestamp()
            AND id <> ALL($2) AND (NOT $3 OR partition IS NULL)
          ORDER BY COALESCE(retry_at, lease_expires_at) LIMIT 1 FOR NO KEY UPDATE",
    )
    .bind::<Text, _>(job.key())
    .bind::<Array<Integer>, _>(tried)
    .bind::<Bool, _>(unpartitioned)
    .get_result(conn)
    .optional()
}

/// Has PostgreSQL close the sessions in which a handler still has a transaction open for this run. That rolls them back,
/// whether they run a statement, wait for a lock or for a worker that is gone.
///
/// The run has to be locked by `first_expired`, in a statement before this one. `pg_locks` isn't a part of the snapshot, and
/// could be out of date if it was read before the lock. The marks end with their transactions, so nothing else is ever found.
///
/// A transaction can still end between being found and being closed. Its session then waits in `let_go` for this lock.
fn end_handlers(conn: &mut PgConnection, job: Job, id: i32) -> QueryResult<()> {
    let ended = sql_query(
        "SELECT pg_terminate_backend(pid) FROM pg_locks
          WHERE locktype = 'advisory' AND classid = 'job_runs'::regclass::oid AND objid = $1::oid AND objsubid = 2
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .bind::<Integer, _>(id)
    .execute(conn)?;
    if ended > 0 {
        warn!("Ended {ended} database session(s) of scheduled job {job:?}, whose claim has expired");
    }
    Ok(())
}

/// Claims a run that `first_expired` has locked. This waits for a stronger lock, so no transaction of an earlier holder is
/// open once it has it.
fn replace_expired(
    conn: &mut PgConnection,
    job: Job,
    expired: Expired,
    owner: Uuid,
    length: Duration,
) -> QueryResult<Option<Taken>> {
    if !expired.was_released {
        end_handlers(conn, job, expired.id)?;
    }
    sql_query(
        "WITH expired AS MATERIALIZED (
             SELECT id, owner, generation >= $4 AS exhausted FROM job_runs
              WHERE id = $1 AND outcome IS NULL AND COALESCE(retry_at, lease_expires_at) <= clock_timestamp()
              FOR UPDATE)
         UPDATE job_runs AS run
            SET owner = CASE WHEN expired.exhausted THEN run.owner ELSE $2::uuid END,
                generation = CASE WHEN expired.exhausted THEN run.generation ELSE run.generation + 1 END,
                claimed_at = CASE WHEN expired.exhausted THEN run.claimed_at ELSE clock_timestamp() END,
                lease_expires_at = CASE WHEN expired.exhausted THEN run.lease_expires_at
                                        ELSE clock_timestamp() + make_interval(secs => $3) END,
                retry_at = NULL,
                outcome = CASE WHEN expired.exhausted THEN 'failed' END,
                finished_at = CASE WHEN expired.exhausted THEN clock_timestamp() END
           FROM expired
          WHERE run.id = expired.id
         RETURNING run.occurrence, run.partition, run.generation, expired.owner::text AS previous_owner,
                   expired.exhausted",
    )
    .bind::<Integer, _>(expired.id)
    .bind::<Text, _>(owner.to_string())
    .bind::<Double, _>(length.as_secs_f64())
    .bind::<BigInt, _>(MAX_GENERATIONS)
    .get_result(conn)
    .optional()
}

#[derive(QueryableByName)]
struct Taken {
    #[diesel(sql_type = Timestamptz)]
    occurrence: DateTime<Utc>,
    #[diesel(sql_type = Nullable<Text>)]
    partition: Option<String>,
    #[diesel(sql_type = BigInt)]
    generation: i64,
    #[diesel(sql_type = Text)]
    previous_owner: String,
    #[diesel(sql_type = Bool)]
    exhausted: bool,
}

impl Taken {
    fn claim(self, job: Job) -> Option<Claim> {
        if self.exhausted {
            warn!("Scheduled job {job:?} of {} exhausted its attempts", self.occurrence);
            return None;
        }
        info!(
            "Taking over scheduled job {job:?} of {} from process {} as generation {}",
            self.occurrence, self.previous_owner, self.generation
        );
        Some(Claim {
            run: Run {
                job,
                occurrence: self.occurrence,
                partition: self.partition,
            },
            generation: self.generation,
        })
    }
}

#[derive(QueryableByName)]
struct Cursor {
    #[diesel(sql_type = Timestamptz)]
    evaluated_through: DateTime<Utc>,
    #[diesel(sql_type = Timestamptz)]
    observed_at: DateTime<Utc>,
}

fn due(schedule: &Schedule, cursor: &Cursor) -> Option<DateTime<Utc>> {
    let now = cursor.observed_at;
    if now <= cursor.evaluated_through {
        return None;
    }
    // Reverse iteration is exclusive. Include the instant at which the writer observed the job.
    let cutoff = now.checked_add_signed(TimeDelta::nanoseconds(1))?;
    let in_year = schedule.after(&cutoff).next_back().filter(|occurrence| occurrence.year() == now.year());
    let latest = in_year.or_else(|| {
        if cursor.evaluated_through.year() == now.year() {
            return None;
        }
        // cron's reverse search can apply the starting month's bound to an earlier year.
        // Search from the year boundary to give earlier years their full month range.
        let year_start = Utc.with_ymd_and_hms(now.year(), 1, 1, 0, 0, 0).single()?;
        schedule.after(&year_start).next_back()
    })?;
    (latest > cursor.evaluated_through).then_some(latest)
}

#[derive(QueryableByName)]
struct Generation {
    #[diesel(sql_type = BigInt)]
    generation: i64,
}

fn insert_claim(conn: &mut PgConnection, run: Run, owner: Uuid, length: Duration) -> QueryResult<Option<Claim>> {
    let inserted = sql_query(
        "INSERT INTO job_runs (job, occurrence, partition, owner, lease_expires_at)
         VALUES ($1, $2, $3, $4::uuid, clock_timestamp() + make_interval(secs => $5))
         ON CONFLICT DO NOTHING
         RETURNING generation",
    )
    .bind::<Text, _>(run.job.key())
    .bind::<Timestamptz, _>(run.occurrence)
    .bind::<Nullable<Text>, _>(&run.partition)
    .bind::<Text, _>(owner.to_string())
    .bind::<Double, _>(length.as_secs_f64())
    .get_result::<Generation>(conn)
    .optional()?;
    Ok(inserted.map(|inserted| Claim {
        run,
        generation: inserted.generation,
    }))
}

impl Job {
    /// Stable database identities. Rust variant or configuration names can change independently.
    fn key(self) -> &'static str {
        match self {
            Self::PurgeSends => "purge-sends",
            Self::PurgeTrashedCiphers => "purge-trashed-ciphers",
            Self::SendIncomplete2faNotifications => "send-incomplete-2fa-notifications",
            Self::EmergencyRequestTimeout => "emergency-request-timeout",
            Self::EmergencyNotificationReminder => "emergency-notification-reminder",
            Self::PurgeAuthRequests => "purge-auth-requests",
            Self::PurgeDuoContexts => "purge-duo-contexts",
            Self::EventCleanup => "event-cleanup",
            Self::PurgeIncompleteSsoAuth => "purge-incomplete-sso-auth",
            Self::PurgeSendsOtp => "purge-sends-otp",
        }
    }
}
