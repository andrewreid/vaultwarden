use std::{
    net::IpAddr,
    slice::from_ref,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use bytes::Bytes;
use chrono::{NaiveDateTime, Utc};
use rocket::{
    Route,
    futures::{SinkExt, StreamExt},
};
use rocket_ws::{Channel, Message, WebSocket, stream::DuplexStream};
use tokio::sync::mpsc::{Receiver, Sender};

use crate::{
    CONFIG, Error,
    auth::{ClientIp, WsAccessTokenHeader},
    db::{
        DbConn,
        models::{
            AuthRequestId, Cipher, CollectionId, Device, DeviceId, Folder, OrganizationId, PushId, Send as DbSend,
            User, UserId,
        },
    },
    provider::INSTANCE_ID,
};

use super::{
    push::push_auth_request, push::push_auth_response, push_cipher_update, push_folder_update, push_logout,
    push_send_update, push_user_update,
};

mod local;
#[cfg(postgresql)]
mod postgres;
#[cfg(test)]
mod tests;

pub(crate) use local::LocalNotificationBus;

const ENVELOPE_VERSION: u16 = 2;

/// Publishes a best-effort hint after the originating write commits, without waiting for subscribers.
pub(crate) trait NotificationBus {
    #[allow(dead_code, reason = "pending provider integration")]
    fn capabilities(&self) -> &'static [crate::provider::Capability];

    fn publish(&self, envelope: NotificationEnvelope<'_>);
}

/// Internal metadata for a single publication. The client frames carry only the event.
pub(crate) struct NotificationEnvelope<'a> {
    #[cfg_attr(not(postgresql), allow(dead_code, reason = "local delivery does not use transport metadata"))]
    version: u16,
    #[cfg_attr(not(postgresql), allow(dead_code, reason = "local delivery does not use transport metadata"))]
    event_id: uuid::Uuid,
    #[cfg_attr(not(postgresql), allow(dead_code, reason = "local delivery does not use transport metadata"))]
    origin: uuid::Uuid,
    event: NotificationEvent<'a>,
    #[cfg(postgresql)]
    edges: Vec<crate::db::notification_edges::Edge>,
}

impl<'a> NotificationEnvelope<'a> {
    fn new(event: NotificationEvent<'a>) -> Self {
        Self {
            version: ENVELOPE_VERSION,
            event_id: uuid::Uuid::new_v4(),
            origin: *INSTANCE_ID,
            event,
            #[cfg(postgresql)]
            edges: Vec::new(),
        }
    }

    #[cfg(postgresql)]
    fn received(version: u16, event_id: uuid::Uuid, origin: uuid::Uuid, event: NotificationEvent<'a>) -> Self {
        Self {
            version,
            event_id,
            origin,
            event,
            #[cfg(postgresql)]
            edges: Vec::new(),
        }
    }
}

enum NotificationEvent<'a> {
    Users {
        recipients: &'a [UserId],
        update_type: UpdateType,
        context_id: Option<&'a DeviceId>,
        payload: &'a UpdatePayload<'a>,
    },
    AnonymousApproval {
        user_id: &'a UserId,
        request_id: &'a AuthRequestId,
    },
}

#[derive(Clone, Copy)]
enum UpdatePayload<'a> {
    User {
        user_id: &'a UserId,
        date: NaiveDateTime,
        reason: Option<LogOutReason>,
    },
    Item {
        id: &'a str,
        user_id: &'a UserId,
        revision_date: NaiveDateTime,
    },
    Cipher {
        id: &'a str,
        user_id: Option<&'a UserId>,
        organization_id: Option<&'a OrganizationId>,
        collection_ids: Option<&'a [CollectionId]>,
        revision_date: NaiveDateTime,
    },
    AuthRequest {
        user_id: &'a UserId,
        request_id: &'a str,
    },
}

pub static WS_USERS: LazyLock<Arc<WebSocketUsers>> = LazyLock::new(|| {
    Arc::new(WebSocketUsers {
        map: Arc::new(dashmap::DashMap::new()),
    })
});

