# JOB-03 Persist due runs and claim them atomically

The PostgreSQL job store provides durable, shared, conditional claims through the JOB-02 interface. The
scheduler still dispatches each job independently. The default server still uses the local scheduler.
See [JOB-02](JOB-02-job-store.md), [DB-03](DB-03-serialized-migrations.md) and
[CFG-05](CFG-05-provider-selection.md).

## Schedule and claim transaction

- Each job has a stable text key. `job_schedule_cursors` stores the UTC time through which the schedule
  has been evaluated. `job_runs` stores the job, UTC occurrence, optional partition and current owner.
  The unique expression index makes two missing partitions collide and distinguishes a missing partition
  from every named partition, including an empty name. It works on PostgreSQL versions before 15.
- Each poll takes a row lock on its job's cursor with `FOR UPDATE SKIP LOCKED`. A missing cursor is
  initialized from the writer's clock using `INSERT … ON CONFLICT DO NOTHING`, with no run on
  initialization. A worker that encounters a locked cursor also returns without a claim.
- The poll picks the latest UTC occurrence after the cursor and through the writer's
  `clock_timestamp()`. It inserts and claims that run with
  `INSERT … ON CONFLICT DO NOTHING RETURNING generation`, then advances the cursor through the
  observed time in the same transaction. Earlier occurrences in that window are skipped. A poll with
  nothing due leaves the cursor untouched. Explicit claims of the same run use the same unique index.
- The claim is returned after commit. All database work uses the admitted application pool and Diesel
  with a short read-committed transaction. The cursor lock covers only the claim, so it cannot span
  a handler, mail submission or file operation. No locks span jobs or active partitions. Current
  handlers register unpartitioned schedules.
- A current claim has no outcome. Completion and failure update only a current row with the same
  run identity, owner and generation. A finished row retains those fields and its outcome. Renew
  checks that a claim is current, and recovery returns no work at this stage. The store declares
  `Durable`, `Shared` and `Conditional`. `Fenced` requires the lease and write checks in JOB-04.

[JOB-04](JOB-04-leases.md) has since added expiry, renewal, takeover and `Fenced`. This document describes the store
before it.

## Timing and failures

Replica wall-clock skew contributes zero to occurrence selection. With a reachable writer and an eligible
worker polling regularly, a new occurrence is considered within one healthy poll interval, 30 seconds by
default, plus pool and transaction latency. A worker that skips a locked cursor can try again on its next
poll. The writer's clock still determines how that schedule relates to real UTC. A backward clock step
leaves cursors intact until the writer passes the next due occurrence. A forward step can coalesce work in
the skipped interval. Existing handlers still use their process clocks to decide which records to handle.

The first fleet poll initializes a new cursor. A replacement worker resumes an existing cursor and
coalesces its elapsed window into at most one run. The persisted cursor cannot distinguish a slow poll
from a whole-fleet restart, so shared polling consistently uses the latest due occurrence. JOB-01 and
JOB-02 characterize standalone behavior, where pre-start occurrences are skipped and a delayed tick
uses its first missed occurrence. JOB-05 should settle whether to carry this shared policy forward or
discard pre-start occurrences after a whole-fleet restart.

A failure before commit returns `Unavailable` and leaves neither the run nor a cursor advance. A failure
while acknowledging commit returns `Ambiguous`. Both skip the handler. In the ambiguous case PostgreSQL may
have committed both records, which leaves one claim for later recovery. The scheduler logs the job and
error category without database details. An unreachable writer does not trigger a local fallback.

## Compatibility and rollback

The job schema is an opt-in set in `migrations/job-store-postgresql/`. After core migrations,
the selected store calls `jobs::migrate_postgresql_jobs`. The lab is the only caller in this
package. The helper takes DB-03's transaction advisory lock with `exclusively`, reads its own
`job_store_migrations` table under that lock, and applies the missing migration and its record
in the same transaction. Unknown extension versions refuse job admission. Core migrations keep
their own `__diesel_schema_migrations` table and their existing unknown-version behavior.

