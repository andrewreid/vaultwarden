# DB-03 Serialized migrations

How servers that share a PostgreSQL database take turns to migrate it, what happens when that fails, and what an
operator does then. Work package
[DB-03](https://github.com/andrewreid/vaultwarden/wiki/HA-Persistence#db-03-serialize-schema-and-credential-migrations),
on top of the steps of [DB-02](DB-02-database-bootstrap.md) and under the rules of
[FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

- On PostgreSQL one server at a time runs a step: one schema migration, **or** the conversions of credentials. The others
  wait, and do what is left by then. None has jobs or a listener before nothing is left.
- If a step fails the server stops before its jobs and its listener, and the next one tries it.
- A step and its lock are one transaction. So nothing stays behind, and it works through a connection pooler.
- A standalone server names migrations that it doesn't know in a warning, and starts as before. So it does on a database
  that is only compatible with PostgreSQL and has no advisory locks.
- SQLite, MySQL and MariaDB have no lock. They stay limited to one server, and start with the same statements as before.

**This covers the migrations of the schema and the conversions of credentials, and nothing else of a start.** In
particular it doesn't give servers a common RSA key for signing. Each loads its key, or creates one if there is none,
before it connects to the database (`auth::initialize_keys`, which [`src/main.rs`](../../src/main.rs) calls first).
Servers that share a database need **identical keys, provisioned before the first of them starts**. Otherwise one
doesn't accept the tokens of another. A managed start is left to [CFG-05](#left-to-others).

Nor does it make it safe to run several standalone servers on one database, or to keep an old version running while a new
one migrates, see [Upgrades](#upgrades).

## Mechanism

`exclusively` in [`src/db/bootstrap.rs`](../../src/db/bootstrap.rs) runs one step. On PostgreSQL that is a transaction:

1. `BEGIN`, with the isolation level `READ COMMITTED`.
2. Ask for the lock with `pg_try_advisory_xact_lock`. If another server has it, roll back and ask again a second later.
3. Read what is left to do, and do at most one step of it.
4. `COMMIT`, which stores the step and releases the lock.

`DbPool::from_config` connects, and repeats this until no migration is missing. Then it runs `DATABASE_CONN_INIT`, if
set, and [converts](#conversions) U2F keys and the credentials of older versions, in one more step. After that the pool
opens, the scheduler starts, and then Rocket. If several servers start together, they can take turns in the middle.

| Property | Why it holds |
|---|---|
| Two servers never run a step at the same time | The key is the same for all servers, and PostgreSQL grants it to one transaction of the database at a time |
| No step runs twice | Each reads what is left after it got the lock. The isolation level matters for that: with the stricter ones, which a database can have as its default, it would see what was there before it asked |
| A step is either stored with all it did, or not at all | It is one transaction. No migration for PostgreSQL asks to run outside of one. A test fails if one ever does, as that would need another way |
| The lock never stays behind | It ends with the transaction, however that ends: commit, rollback, or a lost connection |
| A server that is gone or hangs **between two statements** loses it within half a minute | If its connection closes, at once. Otherwise PostgreSQL ends the session once it is 30 seconds in a step without sending anything (`idle_in_transaction_session_timeout`). A step has no such breaks, as all that it does in between is parse a few rows. **During a statement there is no limit**, see [Waiting](#waiting) |
| Waiting holds nothing up | It asks again instead of blocking in PostgreSQL. A blocked statement keeps a snapshot, which for example `CREATE INDEX CONCURRENTLY` waits for, and a connection of the pooler |

The key is `8536411918178607476`, the bytes `vwmigrat`. The alternatives were:

| Alternative | Why not |
|---|---|
| A lock of the session, for the whole start | One holder from start to end, and fewer statements. But it isn't part of a transaction, so behind a pooler it can stay on a connection that somebody else gets, see [Connection poolers](#connection-poolers) |
| One transaction around all steps | Nothing of an upgrade that fails would stay. But PostgreSQL can't change a table in a transaction that has pending changes to its rows, and the migrations were never written for that |
| A lock in a table | Needs a migration first, and outlives a server that dies |

### Waiting

**A server waits without an end, and unready.** FND-05 asks for that:
[another migrator holds the lock: stay alive and unadmitted](FND-05-provider-rules.md). An exit would only make the
orchestrator restart it in a loop, for as long as the migration takes.

**How long it can take** if the server with the lock is in trouble depends on what PostgreSQL does for it at that moment:

| The server with the lock | The lock is free |
|---|---|
| Its process ends or its connection is dropped, between two statements | At once |
| Its host vanishes, or it hangs, between two statements (`idle in transaction`) | Within 30 seconds |
| The same while a statement runs | **Not before the statement ends**, and after that within the same time as above. There is no limit for it |

PostgreSQL doesn't look at the connection while it runs a statement, not even if the client is dead, and the idle timeout
doesn't count then. The TCP keep-alives don't change that, and the kernel or the pooler of a server that only hangs still
answers them. This is not limited by a `statement_timeout`, as that would end a migration that only takes long. If the
statement is long or waits for something else, an operator has to
[end the session](#a-server-that-waits-for-long).

The lock is for one step, so a server waits for the step of another and not for its whole start. If a single step takes
longer than 30 seconds (`MIGRATION_WAIT`), a warning names the PostgreSQL process that has the lock, and the server starts
over with a new connection, so that it also notices when the database moved or refuses it. If the database can't be
reached, that counts as a failed connection, as always: `DB_CONNECTION_RETRIES` tries, then exit 1.

```
[INFO] Another server is migrating the database, waiting until it is done
[WARN] Another server is still migrating the database (PostgreSQL process 4711). This one isn't ready and keeps waiting
```

The first can appear several times, and also on an up-to-date database if two servers start at the same moment.

While it waits:

- Nothing listens, so a check of `/alive` fails. A liveness probe must allow for that, for example with a
  `startupProbe`, or the orchestrator kills waiters and, worse, the server that migrates. Docker marks the container as
  unhealthy after three minutes, and doesn't restart it for that.
- `SIGTERM` ends it at once. As process 1 of a container it ignores the signal, as at any point before Rocket starts, so
  stopping the container takes the whole grace period.

### Statements

What PostgreSQL gets in addition. Every start has this twice: around the look at the migrations, which are complete, and
around the two `SELECT`s of the conversions. Each missing migration has it once more.

```sql
BEGIN;
SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
SELECT pg_catalog.pg_try_advisory_xact_lock($1) AS acquired,
       pg_catalog.set_config('idle_in_transaction_session_timeout', '30s', true),
       pg_catalog.set_config('tcp_keepalives_idle', '30', true),
       pg_catalog.set_config('tcp_keepalives_interval', '10', true),
       pg_catalog.set_config('tcp_keepalives_count', '3', true);
-- the step
COMMIT;
```

The `true` limits the settings to the transaction. Before each migration the list of the applied ones is read again, and
the `BEGIN` of Diesel around it became a `SAVEPOINT`. A waiter that gives up a round also reads the process ID from
`pg_locks`. None of this needs a privilege.

The two `SELECT`s of the conversions moved from the first connection of the pool to that of the migrations. Two
`SELECT 1` of the pool are gone with that. The full text is in
[`bootstrap.postgresql.json`](../../tools/standalone-baseline/expected/bootstrap.postgresql.json).

## Conversions

Everything that changes stored data because of its version, found by following every write at the start and at a login:

| What | When | How it is covered |
|---|---|---|
| Schema, the missing migrations | Start | Under the lock. One step each, together with its row in `__diesel_schema_migrations` |
| U2F keys to WebAuthn, `TwoFactor::migrate_u2f_to_webauthn` | Start | Under the lock. The mark on the old row and the new row are stored together, on the other databases as well |
| Credentials of webauthn-rs 0.3 to passkeys, `TwoFactor::migrate_credential_to_passkey` | Start | Under the lock, in the same step. One `UPDATE` per account |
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
  **The error has another text**: "Failed to run DATABASE_CONN_INIT", where it was "Failed to create pool". As before the
  server tries again, and exits with 1 in the end.

### Security keys

The keys of an account are one row, and each has the count of its signatures. A login, and a request that adds a key, read
the row, decide, and store it only if it is still the same. Otherwise they start over with what is stored by then
(`change_registrations` in [`webauthn.rs`](../../src/api/core/two_factor/webauthn.rs)). The removal of a key is a
transaction that also changes other rows. It locks this one when it reads it, so the others wait for its end and then
start over. That comes to:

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
| One signature sent twice | **Both accepted** | The second is refused, as the challenge is used up |
| A login with `a`, then one with a copy of `a` that has the same count | Both accepted | The second is refused |
| `a` is removed, then a login with it is stored | Accepted, **`a` is back** | Refused |
| `b` is removed, then a login with `a` is stored | Accepted, **`b` is back** | Accepted, `b` stays removed |
| A login with `a`, then the removal or the addition of another key is stored | Accepted, **its count is lost** | Accepted and stored |

A request whose keys have changed each of 20 times is refused with the status 400 and the message "The Webauthn keys of
the account kept changing". Nothing is stored, and the client can log in again with a new challenge. **Nobody can cause
that without an account's own factors**: each of the 20 times takes another request that stored a change of the same row.
That is an accepted login with the password and a signature for a challenge, of which an account has one at a time, or a
change of the keys by someone who is logged in and confirmed it. A login with the password alone, or none, stores nothing
in this row. Before that the login passes the usual limit of attempts for each address.

A key that doesn't count always sends 0, so there is nothing to compare. One signature of it still can't be used twice, as
the challenge of a login is good for [one answer](IAM-03-authentication-state-store.md#atomic-consumption).

Known limit, for **IAM-05**: if an account has no keys yet, and two are added at the same moment, one of them can be missing
afterwards.

## Failures and version skew

On PostgreSQL. "Unready" means: no job, no listener.

| What happens | This server | The others |
|---|---|---|
| A migration fails | Panic, exit 101 (134 in a release build), as before. Earlier migrations stay, the failed one is rolled back | Take their turn, fail the same way, stop |
| A conversion fails | The same. All conversions are rolled back, and the migrations stay | The same |
| It is killed, or loses its connection, during a step | It ends, and PostgreSQL rolls the step back, after the statement that runs. A lost connection shows as the error of that step. A managed server connects again and goes on, see [CFG-05](CFG-05-provider-selection.md#3-deployment-identity) | The next one does that step |
| It hangs, or its host vanishes, during a step | If it comes back, the step fails as with a lost connection | Wait for half a minute longer, and [without a limit](#waiting) while a statement runs |
| The database isn't reachable | Retries, then exit 1, as before | The same |
| The schema has migrations that this version doesn't know | **Warns which, and starts**, as before | A newer one runs |
| The database has no advisory locks | **Warns, and migrates without a lock**, as before | Nothing keeps them apart, see [below](#databases-without-advisory-locks) |
| It is newer than the schema, and older servers still run | Migrates | **Keep running**, on a schema they weren't made for. Nothing stops them before CFG-05 and AVL-03 |

### Unknown migrations

A server can find migrations in the database that it doesn't have: from a newer version, from another build such as a
fork, or applied by hand. **A standalone server starts, as it always did**, and now says so:

```
[WARN] The database has migrations that this version of Vaultwarden doesn't know: 20250514120000. They come from a newer
version, from another build, or were applied by hand. This version starts anyway, but it may fail or damage data if they
changed what it uses
```

| Database | Before | Now |
|---|---|---|
| With a migration of a fork that only adds a column | Starts | Warns and starts |
| With a later migration applied by hand, and its row | Starts | Warns and starts |
| With migrations of a fork that conflict with those of this version | Panics in the migration | Warns, and panics in the migration |
| With a known one applied by hand, without its row | Panics in the migration | The same |

**CFG-05 turns that into a refusal for a managed server**, where an older version on a newer schema must stay unready. The
code is there: with `Incompatible::Refuse` instead of `Warn` as the argument of `DbPool::from_config`, the server
changes nothing, names the migrations in an error, and ends with exit code 12, that of FND-05 for incompatible versions.
Nothing but a test passes it there. A managed server does the same in `bootstrap::admit`, before it has a config.

**Every** unknown migration counts, and not only one that is later than all known ones. Migrations come with branches
that took long, so their dates say little: 17 of those for PostgreSQL were added when a later one was there already.
Going by the date would overlook a newer schema. Two versions of migrations are exempt, `20210210174254` and
`20220721200424`: they were renamed before a release, and only databases of development builds have them.

SQLite, MySQL and MariaDB behave as before, without the warning.

### Databases without advisory locks

Some databases speak the protocol of PostgreSQL and don't have these locks. **A standalone server starts there, as it
always did**: it runs each migration in a transaction of its own and then the conversions, without the transaction around
them, and says once per start:

```
[WARN] The database has no advisory locks, so migrations are not serialized: advisory locks are not yet implemented. Never
start more than one server at a time on it
```

Only the database itself can say so, with the SQLSTATE `42883` (undefined function) or `0A000` (feature not supported) as
the answer to the statement that asks for the lock. After any other error, such as a lost connection, a timeout or a
missing privilege, it may well have locks that another server holds. Then nothing is migrated, and the failure counts as a
failed connection: the server retries, and exits with 1 in the end.

With `Incompatible::Refuse`, which **CFG-05 passes for a managed server**, it changes nothing and exits with code 12, as it
does for unknown migrations.

Tried with the version before DB-03 and with this one, each on an empty database:

| Database | Before | Now |
|---|---|---|
| YugabyteDB 2024.1.6, answers `0A000` | Starts, 61 migrations | Warns, and starts, 61 migrations |
| CockroachDB 25.2, answers `42883` | Panics in its migrations with `NotInTransaction` | Warns, and panics in the same way |

## Connection poolers

Nothing that the start needs is outside of a transaction, and a pooler keeps a transaction on one connection. Tried with
PgBouncer 1.26.2 in transaction mode, while other clients with short transactions used the same pool:

| | Result |
|---|---|
| Three servers start together on an older schema | Each step runs once, and never two at the same time. All become ready |
| One is killed during a migration | The next does that step. No lock is left |
| One hangs during a migration | The same, after half a minute |
| A single server starts 12 times, and is stopped or killed | It starts each time without waiting. No lock is left |

`DATABASE_CONN_INIT` is not part of a transaction. Behind such a pooler it can apply to another connection than it is
meant for, here as in the pool of the server. That was so before.

The lock belongs to one database on one server. A standby and a primary don't share it, and after a failover it is gone.
A server must only ever migrate the writer, see [DB-07](#left-to-others).

## For operators

### Upgrades

**An upgrade is not rolling.** Migrations drop and rename columns that the old version uses, and nobody tested the old
version on the new schema.

1. Make a backup of the database with `pg_dump`, and of the data folder from the same time, with every server stopped.
2. Keep the old version stopped, **on every host**.
3. Start the new version, with as many servers as you like. They take turns to migrate.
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
new migration was applied. The old version tells: it names them in a warning, and **it starts anyway**. So look for the
warning before anyone uses it, or compare the migrations of both versions first.

### Going back to an older version

There is no way back without a backup. The migrations can't be undone by the server. An older version starts on the newer
schema with no more than a warning, and nobody tested what it does there.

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

If a server warns about [migrations that it doesn't know](#unknown-migrations):

- **They are from a newer version of Vaultwarden.** Stop the server, and start the newer version. Or
  [go back](#going-back-to-an-older-version) with a backup.
- **They are from a fork, or were applied by hand.** Find out what each of them changed. If that doesn't touch what this
  version uses, such as an additional table or a column that may be empty, the warning can stay. To be rid of it, make a
  backup, stop every server, and delete exactly these rows:
  `DELETE FROM __diesel_schema_migrations WHERE version = '…';`
- **The server panics in a migration after the warning.** The fork has made the same change in another way. Go back to the
  fork, or to a backup from before it.

Never delete the row of a migration of a newer Vaultwarden, as its later start would run it again and fail.

### A server that waits for long

Find the session that has the lock, and what it does:

```sql
SELECT a.pid, a.client_addr, a.backend_start, a.state, a.wait_event_type, a.query_start, a.query,
       pg_blocking_pids(a.pid) AS blocked_by
FROM pg_locks l JOIN pg_stat_activity a USING (pid)
WHERE l.locktype = 'advisory' AND l.classid = 1987538281 AND l.objid = 1735549300 AND l.objsubid = 1
  AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database());
```

- `state` is `active` and nothing blocks it: a long migration. Wait. But if its server is gone or hangs, PostgreSQL still
  goes on with the statement, and nothing ends that by itself. End the session.
- `blocked_by` has a process: an open transaction of another client, often an old server or a tool. End that one.
- `idle in transaction`: its server is gone or hangs. PostgreSQL ends it by itself within 30 seconds.

`SELECT pg_terminate_backend(<pid>);` ends a session if it has to be. That rolls its step back, and the next server does
it. Behind a pooler `client_addr` is the pooler.

### A database without advisory locks

If a server warns that [migrations are not serialized](#databases-without-advisory-locks):

- **Run a single server on this database.** Before an update stop it, and only then start the new version. With a
  `Deployment` of Kubernetes that means one replica and `strategy: Recreate`, as a rolling update runs two at a time.
- Two that start together can run the same migration at the same time. One of them then fails, or both. What is applied is
  complete, as each migration is still a transaction if the database has those for changes of the schema. Start one
  server again. If it still fails, [restore](#going-back-to-an-older-version).
- It has nothing to do with a pooler or a missing privilege. On a real PostgreSQL the warning means that somebody removed
  the function.
- For more than one server move to PostgreSQL. A managed server refuses such a database.

### What not to do

- Don't change `__diesel_schema_migrations` by hand, to skip a migration or to be rid of the warning, except for
  [those of another build](#migrations-of-another-build). The server then runs on a schema that it doesn't know.
- Don't run the `down.sql` of a migration or `diesel migration redo`. They delete columns and tables with their data, and
  nobody tests them.
- Don't run `diesel migration run` or restore a dump while a server starts. They don't take the lock.
- Don't end the session with the lock because it takes long. On a big table that starts the work over.
- Don't point a server at a standby or a restored copy to try something, unless it may migrate that.

## Identity of a deployment

> **A decision for review.** DB-02 left the final mechanism to this package. CFG-05 may rely on it once it is accepted.
> The code stays as it is either way.

**Recommendation: keep the comment of the database.** `verify_deployment` and its format don't change, and it belongs
before `migrate`, so that a wrong database is never migrated.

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
| A step is a transaction that has the lock, sees what others stored whatever the default of the database is, and leaves nothing behind | R `a_step_is_a_transaction_with_the_lock`, M all that `start together` |
| What is left is read with the lock | R `what_is_left_is_read_with_the_lock` |
| No migration asks to run outside of a transaction | `every_migration_runs_in_a_transaction`, which needs no database |
| A server that hangs loses the lock | M `one hangs during a migration` |
| The same through a pooler with other traffic | M `servers behind a connection pooler…`, if it is [set up](#behind-a-pooler) |
| A server is killed in a migration, and in a conversion. The next one goes on | M `one is killed during…`, R `a_lost_connection_releases_the_lock` |
| A migration fails, and a conversion fails. All servers stop with the exit code and message of before, without jobs. One starts once it is repaired | M `all stop if…`, R `a_failed_migration_fails_every_server` |
| Unknown migrations: a server warns and starts, and refuses only if the code asks for it | M `one that doesn't know all migrations…`, R `unknown_migrations_are_refused_only_if_asked_to` |
| Without advisory locks a server warns once and starts, and refuses only if the code asks for it. Any other error of the lock lets nothing run | M `one whose database has no advisory locks…`, R `only_a_database_without_locks_is_migrated_without_one` |
| A login that never finds the keys as it read them is refused | K `a login that never finds the keys…` |
| A login whose keys can't be read or stored is unavailable with the status 503, and not refused | K `a login whose keys can't be…` |
| Conversions without the lock convert once, and are all or nothing | R `conversions_that_run_together_convert_once`, T |
| A login doesn't undo a change of another server | M `a login doesn't undo…` |
| Requests at the same time that change the keys of an account, as in [the table](#security-keys) | `K`, which is [`security-keys.test.mjs`](../../tools/standalone-baseline/security-keys.test.mjs), each on one server and on two |
| A row that changes while it is converted | M `a U2F key that changes…`, `a WebAuthn key that changes…` |
| `DATABASE_CONN_INIT` applies to the conversions, and not to the migrations | M `the conversions have the settings…`, and `connections of the migrations and of the pool` in `bootstrap.test.mjs` |
| A standalone server has the same statements and log, but for those above | [`bootstrap.test.mjs`](../../tools/standalone-baseline/bootstrap.test.mjs) and the other suites of [FND-03](FND-03-standalone-baseline.md) |

To run M: `tools/standalone-baseline/run.sh postgresql --test-name-pattern="…"`, or with all others without a pattern.

Tried by hand: if `psql` is killed during a statement the lock stays until that ends. If it is stopped, the session is
`idle in transaction` after that, where the 30 seconds begin. Not tested: a host that vanishes, a managed service, and
versions of PostgreSQL other than 18.7.

#### Behind a pooler

The workflow has no PgBouncer, so it skips these. It does check what they rest on: that no statement of a step is outside
of a transaction with the lock. To run them, put a PgBouncer with `pool_mode = transaction` and every database (`*`) in
front of the PostgreSQL of the baseline, and set:

- `VW_BASELINE_POOLER_URL`: the URL of PgBouncer, as the servers reach it.
- `VW_BASELINE_POOLER_SQL`: a `psql --quiet --no-align --tuples-only --set=ON_ERROR_STOP=1` that is connected through it.

### Mutations

Each of these changes of the source was made alone, and makes the named tests fail. `P` are the tests
[behind a pooler](#behind-a-pooler), which ran for two of them:

| Change | Fails |
|---|---|
| The lock is not taken: a refusal counts as granted | R `a_failed_migration_fails_every_server`, `a_server_that_waited_too_long_does_nothing` and 3 more; M `all stop if a conversion fails, and start once it is repaired`, `all stop if a migration fails, and start once it is repaired` and 5 more |
| The step runs after the transaction that has the lock | R `a_failed_migration_fails_every_server`, `a_lost_connection_releases_the_lock` and 4 more; M `all stop if a migration fails, and start once it is repaired`, `one is killed during a migration` and 3 more; P `one is killed during a migration`, `three start together on an older schema` |
| The conversions run without the lock | M `one is killed during the conversions`, `that start together on an empty database` and 1 more |
| What is left is read once, before the lock | R `a_failed_migration_fails_every_server`, `unknown_migrations_are_refused_only_if_asked_to`; M `all stop if a conversion fails, and start once it is repaired`, `all stop if a migration fails, and start once it is repaired` and 4 more |
| The jobs are scheduled before the conversions, which are then without the lock | M `all stop if a conversion fails, and start once it is repaired`, `one is killed during the conversions` and 2 more |
| A failed migration is only logged | M `all stop if a migration fails, and start once it is repaired` |
| The lock is for the session and not for the transaction | R `a_step_is_a_transaction_with_the_lock`, `only_a_database_without_locks_is_migrated_without_one` and 1 more; M `one whose database has no advisory locks starts with a warning`, `one whose database has no advisory locks stops if it is told to refuse that` and 2 more; P `a single one starts again and again`, `one is killed during a migration` and 1 more |
| The end of a round counts as having the lock | R `a_server_that_waited_too_long_does_nothing`, `a_step_is_a_transaction_with_the_lock`; M `one waits for longer than a round` |
| An unknown migration is not refused where the code asks for it | R `unknown_migrations_are_refused_only_if_asked_to`; M `one that doesn't know all migrations of the database stops if it is told to refuse that` |
| An unknown migration counts only if it is later than all known ones | R `unknown_migrations_are_refused_only_if_asked_to`; M `one that doesn't know all migrations of the database starts with a warning` |
| An account with U2F keys is converted without a transaction | T `a_conversion_is_all_or_nothing`; M `that start together on an empty database` |
| A conversion replaces the row without comparing it | R `conversions_that_run_together_convert_once`; T `data_is_only_replaced_if_it_is_unchanged`; M `a U2F key that changes while it is converted`, `a WebAuthn key that changes while it is converted`; K `a key is added while another logs in, on 1 server`, `a key is added while another logs in, on 2 servers` and 10 more |
| The end of a round counts as a failed connection, so that retries run out | M `one waits for longer than a round` |
| A login writes the whole row after it compared it | M `a login doesn't undo what happened on another server since it began`; K `a key is added while another logs in, on 1 server`, `a key is added while another logs in, on 2 servers` and 14 more |
| A login counts as stored although the row has changed | M `a login doesn't undo what happened on another server since it began`; K `a key is added while another logs in, on 1 server`, `a key is added while another logs in, on 2 servers` and 16 more |
| A count that equals the stored one is accepted | K `a login with a key and one with a copy of it, on 1 server`, `a login with a key and one with a copy of it, on 2 servers` |
| A login that starts over brings a removed key back | M `a login doesn't undo what happened on another server since it began`; K `a key is removed while another logs in, on 1 server`, `a key is removed while another logs in, on 2 servers` and 6 more |
| The count is not compared with the stored one | K `a login with a key and one with a copy of it, on 1 server`, `a login with a key and one with a copy of it, on 2 servers` and 2 more |
| A passkey conversion that found another row counts as complete | M `a WebAuthn key that changes while it is converted` |
| A U2F conversion that found another row counts as complete | M `a U2F key that changes while it is converted` |
| A removal reads the keys without locking the row | K `a key is removed while another logs in, on 1 server`, `a key is removed while another logs in, on 2 servers` and 2 more |
| A login takes keys that it can't read for none | K `a login whose keys can't be read, on 1 server`, `a login whose keys can't be read, on 2 servers` |
| The conversions have no `DATABASE_CONN_INIT` | M `the conversions have the settings of DATABASE_CONN_INIT, and the migrations don't` |
| The transaction has the isolation level of the database | R `a_step_is_a_transaction_with_the_lock` |
| A server that hangs keeps the lock | R `a_step_is_a_transaction_with_the_lock`; M `one hangs during a migration` |
| A setting of the step stays on the connection | R `a_step_is_a_transaction_with_the_lock` |
| A commit that fails counts as a failed connection | R `a_lost_connection_releases_the_lock` |
| A standalone server refuses unknown migrations | M `one that doesn't know all migrations of the database starts with a warning`, `one whose database has no advisory locks starts with a warning` |
| A login gives up after 21 tries and not 20 | K `a login that never finds the keys as it read them, on 1 server`, `a login that never finds the keys as it read them, on 2 servers` |
| The warning about unknown migrations comes at each step | M `one that doesn't know all migrations of the database starts with a warning` |
| A lost connection counts as having no advisory locks | R `only_a_database_without_locks_is_migrated_without_one` |
| A standalone server refuses a database without advisory locks | R `only_a_database_without_locks_is_migrated_without_one`; M `one whose database has no advisory locks starts with a warning` |
| A database without advisory locks is not refused where the code asks for it | R `only_a_database_without_locks_is_migrated_without_one`; M `one whose database has no advisory locks stops if it is told to refuse that` |
| An unsupported feature doesn't count as having none | R `only_a_database_without_locks_is_migrated_without_one` |
| An undefined function doesn't count as having none | R `only_a_database_without_locks_is_migrated_without_one`; M `one whose database has no advisory locks starts with a warning`, `one whose database has no advisory locks stops if it is told to refuse that` |
| Any error of the lock counts as having none | R `only_a_database_without_locks_is_migrated_without_one` |
| The warning about advisory locks comes at each step | M `one whose database has no advisory locks starts with a warning` |
| The message decides about it and not the SQLSTATE | R `only_a_database_without_locks_is_migrated_without_one` |

## For the review

- The [identity](#identity-of-a-deployment).
- The conversions run before the scheduler on PostgreSQL only. SQLite and MySQL could do the same, for one order
  everywhere. That changes the log of a standalone server.
- MySQL and MariaDB have `GET_LOCK`, which would fit into `exclusively`. It isn't used: no HA profile supports them, and
  their schema changes aren't transactional, so a failed migration can't simply be tried again anyway.

## Left to others

- **CFG-05**
  - **Refuse unknown migrations and databases without advisory locks** for a managed server: pass `Incompatible::Refuse`.
    See [Unknown migrations](#unknown-migrations) and [the other](#databases-without-advisory-locks).
  - Call `verify_deployment`, then `migrate`, then the conversions inside `exclusively`. Map `Unknown` and `NoLocks` to
    exit 12, `Failed` to exit 1, without the text of the driver, and `Held` to waiting unready.
  - Decide before a migration whether servers of an older version still run, and refuse or fence them. Nothing does yet.
  - A limit on each attempt to connect, which still has none.
  - **The RSA key of a managed start** (PR 4). The keys are loaded or created before the database bootstrap, and nothing
    here makes servers agree on one. A managed server needs the same key as the others, provisioned before its start, and
    must not create its own.
- **JOB-03** Its tables are not for the default schema. FND-05 wants a migration set of its own that is opted into. Run
  each of its migrations inside `exclusively`, after the core migrations, and read what is missing in there. If it records
  in the same table, `run_next` has to count the versions of **every** set of the build as known.
- **AVL-03** A server that waits or stops must not be ready. An older server that runs on after a migration has to lose its
  readiness, for which the check for unknown versions could run again at re-entry.
- **DB-07** Now implements managed (`Incompatible::Refuse`) writer checks in the step transaction before asking for the lock and again after acquiring it. Non-writer returns `MigrationError::NotWriter`, a bounded waiting/unready outcome for CFG-05 PR 4, never `Failed`. Standalone `Warn` adds no SQL. The lock itself proves neither writer authority nor failover safety.
- **IAM-05** The [known limit](#security-keys) of security keys. And when several logins of one account with a
  security key start at the same time, some get an error 400. The account has one challenge at a time. It was so before, and
  with a single server.
- **OBS-03** Which versions may overlap. Until something is tested, [none](#upgrades).
