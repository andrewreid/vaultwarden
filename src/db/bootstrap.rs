//! The steps that bring a database to a usable state. They take all that they need as arguments and never read `CONFIG`,
//! so they can run before the shared config is loaded. See docs/ha/DB-02-database-bootstrap.md.
//!
//! In order: `connect`, `verify_deployment`, `migrate`, the conversions of `TwoFactor` inside `exclusively`, and then, once
//! that connection is closed, `DbPool::open`. `DbPool::from_config` runs them for a standalone server, which
//! has no deployment to verify. `admit` runs them for a managed one, whose pool is then `DbPool::open_deployment`.

use std::{
    io::{self, Write},
    panic, thread,
    time::Duration,
};

use diesel::{Connection, ConnectionError};

use super::{DbConnInner, DbConnType, models::TwoFactor};
use crate::provider::{Independent, Refusal, refuse};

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
const DEPLOYMENT_COMMENT: &str = "vaultwarden deployment ";

/// Reads the comment of the database that the session is connected to, as one nullable text. Every session that compares
/// its deployment uses this and `classify_deployment`, whatever its driver is.
#[cfg(postgresql)]
pub(crate) const DEPLOYMENT_QUERY: &str = "SELECT pg_catalog.shobj_description(oid, 'pg_database') \
    FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database()";

#[allow(dead_code, reason = "a build only has those of its databases")]
#[derive(Debug)]
pub(crate) enum DeploymentError {
    /// Only PostgreSQL databases can belong to a deployment.
    Unsupported,
    /// The database didn't answer the question. What the driver said can name the host and the user, so it isn't kept.
    Unavailable,
    /// The database has no deployment. This is never a reason to initialize it.
    Missing,
    /// The database belongs to another deployment.
    Mismatch,
}

impl std::fmt::Display for DeploymentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "only a PostgreSQL database can have a deployment identity",
            Self::Unavailable => "the deployment identity of the database can't be read",
            Self::Missing => "the database has no deployment identity",
            Self::Mismatch => "the database belongs to another deployment",
        })
    }
}

impl std::error::Error for DeploymentError {}

/// Compares what `DEPLOYMENT_QUERY` returned with the ID of this deployment, byte by byte.
#[cfg(postgresql)]
pub(crate) fn classify_deployment(comment: Option<&str>, expected: &str) -> Result<(), DeploymentError> {
    match comment.and_then(|comment| comment.strip_prefix(DEPLOYMENT_COMMENT)) {
        Some(id) if id == expected => Ok(()),
        Some(_) => Err(DeploymentError::Mismatch),
        None => Err(DeploymentError::Missing),
    }
}

/// Checks that the database belongs to this deployment. It only reads, and needs neither a table nor a migration.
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

            let comment = diesel::dsl::sql::<Nullable<Text>>(DEPLOYMENT_QUERY)
                .get_result::<Option<String>>(conn)
                .map_err(|_| DeploymentError::Unavailable)?;
            classify_deployment(comment.as_deref(), deployment_id)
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
    /// Managed startup reached a non-writer. Wait unready, then reconnect within the startup budget.
    NotWriter,
    /// The database didn't answer before the step began. Or a managed server lost its connection in a step.
    Unavailable(diesel::result::Error),
    /// The database has these migrations, which this build doesn't know, and `Incompatible::Refuse` was asked for.
    Unknown(Vec<String>),
    /// The database has no advisory locks, which it said like this, and `Incompatible::Refuse` was asked for.
    NoLocks(diesel::result::Error),
    /// What the driver said about the step that failed. Those before it are stored.
    Failed(String),
    /// The migrations are applied, but the connection didn't get the settings that the conversions need.
    Settings(diesel::r2d2::Error),
    /// Once the server had its turn, the database wasn't that of its deployment.
    Deployment(DeploymentError),
}

/// What to do if the database speaks the protocol of PostgreSQL, but isn't what servers need to share it: it has migrations
/// that this build doesn't know, from a newer version, another build or an operator. Or it has no advisory locks.
#[cfg_attr(not(postgresql), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Incompatible {
    /// Say so in a warning, and go on. This is what a standalone server does.
    Warn,
    /// Change nothing. For a server that is managed, see CFG-05 in docs/ha/DB-03-serialized-migrations.md.
    #[cfg_attr(not(postgresql), allow(dead_code))]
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
    /// The deployment that the database has to belong to at each turn. A standalone server has none.
    deployment_id: Option<String>,
}

impl Turns {
    pub(crate) fn new(wait: Duration, incompatible: Incompatible) -> Self {
        Self {
            wait,
            incompatible,
            unserialized: false,
            deployment_id: None,
        }
    }

