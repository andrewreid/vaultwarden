# DB-07 · Writer changes through the deployment pool

This package adds managed PostgreSQL migration admission and `Database::Deployment` pool failure behavior.
CFG-05 PR 4 still owns managed startup and selection. Ordinary PostgreSQL, SQLite and MySQL/MariaDB retain their SQL
and pool settings; the explicit listener parameter compatibility extension is documented below.

**Deployment precondition: infrastructure fences the previous writer, including existing sessions, before promoting
another writer. For a TCP-terminating proxy that acknowledges packets while its backend is gone, the proxy must also terminate the old application sessions within the failover budget.** The single application endpoint must route new sessions exclusively to the elected writer. A role
check cannot distinguish two writable primaries, a diverged clone carrying the deployment comment, or a primary that
has stopped meeting the required synchronous-copy rule. Promotion needs a verified recovery point. Neither a database
comment nor a successful ping proves authority or durability.

FND-02 remains **PROPOSED**. This package uses its P1 working targets: zero lost acknowledged SQL mutations, withdrawal
within 10 seconds, and API restoration within 60 seconds. The fault lab is one host, two application processes and two
real PostgreSQL postmasters in one container. It is a diagnostic pool qualification, not a P1/REL-01 release claim.
It does not reproduce FND-02's steady workload, independent failure domains, full operation-column matrix or client
cohorts. Target approval remains pending.

## Implementation and ownership

The endpoint is one virtual address, not a libpq host list. `WriterUrl` already admits exactly one host and requires
explicit endpoint trust; expanding that parser would change CFG-05's agreed connection matrix. Both authoritative
reads and mutations obtain `DbConn` from the same deployment pool. No standby read pool is introduced. A direct or
session-mode endpoint is required; transaction-mode pooling is not qualified.

`src/db/writer.rs` owns the deployment behavior:

* Each connection is checked after `DATABASE_CONN_INIT`, and r2d2 validates it on **every checkout** using
  `NOT pg_is_in_recovery()`, `transaction_read_only = off` and `default_transaction_read_only = off`. A read-only
  server that answers `SELECT 1` is rejected and r2d2 drops that connection. Driver details never enter pool errors.
* The deployment pool caps r2d2's `idle_timeout` at five seconds, retaining a smaller configured value. The
  fixed 30-second reaper retires a continuously pool-idle connection within at most 35 seconds. In pinned r2d2 0.8.10,
  `min_idle` does not exempt an idle connection from reaping; the pool replaces its minimum afterwards. An idle limit
  therefore gives the same idle-retirement interval as the earlier lifetime policy without retiring a recently used
  connection at each sweep. `max_lifetime` retains its existing 30-minute default. Checked-out handles are not reaped:
  healthy handlers can hold them across mail, SSO, icon, factor-provider or object-store calls.
  No PostgreSQL `idle_session_timeout` or `idle_in_transaction_session_timeout` is imposed: the no-external-work contract
  does not establish a five-second bound on every CPU or scheduling pause in a shipping transaction. The lab pins
  PostgreSQL 18.7. None of these deployment-specific idle settings apply to standalone pools.
* An outer `DbConn::transaction` checks the role once more, before `BEGIN` or the mutation closure. Nested operations
  retain their existing transaction. This adds one SQL exchange per outer deployment transaction. It prevents a held
  handle from starting a new transaction after its session has become read-only. It cannot fence a transaction that
  already passed the check, and there is no mutation retry.
* One monotonic acquisition deadline covers semaphore waiting, r2d2 waiting and the validation query. It is the lesser
  of `DATABASE_TIMEOUT` and **5 seconds**, rather than two serial waits. The HTTP caller times out independently of
  synchronous libpq validation. A timed-out/cancelled validation retains its semaphore permit until its blocking task
  exits; at most `DATABASE_MAX_CONNS` such tasks can exist. An abandoned checkout is dropped, not used by a request.
* Deployment transaction errors, including missing COMMIT replies, retain their typed database failure and pass through
  IAM-04's storage classifier. Retryable failures return HTTP 503, `Retry-After: 5` and
  `{"error":"temporarily_unavailable"}`. The application does not reconnect and replay the closure or COMMIT.

The small additive changes in `src/db/mod.rs` keep this state on the pool and its issued handles. No protected file,
dependency, migration, provider selector, API handler, job worker or production startup caller changes. The notification
URL adapter translates the one newly admitted parameter at its existing boundary.

## Exact safety windows

The bounds below distinguish rejection at checkout from the authority of an already executing request.

