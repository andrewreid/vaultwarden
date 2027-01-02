use diesel::connection::SimpleConnection;
use std::sync::OnceLock;

use crate::{
    CONFIG,
    db::models::{AuthRequestId, UserId},
};

use super::{
    super::{NotificationEvent, WS_ANONYMOUS_SUBSCRIPTIONS, WS_USERS},
    *,
};

static LAB_POOL: OnceLock<crate::db::DbPool> = OnceLock::new();

static LAB_BUS: OnceLock<PostgresPublisher> = OnceLock::new();

pub(in crate::api::notifications) fn lab_bus() -> Option<&'static impl NotificationBus> {
    LAB_BUS.get()
}

// The fault lab launches this entry point from the unit-test binary. The shipping binary's
// provider guard, configuration, lifecycle and routes are unaffected.
#[test]
#[ignore = "launched as a server by tools/fault-environment/bus-03.test.mjs"]
fn postgres_bus_lab_replica() {
    run_lab_replica(false);
}

#[test]
#[ignore = "started by BUS-05 fault scenarios"]
fn postgres_bus_recovery_lab_replica() {
    run_lab_replica(true);
}

fn run_lab_replica(deployment: bool) {
    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::init_logging().unwrap();
        crate::check_data_folder().await;
        crate::auth::initialize_keys().await.unwrap();
        crate::create_dir(&CONFIG.tmp_folder(), "tmp folder");
        let pool = crate::create_db_pool().await;
        let pool = if deployment {
            use crate::db::{DbConnType, bootstrap};
            let mut conn = bootstrap::connect(&DbConnType::Postgresql, CONFIG.database_url().as_str()).unwrap();
            conn.batch_execute("DO $$ BEGIN EXECUTE format('COMMENT ON DATABASE %I IS %L', current_database(), 'vaultwarden deployment bus05-lab'); END $$").unwrap();
            drop(conn);
            drop(pool);
            let mut url = url::Url::parse(CONFIG.database_url().as_str()).unwrap();
            if !url.query_pairs().any(|(key, _)| key == "sslmode") {
                url.query_pairs_mut().append_pair("sslmode", "disable");
            }
            crate::db::DbPool::open_deployment(&bootstrap::WriterUrl::parse(url.as_str()).unwrap(), "bus05-lab")
                .unwrap()
        } else {
            pool
        };
        let mut url = url::Url::parse(CONFIG.database_url().as_str()).unwrap();
        if !url.query_pairs().any(|(key, _)| key == "sslmode") {
            url.query_pairs_mut().append_pair("sslmode", "disable");
        } // The lab's private loopback PostgreSQL.
        let bus = PostgresNotificationBus::start(
            url.as_str(),
            pool.clone(),
            (**WS_USERS).clone(),
            (**WS_ANONYMOUS_SUBSCRIPTIONS).clone(),
        )
        .await
        .unwrap();
        assert!(LAB_POOL.set(pool.clone()).is_ok());
        assert!(LAB_BUS.set(bus.publisher.clone()).is_ok());
        crate::launch_rocket(pool, true).await.unwrap();
        bus.shutdown().await;
    });
}

pub(super) fn publisher() -> (PostgresPublisher, mpsc::Receiver<String>) {
    let (outbound, incoming) = mpsc::channel(PUBLISH_CAPACITY);
    let origin = Uuid::new_v4();
    let sender = PostgresPublisher {
        users: WebSocketUsers {
            map: Arc::default(),
        },
        anonymous: AnonymousWebSocketSubscriptions {
            map: Arc::default(),
            connections: Arc::default(),
        },
        origin,
        outbound,
        overflow: Arc::new(Notify::new()),
        lost: Arc::default(),
        refreshes: Arc::default(),
    };
    (sender, incoming)
}

