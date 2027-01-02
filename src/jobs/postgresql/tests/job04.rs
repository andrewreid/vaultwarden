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
        timeout(Duration::from_secs(5), async {
            while self.count("pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'WITH claim%'") == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it waits for the lock");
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
        db.set_clock("2026-06-15 10:30:00+00");
        assert_eq!(peer.recover(job).await, Ok(None));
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

/// A process that hangs between two statements would otherwise keep its claim for as long
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_transaction_that_hangs_loses_its_claim() {
    let mut db = Fixture::without_limits().and_effects();
    let peer = db.peer();
    let job = Job::PurgeSends;
    let claim = db.store.claim(run(job)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    // The same for the transaction of a claim, which would keep everybody from the job
    db.seed_cursor(Job::EventCleanup);
    let (store, other) = (db.store.clone(), db.peer());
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
        db.set_clock(EXPIRED);
        assert_eq!(peer.recover(job).await, Ok(None));
        let started = Instant::now();
        let taken = timeout(Duration::from_secs(14), async {
            loop {
                if let Some(claim) = peer.recover(job).await.unwrap() {
                    break claim;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("PostgreSQL ends the session");
        assert!(started.elapsed() > Duration::from_secs(8));
        assert_eq!(taken.generation, 2);
        Ok(())
    });
    assert!(hung.await.is_err(), "the transaction can't be committed");
    assert_eq!(db.effects(), [""; 0]);
    timeout(Duration::from_secs(2), async {
        while other.claim_due(Job::EventCleanup, &ONCE.parse().unwrap()).await.unwrap().is_none() {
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
            current_setting('lock_timeout'), current_setting('idle_in_transaction_session_timeout')) AS state",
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
            assert_eq!(state, "f 0 0");
        }
    }
}

/// The limits are only for the transactions of a job, whichever way they end
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_the_limits_end_with_the_transaction() {
    let mut db = Fixture::without_limits().and_effects();
    db.store.pool = DbPool::job_fault_fixture(&db.url);
    let clean = async || {
        let conn = db.store.pool.get().await.unwrap();
        assert_eq!(conn.run(session_state).await.1, "f 0 0");
    };
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    clean().await;
    db.store.renew(&claim).await.unwrap();
    clean().await;
    for works in [true, false] {
        let conn = handler_conn(&db.store, &claim).await;
        let result = conn.transaction(RevisionScope::Users(Vec::new()), async || {
            assert_eq!(conn.run(session_state).await.1, "t 10s 10s");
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

/// A handler goes by the result of its commit, as it deletes the files of a row once that is gone. So the end of its lease
/// doesn't cut off one that is under way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_commit_that_is_under_way_is_not_cut_off() {
    let mut db = Fixture::without_limits().and_effects();
    db.admin
        .batch_execute(
            "CREATE TABLE gate AS SELECT 1 AS id;
             CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN PERFORM 1 FROM gate FOR UPDATE; RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER slow_commit AFTER INSERT ON effects DEFERRABLE INITIALLY DEFERRED
                 FOR EACH ROW EXECUTE FUNCTION slow_commit()",
        )
        .unwrap();
    let mut gate = connection(&db.url);
    gate.batch_execute("BEGIN; SELECT 1 FROM gate FOR UPDATE").unwrap();
    let peer = db.peer();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let lease = lease_of(&db.store, &claim);
    let conn = db.store.pool.clone().with_lease(Some(lease.clone())).get().await.unwrap();
    let handler = tokio::spawn(async move { conn.leased(async || effect(&conn, "stored").await).await.is_ok() });
    timeout(Duration::from_secs(5), async {
        while db.count(
            "pg_stat_activity WHERE datname = current_database() AND query = 'COMMIT' AND wait_event_type = 'Lock'",
        ) == 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the commit is under way");
    lease.lose("synthetic");
    db.store.release(&lease).await.unwrap();
    db.set_clock(EXPIRED);
    assert_eq!(peer.recover(Job::PurgeSends).await, Ok(None));
    gate.batch_execute("COMMIT").unwrap();
    assert!(handler.await.unwrap(), "it knows that it is stored");
    assert_eq!(db.effects(), ["stored"]);
    assert_eq!(peer.recover(Job::PurgeSends).await.unwrap().unwrap().generation, 2);
}

/// A worker that is frozen or cut off can't end its own session. PostgreSQL then ends the wait for the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_wait_for_a_lock_ends_without_the_worker() {
    let mut db = Fixture::without_limits().and_effects();
    db.admin.batch_execute("INSERT INTO effects VALUES ('locked')").unwrap();
    let mut rival = connection(&db.url);
    rival.batch_execute("BEGIN; SELECT 1 FROM effects FOR UPDATE").unwrap();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let conn = handler_conn(&db.store, &claim).await;
    let started = Instant::now();
    let waited = conn.transaction(RevisionScope::Users(Vec::new()), async || {
        conn.run(|conn| conn.batch_execute("DELETE FROM effects")).await.map_err(Into::into)
    });
    assert!(waited.await.is_err());
    assert!((9..13).contains(&started.elapsed().as_secs()), "{:?}", started.elapsed());
    db.set_clock(EXPIRED);
    assert_eq!(db.peer().recover(Job::PurgeSends).await.unwrap().unwrap().generation, 2);
}

/// The session of a handler may be used for something else once its transaction has ended
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_only_an_open_transaction_is_ended() {
    let mut db = Fixture::without_limits().and_effects();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let lease = lease_of(&db.store, &claim);
    let pool = db.store.pool.clone().with_lease(Some(lease.clone()));
    let (ended, open) = (pool.get().await.unwrap(), pool.get().await.unwrap());
    let fail = async |conn: &DbConn| {
        let fails = conn.leased(async || {
            effect(conn, "ended").await?;
            Err::<(), _>(Error::new_msg("synthetic"))
        });
        assert!(fails.await.is_err());
    };
    // One that goes back to the pool isn't even looked at
    let returned = pool.get().await.unwrap();
    fail(&returned).await;
    assert_eq!(lease.release(|_| Err("looked at")), Err("looked at"));
    drop(returned);
    timeout(Duration::from_secs(5), async {
        while lease.release(|_| Err("looked at")).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("it is back in the pool");

    fail(&ended).await;
    // As the next one to have it would do
    ended.run(|conn| conn.batch_execute("BEGIN; INSERT INTO effects VALUES ('next')")).await.unwrap();
    let result = open.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&open, "open").await?;
        lease.lose("synthetic");
        db.store.release(&lease).await.unwrap();
        ended.run(|conn| conn.batch_execute("COMMIT")).await.expect("this is another transaction");
        assert!(open.run(|conn| conn.batch_execute("SELECT 1")).await.is_err());
        Ok(())
    });
    assert!(result.await.is_err());
    assert_eq!(db.effects(), ["next"]);
}

/// The pool of a deployment only works with the writer. So does what ends a session: another server would say that there is
/// nothing to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job04_a_session_is_only_ended_through_the_writer_of_a_deployment() {
    let mut db = Fixture::deployment().and_effects();
    let role = db.schema.clone();
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    let lease = lease_of(&db.store, &claim);
    let conn = db.store.pool.clone().with_lease(Some(lease.clone())).get().await.unwrap();
    let result = conn.transaction(RevisionScope::Users(Vec::new()), async || {
        effect(&conn, "open").await?;
        lease.lose("synthetic");
        db.admin.batch_execute(&format!("ALTER ROLE {role} SET default_transaction_read_only = on")).unwrap();
        assert_eq!(db.store.release(&lease).await, Err(JobStoreError::Unavailable));
        conn.run(|conn| conn.batch_execute("SELECT 1")).await.expect("it is still open");
        db.admin.batch_execute(&format!("ALTER ROLE {role} RESET default_transaction_read_only")).unwrap();
        db.store.release(&lease).await.unwrap();
        assert!(conn.run(|conn| conn.batch_execute("SELECT 1")).await.is_err());
        Ok(())
    });
    assert!(result.await.is_err());
    assert_eq!(db.effects(), [""; 0]);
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
    let drop_all = "DROP TABLE job_runs; DROP TABLE job_schedule_cursors; DROP TABLE IF EXISTS job_store_migrations";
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
    migrate(&mut conn).unwrap();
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
        lost_after_first: Some((1, 1, 0)),
        lost_in_first_mail: None,
    },
    Work {
        job: Job::PurgeTrashedCiphers, table: "ciphers", due: "true", files: Some("attachments"), mails: 0, events: 0,
        seed: "INSERT INTO ciphers (uuid, user_uuid, atype, name, data, created_at, updated_at, deleted_at)
            VALUES ('$id', '$user', 2, 'n', '{}', now(), now(), now() - interval '9 days');
            INSERT INTO attachments (id, cipher_uuid, file_name, file_size) VALUES ('file-$id', '$id', 'n', 1);",
        lost_after_first: Some((1, 1, 0)),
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
        lost_in_first_mail: Some(1),
    },
    Work {
        job: Job::EmergencyNotificationReminder, table: "emergency_access", due: "last_notification_at IS NULL", files: None, mails: 2, events: 0,
        seed: "INSERT INTO emergency_access (uuid, grantor_uuid, grantee_uuid, atype, status, wait_time_days,
            recovery_initiated_at, updated_at, created_at) VALUES ('$id', '$user', '$user', 0, 3, 7, now() - interval '156 hours', now(), now());",
        lost_after_first: Some((1, 0, 0)),
        lost_in_first_mail: Some(1),
    },
    Work {
        job: Job::PurgeAuthRequests, table: "auth_requests", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO auth_requests (uuid, user_uuid, request_device_identifier, device_type, request_ip, access_code, public_key, creation_date)
            VALUES ('$id', '$user', 'd', 9, '192.0.2.1', 'c', 'k', now() - interval '1 day');",
        lost_after_first: Some((1, 0, 0)),
        lost_in_first_mail: None,
    },
    Work {
        job: Job::PurgeDuoContexts, table: "twofactor_duo_ctx", due: "true", files: None, mails: 0, events: 0,
        seed: "INSERT INTO twofactor_duo_ctx (state, user_email, nonce, exp) VALUES ('$id', 'e', 'n', 1);",
        lost_after_first: Some((1, 0, 0)),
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
                 twofactor_duo_ctx, event, sso_auth, sends_otp, job_runs CASCADE",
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
            // What came of it is up to the handler. Most of them don't tell.
            drop(job.run(store.pool.clone().with_lease(store.lease(claim, Instant::now()))).await);
        };
        seed(&mut admin, work);
        let stale = store.claim(run(job)).await.unwrap().unwrap();
        admin.batch_execute("UPDATE job_runs SET lease_expires_at = clock_timestamp()").unwrap();
        let taken = peer.recover(job).await.unwrap().unwrap();
        let before = rows(&mut admin);
        run_under(&store, &stale).await;
        assert_eq!(rows(&mut admin), before, "{job:?} wrote without a claim");
        assert_eq!((count(&mut admin, &due), mails(), files(work)), (2, 0, work.files.map_or(0, |_| 2)), "{job:?}");

        run_under(&peer, &taken).await;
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
            run_under(&store, &claim).await;
            admin.batch_execute("DROP FUNCTION lose_claim() CASCADE").unwrap();
            assert_eq!((count(&mut admin, &due), files(work), mails()), lost, "{job:?} went on without its claim");
            assert_eq!(count(&mut admin, "event"), 0, "{job:?}");
        }

        // The mail program waits for as long as this file exists, and the claim is lost in the meantime
        if let Some(left) = work.lost_in_first_mail {
            seed(&mut admin, work);
            let hold = folder.join("hold");
            fs::write(&hold, "").unwrap();
            let claim = store.claim(run(job)).await.unwrap().unwrap();
            tokio::join!(run_under(&store, &claim), async {
                while mails() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                admin.batch_execute("UPDATE job_runs SET generation = generation + 1").unwrap();
                fs::remove_file(&hold).unwrap();
            });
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
            // Is paused in the middle of a transaction
            (Job::PurgeTrashedCiphers, 1) => {
                let result = conn
                    .transaction(RevisionScope::Users(Vec::new()), async || {
                        effect(&conn, "half").await?;
                        self.report(&format!("{id}-started"), "");
                        self.go(&format!("{id}-go")).await;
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
