//! Leases, takeover and the writes of handlers, on a PostgreSQL whose clock the test sets.
//! See docs/ha/JOB-04-leases.md.

use std::{collections::HashSet, fs, path::PathBuf};

use super::*;
use crate::db::{DbConn, RevisionScope};

const GRANTED: &str = "2026-06-15 10:00:10+00";
/// The last moment of a claim that was granted or renewed then, and the first one without it
const LAST: &str = "2026-06-15 10:01:09.999999+00";
const EXPIRED: &str = "2026-06-15 10:01:10+00";

fn same(claim: &Claim) -> Claim {
    copy_claim(claim, claim.generation)
}

impl Fixture {
    fn with_effects() -> Self {
        Self::new().and_effects()
    }

    fn and_effects(mut self) -> Self {
        let db = &mut self;
        db.admin.batch_execute("CREATE TABLE effects (step TEXT PRIMARY KEY)").unwrap();
        db.set_clock(GRANTED);
        self
    }

    async fn until_a_claim_waits(&mut self) {
        self.until_it_waits("WITH claim").await;
    }

    /// Waits until a statement that starts like this waits for a lock. The other tests have their schemas in this database.
    async fn until_it_waits(&mut self, statement: &str) {
        let waits = format!(
            "EXISTS (SELECT FROM pg_stat_activity JOIN pg_locks USING (pid) JOIN pg_class ON pg_class.oid = relation
              WHERE wait_event_type = 'Lock' AND relnamespace = current_schema()::regnamespace
                AND starts_with(query, '{statement}'))"
        );
        self.until(statement, 5, &waits).await;
    }

    /// Waits until this is true in the database
    async fn until(&mut self, what: &str, seconds: u64, condition: &str) {
        timeout(Duration::from_secs(seconds), async {
            while self.count(&format!("(SELECT 1 WHERE {condition}) AS holds")) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    fn effects(&mut self) -> Vec<String> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            step: String,
        }
        let rows = sql_query("SELECT step FROM effects ORDER BY step").load::<Row>(&mut self.admin).unwrap();
        rows.into_iter().map(|row| row.step).collect()
    }
}

fn lease_of(store: &PostgresJobStore, claim: &Claim) -> Lease {
    store.lease(claim, Instant::now()).unwrap()
}

/// A connection for the handler of this claim. Its lease is fresh, as that of a process whose own clock stood still, so
/// that only the database can reject what it does.
async fn handler_conn(store: &PostgresJobStore, claim: &Claim) -> DbConn {
    store.pool.clone().with_lease(store.lease(claim, Instant::now())).get().await.unwrap()
}

async fn effect(conn: &DbConn, step: &str) -> Result<(), Error> {
    use crate::error::MapResult;
    conn.run(|conn| sql_query("INSERT INTO effects VALUES ($1)").bind::<Text, _>(step).execute(conn))
        .await
        .map_res("synthetic")
}

