# BUS-05 · Recover subscriptions and lost updates

The PostgreSQL bus now reconciles connected clients against committed account revisions and rechecks pending anonymous
approvals. LISTEN/NOTIFY remains a lossy hint transport with no replay. Runtime provider selection remains CFG-05's:
shipping configuration still cannot select this adapter.

The package builds on `origin/main` at `889185f6` (DB-07). No dependency, migration, capability declaration or provider
selector changes. The writer-role SQL is shared with DB-07, including physical recovery and both current and default
transaction read-only settings. The listener still checks subscription affinity separately.

## Recovery behavior

### Connected vaults

A selected-bus socket reads its account revision through the existing application pool **before** it is inserted into
the socket registry. An absent account is HTTP 401; a failed authoritative read retains the storage failure contract. Immediately after insertion, the bus registers that revision for the connection UUID. A write
between the read and registration is therefore ahead of the baseline and is found on reconciliation. Standalone
sockets do neither step. CFG-05 must preserve this ordering when replacing the lab selection.

Once every **20–25 seconds**, independently jittered on each replica, recovery reads the revisions of connected accounts
in indexed batches of at most **256 distinct user IDs** through that same pool. It sends an ordinary `SyncVault` frame
only to connections whose committed account revision advanced. An unchanged account causes no client request. A deleted
account normally gets a hint so the HTTP authentication checks can establish deletion/revocation (see the clock limit below). A user registered after
a batch began is excluded from that snapshot, rather than mistaken for a deleted account. Older snapshots cannot regress
a connection's baseline.

This repairs losses no listener can detect: cancellation or process loss between commit and publication, a stopped
origin publisher, and the corresponding loss of an origin's own hint after a cancelled request. Normal individual hints
do not certify a full account revision, so a changed account can receive one extra revision check after an otherwise
successful ordinary hint. This is bounded by reconciliation, not one additional sync per event.

Listener restoration, a malformed envelope, or an explicit transport gap requests a coalesced recovery read
and refresh. Failed reads keep the gap pending and retry with one-second spacing; they do not certify an empty vault or
advance any observed revision. Recovery reads have a two-second caller deadline. Blocking database work retains its
pool connection until it finishes; repeated timeouts cannot create unlimited physical database connections. The
DB-07 deployment pool and infrastructure must still terminate stale streams; an ACKing proxy's backend health is not
proved by TCP keepalives.

Refreshes have independent **0–1 second jitter per connection** and a cap of **20 frames per 100 ms**, at most **200/s per
replica**, with no catch-up ticks. Pending gaps coalesce without postponing queued work; a connection is refreshed at
most once per second. Oldest due work runs first. A revision is marked observed only after that exact connection's queue
accepts its frame. Closed/full queues do not advance it, and a full queue is removed through the existing stalled-socket
behavior. Closed connections retain no reconciliation state after the next read.

The period is derived from FND-02's proposed N2 budget: a 25-second interval, one second of hint jitter, and 25 seconds to
dispatch to 5,000 connections allocate 51 seconds. The remaining nine seconds cover the surrounding reconciliation
read windows (at most four seconds in total for a commit just after its prior batch read) and client retrieval, leaving
five seconds for the latter at the maximum read budgets. This is
a sizing rationale, not a guarantee for arbitrarily large replicas, stalled clients, a saturated SQL pool, or slow
vault processing. Explicit gaps avoid the initial periodic wait. The cap is per replica; independent connection and
period jitter avoids simultaneous full-fleet dispatch, but there is no cluster-wide rate limiter.

Folders, personal ciphers, Sends and DB-04/BUS-04 organization recipient revisions use this account revision. Revision
comparison does not reconstruct every missing event type or redo a push. Anonymous approvals are handled separately. Unapproved `AuthRequest` prompts do not move the account revision and
are not repeatedly reopened by this worker: an authenticated approver retrieves `/api/auth-requests/pending`, or the
requester restarts with a new request/code. The two-replica drill exercises retrieval and a clean restart after replica
replacement, using different requesting and approving devices.
A lost notification for state whose producer did not advance a committed account revision is outside that comparison;
explicit gaps still refresh connected vaults. DB-06 owns remaining compound-operation revision/commit defects.

