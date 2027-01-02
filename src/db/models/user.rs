use chrono::{NaiveDateTime, TimeDelta, Utc};
use derive_more::{AsRef, Deref, Display, From};
use diesel::prelude::*;
use rocket::http::Status;
use serde_json::Value;
use std::cmp;

use crate::{
    CONFIG,
    api::{ApiResult, EmptyResult},
    auth::DEFAULT_ACCESS_VALIDITY,
    crypto,
    db::{
        DbConn, RevisionScope,
        models::DeviceId,
        schema::{invitations, sso_users, twofactor_incomplete, users},
    },
    error::{Error, MapResult},
    sso::OIDCIdentifier,
    util::{format_date, get_uuid, retry},
};
use macros::UuidFromParam;

use super::{
    Archive, AuthRequest, Cipher, Collection, Device, EmergencyAccess, Favorite, Folder, Membership, MembershipType,
    TwoFactor, TwoFactorIncomplete, UserSignatureKeyPair, WebauthnCredential,
};

// Compare at the column, under the UPDATE's row lock. Truncate the old value before adding
// a millisecond so legacy fractional timestamps also advance on the wire.
#[cfg(postgresql)]
macro_rules! postgresql_revision_at {
    ($now:expr) => {
        diesel::dsl::sql::<diesel::sql_types::Timestamp>(
            "GREATEST(date_trunc('milliseconds', users.updated_at) + INTERVAL '1 millisecond', ",
        )
        .bind::<diesel::sql_types::Timestamp, _>($now)
        .sql(")")
    };
}

#[cfg(mysql)]
macro_rules! mysql_revision_at {
    ($now:expr) => {
        diesel::dsl::sql::<diesel::sql_types::Timestamp>(
            "GREATEST(TIMESTAMPADD(MICROSECOND, 1000 - MOD(MICROSECOND(users.updated_at), 1000), users.updated_at), ",
        )
        .bind::<diesel::sql_types::Timestamp, _>($now)
        .sql(")")
    };
}

#[cfg(sqlite)]
macro_rules! sqlite_revision_at {
    ($now:expr) => {
        diesel::dsl::sql::<diesel::sql_types::Timestamp>(
            "max(strftime('%Y-%m-%d %H:%M:%f', substr(users.updated_at, 1, 23), '+0.001 seconds'), \
             strftime('%Y-%m-%d %H:%M:%f', substr(",
        )
        .bind::<diesel::sql_types::Timestamp, _>($now)
        .sql(", 1, 23)))")
    };
}

/// Let PostgreSQL commit a single model statement and its owner's revision in one round trip.
#[cfg(postgresql)]
#[derive(diesel::query_builder::QueryId)]
struct WriteWithRevision<Q> {
    write: Q,
    owner: UserId,
    now: NaiveDateTime,
    capture: bool,
}

#[cfg(postgresql)]
impl<Q: diesel::query_builder::QueryFragment<diesel::pg::Pg>> diesel::query_builder::QueryFragment<diesel::pg::Pg>
    for WriteWithRevision<Q>
{
    fn walk_ast<'b>(&'b self, mut out: diesel::query_builder::AstPass<'_, 'b, diesel::pg::Pg>) -> QueryResult<()> {
        use diesel::sql_types::{Text, Timestamp};
        if self.capture {
            out.unsafe_to_cache_prepared();
            out.push_sql("WITH previous AS MATERIALIZED (SELECT uuid, updated_at FROM users WHERE uuid = ");
            out.push_bind_param::<Text, _>(&self.owner)?;
            out.push_sql(" FOR NO KEY UPDATE), changed AS (");
        } else {
            out.push_sql("WITH changed AS (");
        }
        self.write.walk_ast(out.reborrow())?;
        out.push_sql(" RETURNING 1) UPDATE users SET updated_at = GREATEST(");
        out.push_bind_param::<Timestamp, _>(&self.now)?;
        out.push_sql(", date_trunc('milliseconds', users.updated_at) + INTERVAL '1 millisecond')");
        if self.capture {
            out.push_sql(" FROM previous WHERE users.uuid = previous.uuid AND EXISTS (SELECT 1 FROM changed) RETURNING users.uuid, previous.updated_at, users.updated_at");
        } else {
            out.push_sql(" WHERE uuid = ");
            out.push_bind_param::<Text, _>(&self.owner)?;
            out.push_sql(" AND EXISTS (SELECT 1 FROM changed)");
        }
        Ok(())
    }
}

#[cfg(postgresql)]
impl<Q> RunQueryDsl<PgConnection> for WriteWithRevision<Q> {}

#[cfg(postgresql)]
impl<Q> diesel::query_builder::Query for WriteWithRevision<Q> {
    type SqlType = (diesel::sql_types::Text, diesel::sql_types::Timestamp, diesel::sql_types::Timestamp);
}

#[derive(Identifiable, Queryable, Insertable, AsChangeset, Selectable)]
#[diesel(table_name = users)]
#[diesel(treat_none_as_null = true)]
#[diesel(primary_key(uuid))]
pub struct User {
    pub uuid: UserId,
    pub enabled: bool,
    pub created_at: NaiveDateTime,
    #[diesel(skip_update)]
    pub updated_at: NaiveDateTime,
    pub verified_at: Option<NaiveDateTime>,
    pub last_verifying_at: Option<NaiveDateTime>,
    pub login_verify_count: i32,

    pub email: String,
    pub email_new: Option<String>,
    pub email_new_token: Option<String>,
    pub name: String,

    pub password_hash: Vec<u8>,
    pub salt: Vec<u8>,
    pub password_iterations: i32,
    pub password_hint: Option<String>,

    pub akey: String,
    pub private_key: Option<String>,
    pub public_key: Option<String>,

    #[diesel(column_name = "totp_secret")] // Note, this is only added to the UserDb structs, not to User
    _totp_secret: Option<String>,
    pub totp_recover: Option<String>,

    pub security_stamp: String,
    pub stamp_exception: Option<String>,

    pub equivalent_domains: String,
    pub excluded_globals: String,

    pub client_kdf_type: i32,
    pub client_kdf_iter: i32,
    pub client_kdf_memory: Option<i32>,
    pub client_kdf_parallelism: Option<i32>,

    pub api_key: Option<String>,

    pub avatar_color: Option<String>,

    pub external_id: Option<String>, // Todo: Needs to be removed in the future, this is not used anymore.

    pub key_id: Option<KeyId>,

    // The v2 state: all set, with a `user_signature_key_pairs` row, or none, see `User::is_v2`
    pub signed_public_key: Option<String>,
    pub security_state: Option<String>,
    pub security_version: Option<i32>,
    /// JSON `{"wrappedUserKey1", "wrappedUserKey2"}` for sessions that still hold the v1 user key. Opaque to us.
    pub v2_upgrade_token: Option<String>,
}

/// What a key rotation compares after it locked the account, see [`User::lock_for_rotation`].
#[derive(Queryable, Selectable)]
#[diesel(table_name = users)]
pub struct LockedAccount {
    pub updated_at: NaiveDateTime,
    pub akey: String,
    pub private_key: Option<String>,
    pub public_key: Option<String>,
    pub key_id: Option<KeyId>,
    pub signed_public_key: Option<String>,
    pub security_state: Option<String>,
    pub security_version: Option<i32>,
    pub v2_upgrade_token: Option<String>,
}

#[derive(Identifiable, Queryable, Insertable)]
#[diesel(table_name = invitations)]
#[diesel(primary_key(email))]
pub struct Invitation {
    pub email: String,
}

#[derive(Identifiable, Queryable, Insertable, Selectable)]
#[diesel(table_name = sso_users)]
#[diesel(primary_key(user_uuid))]
pub struct SsoUser {
    pub user_uuid: UserId,
    pub identifier: OIDCIdentifier,
}

