use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::mpsc::sync_channel,
    thread,
};

use dashmap::DashMap;
use data_encoding::HEXLOWER;
use tokio::sync::mpsc::{channel, error::TryRecvError};

use super::*;

struct LocalSockets {
    users: WebSocketUsers,
    anonymous: AnonymousWebSocketSubscriptions,
}

impl LocalSockets {
    fn new() -> Self {
        Self {
            users: WebSocketUsers {
                map: Arc::default(),
            },
            anonymous: AnonymousWebSocketSubscriptions {
                map: Arc::default(),
                connections: Arc::default(),
            },
        }
    }

    fn bus(&self) -> LocalNotificationBus<'_> {
        LocalNotificationBus {
            users: &self.users,
            anonymous: &self.anonymous,
        }
    }
}

fn subscribe(map: &DashMap<String, Vec<UserSenders>>, key: &str) -> Receiver<Message> {
    subscribe_with_capacity(map, key, 1)
}

fn subscribe_with_capacity(map: &DashMap<String, Vec<UserSenders>>, key: &str, capacity: usize) -> Receiver<Message> {
    let (tx, rx) = channel(capacity);
    map.entry(key.to_owned()).or_default().push((uuid::Uuid::new_v4(), tx));
    rx
}

struct ContractFixture {
    user: UserId,
    request: AuthRequestId,
    frames: [Message; 3],
}

impl ContractFixture {
    fn new() -> Self {
        let frames: HashMap<&str, &str> = serde_json::from_str(include_str!("frames.json")).unwrap();
        Self {
            user: UserId::from("11111111-1111-4111-8111-111111111111"),
            request: AuthRequestId::from("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee".to_owned()),
            frames: ["settings refresh", "vault refresh after import", "approval A anonymous response"]
                .map(|label| Message::binary(HEXLOWER.decode(frames[label].as_bytes()).unwrap())),
        }
    }

    // A delivered frame must match a publication for that subscriber, regardless of delivery count or order.
    fn check_publish_contract(
        &self,
        bus: &impl NotificationBus,
        capabilities: &[crate::provider::Capability],
        receivers: [Receiver<Message>; 4],
    ) -> Result<[Vec<Message>; 4], &'static str> {
        assert_eq!(bus.capabilities(), capabilities);
        let payload = UpdatePayload::User {
            user_id: &self.user,
            date: chrono::DateTime::from_timestamp(1_700_000_000, 123_456_000).unwrap().naive_utc(),
            reason: None,
        };
        for update_type in [UpdateType::SyncSettings, UpdateType::SyncVault] {
            bus.publish(NotificationEnvelope::new(NotificationEvent::Users {
                recipients: from_ref(&self.user),
                update_type,
                context_id: None,
                payload: &payload,
            }));
        }
        bus.publish(NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &self.user,
            request_id: &self.request,
        }));

        let permissions: [(&str, &[Message]); 4] = [
            ("target account", &self.frames[..2]),
            ("other account", &[]),
            ("target approval", &self.frames[2..]),
            ("other approval", &[]),
        ];
        let mut received = std::array::from_fn(|_| Vec::new());
        for ((mut rx, (subscriber, allowed)), inbox) in receivers.into_iter().zip(permissions).zip(&mut received) {
            while let Ok(frame) = rx.try_recv() {
                if !allowed.contains(&frame) {
                    return Err(subscriber);
                }
                inbox.push(frame);
            }
        }
        Ok(received)
    }

    fn check_script(&self, script: &[&[Delivery<'_>]]) -> Result<[Vec<Message>; 4], &'static str> {
        let [
            (user, user_rx),
            (other_user, other_user_rx),
            (approval, approval_rx),
            (other_approval, other_approval_rx),
        ] = std::array::from_fn(|_| channel(4));
        let bus = ScriptedBus {
            senders: [user, other_user, approval, other_approval],
            script: Cell::new(script),
        };
        let observed = self.check_publish_contract(&bus, &[], [user_rx, other_user_rx, approval_rx, other_approval_rx]);
        assert!(bus.script.get().is_empty(), "each publication consumed a scripted step");
        observed
    }
}

#[derive(Clone, Copy)]
enum TestSocket {
    Account,
    OtherAccount,
    Approval,
    OtherApproval,
}

type Delivery<'a> = (TestSocket, &'a Message);

struct ScriptedBus<'a> {
    senders: [Sender<Message>; 4],
    script: Cell<&'a [&'a [Delivery<'a>]]>,
}

impl NotificationBus for ScriptedBus<'_> {
    fn capabilities(&self) -> &'static [crate::provider::Capability] {
        &[]
    }

    fn publish(&self, _: NotificationEnvelope<'_>) {
        let (batch, rest) = self.script.get().split_first().unwrap();
        self.script.set(rest);
        for &(socket, frame) in *batch {
            self.senders[socket as usize].try_send(frame.clone()).unwrap();
        }
    }
}