/// All that a holder can write, each with what the database says about it
async fn rejected(store: &PostgresJobStore, claim: &Claim) {
    assert_eq!(store.renew(claim).await, Err(JobStoreError::Stale));
    assert_eq!(store.complete(same(claim)).await, Err(JobStoreError::Stale));
    assert_eq!(store.fail(same(claim)).await, Err(JobStoreError::Stale));
    let conn = handler_conn(store, claim).await;
    assert!(conn.leased(async || effect(&conn, "stale single").await).await.is_err());
    let conn = handler_conn(store, claim).await;
    let writes = async || {
        effect(&conn, "stale first").await?;
        effect(&conn, "stale second").await
    };
    assert!(conn.transaction(RevisionScope::Users(Vec::new()), writes).await.is_err());
    assert!(!handler_conn(store, claim).await.may_continue().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_claim_lasts_until_its_expiry_by_the_database_clock() {
    let mut db = Fixture::with_effects();
    let peer = db.peer();
    let job = Job::PurgeSends;
    let claim = db.store.claim(run(job)).await.unwrap().unwrap();
    assert_eq!(db.count(&format!("job_runs WHERE lease_expires_at = '{EXPIRED}'")), 1);

    db.set_clock(LAST);
    // Another part of the same occurrence, which outlives it
    let part = Run {
        partition: Some("b".to_owned()),
        ..run(job)
    };
    db.store.claim(part).await.unwrap().unwrap();
    let before = db.snapshot();
    assert_eq!(peer.recover(job).await, Ok(None));
    assert_eq!(db.snapshot(), before);
    let conn = handler_conn(&db.store, &claim).await;
    conn.leased(async || effect(&conn, "last").await).await.unwrap();
    assert!(conn.may_continue().await);

    // The same moment for both sides: nobody has it in between, nor do two have it
    db.set_clock(EXPIRED);
    rejected(&db.store, &claim).await;
    assert_eq!(db.snapshot(), before);
    assert_eq!(db.effects(), ["last"]);
    let taken = peer.recover(job).await.unwrap().unwrap();
    assert_eq!((&taken.run, taken.generation), (&claim.run, 2));
    assert_eq!(
        db.count(&format!(
            "job_runs WHERE claimed_at = '{EXPIRED}' AND lease_expires_at = '2026-06-15 10:02:10+00' AND owner = '{}'",
            peer.owner
        )),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_renewal_lasts_a_full_lease_from_the_database_time() {
    let mut db = Fixture::with_effects();
    let job = Job::PurgeSends;
    let claim = db.store.claim(run(job)).await.unwrap().unwrap();
    let other = db.store.claim(run(Job::EventCleanup)).await.unwrap().unwrap();
    db.set_clock(LAST);
    db.store.renew(&claim).await.unwrap();
    assert_eq!(
        db.count(&format!(
        "job_runs WHERE job = 'purge-sends' AND lease_expires_at = '2026-06-15 10:02:09.999999+00' AND generation = 1
         AND claimed_at = '{GRANTED}' AND outcome IS NULL AND owner = '{}'",
        db.store.owner
    )),
        1
    );
    db.set_clock("2026-06-15 10:02:09.999998+00");
    let peer = db.peer();
    assert_eq!(peer.recover(job).await, Ok(None));
    // It was only that run
    rejected(&db.store, &other).await;
    db.store.complete(claim).await.unwrap();
    assert_eq!(
        db.count(
            "job_runs WHERE job = 'purge-sends' AND outcome = 'completed'
        AND finished_at = '2026-06-15 10:02:09.999998+00'"
        ),
        1
    );

    // A clock that is set back shortens a renewed claim, and never brings back an earlier one
    let claim = db.store.claim(run(Job::PurgeSendsOtp)).await.unwrap().unwrap();
    db.set_clock(GRANTED);
    db.store.renew(&claim).await.unwrap();
    db.set_clock(EXPIRED);
    let taken = peer.recover(Job::PurgeSendsOtp).await.unwrap().unwrap();
    db.set_clock(GRANTED);
    rejected(&db.store, &claim).await;
    peer.complete(taken).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_only_the_latest_generation_can_write() {
    let mut db = Fixture::with_effects();
    let peer = db.peer();
    let job = Job::PurgeSends;
    let partition = Run {
        partition: Some("a".to_owned()),
        ..run(job)
    };
    let bystander = db.store.claim(partition.clone()).await.unwrap().unwrap();
    db.store.complete(bystander).await.unwrap();

    let first = db.store.claim(run(job)).await.unwrap().unwrap();
    db.set_clock(EXPIRED);
    let second = peer.recover(job).await.unwrap().unwrap();
    rejected(&db.store, &first).await;
    // The process that lost it can get it back, and its earlier claim still isn't good for anything
    db.set_clock("2026-06-15 10:05:00+00");
    let third = db.store.recover(job).await.unwrap().unwrap();
    assert_eq!([first.generation, second.generation, third.generation], [1, 2, 3]);
    let before = db.snapshot();
    rejected(&db.store, &first).await;
    rejected(&peer, &second).await;
    // Neither does the number alone help another process
    rejected(&peer, &third).await;
    assert_eq!(db.snapshot(), before);
    assert_eq!(db.effects(), [""; 0]);

    db.store.renew(&third).await.unwrap();
    let conn = handler_conn(&db.store, &third).await;
    conn.leased(async || effect(&conn, "current").await).await.unwrap();
    db.store.complete(same(&third)).await.unwrap();
    assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND generation = 3 AND partition IS NULL"), 1);
    assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND generation = 1 AND partition = 'a'"), 1);

    // A run that has ended stays so
    let ended = db.snapshot();
    rejected(&db.store, &third).await;
    let failed = db.store.claim(run(Job::EventCleanup)).await.unwrap().unwrap();
    db.admin.batch_execute("UPDATE job_runs SET generation = 3 WHERE job = 'event-cleanup'").unwrap();
    let failed = Claim {
        generation: 3,
        ..failed
    };
    db.store.fail(same(&failed)).await.unwrap();
    rejected(&db.store, &failed).await;
    // Also while the same process has the same generation of another partition
    let other = Run {
        partition: Some("a".to_owned()),
        ..run(Job::EventCleanup)
    };
    let other = db.store.claim(other).await.unwrap().unwrap();
    rejected(&db.store, &failed).await;
    db.store.complete(other).await.unwrap();
    db.set_clock("2026-06-15 12:00:00+00");
    for job in Job::ALL {
        assert_eq!(peer.recover(job).await, Ok(None));
    }
    assert_eq!(peer.claim(run(job)).await, Ok(None));
    assert!(ended.iter().all(|row| db.snapshot().contains(row)));
    assert_eq!(db.effects(), ["current"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_each_expired_run_goes_to_one_worker_oldest_first() {
    let mut db = Fixture::with_effects();
    let job = Job::PurgeSends;
    let part = |name: &str| Run {
        partition: Some(name.to_owned()),
        ..run(job)
    };
    for (second, name) in [(3, "a"), (1, "b"), (2, "")] {
        db.set_clock(&format!("2026-06-15 10:00:0{second}+00"));
        db.store.claim(part(name)).await.unwrap().unwrap();
    }
    db.set_clock("2026-06-15 10:01:02+00");
    db.store.claim(run(job)).await.unwrap().unwrap();
    db.store.claim(run(Job::EventCleanup)).await.unwrap().unwrap();
    let first = db.peer().recover(job).await.unwrap().unwrap();
    assert_eq!(first.run, part("b"));
    assert_eq!(db.peer().recover(job).await.unwrap().unwrap().run, part(""));
    assert_eq!(db.peer().recover(job).await, Ok(None), "the other has a second left");

    db.set_clock("2026-06-15 10:10:00+00");
    let gate = Arc::new(Barrier::new(12));
    let mut tasks = JoinSet::new();
    for _ in 0..12 {
        let (store, gate) = (db.peer(), Arc::clone(&gate));
        tasks.spawn(async move {
            gate.wait().await;
            let mut runs = Vec::new();
            while let Some(claim) = store.recover(job).await.unwrap() {
                runs.push((claim.run, claim.generation));
            }
            runs
        });
    }
    let runs: Vec<_> = tasks.join_all().await.into_iter().flatten().collect();
    assert_eq!(runs.len(), 4, "{runs:?}");
    assert_eq!(
        runs.iter().cloned().collect::<HashSet<_>>(),
        HashSet::from([(part("a"), 2), (part("b"), 3), (part(""), 3), (run(job), 2),])
    );
    assert_eq!(db.count("job_runs WHERE job = 'event-cleanup' AND generation = 1"), 1);
}

/// What a handler writes is stored under its claim or not at all, so nobody gets the claim while that is under way
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends() {
    let mut db = Fixture::with_effects();
    let peer = db.peer();
    let job = Job::PurgeSends;
    let claim = db.store.claim(run(job)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "first").await?;
        // It doesn't wait for the handler
        db.store.renew(&claim).await.unwrap();
        assert_eq!(peer.recover(job).await, Ok(None));
        // It was let in before the claim expired, and nobody has taken the run since
        db.set_clock("2026-06-15 10:30:00+00");
        effect(&conn, "second").await
    })
    .await
    .unwrap();
    let taken = peer.recover(job).await.unwrap().unwrap();
    assert_eq!(taken.generation, 2);
    assert_eq!(db.effects(), ["first", "second"]);

    // The other way round: the handler comes second, and waits for a takeover that isn't committed yet
    db.set_clock("2026-06-15 11:00:00+00");
    let claim = db.store.claim(run(Job::EventCleanup)).await.unwrap().unwrap();
    for (end, expiry) in [("COMMIT", "2026-06-15 11:00:30+00"), ("ROLLBACK", "2026-06-15 11:01:00+00")] {
        let mut rival = connection(&db.url);
        rival.batch_execute("BEGIN; SELECT 1 FROM job_runs WHERE job = 'event-cleanup' FOR UPDATE").unwrap();
        if end == "COMMIT" {
            rival.batch_execute("UPDATE job_runs SET generation = 2 WHERE job = 'event-cleanup'").unwrap();
        }
        let waiter = tokio::spawn({
            let (store, claim) = (db.store.clone(), same(&claim));
            async move {
                let conn = handler_conn(&store, &claim).await;
                conn.leased(async || effect(&conn, "waited").await).await.is_ok()
            }
        });
        db.until_a_claim_waits().await;
        db.set_clock(expiry);
        rival.batch_execute(end).unwrap();
        assert!(!waiter.await.unwrap(), "{end}");
        db.admin.batch_execute("UPDATE job_runs SET generation = 1 WHERE job = 'event-cleanup'").unwrap();
        db.set_clock("2026-06-15 11:00:00+00");
    }
    assert_eq!(db.effects(), ["first", "second"]);

    // And for the end of a run: the second one doesn't replace the outcome of the first
    let mut rival = connection(&db.url);
    rival
        .batch_execute(
            "BEGIN; UPDATE job_runs SET outcome = 'completed', finished_at = clock_timestamp() WHERE job = 'event-cleanup'",
        )
        .unwrap();
    let waiter = tokio::spawn({
        let (store, claim) = (db.store.clone(), same(&claim));
        async move { store.fail(claim).await }
    });
    db.until_a_claim_waits().await;
    rival.batch_execute("COMMIT").unwrap();
    assert_eq!(waiter.await.unwrap(), Err(JobStoreError::Stale));
    assert_eq!(db.count("job_runs WHERE job = 'event-cleanup' AND outcome = 'completed'"), 1);
}

/// What this process knows itself counts as well, even if the database would still let it write
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_handler_that_was_told_to_stop_writes_nothing_more() {
    let mut db = Fixture::with_effects();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let lease = || lease_of(&db.store, &claim);
    let conn = async |lease: &Lease| db.store.pool.clone().with_lease(Some(lease.clone())).get().await.unwrap();

    let during = lease();
    let on = conn(&during).await;
    let stopped = on.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&on, "during").await?;
        during.lose("synthetic");
        Ok(())
    });
    assert!(stopped.await.is_err(), "it isn't committed");
    let after = on.leased(async || -> Result<(), Error> { panic!("it isn't even tried") });
    assert!(after.await.is_err());
    let conn = conn(&lease()).await;
    conn.leased(async || effect(&conn, "other").await).await.unwrap();

    // And what the database says counts for the process
    db.set_clock(EXPIRED);
    let rejected = lease_of(&db.store, &claim);
    let conn = db.store.pool.clone().with_lease(Some(rejected.clone())).get().await.unwrap();
    assert!(rejected.is_active());
    assert!(conn.leased(async || effect(&conn, "expired").await).await.is_err());
    assert!(!rejected.is_active());
    assert_eq!(db.effects(), ["other"]);
}

/// A process that hangs between two statements would otherwise keep its other locks for as long, also if nobody takes over
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_transaction_that_hangs_is_ended() {
    let mut db = Fixture::without_limits().and_effects();
    let job = Job::PurgeSends;
    let claim = db.store.claim(run(job)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    // The same for the transaction of a claim, which would keep everybody from the job
    db.seed_cursor(Job::EventCleanup);
    let (store, peer) = (db.store.clone(), db.peer());
    let hung_claim = tokio::spawn(async move {
        store
            .transaction(|conn| {
                conn.batch_execute("SELECT 1 FROM job_schedule_cursors WHERE job = 'event-cleanup' FOR UPDATE")?;
                std::thread::sleep(Duration::from_secs(12));
                conn.batch_execute("SELECT 1")
            })
            .await
    });
    let hung = conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "hung").await?;
        let pid = conn.run(session_state).await.0;
        let started = Instant::now();
        db.until(
            "the handler's session is ended",
            14,
            &format!("NOT EXISTS (SELECT FROM pg_stat_activity WHERE pid = {pid})"),
        )
        .await;
        assert!(started.elapsed() > Duration::from_secs(8));
        Ok(())
    });
    assert!(hung.await.is_err(), "the transaction can't be committed");
    assert_eq!(db.effects(), [""; 0]);
    timeout(Duration::from_secs(2), async {
        while peer.claim_due(Job::EventCleanup, &ONCE.parse().unwrap()).await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the cursor is free before the process wakes up");
    assert!(!hung_claim.is_finished());
    assert_eq!(hung_claim.await.unwrap(), Err(JobStoreError::Unavailable));
}

/// What a pooled connection is left with: its process, whether it has a transaction open, and the limits of one
fn session_state(conn: &mut DbConnInner) -> (i32, String) {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Integer)]
        pid: i32,
        #[diesel(sql_type = Text)]
        state: String,
    }
    let row: Row = sql_query(
        "SELECT pg_backend_pid() AS pid, concat_ws(' ', txid_current_if_assigned() IS NOT NULL,
            current_setting('lock_timeout'), current_setting('idle_in_transaction_session_timeout'),
            (SELECT count(*) FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'advisory')) AS state",
    )
    .get_result(conn)
    .unwrap();
    (row.pid, row.state)
}

