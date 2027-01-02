//! What the schedules mean and what a store has to do, with a clock that only moves when a test moves it.
//! See docs/ha/JOB-02-job-store.md.

// The clock override is in here, so this keeps it out of every build that isn't a test
#[cfg(not(test))]
compile_error!("the tests of the jobs, and with them the clock override, can't be part of a server");

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use chrono::{TimeDelta, Timelike};
use tokio::{
    sync::{
        Semaphore,
        mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError, unbounded_channel},
    },
    time::timeout,
};

use super::*;
use crate::Error;

tokio::task_local! {
    /// The clock that a handler sees, for as long as its task runs in this scope
    pub(super) static HANDLER_CLOCK: TestClock;
}

/// The thread of each call of `Job::scheduled`. All tests that get there have a process of their own, see `with_config`.
pub(super) static REGISTERED_BY: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());

/// Only for a test that fails: nothing here takes time
const PATIENCE: Duration = Duration::from_secs(20);

fn at(time: &str) -> DateTime<Utc> {
    time.parse().unwrap()
}

fn every_second(job: Job) -> (Job, Schedule) {
    (job, "* * * * * *".parse().unwrap())
}

/// Reports each sleep, which then lasts until the test ends it
#[derive(Clone)]
pub(super) struct TestClock {
    now: Arc<Mutex<DateTime<Utc>>>,
    /// How far it moves each time that it is read
    step: Duration,
    sleeps: UnboundedSender<Duration>,
    wake: Arc<Semaphore>,
}

impl TestClock {
    fn new(now: &str) -> (Self, UnboundedReceiver<Duration>) {
        let (sleeps, receiver) = unbounded_channel();
        let clock = Self {
            now: Arc::new(Mutex::new(at(now))),
            step: Duration::ZERO,
            sleeps,
            wake: Arc::new(Semaphore::new(0)),
        };
        (clock, receiver)
    }

    fn set(&self, now: &str) {
        *self.now.lock().unwrap() = at(now);
    }

    fn advance(&self, duration: Duration) {
        *self.now.lock().unwrap() += duration;
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        let mut now = self.now.lock().unwrap();
        let read = *now;
        *now += self.step;
        read
    }

    async fn sleep(&self, duration: Duration) {
        self.sleeps.send(duration).unwrap();
        self.wake.acquire().await.unwrap().forget();
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Event {
    Claimed(Run),
    /// The handler was called, which doesn't do anything yet
    Called(Job),
    Handled(Job),
    Completed(Run),
    Failed(Run),
}

/// Answers a claim as it is told to, and reports what it is asked for. All else is up to the local store.
#[derive(Clone)]
struct TestStore {
    events: UnboundedSender<Event>,
    refusal: Option<Result<Option<()>, JobStoreError>>,
    end_error: Option<JobStoreError>,
}

impl TestStore {
    fn new() -> (Self, UnboundedReceiver<Event>) {
        let (events, receiver) = unbounded_channel();
        let store = Self {
            events,
            refusal: None,
            end_error: None,
        };
        (store, receiver)
    }
}

impl JobStore for TestStore {
    fn capabilities(&self) -> &'static [Capability] {
        LocalJobStore.capabilities()
    }

    async fn claim(&self, run: Run) -> Result<Option<Claim>, JobStoreError> {
        self.events.send(Event::Claimed(run.clone())).unwrap();
        match self.refusal {
            Some(refusal) => refusal.map(|_| None),
            None => LocalJobStore.claim(run).await,
        }
    }

    async fn renew(&self, claim: &Claim) -> Result<(), JobStoreError> {
        LocalJobStore.renew(claim).await
    }

    async fn complete(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.events.send(Event::Completed(claim.run.clone())).unwrap();
        self.end_error.map_or(LocalJobStore.complete(claim).await, Err)
    }

    async fn fail(&self, claim: Claim) -> Result<(), JobStoreError> {
        self.events.send(Event::Failed(claim.run.clone())).unwrap();
        self.end_error.map_or(LocalJobStore.fail(claim).await, Err)
    }

    async fn recover(&self, job: Job) -> Result<Option<Claim>, JobStoreError> {
        LocalJobStore.recover(job).await
    }
}

fn run_of(job: Job, occurrence: &str) -> Run {
    Run {
        job,
        occurrence: at(occurrence),
        partition: None,
    }
}

/// Ticks at each of the times, waits until the runs have ended, and returns their occurrences for each tick
async fn occurrences(schedule: &str, ticks: &[&str]) -> Vec<Vec<DateTime<Utc>>> {
    let (clock, _sleeps) = TestClock::new("2026-06-15T00:00:00Z");
    let (store, mut events) = TestStore::new();
    let jobs = vec![(Job::PurgeSends, schedule.parse().unwrap())];
    let mut scheduler = Scheduler::new(clock.clone(), store, jobs, async |_, _| Ok(()));
    let mut all = Vec::new();
    for now in ticks {
        clock.set(now);
        for run in scheduler.tick() {
            run.await.unwrap();
        }
        all.push(claimed(&mut events).into_iter().map(|run| run.occurrence).collect());
    }
    all
}

#[tokio::test]
async fn nothing_runs_at_the_start() {
    // Neither what was due before, nor what is due right then
    let ticks = ["2026-06-15T10:05:00Z", "2026-06-15T10:05:30Z", "2026-06-15T11:04:59.999Z"];
    assert!(occurrences("0 5 * * * *", &ticks).await.iter().all(Vec::is_empty));
}

#[tokio::test]
async fn a_run_is_due_from_its_time_on_and_only_once() {
    let ticks =
        ["2026-06-15T10:04:00Z", "2026-06-15T10:04:59.999Z", "2026-06-15T10:05:00Z", "2026-06-15T10:05:00.001Z"];
    let due = at("2026-06-15T10:05:00Z");
    assert_eq!(occurrences("0 5 * * * *", &ticks).await, [vec![], vec![], vec![due], vec![]]);
}

#[tokio::test]
async fn several_missed_occurrences_run_once() {
    let ticks =
        ["2026-06-15T10:00:00Z", "2026-06-15T10:00:06.500Z", "2026-06-15T10:00:06.900Z", "2026-06-18T00:00:00Z"];
    let first = at("2026-06-15T10:00:01Z");
    let after_a_suspend = at("2026-06-15T10:00:07Z");
    assert_eq!(occurrences("* * * * * *", &ticks).await, [vec![], vec![first], vec![], vec![after_a_suspend]]);
}

#[tokio::test]
async fn a_clock_that_goes_back_repeats_what_it_passes_again() {
    let ticks = [
        "2026-06-15T10:04:30Z",
        "2026-06-15T10:05:10Z",
        // Back by an hour: 10:05 isn't due yet, and 9:05 was over
        "2026-06-15T09:05:10Z",
        "2026-06-15T10:04:50Z",
        // Forth again
        "2026-06-15T10:05:10Z",
        "2026-06-15T10:05:40Z",
    ];
    let due = at("2026-06-15T10:05:00Z");
    let expected = [vec![], vec![due], vec![], vec![], vec![due], vec![]];
    assert_eq!(occurrences("0 5 * * * *", &ticks).await, expected);
}

/// Once the last time in a schedule is over, there is no next one to go by. The clock still counts from the last tick.
#[tokio::test]
async fn a_schedule_that_is_over_resumes_if_the_clock_goes_back_before_its_end() {
    let ticks = [
        "2027-03-01T00:00:00Z",
        "2027-06-01T00:00:00Z",
        // Back to before the only time that it has
        "2025-12-31T23:59:30Z",
        "2026-01-01T00:00:10Z",
        "2026-01-01T00:00:40Z",
    ];
    let due = at("2026-01-01T00:00:00Z");
    assert_eq!(occurrences("0 0 0 1 1 * 2026", &ticks).await, [vec![], vec![], vec![], vec![due], vec![]]);
}

/// Takes what was claimed until now
fn claimed(events: &mut UnboundedReceiver<Event>) -> Vec<Run> {
    let mut runs = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::Claimed(run) = event {
            runs.push(run);
        }
    }
    runs
}

