# BUS-03 · PostgreSQL notification transport

[Provider rules](FND-05-provider-rules.md) · [Producer and local delivery contract](BUS-02-notification-bus.md) · [Operation matrix](AVL-01-operation-matrix.md)

## Activation and connection budget

`PostgresNotificationBus` implements `NotificationBus` and declares `Broadcast`. It takes the verified application writer URI and the two local WebSocket registries. The transport opens one independent listener session per replica before it returns ready. A separate, lazy publisher uses at most one session per replica. Budget for both sessions in addition to the request pool, migrations and overlap during replacement. Neither transport session takes a request pool slot.

FND-05 assigns the `VW_PROVIDER_BUS=postgresql` selector, its bootstrap checks and process wiring to CFG-05. This package leaves the standalone guard in force, including on PostgreSQL builds. Only the direct contract tests and the test binary's fault lab entry point activate the adapter. Standalone uses the existing local bus with the same routes, frames, queues and push calls. CFG-05 must require the same `ENABLE_WEBSOCKET` setting on all replicas and use the already verified writer binding. A WebSocket-disabled origin generates no PostgreSQL hint, even if a peer has WebSockets enabled. Its eligible push still runs.

Use a dedicated Vaultwarden database and application role, with CONNECT restricted to trusted roles, and the same direct writer endpoint as the request pool. Session affinity is required for the entire connection. PgBouncer transaction and statement pooling are unsupported. Anyone with a database role that can NOTIFY on the channel can forge logout hints and fleet-wide refreshes. A forged event grants no data or credential access. Acting on an anonymous approval frame still requires the independent access code.

Both sessions verify `pg_is_in_recovery()` and `transaction_read_only` before use. The listener also verifies `pg_listening_channels()` after LISTEN and every 5 seconds. A different backend can expose lost session affinity. An old primary that still answers as writable can pass the probe. DB-07 owns fencing and failover qualification.

DB-02 asked BUS-03 to use `bootstrap::connect` and `verify_deployment`. The bootstrap connector runs Diesel/libpq blocking I/O. The transport uses a cancellable async connection to bound setup, probes and publication, even when PostgreSQL stops responding. DB-03 still owns the provisional identity format. CFG-05 owns checking identity beside the shared `check_writer` probe on **every listener and publisher connection and reconnection** before LISTEN or NOTIFY. A reconnect to a different deployment's writable database currently passes the role probe.

### Writer URI compatibility

CFG-05 must validate the proposed binding against this matrix before activating the adapter. The adapter accepts a single writer endpoint and puts a two-second deadline around its entire connection attempt. Use a writer-aware endpoint for failover. Explicitly rejecting a host list avoids a two-second deadline silently preventing all but its first host from being tried. TLS uses the platform trust store and verifies the host name.

| URI or environment setting | Transport behavior |
| --- | --- |
| Omitted `sslmode` or `sslmode=prefer` with a non-TLS server | Requires TLS and refuses the connection. |
| `sslmode=require` with a private CA | Requires the CA in platform trust and the certificate name to match. `sslmode=verify-full` uses the same connector. |
| `sslmode=disable` | Explicit plaintext, used for the isolated lab. |
| `sslmode=allow` or `sslmode=verify-ca` | Rejected in URI validation. |
| `sslrootcert` | Rejected in URI validation. CFG-05 needs a ruling on loading a dedicated CA bundle. |
| `sslcert` or `sslkey` | Rejected in URI validation. CFG-05 needs a ruling on client-certificate authentication. |
| `ssl_min_protocol_version` | Rejected in URI validation. Rustls sets its safe protocol defaults. |
| `sslnegotiation=direct` | Rejected in URI validation. Standard PostgreSQL TLS negotiation is supported. |
| `target_session_attrs=primary` or `prefer-standby` | Rejected. The adapter enforces a writable session. |
| `service` or `passfile` | Rejected in URI validation. |
| `PGPASSFILE` | No password-file lookup. Authentication fails when the server requires a password and the URI supplies none. |
| `gssencmode`, `client_encoding`, `keepalives_count`, `fallback_application_name` | Rejected in URI validation. |
| Explicit Unix socket | Requires `sslmode=disable`. |
| Multiple hosts, host addresses or ports | Rejected in URI validation. |