#[test]
fn local_bus_satisfies_publish_contract() {
    let fixture = ContractFixture::new();
    let sockets = LocalSockets::new();
    let receivers = [
        subscribe_with_capacity(&sockets.users.map, &fixture.user, 4),
        subscribe(&sockets.users.map, "22222222-2222-4222-8222-222222222222"),
        subscribe(&sockets.anonymous.map, &fixture.request),
        subscribe(&sockets.anonymous.map, "ffffffff-ffff-4fff-8fff-ffffffffffff"),
    ];
    let [account, other_account, approval, other_approval] =
        fixture.check_publish_contract(&sockets.bus(), &[], receivers).unwrap();
    assert_eq!(account, fixture.frames[..2]);
    assert_eq!(approval, fixture.frames[2..]);
    assert!(other_account.is_empty() && other_approval.is_empty());
}

#[test]
fn publish_contract_allows_loss_duplicates_and_reordering() {
    use TestSocket::{Account, Approval};

    let fixture = ContractFixture::new();
    let [first, second, approval] = &fixture.frames;
    let approval_step = [(Approval, approval)];

    let lost = fixture.check_script(&[&[], &[(Account, second)], &approval_step]).unwrap();
    assert_eq!(lost[0].as_slice(), from_ref(second));
    let duplicated =
        fixture.check_script(&[&[(Account, first), (Account, first)], &[(Account, second)], &approval_step]).unwrap();
    assert_eq!(duplicated[0], [first.clone(), first.clone(), second.clone()]);
    let reordered = fixture.check_script(&[&[], &[(Account, second), (Account, first)], &approval_step]).unwrap();
    assert_eq!(reordered[0], [second.clone(), first.clone()]);
}

#[test]
fn publish_contract_rejects_recipient_leaks_and_corrupt_frames() {
    use TestSocket::{Account, Approval, OtherAccount, OtherApproval};

    let fixture = ContractFixture::new();
    let [first, second, approval] = &fixture.frames;
    assert_eq!(
        fixture.check_script(&[
            &[(Account, first), (OtherAccount, first)],
            &[(Account, second)],
            &[(Approval, approval)]
        ]),
        Err("other account"),
    );
    assert_eq!(
        fixture.check_script(&[
            &[(Account, first)],
            &[(Account, second)],
            &[(Approval, approval), (OtherApproval, approval)]
        ]),
        Err("other approval"),
    );
    assert_eq!(
        fixture.check_script(&[
            &[(Account, &Message::binary(b"corrupt".as_slice()))],
            &[(Account, second)],
            &[(Approval, approval)]
        ]),
        Err("target account"),
    );
}

#[test]
fn publication_ids_are_distinct_within_one_origin() {
    let fixture = ContractFixture::new();
    let new_envelope = || {
        NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &fixture.user,
            request_id: &fixture.request,
        })
    };
    let first = new_envelope();
    let second = new_envelope();
    assert_eq!(first.version, ENVELOPE_VERSION);
    assert_eq!(second.version, first.version);
    assert_eq!(first.origin, *INSTANCE_ID);
    assert_eq!(second.origin, first.origin);
    assert_ne!(first.event_id, uuid::Uuid::nil());
    assert_ne!(second.event_id, uuid::Uuid::nil());
    assert_ne!(first.event_id, second.event_id);
}

type DeliveryLog = (log::Level, String, String);

thread_local! {
    static DELIVERY_LOGS: RefCell<Option<Vec<DeliveryLog>>> = const { RefCell::new(None) };
}

struct DeliveryLogger;

impl log::Log for DeliveryLogger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        DELIVERY_LOGS.with_borrow(Option::is_some)
    }

    fn log(&self, record: &log::Record<'_>) {
        DELIVERY_LOGS.with_borrow_mut(|logs| {
            if let Some(logs) = logs {
                logs.push((record.level(), record.target().to_owned(), record.args().to_string()));
            }
        });
    }

    fn flush(&self) {}
}