    /// For a server that only changes the database of its deployment, and only if it knows all that is in there.
    pub(crate) fn of_deployment(wait: Duration, deployment_id: &str) -> Self {
        Self {
            deployment_id: Some(deployment_id.to_owned()),
            ..Self::new(wait, Incompatible::Refuse)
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

    use super::{DbConnInner, Incompatible, MigrationError, Turns, verify_deployment};

    /// Applications that share the database share the keys too, so this isn't a small number. `pg_locks` shows it in two
    /// halves, as the class 1987538281 and the object 1735549300.
    const KEY: i64 = i64::from_be_bytes(*b"vwmigrat");

    const POLL_INTERVAL: Duration = Duration::from_secs(1);

    /// A step reads what is left to do after it got the lock. With a stricter isolation, which the database or the role
    /// can have as its default, it would see what was there before it asked for the lock.
    const SEE_WHAT_OTHERS_STORED: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";

    /// The other columns limit how long a server that is gone or hangs keeps the lock: PostgreSQL ends its session, and with
    /// it the transaction, after 30 seconds in the transaction without a statement. That works through a connection pooler
    /// too, which still answers for a server that is gone. None of them limits a statement that runs, as PostgreSQL doesn't
    /// look at the connection meanwhile. The keep-alives only tell it that a peer has vanished, once it uses the connection
    /// again. All of them end with the transaction. See "Waiting" in docs/ha/DB-03-serialized-migrations.md.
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
                // Refuse is the managed bootstrap contract; Warn preserves standalone SQL exactly.
                check_writer(conn, turns)?;
                if !try_lock(postgresql(conn)).map_err(no_locks_or_error)? {
                    let is_over = started.elapsed() >= wait;
                    return Err(Rollback::Held(if is_over {
                        holder(postgresql(conn))?
                    } else {
                        None
                    }));
                }
                // Again with the lock, as the database can have changed hands or its role while this server waited for it
                check_writer(conn, turns)?;
                if let Some(deployment_id) = &turns.deployment_id {
                    verify_deployment(conn, deployment_id)
                        .map_err(|e| Rollback::Step(MigrationError::Deployment(e)))?;
                }
                let result = step(conn).map_err(Rollback::Step)?;
                is_done = true;
                Ok(result)
            });
            // Nothing of the step is stored, or all of it if only the answer to COMMIT was lost. The next connection of a
            // managed server finds out which, as each step reads what is left to do. The driver itself knows whether it still
            // has its connection, so this doesn't depend on what an error says.
            if turns.deployment_id.is_some()
                && matches!(result, Err(Rollback::Step(MigrationError::Failed(_)) | Rollback::Database(_)))
                && let Err(lost) = postgresql(conn).version()
            {
                return Err(MigrationError::Unavailable(lost));
            }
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

