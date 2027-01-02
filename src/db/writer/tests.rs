use super::*;
#[cfg(postgresql)]
use diesel::connection::SimpleConnection;

#[test]
fn deployment_checkout_has_a_five_second_ceiling() {
    assert_eq!(ACQUIRE_LIMIT, Duration::from_secs(5));
    assert_eq!(unavailable().get_code(), 503);
}

#[cfg(postgresql)]
#[test]
#[ignore = "needs VW_DB07_DATABASE_URL, run by the writer-change lab"]
fn writer_session_contract() {
    use super::super::{DbConnType, RevisionScope, bootstrap};
    use diesel::{RunQueryDsl, dsl::sql, r2d2::CustomizeConnection, sql_types::Text};
    let url = std::env::var("VW_DB07_DATABASE_URL").unwrap();
    let mut conn = bootstrap::connect(&DbConnType::Postgresql, &url).unwrap();
    verify(&mut conn).unwrap();
    for setting in ["idle_session_timeout", "idle_in_transaction_session_timeout"] {
        assert_eq!(
            sql::<Text>(&format!("SELECT current_setting('{setting}')")).get_result::<String>(&mut conn).unwrap(),
            "0"
        );
    }
    conn.batch_execute("SET default_transaction_read_only = on").unwrap();
    assert!(verify(&mut conn).is_err());
    let options = crate::db::PoolConnOptions {
        deployment_id: Some("db07-lab".to_owned()),
        options: crate::db::DbConnOptions {
            init_stmts: String::new(),
        },
    };
    assert!(options.on_acquire(&mut conn).is_err(), "new sessions are checked after initialization");
    conn.batch_execute("BEGIN READ WRITE").unwrap();
    assert!(verify(&mut conn).is_err(), "default read-only remains a refusal even inside a read/write transaction");
    conn.batch_execute("ROLLBACK").unwrap();
    {
        use diesel::r2d2::ManageConnection;
        let writer = bootstrap::WriterUrl::parse(&url).unwrap();
        let manager = crate::db::DbConnManager {
            database: Arc::new(crate::db::Database::Deployment(writer.for_libpq(Duration::from_secs(2)))),
        };
        assert!(manager.is_valid(&mut conn).is_err(), "checkout checks role, not only a ping");
    }
    conn.batch_execute("SET default_transaction_read_only = off").unwrap();
    conn.batch_execute("BEGIN READ ONLY").unwrap();
    assert!(verify(&mut conn).is_err());
    conn.batch_execute("ROLLBACK").unwrap();
    verify(&mut conn).unwrap();
    drop(conn);

    rocket::execute(async {
        let writer = bootstrap::WriterUrl::parse(&url).unwrap();
        let pool = DbPool::open_deployment(&writer, "db07-lab").unwrap();
        let conn = pool.get().await.unwrap();
        conn.run(|conn| conn.batch_execute("SET default_transaction_read_only = on")).await.unwrap();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let result = conn
            .transaction(RevisionScope::Users(vec![]), async || {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;
        assert_eq!(result.unwrap_err().get_code(), 503);
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "no mutation ran or was replayed after a failed preflight"
        );
        conn.run(|conn| conn.batch_execute("SET default_transaction_read_only = off")).await.unwrap();
        drop(conn);

        // Age retirement belongs to the pool. Healthy guards can remain idle during external work and CPU pauses.
        let idle = pool.get().await.unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        idle.run(verify).await.unwrap();
        idle.transaction(RevisionScope::Users(vec![]), async || {
            tokio::time::sleep(Duration::from_secs(6)).await;
            Ok(())
        })
        .await
        .unwrap();
        println!("DB07 held-handle healthy_idle_6s=ok transaction_idle_6s=ok");
        drop(idle);
        assert!(pool.get().await.is_ok(), "pool recovers without restarting");

        for (name, pool) in [("deployment", pool), ("standalone", DbPool::open(&url).unwrap())] {
            let conn = pool.get().await.unwrap();
            let mut durations = Vec::new();
            for _ in 0..100 {
                let start = std::time::Instant::now();
                conn.transaction(RevisionScope::Users(vec![]), async || Ok(())).await.unwrap();
                durations.push(start.elapsed().as_micros());
            }
            durations.sort_unstable();
            println!(
                "DB07 transaction-latency {name} p50_us={} p95_us={} p99_us={}",
                durations[49], durations[94], durations[98]
            );
        }
    });
}

/// Uses the shipping routes, guards and responder with the deployment pool. No managed startup is selected or wired.
#[cfg(postgresql)]
#[test]
#[ignore = "started by tools/fault-environment/writer-changes.test.mjs"]
fn writer_pool_lab_replica() {
    use super::super::{DbConnType, bootstrap};
    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::init_logging().unwrap();
        crate::check_data_folder().await;
        crate::auth::initialize_keys().await.unwrap();
        crate::create_dir(&CONFIG.tmp_folder(), "tmp folder");
        let url = CONFIG.database_url();
        let mut conn = bootstrap::connect(&DbConnType::Postgresql, &url).unwrap();
        let mut turns = bootstrap::Turns::new(bootstrap::MIGRATION_WAIT, bootstrap::Incompatible::Refuse);
        bootstrap::migrate(&mut conn, false, &mut turns).unwrap();
        bootstrap::exclusively(&mut conn, &mut turns, |conn| {
            crate::convert_credentials(conn);
            Ok(())
        })
        .unwrap();
        conn.batch_execute(
            "DO $$ BEGIN EXECUTE format('COMMENT ON DATABASE %I IS %L', current_database(), \
             'vaultwarden deployment db07-lab'); END $$",
        )
        .unwrap();
        drop(conn);
        let mut url = url::Url::parse(&url).unwrap();
        if !url.query_pairs().any(|(key, _)| key == "sslmode") {
            url.query_pairs_mut().append_pair("sslmode", "disable");
        }
        let writer = bootstrap::WriterUrl::parse(url.as_str()).unwrap();
        let pool = if std::env::var_os("VW_DB07_LAB_STANDALONE").is_some() {
            DbPool::open(url.as_str()).unwrap()
        } else {
            DbPool::open_deployment(&writer, "db07-lab").unwrap()
        };
        crate::launch_rocket(pool, true).await.unwrap();
    });
}

