use super::*;
use crate::db::models::two_factor_fixtures as fixtures;

fn backend(url: &str) -> Result<DbConnType, String> {
    DbConnType::from_url(url).map_err(|e| e.message().to_owned())
}

#[test]
fn backends_of_urls() {
    for (url, feature, name) in [
        ("mysql://user@host/db", "mysql", "MySQL"),
        ("mysql:", "mysql", "MySQL"),
        ("mariadb://user@host/db", "mysql", "MySQL"),
        ("postgresql://user@host/db", "postgresql", "PostgreSQL"),
        ("postgres://user@host/db", "postgresql", "PostgreSQL"),
        ("sqlite://data/db.sqlite3", "sqlite", "SQLite"),
        ("sqlite::memory:", "sqlite", "SQLite"),
    ] {
        let enabled = match feature {
            #[cfg(mysql)]
            "mysql" => Some(DbConnType::Mysql),
            #[cfg(postgresql)]
            "postgresql" => Some(DbConnType::Postgresql),
            #[cfg(sqlite)]
            "sqlite" => Some(DbConnType::Sqlite),
            _ => None,
        };
        let disabled = format!("`DATABASE_URL` is a {name} URL, but the '{feature}' feature is not enabled");
        assert!(backend(url) == enabled.ok_or(disabled), "{url}");
    }

    for url in ["", "MySQL://host/db", "\"postgresql://host/db\"", "postgresql", "missing/db.sqlite3"] {
        let error = backend(url).err().unwrap();
        assert!(error.starts_with("`DATABASE_URL` does not match any known database scheme"), "{url}: {error}");
        assert_eq!(error.contains(&format!("no existing SQLite database was found at '{url}'")), cfg!(sqlite), "{url}");
    }

    // The path of a file that exists is SQLite as well
    #[cfg(sqlite)]
    assert!(backend("Cargo.toml") == Ok(DbConnType::Sqlite));
}

#[cfg(mysql)]
#[test]
fn urls_for_the_mysql_driver() {
    assert_eq!(mysql_url("mysql://host/mariadb:"), "mysql://host/mariadb:");
    assert_eq!(mysql_url("mariadb://user@host/db?ssl_mode=required"), "mysql://user@host/db?ssl_mode=required");
}

/// The steps of an independent bootstrap, which are the same on each backend.
fn assert_bootstraps_without_config(url: &str) {
    use bootstrap::{DeploymentError, connect, migrate, verify_deployment};
    use diesel::{dsl::sql, sql_types::BigInt};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let conn_type = DbConnType::from_url(url).unwrap();
    assert_eq!(conn_type.capabilities(), []);

    // The migrations have to succeed. The start stops at the first that doesn't.
    let mut conn = connect(&conn_type, url).unwrap();
    let read_only = match &conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => "SET SESSION TRANSACTION READ ONLY",
        #[cfg(postgresql)]
        DbConnInner::Postgresql(_) => "SET default_transaction_read_only = on",
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => "PRAGMA query_only = ON",
    };
    conn.batch_execute(read_only).unwrap();
    match catch_unwind(AssertUnwindSafe(|| migrate(&mut conn, false))) {
        // With PostgreSQL it is up to the caller how the start ends
        Ok(result) => {
            assert!(conn_type.serializes_migrations());
            assert!(matches!(&result, Err(MigrationError::Failed(e)) if e.contains("read-only")), "{result:?}");
        }
        Err(panic) => {
            assert!(!conn_type.serializes_migrations());
            let message = panic.downcast_ref::<String>().unwrap();
            assert!(message.starts_with("Error running migrations: "), "{message}");
        }
    }

    // The deployment is known before anything is migrated
    let mut conn = connect(&conn_type, url).unwrap();
    #[cfg(postgresql)]
    if conn_type == DbConnType::Postgresql {
        let comment = |conn: &mut DbConnInner, comment: &str| {
            conn.batch_execute(&format!(
                "DO $$ BEGIN EXECUTE format('COMMENT ON DATABASE %I IS {comment}', current_database()); END $$"
            ))
            .unwrap();
        };
        for (text, expected) in [
            ("NULL", "missing"),
            ("''synthetic-1''", "missing"),
            ("''vaultwarden deployment synthetic-2''", "mismatch"),
            ("''vaultwarden deployment synthetic-1 ''", "mismatch"),
            ("''vaultwarden deployment ''", "mismatch"),
            ("''vaultwarden deployment synthetic-1''", "verified"),
        ] {
            comment(&mut conn, text);
            let found = match verify_deployment(&mut conn, "synthetic-1") {
                Ok(()) => "verified",
                Err(DeploymentError::Missing) => "missing",
                Err(DeploymentError::Mismatch) => "mismatch",
                Err(e) => panic!("{e:?}"),
            };
            assert_eq!(found, expected, "{text}");
        }
        comment(&mut conn, "NULL");

        conn.batch_execute("BEGIN").unwrap();
        conn.batch_execute("NONSENSE").unwrap_err();
        assert!(matches!(verify_deployment(&mut conn, "synthetic-1"), Err(DeploymentError::Unavailable(_))));
        conn.batch_execute("ROLLBACK").unwrap();
    }
    if !url.starts_with("postgres") {
        assert!(matches!(verify_deployment(&mut conn, "synthetic-1"), Err(DeploymentError::Unsupported)));
    }

    // A second time changes nothing
    let count = |conn: &mut DbConnInner| {
        diesel::select(sql::<BigInt>("(SELECT COUNT(*) FROM __diesel_schema_migrations)")).get_result::<i64>(conn)
    };
    migrate(&mut conn, false).unwrap();
    let applied = count(&mut conn).unwrap();
    assert!(applied > 50, "{applied}");
    migrate(&mut conn, false).unwrap();
    assert_eq!(count(&mut conn), Ok(applied));

    // Only the migrations of the others turn the foreign keys off, and there are no accounts here
    if conn_type.serializes_migrations() {
        conn.batch_execute("SET session_replication_role = replica").unwrap();
    }
    fixtures::assert_converts_once(&mut conn);
}

