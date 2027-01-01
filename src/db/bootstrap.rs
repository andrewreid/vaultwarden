//! The steps that bring a database to a usable state. They take all that they need as arguments and never read `CONFIG`,
//! so they can run before the shared config is loaded. See docs/ha/DB-02-database-bootstrap.md.
//!
//! In order: `connect`, `verify_deployment`, `migrate`, and then, once that connection is closed, `DbPool::open`.
//! `DbPool::from_config` runs them for a standalone server, which has no deployment to verify.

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

/// What precedes the ID of the deployment in the comment of a PostgreSQL database. Provisional, DB-03 decides.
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

/// Runs the migrations that the database doesn't have yet. Panics if one fails.
///
/// This changes settings of the connection that requests rely on, so it must not serve any. `sqlite_wal` turns the
/// write-ahead log of SQLite on, which the database keeps.
pub(crate) fn migrate(conn: &mut DbConnInner, #[cfg_attr(not(sqlite), allow(unused_variables))] sqlite_wal: bool) {
    // The runners are in the parent module, as the source file is part of the message of their panics
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(conn) => super::mysql_migrations::run_migrations(conn),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => super::postgresql_migrations::run_migrations(conn),
        #[cfg(sqlite)]
        DbConnInner::Sqlite(conn) => super::sqlite_migrations::run_migrations(conn, sqlite_wal),
    }
}