#[tokio::test]
async fn postgres_bus_overflow_coalesces_without_waiting_for_capacity() {
    let (sender, mut incoming) = publisher();
    let user_id = UserId::from(Uuid::new_v4().to_string());
    let request_id = AuthRequestId::from(Uuid::new_v4().to_string());
    for _ in 0..PUBLISH_CAPACITY * 2 {
        sender.publish(NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user_id,
            request_id: &request_id,
        }));
    }
    assert_eq!(incoming.len(), PUBLISH_CAPACITY);
    assert_eq!(sender.lost.load(Ordering::Relaxed), PUBLISH_CAPACITY as u64, "every hint without a slot is counted");
    let draining = Notify::new();
    let (gap, is_gap) =
        next_publication(sender.origin, &mut incoming, &sender.overflow, Instant::now(), &draining).await.unwrap();
    let (next, is_next_gap) =
        next_publication(sender.origin, &mut incoming, &sender.overflow, Instant::now(), &draining).await.unwrap();
    assert!(is_gap && !is_next_gap);
    assert!(gap.ends_with(r#",{"k":"g"}]"#));
    assert!(next.contains(r#"{"k":"a","d":["#));
    assert_eq!(incoming.len(), PUBLISH_CAPACITY - 1);
}

#[test]
fn postgres_bus_counts_hints_after_it_stopped() {
    let (sender, mut incoming) = publisher();
    let user_id = UserId::from(Uuid::new_v4().to_string());
    let request_id = AuthRequestId::from(Uuid::new_v4().to_string());
    let (tx, socket) = mpsc::channel(4);
    sender.anonymous.map.insert(request_id.to_string(), vec![(Uuid::new_v4(), tx)]);
    let publish = || {
        sender.publish(NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user_id,
            request_id: &request_id,
        }));
    };
    publish();
    assert_eq!(sender.lost.load(Ordering::Relaxed), 0);
    incoming.close();
    publish();
    publish();
    assert_eq!(sender.lost.load(Ordering::Relaxed), 2, "every hint after the publisher stopped is counted");
    assert_eq!(incoming.len(), 1, "what was queued before can still be drained");
    assert_eq!(socket.len(), 3, "the clients of the origin still get every hint");
}

#[test]
fn postgres_bus_suppresses_own_listener_echo() {
    let (sender, mut incoming) = publisher();
    let user_id = UserId::from(Uuid::new_v4().to_string());
    let request_id = AuthRequestId::from(Uuid::new_v4().to_string());
    let (tx, mut socket) = mpsc::channel(4);
    sender.anonymous.map.insert(request_id.to_string(), vec![(Uuid::new_v4(), tx)]);
    sender.publish(NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
        user_id: &user_id,
        request_id: &request_id,
    }));
    deliver_received(&incoming.try_recv().unwrap(), &sender, &Notify::new());
    assert!(socket.try_recv().is_ok(), "the publisher keeps local delivery");
    assert_eq!(socket.try_recv(), Err(mpsc::error::TryRecvError::Empty), "the listener suppresses its origin's echo");
    assert!(incoming.is_empty(), "receiving a hint does not republish it");
}

#[tokio::test]
async fn postgres_bus_drain_closes_admission_and_delivers_queued_work() {
    let (sender, mut incoming) = publisher();
    sender.outbound.try_send("queued".to_owned()).unwrap();
    let draining = Notify::new();
    draining.notify_one();
    assert_eq!(
        next_publication(sender.origin, &mut incoming, &sender.overflow, Instant::now(), &draining).await,
        Some(("queued".to_owned(), false))
    );
    assert!(sender.outbound.is_closed());
    assert!(
        next_publication(sender.origin, &mut incoming, &sender.overflow, Instant::now(), &draining).await.is_none()
    );
}

#[test]
fn postgres_bus_reconnect_backoff_is_bounded() {
    let mut delay = MIN_BACKOFF;
    for expected in [200, 400, 800, 1600, 2000, 2000, 2000] {
        delay = next_backoff(delay);
        assert_eq!(delay, Duration::from_millis(expected));
    }
}

