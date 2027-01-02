use std::path::Path;

use chrono::{NaiveDateTime, TimeDelta, Utc};
use data_encoding::BASE64URL_NOPAD;
use derive_more::{AsRef, Deref, Display, From};
use diesel::prelude::*;
use macros::{IdFromParam, UuidFromParam};
use serde_json::Value;
use serde_repr::Deserialize_repr;
use uuid::Uuid;

use crate::{
    CONFIG,
    api::EmptyResult,
    config::PathType,
    db::{
        DbConn, DbPool, RevisionScope,
        schema::{sends, sends_otp},
    },
    error::MapResult,
    storage::upload::file_error,
    util::{LowerCase, NumberOrString, format_date},
};

use super::{User, UserId};

#[derive(Identifiable, Queryable, Insertable, AsChangeset, Selectable)]
#[diesel(table_name = sends)]
#[diesel(treat_none_as_null = true)]
#[diesel(primary_key(uuid))]
pub struct Send {
    pub uuid: SendId,

    pub user_uuid: UserId,

    pub name: String,
    pub notes: Option<String>,

    pub atype: i32,
    pub auth_type: i32,
    pub data: String,
    pub akey: String,
    pub password_hash: Option<Vec<u8>>,
    password_salt: Option<Vec<u8>>,
    password_iter: Option<i32>,

    pub max_access_count: Option<i32>,
    // Only register_access may change this on an existing row. An owner edit or rotation
    // can hold a model read before a recipient consumed a use.
    #[diesel(skip_update)]
    pub access_count: i32,
    pub emails: Option<String>,

    pub creation_date: NaiveDateTime,
    pub revision_date: NaiveDateTime,
    pub expiration_date: Option<NaiveDateTime>,
    pub deletion_date: NaiveDateTime,

    pub disabled: bool,
    pub hide_email: bool,
}

#[derive(Copy, Clone, Deserialize_repr, PartialEq, Eq, num_derive::FromPrimitive)]
#[repr(u8)]
pub enum SendType {
    Text = 0,
    File = 1,
}

#[derive(Copy, Clone, Deserialize_repr, Eq, PartialEq, num_derive::FromPrimitive)]
#[repr(u8)]
pub enum SendAuthType {
    // Send requires email OTP verification
    Email = 0,
    // Send requires a password
    Password = 1,
    // Send requires no auth
    None = 2,
}

