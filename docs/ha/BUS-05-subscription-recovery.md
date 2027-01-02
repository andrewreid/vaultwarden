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
during the grace cancels the hint. Dispatch uses the 100 ms ticker, at most six frames per tick. After a slow comparison, an overdue tick and the next scheduled tick can dispatch twelve frames within roughly 50 ms. This is a
60/s ceiling per replica, independent of pool size, not a cluster-wide limiter. Unchanged covered accounts receive no
recovery frame. At 1,500 sockets the sizing budget is 23 seconds to the next comparison + 3 seconds grace/jitter + 25
seconds dispatch = 51 seconds, leaving nine seconds for read windows and successful client retrieval. At 5,000 sockets,
dispatch alone needs about 83.4 seconds; the corresponding 109.4-second sizing budget already exceeds N2's proposed
60-second target. **N2 is not qualified for a worst-case all-dirty 5,000-socket fleet.** Both budgets depend on available
SQL and successful clients; the observed client times are recorded below.

The fixed rate follows the capacity investigation, rather than assuming that a larger pool means a faster server.
Pool four sustained 60 forced token-refresh-plus-sync pairs/s with p99 78 ms; pool ten sustained 60/s with p99 92 ms,
zero 503s and low application/database CPU. The initial synchronous ledger shared the SQL proxy event loop and became
the bottleneck. Moving the unchanged durable ledger into a worker kept the proxy event loop free, but that journal
worker itself backlogged at 80/s, with the application still near 32% of one core. The true server ceiling is therefore
unmeasured. No pool scaling or feedback controller is justified by those data, and no new runtime setting is added.
REL's P0 production-scale load gate owns the true ceiling and the 5,000-socket convergence bound. This cap is a tested
reference-workload budget, not a reservation that can guarantee availability under arbitrary concurrent traffic.

| Pool size | Dispatch ceiling | 1,500-socket drain | 5,000-socket drain |
|---|---:|---:|---:|
| 4 | 60/s | 25 s | 83.4 s |
| 10 (default) | 60/s | 25 s | 83.4 s |
| FND-02's 5,000-socket pool | Not specified by FND-02; no larger pool is assumed | Same fixed rate | Same fixed rate |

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

A successful response, while WebSockets are enabled, publishes remaining deliberately frame-less steps as `Covered` envelopes. Non-2xx responses,
cancellation and jobs publish no such coverage. Each edge is consumed once. KDF change emits two frames for one user
revision and withholds its edge. Request publications are awaited before handler return; spawned API work is push,
mail or key loading. Large audiences are split into envelopes of up to 100 recipients, reduced further to fit the
8,000-byte broker limit, rather than replaced by a fleet refresh. Internal envelope version is 2; no shipping peer can
select the earlier lab-only version.

All capture SQL is behind a process-wide flag set only by the selected bus (or its isolated tests). The ordinary flush
keeps its signature. A selected single-user flush adds one lock-read round trip; a multi-user flush selects timestamps
in its existing lock read. Selected `User::save` also captures coverage; an otherwise autocommit save uses a transaction,
a lock read and its existing upsert. This adds BEGIN/lock/COMMIT round trips in HA mode only.
Selected PostgreSQL `User::write_revisions` also wraps otherwise autocommit calls in the existing revision transaction.
This covers personal purge and file-Send upload/access without changing its signature or standalone statements.

## Listener interruptions, writer changes and anonymous approvals

The listener probes role and subscription affinity every five seconds with a two-second deadline. It shares DB-07's
writer-role predicate and refuses a demoted server that still accepts TCP. A silent peer is abandoned within approximately
seven seconds plus scheduling overhead. Infrastructure must fence the old writer and route new connections correctly;
role checks cannot distinguish two writable primaries.

Recovery runs in its own task, aborted when the bus is dropped or shut down. Revision reads use a separate native async
PostgreSQL session with a real two-second deadline covering connect, role verification and all batches. The connection
also starts with two-second statement and lock timeouts; a timed-out operation cannot remain an unbounded server query.
The revision statement is prepared once per pass and reused for the batches. A peer that ACKs
TCP without returning SQL cannot freeze publication, listener-loss detection or shutdown. These reads are independent of
the blocking Diesel request tasks. Dispatch shares the comparison task and pauses during each read; repeated two-second read deadlines plus the one-second retry interval reduce the effective dispatch rate to roughly one third. The async session uses the same writer address and TLS policy; CFG-05 must also apply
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