/// tools/standalone-baseline/bootstrap.test.mjs runs it, with a database and a config that can't be loaded.
#[test]
#[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
fn bootstrap_of_a_database_server_without_config() {
    assert_bootstraps_without_config(&std::env::var("VW_BASELINE_DATABASE_URL").unwrap());
}

#[cfg(sqlite)]
mod sqlite {
    use super::*;

    use diesel::{
        QueryDsl, QueryableByName,
        migration::{Migration, MigrationSource},
        sql_types::{BigInt, Text},
        sqlite::Sqlite,
    };

    /// SQLite doesn't convert the credentials before the jobs are scheduled.
    fn converts_later(_: &mut DbConnInner) {
        unreachable!();
    }

    const IN_CHILD: &str = "VAULTWARDEN_BOOTSTRAP_TEST";

    /// Runs `test` in a process of its own with this environment, as `CONFIG` is loaded once in each. It starts in an
    /// empty folder with an empty `data`.
    fn isolated(env: &[(&str, &str)], test: impl AsyncFnOnce()) {
        if std::env::var_os(IN_CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            return runtime.block_on(test());
        }
        let folder = std::env::temp_dir().join(format!("vaultwarden-db-{}", crate::util::get_uuid()));
        std::fs::create_dir_all(folder.join("data")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .current_dir(&folder)
            .env_clear()
            .env(IN_CHILD, "1")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        std::fs::remove_dir_all(folder).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn bootstrap_without_config() {
        // Loading this config would end the process
        isolated(&[("ICON_CACHE_TTL", "not-a-number"), ("DATABASE_URL", "oracle://host/db")], async || {
            let url = "sqlite://data/other.sqlite3";
            assert_bootstraps_without_config(url);

            // The write-ahead log is an argument, and the database keeps it
            let mut conn = bootstrap::connect(&DbConnType::Sqlite, url).unwrap();
            assert_eq!(journal_mode(&mut conn), "delete");
            bootstrap::migrate(&mut conn, true).unwrap();
            assert_eq!(journal_mode(&mut conn), "wal");
            // Why this connection must not serve requests
            assert_eq!(pragma(&mut conn, "foreign_keys"), 0);
        });
    }

    #[test]
    fn a_connection_that_fails() {
        for url in ["sqlite://missing-folder/db.sqlite3", "sqlite://missing.sqlite3?mode=rw"] {
            let error = bootstrap::connect(&DbConnType::Sqlite, url).err().unwrap();
            assert_eq!(error, diesel::ConnectionError::BadConnection("unable to open database file".to_owned()));
            // That of the pool has the same cause
            let error = DbConnManager::new(url).establish_connection().err().unwrap();
            assert_eq!(error.to_string(), "unable to open database file");
        }
    }

    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type = BigInt)]
        value: i64,
    }

    #[derive(Debug, PartialEq, QueryableByName)]
    struct Applied {
        #[diesel(sql_type = Text)]
        version: String,
        #[diesel(sql_type = Text)]
        run_on: String,
    }

    fn pragma(conn: &mut DbConnInner, name: &str) -> i64 {
        let sql = format!("SELECT {name} AS value FROM pragma_{name}");
        diesel::sql_query(sql).get_result::<Count>(conn).unwrap().value
    }

    fn journal_mode(conn: &mut DbConnInner) -> String {
        diesel::dsl::sql::<Text>("PRAGMA journal_mode").get_result(conn).unwrap()
    }

    async fn applied(pool: &DbPool) -> Vec<Applied> {
        let sql = "SELECT version, CAST(run_on AS TEXT) AS run_on FROM __diesel_schema_migrations ORDER BY version";
        pool.get().await.unwrap().run(|conn| diesel::sql_query(sql).load(conn)).await.unwrap()
    }

    #[test]
    fn a_new_database_and_the_next_start() {
        isolated(&[], async || {
            let pool = DbPool::from_config(converts_later).unwrap();
            assert!(ACTIVE_DB_TYPE.get() == Some(&DbConnType::Sqlite));

            let first = applied(&pool).await;
            let migrations: Vec<Box<dyn Migration<Sqlite>>> = sqlite_migrations::MIGRATIONS.migrations().unwrap();
            let versions: Vec<_> = migrations.iter().map(|m| m.name().version().to_string()).collect();
            assert!(first.iter().map(|m| &m.version).eq(versions.iter()), "{first:?}");

            // What the connections of the pool have set. That of the migrations has its foreign keys off, and no timeout.
            pool.get()
                .await
                .unwrap()
                .run(|conn| {
                    assert_eq!(journal_mode(conn), "wal");
                    assert_eq!(pragma(conn, "foreign_keys"), 1);
                    assert_eq!(
                        diesel::dsl::sql::<BigInt>("PRAGMA busy_timeout").get_result::<i64>(conn).unwrap(),
                        5000
                    );
                    assert_eq!(pragma(conn, "synchronous"), 1);
                    // The schema is there
                    let users = schema::users::table.count().get_result::<i64>(conn).unwrap();
                    assert_eq!(users, 0);
                })
                .await;

            let next = DbPool::from_config(converts_later).unwrap();
            assert_eq!(applied(&next).await, first);
        });
    }

    /// The URL of the pool is the only source of its backend, whatever the config has.
    #[test]
    fn pool_of_another_url_than_the_configured() {
        let configured = if cfg!(postgresql) {
            "postgresql://127.0.0.1:1/fixture"
        } else {
            "sqlite://data/configured.sqlite3"
        };
        isolated(&[("DATABASE_URL", configured)], async || {
            assert_eq!(CONFIG.database_url(), configured);
            let pool = DbPool::open("sqlite://data/other.sqlite3").unwrap();
            assert!(ACTIVE_DB_TYPE.get() == Some(&DbConnType::Sqlite));
            let mut conn = pool.pool.as_ref().unwrap().get().unwrap();
            assert!(matches!(*conn, DbConnInner::Sqlite(_)));
            assert_eq!(pragma(&mut conn, "synchronous"), 1);
            drop(conn);

            let error = DbPool::open("oracle://host/db").err().unwrap();
            assert!(error.message().starts_with("`DATABASE_URL` does not match any known database scheme"));
            assert!(!std::path::Path::new("data/configured.sqlite3").exists());
        });
    }

    #[test]
    fn defaults_of_the_pool() {
        isolated(&[], async || {
            let pool = DbPool::from_config(converts_later).unwrap();
            let inner = pool.pool.as_ref().unwrap();
            assert_eq!((inner.max_size(), inner.min_idle()), (10, Some(2)));
            assert_eq!(inner.idle_timeout(), Some(Duration::from_secs(600)));
            assert_eq!(inner.connection_timeout(), Duration::from_secs(30));
            assert_eq!(inner.max_lifetime(), Some(Duration::from_mins(30)));
            assert!(inner.test_on_check_out());
            assert_eq!(pool.semaphore.available_permits(), 10);
            // It waits for these before it returns
            assert_eq!(inner.state().connections, 2);
        });
    }

    #[test]
    fn configured_pool() {
        let env = [
            ("DATABASE_MAX_CONNS", "7"),
            ("DATABASE_MIN_CONNS", "3"),
            ("DATABASE_IDLE_TIMEOUT", "11"),
            ("DATABASE_TIMEOUT", "13"),
            ("DATABASE_CONN_INIT", "PRAGMA busy_timeout = 1234"),
            ("ENABLE_DB_WAL", "false"),
        ];
        isolated(&env, async || {
            let pool = DbPool::from_config(converts_later).unwrap();
            let inner = pool.pool.as_ref().unwrap();
            assert_eq!((inner.max_size(), inner.min_idle()), (7, Some(3)));
            assert_eq!(inner.idle_timeout(), Some(Duration::from_secs(11)));
            assert_eq!(inner.connection_timeout(), Duration::from_secs(13));
            assert_eq!(pool.semaphore.available_permits(), 7);
            pool.get()
                .await
                .unwrap()
                .run(|conn| {
                    assert_eq!(journal_mode(conn), "delete");
                    assert_eq!(
                        diesel::dsl::sql::<BigInt>("PRAGMA busy_timeout").get_result::<i64>(conn).unwrap(),
                        1234
                    );
                    // It replaces the default, which sets this as well
                    assert_eq!(pragma(conn, "synchronous"), 2);
                })
                .await;
        });
    }
}

