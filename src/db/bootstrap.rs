//! The steps that bring a database to a usable state. They take all that they need as arguments and never read `CONFIG`,
//! so they can run before the shared config is loaded. See docs/ha/DB-02-database-bootstrap.md.
//!
//! In order: `connect`, `verify_deployment`, `migrate`, the conversions of `TwoFactor` inside `exclusively`, and then, once
//! that connection is closed, `DbPool::open`. `DbPool::from_config` runs them for a standalone server, which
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

/// How long a server waits for its turn, before it starts over with a new connection. It is also how often it then says
/// so.
pub(crate) const MIGRATION_WAIT: Duration = Duration::from_secs(30);

#[cfg_attr(not(postgresql), allow(dead_code))]
#[derive(Debug)]
pub(crate) enum MigrationError {
    /// Another server is in a step all this time, on the connection with this process ID, if PostgreSQL told it.
    Held(Option<i32>),
    /// The database didn't answer before the step began.
    Unavailable(diesel::result::Error),
    /// The database has these migrations, which this build doesn't know, and `Incompatible::Refuse` was asked for.
    Unknown(Vec<String>),
    /// The database has no advisory locks, which it said like this, and `Incompatible::Refuse` was asked for.
    NoLocks(diesel::result::Error),
    /// What the driver said about the step that failed. Those before it are stored.
    Failed(String),
    /// The migrations are applied, but the connection didn't get the settings that the conversions need.
    Settings(diesel::r2d2::Error),
}

/// What to do if the database speaks the protocol of PostgreSQL, but isn't what servers need to share it: it has migrations
/// that this build doesn't know, from a newer version, another build or an operator. Or it has no advisory locks.
#[cfg_attr(not(postgresql), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Incompatible {
    /// Say so in a warning, and go on. This is what a standalone server does.
    Warn,
    /// Change nothing. For a server that is managed, see CFG-05 in docs/ha/DB-03-serialized-migrations.md.
    #[allow(dead_code, reason = "pending provider integration")]
    Refuse,
}

/// How a server takes turns with the others, for all steps of a start.
#[cfg_attr(not(postgresql), allow(dead_code))]
pub(crate) struct Turns {
    /// How long it waits for one.
    wait: Duration,
    pub(super) incompatible: Incompatible,
    /// The database has no locks, and `incompatible` allows that.
    unserialized: bool,
}

impl Turns {
    pub(crate) fn new(wait: Duration, incompatible: Incompatible) -> Self {
        Self {
            wait,
            incompatible,
            unserialized: false,
        }
    }
}

/// Runs one step while no other server that uses this function can be in its own, on the same database. Everything that
/// changes the schema, or converts data at the start, has to be in such a step.
///
/// On PostgreSQL the step is a transaction that holds a lock. So it is stored as a whole while it has the lock, or not at
/// all, and the lock ends with it. Another server can have done the step since an earlier look, so **it has to read what
/// is left to do itself**. It runs again if the lock wasn't free, but never twice with the lock.
///
/// The other databases have no lock, there it only runs the step. So it does on one that is only compatible with PostgreSQL
/// and has no advisory locks, unless `turns` refuses that.
#[cfg_attr(not(all(postgresql, any(mysql, sqlite))), allow(unused_mut, unused_variables))]
pub(crate) fn exclusively<T>(
    conn: &mut DbConnInner,
    turns: &mut Turns,
    mut step: impl FnMut(&mut DbConnInner) -> Result<T, MigrationError>,
) -> Result<T, MigrationError> {
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => step(conn),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(_) => postgresql_lock::in_turn(conn, turns, step),
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => step(conn),
    }
}

/// An advisory lock that belongs to a transaction. PostgreSQL releases it with that, however it ends, and a connection
/// pooler keeps a transaction on one session. See docs/ha/DB-03-serialized-migrations.md.
#[cfg(postgresql)]
pub(super) mod postgresql_lock {
    use std::{
        thread::sleep,
        time::{Duration, Instant},
    };

    use diesel::{
        Connection, OptionalExtension, PgConnection, QueryResult, QueryableByName, RunQueryDsl,
        connection::SimpleConnection,
        pg::sql_state,
        result::Error,
        sql_query,
        sql_types::{BigInt, Bool, Integer},
    };

    use super::{DbConnInner, Incompatible, MigrationError, Turns};

    /// Applications that share the database share the keys too, so this isn't a small number. `pg_locks` shows it in two
    /// halves, as the class 1987538281 and the object 1735549300.
    const KEY: i64 = i64::from_be_bytes(*b"vwmigrat");

    const POLL_INTERVAL: Duration = Duration::from_secs(1);

    /// A step reads what is left to do after it got the lock. With a stricter isolation, which the database or the role
    /// can have as its default, it would see what was there before it asked for the lock.
    const SEE_WHAT_OTHERS_STORED: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";

    /// The other columns let PostgreSQL end the transaction, and with it the lock, if the server that has it is gone or
    /// hangs. It does that after 30 seconds without a statement. That works through a connection pooler too, which still
    /// answers for a server that is gone. The keep-alives notice one that is gone during a statement, or while it gets the
    /// answer. All of them end with the transaction.
    const TRY_LOCK: &str = "SELECT pg_catalog.pg_try_advisory_xact_lock($1) AS acquired, \
        pg_catalog.set_config('idle_in_transaction_session_timeout', '30s', true), \
        pg_catalog.set_config('tcp_keepalives_idle', '30', true), \
        pg_catalog.set_config('tcp_keepalives_interval', '10', true), \
        pg_catalog.set_config('tcp_keepalives_count', '3', true)";

