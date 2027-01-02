//! The broker accepts ASCII JSON, with UUIDs and fixed metadata as its only values.

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::models::{AuthRequestId, CollectionId, DeviceId, OrganizationId, UserId};

use super::super::{
    ENVELOPE_VERSION, LogOutReason, NotificationBus, NotificationEnvelope, NotificationEvent, UpdatePayload, UpdateType,
};

const PAYLOAD_LIMIT: usize = 8_000;
// Quoted canonical UUID and a separator. Cap both vectors before any transport allocation.
const MAX_IDS: usize = PAYLOAD_LIMIT / 39 + 1;

#[derive(Serialize, Deserialize)]
pub(super) struct WireEnvelope(u16, Uuid, pub(super) Uuid, Event);

#[derive(Serialize, Deserialize)]
#[serde(tag = "k", content = "d", deny_unknown_fields)]
enum Event {
    #[serde(rename = "u")]
    Users(Vec<Uuid>, UpdateType, Option<ActorId>, Payload, Vec<Option<(i64, i64)>>),
    #[serde(rename = "v")]
    Covered(Vec<(Uuid, i64, i64)>),
    #[serde(rename = "a")]
    Approval(Uuid, Uuid),
    #[serde(rename = "r")]
    RefreshVault,
    #[serde(rename = "g")]
    Gap,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "k", content = "d", deny_unknown_fields)]
enum Payload {
    #[serde(rename = "u")]
    User(Uuid, NaiveDateTime, Option<LogOutReason>),
    #[serde(rename = "i")]
    Item(Uuid, Uuid, NaiveDateTime),
    #[serde(rename = "c")]
    Cipher(Uuid, Option<Uuid>, Option<Uuid>, Option<Vec<Uuid>>, NaiveDateTime),
    #[serde(rename = "a")]
    AuthRequest(Uuid, Uuid),
}

/// Device identifiers come from clients. Carry only UUID text and preserve its exact spelling
/// because the client uses the original string when filtering out the acting device.
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
struct ActorId(String);

impl TryFrom<String> for ActorId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if matches!(id.len(), 32 | 36) && Uuid::try_parse(&id).is_ok() {
            Ok(Self(id))
        } else {
            Err("actor is not a UUID")
        }
    }
}

impl From<ActorId> for String {
    fn from(id: ActorId) -> Self {
        id.0
    }
}

impl WireEnvelope {
    pub(super) fn encode_all(envelope: &NotificationEnvelope<'_>) -> Vec<String> {
        if crate::db::notification_edges::mutant("audience-no-split") {
            return vec![Self::encode(envelope)];
        }
        if let NotificationEvent::Users {
            recipients,
            update_type,
            context_id,
            payload,
        } = &envelope.event
        {
            let mut encoded = Vec::new();
            let mut offset = 0;
            while offset < recipients.len() {
                let mut count = 100.min(recipients.len() - offset);
                loop {
                    let audience = &recipients[offset..offset + count];
                    let mut part = NotificationEnvelope::received(
                        envelope.version,
                        envelope.event_id,
                        envelope.origin,
                        NotificationEvent::Users {
                            recipients: audience,
                            update_type: *update_type,
                            context_id: *context_id,
                            payload,
                        },
                    );
                    part.edges = envelope.edges.iter().filter(|edge| audience.contains(&edge.user)).cloned().collect();
                    let body = Self::encode(&part);
                    let fallback = matches!(Self::decode(&body), Some(Self(_, _, _, Event::RefreshVault | Event::Gap)));
                    if count == 1 && fallback {
                        return vec![body];
                    }
                    if count > 1 && fallback && !crate::db::notification_edges::mutant("audience-fixed-chunks") {
                        count /= 2;
                    } else {
                        encoded.push(body);
                        offset += count;
                        break;
                    }
                }
            }
            return encoded;
        }
        vec![Self::encode(envelope)]
    }

    pub(super) fn covered(origin: Uuid, edges: &[crate::db::notification_edges::Edge]) -> Vec<String> {
        edges
            .chunks(100)
            .map(|batch| {
                let edges = batch
                    .iter()
                    .filter_map(|edge| {
                        Some((
                            id(&edge.user)?,
                            edge.previous.and_utc().timestamp_micros(),
                            edge.committed.and_utc().timestamp_micros(),
                        ))
                    })
                    .collect();
                Self(ENVELOPE_VERSION, Uuid::new_v4(), origin, Event::Covered(edges)).serialize()
            })
            .collect()
    }