/// A tick takes time, so it can begin before a second ends and go on after it. Each job reads the clock itself, and
/// counts from its own last reading.
#[tokio::test]
async fn each_job_has_its_own_reading_and_its_own_last_tick() {
    let (mut clock, _sleeps) = TestClock::new("2026-06-15T10:00:00.800Z");
    clock.step = Duration::from_millis(600);
    let (store, mut events) = TestStore::new();
    let jobs = vec![every_second(Job::PurgeSends), every_second(Job::EventCleanup)];
    let mut scheduler = Scheduler::new(clock.clone(), store, jobs, async |_, _| Ok(()));

    // Read at 0.8 s and 1.4 s. The second job doesn't take the first one's reading for its own last tick.
    assert!(scheduler.tick().is_empty());
    // Read at 2.0 s and 2.6 s
    for run in scheduler.tick() {
        run.await.unwrap();
    }
    let expected = [run_of(Job::PurgeSends, "2026-06-15T10:00:01Z"), run_of(Job::EventCleanup, "2026-06-15T10:00:02Z")];
    assert_eq!(claimed(&mut events), expected);

    // Read at 2.7 s, which is too early for the first job, and at 3.3 s
    clock.set("2026-06-15T10:00:02.700Z");
    for run in scheduler.tick() {
        run.await.unwrap();
    }
    assert_eq!(claimed(&mut events), [run_of(Job::EventCleanup, "2026-06-15T10:00:03Z")]);
}

/// This is the order in which the runs are handed to the runtime. This test has a runtime with one thread, which takes
/// them in that order. The server has several, where it says nothing about which handler is first to do something.
#[tokio::test]
async fn jobs_are_dispatched_in_their_order() {
    let (clock, _sleeps) = TestClock::new("2026-06-15T00:00:00Z");
    let (store, mut events) = TestStore::new();
    let jobs = Job::ALL.map(every_second).into();
    let mut scheduler = Scheduler::new(clock.clone(), store, jobs, async |_, _| Ok(()));
    assert!(scheduler.tick().is_empty());
    clock.advance(Duration::from_secs(1));
    for run in scheduler.tick() {
        run.await.unwrap();
    }
    let order: Vec<_> = claimed(&mut events).into_iter().map(|run| run.job).collect();
    assert_eq!(order, Job::ALL);
}

