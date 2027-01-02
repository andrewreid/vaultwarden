//! The scheduled jobs: when they run, and the store that says which process gets to run them.
//! See docs/ha/JOB-02-job-store.md.

use std::{
    future::ready,
    panic::AssertUnwindSafe,
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use futures::FutureExt;
use job_scheduler_ng::Schedule;
use tokio::{
    runtime::Runtime,
    task::{JoinHandle, JoinSet},
};

use crate::{
    CONFIG, api,
    api::{EmptyResult, core::two_factor::duo_oidc::purge_duo_contexts, purge_auth_requests},
    db::{
        DbPool,
        models::{SendOTP, SsoAuth},
    },
    provider::Capability,
};

#[cfg(not(postgresql))]
use crate::db::DbConnInner;

#[cfg(test)]
mod tests;

#[cfg_attr(not(postgresql), allow(dead_code, reason = "only the PostgreSQL store has leases"))]
mod lease;

#[cfg(postgresql)]
#[allow(dead_code, reason = "pending provider integration")]
mod postgresql;

pub(crate) use lease::{Lease, Session};
#[cfg(postgresql)]
pub(crate) use postgresql::PostgresJobStore;
#[cfg(postgresql)]
pub(crate) use postgresql::hold;
#[cfg(postgresql)]
#[allow(unused_imports, reason = "pending provider integration")]
pub(crate) use postgresql::migrate as migrate_postgresql_jobs;

/// No other store has leases.
#[cfg(not(postgresql))]
pub(crate) fn hold(_conn: &mut DbConnInner, _session: &Session) -> diesel::QueryResult<bool> {
    Ok(false)
}

/// Starts the scheduler, unless `JOB_POLL_INTERVAL_MS` is 0. Takes a `DbPool`, or what a test passes for one to see
/// whether it is kept.
pub fn schedule_jobs(pool: impl Into<DbPool> + Clone + Send + 'static) {
    schedule_with_store(pool, |_| LocalJobStore);
}

/// Start only after the selected provider and its writer have been admitted.
#[cfg(postgresql)]
#[allow(dead_code, reason = "pending provider integration")]
pub(crate) fn schedule_postgresql_jobs(pool: DbPool) {
    schedule_with_store(pool, |pool| PostgresJobStore::new(pool.clone()));
}

fn schedule_with_store<P: Into<DbPool> + Clone + Send + 'static, S: JobStore>(
    pool: P,
    store: impl FnOnce(&P) -> S + Send + 'static,
) {
    start(
        || CONFIG.job_poll_interval_ms(),
        || {
            let store = store(&pool);
            let handler = move |job: Job, lease| {
                let pool: DbPool = pool.clone().into();
                job.run(pool.with_lease(lease))
            };
            Scheduler::new(SystemClock, store, Job::scheduled(), handler)
        },
    );
}

/// A scheduled job. Each has a schedule of its own, and runs independently of the others.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Job {
    PurgeSends,
    PurgeTrashedCiphers,
    SendIncomplete2faNotifications,
    EmergencyRequestTimeout,
    EmergencyNotificationReminder,
    PurgeAuthRequests,
    PurgeDuoContexts,
    EventCleanup,
    PurgeIncompleteSsoAuth,
    PurgeSendsOtp,
}

impl Job {
    /// Note that the scheduler checks jobs in this order, so if two jobs are both eligible to run at a given tick, the
    /// one that is listed earlier will start first.
    const ALL: [Self; 10] = [
        Self::PurgeSends,
        Self::PurgeTrashedCiphers,
        Self::SendIncomplete2faNotifications,
        // This job should run before the emergency access reminders job to avoid
        // sending reminders for requests that are about to be granted anyway.
        Self::EmergencyRequestTimeout,
        Self::EmergencyNotificationReminder,
        Self::PurgeAuthRequests,
        Self::PurgeDuoContexts,
        Self::EventCleanup,
        Self::PurgeIncompleteSsoAuth,
        Self::PurgeSendsOtp,
    ];

    /// The jobs that are turned on, with their schedules
    fn scheduled() -> Vec<(Self, Schedule)> {
        #[cfg(test)]
        tests::REGISTERED_BY.lock().unwrap().push(thread::current().name().map(str::to_owned));

        Self::ALL.into_iter().filter_map(|job| Some((job, job.schedule()?))).collect()
    }