pub enum UserKdfType {
    Pbkdf2 = 0,
    Argon2id = 1,
}

enum UserStatus {
    Enabled = 0,
    Invited = 1,
    _Disabled = 2,
}

/// A previous security stamp that is still accepted, until `expire`.
#[derive(Serialize, Deserialize)]
pub struct UserStampException {
    /// The routes the stamp is still accepted on, or `None` for any route.
    pub routes: Option<Vec<String>>,
    pub security_stamp: String,
    pub expire: i64,
}

impl UserStampException {
    pub fn is_expired(&self) -> bool {
        Utc::now().timestamp() > self.expire
    }

    /// Whether this exception lets a token carrying `security_stamp` through on `route`.
    pub fn allows(&self, security_stamp: &str, route: &str) -> bool {
        !self.is_expired()
            && self.security_stamp == security_stamp
            && self.routes.as_ref().is_none_or(|routes| routes.iter().any(|r| r == route))
    }
}

/// Local methods
impl User {
    pub const CLIENT_KDF_TYPE_DEFAULT: i32 = UserKdfType::Pbkdf2 as i32;

    pub fn new(email: &str, name: Option<String>) -> Self {
        let now = Utc::now().naive_utc();
        let email = email.to_lowercase();

        Self {
            uuid: UserId(get_uuid()),
            enabled: true,
            created_at: now,
            updated_at: now,
            verified_at: None,
            last_verifying_at: None,
            login_verify_count: 0,
            name: name.unwrap_or_else(|| email.clone()),
            email,
            akey: String::new(),
            email_new: None,
            email_new_token: None,

            password_hash: Vec::new(),
            salt: crypto::get_random_bytes::<64>().to_vec(),
            password_iterations: CONFIG.password_iterations(),

            security_stamp: get_uuid(),
            stamp_exception: None,

            password_hint: None,
            private_key: None,
            public_key: None,

            _totp_secret: None,
            totp_recover: None,

            equivalent_domains: "[]".to_owned(),
            excluded_globals: "[]".to_owned(),

            client_kdf_type: Self::CLIENT_KDF_TYPE_DEFAULT,
            client_kdf_iter: CONFIG.client_kdf_iter(),
            client_kdf_memory: None,
            client_kdf_parallelism: None,

            api_key: None,

            avatar_color: None,

            external_id: None, // Todo: Needs to be removed in the future, this is not used anymore.

            key_id: None,

            signed_public_key: None,
            security_state: None,
            security_version: None,
            v2_upgrade_token: None,
        }
    }

    pub fn is_v2(&self) -> bool {
        self.signed_public_key.is_some() && self.security_state.is_some() && self.security_version.is_some()
    }

    /// Upstream's `HasV2Encryption`: a private key wrapped as `CoseEncrypt0B64` (type 7) and security version 2.
    /// Upstream only uses it to decide which accounts need a v2-capable client.
    ///
    /// Ref: <https://github.com/bitwarden/server/blob/8da186ad73f80d37157fe6fd42323e4284e83ec1/src/Core/Entities/User.cs#L245-L278>
    pub fn has_v2_encryption(&self) -> bool {
        self.security_version == Some(2)
            && self
                .private_key
                .as_deref()
                .and_then(|private_key| private_key.split_once('.'))
                .is_some_and(|(enc_type, _)| enc_type.parse::<u8>() == Ok(7))
    }

    pub fn check_valid_password(&self, password: &str) -> bool {
        crypto::verify_password_hash(
            password.as_bytes(),
            &self.salt,
            &self.password_hash,
            self.password_iterations.cast_unsigned(),
        )
    }

    /// Upstream's `GetMasterPasswordSalt`: there is no separate salt, so the normalized email
    pub fn master_password_salt(&self) -> String {
        self.email.trim().to_lowercase()
    }

    pub fn check_valid_recovery_code(&self, recovery_code: &str) -> bool {
        self.totp_recover.as_ref().is_some_and(|c| crypto::ct_eq(recovery_code, c.to_lowercase()))
    }

    pub fn check_valid_api_key(&self, key: &str) -> bool {
        self.api_key.as_ref().is_some_and(|k| crypto::ct_eq(key, k))
    }

    /// Set the password hash generated
    /// And resets the security_stamp. Based upon the allow_next_route the security_stamp will be different.
    ///
    /// # Arguments
    ///
    /// * `password` - A str which contains a hashed version of the users master password.
    /// * `new_key` - A String  which contains the new aKey value of the users master password.
    /// * `allow_next_route` - A Option<Vec<String>> with the function names of the next allowed (rocket) routes.
    ///   These routes are able to use the previous stamp id for the next 2 minutes.
    ///   After these 2 minutes this stamp will expire.
    ///
    pub async fn set_password(
        &mut self,
        password: &str,
        new_key: Option<String>,
        reset_security_stamp: bool,
        allow_next_route: Option<Vec<String>>,
        conn: &DbConn,
    ) -> EmptyResult {
        self.password_iterations = cmp::max(self.password_iterations, CONFIG.password_iterations());
        self.password_hash =
            crypto::hash_password(password.as_bytes(), &self.salt, self.password_iterations.cast_unsigned());

        if let Some(route) = allow_next_route {
            self.set_stamp_exception(route);
        }

        if let Some(new_key) = new_key {
            self.akey = new_key;
        }

        if reset_security_stamp {
            self.reset_security_stamp(conn).await?;
        }
        Ok(())
    }

    pub async fn reset_security_stamp(&mut self, conn: &DbConn) -> EmptyResult {
        self.security_stamp = get_uuid();
        // Keeps the unexpired route exceptions, set for the stamp being replaced, and drops a rotation's grace
        let mut exceptions = self.stamp_exceptions();
        exceptions.retain(|e| e.routes.is_some() && !e.is_expired());
        self.set_stamp_exceptions(&exceptions);
        Device::rotate_refresh_tokens_by_user(&self.uuid, conn).await?;
        Ok(())
    }

    /// Resets the stamp but lets issued access tokens run out, as upstream only checks it on refresh.
    pub async fn reset_security_stamp_after_key_rotation(&mut self, conn: &DbConn) -> EmptyResult {
        let previous_stamp = self.security_stamp.clone();
        let mut grace: Vec<UserStampException> =
            self.stamp_exceptions().into_iter().filter(|e| e.routes.is_none() && !e.is_expired()).collect();

        self.reset_security_stamp(conn).await?;

        grace.push(UserStampException {
            routes: None,
            security_stamp: previous_stamp,
            expire: (Utc::now() + DEFAULT_ACCESS_VALIDITY).timestamp(),
        });
        let mut exceptions = self.stamp_exceptions();
        exceptions.extend(grace);
        self.set_stamp_exceptions(&exceptions);
        Ok(())
    }

    /// Set the stamp_exception to only allow a subsequent request matching a specific route using the current security-stamp.
    ///
    /// # Arguments
    /// * `route_exception` - A Vec<String> with the function names of the next allowed (rocket) routes.
    ///   These routes are able to use the previous stamp id for the next 2 minutes.
    ///   After these 2 minutes this stamp will expire.
    ///
    pub fn set_stamp_exception(&mut self, route_exception: Vec<String>) {
        self.set_stamp_exceptions(&[UserStampException {
            routes: Some(route_exception),
            security_stamp: self.security_stamp.clone(),
            expire: (Utc::now() + TimeDelta::try_minutes(2).unwrap()).timestamp(),
        }]);
    }

    /// The previous security stamps that are still accepted, expired ones included.
    pub fn stamp_exceptions(&self) -> Vec<UserStampException> {
        let Some(stored) = self.stamp_exception.as_deref() else {
            return Vec::new();
        };
        // Before key rotations kept sessions alive, only a single route exception was stored.
        serde_json::from_str::<Vec<UserStampException>>(stored)
            .or_else(|_| serde_json::from_str::<UserStampException>(stored).map(|e| vec![e]))
            .unwrap_or_default()
    }