#[test]
fn anonymous_eviction_and_closed_channel_keep_the_original_log_target() {
    static LOGGER: DeliveryLogger = DeliveryLogger;
    log::set_logger(&LOGGER).unwrap();
    log::set_max_level(log::LevelFilter::Warn);

    let fixture = ContractFixture::new();
    let sockets = LocalSockets::new();
    let _full = subscribe(&sockets.anonymous.map, &fixture.request);
    sockets.anonymous.map.get(fixture.request.as_ref()).unwrap()[0].1.try_send(Message::binary(vec![0])).unwrap();
    drop(subscribe(&sockets.anonymous.map, &fixture.request));

    DELIVERY_LOGS.replace(Some(Vec::new()));
    sockets.bus().publish(NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
        user_id: &fixture.user,
        request_id: &fixture.request,
    }));
    let logs = DELIVERY_LOGS.take().unwrap();
    let target = "vaultwarden::api::notifications";
    assert_eq!(
        logs,
        [
            (log::Level::Error, target.to_owned(), "Error sending WS update channel closed".to_owned()),
            (
                log::Level::Warn,
                target.to_owned(),
                "Dropping 1 anonymous WS connection(s) that stopped reading updates".to_owned(),
            ),
        ],
    );
}

#[test]
fn local_bus_delivers_each_event_to_matching_sockets() {
    use LogOutReason::{KdfChange, KeyRotation};
    use UpdateType::{
        AuthRequest, AuthRequestResponse, LogOut, SyncCipherCreate, SyncCipherUpdate, SyncCiphers, SyncFolderCreate,
        SyncFolderDelete, SyncFolderUpdate, SyncLoginDelete, SyncOrgKeys, SyncSendCreate, SyncSendDelete,
        SyncSendUpdate, SyncSettings, SyncVault,
    };

    let frames: HashMap<&str, &str> = serde_json::from_str(include_str!("frames.json")).unwrap();
    let users =
        [UserId::from("11111111-1111-4111-8111-111111111111"), UserId::from("22222222-2222-4222-8222-222222222222")];
    let [alice, bob] = &users;
    let outsider = UserId::from("44444444-4444-4444-8444-444444444444");
    let phone = DeviceId::from("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_owned());
    let web = DeviceId::from("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".to_owned());
    let outsider_device = DeviceId::from("cccccccc-cccc-4ccc-8ccc-cccccccccccc".to_owned());
    let organization_id = OrganizationId::from("88888888-8888-4888-8888-888888888888");
    let collections = [CollectionId::from("99999999-9999-4999-8999-999999999999".to_owned())];
    let request_id = AuthRequestId::from("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee".to_owned());
    let date = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_000).unwrap().naive_utc();
    let folder = UpdatePayload::Item {
        id: "55555555-5555-4555-8555-555555555555",
        user_id: alice,
        revision_date: date,
    };
    let cipher = UpdatePayload::Cipher {
        id: "66666666-6666-4666-8666-666666666666",
        user_id: Some(alice),
        organization_id: None,
        collection_ids: None,
        revision_date: date,
    };
    let org_cipher = |collection_ids| UpdatePayload::Cipher {
        id: "77777777-7777-4777-8777-777777777777",
        user_id: None,
        organization_id: Some(&organization_id),
        collection_ids,
        revision_date: date,
    };
    let send = UpdatePayload::Item {
        id: "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
        user_id: alice,
        revision_date: date,
    };
    let auth = UpdatePayload::AuthRequest {
        user_id: alice,
        request_id: &request_id,
    };
    let user_payload = |user_id, reason| UpdatePayload::User {
        user_id,
        date,
        reason,
    };
    let alice_payload = user_payload(alice, None);
    let bob_payload = user_payload(bob, None);
    let kdf_logout = user_payload(alice, Some(KdfChange));
    let key_upgrade = user_payload(&outsider, Some(KeyRotation));
    let org_created = org_cipher(Some(&collections));
    let org_changed = org_cipher(None);
    let to_alice = |update_type, context_id, payload| NotificationEvent::Users {
        recipients: from_ref(alice),
        update_type,
        context_id,
        payload,
    };
    let to_org = |update_type, payload| NotificationEvent::Users {
        recipients: &users,
        update_type,
        context_id: Some(&phone),
        payload,
    };
    let alice_sockets: &[&str] = &["alice web", "alice phone"];
    let bob_sockets: &[&str] = &["bob"];
    let org_sockets: &[&str] = &["alice web", "alice phone", "bob"];
    let anon_sockets: &[&str] = &["approval 1", "approval 2"];
    let outsider_sockets: &[&str] = &["outsider"];
    let cases = [
        ("cipher update from web", to_alice(SyncCipherUpdate, Some(&web), &cipher), alice_sockets),
        ("cipher create", to_alice(SyncCipherCreate, Some(&phone), &cipher), alice_sockets),
        ("cipher delete", to_alice(SyncLoginDelete, Some(&phone), &cipher), alice_sockets),
        ("folder delete", to_alice(SyncFolderDelete, Some(&phone), &folder), alice_sockets),
        ("cipher refresh after bulk archive", to_alice(SyncCiphers, None, &alice_payload), alice_sockets),
        ("vault refresh after import", to_alice(SyncVault, None, &alice_payload), alice_sockets),
        (
            "organization keys after confirmation",
            NotificationEvent::Users {
                recipients: from_ref(bob),
                update_type: SyncOrgKeys,
                context_id: None,
                payload: &bob_payload,
            },
            bob_sockets,
        ),
        ("folder create", to_alice(SyncFolderCreate, Some(&phone), &folder), alice_sockets),
        ("folder update", to_alice(SyncFolderUpdate, Some(&phone), &folder), alice_sockets),
        ("settings refresh", to_alice(SyncSettings, None, &alice_payload), alice_sockets),
        ("logout with actor", to_alice(LogOut, Some(&phone), &alice_payload), alice_sockets),
        ("Send create", to_alice(SyncSendCreate, None, &send), alice_sockets),
        ("Send update", to_alice(SyncSendUpdate, None, &send), alice_sockets),
        ("Send delete", to_alice(SyncSendDelete, None, &send), alice_sockets),
        ("approval A created", to_alice(AuthRequest, Some(&web), &auth), alice_sockets),
        ("approval A authenticated response", to_alice(AuthRequestResponse, Some(&phone), &auth), alice_sockets),
        (
            "approval A anonymous response",
            NotificationEvent::AnonymousApproval {
                user_id: alice,
                request_id: &request_id,
            },
            anon_sockets,
        ),
        ("organization cipher create", to_org(SyncCipherCreate, &org_created), org_sockets),
        ("organization cipher update", to_org(SyncCipherUpdate, &org_changed), org_sockets),
        ("organization cipher delete", to_org(SyncLoginDelete, &org_changed), org_sockets),
        ("KDF logout", to_alice(LogOut, None, &kdf_logout), alice_sockets),
        (
            "key upgrade logout",
            NotificationEvent::Users {
                recipients: from_ref(&outsider),
                update_type: LogOut,
                context_id: Some(&outsider_device),
                payload: &key_upgrade,
            },
            outsider_sockets,
        ),
        (
            "logout on all devices",
            NotificationEvent::Users {
                recipients: from_ref(bob),
                update_type: LogOut,
                context_id: None,
                payload: &bob_payload,
            },
            bob_sockets,
        ),
    ];
    assert_eq!(cases.len(), frames.len());
    for (label, event, expected_sockets) in cases {
        let sockets = LocalSockets::new();
        let mut connections = [
            ("alice web", subscribe(&sockets.users.map, alice)),
            ("alice phone", subscribe(&sockets.users.map, alice)),
            ("bob", subscribe(&sockets.users.map, bob)),
            ("outsider", subscribe(&sockets.users.map, &outsider)),
            ("approval 1", subscribe(&sockets.anonymous.map, &request_id)),
            ("approval 2", subscribe(&sockets.anonymous.map, &request_id)),
            ("unrelated approval", subscribe(&sockets.anonymous.map, "other request")),
        ];

        sockets.bus().publish(NotificationEnvelope::new(event));

        let expected = Message::binary(HEXLOWER.decode(frames[label].as_bytes()).unwrap());
        for (name, rx) in &mut connections {
            if expected_sockets.contains(name) {
                assert_eq!(rx.try_recv().as_ref(), Ok(&expected), "{label} on {name}");
            }
            assert_eq!(rx.try_recv(), Err(TryRecvError::Empty), "{label} has an extra frame on {name}");
        }
    }
}