Default PostgreSQL migrations are byte-identical to the base. Standalone startup adds no job
tables and no extension version record. Its baseline checks that all default migration versions
match the core set and that no job tables exist. SQLite, MySQL and MariaDB have no schema change.

An older standalone binary can still start on a database with the extension applied. Its core
version reader sees exactly its core records, and it leaves the extension tables untouched.
Keep the extension record during rollback. An intentional down migration removes job history
and requires all coordinated workers to be stopped first.

## Hand-offs

- **CFG-05** can dispatch its admitted PostgreSQL jobs selection to
  `jobs::schedule_postgresql_jobs(pool)`. The adapter's declaration is
  `jobs::PostgresJobStore::CAPABILITIES`. CFG-05 PR 6 must test that the production entry point selects this store and applies its
  migration set before polling. The production entry point using the PostgreSQL store remains untested.
  PR 6 should pass the startup's shared `Turns` into the migration helper and retry `Held`.
  The helper currently creates its own wait settings. Applying it after core migrations is a
  documented caller rule that the helper does not enforce. That production selection is outside this package.
  The two-replica lab starts the ignored `jobs::postgresql::tests::job03_lab_replica` test as each
  server process. The entry point exists only in the test executable and uses disposable probe jobs.
- **JOB-04** owns lease expiry, heartbeat and takeover. The run already stores process UUID
  `owner`, positive `generation`, database-time `claimed_at` and a nullable `lease_expires_at`
  for that work. A crashed worker, a normal restart during a handler, an ambiguous claim commit, or a failed
  completion or failure write can leave a permanent current claim. A body that finished may still
  look current, so future recovery can repeat it. A current claim alone does not fence handler writes.
  The migration helper currently handles exactly one version using a single constant and an
  empty-record check. It must become a list when a second migration is added.
  All of this is done in [JOB-04](JOB-04-leases.md).
- **JOB-05** owns retry, retention, same-job overlap across occurrences and coordination between
  emergency timeout and reminder handlers. Finished runs and failed runs remain recorded. There
  is no pruning policy in this package. At one run per minute, each job adds 525,600 rows per year
  (the review estimated about 93 MB). Read from code, a cursor does not advance while nothing is
  due, so re-enabling a job or changing its schedule can run an occurrence from before the change. Partition-producing jobs should bound names to fit the
  PostgreSQL index and define their partition enumeration and cursor advance together.

### Linux fault-fixture teardown and pool shutdown hand-off

On Ubuntu 24.04 arm64 with the CI features `postgresql,s3`, libpq 16.16
(`16.16-0ubuntu0.24.04.1`) and OpenSSL 3.0.13 (`3.0.13-0ubuntu3.18`), the original
fault subprocess passed its Rust assertions and then crashed on exit in 50/100 cuts before
commit and 24/100 cuts after commit. GDB stopped the main thread in `OPENSSL_cleanup`,
called by libc `exit`, while two `r2d2-worker` threads were in `PQconnectdb` through
`DbConnManager::establish_connection` and `r2d2::add_connection`. Continuing caught
`SIGSEGV` in a worker at `pthread_rwlock_rdlock` or `pthread_rwlock_wrlock`, called by
`CRYPTO_THREAD_read_lock` or `CRYPTO_THREAD_write_lock`.

Taking a checkout or returning a broken checkout can start background connections to satisfy
the pool's minimum idle count. Dropping r2d2's pool does not join those workers. They can still be connecting
when the test process starts the native library's exit cleanup. This fault fixture now
constructs a single-connection pool with zero minimum idle connections. A failed checkout
starts no replacement, and Tokio waits for the checkout's blocking teardown. The helper
exists only under `cfg(all(test, postgresql))`. Both cut points then passed 100/100
subprocess runs with zero crashes, preserving the original state and handler assertions.