    fn set_stamp_exceptions(&mut self, exceptions: &[UserStampException]) {
        self.stamp_exception = if exceptions.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&exceptions).unwrap_or_default())
        };
    }

    pub fn display_name(&self) -> &str {
        // default to email if name is empty
        if self.name.is_empty() {
            &self.email
        } else {
            &self.name
        }
    }
}

/// Database methods
impl User {
    pub fn verified(&self) -> bool {
        !CONFIG.mail_enabled() || self.verified_at.is_some()
    }

    async fn v2_signature_key_pair(&self, conn: &DbConn) -> Option<UserSignatureKeyPair> {
        if !self.is_v2() {
            return None;
        }
        UserSignatureKeyPair::find_by_user(&self.uuid, conn).await
    }

    /// The `accountKeys` object (upstream's `PrivateKeysResponseModel`), null without a key pair
    pub async fn account_keys_json(&self, conn: &DbConn) -> Value {
        let key_pair = if self.private_key.is_some() {
            self.v2_signature_key_pair(conn).await
        } else {
            None
        };
        self.account_keys_with(key_pair)
    }

    pub(crate) async fn try_account_keys_json(&self, conn: &DbConn) -> QueryResult<Value> {
        let key_pair = if self.private_key.is_some() && self.is_v2() {
            UserSignatureKeyPair::try_find_by_user(&self.uuid, conn).await?
        } else {
            None
        };
        Ok(self.account_keys_with(key_pair))
    }

    fn account_keys_with(&self, key_pair: Option<UserSignatureKeyPair>) -> Value {
        if self.private_key.is_some() {
            let (signed_public_key, signature_key_pair, security_state) = match key_pair {
                Some(key_pair) => (
                    json!(self.signed_public_key),
                    key_pair.to_json(),
                    json!({
                        "securityState": self.security_state,
                        "securityVersion": self.security_version,
                    }),
                ),
                None => (Value::Null, Value::Null, Value::Null),
            };

            json!({
                "publicKeyEncryptionKeyPair": {
                    "wrappedPrivateKey": self.private_key,
                    "publicKey": self.public_key,
                    "signedPublicKey": signed_public_key,
                    "object": "publicKeyEncryptionKeyPair",
                },
                "securityState": security_state,
                "signatureKeyPair": signature_key_pair,
                "object": "privateKeys"
            })
        } else {
            Value::Null
        }
    }

    pub async fn public_keys_json(&self, conn: &DbConn) -> Value {
        let (signed_public_key, verifying_key) = match self.v2_signature_key_pair(conn).await {
            Some(key_pair) => (json!(self.signed_public_key), json!(key_pair.verifying_key)),
            None => (Value::Null, Value::Null),
        };

        json!({
            "publicKey": self.public_key,
            "signedPublicKey": signed_public_key,
            "verifyingKey": verifying_key,
            "object": "publicKeys"
        })
    }

    pub fn v2_upgrade_token_json(&self) -> Option<Value> {
        self.v2_upgrade_token.as_ref().and_then(|token| serde_json::from_str(token).ok())
    }

    pub async fn to_json(&self, conn: &DbConn) -> ApiResult<Value> {
        let mut orgs_json = Vec::new();
        for c in Membership::try_find_confirmed_by_user(&self.uuid, conn).await.map_err(Error::auth_storage)? {
            orgs_json.push(c.to_json(conn).await?);
        }

        let mut orgs_new_json = Vec::new();
        for c in Membership::find_accepted_and_confirmed_by_user(&self.uuid, conn).await.map_err(Error::auth_storage)? {
            orgs_new_json.push(c.to_json(conn).await?);
        }

        let twofactor_enabled =
            !TwoFactor::try_find_by_user(&self.uuid, conn).await.map_err(Error::auth_storage)?.is_empty();

        // TODO: Might want to save the status field in the DB
        let status = if self.password_hash.is_empty() {
            UserStatus::Invited
        } else {
            UserStatus::Enabled
        };

        let account_keys = self.try_account_keys_json(conn).await.map_err(Error::auth_storage)?;

        Ok(json!({
            "_status": status as i32,
            "accountKeys": account_keys,
            "id": self.uuid,
            "name": self.name,
            "email": self.email,
            "emailVerified": self.verified(),
            "premium": true,
            "premiumFromOrganization": false,
            "culture": "en-US",
            "twoFactorEnabled": twofactor_enabled,
            "key": self.akey,
            "privateKey": self.private_key,
            "securityStamp": self.security_stamp,
            "organizations": orgs_json,
            "organizationsNew": orgs_new_json,
            "providers": [],
            "providerOrganizations": [],
            "forcePasswordReset": false,
            "avatarColor": self.avatar_color,
            "usesKeyConnector": false,
            "creationDate": format_date(&self.created_at),
            "object": "profile",
        }))
    }

    /// Refuses to replace a private key with another: then a key rotation has changed the account since this copy of it
    /// was read, and saving the copy would bring the previous keys back. The rotation itself uses
    /// [`Self::save_rotated`].
    pub async fn save(&mut self, conn: &DbConn) -> EmptyResult {
        self.save_with_coverage(self.private_key.clone(), false, conn).await
    }

    /// [`Self::save`] with new keys, for an account that still has the private key `previous`, after
    /// [`Self::lock_for_rotation`].
    pub async fn save_rotated(&mut self, previous: Option<String>, conn: &DbConn) -> EmptyResult {
        self.save_with_coverage(previous, true, conn).await
    }

    async fn save_with_coverage(&mut self, previous: Option<String>, is_rotation: bool, conn: &DbConn) -> EmptyResult {
        #[cfg(postgresql)]
        if crate::db::notification_edges::enabled() && conn.is_postgresql().await && !conn.in_transaction() {
            return conn
                .transaction(RevisionScope::user(&self.uuid), async || {
                    self.save_over(previous, is_rotation, conn).await
                })
                .await;
        }
        self.save_over(previous, is_rotation, conn).await
    }

