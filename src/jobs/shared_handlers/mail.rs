use std::time::Duration;

use chrono::{NaiveDateTime, TimeDelta};
use diesel::prelude::*;

use crate::{
    CONFIG, Error,
    api::EmptyResult,
    db::{
        DbConn, RevisionScope,
        models::{DeviceType, EmergencyAccess, EmergencyAccessStatus, EmergencyAccessType, TwoFactorIncomplete, User},
        schema::{emergency_access, twofactor_incomplete, users},
    },
    mail as transport,
};

use super::effects::{self, Effect, Kind};

const INITIATED: i32 = EmergencyAccessStatus::RecoveryInitiated as i32;
const APPROVED: i32 = EmergencyAccessStatus::RecoveryApproved as i32;

async fn submit(conn: &DbConn, effect: &Effect, budget: Duration, mail: Result<lettre::Message, Error>) -> EmptyResult {
    #[cfg(test)]
    before_mail_submission().await;
    let mail = match mail {
        Ok(mail) if CONFIG.mail_enabled() && !budget.is_zero() && conn.job_allows(budget) => mail,
        Ok(_) => {
            effect.refund(conn).await?;
            return Err(Error::new_msg("Too little of the job lease remains to submit mail"));
        }
        Err(error) => {
            effect.refund(conn).await?;
            return Err(error);
        }
    };
    match tokio::time::timeout(budget, transport::submit_job_mail(mail)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err((error, rejected))) => {
            if rejected {
                effect.refund(conn).await?;
            }
            Err(error)
        }
        Err(_) => Err(Error::new_msg("Scheduled mail submission timed out")),
    }
}