pub static WS_ANONYMOUS_SUBSCRIPTIONS: LazyLock<Arc<AnonymousWebSocketSubscriptions>> = LazyLock::new(|| {
    Arc::new(AnonymousWebSocketSubscriptions {
        map: Arc::new(dashmap::DashMap::new()),
        connections: Arc::new(dashmap::DashMap::new()),
    })
});

/// The anonymous hub needs no authentication, so bound how much a single client can hold open.
/// One connection is needed per pending login request, several at once are only expected behind NAT.
const MAX_ANONYMOUS_CONNECTIONS_PER_IP: u32 = 25;

/// How often a Ping is sent to the client.
const WS_PING_INTERVAL: Duration = Duration::from_secs(15);

/// Close the connection if nothing, not even a Pong, was received from the client for this long.
/// Otherwise half-open connections (client gone without a FIN, e.g. behind a proxy or NAT) are kept forever.
/// Same as the default `ClientTimeoutInterval` of ASP.NET Core SignalR, which the official server uses.
const WS_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

/// A client that stops reading fills the socket buffers, and the write would otherwise wait forever.
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

static NOTIFICATIONS_DISABLED: LazyLock<bool> = LazyLock::new(|| !CONFIG.enable_websocket() && !CONFIG.push_enabled());

pub fn routes() -> Vec<Route> {
    if CONFIG.enable_websocket() {
        let routes = routes![websockets_hub, anonymous_websockets_hub];
        #[cfg(all(postgresql, test))]
        let routes = {
            let mut routes = routes;
            if postgres::lab_bus().is_some() {
                routes.extend(postgres::lab_routes());
            }
            routes
        };
        routes
    } else {
        info!("WebSocket are disabled, realtime sync functionality will not work!");
        routes![]
    }
}

#[derive(FromForm, Debug)]
struct WsAccessToken {
    access_token: Option<String>,
}

struct WSEntryMapGuard {
    users: Arc<WebSocketUsers>,
    user_uuid: UserId,
    entry_uuid: uuid::Uuid,
    addr: IpAddr,
}

impl WSEntryMapGuard {
    fn new(users: Arc<WebSocketUsers>, user_uuid: UserId, entry_uuid: uuid::Uuid, addr: IpAddr) -> Self {
        Self {
            users,
            user_uuid,
            entry_uuid,
            addr,
        }
    }
}

impl Drop for WSEntryMapGuard {
    fn drop(&mut self) {
        info!("Closing WS connection from {}", self.addr);
        if let Some(mut entry) = self.users.map.get_mut(self.user_uuid.as_ref()) {
            entry.retain(|(uuid, _)| uuid != &self.entry_uuid);
        }
    }
}

struct WSAnonymousEntryMapGuard {
    subscriptions: Arc<AnonymousWebSocketSubscriptions>,
    token: String,
    entry_uuid: uuid::Uuid,
    addr: IpAddr,
}

impl WSAnonymousEntryMapGuard {
    fn new(
        subscriptions: Arc<AnonymousWebSocketSubscriptions>,
        token: String,
        entry_uuid: uuid::Uuid,
        addr: IpAddr,
    ) -> Self {
        Self {
            subscriptions,
            token,
            entry_uuid,
            addr,
        }
    }
}

impl Drop for WSAnonymousEntryMapGuard {
    fn drop(&mut self) {
        info!("Closing WS connection from {}", self.addr);
        if let Some(mut entry) = self.subscriptions.map.get_mut(&self.token) {
            entry.retain(|(uuid, _)| uuid != &self.entry_uuid);
        }
        self.subscriptions.map.remove_if(&self.token, |_, senders| senders.is_empty());
        self.subscriptions.release(self.addr);
    }
}