    async fn save_over(&mut self, previous: Option<String>, is_rotation: bool, conn: &DbConn) -> EmptyResult {
        if !crate::util::is_valid_email(&self.email) {
            err!(format!("User email {} is not a valid email address", self.email.escape_debug()))
        }

        #[cfg(postgresql)]
        let edge_owner = self.uuid.clone();
        #[cfg(postgresql)]
        let edge_previous = if crate::db::notification_edges::enabled() && conn.is_postgresql().await {
            Some(db_run! { conn:
                postgresql {
                    users::table.find(&edge_owner).select(users::updated_at).for_no_key_update()
                        .first::<NaiveDateTime>(conn).optional().map_res("Error locking saved user revision")
                }
                mysql, sqlite { let _ = conn; unreachable!() }
            }?)
        } else {
            None
        };
        let now = Utc::now().naive_utc();
        self.updated_at = now;
        let user = &*self;
        let unrotated = users::private_key.is_null().or(users::private_key.eq(previous));
        // The revision that it was saved with, where the database returns it, or `None` if the keys were replaced
        let saved: Option<Option<NaiveDateTime>> = db_run! { conn:
            mysql {
                // There is no condition on an upsert
                let updated: usize = diesel::update(users::table.find(&user.uuid).filter(unrotated))
                    .set((user, users::updated_at.eq(mysql_revision_at!(now))))
                    .execute(conn)
                    .map_res("Error saving user")?;
                if updated > 0 {
                    return Ok(Some(None));
                }
                let exists: bool = diesel::select(diesel::dsl::exists(users::table.find(&user.uuid)))
                    .get_result(conn)
                    .map_res("Error saving user")?;
                if is_rotation || exists {
                    return Ok(None);
                }
                diesel::insert_into(users::table)
                    .values(user)
                    .execute(conn)
                    .map(|_| Some(None))
                    .map_res("Error saving user")
            }
            postgresql {
                let changes = (user, users::updated_at.eq(postgresql_revision_at!(now)));
                let revision = if is_rotation {
                    // An upsert waits for whoever has added a row that refers to the account, as its `SET` has the email,
                    // which is unique. An update only does when the email really changes.
                    diesel::update(users::table.find(&user.uuid).filter(unrotated))
                        .set(changes)
                        .returning(users::updated_at)
                        .get_result(conn)
                } else {
                    let upsert = diesel::insert_into(users::table)
                        .values(user)
                        .on_conflict(users::uuid)
                        .do_update()
                        .set(changes);
                    diesel::query_dsl::methods::FilterDsl::filter(upsert, unrotated)
                        .returning(users::updated_at)
                        .get_result(conn)
                };
                revision
                    .optional()
                    .map(|revision| revision.map(Some))
                    .map_res("Error saving user")
            }
            sqlite {
                let changes = (user, users::updated_at.eq(sqlite_revision_at!(now)));
                let saved = if is_rotation {
                    diesel::update(users::table.find(&user.uuid).filter(unrotated)).set(changes).execute(conn)
                } else {
                    let upsert = diesel::insert_into(users::table)
                        .values(user)
                        .on_conflict(users::uuid)
                        .do_update()
                        .set(changes);
                    diesel::query_dsl::methods::FilterDsl::filter(upsert, unrotated).execute(conn)
                };
                saved
                    .map(|rows| (rows > 0).then_some(None))
                    .map_res("Error saving user")
            }
        }?;
        let Some(stored) = saved else {
            return Err(Self::stale_key_error());
        };
        conn.account_saved(self);
        if let Some(stored) = stored {
            #[cfg(postgresql)]
            if let Some(Some(previous)) = edge_previous {
                conn.notification_edges.record(
                    vec![crate::db::notification_edges::Edge {
                        user: self.uuid.clone(),
                        previous,
                        committed: stored,
                    }],
                    conn.transaction_open.load(std::sync::atomic::Ordering::Acquire),
                );
            }
            self.updated_at = stored;
            Ok(())
        } else {
            self.read_revision(conn).await
        }
    }

    /// For a request that was computed against the account as it was before a concurrent change.
    pub(crate) fn stale_key_error() -> Error {
        Error::new_msg("The account was changed by another request. Sync and try again.")
            .with_code(Status::Conflict.code)
    }

    /// Lock the account in a transaction. Nobody else can revise it until that ends, and what is read after this is what
    /// the last change left. Take it before any write to the devices of the user. On PostgreSQL it has to be the first
    /// lock of the transaction, which then can't write anything but the account and what belongs to it alone, such as its
    /// devices and passkeys: others lock the items first and the account last.
    pub async fn lock(uuid: &UserId, conn: &DbConn) -> ApiResult<LockedAccount> {
        Self::lock_account(uuid, false, conn).await
    }

    /// [`Self::lock`] for a key rotation, which goes on to write the items of the user. On PostgreSQL it locks all of them
    /// before the account, in the order that is in docs/ha/DB-05-atomic-key-rotation.md. MySQL locks the account first
    /// everywhere, and SQLite has one writer.
    pub async fn lock_for_rotation(uuid: &UserId, conn: &DbConn) -> ApiResult<LockedAccount> {
        Self::lock_account(uuid, true, conn).await
    }

    async fn lock_account(uuid: &UserId, is_rotation: bool, conn: &DbConn) -> ApiResult<LockedAccount> {
        macro_rules! account {
            () => {
                users::table.find(uuid).select(LockedAccount::as_select())
            };
        }
        #[cfg(not(postgresql))]
        let _ = is_rotation;
        let account: QueryResult<Option<LockedAccount>> = db_run! { conn:
            postgresql {
                if is_rotation {
                    for rows in [
                        "users_organizations WHERE user_uuid = $1 ORDER BY uuid",
                        "ciphers WHERE user_uuid = $1 ORDER BY uuid",
                        "attachments WHERE cipher_uuid IN \
                         (SELECT uuid FROM ciphers WHERE user_uuid = $1 AND organization_uuid IS NULL) ORDER BY id",
                        "folders WHERE user_uuid = $1 ORDER BY uuid",
                        "sends WHERE user_uuid = $1 ORDER BY uuid",
                        "emergency_access WHERE grantor_uuid = $1 ORDER BY uuid",
                    ] {
                        diesel::sql_query(format!("SELECT 1 FROM {rows} FOR NO KEY UPDATE"))
                            .bind::<diesel::sql_types::Text, _>(uuid)
                            .execute(conn)?;
                    }
                    // Whoever has added a row that refers to the account holds a share lock on it, and may wait for one of
                    // the rows above. This lock doesn't wait for that, unlike `FOR UPDATE`.
                    account!().for_no_key_update().first(conn).optional()
                } else {
                    // Saving the user later takes this lock as well, see `save_over()`. With a weaker one now, that would
                    // have to wait for whoever has added a row that refers to the account, who in turn waits to revise it.
                    account!().for_update().first(conn).optional()
                }
            }
            mysql { account!().for_update().first(conn).optional() }
            // The transaction already has the writer lock
            sqlite { account!().first(conn).optional() }
        };
        account.map_err(Error::auth_storage)?.ok_or_else(Self::stale_key_error)
    }

    /// Runs `operation`, which stores something that depends on the user key, in a transaction that a key rotation can't
    /// overlap with. Refused if one has replaced the user key since the request authenticated. For what a rotation has to
    /// encrypt again see [`Self::replace_key_copy`].
    pub async fn with_current_key<F, Fut, T>(uuid: &UserId, conn: &DbConn, operation: F) -> ApiResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ApiResult<T>>,
    {
        conn.transaction(RevisionScope::user(uuid), async || {
            let stored = Self::lock(uuid, conn).await?;
            if conn
                .account_in_transaction(std::slice::from_ref(uuid))
                .is_some_and(|account| account.private_key != stored.private_key)
            {
                return Err(Self::stale_key_error());
            }
            operation().await
        })
        .await
    }

    /// [`Self::with_current_key`] for a copy of the user key that isn't part of the vault, or the key pair that it is
    /// for. This revises the account. A rotation that has authenticated before was made for the previous key pair, and
    /// notices that it is another one by the revision.
    pub async fn replace_key_copy<F, Fut, T>(uuid: &UserId, conn: &DbConn, operation: F) -> ApiResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ApiResult<T>>,
    {
        Self::with_current_key(uuid, conn, async || {
            let value = operation().await?;
            Self::try_update_uuid_revision(uuid, conn).await?;
            Ok(value)
        })
        .await
    }

    pub async fn check_persist_kdf_upgrade(&mut self, pwd_hash: &str, conn: &DbConn) -> EmptyResult {
        if self.password_iterations < CONFIG.password_iterations() {
            let old_iteration = self.password_iterations;
            let old_hash = self.password_hash.clone();

            self.set_password(pwd_hash, None, false, None, conn).await?;

            let now = Utc::now().naive_utc();
            macro_rules! upgrade {
                ($conn:ident, $revision_at:ident) => {
                    diesel::update(
                        users::table
                            .filter(users::uuid.eq(&self.uuid))
                            .filter(users::password_iterations.eq(old_iteration))
                            .filter(users::password_hash.eq(old_hash)),
                    )
                    .set((
                        users::updated_at.eq($revision_at!(now)),
                        users::password_iterations.eq(&self.password_iterations),
                        users::password_hash.eq(&self.password_hash),
                    ))
                    .execute($conn)
                    .map_res("Error updating user KDF iterations")
                };
            }
            db_run! { conn:
                mysql { upgrade!(conn, mysql_revision_at) }
                postgresql { upgrade!(conn, postgresql_revision_at) }
                sqlite { upgrade!(conn, sqlite_revision_at) }
            }
        } else {
            Ok(())
        }
    }