/// The handler waits for the lock of somebody else, or for a long statement, and nothing else in its process gets a
/// connection any more. Neither keeps its run from being taken over as soon as the claim has expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_an_active_statement_ends_with_the_lease() {
    let times = LeaseTimes {
        length: Duration::from_secs(3),
        renew: [Duration::from_millis(500), Duration::from_secs(1)],
        stop: Duration::from_secs(2),
    };
    let waits = "UPDATE effects SET step = 'changed' WHERE step = 'locked'";
    for db in [Fixture::without_limits(), Fixture::deployment()] {
        stuck_handlers(db, times, &[(Job::PurgeSends, waits), (Job::EventCleanup, "SELECT pg_sleep(30)")]).await;
    }
}

/// The same with the times of production, which takes a minute. Meanwhile the pool of a deployment looks for
/// connections to retire.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "launched explicitly by the JOB-04 fault harness"]
async fn lab_an_active_statement_ends_with_the_lease_of_production() {
    let stuck = |db| stuck_handlers(db, TIMES, &[(Job::EventCleanup, "SELECT pg_sleep(600)")]);
    tokio::join!(stuck(Fixture::without_limits()), stuck(Fixture::deployment()));
}

async fn stuck_handlers(mut db: Fixture, times: LeaseTimes, cases: &[(Job, &'static str)]) {
    db.admin
        .batch_execute("CREATE TABLE effects (step TEXT PRIMARY KEY); INSERT INTO effects VALUES ('locked')")
        .unwrap();
    db.store.times = times;
    let other = PostgresJobStore {
        pool: test_pool(&db.url),
        owner: Uuid::new_v4(),
        ..db.store.clone()
    };
    let mut rival = connection(&db.url);
    rival.batch_execute("BEGIN; SELECT 1 FROM effects WHERE step = 'locked' FOR UPDATE").unwrap();

    for &(job, statement) in cases {
        let (tell, backend) = tokio::sync::oneshot::channel();
        let store = db.store.clone();
        let started = Instant::now();
        let running = tokio::spawn(async move {
            execute(store.clone(), job, store.claim(run(job)), async |_, lease| {
                let conn = store.pool.clone().with_lease(lease).get().await.unwrap();
                let worked = conn.transaction(RevisionScope::Users(Vec::new()), async || {
                    effect(&conn, "partial").await?;
                    tell.send(conn.run(session_state).await.0).unwrap();
                    conn.run(move |conn| conn.batch_execute(statement)).await.map_err(Into::into)
                });
                assert!(worked.await.is_err(), "{job:?}");
                assert!(started.elapsed() >= times.stop, "{job:?} isn't ended before");
                // As most handlers do
                Ok(())
            })
            .await;
        });
        let killed = backend.await.unwrap();
        let mut rest = Vec::new();
        for _ in 1..crate::CONFIG.database_max_conns() {
            rest.push(db.store.pool.get().await.unwrap());
        }

        // No renewal works from now on
        db.admin
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS expiries;
                 CREATE TABLE expiries AS SELECT lease_expires_at AS expiry FROM job_runs WHERE job = '{}'",
                job.key()
            ))
            .unwrap();

        let taken = timeout(times.length + Duration::from_secs(5), async {
            loop {
                if let Some(claim) = other.recover(job).await.unwrap() {
                    break claim;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the run is free");
        // By the limit of the holder, which is earlier than the expiry. So nobody has to wait for more than that.
        assert!(!rest.is_empty() && taken.generation == 2, "{job:?}");
        assert_eq!(
            db.count(&format!(
                "job_runs WHERE job = '{}' AND claimed_at < (SELECT expiry FROM expiries) + interval '0.5 s'",
                job.key()
            )),
            1,
            "{job:?}"
        );
        timeout(Duration::from_secs(1), running).await.expect("the handler goes on").unwrap();
        assert_eq!(db.effects(), ["locked"], "{job:?} is rolled back");
        assert_eq!(db.count(&format!("job_runs WHERE job = '{}' AND outcome IS NULL", job.key())), 1);
        other.complete(taken).await.unwrap();

        // The session is gone, and whoever gets a connection finds it as it should be
        drop(rest);
        let mut all = Vec::new();
        for _ in 0..crate::CONFIG.database_max_conns() {
            all.push(db.store.pool.get().await.unwrap());
        }
        for conn in all {
            let (pid, state) = conn.run(session_state).await;
            assert_ne!(pid, killed);
            assert_eq!(state, "f 0 0 0");
        }
    }
}

/// The limits and the mark are only for the transactions of a job, whichever way they end
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_the_limits_end_with_the_transaction() {
    let mut db = Fixture::without_limits().and_effects();
    db.store.pool = DbPool::job_fault_fixture(&db.url);
    let clean = async || {
        let conn = db.store.pool.get().await.unwrap();
        assert_eq!(conn.run(session_state).await.1, "f 0 0 0");
    };
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    clean().await;
    db.store.renew(&claim).await.unwrap();
    clean().await;
    for works in [true, false] {
        let conn = handler_conn(&db.store, &claim).await;
        let result = conn.transaction(RevisionScope::Users(Vec::new()), async || {
            assert_eq!(conn.run(session_state).await.1, "t 0 10s 1");
            if works {
                Ok(())
            } else {
                Err(Error::new_msg("synthetic"))
            }
        });
        assert_eq!(result.await.is_ok(), works);
        drop(conn);
        clean().await;
    }
}

/// Neither the worker nor PostgreSQL ends the transaction of these holders: each keeps its lease, as that of a process
/// that is frozen. A single poll of somebody else has to do, whatever the transaction is at. Nobody else is hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_holder_that_cannot_act_loses_its_run_at_once() {
    for (is_deployment, mut db) in [(false, Fixture::without_limits()), (true, Fixture::deployment())] {
        db.admin
            .batch_execute(
                "CREATE TABLE gates AS SELECT generate_series(1, 4) AS id;
                 CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS
                     $$ BEGIN PERFORM 1 FROM gates WHERE id = 4 FOR UPDATE; RETURN NULL; END $$",
            )
            .unwrap();
        let mut db = db.and_effects();
        db.admin
            .batch_execute(
                "CREATE CONSTRAINT TRIGGER slow_commit AFTER INSERT ON effects DEFERRABLE INITIALLY DEFERRED
                     FOR EACH ROW WHEN (NEW.step = 'PurgeDuoContexts') EXECUTE FUNCTION slow_commit()",
            )
            .unwrap();
        let mut rival = connection(&db.url);
        rival.batch_execute("BEGIN; SELECT 1 FROM gates WHERE id IN (1, 3, 4) FOR UPDATE").unwrap();
        let mut rival = DbConnInner::Postgresql(rival);
        let rival_pid = session_state(&mut rival).0;
        let mut first_rival = connection(&db.url);
        first_rival.batch_execute("BEGIN; SELECT 1 FROM gates WHERE id = 2 FOR UPDATE").unwrap();

        let stuck = [
            (Job::PurgeSends, "SELECT pg_sleep(60)", "pid = {pid} AND wait_event = 'PgSleep'"),
            (
                Job::PurgeAuthRequests,
                "SELECT 1 FROM gates WHERE id = 1 FOR UPDATE",
                "pid = {pid} AND wait_event_type = 'Lock'",
            ),
            (
                Job::PurgeTrashedCiphers,
                "SELECT 1 FROM gates WHERE id IN (2, 3) ORDER BY id FOR UPDATE",
                "pid = {pid} AND wait_event_type = 'Lock'",
            ),
            (Job::PurgeSendsOtp, "", "pid = {pid} AND state = 'idle in transaction'"),
            (Job::PurgeDuoContexts, "COMMIT", "pid = {pid} AND query = 'COMMIT' AND wait_event_type = 'Lock'"),
        ];
        let mut holders = Vec::new();
        for (job, statement, _) in stuck {
            let store = PostgresJobStore {
                owner: Uuid::new_v4(),
                pool: if is_deployment {
                    deployment_pool(&db.url)
                } else {
                    test_pool(&db.url)
                },
                ..db.store.clone()
            };
            let claim = store.claim(run(job)).await.unwrap().unwrap();
            let (tell, backend) = tokio::sync::oneshot::channel();
            let holder = tokio::spawn(async move {
                let conn = handler_conn(&store, &claim).await;
                conn.transaction(RevisionScope::Users(Vec::new()), async || {
                    effect(&conn, &format!("{job:?}")).await?;
                    tell.send(conn.run(session_state).await.0).unwrap();
                    match statement {
                        "COMMIT" => {}
                        "" => tokio::time::sleep(Duration::from_secs(4)).await,
                        statement => conn.run(|conn| conn.batch_execute(statement)).await?,
                    }
                    Ok(())
                })
                .await
                .is_ok()
            });
            holders.push((job, holder, backend.await.unwrap()));
        }

        // An ended run of each job that would be the first to have expired
        db.admin
            .batch_execute(
                "INSERT INTO job_runs (job, occurrence, owner, lease_expires_at, outcome, finished_at)
                 SELECT job, occurrence + interval '1 s', owner, lease_expires_at - interval '1 min', 'completed', claimed_at
                   FROM job_runs",
            )
            .unwrap();
        // All that looks like one of them, but isn't: the same locks with another class, object, form or database, and a
        // handler whose claim is fine
        let healthy = db
            .store
            .claim(Run {
                occurrence: at("2026-06-15T09:59:00Z"),
                partition: Some("healthy".to_owned()),
                ..run(Job::PurgeSends)
            })
            .await;
        let healthy = handler_conn(&db.store, &healthy.unwrap().unwrap()).await;
        let other_database = format!("{}_other", db.schema);
        db.admin.batch_execute(&format!("CREATE DATABASE {other_database}")).unwrap();
        let mut elsewhere = url::Url::parse(&db.url).unwrap();
        elsewhere.set_path(&other_database);
        elsewhere.set_query(Some("sslmode=disable"));
        let table = sql_query("SELECT 'job_runs'::regclass::oid::bigint AS generation")
            .get_result::<Generation>(&mut db.admin)
            .unwrap()
            .generation;
        let mut decoys = [
            (&db.url, format!("{table} + 1, id")),
            (&db.url, format!("{table}, id + 100")),
            (&db.url, format!("({table}::bigint << 32) + id")),
            (&elsewhere.to_string(), format!("{table}, id")),
        ]
        .map(|(url, lock)| {
            (connection(url), format!("SELECT pg_advisory_xact_lock_shared({lock}) FROM generate_series(1, 20) AS id"))
        });
        for (decoy, locks) in &mut decoys {
            decoy.batch_execute(&format!("BEGIN; {locks}")).unwrap();
        }

        for ((_, _, is_stuck), (job, _, pid)) in stuck.iter().zip(&holders) {
            let is_stuck = is_stuck.replace("{pid}", &pid.to_string());
            db.until(
                &format!("{job:?} is stuck"),
                5,
                &format!("EXISTS (SELECT FROM pg_stat_activity WHERE {is_stuck})"),
            )
            .await;
        }
        first_rival.batch_execute("COMMIT").unwrap();
        let second = format!("(SELECT {} = ANY(pg_blocking_pids({})))", rival_pid, holders[2].2);
        db.until("the second lock is waited for", 5, &second).await;
        // And another schema with the same runs, whose handler has the same ID for its own
        let neighbour = Fixture::without_limits().and_effects();
        let claim = neighbour.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
        let next_door = handler_conn(&neighbour.store, &claim).await;
        let peer = db.peer();
        for (job, ..) in &holders {
            assert_eq!(peer.recover(*job).await, Ok(None), "{job:?} hasn't expired");
        }

        let takeovers = async || {
            effect(&healthy, "healthy").await?;
            db.admin
                .batch_execute(
                    "UPDATE job_runs SET lease_expires_at = '2026-06-15 11:00:00+00' WHERE occurrence < '2026-06-15 10:00:00+00';
                     -- So the one that is asked for expired after those of the other jobs
                     UPDATE job_runs SET lease_expires_at = lease_expires_at - id * interval '1 ms' WHERE outcome IS NULL",
                )
                .unwrap();
            db.set_clock(EXPIRED);
            for (job, holder, _) in holders {
                let started = Instant::now();
                let taken = peer.recover(job).await.unwrap().expect("a single poll takes it");
                assert!(started.elapsed() < Duration::from_secs(1), "{job:?} {:?}", started.elapsed());
                assert_eq!(taken.generation, 2, "{job:?}");
                assert_eq!(peer.recover(job).await, Ok(None));
                assert!(!holder.await.unwrap(), "{job:?} can't store what it has");
                peer.complete(taken).await.unwrap();
            }
            Ok(())
        };
        let kept = healthy.transaction(RevisionScope::Users(Vec::new()), async || {
            let scope = RevisionScope::Users(Vec::new());
            next_door.transaction(scope, takeovers).await
        });
        kept.await.expect("a handler with a claim isn't hit");
        assert_eq!(db.effects(), ["healthy"]);
        assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND generation = 2"), 5);
        assert_eq!(db.count("job_runs WHERE outcome IS NULL AND generation = 1"), 1);
        for (decoy, locks) in &mut decoys {
            decoy.batch_execute("COMMIT").unwrap_or_else(|error| panic!("{locks}: {error}"));
        }
        drop(decoys);
        db.admin.batch_execute(&format!("DROP DATABASE {other_database} WITH (FORCE)")).unwrap();
    }
}

/// Holds up whoever closes a session, after it has found it and before it does so
fn hold_up_ends(db: &mut Fixture) -> PgConnection {
    db.admin
        .batch_execute(
            "CREATE TABLE gate AS SELECT 1 AS id;
             CREATE FUNCTION pg_terminate_backend(pid INTEGER) RETURNS boolean LANGUAGE plpgsql AS
                 $$ BEGIN PERFORM 1 FROM gate FOR SHARE; RETURN pg_catalog.pg_terminate_backend(pid); END $$",
        )
        .unwrap();
    let mut gate = connection(&db.url);
    gate.batch_execute("BEGIN; SELECT 1 FROM gate FOR UPDATE").unwrap();
    gate
}

const ENDS: &str = "SELECT pg_terminate_backend(pid)";

/// The transaction of a handler ends right after it was found, and its connection goes back to the pool. Whoever waits for
/// one must not get it while it can still be closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_connection_that_went_back_is_not_closed() {
    // The second one gives up waiting for the lock, so it can't say whether its session will be closed
    for (options, waits) in [("", true), (" -clock_timeout=100", false)] {
        let mut db = Fixture::with_options(options).and_effects();
        let taker = db.peer();
        db.store.pool = DbPool::job_fault_fixture(&db.url);
        let mut gate = hold_up_ends(&mut db);
        let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
        let conn = handler_conn(&db.store, &claim).await;
        let found = conn.run(session_state).await.0;
        let mut takeover = None;
        conn.transaction(RevisionScope::Users(Vec::new()), async || {
            effect(&conn, "stored").await?;
            db.set_clock(EXPIRED);
            takeover = Some(tokio::spawn(async move { taker.recover(Job::PurgeSends).await }));
            db.until_it_waits(ENDS).await;
            Ok(())
        })
        .await
        .expect("the run is still that of this claim");
        drop(conn);
        let pool = db.store.pool.clone();
        let mut request = tokio::spawn(async move { pool.get().await.unwrap() });
        let request = if waits {
            db.until_it_waits("SELECT 1 FROM job_runs").await;
            assert!(!request.is_finished(), "the only connection isn't back yet");
            gate.batch_execute("COMMIT").unwrap();
            request.await.unwrap()
        } else {
            let request = timeout(Duration::from_secs(10), &mut request).await.expect("it doesn't wait for the other");
            gate.batch_execute("COMMIT").unwrap();
            request.unwrap()
        };
        assert_eq!(takeover.unwrap().await.unwrap().unwrap().unwrap().generation, 2);
        let given = request.run(session_state).await.0;
        assert_ne!(given, found);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(request.run(session_state).await.0, given, "the request keeps it");
        assert_eq!(db.effects(), ["stored"]);
    }
}

/// A session doesn't have to be gone as soon as PostgreSQL was asked to close it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_takeover_waits_for_a_session_that_ends_late() {
    let mut db = Fixture::without_limits().and_effects();
    db.admin
        .batch_execute(
            "CREATE FUNCTION pg_terminate_backend(pid INTEGER) RETURNS boolean LANGUAGE sql AS 'SELECT true'",
        )
        .unwrap();
    let taker = db.peer();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    let result = conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "open").await?;
        let pid = conn.run(session_state).await.0;
        db.set_clock(EXPIRED);
        let takeover = tokio::spawn(async move { taker.recover(Job::PurgeSends).await });
        db.until_it_waits("WITH expired").await;
        db.admin.batch_execute(&format!("SELECT pg_catalog.pg_terminate_backend({pid})")).unwrap();
        assert_eq!(takeover.await.unwrap().unwrap().unwrap().generation, 2);
        Ok(())
    });
    assert!(result.await.is_err());
    assert_eq!(db.effects(), [""; 0]);
}

