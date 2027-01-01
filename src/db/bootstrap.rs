//! The steps that bring a database to a usable state. They take all that they need as arguments and never read `CONFIG`,
//! so they can run before the shared config is loaded. See docs/ha/DB-02-database-bootstrap.md.
//!
//! In order: `connect`, then inside `exclusively` `verify_deployment`, `migrate` and the conversions of `TwoFactor`, and
//! then, once that connection is closed, `DbPool::open`. `DbPool::from_config` runs them for a standalone server, which
//! has no deployment to verify.

use std::time::Duration;

use diesel::{Connection, ConnectionError};

use super::{DbConnInner, DbConnType};

/// Opens a single connection. SQLite creates the database if it doesn't exist, unless the URL says otherwise. How long it
/// may take is up to the URL and the driver.
pub(crate) fn connect(conn_type: &DbConnType, url: &str) -> Result<DbConnInner, ConnectionError> {
    match conn_type {
        #[cfg(mysql)]
        DbConnType::Mysql => diesel::mysql::MysqlConnection::establish(&super::mysql_url(url)).map(DbConnInner::Mysql),
        #[cfg(postgresql)]
        DbConnType::Postgresql => diesel::pg::PgConnection::establish(url).map(DbConnInner::Postgresql),
        #[cfg(sqlite)]
        DbConnType::Sqlite => diesel::sqlite::SqliteConnection::establish(url).map(DbConnInner::Sqlite),
    }
}

/// What precedes the ID of the deployment in the comment of a PostgreSQL database. See docs/ha/DB-03-serialized-migrations.md.
#[cfg(postgresql)]
#[allow(dead_code, reason = "pending provider integration")]
const DEPLOYMENT_COMMENT: &str = "vaultwarden deployment ";

#[allow(dead_code, reason = "pending provider integration")]
#[derive(Debug)]
pub(crate) enum DeploymentError {
    /// Only PostgreSQL databases can belong to a deployment.
    Unsupported,
    /// The database didn't answer the question.
    Unavailable(diesel::result::Error),
    /// The database has no deployment. This is never a reason to initialize it.
    Missing,
    /// The database belongs to another deployment.
    Mismatch,
}

/// Checks that the database belongs to this deployment. It only reads, and needs neither a table nor a migration.
#[allow(dead_code, reason = "pending provider integration")]
#[cfg_attr(not(postgresql), allow(unused_variables, clippy::needless_pass_by_ref_mut))]
pub(crate) fn verify_deployment(conn: &mut DbConnInner, deployment_id: &str) -> Result<(), DeploymentError> {
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => Err(DeploymentError::Unsupported),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => {
            use diesel::{
                RunQueryDsl,
                sql_types::{Nullable, Text},
            };

            let comment = diesel::dsl::sql::<Nullable<Text>>(
                "SELECT pg_catalog.shobj_description(oid, 'pg_database') FROM pg_catalog.pg_database \
                WHERE datname = pg_catalog.current_database()",
            )
            .get_result::<Option<String>>(conn)
            .map_err(DeploymentError::Unavailable)?;
            match comment.as_deref().and_then(|comment| comment.strip_prefix(DEPLOYMENT_COMMENT)) {
                Some(id) if id == deployment_id => Ok(()),
                Some(_) => Err(DeploymentError::Mismatch),
                None => Err(DeploymentError::Missing),
            }
        }
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => Err(DeploymentError::Unsupported),
    }
}

/// How long a server waits for another that migrates the database, before it starts over with a new connection. It is
/// also how often it then says so.
pub(crate) const MIGRATION_WAIT: Duration = Duration::from_secs(30);

#[cfg_attr(not(postgresql), allow(dead_code))]
#[derive(Debug)]
pub(crate) enum LockError {
    /// Another server still migrates the database, on the connection with this process ID, if PostgreSQL told it.
    Held(Option<i32>),
    /// The database didn't answer.
    Unavailable(diesel::result::Error),
}

/// Runs `steps` while no other server that uses this function can be in its own, on the same database. Everything that
/// changes the schema, or converts data at the start, belongs into `steps`, on the connection that it gets.
///
/// PostgreSQL holds the lock for this connection, and releases it with it. So if the connection is lost, the steps
/// can't go on without the lock. The other databases have no lock, there it only runs the steps.
#[cfg_attr(not(postgresql), allow(unused_variables))]
pub(crate) fn exclusively<T>(
    conn: &mut DbConnInner,
    wait: Duration,
    steps: impl FnOnce(&mut DbConnInner) -> T,
) -> Result<T, LockError> {
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => {}
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => postgresql_lock::acquire(conn, wait)?,
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => {}
    }
    let result = steps(conn);
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => {}
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => postgresql_lock::release(conn),
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => {}
    }
    Ok(result)
}

/// A session-level advisory lock. See docs/ha/DB-03-serialized-migrations.md, also for what a connection pooler does to it.
#[cfg(postgresql)]
pub(super) mod postgresql_lock {
    use std::{
        thread::sleep,
        time::{Duration, Instant},
    };

    use diesel::{
        OptionalExtension, PgConnection, QueryResult, QueryableByName, RunQueryDsl, sql_query,
        sql_types::{BigInt, Bool, Integer},
    };

    use super::LockError;