#[get("/hub?<data..>")]
#[cfg_attr(
    not(all(postgresql, test)),
    allow(clippy::unused_async, reason = "only the lab selects the PostgreSQL bus until CFG-05")
)]
async fn websockets_hub(
    ws: WebSocket,
    data: WsAccessToken,
    ip: ClientIp,
    header_token: WsAccessTokenHeader,
) -> Result<Channel<'static>, Error> {
    info!("Accepting Rocket WS connection from {}", ip.ip);

    let token = if let Some(token) = data.access_token {
        token
    } else if let Some(token) = header_token.access_token {
        token
    } else {
        err_code!("Invalid claim", 401)
    };

    let Ok(claims) = crate::auth::decode_login(&token) else {
        err_code!("Invalid token", 401)
    };

    #[cfg(all(postgresql, test))]
    let revision = postgres::lab_revision(&claims.sub).await?;

    let (rx, guard) = {
        let users = Arc::clone(&WS_USERS);

        // Add a channel to send messages to this client to the map
        let entry_uuid = uuid::Uuid::new_v4();
        let (tx, rx) = tokio::sync::mpsc::channel::<Message>(100);
        users.map.entry(claims.sub.to_string()).or_default().push((entry_uuid, tx));
        #[cfg(all(postgresql, test))]
        if let Some(revision) = revision {
            postgres::lab_register(claims.sub.clone(), entry_uuid, revision);
        }

        // Once the guard goes out of scope, the connection will have been closed and the entry will be deleted from the map
        (rx, WSEntryMapGuard::new(users, claims.sub, entry_uuid, ip.ip))
    };

    Ok(ws.channel(move |stream| Box::pin(serve_ws_connection(stream, rx, guard))))
}

#[get("/anonymous-hub?<token..>")]
fn anonymous_websockets_hub(ws: WebSocket, token: String, ip: ClientIp) -> Result<Channel<'static>, Error> {
    info!("Accepting Anonymous Rocket WS connection from {}", ip.ip);

    let (rx, guard) = {
        let subscriptions = Arc::clone(&WS_ANONYMOUS_SUBSCRIPTIONS);

        if !subscriptions.try_reserve(ip.ip) {
            err_code!("Too many connections", 429)
        }

        // Add a channel to send messages to this client to the map.
        // Clients reconnect with the same token while a login request is still pending, so keep
        // every subscriber instead of replacing, otherwise the older one takes the newer one down.
        let (tx, rx) = tokio::sync::mpsc::channel::<Message>(100);
        let entry_uuid = uuid::Uuid::new_v4();
        subscriptions.map.entry(token.clone()).or_default().push((entry_uuid, tx));

        // Once the guard goes out of scope, the connection will have been closed and the entry will be deleted from the map
        (rx, WSAnonymousEntryMapGuard::new(subscriptions, token, entry_uuid, ip.ip))
    };

    Ok(ws.channel(move |stream| Box::pin(serve_ws_connection(stream, rx, guard))))
}

/// The guard removes the connection from its map once this returns.
async fn serve_ws_connection<G: Send>(
    mut ws: DuplexStream,
    mut rx: Receiver<Message>,
    _guard: G,
) -> rocket_ws::result::Result<()> {
    let mut interval = tokio::time::interval(WS_PING_INTERVAL);
    let mut last_received = Instant::now();
    loop {
        let reply = tokio::select! {
            res = ws.next() => match res {
                Some(Ok(message)) => {
                    // Any message, including a Pong, means the client is still there
                    last_received = Instant::now();

                    match message {
                        Message::Ping(ping) => Some(Message::Pong(ping)),
                        Message::Pong(_) => None,

                        // We should receive an initial message with the protocol and version, and we will reply to it
                        Message::Text(ref message) => {
                            let msg = message.strip_suffix(RECORD_SEPARATOR as char).unwrap_or(message);
                            (serde_json::from_str(msg).ok() == Some(INITIAL_MESSAGE))
                                .then(|| Message::binary(INITIAL_RESPONSE))
                        }

                        // tungstenite queues the reply to a `Close` by itself, so send it before ending the connection.
                        // The flush reports the closed connection as an error once the reply is out.
                        Message::Close(_) => {
                            tokio::time::timeout(WS_WRITE_TIMEOUT, ws.flush()).await.ok();
                            break;
                        }

                        _ => Some(message),
                    }
                }
                _ => break,
            },

            res = rx.recv() => match res {
                Some(update) => Some(update),
                None => break,
            },

            _ = interval.tick() => {
                // The client stopped responding without closing the connection, drop it
                if last_received.elapsed() > WS_CLIENT_TIMEOUT {
                    break;
                }
                Some(Message::Ping(PING))
            }
        };

        if let Some(reply) = reply {
            match tokio::time::timeout(WS_WRITE_TIMEOUT, ws.send(reply)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    debug!("Error writing to WS connection: {e}");
                    break;
                }
                Err(_) => {
                    warn!("Closing WS connection that stopped reading");
                    break;
                }
            }
        }
    }
    Ok(())
}