/// Has one run, whose handler ends as `outcome` does, and returns what happened in order
async fn events_of(
    refusal: Option<Result<Option<()>, JobStoreError>>,
    outcome: impl Fn() -> EmptyResult + Clone + Send + 'static,
) -> Vec<Event> {
    let (clock, _sleeps) = TestClock::new("2026-06-15T00:00:00Z");
    let (mut store, mut events) = TestStore::new();
    store.refusal = refusal;
    let events_of_handler = store.events.clone();
    let handler = move |job, _lease| {
        let (events, outcome) = (events_of_handler.clone(), outcome.clone());
        events.send(Event::Called(job)).unwrap();
        async move {
            // Not done yet when it is polled first
            tokio::task::yield_now().await;
            events.send(Event::Handled(job)).unwrap();
            outcome()
        }
    };
    let mut scheduler = Scheduler::new(clock.clone(), store, vec![every_second(Job::EventCleanup)], handler);
    scheduler.tick();
    clock.advance(Duration::from_secs(1));
    for run in scheduler.tick() {
        run.await.expect("a panic of the handler ends at the run");
    }
    drop(scheduler);
    let mut all = Vec::new();
    while let Some(event) = events.recv().await {
        all.push(event);
    }
    all
}

#[tokio::test]
async fn a_run_is_claimed_first_and_ended_once() {
    let run = || run_of(Job::EventCleanup, "2026-06-15T00:00:01Z");
    let job = Job::EventCleanup;

    let completed = events_of(None, || Ok(())).await;
    assert_eq!(completed, [Event::Claimed(run()), Event::Called(job), Event::Handled(job), Event::Completed(run())]);

    let failed = events_of(None, || Err(Error::new("synthetic", ""))).await;
    assert_eq!(failed, [Event::Claimed(run()), Event::Called(job), Event::Handled(job), Event::Failed(run())]);

    let panicked = events_of(None, || panic!("synthetic")).await;
    assert_eq!(panicked, [Event::Claimed(run()), Event::Called(job), Event::Handled(job), Event::Failed(run())]);
}

#[tokio::test]
async fn nothing_runs_without_a_claim() {
    let refusals =
        [Ok(None), Err(JobStoreError::Unavailable), Err(JobStoreError::Stale), Err(JobStoreError::Ambiguous)];
    for refusal in refusals {
        let events = events_of(Some(refusal), || Ok(())).await;
        assert_eq!(events, [Event::Claimed(run_of(Job::EventCleanup, "2026-06-15T00:00:01Z"))]);
    }
}

/// Nothing that a scheduler is made of is left once it is disabled, so there is nothing that could start a run later.
/// That holds for any time, unlike what can be seen by waiting.
#[test]
fn a_poll_interval_of_zero_builds_and_keeps_nothing() {
    type Handler = fn(Job, Option<Lease>) -> std::future::Ready<EmptyResult>;
    let (held, mut kept) = unbounded_channel::<()>();
    start(
        || 0,
        move || -> Scheduler<SystemClock, LocalJobStore, Handler> {
            held.send(()).unwrap();
            unreachable!()
        },
    );
    assert_eq!(kept.try_recv(), Err(TryRecvError::Disconnected));
}

/// Stands in for the pool that `schedule_jobs` gets. No job can run without it, so what the server keeps of it tells
/// whether any still can. Reports when a run asks for the pool.
#[derive(Clone)]
struct PoolProbe {
    asked: UnboundedSender<()>,
    pool: Option<DbPool>,
}

impl From<PoolProbe> for DbPool {
    fn from(probe: PoolProbe) -> Self {
        probe.asked.send(()).unwrap();
        probe.pool.expect("this test has no pool")
    }
}

/// The same for what `main` calls, with the configuration, clock, store and handlers of the server
#[test]
fn schedule_jobs_keeps_nothing_when_it_is_disabled() {
    with_config(
        |_| vec![("JOB_POLL_INTERVAL_MS", "0".to_owned()), ("SEND_PURGE_SCHEDULE", "* * * * * *".to_owned())],
        |_| {
            let (asked, mut kept) = unbounded_channel();
            schedule_jobs(PoolProbe {
                asked,
                pool: None,
            });
            assert_eq!(kept.try_recv(), Err(TryRecvError::Disconnected));
            // Nor was any schedule read
            assert_eq!(*REGISTERED_BY.lock().unwrap(), []);
        },
    );
}

/// Shows that the probe above notices a scheduler that runs
#[cfg(sqlite)]
#[test]
fn schedule_jobs_keeps_the_pool_and_runs_when_it_is_enabled() {
    with_config(
        |_| vec![("JOB_POLL_INTERVAL_MS", "50".to_owned()), ("SEND_PURGE_SCHEDULE", "* * * * * *".to_owned())],
        |_| {
            let (asked, mut kept) = unbounded_channel();
            schedule_jobs(PoolProbe {
                asked,
                pool: Some(DbPool::from_config(|_| (), crate::db::bootstrap::Incompatible::Warn).unwrap()),
            });
            assert_ne!(kept.try_recv(), Err(TryRecvError::Disconnected));
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let run = runtime.block_on(async { timeout(PATIENCE, kept.recv()).await });
            assert_eq!(run, Ok(Some(())));
            assert_eq!(*REGISTERED_BY.lock().unwrap(), [Some("job-scheduler".to_owned())]);
        },
    );
}

