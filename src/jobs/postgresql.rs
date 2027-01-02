//! Shared scheduling and claims on the admitted PostgreSQL writer.

use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, TimeDelta, TimeZone, Utc};
use diesel::{
    OptionalExtension, QueryableByName, RunQueryDsl,
    connection::SimpleConnection,
    pg::PgConnection,
    result::QueryResult,
    sql_query,
    sql_types::{BigInt, Bool, Double, Integer, Nullable, Text, Timestamptz},
};
use job_scheduler_ng::Schedule;
use rocket::http::Status;
use uuid::Uuid;

use super::{
    Claim, Job, JobStore, JobStoreError, Lease, Run, ScheduledJob,
    lease::{LeaseTimes, Session, TIMES, Transaction},
};
use crate::{
    Error,
    db::{
        DbConnInner, DbPool,
        bootstrap::{self, Incompatible, MigrationError, Turns},
        run_blocking,
    },
    provider::{Capability, INSTANCE_ID},
};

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
];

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

/// A worker that hangs or is gone between two statements keeps its locks, and with them its claim, its job's cursor or
/// both. PostgreSQL then ends its session after this time, which is a part of what a takeover can take. Nothing in these
/// transactions waits for anything else than the database. The same goes for one that waits for the lock of another session
/// while its worker can't end it. Both settings end with the transaction.
const LIMITS: &str = "SET LOCAL idle_in_transaction_session_timeout = '10s'; SET LOCAL lock_timeout = '10s'";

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
        self.transaction(|conn| {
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
                return Ok(None);
            };
            let Some(occurrence) = due(schedule, &cursor) else {
                return Ok(None);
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
            Ok(claim)
        })
        .await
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
                if lock_held(conn, run, owner, claim.generation, "FOR NO KEY UPDATE")?.is_none() {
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

    /// Has PostgreSQL close the sessions of the handler, which rolls back what they have open and lets go of the run. To
    /// cancel their statement wouldn't do, as they can be between two. The pool may be what the handler or its renewals wait
    /// for, so this takes a connection of its own.
    async fn release(&self, lease: &Lease) -> Result<(), JobStoreError> {
        let (pool, lease) = (self.pool.clone(), lease.clone());
        run_blocking(move || {
            let mut conn = None;
            lease.release(|transaction| {
                let conn = match &mut conn {
                    Some(conn) => conn,
                    None => conn.insert(pool.connect_outside().map_err(|_| JobStoreError::Unavailable)?),
                };
                #[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
                let DbConnInner::Postgresql(conn) = conn else {
                    return Err(JobStoreError::Failed);
                };
                // If the transaction has ended, its session may already do something else. The view has the last 32 bits.
                let ended = sql_query(
                    "SELECT pg_terminate_backend(pid) FROM pg_locks
                      WHERE locktype = 'transactionid' AND granted AND pid = $1
                        AND transactionid::text::bigint = $2 & 4294967295",
                )
                .bind::<Integer, _>(transaction.backend)
                .bind::<BigInt, _>(transaction.id)
                .execute(conn)
                .map_err(classify)?;
                if ended > 0 {
                    warn!(
                        "Ended the database session of scheduled job {:?}, which has lost its claim",
                        lease.run().job
                    );
                }
                Ok(())
            })
        })
        .await
    }

    async fn renew(&self, claim: &Claim) -> Result<(), JobStoreError> {
        let length = self.times.length.as_secs_f64();
        self.update_held(claim, |conn, job, occurrence, partition| {
            sql_query(
                "UPDATE job_runs SET lease_expires_at = clock_timestamp() + make_interval(secs => $4)
                  WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3",
            )
            .bind::<Text, _>(job)
            .bind::<Timestamptz, _>(occurrence)
            .bind::<Nullable<Text>, _>(partition)
            .bind::<Double, _>(length)
            .execute(conn)
        })
        .await
    }

    async fn complete(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.finish(claim, "completed").await
    }

    async fn fail(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.finish(claim, "failed").await
    }

    /// Takes over the run whose claim expired first. The lock skips a run that somebody else is taking over, and one
    /// whose holder is in a transaction, which was let in before the claim expired.
    async fn recover(&self, job: Job) -> Result<Option<Claim>, JobStoreError> {
        let (owner, length) = (self.owner.to_string(), self.times.length.as_secs_f64());
        let taken = self
            .transaction(move |conn| {
                sql_query(
                    "WITH expired AS MATERIALIZED (
                         SELECT occurrence, partition, owner FROM job_runs
                          WHERE job = $1 AND outcome IS NULL AND lease_expires_at <= clock_timestamp()
                          ORDER BY lease_expires_at LIMIT 1 FOR UPDATE SKIP LOCKED)
                     UPDATE job_runs AS run
                        SET owner = $2::uuid, generation = run.generation + 1, claimed_at = clock_timestamp(),
                            lease_expires_at = clock_timestamp() + make_interval(secs => $3)
                       FROM expired
                      WHERE run.job = $1 AND run.occurrence = expired.occurrence
                        AND run.partition IS NOT DISTINCT FROM expired.partition
                     RETURNING run.occurrence, run.partition, run.generation, expired.owner::text AS previous_owner",
                )
                .bind::<Text, _>(job.key())
                .bind::<Text, _>(owner)
                .bind::<Double, _>(length)
                .get_result::<Taken>(conn)
                .optional()
            })
            .await?;
        Ok(taken.map(|taken| {
            info!(
                "Taking over scheduled job {job:?} of {} from process {} as generation {}",
                taken.occurrence, taken.previous_owner, taken.generation
            );
            Claim {
                run: Run {
                    job,
                    occurrence: taken.occurrence,
                    partition: taken.partition,
                },
                generation: taken.generation,
            }
        }))
    }
}