The shipping server's SIGSEGV was not reproduced. An exact `origin/main` build at
`762c69b5` exited cleanly in 100/100 runs after a severed checkout and reconnect.
Shutdown averaged 26.4 ms, with a 50.8 ms maximum. Twenty healthy runs averaged 25.7 ms
with a 26.7 ms maximum. Another 100/100 runs exited cleanly after the proxy endpoint
was closed and a database request failed while the pool attempted to reconnect.
Those shutdowns averaged 28.4 ms with a 77.8 ms maximum. The shared pool lifecycle permits the same overlap in source,
so a production shutdown failure remains a possibility requiring a separate package.
The observed test crash occurs after its work and Rust assertions finish. It changes
the exit status and may produce a core dump. SQL commit state is already decided, as
the before/after checks show. Completeness of logs at process exit was not measured.

Changing the claim transaction's ambiguous result to unavailable made the fixed fault
scenario fail its Rust result assertion with exit 101. The fault is still injected at
both original points, and a successful commit still has exactly one current row.

The separate package should evaluate these options.

- An owned worker pool could stop replacement scheduling and join outstanding workers.
  The current `scheduled-thread-pool` API discards worker join handles. A bounded join
  requires a dependency or pool change and a defined policy for outstanding connects.
- OpenSSL initialization with `OPENSSL_INIT_NO_ATEXIT` avoids global cleanup racing
  with surviving workers. Rust's `openssl-sys::init` sets this option on supported
  OpenSSL versions. This build uses rustls and has no openssl-sys dependency, so that
  initialization is absent. Adding it requires a dependency decision, verification
  that it targets libpq's library instance, and initialization before libpq's first use.
- Explicitly quiescing and closing application pools could precede normal process exit.
  It must account for pooled checkouts and reconnect workers and enforce a bounded
  shutdown deadline when the database is unreachable.

Other pool-based fault fixtures share that lifecycle. For example, DB-03's admission
fixture terminates a backend and exercises the replacement connection before ending,
while the JOB-03 failed-commit fixture now successfully claims the occurrence after
the rollback checks. Those continuations give replacement work time to finish, but the
pool API itself supplies no worker join. Their passing results do not establish a
general process-exit guarantee.

## Acceptance evidence

The PostgreSQL store runs the shared JOB-02 lifecycle test plus checks for one winner under 16
contenders, stable identity and owner or generation checks. The fault environment holds one replica's
insert before commit while the other replica finishes its poll, then observes the winning replica
running two independent jobs simultaneously. An additional round of polling compares each row and its
transaction ID for changes. The proxy cuts a connection before the cursor update and after commit
in separate attempts, asserting the corresponding all-or-nothing state and zero handler calls.

```sh
cargo test --locked --features postgresql jobs::
cargo test --locked --features postgresql --bin vaultwarden --no-run --message-format=json
VW_BASELINE_TEST_BIN=/path/to/vaultwarden-test node --test tools/fault-environment/job-03.test.mjs
VW_BASELINE_BIN=/path/to/vaultwarden tools/standalone-baseline/run.sh postgresql
```

The arm64 macOS lab used Apple container, PostgreSQL 18.7 and Node.js 24.15.0. The job unit suite
includes UTC boundaries and previous-year schedules. The writer contract passed seven tests, including the JOB-02 lifecycle and the
16-contender claim race. In the two-process run, replica A finished its poll while B was waiting
to commit, with zero committed runs at that point. B then held two current claims in overlapping
handlers. Polling again left both run and cursor snapshots unchanged, including transaction IDs.
Cutting the connection before the cursor update left zero run rows and zero handler calls.
Cutting the reply to a successful commit left one current row, an advanced cursor and zero
handler calls.

For rollback, set `VW_JOB03_PREVIOUS_BIN` to a PostgreSQL build from `762c69b5` and run the
same fault scenario. That exact binary served `/alive`
and left both completed run rows intact.

### Standalone and build results

