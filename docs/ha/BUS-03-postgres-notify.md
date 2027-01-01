# BUS-03 · PostgreSQL notification transport

[Provider rules](FND-05-provider-rules.md) · [Producer and local delivery contract](BUS-02-notification-bus.md) · [Operation matrix](AVL-01-operation-matrix.md)

## Activation and connection budget

`PostgresNotificationBus` implements `NotificationBus` and declares `Broadcast`. It takes the verified application writer URI and the two local WebSocket registries. The transport opens one independent listener session per replica before it returns ready. A separate, lazy publisher uses at most one session per replica. Budget for both sessions in addition to the request pool, migrations and overlap during replacement. Neither transport session takes a request pool slot.

FND-05 assigns the `VW_PROVIDER_BUS=postgresql` selector, its bootstrap checks and process wiring to CFG-05. This package leaves the standalone guard in force, including on PostgreSQL builds. Only the direct contract tests and the test binary's fault lab entry point activate the adapter. Standalone uses the existing local bus with the same routes, frames, queues and push calls. CFG-05 must require the same `ENABLE_WEBSOCKET` setting on all replicas and use the already verified writer binding. A WebSocket-disabled origin generates no PostgreSQL hint, even if a peer has WebSockets enabled. Its eligible push still runs.

Use the same PostgreSQL database as the request pool and a direct writer endpoint for the bus. Session affinity for the entire connection is required. Do not send these connections through PgBouncer in transaction or statement pooling mode. The adapter checks read/write status on each new connection and probes `pg_is_in_recovery()`, `transaction_read_only` and `pg_listening_channels()` after LISTEN and every 5 seconds thereafter. A probe on a different backend can detect loss of session affinity. A successful probe can also land on the original backend, so it cannot certify proxy mode or writer identity. Verify those properties independently. The subscription lives on the connection and is removed when it closes.

The transport uses the same writer URI with the async client's PostgreSQL URI options. It requires hostname-verified TLS through platform trust unless the URI explicitly sets `sslmode=disable`, as the isolated loopback lab does. `sslmode=verify-full` is accepted and uses the same verified connector. Driver-specific libpq options such as `sslrootcert`, `sslcert`, `sslkey`, password-file discovery and `service` are outside this adapter's connection interface. CFG-05 owns the supported connection matrix, credential resolution and tying the bus endpoint to the trusted deployment. Require a compatible binding before serving. PostgreSQL sends notifications to any listener connected to that database, so restrict database CONNECT to trusted roles and treat them as trusted hint producers. An incoming notification authorizes no database access.

Diesel 2.4 exposes `PgConnection::notifications_iter`, but its connection setup, subscription queries, probes and NOTIFY execute synchronously. Server-side statement deadlines do not bound waits for a paused or partitioned server. The optional `tokio-postgres` and `tokio-postgres-rustls` dependencies make all those waits cancellable. `rustls-platform-verifier`, already in the lockfile through HTTP, supplies certificate validation. The new dependencies are limited to the PostgreSQL feature. `Cargo.toml` and `Cargo.lock` change in this REL-01 provider package. Diesel continues to handle application data. The transport presents no driver types to the trait, publishers or events.

## Version 1 on the wire

The database-scoped channel is `vaultwarden_bus`. Its payload is ASCII JSON `[version, event UUID, origin UUID, event]`. The event UUID is generated for every publication, so PostgreSQL's same-transaction coalescing cannot merge distinct publications with matching content. Receivers preserve the event and origin IDs. The numeric update and reason values match the client protocol.

| Tag | Data in `d` |
| --- | --- |
| `u` | Recipient user UUIDs, update type, optional acting device UUID, typed payload |
| `a` | User UUID and anonymous approval request UUID |
| `r` | No fields. Refresh the authenticated vaults on the receiving replica. |
| `g` | No fields. Refresh authenticated vaults and end anonymous subscriptions so their clients can reconcile separately. |

The authenticated payload has its own `k` and `d`. `u` carries user UUID, timestamp and optional reason. `i` carries item UUID, user UUID and revision timestamp. `c` carries cipher UUID, optional user and organization UUIDs, optional collection UUIDs and revision timestamp. `a` carries the user and request UUIDs. No free-form string fields are carried. The request UUID is server generated and selects an anonymous subscription. Reading the response also requires the separate access code and client context. The code, authentication and push credentials, names, addresses, vault data and URLs stay off the bus. Typed encoding validates IDs before sending. An opaque legacy device or other identifier that cannot be represented safely produces a refresh signal. Local origin delivery still uses the original actor and frame. UUID device IDs retain their original spelling for client actor filtering.

The cap is **strictly less than 8,000 encoded bytes**. The adapter bounds recipient and collection vectors before encoding and then checks the complete encoded byte length. It sends a versioned refresh with the original event and origin UUIDs when the exact hint does not fit. A refresh contains under 100 bytes and no account, item or organization identifiers. Every locally connected authenticated account gets a `SyncVault` frame for its own user ID, including all intended recipients, since the rejected list need not fit. This can trigger extra authoritative syncs and reveals no recipients or mutation details. Use a full gap for an unrepresentable approval event. A normal oversize vault event does not close unrelated pending approval sockets.

## Commit, failure and recovery

