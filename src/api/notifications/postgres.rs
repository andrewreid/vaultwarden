//! PostgreSQL transport. The application continues to use Diesel for all durable operations.

#[cfg(test)]
mod tests;
mod wire;

use std::{
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use rustls_platform_verifier::BuilderVerifierExt;
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout},
};
use tokio_postgres::{
    AsyncMessage, Client, Config, Socket,
    config::{SslMode, SslNegotiation, TargetSessionAttrs},
    tls::MakeTlsConnect,
    types::Type,
};
use tokio_postgres_rustls::MakeRustlsConnect;
use uuid::Uuid;

use crate::provider::{Capability, INSTANCE_ID};

use super::{
    AnonymousWebSocketSubscriptions, LocalNotificationBus, NotificationBus, NotificationEnvelope, WebSocketUsers,
};
use wire::WireEnvelope;

type Connection = tokio_postgres::Connection<Socket, <MakeRustlsConnect as MakeTlsConnect<Socket>>::Stream>;

const CHANNEL: &str = "vaultwarden_bus";
const LISTEN: &str = "LISTEN vaultwarden_bus";
const PROBE: &str = "SELECT NOT pg_catalog.pg_is_in_recovery() \
    AND pg_catalog.current_setting('transaction_read_only') = 'off' \
    AND (NOT $2 OR EXISTS (SELECT 1 FROM pg_catalog.pg_listening_channels() AS channel WHERE channel = $1))";
const PUBLISH: &str = "SELECT pg_catalog.pg_notify($1, $2)";
const PUBLISH_CAPACITY: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
const STABLE_SUBSCRIPTION: Duration = PROBE_INTERVAL.saturating_mul(2);
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(1);
const GAP_INTERVAL: Duration = Duration::from_secs(1);
const MIN_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(2);

#[derive(Debug)]
#[allow(dead_code, reason = "pending provider integration")]
pub(super) enum StartError {
    InvalidWriterUrl,
    MultipleWriterEndpoints,
    UnsupportedTlsNegotiation,
    UnixSocketRequiresPlaintext,
    TlsUnavailable,
    SubscriptionUnavailable,
}

#[allow(dead_code, reason = "pending provider integration")]
pub(super) struct PostgresNotificationBus {
    publisher: PostgresPublisher,
    worker: JoinHandle<()>,
    draining: Arc<Notify>,
}

#[derive(Clone)]
struct PostgresPublisher {
    users: WebSocketUsers,
    anonymous: AnonymousWebSocketSubscriptions,
    origin: Uuid,
    outbound: mpsc::Sender<String>,
    overflow: Arc<Notify>,
    lost: Arc<AtomicU64>,
}

#[allow(dead_code, reason = "pending provider integration")]
impl PostgresNotificationBus {
    /// The caller supplies the already verified application writer. This admits no traffic itself.
    pub(super) async fn start(
        writer_url: &str,
        users: WebSocketUsers,
        anonymous: AnonymousWebSocketSubscriptions,
    ) -> Result<Self, StartError> {
        Self::start_with_origin(writer_url, users, anonymous, *INSTANCE_ID).await
    }

    pub(super) async fn start_with_origin(
        writer_url: &str,
        users: WebSocketUsers,
        anonymous: AnonymousWebSocketSubscriptions,
        origin: Uuid,
    ) -> Result<Self, StartError> {
        let writer = Writer::new(writer_url)?;
        let (outbound, incoming) = mpsc::channel(PUBLISH_CAPACITY);
        let (ready, mut readiness) = watch::channel(false);
        let overflow = Arc::new(Notify::new());
        let publisher = PostgresPublisher {
            users,
            anonymous,
            origin,
            outbound,
            overflow,
            lost: Arc::default(),
        };
        let delivery = publisher.clone();
        let draining = Arc::new(Notify::new());
        let worker_draining = Arc::clone(&draining);
        let worker = tokio::spawn(async move {
            let refresh = Notify::new();
            let local = delivery.local();
            tokio::select! {
                () = listen(&writer, &delivery, &ready, &refresh) => (),
                () = refresh_local(&local, &refresh) => (),
                () = publish(&writer, &delivery, incoming, &worker_draining) => (),
            }
        });
        let bus = Self {
            publisher,
            worker,
            draining,
        };
        if !matches!(timeout(IO_TIMEOUT * 3, readiness.wait_for(|ready| *ready)).await, Ok(Ok(_))) {
            bus.shutdown().await;
            return Err(StartError::SubscriptionUnavailable);
        }
        Ok(bus)
    }