The default PostgreSQL migration directory has a zero-byte diff against `origin/main`.
The standalone schema test compares columns, defaults, constraints, indexes and core migration
versions before and after the new binary starts on the preceding binary's database.
The extension lab checks old standalone startup with the extension already applied.
The extension's own version reader rejects unknown extension versions under DB-03's lock.

All five CI feature suites passed, as did workspace Clippy with all targets, formatting,
workflow validation and spelling checks. The combined BUS-03, BUS-04 and JOB-03 replica
suites passed 35 tests with two Linux-only TLS cases skipped on macOS. They include the
older standalone binary starting on the database with the extension already applied.

| Final standalone baseline | Passed | Failed | Skipped |
|---|---:|---:|---:|
| SQLite | 114 | 0 | 32 |
| MariaDB | 117 | 0 | 29 |
| MySQL | 117 | 0 | 29 |
| PostgreSQL | 297 | 1 | 24 |

The PostgreSQL full run timed out waiting for a second mail from each handler in the
existing fixture `a run doesn't wait for the one before it`. That fixture passed in
isolation on both this binary and the preceding binary. Its full-run timeout remains
unexplained. The default-schema absence check, the byte-for-byte schema comparison,
the serialized core migrations and all extension tests passed.

The only hand-resolved merge region was the provider-contract workflow step. It retains
main's GITHUB_ENV export, runs BUS-03 and JOB-03 sequentially, and retains main's separate
BUS-04 step.

### Mutation evidence

Each mutation rewrote one production SQL rule at a time on the wire to the disposable writer.
The unmodified controls passed through the same proxy. All 20 mutations were killed.
The test names below have the prefix `jobs::postgresql::tests::job03_`.

| Mutations | Killing test |
|---|---|
| Replace `SKIP LOCKED` with `NOWAIT` | `a_locked_job_does_not_block_another_job_or_partition` |
| Look up the cursor without the job key | `polls_from_database_time_and_persists_one_cursor_per_job` |
| Initialize the cursor to a fixed historical timestamp | Same polling test |
| Advance the observed database clock by 100 years | Same polling test |
| Freeze the cursor on update | Same polling test |
| Advance every job's cursor | Same polling test |
| Upsert on a duplicate and return another claim | `run_identity_has_independent_partitions_and_one_winner` |
| Remove partition identity from the index and conflict target | Same identity test |
| Merge empty and absent partitions in the index and conflict target | Same identity test |
| Remove job identity from the index and conflict target | `lifecycle_and_conditional_claims` |
| Drop the partition, owner, generation, or current-state predicate from completion or failure, independently | Same lifecycle test, four mutations |
| Drop the owner, generation, or current-state predicate from renewal, independently | Same lifecycle test, three mutations |
| Swap the completed and failed outcomes | Same lifecycle test |
| Start generation at two | Same lifecycle test |
| Create claims with an expiry | Same lifecycle test |

Operators can inspect stuck or still-running claims with this query. JOB-04 will define which
ones can be recovered safely.

```sql
SELECT job, occurrence, partition, owner, generation, claimed_at
FROM job_runs WHERE outcome IS NULL ORDER BY claimed_at;
```

The plain upstream build at `8c567d95` also exited cleanly in 100/100 unavailable-endpoint
shutdowns, averaging 25.6 ms with a 26.9 ms maximum. A server-binary crash was not observed
in any tested shutdown shape.


### Additional review mutation evidence

Ten additional mutants were killed with no survivors. Three Rust mutants removed the
claim error log, removed the outcome error log, and removed the same-year filter. The
logging test and previous-year schedule test respectively rejected them. Six SQL mutants
removed each of the three schema checks, changed occurrence storage to timestamp without
time zone, changed SKIP LOCKED to a blocking lock, and froze the cursor when an existing
run was polled. The schema and existing-run test rejected five, and the locked-job test
rejected the lock mutant within its database-enforced deadline. The unmodified SQL
control passed. Finally, the Linux fault fixture rejected an ambiguous-to-unavailable
commit-result mutant with assertion failure and exit 101. Together with the original
20 mutants, 30 were written and 30 killed.