#[tokio::test]
async fn the_scheduler_ticks_first_then_sleeps_and_never_waits_for_a_run() {
    let (clock, mut sleeps) = TestClock::new("2026-06-15T00:00:00Z");
    let (store, mut events) = TestStore::new();
    let release = Arc::new(Semaphore::new(0));
    let handler = {
        let (events, release) = (store.events.clone(), Arc::clone(&release));
        move |job, _lease| {
            let (events, release) = (events.clone(), Arc::clone(&release));
            async move {
                events.send(Event::Handled(job)).unwrap();
                release.acquire().await.unwrap().forget();
                Ok(())
            }
        }
    };
    let interval = Arc::new(AtomicU32::new(1_000));
    let configured = Arc::clone(&interval);
    let scheduler_clock = clock.clone();
    start(
        move || configured.load(Ordering::Relaxed),
        move || {
            // If this fails, the clock is gone and the test ends at the first sleep
            assert_eq!(thread::current().name(), Some("job-scheduler"));
            Scheduler::new(scheduler_clock, store, vec![every_second(Job::PurgeSends)], handler)
        },
    );

    let mut next_sleep = async || timeout(PATIENCE, sleeps.recv()).await.expect("the scheduler is held up").unwrap();
    let mut next_event = async || timeout(PATIENCE, events.recv()).await.expect("nothing happens").unwrap();

    // The first tick only notes the time
    assert_eq!(next_sleep().await, Duration::from_secs(1));
    // Two runs start while neither can end
    let runs = [run_of(Job::PurgeSends, "2026-06-15T00:00:01Z"), run_of(Job::PurgeSends, "2026-06-15T00:00:02Z")];
    for run in &runs {
        clock.advance(Duration::from_secs(1));
        clock.wake.add_permits(1);
        assert_eq!(next_event().await, Event::Claimed(run.clone()));
        assert_eq!(next_event().await, Event::Handled(Job::PurgeSends));
        // The interval is read each time
        interval.store(1_500, Ordering::Relaxed);
        let _asked = next_sleep().await;
    }
    clock.wake.add_permits(1);
    assert_eq!(next_sleep().await, Duration::from_millis(1_500));

    // Nothing has ended until now, as the next events are the ends of both
    release.add_permits(2);
    let ended = [next_event().await, next_event().await];
    for run in runs {
        assert!(ended.contains(&Event::Completed(run)));
    }
}

/// Shared lifecycle contract. Each provider also tests the guarantees that it declares.
pub(super) async fn store_lifecycle_contract<S: JobStore>(store: S) {
    let run = run_of(Job::PurgeSends, "2026-06-15T10:05:00Z");
    let claim = store.claim(run.clone()).await.unwrap().expect("nobody else has it");
    assert_eq!(claim.run, run);
    assert!(claim.generation > 0);

    // A shared scan excludes other unpartitioned occurrences of its job.
    let later = run_of(Job::PurgeSends, "2026-06-15T11:05:00Z");
    let other = run_of(Job::PurgeTrashedCiphers, "2026-06-15T10:05:00Z");
    let part = Run {
        partition: Some("synthetic".to_owned()),
        ..run.clone()
    };
    let mut others = Vec::new();
    if store.capabilities().contains(&Capability::Fenced) {
        assert_eq!(store.claim(later).await, Ok(None));
    } else {
        others.push(store.claim(later).await.unwrap().unwrap());
    }
    for run in [other, part] {
        let claim = store.claim(run.clone()).await.unwrap().expect("nobody else has it");
        assert_eq!(claim.run, run);
        others.push(claim);
    }

    // A claim can be extended more than once, and then still ends its run
    store.renew(&claim).await.unwrap();
    store.renew(&claim).await.unwrap();
    store.complete(claim).await.unwrap();
    for claim in others {
        store.complete(claim).await.unwrap();
    }
    // Nothing was lost or failed, so there is nothing to recover
    assert_eq!(store.recover(Job::PurgeSends).await, Ok(None));
    assert_eq!(store.recover(Job::PurgeTrashedCiphers).await, Ok(None));

    // A run can also fail. Whether it is tried again is up to the store.
    let run = run_of(Job::EventCleanup, "2026-06-15T00:10:00Z");
    let claim = store.claim(run).await.unwrap().expect("nobody else has it");
    store.fail(claim).await.unwrap();
}

#[tokio::test]
async fn local_store_passes_the_smoke_test() {
    assert_eq!(LocalJobStore.capabilities(), []);
    store_lifecycle_contract(LocalJobStore).await;
}

/// Each run has its own clock, also if they take turns. Everything else has the one of the system.
#[tokio::test]
async fn the_clock_override_stays_in_its_task() {
    let run = async |time: &'static str| {
        let (clock, _sleeps) = TestClock::new(time);
        let twice = async {
            let first = now();
            tokio::task::yield_now().await;
            [first, now()]
        };
        assert_eq!(HANDLER_CLOCK.scope(clock, twice).await, [at(time); 2]);
    };
    let outside = async {
        let before = Utc::now();
        tokio::task::yield_now().await;
        let seen = now();
        assert!(before <= seen && seen <= Utc::now());
    };
    tokio::join!(run("2026-06-15T10:00:00Z"), run("2020-01-01T00:00:00Z"), outside);
}