**L2, accepted reconnect limit:** A sync can finish before COMMIT, the origin can die before publication, and the socket
can reconnect after COMMIT. Its new server baseline already includes R, while the client's reconnect `fullSync(false)`
can skip retrieval because its own `lastSync` is later than R (including client clock skew). No uncovered step exists
relative to that new baseline, so BUS-05 cannot infer this stale cache. The next forced sync, item update, reload/unlock
or client interval repairs it. NET-03/LAB-01 must qualify this separately from open-socket recovery; there is no retained
reconnect debt or second hint.

The remaining specifically identified account route without capture is `POST /identity/connect/token` with
`grant_type=password` **when the server's configured password-hash iteration count exceeds the account's stored count**:
`User::check_persist_kdf_upgrade` persists the rehash directly. An ordinary current-iteration password login does not
take this branch. That upgrade may cause one recovery hint per connected device. `POST /api/accounts/kdf` deliberately
withholds coverage because the same revision produces logout and settings frames; it also causes one hint. Account
deletion leaves no revision row and produces a deletion hint; a synthetic client that keeps that socket open can be
hinted again on later comparison passes, until the normal HTTP guard rejects its session and the client logs out.
These are named exceptions, not an allowance for normal
cipher, folder, Send, import or organization-administration edits.

Concurrent requests can interleave the committed steps of a bulk handler. The request store preserves the latest
contiguous suffix rather than falsely bridging the other request's missing step; earlier separated segments can remain
uncovered and cost an extra hint. After DB-06, cipher batches commit once. The remaining examples are bulk organization invitations, collection/group
deletions and per-member confirmation/revoke/restore batches, which still accumulate several commits per request. An otherwise healthy handler whose COMMIT-to-publication or response time exceeds the two-second grace
can likewise cause a redundant hint; the backstop cannot distinguish delay from loss. Jobs, stash overflow and
registration races can cause an extra recovery hint.
An inactive client account can ignore its hint. Queue acceptance certifies server delivery, not completed client sync.
Pending authenticated approval prompts are retrieved through `/api/auth-requests/pending`, or restarted with a new code.

**Delivered-frame parity limit:** DB-06's hand-off identifies single-item `POST/PUT /api/ciphers/move`, single
`PUT /api/ciphers/<id>/archive` and `/unarchive`, attachment reservation (`POST .../attachment/v2`), legacy attachment
creation (`POST .../attachment` and its admin alias), and direct attachment deletion (DELETE and POST/admin aliases).
These existing item hints retain `cipher.updated_at`; official clients already holding that date can ignore them.
The same bytes and outcome occur in standalone. Their edges therefore certify delivery parity normally, with zero
healthy recovery allowance. A lost publication still loses its edge and produces a forcing hint. Correcting the
unchanged-date hint semantics belongs to a BUS-01 follow-up; BUS-05 does not force every healthy device to sync for
these common operations.

DB-06 merge audit: membership and object fences remain before the ordered account lock/capture; its five-second
transaction lock timeout is retained. JOB-04's lease check remains before COMMIT, with capture promotion after success.
Confirmation/restoration with My Items emits one keys frame after its single commit. Bulk share, trash/delete/restore/archive/unarchive and multi-item folder move use one existing actor summary frame; other revised accounts retain standalone's frame-less behavior. Per-item helper
publication is suppressed inside their outer transaction. Imports and personal/organization purge preserve their
existing summary behavior. Bulk collection assignment, member/group/collection administration and partial favorite/folder edits with no frame use
successful-response coverage. Remaining multi-transaction organization batches can retain a contiguous suffix and
incur the already listed extra-hint case. KDF's two frames remain the sole explicitly withheld multi-frame transaction
found in this audit. No publication is deferred beyond the handler. The only merge-restore conflict was the SQL test
proxy: DB-06's optional parameter recording/reset and BUS-05's timing/hold controls were both preserved.

## Validation status and commands

The current proof bundle is [round2](evidence/BUS-05/round2/validation.json), including command logs, source/binary
provenance, timelines and off-system ledgers. The files directly under `evidence/BUS-05` describe the superseded
`47d9cf1f` executable; they are historical, not validation of this implementation. The final transport, route, chain,
mutation and standalone proofs include DB-06 (`155207ec`) and JOB-04. Fleet acceptance preceded DB-06 and has its own
[source and binary provenance](evidence/BUS-05/round2/acceptance-provenance.json); the later DB-06 chain/route audit is
recorded above. No further fleet measurement is represented as having run against the merged executable.