#[cfg(postgresql)]
#[test]
#[ignore = "needs VW_DB07_DATABASE_URL, run by writer-pool-cost.mjs"]
fn writer_tls_connection_cost() {
    let writer = crate::db::bootstrap::WriterUrl::parse(&std::env::var("VW_DB07_DATABASE_URL").unwrap()).unwrap();
    let mut times = Vec::new();
    for _ in 0..100 {
        let start = std::time::Instant::now();
        let conn = crate::db::bootstrap::connect_within(&writer, Duration::from_secs(5)).unwrap();
        times.push(start.elapsed().as_micros());
        drop(conn);
    }
    times.sort_unstable();
    println!("DB07 tls-connect samples=100 p50_us={} p95_us={} p99_us={}", times[49], times[94], times[98]);
}

#[cfg(postgresql)]
#[test]
#[ignore = "needs a synchronous writer/standby pair, run by DB-07 planned drill"]
fn writer_migration_contract() {
    use super::super::{
        DbConnType,
        bootstrap::{self, Incompatible, MigrationError, Turns},
    };
    use diesel::{RunQueryDsl, sql_types::Text};
    let primary = std::env::var("VW_DB07_DATABASE_URL").unwrap();
    let standby = std::env::var("VW_DB07_STANDBY_URL").unwrap();
    let mut control = bootstrap::connect(&DbConnType::Postgresql, &primary).unwrap();
    let version: String =
        diesel::dsl::sql::<Text>("SELECT version FROM __diesel_schema_migrations ORDER BY version DESC LIMIT 1")
            .get_result(&mut control)
            .unwrap();
    for pending in [false, true] {
        if pending {
            control
                .batch_execute(&format!("DELETE FROM __diesel_schema_migrations WHERE version='{version}'"))
                .unwrap();
        }
        for (name, url) in [("standby", &standby), ("read-only primary", &primary)] {
            let mut conn = bootstrap::connect(&DbConnType::Postgresql, url).unwrap();
            if name == "read-only primary" {
                conn.batch_execute("SET default_transaction_read_only=on").unwrap();
            }
            let result =
                bootstrap::migrate(&mut conn, false, &mut Turns::new(Duration::from_secs(2), Incompatible::Refuse));
            assert!(matches!(result, Err(MigrationError::NotWriter)), "{name} pending={pending}: {result:?}");
        }
        if pending {
            control
                .batch_execute(&format!("INSERT INTO __diesel_schema_migrations(version) VALUES ('{version}')"))
                .unwrap();
        }
    }
    println!("DB07 migration-non-writer standby/readonly x current/pending=NotWriter");
}

#[cfg(postgresql)]
#[test]
#[ignore = "needs VW_DB07_DATABASE_URL; run by DB-07 contract drill"]
fn writer_commit_result() {
    use super::super::{DbConnType, RevisionScope, bootstrap};
    use diesel::{RunQueryDsl, sql_types::Integer};
    rocket::execute(async {
        let url = std::env::var("VW_DB07_DATABASE_URL").unwrap();
        let writer = bootstrap::WriterUrl::parse(&url).unwrap();
        let pool = DbPool::open_deployment(&writer, "db07-lab").unwrap();
        let conn = pool.get().await.unwrap();
        let pid = conn
            .run(|conn| diesel::dsl::sql::<Integer>("SELECT pg_backend_pid()").get_result::<i32>(conn))
            .await
            .unwrap();
        let result = conn
            .transaction(RevisionScope::Users(vec![]), async || {
                let mut observer = bootstrap::connect(&DbConnType::Postgresql, &url).unwrap();
                observer.batch_execute(&format!("SELECT pg_terminate_backend({pid})")).unwrap();
                Ok(())
            })
            .await;
        // Assert transaction_then's own result, before any later model read can conceal a swallowed COMMIT error.
        assert_eq!(result.unwrap_err().get_code(), 503);
        println!("DB07 commit-outcome=503 closure=Ok later-model-read=none");
    });
}