| Path | Idle pool connection | Already checked-out/active connection | What the lab observes |
| --- | --- | --- | --- |
| Clean switchover with old-session fencing | PostgreSQL closes it at fencing; otherwise pool-idle sessions retire within 35 s | The old server closes its sessions before promotion. A held authorization lookup fails with IAM-04 503. No stale success after the fence | `held-authorization-fenced`, `writer-withdrawn`, `first-write-after-promotion` |
| Forced demotion with restart/stop | Same as clean switchover; checkout also rejects a live read-only server | A held COMMIT loses its connection. The uncommitted rows and revision roll back; the reply is ambiguous 503 and state is checked | `forced-demotion`, `ambiguous-commit-checked`, ledger comparison |
| Standby promoted while the old primary stays reachable from applications | A pool-idle old session retires within 35 s. A checked-out handle does not expire merely by age. A newly opened connection obeys the virtual endpoint | **Unbounded.** Continued traffic can keep an old session active indefinitely. Both the checkout check and the transaction preflight see a writable primary. Authorization and writes can succeed against its obsolete history | Deliberate `unfenced-split-brain` finding; stale authorization success and an acknowledged write absent from the promoted history |
| Previous writer returns as hot standby at the same endpoint | Checked before any authoritative read/write; recovery/read-only check refuses it | Real PostgreSQL re-entry as a standby requires a restart, which ended the former sessions. A newly checked-out handle cannot serve authoritative state from it | `old-standby-refused`, zero successful stale syncs, 503 mutation and later recovery |
| Live read-only server, no restart | Rejected at next checkout; pool-idle sessions retire within 35 s | A transaction preflight refuses new transactions. A read or transaction already past validation has **no finite authority guarantee** without fencing. Read-only settings do not revoke an existing read snapshot | An intercepted sync already holding its connection completes with 200 after read-only is enabled (`held-read-without-fence`); subsequent sync/write checkouts return 503 while a ping succeeds |

The pool-idle bound is **35 seconds: a five-second idle limit plus r2d2's 30-second reaper interval**, not a
35-second authority lease. It applies only while the connection is back in the pool. A handle held by a request,
including one waiting without SQL, has **no finite age bound**. The corrected forced-demotion drill holds a sync
past a complete reaper interval on a live read-only server and records the successful read as a fencing-precondition
finding. The tested fast stop/restart and SIGKILL paths deliver a connection failure. A power loss or dropped network path may deliver no FIN/RST; the deployment TCP defaults described below detect that silent peer. A transaction preflight refuses a new write transaction
on a held read-only handle. It cannot revoke a read or transaction already past the check.

The lab allows two seconds for observation of idle reaping and records the actual interval. The checkout caller has
its independent ≤5 s acquisition deadline (2 s in the lab), even when validation is frozen. Each `get` has its own
deadline; it is not a whole-handler deadline.
The reaper must be able to run: a suspended process or saturated, blocked pool worker threads can delay idle
retirement. The measured interval is not a substitute for the infrastructure fence or an end-to-end request deadline.

There is no client-side deadline around every `DbConn::run` operation. It returns arbitrary model types and does not
have a typed rejection channel; wrapping every query would require a separate driver/API change. A server/proxy that
keeps acknowledging TCP but never answers a query can still stall an already executing request. The endpoint/failover
system must bound or terminate those streams and fence old sessions. Otherwise stuck checkouts can consume the whole
bounded pool, and recovery after promotion is unverified until those sessions end. AVL-03 must not interpret the pool
check alone as commit readiness or permission to advertise a lagging/isolated application replica.

## Migration admission and silent peers (review correction)

DB-07 owns writer checks in `bootstrap::postgresql_lock::in_turn`. `Turns` with `Incompatible::Refuse` is the existing
managed bootstrap contract. Inside each step transaction it verifies writer role before `try_lock`, then again after
acquiring the lock, including after a wait. A non-writer returns **`bootstrap::MigrationError::NotWriter`**: no migration
or conversion step ran; remain unready and reconnect/retry within the managed startup budget. A failed role query
returns `Unavailable`, not a terminal migration failure. `Incompatible::Warn` is standalone and executes no new SQL.
CFG-05 PR 4 maps `NotWriter` to waiting unready, for as many attempts as it gives an unavailable database; see
[its section 3](CFG-05-provider-selection.md#3-deployment-identity). Current/pending schema on a real standby and read-only primary, plus promotion during a lock wait, are tested.

Only `WriterUrl::for_libpq` adds missing defaults: `tcp_user_timeout=5000` milliseconds, `keepalives=1`,
`keepalives_idle=2`, `keepalives_interval=1`, `keepalives_count=3`. On Linux these bound an unacknowledged query or
failed keepalive exchange to approximately five seconds, with kernel/scheduling granularity; the caller's independent
five-second deadline remains necessary. Explicit URL values (including disabling keepalives or a longer timeout) stay
authoritative and can weaken recovery guarantees. The socket options are platform dependent: no five-second TCP
failure-detection claim is made for platforms that do not implement `TCP_USER_TIMEOUT`. Standalone URLs are untouched.
The deployment pool's r2d2 `connection_timeout` and default connect budget are also capped at five seconds (retain a
smaller configured budget); replacement backoff therefore no longer grows with the default `DATABASE_TIMEOUT=30`.
The review measured 10.3 s recovery after a 45 s outage at the old 30 s setting, versus 0.45 s at 2 s. Those are review
measurements of the superseded configuration, not new-policy timing results.