/// What servers that share a PostgreSQL database rely on when they start, see docs/ha/DB-03-serialized-migrations.md.
/// tools/standalone-baseline/migrations.test.mjs runs these, and has the same with whole servers.
#[cfg(postgresql)]
mod postgresql {
    use std::{
        sync::{Barrier, atomic::AtomicUsize},
        thread::{scope, sleep},
        time::Instant,
    };

    use diesel::{
        Connection,
        dsl::sql,
        migration::{Migration, MigrationSource},
        pg::{Pg, PgConnection},
        sql_types::{Bool, Integer, Text},
    };
    use diesel_migrations::MigrationHarness;

    use super::*;
    use crate::db::{
        bootstrap::{connect, exclusively, migrate, postgresql_lock},
        models::{TwoFactor, TwoFactorType},
    };

    const PATIENT: Duration = Duration::from_secs(60);

    /// An empty database of its own on the server of the test run.
    struct Database {
        url: String,
        name: String,
    }

    fn server() -> (String, String) {
        let url = std::env::var("VW_BASELINE_DATABASE_URL").unwrap();
        let (server, _) = url.rsplit_once('/').unwrap();
        (server.to_owned(), url)
    }

    impl Database {
        fn new() -> Self {
            let (server, admin) = server();
            let name = format!("migrations_{}", crate::util::get_uuid().replace('-', ""));
            PgConnection::establish(&admin).unwrap().batch_execute(&format!("CREATE DATABASE {name}")).unwrap();
            Self {
                url: format!("{server}/{name}"),
                name,
            }
        }

