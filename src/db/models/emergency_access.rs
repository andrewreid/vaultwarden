use chrono::{NaiveDateTime, TimeDelta, Utc};
use derive_more::{AsRef, Deref, Display, From};
use diesel::prelude::*;
use serde_json::Value;

use crate::{
    api::{ApiResult, EmptyResult},
    db::{DbConn, RevisionScope, schema::emergency_access},
    error::{Error, MapResult},
};
use macros::UuidFromParam;

use super::{User, UserId};

#[derive(Identifiable, Queryable, Insertable, AsChangeset)]
#[diesel(table_name = emergency_access)]
#[diesel(treat_none_as_null = true)]
#[diesel(primary_key(uuid))]
pub struct EmergencyAccess {
    pub uuid: EmergencyAccessId,
    pub grantor_uuid: UserId,
    pub grantee_uuid: Option<UserId>,
    pub email: Option<String>,
    /// The user key of the grantor for the grantee. [`Self::save`] leaves the stored one alone, as the copy that it
    /// saves can be from before a key rotation: use [`Self::save_with_key`].
    #[diesel(skip_update)]
    pub key_encrypted: Option<String>,
    pub atype: i32,  //EmergencyAccessType
    pub status: i32, //EmergencyAccessStatus
    pub wait_time_days: i32,
    pub recovery_initiated_at: Option<NaiveDateTime>,
    pub last_notification_at: Option<NaiveDateTime>,
    pub updated_at: NaiveDateTime,
    pub created_at: NaiveDateTime,
}

// Local methods
impl EmergencyAccess {
    pub fn new(grantor_uuid: UserId, email: String, status: i32, atype: i32, wait_time_days: i32) -> Self {
        let now = Utc::now().naive_utc();

        Self {
            uuid: EmergencyAccessId(crate::util::get_uuid()),
            grantor_uuid,
            grantee_uuid: None,
            email: Some(email),
            status,
            atype,
            wait_time_days,
            recovery_initiated_at: None,
            created_at: now,
            updated_at: now,
            key_encrypted: None,
            last_notification_at: None,
        }
    }

    pub fn get_type_as_str(&self) -> &'static str {
        if self.atype == EmergencyAccessType::View as i32 {
            "View"
        } else {
            "Takeover"
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.uuid,
            "status": self.status,
            "type": self.atype,
            "waitTimeDays": self.wait_time_days,
            "object": "emergencyAccess",
        })
    }

    pub async fn to_json_grantor_details(&self, conn: &DbConn) -> Value {
        let grantor_user = User::find_by_uuid(&self.grantor_uuid, conn).await.expect("Grantor user not found.");

        json!({
            "id": self.uuid,
            "status": self.status,
            "type": self.atype,
            "waitTimeDays": self.wait_time_days,
            "grantorId": grantor_user.uuid,
            "email": grantor_user.email,
            "name": grantor_user.name,
            "avatarColor": grantor_user.avatar_color,
            "object": "emergencyAccessGrantorDetails",
        })
    }

    pub async fn to_json_grantee_details(&self, conn: &DbConn) -> ApiResult<Option<Value>> {
        let grantee_user = if let Some(grantee_uuid) = &self.grantee_uuid {
            User::try_find_by_uuid(grantee_uuid, conn)
                .await
                .map_err(Error::auth_storage)?
                .ok_or_else(|| Error::new_msg("Grantee user not found.").with_code(500))?
        } else {
            let Some(email) = self.email.as_deref() else {
                return Ok(None);
            };
            if let Some(user) = User::try_find_by_mail(email, conn).await.map_err(Error::auth_storage)? {
                user
            } else {
                // remove outstanding invitations which should not exist
                Self::delete_all_by_grantee_email(email, conn).await.ok();
                return Ok(None);
            }
        };

        Ok(Some(json!({
            "id": self.uuid,
            "status": self.status,
            "type": self.atype,
            "waitTimeDays": self.wait_time_days,
            "granteeId": grantee_user.uuid,
            "email": grantee_user.email,
            "name": grantee_user.name,
            "avatarColor": grantee_user.avatar_color,
            "object": "emergencyAccessGranteeDetails",
        })))
    }

    pub fn deadline_at(&self) -> Result<NaiveDateTime, Error> {
        if !(EMERGENCY_ACCESS_TIMEOUT_RANGE).contains(&self.wait_time_days) {
            err!("Emergency access wait time is out-of-bounds!")
        }

        let initiated_at = self.recovery_initiated_at.map_res("Emergency access initiation date missing!")?;

        TimeDelta::try_days(i64::from(self.wait_time_days))
            .and_then(|w| initiated_at.checked_add_signed(w))
            .map_res("Emergency access deadline is invalid")
    }

    pub fn is_recovery_allowed(&self, now: &NaiveDateTime) -> Result<bool, Error> {
        Ok(self.deadline_at()?.le(now))
    }
}