#[test]
fn writer_url_tls_and_endpoint_policy() {
    const URL: &str = "postgres://warden:password@writer.example/warden";
    for mode in ["", "?sslmode=prefer", "?sslmode=require", "?sslmode=verify-full"] {
        let writer = Writer::new(&format!("{URL}{mode}")).unwrap();
        assert_eq!(writer.config.get_ssl_mode(), SslMode::Require);
        assert_eq!(writer.config.get_target_session_attrs(), TargetSessionAttrs::ReadWrite);
    }
    assert_eq!(Writer::new(&format!("{URL}?sslmode=disable")).unwrap().config.get_ssl_mode(), SslMode::Disable);
    assert!(matches!(Writer::new(&format!("{URL}?sslnegotiation=direct")), Err(StartError::UnsupportedTlsNegotiation)));
    for url in [
        "postgres://warden@writer1,writer2/warden",
        "postgres://warden@writer/warden?hostaddr=127.0.0.1,127.0.0.2",
        "postgres://warden@writer:5432/warden?port=5432,5433",
    ] {
        assert!(matches!(Writer::new(url), Err(StartError::MultipleWriterEndpoints)));
    }
    assert!(matches!(Writer::new("mysql://writer/warden"), Err(StartError::InvalidWriterUrl)));
    #[cfg(unix)]
    {
        let socket = "postgres://warden@%2Ftmp/warden";
        assert!(matches!(Writer::new(socket), Err(StartError::UnixSocketRequiresPlaintext)));
        assert!(Writer::new(&format!("{socket}?sslmode=disable")).is_ok());
    }
}

#[test]
fn writer_url_rejects_unsupported_libpq_parameters() {
    const URL: &str = "postgres://warden:password@writer.example/warden";
    for option in [
        "sslmode=allow",
        "sslmode=verify-ca",
        "sslrootcert=%2Fca.pem",
        "sslcert=%2Fclient.pem",
        "sslkey=%2Fclient.key",
        "ssl_min_protocol_version=TLSv1.3",
        "target_session_attrs=primary",
        "target_session_attrs=prefer-standby",
        "target_session_attrs=read-only",
        "service=writer",
        "passfile=%2Fpasswords",
        "gssencmode=disable",
        "client_encoding=UTF8",
        "fallback_application_name=vaultwarden",
    ] {
        assert!(matches!(Writer::new(&format!("{URL}?{option}")), Err(StartError::InvalidWriterUrl)), "{option}");
    }
}

#[tokio::test]
#[ignore = "requires the fault lab PostgreSQL writer URL"]
async fn postgres_bus_writer_probe_rejects_read_only() {
    let url = std::env::var("VW_BUS03_TEST_DATABASE_URL").unwrap();
    let mut verified_tls = url::Url::parse(&url).unwrap();
    verified_tls.set_query(Some("sslmode=prefer"));
    assert!(
        Writer::new(verified_tls.as_str()).unwrap().connect("tls-policy-test").await.is_err(),
        "a non-TLS writer must not be used when TLS is required"
    );
    if std::env::var_os("PGPASSFILE").is_some() {
        let mut without_password = url::Url::parse(&url).unwrap();
        without_password.set_password(None).unwrap();
        assert!(Writer::new(without_password.as_str()).unwrap().connect("password-file-test").await.is_err());
    }

    let config: Config = url.parse().unwrap();
    let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    let connection = tokio::spawn(connection);
    assert!(check_writer(&client, false).await.is_ok());
    assert!(check_writer(&client, true).await.is_err(), "an unregistered listener is unready");
    client.batch_execute(LISTEN).await.unwrap();
    assert!(check_writer(&client, true).await.is_ok());
    client.batch_execute("SET default_transaction_read_only = on").await.unwrap();
    assert!(check_writer(&client, false).await.is_err());
    assert!(check_writer(&client, true).await.is_err());
    drop(client);
    connection.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires the fault lab PostgreSQL writer URL"]
async fn postgres_bus_shutdown_drains_healthy_publications() {
    const QUEUED_HINTS: usize = 12;
    let url = std::env::var("VW_BUS03_TEST_DATABASE_URL").unwrap();
    let (origin, _unused) = publisher();
    let (peer, _unused_peer) = publisher();
    let user_id = UserId::from(Uuid::new_v4().to_string());
    let request_id = AuthRequestId::from(Uuid::new_v4().to_string());
    let (socket, mut received) = mpsc::channel(PUBLISH_CAPACITY);
    peer.anonymous.map.insert(request_id.to_string(), vec![(Uuid::new_v4(), socket)]);
    let sender = PostgresNotificationBus::start_with_origin(
        &url,
        crate::db::DbPool::open(&url).unwrap(),
        origin.users,
        origin.anonymous,
        origin.origin,
    )
    .await
    .unwrap();
    let peer_bus = PostgresNotificationBus::start_with_origin(
        &url,
        crate::db::DbPool::open(&url).unwrap(),
        peer.users,
        peer.anonymous,
        peer.origin,
    )
    .await
    .unwrap();
    let publication = || {
        NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user_id,
            request_id: &request_id,
        })
    };
    // Start the burst after the lazy publisher is connected. The one-second drain is
    // best effort and does not promise to fit connection setup and a full queue.
    sender.publish(publication());
    assert!(timeout(IO_TIMEOUT * 2, received.recv()).await.unwrap().is_some());
    for _ in 0..QUEUED_HINTS {
        sender.publish(publication());
    }
    sender.shutdown().await;
    let mut delivered = 0;
    let completion = timeout(IO_TIMEOUT, async {
        while delivered < QUEUED_HINTS && received.recv().await.is_some() {
            delivered += 1;
        }
    })
    .await;
    assert_eq!(delivered, QUEUED_HINTS, "shutdown drain ended with {completion:?}");
    assert!(peer_bus.is_ready());
    peer_bus.worker.abort();
    timeout(IO_TIMEOUT, async {
        while !peer_bus.worker.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!peer_bus.is_ready(), "a stopped worker cannot retain its last healthy subscription state");
    peer_bus.shutdown().await;
}