        /// With the first `count` migrations.
        fn at(count: usize) -> Self {
            let database = Self::new();
            let mut conn = database.raw();
            conn.applied_migrations().unwrap();
            for migration in &migrations()[..count] {
                conn.run_migration(migration).unwrap();
            }
            database
        }

        fn raw(&self) -> PgConnection {
            PgConnection::establish(&self.url).unwrap()
        }

        fn connect(&self) -> DbConnInner {
            connect(&DbConnType::Postgresql, &self.url).unwrap()
        }

        /// What a server does to this database when it starts.
        fn bootstrap(&self, running: &AtomicUsize) -> Result<Result<(), MigrationError>, LockError> {
            exclusively(&mut self.connect(), PATIENT, |conn| {
                assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0, "two at the same time");
                let result = migrate(conn, false);
                if result.is_ok() {
                    TwoFactor::migrate_u2f_to_webauthn(conn).unwrap();
                    TwoFactor::migrate_credential_to_passkey(conn).unwrap();
                }
                running.fetch_sub(1, Ordering::SeqCst);
                result
            })
        }

        /// The versions in the order in which they were stored, each in a transaction of its own.
        fn applied(&self) -> Vec<String> {
            sql::<Text>("SELECT version FROM __diesel_schema_migrations ORDER BY xmin::text::bigint")
                .load(&mut self.raw())
                .unwrap()
        }