/// Adds a run that nobody works on, whose claim expired this many milliseconds after that of `run`
fn lose_later(db: &mut Fixture, name: &str, later: i32) -> Run {
    db.admin
        .batch_execute(&format!(
            "INSERT INTO job_runs (job, occurrence, partition, owner, lease_expires_at)
             SELECT job, occurrence, '{name}', owner, lease_expires_at + {later} * interval '1 ms'
               FROM job_runs WHERE job = 'purge-sends' AND partition IS NULL"
        ))
        .unwrap();
    Run {
        partition: Some(name.to_owned()),
        ..run(Job::PurgeSends)
    }
}

/// Runs that are free are no reason to leave the first one to a holder that is stuck, however many more there are
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_stuck_holder_is_not_passed_over_for_later_runs() {
    let mut db = Fixture::without_limits().and_effects();
    let peer = db.peer();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    let (tell, backend) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn(async move {
        let stuck = conn.transaction(RevisionScope::Users(Vec::new()), async || {
            effect(&conn, "stuck").await?;
            tell.send(conn.run(session_state).await.0).unwrap();
            conn.run(|conn| conn.batch_execute("SELECT pg_sleep(3600)")).await?;
            Ok(())
        });
        stuck.await.is_ok()
    });
    let pid = backend.await.unwrap();
    let sleeps = format!("EXISTS (SELECT FROM pg_stat_activity WHERE pid = {pid} AND wait_event = 'PgSleep')");
    db.until("the holder is stuck", 5, &sleeps).await;
    let mut later = vec![lose_later(&mut db, "0", 1)];
    assert_eq!(peer.recover(Job::PurgeSends).await, Ok(None), "none has expired");

    db.set_clock("2026-06-15 10:02:00+00");
    let mut order = Vec::new();
    for poll in 1..=8 {
        later.push(lose_later(&mut db, &poll.to_string(), poll + 1));
        let taken = peer.recover(Job::PurgeSends).await.unwrap().unwrap();
        assert_eq!(taken.generation, 2);
        order.push(taken.run.clone());
        // This one has the expiry that the later ones go by
        if taken.run.partition.is_none() {
            db.admin
                .batch_execute(&format!(
                    "UPDATE job_runs SET lease_expires_at = '{EXPIRED}', outcome = 'completed', finished_at = now()
                      WHERE partition IS NULL"
                ))
                .unwrap();
        }
    }
    // So that this ends, even if nobody has closed it
    db.admin.batch_execute(&format!("SELECT pg_terminate_backend({pid})")).unwrap();
    later.insert(0, run(Job::PurgeSends));
    assert_eq!(order, later[..8]);
    assert!(!holder.await.unwrap());
    assert_eq!(db.effects(), [""; 0]);
}

