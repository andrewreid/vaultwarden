# DB-02 Database bootstrap

How a server brings its database to a usable state, as steps that can run before the shared config is loaded. Work
package [DB-02](https://github.com/andrewreid/vaultwarden/wiki/HA-Persistence#db-02-separate-database-bootstrap-from-application-startup),
under the rules of [FND-05](FND-05-provider-rules.md#rel-00-parallel-work-rules).

**A standalone server does the same as before**, with the same statements, messages, retries and exits. The tests below
passed on the code before the change, and pass on it with the same expectations.

## Steps

They are functions in [`src/db/bootstrap.rs`](../../src/db/bootstrap.rs), and one on the pool. None but the last reads
`CONFIG`, so a caller can have its URL from anywhere. A trait would have a single implementation, and FND-05 asks for
functions.

| Step | What it does | Standalone | Independent bootstrap (CFG-05) |
|---|---|---|---|
| `connect(&DbConnType, url)` | Opens one connection of its own, outside any pool | yes | yes |
| `verify_deployment(&mut conn, id)` | Compares the [deployment of the database](#identity-of-a-deployment). Only reads | **no** | yes, before anything is migrated |
| `migrate(&mut conn, sqlite_wal)` | Prepares the connection and runs the missing migrations. Panics if one fails | yes | yes, on the connection that was verified |
| `DbPool::open(url, DbConnType)` | Opens the pool, without migrating, and sets `ACTIVE_DB_TYPE`. Its sizes and times come from `CONFIG` | yes | yes, after the shared policy is active |

`DbPool::from_config` is still the entry point of a standalone server, and `create_db_pool` in `main.rs` its only
caller. It takes the URL from `CONFIG`, detects the backend, installs the query logger if that is on, and runs the
steps. `DbConnType::capabilities` declares `&[]`. Like `verify_deployment`, nothing uses it yet.

Nothing moves in the [startup order](FND-05-provider-rules.md#startup-order). The bootstrap is its step 4:

1. Banner, config and logging, data folder, private key, web vault, temporary folder
2. **Database bootstrap**, tried again as a whole by `retry_db`
3. Job scheduler, then the U2F and passkey conversions, then Rocket

### Identity of a deployment

This settles the open decision of FND-05 for DB-02. The operator records the ID in the comment of the database, and
`VW_HA_DEPLOYMENT_ID` has to be the same:

```sql
COMMENT ON DATABASE vaultwarden IS 'vaultwarden deployment <id>';
```

- It needs no table or migration, so it works on an empty database and comes before any migration.
- The owner of the database can set it. A custom setting of the database would need a superuser.
- Physical standbys have it too. A dump only takes it along with `pg_dump --create`, so a restored copy has to be
  enrolled explicitly.
- No comment, or any other one, is `Missing`. Another ID is a `Mismatch`. Neither is a reason to initialize a database.
  A failed query is `Unavailable`.
- MySQL and SQLite are `Unsupported`, as every HA profile needs PostgreSQL.

It protects against the wrong endpoint, not against someone who controls the server: that takes TLS in the URL. A
physical copy of the database has the same comment, so **it doesn't tell which server is the writer**. That is the
evidence of DB-07.

## What moved

`src/db/mod.rs` at `1b54d2de`, and where it is now:

| Before | After |
|---|---|
| The three `establish` calls of the pool (`:72-95`) and those of the migrations (`:580`, `:607`, `:628`) | `bootstrap::connect` (`bootstrap.rs:13`), used by both |
| The choice of the migrations (`:210-223`) | `bootstrap::migrate` (`bootstrap.rs:77`) |
| Opening the pool (`:225-247`) | `DbPool::open` (`mod.rs:206`) |
| `run_migrations(url)` of each backend (`:577`, `:605`, `:626`) | `run_migrations(connection)` in the same place (`mod.rs:567`, `:589`, `:606`) |

The migrations stay in `mod.rs` because a panic names its source file, which FND-05 counts as part of the contract. No
`log` macro changed its module.

## Statements

Before and after are identical. Each backend has one connection for the migrations, which is **closed before the pool
opens** its own.

| | SQLite | MySQL and MariaDB | PostgreSQL |
|---|---|---|---|
| New connection | | | `SET TIME ZONE 'UTC'`, `SET CLIENT_ENCODING TO 'UTF8'` |
| Before the migrations | `PRAGMA foreign_keys = OFF`, `PRAGMA journal_mode=wal` unless `ENABLE_DB_WAL=false` | `SET FOREIGN_KEY_CHECKS = 0` | |
| Every start | `CREATE TABLE IF NOT EXISTS __diesel_schema_migrations`, `SELECT version` | the same | the same |
| Each missing migration | `BEGIN`, its `up.sql`, `INSERT` of its version, `COMMIT` | the same | the same, saving and restoring `search_path` |
| Connection of the pool | `PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;` or `DATABASE_CONN_INIT` | `DATABASE_CONN_INIT`, if set | what every new one does, then `DATABASE_CONN_INIT`, if set |
| First use, by the conversions | `SELECT 1`, `SELECT` of the two-factor rows, twice | the same | the same |

The full text is in [`sqlite-*.log`](../../tests/fixtures/database_bootstrap) and
[`bootstrap.*.json`](../../tools/standalone-baseline/expected). They show all migrations as one line, if each ran once
and in order, so a new migration doesn't change them. A new version of Diesel can.

## What is preserved

`R` is [`tests/database_bootstrap.rs`](../../tests/database_bootstrap.rs), which runs the binary with SQLite or without
any database. `U` is [`src/db/tests.rs`](../../src/db/tests.rs). `B` is
[`00-bootstrap.test.mjs`](../../tools/standalone-baseline/00-bootstrap.test.mjs), for the database servers.

| Behavior | Test |
|---|---|
| Statements and log lines with their targets, on an empty and a migrated database, and the place in the startup order | R `statements_on_an_empty_and_on_a_migrated_database`, B `bootstrap of…` and `log of…` |
| Only missing migrations run, and a second start changes nothing | R `only_missing_migrations_run`, U `a_new_database_and_the_next_start` |
| A failed migration is a panic in `src/db/mod.rs`: no retry, no pool, no jobs | R `a_failed_migration_…`, B `a failed migration ends the start`, U `bootstrap_…without_config` |
| A locked SQLite database panics at once, without waiting or a retry | R `a_locked_database_…` |
| An unreachable server, a file that can't be opened or a failing `DATABASE_CONN_INIT` is tried `DB_CONNECTION_RETRIES` times, a second apart, then exit 1. Zero is without an end | R `unreachable_…`, `a_read_only_connection`, `a_failed_statement_for_new_connections`, `a_database_that_appears_later` |
| A read-only database starts if it is up to date, and panics if not | R `a_read_only_connection` |
| An unknown URL, a backend that isn't compiled in and a missing folder: exit 12 from the config with SQLite. Without SQLite the first two exit 1 from the bootstrap | R `urls_that_no_backend_takes`, `a_missing_folder_…`, U `backends_of_urls` |
| Data folder, key, web vault and temporary folder come first. If one fails there is no database | R `checks_before_the_bootstrap` |
| Size, times and initial connections of the pool, by default and configured | U `defaults_of_the_pool`, `configured_pool` |
| `backup` neither creates nor migrates a database | R `backup_command` |

The steps without a config, and the identity, are in U `bootstrap_without_config` for SQLite. For the database servers
B runs the same function if `VW_BASELINE_TEST_BIN` names the unit tests, as the workflow does. Record intended changes
of the golden files of R with `UPDATE_GOLDEN_FILES=1`, and those of B with `--test-update-snapshots`.

`00-bootstrap` has to be the first of the baseline files, as it needs the database while it is empty.

## Left to others

- **DB-03** Servers that start together still run the same migrations, and [some fail](DB-01-consistency-boundaries.md#servers-that-start-together).
  A lock and the check of the schema version fit between `verify_deployment` and `migrate`, on the same connection.
  `migrate` panics, and an independent bootstrap has to get an error instead. The conversions of credentials are still
  outside, after the scheduler. There is no `migrate` command.
- **DB-07** Nothing here checks whether the server is the writer, and the pool neither retires connections nor follows a
  new writer.
- **CFG-05** Calls the steps for an independent bootstrap, and maps their errors to exits. `connect` has no time limit
  of its own: for PostgreSQL, put `DATABASE_TIMEOUT` in the URL as `connect_timeout`. Errors of a driver can name the
  host and the user, so they need redaction. The connection of the migrations must be closed, and never serve requests:
  its foreign keys are off on SQLite and MySQL.
- **BUS-03** Opens its session with `connect` and compares the deployment with `verify_deployment`.
