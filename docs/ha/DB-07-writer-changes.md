# DB-07 · Writer changes through the deployment pool

This package changes only `Database::Deployment`. CFG-05 PR 4 still owns managed startup and selection. The ordinary
PostgreSQL, SQLite and MySQL/MariaDB startup paths do not select any of this behavior.

**Deployment precondition: infrastructure fences the previous writer, including existing sessions, before promoting
another writer.** The single application endpoint must route new sessions exclusively to the elected writer. A role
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
* PostgreSQL gets `idle_session_timeout=5s` and `idle_in_transaction_session_timeout=5s`. The database retires unused
  sessions without waiting for a checkout or r2d2's 30-second reaper. This also covers an idle checked-out handle.
  The settings run after custom initialization so that it cannot remove the retirement bound. PostgreSQL 14 or later
  is required for the idle-session setting; the lab pins PostgreSQL 18.7.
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
dependency, migration, provider selector, handler, worker or production startup caller changes.

## Exact safety windows

The bounds below distinguish rejection at checkout from the authority of an already executing request.

| Path | Idle pool connection | Already checked-out/active connection | What the lab observes |
| --- | --- | --- | --- |
| Clean switchover with old-session fencing | PostgreSQL closes it at fencing; otherwise unused sessions expire after 5 s of database-observed idle time | The old server closes its sessions before promotion. A held authorization lookup fails with IAM-04 503. No stale success after the fence | `held-authorization-fenced`, `writer-withdrawn`, `first-write-after-promotion` |
| Forced demotion with restart/stop | Same as clean switchover; checkout also rejects a live read-only server | A held COMMIT loses its connection. The uncommitted rows and revision roll back; the reply is ambiguous 503 and state is checked | `forced-demotion`, `ambiguous-commit-checked`, ledger comparison |
| Standby promoted while the old primary stays reachable from applications | An unused old session expires after 5 s, provided the old server can run its timers. A newly opened connection obeys the virtual endpoint | **Unbounded.** Continued traffic can keep an old session active indefinitely. Both the checkout check and the transaction preflight see a writable primary. Authorization and writes can succeed against its obsolete history | Deliberate `unfenced-split-brain` finding; stale authorization success and an acknowledged write absent from the promoted history |
| Previous writer returns as hot standby at the same endpoint | Checked before any authoritative read/write; recovery/read-only check refuses it | Real PostgreSQL re-entry as a standby requires a restart, which ended the former sessions. A newly checked-out handle cannot serve authoritative state from it | `old-standby-refused`, zero successful stale syncs, 503 mutation and later recovery |
| Live read-only server, no restart | Rejected at next checkout; untouched sessions expire after 5 s of idle time | A transaction preflight refuses new transactions. A read or transaction already past validation has **no finite authority guarantee** without fencing. Read-only settings do not revoke an existing read snapshot | An intercepted sync already holding its connection completes with 200 after read-only is enabled (`held-read-without-fence`); subsequent sync/write checkouts return 503 while a ping succeeds |

The idle bound is **5 seconds since the last statement**, not 5 seconds since authority loss. It does not apply while
the postmaster/host is paused, while a statement is executing, or when an endpoint terminates TCP and retains a dead
backend indefinitely. PostgreSQL's timer scheduling and host scheduling add observational uncertainty; the lab allows
2 seconds for observation and records the actual interval. The checkout caller has its independent ≤5 s deadline
(2 s in the lab), even when that timer or the validation query is frozen.

There is no client-side deadline around every `DbConn::run` operation. It returns arbitrary model types and does not
have a typed rejection channel; wrapping every query would require a separate driver/API change. A server/proxy that
keeps acknowledging TCP but never answers a query can still stall an already executing request. The endpoint/failover
system must bound or terminate those streams and fence old sessions. Otherwise stuck checkouts can consume the whole
bounded pool, and recovery after promotion is unverified until those sessions end. AVL-03 must not interpret the pool
check alone as commit readiness or permission to advertise a lagging/isolated application replica.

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
The archive excludes server logs. Decompress it with `gzip -dc docs/ha/evidence/DB-07/raw-ledgers-and-timelines.json.gz`.
The dedicated CI job repeats all twenty drills and uploads the uncompressed evidence directory.