pub const EMERGENCY_ACCESS_TIMEOUT_RANGE: std::ops::RangeInclusive<i32> = 1..=90;

#[derive(Copy, Clone)]
pub enum EmergencyAccessType {
    View = 0,
    Takeover = 1,
}

impl EmergencyAccessType {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "0" | "View" => Some(Self::View),
            "1" | "Takeover" => Some(Self::Takeover),
            _ => None,
        }
    }
}

pub enum EmergencyAccessStatus {
    Invited = 0,
    Accepted = 1,
    Confirmed = 2,
    RecoveryInitiated = 3,
    RecoveryApproved = 4,
}

// region Database methods

impl EmergencyAccess {
    fn lock_users(&self) -> Vec<UserId> {
        let mut users = vec![self.grantor_uuid.clone()];
        users.extend(self.grantee_uuid.clone());
        users
    }

    pub async fn save(&mut self, conn: &DbConn) -> EmptyResult {
        self.save_inner(conn, false).await
    }

    pub async fn save_rejection(&mut self, conn: &DbConn) -> EmptyResult {
        self.save_inner(conn, true).await
    }

    async fn save_inner(
        &mut self,
        conn: &DbConn,
        #[cfg_attr(not(postgresql), allow(unused_variables))] cancel_timeout: bool,
    ) -> EmptyResult {
        conn.transaction(RevisionScope::Users(self.lock_users()), async || {
            User::try_update_uuid_revision(&self.grantor_uuid, conn).await?;
            self.updated_at = Utc::now().naive_utc();
            #[cfg(postgresql)]
            let cancel = cancel_timeout.then(|| self.uuid.clone());

            let () = db_run! { conn:
                mysql {
                    diesel::insert_into(emergency_access::table)
                        .values(&*self)
                        .on_conflict(diesel::dsl::DuplicatedKeys)
                        .do_update()
                        .set(&*self)
                        .execute(conn)
                        .map_res("Error saving emergency access")
                }
                postgresql, sqlite {
                    diesel::insert_into(emergency_access::table)
                        .values(&*self)
                        .on_conflict(emergency_access::uuid)
                        .do_update()
                        .set(&*self)
                        .execute(conn)
                        .map_res("Error saving emergency access")
                }
            }?;
            #[cfg(postgresql)]
            if let Some(id) = cancel {
                crate::jobs::cancel_timeout_notices(&id, conn).await?;
            }
            Ok(())
        })
        .await
    }

    /// [`Self::save`], and replaces the key.
    pub async fn save_with_key(&mut self, conn: &DbConn) -> EmptyResult {
        conn.transaction(RevisionScope::Users(self.lock_users()), async || {
            self.save(conn).await?;
            self.save_key(conn).await
        })
        .await
    }

    /// Only the key, in a transaction that revises the grantor.
    pub async fn save_key(&mut self, conn: &DbConn) -> EmptyResult {
        self.updated_at = Utc::now().naive_utc();
        conn.run(|conn| {
            diesel::update(
                emergency_access::table.find(&self.uuid).filter(emergency_access::grantor_uuid.eq(&self.grantor_uuid)),
            )
            .set((
                emergency_access::key_encrypted.eq(&self.key_encrypted),
                emergency_access::updated_at.eq(self.updated_at),
            ))
            .execute(conn)
            .map_res("Error saving emergency access key")
        })
        .await
    }

    pub async fn update_access_status_and_save(
        &mut self,
        from_status: i32,
        to_status: i32,
        date: &NaiveDateTime,
        conn: &DbConn,
    ) -> EmptyResult {
        let grantee = self.grantee_uuid.as_ref().expect("Error getting grantee");
        conn.transaction(RevisionScope::Users(self.lock_users()), async || {
            User::try_update_uuid_revision(grantee, conn).await?;
            let count: usize = conn
                .run(|conn| {
                    diesel::update(
                        emergency_access::table
                            .filter(emergency_access::uuid.eq(&self.uuid))
                            .filter(emergency_access::status.eq(from_status)),
                    )
                    .set((emergency_access::status.eq(to_status), emergency_access::updated_at.eq(date)))
                    .execute(conn)
                })
                .await
                .map_res("Error updating emergency access status")?;
            if count != 1 {
                err!("Emergency access status was changed already");
            }
            Ok(())
        })
        .await?;

        self.status = to_status;
        self.updated_at = *date;
        Ok(())
    }

