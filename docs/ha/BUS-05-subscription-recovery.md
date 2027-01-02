# BUS-05 · Recover subscriptions and lost updates

The selected PostgreSQL bus compares committed account revisions with each connected socket's covered revision.
LISTEN/NOTIFY provides no replay. This adapter remains selectable only in the fault lab; CFG-05 owns runtime selection.

## Recovery and coverage

A socket reads its baseline before entering the registry, then registers it immediately after insertion. Commits in
that window remain detectable. Every 18–23 seconds the adapter reads connected account revisions in batches of 256.
A restored subscription, malformed envelope or transport gap requests the same comparison, never a blanket refresh.
Failed comparisons preserve existing marks and retry; they never certify an empty result or manufacture a gap.
A missing account row counts as changed independently of the server clock.

A revision ahead of the covered mark schedules a hint after a two-second grace plus 0–1 second jitter. Coverage arriving
during the grace cancels the hint. Dispatch uses the 100 ms ticker, 20 frames per tick without catch-up bursts. This is a
200/s ceiling per replica, not a cluster-wide limiter. Unchanged covered accounts receive no recovery frame.
The sizing budget is 23 seconds to the next comparison + 3 seconds grace/jitter + 25 seconds for 5,000 sockets = 51 seconds,
leaving nine seconds for surrounding read windows and successful client retrieval. FND-02 N2 remains a proposed
≤30-second resubscription / ≤60-second convergence target, conditional on available SQL and functioning clients.
Measured rates and margins for the revised executable are pending the evidence runs below.

Recovery queues the existing `SyncOrganizations` notification (type 17), `UserId`/`Date` payload and null actor context.
The pinned web, extension and desktop clients call `fullSync(true)` without reconnecting their socket. This bypasses the
client's revision-date comparison, including client clock skew and a completed sync between revision stamping and commit.
A forced sync refreshes the access token and fetches `/sync`; it costs more than the previous non-forcing hint.
Ordinary notifications retain their original types, payloads and bytes.

Coverage uses per-user `(previous, committed)` edges captured under the PostgreSQL user-row lock. Pending edges become
available only after successful COMMIT. An autocommit Send or personal attachment uses one locking CTE that returns
both values with its write. An edge travels in the ordinary envelope it certifies; queue failure loses its coverage.
The mark advances only when previous ≤ mark and that exact connection accepted the frame. Up to eight unconnected edges
are retained for reordering. A later delivery cannot bridge an earlier lost step. Dispatch applies the same stash rules.

A successful response publishes remaining deliberately frame-less steps as `Covered` envelopes. Non-2xx responses,
cancellation and jobs publish no such coverage. Each edge is consumed once. KDF change emits two frames for one user
revision and withholds its edge. Request publications are awaited before handler return; spawned API work is push,
mail or key loading. Large audiences are split into envelopes of up to 100 recipients, reduced further to fit the
8,000-byte broker limit, rather than replaced by a fleet refresh. Internal envelope version is 2; no shipping peer can
select the earlier lab-only version.

All capture SQL is behind a process-wide flag set only by the selected bus (or its isolated tests). The ordinary flush
keeps its signature. A selected single-user flush adds one lock-read round trip; a multi-user flush selects timestamps
in its existing lock read. Selected `User::save` also captures coverage; an otherwise autocommit save uses a transaction,
a lock read and its existing upsert. This adds BEGIN/lock/COMMIT round trips in HA mode only.

## Listener interruptions, writer changes and anonymous approvals

The listener probes role and subscription affinity every five seconds with a two-second deadline. It shares DB-07's
writer-role predicate and refuses a demoted server that still accepts TCP. A silent peer is abandoned within approximately
seven seconds plus scheduling overhead. Infrastructure must fence the old writer and route new connections correctly;
role checks cannot distinguish two writable primaries.

Recovery runs in its own task, aborted when the bus is dropped or shut down. Revision reads use a separate native async
PostgreSQL session with a real two-second deadline covering connect, role verification and all batches. A peer that ACKs
TCP without returning SQL cannot freeze publication, listener-loss detection or shutdown. These reads are independent of
the blocking Diesel request tasks. The async session uses the same writer address and TLS policy; CFG-05 must also apply
deployment-identity admission to this session when integrating runtime selection.

After subscribing and on each five-second probe cycle, the listener checks pending anonymous IDs for approved, unused
auth requests. It reads identifiers only and emits the existing anonymous response frame. Unapproved or consumed requests
must never be announced. The response endpoint still validates its separate access code, device type and requesting IP.
A requester can retrieve the answer through either admitted replica, or reconnect/restart after replacement. Approval
hints may repeat until consumption or socket closure; no login is authorized by a notification.

## Compatibility and known limits