/// A session can be closed by its own role, and else by one with `pg_signal_backend`. A run that can't be taken without it
/// is tried first each time, and doesn't keep those that expired later from being taken, be they free or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_takeover_says_if_it_may_not_end_a_session() {
    let mut db = Fixture::deployment().and_effects();
    let role = format!("{}_other", db.schema);
    let url = db.role_url(&role);
    let other = PostgresJobStore {
        pool: test_pool(&url),
        ..db.peer()
    };
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    let result = conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "open").await?;
        let stuck = lose_later(&mut db, "stuck", 1);
        let free = lose_later(&mut db, "free", 2);
        let id = db.count("(SELECT generate_series(1, id) FROM job_runs WHERE partition = 'stuck') AS id");
        let mut own = connection(&url);
        own.batch_execute(&format!(
            "BEGIN; SELECT pg_advisory_xact_lock_shared('job_runs'::regclass::oid::integer, {id});
             SELECT 1 FROM job_runs WHERE id = {id} FOR KEY SHARE"
        ))
        .unwrap();
        db.set_clock("2026-06-15 10:02:00+00");
        for later in [stuck, free] {
            assert_eq!(other.recover(Job::PurgeSends).await.unwrap().unwrap().run, later);
        }
        assert!(own.batch_execute("SELECT 1").is_err(), "the session of its own role is closed");
        assert_eq!(other.recover(Job::PurgeSends).await, Err(JobStoreError::NotPermitted));
        conn.run(|conn| conn.batch_execute("SELECT 1")).await.expect("it is still open");
        db.admin.batch_execute(&format!("GRANT pg_signal_backend TO {role}")).unwrap();
        let taken = other.recover(Job::PurgeSends).await.unwrap().unwrap();
        assert_eq!((taken.run, taken.generation), (run(Job::PurgeSends), 2));
        Ok(())
    });
    assert!(result.await.is_err());
    assert_eq!(db.effects(), [""; 0]);
}

/// The same if the session was asked to end and doesn't, which a takeover finds out after ten seconds
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_session_that_does_not_end_keeps_only_its_own_run() {
    let mut db = Fixture::without_limits().and_effects();
    let peer = db.peer();
    db.admin
        .batch_execute(
            "CREATE FUNCTION pg_terminate_backend(pid INTEGER) RETURNS boolean LANGUAGE sql AS 'SELECT true'",
        )
        .unwrap();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let mut holder = connection(&db.url);
    holder.batch_execute("BEGIN; SELECT 1 FROM job_runs FOR KEY SHARE").unwrap();
    let free = lose_later(&mut db, "free", 1);
    db.set_clock("2026-06-15 10:02:00+00");
    assert_eq!(peer.recover(Job::PurgeSends).await.unwrap().unwrap().run, free);
    holder.batch_execute("COMMIT").unwrap();
    assert_eq!(peer.recover(Job::PurgeSends).await.unwrap().unwrap().run, claim.run);
}

/// A server whose database has become that of another deployment gets no connection. So it takes nothing and ends nothing,
/// and is in nobody's way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_server_of_another_deployment_takes_nothing() {
    // The identity is that of a whole database, so this has one of its own
    let mut outer = Fixture::new();
    let database = format!("{}_deployment", outer.schema);
    outer.admin.batch_execute(&format!("CREATE DATABASE {database}")).unwrap();
    let mut url = url::Url::parse(&outer.url).unwrap();
    url.set_path(&database);
    url.set_query(Some("sslmode=disable"));
    {
        let mut db = Fixture::at(url.as_str(), "").and_effects();
        let mut open = |deployment: &str| {
            db.admin
                .batch_execute(&format!(
                    "COMMENT ON DATABASE {database} IS 'vaultwarden deployment {deployment}';
                     ALTER DATABASE {database} SET search_path = {}, pg_catalog",
                    db.schema
                ))
                .unwrap();
            PostgresJobStore {
                pool: DbPool::open_deployment(&bootstrap::WriterUrl::parse(url.as_str()).unwrap(), deployment).unwrap(),
                ..db.peer()
            }
        };
        let (stranger, peer) = (open("before"), open("after"));
        let of_stranger = stranger.pool.get().await.unwrap().run(session_state).await.0;
        let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
        let conn = handler_conn(&db.store, &claim).await;
        let result = conn.transaction(RevisionScope::Users(Vec::new()), async || {
            effect(&conn, "open").await?;
            let free = lose_later(&mut db, "free", 1);
            db.set_clock("2026-06-15 10:02:00+00");
            db.admin.batch_execute(&format!("SELECT pg_catalog.pg_terminate_backend({of_stranger})")).unwrap();
            assert_eq!(stranger.recover(Job::PurgeSends).await, Err(JobStoreError::Unavailable));
            conn.run(|conn| conn.batch_execute("SELECT 1")).await.expect("it is still open");
            for next in [run(Job::PurgeSends), free] {
                assert_eq!(peer.recover(Job::PurgeSends).await.unwrap().unwrap().run, next);
            }
            Ok(())
        });
        assert!(result.await.is_err());
        assert_eq!(db.effects(), [""; 0]);
    }
    outer.admin.batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)")).unwrap();
}

/// So a worker that hangs can't keep the others from a run or from a job for longer
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_the_store_waits_ten_seconds_for_a_lock() {
    let mut db = Fixture::without_limits().and_effects();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    db.admin.batch_execute("BEGIN; SELECT 1 FROM job_runs FOR UPDATE").unwrap();
    let started = Instant::now();
    assert!(db.store.renew(&claim).await.is_err());
    assert!((9..13).contains(&started.elapsed().as_secs()), "{:?}", started.elapsed());
    db.admin.batch_execute("COMMIT").unwrap();
}

