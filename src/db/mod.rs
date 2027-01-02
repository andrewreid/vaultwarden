pub(crate) mod bootstrap;
mod query_logger;
#[cfg(test)]
mod tests;
mod writer;

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bootstrap::{LibpqUrl, WriterUrl};
use diesel::{
    RunQueryDsl,
    connection::SimpleConnection,
    r2d2::{CustomizeConnection, Pool, PooledConnection},
};
use rocket::{
    Request,
    http::Status,
    request::{FromRequest, Outcome},
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

use crate::{
    CONFIG,
    db::{
        bootstrap::{Incompatible, MigrationError, Turns},
        models::{Cipher, CipherId, CollectionId, MembershipId, OrganizationId, User, UserId},
    },
    error::{Error, MapResult},
    jobs::{self, Lease},
};

#[cfg(postgresql)]
use models::{GroupId, MembershipStatus, MembershipType};

// These changes are based on Rocket 0.5-rc wrapper of Diesel: https://github.com/SergioBenitez/Rocket/blob/v0.5-rc/contrib/sync_db_pools
// A wrapper around spawn_blocking that propagates panics to the calling code.
pub async fn run_blocking<F, R>(job: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match tokio::task::spawn_blocking(job).await {
        Ok(ret) => ret,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => unreachable!("spawn_blocking tasks are never cancelled"),
        },
    }
}

// This is used to generate the main DbConn and DbPool enums, which contain one variant for each database supported
#[derive(diesel::MultiConnection)]
pub enum DbConnInner {
    #[cfg(mysql)]
    Mysql(diesel::mysql::MysqlConnection),
    #[cfg(postgresql)]
    Postgresql(diesel::pg::PgConnection),
    #[cfg(sqlite)]
    Sqlite(diesel::sqlite::SqliteConnection),
}

/// Custom connection manager that implements manual connection establishment
pub struct DbConnManager {
    database: Database,
}

enum Database {
    /// That of a standalone server, with the URL as it is configured
    Standalone(String),
    /// That of a deployment. The pool logs and returns the errors that it gets, so none of them is from the driver, which
    /// can name the host and the user.
    Deployment(LibpqUrl),
}

/// An error for the pool with a text of our own.
fn pool_error(text: &impl ToString) -> diesel::r2d2::Error {
    diesel::r2d2::Error::ConnectionError(diesel::ConnectionError::BadConnection(text.to_string()))
}

impl DbConnManager {
    pub fn new(database_url: &str) -> Self {
        Self {
            database: Database::Standalone(database_url.to_owned()),
        }
    }

    fn conn_type(&self) -> Result<DbConnType, Error> {
        match &self.database {
            Database::Standalone(url) => DbConnType::from_url(url),
            Database::Deployment(url) => url.conn_type(),
        }
    }

    fn establish_connection(&self) -> Result<DbConnInner, diesel::r2d2::Error> {
        let url = match &self.database {
            Database::Standalone(url) => url,
            Database::Deployment(url) => {
                return url
                    .connect()
                    .map_err(|_| pool_error(&"the database can't be reached or refused the connection"));
            }
        };
        match DbConnType::from_url(url) {
            Ok(conn_type) => Ok(bootstrap::connect(&conn_type, url)?),
            Err(e) => Err(diesel::r2d2::Error::ConnectionError(diesel::ConnectionError::InvalidConnectionUrl(
                format!("Unable to estabilsh a connection: {e:?}"),
            ))),
        }
    }
}

impl diesel::r2d2::ManageConnection for DbConnManager {
    type Connection = DbConnInner;
    type Error = diesel::r2d2::Error;

    fn connect(&self) -> Result<Self::Connection, Self::Error> {
        self.establish_connection()
    }

    fn is_valid(&self, conn: &mut Self::Connection) -> Result<(), Self::Error> {
        use diesel::r2d2::R2D2Connection;
        if matches!(self.database, Database::Deployment(_)) {
            return writer::verify(conn).map_err(|_| pool_error(&"the database writer is unavailable"));
        }
        conn.ping().map_err(|e| match self.database {
            Database::Standalone(_) => diesel::r2d2::Error::QueryError(e),
            Database::Deployment(_) => pool_error(&"the connection to the database was lost"),
        })
    }

    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        use diesel::r2d2::R2D2Connection;
        conn.is_broken()
    }
}

#[derive(Eq, PartialEq)]
pub enum DbConnType {
    #[cfg(mysql)]
    Mysql,
    #[cfg(postgresql)]
    Postgresql,
    #[cfg(sqlite)]
    Sqlite,
}

pub static ACTIVE_DB_TYPE: OnceLock<DbConnType> = OnceLock::new();

pub struct DbConn {
    deployment: bool,
    conn: Arc<Mutex<Option<PooledConnection<DbConnManager>>>>,
    permit: Option<OwnedSemaphorePermit>,
    transaction_open: AtomicBool,
    revision_transaction: std::sync::Mutex<Option<RevisionTransaction>>,
    account: RequestAccount,
    /// That of the scheduled job which has this connection. Each transaction then checks it first.
    lease: Option<Lease>,
    #[cfg(mysql)]
    mysql: Option<MysqlTransactionMode>,
}

/// The account that a request authenticated as, shared by all connections of that request. Jobs and anonymous requests
/// have none.
type RequestAccount = Arc<std::sync::Mutex<Option<AccountKey>>>;

/// An account with its private key, which the user key wraps. Only a key rotation replaces the private key of an account
/// that has one, so a different one means that the user key was replaced.
#[derive(Clone)]
pub(crate) struct AccountKey {
    pub(crate) user: UserId,
    pub(crate) private_key: Option<String>,
}

#[derive(Default)]
struct RevisionTransaction {
    /// Users whose revision the outer transaction writes before COMMIT.
    pending: Vec<UserId>,
    #[cfg(postgresql)]
    authority_orgs: Option<Vec<OrganizationId>>,
    #[cfg(postgresql)]
    personal_cipher_plan: bool,
    #[cfg(postgresql)]
    authority_cipher_ids: Vec<CipherId>,
    #[cfg(mysql)]
    prelocked: Option<Vec<UserId>>,
}

/// The user rows a write may touch directly, through foreign keys or through a revision bump.
/// InnoDB locks the entire scope before the operation. The actual revision recipients are queued separately.
#[cfg_attr(not(mysql), allow(dead_code))]
pub(crate) enum RevisionScope {
    Users(Vec<UserId>),
    Organization(OrganizationId, Vec<UserId>),
    OrganizationActor(OrganizationId, UserId),
    OrganizationPurge(OrganizationId, UserId),
    MemberEdit(OrganizationId, [UserId; 2]),
    Collection(CollectionId, Vec<UserId>),
    CollectionGrant(CollectionId, UserId),
    #[cfg(postgresql)]
    OrganizationGrants(OrganizationId, UserId, GrantFence),
    Cipher(CipherId, UserId),
    Ciphers(Vec<CipherId>, UserId),
    Membership(MembershipId),
    All,
}

/// Grant rows can be absent. Fence their old and posted recipients by membership under the organization gate.
#[cfg(postgresql)]
pub(crate) enum GrantFence {
    Group {
        id: GroupId,
        collections: Vec<CollectionId>,
        members: Vec<MembershipId>,
        access_all: bool,
    },
    Collections {
        touched: Vec<CollectionId>,
        groups: Vec<GroupId>,
        members: Vec<MembershipId>,
    },
}

#[cfg(postgresql)]
impl GrantFence {
    fn lock(
        &self,
        org: &OrganizationId,
        actor: &UserId,
        conn: &mut diesel::pg::PgConnection,
    ) -> diesel::QueryResult<()> {
        use diesel::sql_types::{Array, Bool, Integer, Nullable, Text};

        let (old_group, touched, groups, members, access_all): (Option<&str>, &[_], &[_], _, _) = match self {
            Self::Group {
                id,
                collections,
                members,
                access_all,
            } => (Some(id.as_ref()), collections, &[], members, *access_all),
            Self::Collections {
                touched,
                groups,
                members,
            } => (None, touched, groups, members, false),
        };
        diesel::sql_query(
            r#"WITH touched AS (
                   SELECT unnest($6::text[]) AS id
                   UNION SELECT collections_uuid FROM collections_groups WHERE groups_uuid = $4
               )
               SELECT "users_organizations"."uuid"
               FROM "users_organizations"
               WHERE org_uuid = $1 AND (
                   user_uuid = $2 OR uuid = ANY($3)
                   OR $7 OR EXISTS (SELECT 1 FROM groups WHERE uuid = $4 AND organizations_uuid = $1 AND access_all)
                   OR EXISTS (SELECT 1 FROM groups_users gu
                              WHERE gu.users_organizations_uuid = "users_organizations"."uuid"
                                AND (gu.groups_uuid = $4 OR gu.groups_uuid = ANY($5)
                                  OR EXISTS (SELECT 1 FROM collections_groups cg
                                             WHERE cg.collections_uuid IN (SELECT id FROM touched)
                                               AND cg.groups_uuid = gu.groups_uuid)))
                   OR EXISTS (SELECT 1 FROM users_collections uc
                              WHERE uc.collection_uuid IN (SELECT id FROM touched)
                                AND uc.user_uuid = "users_organizations"."user_uuid")
                   OR (status = $8 AND (
                       access_all OR atype = ANY($9)
                       OR (atype = $10 AND edit_any_collection)
                       OR EXISTS (SELECT 1 FROM groups_users gu JOIN groups g ON g.uuid = gu.groups_uuid
                                  WHERE gu.users_organizations_uuid = "users_organizations"."uuid"
                                    AND g.organizations_uuid = $1 AND g.access_all)
                   ))
               )
               ORDER BY "users_organizations"."uuid" FOR NO KEY UPDATE"#,
        )
        .bind::<Text, _>(org.as_ref())
        .bind::<Text, _>(actor.as_ref())
        .bind::<Array<Text>, _>(members.iter().map(|id| id.as_str()).collect::<Vec<_>>())
        .bind::<Nullable<Text>, _>(old_group)
        .bind::<Array<Text>, _>(groups.iter().map(|id| id.as_str()).collect::<Vec<_>>())
        .bind::<Array<Text>, _>(touched.iter().map(|id| id.as_str()).collect::<Vec<_>>())
        .bind::<Bool, _>(access_all)
        .bind::<Integer, _>(MembershipStatus::Confirmed as i32)
        .bind::<Array<Integer>, _>(vec![MembershipType::Owner as i32, MembershipType::Admin as i32])
        .bind::<Integer, _>(MembershipType::Custom as i32)
        .execute(conn)?;
        Ok(())
    }
}