#[test]
fn admitted_keepalive_count_reaches_listener() {
    for name in ["keepalives_count", "keepalives%5Fcount"] {
        let writer =
            Writer::new(&format!("postgresql://user:marker@127.0.0.1/vault?sslmode=disable&{name}=7")).unwrap();
        assert_eq!(writer.config.get_keepalives_retries(), Some(7));
    }
}

#[test]
fn zero_keepalive_count_retains_the_listener_os_default() {
    for value in ["0", "%30", "000"] {
        let writer =
            Writer::new(&format!("postgresql://user:marker@127.0.0.1/vault?sslmode=disable&keepalives_count={value}"))
                .unwrap();
        assert_eq!(writer.config.get_keepalives_retries(), None);
    }
}

// Read the baseline before adding a lab HA socket. Standalone never enters this path.
pub(in crate::api::notifications) async fn lab_revision(
    user: &UserId,
) -> Result<Option<chrono::NaiveDateTime>, crate::Error> {
    let Some(pool) = LAB_POOL.get() else {
        return Ok(None);
    };
    connection_revision(pool, user).await.map(Some)
}

pub(in crate::api::notifications) fn lab_register(user: UserId, id: Uuid, revision: chrono::NaiveDateTime) {
    LAB_BUS.get().unwrap().refreshes.lock().unwrap().register(user, id, revision);
}