    pub async fn update_last_notification_date_and_save(&mut self, date: &NaiveDateTime, conn: &DbConn) -> EmptyResult {
        self.last_notification_at = Some(date.to_owned());
        date.clone_into(&mut self.updated_at);

        let tries = conn.max_tries(10);
        conn.run(move |conn| {
            crate::util::retry(
                || {
                    diesel::update(emergency_access::table.filter(emergency_access::uuid.eq(&self.uuid)))
                        .set((emergency_access::last_notification_at.eq(date), emergency_access::updated_at.eq(date)))
                        .execute(conn)
                },
                tries,
            )
            .map_res("Error updating emergency access status")
        })
        .await
    }

    pub async fn delete_all_by_user(user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        for ea in Self::find_all_by_grantor_uuid(user_uuid, conn).await {
            ea.delete(conn).await?;
        }
        for ea in Self::find_all_by_grantee_uuid(user_uuid, conn).await {
            ea.delete(conn).await?;
        }
        Ok(())
    }

    pub async fn delete_all_by_grantee_email(grantee_email: &str, conn: &DbConn) -> EmptyResult {
        for ea in Self::find_all_invited_by_grantee_email(grantee_email, conn).await {
            ea.delete(conn).await?;
        }
        Ok(())
    }

    pub async fn delete(self, conn: &DbConn) -> EmptyResult {
        self.delete_inner(conn, false).await
    }

    pub async fn delete_as_grantor(self, conn: &DbConn) -> EmptyResult {
        self.delete_inner(conn, true).await
    }

    async fn delete_inner(
        self,
        conn: &DbConn,
        #[cfg_attr(not(postgresql), allow(unused_variables))] cancel_timeout: bool,
    ) -> EmptyResult {
        conn.transaction(RevisionScope::Users(self.lock_users()), async || {
            User::try_update_uuid_revision(&self.grantor_uuid, conn).await?;
            #[cfg(postgresql)]
            let cancel = cancel_timeout.then(|| self.uuid.clone());

            let () = conn
                .run(move |conn| {
                    diesel::delete(emergency_access::table.filter(emergency_access::uuid.eq(self.uuid)))
                        .execute(conn)
                        .map_res("Error removing user from emergency access")
                })
                .await?;
            #[cfg(postgresql)]
            if let Some(id) = cancel {
                crate::jobs::cancel_timeout_notices(&id, conn).await?;
            }
            Ok(())
        })
        .await
    }

    pub async fn find_by_grantor_uuid_and_grantee_uuid_or_email(
        grantor_uuid: &UserId,
        grantee_uuid: &UserId,
        email: &str,
        conn: &DbConn,
    ) -> Option<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::grantor_uuid.eq(grantor_uuid))
                .filter(emergency_access::grantee_uuid.eq(grantee_uuid).or(emergency_access::email.eq(email)))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub async fn find_all_recoveries_initiated(conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::status.eq(EmergencyAccessStatus::RecoveryInitiated as i32))
                .filter(emergency_access::recovery_initiated_at.is_not_null())
                .load::<Self>(conn)
                .expect("Error loading emergency_access")
        })
        .await
    }

    pub async fn find_by_uuid_and_grantor_uuid(
        uuid: &EmergencyAccessId,
        grantor_uuid: &UserId,
        conn: &DbConn,
    ) -> Option<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::uuid.eq(uuid))
                .filter(emergency_access::grantor_uuid.eq(grantor_uuid))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub async fn find_by_uuid_and_grantee_uuid(
        uuid: &EmergencyAccessId,
        grantee_uuid: &UserId,
        conn: &DbConn,
    ) -> Option<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::uuid.eq(uuid))
                .filter(emergency_access::grantee_uuid.eq(grantee_uuid))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub async fn find_by_uuid_and_grantee_email(
        uuid: &EmergencyAccessId,
        grantee_email: &str,
        conn: &DbConn,
    ) -> Option<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::uuid.eq(uuid))
                .filter(emergency_access::email.eq(grantee_email))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub async fn find_all_by_grantee_uuid(grantee_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::grantee_uuid.eq(grantee_uuid))
                .load::<Self>(conn)
                .expect("Error loading emergency_access")
        })
        .await
    }

    pub async fn find_invited_by_grantee_email(grantee_email: &str, conn: &DbConn) -> Option<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::email.eq(grantee_email))
                .filter(emergency_access::status.eq(EmergencyAccessStatus::Invited as i32))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub async fn find_all_invited_by_grantee_email(grantee_email: &str, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::email.eq(grantee_email))
                .filter(emergency_access::status.eq(EmergencyAccessStatus::Invited as i32))
                .load::<Self>(conn)
                .expect("Error loading emergency_access")
        })
        .await
    }

    pub async fn find_all_by_grantor_uuid(grantor_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::grantor_uuid.eq(grantor_uuid))
                .load::<Self>(conn)
                .expect("Error loading emergency_access")
        })
        .await
    }

    pub async fn find_all_confirmed_by_grantor_uuid(grantor_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        Self::try_find_all_confirmed_by_grantor_uuid(grantor_uuid, conn).await.expect("Error loading emergency_access")
    }

    pub(crate) async fn try_find_all_confirmed_by_grantor_uuid(
        grantor_uuid: &UserId,
        conn: &DbConn,
    ) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| {
            emergency_access::table
                .filter(emergency_access::grantor_uuid.eq(grantor_uuid))
                .filter(emergency_access::status.ge(EmergencyAccessStatus::Confirmed as i32))
                .load::<Self>(conn)
        })
        .await
    }

    pub async fn accept_invite(&mut self, grantee_uuid: &UserId, grantee_email: &str, conn: &DbConn) -> EmptyResult {
        if self.email.as_ref().is_none_or(|e| e != grantee_email) {
            err!("User email does not match invite.");
        }

        if self.status == EmergencyAccessStatus::Accepted as i32 {
            err!("Emergency contact already accepted.");
        }

        self.status = EmergencyAccessStatus::Accepted as i32;
        self.grantee_uuid = Some(grantee_uuid.clone());
        self.email = None;
        self.save(conn).await
    }
}

