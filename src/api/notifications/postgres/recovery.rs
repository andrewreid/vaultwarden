//! Reconcile committed account revisions, not notification history. No replay ledger is required.
use super::{
    Duration, GAP_INTERVAL, IO_TIMEOUT, Instant, LocalNotificationBus, MissedTickBehavior, Notify, PostgresPublisher,
    Uuid, interval, timeout,
};
use crate::db::{
    DbPool,
    models::{User, UserId},
};
use chrono::NaiveDateTime;
use std::collections::{HashMap, HashSet};

const PERIOD: Duration = Duration::from_secs(20);
const PERIOD_JITTER_MS: u64 = 5_000;
const GAP_JITTER_MS: u64 = 1_000;
const TICK: Duration = Duration::from_millis(100);
const BATCH: usize = 20; // <=200 frames/s/replica, never catch up missed ticks
const QUERY_BATCH: usize = 256;

struct Connection {
    user: UserId,
    observed: NaiveDateTime,
    pending: Option<(Instant, NaiveDateTime)>,
    last_refresh: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Refreshes {
    connections: HashMap<Uuid, Connection>,
}

impl Refreshes {
    pub(super) fn register(&mut self, user: UserId, id: Uuid, revision: NaiveDateTime) {
        self.connections.insert(
            id,
            Connection {
                user,
                observed: revision,
                pending: None,
                last_refresh: None,
            },
        );
    }

    fn users(&mut self, local: &LocalNotificationBus<'_>) -> Vec<UserId> {
        let live: HashSet<_> = local
            .users
            .map
            .iter()
            .flat_map(|entry| entry.value().iter().map(|(id, _)| *id).collect::<Vec<_>>())
            .collect();
        self.connections.retain(|id, _| live.contains(id));
        self.connections.values().map(|state| state.user.clone()).collect::<HashSet<_>>().into_iter().collect()
    }

    fn observe(
        &mut self,
        revisions: &HashMap<UserId, NaiveDateTime>,
        queried: &HashSet<UserId>,
        now: Instant,
        gap: bool,
    ) {
        for state in self.connections.values_mut() {
            // A newly registered user outside this read snapshot has not been checked yet.
            if !queried.contains(&state.user) {
                continue;
            }
            // A removed account still needs a hint: the normal HTTP guard verifies revocation/deletion.
            let current = revisions.get(&state.user).copied().unwrap_or_else(|| chrono::Utc::now().naive_utc());
            if gap || current > state.observed {
                let due = now + Duration::from_millis(rand::random_range(0..=GAP_JITTER_MS));
                let due = state.last_refresh.map_or(due, |last| due.max(last + GAP_INTERVAL));
                state.pending = Some(match state.pending {
                    Some((queued, prior)) => (queued.min(due), prior.max(current)),
                    None => (due, current.max(state.observed)),
                });
            }
        }
    }

    fn tick(&mut self, local: &LocalNotificationBus<'_>, now: Instant) {
        let mut due: Vec<_> = self
            .connections
            .iter()
            .filter_map(|(id, state)| state.pending.filter(|(due, _)| *due <= now).map(|(due, _)| (due, *id)))
            .collect();
        due.sort_unstable();
        for (_, id) in due.into_iter().take(BATCH) {
            let state = self.connections.get_mut(&id).expect("selected live connection");
            let (_, revision) = state.pending.expect("selected pending revision");
            if local.refresh_connection(&state.user, id, revision) {
                // Queueing is the server's observation boundary, not proof that a client completed its sync.
                state.observed = state.observed.max(revision);
                state.pending = None;
                state.last_refresh = Some(now);
            } else {
                // Full/closed/missing sockets cannot recover on this queue. Do not let them starve healthy clients.
                self.connections.remove(&id);
            }
        }
    }
}

fn periodic_delay() -> Duration {
    // N2 allocates 25s between reads, 1s jitter and 25s/5,000 sockets; 9s remain for read windows and sync.
    PERIOD + Duration::from_millis(rand::random_range(0..=PERIOD_JITTER_MS))
}

pub(super) async fn run(pool: &DbPool, delivery: &PostgresPublisher, refresh: &Notify) {
    let local = delivery.local();
    let mut next_check = Instant::now() + periodic_delay();
    let mut next_dispatch = Instant::now();
    let mut next_gap_check = Instant::now();
    let mut gap_pending = false;
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = refresh.notified() => gap_pending = true,
            _ = ticks.tick() => (),
        };
        let now = Instant::now();
        let gap = gap_pending && now >= next_gap_check;
        if gap || now >= next_check {
            let users = delivery.refreshes.lock().unwrap().users(&local);
            let result = timeout(IO_TIMEOUT, async {
                if users.is_empty() {
                    return Ok(HashMap::new());
                }
                let conn = pool.get().await?;
                let mut revisions = HashMap::new();
                for ids in users.chunks(QUERY_BATCH) {
                    revisions.extend(User::revision_dates(ids, &conn).await?);
                }
                Ok::<_, crate::Error>(revisions)
            })
            .await;
            if let Ok(Ok(revisions)) = result {
                delivery.refreshes.lock().unwrap().observe(
                    &revisions,
                    &users.into_iter().collect(),
                    Instant::now(),
                    gap,
                );
                gap_pending = false;
            } else {
                warn!("PostgreSQL notification revision reconciliation unavailable; refresh pending");
                // Keep the gap pending across a failed authoritative read, with bounded retry spacing.
                gap_pending = true;
            }
            next_gap_check = Instant::now() + GAP_INTERVAL;
            next_check = Instant::now() + periodic_delay();
        }
        let now = Instant::now();
        if now >= next_dispatch {
            delivery.refreshes.lock().unwrap().tick(&local, now);
            next_dispatch = now + TICK;
        }
    }
}

#[cfg(test)]
mod tests;