#[tokio::test]
async fn local_store_promises_no_exclusion_and_keeps_nothing() {
    assert_eq!(LocalJobStore.capabilities(), []);

    // Anyone gets the same run, while it is held and after it has ended
    let run = run_of(Job::PurgeSends, "2026-06-15T10:05:00Z");
    let first = LocalJobStore.claim(run.clone()).await.unwrap().unwrap();
    let second = LocalJobStore.claim(run.clone()).await.unwrap().unwrap();
    assert_eq!(first, second);
    // Neither replaces the other
    LocalJobStore.renew(&first).await.unwrap();
    LocalJobStore.complete(second).await.unwrap();
    LocalJobStore.renew(&first).await.unwrap();
    assert!(LocalJobStore.claim(run).await.unwrap().is_some());

    // A run that failed or was lost is not tried again
    LocalJobStore.fail(first).await.unwrap();
    assert_eq!(LocalJobStore.recover(Job::PurgeSends).await, Ok(None));
}

const FIXTURE: &str = "VAULTWARDEN_JOBS_FIXTURE";

struct FixtureDir(PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.0);
    }
}

/// Runs the test in a process of its own, as CONFIG only loads once. `settings` gets the data folder.
fn with_config(settings: impl FnOnce(&Path) -> Vec<(&'static str, String)>, test: impl FnOnce(&Path)) {
    if let Some(folder) = env::var_os(FIXTURE) {
        return test(Path::new(&folder));
    }
    let folder = FixtureDir(env::temp_dir().join(format!("vaultwarden-jobs-{}", crate::util::get_uuid())));
    fs::create_dir(&folder.0).unwrap();
    let database_url = if cfg!(sqlite) {
        format!("sqlite://{}", folder.0.join("db.sqlite3").display())
    } else if cfg!(postgresql) {
        "postgresql://localhost/fixture".to_owned()
    } else {
        "mysql://localhost/fixture".to_owned()
    };
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
        .current_dir(&folder.0)
        .env_clear()
        .env(FIXTURE, &folder.0)
        .env("DATA_FOLDER", &folder.0)
        .env("DATABASE_URL", database_url)
        // Twelve hours ahead, despite the sign
        .env("TZ", "Etc/GMT-12")
        .envs(settings(&folder.0))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && stdout.contains("1 passed; 0 failed"), "{stdout}\n{stderr}");
}

fn with_events() -> Vec<(&'static str, String)> {
    vec![("ORG_EVENTS_ENABLED", "true".to_owned()), ("EVENTS_DAYS_RETAIN", "1".to_owned())]
}

fn scheduled() -> Vec<Job> {
    Job::scheduled().into_iter().map(|(job, _)| job).collect()
}

#[test]
fn all_jobs_but_the_event_cleanup_are_on_by_default() {
    with_config(
        |_| vec![],
        |_| {
            let expected: Vec<_> = Job::ALL.into_iter().filter(|job| *job != Job::EventCleanup).collect();
            assert_eq!(scheduled(), expected);
        },
    );
}

#[test]
fn jobs_are_turned_off_by_their_schedule_or_feature() {
    with_config(
        |_| {
            let mut settings = with_events();
            settings.push(("_ENABLE_DUO", "false".to_owned()));
            for option in ["SEND_PURGE_SCHEDULE", "EVENT_CLEANUP_SCHEDULE", "PURGE_SENDS_OTP"] {
                settings.push((option, String::new()));
            }
            settings
        },
        |_| {
            let off = [Job::PurgeSends, Job::PurgeDuoContexts, Job::EventCleanup, Job::PurgeSendsOtp];
            let expected: Vec<_> = Job::ALL.into_iter().filter(|job| !off.contains(job)).collect();
            assert_eq!(scheduled(), expected);
        },
    );
}

/// A day of the default schedules and poll interval, in UTC although the timezone is another
#[test]
fn default_schedules_over_a_day() {
    with_config(
        |_| with_events(),
        |_| {
            let midnight = at("2026-06-15T00:00:00Z");
            let poll = TimeDelta::milliseconds(CONFIG.job_poll_interval_ms().into());
            assert_eq!(poll, TimeDelta::seconds(30));
            let mut jobs: Vec<_> = Job::scheduled()
                .into_iter()
                .map(|(job, schedule)| {
                    let scheduled = ScheduledJob {
                        job,
                        schedule: schedule.into(),
                        last_tick: None,
                    };
                    (scheduled, Vec::new())
                })
                .collect();
            let mut now = midnight + TimeDelta::seconds(7);
            while now < midnight + TimeDelta::days(1) {
                for (scheduled, runs) in &mut jobs {
                    if let Some(occurrence) = scheduled.due(now) {
                        assert!(now - occurrence < poll, "{:?} starts late", scheduled.job);
                        runs.push(occurrence);
                    }
                }
                now += poll;
            }

            let hourly = |minute: i64| (0..24).map(|hour| midnight + TimeDelta::minutes(hour * 60 + minute)).collect();
            let daily = |minute| vec![midnight + TimeDelta::minutes(minute)];
            let each_minute: Vec<_> = (0..24 * 60).map(|m| midnight + TimeDelta::seconds(m * 60 + 30)).collect();
            assert!(each_minute.iter().all(|time| time.second() == 30));
            let expected: [(Job, Vec<_>); 10] = [
                (Job::PurgeSends, hourly(5)),
                (Job::PurgeTrashedCiphers, daily(5)),
                (Job::SendIncomplete2faNotifications, each_minute.clone()),
                (Job::EmergencyRequestTimeout, hourly(7)),
                (Job::EmergencyNotificationReminder, hourly(3)),
                (Job::PurgeAuthRequests, each_minute.clone()),
                (Job::PurgeDuoContexts, each_minute),
                (Job::EventCleanup, daily(10)),
                (Job::PurgeIncompleteSsoAuth, daily(20)),
                (Job::PurgeSendsOtp, daily(22)),
            ];
            let seen: Vec<_> = jobs.into_iter().map(|(scheduled, runs)| (scheduled.job, runs)).collect();
            assert_eq!(seen, expected);
        },
    );
}