const RECORD_SEPARATOR: u8 = 0x1e;
const INITIAL_RESPONSE: Bytes = Bytes::from_static(&[0x7b, 0x7d, RECORD_SEPARATOR]); // {, }, <RS>
const PING: Bytes = Bytes::from_static(&[0x02, 0x91, 0x06]);

#[derive(Deserialize, Copy, Clone, Eq, PartialEq)]
struct InitialMessage<'a> {
    protocol: &'a str,
    version: i32,
}

static INITIAL_MESSAGE: InitialMessage<'static> = InitialMessage {
    protocol: "messagepack",
    version: 1,
};

// We attach the UUID to the sender so we can differentiate them when we need to remove them from the Vec
type UserSenders = (uuid::Uuid, Sender<Message>);

#[derive(Clone)]
pub struct WebSocketUsers {
    map: Arc<dashmap::DashMap<String, Vec<UserSenders>>>,
}

impl WebSocketUsers {
    fn publish(
        &self,
        recipients: &[UserId],
        update_type: UpdateType,
        context_id: Option<&DeviceId>,
        payload: UpdatePayload<'_>,
        conn: &DbConn,
    ) {
        let envelope = NotificationEnvelope::new(NotificationEvent::Users {
            recipients,
            update_type,
            context_id,
            payload: &payload,
        });
        #[cfg(postgresql)]
        let envelope = {
            let mut envelope = envelope;
            if crate::db::notification_edges::enabled() {
                envelope.edges =
                    recipients.iter().filter_map(|user| conn.notification_edges.store.take(user)).collect();
            }
            envelope
        };
        #[cfg(not(postgresql))]
        let _ = conn;
        publish_websocket(
            &LocalNotificationBus {
                users: self,
                anonymous: &WS_ANONYMOUS_SUBSCRIPTIONS,
            },
            envelope,
        );
    }