Diesel 2.4 exposes `PgConnection::notifications_iter`, but its connection setup, subscription queries, probes and NOTIFY execute synchronously. Server-side statement deadlines do not bound waits for a paused or partitioned server. The optional `tokio-postgres` and `tokio-postgres-rustls` dependencies make all those waits cancellable. `rustls-platform-verifier`, already in the lockfile through HTTP, supplies certificate validation. The new dependencies are limited to the PostgreSQL feature. `Cargo.toml` and `Cargo.lock` change in this REL-01 provider package. Diesel continues to handle application data. The transport presents no driver types to the trait, publishers or events.

## Version 1 on the wire

The database-scoped channel is `vaultwarden_bus`. Its payload is ASCII JSON `[version, event UUID, origin UUID, event]`. The event UUID is generated for every publication, so PostgreSQL's same-transaction coalescing cannot merge distinct publications with matching content. Receivers preserve the event and origin IDs. The numeric update and reason values match the client protocol.

| Tag | Data in `d` |
| --- | --- |
| `u` | Recipient user UUIDs, update type, optional acting device UUID, typed payload |
| `a` | User UUID and anonymous approval request UUID |
| `r` | No fields. Refresh the authenticated vaults on the receiving replica. |
| `g` | No fields. Signal that an approval or other hint may have been missed, and refresh authenticated vaults. |

The authenticated payload has its own `k` and `d`. `u` carries user UUID, timestamp and optional reason. `i` carries item UUID, user UUID and revision timestamp. `c` carries cipher UUID, optional user and organization UUIDs, optional collection UUIDs and revision timestamp. `a` carries the user and request UUIDs. No free-form string fields are carried. The request UUID is server generated and selects an anonymous subscription. Reading the response also requires the separate access code and client context. The code, authentication and push credentials, names, addresses, vault data and URLs stay off the bus. Typed encoding validates IDs before sending. An opaque legacy device or other identifier that cannot be represented safely produces a refresh signal. Local origin delivery still uses the original actor and frame. UUID device IDs retain their original spelling for client actor filtering.

The cap is **strictly less than 8,000 encoded bytes**. The adapter bounds recipient and collection vectors before encoding and then checks the complete encoded byte length. It sends a versioned refresh with the original event and origin UUIDs when the exact hint does not fit. A refresh contains under 100 bytes and no account, item or organization identifiers. Every locally connected authenticated account gets a `SyncVault` frame for its own user ID, including all intended recipients, since the rejected list need not fit. This can trigger extra authoritative syncs and reveals no recipients or mutation details. An unrepresentable approval emits a full gap. Both gap kinds preserve pending anonymous sockets so later approvals can still arrive.

## Commit, failure and recovery

The producer contract requires publication after the write commits. The provider offers each hint to a 64-entry queue with `try_reserve` and sends local frames through the existing registry. The worker executes parameterized `pg_notify` in a separate autocommit statement. A transport failure can lose a committed hint without failing the durable write. The adapter trusts the caller to observe the commit boundary.