    pub(super) async fn shutdown(mut self) {
        self.draining.notify_one();
        if timeout(SHUTDOWN_DRAIN, &mut self.worker).await.is_err() {
            self.worker.abort();
            drop((&mut self.worker).await);
        }
    }
}

impl Drop for PostgresNotificationBus {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl NotificationBus for PostgresNotificationBus {
    fn capabilities(&self) -> &'static [Capability] {
        self.publisher.capabilities()
    }

    fn publish(&self, envelope: NotificationEnvelope<'_>) {
        self.publisher.publish(envelope);
    }
}

impl PostgresPublisher {
    fn local(&self) -> LocalNotificationBus<'_> {
        LocalNotificationBus {
            users: &self.users,
            anonymous: &self.anonymous,
        }
    }
}

impl NotificationBus for PostgresPublisher {
    fn capabilities(&self) -> &'static [Capability] {
        &[Capability::Broadcast]
    }

    fn publish(&self, mut envelope: NotificationEnvelope<'_>) {
        envelope.origin = self.origin;
        match self.outbound.try_reserve() {
            Ok(slot) => slot.send(WireEnvelope::encode(&envelope)),
            Err(mpsc::error::TrySendError::Full(())) => {
                self.lost.fetch_add(1, Ordering::Relaxed);
                self.overflow.notify_one();
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                let lost = self.lost.fetch_add(1, Ordering::Relaxed) + 1;
                warn!("PostgreSQL notification publisher is stopped; {lost} hint(s) not confirmed since startup");
            }
        }
        // Keep origin delivery independent of database latency and exclude its listener echo.
        self.local().publish(envelope);
    }
}

struct Writer {
    config: Config,
    tls: MakeRustlsConnect,
}

impl Writer {
    fn new(url: &str) -> Result<Self, StartError> {
        if !url.starts_with("postgresql://") && !url.starts_with("postgres://") {
            return Err(StartError::InvalidWriterUrl);
        }
        // The driver's "require" mode uses our connector to verify the certificate and
        // server name. Keep the other options in the writer URI as supplied.
        let normalized;
        let url = if let Some((address, options)) = url.split_once('?') {
            let options = options
                .split('&')
                .filter_map(|option| {
                    use std::borrow::Cow;
                    if option == "sslmode=verify-full" {
                        Some(Cow::Borrowed("sslmode=require"))
                    } else if let Some((_, value)) = option.split_once('=') {
                        // libpq calls it count; tokio-postgres calls it retries. Zero means the OS default in libpq.
                        if let Some((_, count)) = url::form_urlencoded::parse(option.as_bytes())
                            .next()
                            .filter(|(name, _)| name == "keepalives_count")
                        {
                            (count.parse::<u32>() != Ok(0)).then(|| Cow::Owned(format!("keepalives_retries={value}")))
                        } else {
                            Some(Cow::Borrowed(option))
                        }
                    } else {
                        Some(Cow::Borrowed(option))
                    }
                })
                .collect::<Vec<_>>()
                .join("&");
            normalized = format!("{address}?{options}");
            normalized.as_str()
        } else {
            url
        };
        let mut config: Config = url.parse().map_err(|_| StartError::InvalidWriterUrl)?;
        let endpoints = config.get_hosts().len().max(config.get_hostaddrs().len());
        if endpoints > 1 || config.get_ports().len() > 1 {
            return Err(StartError::MultipleWriterEndpoints);
        }
        if endpoints == 0 {
            return Err(StartError::InvalidWriterUrl);
        }
        if config.get_ssl_negotiation() != SslNegotiation::Postgres {
            return Err(StartError::UnsupportedTlsNegotiation);
        }
        #[cfg(unix)]
        if matches!(config.get_hosts(), [tokio_postgres::config::Host::Unix(_)])
            && config.get_ssl_mode() != SslMode::Disable
        {
            return Err(StartError::UnixSocketRequiresPlaintext);
        }
        if config.get_ssl_mode() != SslMode::Disable {
            config.ssl_mode(SslMode::Require);
        }
        if config.get_target_session_attrs() == TargetSessionAttrs::ReadOnly {
            return Err(StartError::InvalidWriterUrl);
        }
        config.target_session_attrs(TargetSessionAttrs::ReadWrite);
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| StartError::TlsUnavailable)?
            .with_platform_verifier()
            .map_err(|_| StartError::TlsUnavailable)?
            .with_no_client_auth();
        Ok(Self {
            config,
            tls: MakeRustlsConnect::new(tls),
        })
    }

    async fn connect(&self, suffix: &str) -> Result<(Client, Connection), ()> {
        let mut config = self.config.clone();
        let name = format!("{}-{suffix}", config.get_application_name().unwrap_or("vaultwarden"));
        config.application_name(&name);
        timeout(IO_TIMEOUT, config.connect(self.tls.clone())).await.map_err(|_| ())?.map_err(|_| ())
    }
}