    // NOTE: The last modified date needs to be updated before calling these methods
    pub async fn send_user_update(&self, ut: UpdateType, user: &User, push_uuid: Option<&PushId>, conn: &DbConn) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }
        if CONFIG.enable_websocket() {
            self.publish(
                from_ref(&user.uuid),
                ut,
                None,
                UpdatePayload::User {
                    user_id: &user.uuid,
                    date: user.updated_at,
                    reason: None,
                },
                conn,
            );
        }

        if CONFIG.push_enabled() {
            push_user_update(ut, user, push_uuid, conn).await;
        }
    }

    pub async fn send_logout(&self, user: &User, acting_device: Option<&Device>, conn: &DbConn) {
        self.send_logout_with_reason(user, acting_device, None, conn).await;
    }

    /// A logout that clients may handle differently depending on `reason`
    pub async fn send_logout_with_reason(
        &self,
        user: &User,
        acting_device: Option<&Device>,
        reason: Option<LogOutReason>,
        conn: &DbConn,
    ) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }
        if CONFIG.enable_websocket() {
            self.publish(
                from_ref(&user.uuid),
                UpdateType::LogOut,
                acting_device.map(|d| &d.uuid),
                UpdatePayload::User {
                    user_id: &user.uuid,
                    date: user.updated_at,
                    reason,
                },
                conn,
            );
        }

        if CONFIG.push_enabled() {
            push_logout(user, acting_device, reason, conn).await;
        }
    }

    pub async fn send_folder_update(&self, ut: UpdateType, folder: &Folder, device: &Device, conn: &DbConn) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }
        if CONFIG.enable_websocket() {
            self.publish(
                from_ref(&folder.user_uuid),
                ut,
                Some(&device.uuid),
                UpdatePayload::Item {
                    id: &folder.uuid,
                    user_id: &folder.user_uuid,
                    revision_date: folder.updated_at,
                },
                conn,
            );
        }

        if CONFIG.push_enabled() {
            push_folder_update(ut, folder, device, conn).await;
        }
    }

    pub async fn send_cipher_update(
        &self,
        ut: UpdateType,
        cipher: &Cipher,
        user_ids: &[UserId],
        device: &Device,
        collection_uuids: Option<Vec<CollectionId>>,
        conn: &DbConn,
    ) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }
        // Collection hints must be newer in client milliseconds even when the cipher's logical clock leads wall time.
        let (user_id, revision_date) = if collection_uuids.is_some() {
            (None, Utc::now().naive_utc().max(cipher.updated_at + chrono::TimeDelta::milliseconds(1)))
        } else {
            (cipher.user_uuid.as_ref(), cipher.updated_at)
        };

        if CONFIG.enable_websocket() {
            self.publish(
                user_ids,
                ut,
                Some(&device.uuid),
                UpdatePayload::Cipher {
                    id: &cipher.uuid,
                    user_id,
                    organization_id: cipher.organization_uuid.as_ref(),
                    collection_ids: collection_uuids.as_deref(),
                    revision_date,
                },
                conn,
            );
        }

        if CONFIG.push_enabled() && user_ids.len() == 1 {
            push_cipher_update(ut, cipher, device, conn).await;
        }
    }

    pub async fn send_send_update(
        &self,
        ut: UpdateType,
        send: &DbSend,
        user_ids: &[UserId],
        device: &Device,
        conn: &DbConn,
    ) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }

        if CONFIG.enable_websocket() {
            self.publish(
                user_ids,
                ut,
                None,
                UpdatePayload::Item {
                    id: &send.uuid,
                    user_id: &send.user_uuid,
                    revision_date: send.revision_date,
                },
                conn,
            );
        }
        if CONFIG.push_enabled() && user_ids.len() == 1 {
            push_send_update(ut, send, device, conn).await;
        }
    }

    pub async fn send_auth_request(&self, user_id: &UserId, auth_request_uuid: &str, device: &Device, conn: &DbConn) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }
        if CONFIG.enable_websocket() {
            self.publish(
                from_ref(user_id),
                UpdateType::AuthRequest,
                Some(&device.uuid),
                UpdatePayload::AuthRequest {
                    user_id,
                    request_id: auth_request_uuid,
                },
                conn,
            );
        }

        if CONFIG.push_enabled() {
            push_auth_request(user_id, auth_request_uuid, device, conn).await;
        }
    }

    pub async fn send_auth_response(
        &self,
        user_id: &UserId,
        auth_request_id: &AuthRequestId,
        device: &Device,
        conn: &DbConn,
    ) {
        // Skip any processing if both WebSockets and Push are not active
        if *NOTIFICATIONS_DISABLED {
            return;
        }
        if CONFIG.enable_websocket() {
            self.publish(
                from_ref(user_id),
                UpdateType::AuthRequestResponse,
                Some(&device.uuid),
                UpdatePayload::AuthRequest {
                    user_id,
                    request_id: auth_request_id,
                },
                conn,
            );
        }

        if CONFIG.push_enabled() {
            push_auth_response(user_id, auth_request_id, device, conn).await;
        }
    }
}

#[derive(Clone)]
pub struct AnonymousWebSocketSubscriptions {
    map: Arc<dashmap::DashMap<String, Vec<UserSenders>>>,
    connections: Arc<dashmap::DashMap<IpAddr, u32>>,
}

impl AnonymousWebSocketSubscriptions {
    /// Takes a connection slot for this address, returns false when it already reached the limit.
    fn try_reserve(&self, addr: IpAddr) -> bool {
        let mut count = self.connections.entry(addr).or_insert(0);
        if *count >= MAX_ANONYMOUS_CONNECTIONS_PER_IP {
            return false;
        }
        *count += 1;
        true
    }

