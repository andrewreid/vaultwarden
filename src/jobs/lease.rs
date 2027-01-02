//! How long a claim protects its run, as its holder sees it. The database has the last word, see `postgresql::hold`.
//! See docs/ha/JOB-04-leases.md.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tokio::{
    sync::Notify,
    time::{sleep, sleep_until},
};
use uuid::Uuid;

use super::{Claim, JobStore, JobStoreError, Run};

#[cfg(test)]
mod tests;

/// All but `length` count from right before the last renewal that worked was asked for.
#[derive(Clone, Copy, Debug)]
pub(super) struct LeaseTimes {
    /// How long a claim lasts, by the time of the database, from when it grants or renews it.
    pub(super) length: Duration,
    /// When to renew it. The second one is for when the first fails.
    pub(super) renew: [Duration; 2],
    /// When the holder stops. This is earlier than `length`, so that it has stopped before another process can start.
    pub(super) stop: Duration,
}

/// J0 of docs/ha/FND-02-service-objectives.md
pub(super) const TIMES: LeaseTimes = LeaseTimes {
    length: Duration::from_secs(60),
    renew: [Duration::from_secs(20), Duration::from_secs(40)],
    stop: Duration::from_secs(50),
};

/// How long to wait before another attempt to end the transaction of a handler that has lost its lease
const RELEASE_RETRY: Duration = Duration::from_secs(1);

/// What the handler of a claimed run works under. A connection of a pool that has one checks it in each transaction.
#[derive(Clone)]
pub(crate) struct Lease(Arc<Inner>);

struct Inner {
    run: Run,
    owner: Uuid,
    generation: i64,
    times: LeaseTimes,
    state: Mutex<State>,
    /// Wakes up `enforce` once the lease is lost
    lost: Notify,
    /// One for each connection that the handler has
    sessions: Mutex<Vec<Arc<Mutex<Option<Transaction>>>>>,
}

/// A connection of a handler, from its checkout until it goes back to the pool.
pub(crate) struct Session {
    lease: Lease,
    transaction: Arc<Mutex<Option<Transaction>>>,
}

/// The last transaction of a session that has the lock on the run, as `pg_locks` tells it from any other. It may have
/// ended since.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Transaction {
    pub(super) backend: i32,
    pub(super) id: i64,
}

struct State {
    /// The last renewal that worked, or `None` once the lease is lost. That is for good: a handler that was told to stop
    /// can have left work out, so its run can't be completed any more.
    renewed: Option<Instant>,
    /// Whether the log says why it is lost
    reported: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("lease lock poisoned")
}

impl State {
    fn renewed_by(&mut self, now: Instant, times: &LeaseTimes) -> Option<Instant> {
        self.renewed = self.renewed.filter(|at| now.saturating_duration_since(*at) < times.stop);
        self.renewed
    }
}

impl Session {
    pub(crate) fn lease(&self) -> &Lease {
        &self.lease
    }

    /// Takes note of a transaction that has the lock on the run. Returns whether it can go on: either `release` finds it
    /// here later, or the lease was lost before and it has to end on its own.
    pub(super) fn begin(&self, transaction: Transaction) -> bool {
        let mut current = lock(&self.transaction);
        let is_active = self.lease.is_active();
        *current = is_active.then_some(transaction);
        is_active
    }

    /// The transaction is about to be committed, and can't be ended from here on. Otherwise it could be stored although the
    /// handler gets an error, and leaves out what has to follow, such as to delete the files of a deleted row. Returns
    /// whether it may be committed. Waits for a `release` as `end` does.
    pub(crate) fn commit(&self) -> bool {
        *lock(&self.transaction) = None;
        self.lease.is_active()
    }

    /// The connection goes back to the pool, or is closed. Waits for a `release` that is at it, which so can't hit whoever
    /// gets the connection next.
    pub(crate) fn end(&self) {
        *lock(&self.transaction) = None;
    }
}

impl Lease {
    /// `requested` is a time before the claim was asked for.
    pub(super) fn new(claim: &Claim, owner: Uuid, times: LeaseTimes, requested: Instant) -> Self {
        Self(Arc::new(Inner {
            run: claim.run.clone(),
            owner,
            generation: claim.generation,
            times,
            state: Mutex::new(State {
                renewed: Some(requested),
                reported: false,
            }),
            lost: Notify::new(),
            sessions: Mutex::default(),
        }))
    }