    pub async fn delete(&self, conn: &DbConn) -> EmptyResult {
        for member in Membership::find_confirmed_by_user(&self.uuid, conn).await {
            if member.atype == MembershipType::Owner
                && Membership::count_confirmed_by_org_and_type(&member.org_uuid, MembershipType::Owner, conn).await <= 1
            {
                err!("Can't delete last owner")
            }
        }

        super::Send::delete_all_by_user(&self.uuid, conn).await?;
        EmergencyAccess::delete_all_by_user(&self.uuid, conn).await?;
        EmergencyAccess::delete_all_by_grantee_email(&self.email, conn).await?;
        Membership::delete_all_by_user(&self.uuid, conn).await?;
        Collection::release_all_by_user(&self.uuid, &self.email, conn).await?;
        Cipher::delete_all_by_user(&self.uuid, conn).await?;
        Favorite::delete_all_by_user(&self.uuid, conn).await?;
        Archive::delete_all_by_user(&self.uuid, conn).await?;
        Folder::delete_all_by_user(&self.uuid, conn).await?;
        AuthRequest::delete_all_by_user(&self.uuid, conn).await?;
        Device::delete_all_by_user(&self.uuid, conn).await?;
        TwoFactor::delete_all_by_user(&self.uuid, conn).await?;
        TwoFactorIncomplete::delete_all_by_user(&self.uuid, conn).await?;
        UserSignatureKeyPair::delete_all_by_user(&self.uuid, conn).await?;
        WebauthnCredential::delete_all_by_user(&self.uuid, conn).await?;
        SsoUser::delete(&self.uuid, conn).await?;
        Invitation::take(&self.email, conn).await; // Delete invitation if any

        conn.run(move |conn| {
            diesel::delete(users::table.filter(users::uuid.eq(&self.uuid))).execute(conn).map_res("Error deleting user")
        })
        .await
    }

    pub async fn update_uuid_revision(uuid: &UserId, conn: &DbConn) {
        if let Err(error) = Self::try_update_uuid_revision(uuid, conn).await {
            warn!("Failed to update revision for {uuid}: {error:#?}");
        }
    }

    pub async fn try_update_uuid_revision(uuid: &UserId, conn: &DbConn) -> EmptyResult {
        Self::try_update_uuid_revisions(std::slice::from_ref(uuid), conn).await
    }

    pub async fn try_update_uuid_revisions(uuids: &[UserId], conn: &DbConn) -> EmptyResult {
        if uuids.is_empty() {
            return Ok(());
        }
        if conn.defer_revisions(uuids)? {
            return Ok(());
        }
        Self::write_revisions(uuids.to_vec(), conn).await
    }

    pub(crate) fn sort_revision_users(uuids: &mut Vec<UserId>) {
        uuids.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
        uuids.dedup();
    }

    #[cfg(postgresql)]
    pub(crate) fn write_with_revision<Q>(
        write: Q,
        owner: &UserId,
        conn: &mut PgConnection,
        capture: &crate::db::notification_edges::Capture,
        transaction: bool,
    ) -> QueryResult<usize>
    where
        Q: diesel::query_builder::QueryFragment<diesel::pg::Pg> + diesel::query_builder::QueryId,
    {
        let enabled = crate::db::notification_edges::enabled();
        let query = WriteWithRevision {
            write,
            owner: owner.clone(),
            now: Utc::now().naive_utc(),
            capture: enabled,
        };
        if enabled {
            let rows: Vec<(UserId, NaiveDateTime, NaiveDateTime)> = query.load(conn)?;
            let count = rows.len();
            capture.record(
                rows.into_iter()
                    .map(|(user, previous, committed)| crate::db::notification_edges::Edge {
                        user,
                        previous,
                        committed,
                    })
                    .collect(),
                transaction,
            );
            Ok(count)
        } else {
            query.execute(conn)
        }
    }

    pub(crate) async fn write_revisions(uuids: Vec<UserId>, conn: &DbConn) -> EmptyResult {
        if uuids.is_empty() {
            return Ok(());
        }
        #[cfg(postgresql)]
        if crate::db::notification_edges::enabled()
            && conn.is_postgresql().await
            && !conn.transaction_open.load(std::sync::atomic::Ordering::Acquire)
        {
            // Box only this HA autocommit bridge: the transaction's flush calls write_revisions again.
            return Box::pin(conn.transaction(RevisionScope::Users(uuids.clone()), async || {
                let queued = conn.defer_revisions(&uuids)?;
                assert!(queued, "revision transaction must own its queue");
                Ok(())
            }))
            .await;
        }
        Self::write_revisions_at(uuids, Utc::now().naive_utc(), conn).await
    }

    async fn write_revisions_at(mut uuids: Vec<UserId>, now: NaiveDateTime, conn: &DbConn) -> EmptyResult {
        Self::sort_revision_users(&mut uuids);
        if uuids.is_empty() {
            return Ok(());
        }
        let tries = conn.max_tries(10);
        #[cfg(postgresql)]
        let edge_capture = conn.notification_edges.clone();
        #[cfg(postgresql)]
        let edge_transaction = conn.transaction_open.load(std::sync::atomic::Ordering::Acquire);
        // By the time that it is revised the account is locked, so a key rotation has either committed or has to wait
        let account = conn.account_in_transaction(&uuids);
        let account = account.as_ref();
        let () = db_run! { conn:
            postgresql {
                let previous: std::collections::HashMap<UserId, NaiveDateTime> = if crate::db::notification_edges::enabled() {
                    users::table.filter(users::uuid.eq_any(&uuids)).order(users::uuid)
                        .select((users::uuid,users::updated_at)).for_no_key_update().load::<(UserId,NaiveDateTime)>(conn)
                        .map_res("Error locking notification revision recipients")?.into_iter().collect()
                } else {
                    if uuids.len() > 1 && tries == 1 {
                        users::table.filter(users::uuid.eq_any(&uuids)).order(users::uuid).select(users::uuid)
                            .for_no_key_update().load::<UserId>(conn).map_res("Error locking users affected by the change")?;
                    }
                    std::collections::HashMap::new()
                };
                let record = |revised: Vec<(UserId,NaiveDateTime)>| {
                    edge_capture.record(revised.into_iter().filter_map(|(user,committed)|previous.get(&user).copied()
                        .map(|previous|crate::db::notification_edges::Edge{user,previous,committed})).collect(),edge_transaction);
                };
                if let Some(account) = account {
                    // The same statement tells whether the user key was replaced, to save a round trip. It also returns
                    // the revision of each account, for whoever announces those.
                    let replaced = users::uuid
                        .eq(&account.user)
                        .and(users::private_key.is_distinct_from(&account.private_key));
                    let revised: Vec<(UserId, NaiveDateTime, bool)> =
                        diesel::update(users::table.filter(users::uuid.eq_any(&uuids)))
                            .set(users::updated_at.eq(postgresql_revision_at!(now)))
                            .returning((users::uuid, users::updated_at, replaced))
                            .get_results(conn)
                            .map_res("Error updating user revisions")?;
                    if revised.iter().any(|(_, _, is_replaced)| *is_replaced) {
                        return Err(Self::stale_key_error());
                    }
                    record(revised.into_iter().map(|(user,date,_)|(user,date)).collect());
                    return Ok(());
                }
                if crate::db::notification_edges::enabled() {
                    let revised = diesel::update(users::table.filter(users::uuid.eq_any(&uuids)))
                        .set(users::updated_at.eq(postgresql_revision_at!(now))).returning((users::uuid,users::updated_at))
                        .load(conn).map_res("Error updating notification revision recipients")?;
                    record(revised);
                    return Ok(());
                }
                retry(|| {
                    diesel::update(users::table.filter(users::uuid.eq_any(&uuids)))
                        .set(users::updated_at.eq(postgresql_revision_at!(now)))
                        .execute(conn)
                }, tries).map_res("Error updating user revisions")
            }
            mysql {
                use diesel::sql_types::{Text, Timestamp};
                // A primary-index range scan takes the locks in index order, even for overlapping batches.
                // Stay below MySQL's prepared-statement parameter limit while preserving global UUID order.
                for batch in uuids.chunks(10_000) {
                    let () = retry(|| {
                        let mut query = diesel::sql_query(
                            "UPDATE users FORCE INDEX (PRIMARY) SET updated_at = GREATEST(?, \
                             TIMESTAMPADD(MICROSECOND, 1000 - MOD(MICROSECOND(updated_at), 1000), updated_at)) WHERE uuid IN (",
                        )
                        .into_boxed()
                        .bind::<Timestamp, _>(now);
                        for (index, uuid) in batch.iter().enumerate() {
                            query = query.sql(if index == 0 { "?" } else { ", ?" }).bind::<Text, _>(uuid);
                        }
                        query.sql(") ORDER BY uuid").execute(conn)
                    }, tries).map_res("Error updating user revisions")?;
                }
                EmptyResult::Ok(())
            }
            sqlite {
                // The bundled SQLite has a finite bind limit. The transaction's write lock spans all batches.
                for batch in uuids.chunks(500) {
                    let () = retry(|| {
                        diesel::update(users::table.filter(users::uuid.eq_any(batch)))
                            .set(users::updated_at.eq(sqlite_revision_at!(now)))
                            .execute(conn)
                    }, tries).map_res("Error updating user revisions")?;
                }
                EmptyResult::Ok(())
            }
        }?;

        // PostgreSQL has returned it above
        #[cfg(any(mysql, sqlite))]
        if let Some(account) = account {
            let () = db_run! { conn:
                mysql, sqlite {
                    let stored: Option<Option<String>> = users::table
                        .find(&account.user)
                        .select(users::private_key)
                        .first(conn)
                        .optional()
                        .map_res("Error reading the account keys")?;
                    if stored.is_some_and(|private_key| private_key != account.private_key) {
                        return Err(Self::stale_key_error());
                    }
                    EmptyResult::Ok(())
                }
                postgresql { let _ = (conn, account); EmptyResult::Ok(()) }
            }?;
        }
        Ok(())
    }