impl RevisionScope {
    pub(crate) fn user(user: &UserId) -> Self {
        Self::Users(vec![user.clone()])
    }

    pub(crate) fn organization(org: &OrganizationId, extra: &[UserId]) -> Self {
        Self::Organization(org.clone(), extra.to_vec())
    }

    pub(crate) fn organization_actor(org: &OrganizationId, actor: &UserId) -> Self {
        Self::OrganizationActor(org.clone(), actor.clone())
    }

    pub(crate) fn for_cipher(cipher: &Cipher, actor: Option<&UserId>) -> Self {
        let mut users: Vec<_> = actor.cloned().into_iter().collect();
        users.extend(cipher.user_uuid.clone());
        match &cipher.organization_uuid {
            Some(org) => Self::Organization(org.clone(), users),
            None => Self::Users(users),
        }
    }
}

const LEASE_LOST: &str = "The scheduled job has lost its claim";

#[cfg(mysql)]
const REVISION_SCOPE_CHANGED: &str = "The users affected by this change were not all locked. Please retry the request.";

#[cfg(mysql)]
#[derive(Clone, Copy)]
enum MysqlTransactionMode {
    ReadCommitted,
    ServerDefault,
}

#[cfg(mysql)]
impl MysqlTransactionMode {
    fn detect(pool: &Pool<DbConnManager>) -> Self {
        #[derive(diesel::QueryableByName)]
        struct BinlogFormat {
            #[diesel(sql_type = diesel::sql_types::Text)]
            format: String,
        }

        if let Ok(mut conn) = pool.get() {
            let format =
                diesel::sql_query("SELECT @@SESSION.binlog_format AS format").get_result::<BinlogFormat>(&mut *conn);
            match format {
                Ok(result) if !result.format.eq_ignore_ascii_case("STATEMENT") => return Self::ReadCommitted,
                Ok(_) => warn!(
                    "binlog_format=STATEMENT: using the configured transaction isolation. On MariaDB with snapshot isolation, clients may need to retry concurrent writes that fail with error 1020."
                ),
                Err(error) => {
                    warn!("Could not read binlog_format ({error}); using the configured transaction isolation.");
                }
            }
        } else {
            warn!("Could not get a connection to inspect binlog_format; using the configured transaction isolation.");
        }
        Self::ServerDefault
    }
}

#[derive(Debug)]
pub struct DbConnOptions {
    pub init_stmts: String,
}

impl CustomizeConnection<DbConnInner, diesel::r2d2::Error> for DbConnOptions {
    fn on_acquire(&self, conn: &mut DbConnInner) -> Result<(), diesel::r2d2::Error> {
        if !self.init_stmts.is_empty() {
            conn.batch_execute(&self.init_stmts).map_err(diesel::r2d2::Error::QueryError)?;
        }
        Ok(())
    }
}

/// What the pool does with each new connection. It drops one that fails here, and tries again.
#[derive(Debug)]
struct PoolConnOptions {
    /// The deployment that the database has to belong to. A standalone server has none, and then nothing is asked.
    deployment_id: Option<String>,
    options: DbConnOptions,
}

impl CustomizeConnection<DbConnInner, diesel::r2d2::Error> for PoolConnOptions {
    fn on_acquire(&self, conn: &mut DbConnInner) -> Result<(), diesel::r2d2::Error> {
        let Some(deployment_id) = &self.deployment_id else {
            return self.options.on_acquire(conn);
        };
        // First, as the statements of the options aren't meant for the database of another deployment
        bootstrap::verify_deployment(conn, deployment_id).map_err(|e| pool_error(&e))?;
        self.options.on_acquire(conn).map_err(|_| pool_error(&"DATABASE_CONN_INIT failed"))?;
        writer::verify(conn).map_err(|_| pool_error(&"the database writer is unavailable"))
    }
}

#[derive(Clone)]
pub struct DbPool {
    deployment: bool,
    // This is an 'Option' so that we can drop the pool in a 'spawn_blocking'.
    pool: Option<Pool<DbConnManager>>,
    semaphore: Arc<Semaphore>,
    /// Passed on to each connection
    lease: Option<Lease>,
    #[cfg(mysql)]
    mysql: Option<MysqlTransactionMode>,
}

impl Drop for DbConn {
    fn drop(&mut self) {
        let conn = Arc::clone(&self.conn);
        let permit = self.permit.take();
        let transaction_open = self.transaction_open.load(Ordering::Acquire);
        let lease = self.lease.take();

        // Since connection can't be on the stack in an async fn during an
        // await, we have to spawn a new blocking-safe thread...
        tokio::task::spawn_blocking(move || {
            // And then re-enter the runtime to wait on the async mutex, but in a blocking fashion.
            let mut conn = tokio::runtime::Handle::current().block_on(conn.lock_owned());

            if let Some(mut conn) = conn.take() {
                if transaction_open {
                    // A cancelled request must not return an open transaction to the pool.
                    if let Err(error) = conn.batch_execute("ROLLBACK") {
                        error!("Failed to roll back a cancelled database transaction: {error}");
                    }
                }
                if let Some(lease) = lease {
                    jobs::let_go(&mut conn, &lease);
                }
                drop(conn);
            }

            // Drop permit after the connection is dropped
            drop(permit);
        });
    }
}

impl Drop for DbPool {
    fn drop(&mut self) {
        let pool = self.pool.take();
        // Only use spawn_blocking if the Tokio runtime is still available
        // Otherwise the pool will be dropped on the current thread
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || drop(pool));
        }
    }
}

impl DbPool {
    /// A fault fixture owns a single checkout and never starts a background replacement when
    /// it returns broken. This lets its process finish with every libpq operation joined by
    /// the Tokio runtime, before the native libraries run their process exit handlers.
    #[cfg(all(test, postgresql))]
    pub(crate) fn job_fault_fixture(url: &str) -> Self {
        let pool = Pool::builder()
            .max_size(1)
            .min_idle(Some(0))
            .connection_timeout(Duration::from_secs(2))
            .build(DbConnManager::new(url))
            .unwrap_or_else(|_| panic!("could not open the fault fixture pool"));
        // As `open` does. The errors of the driver are told apart by it.
        ACTIVE_DB_TYPE.set(DbConnType::Postgresql).ok();
        Self {
            deployment: false,
            pool: Some(pool),
            semaphore: Arc::new(Semaphore::new(1)),
            lease: None,
            #[cfg(mysql)]
            mysql: None,
        }
    }

    /// The database bootstrap of a standalone server: for the configured database URL, guess its type, run migrations,
    /// create pool, and return it. Each try of `retry_db` starts from the beginning.
    ///
    /// On PostgreSQL servers take turns with each migration, and with `convert_credentials`. Whoever isn't done waits here,
    /// where it neither listens nor runs jobs. `convert_credentials` isn't called for the other databases.
    pub(crate) fn from_config(
        convert_credentials: fn(&mut DbConnInner),
        incompatible: Incompatible,
    ) -> Result<Self, Error> {
        let db_url = CONFIG.database_url();
        let conn_type = DbConnType::from_url(&db_url)?;
        install_query_logger();

        let mut turns = Turns::new(bootstrap::MIGRATION_WAIT, incompatible);
        // Each round has a connection of its own, which is closed before the next, and before the pool opens its own
        loop {
            let mut conn = bootstrap::connect(&conn_type, &db_url)?;
            let migrated = bootstrap::migrate(&mut conn, CONFIG.enable_db_wal(), &mut turns).and_then(|()| {
                if !conn_type.serializes_migrations() {
                    return Ok(());
                }
                // The conversions get the settings that they have on a connection of the pool
                DbConnOptions {
                    init_stmts: conn_type.get_init_stmts(),
                }
                .on_acquire(&mut conn)
                .map_err(MigrationError::Settings)?;
                bootstrap::exclusively(&mut conn, &mut turns, |conn| {
                    convert_credentials(conn);
                    Ok(())
                })
            });
            match migrated {
                Ok(()) => break,
                Err(MigrationError::Failed(e)) => panic!("Error running migrations: {e}"),
                Err(MigrationError::Unknown(versions)) => {
                    error!(
                        "The database has migrations that this version of Vaultwarden doesn't know: {}. They come from a \
                        newer version or from another build. Start that one, or restore a backup from before its update.",
                        versions.join(", ")
                    );
                    // Trying again can't help
                    std::process::exit(12);
                }
                Err(MigrationError::NoLocks(e)) => {
                    error!("The database has no advisory locks, which servers need to share it: {e}");
                    std::process::exit(12);
                }
                Err(MigrationError::Held(pid)) => warn!(
                    "Another server is still migrating the database (PostgreSQL process {}). This one isn't ready and \
                    keeps waiting",
                    pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string())
                ),
                Err(MigrationError::Settings(e)) => {
                    return Err(Error::new("Failed to run DATABASE_CONN_INIT", e.to_string()));
                }
                Err(MigrationError::Unavailable(e)) => return Err(e.into()),
                // Only `bootstrap::admit` asks for a deployment and for the writer
                Err(MigrationError::Deployment(e)) => return Err(Error::new("Wrong deployment", e.to_string())),
                Err(MigrationError::NotWriter) => return Err(writer::unavailable()),
            }
        }