/// The transaction was rolled back. This says whether that can pass on its own.
fn classify(error: diesel::result::Error) -> JobStoreError {
    if Error::auth_storage(error).get_code() == Status::ServiceUnavailable.code {
        JobStoreError::Unavailable
    } else {
        JobStoreError::Failed
    }
}

/// Lets a transaction of a handler write, if its claim is the current one and hasn't expired. The claim then can't be
/// taken over before the transaction ends, so that what it writes is stored under this claim or not at all. The lock is
/// one that doesn't get in the way of a renewal in the meantime. `release` ends the transaction if the lease is lost.
pub(crate) fn hold(conn: &mut DbConnInner, session: &Session) -> QueryResult<bool> {
    #[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
    let DbConnInner::Postgresql(conn) = conn else {
        return Ok(false);
    };
    conn.batch_execute(LIMITS)?;
    let lease = session.lease();
    let held = lock_held(conn, lease.run(), lease.owner(), lease.generation(), "FOR KEY SHARE")?;
    Ok(held.is_some_and(|transaction| session.begin(transaction)))
}

/// Locks the run of a claim, and returns the transaction if this claim is the current one. The lock can take a while, so the clock is
/// read after it, outside of the query that gets it. This is what makes a claim valid, for whatever it is used.
fn lock_held(
    conn: &mut PgConnection,
    run: &Run,
    owner: Uuid,
    generation: i64,
    lock: &str,
) -> QueryResult<Option<Transaction>> {
    #[derive(QueryableByName)]
    struct Held {
        #[diesel(sql_type = Bool)]
        held: bool,
        #[diesel(sql_type = Integer)]
        backend: i32,
        #[diesel(sql_type = BigInt)]
        id: i64,
    }
    let held = sql_query(format!(
        "WITH claim AS MATERIALIZED (
             SELECT lease_expires_at FROM job_runs
              WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3
                AND owner = $4::uuid AND generation = $5 AND outcome IS NULL {lock})
         SELECT lease_expires_at > clock_timestamp() AS held, pg_backend_pid() AS backend, txid_current() AS id FROM claim"
    ))
    .bind::<Text, _>(run.job.key())
    .bind::<Timestamptz, _>(run.occurrence)
    .bind::<Nullable<Text>, _>(&run.partition)
    .bind::<Text, _>(owner.to_string())
    .bind::<BigInt, _>(generation)
    .get_result::<Held>(conn)
    .optional()?;
    Ok(held.filter(|row| row.held).map(|row| Transaction {
        backend: row.backend,
        id: row.id,
    }))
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
         ON CONFLICT (job, occurrence, (partition IS NULL), (COALESCE(partition, ''))) DO NOTHING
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