// endregion

#[derive(
    Clone,
    Debug,
    AsRef,
    Deref,
    DieselNewType,
    Display,
    From,
    FromForm,
    Hash,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    UuidFromParam,
)]
pub struct EmergencyAccessId(String);

#[cfg(all(test, sqlite))]
mod tests {
    use super::*;
    use crate::db::test_db;
    use diesel::connection::SimpleConnection;

    #[test]
    fn emergency_access_writes_roll_back_with_their_revision() {
        test_db::run(async |db| {
            let conn = db.conn();
            let mut grantor = User::new("grantor@example.com", None);
            grantor.save(&conn).await.unwrap();
            let mut grantee = User::new("grantee@example.com", None);
            grantee.save(&conn).await.unwrap();
            let mut access = EmergencyAccess::new(
                grantor.uuid.clone(),
                grantee.email.clone(),
                EmergencyAccessStatus::Accepted as i32,
                EmergencyAccessType::View as i32,
                7,
            );
            access.grantee_uuid = Some(grantee.uuid.clone());
            let access_id = access.uuid.clone();
            let before = async || {
                (
                    User::find_by_uuid(&grantor.uuid, &conn).await.unwrap().updated_at,
                    User::find_by_uuid(&grantee.uuid, &conn).await.unwrap().updated_at,
                )
            };
            let status = async || {
                conn.run(|conn| {
                    emergency_access::table
                        .find(&access_id)
                        .select(emergency_access::status)
                        .first::<i32>(conn)
                        .optional()
                })
                .await
                .unwrap()
            };
            let fault = async || {
                conn.run(|conn| {
                    conn.batch_execute(
                        "CREATE TRIGGER refuse_revision BEFORE UPDATE ON users
                    BEGIN SELECT RAISE(ABORT, 'refused revision'); END",
                    )
                })
                .await
                .unwrap();
            };
            let original = before().await;
            fault().await;
            assert!(access.save(&conn).await.is_err());
            assert_eq!(status().await, None);
            assert_eq!(before().await, original);
            conn.run(|conn| conn.batch_execute("DROP TRIGGER refuse_revision")).await.unwrap();
            access.save(&conn).await.unwrap();
            let stored = before().await;
            assert!(stored.0 > original.0);
            assert_eq!(stored.1, original.1);

            fault().await;
            let accepted = EmergencyAccessStatus::Accepted as i32;
            let confirmed = EmergencyAccessStatus::Confirmed as i32;
            assert!(
                access
                    .update_access_status_and_save(accepted, confirmed, &Utc::now().naive_utc(), &conn)
                    .await
                    .is_err()
            );
            assert_eq!(access.status, accepted);
            assert_eq!(status().await, Some(accepted));
            assert_eq!(before().await, stored);
            assert!(access.delete(&conn).await.is_err());
            assert_eq!(status().await, Some(accepted));
            assert_eq!(before().await, stored);
        });
    }
}
