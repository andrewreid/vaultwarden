use super::*;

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
    let panic = catch_unwind(AssertUnwindSafe(|| migrate(&mut conn, false))).unwrap_err();
    let message = panic.downcast_ref::<String>().unwrap();
    assert!(message.starts_with("Error running migrations: "), "{message}");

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
    migrate(&mut conn, false);
    let applied = count(&mut conn).unwrap();
    assert!(applied > 50, "{applied}");
    migrate(&mut conn, false);
    assert_eq!(count(&mut conn), Ok(applied));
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
            bootstrap::migrate(&mut conn, true);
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
            let pool = DbPool::from_config().unwrap();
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

            let next = DbPool::from_config().unwrap();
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
            let pool = DbPool::from_config().unwrap();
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
            let pool = DbPool::from_config().unwrap();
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
