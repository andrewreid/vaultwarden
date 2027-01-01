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
    let (gap, is_gap) = next_publication(sender.origin, &mut incoming, &sender.overflow, Instant::now()).await;
    let (next, is_next_gap) = next_publication(sender.origin, &mut incoming, &sender.overflow, Instant::now()).await;
    assert!(is_gap && !is_next_gap);
    assert!(gap.ends_with(r#",{"k":"g"}]"#));
    assert!(next.contains(r#"{"k":"a","d":["#));
    assert_eq!(incoming.len(), PUBLISH_CAPACITY - 1);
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
    deliver_received(&incoming.try_recv().unwrap(), &sender);
    assert!(socket.try_recv().is_ok(), "the publisher keeps local delivery");
    assert_eq!(socket.try_recv(), Err(mpsc::error::TryRecvError::Empty), "the listener suppresses its origin's echo");
    assert!(incoming.is_empty(), "receiving a hint does not republish it");
}

#[test]
fn postgres_bus_unknown_wire_version_refreshes_both_hubs() {
    let (sender, _incoming) = publisher();
    let (tx, mut account) = mpsc::channel(4);
    sender.users.map.insert(Uuid::new_v4().to_string(), vec![(Uuid::new_v4(), tx)]);
    let (tx, mut approval) = mpsc::channel(4);
    sender.anonymous.map.insert(Uuid::new_v4().to_string(), vec![(Uuid::new_v4(), tx)]);
    let unknown = WireEnvelope::gap(Uuid::new_v4()).replacen("[1,", "[2,", 1);
    deliver_received(&unknown, &sender);
    assert!(account.try_recv().is_ok(), "an authenticated socket gets a refresh");
    assert_eq!(approval.try_recv(), Err(mpsc::error::TryRecvError::Disconnected), "approval clients get a disconnect");
}