/// What each handler makes of a row at its limit, and of those right before and after it
#[cfg(all(unix, sqlite))]
mod limits {
    use std::os::unix::fs::PermissionsExt;

    use diesel::{
        connection::{Instrumentation, InstrumentationEvent, SimpleConnection, set_default_instrumentation},
        prelude::*,
        sql_types::Text,
    };

    use super::*;
    use crate::db::{DbConn, models::User};

    const NOW: &str = "2026-06-15T12:00:00Z";

    #[derive(QueryableByName)]
    struct Id {
        #[diesel(sql_type = Text)]
        id: String,
    }

    async fn execute_sql(conn: &DbConn, statements: String) {
        conn.run(move |conn| conn.batch_execute(&statements)).await.unwrap();
    }

    async fn ids(conn: &DbConn, query: String) -> Vec<String> {
        let rows = conn.run(move |conn| diesel::sql_query(query).load::<Id>(conn)).await.unwrap();
        rows.into_iter().map(|row| row.id).collect()
    }

    /// The columns of a row that don't depend on its date, and the ones that do
    struct Case {
        job: Job,
        table: &'static str,
        id: &'static str,
        columns: &'static str,
        values: &'static str,
        date: &'static str,
        /// How long before now the limit is
        age: TimeDelta,
        /// Which of the rows the job is to handle: the one right before the limit, at it, and right after it
        due: [bool; 3],
        /// Which rows were handled. Without it, those that are gone.
        handled: Option<&'static str>,
    }

    /// The jobs that delete what is older than their limit
    const OLDER: [bool; 3] = [true, false, false];

    fn cases() -> Vec<Case> {
        let cleanup = |job, table, id, columns, values, date, age| Case {
            job,
            table,
            id,
            columns,
            values,
            date,
            age,
            due: OLDER,
            handled: None,
        };
        // Requested, with a wait of seven days and no reminder yet
        let emergency = |job, date, age, due, handled| Case {
            job,
            table: "emergency_access",
            id: "uuid",
            columns: "grantor_uuid, grantee_uuid, atype, status, wait_time_days, updated_at, created_at",
            values: "'$user', '$user', 0, 3, 7, '2026-06-01 00:00:00', '2026-06-01 00:00:00'",
            date,
            age,
            due,
            handled: Some(handled),
        };
        let reminded = "last_notification_at = '2026-06-15 12:00:00'";
        vec![
            cleanup(
                Job::PurgeSends,
                "sends",
                "uuid",
                "user_uuid, name, atype, auth_type, data, akey, access_count, creation_date, revision_date, disabled, hide_email",
                "'$user', 'n', 0, 2, '{}', 'k', 0, '2026-06-01 00:00:00', '2026-06-01 00:00:00', 0, 0",
                "deletion_date",
                TimeDelta::zero(),
            ),
            cleanup(
                Job::PurgeTrashedCiphers,
                "ciphers",
                "uuid",
                "user_uuid, atype, name, data, created_at, updated_at",
                "'$user', 2, 'n', '{}', '2026-06-01 00:00:00', '2026-06-01 00:00:00'",
                "deleted_at",
                TimeDelta::days(1),
            ),
            cleanup(
                Job::SendIncomplete2faNotifications,
                "twofactor_incomplete",
                "device_uuid",
                "user_uuid, device_name, device_type, ip_address",
                "'$user', 'n', 9, '192.0.2.1'",
                "login_time",
                TimeDelta::minutes(3),
            ),
            cleanup(
                Job::PurgeAuthRequests,
                "auth_requests",
                "uuid",
                "user_uuid, request_device_identifier, device_type, request_ip, access_code, public_key",
                "'$user', 'd', 9, '192.0.2.1', 'c', 'k'",
                "creation_date",
                TimeDelta::minutes(15),
            ),
            cleanup(
                Job::EventCleanup,
                "event",
                "uuid",
                "event_type, user_uuid",
                "1007, '$user'",
                "event_date",
                TimeDelta::days(1),
            ),
            cleanup(
                Job::PurgeIncompleteSsoAuth,
                "sso_auth",
                "state",
                "client_challenge, nonce, redirect_uri, updated_at",
                "'c', 'n', 'u', '2026-06-15 12:00:00'",
                "created_at",
                TimeDelta::minutes(10),
            ),
            cleanup(
                Job::PurgeSendsOtp,
                "sends_otp",
                "email",
                "send_uuid, code, creation_date, revision_date",
                "'s', 'c', '2026-06-01 00:00:00', '2026-06-01 00:00:00'",
                "expiration_date",
                TimeDelta::zero(),
            ),
            // Granted from the deadline on
            emergency(
                Job::EmergencyRequestTimeout,
                "recovery_initiated_at",
                TimeDelta::days(7),
                [true, true, false],
                "status = 4",
            ),
            // Reminded from a day before the deadline on, until right before it
            emergency(
                Job::EmergencyNotificationReminder,
                "recovery_initiated_at",
                TimeDelta::days(6),
                [true, true, false],
                reminded,
            ),
            emergency(
                Job::EmergencyNotificationReminder,
                "recovery_initiated_at",
                TimeDelta::days(7),
                [false, false, true],
                reminded,
            ),
        ]
    }