/// Either the renewal is first, and the takeover finds a claim that is fine. Or the takeover is, and the renewal is too late.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_renewal_and_a_takeover_wait_for_each_other() {
    let mut db = Fixture::without_limits().and_effects();
    let peer = db.peer();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "renewed").await?;
        // A renewal that found the claim in time, and isn't committed when that expires
        let mut renewal = connection(&db.url);
        renewal
            .batch_execute(&format!(
                "BEGIN; UPDATE job_runs SET lease_expires_at = '{EXPIRED}'::timestamptz + interval '1 min'"
            ))
            .unwrap();
        db.set_clock(EXPIRED);
        let (taker, job) = (peer.clone(), claim.run.job);
        let takeover = tokio::spawn(async move { taker.recover(job).await });
        db.until_it_waits("SELECT id, occurrence, retry_at IS NOT NULL").await;
        renewal.batch_execute("COMMIT").unwrap();
        assert_eq!(takeover.await.unwrap(), Ok(None));
        Ok(())
    })
    .await
    .expect("its session isn't closed");

    let mut gate = hold_up_ends(&mut db);
    let stuck = conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "late").await?;
        db.set_clock("2026-06-15 10:02:10+00");
        let (taker, job) = (peer.clone(), claim.run.job);
        let takeover = tokio::spawn(async move { taker.recover(job).await });
        db.until_it_waits(ENDS).await;
        let (store, late) = (db.store.clone(), same(&claim));
        let renewal = tokio::spawn(async move { store.renew(&late).await });
        db.until_it_waits("WITH claim").await;
        gate.batch_execute("COMMIT").unwrap();
        // Nor do they wait for each other at the same time
        assert_eq!(takeover.await.unwrap().unwrap().unwrap().generation, 2);
        assert_eq!(renewal.await.unwrap(), Err(JobStoreError::Stale));
        Ok(())
    });
    assert!(stuck.await.is_err());
    assert_eq!(db.effects(), ["renewed"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_long_handler_keeps_its_claim_and_a_lost_one_records_nothing() {
    let mut db = Fixture::new();
    db.store.times = LeaseTimes {
        length: Duration::from_millis(1500),
        renew: [Duration::from_millis(300), Duration::from_millis(600)],
        stop: Duration::from_millis(1200),
    };
    let peer = db.peer();
    let job = Job::PurgeSends;
    execute(db.store.clone(), job, db.store.claim(run(job)), async |_, lease| {
        let conn = db.store.pool.clone().with_lease(lease).get().await.unwrap();
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(peer.recover(job).await, Ok(None));
            assert!(conn.may_continue().await);
        }
        Ok(())
    })
    .await;
    assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND generation = 1"), 1);

    let job = Job::EventCleanup;
    execute(db.store.clone(), job, db.store.claim(run(job)), async |_, lease| {
        let lease = lease.unwrap();
        db.admin.batch_execute("UPDATE job_runs SET generation = 2 WHERE job = 'event-cleanup'").unwrap();
        while lease.is_active() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await;
    assert_eq!(db.count("job_runs WHERE job = 'event-cleanup' AND outcome IS NULL AND generation = 2"), 1);

    // It can't ask whether it still has the claim, so it stops before it is done
    let job = Job::PurgeSendsOtp;
    execute(db.store.clone(), job, db.store.claim(run(job)), async |_, lease| {
        let conn = db.store.pool.clone().with_lease(lease.clone()).get().await.unwrap();
        assert!(
            conn.run(|conn| sql_query("SELECT pg_terminate_backend(pg_backend_pid())").execute(conn)).await.is_err()
        );
        assert!(!conn.may_continue().await);
        assert!(!lease.unwrap().is_active());
        Ok(())
    })
    .await;
    assert_eq!(db.count("job_runs WHERE job = 'purge-sends-otp' AND outcome IS NULL AND generation = 1"), 1);
}

#[test]
#[ignore = "requires a disposable PostgreSQL test database"]
fn job04_the_second_migration_is_all_or_nothing_and_older_builds_refuse_it() {
    let mut db = Fixture::new();
    let drop_all = "DROP TABLE job_pending_effects; DROP TABLE job_runs; DROP TABLE job_schedule_cursors; DROP TABLE IF EXISTS job_store_migrations";
    db.admin.batch_execute(drop_all).unwrap();
    let mut conn = DbConnInner::Postgresql(connection(&db.url));

    // Both are new, and the second one can't be applied
    let broken = Migration {
        version: MIGRATIONS[1].version,
        sql: "ALTER TABLE job_runs ADD COLUMN half INTEGER; SELECT 1 / 0;",
    };
    let first = &MIGRATIONS[..1];
    let with_broken = [
        Migration {
            ..MIGRATIONS[0]
        },
        broken,
    ];
    assert!(matches!(migrate_to(&mut conn, &with_broken), Err(MigrationError::Failed(_))));
    assert_eq!(db.count("pg_tables WHERE schemaname = current_schema() AND tablename LIKE 'job_%'"), 0);

    // Another server can be the writer later, so this isn't a failure of the migration
    conn.batch_execute("SET default_transaction_read_only = on").unwrap();
    assert!(matches!(migrate(&mut conn), Err(MigrationError::NotWriter)));
    conn.batch_execute("RESET default_transaction_read_only").unwrap();

    // From a build that only knew the first one, with a claim that is under way and one that has ended
    migrate_to(&mut conn, first).unwrap();
    db.admin
        .batch_execute(
            "INSERT INTO job_runs (job, occurrence, owner) VALUES ('purge-sends', now(), gen_random_uuid());
             INSERT INTO job_runs (job, occurrence, owner, outcome, finished_at)
             VALUES ('event-cleanup', now(), gen_random_uuid(), 'completed', now())",
        )
        .unwrap();
    assert!(matches!(migrate_to(&mut conn, &with_broken), Err(MigrationError::Failed(_))));
    assert_eq!(db.count("job_store_migrations"), 1);
    assert_eq!(db.count("pg_attribute WHERE attrelid = 'job_runs'::regclass AND attname = 'half'"), 0);
    migrate_to(&mut conn, &MIGRATIONS[..2]).unwrap();
    assert_eq!(db.count("job_store_migrations"), 2);
    assert_eq!(db.count(
        "job_runs WHERE outcome IS NULL AND lease_expires_at - clock_timestamp() BETWEEN INTERVAL '50 s' AND INTERVAL '60 s'"
    ), 1, "its worker has one lease to end");
    assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND lease_expires_at IS NULL"), 1);

    let before = db.snapshot();
    let refused = migrate_to(&mut conn, first);
    assert!(matches!(refused, Err(MigrationError::Unknown(versions)) if versions == [MIGRATIONS[1].version]));
    assert_eq!(db.snapshot(), before);
    // Should it go on regardless, it can't create a claim that never expires
    assert!(
        db.admin
            .batch_execute("INSERT INTO job_runs (job, occurrence, owner) VALUES ('x', now(), gen_random_uuid())")
            .is_err()
    );

    db.admin
        .batch_execute(include_str!(
            "../../../../migrations/job-store-postgresql/2027-01-02-180000_lease_job_runs/down.sql"
        ))
        .unwrap();
    assert_eq!(db.count("job_store_migrations"), 1);
    migrate(&mut conn).unwrap();
    assert!(MIGRATIONS.is_sorted_by_key(|migration| migration.version));
}

/// What one job finds to do: two rows of its table, which it handles one after the other or both at once
struct Work {
    job: Job,
    table: &'static str,
    seed: &'static str,
    /// Tells a row that is still to be handled
    due: &'static str,
    /// A folder for each row, with what has to go with it
    files: Option<&'static str>,
    mails: usize,
    events: i64,
    /// What is done of it if the claim is lost in the transaction for the first row: due rows, folders and mails that
    /// are left. `None` if it only has one transaction.
    lost_after_first: Option<(i64, usize, usize)>,
    /// The same for what is left due after its first mail
    lost_in_first_mail: Option<i64>,
}

const IDS: [&str; 2] = ["11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222"];

/// `$id` is each of the two, and `$user` the account
#[rustfmt::skip]
const WORK: [Work; 10] = [
    Work {
        job: Job::PurgeSends, table: "sends", due: "deletion_date < now()", files: Some("sends"), mails: 0, events: 2,
        seed: "INSERT INTO sends (uuid, user_uuid, name, atype, data, akey, access_count, creation_date, revision_date,
            deletion_date, disabled, hide_email) VALUES ('$id', '$user', 'n', 1, '{}', 'k', 0, now(), now(), now() - interval '1 day', false, false);",
        lost_after_first: Some((1, 2, 0)),
        lost_in_first_mail: None,
    },
    Work {
        job: Job::PurgeTrashedCiphers, table: "ciphers", due: "true", files: Some("attachments"), mails: 0, events: 0,
        seed: "INSERT INTO ciphers (uuid, user_uuid, atype, name, data, created_at, updated_at, deleted_at)
            VALUES ('$id', '$user', 2, 'n', '{}', now(), now(), now() - interval '9 days');
            INSERT INTO attachments (id, cipher_uuid, file_name, file_size) VALUES ('file-$id', '$id', 'n', 1);",
        lost_after_first: Some((1, 2, 0)),
        lost_in_first_mail: None,
    },
    Work {
        job: Job::SendIncomplete2faNotifications, table: "twofactor_incomplete", due: "true", files: None, mails: 2, events: 0,
        seed: "INSERT INTO twofactor_incomplete (user_uuid, device_uuid, device_name, login_time, ip_address)
            VALUES ('$user', '$id', 'n', now() - interval '1 day', '192.0.2.1');",
        // Sent before its row goes, as always
        lost_after_first: Some((1, 0, 1)),
        lost_in_first_mail: Some(2),
    },
    Work {
        job: Job::EmergencyRequestTimeout, table: "emergency_access", due: "status = 3", files: None, mails: 4, events: 0,
        seed: "INSERT INTO emergency_access (uuid, grantor_uuid, grantee_uuid, atype, status, wait_time_days,
            recovery_initiated_at, updated_at, created_at) VALUES ('$id', '$user', '$user', 0, 3, 7, now() - interval '8 days', now(), now());",
        lost_after_first: Some((1, 0, 0)),
        lost_in_first_mail: Some(0),
    },
    Work {
        job: Job::EmergencyNotificationReminder, table: "emergency_access", due: "last_notification_at IS NULL", files: None, mails: 2, events: 0,
        seed: "INSERT INTO emergency_access (uuid, grantor_uuid, grantee_uuid, atype, status, wait_time_days,
            recovery_initiated_at, updated_at, created_at) VALUES ('$id', '$user', '$user', 0, 3, 7, now() - interval '156 hours', now(), now());",
        lost_after_first: Some((1, 0, 1)),
        lost_in_first_mail: Some(2),
    },
    Work {
        job: Job::PurgeAuthRequests, table: "auth_requests", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO auth_requests (uuid, user_uuid, request_device_identifier, device_type, request_ip, access_code, public_key, creation_date)
            VALUES ('$id', '$user', 'd', 9, '192.0.2.1', 'c', 'k', now() - interval '1 day');",
        lost_after_first: None,
        lost_in_first_mail: None,
    },
    Work {
        job: Job::PurgeDuoContexts, table: "twofactor_duo_ctx", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO twofactor_duo_ctx (state, user_email, nonce, exp) VALUES ('$id', 'e', 'n', 1);",
        lost_after_first: None,
        lost_in_first_mail: None,
    },
    Work {
        job: Job::EventCleanup, table: "event", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO event (uuid, event_type, event_date) VALUES ('$id', 1007, now() - interval '9 days');",
        lost_after_first: None,
        lost_in_first_mail: None,
    },
    Work {
        job: Job::PurgeIncompleteSsoAuth, table: "sso_auth", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO sso_auth (state, client_challenge, nonce, redirect_uri, created_at) VALUES ('$id', 'c', 'n', 'u', now() - interval '1 day');",
        lost_after_first: None,
        lost_in_first_mail: None,
    },
    Work {
        job: Job::PurgeSendsOtp, table: "sends_otp", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO sends (uuid, user_uuid, name, atype, data, akey, access_count, creation_date, revision_date,
            deletion_date, disabled, hide_email) VALUES ('$id', '$user', 'n', 0, '{}', 'k', 0, now(), now(), now() + interval '9 days', false, false);
            INSERT INTO sends_otp (send_uuid, email, code, creation_date, revision_date, expiration_date)
            VALUES ('$id', 'e', 'c', now(), now(), now() - interval '1 day');",
        lost_after_first: None,
        lost_in_first_mail: None,
    },
];

