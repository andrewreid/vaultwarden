use super::super::mpsc;
use super::*;

fn fixture(
    count: usize,
) -> (PostgresPublisher, Vec<mpsc::Receiver<rocket_ws::Message>>, Refreshes, UserId, NaiveDateTime) {
    let (publisher, _) = super::super::tests::publisher();
    let mut state = Refreshes::default();
    let user = UserId::from(Uuid::new_v4().to_string());
    let revision = chrono::Utc::now().naive_utc();
    let mut sockets = Vec::new();
    for _ in 0..count {
        let (tx, rx) = mpsc::channel(4);
        let id = Uuid::new_v4();
        publisher.users.map.entry(user.to_string()).or_default().push((id, tx));
        state.register(user.clone(), id, revision);
        sockets.push(rx);
    }
    (publisher, sockets, state, user, revision)
}

#[test]
fn recovery_delays_leave_room_for_sync() {
    let delays: Vec<_> = (0..100).map(|_| periodic_delay()).collect();
    assert!(delays.iter().all(|d| *d >= Duration::from_secs(18) && *d <= Duration::from_secs(23)));
    assert!(delays.iter().any(|d| *d != delays[0]), "independent period jitter");
}

#[test]
fn recovery_compares_committed_revisions_and_marks_only_queued_frames() {
    let (publisher, mut sockets, mut state, user, before) = fixture(2);
    let local = publisher.local();
    let now = Instant::now();
    let after = before + chrono::TimeDelta::milliseconds(1);
    state.observe(&HashMap::from([(user.clone(), before)]), &HashSet::from([user.clone()]), now, false);
    assert!(state.connections.values().all(|s| s.pending.is_none()), "unchanged revisions produce no client traffic");
    state.observe(&HashMap::from([(user.clone(), after)]), &HashSet::from([user.clone()]), now, false);
    assert!(state.connections.values().all(|s| s.observed == before), "a read is not delivery");
    assert!(state.connections.values().all(|s| s.pending.unwrap().1 == after), "one millisecond counts");
    let queued: HashMap<_, _> = state.connections.iter().map(|(id, s)| (*id, s.pending.unwrap().0)).collect();
    state.observe(&HashMap::from([(user.clone(), after)]), &HashSet::from([user]), now, true);
    assert!(state.connections.iter().all(|(id, s)| s.pending.unwrap().0 <= queued[id]), "never postpone pending gaps");
    assert!(state.connections.values().any(|s| s.pending.unwrap().0 > now), "jitter each socket");
    sockets[0].close();
    state.tick(&local, now + Duration::from_secs(3));
    assert!(sockets[1].try_recv().is_ok());
    assert_eq!(
        state.connections.values().filter(|s| s.observed == after).count(),
        1,
        "closed queue must not advance observation"
    );
    assert_eq!(state.connections.len(), 1, "the failed connection is retired, never marked delivered");
}

#[test]
fn recovery_spreads_caps_coalesces_and_prunes_connections() {
    let (publisher, mut sockets, mut state, user, revision) = fixture(1_000);
    let local = publisher.local();
    let now = Instant::now();
    let revisions = HashMap::from([(user.clone(), revision + chrono::TimeDelta::milliseconds(1))]);
    let queried = HashSet::from([user]);
    assert_eq!(state.users(&local).len(), 1, "deduplicate users before querying");
    state.observe(&revisions, &queried, now, true);
    let mut total = 0;
    for tick in 30..90 {
        state.tick(&local, now + TICK * tick);
        let received = sockets.iter_mut().map(|rx| rx.try_recv().is_ok()).filter(|got| *got).count();
        assert!(received <= BATCH);
        total += received;
    }
    assert_eq!(total, 1_000, "every connection, once per gap");
    state.observe(&revisions, &queried, now + Duration::from_secs(25), false);
    state.tick(&local, now + Duration::from_secs(30));
    assert!(sockets.iter().all(mpsc::Receiver::is_empty), "unchanged accounts stay quiet after recovery");
    publisher.users.map.clear();
    assert_eq!(state.users(&local), Vec::<UserId>::new());
    assert!(state.connections.is_empty());
}

#[test]
fn recovery_refreshes_deleted_accounts_and_drops_stalled_sockets() {
    let (publisher, mut sockets, mut state, user, _) = fixture(1);
    let now = Instant::now();
    for _ in 0..4 {
        publisher.users.map.get(user.as_ref()).unwrap()[0]
            .1
            .try_send(rocket_ws::Message::Ping(Vec::new().into()))
            .unwrap();
    }
    state.observe(&HashMap::new(), &HashSet::from([user.clone()]), now, false);
    assert!(state.connections.values().all(|s| s.pending.is_some()));
    state.tick(&publisher.local(), now + Duration::from_secs(3));
    assert!(publisher.users.map.get(user.as_ref()).unwrap().is_empty(), "full queues are evicted without blocking");
    while sockets[0].try_recv().is_ok() {}
    assert!(state.connections.is_empty(), "failed delivery retires the connection instead of marking its revision");
}