    /// The configured schedule, or `None` if the job is turned off
    fn schedule(self) -> Option<Schedule> {
        let schedule = match self {
            Self::PurgeSends => CONFIG.send_purge_schedule(),
            Self::PurgeTrashedCiphers => CONFIG.trash_purge_schedule(),
            Self::SendIncomplete2faNotifications => CONFIG.incomplete_2fa_schedule(),
            Self::EmergencyRequestTimeout => CONFIG.emergency_request_timeout_schedule(),
            Self::EmergencyNotificationReminder => CONFIG.emergency_notification_reminder_schedule(),
            Self::PurgeAuthRequests => CONFIG.auth_request_purge_schedule(),
            Self::PurgeDuoContexts => CONFIG.duo_context_purge_schedule(),
            Self::EventCleanup => CONFIG.event_cleanup_schedule(),
            Self::PurgeIncompleteSsoAuth => CONFIG.purge_incomplete_sso_auth(),
            Self::PurgeSendsOtp => CONFIG.purge_sends_otp(),
        };
        let enabled = match self {
            Self::PurgeDuoContexts => CONFIG._enable_duo(),
            Self::EventCleanup => CONFIG.org_events_enabled() && CONFIG.events_days_retain().is_some_and(|d| d != 0),
            _ => true,
        };
        // The config doesn't load with a schedule that can't be parsed
        (enabled && !schedule.is_empty()).then(|| schedule.parse().unwrap())
    }

    /// Runs the handler. Most of them log their errors themselves and return nothing, which counts as success.
    async fn run(self, pool: DbPool) -> EmptyResult {
        match self {
            // Purge sends that are past their deletion date.
            Self::PurgeSends => api::purge_sends(pool).await,
            // Purge trashed items that are old enough to be auto-deleted.
            Self::PurgeTrashedCiphers => api::purge_trashed_ciphers(pool).await,
            // Send email notifications about incomplete 2FA logins, which potentially
            // indicates that a user's master password has been compromised.
            Self::SendIncomplete2faNotifications => api::send_incomplete_2fa_notifications(pool).await,
            // Grant emergency access requests that have met the required wait time.
            Self::EmergencyRequestTimeout => api::emergency_request_timeout_job(pool).await,
            // Send reminders to emergency access grantors that there are pending
            // emergency access requests.
            Self::EmergencyNotificationReminder => api::emergency_notification_reminder_job(pool).await,
            Self::PurgeAuthRequests => purge_auth_requests(pool).await,
            // Clean unused, expired Duo authentication contexts.
            Self::PurgeDuoContexts => purge_duo_contexts(pool).await,
            // Cleanup the event table of records x days old.
            Self::EventCleanup => api::event_cleanup_job(pool).await,
            // Purge sso auth from incomplete flow (default to daily at 00h20).
            Self::PurgeIncompleteSsoAuth => return SsoAuth::delete_expired(pool).await,
            // Purge expired sends OTP (default to daily at 00h22).
            Self::PurgeSendsOtp => return SendOTP::delete_expired(pool).await,
        }
        Ok(())
    }
}

/// What the scheduler goes by, so that tests can control it.
trait Clock: Send + 'static {
    fn now(&self) -> DateTime<Utc>;
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// The time by which a handler tells what is due
#[cfg(not(test))]
pub(crate) fn now() -> DateTime<Utc> {
    Utc::now()
}

/// In tests, a run can be given a clock. All else has the system's.
#[cfg(test)]
pub(crate) fn now() -> DateTime<Utc> {
    tests::HANDLER_CLOCK.try_with(Clock::now).unwrap_or_else(|_| Utc::now())
}

/// Identifies a run. A store with durable conditional claims has at most one run for each value.
#[allow(dead_code, reason = "pending provider integration")]
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Run {
    job: Job,
    /// The UTC time in the schedule that this run represents.
    occurrence: DateTime<Utc>,
    /// The part of the work, for a job that is split into several runs. None is so far.
    partition: Option<String>,
}

/// The right to do a run. Exactly one of `complete` and `fail` ends it.
#[allow(dead_code, reason = "pending provider integration")]
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Claim {
    run: Run,
    /// A fenced store raises it each time that the run is claimed, and only accepts the last one.
    generation: i64,
}

#[allow(dead_code, reason = "pending provider integration")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JobStoreError {
    /// The store didn't do what was asked for, as it can't be reached or is busy. It can work later.
    Unavailable,
    /// The store didn't do what was asked for, and it isn't an outage. Somebody has to look at it.
    Failed,
    /// The claim has expired, was taken over, or has ended. Its holder has to stop.
    Stale,
    /// The store may or may not have done what was asked for, such as when the connection is lost during a commit.
    Ambiguous,
}

