//! How long a claim protects its run, as its holder sees it. The database has the last word, see `postgresql::hold`.
//! See docs/ha/JOB-04-leases.md.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tokio::time::sleep_until;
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
    /// Maximum lifetime from the first claim of this generation, even when renewals succeed.
    pub(super) attempt: Duration,
}

/// J0 of docs/ha/FND-02-service-objectives.md
pub(super) const TIMES: LeaseTimes = LeaseTimes {
    length: Duration::from_secs(60),
    renew: [Duration::from_secs(20), Duration::from_secs(40)],
    stop: Duration::from_secs(50),
    attempt: Duration::from_mins(15),
};

/// What the handler of a claimed run works under. A connection of a pool that has one checks it in each transaction.
#[derive(Clone)]
pub(crate) struct Lease(Arc<Inner>);

struct Inner {
    run: Run,
    owner: Uuid,
    generation: i64,
    times: LeaseTimes,
    stop_at: Instant,
    state: Mutex<State>,
}

struct State {
    /// The last renewal that worked, or `None` once the lease is lost. That is for good: a handler that was told to stop
    /// can have left work out, so its run can't be completed any more.
    renewed: Option<Instant>,
    /// Whether the log says why it is lost
    reported: bool,
}

impl State {
    fn renewed_by(&mut self, now: Instant, times: &LeaseTimes) -> Option<Instant> {
        self.renewed = self.renewed.filter(|at| now.saturating_duration_since(*at) < times.stop);
        self.renewed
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
            stop_at: requested + times.attempt.saturating_sub(times.length.saturating_sub(times.stop)),
            state: Mutex::new(State {
                renewed: Some(requested),
                reported: false,
            }),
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

    #[cfg(postgresql)]
    pub(crate) fn allows(&self, duration: Duration) -> bool {
        let now = Instant::now();
        self.renewed_by(now).is_some_and(|renewed| {
            (renewed + self.0.times.stop).min(self.0.stop_at).saturating_duration_since(now) > duration
        })
    }

    /// Reserve part of a lease window for recording the receipt.
    #[cfg(postgresql)]
    pub(crate) fn mail_timeout(&self) -> Duration {
        self.0.times.stop.mul_f64(0.8).min(Duration::from_secs(40))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("lease lock poisoned")
    }

    /// The last renewal, if the holder can still go on at this time
    fn renewed_by(&self, now: Instant) -> Option<Instant> {
        let mut state = self.state();
        if now >= self.0.stop_at {
            state.renewed = None;
        }
        state.renewed_by(now, &self.0.times)
    }

    /// Takes note of a renewal that worked. It doesn't bring back a lease that is lost by `now`.
    fn renew(&self, requested: Instant, now: Instant) -> bool {
        let mut state = self.state();
        let is_active = now < self.0.stop_at && state.renewed_by(now, &self.0.times).is_some();
        if is_active {
            state.renewed = Some(requested);
        }
        is_active
    }

    /// The holder has to stop. Only the first reason is logged, as the others follow from it.
    pub(crate) fn lose(&self, reason: &str) {
        let mut state = self.state();
        state.renewed = None;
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
            sleep_until((renewed + after).min(lease.0.stop_at).into()).await;
            let requested = Instant::now();
            if lease.renewed_by(requested).is_none() {
                break 'renewed;
            }
            match store.renew(&claim).await {
                Ok(()) if lease.renew(requested, Instant::now()) => continue 'renewed,
                Ok(()) => break 'renewed,
                Err(JobStoreError::Stale) => return lease.lose("the claim has expired or was taken over"),
                Err(error) => warn!("Could not renew the claim of scheduled job {job:?}: {error:?}"),
            }
        }
        sleep_until((renewed + lease.0.times.stop).min(lease.0.stop_at).into()).await;
    }
    lease.lose("the claim was not renewed in time");
}