    fn check_writer(conn: &mut DbConnInner, turns: &Turns) -> Result<(), Rollback> {
        if turns.incompatible == Incompatible::Refuse {
            super::super::writer::verify(conn).map_err(|e| match e {
                Error::DatabaseError(diesel::result::DatabaseErrorKind::ReadOnlyTransaction, _) => {
                    Rollback::Step(MigrationError::NotWriter)
                }
                e => Rollback::Database(e),
            })?;
        }
        Ok(())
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

/// Brings the database of an independent bootstrap to the schema of this build, and its credentials to the current format.
/// It only connects to the one that `DATABASE_URL` names, and changes nothing unless that belongs to the deployment.
///
/// It returns once nothing is left to do and the connection is closed, or with why this server can't be admitted. This runs
/// before the logger, so what it has to say goes to stderr, and never has a text of the driver, which can name the host and
/// the user.
pub(crate) fn admit(independent: &Independent) -> Result<(), Refusal> {
    try_again(independent.db_attempts.get(), RETRY_INTERVAL, |wait| admit_once(independent, wait))
}

/// Calls `attempt` with how long it may wait for the lock, until it succeeds or it is no use to go on.
///
/// While another server migrates this waits without a limit. It only takes `attempts` that found no database, and as many
/// that found one which isn't the writer. Neither counts for the other, so a failover can't use up what is left for an outage.
pub(super) fn try_again(
    attempts: u32,
    interval: Duration,
    mut attempt: impl FnMut(Duration) -> Result<(), Setback>,
) -> Result<(), Refusal> {
    let mut failures = 0;
    let mut read_only = 0;
    // The first round doesn't wait, so that somebody who watches is told at once
    let mut wait = Duration::ZERO;
    loop {
        match attempt(wait) {
            Ok(()) => return Ok(()),
            Err(Setback::Held) => {
                let text = "Another server is migrating the database, waiting until it is done";
                let _written = writeln!(io::stderr(), "{text}");
                wait = MIGRATION_WAIT;
            }
            Err(Setback::Unavailable) => {
                failures += 1;
                if failures >= attempts {
                    return Err(Refusal::unavailable("database: unavailable"));
                }
                thread::sleep(interval);
            }
            Err(Setback::NotWriter) => {
                if read_only == 0 {
                    let text = "The database isn't the writer, waiting until it is";
                    let _written = writeln!(io::stderr(), "{text}");
                }
                read_only += 1;
                if read_only >= attempts {
                    return Err(Refusal::unavailable("database: not the writer"));
                }
                thread::sleep(interval);
            }
            Err(Setback::Refused(refusal)) => return Err(refusal),
        }
    }
}

/// As `util::retry_db` has it
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Why one try of `admit` didn't get to the end.
#[derive(Debug)]
pub(super) enum Setback {
    /// Another server had the lock for the whole round. This isn't a failure.
    Held,
    /// The database is a standby or read-only, and nothing was changed there.
    NotWriter,
    Unavailable,
    Refused(Refusal),
}

/// One connection, from its start to its end.
fn admit_once(independent: &Independent, wait: Duration) -> Result<(), Setback> {
    let deployment_id = &independent.deployment_id;
    let mut conn = connect_within(&independent.database, independent.db_timeout)?;
    let refuse = |e| Setback::from((e, deployment_id.as_str()));
    // Without the lock, so that it doesn't wait for that of another deployment
    verify_deployment(&mut conn, deployment_id).map_err(MigrationError::Deployment).map_err(refuse)?;
    let mut turns = Turns::of_deployment(wait, deployment_id);
    migrate(&mut conn, false, &mut turns).map_err(refuse)?;
    exclusively(&mut conn, &mut turns, convert_credentials).map_err(refuse)
}

/// The conversions can panic with what the driver said, and a release build doesn't unwind. So until they are done a panic
/// ends the process with the refusal of any other failed step.
fn convert_credentials(conn: &mut DbConnInner) -> Result<(), MigrationError> {
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| refuse(migration_failed())));
    let converted =
        TwoFactor::migrate_u2f_to_webauthn(conn).and_then(|()| TwoFactor::migrate_credential_to_passkey(conn));
    panic::set_hook(hook);
    converted.map_err(|e| MigrationError::Failed(e.to_string()))
}

fn migration_failed() -> Refusal {
    Refusal::unavailable("migration: failed")
}

impl From<ConnectError> for Setback {
    fn from(error: ConnectError) -> Self {
        match error {
            ConnectError::TimedOut | ConnectError::Failed => Self::Unavailable,
            // Another try would leave one more of them behind
            ConnectError::Unfinished => Self::Refused(Refusal::unavailable("database: unavailable")),
        }
    }
}

/// The error, and the deployment that the server belongs to.
impl From<(MigrationError, &str)> for Setback {
    fn from((error, deployment_id): (MigrationError, &str)) -> Self {
        Self::Refused(match error {
            MigrationError::Held(_) => return Self::Held,
            MigrationError::NotWriter => return Self::NotWriter,
            MigrationError::Unavailable(_) | MigrationError::Deployment(DeploymentError::Unavailable) => {
                return Self::Unavailable;
            }
            MigrationError::Deployment(e @ DeploymentError::Missing) => Refusal::config(format!(
                "deployment: {e}. If it is the right one, its owner can set it with\n  \
                COMMENT ON DATABASE <database> IS 'vaultwarden deployment {deployment_id}';"
            )),
            MigrationError::Deployment(e) => Refusal::config(format!("deployment: {e}")),
            MigrationError::Unknown(versions) => Refusal::config(format!(
                "migration: the database has migrations this version doesn't know: {}",
                versions.join(", ")
            )),
            MigrationError::NoLocks(_) => {
                Refusal::config("migration: the database has no advisory locks, which servers need to share it")
            }
            MigrationError::Failed(_) | MigrationError::Settings(_) => migration_failed(),
        })
    }
}

pub(crate) use admission::{ConnectError, InputError, LibpqUrl, WriterUrl, check_libpq_environment, connect_within};

