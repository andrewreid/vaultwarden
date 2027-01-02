//! What the holder of a claim does while it has one, without a database. See docs/ha/JOB-04-leases.md.

use std::{collections::VecDeque, future::ready, thread::sleep};

use futures::future;

use super::*;
use crate::{
    jobs::{Job, LocalJobStore, Scheduler, SystemClock, execute},
    provider::Capability,
};

/// Long enough for a busy machine to tell the steps apart
const SHORT: LeaseTimes = LeaseTimes {
    length: Duration::from_millis(1200),
    renew: [Duration::from_millis(200), Duration::from_millis(400)],
    stop: Duration::from_millis(1000),
};

fn claim() -> Claim {
    Claim {
        run: Run {
            job: Job::PurgeSends,
            occurrence: "2026-06-15T10:05:00Z".parse().unwrap(),
            partition: None,
        },
        generation: 3,
    }
}

fn lease_from(requested: Instant, times: LeaseTimes) -> Lease {
    Lease::new(&claim(), Uuid::from_u128(1), times, requested)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Asked {
    Renew,
    Complete,
    Fail,
    Recover,
    Release,
}

/// Grants every claim with a lease, and answers renewals as it is told to. After that they all work.
#[derive(Clone)]
struct LeasedStore {
    times: LeaseTimes,
    capabilities: &'static [Capability],
    renewal_hangs: bool,
    renewals: Arc<Mutex<VecDeque<Result<(), JobStoreError>>>>,
    releases: Arc<Mutex<VecDeque<Result<(), JobStoreError>>>>,
    asked: Arc<Mutex<Vec<(Asked, Instant)>>>,
}

impl LeasedStore {
    fn new(renewals: impl IntoIterator<Item = Result<(), JobStoreError>>) -> Self {
        Self {
            times: SHORT,
            capabilities: &[Capability::Fenced],
            renewal_hangs: false,
            renewals: Arc::new(Mutex::new(renewals.into_iter().collect())),
            releases: Arc::default(),
            asked: Arc::default(),
        }
    }

    fn note(&self, asked: Asked) {
        self.asked.lock().unwrap().push((asked, Instant::now()));
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().iter().map(|(asked, _)| *asked).collect()
    }

    /// Runs the handler under a claim that was asked for now
    async fn execute<F: Future<Output = crate::api::EmptyResult> + Send>(
        &self,
        handler: impl FnOnce(Job, Option<Lease>) -> F + Send,
    ) {
        execute(self.clone(), Job::PurgeSends, ready(Ok(Some(claim()))), handler).await;
    }
}

impl JobStore for LeasedStore {
    fn capabilities(&self) -> &'static [Capability] {
        self.capabilities
    }

    async fn claim(&self, run: Run) -> Result<Option<Claim>, JobStoreError> {
        LocalJobStore.claim(run).await
    }

    fn lease(&self, claim: &Claim, requested: Instant) -> Option<Lease> {
        Some(Lease::new(claim, Uuid::from_u128(1), self.times, requested))
    }

    async fn renew(&self, renewed: &Claim) -> Result<(), JobStoreError> {
        assert_eq!(*renewed, claim());
        self.note(Asked::Renew);
        if self.renewal_hangs {
            future::pending::<()>().await;
        }
        self.renewals.lock().unwrap().pop_front().unwrap_or(Ok(()))
    }

    fn complete(&self, _claim: Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        self.note(Asked::Complete);
        ready(Ok(()))
    }

    fn fail(&self, _claim: Claim) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        self.note(Asked::Fail);
        ready(Ok(()))
    }

    fn release(&self, lease: &Lease) -> impl Future<Output = Result<(), JobStoreError>> + Send {
        assert!(!lease.is_active());
        self.note(Asked::Release);
        ready(self.releases.lock().unwrap().pop_front().unwrap_or(Ok(())))
    }

    async fn recover(&self, job: Job) -> Result<Option<Claim>, JobStoreError> {
        self.note(Asked::Recover);
        LocalJobStore.recover(job).await
    }
}

