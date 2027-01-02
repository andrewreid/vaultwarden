use std::time::Duration;

use chrono::NaiveDateTime;
use diesel::{prelude::*, sql_types::Text};

use crate::{
    CONFIG, Error,
    api::EmptyResult,
    config::PathType,
    db::{
        DbConn,
        models::EmergencyAccessId,
        schema::{attachments, sends},
    },
};

diesel::table! {
    job_pending_effects (kind, subject, object, version) {
        kind -> Text,
        subject -> Text,
        object -> Text,
        version -> Timestamp,
        counterpart -> Nullable<Text>,
        access_type -> Nullable<Integer>,
        created_at -> Timestamptz,
        first_attempt_at -> Nullable<Timestamptz>,
        attempts -> Integer,
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    SendFile,
    AttachmentFile,
    TimeoutGrantor,
    TimeoutGrantee,
    Incomplete2fa,
    Reminder,
}

impl Kind {
    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::SendFile => "send-file",
            Self::AttachmentFile => "attachment-file",
            Self::TimeoutGrantor => "timeout-grantor",
            Self::TimeoutGrantee => "timeout-grantee",
            Self::Incomplete2fa => "incomplete-2fa",
            Self::Reminder => "emergency-reminder",
        }
    }
}

#[derive(Identifiable, Queryable, Insertable, Selectable)]
#[diesel(table_name = job_pending_effects)]
#[diesel(primary_key(kind, subject, object, version))]
pub(super) struct Effect {
    pub(super) kind: String,
    pub(super) subject: String,
    pub(super) object: String,
    pub(super) version: NaiveDateTime,
    pub(super) counterpart: Option<String>,
    pub(super) access_type: Option<i32>,
}

impl Effect {
    pub(super) fn new(kind: Kind, subject: String, object: String, version: NaiveDateTime) -> Self {
        Self {
            kind: kind.key().to_owned(),
            subject,
            object,
            version,
            counterpart: None,
            access_type: None,
        }
    }

    pub(super) fn file(kind: Kind, subject: String, object: String) -> Self {
        Self::new(kind, subject, object, NaiveDateTime::default())
    }

    pub(super) async fn insert(self, conn: &DbConn) -> Result<Self, Error> {
        crate::db_run! { conn:
            postgresql {
                diesel::insert_into(job_pending_effects::table).values(&self).on_conflict_do_nothing().execute(conn)?;
                Ok::<_, diesel::result::Error>(self)
            }
            mysql, sqlite { let _ = conn; Err(diesel::result::Error::RollbackTransaction) }
        }
        .map_err(Error::from)
    }

    pub(super) async fn remove(&self, conn: &DbConn) -> EmptyResult {
        conn.run(|conn| diesel::delete(job_pending_effects::table.find(self.id())).execute(conn)).await?;
        Ok(())
    }

    /// Reserve before submission so a crash counts against the ambiguous-delivery budget.
    /// The first attempt remains eligible regardless of how long it took to reach delivery.
    pub(super) async fn reserve(&self, conn: &DbConn) -> Result<bool, Error> {
        use self::job_pending_effects::{attempts, first_attempt_at};
        use diesel::sql_types::{Bool, Nullable, Timestamptz};
        let changed = conn
            .run(|conn| {
                diesel::update(job_pending_effects::table.find(self.id()))
                    .filter(attempts.lt(3))
                    .filter(diesel::dsl::sql::<Bool>(
                        "(first_attempt_at IS NULL OR first_attempt_at > clock_timestamp() - INTERVAL '24 hours')",
                    ))
                    .set((
                        attempts.eq(attempts + 1),
                        first_attempt_at.eq(diesel::dsl::sql::<Nullable<Timestamptz>>(
                            "COALESCE(first_attempt_at, clock_timestamp())",
                        )),
                    ))
                    .execute(conn)
            })
            .await?;
        Ok(changed == 1)
    }

    /// An explicit rejection does not consume the ambiguous-delivery budget.
    pub(super) async fn refund(&self, conn: &DbConn) -> EmptyResult {
        use self::job_pending_effects::attempts;
        conn.leased(async || {
            conn.run(|conn| {
                diesel::update(job_pending_effects::table.find(self.id()))
                    .filter(attempts.gt(0))
                    .set(attempts.eq(attempts - 1))
                    .execute(conn)
            })
            .await?;
            Ok(())
        })
        .await
    }

    pub(super) async fn exists(&self, conn: &DbConn) -> Result<bool, Error> {
        conn.run(|conn| {
            diesel::select(diesel::dsl::exists(job_pending_effects::table.find(self.id()))).get_result(conn)
        })
        .await
        .map_err(Error::from)
    }

