use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::{sync::Barrier, task::JoinSet, time::timeout};

use super::*;
use crate::jobs::{Clock, Scheduler, SystemClock, execute, tests::store_lifecycle_contract};

mod job04;
mod job05;

impl PostgresJobStore {
    /// The ordinary SQL poll with no due cron occurrence, for testing recovery in isolation.
    async fn recover(&self, job: Job) -> Result<Option<Claim>, JobStoreError> {
        self.claim_due(job, &"0 0 0 1 1 * 1970".parse().unwrap()).await
    }
}

const DEPLOYMENT_ID: &str = "job04-contract";
const OCCURRENCE: &str = "2026-06-15T10:00:00Z";
const CADENCE: &str = "0 * * * * * *";
const ONCE: &str = "0 0 10 15 6 * 2026";

fn at(when: &str) -> DateTime<Utc> {
    when.parse().unwrap()
}

fn run(job: Job) -> Run {
    Run {
        job,
        occurrence: at(OCCURRENCE),
        partition: None,
    }
}

#[test]
fn utc_window_is_open_at_the_cursor_and_closed_at_database_time() {
    let schedule = CADENCE.parse().unwrap();
    let mut cursor = Cursor {
        evaluated_through: at("2026-06-15T19:29:59+09:30"),
        observed_at: at("2026-06-15T09:59:59.999999Z"),
    };
    assert_eq!(due(&schedule, &cursor), None);
    cursor.observed_at = at(OCCURRENCE);
    assert_eq!(due(&schedule, &cursor), Some(at(OCCURRENCE)));
    cursor.evaluated_through = cursor.observed_at;
    assert_eq!(due(&schedule, &cursor), None);
    cursor.observed_at = at("2026-06-15T09:59:00Z");
    assert_eq!(due(&schedule, &cursor), None);
}

#[test]
fn a_missed_window_has_one_identity_at_its_latest_occurrence() {
    let cursor = Cursor {
        evaluated_through: at("2026-06-15T09:59:59Z"),
        observed_at: at("2026-06-18T14:00:22Z"),
    };
    assert_eq!(due(&CADENCE.parse().unwrap(), &cursor), Some(at("2026-06-18T14:00:00Z")));
}

#[test]
fn a_missed_window_can_include_a_schedule_from_an_earlier_year() {
    let schedule: Schedule = ONCE.parse().unwrap();
    let cursor = Cursor {
        evaluated_through: at("2026-06-15T09:59:59Z"),
        observed_at: at("2027-01-02T03:00:00Z"),
    };
    assert_eq!(due(&schedule, &cursor), Some(at(OCCURRENCE)));
    let after = Cursor {
        evaluated_through: at(OCCURRENCE),
        ..cursor
    };
    assert_eq!(due(&schedule, &after), None);
}

#[test]
fn job_keys_are_stable_and_distinct() {
    assert_eq!(
        Job::ALL.map(Job::key),
        [
            "purge-sends",
            "purge-trashed-ciphers",
            "send-incomplete-2fa-notifications",
            "emergency-request-timeout",
            "emergency-notification-reminder",
            "purge-auth-requests",
            "purge-duo-contexts",
            "event-cleanup",
            "purge-incomplete-sso-auth",
            "purge-sends-otp",
        ],
    );
}

struct Fixture {
    admin: PgConnection,
    schema: String,
    roles: Vec<String>,
    url: String,
    store: PostgresJobStore,
}

impl Fixture {
    fn new() -> Self {
        Self::with_options(" -cstatement_timeout=2000 -clock_timeout=1500")
    }

    /// As in production, where nothing else limits how long a statement or a wait can take
    fn without_limits() -> Self {
        Self::with_options("")
    }

    fn with_options(options: &str) -> Self {
        if std::env::var_os("VW_BUS05_CAPTURE").is_some() {
            crate::db::notification_edges::enable();
        }
        let url = std::env::var("VW_JOB03_TEST_DATABASE_URL").expect("required disposable PostgreSQL test database");
        Self::at(&url, options)
    }