#[test]
fn full_local_queues_are_evicted_without_blocking_publisher() {
    let user = UserId::from("11111111-1111-4111-8111-111111111111");
    let request = AuthRequestId::from("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee".to_owned());
    let sockets = LocalSockets::new();
    let mut stalled_user = subscribe(&sockets.users.map, &user);
    let mut active_user = subscribe(&sockets.users.map, &user);
    let mut stalled_anonymous = subscribe(&sockets.anonymous.map, &request);
    let mut active_anonymous = subscribe(&sockets.anonymous.map, &request);
    let sentinel = Message::binary(vec![0]);
    sockets.users.map.get(user.as_ref()).unwrap()[0].1.try_send(sentinel.clone()).unwrap();
    sockets.anonymous.map.get(request.as_ref()).unwrap()[0].1.try_send(sentinel.clone()).unwrap();
    let (finished, completed) = sync_channel(1);

    let worker = thread::spawn(move || {
        let bus = sockets.bus();
        bus.publish(NotificationEnvelope::new(NotificationEvent::Users {
            recipients: from_ref(&user),
            update_type: UpdateType::AuthRequestResponse,
            context_id: None,
            payload: &UpdatePayload::AuthRequest {
                user_id: &user,
                request_id: &request,
            },
        }));
        bus.publish(NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user,
            request_id: &request,
        }));
        // Retain the registries while the test checks which subscriptions were evicted.
        assert!(finished.send(sockets).is_ok());
    });

    let _sockets = completed.recv_timeout(Duration::from_secs(2)).expect("publish waited for a full queue");
    worker.join().unwrap();
    for stalled in [&mut stalled_user, &mut stalled_anonymous] {
        assert_eq!(stalled.try_recv().as_ref(), Ok(&sentinel));
        assert_eq!(stalled.try_recv(), Err(TryRecvError::Disconnected));
    }
    for active in [&mut active_user, &mut active_anonymous] {
        assert!(active.try_recv().is_ok());
        assert_eq!(active.try_recv(), Err(TryRecvError::Empty));
    }
}