/// The fault lab can pause after the reservation commits and before the last lease check.
#[cfg(test)]
async fn before_mail_submission() {
    let Some(controls) = std::env::var_os("VW_JOB05_CONTROLS") else {
        return;
    };
    let url = url::Url::parse(&CONFIG.database_url()).unwrap();
    let Some((_, name)) = url.query_pairs().find(|(key, _)| key == "application_name") else {
        return;
    };
    let controls = std::path::PathBuf::from(controls);
    let gate = controls.join(format!("{name}-hold-before-mail"));
    if gate.exists() {
        std::fs::write(controls.join(format!("{name}-ready-before-mail")), "").unwrap();
        while gate.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn incomplete_cutoff() -> Option<NaiveDateTime> {
    let limit = CONFIG.incomplete_2fa_time_limit();
    (limit != 0 && CONFIG.mail_enabled()).then(|| super::super::now().naive_utc() - TimeDelta::minutes(limit.into()))
}

pub(super) async fn incomplete_logins(conn: &DbConn) -> EmptyResult {
    effects::prune_attempts(Kind::Incomplete2fa, conn).await?;
    let Some(cutoff) = incomplete_cutoff() else {
        return Ok(());
    };
    let logins = conn
        .run(|conn| {
            twofactor_incomplete::table
                .filter(twofactor_incomplete::login_time.lt(cutoff))
                .order_by(twofactor_incomplete::login_time)
                .load::<TwoFactorIncomplete>(conn)
        })
        .await?;
    let mut result = Ok(());
    for login in logins {
        result = result.and(notify_login(&login, conn).await);
    }
    result
}

async fn notify_login(login: &TwoFactorIncomplete, conn: &DbConn) -> EmptyResult {
    let budget = conn.wait_for_job_mail_budget().await?;
    let effect = conn
        .leased(async || {
            let Some(cutoff) = incomplete_cutoff() else {
                return Ok(None);
            };
            let Some(current) =
                TwoFactorIncomplete::find_by_user_and_device(&login.user_uuid, &login.device_uuid, conn).await?
            else {
                return Ok(None);
            };
            if current.login_time != login.login_time || current.login_time >= cutoff {
                return Ok(None);
            }
            let Some(user) = User::try_find_by_uuid(&login.user_uuid, conn).await? else {
                return Ok(None);
            };
            let effect = Effect::new(
                Kind::Incomplete2fa,
                login.user_uuid.to_string(),
                login.device_uuid.to_string(),
                login.login_time,
            )
            .insert(conn)
            .await?;
            if effect.reserve(conn).await? {
                Ok(Some((effect, current, user.email)))
            } else {
                warn!("Scheduled incomplete login notice was not delivered before its retry limit");
                delete_login(login, conn).await?;
                effect.remove(conn).await?;
                Ok(None)
            }
        })
        .await?;
    let Some((effect, current, email)) = effect else {
        return Ok(());
    };
    submit(
        conn,
        &effect,
        budget,
        transport::build_incomplete_2fa_login(
            &email,
            &current.ip_address,
            &current.login_time,
            &current.device_name,
            &DeviceType::from_i32(current.device_type).to_string(),
        ),
    )
    .await?;
    conn.leased(async || {
        delete_login(login, conn).await?;
        effect.remove(conn).await
    })
    .await
}

async fn delete_login(login: &TwoFactorIncomplete, conn: &DbConn) -> EmptyResult {
    conn.run(|conn| {
        diesel::delete(
            twofactor_incomplete::table
                .find((&login.user_uuid, &login.device_uuid))
                .filter(twofactor_incomplete::login_time.eq(login.login_time)),
        )
        .execute(conn)
    })
    .await?;
    Ok(())
}

async fn initiated(conn: &DbConn) -> Result<Vec<EmergencyAccess>, Error> {
    conn.run(|conn| {
        emergency_access::table
            .filter(emergency_access::status.eq(INITIATED))
            .filter(emergency_access::recovery_initiated_at.is_not_null())
            .order_by(emergency_access::uuid)
            .load::<EmergencyAccess>(conn)
    })
    .await
    .map_err(Error::from)
}

/// The outer result indicates whether the scan could read and write the database. Errors in
/// individual recovery records are returned separately so that healthy reminders still proceed.
async fn approve_due(conn: &DbConn) -> Result<EmptyResult, Error> {
    let mut storage = Ok(());
    let mut subjects = Ok(());
    for recovery in initiated(conn).await? {
        match approve_one(&recovery, conn).await {
            Ok(subject) => subjects = subjects.and(subject),
            Err(error) if is_lock_timeout(&error) => subjects = subjects.and(Err(error)),
            Err(error) => storage = storage.and(Err(error)),
        }
    }
    storage.map(|()| subjects)
}

fn is_lock_timeout(error: &Error) -> bool {
    use std::error::Error as _;
    matches!(
        error.source().and_then(|source| source.downcast_ref::<diesel::result::Error>()),
        Some(diesel::result::Error::DatabaseError(_, info))
            if info.sqlstate().is_some_and(|code| code.as_str() == "55P03")
    )
}

async fn approve_one(recovery: &EmergencyAccess, conn: &DbConn) -> Result<EmptyResult, Error> {
    let now = super::super::now().naive_utc();
    match recovery.is_recovery_allowed(&now) {
        Ok(false) => return Ok(Ok(())),
        Err(error) => return Ok(Err(error)),
        Ok(true) => (),
    }
    let mut users = vec![recovery.grantor_uuid.clone()];
    users.extend(recovery.grantee_uuid.clone());
    conn.transaction(RevisionScope::Users(users), async || {
        let current = crate::db_run! { conn:
            postgresql {
                emergency_access::table.find(&recovery.uuid).filter(emergency_access::status.eq(INITIATED))
                    .for_update().first::<EmergencyAccess>(conn).optional()
            }
            mysql, sqlite { let _ = conn; Err(diesel::result::Error::RollbackTransaction) }
        }?;
        let Some(current) = current else {
            return Ok(Ok(()));
        };
        if current.recovery_initiated_at != recovery.recovery_initiated_at
            || current.grantee_uuid != recovery.grantee_uuid
            || current.grantor_uuid != recovery.grantor_uuid
        {
            return Ok(Ok(()));
        }
        let now = super::super::now().naive_utc();
        match current.is_recovery_allowed(&now) {
            Ok(false) => return Ok(Ok(())),
            Err(error) => return Ok(Err(error)),
            Ok(true) => (),
        }
        let Some(initiated_at) = current.recovery_initiated_at else {
            return Ok(Ok(()));
        };
        let Some(grantee) = current.grantee_uuid.as_ref() else {
            return Ok(Err(Error::new_msg("Emergency recovery has no grantee")));
        };
        if User::try_find_by_uuid(grantee, conn).await?.is_none()
            || User::try_find_by_uuid(&current.grantor_uuid, conn).await?.is_none()
        {
            return Ok(Err(Error::new_msg("Emergency recovery is missing a participant")));
        }
        conn.run(|conn| {
            diesel::update(emergency_access::table.find(&current.uuid))
                .set((emergency_access::status.eq(APPROVED), emergency_access::updated_at.eq(now)))
                .execute(conn)
        })
        .await?;
        User::try_update_uuid_revision(grantee, conn).await?;
        if CONFIG.mail_enabled() {
            for (kind, recipient, other) in [
                (Kind::TimeoutGrantor, &current.grantor_uuid, grantee),
                (Kind::TimeoutGrantee, grantee, &current.grantor_uuid),
            ] {
                let mut effect = Effect::new(kind, current.uuid.to_string(), recipient.to_string(), initiated_at);
                effect.counterpart = Some(other.to_string());
                effect.access_type = Some(current.atype);
                effect.insert(conn).await?;
            }
        }
        Ok(Ok(()))
    })
    .await
}

pub(super) async fn timeouts(conn: &DbConn) -> EmptyResult {
    let approval = if CONFIG.emergency_access_allowed() {
        approve_due(conn).await
    } else {
        Ok(Ok(()))
    };
    let mut result = approval.and_then(|subjects| subjects);
    // Only this handler delivers timeout notices. The reminder prelude can enqueue them.
    for kind in [Kind::TimeoutGrantor, Kind::TimeoutGrantee] {
        for effect in Effect::list(kind, conn).await? {
            result = result.and(send_timeout(kind, &effect, conn).await);
        }
    }
    result
}

async fn send_timeout(kind: Kind, effect: &Effect, conn: &DbConn) -> EmptyResult {
    let grantor_notice = matches!(kind, Kind::TimeoutGrantor);
    let budget = if CONFIG.mail_enabled() {
        conn.wait_for_job_mail_budget().await?
    } else {
        Duration::ZERO
    };
    let recipient = conn
        .leased(async || {
            if !CONFIG.mail_enabled() {
                effect.remove(conn).await?;
                return Ok(None);
            }
            let recipient = conn
                .run(|conn| users::table.filter(users::uuid.eq(&effect.object)).first::<User>(conn).optional())
                .await?;
            let other = match &effect.counterpart {
                Some(other) => {
                    conn.run(|conn| users::table.filter(users::uuid.eq(other)).first::<User>(conn).optional()).await?
                }
                None => None,
            };
            let approved = if grantor_notice {
                // A grantor notice is evidence of an approval that actually happened, even after
                // the grantee removes the relation. A grantor removal or rejection cancels it.
                true
            } else {
                conn.run(|conn| {
                    diesel::select(diesel::dsl::exists(
                        emergency_access::table
                            .filter(emergency_access::uuid.eq(&effect.subject))
                            .filter(emergency_access::status.eq(APPROVED))
                            .filter(emergency_access::recovery_initiated_at.eq(Some(effect.version)))
                            .filter(emergency_access::grantee_uuid.eq(Some(&effect.object)))
                            .filter(emergency_access::grantor_uuid.nullable().eq(effect.counterpart.as_deref())),
                    ))
                    .get_result::<bool>(conn)
                })
                .await?
            };
            let Some(recipient) = recipient.filter(|_| approved) else {
                effect.remove(conn).await?;
                return Ok(None);
            };
            if !effect.reserve(conn).await? {
                if effect.exists(conn).await? {
                    warn!("Scheduled emergency timeout notice was not delivered before its retry limit");
                    effect.remove(conn).await?;
                }
                return Ok(None);
            }
            Ok(Some((recipient.email, other.map_or_else(|| "Emergency contact".to_owned(), |user| user.name))))
        })
        .await?;
    let Some((recipient, name)) = recipient else {
        return Ok(());
    };
    if grantor_notice {
        let access = if effect.access_type == Some(EmergencyAccessType::View as i32) {
            "View"
        } else {
            "Takeover"
        };
        submit(conn, effect, budget, transport::build_emergency_access_recovery_timed_out(&recipient, &name, access))
            .await?;
    } else {
        submit(conn, effect, budget, transport::build_emergency_access_recovery_approved(&recipient, &name)).await?;
    }
    conn.leased(async || effect.remove(conn).await).await
}

fn reminder_in_window(recovery: &EmergencyAccess, now: NaiveDateTime) -> Result<bool, Error> {
    let deadline = recovery.deadline_at()?;
    Ok(now < deadline && deadline - now <= TimeDelta::days(1))
}

fn reminder_due(recovery: &EmergencyAccess, now: NaiveDateTime) -> Result<bool, Error> {
    Ok(reminder_in_window(recovery, now)?
        && recovery.last_notification_at.is_none_or(|last| now - last >= TimeDelta::days(1)))
}

pub(super) async fn reminders(conn: &DbConn) -> EmptyResult {
    effects::prune_attempts(Kind::Reminder, conn).await?;
    if !CONFIG.emergency_access_allowed() {
        return Ok(());
    }
    let mut result = if CONFIG.emergency_request_timeout_schedule().is_empty() {
        Ok(())
    } else {
        approve_due(conn).await?
    };
    for recovery in initiated(conn).await? {
        result = result.and(remind(&recovery, conn).await);
    }
    result
}

async fn remind(recovery: &EmergencyAccess, conn: &DbConn) -> EmptyResult {
    if !reminder_due(recovery, super::super::now().naive_utc())? {
        return Ok(());
    }
    let budget = if CONFIG.mail_enabled() {
        conn.wait_for_job_mail_budget().await?
    } else {
        Duration::ZERO
    };
    let notice = conn
        .leased(async || {
            let current = conn
                .run(|conn| {
                    emergency_access::table
                        .find(&recovery.uuid)
                        .filter(emergency_access::status.eq(INITIATED))
                        .filter(emergency_access::recovery_initiated_at.is_not_null())
                        .first::<EmergencyAccess>(conn)
                        .optional()
                })
                .await?;
            let Some(current) = current else {
                return Ok(None);
            };
            let now = super::super::now().naive_utc();
            if current.recovery_initiated_at != recovery.recovery_initiated_at || !reminder_due(&current, now)? {
                return Ok(None);
            }
            let Some(grantee) = &current.grantee_uuid else {
                return Err(Error::new_msg("Emergency recovery has no grantee"));
            };
            let Some(grantee) = User::try_find_by_uuid(grantee, conn).await? else {
                return Err(Error::new_msg("Emergency recovery grantee is absent"));
            };
            let Some(grantor) = User::try_find_by_uuid(&current.grantor_uuid, conn).await? else {
                return Err(Error::new_msg("Emergency recovery grantor is absent"));
            };
            if !CONFIG.mail_enabled() {
                return record_reminder(&current, now, conn).await.map(|_| None);
            }
            let Some(initiated_at) = current.recovery_initiated_at else {
                return Err(Error::new_msg("Emergency recovery is missing its initiation time"));
            };
            let effect = Effect::new(Kind::Reminder, recovery.uuid.to_string(), String::new(), initiated_at)
                .insert(conn)
                .await?;
            if !effect.reserve(conn).await? {
                warn!("Scheduled emergency reminder was not delivered before its retry limit");
                return Ok(None);
            }
            Ok(Some((effect, current, grantor, grantee)))
        })
        .await?;
    let Some((effect, current, grantor, grantee)) = notice else {
        return Ok(());
    };
    let sent_at = super::super::now().naive_utc();
    if !reminder_in_window(&current, sent_at)? {
        return effect.refund(conn).await;
    }
    submit(
        conn,
        &effect,
        budget,
        transport::build_emergency_access_recovery_reminder(
            &grantor.email,
            &grantee.name,
            current.get_type_as_str(),
            "1",
        ),
    )
    .await?;
    conn.leased(async || {
        if record_reminder(&current, sent_at, conn).await? {
            effect.remove(conn).await?;
        }
        Ok(())
    })
    .await
}

async fn record_reminder(recovery: &EmergencyAccess, now: NaiveDateTime, conn: &DbConn) -> Result<bool, Error> {
    let rows = crate::db_run! { conn:
        postgresql {
            diesel::update(emergency_access::table.find(&recovery.uuid)
                .filter(emergency_access::status.eq(INITIATED))
                .filter(emergency_access::recovery_initiated_at.is_not_distinct_from(recovery.recovery_initiated_at))
                .filter(emergency_access::last_notification_at.is_not_distinct_from(recovery.last_notification_at)))
                .set(emergency_access::last_notification_at.eq(now))
                .execute(conn)
        }
        mysql, sqlite { let _ = conn; Err(diesel::result::Error::RollbackTransaction) }
    }?;
    Ok(rows == 1)
}