    pub(super) fn encode(envelope: &NotificationEnvelope<'_>) -> String {
        let event = Event::from_event(&envelope.event).map(|mut event| {
            if let Event::Users(recipients, _, _, _, edges) = &mut event {
                *edges = recipients
                    .iter()
                    .map(|user| {
                        envelope.edges.iter().find(|edge| id(&edge.user).as_ref() == Some(user)).map(|edge| {
                            (edge.previous.and_utc().timestamp_micros(), edge.committed.and_utc().timestamp_micros())
                        })
                    })
                    .collect();
            }
            event
        });
        let wrap = |event| Self(envelope.version, envelope.event_id, envelope.origin, event);
        let fallback = match envelope.event {
            NotificationEvent::Users {
                update_type: UpdateType::AuthRequest | UpdateType::AuthRequestResponse,
                ..
            }
            | NotificationEvent::AnonymousApproval {
                ..
            } => Event::Gap,
            NotificationEvent::Users {
                ..
            } => Event::RefreshVault,
        };
        fit(event.map(|event| wrap(event).serialize()), || wrap(fallback).serialize())
    }

    pub(super) fn gap(origin: Uuid) -> String {
        Self(ENVELOPE_VERSION, Uuid::new_v4(), origin, Event::Gap).serialize()
    }

    fn serialize(&self) -> String {
        serde_json::to_string(self).expect("serializing typed notification metadata")
    }

    pub(super) fn decode(payload: &str) -> Option<Self> {
        if payload.len() >= PAYLOAD_LIMIT {
            return None;
        }
        let envelope: Self = serde_json::from_str(payload).ok()?;
        (envelope.0 == ENVELOPE_VERSION).then_some(envelope)
    }

    pub(super) fn deliver(self, delivery: &super::PostgresPublisher, refresh: &tokio::sync::Notify) {
        let local = delivery.local();
        let Self(version, event_id, origin, event) = self;
        match event {
            Event::Users(recipients, update_type, context, payload, edges) => {
                let recipients: Vec<_> = recipients.into_iter().map(model_id::<UserId>).collect();
                let context = context.map(|id| DeviceId::from(id.0));
                payload.with_local(|payload| {
                    let mut envelope = NotificationEnvelope::received(
                        version,
                        event_id,
                        origin,
                        NotificationEvent::Users {
                            recipients: &recipients,
                            update_type,
                            context_id: context.as_ref(),
                            payload: &payload,
                        },
                    );
                    envelope.edges = decode_edges(
                        recipients
                            .iter()
                            .zip(edges)
                            .filter_map(|(user, edge)| edge.map(|(p, n)| (id(user).expect("decoded recipient"), p, n)))
                            .collect(),
                    );
                    if crate::db::notification_edges::mutant("wire-edge-detached") {
                        envelope.edges.clear();
                    }
                    delivery.deliver(envelope);
                });
            }
            Event::Approval(user, request) => local.publish(NotificationEnvelope::received(
                version,
                event_id,
                origin,
                NotificationEvent::AnonymousApproval {
                    user_id: &model_id::<UserId>(user),
                    request_id: &model_id::<AuthRequestId>(request),
                },
            )),
            Event::Covered(edges) => {
                if crate::db::notification_edges::mutant("received-covered-ignored") {
                    return;
                }
                let mut state = delivery.refreshes.lock().unwrap();
                for edge in decode_edges(edges) {
                    let ids = local
                        .users
                        .map
                        .get(edge.user.as_ref())
                        .map_or_else(Vec::new, |senders| senders.iter().map(|(id, _)| *id).collect());
                    state.cover(&edge.user, &ids, edge.previous, edge.committed);
                }
            }
            Event::RefreshVault | Event::Gap => refresh.notify_one(),
        }
    }
}

fn decode_edges(edges: Vec<(Uuid, i64, i64)>) -> Vec<crate::db::notification_edges::Edge> {
    edges
        .into_iter()
        .filter_map(|(user, p, n)| {
            let previous = chrono::DateTime::from_timestamp_micros(p)?.naive_utc();
            let committed = chrono::DateTime::from_timestamp_micros(n)?.naive_utc();
            (committed > previous).then(|| crate::db::notification_edges::Edge {
                user: model_id(user),
                previous,
                committed,
            })
        })
        .collect()
}