    pub async fn update_all_revisions(conn: &DbConn) -> EmptyResult {
        conn.transaction(RevisionScope::All, async || {
            let uuids = conn
                .run(|conn| users::table.select(users::uuid).load::<UserId>(conn))
                .await
                .map_res("Error resolving users affected by the change")?;
            Self::try_update_uuid_revisions(&uuids, conn).await
        })
        .await
    }

    pub async fn update_revision(&mut self, conn: &DbConn) -> EmptyResult {
        Self::try_update_uuid_revision(&self.uuid, conn).await?;
        self.read_revision(conn).await
    }

    pub async fn read_revision(&mut self, conn: &DbConn) -> EmptyResult {
        self.updated_at = Self::revision_date(&self.uuid, conn).await?;
        Ok(())
    }

    pub(crate) async fn revision_date(uuid: &UserId, conn: &DbConn) -> Result<NaiveDateTime, Error> {
        conn.run(|conn| users::table.find(uuid).select(users::updated_at).first(conn))
            .await
            .map_res("Error reading user revision")
    }

    /// Recovery reads only connected accounts, through the same authoritative pool as requests.
    #[cfg(postgresql)]
    pub(crate) async fn revision_dates(ids: &[UserId], conn: &DbConn) -> Result<Vec<(UserId, NaiveDateTime)>, Error> {
        conn.run(move |conn| {
            users::table.filter(users::uuid.eq_any(ids)).select((users::uuid, users::updated_at)).load(conn)
        })
        .await
        .map_res("Error reading account revisions")
    }

    pub async fn find_by_mail(mail: &str, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_mail(mail, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_mail(mail: &str, conn: &DbConn) -> QueryResult<Option<Self>> {
        let lower_mail = mail.to_lowercase();
        conn.run(move |conn| users::table.filter(users::email.eq(lower_mail)).first::<Self>(conn).optional()).await
    }

    pub async fn find_by_uuid(uuid: &UserId, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_uuid(uuid, conn).await.ok().flatten()
    }

    /// Serialize factor removals after their membership fences.
    pub(crate) async fn lock_factor_removal(uuid: &UserId, conn: &DbConn) -> QueryResult<()> {
        let query = users::table.filter(users::uuid.eq(uuid)).select(users::uuid);
        db_run! { conn:
            postgresql { query.for_no_key_update().first::<UserId>(conn).map(|_| ()) }
            mysql { query.for_update().first::<UserId>(conn).map(|_| ()) }
            // The transaction already acquired SQLite's writer lock.
            sqlite { query.first::<UserId>(conn).map(|_| ()) }
        }
    }

    pub(crate) async fn try_find_by_uuid(uuid: &UserId, conn: &DbConn) -> QueryResult<Option<Self>> {
        conn.run(move |conn| users::table.filter(users::uuid.eq(uuid)).first::<Self>(conn).optional()).await
    }

    pub(crate) async fn find_by_device_for_email2fa(
        device_uuid: &DeviceId,
        conn: &DbConn,
    ) -> QueryResult<Option<Self>> {
        if let Some(user_uuid) = conn
            .run(move |conn| {
                twofactor_incomplete::table
                    .filter(twofactor_incomplete::device_uuid.eq(device_uuid))
                    .order_by(twofactor_incomplete::login_time.desc())
                    .select(twofactor_incomplete::user_uuid)
                    .first::<UserId>(conn)
                    .optional()
            })
            .await?
        {
            return Self::try_find_by_uuid(&user_uuid, conn).await;
        }
        Ok(None)
    }

    pub async fn get_all(conn: &DbConn) -> Vec<(Self, Option<SsoUser>)> {
        conn.run(move |conn| {
            users::table
                .left_join(sso_users::table)
                .select(<(Self, Option<SsoUser>)>::as_select())
                .load(conn)
                .expect("Error loading groups for user")
                .into_iter()
                .collect()
        })
        .await
    }

    pub async fn last_active(&self, conn: &DbConn) -> Option<NaiveDateTime> {
        match Device::find_latest_active_by_user(&self.uuid, conn).await {
            Some(device) => Some(device.updated_at),
            None => None,
        }
    }
}

impl Invitation {
    pub fn new(email: &str) -> Self {
        let email = email.to_lowercase();
        Self {
            email,
        }
    }

    pub async fn save(&self, conn: &DbConn) -> EmptyResult {
        if !crate::util::is_valid_email(&self.email) {
            err!(format!("Invitation email {} is not a valid email address", self.email.escape_debug()))
        }

        db_run! { conn:
            // Not checking for ForeignKey Constraints here
            // Table invitations does not have any ForeignKey Constraints.
            mysql {
                diesel::insert_into(invitations::table)
                    .values(self)
                    .on_conflict(diesel::dsl::DuplicatedKeys)
                    .do_nothing()
                    .execute(conn)
                    .map_res("Error saving invitation")
            }
            postgresql, sqlite {
                diesel::insert_into(invitations::table)
                    .values(self)
                    .on_conflict(invitations::email)
                    .do_nothing()
                    .execute(conn)
                    .map_res("Error saving invitation")
            }
        }
    }

    pub async fn delete(self, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(invitations::table.filter(invitations::email.eq(self.email)))
                .execute(conn)
                .map_res("Error deleting invitation")
        })
        .await
    }