impl Send {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        atype: SendType,
        auth_type: SendAuthType,
        user_uuid: UserId,
        name: String,
        notes: Option<String>,
        data: String,
        akey: String,
        max_access_count: Option<i32>,
        emails: Option<String>,
        expiration_date: Option<NaiveDateTime>,
        deletion_date: NaiveDateTime,
        disabled: bool,
        hide_email: bool,
    ) -> Self {
        let now = Utc::now().naive_utc();

        Self {
            uuid: SendId::from(crate::util::get_uuid()),
            user_uuid,
            name,
            notes,
            atype: atype as i32,
            auth_type: auth_type as i32,
            data,
            akey,
            password_hash: None,
            password_salt: None,
            password_iter: None,

            max_access_count,
            access_count: 0,
            emails: emails.map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()),

            creation_date: now,
            revision_date: now,
            expiration_date,
            deletion_date,

            disabled,
            hide_email,
        }
    }

    pub fn set_password(&mut self, password: Option<&str>) {
        const PASSWORD_ITER: i32 = 100_000;

        if let Some(password) = password {
            self.password_iter = Some(PASSWORD_ITER);
            let salt = crate::crypto::get_random_bytes::<64>().to_vec();
            let hash = crate::crypto::hash_password(password.as_bytes(), &salt, PASSWORD_ITER as u32);
            self.password_salt = Some(salt);
            self.password_hash = Some(hash);
        } else {
            self.password_iter = None;
            self.password_salt = None;
            self.password_hash = None;
        }
    }

    pub fn check_password(&self, password: &str) -> bool {
        match (&self.password_hash, &self.password_salt, self.password_iter) {
            (Some(hash), Some(salt), Some(iter)) => {
                crate::crypto::verify_password_hash(password.as_bytes(), salt, hash, iter.cast_unsigned())
            }
            _ => false,
        }
    }

    pub async fn creator_identifier(&self, conn: &DbConn) -> Option<String> {
        if !self.hide_email
            && let Some(user) = User::find_by_uuid(&self.user_uuid, conn).await
        {
            Some(user.email)
        } else {
            None
        }
    }

    fn access_id(&self) -> String {
        BASE64URL_NOPAD.encode(Uuid::parse_str(&self.uuid).unwrap_or_default().as_bytes())
    }

    pub fn to_json(&self) -> Value {
        let mut data = serde_json::from_str::<LowerCase<Value>>(&self.data).map_or_default(|d| d.data);

        // Mobile clients expect size to be a string instead of a number
        if let Some(size) = data.get("size").and_then(Value::as_i64) {
            data["size"] = Value::String(size.to_string());
        }

        json!({
            "id": self.uuid,
            "accessId": self.access_id(),
            "type": self.atype,

            "name": self.name,
            "notes": self.notes,
            "text": (self.atype == SendType::Text as i32).then_some(&data),
            "file": (self.atype == SendType::File as i32).then_some(&data),

            "key": self.akey,
            "maxAccessCount": self.max_access_count,
            "accessCount": self.access_count,
            "password": self.password_hash.as_deref().map(|h| BASE64URL_NOPAD.encode(h)),
            "authType": self.auth_type,
            "disabled": self.disabled,
            "hideEmail": self.hide_email,
            "emails": self.emails,

            "revisionDate": format_date(&self.revision_date),
            "expirationDate": self.expiration_date.as_ref().map(format_date),
            "deletionDate": format_date(&self.deletion_date),
            "object": "send",
        })
    }

    pub async fn to_json_access(&self, conn: &DbConn) -> Value {
        let mut data = serde_json::from_str::<LowerCase<Value>>(&self.data).map_or_default(|d| d.data);

        // Mobile clients expect size to be a string instead of a number
        if let Some(size) = data.get("size").and_then(Value::as_i64) {
            data["size"] = Value::String(size.to_string());
        }

        json!({
            "id": self.access_id(),
            "type": self.atype,

            "name": self.name,
            "text": (self.atype == SendType::Text as i32).then_some(&data),
            "file": (self.atype == SendType::File as i32).then_some(&data),

            "expirationDate": self.expiration_date.as_ref().map(format_date),
            "creatorIdentifier": self.creator_identifier(conn).await,
            "object": "send-access",
        })
    }
}

impl Send {
    pub async fn save(&mut self, conn: &DbConn) -> EmptyResult {
        self.revision_date = Utc::now().naive_utc();
        let send = &*self;
        #[cfg(postgresql)]
        if conn.is_postgresql().await {
            return db_run! { conn:
                postgresql {
                    let write = diesel::insert_into(sends::table)
                        .values(send)
                        .on_conflict(sends::uuid)
                        .do_update()
                        .set(send);
                    User::write_with_revision(write, &send.user_uuid, conn).map_res("Error saving send")
                }
                mysql, sqlite { let _ = conn; unreachable!() }
            };
        }

        conn.transaction(RevisionScope::user(&send.user_uuid), async || {
            User::try_update_uuid_revision(&send.user_uuid, conn).await?;
            let saved: EmptyResult = db_run! { conn:
                mysql {
                    diesel::insert_into(sends::table)
                        .values(send)
                        .on_conflict(diesel::dsl::DuplicatedKeys)
                        .do_update()
                        .set(send)
                        .execute(conn)
                        .map_res("Error saving send")
                }
                sqlite {
                    diesel::insert_into(sends::table)
                        .values(send)
                        .on_conflict(sends::uuid)
                        .do_update()
                        .set(send)
                        .execute(conn)
                        .map_res("Error saving send")
                }
                postgresql { let _ = conn; unreachable!() }
            };
            saved
        })
        .await
    }