The producer contract requires publication after the write commits. Existing routes make the notification call after their save or transaction returns. The provider offers the remote hint to a 64-entry queue with `try_reserve` and sends the local frames synchronously through the existing registry. A worker executes parameterized `pg_notify` on its separate connection as an autocommit statement. Putting NOTIFY in the application transaction would make a bus or PostgreSQL notification-queue failure abort the durable write. Separating the two permits a crash or publication failure after commit to lose a hint. A rollback never authorizes a hint. BUS-04 owns the full commit and revision audit across all writers.

Each connect or transport SQL step has a 2-second client deadline. There is no network wait, queue-capacity wait, retry or response error on the producer path. Full queues and ambiguous publication failures signal a coalesced gap. The publisher sends at most one such gap per second so sustained overload can still drain ordinary hints. A timed-out publication may already have reached PostgreSQL, so retry the gap signal instead of the individual event. The worker reconnects with 100 ms exponential backoff capped at 2 seconds. A successful notification resets that backoff. Shutdown aborts and joins the transport task, dropping both sessions, even if a PostgreSQL backend is stalled. Queued hints can be lost when the process exits.

The listener delivers remote hints through the same SignalR encoder and 100-message per-socket queues as the local bus. A full socket queue evicts that socket through the existing path. The origin's local dispatch is independent of PostgreSQL and its listener ignores notifications bearing its process UUID. Remote listeners do not republish or push. Mobile push runs once on the eligible origin path, including logout on account deletion. Duplicate or reordered remote hints remain acceptable and an event ID does not imply a replay ledger.

| Condition | Transport behavior | Contract |
| --- | --- | --- |
| No subscription at startup | Fail readiness within 6 seconds. An unselected provider opens no sessions. | FND-05 startup step 5, BUS-02 readiness |
| Committed write, NOTIFY deadline, error or full queue | Continue the HTTP result, origin socket delivery and eligible push. Publish a gap when able. | AVL-01 `EDIT.D`, `LOCAL.D`, `PUSH.D`, `BUS.D`. FND-01 bus-only rows. |
| Durable transaction rolls back | The post-commit producer does not call publish. | AVL-01 write policy, FND-01 WS contract |
| Listener loss or failed probe | Close the failed session, resubscribe with bounded backoff, then refresh local authenticated sockets and disconnect anonymous subscriptions. A lost hint has no replay. | AVL-01 B evidence, FND-01 degraded WS, FND-02 N2 and N4 |
| Malformed or unsupported envelope | Reject the event and signal the same local gap. | FND-05 version negotiation, BUS-02 gap |
| PostgreSQL writer or required durability lost | The bus degrades. SQL and the availability policy still decide whether a write is safe. Bus isolation cannot make a stopped writer commit. | FND-01 writer and blocked-commit rows, AVL-01 W evidence |

## Handoff

| BUS-02 item | Disposition |
| --- | --- |
| Decode constructor and borrowed publish lifetime | `NotificationEnvelope::received` preserves IDs. The bounded wire representation is owned before leaving `publish`. |
| `ENABLE_WEBSOCKET` visibility | Publication stays behind the existing gate. CFG-05 owns fleet consistency and activation. |
| Oversized recipient lists | The fleet-wide vault refresh is safe without recipient metadata. Unit tests cover both recipient and collection overflow and their combined encoded size. |
| Anonymous request UUID versus tokens | V1 sends the identifier required for the legacy frame. The independent access code and all bearer credentials remain outside the event. The authenticated and anonymous frames keep their existing targeting. |
| Signal transport loss without a publish result | Queue and publish failures emit a gap and session failures produce safe, payload-free loss and recovery logs. OBS-02 owns exported health and counts, correlated with the timings in OBS-01. |
| Bus selection and temporary `INSTANCE_ID` lint exemption | Removed the exemption. The FND-05 guard and CFG-05 runtime ownership stay in place. The lab uses a direct constructor in an ignored test entry point. |
| BUS-04 post-commit forwarding, origin echo and duplicates | The adapter is best-effort and ignores its own origin. The real rollback drill covers the shared-cipher commit boundary. BUS-04 owns all-writer post-commit and actor filtering qualification, DB-04 revision ordering, and any additional duplicate policy. |
| BUS-05 subscription and pending-approval recovery | The adapter resubscribes and signals missed hints. Closing the anonymous stream does not establish successful client recovery. BUS-05 owns writer failover, pending-approval polling or restart in pinned clients, and N1/N2/N4 convergence evidence with NET-03/LAB-01. |

## Reproduce

The regular unit suite checks wire shape, vocabulary, UUID validation, version and byte boundaries, saturation, and echo suppression. The FND-04 CI job additionally launches the ignored PostgreSQL contract with a real writer, runs two lab replicas with normal HTTP and WebSocket routes, and uses the existing FND-04 ledger to reconcile durable results. The production standalone baseline keeps its existing runner.

```sh
cargo test --locked --features sqlite,mysql,postgresql
VW_BASELINE_TEST_BIN=/absolute/path/to/vaultwarden-test-binary \
  node --test tools/fault-environment/bus-03.test.mjs
```

Build the test binary with `cargo test --locked --features postgresql --bin vaultwarden --no-run`. Run the fault file on Linux with Node 24, OpenSSL and Docker Compose as in [FND-04](FND-04-fault-environment.md), so the push stub's certificate is trusted just by the test processes. The slow publication drill stalls the actual NOTIFY backend session and leaves the writer and request pool available. It verifies the HTTP acknowledgement and peer-authoritative read within those conditions, then checks a remote gap. A separate drill stops the listener backend and checks that shutdown still releases the session. General writer downtime and service-objective qualification remain separate drills.