/// The real handlers on the real schema. The harness gives it an empty database, and the settings that turn all on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "launched explicitly by the JOB-04 fault harness"]
async fn lab_every_handler_writes_only_under_its_claim() {
    use crate::{CONFIG, db::models::User};

    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        value: String,
    }

    let folder = PathBuf::from(CONFIG.data_folder());
    let mails = || fs::read_dir(folder.join("mail")).unwrap().count();
    let store = PostgresJobStore::new(DbPool::from_config(|_| (), Incompatible::Refuse).unwrap());
    let mut admin = connection(&CONFIG.database_url());
    migrate(&mut DbConnInner::Postgresql(connection(&CONFIG.database_url()))).unwrap();
    let peer = PostgresJobStore {
        owner: Uuid::new_v4(),
        ..store.clone()
    };
    let mut user = User::new("jobs@example.com", None);
    user.save(&store.pool.get().await.unwrap()).await.unwrap();
    assert_eq!(WORK.map(|work| work.job), Job::ALL);

    let rows = |admin: &mut PgConnection| {
        let tables = [
            "sends",
            "ciphers",
            "attachments",
            "twofactor_incomplete",
            "emergency_access",
            "auth_requests",
            "twofactor_duo_ctx",
            "event",
            "sso_auth",
            "sends_otp",
            "job_pending_effects",
            "users",
        ];
        let all =
            tables.map(|table| format!("SELECT '{table} ' || t.xmin || ' ' || t::text AS value FROM {table} AS t"));
        sql_query(all.join(" UNION ALL ") + " ORDER BY value")
            .load::<Row>(admin)
            .unwrap()
            .into_iter()
            .map(|row| row.value)
            .collect::<Vec<_>>()
    };
    let count = |admin: &mut PgConnection, from: &str| {
        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type = BigInt)]
            count: i64,
        }
        sql_query(format!("SELECT count(*) FROM {from}")).get_result::<Count>(admin).unwrap().count
    };
    let seed = |admin: &mut PgConnection, work: &Work| {
        admin
            .batch_execute(
                "TRUNCATE sends, ciphers, attachments, twofactor_incomplete, emergency_access, auth_requests,
                 twofactor_duo_ctx, event, sso_auth, sends_otp, job_runs, job_pending_effects CASCADE",
            )
            .unwrap();
        fs::remove_dir_all(folder.join("mail")).unwrap();
        fs::create_dir(folder.join("mail")).unwrap();
        for id in IDS {
            admin.batch_execute(&work.seed.replace("$id", id).replace("$user", &user.uuid)).unwrap();
            if let Some(files) = work.files {
                fs::create_dir_all(folder.join(files).join(id)).unwrap();
                fs::write(folder.join(files).join(id).join(format!("file-{id}")), "synthetic").unwrap();
            }
        }
    };
    let files = |work: &Work| {
        let left = |id: &&str| folder.join(work.files.unwrap_or("none")).join(id).join(format!("file-{id}")).exists();
        IDS.iter().filter(|id| left(id)).count()
    };

    for work in &WORK {
        let job = work.job;
        let due = format!("{} WHERE {}", work.table, work.due);
        let run_under = async |store: &PostgresJobStore, claim: &Claim| {
            job.run(store.pool.clone().with_lease(store.lease(claim, Instant::now()))).await
        };
        seed(&mut admin, work);
        let stale = store.claim(run(job)).await.unwrap().unwrap();
        admin.batch_execute("UPDATE job_runs SET lease_expires_at = clock_timestamp()").unwrap();
        let taken = peer.recover(job).await.unwrap().unwrap();
        let before = rows(&mut admin);
        assert!(run_under(&store, &stale).await.is_err(), "{job:?} hid a failed lease check");
        assert_eq!(rows(&mut admin), before, "{job:?} wrote without a claim");
        assert_eq!((count(&mut admin, &due), mails(), files(work)), (2, 0, work.files.map_or(0, |_| 2)), "{job:?}");

        run_under(&peer, &taken).await.unwrap();
        assert_eq!((count(&mut admin, &due), mails(), files(work)), (0, work.mails, 0), "{job:?}");
        assert_eq!(count(&mut admin, "event"), work.events, "{job:?}");
        peer.complete(taken).await.unwrap();

        if let Some(lost) = work.lost_after_first {
            seed(&mut admin, work);
            admin
                .batch_execute(&format!(
                    "CREATE FUNCTION lose_claim() RETURNS trigger LANGUAGE plpgsql AS
                     $$ BEGIN UPDATE job_runs SET generation = generation + 1; RETURN NULL; END $$;
                     CREATE TRIGGER lose_claim AFTER UPDATE OR DELETE ON {} FOR EACH ROW EXECUTE FUNCTION lose_claim()",
                    work.table
                ))
                .unwrap();
            let claim = store.claim(run(job)).await.unwrap().unwrap();
            assert!(run_under(&store, &claim).await.is_err(), "{job:?} hid a failed lease check");
            admin.batch_execute("DROP FUNCTION lose_claim() CASCADE").unwrap();
            assert_eq!((count(&mut admin, &due), files(work), mails()), lost, "{job:?} went on without its claim");
            assert_eq!(count(&mut admin, "event"), i64::from(job == Job::PurgeSends), "{job:?}");
        }

        // The mail program waits for as long as this file exists, and the claim is lost in the meantime
        if let Some(left) = work.lost_in_first_mail {
            seed(&mut admin, work);
            let hold = folder.join("hold");
            fs::write(&hold, "").unwrap();
            let claim = store.claim(run(job)).await.unwrap().unwrap();
            let (result, ()) = tokio::join!(run_under(&store, &claim), async {
                while mails() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                admin.batch_execute("UPDATE job_runs SET generation = generation + 1").unwrap();
                fs::remove_file(&hold).unwrap();
            });
            assert!(result.is_err());
            assert_eq!((count(&mut admin, &due), mails()), (left, 1), "{job:?} went on after its mail");
        }
    }
}

