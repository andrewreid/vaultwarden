//! Reconcile committed account revisions, not notification history. No replay ledger is required.
use super::{
    Duration, GAP_INTERVAL, IO_TIMEOUT, Instant, LocalNotificationBus, MissedTickBehavior, Notify, PostgresPublisher,
    Uuid, interval, timeout,
};
use crate::db::models::UserId;
use chrono::NaiveDateTime;
use std::collections::{HashMap, HashSet};

const PERIOD: Duration = Duration::from_secs(18);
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
    missing: bool,
    stash: Vec<(NaiveDateTime, NaiveDateTime)>,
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
                missing: false,
                stash: Vec::new(),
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
        _gap: bool,
    ) {
        for state in self.connections.values_mut() {
            // A newly registered user outside this read snapshot has not been checked yet.
            if !queried.contains(&state.user) {
                continue;
            }
            // A removed account still needs a hint: the normal HTTP guard verifies revocation/deletion.
            let current = revisions.get(&state.user).copied().unwrap_or_else(|| chrono::Utc::now().naive_utc());
            state.missing = !revisions.contains_key(&state.user);
            if state.missing || current > state.observed {
                let due = now + Duration::from_secs(2) + Duration::from_millis(rand::random_range(0..=GAP_JITTER_MS));
                let due = state.last_refresh.map_or(due, |last| due.max(last + GAP_INTERVAL));
                state.pending = Some(match state.pending {
                    Some((queued, prior)) => (queued.min(due), prior.max(current)),
                    None => (due, current.max(state.observed)),
                });
            }
        }
    }

    pub(super) fn cover(&mut self, user: &UserId, ids: &[Uuid], previous: NaiveDateTime, committed: NaiveDateTime) {
        for id in ids {
            if let Some(state) = self.connections.get_mut(id)
                && &state.user == user
            {
                state.cover(previous, committed);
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
                state.apply_stash();
            } else {
                // Full/closed/missing sockets cannot recover on this queue. Do not let them starve healthy clients.
                self.connections.remove(&id);
            }
        }
    }
}

impl Connection {
    fn cover(&mut self, previous: NaiveDateTime, committed: NaiveDateTime) {
        if committed <= self.observed {
            return;
        }
        if previous <= self.observed {
            self.observed = committed;
            self.apply_stash();
        } else {
            if self.stash.len() == 8 {
                self.stash.remove(0);
            }
            self.stash.push((previous, committed));
        }
    }
    fn apply_stash(&mut self) {
        loop {
            let prior = self.observed;
            self.stash.retain(|(previous, committed)| {
                if *previous <= self.observed {
                    self.observed = self.observed.max(*committed);
                    false
                } else {
                    true
                }
            });
            if self.observed == prior {
                break;
            }
        }
        if !self.missing && self.pending.is_some_and(|(_, target)| target <= self.observed) {
            self.pending = None;
        }
    }
}

fn periodic_delay() -> Duration {
    // N2 allocates 25s between reads, 1s jitter and 25s/5,000 sockets; 9s remain for read windows and sync.
    PERIOD + Duration::from_millis(rand::random_range(0..=PERIOD_JITTER_MS))
}

pub(super) async fn run(writer: &super::Writer, delivery: &PostgresPublisher, refresh: &Notify) {
    let local = delivery.local();
    let mut next_check = Instant::now() + periodic_delay();
    let mut next_gap_check = Instant::now();
    let mut gap_pending = false;
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let dispatch = tokio::select! {
            () = refresh.notified() => {gap_pending = true; false},
            _ = ticks.tick() => true,
        };
        let now = Instant::now();
        let gap = gap_pending && now >= next_gap_check;
        if gap || now >= next_check {
            let users = delivery.refreshes.lock().unwrap().users(&local);
            let result = read_revisions(writer, &users).await;
            let result_ok = result.is_ok();
            if let Ok(revisions) = result {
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
                next_check = Instant::now() + Duration::from_secs(1);
            }
            next_gap_check = Instant::now() + GAP_INTERVAL;
            if result_ok {
                next_check = Instant::now() + periodic_delay();
            }
        }
        let now = Instant::now();
        if dispatch {
            delivery.refreshes.lock().unwrap().tick(&local, now);
        }
    }
}

/// Native async I/O makes the deadline effective even when a peer ACKs TCP but never answers SQL.
async fn read_revisions(writer: &super::Writer, users: &[UserId]) -> Result<HashMap<UserId, NaiveDateTime>, ()> {
    if users.is_empty() {
        return Ok(HashMap::new());
    }
    timeout(IO_TIMEOUT, async {
        let (client, connection) = writer.connect("bus-revisions").await?;
        let read = async {
            super::check_writer(&client,false).await?;
            let mut revisions = HashMap::new();
            for batch in users.chunks(QUERY_BATCH) {
                let ids: Vec<_> = batch.iter().map(ToString::to_string).collect();
                let rows = client.query("SELECT uuid, (extract(epoch FROM updated_at) * 1000000)::bigint FROM users WHERE uuid = ANY($1)", &[&ids]).await.map_err(|_| ())?;
                for row in rows {
                    let date = chrono::DateTime::from_timestamp_micros(row.get::<_,i64>(1)).ok_or(())?.naive_utc();
                    revisions.insert(UserId::from(row.get::<_,String>(0)), date);
                }
            }
            Ok(revisions)
        };
        tokio::select! { result = read => result, _ = connection => Err(()) }
    }).await.map_err(|_| ())?
}

#[cfg(test)]
mod tests;