/// What an independent bootstrap accepts as its database, before and while it connects. A standalone server uses none of it.
pub(crate) mod admission {
    use std::{
        collections::BTreeMap,
        ffi::OsStr,
        fmt, fs,
        net::{IpAddr, Ipv6Addr},
        path::Path,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use percent_encoding::percent_decode_str;
    use rustls::{
        RootCertStore,
        crypto::{CryptoProvider, aws_lc_rs},
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
        sign::CertifiedKey,
    };

    use super::{DbConnInner, DbConnType, connect};
    use crate::{db::query_logger::hide_establishing, error::Error};

    /// The parameters that `DATABASE_URL` may have. libpq knows all of them. Of the driver of the notification listener,
    /// `tokio-postgres`, these are shared except the three TLS files and keepalives_count, which its boundary translates.
    pub(crate) const PARAMETERS: [&str; 13] = [
        "application_name",
        "channel_binding",
        "connect_timeout",
        "keepalives",
        "keepalives_idle",
        "keepalives_interval",
        "keepalives_count",
        "sslcert",
        "sslkey",
        "sslmode",
        "sslrootcert",
        "target_session_attrs",
        "tcp_user_timeout",
    ];

    /// Other parameters of the two drivers. This only lets the error name them: what is in neither list is refused as well,
    /// but can be a part of a password that isn't percent-encoded.
    pub(crate) const REFUSED_PARAMETERS: [&str; 40] = [
        "client_encoding",
        "dbname",
        "fallback_application_name",
        "gssdelegation",
        "gssencmode",
        "gsslib",
        "host",
        "hostaddr",
        "keepalives_retries",
        "krbsrvname",
        "load_balance_hosts",
        "max_protocol_version",
        "min_protocol_version",
        "oauth_ca_file",
        "oauth_client_id",
        "oauth_client_secret",
        "oauth_issuer",
        "oauth_scope",
        "options",
        "passfile",
        "password",
        "port",
        "replication",
        "require_auth",
        "requirepeer",
        "scram_client_key",
        "scram_server_key",
        "service",
        "ssl",
        "ssl_max_protocol_version",
        "ssl_min_protocol_version",
        "sslcertmode",
        "sslcompression",
        "sslcrl",
        "sslcrldir",
        "sslkeylogfile",
        "sslnegotiation",
        "sslpassword",
        "sslsni",
        "user",
    ];

    /// The variables that libpq reads, up to version 19. It uses them for what the URL leaves open, and the driver of the
    /// notification listener doesn't. Not every name with this prefix is one: `PGID` and `PGDATA` are common in containers.
    pub(crate) const LIBPQ_VARIABLES: [&str; 44] = [
        "PGAPPNAME",
        "PGCHANNELBINDING",
        "PGCLIENTENCODING",
        "PGCONNECT_TIMEOUT",
        "PGDATABASE",
        "PGDATESTYLE",
        "PGGEQO",
        "PGGSSDELEGATION",
        "PGGSSENCMODE",
        "PGGSSLIB",
        "PGHOST",
        "PGHOSTADDR",
        "PGKRBSRVNAME",
        "PGLOADBALANCEHOSTS",
        "PGLOCALEDIR",
        "PGMAXPROTOCOLVERSION",
        "PGMINPROTOCOLVERSION",
        "PGOAUTHCAFILE",
        "PGOAUTHDEBUG",
        "PGOPTIONS",
        "PGPASSFILE",
        "PGPASSWORD",
        "PGPORT",
        "PGREQUIREAUTH",
        "PGREQUIREPEER",
        "PGREQUIRESSL",
        "PGSERVICE",
        "PGSERVICEFILE",
        "PGSSLCERT",
        "PGSSLCERTMODE",
        "PGSSLCOMPRESSION",
        "PGSSLCRL",
        "PGSSLCRLDIR",
        "PGSSLKEY",
        "PGSSLMAXPROTOCOLVERSION",
        "PGSSLMINPROTOCOLVERSION",
        "PGSSLMODE",
        "PGSSLNEGOTIATION",
        "PGSSLROOTCERT",
        "PGSSLSNI",
        "PGSYSCONFDIR",
        "PGTARGETSESSIONATTRS",
        "PGTZ",
        "PGUSER",
    ];

    /// Why an input is refused. It only holds texts of this file, so it can't contain anything of the URL.
    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum InputError {
        Url(&'static str),
        /// The name of the parameter, and what is wrong with it
        Parameter(&'static str, &'static str),
        /// The name of the variable
        Environment(&'static str),
    }

    impl fmt::Display for InputError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Url(problem) => write!(f, "DATABASE_URL {problem}"),
                Self::Parameter(name, problem) => write!(f, "DATABASE_URL parameter {name} {problem}"),
                Self::Environment(name) => {
                    write!(f, "{name} must not be set, as only DATABASE_URL may describe the connection")
                }
            }
        }
    }