    pub async fn find_by_mail(mail: &str, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_mail(mail, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_mail(mail: &str, conn: &DbConn) -> QueryResult<Option<Self>> {
        let lower_mail = mail.to_lowercase();
        conn.run(move |conn| {
            invitations::table.filter(invitations::email.eq(lower_mail)).first::<Self>(conn).optional()
        })
        .await
    }

    pub async fn take(mail: &str, conn: &DbConn) -> bool {
        match Self::find_by_mail(mail, conn).await {
            Some(invitation) => invitation.delete(conn).await.is_ok(),
            None => false,
        }
    }
}

#[derive(
    Clone,
    Debug,
    DieselNewType,
    FromForm,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    AsRef,
    Deref,
    Display,
    From,
    UuidFromParam,
)]
#[deref(forward)]
#[from(forward)]
pub struct UserId(String);

#[derive(
    Clone, Debug, DieselNewType, FromForm, PartialEq, Eq, Hash, Serialize, AsRef, Deref, Display, From, UuidFromParam,
)]
#[deref(forward)]
#[from(forward)]
pub struct KeyId(String);

/// Like upstream, a key id is 32 lowercase hex characters. Key ids are compared as strings, so one in any other
/// format would never match the id the clients send.
///
/// Ref: <https://github.com/bitwarden/server/blob/8da186ad73f80d37157fe6fd42323e4284e83ec1/src/Core/KeyManagement/Models/Data/KeyId.cs#L20-L42>
impl<'de> serde::Deserialize<'de> for KeyId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let key_id = String::deserialize(deserializer)?;
        if key_id.len() != 32 || !key_id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(serde::de::Error::custom("Key id must be 32 lowercase hex characters"));
        }
        Ok(Self(key_id))
    }
}

impl SsoUser {
    pub async fn save(&self, conn: &DbConn) -> EmptyResult {
        db_run! { conn:
            mysql {
                diesel::insert_into(sso_users::table)
                    .values(self)
                    .execute(conn)
                    .map_res("Error saving SSO user")
            }
            postgresql, sqlite {
                diesel::insert_into(sso_users::table)
                    .values(self)
                    .execute(conn)
                    .map_res("Error saving SSO user")
            }
        }
    }

    pub(crate) async fn find_by_identifier(identifier: &str, conn: &DbConn) -> QueryResult<Option<(User, Self)>> {
        conn.run(move |conn| {
            users::table
                .inner_join(sso_users::table)
                .select(<(User, Self)>::as_select())
                .filter(sso_users::identifier.eq(identifier))
                .first::<(User, Self)>(conn)
                .optional()
        })
        .await
    }

    pub async fn find_by_mail(mail: &str, conn: &DbConn) -> Option<(User, Option<Self>)> {
        Self::try_find_by_mail(mail, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_mail(mail: &str, conn: &DbConn) -> QueryResult<Option<(User, Option<Self>)>> {
        let lower_mail = mail.to_lowercase();

        conn.run(move |conn| {
            users::table
                .left_join(sso_users::table)
                .select(<(User, Option<Self>)>::as_select())
                .filter(users::email.eq(lower_mail))
                .first::<(User, Option<Self>)>(conn)
                .optional()
        })
        .await
    }

    pub async fn delete(user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(sso_users::table.filter(sso_users::user_uuid.eq(user_uuid)))
                .execute(conn)
                .map_res("Error deleting sso user")
        })
        .await
    }