| Criterion and scenario | Measured result |
|---|---|
| Reset listener A, commit through B with no replay, restore A | Loss detected in 57.4 ms; resubscribed in 68.6 ms; fixed committed R retrieved in 2,927.4 ms. Covered and unchanged sockets receive zero hints. |
| Writer change while old server still accepts TCP | Old writer demotion detected in 3,890.6 ms; subscription on the new writer 104.1 ms after it became usable; client R retrieved in 3,066.4 ms. The old standby is refused. |
| Silent peer: Linux bidirectional packet DROP on both listeners, keepalives disabled | Two lost subscriptions detected in 6,624.9 ms; new-writer subscriptions in 6,471.1 ms after usable; exactly one queue hint per connection and authoritative SQL verification of R by 9,280.1 ms. PostgreSQL 18.7, kernel 6.18.62. This tests the application bound, not a reset or TCP keepalive shortcut. |
| Origin dies after COMMIT before publication, listener stays healthy | Periodic comparison repairs the fixed revision in 24,046.9 ms; later B delivery cannot hide the earlier lost edge. Includes a pre-COMMIT sync and client clock ahead. |
| Pending anonymous approval committed through B during A's listener interruption | Existing anonymous answer in 2,927.6 ms. Response retrieved through A and B in 2.24/1.65 ms. After A replacement, approved response delivered in 4,987.0 ms and retrieved through B; new challenge after clean restart in 30.7 ms. Pending retrieval is exercised. Negative tests announce neither unapproved nor consumed requests. |
| Revision read peer ACKs TCP but withholds SQL for more than 12 seconds | Caller deadline is 2,000 ms. B-to-A and A-to-B ordinary publication stays live (28.7/22.7 ms); SIGTERM exits gracefully in 2,019.3 ms. Failed reads preserve marks and retry. |
| Committed-edge integrity and registration | Eight concurrent workers execute 160 mixed single-flush, multi-flush, autocommit CTE and autocommit revision-transaction writes through four pool slots, starting in 2037: no fork, gap or duplicate. Commit between baseline and registry insertion remains detectable; a missing row with a future baseline still recovers. |
| HTTP success/error/cancellation coverage | Real response fairing: successful frame-less requests produce zero hints; unsuccessful responses leave two gaps; cancelled origin leaves one. Only connections accepting the certified ordinary frame advance. |
| Large audience and stash overflow | 500 members: five ordinary envelope chunks, zero healthy recovery frames. Twenty overflow edits queue 6,400 remote ordinary frames; exactly one hint per member repairs overflow in 13,852.7 ms. Slowest write 66.0 ms. |
| Delivered-frame parity for unchanged cipher dates | Healthy single folder move, archive, unarchive, attachment reservation and deletion: zero recovery frames. Lost single-move publication: exactly one forcing hint. Ordinary dates remain unchanged. |

FND-02 N2 requires resubscription within 30 seconds and client convergence within 60 seconds after the transport is usable. The measured resubscription and recovery bounds above are within those limits for the tested cohorts. The final Linux
DROP proof observes the actual adapter queues and verifies R by SQL; it does not run HTTP clients. End-to-end HTTP
retrieval is exercised by the native reset, writer-change and fleet fixtures.
The fixed-rate fleet results qualify the stated 1,500-client reference fixture and explicitly fail that target at 5,000:

| Reference fixture (pool ten, fixed 60/s) | 1,500 sockets | 5,000 sockets |
|---|---:|---:|
| Idle window / changing-account window | 60 s / 96 s | 60 s / 96 s |
| Real cipher writes during changing window | 480 at 4.9994/s | 480 at 4.9988/s |
| Healthy recovery frames / extra recovery HTTP calls | 0 / 0 | 0 / 0 |
| Indexed comparison batches | 42 | 140 |
| Fixed R retrieved after lost-update drill | 49,699.7 ms | 104,186.2 ms |
| N2 60-second target | Pass, 10,300.3 ms margin | Fail, exceeds by 44,186.2 ms |
| Hints / token refreshes / syncs | Exactly 1,500 each | Exactly 5,000 each |
| Reconnects / extra hints | 0 / 0 | 0 / 0 |
| Outside password-login and cipher-edit requests | 100, all HTTP 200 | 210, all HTTP 200 |
| Outside maximum latency | 79.4 ms | 90.5 ms |
| Outside during-dispatch p99 | 69.7 ms | 78.9 ms |