#[test]
#[ignore = "Linux packet-drop fixture: tools/fault-environment/bus-05-silent-linux.py"]
fn postgres_bus_silent_driver() {
    rocket::execute(async {
        use crate::db::{DbConnType, bootstrap, models::User};
        use std::io::{BufRead, Write};
        crate::init_logging().unwrap();
        let url = std::env::var("VW_BUS05_DATABASE_URL").unwrap();
        let mut conn = bootstrap::connect(&DbConnType::Postgresql, &url).unwrap();
        let mut turns = bootstrap::Turns::new(bootstrap::MIGRATION_WAIT, bootstrap::Incompatible::Refuse);
        bootstrap::migrate(&mut conn, false, &mut turns).unwrap();
        conn.batch_execute("COMMENT ON DATABASE vault IS 'vaultwarden deployment bus05-lab'").unwrap();
        drop(conn);
        let writer = bootstrap::WriterUrl::parse(&url).unwrap();
        let pool = crate::db::DbPool::open_deployment(&writer, "bus05-lab").unwrap();
        let conn = pool.get().await.unwrap();
        let mut user = User::new("bus05-silent@baseline.example", None);
        user.save(&conn).await.unwrap();
        let revision = User::revision_date(&user.uuid, &conn).await.unwrap();
        drop(conn);
        let mut buses = Vec::new();
        let mut sockets = Vec::new();
        for replica in ["A", "B"] {
            let (fixture, _) = publisher();
            let (tx, rx) = mpsc::channel(100);
            let id = Uuid::new_v4();
            fixture.users.map.insert(user.uuid.to_string(), vec![(id, tx)]);
            let mut endpoint = url::Url::parse(&url).unwrap();
            endpoint.query_pairs_mut().append_pair("application_name", &format!("bus05-{replica}"));
            let bus = PostgresNotificationBus::start_with_origin(
                endpoint.as_str(),
                pool.clone(),
                fixture.users,
                fixture.anonymous,
                fixture.origin,
            )
            .await
            .unwrap();
            bus.register_connection(user.uuid.clone(), id, revision);
            buses.push(bus);
            sockets.push(rx);
        }
        println!("BUS05 {{\"event\":\"ready\"}}");
        std::io::stdout().flush().unwrap();
        let (commands, mut incoming) = mpsc::channel(8);
        let input = tokio::task::spawn_blocking(move || {
            for line in std::io::stdin().lock().lines() {
                let line = line.unwrap();
                if line == "stop" {
                    break;
                }
                if commands.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        let mut delivered = [0, 0];
        while incoming.recv().await.is_some() {
            for (index, rx) in sockets.iter_mut().enumerate() {
                while rx.try_recv().is_ok() {
                    delivered[index] += 1;
                }
            }
            println!(
                "BUS05 {}",
                json!({"event":"state", "ready":buses.iter().map(PostgresNotificationBus::is_ready).collect::<Vec<_>>(), "delivered":delivered})
            );
            std::io::stdout().flush().unwrap();
        }
        for bus in buses {
            bus.shutdown().await;
        }
        input.await.unwrap();
    });
}

/// T4: exercise the real revision flush and Send's autocommit CTE, not a SQL facsimile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an isolated migrated PostgreSQL lab database"]
async fn postgres_bus_revision_edges_form_one_chain() {
    use crate::db::{
        RevisionScope,
        models::{Send as VaultSend, SendAuthType, SendType, User},
    };
    crate::db::notification_edges::enable();
    let pool = crate::db::DbPool::open(&std::env::var("VW_BUS03_TEST_DATABASE_URL").unwrap()).unwrap();
    let conn = pool.get().await.unwrap();
    let mut user = User::new(&format!("chain-{}@baseline.example", Uuid::new_v4()), None);
    user.save(&conn).await.unwrap();
    let mut peer = User::new(&format!("chain-{}@baseline.example", Uuid::new_v4()), None);
    peer.save(&conn).await.unwrap();
    // DB-05: save, rotation, key-copy replacement and authenticated RETURNING retain exact coverage.
    conn.authenticated(&user);
    let mut stale = User::find_by_uuid(&user.uuid, &conn).await.unwrap();
    for operation in 0..4 {
        let before = User::revision_date(&user.uuid, &conn).await.unwrap();
        match operation {
            0 => user.save(&conn).await.unwrap(),
            1 => {
                let previous = user.private_key.clone();
                conn.transaction(RevisionScope::user(&user.uuid), async || {
                    User::lock_for_rotation(&user.uuid, &conn).await?;
                    user.private_key = Some("synthetic-rotated-key".to_owned());
                    user.save_rotated(previous, &conn).await?;
                    User::try_update_uuid_revision(&user.uuid, &conn).await
                })
                .await
                .unwrap();
            }
            2 => User::replace_key_copy(&user.uuid, &conn, async || Ok(())).await.unwrap(),
            _ => conn
                .transaction(RevisionScope::Users(vec![user.uuid.clone(), peer.uuid.clone()]), async || {
                    User::try_update_uuid_revisions(&[user.uuid.clone(), peer.uuid.clone()], &conn).await
                })
                .await
                .unwrap(),
        }
        let after = User::revision_date(&user.uuid, &conn).await.unwrap();
        let edge = conn.notification_edges.store.take(&user.uuid).expect("committed rotation step is covered");
        assert_eq!((edge.previous, edge.committed), (before, after));
        assert!(conn.notification_edges.store.take(&user.uuid).is_none());
        conn.notification_edges.drain_committed();
    }
    assert!(stale.save(&conn).await.is_err(), "stale key save must still be refused");
    assert!(conn.notification_edges.drain_committed().is_empty(), "refused rotation emits no committed coverage");
    let stale_conn = pool.get().await.unwrap();
    stale_conn.authenticated(&stale);
    assert!(
        stale_conn
            .transaction(RevisionScope::user(&user.uuid), async || {
                User::try_update_uuid_revision(&user.uuid, &stale_conn).await
            })
            .await
            .is_err(),
        "authenticated RETURNING must still check is_replaced"
    );
    assert!(stale_conn.notification_edges.drain_committed().is_empty());
    drop(stale_conn);
    conn.run(|db| {
        use diesel::RunQueryDsl;
        diesel::sql_query("UPDATE users SET updated_at = '2037-01-01' WHERE uuid IN ($1,$2)")
            .bind::<diesel::sql_types::Text, _>(&user.uuid)
            .bind::<diesel::sql_types::Text, _>(&peer.uuid)
            .execute(db)
            .unwrap();
    })
    .await;
    let initial = User::revision_date(&user.uuid, &conn).await.unwrap();
    let mut tasks = Vec::new();
    for kind in 0..8 {
        let pool = pool.clone();
        let owner = user.uuid.clone();
        let other = peer.uuid.clone();
        tasks.push(tokio::spawn(async move {
            let conn = pool.get().await.unwrap();
            let mut captured = Vec::new();
            for _ in 0..20 {
                match kind % 4 {
                    0 => conn
                        .transaction(RevisionScope::user(&owner), async || {
                            User::try_update_uuid_revision(&owner, &conn).await
                        })
                        .await
                        .unwrap(),
                    1 => conn
                        .transaction(RevisionScope::Users(vec![owner.clone(), other.clone()]), async || {
                            User::try_update_uuid_revisions(&[owner.clone(), other.clone()], &conn).await
                        })
                        .await
                        .unwrap(),
                    2 => {
                        let mut send = VaultSend::new(
                            SendType::Text,
                            SendAuthType::Password,
                            owner.clone(),
                            "chain".to_owned(),
                            None,
                            "{}".to_owned(),
                            "key".to_owned(),
                            None,
                            None,
                            None,
                            chrono::Utc::now().naive_utc() + chrono::TimeDelta::days(1),
                            false,
                            false,
                        );
                        send.save(&conn).await.unwrap();
                    }
                    _ => User::try_update_uuid_revision(&owner, &conn).await.unwrap(),
                }
                captured.extend(conn.notification_edges.drain_committed());
            }
            captured
        }));
    }
    let mut edges = Vec::new();
    for task in tasks {
        edges.extend(task.await.unwrap().into_iter().filter(|edge| edge.user == user.uuid));
    }
    edges.sort_unstable_by_key(|edge| edge.committed);
    assert_eq!(edges.len(), 160);
    let mut mark = initial;
    for edge in edges {
        assert_eq!(edge.previous, mark, "no fork, missing edge, duplicate, or stale lock snapshot");
        assert!(edge.committed > edge.previous);
        mark = edge.committed;
    }
    assert_eq!(mark, User::revision_date(&user.uuid, &conn).await.unwrap());
}

pub(super) fn lab_publisher() -> Option<&'static PostgresPublisher> {
    LAB_BUS.get()
}

#[tokio::test]
async fn malformed_envelope_requests_comparison_but_own_echo_does_not() {
    let (publisher, _) = publisher();
    let refresh = Notify::new();
    deliver_received("{malformed", &publisher, &refresh);
    assert!(timeout(Duration::from_millis(20), refresh.notified()).await.is_ok());
    deliver_received(&WireEnvelope::gap(publisher.origin), &publisher, &refresh);
    assert!(timeout(Duration::from_millis(20), refresh.notified()).await.is_err());
}

/// Only mounted by the selected-bus lab: exercise response coverage without changing a real API's semantics.
#[post("/__bus05/coverage/<user>?<status>")]
async fn coverage_probe(
    user: UserId,
    status: u16,
    conn: crate::db::DbConn,
) -> Result<rocket::http::Status, crate::Error> {
    conn.transaction(crate::db::RevisionScope::user(&user), async || {
        crate::db::models::User::try_update_uuid_revision(&user, &conn).await
    })
    .await?;
    Ok(rocket::http::Status::new(status))
}
pub(in crate::api::notifications) fn lab_routes() -> Vec<rocket::Route> {
    routes![coverage_probe]
}
