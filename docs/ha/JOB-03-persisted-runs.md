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

The requested additive PostgreSQL migration uses the normal DB-03 serialized migration path. This
package makes an explicit exception to the FND-05 convention of reserving extension tables for opt-in
migrations. Standalone PostgreSQL records migration `20270102120000` and creates two empty tables and
the run identity index. Its local scheduler leaves those tables unused. The startup transcript still
folds each migration under the same serialized sequence. The standalone schema fixture records the
new migration, tables and row counts after two local Send purge ticks. SQLite, MySQL and MariaDB
receive the same migrations and scheduler as before.

An older standalone binary can start on the migrated PostgreSQL database with the tables and migration
record in place. Upstream Diesel runs the missing migrations it knows. DB-03 warns about the extra
migration and starts in standalone mode. An older managed startup configured to refuse unknown
migrations will stay unready. Keep the migration record. The down migration is for an intentional
schema revert and drops the persisted job history. Before returning to local scheduling after a future
coordinated rollout, stop the coordinated workers and run one local scheduler.

## Hand-offs

- **CFG-05** can dispatch its admitted PostgreSQL jobs selection to
  `jobs::schedule_postgresql_jobs(pool)`. The adapter's declaration is
  `jobs::PostgresJobStore::CAPABILITIES`. Selection and admission are unchanged by this package.
  The two-replica lab starts the ignored `jobs::postgresql::tests::job03_lab_replica` test as each
  server process. The entry point exists only in the test executable and uses disposable probe jobs.
- **JOB-04** owns lease expiry, heartbeat and takeover. The run already stores process UUID
  `owner`, positive `generation`, database-time `claimed_at` and a nullable `lease_expires_at`
  for that work. A crashed worker, including one whose claim commit was ambiguous, can leave a
  permanent current claim. A current claim alone does not fence handler writes.
- **JOB-05** owns retry, retention, same-job overlap across occurrences and coordination between
  emergency timeout and reminder handlers. Finished runs and failed runs remain recorded. There
  is no pruning policy in this package. Partition-producing jobs should bound names to fit the
  PostgreSQL index and define their partition enumeration and cursor advance together.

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
passed 25 tests. The writer contract passed five tests, including the JOB-02 lifecycle and the
16-contender claim race. In the two-process run, replica A finished its poll while B was waiting
to commit, with zero committed runs at that point. B then held two current claims in overlapping
handlers. Polling again left both run and cursor snapshots unchanged, including transaction IDs.
Cutting the connection before the cursor update left zero run rows and zero handler calls.
Cutting the reply to a successful commit left one current row, an advanced cursor and zero
handler calls.

For rollback, set `VW_JOB03_PREVIOUS_BIN` to a PostgreSQL build from `af07e087` and run the
same fault scenario. That exact binary warned about the additional migration, served `/alive`,
and left both completed run rows intact.

### Standalone and build results

| Baseline backend | Passed | Skipped |
|---|---:|---:|
| SQLite | 104 | 31 |
| MariaDB 12.3.3 | 107 | 28 |
| MySQL 9.7.4 | 107 | 28 |
| PostgreSQL 18.7 | 285 in the full run, plus both fixture corrections verified separately | 24 |

The full PostgreSQL run found two fixture failures. The new schema recording needed the baseline
snapshot's exact formatting. The DB-03 unknown-migration fixture reverted the organization-key column
but removed whichever migration happened to be last. It now removes that column's migration record
by version. The schema check, both original startup transcript checks and the DB-03 lock and
conversion suite all passed in the targeted PostgreSQL rerun against the final build.

`cargo test --locked` passed with `sqlite`, `mysql`, `postgresql`, `sqlite,mysql,postgresql`
and `sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode`. Formatting and workspace Clippy
with all targets and the last feature set also passed.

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