Each account starts with one seeded cipher; 480 accounts receive one additional cipher. Independent event-driven socket
waiters perform real token refresh and `/sync`; off-system ledgers reconcile every cohort. These are synthetic protocol
and retrieval fixtures, not running official clients or qualification of realistic large vaults. The ordinary-workload
check shows no 503s in this fixture, not a general availability guarantee.

Capacity investigation used the same forced refresh plus sync work at pool four and pool ten. With synchronous
journaling, both sustained 60/s, while pool four at 80/s recorded 581/1,600 failures despite database CPU 10.8%,
application CPU 34.2% and SQL p99 19.7 ms: proxy event-loop utilization reached 94.3%, with semaphore p99 1,993.5 ms.
The final worker-backed sweep returned all 480 responses at 40/s for each pool (p99 37/44 ms). At offered 80/s it returned
all 960 responses for each pool but achieved only 76.3/76.2/s, p99 921/962 ms, with journal-worker utilization 91/92% and
journal-before-send p99 458/475 ms. Main event-loop utilization was 28%; the journal worker is the first measured knee
for both pools. This does not establish a server saturation rate. The final fixed 60/s decision was then validated by
the fleet runs above. Earlier unpaced 200/s fleet runs and synchronous-ledger failures are harness-limited diagnostics,
not server capacity claims; they remain identified in the evidence manifest.

Commands (run suites sequentially; `VW_BASELINE_TEST_BIN` is the emitted executable):

```sh
export CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
export PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib
cargo fmt --all -- --check
cargo build --locked --no-default-features --features sqlite
cargo build --locked --no-default-features --features mysql
cargo build --locked --no-default-features --features postgresql
cargo clippy --locked --all-targets --features sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode -- -D warnings
CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_OPT_LEVEL=2 CARGO_PROFILE_TEST_LTO=false \
  CARGO_PROFILE_TEST_CODEGEN_UNITS=256 RUSTFLAGS='-D warnings' \
  cargo test --locked --features postgresql --bin vaultwarden --no-run --message-format=json
# Read .executable from the compiler-artifact record into VW_BASELINE_TEST_BIN.
"$VW_BASELINE_TEST_BIN" api::notifications:: --nocapture
node --test tools/fault-environment/bus-05-client-sync.test.mjs
export VW_CONTAINER_RUNTIME=apple VW_CONTAINER_CPUS=2 VW_CONTAINER_MEMORY=1536M
node --test tools/fault-environment/bus-05.test.mjs
node --test tools/fault-environment/bus-03.test.mjs
node --test tools/fault-environment/bus-04.test.mjs
node --test tools/fault-environment/bus-05-audience.test.mjs
node --test tools/fault-environment/job-04.test.mjs
node tools/fault-environment/bus-05-mutants.mjs mutants.json --lab
node --test tools/fault-environment/bus-05-cost.test.mjs
# Investigative sweep, not another acceptance round:
VW_BUS05_POOLS=4,10 VW_BUS05_RATES=40,80 VW_BUS05_SECONDS=12 \
  node --test tools/fault-environment/bus-05-capacity.test.mjs
# In the owned Linux namespace, add only NET_ADMIN, 2 CPU / 3 GiB:
VW_BUS05_REPETITIONS=1 python3 tools/fault-environment/bus-05-silent-linux.py "$LINUX_TEST_BIN" silent.json
# The two bootstrap/lock-reset drivers require the explicit sqlite,postgresql feature pair.
CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_OPT_LEVEL=0 RUSTFLAGS='-D warnings' \
  cargo test --locked --features sqlite,postgresql --bin vaultwarden --no-run --message-format=json
# Set VW_BASELINE_TEST_BIN to this emitted driver for the PostgreSQL baseline.
# Set VW_BASELINE_BIN to the matching saved standalone backend executable for each run.
tools/standalone-baseline/run.sh sqlite
tools/standalone-baseline/run.sh postgresql
```