    fn at(url: &str, options: &str) -> Self {
        let mut admin = connection(url);
        let schema = format!("job03_{}", Uuid::new_v4().simple());
        // The name of a function is looked up in pg_catalog first, unless that is further back. So the fixture can have a
        // clock of its own, which is that of PostgreSQL until `set_clock` is called.
        admin
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; SET search_path TO {schema}, pg_catalog;
                 CREATE TABLE fixture_clock (now TIMESTAMPTZ NOT NULL);
                 CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql VOLATILE AS
                 $$ SELECT coalesce((SELECT now FROM fixture_clock), pg_catalog.clock_timestamp()) $$"
            ))
            .unwrap();
        // Build the fixture before migration so its Drop cleans up after a broken migration too.
        let mut url = url::Url::parse(url).expect("valid test PostgreSQL URL");
        url.query_pairs_mut().append_pair("options", &format!("-csearch_path={schema},pg_catalog{options}"));
        let pool = test_pool(&url.to_string().replace('+', "%20"));
        let mut fixture = Self {
            admin,
            schema,
            roles: Vec::new(),
            url: url.to_string().replace('+', "%20"),
            store: PostgresJobStore::new(pool),
        };
        for migration in MIGRATIONS {
            fixture.admin.batch_execute(migration.sql).unwrap();
        }
        fixture
    }

    /// With the pool of a deployment. Its URL can't have options, so a role has the settings of the fixture.
    fn deployment() -> Self {
        let mut db = Self::without_limits();
        db.url = db.role_url(&db.schema.clone());
        db.store.pool = deployment_pool(&db.url);
        db
    }

    /// The URL for a new role that can use the tables of the fixture, but isn't a superuser
    fn role_url(&mut self, role: &str) -> String {
        let schema = &self.schema;
        self.admin
            .batch_execute(&format!(
                "CREATE ROLE {role} LOGIN PASSWORD 'synthetic';
                 ALTER ROLE {role} SET search_path = {schema}, pg_catalog;
                 GRANT ALL ON SCHEMA {schema} TO {role};
                 GRANT ALL ON ALL TABLES IN SCHEMA {schema} TO {role};
                 ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT ALL ON TABLES TO {role}"
            ))
            .unwrap();
        self.roles.push(role.to_owned());
        let mut url = url::Url::parse(&self.url).unwrap();
        url.set_username(role).unwrap();
        url.set_password(Some("synthetic")).unwrap();
        url.set_query(Some("sslmode=disable"));
        url.into()
    }

    /// Stops the clock of the database at this time
    fn set_clock(&mut self, now: &str) {
        self.admin
            .batch_execute(&format!("DELETE FROM fixture_clock; INSERT INTO fixture_clock VALUES ('{now}')"))
            .unwrap();
    }

    fn peer(&self) -> PostgresJobStore {
        PostgresJobStore {
            pool: self.store.pool.clone(),
            owner: Uuid::new_v4(),
            times: self.store.times,
        }
    }

    fn seed_cursor(&mut self, job: Job) {
        sql_query("INSERT INTO job_schedule_cursors VALUES ($1, $2)")
            .bind::<Text, _>(job.key())
            .bind::<Timestamptz, _>(at("2026-06-15T09:59:59Z"))
            .execute(&mut self.admin)
            .unwrap();
    }

    fn cursor(&mut self, job: Job) -> DateTime<Utc> {
        sql_query("SELECT evaluated_through, clock_timestamp() AS observed_at FROM job_schedule_cursors WHERE job = $1")
            .bind::<Text, _>(job.key())
            .get_result::<Cursor>(&mut self.admin)
            .unwrap()
            .evaluated_through
    }

    fn count(&mut self, from: &str) -> i64 {
        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type = BigInt)]
            count: i64,
        }
        sql_query(format!("SELECT count(*) FROM {from}")).get_result::<Count>(&mut self.admin).unwrap().count
    }

    fn snapshot(&mut self) -> Vec<String> {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            value: String,
        }
        sql_query(
            "SELECT ('run ' || xmin || ' ' || job_runs::text) AS value FROM job_runs
             UNION ALL SELECT ('cursor ' || xmin || ' ' || job_schedule_cursors::text) FROM job_schedule_cursors
             ORDER BY value",
        )
        .load::<Row>(&mut self.admin)
        .unwrap()
        .into_iter()
        .map(|row| row.value)
        .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.admin.batch_execute(&format!("DROP SCHEMA {} CASCADE", self.schema)).unwrap();
        for role in &self.roles {
            self.admin.batch_execute(&format!("DROP OWNED BY {role}; DROP ROLE {role}")).unwrap();
        }
    }
}