    pub(super) fn run(&self) -> &Run {
        &self.0.run
    }

    pub(super) fn owner(&self) -> Uuid {
        self.0.owner
    }

    pub(super) fn generation(&self) -> i64 {
        self.0.generation
    }

    /// Whether the holder can go on, without asking the database. It goes by a clock that can't be set.
    pub(crate) fn is_active(&self) -> bool {
        self.renewed_by(Instant::now()).is_some()
    }

    /// For another connection of the handler
    pub(crate) fn session(&self) -> Session {
        let transaction = Arc::default();
        let mut sessions = lock(&self.0.sessions);
        sessions.retain(|session| Arc::strong_count(session) > 1);
        sessions.push(Arc::clone(&transaction));
        Session {
            lease: self.clone(),
            transaction,
        }
    }

    /// Ends the transactions that the handler still has open, each with `end`. None can begin any more, as this is only
    /// for a lease that is lost. One whose `end` fails is kept, to try it again. Blocks.
    pub(super) fn release<E>(&self, mut end: impl FnMut(Transaction) -> Result<(), E>) -> Result<(), E> {
        let sessions = lock(&self.0.sessions).clone();
        for session in sessions {
            let mut current = lock(&session);
            if let Some(transaction) = *current {
                end(transaction)?;
                *current = None;
            }
        }
        Ok(())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    /// The last renewal, if the holder can still go on at this time
    fn renewed_by(&self, now: Instant) -> Option<Instant> {
        self.state().renewed_by(now, &self.0.times)
    }

    /// Takes note of a renewal that worked. It doesn't bring back a lease that is lost by `now`.
    fn renew(&self, requested: Instant, now: Instant) -> bool {
        let mut state = self.state();
        let is_active = state.renewed_by(now, &self.0.times).is_some();
        if is_active {
            state.renewed = Some(requested);
        }
        is_active
    }

    /// The holder has to stop. Only the first reason is logged, as the others follow from it.
    pub(crate) fn lose(&self, reason: &str) {
        let mut state = self.state();
        state.renewed = None;
        self.0.lost.notify_one();
        if std::mem::replace(&mut state.reported, true) {
            return;
        }
        let Run {
            job,
            occurrence,
            ..
        } = self.run();
        warn!("Scheduled job {job:?} of {occurrence} has to stop as generation {}: {reason}", self.generation());
    }
}

/// Renews a lease until it is lost. Runs next to the handler, in a task of its own, as the handler can block its own.
pub(super) async fn keep(store: impl JobStore, claim: Claim, lease: Lease) {
    let job = claim.run.job;
    'renewed: while let Some(renewed) = lease.renewed_by(Instant::now()) {
        for after in lease.0.times.renew {
            sleep_until((renewed + after).into()).await;
            let requested = Instant::now();
            if lease.renewed_by(requested).is_none() {
                return;
            }
            match store.renew(&claim).await {
                Ok(()) if lease.renew(requested, Instant::now()) => continue 'renewed,
                Ok(()) => return,
                Err(JobStoreError::Stale) => return lease.lose("the claim has expired or was taken over"),
                Err(error) => warn!("Could not renew the claim of scheduled job {job:?}: {error:?}"),
            }
        }
        // `enforce` ends it, unless it is lost before
        return;
    }
}

/// Waits until the lease is lost or wasn't renewed in time, and then has the store end what the handler still has open.
/// This can't be left to the handler, which may wait for the database, or to `keep`, which may as well.
pub(super) async fn enforce(store: impl JobStore, lease: Lease) {
    while let Some(renewed) = lease.renewed_by(Instant::now()) {
        tokio::select! {
            () = lease.0.lost.notified() => {}
            () = sleep_until((renewed + lease.0.times.stop).into()) => {}
        }
    }
    lease.lose("the claim was not renewed in time");
    while let Err(error) = store.release(&lease).await {
        warn!("Could not end the transaction of scheduled job {:?}: {error:?}", lease.run().job);
        sleep(RELEASE_RETRY).await;
    }
}