        Self::open(&db_url)
    }

    /// Opens the configured number of connections to a database that is already migrated. The URL alone decides which
    /// backend that is, and with it the initial statements and the active type.
    pub(crate) fn open(db_url: &str) -> Result<Self, Error> {
        Self::open_with(DbConnManager::new(db_url), None)
    }

    /// The same for an independent bootstrap. Each new connection is only used if its database belongs to the deployment.
    /// The database was migrated by `bootstrap::admit`, before the config was there.
    pub(crate) fn open_deployment(writer: &WriterUrl, deployment_id: &str) -> Result<Self, Error> {
        install_query_logger();
        let limit = Duration::from_secs(u64::from(CONFIG.database_timeout())).min(writer::ACQUIRE_LIMIT);
        let manager = DbConnManager {
            database: Database::Deployment(writer.for_libpq(limit)),
        };
        Self::open_with(manager, Some(deployment_id.to_owned()))
    }

    fn open_with(manager: DbConnManager, deployment_id: Option<String>) -> Result<Self, Error> {
        let deployment = deployment_id.is_some();
        let conn_type = manager.conn_type()?;
        let max_conns = CONFIG.database_max_conns();
        let idle = Duration::from_secs(u64::from(CONFIG.database_idle_timeout()));
        let idle = if deployment {
            idle.min(writer::POOL_IDLE)
        } else {
            idle
        };
        let builder =
            Pool::builder().max_size(max_conns).min_idle(Some(CONFIG.database_min_conns())).idle_timeout(Some(idle));
        let duration = Duration::from_secs(u64::from(CONFIG.database_timeout()));
        let duration = if deployment {
            duration.min(writer::ACQUIRE_LIMIT)
        } else {
            duration
        };
        let pool = builder
            .connection_timeout(duration)
            .connection_customizer(Box::new(PoolConnOptions {
                deployment_id,
                options: DbConnOptions {
                    init_stmts: conn_type.get_init_stmts(),
                },
            }))
            .build(manager)
            .map_res("Failed to create pool")?;

        #[cfg(mysql)]
        let mysql = matches!(conn_type, DbConnType::Mysql).then(|| MysqlTransactionMode::detect(&pool));

        // Set a global to determine the database more easily throughout the rest of the code
        if ACTIVE_DB_TYPE.set(conn_type).is_err() {
            error!("Tried to set the active database connection type more than once.");
        }

        Ok(Self {
            deployment,
            #[cfg(mysql)]
            mysql,
            pool: Some(pool),
            semaphore: Arc::new(Semaphore::new(max_conns as usize)),
            lease: None,
        })
    }

    /// The same pool for the handler of a scheduled job, which may only write while it has this lease. A server whose
    /// job store has no leases gives none, and then nothing changes.
    pub(crate) fn with_lease(mut self, lease: Option<Lease>) -> Self {
        self.lease = lease;
        self
    }

    #[cfg(postgresql)]
    pub(crate) fn has_job_lease(&self) -> bool {
        self.lease.is_some()
    }

    // Get a connection from the pool
    pub async fn get(&self) -> Result<DbConn, Error> {
        if self.deployment {
            return self.get_writer().await;
        }
        let duration = Duration::from_secs(u64::from(CONFIG.database_timeout()));
        let permit = match timeout(duration, Arc::clone(&self.semaphore).acquire_owned()).await {
            Ok(p) => p.expect("Semaphore should be open"),
            Err(_) => {
                err!("Timeout waiting for database connection");
            }
        };

        let p = self.pool.as_ref().expect("DbPool.pool should always be Some()");
        let pool = p.clone();
        let c =
            run_blocking(move || pool.get_timeout(duration)).await.map_res("Error retrieving connection from pool")?;
        Ok(DbConn {
            deployment: false,
            conn: Arc::new(Mutex::new(Some(c))),
            permit: Some(permit),
            transaction_open: AtomicBool::new(false),
            revision_transaction: std::sync::Mutex::default(),
            account: RequestAccount::default(),
            lease: self.lease.clone(),
            #[cfg(mysql)]
            mysql: self.mysql,
        })
    }
}

/// Only set the default instrumentation if the log level is specifically set to either warn, info or debug
fn install_query_logger() {
    if log_enabled!(target: "vaultwarden::db::query_logger", log::Level::Warn)
        || log_enabled!(target: "vaultwarden::db::query_logger", log::Level::Info)
        || log_enabled!(target: "vaultwarden::db::query_logger", log::Level::Debug)
    {
        drop(diesel::connection::set_default_instrumentation(query_logger::simple_logger));
    }
}

/// Diesel's MySQL connection only takes `mysql://` URLs
#[cfg(mysql)]
fn mysql_url(url: &str) -> String {
    url.strip_prefix("mariadb:").map_or_else(|| url.to_owned(), |rest| format!("mysql:{rest}"))
}

impl DbConnType {
    /// What PostgreSQL guarantees as the database of a deployment. A standalone server needs nothing of its database. DB-07
    /// declares the writer here, and until then no HA profile and no PostgreSQL extension is admitted.
    pub(crate) const CAPABILITIES: &'static [crate::provider::Capability] = &[];

    /// Whether servers that start together take turns to migrate the database, and convert its credentials as a part of
    /// that. With the others only one server may use the database, and it converts them once its jobs are scheduled.
    pub fn serializes_migrations(&self) -> bool {
        match self {
            #[cfg(mysql)]
            Self::Mysql => false,
            #[cfg(postgresql)]
            Self::Postgresql => true,
            #[cfg(sqlite)]
            Self::Sqlite => false,
        }
    }

    pub fn from_url(url: &str) -> Result<Self, Error> {
        // Mysql
        if url.starts_with("mysql:") || url.starts_with("mariadb:") {
            #[cfg(mysql)]
            return Ok(Self::Mysql);

            #[cfg(not(mysql))]
            err!("`DATABASE_URL` is a MySQL URL, but the 'mysql' feature is not enabled")

        // Postgresql
        } else if url.starts_with("postgresql:") || url.starts_with("postgres:") {
            #[cfg(postgresql)]
            return Ok(Self::Postgresql);

            #[cfg(not(postgresql))]
            err!("`DATABASE_URL` is a PostgreSQL URL, but the 'postgresql' feature is not enabled")

        // Sqlite (explicit)
        } else if url.starts_with("sqlite:") {
            #[cfg(sqlite)]
            return Ok(Self::Sqlite);

            #[cfg(not(sqlite))]
            err!("`DATABASE_URL` is a SQLite URL, but the 'sqlite' feature is not enabled")
        }

        // No recognized scheme — assume legacy bare-path SQLite, but the database file must already exist.
        // This prevents misconfigured URLs (typos, quoted strings) from silently creating a new empty SQLite database.
        #[cfg(sqlite)]
        {
            if std::path::Path::new(url).exists() {
                return Ok(Self::Sqlite);
            }
            err!(format!(
                "`DATABASE_URL` does not match any known database scheme (mysql://, mariadb://, postgresql://, sqlite://) \
                    and no existing SQLite database was found at '{url}'. \
                    If you intend to use SQLite, use an explicit `sqlite://` scheme in your `DATABASE_URL`. \
                    Otherwise, check your DATABASE_URL for typos or quoting issues."
            ))
        }

        #[cfg(not(sqlite))]
        err!("`DATABASE_URL` does not match any known database scheme (mysql://, mariadb://, postgresql://, sqlite://)")
    }

    pub fn get_init_stmts(&self) -> String {
        let init_stmts = CONFIG.database_conn_init();
        if init_stmts.is_empty() {
            self.default_init_stmts()
        } else {
            init_stmts
        }
    }

    pub fn default_init_stmts(&self) -> String {
        match self {
            #[cfg(mysql)]
            Self::Mysql => String::new(),
            #[cfg(postgresql)]
            Self::Postgresql => String::new(),
            #[cfg(sqlite)]
            Self::Sqlite => "PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;".to_owned(),
        }
    }
}

/// The statement that starts a transaction on this connection.
///
/// SQLite takes the write lock up front: with a deferred `BEGIN`, a transaction that reads
/// before it writes fixes a read snapshot, and upgrading it after another connection has
/// committed fails immediately with "database is locked" instead of waiting out
/// `busy_timeout`. `BEGIN IMMEDIATE` acquires the lock before the first read, so contention
/// waits. MySQL keeps plain `BEGIN`; PostgreSQL also sets a transaction-local lock deadline in the same round trip.
fn begin_transaction_stmt(conn: &DbConnInner) -> &'static str {
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => "BEGIN",
        #[cfg(postgresql)]
        DbConnInner::Postgresql(_) => "BEGIN; SET LOCAL lock_timeout = '5s'",
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => "BEGIN IMMEDIATE",
    }
}

