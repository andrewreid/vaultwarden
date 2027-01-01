# DB-02 Database bootstrap

How a server brings its database to a usable state, as steps that can run before the shared config is loaded. Work
package [DB-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Persistence#db-02-separate-database-bootstrap-from-application-startup),
under the rules of [FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

**A standalone server does the same as before**, with the same statements, messages, retries and exits. The tests below
passed on the code before the change, and pass on it with the same expectations.

[DB-03](DB-03-serialized-migrations.md) has since changed the start on **PostgreSQL**: a lock around each migration, the
conversions of credentials under the same lock, and a warning about unknown migrations. The sections below say where.

## Steps

They are functions in [`src/db/bootstrap.rs`](../../src/db/bootstrap.rs), and one on the pool. None but the last reads
`CONFIG`, so a caller can have its URL from anywhere. A trait would have a single implementation, and FND-05 asks for
functions.

| Step | What it does | Standalone | Independent bootstrap (CFG-05) |
|---|---|---|---|
| `connect(&DbConnType, url)` | Opens one connection of its own, outside any pool | yes | yes |
| `verify_deployment(&mut conn, id)` | Compares the [deployment of the database](#identity-of-a-deployment). Only reads | **no** | yes, before anything is migrated |
| `migrate(&mut conn, sqlite_wal, wait, unknown)` | Prepares the connection and runs the missing migrations. Panics if one fails, and on PostgreSQL returns the error. What the last two arguments do is in [DB-03](DB-03-serialized-migrations.md#mechanism) | yes | yes, on the connection that was verified |
| `DbPool::open(url)` | Opens the pool, without migrating, and sets `ACTIVE_DB_TYPE`. The URL alone decides the backend. Its sizes and times come from `CONFIG` | yes | yes, after the shared policy is active |

`DbPool::from_config` is still the entry point of a standalone server, and `create_db_pool` in `main.rs` its only
caller. It takes the URL from `CONFIG`, detects the backend, installs the query logger if that is on, and runs the
steps. `DbConnType::capabilities` declares `&[]`. Like `verify_deployment`, nothing uses it yet.

Nothing moves in the [startup order](FND-05-provider-rules.md#startup-order). The bootstrap is its step 4:

1. Banner, config and logging, data folder, private key, web vault, temporary folder
2. **Database bootstrap**, tried again as a whole by `retry_db`
3. Job scheduler, then the U2F and passkey conversions, then Rocket. On PostgreSQL the conversions are part of step 2

### Identity of a deployment

**The comment of the PostgreSQL database is accepted as provisional.** DB-03 recommends to keep it, which is
[a decision for review](DB-03-serialized-migrations.md#identity-of-a-deployment). CFG-05 must not use the identity for
admission before that. Nothing uses it until then.

The operator records the ID in the comment, and `VW_HA_DEPLOYMENT_ID` has to be the same:

```sql
COMMENT ON DATABASE vaultwarden IS 'vaultwarden deployment <id>';
```

**It proves that this database carries the marker, and not that it is the only copy**, nor that it is the writer, which
is the evidence of DB-07. It protects against the wrong endpoint. That the server is the right one takes TLS in the URL.

- It needs no table or migration, so it works on an empty database and comes before any migration.
- Any login can read it, with `shobj_description` or from `pg_shdescription`. `obj_description` has nothing for
  databases. Only the owner of the database and superusers can write it.
- **A database has one comment.** Enrolling overwrites what an operator had there, and a later comment of theirs removes
  the enrollment.
- No comment, or one of another form, is `Missing`. Another ID is a `Mismatch`. Neither is a reason to initialize a
  database. A failed query is `Unavailable`.
- MySQL and SQLite are `Unsupported`, as every HA profile needs PostgreSQL.

Whether a copy carries the ID depends on how it is made. On PostgreSQL 18.7:

| Copy | Carries the ID |
|---|---|
| Plain dump, `pg_dump --create` | **yes** |
| Archive (`pg_dump -Fc`, also without `--create`), restored with `pg_restore --create` | **yes** |
| Any dump restored into a new database, without `--create` | no |
| With `--no-comments` | no |
| `CREATE DATABASE … TEMPLATE` | no |
| `ALTER DATABASE … RENAME` | **yes** |
| Physical standby, also once it is promoted | **yes** |
| Logical replication | no |
| `pg_upgrade` | **yes**, from reading its source, not run |

So a copy can pass `verify_deployment` although nobody enrolled it. The operator has two procedures:

- **Recovery of the same deployment.** Fence the old server and do the recovery checks first. Then keep the ID if the
  copy has it, or else enroll the copy explicitly.
- **A clone or fork**, such as for tests. Clear the inherited ID (`COMMENT ON DATABASE … IS NULL`) or set that of the
  other deployment, **before** any server may be admitted to it.

Not tested: managed services, where the administrator is a restricted superuser and enrolling takes the owner or a role
that can act as the owner; and PgBouncer, behind which `current_database()` is the database that it connects to, and not
the name that the client used.

The alternatives, which DB-03 compares in more detail:

| Alternative | For | Against |
|---|---|---|
| A table with one row | Doesn't collide with a comment, and survives an ordinary restore of the data | The row is copied into clones too. Needs a migration, which DB-02 may not add |
| A custom setting (`ALTER DATABASE … SET`) | Needs no table | Weaker: any login can override it in its session |

## What moved

`src/db/mod.rs` at `1b54d2de`, and where it is since DB-02. `DbPool::open` detects the backend from its URL again, which for a
standalone server gives the same as before:

| Before | After |
|---|---|
| The three `establish` calls of the pool (`:72-95`) and those of the migrations (`:580`, `:607`, `:628`) | `bootstrap::connect` in `bootstrap.rs`, used by both |
| The choice of the migrations (`:210-223`) | `bootstrap::migrate` in `bootstrap.rs` |
| Opening the pool (`:225-247`) | `DbPool::open` in `mod.rs` |
| `run_migrations(url)` of each backend (`:577`, `:605`, `:626`) | `run_migrations(connection)` in the same place |

The migrations stay in `mod.rs` because a panic names its source file, which FND-05 counts as part of the contract. No
`log` macro changed its module.

## Statements

Before and after DB-02 are identical. What DB-03 added for PostgreSQL is
[listed there](DB-03-serialized-migrations.md#statements). Each backend has one connection for the migrations, which is
**closed before the pool opens** its own. For PostgreSQL the proxy shows that, for MySQL and MariaDB the general log of
the server. For SQLite it follows from the code alone.

| | SQLite | MySQL and MariaDB | PostgreSQL |
|---|---|---|---|
| New connection | | `SET time_zone = '+00:00'`, and `SET character_set_client`, `_connection` and `_results` to `utf8mb4` | `SET TIME ZONE 'UTC'`, `SET CLIENT_ENCODING TO 'UTF8'` |
| Before the migrations | `PRAGMA foreign_keys = OFF`, `PRAGMA journal_mode=wal` unless `ENABLE_DB_WAL=false` | `SET FOREIGN_KEY_CHECKS = 0` | |
| Every start | `CREATE TABLE IF NOT EXISTS __diesel_schema_migrations`, `SELECT version` | the same | the same |
| Each missing migration | `BEGIN`, its `up.sql`, `INSERT` of its version, `COMMIT` | the same | the same, saving and restoring `search_path` |
| Connection of the pool | `PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;` or `DATABASE_CONN_INIT` instead | `DATABASE_CONN_INIT`, if set, after those of a new connection | the same |
| First use, by the conversions | `SELECT 1`, `SELECT` of the two-factor rows, twice | the same | On the connection of the migrations, without `SELECT 1` |

The full text is in [`sqlite-*.log`](../../tests/fixtures/database_bootstrap) and
[`bootstrap.*.json`](../../tools/standalone-baseline/expected). They show all migrations as one line, if each ran once
and in order, so a new migration doesn't change them. A new version of Diesel can.

## What is preserved

`R` is [`tests/database_bootstrap.rs`](../../tests/database_bootstrap.rs), which runs the binary with SQLite or without
any database. `U` is [`src/db/tests.rs`](../../src/db/tests.rs). `B` is
[`bootstrap.test.mjs`](../../tools/standalone-baseline/bootstrap.test.mjs), for the database servers.

| Behavior | Test |
|---|---|
| Statements and log lines with their targets, on an empty and a migrated database, and the place in the startup order | R `statements_on_an_empty_and_on_a_migrated_database`, B `bootstrap of…` and `log of…` |
| Only missing migrations run, and a second start changes nothing | R `only_missing_migrations_run`, U `a_new_database_and_the_next_start` |
| A failed migration is a panic in `src/db/mod.rs`: no retry, no pool, no jobs | R `a_failed_migration_…`, B `a failed migration ends the start`, U `bootstrap_…without_config` |
| A locked SQLite database panics at once, without waiting or a retry | R `a_locked_database_…` |
| An unreachable server, a file that can't be opened or a failing `DATABASE_CONN_INIT` is tried `DB_CONNECTION_RETRIES` times, a second apart, then exit 1. Zero is without an end | R `unreachable_…`, `a_read_only_connection`, `a_failed_statement_for_new_connections`, `a_database_that_appears_later` |
| With a read-only SQLite database a server starts if it is up to date, and panics if not. Read-only database servers aren't covered | R `a_read_only_connection` |
| An unknown URL, a backend that isn't compiled in and a missing folder: exit 12 from the config with SQLite. Without SQLite the first two exit 1 from the bootstrap | R `urls_that_no_backend_takes`, `a_missing_folder_…`, U `backends_of_urls` |
| Data folder, key, web vault and temporary folder come first. If one fails there is no database | R `checks_before_the_bootstrap` |
| Size, times and initial connections of the pool, by default and configured | U `defaults_of_the_pool`, `configured_pool` |
| `DATABASE_CONN_INIT` runs once on each connection of the pool before its first use, and not for the migrations, whose connection is closed by then. On PostgreSQL it runs there too, [before the conversions](DB-03-serialized-migrations.md#conversions) | B `connections of the migrations and of the pool`, U `configured_pool` for SQLite |
| The URL of the pool alone decides its backend, initial statements and active type | U `pool_of_another_url_than_the_configured` |
| `backup` neither creates nor migrates a database | R `backup_command` |

The steps without a config, and the identity, are in U `bootstrap_without_config` for SQLite. For the database servers
B runs the same function if `VW_BASELINE_TEST_BIN` names the unit tests, as the workflow does. Record intended changes
of the golden files of R with `UPDATE_GOLDEN_FILES=1`, and those of B with `--test-update-snapshots`.

Each test of B has a database of its own, and migrates it first if it needs that. They run alone and in any order.

## Left to others

- **DB-03**
  - Done in [DB-03](DB-03-serialized-migrations.md): the lock around each schema migration **and** the conversions, the
    check for unknown migrations, and an error from `migrate` on PostgreSQL.
  - The [final mechanism for the identity](DB-03-serialized-migrations.md#identity-of-a-deployment) is recommended there,
    for review.
- **DB-07** Nothing here checks whether the server is the writer, and the pool neither retires connections nor follows a
  new writer.
- **CFG-05**
  - Admission: calling the steps, and mapping their errors to exits.
  - A limit on each attempt to connect, as `connect` has none. `connect_timeout` in the URL isn't enough for a total:
    libpq applies it to each host separately, and to at least two seconds.
  - Redaction. Errors of a driver can name the host and the user, also the one in `DeploymentError::Unavailable`, so it
    has to be mapped before it is reported.
  - Closing the connection of the migrations. It must never serve requests: its foreign keys are off on SQLite and MySQL.
- **BUS-03** Opens its session with `connect` and compares the deployment with `verify_deployment`.