### Silent peers and writer changes

Every five seconds the listener runs a cancellable, two-second role/subscription probe. A silently dead peer is therefore
abandoned within approximately **seven seconds**, plus scheduling overhead, independently of kernel keepalives. The
Linux drill deliberately disables listener keepalives and drops packets in both directions for each old listener's
exact TCP tuple. Fencing's FIN/RST cannot make this test pass. New tuples remain routable to the promoted writer.

An error or timeout drops the dedicated connection, marks readiness false and logs the payload-free subscription-loss
message. Reconnection backs off from 100 ms to two seconds. Before readiness, each new listener checks DB-07's writer
predicate, LISTENs, and checks both role and subscription affinity. Reconnection triggers recovery and logs restoration.
`is_ready()` exposes the current subscription state for OBS-02/AVL-04 integration. A read-only old server can keep
accepting TCP and SQL pings while the bus refuses it.

These are role/session checks, not election or fencing. Infrastructure must fence an obsolete writer, including existing
sessions, before promotion and route new sessions to the elected writer. Two writable primaries can pass the predicate.
The listener cannot independently prove required WAL-copy durability or deployment identity; CFG-05 owns identity
verification on every connection/reconnection.

### Pending anonymous approvals

After subscribing and on each five-second probe cycle, the listener snapshots valid pending anonymous subscription IDs
and reads only `uuid`/`user_uuid` for approved, unused requests. It emits the **existing** `AuthRequestResponse` frame to
the matching local anonymous sockets, without republishing or pushing. It never reads access codes, keys or passwords
into the bus. An SQL failure abandons that subscription and recovers it; no approval is invented.

This also covers a requester reconnecting after its replica is replaced, and approvals committed while the listener
was disconnected. An approval frame is only a hint: the existing response endpoint independently validates the access
code, device type and requesting IP, and works through either admitted replica. Duplicate approval hints are possible
until the request is consumed or the socket closes; no login is replayed or authorized by the frame itself. Unsupported
or malformed anonymous subscription strings remain open as before and are not sent to the SQL lookup.

## Official-client behavior and compatibility

Source verification, not a claim to have run these client applications:

- In the pinned [extension/desktop notification handler](https://github.com/bitwarden/clients/blob/28b247ac34877882aaef4faea082a9f3bb201114/libs/common/src/platform/server-notifications/internal/default-server-notifications.service.ts#L170-L228),
  `SyncVault` calls `fullSync(false)` after user/context checks.
- The pinned [sync service](https://github.com/bitwarden/clients/blob/28b247ac34877882aaef4faea082a9f3bb201114/libs/common/src/platform/sync/default-sync.service.ts#L119-L181)
  checks the authoritative account revision; [unchanged revisions skip `/sync`](https://github.com/bitwarden/clients/blob/28b247ac34877882aaef4faea082a9f3bb201114/libs/common/src/platform/sync/default-sync.service.ts#L238-L257).
  A moved revision therefore repairs the lost update. A hint with an unchanged revision causes only a revision check.
- NET-01 pins the web-vault counterpart and documents anonymous-hub reconnect limitations. Mobile clients poll approval
  status independently. Running web, extension, desktop and mobile qualification remains with NET-03/LAB-01/IAM-05.

Standalone has no listener, reconciliation worker, connection baseline read or added recovery frame. Its local publish,
WebSocket handshake, ping/timeout behavior, actor context, anonymous subscription limits and ordinary notification bytes
are unchanged. The async hub handler reaches the identical local registration path when the PostgreSQL bus is absent.
The new SQL and connection bookkeeping exist only for the selected PostgreSQL adapter (currently lab-only).

The HA adapter deliberately adds the recovery reads, jitter/cap and possible repeated anonymous approval hints described
above. Account refresh frames keep the original SignalR/MessagePack schema, null actor context and recipient. Existing
accounts carry their committed revision timestamp; a missing account uses the check time or its latest known revision. No notification or external effect is performed inside a write transaction. Failure does not change
a durable write's HTTP result. Baseline-read storage outages use IAM-04's 503, `Retry-After: 5` and
`{"error":"temporarily_unavailable"}` rather than a credential rejection.

There is no schema/data migration. Rollback removes gap/periodic recovery; withdraw selected-bus traffic first. A
standalone rollback needs no data conversion.

## Reproduction

Use Node 24, the pinned Rust toolchain and the FND-03/FND-04 runtime prerequisites. Native fault databases use one owned
Apple container with two postmasters, two CPUs and 1536 MiB; the replicas use four application-pool slots and two Rocket
workers each. They share one host/failure domain. Promotion's temporary single-copy lab mode does not qualify P1
acknowledgement durability. Native application/operator mutations have off-system ledgers and are reconciled. The Linux
transport fixture uses a synthetic SQL revision marker and direct verification; it makes no general SQL RPO claim.

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4
export PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib # macOS only
cargo test --locked --features postgresql --bin vaultwarden --no-run --message-format=json > /tmp/bus05-build.json
export VW_BASELINE_TEST_BIN="$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="vaultwarden" and .profile.test) | .executable' /tmp/bus05-build.json)"
export VW_CONTAINER_RUNTIME=apple VW_CONTAINER_CPUS=2 VW_CONTAINER_MEMORY=1536M
export VW_FAULT_EVIDENCE_DIR=/tmp/bus05-evidence
node --test tools/standalone-baseline/pg-proxy.test.mjs
node --test tools/fault-environment/bus-05.test.mjs       # five repetitions of each fault
node --test tools/fault-environment/bus-05-cost.test.mjs  # actual 1,000 / 5,000 account sockets
node tools/fault-environment/bus-05-mutants.mjs
```

Each native criterion can also be selected independently (the default remains five repetitions):

```sh
node --test --test-name-pattern='BUS-05 reset gap' tools/fault-environment/bus-05.test.mjs
node --test --test-name-pattern='BUS-05 writer change' tools/fault-environment/bus-05.test.mjs
node --test --test-name-pattern='BUS-05 periodic revision' tools/fault-environment/bus-05.test.mjs
node --test --test-name-pattern='BUS-05 revision backstop' tools/fault-environment/bus-05.test.mjs
```

The reset criterion includes anonymous polling, requester replica replacement, pending-list retrieval and clean restart.
`VW_BUS05_REPETITIONS=1` is a smoke run, not five-repetition evidence. On Linux with PostgreSQL 18 binaries, Python 3,
`iproute2`, `iptables`, a `postgres` OS user and an owned namespace with **only CAP_NET_ADMIN added**:

```sh
python3 tools/fault-environment/bus-05-silent-linux.py "$VW_BASELINE_TEST_BIN" /tmp/bus05-silent.json
```

Use an actual Linux executable. The local Linux compile guest has four CPUs/six GiB and no running database; the
separate fault guest has two CPUs/three GiB. CI runs the same packet-drop fixture and native two-process scenarios.

## Results

Final results are retained as [native measurements](evidence/BUS-05/native-results.json),
[off-system timelines and ledgers](evidence/BUS-05/native-timelines-and-ledgers.ndjson.gz),
[feature-check logs and resource manifest](evidence/BUS-05/validation.json), and
[source/native executable digests](evidence/BUS-05/source-and-native-provenance.json). The scenarios assert the
proposed N2 ≤30-second resubscription / ≤60-second fixed-R client convergence and N4 first-poll/≤60-second recovery
conditions. These are diagnostic single-host protocol-client drills, not FND-02's 30-minute steady workload or a
REL-01 release claim. FND-02's targets remain PROPOSED.

The Linux dev/test-profile feature checks use Rust 1.100.1 with debug information disabled. The five feature sets match
CI; CI's own profile/MSRV remain hosted checks. Full-feature compilation first hit the guest's six-GiB OOM limit with
`-j 2` (one kernel OOM kill); the identical source passed with `-j 1`. The allocation was not increased.

| Feature set | Main unit tests | Integration tests | Clippy |
|---|---:|---:|---|
| `sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | 297 passed / 35 ignored | 41 passed | Passed |
| `sqlite,mysql,postgresql` | 289 passed / 35 ignored | 41 passed | Passed |
| `sqlite` | 255 passed / 3 ignored | 38 passed | Two pre-existing warnings, reproduced on clean base |
| `mysql` | 206 passed / 3 ignored | 22 passed | Three pre-existing warnings, reproduced on clean base |
| `postgresql` | 236 passed / 34 ignored | 23 passed | Passed |

SQLite-only clippy reports `needless_pass_by_ref_mut` in unchanged `src/db/bootstrap.rs:164` and `:364`. MySQL-only
reports those two and `unused_async` in unchanged `src/auth/state/tests.rs:805`. Both were reproduced using a clean
`git archive 889185f6` source snapshot, the same toolchain, feature flags and `-D warnings`. These files are not modified
by BUS-05. They remain with their owning packages; the all-feature clippy check used by CI passes.

### Linux silent-peer recovery

[Five final packet-drop repetitions](evidence/BUS-05/linux-silent-peer.json), PostgreSQL 18.7 on Linux, each blackholed
both directions of **both** old listener tuples before fencing/promotion. Listener keepalives were disabled. Every run
observed two loss events, two subscriptions on the promoted writer, and one recovery hint per connected queue. The
authoritative read after the hints held the exact committed revision R; no NOTIFY or replay supplied it.

| Measurement | Five-run minimum | Five-run maximum | Proposed bound |
|---|---:|---:|---:|
| Silent loss detected from packet drop | 6.605 s | 6.731 s | 7 s mechanism + 2 s scheduling allowance |
| Both subscriptions after writer endpoint usable | 6.463 s | 6.607 s | N2 ≤30 s |
| Both recovery hints after writer endpoint usable | 7.166 s | 7.633 s | N2 ≤60 s, synthetic queues/read |

The Linux fixture measures adapter queues plus a direct authoritative revision read, rather than running a browser.
The separate native scenarios below use HTTP and SignalR clients. Source and executable digests, committed/recovered
revisions, timestamps, kernel and memory totals are retained in the JSON. The guest was configured for two CPUs/three
GiB with only `CAP_NET_ADMIN` added. Apple exposes a third VM-overhead CPU, but the measured workload cgroup quota was
`cpu.max = 200000 100000` (two CPUs); host inspection records `cpus: 2`, `cpuOverhead: 1` and 3,221,225,472 memory bytes.
This was verified on the same guest after the run. The four-CPU/six-GiB build guest was stopped throughout the fault run.
The workflow's “Silent notification peers on Linux” step provides the disposable Docker equivalent.

An initial native fault run used an attachment-read barrier that was already after publication. Its origin-loss
assertion failed in four repetitions, and the run was stopped by its exact Node PID. Earlier attachment-barrier
smoke outputs and those failed runs are superseded and excluded from the convergence measurements. The corrected fixture holds PostgreSQL's completed COMMIT answer
before the handler can resume, confirms the committed row independently, kills the origin, and verifies that no NOTIFY
was attempted. A proxy regression test verifies withholding and byte-for-byte release of that reply. This is a fixture
correction; no recovery implementation was changed.

### Native two-replica convergence

`node --test --test-reporter=tap tools/fault-environment/bus-05.test.mjs`: **17/17 passed**, including five repetitions
each of reset, origin loss and writer change, one absent-account check and one revision-type check. Every fixed-R check
first receives the ordinary recovery frame, verifies null actor context and its own user ID, then checks that the
account revision is ahead of the client's cached sync time before retrieving `/sync`. It does not force a sync past an
unchanged revision. The final native executable is the three-database build; shipping provider selection is unchanged.

| Scenario / fault boundary | Observed detection | Both required subscriptions after usable | Client holds fixed R after usable / origin stop |
|---|---:|---:|---:|
| Reset A's listener, hold its fresh LISTEN, write and approve on B, release | 46.2–62.0 ms | A 59.8–75.8 ms; B never lost subscription | 92.5–1,036.2 ms |
| Live old writer made read-only, fence/promote, commit while LISTEN is held, release | 3.786–3.992 s | 96.3–118.6 ms | 825.0–1,305.0 ms |
| Hold completed COMMIT reply, kill A before publication; B's listener stays healthy | No detectable bus gap, deliberately | B stays subscribed | 21.340–24.716 s |

All runs are within N2's ≤30-second subscription and ≤60-second fixed-R targets. The reset preserves the original
client socket. The writer drill proves the old server still answers `SELECT 1`, refuses its live read-only sessions,
rejects an authenticated upgrade with 503 while the baseline is unverified, then admits both hubs on the promoted
writer. Routing new sessions to the returned standby never produces a subscription there. Existing sessions are fenced
by the drill before promotion; this is not a claim that the bus elects or fences a writer.

In each reset drill the first approval response poll on **both A and B** returned approved; the slowest measured poll
was **3.036 ms**. A wrong access code still returned 400. The waiting anonymous socket observed its existing two-ID
approval frame within **1.037 s** after transport returned. After replacing A, a requester reconnect obtained the same
approval within **5.011 s** and retrieved it through B. A clean new request/code was visible through B's pending list,
then its approval reached the new anonymous socket within **28.9 ms**. These meet the N4 first-poll and ≤60-second
conditions for the protocol fixtures, without assuming automatic reconnection in real browser applications.

The unpublished-origin type drill disables A's producer (`ENABLE_WEBSOCKET=false`), verifies no publisher session,
then creates a folder, Send and organization cipher. The owner and organization member both receive recovery hints,
their account revisions advance, and their authoritative caches contain the committed data in **20.091 s**. This
injects the no-publication condition of a stopped publisher; it does not inject an in-process publisher panic. The
separate live shutdown contract aborts a worker and verifies that readiness becomes false.

All **87 fault-scenario mutations** reconcile: **82 acknowledged-and-present**, **5 ambiguous-present**, zero lost,
partial or unverified outcomes. The five ambiguous writes lose the origin's HTTP reply and are never replayed. These
are the single-host ledgers' outcomes, not an independent-site P1 durability qualification.

### Reconciliation cost

`node --test --test-reporter=tap tools/fault-environment/bus-05-cost.test.mjs`: **2/2 passed**. These are actual distinct
accounts and live sockets on A, using synthetic lab-signed tokens, over separate 60-second unchanged-account windows.
One baseline revision read is required per connection; it is measured separately from steady reconciliation.

| Connected accounts / sockets | Connection time | Connection revision queries | Connection DB round trips | Steady revision batches / 60 s | Batch queries/s | All A DB round trips / 60 s | Recovery frames / client revision or sync requests |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 1.984 s | 1,000 | 2,008 | 8 (two passes) | 0.133 | 103 | 0 / 0 |
| 5,000 | 9.842 s | 5,000 | 10,020 | 60 (three passes) | 1.000 | 161 | 0 / 0 |

Every revision batch returns at most **256** rows. The pass count differs with the measurement window's phase relative
to the independent 20–25-second timer; this short diagnostic is not a linear-scaling or steady-load qualification.
The all-round-trip column includes prepares, pool checks and dedicated listener probes; it measures A's proxy, not the
whole cluster. The six cost setup/cohort ledger operations also reconcile acknowledged-and-present, including all
1,000 and 5,000 inserted rows. No real application profile or client-side vault processing is represented here.

### Regressions and standalone compatibility

The first BUS-03 direct contract subprocess exited 12 after its new pool initialized default SQLite configuration
without a data directory. The helper now supplies the same explicit PostgreSQL URL and a scratch data folder, plus
bounded pool settings. The complete rerun passes **11/11**. This adjusts the lab subprocess environment, not production
configuration validation. The failed initial log is retained separately and excluded from the final timelines.

BUS-04's initial standalone-style parity checks rejected the additional anonymous approval recovery hints in two
subtests. HA callers now explicitly opt into recovery-aware observation: an anonymous repeat must be byte-identical to
an approval already verified on that subscription; a vault refresh must have the existing null-context schema and the
subscription's own user ID. Wrong recipients, malformed payloads and all ordinary updates remain failures. Two focused
fixture tests verify these restrictions. Ordinary frames still undergo the original byte snapshots, ordering and
recipient assertions. Standalone callers retain the default strict path and unchanged expected files.

While adapting the HA observer, an intermediate run exposed that an ordinary import uses the same null-context
`SyncVault` frame and must remain in its expected byte snapshot; it also exposed an additional recovery refresh on the
origin during a stalled publication. The observer now preserves expected `SyncVault` deliveries and validates incidental
refreshes separately from ordinary cipher counts. Those intermediate fixture failures are excluded. The final BUS-04
run passes **19 checks**, with **two Linux-only HTTPS push checks skipped on macOS**. Its wire fixture explicitly
observed and validated six additional recovery hints. No expected snapshot was updated.

The same three-database application/test executables ran all four standalone baselines:

| Backend | Passed | Failed | Backend-specific / opt-in skips |
|---|---:|---:|---:|
| SQLite | 120 | 0 | 29 |
| PostgreSQL | 300 | 0 | 25 |
| MariaDB | 120 | 0 | 29 |
| MySQL | 120 | 0 | 29 |

```sh
cargo build --locked --features sqlite,mysql,postgresql -j 1
cargo test --locked --features sqlite,mysql,postgresql --bin vaultwarden --no-run --message-format=json > /tmp/bus05-baseline-build.json
export VW_BASELINE_BIN="$PWD/target/debug/vaultwarden"
export VW_BASELINE_TEST_BIN="$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="vaultwarden" and .profile.test) | .executable' /tmp/bus05-baseline-build.json)"
VW_BASELINE_BUS_SLOW=1 VW_NET01_SLOW=1 tools/standalone-baseline/run.sh sqlite
tools/standalone-baseline/run.sh postgresql
tools/standalone-baseline/run.sh mariadb
tools/standalone-baseline/run.sh mysql
```

SQLite includes the opt-in slow WebSocket ping/close and proxy checks. The standard runs also exercise stalled-socket
eviction and anonymous-slot limits. Expected files are unchanged, including the ordinary notification wire snapshots,
actor contexts and anonymous frames. PostgreSQL's consistency recorder passed; no harness workaround or expectation
update was applied. Opt-in pooler/external-store/previous-executable qualifications remain skipped according to the
existing harness. No `iam06` suite or real client application was run.

The native builds used one Cargo job, debug information disabled, and measured maximum resident sizes of
4,297,179,136 bytes (application) and 3,629,432,832 bytes (tests), below six GiB. Database containers were limited to two
CPUs/1536 MiB, one backend at a time. Linux resources were removed after their completed proofs. Native build output
and scratch material are removed after the PR opens; only the sanitized evidence is retained in the repository.

## Mutation proof

[The machine-readable report](evidence/BUS-05/mutants.json) records **20 written / 20 killed / 0 survivors / 0 invalid
builds / 0 timeouts**. Each mutation replaces production bytes in `postgres/recovery.rs`, compiles the real PostgreSQL
unit-test executable and runs its named test. The six baseline tests pass first; exact source restoration and a final
unmutated build complete afterwards. This runs in an isolated source snapshot, with one build job in the four-CPU/six-GiB
Linux guest. The mutated file is byte-identical to this PR's final recovery implementation. The later baseline-read
401 correction is outside that file and is covered by the absent-account fault test.

All names below are under `api::notifications::postgres::recovery::tests::`:

- **D** — `recovery_delays_leave_room_for_sync`
- **R** — `recovery_compares_committed_revisions_and_marks_only_queued_frames`
- **C** — `recovery_spreads_caps_coalesces_and_prunes_connections`
- **X** — `recovery_refreshes_deleted_accounts_and_drops_stalled_sockets`
- **S** — `recovery_preserves_connection_baselines_across_concurrent_reads`
- **F** — `recovery_failed_connections_cannot_starve_healthy_clients`

| Production mutant | Killing test | Result |
|---|---|---|
| `period-200s` | D | killed |
| `period-without-jitter` | D | killed |
| `gap-without-jitter` | R | killed |
| `unchanged-always-refreshes` | R | killed |
| `changed-revision-ignored` | R | killed |
| `millisecond-change-ignored` | R | killed |
| `gap-ignored` | C | killed |
| `read-marks-delivered` | R | killed |
| `failed-queue-marks-delivered` | R | killed |
| `pending-not-cleared` | C | killed |
| `cap-removed` | C | killed |
| `drain-too-slow` | C | killed |
| `connection-skipped` | C | killed |
| `closed-state-retained` | C | killed |
| `users-not-deduplicated` | C | killed |
| `deleted-account-ignored` | X | killed |
| `connect-baseline-fabricated` | R | killed |
| `unqueried-connection-is-deleted` | S | killed |
| `failed-connections-starve` | F | killed |
| `revision-mark-not-advanced` | R | killed |

## Hand-offs and limits

### Linux push harness correction

CI on `47d9cf1f` exposed a test-only regression: the push fixture also stores a raw peer `Hub`, which has no
`Subscription.assertQuiet` method. The quiet check now uses that method only in the explicit HA recovery mode. In the
ordinary/push path it restores `main`'s original `hasPendingFrame === false` assertion for every hub. No production code
or expected snapshot changes. The follow-up [Linux push evidence](evidence/BUS-05/linux-push-fix.json) records real
BUS-01 (sockets enabled) and BUS-02 (sockets disabled) push executions on SQLite and PostgreSQL. It also audits the
original CI job: all four database legs completed with this single failure each; the later InnoDB and S3 legs ran and
passed, rather than being blocked behind the PostgreSQL failure.

| Owner | Integration / remaining qualification |
|---|---|
| CFG-05 PR 6 | Keep selection blocked until full admission. Supply the already verified writer URL **and deployment pool** to `start`. For the selected adapter only, call `revision_baseline(user)` before socket insertion, then `register_connection(user, connection_uuid, baseline)` immediately after insertion. Replace the lab hooks in the hub. Verify deployment identity on each listener/publisher reconnect and declare Writer capability in its owning provider code; this package changes neither selection nor the declaration. |
| AVL-04 | Combine `is_ready()` and loss/restoration events with authority evidence. A bus-only gap preserves sockets/local delivery and API service; SQL authority loss must still fence operations and stranded sockets. A listener's readiness alone is not safe re-entry. |
| OBS-02 | Export subscription readiness, gap/loss/restoration and reconciliation failures, plus BUS-04's unconfirmed publication count. Queueing a refresh is not proof of client convergence; correlate client reads and revisions. No account IDs, database URLs or payloads are logged by the recovery diagnostics. |
| IAM-05 | Repeat approval retrieval/one-time consumption, revoked sessions and membership across writer changes with real client cohorts. Recovery hints do not replace current authorization, close all pre-existing sockets, or erase offline copies. |
| NET-03 / LAB-01 | Qualify pinned running web/extension/desktop clients, mobile polling/push and anonymous flow restart after lost sockets. A server cannot restart a browser's exhausted reconnect timer. Repeat at FND-02 workload, with independent hosts/clock offsets and required durable copies. |

Periodic deletion detection uses the check's wall clock when the account row is missing. If a connection's stored
revision is in the future (for example after a backward clock change), its periodic deletion hint can wait for that
clock to catch up. Explicit gaps still force a hint, and authoritative HTTP reads and a new selected-bus baseline reject
the removed account independently. This package does not qualify passive deletion/logout under clock skew; IAM-05's
revocation qualification and NET-03/LAB-01's clock-offset drills retain that case.

The cap and sizing rationale do not promise ≤60 seconds for more than 5,000 connections per replica, very large vaults,
stalled application runtimes or unavailable authoritative HTTP reads. Notifications remain best effort. A queued hint
is not a sync acknowledgement: a failed sync, whether after connecting or after a hint, is not observed by the server.
A subsequent committed revision, explicit gap, successful reconnect or client-initiated sync supplies another trigger. This is the existing
protocol's limit; there is no new acknowledgement or replay protocol.