fn connection(url: &str) -> PgConnection {
    PgConnection::establish(url).unwrap_or_else(|_| panic!("could not connect to the test database"))
}

fn deployment_pool(url: &str) -> DbPool {
    let mut owner = connection(&std::env::var("VW_JOB03_TEST_DATABASE_URL").unwrap_or_else(|_| url.to_owned()));
    owner
        .batch_execute(&format!(
            "DO $$ BEGIN
                 PERFORM pg_advisory_xact_lock(4);
                 EXECUTE format('COMMENT ON DATABASE %I IS %L', current_database(), 'vaultwarden deployment {DEPLOYMENT_ID}');
             END $$"
        ))
        .unwrap();
    DbPool::open_deployment(&bootstrap::WriterUrl::parse(url).unwrap(), DEPLOYMENT_ID).unwrap()
}

fn test_pool(url: &str) -> DbPool {
    DbPool::open(url).unwrap_or_else(|_| panic!("could not open the test pool"))
}

fn copy_claim(claim: &Claim, generation: i64) -> Claim {
    Claim {
        run: claim.run.clone(),
        generation,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_lifecycle_and_conditional_claims() {
    let mut db = Fixture::new();
    assert_eq!(db.store.capabilities(), PostgresJobStore::CAPABILITIES);
    store_lifecycle_contract(db.store.clone()).await;
    assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND finished_at IS NOT NULL"), 3);
    assert_eq!(db.count("job_runs WHERE outcome IS NULL AND retry_at IS NOT NULL"), 1);
    assert_eq!(db.count("job_runs WHERE lease_expires_at > claimed_at"), 4);
    let before = db.snapshot();
    let peer = db.peer();
    for (job, occurrence) in [(Job::PurgeSends, "2026-06-15T10:05:00Z"), (Job::EventCleanup, "2026-06-15T00:10:00Z")] {
        assert_eq!(
            peer.claim(Run {
                occurrence: at(occurrence),
                ..run(job)
            })
            .await,
            Ok(None)
        );
    }
    assert_eq!(db.snapshot(), before);

    let work = run(Job::PurgeAuthRequests);
    assert_eq!(db.store.recover(work.job).await, Ok(None));
    let claim = db.store.claim(work.clone()).await.unwrap().unwrap();
    assert_eq!(claim.generation, 1);
    let before = db.snapshot();
    assert_eq!(db.store.claim(work.clone()).await, Ok(None));
    assert_eq!(peer.claim(work.clone()).await, Ok(None));
    assert_eq!(peer.renew(&claim).await, Err(JobStoreError::Stale));
    assert_eq!(peer.complete(copy_claim(&claim, 1)).await, Err(JobStoreError::Stale));
    assert_eq!(peer.fail(copy_claim(&claim, 1)).await, Err(JobStoreError::Stale));
    let wrong_generation = copy_claim(&claim, 2);
    assert_eq!(db.store.renew(&wrong_generation).await, Err(JobStoreError::Stale));
    assert_eq!(db.store.complete(wrong_generation).await, Err(JobStoreError::Stale));
    assert_eq!(db.store.recover(work.job).await, Ok(None));
    assert_eq!(peer.recover(work.job).await, Ok(None));
    assert_eq!(db.snapshot(), before, "nobody else can change a current claim");
    db.store.renew(&claim).await.unwrap();
    db.store.complete(copy_claim(&claim, 1)).await.unwrap();
    assert_eq!(db.store.renew(&claim).await, Err(JobStoreError::Stale));
    assert_eq!(db.store.fail(claim).await, Err(JobStoreError::Stale));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_run_identity_has_independent_partitions_and_one_winner() {
    let mut db = Fixture::new();
    let peer = db.peer();
    let mut tasks = JoinSet::new();
    let gate = Arc::new(Barrier::new(16));
    for worker in 0..16 {
        let store = if worker % 2 == 0 {
            db.store.clone()
        } else {
            peer.clone()
        };
        let gate = Arc::clone(&gate);
        tasks.spawn(async move {
            gate.wait().await;
            store.claim(run(Job::PurgeSends)).await.unwrap()
        });
    }
    let mut wins = 0;
    while let Some(result) = timeout(Duration::from_secs(8), tasks.join_next()).await.unwrap() {
        wins += usize::from(result.unwrap().is_some());
    }
    assert_eq!(wins, 1);
    let before = db.snapshot();
    assert_eq!(peer.claim(run(Job::PurgeSends)).await, Ok(None));
    assert_eq!(db.snapshot(), before);

    for partition in ["", "a", "A", "b"] {
        let work = Run {
            partition: Some(partition.to_owned()),
            ..run(Job::PurgeSends)
        };
        let first = peer.claim(work.clone()).await.unwrap().unwrap();
        assert_eq!(db.store.claim(work).await, Ok(None));
        peer.complete(first).await.unwrap();
    }
    assert_eq!(db.count("job_runs"), 5);
    assert_eq!(db.count("job_runs WHERE outcome IS NULL AND partition IS NULL"), 1);
    assert_eq!(db.count("job_runs WHERE outcome = 'completed' AND partition IS NOT NULL"), 4);
    assert_eq!(db.count("job_runs WHERE lease_expires_at > claimed_at AND claimed_at <= clock_timestamp()"), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_polls_from_database_time_and_persists_one_cursor_per_job() {
    let mut db = Fixture::new();
    let schedule: Schedule = CADENCE.parse().unwrap();
    let job = Job::PurgeSends;
    let other = Job::PurgeTrashedCiphers;

    assert_eq!(db.store.claim_due(job, &schedule).await, Ok(None));
    assert_eq!(db.count("job_schedule_cursors"), 1);
    assert_eq!(db.count("job_runs"), 0);
    let initialized = db.cursor(job);
    let admin_now = sql_query("SELECT clock_timestamp() AS observed_at, clock_timestamp() AS evaluated_through")
        .get_result::<Cursor>(&mut db.admin)
        .unwrap()
        .observed_at;
    assert!((admin_now - initialized).num_seconds() < 10);
    assert!(admin_now >= initialized);

    db.seed_cursor(other);
    // The replacement process has a different identity and inherits the cursor.
    let peer = db.peer();
    let before = db.cursor(job);
    let mut scheduled = ScheduledJob {
        job: other,
        schedule: "0 0 10,11,12 15 6 * 2026".parse::<Schedule>().unwrap().into(),
        last_tick: Some(at("2099-01-01T00:00:00Z")),
    };
    let claim = peer
        .poll(&mut scheduled, || panic!("a replica clock must not decide PostgreSQL occurrences"))
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.run,
        Run {
            occurrence: at("2026-06-15T12:00:00Z"),
            ..run(other)
        }
    );
    let after = db.cursor(other);
    assert!(after >= initialized);
    assert_eq!(db.cursor(job), before, "advancing one job leaves the other untouched");
    let snapshot = db.snapshot();
    assert_eq!(peer.claim_due(other, &ONCE.parse().unwrap()).await, Ok(None));
    assert_eq!(db.store.claim_due(other, &ONCE.parse().unwrap()).await, Ok(None));
    assert_eq!(db.snapshot(), snapshot);

    db.admin
        .batch_execute(
            "UPDATE job_schedule_cursors SET evaluated_through = '2099-01-01T00:00:00Z' WHERE job = 'purge-sends'",
        )
        .unwrap();
    let future = db.snapshot();
    assert_eq!(peer.claim_due(job, &CADENCE.parse().unwrap()).await, Ok(None));
    assert_eq!(db.snapshot(), future, "a backward writer clock cannot move a cursor back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_a_locked_job_does_not_block_another_job_or_partition() {
    let mut db = Fixture::new();
    let job = Job::PurgeSends;
    let other = Job::PurgeTrashedCiphers;
    db.seed_cursor(job);
    db.seed_cursor(other);
    let mut locker = connection(&db.url);
    locker.batch_execute("SET statement_timeout = '2s'").unwrap();
    locker.batch_execute("BEGIN; SELECT 1 FROM job_schedule_cursors WHERE job = 'purge-sends' FOR UPDATE").unwrap();
    let schedule: Schedule = ONCE.parse().unwrap();
    assert_eq!(timeout(Duration::from_secs(3), db.store.claim_due(job, &schedule)).await.unwrap(), Ok(None));
    let claim = timeout(Duration::from_secs(3), db.store.claim_due(other, &schedule)).await.unwrap().unwrap().unwrap();
    assert_eq!(claim.run, run(other));
    let partition = Run {
        partition: Some("other-partition".to_owned()),
        ..run(job)
    };
    assert!(timeout(Duration::from_secs(3), db.store.claim(partition)).await.unwrap().unwrap().is_some());
    locker.batch_execute("ROLLBACK").unwrap();
    assert!(db.store.claim_due(job, &schedule).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_failed_statement_or_commit_cannot_start_body_or_split_state() {
    let mut db = Fixture::new();
    let job = Job::PurgeSends;
    db.seed_cursor(job);
    db.admin
        .batch_execute(
            "CREATE FUNCTION refuse_write() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'synthetic failure'; END $$;
         CREATE TRIGGER refuse_cursor BEFORE UPDATE ON job_schedule_cursors
         FOR EACH ROW EXECUTE FUNCTION refuse_write()",
        )
        .unwrap();
    let schedule: Schedule = ONCE.parse().unwrap();
    let before = db.snapshot();
    assert_eq!(db.store.claim_due(job, &schedule).await, Err(JobStoreError::Failed));
    assert_eq!(db.snapshot(), before, "failed cursor update rolls back run creation");
    db.admin
        .batch_execute(
            "DROP TRIGGER refuse_cursor ON job_schedule_cursors;
         CREATE CONSTRAINT TRIGGER refuse_commit AFTER INSERT ON job_runs DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION refuse_write()",
        )
        .unwrap();
    assert_eq!(db.store.claim_due(job, &schedule).await, Err(JobStoreError::Ambiguous));
    let ran = Arc::new(AtomicBool::new(false));
    let handler = {
        let ran = Arc::clone(&ran);
        move |_, _| {
            ran.store(true, Ordering::Relaxed);
            std::future::ready(Ok(()))
        }
    };
    let mut scheduler = Scheduler::new(SystemClock, db.store.clone(), vec![(job, schedule)], handler);
    for task in scheduler.tick() {
        task.await.unwrap();
    }
    assert!(!ran.load(Ordering::Relaxed), "handler ran without a committed claim");
    assert_eq!(db.snapshot(), before, "failed commit leaves neither a cursor advance nor a run");

    db.admin.batch_execute("DROP TRIGGER refuse_commit ON job_runs").unwrap();
    let claim = db.store.claim_due(job, &ONCE.parse().unwrap()).await.unwrap().unwrap();
    assert_eq!(claim.run, run(job), "a later poll can claim the occurrence after rollback");
}

async fn wait_for(path: &Path) {
    timeout(Duration::from_secs(20), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture control file did not arrive");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "launched explicitly by the JOB-03 network fault harness"]
async fn lab_claim_connection_loss() {
    let url = std::env::var("VW_JOB03_TEST_DATABASE_URL").unwrap();
    let store = PostgresJobStore::new(DbPool::job_fault_fixture(&url));
    let expected = match std::env::var("VW_JOB03_CUT_POINT").unwrap().as_str() {
        "before" => JobStoreError::Unavailable,
        "after" => JobStoreError::Ambiguous,
        _ => unreachable!("unknown fault point"),
    };
    let job = Job::EventCleanup;
    let claim = async {
        let result = store.claim_due(job, &ONCE.parse().unwrap()).await;
        assert_eq!(result, Err(expected));
        result
    };
    let ran = AtomicBool::new(false);
    execute(store.clone(), job, claim, |_, _| {
        ran.store(true, Ordering::Relaxed);
        std::future::ready(Ok(()))
    })
    .await;
    assert!(!ran.load(Ordering::Relaxed));
}

/// The fault harness launches this test as a server process. Its probe jobs use the normal
/// scheduler and store and coordinate with the harness through a disposable data directory.
#[test]
#[ignore = "launched explicitly by the JOB-03 two-replica fault harness"]
fn job03_lab_replica() {
    use std::path::PathBuf;

    struct SkewedClock;
    impl Clock for SkewedClock {
        fn now(&self) -> DateTime<Utc> {
            panic!("shared scheduling called the replica clock");
        }

        async fn sleep(&self, duration: Duration) {
            tokio::time::sleep(duration).await;
        }
    }

    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::init_logging().unwrap();
        crate::check_data_folder().await;
        crate::auth::initialize_keys().await.unwrap();
        crate::create_dir(&crate::CONFIG.tmp_folder(), "tmp folder");
        let pool = crate::create_db_pool().await;
        let mut migration_conn =
            bootstrap::connect(&crate::db::DbConnType::Postgresql, &crate::CONFIG.database_url()).unwrap();
        migrate(&mut migration_conn).unwrap();
        let store = PostgresJobStore::new(pool.clone());
        let controls = Arc::new(PathBuf::from(std::env::var_os("VW_JOB03_CONTROLS").unwrap()));
        let url = url::Url::parse(&crate::CONFIG.database_url()).unwrap();
        let options: std::collections::HashMap<_, _> = url.query_pairs().collect();
        let replica = options.get("application_name").unwrap().strip_prefix("vw-").unwrap().to_owned();
        std::fs::write(controls.join(format!("{replica}-owner")), store.owner.to_string()).unwrap();

        let workers = tokio::spawn(async move {
            let handler = {
                let controls = Arc::clone(&controls);
                let replica = replica.clone();
                move |job: Job, _lease| {
                    let controls = Arc::clone(&controls);
                    let replica = replica.clone();
                    async move {
                        std::fs::write(controls.join(format!("{replica}-{}-started", job.key())), "").unwrap();
                        wait_for(&controls.join(format!("release-{}", job.key()))).await;
                        Ok(())
                    }
                }
            };
            let scheduler =
                |job| Scheduler::new(SkewedClock, store.clone(), vec![(job, ONCE.parse().unwrap())], handler.clone());

            wait_for(&controls.join("poll")).await;
            let mut first = scheduler(Job::PurgeSends);
            let first_run = first.tick().pop().unwrap();
            let first_end = {
                let controls = Arc::clone(&controls);
                let replica = replica.clone();
                tokio::spawn(async move {
                    first_run.await.unwrap();
                    std::fs::write(controls.join(format!("{replica}-polled")), "").unwrap();
                })
            };

            // A second job is triggered only on the process still running the first.
            wait_for(&controls.join(format!("{replica}-poll-independent"))).await;
            let mut second = scheduler(Job::PurgeTrashedCiphers);
            for task in second.tick() {
                task.await.unwrap();
            }
            for task in first.tick() {
                task.await.unwrap();
            }
            first_end.await.unwrap();
            std::fs::write(controls.join(format!("{replica}-done")), "").unwrap();
        });

        crate::launch_rocket(pool, true).await.unwrap();
        workers.abort();
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_extension_migration_is_serialized_and_refuses_unknown_versions() {
    let mut db = Fixture::new();
    db.admin
        .batch_execute("DROP TABLE job_runs; DROP TABLE job_schedule_cursors; DROP TABLE job_pending_effects")
        .unwrap();
    let mut tasks = JoinSet::new();
    for _ in 0..4 {
        let url = db.url.clone();
        tasks.spawn_blocking(move || {
            let mut conn = DbConnInner::Postgresql(connection(&url));
            migrate(&mut conn).unwrap();
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    assert_eq!(db.count("job_store_migrations"), 3);
    let snapshot = db.snapshot();
    let mut conn = DbConnInner::Postgresql(connection(&db.url));
    migrate(&mut conn).unwrap();
    assert_eq!(db.snapshot(), snapshot);
    for unknown in ["20100101000000", "29990101000000"] {
        sql_query("INSERT INTO job_store_migrations VALUES ($1)")
            .bind::<Text, _>(unknown)
            .execute(&mut db.admin)
            .unwrap();
        assert!(
            matches!(migrate(&mut conn), Err(MigrationError::Unknown(versions))
            if versions == [unknown]),
            "unknown migration {unknown} must be identified"
        );
        assert_eq!(db.snapshot(), snapshot);
        assert_eq!(db.count("job_store_migrations"), 4);
        sql_query("DELETE FROM job_store_migrations WHERE version = $1")
            .bind::<Text, _>(unknown)
            .execute(&mut db.admin)
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL test database"]
async fn job03_schema_constraints_and_existing_run_advance() {
    let mut db = Fixture::new();
    assert_eq!(db.count("pg_attribute WHERE attrelid = 'job_runs'::regclass AND attname = 'occurrence' AND atttypid = 'timestamptz'::regtype"), 1);
    for columns in [
        "generation = 0",
        "outcome = 'other', finished_at = clock_timestamp()",
        "outcome = 'completed'",
        "finished_at = clock_timestamp()",
        "lease_expires_at = NULL",
    ] {
        let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
        assert!(db.admin.batch_execute(&format!("UPDATE job_runs SET {columns}")).is_err(), "{columns}");
        db.store.complete(claim).await.unwrap();
        db.admin.batch_execute("DELETE FROM job_runs").unwrap();
    }
    let claim = db.store.claim(run(Job::PurgeSends)).await.unwrap().unwrap();
    db.seed_cursor(Job::PurgeSends);
    let before = db.cursor(Job::PurgeSends);
    assert_eq!(db.store.claim_due(Job::PurgeSends, &ONCE.parse().unwrap()).await, Ok(None));
    assert_eq!(db.cursor(Job::PurgeSends), before, "an open scan holds the cursor");
    let after = db.snapshot();
    assert_eq!(db.store.claim_due(Job::PurgeSends, &ONCE.parse().unwrap()).await, Ok(None));
    assert_eq!(db.snapshot(), after);
    db.admin.batch_execute("SET TIME ZONE 'Australia/Adelaide'").unwrap();
    let stored = sql_query("SELECT occurrence AS observed_at, occurrence AS evaluated_through FROM job_runs")
        .get_result::<Cursor>(&mut db.admin)
        .unwrap();
    assert_eq!(stored.observed_at, claim.run.occurrence);
    let mut other_session = connection(&db.url);
    other_session.batch_execute("SET TIME ZONE 'Pacific/Honolulu'").unwrap();
    let stored = sql_query("SELECT occurrence AS observed_at, occurrence AS evaluated_through FROM job_runs")
        .get_result::<Cursor>(&mut other_session)
        .unwrap();
    assert_eq!(stored.observed_at, claim.run.occurrence);
    db.store.complete(claim).await.unwrap();
}

#[test]
fn latest_occurrence_uses_the_full_previous_year() {
    let schedule = "0 0 0 1 6,12 * 2026".parse().unwrap();
    let cursor = Cursor {
        evaluated_through: at("2026-01-01T00:00:00Z"),
        observed_at: at("2027-06-15T00:00:00Z"),
    };
    assert_eq!(due(&schedule, &cursor), Some(at("2026-12-01T00:00:00Z")));
}
