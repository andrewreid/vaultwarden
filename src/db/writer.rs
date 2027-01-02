//! Deployment pools only. The single endpoint must route to a fenced PostgreSQL writer.
//! A role check cannot distinguish two writable primaries; see docs/ha/DB-07-writer-changes.md.

use std::{sync::Arc, time::Duration};

use diesel::{QueryResult, connection::SimpleConnection};
use tokio::time::{Instant, timeout_at};

use super::{DbConn, DbConnInner, DbPool};
use crate::{CONFIG, error::Error};

/// Leave room within FND-02's proposed ten-second withdrawal target. One deadline covers both queues and validation.
const ACQUIRE_LIMIT: Duration = Duration::from_secs(5);

/// PostgreSQL retires unused sessions itself, including ones already checked out but idle. This is not a fence on an
/// active session. Failover management must terminate/fence old sessions before promoting another writer.
const SESSION_LIMITS: &str = "SET idle_session_timeout = '5s'; SET idle_in_transaction_session_timeout = '5s'";

pub(super) fn initialize(conn: &mut DbConnInner) -> QueryResult<()> {
    conn.batch_execute(SESSION_LIMITS)?;
    verify(conn)
}

/// A ping proves neither writer role nor authorization freshness. Check both physical recovery and this session's
/// current/default read-only state. Nothing authoritative is read until this succeeds at checkout.
#[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
pub(super) fn verify(conn: &mut DbConnInner) -> QueryResult<()> {
    #[cfg(postgresql)]
    if let DbConnInner::Postgresql(conn) = conn {
        use diesel::{RunQueryDsl, sql_types::Bool};
        let writer = diesel::dsl::sql::<Bool>(
            "SELECT NOT pg_catalog.pg_is_in_recovery() \
             AND pg_catalog.current_setting('transaction_read_only') = 'off' \
             AND pg_catalog.current_setting('default_transaction_read_only') = 'off'",
        )
        .get_result::<bool>(conn)?;
        if writer {
            return Ok(());
        }
    }
    #[cfg(not(postgresql))]
    let _ = conn;
    Err(diesel::result::Error::DatabaseError(
        diesel::result::DatabaseErrorKind::ReadOnlyTransaction,
        Box::new("the database writer is unavailable".to_owned()),
    ))
}

pub(super) fn unavailable() -> Error {
    Error::new_msg("the database writer is unavailable").with_code(503)
}

impl DbPool {
    pub(super) async fn get_writer(&self) -> Result<DbConn, Error> {
        let duration = Duration::from_secs(u64::from(CONFIG.database_timeout())).min(ACQUIRE_LIMIT);
        let deadline = Instant::now() + duration;
        let permit = timeout_at(deadline, Arc::clone(&self.semaphore).acquire_owned())
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
        let pool = self.pool.as_ref().expect("DbPool.pool should always be Some()").clone();

        // r2d2's timeout does not bound is_valid's synchronous I/O. Bound the caller independently. Keep the permit in
        // the blocking task even if the caller times out or is cancelled: at most max_conns validations can be stuck.
        // No mutation is ever run here, and an abandoned result is simply dropped, never replayed.
        let task = tokio::task::spawn_blocking(move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(unavailable());
            }
            pool.get_timeout(remaining).map(|conn| (conn, permit)).map_err(|_| unavailable())
        });
        let (conn, permit) =
            timeout_at(deadline, task).await.map_err(|_| unavailable())?.expect("database checkout task panicked")?;
        Ok(DbConn {
            deployment: true,
            conn: Arc::new(tokio::sync::Mutex::new(Some(conn))),
            permit: Some(permit),
            transaction_open: std::sync::atomic::AtomicBool::new(false),
            revision_transaction: std::sync::Mutex::default(),
            #[cfg(mysql)]
            mysql: None,
        })
    }
}

#[cfg(test)]
mod tests;
