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
| Takeover, `first_expired` | `FOR NO KEY UPDATE` | Lets handlers be, and keeps renewals and other takeovers out |
| Takeover, `take_over` | `FOR UPDATE` | Conflicts with all of them, so it waits until no handler has a transaction open. See [below](#ending-what-is-open) |

So a transaction that began under a current claim can still commit shortly after the expiry. Nobody can have the run by
then, and the takeover comes after it or ends it.

Takeover raises the generation by one in the same statement that sets the new owner and expiry. The generation never goes
down, also if the same process gets its own run back.

**The run that expired first is taken first, whether or not its holder still has a transaction open.** Runs that expired later
and are free don't come before it, however many there are and however fast more are added.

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
| PostgreSQL ends a handler transaction's lock wait (`DbConn::transaction`, DB-06) | 5 s (`lock_timeout`, only for this transaction) | The database |
| PostgreSQL ends a statement of the store itself that waits for a lock | 10 s (`lock_timeout`, only for this transaction) | The database |

The clock of the process can't be set, and never decides whether a claim is valid. It only makes the holder stop early.
Two tries fit before the stop, and the stop leaves ten seconds before anybody else can start.

#### How long a takeover can take

**90 s from the last renewal that worked, whatever the earlier holder does**: 60 s for the claim, and 30 s until the next poll
of another process with this job. That poll ends what the handler still has open and takes the run, in one transaction. It
makes no difference whether the worker is fine, frozen, gone or cut off, and whether its transaction runs a statement, waits
for one lock or for several in a row, does nothing, or hangs in its `COMMIT`.

**100 s if the holder froze inside of a transaction of the store itself**, which is a renewal or the recording of the outcome.
These aren't marked. They are short, and PostgreSQL ends them after 10 s. The poll that finds one waits for it that long.

Both are within the 120 s of J1. Each poll takes one run of a job, in the order in which they expired. So if several runs of the
same job are lost at once, each further one takes 30 s more. One that expires later never adds to that.

#### A run that can't be taken

The session of an earlier holder may not be closed for lack of [the permission](#the-permission-that-it-needs), or it doesn't end
within the 10 s of the `lock_timeout`. Then this attempt is rolled back to its savepoint, logged with the time of the run, and the
same poll goes on with the next expired run. That one can be free or have a holder that is stuck as well. So:

- Runs that expired later are still taken, one for each poll.
- The run that failed is tried first again at each poll, and logged each time. It is free once the transaction of its holder ends.
- If the poll gets no run at all, it returns the first error, and the scheduler logs that too.

**A server that the database refuses** doesn't come that far, such as one whose database now belongs to another deployment. It gets
no connection, so it ends nothing and takes nothing, and reports `Unavailable`. It has no lock either, so the other servers go on.

[JOB-05](JOB-05-retries-and-effects.md) serializes unpartitioned scheduled runs. With that policy, a stale session that cannot be ended keeps that job from claiming a newer occurrence until the session ends. Independent jobs can continue.

### The scheduler

A store that declares `Fenced` is asked at each tick for one lost run of each job, next to what is due. The local store
doesn't declare it and isn't asked. The renewals run in a task next to the handler, as a handler can block its own.

### Ending what is open

A transaction of a handler locks its run, so it has to end before the run can be taken over. The process that takes over sees
to that. It doesn't need the earlier holder for it, which may not be able to do anything.

Each transaction of a handler is **marked** with its run, by an advisory lock that it shares and that ends with it
(`MARK`). `recover` does this in one transaction:

1. It locks the run that expired first, of those that weren't tried yet, with `FOR NO KEY UPDATE`. That lets the transactions
   of handlers be, but waits for a renewal that is under way and keeps out any other. So if the claim has expired now, it has
   for good.
2. It looks for the sessions with the mark of this run in `pg_locks`, and closes them with `pg_terminate_backend`. To cancel the
   statement wouldn't do: the handler can be between two, and would go on with the next.
3. It takes the run with `FOR UPDATE`, which waits until these transactions are rolled back, and raises the generation.

**No other session is closed**:

- A mark is no process ID that somebody noted down. It is there exactly as long as the transaction, and only on the server that
  has the transaction. So there is nothing that can be out of date, or mean another session on another writer.
- Its class is the OID of the table and its number the `id` of the run, in this database. Another job, run, schema or database
  has another one.
- A holder that renews just before is seen in step 1, and keeps its run and its session.
- A transaction can end between being found and being closed, and its connection would go back to the pool. So `DbConn` waits
  for the lock of step 1 before it gives back a connection of a handler (`let_go`). By then the session is closed, or won't be.
  If it can't wait, it closes its own session. The pool drops a closed one and opens another.

PostgreSQL rolls back what it closes. The handler gets an error, as with a lost connection.

**The worker doesn't cut off a commit.** It refuses to begin one after its limit of 50 s. One that is under way at the takeover
has hung for ten seconds or more, for example because it waits for a synchronous standby, and is ended like anything else. It
can be stored all the same, before the takeover, while the handler gets an error. [The table](#the-jobs) says what that means.

The settings above are `SET LOCAL`, so they end with the transaction and do not leak onto pooled connections.
The five-second lock timeout also applies to ordinary request transactions through `DbConn::transaction`; the
ten-second idle timeout and run mark apply only to leased handler transactions.

#### Why it isn't done differently

- **A limit for the whole transaction, set at the server.** `transaction_timeout` needs PostgreSQL 17, and JOB-03 supports older
  ones. `statement_timeout` starts over with each statement. Both also end the work of a worker that is fine and renews its
  claim: `event-cleanup` is one delete without a size limit. It would have to be split up, and each other job would need a
  bound for its largest transaction. It would still be a guess, while the expiry of the claim is known.
- **The holder ends its own transactions.** An earlier state of this package did that, at the limit of 50 s and over a connection
  outside of the pool. It can't help if the process is frozen or cut off. If it can, it frees the run no sooner, as nobody can
  take it before it expires. So it is gone, and with it the second way to close a session and the connection that didn't go
  through the admission of CFG-05.

#### The permission that it needs

**All servers of a deployment have to connect with the same database role.** Then no grant is needed, and no superuser. With
different roles, each needs to be a member of the others or of `pg_signal_backend`. The latter can close every session of the
server that isn't one of a superuser.

If it is missing, the run isn't taken, which the log shows as `NotPermitted`. Unlike `Unavailable` this doesn't pass by itself. The
run is then free when the transaction of the earlier holder ends on its own. [Others](#a-run-that-cant-be-taken) are taken
meanwhile.

### With the pool of a deployment

[DB-07](DB-07-writer-changes.md) added checks and limits for the pool that an independent bootstrap opens. Both apply to a job:

- **The writer first, then the claim.** A transaction of a handler looks at its lease, asks whether the server is the writer,
  begins, and then checks its claim. If the server isn't the writer, nothing is written, and the store reports `Unavailable`.
- **A connection that was closed isn't handed out again.** The check at the checkout fails on it, and the pool opens another.
- **Retirement doesn't end a claim.** The pool only retires connections that are idle in it, so never one that a handler
  has. There is no `idle_in_transaction_session_timeout` in that pool but the one of the jobs, for their transactions.
- **No connection is made outside of the pool.** So each one has passed the checks for the deployment and the writer, also the
  one that closes sessions.
- **If the writer is replaced**, the new one has the run with its expiry, and none of the sessions of the old one. So it is
  taken over there as soon as it has expired, even if the job hangs in a statement on the old writer. That one has to be fenced,
  as DB-07 says. If it comes back alone, it has the earlier generation and nothing of the transaction.
- **A renewal waits for a connection for at most 5 s**, and not for `DATABASE_TIMEOUT`, so the second try is in time even if the
  pool is used up.
- `migrate` returns `NotWriter` for a server that isn't the writer. That can pass, unlike `Unknown` and `Failed`.

### When a handler loses its claim

The holder learns it from a renewal or a write that is rejected, or because it couldn't renew in time. This is for good,
even if a later answer says otherwise.

- **The handler isn't killed.** Its open transaction is ended by the one that takes over. Dropping the handler between two
  steps could leave a file whose row is already gone, which no later run would find.
- It can't store anything any more: `DbConn` refuses each new transaction without asking, and doesn't commit one that is
  open. This holds while the database is unreachable too.
- It doesn't start another mail or file deletion. One that it is already in ends normally. A coordinated mail has a
  fixed 40-second overall budget, including sendmail, independent of `SMTP_TIMEOUT`.
- After the rows of a cipher or Send are committed as deleted, its files are still removed. Nobody else would.
- When it returns, neither `completed` nor `failed` is recorded.

### A database that can't be reached

| During | The worker |
|---|---|
| Claim or takeover | Starts nothing. It logs a warning and tries again at the next poll, and never sooner |
| Renewal | Tries once more at 40 s, and stops at 50 s |
| A transaction of the handler | Gets the error, as before. The transaction is rolled back |
| Completion or failure | Logs a warning and leaves the claim, which expires |

The store sorts errors with the rules of [IAM-04](IAM-04-outages-and-rejection.md): `Unavailable` for what can pass, and the
new `Failed` for the rest, such as a missing table. `NotPermitted` is for
[a missing permission](#the-permission-that-it-needs). All three mean that nothing was done. An error during the commit is still
`Ambiguous`. If that was a claim or a takeover that was stored after all, nobody runs it, and it is taken over when it
expires.

## The jobs

All ten check their claim in each transaction that writes. What differs is what they do outside of the database.

| Job | Transactions | Outside of the database | If the run is repeated, or a worker is lost in between |
|---|---|---|---|
| `purge-sends` | One for each Send, after locking and rechecking its due date. Another for its event | Deletes the folder of the file **after** the row (DB-06) | A file can be left behind after a stored deletion if the process ends before cleanup. A Send can be deleted **without its event** |
| `purge-trashed-ciphers` | One for each cipher, with its attachment rows | Deletes the attachment files **after** the rows | No row twice. **A file can be left behind** if the process ends in between, as today, or if the commit hung until the run was taken over and was stored after all |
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
- Each run gets an `id`, an integer, for its mark. Its key has a time and a text, which an advisory lock has no room for.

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
  or that it may not close the session of the earlier holder. The log has `NotPermitted` then.
- The second query shows what was taken over. A generation that keeps rising is a run that ends its worker each time.

| Log | Meaning |
|---|---|
| `Taking over scheduled job … of … from process … as generation …` | INFO. The earlier holder didn't end it |
| `Scheduled job … of … has to stop as generation …: …` | WARN, once for each lost claim, with the reason. `a write was rejected` says that the database refused one |
| `Ended … database session(s) of scheduled job …, whose claim has expired` | WARN, by the process that takes over. The handler had a transaction open. The errors that it logs then come from this |
| `Could not take over scheduled job … of …: …` | WARN, at each poll that failed to take this run. `NotPermitted`: the role may not close the session of another server, see [the permission](#the-permission-that-it-needs). Others are taken meanwhile |
| `Could not claim scheduled job …: …` | WARN, if the poll got no run because of an error |
| `Could not renew the claim of scheduled job …` | WARN, for each try that failed |
| `Scheduled job … has lost its claim, so its outcome is not recorded` | WARN |

They have the job, its time, the process UUID and the generation, and neither rows, SQL nor the database URL.

## Limits

- **A run needs a second connection to last longer than 50 s.** The handler keeps one, and each renewal takes another from
  the pool. If the pool is used up for that long, the handler stops and its run is repeated.
- **A takeover has to commit too.** If commits hang because a synchronous standby is gone, so does that of the takeover.
- **A large purge isn't limited by this** as long as its claim is renewed. If it isn't, such as with a pool that is used up, the
  statement is rolled back and the next generation starts over. All purges but those of events, SSO logins and Send codes
  have a transaction for each row, and keep what they have done.
- **Handler transactions through `DbConn::transaction` have DB-06's five-second lock timeout.** A timed-out item
  transaction rolls back; handlers such as Send purge log the failure and continue with later items. JOB-05 owns retry.
  The job store's own statements retain their ten-second lock timeout. Renewing a claim does not extend a lock wait.
- **Each server needs its own database sessions.** A pooler that gives the session of a transaction to another client right after
  it would undo what `let_go` is for. BUS-03 excludes those already.
- **No more than 2³¹ runs** in a database, for the `id`. That is enough for ten jobs in each second for six years.
- **A stalled network can hold a thread of the process** in libpq for longer than the lease, as anywhere else in the server.
  The holder still stops, as its limit doesn't depend on the answer. `tcp_user_timeout` and keep-alives in the database URL
  limit it, and the pool of a deployment sets both by default.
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
  - Refuse the start on `MigrationError::Unknown`, which is how an older build is kept away. Try again after `NotWriter`.
  - Say that all servers have to use the same database role, or check it at the start.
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
| The same inside of a transaction | `job-04.test.mjs`, `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends`, `job04_a_transaction_that_hangs_is_ended` |
| A holder that can't act doesn't keep its run | `job-04.test.mjs` freezes a worker in a statement that runs for a minute, in one that waits for two locks in a row, and between two statements. The other process has each run at its next poll. `job04_a_holder_that_cannot_act_loses_its_run_at_once` has the same and a `COMMIT` that hangs, once with each kind of pool: a single poll takes less than a second, and nothing of the handler is stored. None of their connections has a limit from the fixture |
| A worker that is stuck but not frozen | `job04_an_active_statement_ends_with_the_lease`, with the real `execute` and a pool that is used up. `lab_an_active_statement_ends_with_the_lease_of_production` is the same with 60 s and 50 s. Both run with each kind of pool |
| No other session is closed | `job04_a_holder_that_cannot_act_loses_its_run_at_once`, next to sessions with almost the same lock: another class, run, form of key or database, a handler whose claim is fine, and one of another schema. `job04_a_connection_that_went_back_is_not_closed`, `job04_the_limits_end_with_the_transaction` |
| A holder that renews just before it would be closed | `job04_a_renewal_and_a_takeover_wait_for_each_other`, in both orders |
| The run that expired first comes first | `job04_a_stuck_holder_is_not_passed_over_for_later_runs`. Its holder is in a statement that runs for an hour, and a free run that expired later is added before each of eight polls. The first poll takes the run of that holder, and the others follow in their order |
| A run that can't be taken keeps no other | `job04_a_takeover_says_if_it_may_not_end_a_session`: one that expired later and has a holder too, and then a free one. `job04_a_session_that_does_not_end_keeps_only_its_own_run`. `job04_a_server_of_another_deployment_takes_nothing` |
| A session that ends late | `job04_a_takeover_waits_for_a_session_that_ends_late` |
| A missing permission | `job04_a_takeover_says_if_it_may_not_end_a_session`, with two roles that are no superusers |
| The writer is replaced while a job is stuck | `job-04.test.mjs`. The holder is frozen in a transaction, the writer stops, and its standby is promoted. The other process takes the run there as generation 2. The old writer, started alone, has generation 1 and nothing of the transaction, and the holder is rejected once it resumes |
| The writes of the real handlers | `lab_every_handler_writes_only_under_its_claim`. All ten, with a claim that was taken over before, in the first transaction, and during the first mail |
| A worker that can't reach the database takes no work | `job-04.test.mjs`, with connections that are refused and with ones that stall. It stops before the other process starts, takes nothing while it is cut off, and takes runs again afterwards |
| Connection loss | `job-04.test.mjs`. Before the write, before the commit and after it, for takeover, renewal and completion. The run is unchanged or changed as a whole, and the next worker gets it |
| The migration list | `job04_the_second_migration_is_all_or_nothing_and_older_builds_refuse_it`, and the test of JOB-03 for servers that start together. A server that isn't the writer gets `NotWriter` |

The drill with two processes uses a tenth of the times of production, apart from the 10 s for a transaction of the store that hangs.

### Results

| Suite | Passed | Failed | Skipped |
|---|---:|---:|---:|
| `job-04.test.mjs`, macOS arm64, PostgreSQL 18.7 | 14 | 0 | 0 |
| `job-03.test.mjs` | 5 | 0 | 0 |
| `bus-03.test.mjs` | 11 | 0 | 0 |
| `bus-04.test.mjs` | 19 | 0 | 2, which need Linux |
| `writer-checkout.test.mjs` of DB-07 | 5 | 0 | 1, which needs Linux |
| `writer-changes.test.mjs` of DB-07, each fault once | 4 | 0 | 0 |
| `cfg-05.test.mjs` of CFG-05 | 15 | 0 | 0 |
| Standalone baseline, SQLite | 114 | 0 | 32 |
| Standalone baseline, MariaDB | 117 | 0 | 29 |
| Standalone baseline, MySQL | 117 | 0 | 29 |
| Standalone baseline, PostgreSQL | 298 | 0 | 24 |

These are for the branch with `main` merged, up to CFG-05 PR 4. The order of the takeover was changed after that, with CFG-05 PR 5
merged. `job-04.test.mjs` and the tests of the jobs were run again for it, and the others are left to the CI. The baselines are those of `main`. The PostgreSQL run
includes the schema comparison with the build of `main`, and `job-03.test.mjs` starts that build on a database that has both
migrations of the jobs.

`cargo test` passed with each of the five feature sets of the CI and `-Dwarnings`, as did `cargo clippy` with all features.

On Linux arm64, in a container with 3 CPUs, 5 GiB and no added capabilities, next to a PostgreSQL with 1 CPU and 1 GiB:

| | Repeated | Failed |
|---|---:|---:|
| The nine points of connection loss | 50 times each | 0 |
| The then 17 tests against PostgreSQL | 30 times | 0 |
| The unit tests of the jobs | 40 times | 0 |

### Mutants

100 mutants, each one change to the code or the migration, run against the unit tests, the tests against PostgreSQL and the one
of the ten handlers. The whole set was run again after a takeover had learned to end what is open. All are killed in the end. Four survived that run, and the
tests were extended for them:

- a takeover that doesn't wait until the session it closed is gone, as it mostly is by then
- one that looks at ended runs too, or at those of other jobs
- a mark that stays with the connection after the transaction

19 more are for the order of the takeover, all killed.

One change isn't in the set, as it makes no difference: to leave out `locktype = 'advisory'`. Only these locks have the three other
values.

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
| It takes a free run first, or passes over one that is locked | `job04_a_stuck_holder_is_not_passed_over_for_later_runs` |
| It stops at a run that can't be taken, tries it again and again, doesn't return the error, or has no savepoint | `job04_a_takeover_says_if_it_may_not_end_a_session`. The second one never ends |
| It keeps the expiry or the owner | `job04_a_claim_lasts_until_its_expiry_by_the_database_clock` |
| A renewal changes nothing, adds to the old expiry, or goes by another clock. A claim gets half a lease | `job04_a_renewal_lasts_a_full_lease_from_the_database_time` |
| No limit for a transaction that hangs, of a handler or of the store | `job04_a_transaction_that_hangs_is_ended` |
| The store waits for a lock without a limit | `job04_the_store_waits_ten_seconds_for_a_lock`, which doesn't end |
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
| A takeover doesn't look for what is stuck, closes nothing, or only cancels the statement | `job04_a_holder_that_cannot_act_loses_its_run_at_once` |
| A transaction isn't marked, or the mark has a fixed class | The same |
| It closes the sessions of any class, run, form of key or database | The same |
| It looks at ended runs, or at those of any job | The same |
| It ignores the expiry, or goes by another clock | `job04_a_renewal_and_a_takeover_wait_for_each_other`, `job04_a_transaction_of_a_handler_holds_its_claim_until_it_ends` |
| It doesn't lock the run before it looks, skips one that is being renewed, or waits for the handler | `job04_a_renewal_and_a_takeover_wait_for_each_other` |
| It doesn't wait until the sessions have ended | `job04_a_takeover_waits_for_a_session_that_ends_late` |
| A connection goes back without waiting for the takeover, or although it may still be closed. The lock of either side is too weak for that | `job04_a_connection_that_went_back_is_not_closed` |
| The mark or one of the limits stays with the connection | `job04_the_limits_end_with_the_transaction` |
| A missing permission is like any other error | `job04_a_takeover_says_if_it_may_not_end_a_session` |
| A connection from the pool of a deployment has no lease | `job04_a_holder_that_cannot_act_loses_its_run_at_once`, `job04_an_active_statement_ends_with_the_lease` |
| Claims from before get no expiry, or one that never comes. No constraint | `job04_the_second_migration_is_all_or_nothing_and_older_builds_refuse_it` |