## Mutation checks

`writer-mutants.mjs` writes each production mutation, rebuilds, runs its killing test, then restores the exact source
bytes and rebuilds the original executable. It first requires a passing baseline against its own disposable database.
Run it in a checkout with no concurrent edits or builds:

```sh
VW_DB07_MUTANT_REPORT=/tmp/db07-mutants.json node tools/fault-environment/writer-mutants.mjs
```

**16 written, 15 killed, 1 survivor, 0 invalid builds.** The first physical-role run timed out because the test barrier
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
| Disable idle-session timeout | Killed | `writer_session_contract`, setting/retirement check |
| Disable idle-transaction timeout | Killed | `writer_session_contract`, setting check |
| Remove outer transaction preflight | Killed | `writer_session_contract`, closure must not run after a read-only transition |
| Mark deployment handle standalone | Killed | `writer_session_contract`, same closure check |
| Return 500 for unavailable writer | Killed | `deployment_checkout_has_a_five_second_ceiling` |
| Increase acquisition ceiling to 50 s | Killed | `deployment_checkout_has_a_five_second_ceiling` |
| Extend a configured 2 s wait to the 5 s ceiling | Killed | `DB-07 planned`, held validation must answer within the configured bound |
| Keep the old 400 on lost COMMIT reply | Killed | `DB-07 planned`, before/after COMMIT cuts require the IAM-04 503 shape |
| Use standalone checkout for deployment pool | Killed | `DB-07 planned`, stalled validation deadline |
| Remove `pg_is_in_recovery` | Survived | No killing test; overlapping read-only evidence as described above |

The live session contract also measures 100 empty outer transactions on the held deployment connection and 100 on a
standalone connection, reporting p50/p95/p99. This isolates the added transaction preflight. It is a diagnostic local
latency comparison, not the FND-02 steady-load latency test. The preflight adds one SQL exchange per outer transaction;
a remote deployment therefore also pays its actual round-trip cost. No such query is added to standalone transactions.

## Compatibility

Standalone behavior remains unchanged: the existing pool manager, ping, configuration defaults, connection initialization,
semaphore/r2d2 waits, SQL statements, migration path, transaction error handling and model dispatch remain selected.
The new boolean fields do not change its wire or logging behavior. SQLite, MySQL/MariaDB and standalone PostgreSQL
do not get role checks, idle-session settings or shortened waits. Deployment mode deliberately adds these checks and
settings and returns IAM-04 503 on transaction outages. Startup still cannot select it without CFG-05 integration.

There is no schema/data migration to roll back. Reverting this package removes deployment retirement and deadline
protection; withdraw deployment traffic before doing that. Never use a downgrade to bypass the fencing requirement.
The lab's reseed is destructive only to its disposable old copy, after evidence capture; it is not a recovery procedure
for a real divergent database.

## Hand-offs

| Owner | Required connection |
| --- | --- |
| CFG-05 PR 4 | After admission, serialized migrations and credential conversion, open exactly `DbPool::open_deployment(&WriterUrl, deployment_id)`. Do not call the standalone `DbPool::open`/`from_config` for admitted deployment traffic. Use the same writer endpoint and trust binding for all PostgreSQL extensions. Keep positive bootstrap connection limits. No production startup wiring is included here. |
| CFG-05 / AVL-03 | Connect the database capability declaration to deployment guarantees only when fencing, authority and required copies are verified. Existing capability selection remains unchanged here; this package does not authorize activation by itself. |
| AVL-03/04 | Fence authoritative sync and writes on isolated/lagging application replicas. Role/read-only success is insufficient for readiness and does not prove required WAL copies. A blocked commit or dead stream must withdraw admission without a fleet restart loop. |
| IAM-05 | Repeat logout, disabled-user, membership and security-stamp portability at target load and with the supported client cohorts. This package proves the stamp path, not every revocation mechanism or concurrent refresh race. |
| LAB-01/02/03 | Supply an elected, fenced writer endpoint; enforce/measure synchronous durability and old-stream termination; repeat on independent hosts at FND-02 load with clock offsets and all applicable operation probes. |
| BUS-05 / JOB-06 | Recover dedicated subscriptions and worker sessions separately. This pool does not fence an independent listener or an old worker's external effects. |