// Use IAM-04's typed outage/lock classification at vault write boundaries too. Preserve
// existing validation and permanent-error responses; only transient storage failures change.
fn transaction_error(error: Error) -> Error {
    let original = error.get_code();
    let classified = Error::auth_storage(error);
    if classified.get_code() == Status::ServiceUnavailable.code {
        classified
    } else {
        classified.with_code(original)
    }
}

#[cfg(test)]
mod transaction_error_tests {
    use super::*;
    use diesel::result::{DatabaseErrorKind as Kind, Error as DbError};
    #[test]
    fn transaction_mapping_preserves_rejections_and_only_promotes_transient_storage_errors() {
        for (message, code) in [("stale revision", 400), ("validation failed", 400), ("permission denied", 403)] {
            let error = Error::new_msg(message).with_code(code);
            let body = error.to_string();
            let mapped = transaction_error(error);
            assert_eq!(mapped.get_code(), code);
            assert_eq!(mapped.to_string(), body);
        }
        for kind in [Kind::UniqueViolation, Kind::ForeignKeyViolation, Kind::NotNullViolation, Kind::CheckViolation] {
            let error =
                Error::from(DbError::DatabaseError(kind, Box::new("already exists or invalid data".to_owned())));
            let body = error.to_string();
            let mapped = transaction_error(error);
            assert_eq!(mapped.get_code(), 400);
            assert_eq!(mapped.to_string(), body);
        }
        assert_eq!(transaction_error(Error::from(DbError::NotFound)).get_code(), 400);
        assert_eq!(transaction_error(Error::from(DbError::BrokenTransactionManager)).get_code(), 503);
        let pool_driver =
            diesel::r2d2::Error::ConnectionError(diesel::ConnectionError::BadConnection("test unavailable".into()));
        assert_eq!(transaction_error(Error::from(pool_driver)).get_code(), 503);
        for kind in [Kind::ClosedConnection, Kind::SerializationFailure, Kind::ReadOnlyTransaction] {
            let error = Error::from(DbError::DatabaseError(kind, Box::new("temporary fault".to_owned())));
            assert_eq!(transaction_error(error).get_code(), 503);
        }
    }
    #[derive(Debug)]
    struct UnavailablePool;
    impl diesel::r2d2::ManageConnection for UnavailablePool {
        type Connection = ();
        type Error = std::io::Error;
        fn connect(&self) -> Result<(), Self::Error> {
            Err(std::io::Error::other("test unavailable"))
        }
        fn is_valid(&self, (): &mut ()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn has_broken(&self, (): &mut ()) -> bool {
            false
        }
    }
    #[test]
    fn checkout_failure_is_transient() {
        let pool = Pool::builder().max_size(1).build_unchecked(UnavailablePool);
        let error = pool.get_timeout(Duration::from_millis(1)).unwrap_err();
        assert_eq!(transaction_error(Error::from(error)).get_code(), 503);
    }
}

impl DbConn {
    /// Run asynchronous model calls on this request's pooled connection in one transaction.
    /// Send external notifications only after this returns successfully.
    ///
    /// Nested model calls join the transaction. Propagate their errors to the outermost caller.
    /// User revision bumps are written once per user before the commit. When they include the account that the request
    /// authenticated as, and a key rotation has replaced its user key since, the transaction is refused instead: what
    /// the client encrypted is under the previous key.
    pub(crate) async fn transaction<F, Fut, T>(&self, scope: RevisionScope, operation: F) -> Result<T, Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        if self.in_transaction() {
            return operation().await;
        }
        self.transaction_then(scope, operation, async |value| Ok(value)).await.map_err(transaction_error)
    }