    pub async fn find_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Option<Self>> {
        db_run! { conn: {
            sso_users::table
                .filter(sso_users::user_uuid.eq(user_uuid))
                .first::<Self>(conn)
                .optional()
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_id_format() {
        let key_id: KeyId = serde_json::from_str(r#""0123456789abcdef0123456789abcdef""#).unwrap();
        assert_eq!(key_id.as_ref(), "0123456789abcdef0123456789abcdef");

        for invalid in ["", "0123456789ABCDEF0123456789ABCDEF", "0123456789abcdef", "0123456789abcdef0123456789abcdeg"]
        {
            assert!(serde_json::from_str::<KeyId>(&format!("\"{invalid}\"")).is_err(), "{invalid:?}");
        }

        // An absent key id stays optional
        assert_eq!(serde_json::from_str::<Option<KeyId>>("null").unwrap(), None);
    }

    #[test]
    fn test_has_v2_encryption() {
        // User::new loads CONFIG; isolate it from the DNS bootstrap test and filesystem configuration.
        if std::env::var_os("VAULTWARDEN_ISOLATED_CONFIG_TEST").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env("VAULTWARDEN_ISOLATED_CONFIG_TEST", "1")
                .env("DATABASE_URL", "sqlite://:memory:")
                // Keep a local `.env` out of the tests, such as SMTP settings that would send mail.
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

        let user = |private_key: Option<&str>, security_version: Option<i32>| {
            let mut user = User::new("user@example.com", None);
            user.private_key = private_key.map(String::from);
            user.security_version = security_version;
            user
        };

        assert!(user(Some("7.cose"), Some(2)).has_v2_encryption());
        assert!(!user(Some("7.cose"), Some(1)).has_v2_encryption());
        assert!(!user(Some("7.cose"), None).has_v2_encryption());
        assert!(!user(Some("2.iv|data|mac"), Some(2)).has_v2_encryption());
        assert!(!user(Some("7"), Some(2)).has_v2_encryption());
        assert!(!user(None, Some(2)).has_v2_encryption());
    }

    #[cfg(sqlite)]
    #[test]
    fn deleting_user_removes_sso_link_and_archives() {
        use crate::db::test_db;
        use diesel::connection::SimpleConnection;

        test_db::run(async |db| {
            let conn = db.conn();
            // Bundled libsqlite3-sys compiles with SQLITE_DEFAULT_FOREIGN_KEYS=1, while system
            // SQLite (`sqlite_system`) defaults to OFF; test without relying on ON DELETE CASCADE.
            conn.run(|c| c.batch_execute("PRAGMA foreign_keys = OFF")).await.unwrap();

            let org = test_db::organization(&conn).await;
            let mut org_cipher = Cipher::new(2);
            org_cipher.name = "Org cipher".into();
            org_cipher.organization_uuid = Some(org.uuid);
            org_cipher.save(&conn).await.unwrap();

            let mut user = User::new("sso-user@example.com", None);
            user.save(&conn).await.unwrap();

            let identifier = OIDCIdentifier::from("https://idp.example.com/sub-1");
            let sso_user = SsoUser {
                user_uuid: user.uuid.clone(),
                identifier: identifier.clone(),
            };
            sso_user.save(&conn).await.unwrap();
            Archive::save(&user.uuid, &org_cipher.uuid, Utc::now().naive_utc(), &conn).await.unwrap();

            user.delete(&conn).await.unwrap();

            assert!(SsoUser::find_by_user(&user.uuid, &conn).await.unwrap().is_none());
            assert_eq!(Archive::find_by_user(&user.uuid, &conn).await.unwrap(), Vec::new());

            // Re-registering the same SSO identifier for a new user must succeed.
            let mut recreated = User::new("sso-user@example.com", None);
            recreated.save(&conn).await.unwrap();
            let relinked = SsoUser {
                user_uuid: recreated.uuid.clone(),
                identifier,
            };
            relinked.save(&conn).await.unwrap();
            assert!(SsoUser::find_by_user(&recreated.uuid, &conn).await.unwrap().is_some());
        });
    }
}

#[cfg(test)]
mod revision_tests {
    use super::*;

    #[test]
    fn revision_users_are_sorted_and_unique() {
        let first = UserId::from("a".to_owned());
        let second = UserId::from("b".to_owned());
        let third = UserId::from("c".to_owned());
        let mut users = vec![third.clone(), first.clone(), second.clone(), first.clone(), third.clone()];
        User::sort_revision_users(&mut users);
        assert_eq!(users, [first, second, third]);
    }

    #[cfg(sqlite)]
    #[test]
    fn stored_revision_advances_in_wire_milliseconds() {
        crate::db::test_db::run(async |db| {
            let conn = db.conn();
            let mut user = User::new("revision-clock@example.com", None);
            user.save(&conn).await.unwrap();

            let now = |text| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").unwrap();
            let stored = now("2080-01-01 23:59:59.999999");
            conn.run(|conn| {
                diesel::update(users::table.find(&user.uuid)).set(users::updated_at.eq(stored)).execute(conn)
            })
            .await
            .unwrap();

            let first = stored.and_utc().timestamp_millis();
            let uuid = user.uuid.clone();
            let wire = async || User::find_by_uuid(&uuid, &conn).await.unwrap().updated_at.and_utc().timestamp_millis();
            for (clock, expected) in [
                (now("2080-01-01 23:59:59.999999999"), first + 1),
                (now("2079-12-31 00:00:00"), first + 2),
                (now("2080-01-02 00:00:00.0011"), first + 3),
                (now("2080-01-02 00:00:01.345678"), first + 1346),
            ] {
                User::write_revisions_at(vec![user.uuid.clone()], clock, &conn).await.unwrap();
                assert_eq!(wire().await, expected);
            }

            // A profile or password save must preserve the same rule against the stored row.
            user.save(&conn).await.unwrap();
            assert_eq!(wire().await, first + 1347);
            assert_eq!(user.updated_at.and_utc().timestamp_millis(), first + 1347);
        });
    }
}

#[cfg(all(test, sqlite))]
mod rotation_tests {
    use super::*;
    use crate::db::{models::Organization, test_db};

    /// An account with a private key, and a copy of it that the request of another session has read.
    async fn account(conn: &DbConn) -> (User, User) {
        let mut user = User::new(&format!("{}@example.com", get_uuid()), None);
        user.akey = "user key 1".into();
        user.private_key = Some("private key 1".into());
        user.save(conn).await.unwrap();
        let copy = User::find_by_uuid(&user.uuid, conn).await.unwrap();
        (user, copy)
    }

    async fn rotate(user: &mut User, conn: &DbConn) -> EmptyResult {
        let previous = user.private_key.replace("private key 2".into());
        user.akey = "user key 2".into();
        user.save_rotated(previous, conn).await
    }

    fn is_conflict<T: std::fmt::Debug>(result: Result<T, Error>) -> bool {
        result.unwrap_err().get_code() == Status::Conflict.code
    }

    /// A copy of the account from before a rotation can't bring the previous keys back.
    #[test]
    fn stale_account_is_not_saved_over_a_rotation() {
        test_db::run(async |db| {
            let conn = db.conn();
            let (mut user, mut stale) = account(&conn).await;
            let mut other = User::find_by_uuid(&user.uuid, &conn).await.unwrap();
            rotate(&mut user, &conn).await.unwrap();

            stale.name = "changed".into();
            assert!(is_conflict(stale.save(&conn).await));
            // Another rotation that began with the previous key as well
            assert!(is_conflict(rotate(&mut other, &conn).await));
            let stored = User::find_by_uuid(&user.uuid, &conn).await.unwrap();
            assert_eq!((stored.akey.as_str(), stored.private_key.as_deref()), ("user key 2", Some("private key 2")));
            assert_ne!(stored.name, "changed");

            // The current one can be saved, as can the first keys of an account without
            user.name = "changed".into();
            user.save(&conn).await.unwrap();
            let mut invited = User::new("invited@example.com", None);
            invited.save(&conn).await.unwrap();
            invited.private_key = Some("first".into());
            invited.save(&conn).await.unwrap();
        });
    }

    /// What a request writes that authenticated before a rotation is under the previous user key.
    #[test]
    fn request_from_before_a_rotation_is_refused() {
        test_db::run(async |db| {
            let conn = db.conn();
            let (mut user, stale) = account(&conn).await;
            let (other, _) = account(&conn).await;
            let request = db.conn();
            request.authenticated(&stale);
            let save =
                async |owner: &User, conn: &DbConn| Folder::new(owner.uuid.clone(), "name".into()).save(conn).await;
            save(&user, &request).await.unwrap();
            User::with_current_key(&user.uuid, &request, async || Ok(())).await.unwrap();

            rotate(&mut user, &conn).await.unwrap();
            assert!(is_conflict(save(&user, &request).await));
            assert!(is_conflict(User::with_current_key(&user.uuid, &request, async || Ok(())).await));
            assert_eq!(Folder::try_find_by_user(&user.uuid, &conn).await.unwrap().len(), 1);
            // It says nothing about what others own, and jobs have no account
            save(&other, &request).await.unwrap();
            save(&user, &conn).await.unwrap();

            // The request that replaced the keys goes on with the new ones
            drop(request);
            let rotating = db.conn();
            rotating.authenticated(&user);
            user.private_key = Some("private key 3".into());
            user.save_rotated(Some("private key 2".into()), &rotating).await.unwrap();
            save(&user, &rotating).await.unwrap();
        });
    }

    /// The copies of the user key that others have stay as they are when something else about them is saved.
    #[test]
    fn stale_rows_keep_the_rotated_keys() {
        test_db::run(async |db| {
            let conn = db.conn();
            let (user, _) = account(&conn).await;
            let org: Organization = test_db::organization(&conn).await;

            let new = || Some("new".to_owned());
            let old = || Some("old".to_owned());
            let mut member = Membership::new(user.uuid.clone(), org.uuid.clone(), None);
            (member.reset_password_key, member.v2_upgrade_token) = (old(), old());
            member.save(&conn).await.unwrap();
            let mut access = EmergencyAccess::new(user.uuid.clone(), "contact@example.com".into(), 2, 0, 7);
            access.key_encrypted = old();
            access.save(&conn).await.unwrap();
            let mut device = Device::new(DeviceId::from(get_uuid()), user.uuid.clone(), "device".into(), 9);
            device.encrypted_user_key = old();
            (device.encrypted_public_key, device.encrypted_private_key) = (old(), old());
            device.save(true, &conn).await.unwrap();

            let mut stale_member = Membership::find_by_uuid(&member.uuid, &conn).await.unwrap();
            let mut stale_access =
                EmergencyAccess::find_by_uuid_and_grantor_uuid(&access.uuid, &user.uuid, &conn).await.unwrap();
            let mut stale_device = Device::find_by_user(&user.uuid, &conn).await.remove(0);
            (member.reset_password_key, member.v2_upgrade_token) = (new(), new());
            member.save_with_recovery_key(&conn).await.unwrap();
            access.key_encrypted = new();
            access.save_with_key(&conn).await.unwrap();
            device.encrypted_user_key = new();
            (device.encrypted_public_key, device.encrypted_private_key) = (new(), new());
            device.save_trust(&conn).await.unwrap();

            stale_member.akey = "changed".into();
            stale_member.save(&conn).await.unwrap();
            stale_access.wait_time_days = 1;
            stale_access.save(&conn).await.unwrap();
            stale_device.name = "changed".into();
            stale_device.save(true, &conn).await.unwrap();

            let member = Membership::find_by_user(&user.uuid, &conn).await.remove(0);
            assert_eq!(
                (member.akey.as_str(), member.reset_password_key, member.v2_upgrade_token),
                ("changed", new(), new())
            );
            let access = EmergencyAccess::find_by_uuid_and_grantor_uuid(&access.uuid, &user.uuid, &conn).await.unwrap();
            assert_eq!((access.wait_time_days, access.key_encrypted), (1, new()));
            let device = Device::find_by_user(&user.uuid, &conn).await.remove(0);
            assert_eq!(device.name, "changed");
            assert_eq!(
                [device.encrypted_user_key, device.encrypted_public_key, device.encrypted_private_key],
                [new(), new(), new()]
            );
        });
    }
}