#[cfg(postgresql)]
#[tokio::test]
#[ignore = "requires the fault lab PostgreSQL writer URL"]
async fn postgres_bus_satisfies_publish_contract() {
    use crate::provider::Capability;
    use postgres::PostgresNotificationBus;

    crate::crypto::install_rustls_crypto_provider();
    let url = std::env::var("VW_BUS03_TEST_DATABASE_URL").unwrap();
    let origin_sockets = LocalSockets::new();
    let peer_sockets = LocalSockets::new();
    let fixture = ContractFixture::new();
    let subscribe_all = |sockets: &LocalSockets| {
        [
            subscribe_with_capacity(&sockets.users.map, &fixture.user, 4),
            subscribe(&sockets.users.map, "22222222-2222-4222-8222-222222222222"),
            subscribe(&sockets.anonymous.map, &fixture.request),
            subscribe(&sockets.anonymous.map, "ffffffff-ffff-4fff-8fff-ffffffffffff"),
        ]
    };
    let origin = PostgresNotificationBus::start(
        &url,
        crate::db::DbPool::open(&url).unwrap(),
        origin_sockets.users.clone(),
        origin_sockets.anonymous.clone(),
    )
    .await
    .unwrap();
    let peer = PostgresNotificationBus::start_with_origin(
        &url,
        crate::db::DbPool::open(&url).unwrap(),
        peer_sockets.users.clone(),
        peer_sockets.anonymous.clone(),
        uuid::Uuid::new_v4(),
    )
    .await
    .unwrap();
    let [mut remote_user, mut remote_other_user, mut remote_approval, mut remote_other_approval] =
        subscribe_all(&peer_sockets);
    let [account, other_account, approval, other_approval] =
        fixture.check_publish_contract(&origin, &[Capability::Broadcast], subscribe_all(&origin_sockets)).unwrap();
    assert_eq!(account, fixture.frames[..2]);
    assert_eq!(approval, fixture.frames[2..]);
    assert!(other_account.is_empty() && other_approval.is_empty());
    let received = tokio::time::timeout(Duration::from_secs(5), async {
        [remote_user.recv().await.unwrap(), remote_user.recv().await.unwrap(), remote_approval.recv().await.unwrap()]
    })
    .await
    .unwrap();
    assert_eq!(received, fixture.frames);
    assert_eq!(remote_other_user.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(remote_other_approval.try_recv(), Err(TryRecvError::Empty));
    peer.shutdown().await;
    origin.shutdown().await;
}