    /// Read the revision written by this transaction while a failure can still roll back its data.
    pub(crate) async fn transaction_with_revision<F, Fut, T>(
        &self,
        user: &UserId,
        operation: F,
    ) -> Result<(T, chrono::NaiveDateTime), Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        self.transaction_then(RevisionScope::user(user), operation, async |value| {
            Ok((value, User::revision_date(user, self).await?))
        })
        .await
        .map_err(transaction_error)
    }

    async fn transaction_then<F, Fut, T, R>(
        &self,
        scope: RevisionScope,
        operation: F,
        after_revisions: impl AsyncFnOnce(T) -> Result<R, Error>,
    ) -> Result<R, Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        if self.transaction_open.load(Ordering::Acquire) {
            err!("Previous database transaction did not close")
        }

        let result = async {
            self.prepare_transaction(&scope).await?;
            operation().await
        }
        .await;
        let revisions = self.revision_transaction().take().unwrap_or_default().pending;
        let result = async {
            let value = result?;
            User::write_revisions(revisions, self).await?;
            let value = after_revisions(value).await?;
            self.require_active_lease()?;
            Ok(value)
        }
        .await;
        if result.is_ok() {
            let committed = self.run(|conn| conn.batch_execute("COMMIT")).await;
            if committed.is_ok() {
                self.transaction_open.store(false, Ordering::Release);
            } else {
                drop(self.rollback_transaction().await);
            }
            let committed = committed.map_res("Error committing database transaction");
            if self.deployment {
                committed.map_err(Error::auth_storage)?;
            } else {
                committed?;
            }
        } else if self.transaction_open.load(Ordering::Acquire) {
            drop(self.rollback_transaction().await);
        }
        if self.deployment {
            result.map_err(Error::auth_storage)
        } else {
            result
        }
    }

    /// Runs a single write of a scheduled job, in a transaction that checks its lease. Without one it only runs the write.
    /// Several writes that belong together take `transaction` instead, which checks it as well.
    pub(crate) async fn leased<F, Fut, T>(&self, write: F) -> Result<T, Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        if self.lease.is_none() {
            return write().await;
        }
        self.transaction(RevisionScope::Users(Vec::new()), write).await
    }

    /// Whether a scheduled job may go on to do something that no transaction can take back, such as to send a mail. Asks
    /// the database, unless the job has no lease. The answer can be outdated by the time that it is used.
    ///
    /// A job that isn't told so has to stop, and gives up its lease: then its run isn't completed, but done again.
    pub(crate) async fn may_continue(&self) -> bool {
        let is_held = self.leased(async || Ok(())).await.is_ok();
        if !is_held && let Some(lease) = &self.lease {
            lease.lose("the claim can't be checked");
        }
        is_held
    }

    #[cfg(postgresql)]
    pub(crate) fn job_allows(&self, duration: Duration) -> bool {
        self.lease.as_ref().is_some_and(|lease| lease.allows(duration))
    }

    /// Wait outside the transaction so a renewal may give the next mail a full submission window.
    #[cfg(postgresql)]
    pub(crate) async fn wait_for_job_mail_budget(&self) -> Result<Duration, Error> {
        let lease = self.lease.as_ref().ok_or_else(|| Error::new_msg(LEASE_LOST))?;
        let timeout = lease.mail_timeout();
        let budget = timeout + Duration::from_millis(250);
        while lease.is_active() {
            if lease.allows(budget) {
                return Ok(timeout);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(Error::new_msg(LEASE_LOST))
    }

    fn require_active_lease(&self) -> Result<(), Error> {
        match &self.lease {
            Some(lease) if !lease.is_active() => Err(Error::new_msg(LEASE_LOST)),
            _ => Ok(()),
        }
    }

    /// Locks the claim of the scheduled job until the transaction ends, so that no other process can take it over before.
    async fn hold_lease(&self, lease: &Lease) -> Result<(), Error> {
        let held =
            self.run(|conn| jobs::hold(conn, lease)).await.map_res("Error checking the claim of a scheduled job")?;
        if held {
            return Ok(());
        }
        lease.lose("a write was rejected, as the claim has expired or was taken over");
        Err(Error::new_msg(LEASE_LOST))
    }

    async fn begin_transaction(&self) -> Result<(), Error> {
        self.require_active_lease()?;
        if self.deployment {
            self.run(writer::verify).await.map_err(|_| writer::unavailable())?;
        }
        self.run(|conn| {
            #[cfg(mysql)]
            if matches!(self.mysql, Some(MysqlTransactionMode::ReadCommitted)) {
                // MariaDB can reject a write to a row changed since an earlier consistent read.
                conn.batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")?;
            }
            conn.batch_execute(begin_transaction_stmt(conn))
        })
        .await
        .map_res("Error starting database transaction")?;
        self.transaction_open.store(true, Ordering::Release);
        self.revision_transaction().get_or_insert_default();
        if let Some(lease) = &self.lease {
            self.hold_lease(lease).await?;
        }
        Ok(())
    }

    async fn rollback_transaction(&self) -> Result<(), Error> {
        self.run(|conn| conn.batch_execute("ROLLBACK")).await.map_res("Error rolling back database transaction")?;
        self.revision_transaction().take();
        self.transaction_open.store(false, Ordering::Release);
        Ok(())
    }

    async fn prepare_transaction(&self, scope: &RevisionScope) -> Result<(), Error> {
        #[cfg(mysql)]
        if self.mysql.is_some() {
            const ATTEMPTS: usize = 8;
            let dynamic = !matches!(scope, RevisionScope::Users(_));
            let member_edit = matches!(scope, RevisionScope::MemberEdit(..));
            for _ in 0..ATTEMPTS {
                // An autocommit read here leaves the transaction's first consistent snapshot for
                // after the locking read, even at REPEATABLE READ with statement-based logging.
                let planned = self.resolve_mysql_users(scope).await?;
                self.begin_transaction().await?;
                self.prelock_mysql_users(&planned, member_edit).await?;
                if !dynamic
                    || self.resolve_mysql_users(scope).await?.iter().all(|user| Self::contains_user(&planned, user))
                {
                    return Ok(());
                }
                // Never extend the acquired lock order. No data has been written, so start afresh.
                self.rollback_transaction().await?;
            }
            return Err(Error::new_msg(REVISION_SCOPE_CHANGED).with_code(Status::ServiceUnavailable.code));
        }
        #[cfg(not(mysql))]
        let _ = scope;
        self.begin_transaction().await?;
        #[cfg(postgresql)]
        self.prepare_postgres_authority(scope).await?;
        Ok(())
    }

    #[cfg(postgresql)]
    async fn prepare_postgres_authority(&self, scope: &RevisionScope) -> Result<(), Error> {
        match scope {
            RevisionScope::Users(_) => return Ok(()),
            RevisionScope::OrganizationActor(_, actor) => {
                let orgs = models::Membership::fence_all_of_user(actor, self).await?;
                self.set_authority_orgs(orgs);
                return Ok(());
            }
            RevisionScope::Cipher(id, _) => {
                self.revision_transaction().as_mut().expect("transaction opened").authority_cipher_ids =
                    vec![id.clone()];
                return Ok(());
            }
            RevisionScope::Ciphers(ids, _) => {
                self.revision_transaction().as_mut().expect("transaction opened").authority_cipher_ids.clone_from(ids);
                return Ok(());
            }
            _ => {}
        }
        let connection = self;
        let orgs = crate::db_run! { connection:
            postgresql {
                use diesel::prelude::*;
                use schema::{organizations, collections, users_organizations};
                // Administrative coordinators share this gate; NO KEY UPDATE permits child foreign-key checks.
                // Existing editors finish before their membership fence is acquired; later editors wait for administration.
                let orgs = match scope {
                    RevisionScope::Organization(org, _)
                    | RevisionScope::OrganizationPurge(org, _)
                    | RevisionScope::MemberEdit(org, _)
                    | RevisionScope::OrganizationGrants(org, _, _) => organizations::table.filter(organizations::uuid.eq(org))
                        .order(organizations::uuid).select(organizations::uuid).for_no_key_update().load::<OrganizationId>(connection)?,
                    RevisionScope::Collection(id, _) | RevisionScope::CollectionGrant(id, _) => organizations::table.filter(organizations::uuid.eq_any(
                        collections::table.find(id).select(collections::org_uuid)))
                        .order(organizations::uuid).select(organizations::uuid).for_no_key_update().load::<OrganizationId>(connection)?,
                    RevisionScope::Membership(id) => organizations::table.filter(organizations::uuid.eq_any(
                        users_organizations::table.find(id).select(users_organizations::org_uuid)))
                        .order(organizations::uuid).select(organizations::uuid).for_no_key_update().load::<OrganizationId>(connection)?,
                    RevisionScope::All => organizations::table.order(organizations::uuid).select(organizations::uuid)
                        .for_no_key_update().load::<OrganizationId>(connection)?,
                    _ => unreachable!(),
                };
                let memberships = users_organizations::table.filter(users_organizations::org_uuid.eq_any(&orgs))
                    .order(users_organizations::uuid).select(users_organizations::uuid);
                match scope {
                    RevisionScope::Membership(id) => {
                        memberships.filter(users_organizations::uuid.eq(id))
                            .for_no_key_update().load::<MembershipId>(connection)?;
                        QueryResult::Ok(Vec::new())
                    }
                    RevisionScope::CollectionGrant(..) => QueryResult::Ok(Vec::new()),
                    RevisionScope::OrganizationPurge(_, actor) => {
                        memberships.filter(users_organizations::user_uuid.eq(actor))
                            .for_no_key_update().load::<MembershipId>(connection)?;
                        QueryResult::Ok(orgs)
                    }
                    RevisionScope::OrganizationGrants(org, actor, fence) => {
                        fence.lock(org, actor, connection)?;
                        QueryResult::Ok(orgs)
                    }
                    _ => {
                        memberships.for_no_key_update().load::<MembershipId>(connection)?;
                        QueryResult::Ok(orgs)
                    }
                }
            }
            mysql, sqlite { let _ = connection; diesel::QueryResult::Ok(Vec::<OrganizationId>::new()) }
        }.map_res("Error fencing organization authority")?;
        self.revision_transaction().as_mut().expect("transaction opened").authority_orgs = Some(orgs);
        Ok(())
    }

    #[cfg(postgresql)]
    pub(crate) fn authority_orgs(&self) -> Option<Vec<OrganizationId>> {
        self.revision_transaction().as_ref().and_then(|tx| tx.authority_orgs.clone())
    }

    #[cfg(postgresql)]
    pub(crate) fn authority_cipher_ids(&self, fallback: &CipherId) -> Vec<String> {
        let tx = self.revision_transaction();
        let ids = &tx.as_ref().expect("transaction opened").authority_cipher_ids;
        if ids.is_empty() {
            vec![fallback.to_string()]
        } else {
            ids.iter().map(ToString::to_string).collect()
        }
    }

    #[cfg(postgresql)]
    pub(crate) fn set_personal_cipher_plan(&self) {
        let mut state = self.revision_transaction();
        let state = state.as_mut().expect("transaction opened");
        state.authority_orgs = Some(Vec::new());
        state.personal_cipher_plan = true;
    }

    #[cfg(postgresql)]
    pub(crate) fn personal_cipher_plan(&self) -> bool {
        self.revision_transaction().as_ref().is_some_and(|tx| tx.personal_cipher_plan)
    }

    #[cfg(postgresql)]
    pub(crate) fn set_authority_orgs(&self, orgs: Vec<OrganizationId>) {
        self.revision_transaction().as_mut().expect("transaction opened").authority_orgs = Some(orgs);
    }

    #[cfg(mysql)]
    fn contains_user(sorted: &[UserId], user: &UserId) -> bool {
        sorted.binary_search_by(|row| row.as_ref().cmp(user.as_ref())).is_ok()
    }

    pub(crate) fn in_transaction(&self) -> bool {
        self.revision_transaction().is_some()
    }

    /// Queue a revision inside a transaction. Return false if the caller has to write it itself.
    pub(crate) fn defer_revisions(&self, users: &[UserId]) -> Result<bool, Error> {
        match self.revision_transaction().as_mut() {
            Some(transaction) => {
                #[cfg(mysql)]
                if self.mysql.is_some()
                    && transaction
                        .prelocked
                        .as_ref()
                        .is_none_or(|locked| users.iter().any(|user| !Self::contains_user(locked, user)))
                {
                    err!(REVISION_SCOPE_CHANGED)
                }
                transaction.pending.extend_from_slice(users);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Remember the account of this request, as it was when it authenticated.
    pub(crate) fn authenticated(&self, user: &User) {
        self.request_account().get_or_insert_with(|| AccountKey {
            user: user.uuid.clone(),
            private_key: user.private_key.clone(),
        });
    }

    /// The request itself stored `user` with other keys, which are the ones to expect from now on.
    pub(crate) fn account_saved(&self, user: &User) {
        if let Some(account) = self.request_account().as_mut()
            && account.user == user.uuid
        {
            account.private_key.clone_from(&user.private_key);
        }
    }

    /// The account of this request, if a transaction is open that revises it.
    pub(crate) fn account_in_transaction(&self, revised: &[UserId]) -> Option<AccountKey> {
        if !self.transaction_open.load(Ordering::Acquire) {
            return None;
        }
        self.request_account().clone().filter(|account| revised.contains(&account.user))
    }

    fn request_account(&self) -> std::sync::MutexGuard<'_, Option<AccountKey>> {
        self.account.lock().expect("request account lock poisoned")
    }

    fn revision_transaction(&self) -> std::sync::MutexGuard<'_, Option<RevisionTransaction>> {
        self.revision_transaction.lock().expect("revision transaction lock poisoned")
    }

    /// How often a statement may be tried: only once in `transaction()`. A failed statement may have ended the
    /// transaction then, MySQL rolls it back on a deadlock: its error must be returned, not tried again on its own.
    pub fn max_tries(&self, tries: u32) -> u32 {
        if self.transaction_open.load(Ordering::Acquire) {
            1
        } else {
            tries
        }
    }

    #[cfg(mysql)]
    async fn resolve_mysql_users(&self, scope: &RevisionScope) -> Result<Vec<UserId>, Error> {
        use diesel::prelude::*;
        use schema::{ciphers, collections, users, users_collections, users_organizations};

        let mut users = self
            .run(move |conn| {
                let (org, mut extra) = match scope {
                    RevisionScope::Users(users) => return Ok(users.clone()),
                    RevisionScope::Organization(org, extra) => (Some(org.clone()), extra.clone()),
                    RevisionScope::OrganizationActor(org, actor) | RevisionScope::OrganizationPurge(org, actor) => {
                        (Some(org.clone()), vec![actor.clone()])
                    }
                    RevisionScope::MemberEdit(_, users) => return Ok(users.to_vec()),
                    RevisionScope::CollectionGrant(_, user) => return Ok(vec![user.clone()]),
                    #[cfg(postgresql)]
                    RevisionScope::OrganizationGrants(..) => unreachable!("PostgreSQL grant scope on MySQL"),
                    RevisionScope::Collection(collection, extra) => {
                        let mut extra = extra.clone();
                        // Include existing direct grants, including stale ones from older data.
                        extra.extend(
                            users_collections::table
                                .filter(users_collections::collection_uuid.eq(collection))
                                .select(users_collections::user_uuid)
                                .load::<UserId>(conn)?,
                        );
                        let org = collections::table
                            .find(collection)
                            .select(collections::org_uuid)
                            .first::<OrganizationId>(conn)
                            .optional()?;
                        (org, extra)
                    }
                    RevisionScope::Cipher(cipher, actor) => {
                        let mut extra = vec![actor.clone()];
                        let ownership = ciphers::table
                            .find(cipher)
                            .select((ciphers::organization_uuid, ciphers::user_uuid))
                            .first::<(Option<OrganizationId>, Option<UserId>)>(conn)
                            .optional()?;
                        let org = ownership.and_then(|(org, owner)| {
                            extra.extend(owner);
                            org
                        });
                        (org, extra)
                    }
                    RevisionScope::Ciphers(ids, actor) => {
                        let ownership = ciphers::table
                            .filter(ciphers::uuid.eq_any(ids))
                            .select((ciphers::organization_uuid, ciphers::user_uuid))
                            .load::<(Option<OrganizationId>, Option<UserId>)>(conn)?;
                        let mut users = vec![actor.clone()];
                        let mut orgs = Vec::new();
                        for (org, owner) in ownership {
                            orgs.extend(org);
                            users.extend(owner);
                        }
                        users.extend(
                            users_organizations::table
                                .filter(users_organizations::org_uuid.eq_any(orgs))
                                .select(users_organizations::user_uuid)
                                .load::<UserId>(conn)?,
                        );
                        return Ok(users);
                    }
                    RevisionScope::Membership(member) => {
                        return users_organizations::table
                            .find(member)
                            .select(users_organizations::user_uuid)
                            .first::<UserId>(conn)
                            .optional()
                            .map(|user| user.into_iter().collect());
                    }
                    RevisionScope::All => return users::table.select(users::uuid).load(conn),
                };
                if let Some(org) = org {
                    // Organization membership bounds the old and new audiences even as grants change.
                    extra.extend(
                        users_organizations::table
                            .filter(users_organizations::org_uuid.eq(org))
                            .select(users_organizations::user_uuid)
                            .load::<UserId>(conn)?,
                    );
                }
                Ok(extra)
            })
            .await
            .map_res("Error resolving users affected by the change")?;
        User::sort_revision_users(&mut users);
        Ok(users)
    }

    #[cfg(mysql)]
    async fn prelock_mysql_users(&self, users: &[UserId], member_edit: bool) -> Result<(), Error> {
        if self.revision_transaction().as_ref().expect("transaction has a revision queue").prelocked.is_some() {
            err!("The transaction already locked its user rows")
        }
        let locked = self
            .run(|conn| {
                use diesel::sql_types::Text;

                #[derive(diesel::QueryableByName)]
                struct LockedUser {
                    #[diesel(sql_type = Text)]
                    uuid: UserId,
                }

                let mut locked = Vec::with_capacity(users.len());
                if member_edit {
                    // With two candidates, the optimizer can scan the entire primary index on a small
                    // table even with FORCE INDEX. Use ordered point reads to lock just the two accounts.
                    for uuid in users {
                        locked.extend(
                            diesel::sql_query("SELECT uuid FROM users WHERE uuid = ? FOR UPDATE")
                                .bind::<Text, _>(uuid)
                                .load::<LockedUser>(conn)?
                                .into_iter()
                                .map(|row| row.uuid),
                        );
                    }
                    return Ok(locked);
                }
                // Use the primary index for lock acquisition. Process disjoint batches in UUID order.
                for batch in users.chunks(10_000) {
                    let mut query =
                        diesel::sql_query("SELECT uuid FROM users FORCE INDEX (PRIMARY) WHERE uuid IN (").into_boxed();
                    for (index, uuid) in batch.iter().enumerate() {
                        query = query
                            .sql(if index == 0 {
                                "?"
                            } else {
                                ", ?"
                            })
                            .bind::<Text, _>(uuid);
                    }
                    locked.extend(
                        query
                            .sql(") ORDER BY uuid FOR UPDATE")
                            .load::<LockedUser>(conn)?
                            .into_iter()
                            .map(|row| row.uuid),
                    );
                }
                Ok::<_, diesel::result::Error>(locked)
            })
            .await
            .map_res("Error locking users affected by the change")?;
        self.revision_transaction().as_mut().expect("transaction has a revision queue").prelocked = Some(locked);
        Ok(())
    }

    #[cfg(postgresql)]
    pub async fn is_postgresql(&self) -> bool {
        self.run(|conn| matches!(conn, DbConnInner::Postgresql(_))).await
    }

    pub async fn run<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut DbConnInner) -> R + Send,
        R: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        let mut conn = conn.lock_owned().await;
        let conn = conn.as_mut().expect("Internal invariant broken: self.conn is Some");

        // Run blocking can't be used due to the 'static limitation, use block_in_place instead
        tokio::task::block_in_place(move || f(conn))
    }
}