`writer-checkout.test.mjs` exercises actual five-second caller deadlines with `DATABASE_TIMEOUT=30`, shared queue
budgets, retained cancellation permits, the inner r2d2 timeout and the COMMIT result itself, before any later read can
hide an error. Its idle test returns a whole cohort just before a reaper pass and distinguishes a 20 s regression from
the 5 s limit; a standalone cohort must survive. The Linux-only silent-peer drill drops packets in both directions for
all ten old libpq socket tuples, stops/fences the writer, promotes its standby and keeps the endpoint unchanged. New tuples
reach the promoted writer; it records first success and holds the complete pool again. It requires Linux `ss` and
passwordless `sudo iptables`, runs in the dedicated CI job and is skipped on native macOS. This proves transport failure
recovery, not proxy backend health: an ACKing proxy must enforce the session-termination precondition above.

Admission now accepts and range-validates `keepalives_count` (0 through signed 32-bit maximum, as libpq accepts), and
preserves explicit values; `keepalives_retries` remains refused at this interface. The existing PostgreSQL notification
listener maps the count to tokio-postgres' `keepalives_retries`, including percent-encoded parameter names.
For zero it retains the listener's OS default, matching [libpq semantics](https://www.postgresql.org/docs/18/libpq-connect.html#LIBPQ-KEEPALIVES-COUNT); setting `TCP_KEEPCNT=0` directly is rejected by Linux. Other
parameters are preserved. Defaults added only by `for_libpq` are not present in the original URL seen by this listener.
**BUS-05 must supply equivalent bounded silent-peer detection/session termination for its long-lived listener**:
otherwise an acknowledged-but-dead stream can delay reconnect and notification hints indefinitely relative to failover
targets. This package does not qualify that independent listener's recovery.

For local Linux execution, `writer-silent-linux.py` supplies a consolidated fixture inside one owned Apple container
with `CAP_NET_ADMIN`, 4 CPUs and 6 GiB RAM. The initial 3 GiB compile thrashed while compiling Diesel;
the build was restarted with the larger permitted RAM limit, without swap or extra capabilities. Build the actual PostgreSQL test executable inside that guest; a native
macOS executable cannot test Linux socket options. The fixture uses two real postmasters, synchronous replication,
a virtual endpoint, the same production `writer_checkout_driver`, ten original sockets, an in-flight query, fencing
and promotion. It repeats three positive cases, then a negative control with explicit `tcp_user_timeout=0` and
`keepalives=0`, observing continued 503s and stranded capacity beyond the proposed 60-second restore target.
It performs no application mutation. Its raw pool outcomes, UTC/monotonic windows and executable digest are retained.
It requires PostgreSQL 18 binaries on PATH, Python 3, `iproute2`, `iptables`, a `postgres` OS user and root in its own
network namespace; it never changes the host's packet filters or any other container.

```sh
# Inside the resource-bounded Linux guest with the dependencies above:
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4
cargo test --locked --features postgresql --no-run --message-format=json > /tmp/db07-build.json
test_bin="$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="vaultwarden" and .profile.test) | .executable' /tmp/db07-build.json)"
python3 tools/fault-environment/writer-silent-linux.py "$test_bin" /tmp/db07-silent-results.json
```

The [local Linux raw outcomes](evidence/DB-07/linux-silent-peer.json) record three successful repetitions and the
negative control on PostgreSQL 18.7 / Linux 6.18.62. The guest was configured for 4 CPUs and 6 GiB; its reported CPU
and memory totals, source snapshot, source hashes, executable digest and harness digest are in that file. All ten
old socket tuples were blackholed in both directions before fencing and promotion. The endpoint accepted new tuples
throughout; no application or test-driver restart was used for recovery.

| Local Linux repetition | First successful checkout from fault | All ten pool slots held successfully from fault | In-flight query failure from query start |
| --- | --- | --- | --- |
| 1 | 5.075 s | 5.759 s | 5.119 s |
| 2 | 5.094 s | 5.607 s | 5.126 s |
| 3 | 5.034 s | 5.838 s | 5.131 s |
| TCP protections explicitly disabled | No success in 65.576 s; 22 checkouts returned 503 | Zero released capacity during observation | Still blocked at the end of observation |

The failing query started shortly before the fault, so its duration and fault-relative checkout times use different
origins, preserved in the raw outcomes. Some caller deadlines expired while their validation tasks remained blocked
for the remaining TCP detection interval; the complete capacity was available by 5.838 s from fault. Five seconds is
the independent caller budget, not a promise that every kernel timeout fires at exactly that millisecond. These are
pool-level Linux transport measurements, not full API workload qualification or a claim for non-Linux socket stacks.
The negative-control process was deliberately killed after recording the stuck state, and its packet rules were removed.

FND-02 remains PROPOSED: it allocates two seconds to acquisition and five seconds to a reply. The current pool allows
up to five seconds **per `get`**. An authentication guard and handler each acquiring a connection can spend approximately
10 seconds just acquiring, plus query/handler time; repeated acquisitions or stalled SQL make the full handler bound
larger or unbounded. Thus this is a bounded pool wait, **not compliance with those proposed per-request targets**.
Target approval/reconciliation belongs to FND-02/AVL-03; neither target is silently changed here.

Existing `util::retry` can retry non-transactional writes such as `Device::save` up to ten times on the same handle,
adding about 4.5 seconds before returning an error. There is no automatic mutation replay on a replacement writer.
Changing those retries is handed to DB-05/IAM-05: deployment outages should bypass futile same-handle retries after a
typed connection loss, with mutation/state ambiguity preserved. This package leaves that shared standalone helper alone.