Standalone has no listener, capture SQL, recovery worker or recovery frame. SQLite, MySQL and single-PostgreSQL retain
their existing SQL and ordinary WebSocket handshake, actor context, ping/timeout and notification bytes. No dependency,
provider capability, migration or runtime selector changed. Storage failures keep IAM-04's 503, Retry-After: 5 and
`{"error":"temporarily_unavailable"}` contract. No notification work occurs in a write transaction.

Pinned source checks: [socket notification handler](https://github.com/bitwarden/clients/blob/28b247ac34877882aaef4faea082a9f3bb201114/libs/common/src/platform/server-notifications/internal/default-server-notifications.service.ts),
[pinned sync implementation](https://github.com/bitwarden/clients/blob/28b247ac34877882aaef4faea082a9f3bb201114/libs/common/src/platform/sync/default-sync.service.ts).
NET-01 pins the matching bundled web implementation. Android receives FCM and iOS receives APNs; their pinned handlers
have no type 17. They do not hold the authenticated hub socket used here. Recovery of mobile push after a lost publication
is outside this package and remains with NET-03/LAB-01 client qualification.

**L1, accepted in-flight limit:** If, when a recovery hint reaches a web, extension or desktop client, that client still
has a `/sync` request outstanding, or its response in processing, whose reads on the server preceded the commit being
recovered, the client reuses that response for the forced sync (`fetchSyncResponse` keeps the in-flight entry until
processing ends), records a later `lastSync` and remains without the change. The server waits at least two seconds after
its first committed read of the new revision, so this needs one sync outstanding for more than two seconds across the
commit, in addition to a lost hint. The client converges on its next trigger: a later frame for that item, a later recovery
hint, any forced sync, a reload or unlock, or the client's own interval (a six-hour sync age on extension and desktop).
The server cannot observe completion without a client acknowledgement. NET-03/LAB-01 own running-client measurement;
a delayed second forced hint or an upstream change to in-flight reuse would narrow this limit. Neither is implemented.

Uncaptured autocommit revision writes, jobs, stash overflow and registration races can cause an extra recovery hint.
An inactive client account can ignore its hint. Queue acceptance certifies server delivery, not completed client sync.
Pending authenticated approval prompts are retrieved through `/api/auth-requests/pending`, or restarted with a new code.

## Validation status and commands

This revision supersedes the original production at `47d9cf1f`; artifacts already under `evidence/BUS-05` describe that
historical executable and do not validate the changed recovery implementation. New evidence is being collected.

Initial targeted checks on the revised implementation:

- Notification unit tests: 35 passed, 7 opt-in tests ignored.
- T4 production-path PostgreSQL chain test: 120 mixed single-user, multi-user and Send autocommit transactions, future
  starting revision in 2037, no fork/gap/duplicate; final revision equals the chain end. Six concurrent workers use four
  pool slots. Fault database: Apple container, 2 CPU / 1536 MiB.
- Pinned-method L1 tests: stale response beyond grace remains stale; response completed inside grace permits a fresh
  forced sync. Both passed. These inject API/platform dependencies and do not run a real client profile.

```sh
cargo fmt --all -- --check
cargo test --locked --features postgresql --bin vaultwarden --no-run --message-format=json
# Set VW_BASELINE_TEST_BIN to the resulting test executable.
export VW_CONTAINER_RUNTIME=apple VW_CONTAINER_CPUS=2 VW_CONTAINER_MEMORY=1536M
node --test --test-name-pattern='production revision edges' tools/fault-environment/bus-05.test.mjs
node --test tools/fault-environment/bus-05-client-sync.test.mjs
```

Pending: targeted interruption/read-failure controls; BUS-03/04/05 labs; changing-account cost runs at 1,500 and 5,000
connections; PostgreSQL standalone baseline; mutants; final Linux dropped-packet proof. CI owns the five feature sets and
four-database standalone baseline matrix for this round. No result is claimed for these pending checks.

## Hand-offs

| Package | Required integration or measurement |
|---|---|
| CFG-05 PR 6 | Keep the bus inert until selection is owned there. Preserve baseline-before-registration, enable capture only for the selected adapter, route response coverage to it, and admit the revision session's deployment identity. |
| DB-05 | Its `.returning(replaced)` flush branch must return `(uuid, updated_at, replaced)` and feed the same edge capture; otherwise most writes become uncovered and healthy recovery cost returns. |
| DB-06 | Capture is additive to the flush and its existing scopes. Rebase shared transaction/flush changes without moving publication into SQL transactions. |
| AVL-04 | Use subscription readiness and measured reconnect/convergence bounds; require writer fencing. |
| OBS-02 | Export listener loss/restoration, comparison failure, coverage omission, pending and dispatched recovery counts; report per-replica and aggregate forced-sync load. |
| IAM-05 | Qualify token refresh caused by forced sync, temporary storage failure and anonymous approval retrieval/restart. |
| NET-03 / LAB-01 | Qualify running socket clients, mobile push recovery and L1; current evidence is protocol and pinned-method testing. |
