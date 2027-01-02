use std::sync::OnceLock;

use crate::{
    CONFIG,
    db::models::{AuthRequestId, UserId},
};

use super::{
    super::{NotificationEvent, WS_ANONYMOUS_SUBSCRIPTIONS, WS_USERS},
    *,
};

static LAB_BUS: OnceLock<PostgresPublisher> = OnceLock::new();

pub(in crate::api::notifications) fn lab_bus() -> Option<&'static impl NotificationBus> {
    LAB_BUS.get()
}

// The fault lab launches this entry point from the unit-test binary. The shipping binary's
// provider guard, configuration, lifecycle and routes are unaffected.
#[test]
#[ignore = "launched as a server by tools/fault-environment/bus-03.test.mjs"]
fn postgres_bus_lab_replica() {
    rocket::execute(async {
        crate::crypto::install_rustls_crypto_provider();
        crate::init_logging().unwrap();
        crate::check_data_folder().await;
        crate::auth::initialize_keys().await.unwrap();
        crate::create_dir(&CONFIG.tmp_folder(), "tmp folder");
        let pool = crate::create_db_pool().await;
        let mut url = url::Url::parse(CONFIG.database_url().as_str()).unwrap();
        url.query_pairs_mut().append_pair("sslmode", "disable"); // The lab's private loopback PostgreSQL.
        let bus =
            PostgresNotificationBus::start(url.as_str(), (**WS_USERS).clone(), (**WS_ANONYMOUS_SUBSCRIPTIONS).clone())
                .await
                .unwrap();
        assert!(LAB_BUS.set(bus.publisher.clone()).is_ok());
        crate::launch_rocket(pool, true).await.unwrap();
        bus.shutdown().await;
    });
}

fn publisher() -> (PostgresPublisher, mpsc::Receiver<String>) {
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
async fn postgres_bus_refreshes_all_accounts_and_preserves_pending_approvals() {
    let (sender, _incoming) = publisher();
    let user = UserId::from(Uuid::new_v4().to_string());
    let request = AuthRequestId::from(Uuid::new_v4().to_string());
    let mut accounts = [user.to_string(), Uuid::new_v4().to_string()].map(|id| {
        let (tx, rx) = mpsc::channel(4);
        sender.users.map.insert(id, vec![(Uuid::new_v4(), tx)]);
        rx
    });
    let (tx, mut approval) = mpsc::channel(4);
    sender.anonymous.map.insert(request.to_string(), vec![(Uuid::new_v4(), tx)]);
    let gap = WireEnvelope::gap(Uuid::new_v4());
    let unknown = gap.replacen("[1,", "[2,", 1);
    let refresh = Notify::new();
    let local = sender.local();
    let check = async {
        deliver_received(&unknown, &sender, &refresh);
        let first = Instant::now();
        for rx in &mut accounts {
            assert!(timeout(Duration::from_millis(500), rx.recv()).await.unwrap().is_some());
        }
        for _ in 0..500 {
            deliver_received(&gap, &sender, &refresh);
        }
        assert_eq!(approval.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        for rx in &mut accounts {
            assert!(timeout(GAP_INTERVAL * 2, rx.recv()).await.unwrap().is_some());
            assert_eq!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        }
        assert!(first.elapsed() >= GAP_INTERVAL);
        let mut envelope = NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user,
            request_id: &request,
        });
        envelope.origin = Uuid::new_v4();
        deliver_received(&WireEnvelope::encode(&envelope), &sender, &refresh);
        assert!(approval.try_recv().is_ok(), "an approval that arrives after a gap is still delivered");
    };
    tokio::select! {
        () = refresh_local(&local, &refresh) => unreachable!(),
        () = check => (),
    }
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
    let sender =
        PostgresNotificationBus::start_with_origin(&url, origin.users, origin.anonymous, origin.origin).await.unwrap();
    let peer_bus =
        PostgresNotificationBus::start_with_origin(&url, peer.users, peer.anonymous, peer.origin).await.unwrap();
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