    /// Runs the job once, at `NOW`
    async fn run_job(job: Job, pool: &DbPool) {
        let (clock, _sleeps) = TestClock::new(NOW);
        run_job_by(&clock, job, pool).await;
    }

    async fn run_job_by(clock: &TestClock, job: Job, pool: &DbPool) {
        let handler = {
            let (clock, pool) = (clock.clone(), pool.clone());
            move |job: Job, _lease| HANDLER_CLOCK.scope(clock.clone(), job.run(pool.clone()))
        };
        *clock.now.lock().unwrap() -= TimeDelta::seconds(1);
        let mut scheduler = Scheduler::new(clock.clone(), LocalJobStore, vec![every_second(job)], handler);
        scheduler.tick();
        clock.set(NOW);
        let runs = scheduler.tick();
        assert_eq!(runs.len(), 1);
        for run in runs {
            run.await.unwrap();
        }
    }

    /// Moves this clock on by an hour while the requests for emergency access are read, once
    static SLOW_QUERY: Mutex<Option<TestClock>> = Mutex::new(None);

    fn slow_query() -> Option<Box<dyn Instrumentation>> {
        Some(Box::new(|event: InstrumentationEvent<'_>| {
            if let InstrumentationEvent::FinishQuery {
                query,
                ..
            } = event
            {
                let query = query.to_string();
                if query.starts_with("SELECT") && query.contains("FROM `emergency_access`") {
                    let slowed = SLOW_QUERY.lock().unwrap().take();
                    if let Some(clock) = slowed {
                        clock.advance(Duration::from_secs(3600));
                    }
                }
            }
        }))
    }

    const ROWS: [&str; 3] = ["before", "at", "after"];

    fn due_rows(due: [bool; 3]) -> Vec<&'static str> {
        let mut rows: Vec<_> = ROWS.into_iter().zip(due).filter_map(|(row, due)| due.then_some(row)).collect();
        rows.sort_unstable();
        rows
    }

    async fn check(case: Case, user: &str, pool: &DbPool) {
        let conn = pool.get().await.unwrap();
        let limit = at(NOW) - case.age;
        let step = TimeDelta::milliseconds(1);
        let rows = ROWS.into_iter().zip([limit - step, limit, limit + step]).map(|(row, date)| {
            format!(
                "INSERT INTO {} ({}, {}, {}) VALUES ('{row}', '{}', {});",
                case.table,
                case.id,
                case.date,
                case.columns,
                date.naive_utc().format("%F %T%.f"),
                case.values.replace("$user", user),
            )
        });
        let prepare = format!("PRAGMA foreign_keys = OFF; DELETE FROM {};", case.table);
        execute_sql(&conn, prepare + &rows.collect::<String>()).await;

        run_job(case.job, pool).await;

        let (table, id) = (case.table, case.id);
        let handled = if let Some(handled) = case.handled {
            ids(&conn, format!("SELECT {id} AS id FROM {table} WHERE {handled} ORDER BY 1")).await
        } else {
            let left = ids(&conn, format!("SELECT {id} AS id FROM {table}")).await;
            let mut gone: Vec<_> =
                ROWS.into_iter().filter(|row| !left.iter().any(|l| l == row)).map(str::to_owned).collect();
            gone.sort_unstable();
            gone
        };
        assert_eq!(handled, due_rows(case.due), "{:?} by {}", case.job, case.date);
    }

    /// Both emergency jobs read the clock once the requests are read, and go by that for all of them
    #[test]
    fn emergency_jobs_read_the_clock_after_their_query() {
        with_config(
            |_| vec![],
            |_| {
                let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    set_default_instrumentation(slow_query).unwrap();
                    let pool = DbPool::from_config(|_| (), crate::db::bootstrap::Incompatible::Warn).unwrap();
                    let conn = pool.get().await.unwrap();
                    let mut user = User::new("jobs@example.com", None);
                    user.save(&conn).await.unwrap();

                    // Each is due an hour from now, which is when the query has ended
                    for (job, requested, handled) in [
                        (Job::EmergencyNotificationReminder, "2026-06-09 13:00:00", "last_notification_at = '2026-06-15 13:00:00'"),
                        (Job::EmergencyRequestTimeout, "2026-06-08 13:00:00", "status = 4"),
                    ] {
                        let prepare = format!(
                            "DELETE FROM emergency_access; INSERT INTO emergency_access (uuid, grantor_uuid, grantee_uuid,
                            atype, status, wait_time_days, recovery_initiated_at, updated_at, created_at) VALUES ('request',
                            '{0}', '{0}', 0, 3, 7, '{requested}', '2026-06-01 00:00:00', '2026-06-01 00:00:00');",
                            user.uuid
                        );
                        let handled = format!("SELECT uuid AS id FROM emergency_access WHERE {handled}");
                        execute_sql(&conn, prepare).await;

                        run_job(job, &pool).await;
                        assert_eq!(ids(&conn, handled.clone()).await, [""; 0], "{job:?} is early");

                        let (clock, _sleeps) = TestClock::new(NOW);
                        *SLOW_QUERY.lock().unwrap() = Some(clock.clone());
                        run_job_by(&clock, job, &pool).await;
                        assert_eq!(clock.now(), at("2026-06-15T13:00:00Z"), "the query was slow");
                        assert_eq!(ids(&conn, handled).await, ["request"], "{job:?}");
                    }
                });
            },
        );
    }

    #[test]
    fn handlers_go_by_the_controlled_clock_to_the_millisecond() {
        let settings = |folder: &Path| {
            // Takes any mail, and keeps each in a file
            let sendmail = folder.join("sendmail");
            fs::write(&sendmail, "#!/bin/sh\n/bin/cat > \"$0.$$\"\n").unwrap();
            fs::set_permissions(&sendmail, fs::Permissions::from_mode(0o700)).unwrap();
            let mut settings = with_events();
            settings.extend([
                ("TRASH_AUTO_DELETE_DAYS", "1".to_owned()),
                ("USE_SENDMAIL", "true".to_owned()),
                ("SENDMAIL_COMMAND", sendmail.display().to_string()),
                ("SMTP_FROM", "server@example.com".to_owned()),
            ]);
            settings
        };
        with_config(settings, |folder| {
            // DbConn::run needs a runtime with several threads
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let pool = DbPool::from_config(|_| (), crate::db::bootstrap::Incompatible::Warn).unwrap();
                let conn = pool.get().await.unwrap();
                let mut user = User::new("jobs@example.com", None);
                user.save(&conn).await.unwrap();

                for case in cases() {
                    check(case, &user.uuid, &pool).await;
                }

                // A day after the last reminder, in the last day before the deadline
                let values = |row: &str, reminded: &str| {
                    format!(
                        "INSERT INTO emergency_access (uuid, grantor_uuid, grantee_uuid, atype, status, wait_time_days,
                        recovery_initiated_at, last_notification_at, updated_at, created_at) VALUES ('{row}', '{0}', '{0}',
                        0, 3, 7, '2026-06-09 00:00:00', '{reminded}', '2026-06-01 00:00:00', '2026-06-01 00:00:00');",
                        user.uuid
                    )
                };
                let statements = [
                    "DELETE FROM emergency_access;".to_owned(),
                    values("before", "2026-06-14 11:59:59.999"),
                    values("at", "2026-06-14 12:00:00"),
                    values("after", "2026-06-14 12:00:00.001"),
                ];
                execute_sql(&conn, statements.concat()).await;
                run_job(Job::EmergencyNotificationReminder, &pool).await;
                let query = "SELECT uuid AS id FROM emergency_access WHERE last_notification_at = '2026-06-15 12:00:00' ORDER BY 1";
                assert_eq!(ids(&conn, query.to_owned()).await, due_rows([true, true, false]));

                // A Duo context has its date in seconds
                let now = at(NOW).timestamp();
                let contexts = [("before", now - 1), ("at", now), ("after", now + 1)].map(|(row, exp)| {
                    format!("INSERT INTO twofactor_duo_ctx (state, user_email, nonce, exp) VALUES ('{row}', 'e', 'n', {exp});")
                });
                execute_sql(&conn, contexts.concat()).await;
                run_job(Job::PurgeDuoContexts, &pool).await;
                let left = ids(&conn, "SELECT state AS id FROM twofactor_duo_ctx ORDER BY 1".to_owned()).await;
                assert_eq!(left, ["after", "at"]);

                // One about the login, two for each of the two grants, and one for each of the five reminders
                let mails = fs::read_dir(folder).unwrap().flatten();
                let mails = mails.filter(|entry| entry.file_name().to_string_lossy().starts_with("sendmail.")).count();
                assert_eq!(mails, 1 + 2 * 2 + 5);
            });
        });
    }
}

