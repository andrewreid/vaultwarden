use super::*;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job05_retry_limit_and_backoff() {
    let mut db = Fixture::new();
    let peer = db.peer();
    let job = Job::EventCleanup;
    db.set_clock("2026-06-15 10:00:00Z");
    let first = db.store.claim(run(job)).await.unwrap().unwrap();
    db.store.fail(copy_claim(&first, 1)).await.unwrap();
    assert_eq!(db.store.complete(first).await, Err(JobStoreError::Stale));
    db.set_clock("2026-06-15 10:00:14.999999Z");
    assert_eq!(peer.recover(job).await, Ok(None));
    db.set_clock("2026-06-15 10:00:15Z");
    let second = peer.recover(job).await.unwrap().unwrap();
    assert_eq!(second.generation, 2);
    peer.fail(second).await.unwrap();
    db.set_clock("2026-06-15 10:00:44.999999Z");
    assert_eq!(db.store.recover(job).await, Ok(None));
    db.set_clock("2026-06-15 10:00:45Z");
    let third = db.store.recover(job).await.unwrap().unwrap();
    assert_eq!(third.generation, 3);
    db.set_clock("2026-06-15 10:01:45Z");
    assert_eq!(peer.recover(job).await, Ok(None));
    assert_eq!(db.count("job_runs WHERE generation = 3 AND outcome = 'failed' AND finished_at IS NOT NULL"), 1);
    assert_eq!(db.store.fail(third).await, Err(JobStoreError::Stale));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job05_coalesces_while_busy() {
    let mut db = Fixture::new();
    let job = Job::PurgeSends;
    let schedule: Schedule = CADENCE.parse().unwrap();
    db.seed_cursor(job);
    db.set_clock("2026-06-15 10:00:00Z");
    let first = db.store.claim_due(job, &schedule).await.unwrap().unwrap();
    db.store.fail(first).await.unwrap();
    db.set_clock("2026-06-15 10:00:14Z");
    assert_eq!(db.peer().claim_due(job, &schedule).await, Ok(None));
    db.set_clock("2026-06-15 10:03:32Z");

    let peer = db.peer();
    let (a, b) = tokio::join!(db.store.claim_due(job, &schedule), peer.claim_due(job, &schedule));
    let (store, claim) = match (a.unwrap(), b.unwrap()) {
        (Some(claim), None) => (db.store.clone(), claim),
        (None, Some(claim)) => (peer.clone(), claim),
        results => panic!("expected exactly one retry, got {results:?}"),
    };
    assert_eq!(claim.run.occurrence, at(OCCURRENCE));
    assert_eq!(claim.generation, 2);
    assert_eq!(db.cursor(job), at(OCCURRENCE));
    store.complete(claim).await.unwrap();
    let latest = peer.claim_due(job, &schedule).await.unwrap().unwrap();
    assert_eq!(latest.run.occurrence, at("2026-06-15T10:03:00Z"));
    assert_eq!(latest.generation, 1);
    assert_eq!(db.count("job_runs"), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job05_renewal_has_an_attempt_deadline() {
    let mut db = Fixture::new();
    let job = Job::PurgeSends;
    db.set_clock("2026-06-15 10:14:10Z");
    let claim = db.store.claim(run(job)).await.unwrap().unwrap();
    db.admin.batch_execute("UPDATE job_runs SET claimed_at = '2026-06-15 10:00:00Z'").unwrap();
    db.store.renew(&claim).await.unwrap();
    db.set_clock("2026-06-15 10:14:58Z");
    db.store.renew(&claim).await.unwrap();
    db.set_clock("2026-06-15 10:15:00Z");
    assert_eq!(db.store.renew(&claim).await, Err(JobStoreError::Stale));
    let next = db.peer().recover(job).await.unwrap().unwrap();
    assert_eq!(next.generation, 2);
}

#[test]
#[ignore = "requires a disposable PostgreSQL test database"]
fn job05_upgrade_supersedes_older_open_scans() {
    let mut db = Fixture::new();
    db.admin
        .batch_execute(
            "DROP TABLE job_pending_effects; DROP TABLE job_runs; DROP TABLE job_schedule_cursors;
         DROP TABLE IF EXISTS job_store_migrations",
        )
        .unwrap();
    let mut conn = DbConnInner::Postgresql(connection(&db.url));
    migrate_to(&mut conn, &MIGRATIONS[..2]).unwrap();
    db.admin
        .batch_execute(
            "INSERT INTO job_runs (job, occurrence, partition, owner, lease_expires_at)
         VALUES ('purge-sends', now() - interval '1 hr', NULL, gen_random_uuid(), now()),
                ('purge-sends', now(), NULL, gen_random_uuid(), now()),
                ('purge-sends', now(), 'one', gen_random_uuid(), now()),
                ('purge-trashed-ciphers', now(), NULL, gen_random_uuid(), now())",
        )
        .unwrap();
    migrate(&mut conn).unwrap();
    assert_eq!(db.count("job_runs WHERE outcome = 'superseded' AND occurrence < now() - interval '59 min'"), 1);
    assert_eq!(db.count("job_runs WHERE outcome IS NULL"), 3);
    assert!(matches!(migrate_to(&mut conn, &MIGRATIONS[..2]), Err(MigrationError::Unknown(_))));
}

/// Real scheduled handlers, driven by the fault harness one job at a time on each replica.
#[test]
#[ignore = "launched explicitly by the JOB-05 fault harness"]
fn lab_replica() {
    use crate::{CONFIG, db::models::User};
    use std::collections::HashMap;

    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::init_logging().unwrap();
        crate::check_data_folder().await;
        crate::auth::initialize_keys().await.unwrap();
        crate::create_dir(&CONFIG.tmp_folder(), "tmp folder");
        let pool = crate::create_db_pool().await;
        migrate(&mut DbConnInner::Postgresql(connection(&CONFIG.database_url()))).unwrap();
        let url = url::Url::parse(&CONFIG.database_url()).unwrap();
        let options: HashMap<_, _> = url.query_pairs().collect();
        let name = options.get("application_name").unwrap().strip_prefix("vw-").unwrap().to_owned();
        if name == "A" {
            let conn = pool.get().await.unwrap();
            for email in ["grantor@example.com", "grantee@example.com", "other@example.com"] {
                if User::try_find_by_mail(email, &conn).await.unwrap().is_none() {
                    User::new(email, None).save(&conn).await.unwrap();
                }
            }
        }
        let mut store = PostgresJobStore::new(pool.clone());
        store.times = LeaseTimes {
            length: Duration::from_secs(6),
            renew: [Duration::from_secs(2), Duration::from_secs(4)],
            stop: Duration::from_secs(5),
            attempt: Duration::from_mins(15),
        };
        let controls = std::path::PathBuf::from(std::env::var_os("VW_JOB05_CONTROLS").unwrap());
        let handler_pool = pool.clone();
        let workers = tokio::spawn(async move {
            let mut jobs = Job::ALL.map(|job| {
                let pool = handler_pool.clone();
                let handler = move |job: Job, lease| job.run(pool.clone().with_lease(lease));
                let mut store = store.clone();
                if name == "A" && job == Job::EventCleanup {
                    store.times.attempt = Duration::from_millis(3500);
                }
                (job, Scheduler::new(SystemClock, store, vec![(job, ONCE.parse().unwrap())], handler))
            });
            loop {
                for (job, scheduler) in &mut jobs {
                    let control = controls.join(format!("{name}-{}", job.key()));
                    if let Ok(mode) = std::fs::read_to_string(&control) {
                        if mode == "once" && std::fs::remove_file(control).is_err() {
                            continue;
                        }
                        drop(scheduler.tick());
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        crate::launch_rocket(pool, true).await.unwrap();
        workers.abort();
    });
}

#[test]
#[ignore = "launched explicitly by the JOB-05 fault harness"]
fn lab_change_recovery_through_model() {
    use crate::db::{
        models::{EmergencyAccess, EmergencyAccessStatus},
        schema::emergency_access,
    };
    use diesel::prelude::*;

    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::check_data_folder().await;
        // The replica already migrated this database. A short-lived model action
        // must not replenish idle connections on unjoined r2d2 workers at exit.
        let pool = DbPool::job_fault_fixture(&crate::CONFIG.database_url());
        let conn = pool.get().await.unwrap();
        let id = std::env::var("VW_JOB05_RECOVERY").unwrap();
        let mut recovery = conn
            .run(|conn| emergency_access::table.filter(emergency_access::uuid.eq(&id)).first::<EmergencyAccess>(conn))
            .await
            .unwrap();
        match std::env::var("VW_JOB05_RECOVERY_ACTION").unwrap().as_str() {
            "reject" => {
                recovery.status = EmergencyAccessStatus::Confirmed as i32;
                recovery.save_rejection(&conn).await.unwrap();
            }
            "remove-grantor" => recovery.delete_as_grantor(&conn).await.unwrap(),
            "remove-grantee" => recovery.delete(&conn).await.unwrap(),
            action => panic!("unknown fixture recovery action {action}"),
        }
    });
}