Some legacy routes publish even when persistence fails, or publish before attempting the write. These are pre-existing caller defects, now visible on every replica when the provider is enabled. [BUS-04](BUS-04-forward-committed-events.md#producers) audited the callers and fixed those below.

| Behavior before BUS-04 | Source |
| --- | --- |
| Can publish after an unsuccessful save | [Password change](../../src/api/core/accounts.rs), [security-stamp reset](../../src/api/core/accounts.rs), [email change](../../src/api/core/accounts.rs), [admin user disable](../../src/api/admin.rs), [organization key refresh](../../src/api/core/organizations.rs) |
| Publishes before the write | [Admin user operation](../../src/api/admin.rs), [organization membership operation](../../src/api/core/organizations.rs) |

Each connect or transport SQL step has a two-second client deadline. The producer path does not wait for the network or queue capacity. A full outbound queue or failed in-flight publication requests a coalesced gap. An idle publisher disconnect simply drops the connection. The next event opens a new one. A timed-out NOTIFY may already have committed, so the worker retries a gap signal instead of the individual event. Publisher gap broadcasts run at most once per second under load. Each receiver coalesces all refresh sources to one refresh per second, with one trailing refresh for any requests during the cooldown.

Reconnect uses exponential backoff from 100 ms to two seconds. The listener resets the delay after a subscription survives two probe intervals. The publisher resets after a successful NOTIFY. Graceful shutdown closes publication admission and gives queued hints and pending gaps up to one second to drain, then drops both sessions. A stalled writer can still prevent a final gap. Debug and trace output from the driver's query target is capped so bound payloads stay out of process logs.

The listener delivers remote hints through the same SignalR encoder and 100-message per-socket queues as the local bus. A full socket queue evicts that socket through the existing path. The origin's local dispatch is independent of PostgreSQL and its listener ignores notifications bearing its process UUID. Remote listeners do not republish or push. Mobile push runs once on the eligible origin path, including logout on account deletion. Duplicate or reordered remote hints remain acceptable and an event ID does not imply a replay ledger.

| Condition | Transport behavior | Contract |
| --- | --- | --- |
| No subscription at startup | Fail readiness within 6 seconds. An unselected provider opens no sessions. | FND-05 startup step 5, BUS-02 readiness |
| Committed write, NOTIFY deadline, error or full queue | Continue the HTTP result, origin socket delivery and eligible push. Publish a gap when able. | AVL-01 `EDIT.D`, `LOCAL.D`, `PUSH.D`, `BUS.D`. FND-01 bus-only rows. |
| Durable transaction rolls back | The post-commit producer does not call publish. | AVL-01 write policy, FND-01 WS contract |
| Listener loss or failed probe | Close the failed session, resubscribe with bounded backoff, then request a coalesced refresh for authenticated sockets. Pending anonymous sockets stay open. A lost hint has no replay. | AVL-01 B evidence, FND-01 degraded WS, FND-02 N2 and N4 |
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
| BUS-05 subscription and pending-approval recovery | Keep anonymous sockets for future approvals. BUS-05 owns rechecking pending approvals from SQL, refresh jitter and N1/N2/N4 convergence evidence with NET-03/LAB-01. V1 carries no sequence number, so events lost on origin crash are generally undetectable. |
| DB-02 bootstrap and writer binding | Transfer deployment identity validation on every connection and reconnection to CFG-05, using the identity contract settled in DB-03. |
| OBS transport costs | Each publication binds typed parameters in one round trip. PostgreSQL still parses the statement on each send. OBS can measure that cost and evaluate statement reuse. |
| CFG-05 activation | Validate the URI and coverage above, require uniform `ENABLE_WEBSOCKET`, and verify deployment identity before transport use. |

## Reproduce

The regular unit suite checks wire shape, vocabulary, UUID validation, version and byte boundaries, saturation, and echo suppression. The FND-04 CI job additionally launches the ignored PostgreSQL contract with a real writer, runs two lab replicas with normal HTTP and WebSocket routes, and uses the existing FND-04 ledger to reconcile durable results. The production standalone baseline keeps its existing runner.

```sh
cargo test --locked --features sqlite,mysql,postgresql
VW_BASELINE_TEST_BIN=/absolute/path/to/vaultwarden-test-binary \
  node --test tools/fault-environment/bus-03.test.mjs
```

Build the test binary with `cargo test --locked --features postgresql --bin vaultwarden --no-run`. Run the fault file as in [FND-04](FND-04-fault-environment.md) with Node 24 and a supported container runtime. Use Linux for the HTTPS push checks, which use process-local certificate trust. The slow publication drill delays the NOTIFY statement and leaves the writer and request pool available. It verifies the HTTP acknowledgement and peer-authoritative read within those conditions, then checks a remote gap. A separate drill pauses PostgreSQL and checks that the listener detects the missing probe, the origin exits within its shutdown bound, and the peer refreshes after recovery. General writer downtime and service-objective qualification remain separate drills.