async fn listen(writer: &Writer, delivery: &PostgresPublisher, ready: &watch::Sender<bool>, refresh: &Notify) {
    let mut backoff = MIN_BACKOFF;
    let mut resubscribing = false;
    loop {
        if let Ok((client, mut connection)) = writer.connect("bus-listen").await {
            let mut subscribed = None;
            let subscription = async {
                check_writer(&client, false).await?;
                timeout(IO_TIMEOUT, client.batch_execute(LISTEN)).await.map_err(|_| ())?.map_err(|_| ())?;
                check_writer(&client, true).await?;
                subscribed = Some(Instant::now());
                if resubscribing {
                    refresh.notify_one();
                    info!("PostgreSQL notification subscription restored; requested refresh");
                }
                ready.send_replace(true);
                let mut probes = interval(PROBE_INTERVAL);
                probes.set_missed_tick_behavior(MissedTickBehavior::Delay);
                probes.tick().await;
                loop {
                    probes.tick().await;
                    if check_writer(&client, true).await.is_err() {
                        return Err::<(), ()>(());
                    }
                }
            };
            let receive = async {
                while let Some(Ok(message)) = poll_fn(|cx| connection.poll_message(cx)).await {
                    if let AsyncMessage::Notification(notification) = message
                        && notification.channel() == CHANNEL
                        && *ready.borrow()
                    {
                        deliver_received(notification.payload(), delivery, refresh);
                    }
                    tokio::task::consume_budget().await;
                }
            };
            tokio::select! {
                _ = subscription => (),
                () = receive => (),
            }
            if let Some(since) = subscribed {
                ready.send_replace(false);
                warn!("PostgreSQL notification subscription lost");
                if since.elapsed() >= STABLE_SUBSCRIPTION {
                    backoff = MIN_BACKOFF;
                }
                resubscribing = true;
            }
        }
        sleep(backoff).await;
        backoff = next_backoff(backoff);
    }
}

fn next_backoff(backoff: Duration) -> Duration {
    (backoff * 2).min(MAX_BACKOFF)
}

fn deliver_received(payload: &str, delivery: &PostgresPublisher, refresh: &Notify) {
    match WireEnvelope::decode(payload) {
        Some(event) if event.2 != delivery.origin => event.deliver(&delivery.local(), refresh),
        Some(_) => (),
        None => refresh.notify_one(),
    }
}