Final local checks: three single-backend builds with warnings denied; the CI feature union all-targets clippy;
44 notification tests passed (seven opt-in tests ignored); two pinned-method tests passed; BUS-05 13/13;
BUS-03 11/11; BUS-04 19 passed with two macOS local-TLS push skips; audience 1/1; JOB-04 14/14 with capture enabled;
harness tests 9/9. The BUS-04 healthy route window lasted 146.652 seconds (more than four maximum comparison periods):
zero type-17 frames outside the explicitly named KDF/account-deletion cases, which totaled ten across their sockets.
Its report of 56 additional HA frames also includes repeated anonymous approval answers; it is not an allowance for
56 vault refreshes. Ordinary frames remain checked separately. The five CI feature-set tests and four-database standalone matrix are delegated to final-head CI;
these are not claimed as locally rerun on this revision. SQLite full baseline: 132 passed, 75 backend skips, zero failures. PostgreSQL full run: 380 passed, 27 skips and two
missing-driver failures (the supplied binary lacked the SQLite feature required by those two exact tests). Rebuilding
the driver with explicit `sqlite,postgresql` and rerunning those two checks passed both. Thus all 382 selected PostgreSQL
checks passed across those invocations; the original full-run exit 1 is retained in the evidence. The pool-init recorder
defect did not occur. No unrelated test or expectation was changed to obtain those results. The opt-in `iam06` suite and real client profiles were not run.

The final Linux dropped-packet proof ran one repetition and used the final production source with an unoptimized test profile to lower build memory;
the native transport/fleet executable used test optimization level two. Database containers were configured at no more
than 2 CPU / 3 GiB. Linux builds were configured at 2 CPU / 4 GiB, native builds at one Cargo job and debug info disabled
(final PostgreSQL build maximum resident size 3.071 GB). Linux reports three visible CPUs although the container was
configured for two; visible CPU count is not presented as proof of a hard CPU quota. No above-limit run is known.
A first two-job optimized Linux build was killed within its 4 GiB limit; serial builds passed. Initial container DNS
failed and was corrected on that owned container. Initial audience setup omitted its proxy pair and was corrected;
initial BUS-03 expectations still assumed blanket gap refresh and were corrected to zero refresh for unchanged accounts.
No production fix was inferred from those harness failures. Old cooldown-removal and failed-read-as-gap mutant ideas
are behaviorally redundant with the grace/compare rules and are not counted as killed mutants.

### Mutants

The [33-result manifest](evidence/BUS-05/round2/mutants-complete-final.json) records **33 written, 33 killed, zero
survivors**. Each unit mutant first runs its exact unmodified test; the six lab mutants have the passing full scenario
run above as control. Selection exists only in test builds; shipping code cannot enable it.

| Production mutation | Killing test (exact unit name or lab scenario pattern) |
|---|---|
| `capture-missing` | `db::notification_edges::tests::coverage_is_commit_scoped_once_and_never_bridges_missing_steps` |
| `before-commit` | `db::notification_edges::tests::coverage_is_commit_scoped_once_and_never_bridges_missing_steps` |
| `retain-pending` | `db::notification_edges::tests::coverage_is_commit_scoped_once_and_never_bridges_missing_steps` |
| `consume-twice` | `db::notification_edges::tests::coverage_is_commit_scoped_once_and_never_bridges_missing_steps` |
| `merge-missing-step` | `db::notification_edges::tests::coverage_is_commit_scoped_once_and_never_bridges_missing_steps` |
| `scalar-cover` | `api::notifications::postgres::recovery::tests::recovery_edges_cannot_hide_an_earlier_loss_and_grace_cancels_covered_work` |
| `stash-no-retry` | `api::notifications::postgres::recovery::tests::recovery_edges_cannot_hide_an_earlier_loss_and_grace_cancels_covered_work` |
| `stash-ignore` | `api::notifications::postgres::recovery::tests::recovery_edges_cannot_hide_an_earlier_loss_and_grace_cancels_covered_work` |
| `cancel-noop` | `api::notifications::postgres::recovery::tests::recovery_edges_cannot_hide_an_earlier_loss_and_grace_cancels_covered_work` |
| `edge-ignore` | `api::notifications::postgres::recovery::tests::only_connections_accepting_the_certified_frame_advance` |
| `wire-edge-detached` | `api::notifications::postgres::recovery::tests::only_connections_accepting_the_certified_frame_advance` |
| `cover-rejected-queue` | `api::notifications::postgres::recovery::tests::only_connections_accepting_the_certified_frame_advance` |
| `stale-target` | `api::notifications::postgres::recovery::tests::recovery_pending_target_coalesces_and_cooldown_survives_another_change` |
| `postpone-target` | `api::notifications::postgres::recovery::tests::grace_and_coalescing_do_not_postpone_existing_work` |
| `no-grace` | `api::notifications::postgres::recovery::tests::grace_and_coalescing_do_not_postpone_existing_work` |
| `no-cap` | `api::notifications::postgres::recovery::tests::recovery_spreads_caps_coalesces_and_prunes_connections` |
| `missing-clock` | `api::notifications::postgres::recovery::tests::recovery_missing_account_is_changed_even_with_a_future_baseline` |
| `failed-read-empty` | `api::notifications::postgres::recovery::tests::failed_read_is_neither_an_empty_snapshot_nor_a_gap` |
| `gap-blanket` | `api::notifications::postgres::recovery::tests::unchanged_listener_gap_never_refreshes_the_fleet` |
| `stash-unbounded` | `api::notifications::postgres::recovery::tests::stash_overflow_falls_back_to_exactly_one_hint` |
| `stash-drop-newest` | `api::notifications::postgres::recovery::tests::stash_overflow_falls_back_to_exactly_one_hint` |
| `dispatch-stash-no-retry` | `api::notifications::postgres::recovery::tests::dispatch_retries_stashed_edges_newer_than_its_read_snapshot` |
| `coverage-never-sent` | `api::notifications::postgres::recovery::tests::covered_steps_are_sent_and_apply_on_receivers_without_a_client_frame` |
| `received-covered-ignored` | `api::notifications::postgres::recovery::tests::covered_steps_are_sent_and_apply_on_receivers_without_a_client_frame` |
| `audience-no-split` | `api::notifications::postgres::wire::coverage_tests::large_audience_edges_stay_inside_their_ordinary_frames` |
| `audience-fixed-chunks` | `api::notifications::postgres::wire::fallback_tests::a_large_payload_requires_smaller_audience_chunks_without_losing_edges` |
| `malformed-ignore` | `api::notifications::postgres::tests::malformed_envelope_requests_comparison_but_own_echo_does_not` |
| `non-forcing` | `periodic revision comparison repairs` |
| `coverage-error-response` | `response coverage excludes` |
| `approval-unapproved` | `never announces unapproved` |
| `approval-consumed` | `never announces unapproved` |
| `writer-check-skipped` | `writer admission refuses` |
| `no-restore-comparison` | `reset gap preserves` |