## Reproduction and evidence

Build with the repository toolchain. On macOS use Apple's native container system and the installed libpq. The lab
uses no real client profile, shared database, failover manager or opt-in IAM-06 suite.

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4
export PQ_LIB_DIR=/opt/homebrew/opt/libpq/lib # macOS only
export VW_CONTAINER_CPUS=2 VW_CONTAINER_MEMORY=1536M
cargo test --locked --features postgresql --no-run --message-format=json > /tmp/db07-build.json
export VW_BASELINE_TEST_BIN="$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="vaultwarden" and .profile.test) | .executable' /tmp/db07-build.json)"
export VW_FAULT_EVIDENCE_DIR=/tmp/db07-evidence
node --test tools/fault-environment/writer-changes.test.mjs
```

Default: five repetitions of planned switchover, forced demotion with an open transaction, writer SIGKILL/promotion,
and the explicitly unsafe split-brain control. `VW_DB07_REPETITIONS=1` is a smoke run, not a five-repetition result.
Use `--test-name-pattern='DB-07 planned'` for one scenario. Each supported scenario records a 30-second restore window
with one actual cipher write and authoritative sync/readback per second, alternating replicas.

The lab extends the existing resource-bounded database runtime with a second port and a shell supervisor so killing
one postmaster does not also kill its peer. `writer-pair.mjs` uses `pg_basebackup`, streaming replication,
`synchronous_standby_names='*'` and `synchronous_commit=on`. It waits for the candidate's received WAL to be replayed
before promotion. Every pre-switch acknowledged revocation therefore exists on the candidate. With asynchronous
replication that guarantee does not hold: lost revocations are data loss and require the FND-01 loss decision.

After losing one member of this two-member lab, the promoted writer temporarily runs with one copy. This is explicitly
recorded as `single-copy-lab-only`, not the P1 durability rule. The old node is reseeded as a hot standby only after the
old-side outcome has been recorded. LAB-01 needs enough eligible copies to retain its acknowledged-copy rule through
failure; restoring API service by silently relaxing that rule is not qualified here.

Evidence is the load generator's off-system, fsynced offer/attempt/response ledger plus UTC and monotonic timelines.
All application mutations and synthetic operator revocations are tracked. A missing reply is 503/ambiguous, never
proof of rollback. Cutting before COMMIT must yield `ambiguous-absent`; cutting after COMMIT must yield
`ambiguous-present` with exactly one marker. The ledger is reread from disk and reconciled against the new writer and
the returned standby. Missing offers/outcomes/seals, duplicates, lost acknowledgements and unexpected partial effects
fail the drill. The unsafe control records and compares **both histories before discarding either** and requires the
new-authority comparison to fail with an acknowledged loss. Its expected detection is a test pass; the topology is a
recorded failure of the deployment precondition.

`writer-evidence.mjs` requires five complete, unique repetitions of every scenario and refuses incomplete evidence:

```sh
node tools/fault-environment/writer-evidence.mjs /tmp/db07-evidence docs/ha/evidence/DB-07
```

It preserves the raw off-system ledgers and timelines in a compressed JSON archive alongside the readable results.
The archive excludes server logs. Decompress an archive with `gzip -dc <path>/raw-ledgers-and-timelines.json.gz`.
The dedicated CI job repeats all twenty drills and uploads the uncompressed evidence directory.

## Recorded results and evidence scope

The review correction round also passed [four native fault rechecks](evidence/DB-07/review-native-recheck/results.json)
with [raw ledgers/timelines](evidence/DB-07/review-native-recheck/raw-ledgers-and-timelines.json.gz), including the four
migration refusals and migration reconnect after promotion while waiting. That immutable test executable is identified
by source and binary hashes; subsequent URL-allocation lint changes preserve the generated bytes and are exercised by
the separate Linux and final native checks. The earlier retirement-policy observations below remain historical rather
than being relabelled as new measurements.

The final idle-only version was rechecked once for each fault: **4/4 passed**. [Idle-policy results](evidence/DB-07/idle-timeout-retirement-recheck/results.json) and the
[raw ledgers and timelines](evidence/DB-07/idle-timeout-retirement-recheck/raw-ledgers-and-timelines.json.gz) identify the
tested source and record all observations. Use `writer-evidence.mjs <input> <output> --recheck` to collate this scope.
The intermediate five-second maximum-lifetime policy also passed four drills; its
[results](evidence/DB-07/pool-max-lifetime-recheck/results.json) and
[raw archive](evidence/DB-07/pool-max-lifetime-recheck/raw-ledgers-and-timelines.json.gz) remain historical evidence,
not the final idle-only policy's measurement.

The earlier five-repetition series passed all 20 tests before the retirement policy changed. Its
[results](evidence/DB-07/before-pool-only-retirement/results.json) and
[raw evidence](evidence/DB-07/before-pool-only-retirement/raw-ledgers-and-timelines.json.gz) remain explicitly labelled
**before pool-only retirement**: those runs used the superseded five-second PostgreSQL idle timers. They are not
evidence for the final idle-retirement mechanism or healthy held-handle behavior. Subsequently, Linux CI on `bb2c7251` ran five repetitions of the final idle-only policy: **20/20 passed**,
with 510 acknowledged supported scenario writes present and none lost (enrollment counted separately).
[CI results](evidence/DB-07/ci-bb2c7251/results.json) and
[raw ledgers/timelines](evidence/DB-07/ci-bb2c7251/raw-ledgers-and-timelines.json.gz) were retrieved from the
[writer-evidence artifact](https://github.com/andrewreid/vaultwarden/actions/runs/53254394747/artifacts/18449382460).
This predates the migration/TCP review corrections below; it is not evidence that the silent-peer correction passed.

Measured on macOS 27.3 arm64, Rust 1.100.1, Node 24.15.0, libpq 19.0 and PostgreSQL 18.7, using the debug build with
debug information disabled, two Rocket workers per replica, two pool connections per replica and a two-second
acquisition setting. Both database members share one 2-CPU/1536-MiB container and one host failure domain.

| Idle-policy diagnostic before review corrections | Observed | Working target / interpretation |
| --- | --- | --- |
| Three simultaneous requests with checkout validation held | 2.004–2.006 s to IAM-04 503 | Configured acquisition limit 2 s, plus scheduling/HTTP overhead |
| Original sessions retired while idle in the pool | 24.281–27.199 s | Configured maximum 35 s plus 2 s observation allowance |
| Healthy checked-out handle and open transaction idle for 6 s each | Both succeeded | No arbitrary server idle timer; checked-out handles are not age-reaped |
| Held sync released on a live read-only server | HTTP 200 after 35.204 s | Finding: in-use handles have no finite authority lease; fencing is required |
| Writer-fault withdrawal in the supported fenced paths | 2.284–3.219 s | FND-02 proposed ≤10 s |
| First successful write, measured from promotion start | 0.337–2.770 s | Diagnostic recovery measurement |
| First successful write, measured from fault | 2.622–5.989 s | FND-02 proposed API restore ≤60 s |
| Start of each 30 s write/sync restore window | 9.120–13.408 s after fault; 90/90 probes succeeded | Only Write and authoritative sync/read-back, not every FND-02 operation column |
| Supported mutation reconciliation | 114 acknowledged operations present, including 12 enrollment writes; 3 ambiguous-present and 13 ambiguous-absent; no duplicates or phantom creates | Zero acknowledged SQL loss for the tested process-failure paths |
| Revocation on first authorization through the new writer | Both replicas refused the pre-switch stamped token immediately | Synchronous WAL durability plus replay verification; no asynchronous-replication claim |
| Unfenced promotion and returning stale primary | Two acknowledged creates absent from the new history; stale authorization succeeded | Expected detection of an invalid topology, not a safe-failover pass |

The added transaction preflight's 100-operation diagnostic measured p50 1.813 ms / p95 35.590 ms / p99 95.147 ms for the
deployment handle, versus 0.898 / 5.704 / 15.027 ms for the held standalone handle. The local median difference was
0.915 ms. These are one uncontrolled-host sample per path, not steady-load percentiles or a remote-site latency claim.

## Default-pool TLS and churn cost

The idle retirement policy uses `idle_timeout`, rather than a five-second `max_lifetime`, because both bound continuously
pool-idle sessions to the same 35-second reaper window. A maximum lifetime would also recycle recently used
connections on a reaper pass. The idle-only policy preserves those connections while still retiring unused sessions;
its minimum idle sessions can expire and be replaced again, so its connection cost is not zero. Standalone retains
its configured idle timeout and the existing maximum-lifetime default.

These cost samples predate the migration/TCP correction; the idle policy is unchanged. They are not a new TLS failover qualification.
The [standalone results](evidence/DB-07/tls-cost-standalone.json),
[deployment results](evidence/DB-07/tls-cost-deployment.json) and
[raw timeline/setup-ledger archive](evidence/DB-07/tls-cost-raw-ledgers-and-timelines.json.gz) record separate runs of
the **same final executable**, selecting the two pool modes through the test-only entry point. Each replica uses the
default maximum 10/minimum 2 pool, two Rocket workers, and a 30-second configured acquisition setting (the deployment
caller still caps it at five seconds). TLS uses `verify-full` and a private test CA through the loopback virtual
endpoint. Each run first fills both pools to 20 verified TLS sessions, then issues 20 authoritative sync requests/s
for 120 seconds, alternating replicas. The dataset is one synthetic personal account with an empty vault.

| Diagnostic | Standalone pool | Deployment pool |
| --- | --- | --- |
| 100 new TLS connections, p50 / p95 / p99 | 7.221 / 8.643 / 9.158 ms | 7.682 / 9.343 / 10.414 ms |
| Successful new TLS backend PIDs during the 120 s steady window | 0; 0/min | 24; 12/min across both replicas, 6/min per replica on average |
| 2,400 steady sync requests, p50 / p99 | 10.229 / 16.209 ms | 11.951 / 24.975 ms |
| Steady responses | 2,400 HTTP 200; zero errors | 2,400 HTTP 200; zero errors |
| Original cohort remaining after a fully idle interval | All 20 remained after 35.076 s | All 20 retired within 28.114 s, including minimum idle connections |
| 40 simultaneous sync requests after that interval, p50 / p99 / maximum | 40.818 / 55.537 / 55.537 ms | 79.528 / 94.252 / 94.252 ms |
| Post-idle responses | 40 HTTP 200; zero errors | 40 HTTP 200; zero errors |

The reaper can remove a whole unused cohort together; r2d2 asynchronously replenishes the minimum and grows toward
the maximum for the following burst. That burst's full HTTP time includes acquisition and TLS handshakes. It remained
well below the five-second deployment acquisition ceiling in this healthy local run. The separate frozen-validation
drill proves the bounded failure response when a new writer cannot answer. Successful reconnect counts come from
backend-PID snapshots every five seconds plus the final snapshot; they exclude initial connections and do not count
failed attempts. Minimum replenishment and transient request concurrency explain why the observed cost depends on
load as well as the configured pool size.

The observed steady p50 increase was 1.722 ms and p99 increase 8.766 ms. These sequential, uncontrolled-host diagnostic
samples include checkout validation and full sync work; they do not isolate all latency causes or establish an FND-02
latency regression budget. The transaction-preflight diagnostic above measures a different path. TLS connection cost
is local, not intersite. The failover drills themselves use cleartext only inside the disposable lab; a combined TLS
failover qualification remains with LAB-01/REL-01.

```sh
VW_FAULT_EVIDENCE_DIR=/tmp/db07-cost node tools/fault-environment/writer-pool-cost.mjs standalone /tmp/db07-standalone.json
VW_FAULT_EVIDENCE_DIR=/tmp/db07-cost node tools/fault-environment/writer-pool-cost.mjs deployment /tmp/db07-deployment.json
```

These commands also need the build/test-binary and resource environment from the reproduction section. They are
sequential and each owns one disposable PostgreSQL server; their setup mutations reconcile in the ledger.

## Validation

The [correction-round manifest](evidence/DB-07/review-corrections.json) records the final feature results, baseline
counts, direct contracts and source/log hashes. The [earlier manifest](evidence/DB-07/validation.json) remains historical.
All checks below passed locally; feature groups match CI, run with the native test/dev profiles and debug information
disabled. The Linux CI profile and MSRV still need their normal hosted checks.

| Check | Result |
| --- | --- |
| `cargo test --locked --features sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode` | Main binary: 292 passed, 33 ignored; integration suites: 41 passed |
| `cargo test --locked --features sqlite,mysql,postgresql` | Main binary: 284 passed, 33 ignored; integration suites: 41 passed |
| `cargo test --locked --features sqlite` | Main binary: 255 passed, 3 ignored; integration suites: 38 passed |
| `cargo test --locked --features mysql` | Main binary: 206 passed, 3 ignored; integration suites: 22 passed |
| `cargo test --locked --features postgresql` | Main binary: 231 passed, 32 ignored; integration suites: 23 passed |
| Workspace/all-target clippy, all CI features, `-D warnings` | Passed |
| Standalone SQLite baseline | 114 passed, 32 skipped, zero failed |
| Standalone MariaDB baseline | 115 passed, 31 skipped, zero failed |
| Standalone MySQL baseline | 115 passed, 31 skipped, zero failed |
| Standalone PostgreSQL baseline | 291 passed, 31 skipped, zero failed |
| Deployment-pool admission, selected live test with all-backend test executable | Passed; identity/role admission remains fail-closed |
| Ledger and PostgreSQL proxy unit tests | 5 passed, zero failed |
| Format, changed-file spelling, Node syntax, shell runners, Docker pair compose configuration | Passed |

The correction-round standalone baselines used the all-backend standard executable. SQLite, MariaDB and MySQL
passed their complete baseline runs. PostgreSQL passed its quiet complete recheck after PR #47's main merge and the
recorder correction: 291 passed, 31 skipped, zero failed; [raw resource/activity observations](evidence/DB-07/quiet-postgresql-raw.json.gz).
The prior failed run, focused recheck and forty-run investigation remain recorded separately above. Skips include
optional slow/WebSocket/oversize cases, Linux-only checks, optional test-binary entry points and cases for another
backend. Ignored writer contracts were exercised explicitly. No real client profile or opt-in IAM-06 suite was used.

## Mutation checks

`writer-mutants.mjs` writes each production mutation, rebuilds, runs its killing test, then restores the exact source
bytes and rebuilds the original executable. It first requires a passing baseline against its own disposable database.
Run it in a checkout with no concurrent edits or builds:

```sh
VW_DB07_MUTANT_REPORT=/tmp/db07-mutants.json node tools/fault-environment/writer-mutants.mjs
```

**Current mutation definitions: 23; killed: 22; survived: 1; invalid current definitions: 0.**
The [mutation report](evidence/DB-07/mutants.json) preserves the run provenance. One initial COMMIT-swallowing attempt
failed the discard lint; the corrected `drop(committed)` definition compiled and was killed. That invalid attempt is not
counted as a kill. Thirteen unchanged definitions retain
original evidence. The initial-connection and transaction-body definitions were checked after removing the server
timers; the idle-timeout definition was checked again after the final idle-only correction. The historical lifetime
and server-timer definitions are not counted as additional current mutations. The first physical-role run timed out because the test barrier
matched the removed SQL clause; that result was unverified, not a kill. The barrier was decoupled and bounded, and the
mutant was rerun. Its actual result was survival. The remaining current/default read-only checks rejected the tested
stock PostgreSQL standby. The explicit recovery check remains defense in depth; no claim is made that these tests
distinguish every server speaking the PostgreSQL protocol.

| Production mutation | Result | Killing test |
| --- | --- | --- |
| Replace checkout validation with a ping | Killed | `writer_session_contract`, checkout on a retained read-only connection |
| Ignore current transaction read-only state | Killed | `writer_session_contract`, `BEGIN READ ONLY` |
| Ignore default transaction read-only state | Killed | `writer_session_contract`, explicit read/write transaction with a read-only default |
| Accept either role | Killed | `writer_session_contract`, read-only refusals |
| Refuse the writable role | Killed | `writer_session_contract`, initial connection |
| Skip initial connection role check | Killed | `writer_session_contract`, initialization on a read-only connection |
| Extend deployment idle limit to the configured ten-minute value | Killed after correction | `DB-07 planned`, idle sessions must retire within 35 s plus observation allowance |
| Keep 400 on a transaction-body connection loss | Killed after correction | `DB-07 planned`, cut before the cipher INSERT requires IAM-04 503 and no COMMIT |
| Remove outer transaction preflight | Killed | `writer_session_contract`, closure must not run after a read-only transition |
| Mark deployment handle standalone | Killed | `writer_session_contract`, same closure check |
| Return 500 for unavailable writer | Killed | `deployment_checkout_has_a_five_second_ceiling` |
| Increase acquisition ceiling to 50 s | Killed | `deployment_checkout_has_a_five_second_ceiling` |
| Extend a configured 2 s wait to the 5 s ceiling | Killed | `DB-07 planned`, held validation must answer within the configured bound |
| Keep the old 400 on lost COMMIT reply | Killed | `DB-07 planned`, before/after COMMIT cuts require the IAM-04 503 shape |
| Use standalone checkout for deployment pool | Killed | `DB-07 planned`, stalled validation deadline |
| Remove `pg_is_in_recovery` | Survived | No killing test; overlapping read-only evidence as described above |
| Remove the actual acquisition ceiling while retaining the five-second constant | Killed | `writer-checkout`: configured timeout 30 s, validation held by an ACKing proxy |
| Give each queue its own deadline | Killed | `writer-checkout`: three seconds in semaphore plus held validation; mutant answered after 8.003 s |
| Release the permit before blocking validation finishes | Killed | `writer-checkout`: mutant exposed two free permits, expected zero |
| Replace remaining-budget r2d2 wait with `get()` | Killed | `writer-checkout`: raw pool occupied and three-second semaphore delay; mutant retained the permit after the caller deadline |
| Swallow the COMMIT error | Killed after correcting an invalid discard expression | `writer_commit_result`: closure returns Ok; its transaction result must be 503 before any later model read |
| Apply the idle cap to standalone | Killed | `writer-checkout`: both original standalone sessions must survive the idle interval |
| Set deployment idle limit to 20 s | Killed | `writer-checkout`: return the cohort before the first reaper pass; the 20 s limit misses the required pass |


The live session contract proves a healthy checked-out handle survives six seconds idle and a six-second idle transaction. It also measures 100 empty outer transactions on the held deployment connection and 100 on a
standalone connection, reporting p50/p95/p99. This isolates the added transaction preflight. It is a diagnostic local
latency comparison, not the FND-02 steady-load latency test. The preflight adds one SQL exchange per outer transaction;
a remote deployment therefore also pays its actual round-trip cost. No such query is added to standalone transactions.

## Standalone compatibility investigation

The first post-review PostgreSQL baseline reported a 15 s SQL-client watchdog timeout and two mutation-boundary
replays that could not find recorded initialization statements. Neither was classified from that run alone.
The two failed parent cases then passed in isolation (87 tests). PR #47's harness fixes were merged from main before
the comparative runs; no application workaround was introduced.

The [comparison summary](evidence/DB-07/standalone-comparison.json),
[raw traces/resource and activity samples](evidence/DB-07/standalone-comparison-raw.json.gz) and
[controller source](evidence/DB-07/standalone-comparison-runner.mjs) preserve 20 alternating whole-file repetitions
per executable, with the same harness, 2-CPU/1536-MiB database limit and no concurrent own build/database matrix.
`consistency.test.mjs` retains its four-way case concurrency. Captures were taken **before** correcting the recorder.

| Binary | Whole-file repetitions | Runs with initialization in a recorded mutation | Captured initialization statements / new connections | Failed runs |
| --- | --- | --- | --- | --- |
| Main `48cc9e84` | 20 | 6 | 12 / 6 | 6, all initialization replay assertions |
| Head build `ddaa8f91` | 20 | 2 | 4 / 2 | 2, all initialization replay assertions |

Each run records three mutation windows. This is an observed sample, not a statistical equivalence or population-rate
claim. A preliminary focused boundary-only series passed 20/20 per binary with zero initialization captures; omitting
the file's concurrent work did not reproduce the failure. Occurrence on main establishes that the recorder could
mistake background pool maintenance for an application statement. The correction excludes exactly `SET TIME ZONE 'UTC'`
and `SET CLIENT_ENCODING TO 'UTF8'` from mutation fault targets. CFG-05 PR 4 removed the diagnostic capture of the comparison afterwards. It keeps every
application data/revision statement and COMMIT as an interruption boundary.

Independent existing tests ran on **both** freshly built executables: `defaults_of_the_pool`, `configured_pool` and
`the_pool_connects_with_the_url_for_libpq` all passed. The added live PostgreSQL getter check passed on head as well.
The shared standalone builder has maximum/minimum 10/2, idle timeout 600 s, maximum lifetime 1800 s and connection
timeout 30 s. Configured values 7/3, 11 s idle and 13 s connection timeout remain unchanged. URL instrumentation asserts
that standalone receives its configured URL byte-for-byte, without deployment additions. Inspection confirms why:
`open` passes no deployment ID, the two caps select the unchanged configured durations when that ID is absent,
`max_lifetime` is never overridden, and `Database::Standalone` establishes its original URL directly. The dedicated
standalone-idle mutant is killed by the live retirement test.

The original `psql` command was sent SIGTERM by `database.mjs`'s 15,000 ms `execFile` watchdog (code 143 / `killed=true`),
not identified as an OOM kill. No database utilization/activity telemetry was retained for that initial failure, so
**database starvation cannot be established**. The initial baseline overlapped owned compile/cache activity; overlap
alone does not prove causation. The forty full-file comparative runs retained resource and redacted wait/blocker samples
and had no SQL-client watchdog timeout. The full PostgreSQL baseline then passed after the recorder correction with no
other own build or database matrix running: 291 passed, 31 skipped, zero failed. Its resource/activity samples and result
are retained in the correction manifest and raw archive.

## Compatibility

Standalone behavior remains unchanged: the existing pool manager, ping, configuration defaults, connection initialization,
semaphore/r2d2 waits, SQL statements, migration path, transaction error handling and model dispatch remain selected.
The new boolean fields do not change its wire or logging behavior. SQLite, MySQL/MariaDB and standalone PostgreSQL
do not get role checks, a shortened idle timeout or shortened waits. Deployment mode deliberately adds these checks and
pool-idle retirement and returns IAM-04 503 on transaction outages. Only a managed server selects it, since CFG-05 PR 4.

The only listener compatibility extension is explicit `keepalives_count`: the existing PostgreSQL notification
boundary now translates that libpq spelling to tokio-postgres' equivalent setting. Previously it refused that spelling.
Already accepted standalone listener URLs retain their existing settings; no new transport default is injected there.
This deliberate narrow extension prevents an admitted managed URL from failing later in the current listener.

There is no schema/data migration to roll back. Reverting this package removes deployment retirement and deadline
protection; withdraw deployment traffic before doing that. Never use a downgrade to bypass the fencing requirement.
The lab's reseed is destructive only to its disposable old copy, after evidence capture; it is not a recovery procedure
for a real divergent database.

## Hand-offs

| Owner | Required connection |
| --- | --- |
| CFG-05 PR 4 (done) | Use `Turns(Incompatible::Refuse)` for serialized migrations and conversions; map `MigrationError::NotWriter` to waiting/unready and reconnect within the startup deadline. Then open exactly `DbPool::open_deployment(&WriterUrl, deployment_id)`. Do not call the standalone `DbPool::open`/`from_config` for admitted deployment traffic. Use the same writer endpoint and trust binding for all PostgreSQL extensions. Keep positive bootstrap connection limits. |
| CFG-05 / AVL-03 | CFG-05 owns `src/provider.rs` Writer capability declarations in PR 5/6. DB-07 supplies checkout/pre-transaction writable-role checks, bounded acquisition/transport defaults and pool-idle retirement; it does not establish fencing, election or synchronous-copy durability. Declare only with those external guarantees verified. BUS-05 remains blocked in release builds until the declaration is wired. Existing capability selection remains unchanged here; this package does not authorize activation by itself. |
| AVL-03/04 | Fence authoritative sync and writes on isolated/lagging application replicas. Role/read-only success is insufficient for readiness and does not prove required WAL copies. A blocked commit or dead stream must withdraw admission without a fleet restart loop. |
| IAM-05 | Repeat logout, disabled-user, membership and security-stamp portability at target load and with the supported client cohorts. This package proves only a security stamp set by direct SQL. Device/session removal, membership revocation, API keys and concurrent refresh races are not covered here; IAM-05 owns them. |
| LAB-01/02/03 | Supply an elected, fenced writer endpoint; enforce/measure synchronous durability and old-stream termination; repeat on independent hosts at FND-02 load with clock offsets and all applicable operation probes. |
| BUS-05 / JOB-06 | Recover dedicated subscriptions and worker sessions separately. This pool does not fence an independent listener or an old worker's external effects. |