/// Is asked for each run before it starts, and told how it ended.
///
/// A shared store may evaluate due times atomically with claiming them. Only `Fenced` additionally
/// promises expiring claims and takeover. See docs/ha/JOB-02-job-store.md and JOB-03-persisted-runs.md.
pub(crate) trait JobStore: Clone + Send + Sync + 'static {
    fn capabilities(&self) -> &'static [Capability];

    /// The local scheduler reads its clock once per job. A shared store can instead evaluate the
    /// schedule using its own clock and cursor.
    fn poll(
        &self,
        scheduled: &mut ScheduledJob,
        now: impl FnOnce() -> DateTime<Utc>,
    ) -> Option<impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send + 'static> {
        let occurrence = scheduled.due(now())?;
        let run = Run {
            job: scheduled.job,
            occurrence,
            partition: None,
        };
        let store = self.clone();
        Some(async move { store.claim(run).await })
    }

    /// Asks for a run that is due. Only a claim allows it to start. With `None` it isn't for this process.
    fn claim(&self, run: Run) -> impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send;

    /// What the handler of this claim works under, or `None` if claims don't expire. `requested` is a time before the
    /// claim was asked for. A store that returns one is asked to renew it for as long as the handler runs.
    fn lease(&self, _claim: &Claim, _requested: Instant) -> Option<Lease> {
        None
    }

    /// Ends the transactions that the handler of a lost lease still has open, so that they don't keep the run from being
    /// taken over. It doesn't wait for the handler, which gets an error. Only asked of a store that returns leases.
    fn release(&self, _lease: &Lease) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        ready(Ok(()))
    }

    /// Extends a claim that hasn't ended. If this fails, it still lasts until the time that it had, except for `Stale`.
    fn renew(&self, claim: &Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send;

    /// Ends the claim of a run that did its work
    fn complete(&self, claim: Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send;

    /// Ends the claim of a run that returned an error or panicked. The store decides whether it is tried again.
    fn fail(&self, claim: Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send;

    /// Claims a run of this job that the store wants to be done again, or returns `None`. One at a time, as a claim that
    /// expires starts to do so right away. Only asked of a store that is `Fenced`.
    fn recover(&self, job: Job) -> impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send;
}

/// For a server that is the only one on its database. It grants every claim and keeps nothing, so it neither keeps
/// another process from doing the same, nor knows of a run that was lost.
#[derive(Clone, Copy)]
pub(crate) struct LocalJobStore;

impl LocalJobStore {
    pub(crate) const CAPABILITIES: &'static [Capability] = &[];
}

impl JobStore for LocalJobStore {
    fn capabilities(&self) -> &'static [Capability] {
        Self::CAPABILITIES
    }

    fn claim(&self, run: Run) -> impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send {
        ready(Ok(Some(Claim {
            run,
            generation: 1,
        })))
    }

    fn renew(&self, _claim: &Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        ready(Ok(()))
    }

    fn complete(&self, _claim: Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        ready(Ok(()))
    }

    fn fail(&self, _claim: Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        ready(Ok(()))
    }

    fn recover(&self, _job: Job) -> impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send {
        ready(Ok(None))
    }
}

pub(crate) struct ScheduledJob {
    job: Job,
    schedule: std::sync::Arc<Schedule>,
    last_tick: Option<DateTime<Utc>>,
}

impl ScheduledJob {
    /// The first time in the schedule since the last tick, if that is over. Any others until now are skipped.
    /// The first tick only notes the time, so nothing is due at startup.
    fn due(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let last_tick = self.last_tick.replace(now)?;
        self.schedule.after(&last_tick).next().filter(|occurrence| *occurrence <= now)
    }
}

struct Scheduler<C, S, H> {
    clock: C,
    store: S,
    jobs: Vec<ScheduledJob>,
    handler: H,
}

impl<C, S, H, F> Scheduler<C, S, H>
where
    C: Clock,
    S: JobStore,
    H: Fn(Job, Option<Lease>) -> F + Clone + Send + 'static,
    F: Future<Output = EmptyResult> + Send + 'static,
{
    fn new(clock: C, store: S, jobs: Vec<(Job, Schedule)>, handler: H) -> Self {
        let jobs = jobs
            .into_iter()
            .map(|(job, schedule)| ScheduledJob {
                job,
                schedule: schedule.into(),
                last_tick: None,
            })
            .collect();
        Self {
            clock,
            store,
            jobs,
            handler,
        }
    }

    /// Starts a run of each job that is due, and waits for none of them. Each handle returns once its run has ended and
    /// the store knows. With a store that is `Fenced` this includes a run that another process didn't end.
    fn tick(&mut self) -> Vec<JoinHandle<()>> {
        let mut started = Vec::new();
        let recovers = self.store.capabilities().contains(&Capability::Fenced);
        for scheduled in &mut self.jobs {
            if recovers {
                let (store, job) = (self.store.clone(), scheduled.job);
                let claim = async move { store.recover(job).await };
                started.push(tokio::spawn(execute(self.store.clone(), job, claim, self.handler.clone())));
            }
            if let Some(claim) = self.store.poll(scheduled, || self.clock.now()) {
                started.push(tokio::spawn(execute(self.store.clone(), scheduled.job, claim, self.handler.clone())));
            }
        }
        started
    }
}

/// Claims a run, and ends the claim however the handler ends. Without a claim the handler isn't even called. A handler
/// that loses its lease isn't stopped, but told so, and its transaction is ended. Its claim is left to whoever has it then.
async fn execute<F>(
    store: impl JobStore,
    job: Job,
    claim: impl Future<Output = Result<Option<Claim>, JobStoreError>> + Send,
    handler: impl FnOnce(Job, Option<Lease>) -> F + Send,
) where
    F: Future<Output = EmptyResult> + Send,
{
    let requested = Instant::now();
    let claim = match claim.await {
        Ok(Some(claim)) => claim,
        Ok(None) => return,
        Err(error) => {
            warn!("Could not claim scheduled job {job:?}: {error:?}");
            return;
        }
    };
    let lease = store.lease(&claim, requested);
    let mut keepers = JoinSet::new();
    if let Some(lease) = &lease {
        // The process may have been suspended since it asked
        if !lease.is_active() {
            lease.lose("the claim arrived too late");
            return;
        }
        let renewed = Claim {
            run: claim.run.clone(),
            generation: claim.generation,
        };
        keepers.spawn(lease::keep(store.clone(), renewed, lease.clone()));
        keepers.spawn(lease::enforce(store.clone(), lease.clone()));
    }
    // The panic hook has logged a panic by the time that it is caught
    let handler_lease = lease.clone();
    let result = AssertUnwindSafe(async { handler(job, handler_lease).await }).catch_unwind().await;
    // No renewal is under way any more when the claim ends, which it would take for a lost one
    keepers.shutdown().await;
    if lease.is_some_and(|lease| !lease.is_active()) {
        warn!("Scheduled job {job:?} has lost its claim, so its outcome is not recorded");
        return;
    }
    let recorded = match result {
        Ok(Ok(())) => store.complete(claim).await,
        Ok(Err(_)) | Err(_) => store.fail(claim).await,
    };
    if let Err(error) = recorded {
        warn!("Could not record the outcome of scheduled job {job:?}: {error:?}");
    }
}

/// The scheduler is only built if it is turned on, and by its own thread.
fn start<C, S, H, F>(
    poll_interval_ms: impl Fn() -> u32 + Send + 'static,
    build: impl FnOnce() -> Scheduler<C, S, H> + Send + 'static,
) where
    C: Clock,
    S: JobStore,
    H: Fn(Job, Option<Lease>) -> F + Clone + Send + 'static,
    F: Future<Output = EmptyResult> + Send + 'static,
{
    if poll_interval_ms() == 0 {
        info!(target: "vaultwarden", "Job scheduler disabled.");
        return;
    }

    let runtime = Runtime::new().unwrap();

    thread::Builder::new()
        .name("job-scheduler".to_owned())
        .spawn(move || {
            let _runtime_guard = runtime.enter();

            let mut scheduler = build();

            // Periodically check for jobs to run. We probably won't need any
            // jobs that run more often than once a minute, so a default poll
            // interval of 30 seconds should be sufficient. Users who want to
            // schedule jobs to run more frequently for some reason can reduce
            // the poll interval accordingly.
            loop {
                drop(scheduler.tick());
                runtime.block_on(scheduler.clock.sleep(Duration::from_millis(u64::from(poll_interval_ms()))));
            }
        })
        .expect("Error spawning job scheduler thread");
}
