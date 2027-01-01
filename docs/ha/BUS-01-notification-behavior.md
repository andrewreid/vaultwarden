# BUS-01 Notification behavior

The standing baseline is the real Vaultwarden binary at `42fab506` (FND-03). The fixtures use synthetic accounts and exercise the public API, both WebSocket hubs and a loopback push identity and relay. The server code is untouched. [BUS-01 campaign package](https://github.com/andrewreid/vaultwarden/wiki/HA-Notifications#bus-01-capture-notification-behavior) · [FND-03 baseline](FND-03-standalone-baseline.md)

## Run

```sh
tools/standalone-baseline/run.sh sqlite --test-name-pattern=BUS-01
VW_BASELINE_BUS_SLOW=1 tools/standalone-baseline/run.sh sqlite --test-name-pattern=BUS-01
VW_BASELINE_URL=https://vault-test.example tools/standalone-baseline/run.sh sqlite --test-name-pattern=BUS-01
```

The same commands accept `VW_BASELINE_BIN` and the other FND-03 database arguments. External mode requires a disposable server configured for the FND-03 client fixtures, including signups and enabled notification hubs. It runs the wire and recipient scenario and can opt into the silent-socket check. The push scenario starts two local processes on a common database and skips external mode. It uses OpenSSL to create a one-day loopback certificate and Linux's process-local `SSL_CERT_FILE` trust. The fixture leaves the host trust store alone. Run it in Linux on hosts where the application uses a system trust store.

## Event inventory

Numbers and payloads come from [the notification encoders](../../src/api/notifications.rs) and [push submitters](../../src/api/push.rs). A personal event uses the owner's user ID. An organization cipher uses the organization ID with a null user ID. Each row has at least one black-box WebSocket example.

| Type | Current producers | Recorded actions and push |
|---|---|---|
| 0 `SyncCipherUpdate` | Cipher edits, shares, collection updates, attachment reserve/delete, single move/trash/restore/archive/unarchive | Personal edit, trash and restore push once each. Organization edit reaches both accounts and submits no push. |
| 1 `SyncCipherCreate` | New personal and organization ciphers, share-on-create | Personal creation pushes once. Organization creation submits zero pushes with one or several eligible recipients. The create frame carries the collection IDs. |
| 2 `SyncLoginDelete` | Permanent single cipher delete | Personal delete pushes once. Organization delete submits zero pushes. |
| 3 `SyncFolderDelete` | Folder delete | One push. The frame uses the folder's last revision. |
| 4 `SyncCiphers` | Bulk share, move, delete/restore and archive/unarchive | Bulk archive produces one account-level refresh and one push. |
| 5 `SyncVault` | Personal import and personal/organization purge | Personal import produces one account-level refresh and one push. |
| 6 `SyncOrgKeys` | Membership confirmation/removal and reset-password enrollment | Confirmation produces one user-level refresh and one push for the confirmed member. |
| 7 `SyncFolderCreate` | Folder create | One push on an eligible account. The outsider's barrier has no push. |
| 8 `SyncFolderUpdate` | Folder edit | One push. |
| 10 `SyncSettings` | Equivalent domains and KDF change | One push per settings refresh. |
| 11 `LogOut` | Password/KDF/key rotation, security stamp, email change, account deletion, organization reset and admin actions | Actor-scoped password change, KDF change (`Reason: 0`), v1-to-v2 upgrade (`Reason: 1`) and all-session revocation. The upgrade account has no registered mobile device. Other sampled logouts each push once. |
| 12 `SyncSendCreate` | Text Send creation and file Send upload completion | Text Send creation pushes once. |
| 13 `SyncSendUpdate` | Send edits, authentication removal and Send access | Text Send edit and anonymous access each push once. |
| 14 `SyncSendDelete` | Send deletion and mismatched file upload cleanup | Text Send deletion pushes once. |
| 15 `AuthRequest` | Device approval request | One push per request to the account. |
| 16 `AuthRequestResponse` | Approved device request | One push per approval. Authenticated and anonymous deliveries have different envelopes. |

Type 9 is commented out and uses type 2 for permanent deletion. Types 17–22 are unsupported. `None` (100) is a caller sentinel that suppresses notifications for operations such as the individual writes in a bulk import.

## Compatibility for BUS-02 through BUS-05

- Ordinary updates are binary WebSocket messages containing a SignalR variable-length size and a MessagePack invocation. The snapshot preserves the length prefix, field order, type tags, extension markers and constant values. The variable UUID and timestamp bodies have named placeholders. Test comparisons tie key IDs to actual API responses, check live timestamps and compare precise HTTP revision dates where available. Bytes are equal across recipients of one invocation.
- The authenticated hub delivers to all local sockets for the target user ID, including the actor. The snapshot records the recipient list and the subset a client would keep after comparing its device ID to `ContextId`. Cipher and folder mutations, device requests/responses and tracked-actor logout include the actor UUID. Sends, account refreshes and all-session logout have null `ContextId`. Sender filtering belongs to the client for these WebSocket events.
- An organization cipher reaches the owner and a confirmed user with collection access. The latter receives identical bytes on web and mobile. User-scoped events stay with their own account. Organization cipher creates carry collection IDs and a fresh timestamp. Ordinary edits and deletes use the cipher revision, with null collection IDs. Type 6 uses the user's ID and date even though an organization operation caused it.
- The anonymous hub uses the request ID as the subscription key. Two concurrent subscribers for one ID each get the approval once in the captured sequence. A subscriber for a second pending request sees its own response when it is approved. The anonymous target really is `AuthRequestResponseRecieved`, with an outer `UserId` and no `ContextId`. The approved state is recoverable via the request ID and access code after delivery.
- The local streams preserve the order of the sequential fixture actions. Folder barriers on each account expose unexpected fan-out and duplicate frames earlier in the stream. A KDF change emits logout before settings. The push calls that run in spawned tasks can arrive in another order. The relay fixture checks their multiset and count.
- Push submits one account-level envelope even when two devices have registered. A web actor has a device identifier and a generated push UUID despite having no push registration. An organization keys refresh uses the confirming device's push ID even though the payload is for the confirmed member. Anonymous Send access submits the nil UUID as both actor fields. Ordinary logout omits `Reason` from MessagePack and includes a null `reason` in push JSON. The relay counts submissions. Device receipt and relay-side filtering are outside the fixture.
- In the two-process scenario, the peer can read the origin's committed folder through the shared SQL database. Its local socket next receives its own marker. The same relay records one submission on each process's own route for its own write. This establishes a standalone control for BUS-04, where peer WebSocket delivery should change and push ownership should stay at the committing origin.
- The ping bytes `02 91 06` are carried by a WebSocket control Ping. Both hubs send one at startup and at 15-second intervals. A silent client that sends a handshake and never answers a Ping is disconnected without a WebSocket Close frame, within the 30–45 second target in FND-02. The slow fixture allows a small scheduling tolerance. The existing Rust test fills a local send queue and proves a healthy sender still receives the update when the full one is dropped.

The source also has publish-before-success cases. Password change and security-stamp routes can call logout before returning the saved operation's result. Organization confirmation can send type 6 even if saving the membership or creating its collection failed. These are source findings. BUS-04 needs a separate failure-injection case to establish the rollback contract. [Account writers](../../src/api/core/accounts.rs) · [Organization writers](../../src/api/core/organizations.rs)

## Acceptance evidence

| Criterion | Fixture |
|---|---|
| Exact envelopes, handshakes and emitted update types | [Wire snapshot](../../tools/standalone-baseline/expected/bus-01.wire.json) |
| Device exclusions, account/organization recipient isolation and anonymous request IDs | [Recipient assertions](../../tools/standalone-baseline/bus-01.test.mjs) and the two recipient lists on each wire entry |
| Stalled and silent connections | [Existing full queue unit test](../../src/api/notifications.rs#L741) and [silent socket snapshot](../../tools/standalone-baseline/expected/bus-01.silent.json) |
| Push counts and origin ownership | [Relay snapshot](../../tools/standalone-baseline/expected/bus-01.push.json) and [loopback stub](../../tools/standalone-baseline/bus-01-relay.mjs) |

The suite samples producers for each emitted type. It does not cover every API route, forced partial write, OS-level write timeout under a backpressure flood, real mobile clients, push registration deletion, peer forwarding, failover, broker deduplication or replay. Server-side queue eviction is exercised deterministically by the existing Rust test rather than by trying to saturate platform-dependent TCP buffers.

## Mutation proof

Five isolated changes ran against the SQLite fixtures. One temporary build selected a single mutation at a time. The snapshots were held fixed.

| Change in `src/api/notifications.rs` | Failing check |
|---|---|
| Encode a folder update with type 7 instead of 8 | Wire fixture rejects the folder update type. |
| Drop `ContextId` from cipher updates | Wire snapshot detects the changed bytes and the changed set of clients that would act on the message. |
| Submit an extra push for a folder update | Relay assertion finds 29 submissions where 28 are expected. |
| Omit the push for folder deletion | Relay assertion receives 27 submissions and times out waiting for 28. |
| Encode `OrgId` instead of `OrganizationId` | Wire snapshot detects the changed payload key and bytes. |

## Validation

A Linux arm64 development build in Colima used Rust 1.100.1 and `--locked --features sqlite,mysql,postgresql`.

| Run | Result |
|---|---|
| SQLite standalone, slow socket fixture enabled | 18 passed |
| MariaDB 12.3.3, MySQL 9.7.4 and PostgreSQL 18.7 standalone | 17 passed on each, slow fixture skipped |
| SQLite over external HTTP via `VW_BASELINE_URL`, slow socket fixture enabled | 13 passed, 5 local-server fixtures skipped |
| Existing Rust stalled-queue test | 1 passed |
| `cargo fmt --all -- --check`, ShellCheck, typos and diff whitespace checks | Passed |

The relay recorded three mobile registrations and 28 submissions, split between 27 from the origin and one from the peer's own write.