    /// Registers an access, incrementing `access_count` only while below `max_access_count`.
    /// Returns false when the limit was already reached. The check and the increment are a single
    /// statement, otherwise concurrent accesses can both pass the check and exceed the limit.
    pub async fn register_access(&mut self, conn: &DbConn) -> Result<bool, crate::Error> {
        let revision_date = Utc::now().naive_utc();
        let uuid = &self.uuid;
        let owner = &self.user_uuid;
        let write = || {
            diesel::update(sends::table)
                .filter(sends::uuid.eq(uuid))
                .filter(sends::disabled.eq(false))
                .filter(sends::deletion_date.gt(revision_date))
                .filter(sends::expiration_date.is_null().or(sends::expiration_date.gt(revision_date)))
                .filter(
                    sends::max_access_count.is_null().or(sends::access_count.nullable().lt(sends::max_access_count)),
                )
                .set((sends::access_count.eq(sends::access_count + 1), sends::revision_date.eq(revision_date)))
        };
        #[cfg(postgresql)]
        let pg_write = if conn.is_postgresql().await {
            let rows: usize = db_run! { conn:
                postgresql { User::write_with_revision(write(), owner, conn) }
                mysql, sqlite { let _ = conn; unreachable!() }
            }
            .map_res("Error registering Send access")?;
            Some(rows != 0)
        } else {
            None
        };
        #[cfg(not(postgresql))]
        let pg_write = None;
        let updated = if let Some(changed) = pg_write {
            changed
        } else {
            conn.transaction(RevisionScope::user(owner), async || {
                let rows: usize =
                    conn.run(move |conn| write().execute(conn)).await.map_res("Error registering Send access")?;
                if rows != 0 {
                    User::try_update_uuid_revision(owner, conn).await?;
                }
                Ok(rows != 0)
            })
            .await?
        };

        if updated {
            self.access_count += 1;
            self.revision_date = revision_date;
        }
        Ok(updated)
    }

    /// Whether the Send is currently within its validity window: not disabled, not past its
    /// expiration date, and not past its deletion date. Does not consider `max_access_count`
    /// (counted on each access) or the password.
    pub fn is_accessible(&self) -> bool {
        let now = Utc::now().naive_utc();
        if self.disabled {
            return false;
        }
        if let Some(expiration) = self.expiration_date
            && now >= expiration
        {
            return false;
        }
        now < self.deletion_date
    }

