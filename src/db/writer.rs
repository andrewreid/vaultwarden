//! Deployment pools only. The single endpoint must route to a fenced PostgreSQL writer.
//! A role check cannot distinguish two writable primaries; see docs/ha/DB-07-writer-changes.md.

use std::{sync::Arc, time::Duration};

use diesel::QueryResult;
use tokio::time::{Instant, timeout_at};

use super::{DbConn, DbConnInner, DbPool};
use crate::{CONFIG, error::Error};

/// Leave room within FND-02's proposed ten-second withdrawal target. One deadline covers both queues and validation.
pub(super) const ACQUIRE_LIMIT: Duration = Duration::from_secs(5);

/// r2d2 retires connections unused for this interval only while they are idle in the pool. Its fixed 30-second reaper gives a maximum
/// idle retirement interval of 35 seconds. In-use handles survive long external steps; failover must fence them.
pub(super) const POOL_IDLE: Duration = Duration::from_secs(5);

#[cfg(postgresql)]
pub(crate) const WRITER_QUERY: &str = "SELECT NOT pg_catalog.pg_is_in_recovery() \
    AND pg_catalog.current_setting('transaction_read_only') = 'off' \
    AND pg_catalog.current_setting('default_transaction_read_only') = 'off'";

/// A ping proves neither writer role nor authorization freshness. Check both physical recovery and this session's
/// current/default read-only state. Nothing authoritative is read until this succeeds at checkout.
#[cfg_attr(not(any(mysql, sqlite)), allow(irrefutable_let_patterns))]
pub(super) fn verify(conn: &mut DbConnInner) -> QueryResult<()> {
    #[cfg(postgresql)]
    if let DbConnInner::Postgresql(conn) = conn {
        use diesel::{RunQueryDsl, sql_types::Bool};
        let writer = diesel::dsl::sql::<Bool>(WRITER_QUERY).get_result::<bool>(conn)?;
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

fn checkout_unavailable(stage: &'static str) -> Error {
    #[cfg(test)]
    if std::env::var_os("VW_BUS05_CAPACITY").is_some() {
        eprintln!("BUS05 capacity checkout_failure={stage}");
    }
    #[cfg(not(test))]
    let _ = stage;
    unavailable()
}

impl DbPool {
    pub(super) async fn get_writer(&self) -> Result<DbConn, Error> {
        let duration = Duration::from_secs(u64::from(CONFIG.database_timeout())).min(ACQUIRE_LIMIT);
        #[cfg(test)]
        let started = Instant::now();
        let deadline = Instant::now() + duration;
        let permit = timeout_at(deadline, Arc::clone(&self.semaphore).acquire_owned())
            .await
            .map_err(|_| checkout_unavailable("semaphore"))?
            .map_err(|_| checkout_unavailable("admission-closed"))?;
        #[cfg(test)]
        let semaphore_us = started.elapsed().as_micros();
        let pool = self.pool.as_ref().expect("DbPool.pool should always be Some()").clone();

        // r2d2's timeout does not bound is_valid's synchronous I/O. Bound the caller independently. Keep the permit in
        // the blocking task even if the caller times out or is cancelled: at most max_conns validations can be stuck.
        // No mutation is ever run here, and an abandoned result is simply dropped, never replayed.
        let task = tokio::task::spawn_blocking(move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(checkout_unavailable("deadline-before-pool"));
            }
            pool.get_timeout(remaining)
                .map(|conn| (conn, permit))
                .map_err(|_| checkout_unavailable("pool-or-validation"))
        });
        let (conn, permit) = timeout_at(deadline, task)
            .await
            .map_err(|_| checkout_unavailable("pool-validation-deadline"))?
            .expect("database checkout task panicked")?;
        #[cfg(test)]
        if std::env::var_os("VW_BUS05_CAPACITY").is_some() {
            eprintln!("BUS05 capacity checkout_us={} semaphore_us={semaphore_us}", started.elapsed().as_micros());
        }
        Ok(DbConn {
            deployment: true,
            conn: Arc::new(tokio::sync::Mutex::new(Some(conn))),
            permit: Some(permit),
            transaction_open: std::sync::atomic::AtomicBool::new(false),
            revision_transaction: std::sync::Mutex::default(),
            #[cfg(postgresql)]
            notification_edges: super::notification_edges::Capture::default(),
            account: super::RequestAccount::default(),
            lease: self.lease.clone(),
            #[cfg(mysql)]
            mysql: None,
        })
    }
}

#[cfg(test)]
mod tests;
