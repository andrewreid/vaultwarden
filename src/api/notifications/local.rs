use bytes::Bytes;
use chrono::NaiveDateTime;
use rmpv::Value;
use rocket_ws::Message;
use tokio::sync::mpsc::error::TrySendError;

use crate::db::models::{DeviceId, UserId};

use super::{
    AnonymousWebSocketSubscriptions, NotificationBus, NotificationEnvelope, NotificationEvent, UpdatePayload,
    UpdateType, UserSenders, WebSocketUsers,
};

const DELIVERY_LOG_TARGET: &str = "vaultwarden::api::notifications";

pub(crate) struct LocalNotificationBus<'a> {
    pub(super) users: &'a WebSocketUsers,
    pub(super) anonymous: &'a AnonymousWebSocketSubscriptions,
}

impl LocalNotificationBus<'_> {
    pub(crate) const CAPABILITIES: &'static [crate::provider::Capability] = &[];
}

impl NotificationBus for LocalNotificationBus<'_> {
    fn capabilities(&self) -> &'static [crate::provider::Capability] {
        Self::CAPABILITIES
    }

    fn publish(&self, envelope: NotificationEnvelope<'_>) {
        self.deliver(&envelope);
    }
}

impl LocalNotificationBus<'_> {
    pub(super) fn deliver(&self, envelope: &NotificationEnvelope<'_>) -> Vec<(UserId, Vec<uuid::Uuid>)> {
        let mut accepted = Vec::new();
        match &envelope.event {
            NotificationEvent::Users {
                recipients,
                update_type,
                context_id,
                payload,
            } => {
                let data = create_update(encode_payload(**payload), *update_type, *context_id);
                for user_id in *recipients {
                    accepted.push((user_id.clone(), self.users.send_update(user_id, &data)));
                }
            }
            NotificationEvent::AnonymousApproval {
                user_id,
                request_id,
            } => {
                let data = create_anonymous_update(
                    auth_payload(user_id, request_id),
                    UpdateType::AuthRequestResponse,
                    user_id,
                );
                self.anonymous.send_update(request_id, &data);
            }
        }
        accepted
    }
}

#[cfg(postgresql)]
impl LocalNotificationBus<'_> {
    /// Recovery uses the existing frame, targeting one connection at a time to bound sync bursts.
    #[allow(dead_code, reason = "pending provider integration")]
    pub(super) fn refresh_connection(&self, user_id: &UserId, connection: uuid::Uuid, date: NaiveDateTime) -> bool {
        let frame = create_update(
            encode_payload(UpdatePayload::User {
                user_id,
                date,
                reason: None,
            }),
            if crate::db::notification_edges::mutant("non-forcing") {
                UpdateType::SyncVault
            } else {
                UpdateType::SyncOrganizations
            },
            None,
        );
        let sender = self
            .users
            .map
            .get(user_id.as_ref())
            .and_then(|senders| senders.iter().find(|(id, _)| *id == connection).map(|(_, sender)| sender.clone()));
        let Some(sender) = sender else {
            return false;
        };
        match sender.try_send(Message::binary(frame)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                if let Some(mut entry) = self.users.map.get_mut(user_id.as_ref()) {
                    entry.retain(|(id, _)| *id != connection);
                }
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }
}

fn encode_payload(payload: UpdatePayload<'_>) -> Vec<(Value, Value)> {
    match payload {
        UpdatePayload::User {
            user_id,
            date,
            reason,
        } => {
            let mut payload =
                vec![("UserId".into(), user_id.to_string().into()), ("Date".into(), serialize_date(date))];
            if let Some(reason) = reason {
                payload.push(("Reason".into(), (reason as i32).into()));
            }
            payload
        }
        UpdatePayload::Item {
            id,
            user_id,
            revision_date,
        } => vec![
            ("Id".into(), id.to_owned().into()),
            ("UserId".into(), user_id.to_string().into()),
            ("RevisionDate".into(), serialize_date(revision_date)),
        ],
        UpdatePayload::Cipher {
            id,
            user_id,
            organization_id,
            collection_ids,
            revision_date,
        } => vec![
            ("Id".into(), id.to_owned().into()),
            ("UserId".into(), convert_option(user_id.map(ToString::to_string))),
            ("OrganizationId".into(), convert_option(organization_id.map(ToString::to_string))),
            (
                "CollectionIds".into(),
                collection_ids
                    .map_or(Value::Nil, |ids| Value::Array(ids.iter().map(|id| id.to_string().into()).collect())),
            ),
            ("RevisionDate".into(), serialize_date(revision_date)),
        ],
        UpdatePayload::AuthRequest {
            user_id,
            request_id,
        } => auth_payload(user_id, request_id),
    }
}

fn auth_payload(user_id: &UserId, request_id: &str) -> Vec<(Value, Value)> {
    vec![("Id".into(), request_id.to_owned().into()), ("UserId".into(), user_id.to_string().into())]
}

fn serialize(val: &Value) -> Bytes {
    use rmpv::encode::write_value;

    let mut buf = Vec::new();
    write_value(&mut buf, val).expect("Error encoding MsgPack");

    // Add size bytes at the start
    // Extracted from BinaryMessageFormat.js
    let mut size: usize = buf.len();
    let mut len_buf: Vec<u8> = Vec::new();

    loop {
        #[expect(clippy::cast_possible_truncation, reason = "masked to 7 bits, fits u8")]
        let mut size_part = (size & 0x7f) as u8;
        size >>= 7;

        if size > 0 {
            size_part |= 0x80;
        }

        len_buf.push(size_part);

        if size == 0 {
            break;
        }
    }

    len_buf.append(&mut buf);
    len_buf.into()
}