    pub(crate) async fn delete_rows(&self, conn: &DbConn) -> EmptyResult {
        let () = conn
            .transaction(RevisionScope::user(&self.user_uuid), async || {
                User::try_update_uuid_revision(&self.user_uuid, conn).await?;
                SendOTP::delete_all_by_send(&self.uuid, conn).await?;

                conn.run(move |conn| {
                    diesel::delete(sends::table.filter(sends::uuid.eq(&self.uuid)))
                        .execute(conn)
                        .map_res("Error deleting send")
                })
                .await
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn delete_file(&self) -> EmptyResult {
        if self.atype == SendType::File as i32 {
            let operator = CONFIG.opendal_operator_for_path_type(&PathType::Sends)?;
            operator.delete_with(&format!("{}/", self.uuid)).recursive(true).await.map_err(file_error)?;
        }
        Ok(())
    }

    pub async fn delete(&self, conn: &DbConn) -> EmptyResult {
        self.delete_rows(conn).await?;
        self.delete_file().await
    }

    pub(crate) async fn delete_if_due(
        &self,
        cutoff: NaiveDateTime,
        conn: &DbConn,
    ) -> Result<Option<Self>, crate::Error> {
        conn.transaction(RevisionScope::user(&self.user_uuid), async || {
            let Some(current) = Self::lock(&self.uuid, conn).await? else {
                return Ok(None);
            };
            if current.deletion_date >= cutoff {
                return Ok(None);
            }
            current.delete_rows(conn).await?;
            Ok(Some(current))
        })
        .await
    }

    pub async fn delete_all_by_user(user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        for send in Self::find_by_user(user_uuid, conn).await {
            send.delete(conn).await?;
        }
        Ok(())
    }

    pub async fn find_by_uuid(uuid: &SendId, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_uuid(uuid, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_uuid(uuid: &SendId, conn: &DbConn) -> QueryResult<Option<Self>> {
        conn.run(move |conn| sends::table.filter(sends::uuid.eq(uuid)).first::<Self>(conn).optional()).await
    }

    pub(crate) async fn lock(uuid: &SendId, conn: &DbConn) -> Result<Option<Self>, crate::Error> {
        assert!(conn.in_transaction());
        db_run! { conn:
            mysql, postgresql { sends::table.find(uuid).for_update().first::<Self>(conn).optional() }
            sqlite { sends::table.find(uuid).first::<Self>(conn).optional() }
        }
        .map_res("Error locking Send")
    }

    pub async fn find_by_uuid_and_user(uuid: &SendId, user_uuid: &UserId, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_uuid_and_user(uuid, user_uuid, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_uuid_and_user(
        uuid: &SendId,
        user_uuid: &UserId,
        conn: &DbConn,
    ) -> QueryResult<Option<Self>> {
        conn.run(move |conn| {
            sends::table
                .filter(sends::uuid.eq(uuid))
                .filter(sends::user_uuid.eq(user_uuid))
                .first::<Self>(conn)
                .optional()
        })
        .await
    }

    /// Whether the upload of `file` to this Send can be acknowledged, as of a transaction that started after it was stored.
    /// It is then committed together with the revision of the owner.
    pub(crate) async fn confirm_upload(&self, file: &SendFileId, conn: &DbConn) -> Result<bool, crate::Error> {
        #[derive(serde::Deserialize)]
        struct FileData {
            id: SendFileId,
        }

        conn.transaction(RevisionScope::user(&self.user_uuid), async || {
            let Some(current) = Self::lock(&self.uuid, conn).await? else {
                return Ok(false);
            };
            if &serde_json::from_str::<FileData>(&current.data)?.id != file {
                return Ok(false);
            }
            User::try_update_uuid_revision(&current.user_uuid, conn).await?;
            Ok(true)
        })
        .await
    }

    pub async fn find_by_user(user_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        Self::try_find_by_user(user_uuid, conn).await.expect("Error loading sends")
    }

    pub(crate) async fn try_find_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| sends::table.filter(sends::user_uuid.eq(user_uuid)).load::<Self>(conn)).await
    }

    pub async fn size_by_user(user_uuid: &UserId, conn: &DbConn) -> Option<i64> {
        Self::try_size_by_user(user_uuid, conn).await.expect("Error loading sends")
    }

    pub(crate) async fn try_size_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Option<i64>> {
        #[derive(serde::Deserialize)]
        struct FileData {
            size: NumberOrString,
        }

        let sends = Self::try_find_by_user(user_uuid, conn).await?;
        let mut total = Some(0i64);
        for send in sends {
            if send.atype == SendType::File as i32
                && let Ok(size) =
                    serde_json::from_str::<FileData>(&send.data).map_err(Into::into).and_then(|d| d.size.into_i64())
            {
                total = total.and_then(|total| total.checked_add(size));
            }
        }

        Ok(total)
    }

    pub async fn find_by_past_deletion_date(conn: &DbConn) -> Vec<Self> {
        let now = crate::jobs::now().naive_utc();
        conn.run(move |conn| {
            sends::table.filter(sends::deletion_date.lt(now)).load::<Self>(conn).expect("Error loading sends")
        })
        .await
    }
}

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
pub struct SendId(String);

impl AsRef<Path> for SendId {
    #[inline]
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

#[derive(
    Clone, Debug, AsRef, Deref, Display, From, FromForm, Hash, PartialEq, Eq, Serialize, Deserialize, IdFromParam,
)]
pub struct SendFileId(String);

impl AsRef<Path> for SendFileId {
    #[inline]
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

#[derive(Identifiable, Queryable, Insertable, AsChangeset, Selectable)]
#[diesel(table_name = sends_otp)]
#[diesel(treat_none_as_null = true)]
#[diesel(primary_key(send_uuid, email))]
pub struct SendOTP {
    pub send_uuid: SendId,
    pub email: String,

    pub code: String,

    pub creation_date: NaiveDateTime,
    pub revision_date: NaiveDateTime,
    pub expiration_date: NaiveDateTime,
}

impl SendOTP {
    pub fn new(send_id: SendId, email: &str, code: String) -> Self {
        let now = Utc::now().naive_utc();

        Self {
            send_uuid: send_id,
            email: email.to_lowercase(),
            code,
            creation_date: now,
            revision_date: now,
            expiration_date: now + TimeDelta::try_minutes(5).unwrap(),
        }
    }

    pub async fn save(&self, conn: &DbConn) -> EmptyResult {
        db_run! { conn:
            mysql {
                diesel::insert_into(sends_otp::table)
                    .values(&*self)
                    .on_conflict(diesel::dsl::DuplicatedKeys)
                    .do_update()
                    .set((
                        sends_otp::code.eq(&self.code),
                        sends_otp::expiration_date.eq(self.expiration_date),
                        sends_otp::revision_date.eq(Utc::now().naive_utc()),
                    ))
                    .execute(conn)
                    .map_res("Error saving send_otp")
            }
            postgresql, sqlite {
                diesel::insert_into(sends_otp::table)
                    .values(&*self)
                    .on_conflict((sends_otp::send_uuid, sends_otp::email))
                    .do_update()
                    .set((
                        sends_otp::code.eq(&self.code),
                        sends_otp::expiration_date.eq(self.expiration_date),
                        sends_otp::revision_date.eq(Utc::now().naive_utc()),
                    ))
                    .execute(conn)
                    .map_res("Error saving send_otp")
            }
        }
    }

    pub async fn delete(&self, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            let deleted: usize = diesel::delete(
                sends_otp::table
                    .filter(sends_otp::send_uuid.eq(&self.send_uuid))
                    .filter(sends_otp::email.eq(&self.email))
                    .filter(sends_otp::code.eq(&self.code)),
            )
            .execute(conn)
            .map_res("Error deleting send_otp")?;
            // Another request with the same code got here first
            if deleted == 0 {
                err!("Send OTP already used")
            }
            Ok(())
        })
        .await
    }

    pub async fn delete_all_by_send(send_uuid: &SendId, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(sends_otp::table.filter(sends_otp::send_uuid.eq(send_uuid)))
                .execute(conn)
                .map_res("Error deleting send_otp by send")
        })
        .await
    }

    pub(crate) async fn find_with_send(
        uuid: &SendId,
        email: Option<&String>,
        conn: &DbConn,
    ) -> QueryResult<Option<(Send, Option<Self>)>> {
        if let Some(mail) = email.map(|e| e.to_lowercase()) {
            conn.run(move |conn| {
                sends::table
                    .left_join(sends_otp::table.on(sends::uuid.eq(sends_otp::send_uuid).and(sends_otp::email.eq(mail))))
                    .select(<(Send, Option<Self>)>::as_select())
                    .filter(sends::uuid.eq(uuid))
                    .first::<(Send, Option<Self>)>(conn)
                    .optional()
            })
            .await
        } else {
            Ok(Send::try_find_by_uuid(uuid, conn).await?.map(|s| (s, None)))
        }
    }

    pub async fn delete_expired(pool: DbPool) -> EmptyResult {
        debug!("Purging expired sends_otp");
        if let Ok(conn) = pool.get().await {
            conn.leased(async || {
                conn.run(move |conn| {
                    diesel::delete(
                        sends_otp::table.filter(sends_otp::expiration_date.lt(crate::jobs::now().naive_utc())),
                    )
                    .execute(conn)
                    .map_res("Error deleting expired Sends OTP")
                })
                .await
            })
            .await
        } else {
            err!("Failed to get DB connection while purging expired sends_otp")
        }
    }
}

#[cfg(all(test, sqlite))]
mod tests {
    use super::*;
    use crate::db::test_db;
    use diesel::connection::SimpleConnection;