#[macro_export]
macro_rules! db_run {
    ( $conn:ident: $body:block ) => {
        $conn.run(move |$conn| $body).await
    };

    ( $conn:ident: $( $($db:ident),+ $body:block )+ ) => {
        $conn.run(move |$conn| {
            match $conn {
                $($(
                #[cfg($db)]
                pastey::paste!(&mut $crate::db::DbConnInner::[<$db:camel>](ref mut $conn)) => {
                    $body
                },
            )+)+}
        }).await
    };
}

// Write all ToSql<Text, DB> and FromSql<Text, DB> given a serializable/deserializable type.
#[macro_export]
macro_rules! impl_FromToSqlText {
    ($name:ty) => {
        #[cfg(mysql)]
        impl ToSql<Text, diesel::mysql::Mysql> for $name {
            fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, diesel::mysql::Mysql>) -> diesel::serialize::Result {
                serde_json::to_writer(out, self).map(|_| diesel::serialize::IsNull::No).map_err(Into::into)
            }
        }

        #[cfg(postgresql)]
        impl ToSql<Text, diesel::pg::Pg> for $name {
            fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, diesel::pg::Pg>) -> diesel::serialize::Result {
                serde_json::to_writer(out, self).map(|_| diesel::serialize::IsNull::No).map_err(Into::into)
            }
        }

        #[cfg(sqlite)]
        impl ToSql<Text, diesel::sqlite::Sqlite> for $name {
            fn to_sql<'b>(&'b self, out: &mut Output<'b, '_, diesel::sqlite::Sqlite>) -> diesel::serialize::Result {
                serde_json::to_string(self).map_err(Into::into).map(|str| {
                    out.set_value(str);
                    diesel::serialize::IsNull::No
                })
            }
        }

        impl<DB: diesel::backend::Backend> FromSql<Text, DB> for $name
        where
            String: FromSql<Text, DB>,
        {
            fn from_sql(bytes: DB::RawValue<'_>) -> diesel::deserialize::Result<Self> {
                <String as FromSql<Text, DB>>::from_sql(bytes)
                    .and_then(|str| serde_json::from_str(&str).map_err(Into::into))
            }
        }
    };
}

pub mod schema;

// Reexport the models, needs to be after the macros are defined so it can access them
pub mod models;

/// Creates a back-up of the sqlite database
/// MySQL/MariaDB and PostgreSQL are not supported.
#[cfg(sqlite)]
pub fn backup_sqlite() -> Result<String, Error> {
    use diesel::Connection;

    let db_url = CONFIG.database_url();
    if DbConnType::from_url(&CONFIG.database_url()).is_ok_and(|t| t == DbConnType::Sqlite) {
        // Strip the sqlite:// prefix if present to get the raw file path
        let file_path = db_url.strip_prefix("sqlite://").unwrap_or(&db_url);
        // Open a read-only connection for the backup
        let mut conn = diesel::sqlite::SqliteConnection::establish(&format!("sqlite://{file_path}?mode=ro"))?;

        let db_path = std::path::Path::new(file_path).parent().unwrap();
        let backup_file = db_path
            .join(format!("db_{}.sqlite3", chrono::Utc::now().format("%Y%m%d_%H%M%S")))
            .to_string_lossy()
            .into_owned();

        diesel::sql_query("VACUUM INTO ?")
            .bind::<diesel::sql_types::Text, _>(&backup_file)
            .execute(&mut conn)
            .map(|_| ())
            .map_res("VACUUM INTO failed")?;

        Ok(backup_file)
    } else {
        err_silent!("The database type is not SQLite. Backups only works for SQLite databases")
    }
}

#[cfg(not(sqlite))]
pub fn backup_sqlite() -> Result<String, Error> {
    err_silent!("The database type is not SQLite. Backups only works for SQLite databases")
}

/// Get the SQL Server version
pub async fn get_sql_server_version(conn: &DbConn) -> String {
    db_run! { conn:
        postgresql,mysql {
            diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>("version();"))
            .get_result::<String>(conn)
            .unwrap_or_else(|_| "Unknown".to_owned())
        }
        sqlite {
            diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>("sqlite_version();"))
            .get_result::<String>(conn)
            .unwrap_or_else(|_| "Unknown".to_owned())
        }
    }
}

/// Attempts to retrieve a single connection from the managed database pool. If
/// no pool is currently managed, fails with an `InternalServerError` status. If
/// no connections are available, fails with a `ServiceUnavailable` status.
#[rocket::async_trait]
impl<'r> FromRequest<'r> for DbConn {
    type Error = ();

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        match request.rocket().state::<DbPool>() {
            Some(p) => match p.get().await {
                Ok(mut dbconn) => {
                    dbconn.account = Arc::clone(request.local_cache(RequestAccount::default));
                    Outcome::Success(dbconn)
                }
                _ => Outcome::Error((Status::ServiceUnavailable, ())),
            },
            None => Outcome::Error((Status::InternalServerError, ())),
        }
    }
}