#[test]
fn recovery_preserves_connection_baselines_across_concurrent_reads() {
    let (publisher, mut sockets, mut state, user, revision) = fixture(1);
    let now = Instant::now();
    state.observe(&HashMap::new(), &HashSet::new(), now, false);
    assert!(
        state.connections.values().all(|s| s.pending.is_none()),
        "a connection added after the read is not a deleted user"
    );
    let prior = revision - chrono::TimeDelta::seconds(1);
    state.observe(&HashMap::from([(user.clone(), prior)]), &HashSet::from([user]), now, true);
    state.tick(&publisher.local(), now + Duration::from_secs(3));
    assert!(sockets[0].try_recv().is_err(), "an unchanged gap is only a comparison");
    assert_eq!(state.connections.len(), 1);
    assert!(
        state.connections.values().all(|s| s.observed == revision),
        "an older gap snapshot cannot regress the connect-time baseline"
    );
}

#[test]
fn recovery_failed_connections_cannot_starve_healthy_clients() {
    let (publisher, mut sockets, mut state, user, revision) = fixture(21);
    let now = Instant::now();
    let ids: Vec<_> = publisher.users.map.get(user.as_ref()).unwrap().iter().map(|(id, _)| *id).collect();
    for id in &ids[..20] {
        let entry = publisher.users.map.get(user.as_ref()).unwrap();
        let sender = &entry.iter().find(|(candidate, _)| candidate == id).unwrap().1;
        for _ in 0..4 {
            sender.try_send(rocket_ws::Message::Ping(Vec::new().into())).unwrap();
        }
        state.connections.get_mut(id).unwrap().pending = Some((now, revision));
    }
    state.connections.get_mut(&ids[20]).unwrap().pending = Some((now + TICK, revision));
    state.tick(&publisher.local(), now + Duration::from_secs(3));
    assert_eq!(state.connections.len(), 1);
    state.tick(&publisher.local(), now + Duration::from_secs(2));
    assert!(
        sockets[20].try_recv().is_ok(),
        "the next dispatch serves the healthy client without waiting for a reconciliation"
    );
}

#[test]
fn recovery_edges_cannot_hide_an_earlier_loss_and_grace_cancels_covered_work() {
    let (publisher, mut sockets, mut state, user, initial) = fixture(1);
    let id = *state.connections.keys().next().unwrap();
    let r = |n| initial + chrono::TimeDelta::milliseconds(n);
    state.cover(&user, &[id], r(1), r(2));
    assert_eq!(state.connections[&id].observed, initial, "a later delivery cannot bridge a loss");
    state.observe(&HashMap::from([(user.clone(), r(2))]), &HashSet::from([user.clone()]), Instant::now(), false);
    assert!(state.connections[&id].pending.is_some());
    state.cover(&user, &[id], r(0), r(1));
    assert_eq!(state.connections[&id].observed, r(2), "re-run the out-of-order stash");
    assert!(state.connections[&id].pending.is_none(), "covered during grace cancels dispatch");
    state.tick(&publisher.local(), Instant::now() + Duration::from_secs(4));
    assert!(sockets[0].try_recv().is_err());
}

#[test]
fn recovery_pending_target_coalesces_and_cooldown_survives_another_change() {
    let (publisher, mut sockets, mut state, user, initial) = fixture(1);
    let id = *state.connections.keys().next().unwrap();
    let r = |n| initial + chrono::TimeDelta::milliseconds(n);
    let users = HashSet::from([user.clone()]);
    let now = Instant::now();
    state.observe(&HashMap::from([(user.clone(), r(1))]), &users, now, false);
    let due = state.connections[&id].pending.unwrap().0;
    state.observe(&HashMap::from([(user.clone(), r(2))]), &users, now, false);
    assert_eq!(state.connections[&id].pending.unwrap().1, r(2));
    state.tick(&publisher.local(), due + Duration::from_secs(1));
    assert!(sockets[0].try_recv().is_ok());
    // Even an explicit due time cannot send a second frame within one second.
    let last = state.connections[&id].last_refresh.unwrap();
    state.observe(&HashMap::from([(user, r(3))]), &users, last, false);
    assert!(state.connections[&id].pending.unwrap().0 >= last + GAP_INTERVAL);
}

#[test]
fn recovery_missing_account_is_changed_even_with_a_future_baseline() {
    let (publisher, _, mut state, user, _) = fixture(1);
    for connection in state.connections.values_mut() {
        connection.observed = NaiveDateTime::MAX;
    }
    state.observe(&HashMap::new(), &HashSet::from([user]), Instant::now(), false);
    assert!(state.connections.values().all(|s| s.pending.is_some()));
    drop(publisher);
}