fn fit(encoded: Option<String>, fallback: impl FnOnce() -> String) -> String {
    encoded.filter(|payload| payload.len() < PAYLOAD_LIMIT).unwrap_or_else(fallback)
}

fn id(value: &str) -> Option<Uuid> {
    let uuid = Uuid::try_parse(value).ok()?;
    // Stored IDs are normally canonical. Converting another spelling would change the socket key.
    (value.as_bytes() == uuid.hyphenated().encode_lower(&mut Uuid::encode_buffer()).as_bytes()).then_some(uuid)
}

fn optional_id(value: Option<&String>) -> Result<Option<Uuid>, ()> {
    value.map(|value| id(value).ok_or(())).transpose()
}

fn ids<T: AsRef<String>>(values: &[T]) -> Option<Vec<Uuid>> {
    (values.len() <= MAX_IDS).then(|| values.iter().map(|value| id(value.as_ref())).collect())?
}

fn model_id<T: From<String>>(uuid: Uuid) -> T {
    T::from(uuid.to_string())
}

impl Event {
    fn from_event(event: &NotificationEvent<'_>) -> Option<Self> {
        Some(match event {
            NotificationEvent::Users {
                recipients,
                update_type,
                context_id,
                payload,
            } => {
                let actor = if let Some(actor) = context_id {
                    Some(ActorId::try_from(actor.to_string()).ok()?)
                } else {
                    None
                };
                Self::Users(ids(recipients)?, *update_type, actor, Payload::from_local(payload)?, Vec::new())
            }
            NotificationEvent::AnonymousApproval {
                user_id,
                request_id,
            } => {
                // The server-generated request UUID selects the subscription. Approval retrieval
                // separately requires the requester secret. Only the identifier travels here.
                Self::Approval(id(user_id)?, id(request_id)?)
            }
        })
    }
}

impl Payload {
    fn from_local(payload: &UpdatePayload<'_>) -> Option<Self> {
        Some(match *payload {
            UpdatePayload::User {
                user_id,
                date,
                reason,
            } => Self::User(id(user_id)?, date, reason),
            UpdatePayload::Item {
                id: item,
                user_id,
                revision_date,
            } => Self::Item(id(item)?, id(user_id)?, revision_date),
            UpdatePayload::Cipher {
                id: cipher,
                user_id,
                organization_id,
                collection_ids,
                revision_date,
            } => Self::Cipher(
                id(cipher)?,
                optional_id(user_id.map(AsRef::as_ref)).ok()?,
                optional_id(organization_id.map(AsRef::as_ref)).ok()?,
                match collection_ids {
                    Some(collections) => Some(ids(collections)?),
                    None => None,
                },
                revision_date,
            ),
            UpdatePayload::AuthRequest {
                user_id,
                request_id,
            } => Self::AuthRequest(id(user_id)?, id(request_id)?),
        })
    }