#[test]
fn the_times_are_those_of_the_service_objective() {
    let seconds = Duration::from_secs;
    assert_eq!((TIMES.length, TIMES.renew, TIMES.stop), (seconds(60), [seconds(20), seconds(40)], seconds(50)));
}

#[test]
fn a_holder_stops_at_its_limit_and_for_good() {
    let start = Instant::now();
    let almost = TIMES.stop.saturating_sub(Duration::from_nanos(1));
    let lease = lease_from(start, TIMES);
    assert_eq!(lease.renewed_by(start + almost), Some(start));

    // It counts from when the renewal was asked for
    let requested = start + Duration::from_secs(20);
    assert!(lease.renew(requested, start + almost));
    assert_eq!(lease.renewed_by(requested + almost), Some(requested));
    assert_eq!(lease.renewed_by(requested + TIMES.stop), None);
    assert!(!lease.is_active(), "it doesn't come back, whatever the time is");
    assert!(!lease.renew(requested, requested));
    assert!(!lease.is_active());

    let late = lease_from(start, TIMES);
    assert!(!late.renew(start + Duration::from_secs(40), start + TIMES.stop), "an answer after the limit is too late");

    let lost = lease_from(start, TIMES);
    let same = lost.clone();
    lost.lose("synthetic");
    assert!(!same.is_active());
    assert!(!same.renew(start, start));
}

#[tokio::test]
async fn a_renewal_that_works_starts_over_and_one_that_fails_is_tried_once_more() {
    let store = LeasedStore::new([Ok(()), Err(JobStoreError::Unavailable), Ok(()), Err(JobStoreError::Stale)]);
    let start = Instant::now();
    let lease = lease_from(start, SHORT);
    keep(store.clone(), claim(), lease.clone()).await;
    assert!(!lease.is_active());
    let times: Vec<_> =
        store.asked.lock().unwrap().iter().map(|(_, at)| at.duration_since(start).as_millis()).collect();
    // At 200, 200 and 400 after that, and 200 after the third
    assert_eq!(times.len(), 4, "{times:?}");
    for (time, least) in times.iter().zip([200, 400, 600, 800]) {
        assert!(*time >= least, "{times:?}");
    }
}