        fn is_locked(&self) -> bool {
            sql::<Bool>(
                "SELECT EXISTS (SELECT FROM pg_locks JOIN pg_database d ON d.oid = database \
                WHERE locktype = 'advisory' AND datname = current_database())",
            )
            .get_result(&mut self.raw())
            .unwrap()
        }
    }

    impl Drop for Database {
        fn drop(&mut self) {
            let drop = format!("DROP DATABASE {} WITH (FORCE)", self.name);
            PgConnection::establish(&server().1).unwrap().batch_execute(&drop).unwrap();
        }
    }

    fn migrations() -> Vec<Box<dyn Migration<Pg>>> {
        let mut migrations = MigrationSource::<Pg>::migrations(&postgresql_migrations::MIGRATIONS).unwrap();
        migrations.sort_by_key(|migration| migration.name().version().to_string());
        migrations
    }

    fn versions() -> Vec<String> {
        migrations().iter().map(|migration| migration.name().version().to_string()).collect()
    }

    /// Calls `start` in several threads at the same time.
    fn together<T: Send>(start: impl Fn() -> T + Sync) -> Vec<T> {
        const SERVERS: usize = 6;
        let barrier = Barrier::new(SERVERS);
        let started = || {
            barrier.wait();
            start()
        };
        scope(|scope| {
            // All have to be started before the first is joined
            #[expect(clippy::needless_collect)]
            let threads: Vec<_> = (0..SERVERS).map(|_| scope.spawn(started)).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        })
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn servers_that_start_together_migrate_once_and_in_order() {
        for count in [0, 1, 40, versions().len()] {
            let database = Database::at(count);
            let running = AtomicUsize::new(0);
            for result in together(|| database.bootstrap(&running)) {
                result.unwrap().unwrap();
            }
            assert_eq!(database.applied(), versions(), "from {count}");
            assert!(!database.is_locked());
        }
    }

    /// The lock covers all steps, whatever they commit.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn the_lock_lasts_until_the_last_step_is_done() {
        let database = Database::new();
        let refused = || exclusively(&mut database.connect(), Duration::ZERO, |_| ());
        let holder = exclusively(&mut database.connect(), PATIENT, |conn| {
            migrate(conn, false).unwrap();
            assert!(matches!(refused(), Err(LockError::Held(Some(_)))));
            conn.batch_execute("BEGIN; COMMIT; BEGIN; ROLLBACK").unwrap();
            let pid = sql::<Integer>("SELECT pg_backend_pid()").get_result::<i32>(conn).unwrap();
            assert!(matches!(refused(), Err(LockError::Held(Some(holder))) if holder == pid));

            // PostgreSQL notices a host that is gone
            let setting = |conn: &mut DbConnInner, name| {
                sql::<Text>(&format!("SHOW tcp_keepalives_{name}")).get_result::<String>(conn).unwrap()
            };
            assert_eq!(["idle", "interval", "count"].map(|name| setting(conn, name)), ["30", "10", "3"]);
        });
        holder.unwrap();
        refused().unwrap();
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_server_that_waited_too_long_does_nothing() {
        let database = Database::new();
        exclusively(&mut database.connect(), PATIENT, |_| {
            let started = Instant::now();
            let result =
                exclusively(&mut database.connect(), Duration::from_secs(2), |_| unreachable!("without the lock"));
            assert!(matches!(result, Err::<(), _>(LockError::Held(Some(_)))));
            assert!((2..10).contains(&started.elapsed().as_secs()), "{:?}", started.elapsed());
        })
        .unwrap();
    }

    /// The next server goes on with the migration that didn't get to its end.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_lost_connection_releases_the_lock() {
        let database = Database::at(40);
        let running = AtomicUsize::new(0);
        scope(|scope| {
            let waiting = exclusively(&mut database.connect(), PATIENT, |conn| {
                let waiting = scope.spawn(|| database.bootstrap(&running));
                conn.batch_execute(&format!("BEGIN; CREATE TABLE half (id TEXT); INSERT INTO __diesel_schema_migrations VALUES ('{}')", versions()[40]))
                    .unwrap();
                sleep(Duration::from_millis(1500));
                assert!(!waiting.is_finished());
                let terminate = "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' AND granted \
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
                assert!(sql::<Bool>(terminate).get_result::<bool>(&mut database.raw()).unwrap());
                // It can't go on without the lock
                conn.batch_execute("COMMIT").unwrap_err();
                migrate(conn, false).unwrap_err();
                waiting
            })
            .unwrap();
            waiting.join().unwrap().unwrap().unwrap();
        });
        assert_eq!(database.applied(), versions());
        assert!(database.raw().batch_execute("SELECT FROM half").is_err());
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_failed_migration_fails_every_server() {
        let database = Database::at(40);
        // The name of a table that a later migration creates
        database.raw().batch_execute("CREATE TABLE sends_otp (conflict TEXT)").unwrap();
        let running = AtomicUsize::new(0);
        for result in together(|| database.bootstrap(&running)) {
            let result = result.unwrap();
            assert!(matches!(&result, Err(MigrationError::Failed(e)) if e.contains("add_sends_emails")), "{result:?}");
        }
        // Those before it stay, and the next start goes on from there
        let applied = database.applied();
        assert!(applied.len() > 40 && versions().starts_with(&applied), "{applied:?}");
        assert!(!database.is_locked());
        assert!(database.raw().batch_execute("SELECT auth_type FROM sends").is_err());
        database.raw().batch_execute("DROP TABLE sends_otp").unwrap();
        database.bootstrap(&running).unwrap().unwrap();
        assert_eq!(database.applied(), versions());
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_newer_schema_is_refused_and_left_alone() {
        let database = Database::at(40);
        // Versions of builds from before two migrations were renamed are no reason
        let record = "INSERT INTO __diesel_schema_migrations (version) VALUES";
        database.raw().batch_execute(&format!("{record} ('20210210174254'), ('20220721200424')")).unwrap();
        exclusively(&mut database.connect(), PATIENT, |conn| {
            conn.batch_execute("BEGIN").unwrap();
            migrate(conn, false).unwrap();
            conn.batch_execute("ROLLBACK").unwrap();
        })
        .unwrap();

        // One of these is older than the last that this build has
        database.raw().batch_execute(&format!("{record} ('29990101000000'), ('20190101000000')")).unwrap();
        let before = database.applied();
        let result = database.bootstrap(&AtomicUsize::new(0)).unwrap();
        assert!(
            matches!(&result, Err(MigrationError::Newer(unknown)) if *unknown == ["20190101000000", "29990101000000"]),
            "{result:?}"
        );
        assert_eq!(database.applied(), before);
    }

    /// A pooler in transaction mode can give a new connection the session that another server took the lock in. To
    /// PostgreSQL that is the same session, which may have its lock twice.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_session_that_already_has_the_lock_does_not_get_it_again() {
        let database = Database::new();
        let mut session = database.raw();
        postgresql_lock::acquire(&mut session, Duration::ZERO).unwrap();
        assert!(matches!(postgresql_lock::acquire(&mut session, Duration::ZERO), Err(LockError::Held(Some(_)))));
        // Released once is released
        postgresql_lock::release(&mut session);
        assert!(!database.is_locked());
        // Another session than the one with the lock only logs that
        postgresql_lock::release(&mut session);
    }

    /// Even without the lock the conversions don't get in each other's way, nor in that of a server that is running.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn conversions_that_run_together_convert_once() {
        let database = Database::at(versions().len());
        // The accounts aren't needed for this
        let mut conn = database.raw();
        conn.batch_execute("ALTER TABLE twofactor DROP CONSTRAINT twofactor_user_uuid_fkey").unwrap();
        for i in 0..40 {
            fixtures::insert(&mut database.connect(), &format!("u2f-{i}"), TwoFactorType::U2f, &fixtures::u2f());
            fixtures::insert(&mut database.connect(), &format!("v3-{i}"), TwoFactorType::Webauthn, &fixtures::v3());
        }
        let ids = |conn: &mut PgConnection| {
            sql::<Text>("SELECT uuid FROM twofactor WHERE user_uuid LIKE 'v3-%' ORDER BY uuid")
                .load::<String>(conn)
                .unwrap()
        };
        let before = ids(&mut conn);
        together(|| {
            let mut conn = database.connect();
            TwoFactor::migrate_u2f_to_webauthn(&mut conn).unwrap();
            TwoFactor::migrate_credential_to_passkey(&mut conn).unwrap();
        });
        let rows = |kind: i32, conn: &mut PgConnection| {
            let select = format!("SELECT user_uuid, data FROM twofactor WHERE atype = {kind} ORDER BY user_uuid");
            sql::<(Text, Text)>(&select).load::<(String, String)>(conn).unwrap()
        };
        let old = rows(4, &mut conn);
        let new = rows(7, &mut conn);
        assert_eq!((old.len(), new.len()), (40, 80));
        let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert!(old.iter().all(|(_, text)| parse(text) == fixtures::migrated_u2f()));
        for (user, text) in new {
            let expected = if user.starts_with("u2f") {
                fixtures::from_u2f()
            } else {
                fixtures::from_v3()
            };
            assert_eq!(parse(&text), expected, "{user}");
        }
        assert_eq!(ids(&mut conn), before);
    }
}
