# DB-03 Serialized migrations

How servers that share a PostgreSQL database take turns to migrate it, what happens when that fails, and what an
operator does then. Work package
[DB-03](https://github.com/andrewreid/vaultwarden/wiki/HA-Persistence#db-03-serialize-schema-and-credential-migrations),
on top of the steps of [DB-02](DB-02-database-bootstrap.md) and under the rules of
[FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

- On PostgreSQL one server at a time runs the schema migrations **and** the conversions of credentials. The others wait,
  without jobs and without a listener, and then find nothing left to do.
- If a step fails the server stops before its jobs and its listener, and the next one tries it.
- A server that is older than the schema stops with exit code 12 and changes nothing.
- SQLite, MySQL and MariaDB have no lock. They stay limited to one server, and start with the same statements as before.

This makes the **start** of several servers safe. It doesn't make it safe to run several standalone servers on one
database, nor to keep an old version running while a new one migrates, see [Upgrades](#upgrades).

## Mechanism

`exclusively` in [`src/db/bootstrap.rs`](../../src/db/bootstrap.rs) takes a session-level advisory lock on the connection
of the migrations, runs the steps on that same connection, and releases the lock. `DbPool::from_config` calls it:

1. Connect.
2. Ask for the lock with `pg_try_advisory_lock`, once a second. The first refusal is logged.
3. With the lock, read the applied migrations. Stop if one is unknown, otherwise run the missing ones.
4. Run `DATABASE_CONN_INIT`, if set. Convert U2F keys, then the credentials of older versions, as [below](#conversions).
5. Release the lock and close the connection. The pool opens, then the scheduler starts, then Rocket.

The state of the database is only read once the lock is held, so a server that waited sees what the other one did.

| Property | Why it holds |
|---|---|
| Two servers are never in steps 3 and 4 together | The key is the same for all servers, and PostgreSQL grants it to one session of the database at a time |
| A server that dies releases it | The lock belongs to the session. PostgreSQL ends that when the connection closes, and rolls an open migration back |
| A server whose host vanishes releases it in about a minute | The lock statement turns on TCP keep-alives for the session: 30 seconds idle, then 3 probes 10 seconds apart. The usual default is over two hours. It has no effect on a Unix socket, which doesn't need it |
| A server that lost the lock can't go on | The steps have no other connection than the one that held it |
| Waiting holds nothing up | It asks again instead of blocking in PostgreSQL. A blocked statement keeps a snapshot, which for example `CREATE INDEX CONCURRENTLY` waits for |

The key is `8536411918178607476`, the bytes `vwmigrat`. A lock in a table would need a migration first, and would outlive
a server that dies. One at transaction level would have to wrap all migrations in a transaction, and they have one each.

### Waiting

**A server waits without an end, and unready.** FND-05 asks for that:
[another migrator holds the lock: stay alive and unadmitted](FND-05-provider-rules.md). An exit would only make the
orchestrator restart it in a loop, for as long as the migration takes.

Each round takes 30 seconds (`MIGRATION_WAIT`), and ends with a warning that names the PostgreSQL process with the lock.
The next begins with a new connection, so that a waiter also notices when the database moved or refuses it. If the
database can't be reached, that counts as a failed connection, as always: `DB_CONNECTION_RETRIES` tries, then exit 1.

```
[INFO] Another server is migrating the database, waiting until it is done
[WARN] Another server is still migrating the database (PostgreSQL process 4711). This one isn't ready and keeps waiting
```

While it waits:

- Nothing listens, so a check of `/alive` fails. A liveness probe must allow for that, for example with a
  `startupProbe`, or the orchestrator kills waiters and, worse, the server that migrates. Docker marks the container as
  unhealthy after three minutes, and doesn't restart it for that.
- `SIGTERM` ends it at once. As process 1 of a container it ignores the signal, as at any point before Rocket starts, so
  stopping the container takes the whole grace period.

The time is a constant because FND-05 allows no new settings here. Whether it should be one is
[a question for the review](#for-the-review).

### Statements

What PostgreSQL gets in addition at every start, each once if nobody else has the lock:

```sql
SELECT CASE WHEN EXISTS (<this session already has the lock in pg_locks>) THEN false
       ELSE pg_catalog.pg_try_advisory_lock($1) END AS acquired,
       pg_catalog.set_config('tcp_keepalives_idle', '30', false),
       pg_catalog.set_config('tcp_keepalives_interval', '10', false),
       pg_catalog.set_config('tcp_keepalives_count', '3', false);
-- the migrations, then the conversions
SELECT pg_catalog.pg_advisory_unlock($1) AS released;
```

At the end of a round that ran out, a waiter also reads the process ID from `pg_locks`. None needs a privilege.

The two `SELECT`s of the conversions moved from the first connection of the pool to that of the migrations. Two
`SELECT 1` of the pool are gone with that. The full text is in
[`bootstrap.postgresql.json`](../../tools/standalone-baseline/expected/bootstrap.postgresql.json).

## Conversions

Everything that changes stored data because of its version, found by following every write at the start and at a login:

| What | When | How it is covered |
|---|---|---|
| Schema, the missing migrations | Start | Under the lock. One transaction each, together with its row in `__diesel_schema_migrations` |
| U2F keys to WebAuthn, `TwoFactor::migrate_u2f_to_webauthn` | Start | Under the lock. One transaction per account: the mark on the old row and the new row were two separate writes |
| Credentials of webauthn-rs 0.3 to passkeys, `TwoFactor::migrate_credential_to_passkey` | Start | Under the lock. One `UPDATE` per account: it was a `DELETE` and an `INSERT` |
| The backup flags and the counter of a security key, `validate_webauthn_login` | Login | Not under the lock. It is decided again if the row has changed, see [Security keys](#security-keys) |
| Iterations of the password hash, `User::check_persist_kdf_upgrade` | Login, or another check of the password | Was safe already: an `UPDATE` with the old hash and iterations as a condition |

Converting twice gives the same: a converted row is recognized and left alone. Each conversion at the start also compares
the row with what it read. If a server without the lock, such as an older version, changed it in between, the row is read
and converted again, so that it neither loses the change nor stays in the old format. After 20 tries the start fails.

These convert nothing in the database: the SMTP settings in memory, the RSA key that a first start creates
([NET-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Backlog)), the upgrades of the encryption that a client asks
for, and the former Manager role, which is only shown differently.

Three differences come with this, the second on every database:

- **On PostgreSQL the conversions now run before the scheduler starts.** FND-05 calls that a separate change of behavior.
  The acceptance criteria need it: a failed conversion must prevent jobs, and the lock has to cover both. SQLite and
  MySQL keep the old order.
- A conversion to a passkey keeps the `uuid` and `last_used` of its row. It was a new row.
- On PostgreSQL the conversions have left the pool, but keep its settings: `DATABASE_CONN_INIT` runs on their connection
  too, after the migrations, which never had it. If it fails, that counts as a failed connection, as it does for the pool.

### Security keys

The keys of an account are one row, and each has the count of its signatures. Whoever changes the row reads it, decides,
and stores it only if it is still the same. Otherwise it starts over with what is stored by then (`change_registrations`
in [`webauthn.rs`](../../src/api/core/two_factor/webauthn.rs)). So for logins, and for adding and removing a key:

- A login is only accepted once its count is stored. A count never goes back.
- The count has to be higher than the stored one. The library compares it with the one from when the challenge was made,
  which misses what happened since.
- A removed key stays removed, and a login with it is refused.

What two requests at the same time did before, and do now. Key `a` starts with a count of 1, and so does `b`. It is the
same on one server and on two:

| Both have read the keys, then | Before DB-03 | Now |
|---|---|---|
| Two logins with `a`, stored in their order | Both accepted, 3 | The same |
| The same, the later one stored first | Both accepted, **back to 2** | 3, and the earlier one is refused, as the count has passed it |
| A login with `a`, then one with `b` | Both accepted, **that of `a` is lost** | Both accepted and stored |
| One signature sent twice | **Both accepted** | The second is refused |
| `a` is removed, then a login with it is stored | Accepted, **`a` is back** | Refused |
| `b` is removed, then a login with `a` is stored | Accepted, **`b` is back** | Accepted, `b` stays removed |
| A login with `a`, then the removal or the addition of another key is stored | Accepted, **its count is lost** | Accepted and stored |

An account whose first two keys are added at the same time can still lose one of them. A key that doesn't count, and
always sends 0, has nothing to compare, so a signature of it that is sent twice at the same moment is accepted twice.

## Failures and version skew

On PostgreSQL. "Unready" means: no job, no listener.

| What happens | This server | The others |
|---|---|---|
| A migration fails | Panic, exit 101 (134 in a release build), as before. Earlier migrations stay, the failed one is rolled back | Take the lock in turn, fail the same way, stop |
| A conversion fails | The same. Accounts before that one stay converted | The same |
| It is killed, or loses its connection, during a step | It ends, and the open transaction is rolled back. A lost connection shows as the error of that step | The next one goes on from there |
| Its host vanishes | | Wait for about a minute longer |
| It hangs with the lock | Unready | Wait, unready, with a warning every 30 seconds. See [A server that waits for ever](#a-server-that-waits-for-ever) |
| The database isn't reachable | Retries, then exit 1, as before | The same |
| The schema has migrations that this version doesn't know | Logs which, **exit 12**, changes nothing. It is the code of FND-05 for incompatible versions | A newer one runs |
| It is newer than the schema, and older servers still run | Migrates | **Keep running**, on a schema they weren't made for. Nothing stops them before CFG-05 and AVL-03 |
| The release of the lock fails | Warns and goes on, as all steps are stored | Get it once the connection is closed |

The refusal of a newer schema is new for a standalone server too. Before, an older version started silently on it.

**Every** unknown migration counts, and not only one that is later than all known ones. Migrations come with branches
that took long, so their dates say little: 17 of those for PostgreSQL were added when a later one was there already.
Going by the date would overlook a newer schema. Two versions of migrations are tolerated, `20210210174254` and
`20220721200424`: they were renamed before a release, and only databases of development builds have them.

So a database that another build migrated is refused as well, and one where somebody applied a later migration by hand.
Tried with the server from before DB-03 and with this one:

| Database | Before | Now |
|---|---|---|
| With a migration of a fork that only adds a column | Starts | Exit 12 |
| With migrations of a fork that conflict with those of this version | Panics in the migration | Exit 12 |
| With a later migration applied by hand, and its row | Starts | Exit 12 |
| With a known one applied by hand, without its row | Panics in the migration | The same |

See [Migrations of another build](#migrations-of-another-build) for what to do.

Not detected: a failed migration on SQLite and MySQL, and a newer schema on them, behave as before.

## Connection poolers

The lock needs the session to stay the same. Tried with PgBouncer 1.26.2, four servers that start together:

| Mode | Result |
|---|---|
| Session | Works |
| Transaction, statement | **Not supported.** PgBouncer can hand out another session for each statement. One server migrated, and warned that it lost the lock. The lock stayed with the connection of the pooler, and the other three still waited, unready, when the trial ended after a minute |

This also concerns a **single** server. Alone in its pool it gets the same connection each time, and all works. With
other transactions in the same pool the lock was left behind in the trial, and the next start of the server waited for
it. Before DB-03 it would have started.

If the pooler gives a second server the very session that holds the lock, PostgreSQL would grant it again. The lock
statement checks for that, and the server waits. But with the pooler in between, a server can still lose the lock without
noticing until the end. Let `DATABASE_URL` lead to PostgreSQL itself, or to a pool in session mode.

The same goes for a proxy that spreads connections over several servers, and for databases that only resemble PostgreSQL
and lack advisory locks. On those a server doesn't start.

The lock belongs to one database on one server. A standby and a primary don't share it, and after a failover it is gone.
A server must only ever migrate the writer, see [DB-07](#left-to-others).

## For operators

### Upgrades

**An upgrade is not rolling.** Migrations drop and rename columns that the old version uses, and nobody tested the old
version on the new schema.

1. Make a backup of the database with `pg_dump`, and of the data folder from the same time, with every server stopped.
2. Keep the old version stopped, **on every host**.
3. Start the new version, with as many servers as you like. One migrates, the others wait.
4. Check the log of each for `Rocket has launched`.

With a `Deployment` of Kubernetes that means `strategy: Recreate`. With a rolling update the old servers stay until a new
one is ready, which is after the migration. An open transaction of theirs can also hold a migration up.

### After a failed migration or conversion

All servers stop, and restart in a loop if something restarts them. The data is intact: what is applied is complete.

1. Stop all servers, or scale to one, so that the log is readable.
2. Read the panic. `Error running migrations` names the migration and the error of PostgreSQL. A conversion panics in
   `src/main.rs`, or with `Error loading twofactor`.
3. Remove the cause: space, a missing privilege, a `statement_timeout` or `lock_timeout` of the role, an object that was
   created by hand, an unreadable row in `twofactor`.
4. Start the same version again. It goes on with the one that failed.

If the cause can't be removed, go back to the old version. That takes a [restore](#going-back-to-an-older-version) if any
new migration was applied, which the old version tells: it refuses to start with exit code 12.

### Going back to an older version

There is no way back without a backup. The migrations can't be undone by the server.

1. Stop **every** server of the newer version.
2. Keep a dump of the database as it is now. It has everything that was saved since the update.
3. Restore the backup from before the update into a **new, empty** database. Don't restore over the migrated one: what the
   newer version added would stay.
4. Restore the data folder of the same backup, or at least check it: attachments and files of Sends that are newer have no
   row any more, and the other way around.
5. If the deployment has an identity, check the comment of the new database and set it again if it is missing, see
   [Identity](#identity-of-a-deployment).
6. Point `DATABASE_URL` to the new database, start one server of the old version, and log in. Then start the others.

What was saved since the update is lost, and clients have to sync again. Items that only a client still has aren't uploaded
by themselves, so export from it first if they matter.

### Migrations of another build

A server that stops with exit code 12 names the migrations. If they are from a fork or were applied by hand:

1. Start the build that they belong to, if the data should stay with it.
2. Otherwise make a backup, and find out what each of them changed. This version only works if that doesn't touch what it
   uses, such as an additional table or a column that may be empty.
3. Undo the change, or leave it if it is harmless. Then delete exactly these rows, with every server stopped:
   `DELETE FROM __diesel_schema_migrations WHERE version = '…';`

Never do that for a migration of a newer Vaultwarden, as its later start would run it again and fail.

### A server that waits for ever

Find the session that has the lock, and what it does:

```sql
SELECT a.pid, a.client_addr, a.backend_start, a.state, a.wait_event_type, a.query_start, a.query,
       pg_blocking_pids(a.pid) AS blocked_by
FROM pg_locks l JOIN pg_stat_activity a USING (pid)
WHERE l.locktype = 'advisory' AND l.classid = 1987538281 AND l.objid = 1735549300 AND l.objsubid = 1
  AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database());
```

- `state` is `active` and nothing blocks it: a long migration. Wait.
- `blocked_by` has a process: an open transaction of another client, often an old server or a tool. End that one.
- It is `idle`, and the server at `client_addr` is gone or hangs: `SELECT pg_terminate_backend(<pid>);`. That rolls an
  open migration back, and the next server goes on. With a transaction pooler this is its connection, see above.

### What not to do

- Don't change `__diesel_schema_migrations` by hand, to skip a migration or to get past the exit with code 12, except for
  [those of another build](#migrations-of-another-build). The server then runs on a schema that it doesn't know.
- Don't run the `down.sql` of a migration or `diesel migration redo`. They delete columns and tables with their data, and
  nobody tests them.
- Don't run `diesel migration run` or restore a dump while a server starts. They don't take the lock.
- Don't call `pg_advisory_unlock` from another session. It can only release its own.
- Don't end the session with the lock because it takes long. On a big table that starts the work over.
- Don't point a server at a standby or a restored copy to try something, unless it may migrate that.

## Identity of a deployment

> **A decision for review.** DB-02 left the final mechanism to this package. CFG-05 may rely on it once it is accepted.
> The code stays as it is either way.

**Recommendation: keep the comment of the database.** `verify_deployment` and its format don't change, and it belongs
inside `exclusively`, before `migrate`, so that a wrong database is neither migrated nor verified too early.

| | Comment of the database | Table with one row | Custom setting, `ALTER DATABASE … SET` |
|---|---|---|---|
| Works before any migration, on an empty database | **yes** | no, and the identity has to be checked before the migrations | yes |
| Who can change it | Owner and superusers | Every login that the server uses, as it writes to its tables | Any session can override it for itself |
| In a clone made with a plain restore into another database | **no** | yes, always | no |
| In a clone made with `pg_restore --create`, a standby or a snapshot of the disk | yes | yes | yes |
| Needs a change of the default schema, which FND-05 rules out | no | yes | no |
| Can collide | With a comment that someone wrote or writes | no | no |

What decides it: the identity must be readable **before** the first migration, and the common way to clone a database
must not clone the identity. Only the comment has both, and can't be overridden in a session.

What stays, whichever is chosen: it proves that the database carries the marker, and not that it is the only copy or the
writer. The table of the copies that carry it, and what to do with them, are in
[DB-02](DB-02-database-bootstrap.md#identity-of-a-deployment). It wasn't tried on a managed service, where the owner of
the database may be a restricted role.

## Tests

`R` is the module `postgresql` in [`src/db/tests.rs`](../../src/db/tests.rs), for the lock and the conversions alone. `M`
is [`migrations.test.mjs`](../../tools/standalone-baseline/migrations.test.mjs), with servers, real logins with a security
key, and a proxy that records, holds or ends what they send. M runs R too if `VW_BASELINE_TEST_BIN` is set, as the
workflow does. `T` are the unit tests in [`two_factor.rs`](../../src/db/models/two_factor.rs).

| Behavior | Test |
|---|---|
| Three servers start together on an empty database, and on an older schema with a U2F and a WebAuthn key. Each migration and conversion runs once. No statement of one is between those of another. Jobs start after, once per server. The keys still work on each | M `that start together on…`, R `servers_that_start_together_migrate_once_and_in_order` |
| Waiters have neither a listener nor a job, also for longer than a round, and end on `SIGTERM` | M `one waits for longer than a round`, R `a_server_that_waited_too_long_does_nothing` |
| The lock lasts until the last conversion is done | R `the_lock_lasts_until_the_last_step_is_done` |
| A server is killed in a migration, and in a conversion. The next one goes on | M `one is killed during…`, R `a_lost_connection_releases_the_lock` |
| A migration fails, and a conversion fails. All servers stop with the exit code and message of before, without jobs. One starts once it is repaired | M `all stop if…`, R `a_failed_migration_fails_every_server` |
| An older server refuses a newer schema, also if it became newer while it waited | M `one that is older than the schema stops…`, R `a_newer_schema_is_refused_and_left_alone` |
| Conversions without the lock convert once, and are all or nothing | R `conversions_that_run_together_convert_once`, T |
| A session that a pooler shares doesn't get the lock twice | R `a_session_that_already_has_the_lock_does_not_get_it_again` |
| A login doesn't undo a change of another server | M `a login doesn't undo…` |
| Requests at the same time that change the keys of an account, as in [the table](#security-keys) | `K`, which is [`security-keys.test.mjs`](../../tools/standalone-baseline/security-keys.test.mjs), each on one server and on two |
| A row that changes while it is converted | M `a U2F key that changes…`, `a WebAuthn key that changes…` |
| `DATABASE_CONN_INIT` applies to the conversions, and not to the migrations | M `the conversions have the settings…`, and `connections of the migrations and of the pool` in `bootstrap.test.mjs` |
| A standalone server has the same statements and log, but for those above | [`bootstrap.test.mjs`](../../tools/standalone-baseline/bootstrap.test.mjs) and the other suites of [FND-03](FND-03-standalone-baseline.md) |

To run M: `tools/standalone-baseline/run.sh postgresql --test-name-pattern="…"`, or with all others without a pattern.

Not tested: a host that vanishes without closing its connections (the settings are checked, and not the minute), a
managed service, and versions of PostgreSQL other than 18.7.

### Mutations

Each of these changes of the source was made alone, and makes the named tests fail:

| Change | Fails |
|---|---|
| The lock is not taken: a refusal counts as granted | R `a_failed_migration_fails_every_server`, `a_server_that_waited_too_long_does_nothing` and 3 more; M `one is killed during a migration`, `one is killed during the conversions` and 4 more |
| It is released before the steps | R `a_failed_migration_fails_every_server`, `a_lost_connection_releases_the_lock` and 3 more; M `one is killed during a migration`, `one is killed during the conversions` and 2 more |
| The conversions run after the release | M `one is killed during the conversions`, `that start together on an empty database` and 1 more |
| A server that waited runs all migrations again | R `a_failed_migration_fails_every_server`, `a_lost_connection_releases_the_lock` and 2 more; M `all stop if a conversion fails, and start once it is repaired`, `all stop if a migration fails, and start once it is repaired` and 5 more |
| The jobs are scheduled before the conversions, which are then outside of the lock | M `all stop if a conversion fails, and start once it is repaired`, `one is killed during the conversions` and 2 more |
| A failed migration is only logged | M `all stop if a migration fails, and start once it is repaired` |
| The lock is for the transaction and not for the session | R `a_failed_migration_fails_every_server`, `a_lost_connection_releases_the_lock` and 4 more; M `all stop if a conversion fails, and start once it is repaired`, `all stop if a migration fails, and start once it is repaired` and 4 more |
| The end of a round counts as having the lock | R `a_server_that_waited_too_long_does_nothing`, `a_session_that_already_has_the_lock_does_not_get_it_again` and 1 more; M `one waits for longer than a round` |
| A newer schema is ignored | R `a_newer_schema_is_refused_and_left_alone`; M `one that is older than the schema stops, also if it was migrated while it waited` |
| An unknown migration counts only if it is later than all known ones | R `a_newer_schema_is_refused_and_left_alone` |
| An account with U2F keys is converted without a transaction | T `a_conversion_is_all_or_nothing`; M `one is killed during the conversions` |
| A conversion replaces the row without comparing it | T `data_is_only_replaced_if_it_is_unchanged`; R `conversions_that_run_together_convert_once` |
| The end of a round counts as a failed connection, so that retries run out | M `one waits for longer than a round` |
| A session that has the lock gets it again | R `a_session_that_already_has_the_lock_does_not_get_it_again` |
| A request that changes the keys stores the whole row, whatever is there by then | K 12 of 18; M `a login doesn't undo what happened on another server since it began` |
| It counts as done although the row had changed | K 16 of 18; M `a login doesn't undo what happened on another server since it began` |
| The count may also be the same as the stored one | K `one signature sent twice` |
| The count isn't compared with the stored one | K `one signature sent twice`, `two logins with one key, stored the other way around` |
| Deciding again puts a removed key back | K `a login while its key is removed`, `a login while another key is removed`; M `a login doesn't undo what happened on another server since it began` |
| A removal deletes the row without comparing it | K `the last key is removed while another is added` |
| A passkey conversion that found the row changed counts as done | M `a WebAuthn key that changes while it is converted` |
| The same for U2F | M `a U2F key that changes while it is converted` |
| The conversions run without `DATABASE_CONN_INIT` | M `the conversions have the settings of DATABASE_CONN_INIT, and the migrations don't` |

## For the review

- The [identity](#identity-of-a-deployment).
- The conversions run before the scheduler on PostgreSQL only. SQLite and MySQL could do the same, for one order
  everywhere. That changes the log of a standalone server.
- Should `MIGRATION_WAIT` be a setting, or a waiter stop at some point? As it never gives up, the constant only decides how
  often it warns.
- **A lost lock only warns.** The server can find out for certain, if each migration and conversion asks for the lock inside
  of its own transaction: a pooler doesn't change the session within one. Tried with PgBouncer, a check before the
  transaction passed although the next statement went to another session, and one inside was right each time. The server
  could then stop before it changes anything. It costs one more statement for each migration and conversion. It doesn't
  help with the lock that stays behind.
- MySQL and MariaDB have `GET_LOCK`, which would fit into `exclusively`. It isn't used: no HA profile supports them, and
  their schema changes aren't transactional, so a failed migration can't simply be tried again anyway.

## Left to others

- **CFG-05**
  - Run `verify_deployment`, `migrate` and the conversions inside `exclusively`, on one connection. Map `Newer` to exit 12
    and `Failed` to exit 1, without the text of the driver, and `Held` to waiting unready.
  - Decide before a migration whether servers of an older version still run, and refuse or fence them. Nothing does yet.
  - A limit on each attempt to connect, which still has none.
- **JOB-03** Its tables are not for the default schema. FND-05 wants a migration set of its own that is opted into. Run it
  inside `exclusively`, after the core migrations. If it records in the same table, `run_migrations` has to count the
  versions of **every** set of the build as known, or a server without the option refuses the database.
- **AVL-03** A server that waits or stops must not be ready. An older server that runs on after a migration has to lose its
  readiness, for which the check for unknown versions could run again at re-entry.
- **DB-07** Check that the server is the writer before it asks for the lock, and again after it waited. The lock says
  nothing about that, and neither protects a standby nor survives a failover.
- **IAM-03, IAM-05** Logins of one account with a security key at the same time: some get an error 400, `Error saving
  twofactor`. `TwoFactor::save` deletes and inserts on PostgreSQL, so two saves of a challenge collide. It was so before,
  and with a single server.
- **OBS-03** Which versions may overlap. Until something is tested, [none](#upgrades).