#[cfg(postgresql)]
#[test]
#[ignore = "controlled by writer-checkout.test.mjs over stdin/stdout"]
fn writer_checkout_driver() {
    use super::super::bootstrap;
    use std::io::{BufRead, Write};
    rocket::execute(async {
        let url = std::env::var("VW_DB07_DATABASE_URL").unwrap();
        let writer = bootstrap::WriterUrl::parse(&url).unwrap();
        let pool = if std::env::var_os("VW_DB07_LAB_STANDALONE").is_some() {
            DbPool::open(&url)
        } else {
            DbPool::open_deployment(&writer, "db07-lab")
        }
        .unwrap();
        let held = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let mut raw = Vec::new();
        let mut permits = Vec::new();
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        println!("DB07 {{\"event\":\"ready\"}}");
        std::io::stdout().flush().unwrap();
        while let Some(command) = receive.recv().await {
            let words: Vec<_> = command.split_whitespace().collect();
            match words[0] {
                "get" | "hold" => {
                    let save = words[0] == "hold";
                    let id = words[1].to_owned();
                    let pool = pool.clone();
                    let held = Arc::clone(&held);
                    tokio::spawn(async move {
                        let start = std::time::Instant::now();
                        let result = pool.get().await;
                        let status = match result {
                            Ok(conn) => {
                                if save {
                                    held.lock().await.push(conn);
                                }
                                200
                            }
                            Err(e) => e.get_code(),
                        };
                        println!(
                            "DB07 {{\"event\":\"get\",\"id\":\"{id}\",\"status\":{status},\"ms\":{}}}",
                            start.elapsed().as_millis()
                        );
                    });
                }
                "query" => {
                    let pool = pool.clone();
                    tokio::spawn(async move {
                        let conn = pool.get().await.unwrap();
                        let start = std::time::Instant::now();
                        let result = conn.run(|conn| conn.batch_execute("SELECT pg_sleep(30)")).await;
                        assert!(result.is_err(), "in-flight query must lose its silently failed peer");
                        println!("DB07 {{\"event\":\"query-lost\",\"ms\":{}}}", start.elapsed().as_millis());
                    });
                }
                "release" => {
                    held.lock().await.pop();
                    println!("DB07 {{\"event\":\"released\"}}");
                }
                "permithold" => {
                    for _ in 0..2 {
                        permits.push(Arc::clone(&pool.semaphore).acquire_owned().await.unwrap());
                    }
                    println!("DB07 {{\"event\":\"permitsheld\"}}");
                }
                "permitrelease" => {
                    permits.pop();
                }
                "rawhold" => {
                    for _ in 0..2 {
                        raw.push(pool.pool.as_ref().unwrap().get().unwrap());
                    }
                    println!("DB07 {{\"event\":\"rawheld\"}}");
                }
                "rawrelease" => {
                    raw.clear();
                    println!("DB07 {{\"event\":\"rawreleased\"}}");
                }
                "settings" => {
                    let inner = pool.pool.as_ref().unwrap();
                    println!(
                        "DB07 {{\"event\":\"settings\",\"max\":{},\"min\":{},\"idle\":{},\"lifetime\":{},\"timeout\":{}}}",
                        inner.max_size(),
                        inner.min_idle().unwrap(),
                        inner.idle_timeout().unwrap().as_secs(),
                        inner.max_lifetime().unwrap().as_secs(),
                        inner.connection_timeout().as_secs()
                    );
                }
                "state" => println!("DB07 {{\"event\":\"state\",\"permits\":{}}}", pool.semaphore.available_permits()),
                "quit" => break,
                _ => panic!("unknown checkout command"),
            }
            std::io::stdout().flush().unwrap();
        }
    });
}

#[cfg(postgresql)]
#[test]
#[ignore = "controlled by planned migration lock/promotion drill"]
fn writer_migrate_once() {
    use super::super::{
        DbConnType,
        bootstrap::{self, Incompatible, Turns},
    };
    let url = std::env::var("VW_DB07_DATABASE_URL").unwrap();
    let mut conn = bootstrap::connect(&DbConnType::Postgresql, &url).unwrap();
    let result = bootstrap::migrate(&mut conn, false, &mut Turns::new(Duration::from_secs(5), Incompatible::Refuse));
    println!("DB07 migration-result={result:?}");
}