    /// Releases a slot taken by `try_reserve`.
    fn release(&self, addr: IpAddr) {
        let empty = self.connections.get_mut(&addr).is_some_and(|mut c| {
            *c = c.saturating_sub(1);
            *c == 0
        });

        // Only remove once the guard above is dropped, otherwise this deadlocks.
        if empty {
            self.connections.remove_if(&addr, |_, count| *count == 0);
        }
    }

    pub fn send_auth_response(&self, user_id: &UserId, auth_request_id: &AuthRequestId) {
        if !CONFIG.enable_websocket() {
            return;
        }
        publish_websocket(
            &LocalNotificationBus {
                users: &WS_USERS,
                anonymous: self,
            },
            NotificationEnvelope::new(NotificationEvent::AnonymousApproval {
                user_id,
                request_id: auth_request_id,
            }),
        );
    }
}

fn publish_websocket(local: &LocalNotificationBus<'_>, envelope: NotificationEnvelope<'_>) {
    #[cfg(all(postgresql, test))]
    if let Some(bus) = postgres::lab_bus() {
        bus.publish(envelope);
        return;
    }
    local.publish(envelope);
}

/// Why a logout was pushed, absent for a plain one.
///
/// Ref: <https://github.com/bitwarden/server/blob/9030c42bf7d8f9ac2ff9fee85c39588d5eb81499/src/Core/Enums/PushNotificationLogOutReason.cs#L3-L7>
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(postgresql, derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr), repr(u8))]
pub enum LogOutReason {
    KdfChange = 0,
    KeyRotation = 1,
}

// https://github.com/bitwarden/server/blob/375af7c43b10d9da03525d41452f95de3f921541/src/Core/Enums/PushType.cs
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(postgresql, derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr), repr(u8))]
pub enum UpdateType {
    SyncCipherUpdate = 0,
    SyncCipherCreate = 1,
    SyncLoginDelete = 2,
    SyncFolderDelete = 3,
    SyncCiphers = 4,

    SyncVault = 5,
    SyncOrgKeys = 6,
    SyncFolderCreate = 7,
    SyncFolderUpdate = 8,
    // SyncCipherDelete = 9, // Redirects to `SyncLoginDelete` on upstream
    SyncSettings = 10,

    LogOut = 11,

    SyncSendCreate = 12,
    SyncSendUpdate = 13,
    SyncSendDelete = 14,

    AuthRequest = 15,
    AuthRequestResponse = 16,

    #[cfg(postgresql)]
    SyncOrganizations = 17,
    // SyncOrganizationStatusChanged = 18, // Not supported
    // SyncOrganizationCollectionSettingChanged = 19, // Not supported

    // Notification = 20, // Not supported
    // NotificationStatus = 21, // Not supported

    // RefreshSecurityTasks = 22, // Not supported
    None = 100,
}

pub type Notify<'a> = &'a rocket::State<Arc<WebSocketUsers>>;
pub type AnonymousNotify<'a> = &'a rocket::State<Arc<AnonymousWebSocketSubscriptions>>;

#[cfg(postgresql)]
pub(crate) struct CoverageFairing;
#[cfg(postgresql)]
#[rocket::async_trait]
impl rocket::fairing::Fairing for CoverageFairing {
    fn info(&self) -> rocket::fairing::Info {
        rocket::fairing::Info {
            name: "Notification revision coverage",
            kind: rocket::fairing::Kind::Response,
        }
    }
    async fn on_response<'r>(&self, request: &'r rocket::Request<'_>, response: &mut rocket::Response<'r>) {
        if crate::db::notification_edges::enabled()
            && CONFIG.enable_websocket()
            && (response.status().class() == rocket::http::StatusClass::Success
                || crate::db::notification_edges::mutant("coverage-error-response"))
        {
            let store = request.local_cache(|| Arc::new(crate::db::notification_edges::Store::default()));
            postgres::cover_request(store);
        }
    }
}