    #[test]
    fn stale_send_models_cannot_lose_counts_or_consume_invalid_sends() {
        test_db::run(async |db| {
            let conn = db.conn();
            let mut user = User::new("counter@example.com", None);
            user.save(&conn).await.unwrap();
            let mut send = Send::new(
                SendType::Text,
                SendAuthType::None,
                user.uuid,
                "name".into(),
                None,
                "{}".into(),
                "key".into(),
                None,
                None,
                None,
                Utc::now().naive_utc() + TimeDelta::days(1),
                false,
                false,
            );
            send.save(&conn).await.unwrap();
            let mut stale = Send::find_by_uuid(&send.uuid, &conn).await.unwrap();
            assert!(send.register_access(&conn).await.unwrap());
            assert!(stale.register_access(&conn).await.unwrap());
            // stale still holds count 1 while the database has count 2.
            stale.name = "edited".into();
            stale.save(&conn).await.unwrap();
            assert_eq!(Send::find_by_uuid(&send.uuid, &conn).await.unwrap().access_count, 2);
            for constraint in ["disabled", "expired", "deleted", "maximum"] {
                let mut current = Send::find_by_uuid(&send.uuid, &conn).await.unwrap();
                current.disabled = constraint == "disabled";
                current.expiration_date =
                    (constraint == "expired").then(|| Utc::now().naive_utc() - TimeDelta::seconds(1));
                current.deletion_date = Utc::now().naive_utc()
                    + if constraint == "deleted" {
                        -TimeDelta::days(1)
                    } else {
                        TimeDelta::days(1)
                    };
                current.max_access_count = (constraint == "maximum").then_some(2);
                current.save(&conn).await.unwrap();
                assert!(!stale.register_access(&conn).await.unwrap(), "{constraint}");
                assert_eq!(Send::find_by_uuid(&send.uuid, &conn).await.unwrap().access_count, 2);
            }
        });
    }