    use InputError::{Parameter, Url};

    /// It is a device on every Unix, so no path below it can exist. libpq has a parameter to not send a certificate, but only
    /// since version 16, and an older one refuses a URL that has it.
    const NO_FILE: &str = "/dev/null";

    /// Refuses an environment that changes what libpq connects to. It takes the names of all variables, once the dotenv
    /// file is loaded. An empty variable counts too, as it does for libpq.
    pub(crate) fn check_libpq_environment(names: impl IntoIterator<Item: AsRef<OsStr>>) -> Result<(), InputError> {
        for name in names {
            if let Some(variable) = LIBPQ_VARIABLES.iter().find(|variable| name.as_ref() == **variable) {
                return Err(InputError::Environment(variable));
            }
        }
        Ok(())
    }

    /// A URL that leads to one PostgreSQL server, which has to prove who it is unless it is on this host.
    ///
    /// The URL itself isn't accessible. libpq gets `for_libpq`, and another driver has to be configured from `parts`.
    pub(crate) struct WriterUrl {
        url: String,
        parts: Parts,
    }

    /// It has the password.
    impl fmt::Debug for WriterUrl {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("WriterUrl(***)")
        }
    }

    /// What the URL says, decoded.
    #[allow(dead_code, reason = "for the listener, whose TLS settings come from here")]
    pub(crate) struct Parts {
        pub(crate) user: String,
        /// Only missing if there is a client certificate
        pub(crate) password: Option<String>,
        pub(crate) host: Host,
        pub(crate) port: u16,
        pub(crate) database: String,
        /// None is a connection without TLS, to this host
        pub(crate) tls: Option<Tls>,
        /// Those that aren't about TLS
        pub(crate) parameters: Parameters,
    }

    #[allow(dead_code, reason = "for the listener, whose TLS settings come from here")]
    pub(crate) enum Host {
        /// The folder of a Unix socket
        Socket(String),
        /// A name or an IP address
        Name(String),
    }

    /// Checks the certificate of the server, and that it is for the host.
    #[allow(dead_code, reason = "for the listener, whose TLS settings come from here")]
    pub(crate) struct Tls {
        pub(crate) roots: Roots,
        pub(crate) client: Option<ClientCertificate>,
    }

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum Roots {
        System,
        /// The path of a PEM file
        File(String),
    }

    /// The paths of two PEM files.
    #[allow(dead_code, reason = "for the listener, whose TLS settings come from here")]
    pub(crate) struct ClientCertificate {
        pub(crate) certificate: String,
        pub(crate) key: String,
    }

    pub(crate) type Parameters = BTreeMap<&'static str, String>;

    impl WriterUrl {
        #[allow(dead_code, reason = "for the listener, whose TLS settings come from here")]
        pub(crate) fn parts(&self) -> &Parts {
            &self.parts
        }

        /// The URL for libpq, whose attempts to connect should take about `limit`.
        ///
        /// If it can, libpq prefers the encryption of Kerberos to TLS, and then checks no certificate. So that is turned off.
        ///
        /// What the URL leaves open, libpq takes from the home directory: a password from `~/.pgpass`, and a client
        /// certificate and a revocation list from `~/.postgresql`. None of them was configured, nor would the listener use
        /// them. So each gets a path where nothing can be, which libpq takes for a file that is missing.
        ///
        /// No parameter can be there twice. `parse` refuses most of them, and the others are only added if they are missing.
        pub(crate) fn for_libpq(&self, limit: Duration) -> LibpqUrl {
            let mut url =
                format!("{}&gssencmode=disable&passfile={NO_FILE}/pgpass&sslcrl={NO_FILE}/root.crl", self.url);
            if self.parts.tls.as_ref().is_none_or(|tls| tls.client.is_none()) {
                url = format!("{url}&sslcert={NO_FILE}/postgresql.crt");
            }
            // Deployment-only transport defaults. Explicit operator choices remain authoritative.
            let seconds = limit.as_millis().div_ceil(1000).clamp(1, 2_147_483_647).to_string();
            for (name, value) in [
                ("connect_timeout", seconds.as_str()),
                ("tcp_user_timeout", "5000"),
                ("keepalives", "1"),
                ("keepalives_idle", "2"),
                ("keepalives_interval", "1"),
                ("keepalives_count", "3"),
            ] {
                if !self.parts.parameters.contains_key(name) {
                    url.push('&');
                    url.push_str(name);
                    url.push('=');
                    url.push_str(value);
                }
            }
            LibpqUrl(url)
        }

        /// This reads the files that the URL names. It splits the URL as the drivers do, and refuses it where they differ.
        pub(crate) fn parse(url: &str) -> Result<Self, InputError> {
            let rest = url
                .strip_prefix("postgresql://")
                .or_else(|| url.strip_prefix("postgres://"))
                .ok_or(Url("must be a postgresql:// or postgres:// URL"))?;
            if url.contains(|c: char| c.is_whitespace() || c.is_control()) {
                return Err(Url("has whitespace or control characters, which have to be percent-encoded"));
            }

            let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
            let (credentials, address) =
                authority.split_once('@').ok_or(Url("must have a user, and a password that is percent-encoded"))?;
            if address.contains('@') {
                return Err(Url(
                    "has more than one @ before the database, those of a password have to be percent-encoded",
                ));
            }
            let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
            let required = |text, problem| decode(text).filter(|text| !text.is_empty()).ok_or(Url(problem));
            let user = required(user, "must have a user")?;
            let database = required(database, "must have a database")?;
            let password = if password.is_empty() {
                None
            } else {
                Some(required(password, "has a password with an invalid percent-encoding")?)
            };
            let (host, port) = Host::parse(address)?;

            let mut parameters = parameters(query)?;
            let tls = Tls::take(&mut parameters, &host)?;
            if password.is_none() && tls.as_ref().is_none_or(|tls| tls.client.is_none()) {
                return Err(Url("must have a password or a client certificate"));
            }
            Ok(Self {
                url: url.to_owned(),
                parts: Parts {
                    user,
                    password,
                    host,
                    port,
                    database,
                    tls,
                    parameters,
                },
            })
        }
    }

    /// What libpq gets instead of the URL that was configured. Only `WriterUrl::for_libpq` makes one, and it can only be
    /// used to connect, so neither its text nor what the driver says about it gets any further.
    pub(crate) struct LibpqUrl(String);

    impl LibpqUrl {
        /// Fails if this build doesn't have PostgreSQL.
        pub(crate) fn conn_type(&self) -> Result<DbConnType, Error> {
            DbConnType::from_url(&self.0)
        }

        pub(crate) fn connect(&self) -> Result<DbConnInner, ConnectError> {
            let conn_type = self.conn_type().map_err(|_| ConnectError::Failed)?;
            hide_establishing(|| connect(&conn_type, &self.0)).map_err(|_| ConnectError::Failed)
        }

        #[cfg(test)]
        pub(crate) fn text(&self) -> &str {
            &self.0
        }
    }

    impl Host {
        fn parse(address: &str) -> Result<(Self, u16), InputError> {
            const INVALID: InputError = Url("must have a host name, an IP address or the folder of a Unix socket");

            let (host, port) = if let Some(rest) = address.strip_prefix('[') {
                let (host, port) = rest.split_once(']').ok_or(INVALID)?;
                host.parse::<Ipv6Addr>().map_err(|_| INVALID)?;
                let port = if port.is_empty() {
                    None
                } else {
                    Some(port.strip_prefix(':').ok_or(INVALID)?)
                };
                (host, port)
            } else {
                address.split_once(':').map_or((address, None), |(host, port)| (host, Some(port)))
            };
            let host = decode(host).ok_or(INVALID)?;
            // libpq splits the host after it decoded it
            if host.contains(',') || address.contains(',') {
                return Err(Url("must have exactly one host"));
            }
            let port = match port {
                None => 5432,
                Some(port) => Some(port)
                    .filter(|port| is_number(port))
                    .and_then(|port| port.parse().ok())
                    .filter(|port| *port > 0)
                    .ok_or(Url("has an invalid port"))?,
            };

            if host.starts_with('/') {
                return Ok((Self::Socket(host), port));
            }
            // The name that the certificate has to be for
            ServerName::try_from(host.as_str()).map_err(|_| INVALID)?;
            Ok((Self::Name(host), port))
        }

        fn is_local(&self) -> bool {
            match self {
                Self::Socket(_) => true,
                Self::Name(name) => {
                    name.eq_ignore_ascii_case("localhost") || name.parse().is_ok_and(|ip: IpAddr| ip.is_loopback())
                }
            }
        }
    }

    fn parameters(query: &str) -> Result<Parameters, InputError> {
        let mut parameters = Parameters::new();
        for parameter in query.split('&').filter(|_| !query.is_empty()) {
            let (name, value) = parameter.split_once('=').ok_or(Url("has a parameter without a value"))?;
            // The drivers decode the name too
            let name = decode(name).unwrap_or_default();
            let Some(name) = PARAMETERS.into_iter().find(|known| *known == name) else {
                return Err(match REFUSED_PARAMETERS.into_iter().find(|known| *known == name) {
                    Some(name) => Parameter(name, "is not supported"),
                    None => Url("has an unknown parameter"),
                });
            };
            let value = decode(value)
                .filter(|decoded| !decoded.is_empty() && !value.contains('='))
                .ok_or(Parameter(name, "is empty or not percent-encoded correctly"))?;
            check_value(name, &value)?;
            if parameters.insert(name, value).is_some() {
                return Err(Parameter(name, "is there more than once"));
            }
        }
        Ok(parameters)
    }

    /// Those that don't depend on others. Each is one that both drivers take.
    fn check_value(name: &'static str, value: &str) -> Result<(), InputError> {
        let problem = match name {
            "target_session_attrs" if value != "read-write" => "must be read-write",
            "channel_binding" if !["disable", "prefer", "require"].contains(&value) => {
                "must be disable, prefer or require"
            }
            // libpq would wait without an end
            "connect_timeout" if value.bytes().all(|b| b == b'0') => "must not be zero",
            "connect_timeout"
            | "keepalives"
            | "keepalives_idle"
            | "keepalives_interval"
            | "keepalives_count"
            | "tcp_user_timeout"
                if !is_number(value) || value.parse::<i32>().is_err() =>
            {
                "must be a number"
            }
            _ => return Ok(()),
        };
        Err(Parameter(name, problem))
    }

    impl Tls {
        /// Removes what is about TLS from the parameters.
        fn take(parameters: &mut Parameters, host: &Host) -> Result<Option<Self>, InputError> {
            const FILES: [&str; 3] = ["sslrootcert", "sslcert", "sslkey"];

            match (parameters.remove("sslmode").as_deref(), host) {
                // libpq never uses TLS on a Unix socket, whatever the mode is
                (Some("verify-full"), Host::Socket(_)) => {
                    return Err(Parameter("sslmode", "must be disable for a Unix socket"));
                }
                (Some("verify-full"), Host::Name(_)) => {}
                (Some("disable"), host) if host.is_local() => {
                    // They would have no effect
                    return match FILES.into_iter().find(|name| parameters.contains_key(name)) {
                        Some(name) => Err(Parameter(name, "needs sslmode=verify-full")),
                        None => Ok(None),
                    };
                }
                _ => return Err(Parameter("sslmode", "must be verify-full")),
            }

            let [roots, certificate, key] = FILES.map(|name| parameters.remove(name));
            let roots = match roots {
                None => return Err(Parameter("sslrootcert", "is required, as system or as the path of a PEM file")),
                Some(system) if system == "system" => Roots::System,
                Some(path) => {
                    certificates("sslrootcert", &path)?;
                    Roots::File(path)
                }
            };
            let client = match (certificate, key) {
                (None, None) => None,
                (Some(_), None) => return Err(Parameter("sslkey", "is required with sslcert")),
                (None, Some(_)) => return Err(Parameter("sslcert", "is required with sslkey")),
                (Some(certificate), Some(key)) => {
                    check_client_certificate(&certificate, &key)?;
                    Some(ClientCertificate {
                        certificate,
                        key,
                    })
                }
            };
            Ok(Some(Self {
                roots,
                client,
            }))
        }
    }

    /// The labels of the blocks in a PEM file, or none if the drivers could find other blocks in it.
    fn pem_labels(content: &[u8]) -> Option<Vec<&str>> {
        const BEGIN: &str = "-----BEGIN";

        let content = str::from_utf8(content).ok()?;
        let labels: Vec<_> = content
            .split(['\n', '\r'])
            .filter_map(|line| line.strip_prefix(BEGIN)?.strip_prefix(' ')?.trim_end().strip_suffix("-----"))
            .collect();
        (labels.len() == content.matches(BEGIN).count()).then_some(labels)
    }

    /// Reads a file of certificates. OpenSSL takes those with other labels too, which would only be trusted by libpq.
    fn certificates(name: &'static str, path: &str) -> Result<Vec<CertificateDer<'static>>, InputError> {
        check_absolute(name, path)?;
        let read = || {
            let content = fs::read(path).ok()?;
            let labels = pem_labels(&content)?;
            if labels.is_empty() || labels.iter().any(|label| *label != "CERTIFICATE") {
                return None;
            }
            let found: Vec<_> = CertificateDer::pem_slice_iter(&content).collect::<Result<_, _>>().ok()?;
            // Only to parse them, which the PEM parser doesn't
            let mut store = RootCertStore::empty();
            found.iter().all(|certificate| store.add(certificate.clone()).is_ok()).then_some(found)
        };
        read().ok_or(Parameter(name, "must be a readable PEM file with valid certificates only"))
    }

    /// Reads a file with one key. Of several, the drivers don't use the same: OpenSSL takes the first, also if it is encrypted.
    fn private_key(path: &str, provider: &CryptoProvider) -> Result<PrivateKeyDer<'static>, InputError> {
        check_absolute("sslkey", path)?;
        if fs::metadata(path).is_ok_and(|file| !libpq_takes_key(&file)) {
            return Err(Parameter(
                "sslkey",
                "must be a file that only its owner can access, or that belongs to root and its group can read",
            ));
        }
        let read = || {
            let content = fs::read(path).ok()?;
            let mut keys = pem_labels(&content)?.into_iter().filter(|label| label.ends_with("PRIVATE KEY"));
            let (Some("PRIVATE KEY" | "EC PRIVATE KEY" | "RSA PRIVATE KEY"), None) = (keys.next(), keys.next()) else {
                return None;
            };
            let key = PrivateKeyDer::from_pem_slice(&content).ok()?;
            provider.key_provider.load_private_key(key.clone_key()).is_ok().then_some(key)
        };
        read().ok_or(Parameter("sslkey", "must be a readable PEM file with one valid unencrypted private key"))
    }

    /// libpq refuses a key that others can read, which would only show as a failed connection.
    #[cfg(unix)]
    fn libpq_takes_key(file: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;

        let others = if file.uid() == 0 {
            0o037
        } else {
            0o077
        };
        file.is_file() && file.mode() & others == 0
    }

    #[cfg(not(unix))]
    fn libpq_takes_key(file: &fs::Metadata) -> bool {
        file.is_file()
    }

    fn check_client_certificate(certificate: &str, key: &str) -> Result<(), InputError> {
        let provider = aws_lc_rs::default_provider();
        let chain = certificates("sslcert", certificate)?;
        let key = private_key(key, &provider)?;
        match CertifiedKey::from_der(chain, key, &provider) {
            Ok(_) => Ok(()),
            Err(_) => Err(Parameter("sslkey", "must be the key of the first certificate of sslcert")),
        }
    }

    fn check_absolute(name: &'static str, path: &str) -> Result<(), InputError> {
        if Path::new(path).is_absolute() {
            Ok(())
        } else {
            Err(Parameter(name, "must be an absolute path"))
        }
    }

    fn is_number(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
    }

    /// As strict as libpq is: each `%` starts a byte in hexadecimal, and none is zero. It has to be UTF-8 in addition.
    fn decode(text: &str) -> Option<String> {
        let is_byte = |rest: &str| rest.len() >= 2 && rest.bytes().take(2).all(|b| b.is_ascii_hexdigit());
        if !text.split('%').skip(1).all(is_byte) {
            return None;
        }
        let text = percent_decode_str(text).decode_utf8().ok()?;
        (!text.contains('\0')).then(|| text.into_owned())
    }

    /// Why there is no connection. What the driver said isn't part of it, as that can name the host and the user.
    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum ConnectError {
        TimedOut,
        Failed,
        /// It timed out, and the driver still hasn't given up.
        Unfinished,
    }

    /// How much longer than twice the limit the driver may take to give up. libpq counts in whole seconds, and takes two for
    /// one.
    const GRACE: Duration = Duration::from_secs(5);

    /// Opens a single connection as `connect` does, but fails if that takes longer than `limit`. A driver can't be
    /// interrupted, so this then waits until it gives up, and a caller who tries again never has two attempts under way.
    /// Without a `connect_timeout` in the URL that is at about the same time, for each address that the host has. If it takes
    /// much longer, such as for the lookup of a name, its thread stays behind and the error says so.
    pub(crate) fn connect_within(writer: &WriterUrl, limit: Duration) -> Result<DbConnInner, ConnectError> {
        let url = writer.for_libpq(limit);
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("database-connect".to_owned())
            .spawn(move || drop(sender.send(url.connect())))
            .map_err(|_| ConnectError::Failed)?;
        match receiver.recv_timeout(limit) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ConnectError::Failed),
            Err(mpsc::RecvTimeoutError::Timeout) => match receiver.recv_timeout(limit + GRACE) {
                Err(mpsc::RecvTimeoutError::Timeout) => Err(ConnectError::Unfinished),
                // A connection that came too late is closed here
                Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => Err(ConnectError::TimedOut),
            },
        }
    }
}