async fn refresh_local(local: &LocalNotificationBus<'_>, refresh: &Notify) {
    loop {
        refresh.notified().await;
        local.refresh();
        // Keep one pending permit during the cooldown so the last burst still refreshes.
        sleep(GAP_INTERVAL).await;
    }
}

// Keep admission evidence for both sessions here. CFG-05 will also verify the
// deployment identity on each new session before LISTEN or NOTIFY.
async fn check_writer(client: &Client, subscribed: bool) -> Result<(), ()> {
    let row = timeout(IO_TIMEOUT, client.query_one(PROBE, &[&CHANNEL, &subscribed]))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if row.get::<_, bool>(0) {
        Ok(())
    } else {
        Err(())
    }
}

async fn publish(
    writer: &Writer,
    delivery: &PostgresPublisher,
    mut incoming: mpsc::Receiver<String>,
    draining: &Notify,
) {
    let PostgresPublisher {
        origin,
        overflow,
        lost,
        ..
    } = delivery;
    let origin = *origin;
    let mut reported = 0;
    let mut backoff = MIN_BACKOFF;
    let mut had_failure = false;
    let mut next_gap = Instant::now();
    while let Some(first) = next_publication(origin, &mut incoming, overflow, next_gap, draining).await {
        let mut pending = Some(first);
        if let Ok((client, connection)) = writer.connect("bus-publish").await {
            let send = async {
                if check_writer(&client, false).await.is_err() {
                    return;
                }
                while let Some((payload, gap)) = &pending {
                    let sent = timeout(
                        IO_TIMEOUT,
                        client.query_typed_one(PUBLISH, &[(&CHANNEL, Type::TEXT), (&payload.as_str(), Type::TEXT)]),
                    )
                    .await;
                    if !matches!(sent, Ok(Ok(_))) {
                        return;
                    }
                    if *gap {
                        next_gap = Instant::now() + GAP_INTERVAL;
                        // Once per gap, which are at least GAP_INTERVAL apart, so a busy replica can't flood its log
                        let total = lost.load(Ordering::Relaxed);
                        if total > reported {
                            warn!(
                                "PostgreSQL notification hints not confirmed: {}, {total} since startup; broadcast refresh",
                                total - reported
                            );
                            reported = total;
                        }
                        if had_failure {
                            info!("PostgreSQL notification publishing restored; broadcast refresh");
                            had_failure = false;
                        }
                    }
                    backoff = MIN_BACKOFF;
                    pending = None;
                    pending = next_publication(origin, &mut incoming, overflow, next_gap, draining).await;
                }
            };
            tokio::select! {
                () = send => (),
                _ = connection => (),
            }
        }
        let Some((_, gap)) = pending else {
            // An idle session can expire with no missing hint. The next event opens a fresh session.
            continue;
        };
        if !gap {
            lost.fetch_add(1, Ordering::Relaxed);
        }
        if !had_failure {
            warn!("PostgreSQL notification publication failed; refresh pending");
            had_failure = true;
        }
        // A timed-out NOTIFY may already have committed. Retry only a coalesced gap signal.
        overflow.notify_one();
        sleep(backoff).await;
        backoff = next_backoff(backoff);
    }
}

async fn next_publication(
    origin: Uuid,
    incoming: &mut mpsc::Receiver<String>,
    overflow: &Notify,
    next_gap: Instant,
    draining: &Notify,
) -> Option<(String, bool)> {
    loop {
        let open = !incoming.is_closed();
        let gap = async {
            if open && next_gap > Instant::now() {
                sleep_until(next_gap).await;
            }
            overflow.notified().await;
        };
        tokio::select! {
            biased;
            () = draining.notified() => incoming.close(),
            () = gap => return Some((WireEnvelope::gap(origin), true)),
            payload = incoming.recv() => return payload.map(|payload| (payload, false)),
        }
    }
}

#[cfg(test)]
pub(super) use tests::lab_bus;