/// One operation on a run that the harness has prepared, whose connection is lost at a point of its choice. Each has a
/// process of its own, see `DbPool::job_fault_fixture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "launched explicitly by the JOB-04 fault harness"]
async fn lab_connection_loss() {
    let var = |name: &str| std::env::var(name).unwrap();
    let mut store = PostgresJobStore::new(DbPool::job_fault_fixture(&var("VW_JOB03_TEST_DATABASE_URL")));
    store.owner = var("VW_JOB04_OWNER").parse().unwrap();
    let claim = || Claim {
        run: run(Job::PurgeDuoContexts),
        generation: 1,
    };
    let result = match var("VW_JOB04_OPERATION").as_str() {
        "recover" => {
            let mut result = Ok(());
            let mut taken_over = false;
            let ran = AtomicBool::new(false);
            let claim = async {
                let taken = store.recover(Job::PurgeDuoContexts).await;
                taken_over = matches!(taken, Ok(Some(_)));
                result = taken.as_ref().map(|_| ()).map_err(|error| *error);
                taken
            };
            execute(store.clone(), Job::PurgeDuoContexts, claim, async |_, _| {
                ran.store(true, Ordering::Relaxed);
                Ok(())
            })
            .await;
            assert_eq!(ran.load(Ordering::Relaxed), taken_over, "the handler runs exactly if the takeover is certain");
            result
        }
        "renew" => store.renew(&claim()).await,
        "complete" => store.complete(claim()).await,
        operation => unreachable!("unknown operation {operation}"),
    };
    assert_eq!(format!("{result:?}"), var("VW_JOB04_EXPECTED"));
}

/// The times of production divided by ten
const TENTH: LeaseTimes = LeaseTimes {
    length: Duration::from_secs(6),
    renew: [Duration::from_secs(2), Duration::from_secs(4)],
    stop: Duration::from_secs(5),
};

/// What a replica of the drill does with a run, and how it tells the harness
#[derive(Clone)]
struct Replica {
    store: PostgresJobStore,
    controls: PathBuf,
    name: String,
}

impl Replica {
    fn control(&self, name: &str) -> PathBuf {
        self.controls.join(format!("{}-{name}", self.name))
    }

    fn report(&self, name: &str, content: &str) {
        // The harness must not see it before it is complete
        let partial = self.control("partial").with_extension(Uuid::new_v4().to_string());
        fs::write(&partial, content).unwrap();
        fs::rename(partial, self.control(name)).unwrap();
    }

    async fn go(&self, name: &str) {
        timeout(Duration::from_secs(60), async {
            while !self.control(name).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the harness goes on");
    }

    async fn handle(self, job: Job, lease: Option<Lease>) -> crate::api::EmptyResult {
        let lease = lease.unwrap();
        let (owner, generation) = (self.store.owner, lease.generation());
        let claim = Claim {
            run: lease.run().clone(),
            generation,
        };
        let id = format!("{}-g{generation}", job.key());
        let conn = self.store.pool.clone().with_lease(Some(lease.clone())).get().await?;
        let effect = async |conn: &DbConn, step: &str| {
            use crate::error::MapResult;
            conn.run(|conn| {
                sql_query("INSERT INTO job04_effects (job, owner, generation, step) VALUES ($1, $2::uuid, $3, $4)")
                    .bind::<Text, _>(job.key())
                    .bind::<Text, _>(owner.to_string())
                    .bind::<BigInt, _>(generation)
                    .bind::<Text, _>(step)
                    .execute(conn)
            })
            .await
            .map_res("synthetic")
        };
        match (job, generation) {
            (Job::PurgeAuthRequests, _) => conn.leased(async || effect(&conn, "quick").await).await,
            // Is paused in the middle of a transaction: between two statements, in one, or while one waits for two locks
            (Job::PurgeTrashedCiphers | Job::PurgeSendsOtp | Job::PurgeIncompleteSsoAuth, 1) => {
                let result = conn
                    .transaction(RevisionScope::Users(Vec::new()), async || {
                        effect(&conn, "half").await?;
                        self.report(&format!("{id}-started"), &conn.run(session_state).await.0.to_string());
                        match job {
                            Job::PurgeSendsOtp => conn.run(|conn| conn.batch_execute("SELECT pg_sleep(60)")).await?,
                            Job::PurgeIncompleteSsoAuth => {
                                let locks = "SELECT 1 FROM job04_gates ORDER BY id FOR UPDATE";
                                conn.run(|conn| conn.batch_execute(locks)).await?;
                            }
                            _ => self.go(&format!("{id}-go")).await,
                        }
                        effect(&conn, "rest").await
                    })
                    .await;
                self.report(
                    &format!("{id}-result"),
                    if result.is_ok() {
                        "stored"
                    } else {
                        "rejected"
                    },
                );
                result
            }
            // Is cut off from the database
            (Job::EventCleanup, 1) => {
                conn.leased(async || effect(&conn, "first").await).await?;
                self.report(&format!("{id}-started"), "");
                while lease.is_active() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                self.report(&format!("{id}-stopped"), "");
                let late = conn.leased(async || effect(&conn, "late").await).await;
                assert!(late.is_err());
                Ok(())
            }
            _ => {
                conn.leased(async || effect(&conn, "first").await).await?;
                self.report(&format!("{id}-started"), "");
                self.go(&format!("{id}-go")).await;
                if generation > 1 {
                    return conn.leased(async || effect(&conn, "second").await).await;
                }
                // Was paused meanwhile. Each of these asks the database, whatever this process knows by now.
                let single = {
                    let conn = handler_conn(&self.store, &claim).await;
                    conn.leased(async || effect(&conn, "stale single").await).await
                };
                let several = {
                    let conn = handler_conn(&self.store, &claim).await;
                    let writes = async || {
                        effect(&conn, "stale first").await?;
                        effect(&conn, "stale second").await
                    };
                    conn.transaction(RevisionScope::Users(Vec::new()), writes).await
                };
                let attempts = [
                    format!("progress {:?}", self.store.renew(&claim).await),
                    format!("completion {:?}", self.store.complete(same(&claim)).await),
                    format!("failure {:?}", self.store.fail(same(&claim)).await),
                    format!("write {}", single.is_ok()),
                    format!("writes {}", several.is_ok()),
                    format!("external {}", handler_conn(&self.store, &claim).await.may_continue().await),
                    format!("own lease {}", lease.is_active()),
                ];
                self.report(&format!("{id}-attempts"), &attempts.join("\n"));
                // As a handler that doesn't notice. This doesn't end the run either.
                Ok(())
            }
        }
    }
}

/// The fault harness launches this test as a server process, like that of JOB-03.
#[test]
#[ignore = "launched explicitly by the JOB-04 fault harness"]
fn lab_replica() {
    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::init_logging().unwrap();
        crate::check_data_folder().await;
        crate::auth::initialize_keys().await.unwrap();
        crate::create_dir(&crate::CONFIG.tmp_folder(), "tmp folder");
        let pool = crate::create_db_pool().await;
        migrate(&mut DbConnInner::Postgresql(connection(&crate::CONFIG.database_url()))).unwrap();
        let mut store = PostgresJobStore::new(pool.clone());
        store.times = TENTH;
        if std::env::var_os("VW_JOB04_DEPLOYMENT").is_some() {
            let mut url = url::Url::parse(&crate::CONFIG.database_url()).unwrap();
            if !url.query_pairs().any(|(name, _)| name == "sslmode") {
                url.query_pairs_mut().append_pair("sslmode", "disable");
            }
            store.pool = deployment_pool(url.as_str());
        }
        let url = url::Url::parse(&crate::CONFIG.database_url()).unwrap();
        let options: std::collections::HashMap<_, _> = url.query_pairs().collect();
        let replica = Replica {
            store,
            controls: std::env::var_os("VW_JOB04_CONTROLS").unwrap().into(),
            name: options.get("application_name").unwrap().strip_prefix("vw-").unwrap().to_owned(),
        };
        replica.report("owner", &replica.store.owner.to_string());

        let workers = tokio::spawn(async move {
            let mut schedulers: Vec<_> = [
                (Job::PurgeSends, ONCE),
                (Job::PurgeTrashedCiphers, ONCE),
                (Job::PurgeSendsOtp, ONCE),
                (Job::PurgeIncompleteSsoAuth, ONCE),
                (Job::EventCleanup, ONCE),
                (Job::PurgeAuthRequests, "* * * * * *"),
            ]
            .into_iter()
            .map(|(job, schedule)| {
                let replica = replica.clone();
                let store = replica.store.clone();
                let handler = move |job, lease| replica.clone().handle(job, lease);
                (job, Scheduler::new(SystemClock, store, vec![(job, schedule.parse().unwrap())], handler))
            })
            .collect();
            loop {
                for (job, scheduler) in &mut schedulers {
                    if replica.control(&format!("poll-{}", job.key())).exists() {
                        drop(scheduler.tick());
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        crate::launch_rocket(pool, true).await.unwrap();
        workers.abort();
    });
}
