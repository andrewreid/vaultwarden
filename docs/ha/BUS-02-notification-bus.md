# BUS-02 Notification bus and local delivery

[BUS-02 acceptance criteria](https://github.com/andrewreid/vaultwarden/wiki/HA-Notifications#bus-02-define-notificationbus-and-preserve-local-delivery) · [Provider rules](FND-05-provider-rules.md) · [Standalone behavior](BUS-01-notification-behavior.md)

## Contract

```rust
pub(crate) trait NotificationBus {
    fn capabilities(&self) -> &'static [crate::provider::Capability];
    fn publish(&self, envelope: NotificationEnvelope<'_>);
}
```

`LocalNotificationBus` is the sole implementation and declares `&[]`. Publication is synchronous and best effort. It returns after trying to enqueue local updates, without waiting for queue capacity or delivery. The internal version-1 envelope carries a fresh event UUID, the process `INSTANCE_ID` and a typed event. Authenticated events carry the update type, a typed payload, the resolved user IDs and optional acting device. Anonymous approval carries the user ID and request ID. Organization IDs and collection IDs describe the payload. The existing recipient resolution still determines which user IDs receive it, at the same point in each handler.

| Subscription lifecycle | Contract and local behavior |
|---|---|
| Independent subscription | Each subscribed process receives its own stream of hints. Delivery permits duplicates, loss and reordering. Subscribers never republish hints or send push. Standalone dispatches inline to this process. Each matching local socket has its own queue and receives the same frame, including the acting device. |
| Readiness | Establish provider readiness before admitting traffic. A provider is ready once its independent subscription can receive hints. Local delivery is ready when Rocket serves the hubs with their existing registries. |
| Gap | Reject unsupported envelope versions before delivery and signal a gap. A known discontinuity requires refresh from authoritative state and a separate check of pending approvals. In standalone, an evicted socket disconnects and the client recovers through its existing reconnect flow. A transport gap signal applies to the independent provider stream. |
| Shutdown | Stop a subscription, release its resources and finish without waiting on readers. Standalone uses Rocket's existing connection shutdown and socket guards. |

The two methods above are the producer interface. BUS-03 will bind the subscription lifecycle to the external listener. SignalR framing, queue eviction, keep-alives, handshake and capacity belong to local WebSocket delivery. Mobile push still runs on the producer path, including account deletion via `push_logout_to_relay`. Switching off WebSockets continues to leave push enabled when configured.

## Extraction and evidence

| Before at `1b54d2de` | After |
|---|---|
| `notifications.rs:271` and `notifications.rs:632`, SignalR encoders | [`local.rs:105`](../../src/api/notifications/local.rs#L105) and [`local.rs:170`](../../src/api/notifications/local.rs#L170) |
| `notifications.rs:339`, `:359` and `:606`, queue fan-out and eviction | [`local.rs:209`](../../src/api/notifications/local.rs#L209) |
| `notifications.rs:741`, upstream stalled-queue test | [`local.rs:262`](../../src/api/notifications/local.rs#L262), with its imports adjusted |
| `notifications.rs:373` and `:619`, producer helpers | [`notifications.rs:370`](../../src/api/notifications.rs#L370) and [`notifications.rs:623`](../../src/api/notifications.rs#L623) publish typed events at the previous dispatch points |

| Preserved behavior | Test |
|---|---|
| All 16 update types, framing, timestamps, nulls, actor context and logout order | `bus-01.test.mjs`, FND-03 `notifications.test.mjs` and `local_bus_delivers_each_event_to_matching_sockets`. The unit fixture fixes UUID and timestamp bodies in 23 previously captured BUS-01 frames and compares all bytes. |
| Personal and organization recipient isolation, collection access, acting device delivery and anonymous approval once per matching socket | `bus-01.test.mjs` and the local bus frame test. The common publish contract checks observed frames for each recipient and accepts loss, duplication and reordering. It rejects wrong-recipient and corrupt frames. The black-box fixture also covers denied requests, query-name compatibility and approval lookup. |
| Handshake, SignalR echo, 15 s pings and 30 s receive timeout | `bus-01.test.mjs`, `bus-01-slow.test.mjs` and the NET-01 probes. |
| Non-blocking dispatch and eviction, 25 anonymous slots per address, 429 and slot reuse | `bus-01-local.test.mjs`, the upstream stalled-queue test and `full_local_queues_are_evicted_without_blocking_publisher`. |
| Original log target for authenticated eviction, anonymous eviction and closed-channel errors | `bus-01-local.test.mjs` and `anonymous_eviction_and_closed_channel_keep_the_original_log_target`. |
| 30 s blocked write timeout and original warning target | `bus-02.test.mjs` with `VW_BASELINE_BUS_SLOW=1`. |
| Push bodies, 31 submissions across the two processes, zero organization-cipher pushes, origin ownership and deletion logout | BUS-01 relay scenario and BUS-02's disabled-WebSocket run of the same scenario against the same relay snapshot. Both disabled hubs return 404. |

## Follow-up work

- BUS-03 needs a decode constructor that preserves the published event ID and origin. `NotificationEnvelope::new` mints a fresh event ID and sets the origin to this process. The envelope borrows its payload and recipient data, so a transport adapter must encode it before `publish` returns.
- BUS-03 and CFG-05 must move the `ENABLE_WEBSOCKET` gate below the bus or require a uniform setting. Today, an origin with WebSockets disabled skips publication, including events peers with WebSockets enabled would otherwise receive.
- BUS-03 must cover recipient fan-out in the compact fallback. At roughly 200 UUIDs, the recipient list approaches the PostgreSQL `NOTIFY` payload limit of 8 KB.
- BUS-03 must reconcile the prohibition on raw tokens with anonymous delivery. The request ID is both envelope content and the anonymous hub subscription key.
- BUS-03 and OBS must surface transport failures as a gap or provider health signal. `publish` has no result channel.
- CFG-05 needs a selection point for the bus. Both socket registries currently construct the local implementation inside their publish helpers. A later provider owner should also remove the temporary `allow(dead_code)` on `INSTANCE_ID` in `src/provider.rs`.
- BUS-04 owns post-commit forwarding, origin echo suppression and transport duplicate handling. BUS-05 owns subscription recovery, refresh after a gap and pending-approval recovery.