// Embed the migrations from the migrations folder into the application
// This way, the program automatically migrates the database to the latest version
// https://docs.rs/diesel_migrations/*/diesel_migrations/macro.embed_migrations.html
#[cfg(sqlite)]
mod sqlite_migrations {
    use diesel::{RunQueryDsl, sqlite::SqliteConnection};
    use diesel_migrations::{EmbeddedMigrations, MigrationHarness};
    pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations/sqlite");

    pub fn run_migrations(connection: &mut SqliteConnection, enable_wal: bool) {
        // Disable Foreign Key Checks during migration
        // Scoped to a connection.
        diesel::sql_query("PRAGMA foreign_keys = OFF")
            .execute(connection)
            .expect("Failed to disable Foreign Key Checks during migrations");

        // Turn on WAL in SQLite
        if enable_wal {
            diesel::sql_query("PRAGMA journal_mode=wal").execute(connection).expect("Failed to turn on WAL");
        }

        connection.run_pending_migrations(MIGRATIONS).expect("Error running migrations");
    }
}

#[cfg(mysql)]
mod mysql_migrations {
    use diesel::{RunQueryDsl, mysql::MysqlConnection};
    use diesel_migrations::{EmbeddedMigrations, MigrationHarness};
    pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations/mysql");

    pub fn run_migrations(connection: &mut MysqlConnection) {
        // Disable Foreign Key Checks during migration
        // Scoped to a connection/session.
        diesel::sql_query("SET FOREIGN_KEY_CHECKS = 0")
            .execute(connection)
            .expect("Failed to disable Foreign Key Checks during migrations");

        connection.run_pending_migrations(MIGRATIONS).expect("Error running migrations");
    }
}

#[cfg(postgresql)]
mod postgresql_migrations {
    use diesel::{
        migration::{Migration, MigrationSource},
        pg::{Pg, PgConnection},
    };
    use diesel_migrations::{EmbeddedMigrations, MigrationHarness};

    use super::{
        DbConnInner,
        bootstrap::{Incompatible, MigrationError, Turns, exclusively, postgresql_lock::postgresql},
    };

    pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations/postgresql");

    /// Migrations that got another version before any release had them. Only builds from in between applied these.
    const RENAMED: [&str; 2] = ["20210210174254", "20220721200424"];

    /// Applies the same migrations in the same order as `run_pending_migrations`. But that reads once which are missing, and
    /// another server can apply some of them afterwards.
    pub fn run_migrations(conn: &mut DbConnInner, turns: &mut Turns) -> Result<(), MigrationError> {
        let incompatible = turns.incompatible;
        let mut has_warned = false;
        while exclusively(conn, turns, |conn| run_next(postgresql(conn), incompatible, &mut has_warned))? {}
        Ok(())
    }

    /// Runs the first migration that is missing. Returns whether there was one.
    fn run_next(
        conn: &mut PgConnection,
        incompatible: Incompatible,
        has_warned: &mut bool,
    ) -> Result<bool, MigrationError> {
        let applied = conn.applied_migrations().map_err(|e| MigrationError::Failed(format!("{e:?}")))?;
        let migrations =
            MigrationSource::<Pg>::migrations(&MIGRATIONS).map_err(|e| MigrationError::Failed(format!("{e:?}")))?;

        let mut unknown: Vec<_> = applied
            .iter()
            .filter(|version| !migrations.iter().any(|migration| migration.name().version() == **version))
            .map(ToString::to_string)
            .filter(|version| !RENAMED.contains(&version.as_str()))
            .collect();
        unknown.sort_unstable();
        if !unknown.is_empty() {
            if incompatible == Incompatible::Refuse {
                return Err(MigrationError::Unknown(unknown));
            }
            if !*has_warned {
                warn!(
                    "The database has migrations that this version of Vaultwarden doesn't know: {}. They come from a \
                    newer version, from another build, or were applied by hand. This version starts anyway, but it may \
                    fail or damage data if they changed what it uses",
                    unknown.join(", ")
                );
                *has_warned = true;
            }
        }

        let missing = migrations
            .iter()
            .filter(|migration| !applied.contains(&migration.name().version()))
            .min_by(|a, b| a.name().version().cmp(&b.name().version()));
        if let Some(migration) = missing {
            conn.run_migration(migration).map_err(|e| MigrationError::Failed(format!("{e:?}")))?;
        }
        Ok(missing.is_some())
    }
}

/// A throwaway SQLite database with the real schema, for tests that need to run queries.
#[cfg(all(test, sqlite))]
pub mod test_db {
    use super::{DbConn, DbConnManager, RevisionScope, sqlite_migrations::MIGRATIONS};
    use diesel::{Connection, connection::SimpleConnection, r2d2::Pool, sqlite::SqliteConnection};
    use diesel_migrations::MigrationHarness;
    use std::sync::{Arc, atomic::AtomicBool};
    use tokio::sync::Mutex;

    pub struct TestDb {
        pool: Pool<DbConnManager>,
        // Keep the named in-memory database alive across pooled connections.
        _keeper: SqliteConnection,
    }

    impl TestDb {
        fn new() -> Self {
            let url = format!("sqlite://{}?mode=memory&cache=shared", crate::util::get_uuid());
            let mut keeper = SqliteConnection::establish(&url).unwrap();
            keeper.run_pending_migrations(MIGRATIONS).unwrap();
            let pool = Pool::builder().max_size(2).build(DbConnManager::new(&url)).unwrap();
            Self {
                pool,
                _keeper: keeper,
            }
        }

        pub fn conn(&self) -> DbConn {
            DbConn {
                deployment: false,
                conn: Arc::new(Mutex::new(Some(self.pool.get().unwrap()))),
                permit: None,
                transaction_open: AtomicBool::new(false),
                revision_transaction: std::sync::Mutex::default(),
                account: super::RequestAccount::default(),
                lease: None,
                #[cfg(mysql)]
                mysql: None,
            }
        }
    }

