//! The leased variants keep SQL failures visible and send effects only after their eligibility check commits.

use chrono::TimeDelta;
use diesel::prelude::*;

use crate::{
    CONFIG, Error,
    api::{EmptyResult, core::record_send_purge},
    db::{
        DbConn, DbPool, RevisionScope,
        models::{Cipher, Send, SendOTP, SendType, SsoAuth},
        schema::{auth_requests, ciphers, sends, twofactor_duo_ctx},
    },
};

use super::Job;

mod effects;
mod mail;
use effects::{Effect, Kind};

pub(crate) use effects::cancel_timeout_notices;

pub(super) async fn run(job: Job, pool: DbPool) -> EmptyResult {
    match job {
        Job::PurgeIncompleteSsoAuth => return SsoAuth::delete_expired(pool).await,
        Job::PurgeSendsOtp => return SendOTP::delete_expired(pool).await,
        _ => (),
    }
    let conn = pool.get().await?;
    match job {
        Job::PurgeSends => purge_sends(&conn).await,
        Job::PurgeTrashedCiphers => purge_trash(&conn).await,
        Job::SendIncomplete2faNotifications => mail::incomplete_logins(&conn).await,
        Job::EmergencyRequestTimeout => mail::timeouts(&conn).await,
        Job::EmergencyNotificationReminder => mail::reminders(&conn).await,
        Job::PurgeAuthRequests => {
            let cutoff = super::now().naive_utc() - TimeDelta::minutes(15);
            conn.leased(async || {
                conn.run(|conn| {
                    diesel::delete(auth_requests::table.filter(auth_requests::creation_date.lt(cutoff))).execute(conn)
                })
                .await?;
                Ok(())
            })
            .await
        }
        Job::PurgeDuoContexts => {
            let cutoff = super::now().timestamp();
            conn.leased(async || {
                conn.run(|conn| {
                    diesel::delete(twofactor_duo_ctx::table.filter(twofactor_duo_ctx::exp.lt(cutoff))).execute(conn)
                })
                .await?;
                Ok(())
            })
            .await
        }
        Job::EventCleanup => clean_events(&conn).await,
        Job::PurgeIncompleteSsoAuth | Job::PurgeSendsOtp => unreachable!(),
    }
}

async fn clean_events(conn: &DbConn) -> EmptyResult {
    const BATCH: u16 = 1_000;
    let Some(days) = CONFIG.events_days_retain().filter(|days| *days != 0) else {
        return Ok(());
    };
    let cutoff = cutoff_days(days)?;
    let mut after = None;
    loop {
        let batch = conn
            .leased(async || {
                use diesel::sql_types::{BigInt, Nullable, Text, Timestamp};

                #[derive(QueryableByName)]
                struct Batch {
                    #[diesel(sql_type = Nullable<Text>)]
                    last: Option<String>,
                    #[diesel(sql_type = BigInt)]
                    deleted: i64,
                }

                conn.run(|conn| {
                    diesel::sql_query(
                        "WITH due AS (
                            SELECT uuid FROM event WHERE event_date < $1 AND ($3 IS NULL OR uuid > $3)
                            ORDER BY uuid LIMIT $2 FOR UPDATE
                         ), removed AS (
                            DELETE FROM event USING due WHERE event.uuid = due.uuid RETURNING event.uuid
                         ) SELECT max(uuid) AS last, count(*) AS deleted FROM removed",
                    )
                    .bind::<Timestamp, _>(cutoff)
                    .bind::<BigInt, _>(i64::from(BATCH))
                    .bind::<Nullable<Text>, _>(&after)
                    .get_result::<Batch>(conn)
                })
                .await
                .map_err(Error::from)
            })
            .await?;
        if batch.deleted < i64::from(BATCH) {
            return Ok(());
        }
        after = batch.last;
    }
}

fn cutoff_days(days: u16) -> Result<chrono::NaiveDateTime, Error> {
    TimeDelta::try_days(i64::from(days))
        .and_then(|delta| super::now().naive_utc().checked_sub_signed(delta))
        .ok_or_else(|| Error::new_msg("Invalid job retention period"))
}

async fn purge_sends(conn: &DbConn) -> EmptyResult {
    let mut result = effects::drain_files(Kind::SendFile, conn).await;
    let cutoff = super::now().naive_utc();
    let due = conn.run(|conn| sends::table.filter(sends::deletion_date.lt(cutoff)).load::<Send>(conn)).await?;
    for send in due {
        let deleted = conn
            .transaction(RevisionScope::user(&send.user_uuid), async || {
                let current = crate::db_run! { conn:
                    postgresql {
                        sends::table.find(&send.uuid).filter(sends::deletion_date.lt(cutoff)).for_update()
                            .first::<Send>(conn).optional()
                    }
                    mysql, sqlite { let _ = conn; Err(diesel::result::Error::RollbackTransaction) }
                }?;
                if let Some(send) = current {
                    send.delete_rows(conn).await?;
                    record_send_purge(&send, conn).await?;
                    if send.atype == SendType::File as i32 {
                        return Effect::file(Kind::SendFile, send.uuid.to_string(), String::new())
                            .insert(conn)
                            .await
                            .map(Some);
                    }
                }
                Ok(None)
            })
            .await;
        result = result.and(effects::delete_committed_file(deleted, conn).await);
    }
    result
}

async fn purge_trash(conn: &DbConn) -> EmptyResult {
    let mut result = effects::drain_files(Kind::AttachmentFile, conn).await;
    let Some(days) = CONFIG.trash_auto_delete_days().filter(|days| *days != 0) else {
        return result;
    };
    let cutoff = cutoff_days(days)?;
    let due = conn.run(|conn| ciphers::table.filter(ciphers::deleted_at.lt(cutoff)).load::<Cipher>(conn)).await?;
    for cipher in due {
        let deleted = conn
            .transaction(RevisionScope::for_cipher(&cipher, None), async || {
                let current = crate::db_run! { conn:
                    postgresql {
                        ciphers::table.find(&cipher.uuid).filter(ciphers::deleted_at.lt(cutoff)).for_update()
                            .first::<Cipher>(conn).optional()
                    }
                    mysql, sqlite { let _ = conn; Err(diesel::result::Error::RollbackTransaction) }
                }?;
                let mut files = Vec::new();
                if let Some(cipher) = current {
                    for attachment in cipher.delete_job_rows(conn).await? {
                        let file =
                            Effect::file(Kind::AttachmentFile, cipher.uuid.to_string(), attachment.id.to_string());
                        files.push(file.insert(conn).await?);
                    }
                }
                Ok(files)
            })
            .await;
        match deleted {
            Ok(files) => {
                for file in files {
                    result = result.and(file.delete_file(conn).await);
                }
            }
            Err(error) => result = result.and(Err(error)),
        }
    }
    result
}