#[test]
fn store_errors_are_logged() {
    const CHILD: &str = "VW_JOB03_LOG_TEST";
    struct Logger(Mutex<Vec<String>>);
    impl log::Log for Logger {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
        fn flush(&self) {}
    }
    static LOGGER: Logger = Logger(Mutex::new(Vec::new()));
    if env::var_os(CHILD).is_none() {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", "jobs::tests::store_errors_are_logged"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    log::set_logger(&LOGGER).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let runtime = Runtime::new().unwrap();
    runtime.block_on(async {
        let (mut store, _events) = TestStore::new();
        store.refusal = Some(Err(JobStoreError::Unavailable));
        let job = Job::PurgeSends;
        execute(store.clone(), job, store.claim(run_of(job, "2026-06-15T10:00:00Z")), |_, _| ready(Ok(()))).await;
        assert!(
            LOGGER
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("Could not claim scheduled job") && line.contains("Unavailable"))
        );
        store.refusal = None;
        store.end_error = Some(JobStoreError::Ambiguous);
        for success in [true, false] {
            LOGGER.0.lock().unwrap().clear();
            execute(store.clone(), job, store.claim(run_of(job, "2026-06-15T10:00:00Z")), |_, _| {
                ready(if success {
                    Ok(())
                } else {
                    Err(Error::new("synthetic failure", ""))
                })
            })
            .await;
            assert!(
                LOGGER
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|line| line.contains("Could not record the outcome") && line.contains("Ambiguous"))
            );
        }
    });
}
