//! The broker accepts ASCII JSON, with UUIDs and fixed metadata as its only values.

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::models::{AuthRequestId, CollectionId, DeviceId, OrganizationId, UserId};

use super::super::{
    ENVELOPE_VERSION, LocalNotificationBus, LogOutReason, NotificationBus, NotificationEnvelope, NotificationEvent,
    UpdatePayload, UpdateType,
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
    Users(Vec<Uuid>, UpdateType, Option<ActorId>, Payload),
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
    pub(super) fn encode(envelope: &NotificationEnvelope<'_>) -> String {
        let event = Event::from_event(&envelope.event);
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

    pub(super) fn deliver(self, local: &LocalNotificationBus<'_>, refresh: &tokio::sync::Notify) {
        let Self(version, event_id, origin, event) = self;
        match event {
            Event::Users(recipients, update_type, context, payload) => {
                let recipients: Vec<_> = recipients.into_iter().map(model_id::<UserId>).collect();
                let context = context.map(|id| DeviceId::from(id.0));
                payload.with_local(|payload| {
                    local.publish(NotificationEnvelope::received(
                        version,
                        event_id,
                        origin,
                        NotificationEvent::Users {
                            recipients: &recipients,
                            update_type,
                            context_id: context.as_ref(),
                            payload: &payload,
                        },
                    ));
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
            Event::RefreshVault | Event::Gap => refresh.notify_one(),
        }
    }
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
                Self::Users(ids(recipients)?, *update_type, actor, Payload::from_local(payload)?)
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
                    json!([1, event.event_id, event.origin, {"k":"u","d":[[USER],update_type as u8,ACTOR,expected]}])
                );
                let decoded = WireEnvelope::decode(&encoded).unwrap();
                assert_eq!((decoded.0, decoded.1, decoded.2), (1, event.event_id, event.origin));
            }
        }
        let request_id = AuthRequestId::from(REQUEST.to_owned());
        let event = NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
            user_id: &user,
            request_id: &request_id,
        });
        assert_eq!(
            serde_json::from_str::<Value>(&WireEnvelope::encode(&event)).unwrap(),
            json!([1, event.event_id, event.origin, {"k":"a","d":[USER,REQUEST]}])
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
        assert!(WireEnvelope::decode(&gap.replacen("[1,", "[2,", 1)).is_none());
        assert!(WireEnvelope::decode(&gap.replace(r#""k":"g""#, r#""k":"unknown""#)).is_none());
        assert!(WireEnvelope::decode("untrusted input").is_none());
    }
}