## CI reset-wait investigation after 3403167b

CI run 53327399550, fault job 165149822183, reset repetition four timed out in the forcing-revision waiter, before
any token refresh or subsequent `/sync`. The artifact proves the gap-detected and resubscribed predicates completed,
but its server-log allowlist removed bus diagnostics and it saved no received frames, so queued/dispatched/covered
state cannot be reconstructed. Delayed publication racing resubscription is the most likely explanation, demonstrated
below; **it is not proven to be the cause of that original CI failure**.

The test had treated a successful B HTTP response as proof that its NOTIFY had completed while A was disconnected.
The publisher is asynchronous: restoring A can instead let its ordinary cipher frame and coverage arrive before the
recovery grace expires. The old waiter discards that frame, waits exclusively for type 17 and times out even though
ordinary delivery correctly cancels recovery. The harness cache remains its initial pre-write snapshot because that
waiter never reaches its simulated token refresh and `/sync`; the original artifact cannot establish what an actual
client would have done with any discarded frame.

The deterministic regression holds B's publication until after A resubscribes, then releases it. It executes the old
forcing-only waiter for its full 60-second timeout, records the ordinary cipher frame and absence of type 17, then
verifies the same committed item revision by a real HTTP `/sync`. This is an observed retrieval, not an assertion that
queue delivery alone establishes cache correctness. Two maximum comparison cycles fit inside that observation:
`2 × (23 s period + 2 s read + 3 s grace + 0.1 s tick) = 56.2 s < 60 s`.

The corrected reset scenario keeps A's LISTEN blocked until the SQL proxy observes CommandComplete **and ReadyForQuery** for all three B NOTIFY
statements (cipher, anonymous approval, authenticated approval). The barrier bound is `3 × 2 s publication deadline +
2 s scheduling allowance = 8 s`; a missing completion fails by name rather than silently changing the fault being
exercised. The existing 30-second resubscription and 60-second end-to-end N2 bounds remain, as does the stricter
8-second immediate-restoration control in this small fixture; none was widened. Every repetition emits gap,
publication-barrier, subscription and received-frame diagnostics and explicitly asserts its disposition is `hinted`
or `ordinary`, never `neither`; the missed-publication scenario also continues to require type 17 and retrieval of R.
Only frame types and synthetic identifiers are retained, never keys, tokens or notification bodies. The safe server-log
allowlist now retains subscription loss/restoration and comparison-unavailable diagnostics.