fn serialize_date(date: NaiveDateTime) -> Value {
    let seconds: i64 = date.and_utc().timestamp();
    let nanos: i64 = date.and_utc().timestamp_subsec_nanos().into();
    let timestamp = (nanos << 34) | seconds;

    let bs = timestamp.to_be_bytes();

    // -1 is Timestamp
    // https://github.com/msgpack/msgpack/blob/master/spec.md#timestamp-extension-type
    Value::Ext(-1, bs.to_vec())
}

fn convert_option<T: Into<Value>>(option: Option<T>) -> Value {
    match option {
        Some(a) => a.into(),
        None => Value::Nil,
    }
}

/* Message Structure
[
    1, // MessageType.Invocation
    {}, // Headers (map)
    null, // InvocationId
    "ReceiveMessage", // Target
    [ // Arguments
        {
            "ContextId": acting_device_id || Nil,
            "Type": ut as i32,
            "Payload": {}
        }
    ]
]
*/
fn create_update(payload: Vec<(Value, Value)>, ut: UpdateType, acting_device_id: Option<&DeviceId>) -> Bytes {
    use rmpv::Value as V;

    let value = V::Array(vec![
        1.into(),
        V::Map(vec![]),
        V::Nil,
        "ReceiveMessage".into(),
        V::Array(vec![V::Map(vec![
            ("ContextId".into(), acting_device_id.map_or(V::Nil, |v| v.to_string().into())),
            ("Type".into(), (ut as i32).into()),
            ("Payload".into(), payload.into()),
        ])]),
    ]);

    serialize(&value)
}

fn create_anonymous_update(payload: Vec<(Value, Value)>, ut: UpdateType, user_id: &UserId) -> Bytes {
    use rmpv::Value as V;

    let value = V::Array(vec![
        1.into(),
        V::Map(vec![]),
        V::Nil,
        // This word is misspelled, but upstream has this too
        // https://github.com/bitwarden/server/blob/dff9f1cf538198819911cf2c20f8cda3307701c5/src/Notifications/HubHelpers.cs#L86
        // https://github.com/bitwarden/clients/blob/9612a4ac45063e372a6fbe87eb253c7cb3c588fb/libs/common/src/auth/services/anonymous-hub.service.ts#L45
        "AuthRequestResponseRecieved".into(),
        V::Array(vec![V::Map(vec![
            ("Type".into(), (ut as i32).into()),
            ("Payload".into(), payload.into()),
            ("UserId".into(), user_id.to_string().into()),
        ])]),
    ]);

    serialize(&value)
}

/// Returns the connections to drop. A full channel means the connection stopped reading: its task is stuck writing to
/// the socket, and waiting for room would block the caller, which usually holds a database connection. Once all its
/// senders are dropped, the connection ends as soon as its task can run again.
fn queue_update(senders: &[UserSenders], data: &Bytes) -> (Vec<uuid::Uuid>, Vec<uuid::Uuid>) {
    let mut stalled = Vec::new();
    let mut accepted = Vec::new();
    for (entry_uuid, sender) in senders {
        match sender.try_send(Message::binary(data.clone())) {
            Ok(()) => accepted.push(*entry_uuid),
            Err(TrySendError::Full(_)) => stalled.push(*entry_uuid),
            Err(e) => error!(target: DELIVERY_LOG_TARGET, "Error sending WS update {e}"),
        }
    }
    (stalled, accepted)
}

impl WebSocketUsers {
    fn send_update(&self, user_id: &UserId, data: &Bytes) -> Vec<uuid::Uuid> {
        let Some(senders) = self.map.get(user_id.as_ref()).map(|v| v.clone()) else {
            return Vec::new();
        };
        let (stalled, accepted) = queue_update(&senders, data);
        if !stalled.is_empty() {
            warn!(target: DELIVERY_LOG_TARGET, "Dropping {} WS connection(s) of user {user_id} that stopped reading updates", stalled.len());
            if let Some(mut entry) = self.map.get_mut(user_id.as_ref()) {
                entry.retain(|(uuid, _)| !stalled.contains(uuid));
            }
        }
        accepted
    }
}

impl AnonymousWebSocketSubscriptions {
    fn send_update(&self, token: &str, data: &Bytes) {
        // Clone the senders so the map isn't kept locked while sending.
        let senders = self.map.get(token).map_or_default(|v| v.clone());
        let (stalled, _) = queue_update(&senders, data);
        if !stalled.is_empty() {
            warn!(target: DELIVERY_LOG_TARGET, "Dropping {} anonymous WS connection(s) that stopped reading updates", stalled.len());
            if let Some(mut entry) = self.map.get_mut(token) {
                entry.retain(|(uuid, _)| !stalled.contains(uuid));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc::channel;

    use super::*;

    #[test]
    fn stalled_connection_is_dropped_and_the_others_get_the_update() {
        let users = WebSocketUsers {
            map: Arc::new(dashmap::DashMap::new()),
        };
        let user_id = UserId::from(String::from("4ff0f0a4-0aa4-4c1d-9d43-1f2bd4d5e8b1"));
        let (stalled_tx, _stalled_rx) = channel(1);
        stalled_tx.try_send(Message::binary(vec![0])).unwrap();
        let (active_tx, mut active_rx) = channel(1);
        let active_uuid = uuid::Uuid::new_v4();
        users.map.insert(user_id.to_string(), vec![(uuid::Uuid::new_v4(), stalled_tx), (active_uuid, active_tx)]);

        users.send_update(&user_id, &Bytes::from_static(b"update"));

        assert!(active_rx.try_recv().is_ok());
        let remaining: Vec<_> = users.map.get(user_id.as_ref()).unwrap().iter().map(|(uuid, _)| *uuid).collect();
        assert_eq!(remaining, [active_uuid]);
    }
}
