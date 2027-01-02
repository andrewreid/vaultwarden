//! Shared scheduling and claims on the admitted PostgreSQL writer.

use chrono::{DateTime, Datelike, TimeDelta, TimeZone, Utc};
use diesel::{
    OptionalExtension, QueryableByName, RunQueryDsl,
    connection::SimpleConnection,
    pg::PgConnection,
    result::QueryResult,
    sql_query,
    sql_types::{BigInt, Nullable, Text, Timestamptz},
};
use job_scheduler_ng::Schedule;
use uuid::Uuid;

use super::{Claim, Job, JobStore, JobStoreError, Run, ScheduledJob};
use crate::{
    db::{
        DbConnInner, DbPool,
        bootstrap::{self, Incompatible, MigrationError, Turns},
    },
    provider::{Capability, INSTANCE_ID},
};

#[cfg(test)]
mod tests;

const MIGRATION_VERSION: &str = "20270102120000";
const MIGRATION_SQL: &str =
    include_str!("../../migrations/job-store-postgresql/2027-01-02-120000_persist_job_runs/up.sql");

/// Apply only after core migrations and only for a selected PostgreSQL job store.
/// A separate version table keeps standalone and older core migration readers independent.
pub(crate) fn migrate(conn: &mut DbConnInner) -> Result<(), MigrationError> {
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
            let versions = sql_query("SELECT version FROM job_store_migrations ORDER BY version")
                .load::<Version>(conn)
                .map_err(failed)?;
            let unknown: Vec<_> =
                versions.iter().filter(|v| v.version != MIGRATION_VERSION).map(|v| v.version.clone()).collect();
            if !unknown.is_empty() {
                return Err(MigrationError::Unknown(unknown));
            }
            if versions.is_empty() {
                conn.batch_execute(MIGRATION_SQL).map_err(failed)?;
                sql_query("INSERT INTO job_store_migrations (version) VALUES ($1)")
                    .bind::<Text, _>(MIGRATION_VERSION)
                    .execute(conn)
                    .map_err(failed)?;
            }
            Ok(())
        };
        step(conn)
    })
}

#[derive(Clone)]
pub(crate) struct PostgresJobStore {
    pool: DbPool,
    owner: Uuid,
}

impl PostgresJobStore {
    pub(crate) const CAPABILITIES: &'static [Capability] =
        &[Capability::Durable, Capability::Shared, Capability::Conditional];

    pub(super) fn new(pool: DbPool) -> Self {
        Self {
            pool,
            owner: *INSTANCE_ID,
        }
    }

    async fn claim_due(&self, job: Job, schedule: &Schedule) -> Result<Option<Claim>, JobStoreError> {
        let owner = self.owner;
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
        let owner = self.owner;
        let changed = self
            .transaction(move |conn| {
                sql_query(
                    "UPDATE job_runs SET outcome = $6, finished_at = clock_timestamp()
                      WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3
                        AND owner = $4::uuid AND generation = $5 AND outcome IS NULL",
                )
                .bind::<Text, _>(claim.run.job.key())
                .bind::<Timestamptz, _>(claim.run.occurrence)
                .bind::<Nullable<Text>, _>(claim.run.partition)
                .bind::<Text, _>(owner.to_string())
                .bind::<BigInt, _>(claim.generation)
                .bind::<Text, _>(outcome)
                .execute(conn)
            })
            .await?;
        if changed == 1 {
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
                    let value = operation(conn)?;
                    reached_commit = true;
                    Ok::<_, diesel::result::Error>(value)
                })
                .map_err(|_| {
                    if reached_commit {
                        JobStoreError::Ambiguous
                    } else {
                        JobStoreError::Unavailable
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
        let owner = self.owner;
        self.transaction(move |conn| insert_claim(conn, run, owner)).await
    }

    async fn renew(&self, claim: &Claim) -> Result<(), JobStoreError> {
        let current = self
            .transaction(|conn| {
                sql_query(
                    "SELECT generation FROM job_runs
                      WHERE job = $1 AND occurrence = $2 AND partition IS NOT DISTINCT FROM $3
                        AND owner = $4::uuid AND generation = $5 AND outcome IS NULL",
                )
                .bind::<Text, _>(claim.run.job.key())
                .bind::<Timestamptz, _>(claim.run.occurrence)
                .bind::<Nullable<Text>, _>(&claim.run.partition)
                .bind::<Text, _>(self.owner.to_string())
                .bind::<BigInt, _>(claim.generation)
                .get_result::<Generation>(conn)
                .optional()
            })
            .await?;
        current.map(|_| ()).ok_or(JobStoreError::Stale)
    }

    async fn complete(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.finish(claim, "completed").await
    }

    async fn fail(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.finish(claim, "failed").await
    }

    fn recover(&self, _job: Job) -> impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send {
        std::future::ready(Ok(None))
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

fn insert_claim(conn: &mut PgConnection, run: Run, owner: Uuid) -> QueryResult<Option<Claim>> {
    let inserted = sql_query(
        "INSERT INTO job_runs (job, occurrence, partition, owner) VALUES ($1, $2, $3, $4::uuid)
         ON CONFLICT (job, occurrence, (partition IS NULL), (COALESCE(partition, ''))) DO NOTHING
         RETURNING generation",
    )
    .bind::<Text, _>(run.job.key())
    .bind::<Timestamptz, _>(run.occurrence)
    .bind::<Nullable<Text>, _>(&run.partition)
    .bind::<Text, _>(owner.to_string())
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