    // CONFIG must initialize in a child process: the DNS bootstrap test needs it uninitialized.
    pub fn run(test: impl AsyncFnOnce(&TestDb)) {
        if std::env::var_os("VAULTWARDEN_ISOLATED_CONFIG_TEST").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env("VAULTWARDEN_ISOLATED_CONFIG_TEST", "1")
                .env("DATABASE_URL", "sqlite://:memory:")
                // Keep a local `.env` out of the tests, such as SMTP settings that would send mail
                .env(
                    "ENV_FILE",
                    if cfg!(windows) {
                        "NUL"
                    } else {
                        "/dev/null"
                    },
                )
                .output()
                .unwrap();
            assert!(
                output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // DbConn::run uses block_in_place, requiring a multi-threaded runtime.
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            super::models::test_flag::CUSTOM_ROLES_ENABLED.set(Some(true));
            test(&TestDb::new()).await;
        });
    }

    #[test]
    fn custom_role_migration_preserves_memberships_and_guards_downgrade() {
        use super::schema::users_organizations::dsl::*;
        use diesel::{migration::MigrationSource, prelude::*};
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        for migration in conn.pending_migrations(MIGRATIONS).unwrap() {
            if migration.name().version().to_string() == "20261010120000" {
                break;
            }
            conn.run_migration(&migration).unwrap();
        }
        conn.batch_execute(
            "PRAGMA foreign_keys=OFF;
            INSERT INTO organizations (uuid,name,billing_email) VALUES ('org','Org','a@b');
            INSERT INTO users_organizations (uuid,user_uuid,org_uuid,access_all,akey,status,atype) VALUES
            ('0','0','org',TRUE,'key',2,0), ('1','1','org',TRUE,'key',2,1),
            ('2','2','org',FALSE,'key',1,2), ('3','3','org',FALSE,'key',2,3), ('4','4','org',TRUE,'key',2,3);",
        )
        .unwrap();
        let rows = |conn: &mut SqliteConnection| {
            users_organizations
                .select((uuid, user_uuid, org_uuid, access_all, akey, status, atype))
                .order(uuid)
                .load::<(String, String, String, bool, String, i32, i32)>(conn)
                .unwrap()
        };
        let before = rows(&mut conn);
        conn.run_pending_migrations(MIGRATIONS).unwrap();
        assert_eq!(rows(&mut conn), before);
        let grants = |conn: &mut SqliteConnection| {
            diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>(
                "(SELECT COUNT(*) FROM users_organizations WHERE manage_users OR manage_groups OR manage_policies
                OR create_new_collections OR edit_any_collection OR delete_any_collection
                OR access_event_logs OR access_import_export OR access_reports)",
            ))
            .get_result::<i64>(conn)
            .unwrap()
        };
        assert_eq!(grants(&mut conn), 0);
        let migration = MigrationSource::<diesel::sqlite::Sqlite>::migrations(&MIGRATIONS)
            .unwrap()
            .into_iter()
            .find(|m| m.name().version().to_string() == "20261010120000")
            .unwrap();
        for member_status in [1, 2] {
            conn.batch_execute(&format!(
                "UPDATE users_organizations SET atype=4,manage_users=TRUE,status={member_status} WHERE uuid='2'"
            ))
            .unwrap();
            let custom = rows(&mut conn);
            assert!(conn.revert_migration(&*migration).is_err());
            assert_eq!(rows(&mut conn), custom);
            assert!(users_organizations.filter(uuid.eq("2")).select(manage_users).first::<bool>(&mut conn).unwrap());
        }
        conn.batch_execute("UPDATE users_organizations SET atype=2,manage_users=FALSE,status=1 WHERE uuid='2'")
            .unwrap();
        conn.revert_migration(&*migration).unwrap();
        assert!(diesel::sql_query("SELECT manage_users FROM users_organizations").execute(&mut conn).is_err());
        conn.run_pending_migrations(MIGRATIONS).unwrap();
        assert_eq!(grants(&mut conn), 0);
        assert_eq!(rows(&mut conn), before);
    }

    use super::models::{Collection, CustomPermission, Membership, MembershipType, Organization, OrganizationId, User};

    pub async fn organization(conn: &DbConn) -> Organization {
        let org = Organization::new("Org".into(), "billing@example.com", None, None);
        org.save(conn).await.unwrap();
        org
    }

    pub async fn member(
        conn: &DbConn,
        org: &OrganizationId,
        role: MembershipType,
        permissions: &[CustomPermission],
    ) -> (User, Membership) {
        let mut user = User::new(&format!("{}@example.com", crate::util::get_uuid()), None);
        user.password_hash = b"existing-account".to_vec();
        user.save(conn).await.unwrap();
        let mut member = Membership::new(user.uuid.clone(), org.clone(), None);
        member.set_type(role);
        member.status = 2;
        member.set_custom_permissions(&permissions.iter().copied().collect());
        member.save(conn).await.unwrap();
        (user, member)
    }

    pub async fn custom_member(conn: &DbConn, permission: CustomPermission) -> (Organization, User, Membership) {
        let org = organization(conn).await;
        let (user, member) = member(conn, &org.uuid, MembershipType::Custom, &[permission]).await;
        (org, user, member)
    }

    pub async fn collection(conn: &DbConn, org: &OrganizationId) -> Collection {
        let collection = Collection::new(org.clone(), "Collection".into(), None);
        collection.save(conn).await.unwrap();
        collection
    }

    #[test]
    fn transactions_rollback_before_connection_reuse_and_commit_success() {
        use crate::error::MapResult;
        use diesel::RunQueryDsl;
        run(async |db| {
            let conn = db.conn();
            conn.run(|c| c.batch_execute("CREATE TABLE probe (id INTEGER PRIMARY KEY)")).await.unwrap();
            for (sql, expected) in [
                ("INSERT INTO probe VALUES (1); INSERT INTO probe VALUES (1)", 0_i64),
                ("INSERT INTO probe VALUES (1)", 1),
            ] {
                let result: Result<(), super::Error> = conn
                    .transaction(RevisionScope::Users(Vec::new()), async || {
                        conn.run(move |c| c.batch_execute(sql)).await.map_res("Insert failed")
                    })
                    .await;
                assert_eq!(result.is_ok(), expected == 1);
                let count: i64 = conn
                    .run(|c| {
                        diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>("(SELECT COUNT(*) FROM probe)"))
                            .get_result(c)
                    })
                    .await
                    .unwrap();
                assert_eq!(count, expected);
                // The same live connection must accept another transaction, before DbConn::drop can help.
                conn.run(|c| c.batch_execute("BEGIN; ROLLBACK")).await.unwrap();
            }
        });
    }

    #[test]
    fn sqlite_transactions_take_the_write_lock_before_reading() {
        run(async |db| {
            let conn = db.conn();
            let other = db.conn();
            conn.transaction(RevisionScope::Users(Vec::new()), async || {
                // Read first, like the purge/import callers: a deferred BEGIN would only hold a
                // read snapshot here, leaving the write lock free for the other connection and
                // failing later when this transaction tries to write.
                conn.run(|c| c.batch_execute("SELECT COUNT(*) FROM users")).await.unwrap();
                let locked = other.run(|c| c.batch_execute("BEGIN IMMEDIATE")).await;
                assert!(locked.is_err(), "transaction must already hold the SQLite write lock");
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn transactions_bump_revisions_once_committed() {
        run(async |db| {
            let conn = db.conn();
            let org = organization(&conn).await;
            let (user, _) = member(&conn, &org.uuid, MembershipType::User, &[]).await;
            let revision = async || User::find_by_uuid(&user.uuid, &conn).await.unwrap().updated_at;
            let before = revision().await;

            let rolled_back: Result<(), super::Error> = conn
                .transaction(RevisionScope::user(&user.uuid), async || {
                    User::try_update_uuid_revision(&user.uuid, &conn).await?;
                    err!("Refused")
                })
                .await;
            assert!(rolled_back.is_err());
            assert_eq!(revision().await, before);

            conn.transaction(RevisionScope::user(&user.uuid), async || {
                User::try_update_uuid_revision(&user.uuid, &conn).await?;
                assert_eq!(revision().await, before);
                Ok(())
            })
            .await
            .unwrap();
            assert!(revision().await > before);
        });
    }

    #[test]
    fn dropping_a_request_rolls_back_data_and_revision() {
        use super::models::Folder;
        run(async |db| {
            let mut user = User::new("cancelled@example.com", None);
            let observer = db.conn();
            user.save(&observer).await.unwrap();
            let before = User::find_by_uuid(&user.uuid, &observer).await.unwrap().updated_at;
            let conn = db.conn();
            let owner = user.uuid.clone();
            let (written, reached_write) = tokio::sync::oneshot::channel();
            let request = tokio::spawn(async move {
                conn.transaction(RevisionScope::user(&owner), async || {
                    Folder::new(owner, "cancelled folder".to_owned()).save(&conn).await?;
                    written.send(()).unwrap();
                    std::future::pending::<crate::api::EmptyResult>().await
                })
                .await
            });
            reached_write.await.unwrap();
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());

            let reused = db.conn();
            assert!(Folder::find_by_user(&user.uuid, &reused).await.is_empty());
            assert_eq!(User::find_by_uuid(&user.uuid, &reused).await.unwrap().updated_at, before);
        });
    }

    #[test]
    fn collection_and_cipher_access_requires_active_membership_and_enabled_groups() {
        use super::models::{Cipher, CipherAccessScope, CollectionCipher, CollectionUser, test_flag};
        use crate::{
            api::core::{CipherSyncData, CipherSyncType},
            auth::{CollectionAction, member_may},
        };
        run(async |db| {
            let conn = db.conn();
            let (org, user, mut member) = custom_member(&conn, CustomPermission::EditAnyCollection).await;
            let collection = collection(&conn, &org.uuid).await;
            let mut cipher = Cipher::new(2);
            cipher.name = "Cipher".into();
            cipher.organization_uuid = Some(org.uuid.clone());
            cipher.save(&conn).await.unwrap();
            CollectionCipher::save(&cipher.uuid, &collection.uuid, &conn).await.unwrap();
            for (enabled, status, allowed) in [(true, 2, true), (false, 2, false), (true, 1, false)] {
                test_flag::CUSTOM_ROLES_ENABLED.set(Some(enabled));
                member.status = status;
                member.save(&conn).await.unwrap();
                assert!(!cipher.is_accessible_to_user(&user.uuid, CipherAccessScope::User, &conn).await);
                assert_eq!(
                    cipher.is_write_accessible_to_user(&user.uuid, CipherAccessScope::OrganizationAdmin, &conn).await,
                    allowed
                );
            }
            test_flag::CUSTOM_ROLES_ENABLED.set(Some(true));
            member.status = 2;
            member.save(&conn).await.unwrap();
            let foreign = organization(&conn).await;
            cipher.organization_uuid = Some(foreign.uuid);
            assert!(!cipher.is_accessible_to_user(&user.uuid, CipherAccessScope::OrganizationAdmin, &conn).await);
            cipher.organization_uuid = Some(org.uuid.clone());
            member.set_custom_permissions(&std::collections::HashSet::new());
            member.save(&conn).await.unwrap();
            let sql=format!("INSERT INTO groups (uuid,organizations_uuid,name,access_all,creation_date,revision_date)
                VALUES ('g','{}','Group',FALSE,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
                INSERT INTO groups_users (groups_uuid,users_organizations_uuid) VALUES ('g','{}');
                INSERT INTO collections_groups (collections_uuid,groups_uuid,read_only,hide_passwords,manage) VALUES ('{}','g',FALSE,FALSE,TRUE);",
                org.uuid,member.uuid,collection.uuid);
            conn.run(move |c| c.batch_execute(&sql)).await.unwrap();
            for status in [2, 1, -3, -126] {
                member.status = status;
                member.save(&conn).await.unwrap();
                let allowed = status == 2 && crate::CONFIG.org_groups_enabled();
                assert_eq!(
                    member_may(CollectionAction::Edit, &member, &collection.uuid, &conn).await.unwrap(),
                    allowed
                );
                let sync = CipherSyncData::new(&user.uuid, CipherSyncType::User, &conn).await.unwrap();
                for cached in [None, Some(&sync)] {
                    assert_eq!(
                        cipher
                            .get_access_restrictions(&user.uuid, CipherAccessScope::User, cached, &conn)
                            .await
                            .is_some(),
                        allowed
                    );
                }
            }
            member.status = 2;
            member.save(&conn).await.unwrap();
            CollectionUser::save(&user.uuid, &collection.uuid, false, false, true, &conn).await.unwrap();
            assert!(member_may(CollectionAction::Edit, &member, &collection.uuid, &conn).await.unwrap());
        });
    }
}