    const HOLDER: &str = "SELECT pid FROM pg_catalog.pg_locks WHERE locktype = 'advisory' AND granted \
        AND classid = ($1 >> 32)::oid AND objid = ($1 & 4294967295)::oid AND objsubid = 1 \
        AND database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())";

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

    /// Why a transaction was rolled back.
    enum Rollback {
        Held(Option<i32>),
        NoLocks(Error),
        Step(MigrationError),
        Database(Error),
    }

    impl From<Error> for Rollback {
        fn from(e: Error) -> Self {
            Self::Database(e)
        }
    }

    /// The connection, which `exclusively` only hands to this module if it is one to PostgreSQL.
    pub(crate) fn postgresql(conn: &mut DbConnInner) -> &mut PgConnection {
        match conn {
            DbConnInner::Postgresql(conn) => conn,
            #[cfg(any(mysql, sqlite))]
            _ => unreachable!("not a connection to PostgreSQL"),
        }
    }

    /// Asks again until the lock is free, each time in a transaction of its own. Waiting in PostgreSQL instead would keep
    /// a statement open all the time, which some migrations can wait for in turn, and a session of a connection pooler.
    pub(crate) fn in_turn<T>(
        conn: &mut DbConnInner,
        turns: &mut Turns,
        mut step: impl FnMut(&mut DbConnInner) -> Result<T, MigrationError>,
    ) -> Result<T, MigrationError> {
        if turns.unserialized {
            return step(conn);
        }
        let wait = turns.wait;
        let started = Instant::now();
        let mut waiting = false;
        loop {
            let mut is_done = false;
            let result = conn.transaction(|conn| {
                conn.batch_execute(SEE_WHAT_OTHERS_STORED)?;
                if !try_lock(postgresql(conn)).map_err(no_locks_or_error)? {
                    let is_over = started.elapsed() >= wait;
                    return Err(Rollback::Held(if is_over {
                        holder(postgresql(conn))?
                    } else {
                        None
                    }));
                }
                let result = step(conn).map_err(Rollback::Step)?;
                is_done = true;
                Ok(result)
            });
            match result {
                Ok(result) => return Ok(result),
                Err(Rollback::Step(e)) => return Err(e),
                Err(Rollback::NoLocks(e)) if turns.incompatible == Incompatible::Refuse => {
                    return Err(MigrationError::NoLocks(e));
                }
                Err(Rollback::NoLocks(e)) => {
                    warn!(
                        "The database has no advisory locks, so migrations are not serialized: {e}. Never start more than \
                        one server at a time on it"
                    );
                    turns.unserialized = true;
                    return step(conn);
                }
                // The transaction couldn't be committed
                Err(Rollback::Database(e)) if is_done => return Err(MigrationError::Failed(format!("{e:?}"))),
                Err(Rollback::Database(e)) => return Err(MigrationError::Unavailable(e)),
                Err(Rollback::Held(pid)) if started.elapsed() >= wait => return Err(MigrationError::Held(pid)),
                Err(Rollback::Held(_)) => {}
            }
            if !waiting {
                info!("Another server is migrating the database, waiting until it is done");
                waiting = true;
            }
            sleep(POLL_INTERVAL.min(wait));
        }
    }

    /// Only if the database itself says that it doesn't have what was asked for. After any other error it may well have
    /// locks, and another server can hold one.
    fn no_locks_or_error(e: Error) -> Rollback {
        match &e {
            Error::DatabaseError(_, info)
                if matches!(
                    info.sqlstate(),
                    Some(sql_state::UNDEFINED_FUNCTION | sql_state::FEATURE_NOT_SUPPORTED)
                ) =>
            {
                Rollback::NoLocks(e)
            }
            _ => Rollback::Database(e),
        }
    }

    fn try_lock(conn: &mut PgConnection) -> QueryResult<bool> {
        sql_query(TRY_LOCK).bind::<BigInt, _>(KEY).get_result::<Acquired>(conn).map(|row| row.acquired)
    }

    fn holder(conn: &mut PgConnection) -> QueryResult<Option<i32>> {
        sql_query(HOLDER).bind::<BigInt, _>(KEY).get_result::<Holder>(conn).optional().map(|row| row.map(|row| row.pid))
    }
}

/// Runs the migrations that the database doesn't have yet. On SQLite and MySQL it panics if one fails.
///
/// On PostgreSQL each is a step of its own, for which it takes `turns`.
///
/// This changes settings of the connection that requests rely on, so it must not serve any. `sqlite_wal` turns the
/// write-ahead log of SQLite on, which the database keeps.
#[cfg_attr(not(postgresql), allow(unused_variables, clippy::unnecessary_wraps))]
pub(crate) fn migrate(
    conn: &mut DbConnInner,
    #[cfg_attr(not(sqlite), allow(unused_variables))] sqlite_wal: bool,
    turns: &mut Turns,
) -> Result<(), MigrationError> {
    // The runners are in the parent module, as the source file is part of the message of their panics
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(conn) => super::mysql_migrations::run_migrations(conn),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(_) => super::postgresql_migrations::run_migrations(conn, turns)?,
        #[cfg(sqlite)]
        DbConnInner::Sqlite(conn) => super::sqlite_migrations::run_migrations(conn, sqlite_wal),
    }
    Ok(())
}