#[tokio::test]
async fn two_failed_renewals_end_the_lease_at_its_limit() {
    for error in [JobStoreError::Unavailable, JobStoreError::Failed, JobStoreError::Ambiguous] {
        let store = LeasedStore::new([Err(error); 9]);
        let start = Instant::now();
        let lease = lease_from(start, SHORT);
        let keepers = tokio::spawn(future::join(
            keep(store.clone(), claim(), lease.clone()),
            enforce(store.clone(), lease.clone()),
        ));
        sleep_until((start + Duration::from_millis(700)).into()).await;
        assert!(lease.is_active(), "{error:?}: it has until its limit");
        keepers.await.unwrap();
        assert!(start.elapsed() >= SHORT.stop);
        assert!(!lease.is_active());
        assert_eq!(store.asked(), [Asked::Renew, Asked::Renew, Asked::Release], "{error:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_that_blocks_its_thread_keeps_its_lease() {
    let store = LeasedStore::new([]);
    store
        .execute(async |_, lease| {
            // Longer than a claim lasts
            tokio::task::block_in_place(|| sleep(SHORT.length + SHORT.renew[0]));
            assert!(lease.unwrap().is_active());
            Ok(())
        })
        .await;
    let asked = store.asked();
    assert!(asked.len() > 3, "{asked:?}");
    assert_eq!(asked.iter().filter(|asked| **asked != Asked::Renew).collect::<Vec<_>>(), [&Asked::Complete]);
    assert_eq!(asked.last(), Some(&Asked::Complete));

    // Nothing renews it once it has ended
    tokio::time::sleep(SHORT.renew[0] * 2).await;
    assert_eq!(store.asked(), asked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_loses_its_lease_goes_on_and_records_nothing() {
    for outcome in [Ok(()), Err(JobStoreError::Stale)] {
        let store = LeasedStore::new([Err(JobStoreError::Stale)]);
        let mut finished = false;
        store
            .execute(|_, lease| {
                let finished = &mut finished;
                async move {
                    let lease = lease.unwrap();
                    while lease.is_active() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    *finished = true;
                    outcome.map_err(|_| crate::Error::new("synthetic", ""))
                }
            })
            .await;
        assert!(finished, "the handler isn't stopped");
        assert_eq!(store.asked(), [Asked::Renew, Asked::Release]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_lease_ends_what_the_handler_has_open_whatever_the_renewal_does() {
    // The handler doesn't return, and the renewal doesn't either
    for renewal_hangs in [false, true] {
        let mut store = LeasedStore::new([Err(JobStoreError::Stale)]);
        store.renewal_hangs = renewal_hangs;
        store.releases = Arc::new(Mutex::new([Err(JobStoreError::Unavailable), Ok(())].into()));
        let start = Instant::now();
        let running = store.clone();
        let run = tokio::spawn(async move { running.execute(async |_, _| future::pending().await).await });
        sleep_until((start + SHORT.stop + RELEASE_RETRY + Duration::from_millis(500)).into()).await;
        assert!(!run.is_finished());
        run.abort();
        let released: Vec<_> = store
            .asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(asked, _)| *asked == Asked::Release)
            .map(|(_, at)| *at)
            .collect();
        assert_eq!(released.len(), 2, "once more after a failure, and not again");
        let due = start
            + if renewal_hangs {
                SHORT.stop
            } else {
                SHORT.renew[0]
            };
        assert!(released[0] >= due && released[0] < due + Duration::from_millis(400), "{:?}", released[0] - start);
        assert!(released[1] >= released[0] + RELEASE_RETRY);
    }
}

#[test]
fn only_a_transaction_that_is_open_is_ended() {
    let lease = lease_from(Instant::now(), TIMES);
    let [open, returned, late] = [(); 3].map(|()| lease.session());
    let of = |id| Transaction {
        backend: 7,
        id,
    };
    assert!(open.begin(of(1)) && open.begin(of(2)) && returned.begin(of(3)));
    returned.end();
    lease.lose("synthetic");
    assert!(!late.begin(of(4)), "it has to end on its own");

    let mut ended = Vec::new();
    assert_eq!(lease.release(|_| Err("synthetic")), Err("synthetic"));
    for _ in 0..2 {
        lease
            .release(|transaction| {
                ended.push(transaction);
                Ok::<_, ()>(())
            })
            .unwrap();
    }
    assert_eq!(ended, [of(2)]);
}

#[tokio::test]
async fn a_claim_that_arrives_too_late_starts_nothing() {
    let store = LeasedStore::new([]);
    let late = async {
        tokio::time::sleep(SHORT.stop).await;
        Ok(Some(claim()))
    };
    // A panic in the handler would be caught
    let mut called = false;
    let handler = |_, _| {
        called = true;
        ready(Ok(()))
    };
    execute(store.clone(), Job::PurgeSends, late, handler).await;
    assert!(!called);
    assert_eq!(store.asked(), []);
}

#[tokio::test]
async fn only_a_fenced_store_is_asked_for_lost_runs() {
    for (capabilities, expected) in
        [(&[Capability::Fenced][..], 2), (&[Capability::Durable, Capability::Shared][..], 0)]
    {
        let mut store = LeasedStore::new([]);
        store.capabilities = capabilities;
        let jobs = [Job::PurgeSends, Job::EventCleanup].map(|job| (job, "0 0 0 1 1 * 2020".parse().unwrap()));
        let mut scheduler = Scheduler::new(SystemClock, store.clone(), jobs.into(), async |_, _| Ok(()));
        for run in scheduler.tick() {
            run.await.unwrap();
        }
        assert_eq!(store.asked(), vec![Asked::Recover; expected]);
    }
}