    #[test]
    fn deleting_send_removes_send_otp_rows() {
        test_db::run(async |db| {
            let conn = db.conn();
            // Bundled libsqlite3-sys compiles with SQLITE_DEFAULT_FOREIGN_KEYS=1, while system
            // SQLite (`sqlite_system`) defaults to OFF; test without relying on ON DELETE CASCADE.
            conn.run(|c| c.batch_execute("PRAGMA foreign_keys = OFF")).await.unwrap();

            let mut user = User::new("send-otp@example.com", None);
            user.save(&conn).await.unwrap();

            let mut send = Send::new(
                SendType::Text,
                SendAuthType::Email,
                user.uuid.clone(),
                "2.name".into(),
                None,
                r#"{"text":"2.text"}"#.into(),
                "2.key".into(),
                None,
                Some("recipient@example.com".into()),
                None,
                Utc::now().naive_utc() + TimeDelta::days(1),
                false,
                false,
            );
            send.save(&conn).await.unwrap();

            let otp = SendOTP::new(send.uuid.clone(), "recipient@example.com", "123456".into());
            otp.save(&conn).await.unwrap();

            send.delete(&conn).await.unwrap();

            let send_uuid = send.uuid.clone();
            let remaining = conn
                .run(move |conn| {
                    sends_otp::table.filter(sends_otp::send_uuid.eq(&send_uuid)).count().first::<i64>(conn).unwrap()
                })
                .await;
            assert_eq!(remaining, 0);
        });
    }
}