    pub(super) async fn list(kind: Kind, conn: &DbConn) -> Result<Vec<Self>, Error> {
        conn.run(|conn| {
            job_pending_effects::table
                .filter(job_pending_effects::kind.eq(kind.key()))
                .order_by((job_pending_effects::created_at, job_pending_effects::subject, job_pending_effects::object))
                .select(Self::as_select())
                .load(conn)
        })
        .await
        .map_err(Error::from)
    }

    pub(super) async fn delete_file(&self, conn: &DbConn) -> EmptyResult {
        let is_send = self.kind == Kind::SendFile.key();
        let (path_type, path) = if is_send {
            (PathType::Sends, format!("{}/", self.subject))
        } else {
            (PathType::Attachments, format!("{}/{}", self.subject, self.object))
        };
        let operator = CONFIG.opendal_operator_for_path_type(&path_type)?;
        let eligible = conn
            .leased(async || {
                let (intent, live) = conn
                    .run(|conn| {
                        let intent = diesel::select(diesel::dsl::exists(job_pending_effects::table.find(self.id())))
                            .get_result::<bool>(conn)?;
                        let live = if is_send {
                            diesel::select(diesel::dsl::exists(sends::table.filter(sends::uuid.eq(&self.subject))))
                                .get_result::<bool>(conn)?
                        } else {
                            diesel::select(diesel::dsl::exists(
                                attachments::table.filter(attachments::id.eq(&self.object)),
                            ))
                            .get_result::<bool>(conn)?
                        };
                        Ok::<_, diesel::result::Error>((intent, live))
                    })
                    .await?;
                Ok(intent && !live)
            })
            .await?;
        if !eligible {
            return Ok(());
        }
        if !conn.job_allows(Duration::ZERO) {
            return Err(Error::new_msg("Scheduled file deletion lost its lease"));
        }
        let result = tokio::time::timeout(Duration::from_secs(30), async {
            if is_send {
                operator.delete_with(&path).recursive(true).await
            } else {
                operator.delete(&path).await
            }
        })
        .await
        .map_err(|_| Error::new_msg("Scheduled file deletion timed out"))?;
        match result {
            Ok(()) => (),
            Err(error) if error.kind() == opendal::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        conn.leased(async || self.remove(conn).await).await
    }
}

pub(super) async fn drain_files(kind: Kind, conn: &DbConn) -> EmptyResult {
    let mut result = Ok(());
    for effect in Effect::list(kind, conn).await? {
        result = result.and(effect.delete_file(conn).await);
    }
    result
}

pub(super) async fn delete_committed_file(effect: Result<Option<Effect>, Error>, conn: &DbConn) -> EmptyResult {
    match effect? {
        Some(effect) => effect.delete_file(conn).await,
        None => Ok(()),
    }
}

/// Called in the transaction that changes a grantor's relationship. Removing it as the grantee
/// leaves the grantor's notice eligible.
pub(crate) async fn cancel_timeout_notices(request: &EmergencyAccessId, conn: &DbConn) -> EmptyResult {
    let coordinated = crate::provider::selection().jobs == crate::provider::JobsProvider::Postgresql;
    #[cfg(test)]
    let coordinated = coordinated || std::env::var_os("VW_JOB05_FORCE_CANCEL_SELECTION").is_some();
    if !coordinated {
        return Ok(());
    }
    conn.run(|conn| {
        diesel::delete(
            job_pending_effects::table
                .filter(job_pending_effects::subject.eq(request.as_ref()))
                .filter(job_pending_effects::kind.eq_any([Kind::TimeoutGrantor.key(), Kind::TimeoutGrantee.key()])),
        )
        .execute(conn)
    })
    .await?;
    Ok(())
}

pub(super) async fn prune_attempts(kind: Kind, conn: &DbConn) -> EmptyResult {
    // Inline only the static correlation. User data is always stored and compared as parameters.
    let eligible = match kind {
        Kind::Incomplete2fa => {
            "SELECT 1 FROM twofactor_incomplete AS login WHERE login.user_uuid = effect.subject
            AND login.device_uuid = effect.object AND login.login_time = effect.version"
        }
        Kind::Reminder => {
            "SELECT 1 FROM emergency_access AS recovery WHERE recovery.uuid = effect.subject
            AND recovery.recovery_initiated_at = effect.version AND recovery.status = 3"
        }
        _ => unreachable!(),
    };
    conn.leased(async || {
        conn.run(|conn| {
            diesel::sql_query(format!(
                "DELETE FROM job_pending_effects AS effect WHERE effect.kind = $1 AND NOT EXISTS ({eligible})"
            ))
            .bind::<Text, _>(kind.key())
            .execute(conn)
        })
        .await?;
        Ok(())
    })
    .await
}