    /// Applications that share the database share the keys too, so this isn't a small number. `pg_locks` shows it in two
    /// halves, as the class 1987538281 and the object 1735549300.
    pub(crate) const KEY: i64 = i64::from_be_bytes(*b"vwmigrat");

    const POLL_INTERVAL: Duration = Duration::from_secs(1);

    /// `acquired` is also false if this session already holds the lock. It would get it once more, but a new connection
    /// can only have it from a pooler that gave it the session of another client.
    ///
    /// The other columns let PostgreSQL notice within a minute that the host of a server is gone, and not after the two
    /// hours that are usual. It would hold the lock for that long.
    const TRY_LOCK: &str = "SELECT CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_locks WHERE locktype = 'advisory' \
        AND pid = pg_catalog.pg_backend_pid() AND classid = ($1 >> 32)::oid AND objid = ($1 & 4294967295)::oid \
        AND objsubid = 1) THEN false ELSE pg_catalog.pg_try_advisory_lock($1) END AS acquired, \
        pg_catalog.set_config('tcp_keepalives_idle', '30', false), \
        pg_catalog.set_config('tcp_keepalives_interval', '10', false), \
        pg_catalog.set_config('tcp_keepalives_count', '3', false)";

    const HOLDER: &str = "SELECT pid FROM pg_catalog.pg_locks WHERE locktype = 'advisory' AND granted \
        AND classid = ($1 >> 32)::oid AND objid = ($1 & 4294967295)::oid AND objsubid = 1 \
        AND database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())";

    const UNLOCK: &str = "SELECT pg_catalog.pg_advisory_unlock($1) AS released";

    #[derive(QueryableByName)]
    struct Acquired {
        #[diesel(sql_type = Bool)]
        acquired: bool,
    }

    #[derive(QueryableByName)]
    struct Holder {
        #[diesel(sql_type = Integer)]
        pid: i32,
    }

    #[derive(QueryableByName)]
    struct Released {
        #[diesel(sql_type = Bool)]
        released: bool,
    }

    /// Asks again until the lock is free. Waiting in PostgreSQL instead would keep a statement open all the time, which
    /// some migrations can wait for in turn.
    pub(crate) fn acquire(conn: &mut PgConnection, wait: Duration) -> Result<(), LockError> {
        let started = Instant::now();
        let mut waiting = false;
        while !try_acquire(conn).map_err(LockError::Unavailable)? {
            if started.elapsed() >= wait {
                return Err(LockError::Held(holder(conn).map_err(LockError::Unavailable)?));
            }
            if !waiting {
                info!("Another server is migrating the database, waiting until it is done");
                waiting = true;
            }
            sleep(POLL_INTERVAL.min(wait));
        }
        Ok(())
    }

    fn try_acquire(conn: &mut PgConnection) -> QueryResult<bool> {
        sql_query(TRY_LOCK).bind::<BigInt, _>(KEY).get_result::<Acquired>(conn).map(|row| row.acquired)
    }

    fn holder(conn: &mut PgConnection) -> QueryResult<Option<i32>> {
        sql_query(HOLDER).bind::<BigInt, _>(KEY).get_result::<Holder>(conn).optional().map(|row| row.map(|row| row.pid))
    }

    /// The steps are done and stored by now, so there is nothing to undo if this fails.
    pub(crate) fn release(conn: &mut PgConnection) {
        match sql_query(UNLOCK).bind::<BigInt, _>(KEY).get_result::<Released>(conn) {
            Ok(row) if row.released => {}
            // The session that took the lock isn't the one that answers
            Ok(_) => warn!(
                "The lock of the database migrations was lost. DATABASE_URL seems to lead to a connection pooler in \
                transaction or statement mode, which doesn't keep servers from migrating the database at the same time"
            ),
            // PostgreSQL released it with the connection
            Err(e) => warn!("Could not release the lock of the database migrations: {e:?}"),
        }
    }
}

#[cfg_attr(not(postgresql), allow(dead_code))]
#[derive(Debug)]
pub(crate) enum MigrationError {
    /// The database has these migrations, which this build doesn't know. Only found on PostgreSQL.
    Newer(Vec<String>),
    /// What the driver said about the migration that failed. Those before it are applied.
    Failed(String),
    /// The migrations are applied, but the connection didn't get the settings that the conversions need.
    Settings(diesel::r2d2::Error),
}

/// Runs the migrations that the database doesn't have yet. On SQLite and MySQL it panics if one fails.
///
/// This changes settings of the connection that requests rely on, so it must not serve any. `sqlite_wal` turns the
/// write-ahead log of SQLite on, which the database keeps.
#[cfg_attr(not(postgresql), allow(clippy::unnecessary_wraps))]
pub(crate) fn migrate(
    conn: &mut DbConnInner,
    #[cfg_attr(not(sqlite), allow(unused_variables))] sqlite_wal: bool,
) -> Result<(), MigrationError> {
    // The runners are in the parent module, as the source file is part of the message of their panics
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(conn) => super::mysql_migrations::run_migrations(conn),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => super::postgresql_migrations::run_migrations(conn)?,
        #[cfg(sqlite)]
        DbConnInner::Sqlite(conn) => super::sqlite_migrations::run_migrations(conn, sqlite_wal),
    }
    Ok(())
}
