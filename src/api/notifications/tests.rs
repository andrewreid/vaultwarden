use std::{collections::HashMap, sync::mpsc::sync_channel, thread};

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
    let (tx, rx) = channel(1);
    map.entry(key.to_owned()).or_default().push((uuid::Uuid::new_v4(), tx));
    rx
}

// The common contract permits loss, duplicates and reordering. Only the local fixture
// below expects an immediate, single frame on every eligible socket.
fn check_publish_contract<B: NotificationBus>(
    bus: &B,
    event: NotificationEvent<'_>,
    capabilities: &[crate::provider::Capability],
) {
    assert_eq!(bus.capabilities(), capabilities);
    let envelope = NotificationEnvelope::new(event);
    assert_eq!(envelope.version, 1);
    assert_eq!(envelope.origin, *INSTANCE_ID);
    assert_ne!(envelope.event_id, uuid::Uuid::nil());
    bus.publish(envelope);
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

        check_publish_contract(&sockets.bus(), event, &[]);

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
