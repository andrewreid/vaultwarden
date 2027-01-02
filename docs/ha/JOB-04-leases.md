# JOB-04 Leases and stale commits

A claim on a run now expires. Its holder renews it, another process takes it over once it has expired, and what the
earlier holder still tries to store is rejected in the transaction that would have stored it. Work package
[JOB-04](https://github.com/andrewreid/vaultwarden/wiki/HA-Background-Jobs#job-04-enforce-leases-and-reject-stale-commits),
on top of the store of [JOB-03](JOB-03-persisted-runs.md) and the contract of [JOB-02](JOB-02-job-store.md#the-contract).

**Nothing changes for a standalone server.** The PostgreSQL job store can still only be selected in a test. The selection
belongs to [CFG-05](#hand-offs), and no setting was added for it here.

## Guarantee

**A run is executed at least once, and only its current claim can write.** In detail:

- At any time at most one claim of a run is current. It has the highest generation, its owner is the process that got it,
  and its expiry is later than the time of the database.
- **Renewal, completion, failure and each transaction of a handler check all of that first**, in the same transaction and
  under a lock on the run. So either the write is stored and the claim was current until then, or nothing is stored.
- A run is taken over if its claim expires without an outcome. That includes one whose handler did all its work, but whose
  outcome wasn't recorded. **The handler then runs again**, from its start.
- A run with the outcome `completed` or `failed` never runs again.

What a handler can count on, and what it can't:

| A handler | |
|---|---|
| can find some of its work done | By an earlier generation of the same run. All ten look for what is due now, so they go on with what is left |
| can run while an earlier generation is still in its code | That one can read, and can finish what it does outside of the database. It can't write to the database |
| can run while another occurrence of the same job runs | As before. JOB-05 decides on that |
| can lose its claim at any time | Its next write returns an error, and so do all after it |
| isn't stopped when it loses its claim | See [below](#when-a-handler-loses-its-claim) |

Mail and file deletion aren't covered by a transaction, so **there is no promise of exactly one mail**.

## Design

### The check

`lock_held` in [`src/jobs/postgresql.rs`](../../src/jobs/postgresql.rs) is the only place that says whether a claim is
current. It locks the row of the run with this owner and generation and no outcome, and then compares its expiry with
`clock_timestamp()`. The comparison is outside of the query that takes the lock, as waiting for the lock can take longer
than the claim lasts.

A claim is current while `lease_expires_at > clock_timestamp()`, and can be taken over from `lease_expires_at <=
clock_timestamp()` on. There is no time at which both or neither hold.

| Who | Lock on the run | Why |
|---|---|---|
| Handler, `hold` | `FOR KEY SHARE`, until its transaction ends | Keeps the run from being taken over before it has committed. Lets a renewal through |
| `renew`, `complete`, `fail` | `FOR NO KEY UPDATE` | They change the row |
| Takeover, `recover` | `FOR UPDATE SKIP LOCKED` | Conflicts with both, and skips the run instead of waiting |

So a transaction that began under a current claim can still commit shortly after the expiry. Nobody can have the run by
then, and the takeover comes after it.

Takeover raises the generation by one in the same statement that sets the new owner and expiry. The generation never goes
down, also if the same process gets its own run back. The run that expired first is taken first.

### How a handler gets it

`DbPool::with_lease` gives the handler a pool that carries its `Lease`, and with it each connection. Then:

- `DbConn::transaction` checks the claim right after `BEGIN`. The model functions that use it needed no change.
- `DbConn::leased` puts a write that had no transaction into one. Without a lease it only runs the write.
- `DbConn::may_continue` asks before a mail or the deletion of a file. Without a lease it returns `true` and asks nothing.
  If it can't be answered, the lease is given up, so that a run that ends early isn't recorded as completed.

Without a lease none of these sends a statement. A write of a handler that isn't in either of them wouldn't be checked.
`lab_every_handler_writes_only_under_its_claim` therefore runs all ten real handlers with a claim that was taken over,
and compares every row of the tables that they use.

No mail, push or file operation is inside of a transaction.

### Times

They are [J0 of FND-02](FND-02-service-objectives.md#job-takeover), which is still pending as C5. They are constants,
`TIMES` in [`src/jobs/lease.rs`](../../src/jobs/lease.rs), and not settings: all replicas need the same.

| | | By the clock of |
|---|---|---|
| A claim lasts | 60 s from when it is granted or renewed | The database |
| It is renewed | 20 s after the last renewal that worked, and once more at 40 s if that failed | The process, steady |
| The holder stops | 50 s after the last renewal that worked, counted from **before** it was asked for | The process, steady |
| PostgreSQL ends a transaction of a job in which nothing happens | 10 s (`idle_in_transaction_session_timeout`, only for this transaction) | The database |

The clock of the process can't be set, and never decides whether a claim is valid. It only makes the holder stop early.
Two tries fit before the stop, and the stop leaves ten seconds before anybody else can start.

Takeover after a lost worker takes up to 60 s for the claim, 10 s if it hung in a transaction, and 30 s until the next
poll. That is 100 s, within the 120 s of J1.

### The scheduler

A store that declares `Fenced` is asked at each tick for one lost run of each job, next to what is due. The local store
doesn't declare it and isn't asked. The renewals run in a task next to the handler, as a handler can block its own.

### When a handler loses its claim

The holder learns it from a renewal or a write that is rejected, or because it couldn't renew in time. This is for good,
even if a later answer says otherwise.

- **The handler isn't killed.** Dropping it between two steps could leave a file whose row is already gone, which no later
  run would find.
- It can't store anything any more: `DbConn` refuses each new transaction without asking, and doesn't commit one that is
  open. This holds while the database is unreachable too.
- It doesn't start another mail or file deletion. One that it is already in ends normally. A mail is limited by
  `SMTP_TIMEOUT`.
- After the rows of a cipher are committed as deleted, its attachment files are still removed. Nobody else would.
- When it returns, neither `completed` nor `failed` is recorded.

### A database that can't be reached

| During | The worker |
|---|---|
| Claim or takeover | Starts nothing. It logs a warning and tries again at the next poll, and never sooner |
| Renewal | Tries once more at 40 s, and stops at 50 s |
| A transaction of the handler | Gets the error, as before. The transaction is rolled back |
| Completion or failure | Logs a warning and leaves the claim, which expires |

The store sorts errors with the rules of [IAM-04](IAM-04-outages-and-rejection.md): `Unavailable` for what can pass, and the
new `Failed` for the rest, such as a missing table. Both mean that nothing was done. An error during the commit is still
`Ambiguous`. If that was a claim or a takeover that was stored after all, nobody runs it, and it is taken over when it
expires.

## The jobs

All ten check their claim in each transaction that writes. What differs is what they do outside of the database.

| Job | Transactions | Outside of the database | If the run is repeated, or a worker is lost in between |
|---|---|---|---|
| `purge-sends` | One for each Send. Another for its event | Deletes the folder of the file **before** the row | The file can be deleted twice, which is harmless. A Send can be deleted **without its event** |
| `purge-trashed-ciphers` | One for each cipher, with its attachment rows | Deletes the attachment files **after** the rows | No row twice. **A file can be left behind** if the process ends in between, as today |
| `send-incomplete-2fa-notifications` | One for each login, after its mail | **Mail before** the row is deleted | **The mail is sent again** |
| `emergency-request-timeout` | One for each request. Only from `RecoveryInitiated` | Two mails after it | Granted once. **One or both mails can be missing**, and are never sent twice |
| `emergency-notification-reminder` | One for each request | Mail after it | The date keeps another run from sending it. **The reminder can be missing**. Overlapping occurrences can still each send one |
| `purge-auth-requests` | One for each request | None | Nothing left to do |
| `purge-duo-contexts` | One for each context | None | Nothing left to do |
| `event-cleanup` | One | None | Nothing left to do |
| `purge-incomplete-sso-auth` | One | None | Nothing left to do |
| `purge-sends-otp` | One | None | Nothing left to do |

`may_continue` narrows the window for what is outside of the database and can't close it: a process can be paused right
after the answer, and then send its mail or delete the file when it resumes. No job sends a push notification.

## Schema

A second migration of the set from JOB-03, `2027-01-02-180000_lease_job_runs`:

- Claims from before it get one lease from then on. They had no expiry, and their worker may still be at work.
- A constraint requires an expiry for each run without an outcome.
- A partial index finds the runs without an outcome, as finished ones are kept.

`MIGRATIONS` is now a list, and `migrate` applies what is missing of it, in order and in the one transaction that
[DB-03](DB-03-serialized-migrations.md) serializes. If one fails, none of them is stored. Servers that start together
store each record once.

**An older build that uses the job store is refused.** It gets `Unknown` with the version that it doesn't know, and must not
start its jobs. It doesn't check its claims, so it can't be let in. A standalone build, older or not, doesn't look at these
tables and starts as before.

The default migrations and the default schema are byte-identical to `main`.

## For operators

```sql
SELECT job, occurrence, partition, owner, generation, claimed_at, lease_expires_at,
       CASE WHEN lease_expires_at > clock_timestamp() THEN 'held'
            WHEN lease_expires_at > clock_timestamp() - INTERVAL '2 minutes' THEN 'expired'
            ELSE 'stuck' END AS state
  FROM job_runs WHERE outcome IS NULL ORDER BY lease_expires_at;

SELECT job, occurrence, partition, generation, owner, outcome, claimed_at
  FROM job_runs WHERE generation > 1 ORDER BY claimed_at DESC;
```

- `expired` is normal for up to a poll interval. `stuck` means that no process with this job turned on reaches the database,
  or that a transaction of the earlier holder is still in a long statement.
- The second query shows what was taken over. A generation that keeps rising is a run that ends its worker each time.

| Log | Meaning |
|---|---|
| `Taking over scheduled job … of … from process … as generation …` | INFO. The earlier holder didn't end it |
| `Scheduled job … of … has to stop as generation …: …` | WARN, once for each lost claim, with the reason. `a write was rejected` says that the database refused one |
| `Could not renew the claim of scheduled job …` | WARN, for each try that failed |
| `Scheduled job … has lost its claim, so its outcome is not recorded` | WARN |

They have the job, its time, the process UUID and the generation, and neither rows, SQL nor the database URL.

## Limits

- **A run needs a second connection to last longer than 50 s.** The handler keeps one, and each renewal takes another from
  the pool. If the pool is used up for that long, the handler stops and its run is repeated.
- **A long statement delays a takeover.** PostgreSQL doesn't notice a lost client while it runs one, and the lock stays
  until it ends. This only concerns large single deletes, mostly `event-cleanup`.
- **A stalled network can hold a thread of the process** in libpq for longer than the lease, as anywhere else in the server.
  The holder still stops, as its limit doesn't depend on the answer. `tcp_user_timeout` and keep-alives in the database URL
  limit it.
- **A suspended host can stop the steady clock.** The process then doesn't know that time has passed. The database does, and
  rejects its writes.
- **A step of the database clock** makes claims expire early or late. If it goes back, an expired claim that wasn't taken
  over is current again. One that was taken over isn't.
- **A run that always ends its worker is taken over again and again.** Nothing limits that yet.
- **A writer that is replaced by a copy that lags** can lose claims and generations along with the rest. J2 of FND-02 is for
  that, and isn't covered here.
- Handlers still tell what is due by the clock of their process.

## Compatibility

None for a standalone server, for any database. Without a lease no statement and no log line is added or changed.

In a coordinated run, the date of a reminder is stored inside of a transaction. It is then tried once and not ten times, as
a transaction that had an error can't go on.

## Hand-offs

- **CFG-05 PR 6**
  - `schedule_postgresql_jobs` is still untested as a production entry point. What JOB-03 asks for still holds.
  - `CAPABILITIES` now includes `Fenced`.
  - Refuse the start on `MigrationError::Unknown`, which is how an older build is kept away.
  - Require at least two connections in the pool, and better more than there are jobs that can run at the same time.
- **JOB-05**
  - Limit the attempts. `generation` counts them. Runs that failed aren't repeated so far.
  - Decide whether an expired run is worth repeating if a later occurrence has run since. One is repeated for each that was
    lost, however old it is.
  - Eight handlers still report success after an error that isn't the loss of their claim. Such a run is completed.
  - Same job, different occurrences: nothing keeps them apart, so reminders can be sent twice. The update of their date should
    check the status and the earlier date.
  - The mail about an incomplete login, the missing mails and the missing event from [the table](#the-jobs).
  - Finished runs are kept without a limit.
- **JOB-06**
  - Measure J1 with the production times and poll interval. The drill here uses a tenth of them.
  - Two processes with the same version of the schema, one of them without leases, can't exist. Stop local schedulers first.
- **DB-07 and AVL-04**: fresh claims after the writer changed, J2.

## Evidence

```sh
cargo test --locked --features postgresql jobs::
VW_BASELINE_TEST_BIN=/path/to/vaultwarden-test node --test tools/fault-environment/job-04.test.mjs
```

| Criterion | Shown by |
|---|---|
| Expiry and renewal by the time of the database | `job04_a_claim_lasts_until_its_expiry_by_the_database_clock`, to the microsecond, and `job04_a_renewal_lasts_a_full_lease_from_the_database_time`. The test sets the clock that the statements read |
| Generations that only go up, and only the latest can write | `job04_only_the_latest_generation_can_write`, `job04_each_expired_run_goes_to_one_worker_oldest_first` with 12 workers |
| A worker is paused past its expiry, its claim is transferred, and it is resumed | `job-04.test.mjs` with two processes, `SIGSTOP` and `SIGCONT`. Renewal, completion, failure, a single write, a transaction and the check before a mail are each rejected. One outcome is stored, under generation 2 |
| The same inside of a transaction | `job-04.test.mjs`, `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends`, `job04_a_transaction_that_hangs_loses_its_claim` |
| The writes of the real handlers | `lab_every_handler_writes_only_under_its_claim`. All ten, with a claim that was taken over before, in the first transaction, and during the first mail |
| A worker that can't reach the database takes no work | `job-04.test.mjs`, with connections that are refused and with ones that stall. It stops before the other process starts, takes nothing while it is cut off, and takes runs again afterwards |
| Connection loss | `job-04.test.mjs`. Before the write, before the commit and after it, for takeover, renewal and completion. The run is unchanged or changed as a whole, and the next worker gets it |
| The migration list | `job04_the_second_migration_is_all_or_nothing_and_older_builds_refuse_it`, and the test of JOB-03 for servers that start together |

The drill uses a tenth of the times of production, apart from the 10 s for a transaction that hangs.

### Results

| Suite | Passed | Failed | Skipped |
|---|---:|---:|---:|
| `job-04.test.mjs`, macOS arm64, PostgreSQL 18.7 | 9 | 0 | 0 |
| `job-03.test.mjs` | 5 | 0 | 0 |
| `bus-03.test.mjs` | 11 | 0 | 0 |
| `bus-04.test.mjs` | 19 | 0 | 2, which need Linux |
| Standalone baseline, SQLite | 114 | 0 | 32 |
| Standalone baseline, MariaDB | 117 | 0 | 29 |
| Standalone baseline, MySQL | 117 | 0 | 29 |
| Standalone baseline, PostgreSQL | 298 | 0 | 24 |

The baselines are those of `main`. A first run with MariaDB, on a busy machine, had two timeouts: `BUS-01 stalled socket is
evicted without delaying writes`, and a command in the database container in `required email verification blocks password
and passkey login`. The run above is a complete second one, with the changes to the harness from #47. The PostgreSQL run
includes the schema comparison with the build of `main`, and `job-03.test.mjs` starts that build on a database that has both
migrations of the jobs.

`cargo test` passed with each of the five feature sets of the CI and `-Dwarnings`, as did `cargo clippy` with all features.

On Linux arm64, in a container with 2 CPUs and 3 GiB:

| | Repeated | Failed |
|---|---:|---:|
| The nine points of connection loss | 100 times each | 0 |
| The nine tests against PostgreSQL | 40 times | 0 |
| The unit tests of the jobs | 60 times | 0 |

### Mutants

72 mutants, each one change to the code or the migration, run against the unit tests, the tests against PostgreSQL and the
one of the ten handlers. All are killed in the end. Six survived at first and showed gaps in the tests, which are closed:
the check without the partition, the weaker lock of renewal and outcome, no look at the lease before a transaction, the
delete after the mail about an incomplete login, the question before the second mail of a timeout, and the start on a claim
that is too late.

| Mutants | Killed by |
|---|---|
| The check ignores the generation, owner, partition or outcome, or takes an older generation | `job04_only_the_latest_generation_can_write` |
| It ignores the expiry, includes its last moment, or goes by another clock | `job04_a_claim_lasts_until_its_expiry_by_the_database_clock` |
| It reads the clock before it has the lock | `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends` |
| Renewal and outcome don't check, or take a weaker lock | `job04_only_the_latest_generation_can_write`, `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends` |
| A handler takes no lock, or one that blocks a renewal | `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends` |
| Takeover keeps the generation, or always sets 2 | `job04_only_the_latest_generation_can_write` |
| It ignores the expiry, leaves out its last moment, or goes by another clock | `job04_a_claim_lasts_until_its_expiry_by_the_database_clock` |
| It takes ended runs, the newest first, or all partitions | `job04_only_the_latest_generation_can_write`, `job04_each_expired_run_goes_to_one_worker_oldest_first` |
| It waits for locks, or takes a weaker one | `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends` |
| It keeps the expiry or the owner | `job04_a_claim_lasts_until_its_expiry_by_the_database_clock` |
| A renewal changes nothing, adds to the old expiry, or goes by another clock. A claim gets half a lease | `job04_a_renewal_lasts_a_full_lease_from_the_database_time` |
| No limit for a transaction that hangs, of a handler or of the store | `job04_a_transaction_that_hangs_loses_its_claim` |
| Each error is an outage | `job03_failed_statement_or_commit_cannot_start_body_or_split_state` |
| `transaction` or `leased` don't check | `job04_a_handler_that_was_told_to_stop_writes_nothing_more` |
| A lost lease isn't looked at before the transaction or before its commit, and a rejected write isn't remembered | The same |
| `may_continue` always says yes, or doesn't give up the lease if it can't ask | `job04_only_the_latest_generation_can_write`, `job04_a_long_handler_keeps_its_claim_and_a_lost_one_records_nothing` |
| Each of the writes of a handler without its check, and each mail and file deletion without the question, 13 in all | `lab_every_handler_writes_only_under_its_claim` |
| The holder stops later, counts from the answer, or goes on after a late one | `a_holder_stops_at_its_limit_and_for_good`, `the_times_are_those_of_the_service_objective` |
| It tries only once, or goes on after `Stale` | `a_renewal_that_works_starts_over_and_one_that_fails_is_tried_once_more`, which never ends with the second |
| A late claim starts the handler, no renewals, renewals that go on after the handler, an outcome after the loss | `a_claim_that_arrives_too_late_starts_nothing`, `a_handler_that_blocks_its_thread_keeps_its_lease`, `a_run_that_loses_its_lease_goes_on_and_records_nothing` |
| The scheduler never recovers, or asks every store | `only_a_fenced_store_is_asked_for_lost_runs` |
| The list accepts unknown versions, applies one again, only one at a time, in reverse, or doesn't record it | `job04_the_second_migration_is_all_or_nothing_and_older_builds_refuse_it` |
| Claims from before get no expiry, or one that never comes. No constraint | The same |