Local final controls: **5/5 passed, zero timeouts, five hinted, zero neither**, with convergence from 2193.0 to 2540.8 ms. All five observed three complete broker publications while A remained unsubscribed. The deterministic regression passed once; five earlier CommandComplete-barrier controls also passed before the final ReadyForQuery tightening. Proxy tests passed 3/3, syntax and fmt passed. Logs, per-repetition frames/stages and original CI evidence are recorded in [the correction manifest](evidence/BUS-05/ci-reset/validation.json). Local application
processes run natively; only their database is configured for two CPUs, so these are **not** a hard two-CPU qualification.
The corrected forty-reset qualification **passed 40/40** on `b6bee4d1` in
[Actions job 165165096275](https://github.com/andrewreid/vaultwarden/actions/runs/53332153964/job/165165096275),
with Node/application children pinned to two CPUs and the covered-or-hinted assertion enabled for every repetition.
The existing database harness separately limits PostgreSQL to two CPUs. The workflow reset count is now five again;
other repeated scenarios remain at five. The console proof is retained in [the CI evidence](evidence/BUS-05/ci-cost/validation.json).

No production Rust changes accompany this correction. The two review notes above clarify the short adjacent-tick
burst after a slow comparison and the reduced dispatch rate during read timeouts. Mutant-hook placement, the six
additional surviving mutation ideas and folder-date clock skew remain follow-up work.

## CI fleet latency guard and evidence retention

The same `b6bee4d1` job passed the 1,500-socket fleet case but failed the 5,000-socket reference-lab maximum-latency
assertion. **Its actual before/during maxima and p99 values are unavailable.** The assertion printed only `actual: false`;
the numeric event was written only to the runner's timeline. The job reached its 45-minute limit before uploading
`fault-evidence`; the artifact API lists only `writer-evidence`, and downloading `fault-evidence` finds no match.
The full console contains no max/p99 metrics. Thus the only established latency fact is a maximum of at least
1,500 ms; neither a 1.6-second isolated sample nor several-second CPU starvation can be confirmed or ruled out.
This is an unresolved evidence gap, not a finding that the failure was harmless runner noise. The next CI numeric
summary must be considered before merging. Two Linux DROP repetitions completed in the console before cancellation;
the full five-repetition proof did not complete in that job.

| Cohort and environment | Hard ordinary-request latency gate | Recorded evidence |
|---|---|---|
| 1,500 sockets, CI or local | Maximum <1,500 ms | Overall and before/during maximum, p99, request counts and HTTP statuses |
| 5,000 sockets, local quiet reference lab | Maximum <1,500 ms | Same |
| 5,000 sockets, `CI=true` | p99 <5,000 ms in each nonempty before/during phase | Same; the maximum is reported without a single-sample gate |

The five-second CI guard detects sustained ordinary-request stalls with generous headroom over the quiet-host
reference. Isolated tail samples remain visible even when they do not fail that percentile gate. The existing
15-second individual HTTP deadline still fails hung requests. All correctness assertions remain at both sizes:
zero 503s, every ordinary request 200, at least twenty overlapping requests, no rejected client refresh, exact hint
count, retrieval of fixed R, bounded convergence, no repeated recovery hint and reconciled ledgers. The latency guard
runs after those checks, so a performance failure cannot skip them. The 1,500-client 60-second N2 gate remains;
5,000-client N2 remains an explicitly unqualified P0 load-test hand-off.

The safe numeric outside-workload event is now written to stdout as well as the artifact **before assertions**,
including phase maxima/p99, statuses, hints and rejected-refresh count. Five regression resets save approximately ten
minutes versus the forty-run qualification. The job timeout is now sixty minutes, allowing roughly twenty-five minutes
of margin over the prior duration after removing those extra resets; this is an estimate, not a timing guarantee.
The final evidence-upload step uses `always()` so failures/cancellation do not suppress it when the runner can still
execute cleanup steps. A hard runner termination can still prevent upload; the numeric console summary survives that
case. Only the pure latency-policy test was run locally for this correction; no cost measurement, database or build was run.

## DB-05/JOB-05 integration and matched runner diagnosis

Merged `origin/main` at `e5f9706a` (DB-05 key rotation and JOB-05 effects/retries). Request-account tracking and
notification capture coexist. Selected PostgreSQL `User::save` and `save_rotated` share a coverage wrapper; it locks
and reads the exact previous revision, captures the successful stored revision and promotes the edge only after COMMIT.
The selected flush locks and reads `(uuid, updated_at)` even for one account. DB-05's three-column authenticated
`RETURNING` and `is_replaced` refusal remain intact; coverage is recorded only after that refusal check. Key-copy
replacement uses the same flush. Main's fenced transactions for Send saves and attachment writes are retained;
only anonymous Send access retains its existing autocommit CTE and edge capture. Missing exact previous state never
certifies coverage: it remains subject to the forcing comparison backstop. No pacing or admission policy changed.

The production-path chain test now also checks profile save, rotation followed by the revision flush, key-copy
replacement, authenticated multi-account flush, stale-key save refusal and stale authenticated flush refusal.
Successful steps must produce exact previous/committed coverage once; refused changes must expose no committed edge.
These PostgreSQL tests and the merged-source build await CI; no heavy local build or database run was performed.

The once-only opt0 rerun of head `2be4bdfd` also failed ordinary availability at both fleet sizes. The two prior
samples, retained in [the diagnosis bundle](evidence/BUS-05/matched-diagnosis/validation.json), establish real HTTP 503s
from replica A. The label `rejectedRefreshes` counts the whole refresh-plus-sync task, not just token endpoint failures.
The token ledger proves some 503s; failures after token 200 cannot be attributed from those old artifacts because GET
sync outcomes were not saved. Old artifacts also lack CPU/event-loop measurements and discard checkout-stage logs.
Two- and four-second refusals are consistent with the lab's two-second acquisition deadline, but do not prove whether
semaphore, validation or SQL contention was responsible. Unique cohort user/device IDs exclude a single-account
refresh stampede. Neither the load generation nor the rejection definition changed in the preceding harness patch.

The next runner sample labels opt0 and opt2 separately. The existing functional job keeps both opt0 cohorts; a separate
job builds the matched opt2 test artifact (debug0, LTO off, codegen units 256, one build job) and runs both cohorts with
all correctness assertions unchanged. The separate job avoids consuming the functional job's timeout margin. Results
for this merged head are **pending**; neither profile is declared sound before those measurements.

Diagnostics now retain each token-refresh and sync status/duration separately, transport error names and revision
verification, raw outside-request durations, per-replica checkout failure counts and the previously emitted numeric
checkout log lines. The wave samples server process CPU seconds and PostgreSQL CPU percentage, harness CPU time,
event-loop utilization/lag and journal-worker diagnostics. Sampling starts asynchronously so it does not hold back
client hint consumers or create an initial request burst. Measurement failures are explicit records, never fabricated
zero CPU. Payloads, tokens, keys and SQL are excluded. No new production logging was added.

Pacing remains 60 hints/s per replica. A blind reduction to 30/s would give `23 + 3 + 1500/30 = 76 seconds` before read
and retrieval overhead, failing the 60-second N2 target. Any change to pacing or the final smoke/performance CI split
requires the matched-runner evidence and a subsequent decision; neither has been pre-empted here.

## Hand-offs

| Package | Required integration or measurement |
|---|---|
| CFG-05 PR 6 | Keep the bus inert until selection is owned there. Preserve baseline-before-registration, enable capture only for the selected adapter, route response coverage to it, and admit the revision session's deployment identity. |
| DB-05 | Its `.returning(replaced)` flush branch must return `(uuid, updated_at, replaced)` and feed the same edge capture; otherwise most writes become uncovered and healthy recovery cost returns. |
| DB-06 | Capture is additive to the flush and its existing scopes. Rebase shared transaction/flush changes without moving publication into SQL transactions. |
| REL / P0 load gate | Qualify realistic vaults, the true server capacity knee and 5,000-socket N2 convergence. Fixed 60/s is per replica; measure aggregate fleet load before activation. |
| BUS-01 follow-up | Correct unchanged-date item hint semantics without charging every healthy operation a BUS-05 recovery sync. |
| AVL-04 | Use subscription readiness and measured reconnect/convergence bounds; require writer fencing. |
| OBS-02 | Export listener loss/restoration, comparison failure, coverage omission, pending and dispatched recovery counts; report per-replica and aggregate forced-sync load. |
| IAM-05 | Qualify token refresh caused by forced sync, temporary storage failure and anonymous approval retrieval/restart. |
| NET-03 / LAB-01 | Qualify running socket clients, mobile push recovery and L1; current evidence is protocol and pinned-method testing. |