    fn with_local(self, deliver: impl FnOnce(UpdatePayload<'_>)) {
        match self {
            Self::User(user, date, reason) => deliver(UpdatePayload::User {
                user_id: &model_id::<UserId>(user),
                date,
                reason,
            }),
            Self::Item(item, user, revision_date) => deliver(UpdatePayload::Item {
                id: &item.to_string(),
                user_id: &model_id::<UserId>(user),
                revision_date,
            }),
            Self::Cipher(cipher, user, org, collections, revision_date) => {
                let user = user.map(model_id::<UserId>);
                let org = org.map(model_id::<OrganizationId>);
                let collections =
                    collections.map(|ids| ids.into_iter().map(model_id::<CollectionId>).collect::<Vec<_>>());
                deliver(UpdatePayload::Cipher {
                    id: &cipher.to_string(),
                    user_id: user.as_ref(),
                    organization_id: org.as_ref(),
                    collection_ids: collections.as_deref(),
                    revision_date,
                });
            }
            Self::AuthRequest(user, request) => deliver(UpdatePayload::AuthRequest {
                user_id: &model_id::<UserId>(user),
                request_id: &request.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use std::slice::from_ref;

    use super::*;

    const USER: &str = "11111111-1111-4111-8111-111111111111";
    const ITEM: &str = "22222222-2222-4222-8222-222222222222";
    const ORG: &str = "33333333-3333-4333-8333-333333333333";
    const ACTOR: &str = "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA";
    const COLLECTION: &str = "55555555-5555-4555-8555-555555555555";
    const REQUEST: &str = "66666666-6666-4666-8666-666666666666";
    const DATE: &str = "2026-01-02T03:04:05.678901234";

    #[test]
    fn wire_rejects_unknown_fields() {
        let origin = Uuid::nil();
        let id = Uuid::new_v4();
        for event in [
            serde_json::json!({"k": "g", "unexpected": 1}),
            serde_json::json!({"k": "a", "d": [origin, id], "unexpected": 1}),
            serde_json::json!({"k": "u", "d": [[origin], 1, null, {
                "k": "a", "d": [origin, id], "unexpected": 1
            }]}),
        ] {
            let raw = serde_json::json!([ENVELOPE_VERSION, id, origin, event]).to_string();
            assert!(WireEnvelope::decode(&raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn unrepresentable_approval_requests_a_full_gap() {
        let user_id = UserId::from(Uuid::new_v4().to_string());
        let request_id = AuthRequestId::from("legacy opaque request".to_owned());
        let envelope = NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user_id,
            request_id: &request_id,
        });
        assert!(matches!(WireEnvelope::decode(&WireEnvelope::encode(&envelope)).unwrap().3, Event::Gap));
    }

    #[test]
    fn wire_size_boundary_counts_encoded_bytes() {
        let gap = WireEnvelope::gap(Uuid::nil());
        let padded = |size| format!("{}{}", gap, " ".repeat(size - gap.len()));
        let below = padded(7_999);
        assert_eq!(fit(Some(below.clone()), || gap.clone()), below);
        assert!(WireEnvelope::decode(&below).is_some());
        for size in [8_000, 8_001] {
            let too_large = padded(size);
            assert!(WireEnvelope::decode(&too_large).is_none());
            assert_eq!(fit(Some(too_large), || gap.clone()), gap);
        }
        assert_eq!(fit(Some("é".repeat(4_000)), || gap.clone()), gap);
    }

    #[test]
    fn oversized_recipient_and_collection_lists_get_a_small_refresh() {
        let user = UserId::from(USER);
        let recipients = vec![user.clone(); 220];
        let collections = vec![CollectionId::from(COLLECTION.to_owned()); 220];
        let payload = UpdatePayload::Cipher {
            id: ITEM,
            user_id: Some(&user),
            organization_id: None,
            collection_ids: None,
            revision_date: DATE.parse().unwrap(),
        };
        let many_collections = UpdatePayload::Cipher {
            id: ITEM,
            user_id: None,
            organization_id: None,
            collection_ids: Some(&collections),
            revision_date: DATE.parse().unwrap(),
        };
        // Even with both vectors below the preflight cap, their combined encoding can overflow.
        let combined = UpdatePayload::Cipher {
            id: ITEM,
            user_id: None,
            organization_id: None,
            collection_ids: Some(&collections[..110]),
            revision_date: DATE.parse().unwrap(),
        };
        for (recipients, payload) in
            [(recipients.as_slice(), &payload), (from_ref(&user), &many_collections), (&recipients[..110], &combined)]
        {
            let envelope = NotificationEnvelope::new(NotificationEvent::Users {
                recipients,
                update_type: UpdateType::SyncCipherUpdate,
                context_id: None,
                payload,
            });
            let encoded = WireEnvelope::encode(&envelope);
            assert!(encoded.len() < 100);
            assert!(matches!(WireEnvelope::decode(&encoded), Some(WireEnvelope(_, _, _, Event::RefreshVault))));
            assert!(!encoded.contains(USER));
        }
    }

    #[test]
    fn encoded_event_schema_contains_only_identifiers_and_fixed_metadata() {
        use UpdateType::{
            AuthRequest, AuthRequestResponse, LogOut, SyncCipherCreate, SyncCipherUpdate, SyncCiphers,
            SyncFolderCreate, SyncFolderDelete, SyncFolderUpdate, SyncLoginDelete, SyncOrgKeys, SyncSendCreate,
            SyncSendDelete, SyncSendUpdate, SyncSettings, SyncVault,
        };
        let user = UserId::from(USER);
        let actor = DeviceId::from(ACTOR.to_owned());
        let org = OrganizationId::from(ORG.to_owned());
        let collection = CollectionId::from(COLLECTION.to_owned());
        let date = DATE.parse().unwrap();
        let user_payload = UpdatePayload::User {
            user_id: &user,
            date,
            reason: None,
        };
        let logout = UpdatePayload::User {
            user_id: &user,
            date,
            reason: Some(LogOutReason::KdfChange),
        };
        let item = UpdatePayload::Item {
            id: ITEM,
            user_id: &user,
            revision_date: date,
        };
        let cipher = UpdatePayload::Cipher {
            id: ITEM,
            user_id: None,
            organization_id: Some(&org),
            collection_ids: Some(from_ref(&collection)),
            revision_date: date,
        };
        let auth = UpdatePayload::AuthRequest {
            user_id: &user,
            request_id: REQUEST,
        };
        for (kinds, payload, expected) in [
            (
                &[SyncCiphers, SyncVault, SyncOrgKeys, SyncSettings, UpdateType::None][..],
                &user_payload,
                json!({"k":"u","d":[USER,DATE,null]}),
            ),
            (&[LogOut], &logout, json!({"k":"u","d":[USER,DATE,0]})),
            (
                &[SyncFolderDelete, SyncFolderCreate, SyncFolderUpdate, SyncSendCreate, SyncSendUpdate, SyncSendDelete],
                &item,
                json!({"k":"i","d":[ITEM,USER,DATE]}),
            ),
            (
                &[SyncCipherUpdate, SyncCipherCreate, SyncLoginDelete],
                &cipher,
                json!({"k":"c","d":[ITEM,null,ORG,[COLLECTION],DATE]}),
            ),
            (&[AuthRequest, AuthRequestResponse], &auth, json!({"k":"a","d":[USER,REQUEST]})),
        ] {
            for &update_type in kinds {
                let event = NotificationEnvelope::new(NotificationEvent::Users {
                    recipients: from_ref(&user),
                    update_type,
                    context_id: Some(&actor),
                    payload,
                });
                let encoded = WireEnvelope::encode(&event);
                assert_eq!(
                    serde_json::from_str::<Value>(&encoded).unwrap(),
                    json!([ENVELOPE_VERSION, event.event_id, event.origin, {"k":"u","d":[[USER],update_type as u8,ACTOR,expected,[null]]}])
                );
                let decoded = WireEnvelope::decode(&encoded).unwrap();
                assert_eq!((decoded.0, decoded.1, decoded.2), (ENVELOPE_VERSION, event.event_id, event.origin));
            }
        }
        let request_id = AuthRequestId::from(REQUEST.to_owned());
        let event = NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user,
            request_id: &request_id,
        });
        assert_eq!(
            serde_json::from_str::<Value>(&WireEnvelope::encode(&event)).unwrap(),
            json!([ENVELOPE_VERSION, event.event_id, event.origin, {"k":"a","d":[USER,REQUEST]}])
        );
    }

    #[test]
    fn opaque_input_never_appears_on_the_wire() {
        let user = UserId::from(USER);
        let date = DATE.parse().unwrap();
        for secret in ["alice@example.test", "https://example.test/vault", "Bearer secret", "vault ciphertext"] {
            let actor = DeviceId::from(secret.to_owned());
            let request_id = AuthRequestId::from(secret.to_owned());
            let user_payload = UpdatePayload::User {
                user_id: &user,
                date,
                reason: None,
            };
            let item_payload = UpdatePayload::Item {
                id: secret,
                user_id: &user,
                revision_date: date,
            };
            for event in [
                NotificationEvent::Users {
                    recipients: from_ref(&user),
                    update_type: UpdateType::SyncSettings,
                    context_id: Some(&actor),
                    payload: &user_payload,
                },
                NotificationEvent::Users {
                    recipients: from_ref(&user),
                    update_type: UpdateType::SyncSendUpdate,
                    context_id: None,
                    payload: &item_payload,
                },
                NotificationEvent::AnonymousApproval {
                    user_id: &user,
                    request_id: &request_id,
                },
            ] {
                let encoded = WireEnvelope::encode(&NotificationEnvelope::new(event));
                assert!(!encoded.contains(secret));
                assert!(matches!(
                    WireEnvelope::decode(&encoded),
                    Some(WireEnvelope(_, _, _, Event::RefreshVault | Event::Gap))
                ));
            }
        }
    }

    #[test]
    fn malformed_and_unsupported_versions_are_gaps() {
        let gap = WireEnvelope::gap(Uuid::nil());
        assert!(WireEnvelope::decode(&gap.replacen("[2,", "[3,", 1)).is_none());
        assert!(WireEnvelope::decode(&gap.replace(r#""k":"g""#, r#""k":"unknown""#)).is_none());
        assert!(WireEnvelope::decode("untrusted input").is_none());
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    #[test]
    fn large_audience_edges_stay_inside_their_ordinary_frames() {
        let recipients: Vec<_> = (0..500).map(|_| UserId::from(Uuid::new_v4().to_string())).collect();
        let previous = chrono::Utc::now().naive_utc();
        let committed = previous + chrono::TimeDelta::milliseconds(1);
        let payload = UpdatePayload::User {
            user_id: &recipients[0],
            date: committed,
            reason: None,
        };
        let mut envelope = NotificationEnvelope::new(NotificationEvent::Users {
            recipients: &recipients,
            update_type: UpdateType::SyncVault,
            context_id: None,
            payload: &payload,
        });
        envelope.edges = recipients
            .iter()
            .map(|user| crate::db::notification_edges::Edge {
                user: user.clone(),
                previous,
                committed,
            })
            .collect();
        let encoded = WireEnvelope::encode_all(&envelope);
        assert_eq!(encoded.len(), 5);
        let mut delivered = Vec::new();
        for body in encoded {
            assert!(body.len() < PAYLOAD_LIMIT);
            let WireEnvelope(_, _, _, Event::Users(users, _, _, _, edges)) = WireEnvelope::decode(&body).unwrap()
            else {
                panic!("must not degrade into refresh")
            };
            assert_eq!(users.len(), edges.len());
            assert!(edges.iter().all(Option::is_some));
            delivered.extend(users);
        }
        assert_eq!(delivered, recipients.iter().map(|u| id(u).unwrap()).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    #[test]
    fn unrepresentable_actor_requests_one_comparison_for_the_entire_audience() {
        let recipients: Vec<_> = (0..251).map(|_| UserId::from(Uuid::new_v4().to_string())).collect();
        let actor = DeviceId::from("legacy-opaque-device".to_owned());
        let payload = UpdatePayload::User {
            user_id: &recipients[0],
            date: chrono::Utc::now().naive_utc(),
            reason: None,
        };
        let envelope = NotificationEnvelope::new(NotificationEvent::Users {
            recipients: &recipients,
            update_type: UpdateType::SyncVault,
            context_id: Some(&actor),
            payload: &payload,
        });
        let encoded = WireEnvelope::encode_all(&envelope);
        assert_eq!(encoded.len(), 1);
        assert!(matches!(WireEnvelope::decode(&encoded[0]), Some(WireEnvelope(_, _, _, Event::RefreshVault))));
    }
    #[test]
    fn a_large_payload_requires_smaller_audience_chunks_without_losing_edges() {
        let recipients: Vec<_> = (0..251).map(|_| UserId::from(Uuid::new_v4().to_string())).collect();
        let collections = vec![CollectionId::from(Uuid::new_v4().to_string()); 150];
        let date = chrono::Utc::now().naive_utc();
        let item = Uuid::new_v4().to_string();
        let payload = UpdatePayload::Cipher {
            id: &item,
            user_id: None,
            organization_id: None,
            collection_ids: Some(&collections),
            revision_date: date,
        };
        let mut envelope = NotificationEnvelope::new(NotificationEvent::Users {
            recipients: &recipients,
            update_type: UpdateType::SyncCipherUpdate,
            context_id: None,
            payload: &payload,
        });
        envelope.edges = recipients
            .iter()
            .map(|user| crate::db::notification_edges::Edge {
                user: user.clone(),
                previous: date,
                committed: date + chrono::TimeDelta::milliseconds(1),
            })
            .collect();
        let encoded = WireEnvelope::encode_all(&envelope);
        assert!(encoded.len() > 3);
        let mut total = 0;
        for body in encoded {
            assert!(body.len() < PAYLOAD_LIMIT);
            let WireEnvelope(_, _, _, Event::Users(users, _, _, _, edges)) = WireEnvelope::decode(&body).unwrap()
            else {
                panic!("must split further, never degrade")
            };
            total += users.len();
            assert_eq!(users.len(), edges.len());
            assert!(edges.iter().all(Option::is_some));
        }
        assert_eq!(total, 251);
    }
}
