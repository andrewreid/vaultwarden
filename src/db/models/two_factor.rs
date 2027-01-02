use diesel::prelude::*;
use serde_json::Value;
use webauthn_rs::prelude::{Credential, ParsedAttestation};
use webauthn_rs_core::proto::CredentialV3;
use webauthn_rs_proto::{AttestationFormat, RegisteredExtensions};

use crate::{
    api::{ApiResult, EmptyResult, core::two_factor::webauthn::WebauthnRegistration},
    db::{DbConn, DbConnInner, schema::twofactor},
    error::{Error, MapResult},
};

use super::UserId;

#[derive(Identifiable, Queryable, Insertable, AsChangeset)]
#[diesel(table_name = twofactor)]
#[diesel(primary_key(uuid))]
pub struct TwoFactor {
    pub uuid: TwoFactorId,
    pub user_uuid: UserId,
    pub atype: i32,
    pub enabled: bool,
    pub data: String,
    pub last_used: i64,
}

#[derive(num_derive::FromPrimitive)]
pub enum TwoFactorType {
    Authenticator = 0,
    Email = 1,
    Duo = 2,
    YubiKey = 3,
    U2f = 4,
    Remember = 5,
    OrganizationDuo = 6,
    Webauthn = 7,
    RecoveryCode = 8,

    // These are implementation details
    U2fRegisterChallenge = 1000,
    U2fLoginChallenge = 1001,
    EmailVerificationChallenge = 1002,
    WebauthnRegisterChallenge = 1003,
    WebauthnLoginChallenge = 1004,

    // Special type for Protected Actions verification via email
    ProtectedActions = 2000,
}

/// Local methods
impl TwoFactor {
    pub fn new(user_uuid: UserId, atype: TwoFactorType, data: String) -> Self {
        Self {
            uuid: TwoFactorId(crate::util::get_uuid()),
            user_uuid,
            atype: atype as i32,
            enabled: true,
            data,
            last_used: 0,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "key": "", // This key and value vary
            "Oobject": "twoFactorAuthenticator" // This value varies
        })
    }

    pub fn to_json_provider(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "type": self.atype,
            "object": "twoFactorProvider"
        })
    }
}

/// Database methods
impl TwoFactor {
    pub async fn save(&self, conn: &DbConn) -> EmptyResult {
        db_run! { conn:
            sqlite, mysql {
                match diesel::replace_into(twofactor::table)
                    .values(self)
                    .execute(conn)
                {
                    Ok(_) => Ok(()),
                    // Record already exists and causes a Foreign Key Violation because replace_into() wants to delete the record first.
                    Err(diesel::result::Error::DatabaseError(diesel::result::DatabaseErrorKind::ForeignKeyViolation, _)) => {
                        diesel::update(twofactor::table)
                            .filter(twofactor::uuid.eq(&self.uuid))
                            .set(self)
                            .execute(conn)
                            .map_res("Error saving twofactor")
                    }
                    Err(e) => Err(e.into()),
                }.map_res("Error saving twofactor")
            }
            postgresql {
                // We need to make sure we're not going to violate the unique constraint on user_uuid and atype.
                // This happens automatically on other DBMS backends due to replace_into(). PostgreSQL does
                // not support multiple constraints on ON CONFLICT clauses.
                let _: () = diesel::delete(twofactor::table.filter(twofactor::user_uuid.eq(&self.user_uuid)).filter(twofactor::atype.eq(&self.atype)))
                    .execute(conn)
                    .map_res("Error deleting twofactor for insert")?;

                diesel::insert_into(twofactor::table)
                    .values(self)
                    .on_conflict(twofactor::uuid)
                    .do_update()
                    .set(self)
                    .execute(conn)
                    .map_res("Error saving twofactor")
            }
        }
    }

    pub async fn delete(self, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(twofactor::table.filter(twofactor::uuid.eq(self.uuid)))
                .execute(conn)
                .map_res("Error deleting twofactor")
        })
        .await
    }

    /// Like `delete`, but leaves a row whose data changed since. `false` then, or when it was already gone.
    pub async fn take(self, conn: &DbConn) -> ApiResult<bool> {
        conn.run(move |conn| {
            diesel::delete(twofactor::table.filter(twofactor::uuid.eq(self.uuid)).filter(twofactor::data.eq(self.data)))
                .execute(conn)
                .map(|deleted| deleted == 1)
                .map_res("Error deleting twofactor")
        })
        .await
    }

    /// Replaces the data, unless it changed since it was read as `seen`, or the row is gone. Then it returns `false`.
    pub async fn replace_data(&self, seen: &str, data: &str, conn: &DbConn) -> ApiResult<bool> {
        conn.run(move |conn| {
            diesel::update(twofactor::table)
                .filter(twofactor::uuid.eq(&self.uuid))
                .filter(twofactor::data.eq(seen))
                .set(twofactor::data.eq(data))
                .execute(conn)
                .map(|updated| updated == 1)
                .map_res("Error saving twofactor")
        })
        .await
    }

    /// Raises the last used time step. `false` when this or a later one was used before, or the factor is gone.
    pub async fn use_time_step(&self, time_step: i64, conn: &DbConn) -> ApiResult<bool> {
        conn.run(move |conn| {
            diesel::update(twofactor::table)
                .filter(twofactor::uuid.eq(&self.uuid))
                .filter(twofactor::last_used.lt(time_step))
                .set(twofactor::last_used.eq(time_step))
                .execute(conn)
                .map(|updated| updated == 1)
                .map_res("Error saving twofactor")
        })
        .await
    }

    pub async fn find_by_user(user_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        Self::try_find_by_user(user_uuid, conn).await.expect("Error loading twofactor")
    }

    pub(crate) async fn try_find_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| {
            twofactor::table
                .filter(twofactor::user_uuid.eq(user_uuid))
                .filter(twofactor::atype.lt(1000)) // Filter implementation types
                .load::<Self>(conn)
        })
        .await
    }

    pub async fn find_by_user_and_type(user_uuid: &UserId, atype: TwoFactorType, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_user_and_type(user_uuid, atype, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_user_and_type(
        user_uuid: &UserId,
        atype: TwoFactorType,
        conn: &DbConn,
    ) -> QueryResult<Option<Self>> {
        conn.run(move |conn| {
            twofactor::table
                .filter(twofactor::user_uuid.eq(user_uuid))
                .filter(twofactor::atype.eq(atype as i32))
                .first::<Self>(conn)
                .optional()
        })
        .await
    }

    /// The same in a transaction, until the end of which nobody else can change or delete it. It is the latest one, also if
    /// the transaction has read an older one before.
    pub(crate) async fn lock_by_user_and_type(
        user_uuid: &UserId,
        atype: TwoFactorType,
        conn: &DbConn,
    ) -> QueryResult<Option<Self>> {
        let query =
            twofactor::table.filter(twofactor::user_uuid.eq(user_uuid)).filter(twofactor::atype.eq(atype as i32));
        db_run! { conn:
            mysql, postgresql { query.for_update().first::<Self>(conn).optional() }
            // The transaction already acquired SQLite's writer lock.
            sqlite { query.first::<Self>(conn).optional() }
        }
    }

    pub async fn delete_all_by_user(user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(twofactor::table.filter(twofactor::user_uuid.eq(user_uuid)))
                .execute(conn)
                .map_res("Error deleting twofactors")
        })
        .await
    }

    /// How often to load a row again that others keep changing. Each time one of them got its change done.
    pub const MAX_TRIES: usize = 20;

    /// Like `replace_data`, for the conversions at the start.
    fn convert_data(&self, data: &str, conn: &mut DbConnInner) -> Result<bool, Error> {
        diesel::update(twofactor::table.filter(twofactor::uuid.eq(&self.uuid)).filter(twofactor::data.eq(&self.data)))
            .set(twofactor::data.eq(data))
            .execute(conn)
            .map(|updated| updated != 0)
            .map_res("Error saving twofactor")
    }

    /// Runs `convert` until it has converted every row, which it returns. Only a server without the lock, such as an older
    /// version, can change a row in between, and its change has to be converted as well.
    fn convert_all(conn: &mut DbConnInner, convert: impl Fn(&mut DbConnInner) -> Result<bool, Error>) -> EmptyResult {
        for _ in 0..Self::MAX_TRIES {
            if convert(conn)? {
                return Ok(());
            }
        }
        err!("The second factors kept changing while they were converted")
    }

    fn load_all(atype: TwoFactorType, conn: &mut DbConnInner) -> Vec<Self> {
        twofactor::table.filter(twofactor::atype.eq(atype as i32)).load::<Self>(conn).expect("Error loading twofactor")
    }

    pub fn migrate_u2f_to_webauthn(conn: &mut DbConnInner) -> EmptyResult {
        Self::convert_all(conn, Self::try_migrate_u2f_to_webauthn)
    }

    /// Each account is converted in a transaction, and only if nobody has changed its row since it was loaded. Returns
    /// whether that was so for all.
    fn try_migrate_u2f_to_webauthn(conn: &mut DbConnInner) -> Result<bool, Error> {
        use crate::api::core::two_factor::webauthn::U2FRegistration;
        use webauthn_rs::prelude::{COSEEC2Key, COSEKey, COSEKeyType, ECDSACurve};
        use webauthn_rs_proto::{COSEAlgorithm, UserVerificationPolicy};

        let mut complete = true;
        for u2f in Self::load_all(TwoFactorType::U2f, conn) {
            let mut regs: Vec<U2FRegistration> = serde_json::from_str(&u2f.data)?;
            // If there are no registrations or they are migrated (we do the migration in batch so we can consider them all migrated when the first one is)
            if regs.first().is_none_or(|reg| reg.migrated == Some(true)) {
                continue;
            }

            let webauthn = twofactor::table
                .filter(twofactor::user_uuid.eq(&u2f.user_uuid))
                .filter(twofactor::atype.eq(TwoFactorType::Webauthn as i32))
                .first::<Self>(conn)
                .optional()?;

            // If the user already has webauthn registrations saved, don't overwrite them. They can still be in the format
            // that `migrate_credential_to_passkey` converts.
            if let Some(webauthn) = &webauthn
                && !serde_json::from_str::<Vec<Value>>(&webauthn.data)?.is_empty()
            {
                continue;
            }

            let mut webauthn_regs = Vec::new();
            for reg in &mut regs {
                let x: [u8; 32] = reg.reg.pub_key[1..33].try_into().unwrap();
                let y: [u8; 32] = reg.reg.pub_key[33..65].try_into().unwrap();

                let key = COSEKey {
                    type_: COSEAlgorithm::ES256,
                    key: COSEKeyType::EC_EC2(COSEEC2Key {
                        curve: ECDSACurve::SECP256R1,
                        x: x.into(),
                        y: y.into(),
                    }),
                };

                let new_reg = WebauthnRegistration {
                    id: reg.id,
                    migrated: true,
                    name: reg.name.clone(),
                    credential: Credential {
                        counter: reg.counter,
                        user_verified: false,
                        cred: key,
                        cred_id: reg.reg.key_handle.clone(),
                        registration_policy: UserVerificationPolicy::Discouraged_DO_NOT_USE,

                        transports: None,
                        backup_eligible: false,
                        backup_state: false,
                        extensions: RegisteredExtensions::none(),
                        attestation: ParsedAttestation::default(),
                        attestation_format: AttestationFormat::None,
                    }
                    .into(),
                };

                webauthn_regs.push(new_reg);

                reg.migrated = Some(true);
            }

            let data = serde_json::to_string(&regs)?;
            let converted =
                Self::new(u2f.user_uuid.clone(), TwoFactorType::Webauthn, serde_json::to_string(&webauthn_regs)?);
            complete &= conn.transaction::<_, Error, _>(|conn| {
                // One without registrations makes room. If it has got some by now, those stay.
                if let Some(empty) = &webauthn {
                    let deleted: usize = diesel::delete(
                        twofactor::table
                            .filter(twofactor::uuid.eq(&empty.uuid))
                            .filter(twofactor::data.eq(&empty.data)),
                    )
                    .execute(conn)
                    .map_res("Error deleting twofactor for insert")?;
                    if deleted == 0 {
                        return Ok(false);
                    }
                }
                if !u2f.convert_data(&data, conn)? {
                    return Ok(false);
                }
                diesel::insert_into(twofactor::table)
                    .values(&converted)
                    .execute(conn)
                    .map(|_| true)
                    .map_res("Error saving twofactor")
            })?;
        }

        Ok(complete)
    }

    pub fn migrate_credential_to_passkey(conn: &mut DbConnInner) -> EmptyResult {
        Self::convert_all(conn, Self::try_migrate_credential_to_passkey)
    }

    fn try_migrate_credential_to_passkey(conn: &mut DbConnInner) -> Result<bool, Error> {
        let mut complete = true;
        for webauthn_factor in Self::load_all(TwoFactorType::Webauthn, conn) {
            // assume that a failure to parse into the old struct, means that it was already converted
            // alternatively this could also be checked via an extra field in the db
            let Ok(regs) = serde_json::from_str::<Vec<WebauthnRegistrationV3>>(&webauthn_factor.data) else {
                continue;
            };
            // An empty list is the same in both
            if regs.is_empty() {
                continue;
            }

            let regs = regs.into_iter().map(Into::into).collect::<Vec<WebauthnRegistration>>();
            complete &= webauthn_factor.convert_data(&serde_json::to_string(&regs)?, conn)?;
        }

        Ok(complete)
    }
}

#[derive(Clone, Debug, DieselNewType, FromForm, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TwoFactorId(String);

#[derive(Deserialize)]
pub struct WebauthnRegistrationV3 {
    pub id: i32,
    pub name: String,
    pub migrated: bool,
    pub credential: CredentialV3,
}

impl From<WebauthnRegistrationV3> for WebauthnRegistration {
    fn from(value: WebauthnRegistrationV3) -> Self {
        Self {
            id: value.id,
            name: value.name,
            migrated: value.migrated,
            credential: Credential::from(value.credential).into(),
        }
    }
}

/// Keys as older versions stored them, and what they become. The public key is from the tests of webauthn-rs.
#[cfg(test)]
pub mod fixtures {
    use data_encoding::{BASE64URL_NOPAD, HEXLOWER};

    use super::*;

    const X: &str = "c27e7f6dfc178315fc06df632cfe8c1be6115e05851c68299045ab95a11ac8f3";
    const Y: &str = "8f7bb79c18b215f8759fa245ab34bcfc1a3b062f675c133a7567f900db085fc4";

    fn bytes(hex: &str) -> Vec<u8> {
        HEXLOWER.decode(hex.as_bytes()).unwrap()
    }

    fn base64(hex: &str) -> String {
        BASE64URL_NOPAD.encode(&bytes(hex))
    }

    pub fn u2f() -> Value {
        json!([{
            "id": 3,
            "name": "synthetic U2F key",
            "reg": {
                "keyHandle": [1, 2, 3],
                "pubKey": ([vec![4], bytes(X), bytes(Y)].concat()),
                "attestationCert": [7, 8],
                "deviceName": null,
            },
            "counter": 41,
            "compromised": false,
            "migrated": null,
        }])
    }

    /// The U2F registration stays, so that an older version still has it.
    pub fn migrated_u2f() -> Value {
        let mut regs = u2f();
        regs[0]["migrated"] = true.into();
        regs
    }

    fn cose_key() -> Value {
        json!({"type_": "ES256", "key": {"EC_EC2": {"curve": "SECP256R1", "x": base64(X), "y": base64(Y)}}})
    }

    fn passkey(cred_id: &str, counter: u32, user_verified: bool, policy: &str) -> Value {
        json!({"cred": {
            "cred_id": cred_id,
            "cred": cose_key(),
            "counter": counter,
            "transports": null,
            "user_verified": user_verified,
            "backup_eligible": false,
            "backup_state": false,
            "registration_policy": policy,
            "extensions": {
                "cred_protect": "NotRequested",
                "hmac_create_secret": "NotRequested",
                "appid": "NotRequested",
                "cred_props": "NotRequested",
            },
            "attestation": {"data": "None", "metadata": "None"},
            "attestation_format": "none",
        }})
    }

    pub fn from_u2f() -> Value {
        json!([{
            "id": 3,
            "name": "synthetic U2F key",
            "migrated": true,
            "credential": passkey("AQID", 41, false, "discouraged"),
        }])
    }

    /// As version 3 of webauthn-rs had it
    pub fn v3() -> Value {
        json!([{
            "id": 1,
            "name": "synthetic key",
            "migrated": false,
            "credential": {
                "cred_id": "BAUG",
                "cred": cose_key(),
                "counter": 17,
                "verified": true,
                "registration_policy": "preferred",
            },
        }])
    }

    pub fn from_v3() -> Value {
        json!([{
            "id": 1,
            "name": "synthetic key",
            "migrated": false,
            "credential": passkey("BAUG", 17, true, "preferred"),
        }])
    }

    pub fn insert(conn: &mut DbConnInner, user: &str, atype: TwoFactorType, data: &Value) -> TwoFactor {
        let factor = TwoFactor::new(user.to_owned().into(), atype, data.to_string());
        diesel::insert_into(twofactor::table).values(&factor).execute(conn).unwrap();
        factor
    }

    pub fn rows(user: &str, conn: &mut DbConnInner) -> Vec<(i32, Value)> {
        twofactor::table
            .filter(twofactor::user_uuid.eq(user))
            .select((twofactor::atype, twofactor::data))
            .order(twofactor::atype)
            .load::<(i32, String)>(conn)
            .unwrap()
            .into_iter()
            .map(|(atype, data)| (atype, serde_json::from_str(&data).unwrap()))
            .collect()
    }

    fn all(conn: &mut DbConnInner) -> Vec<(String, String)> {
        twofactor::table.select((twofactor::uuid, twofactor::data)).order(twofactor::uuid).load(conn).unwrap()
    }

    /// Converts keys that are stored in `conn`, which doesn't check the accounts that they belong to.
    pub fn assert_converts_once(conn: &mut DbConnInner) {
        use TwoFactorType::{U2f, Webauthn};
        insert(conn, "u2f", U2f, &u2f());
        insert(conn, "u2f without any since", U2f, &u2f());
        insert(conn, "u2f without any since", Webauthn, &json!([]));
        insert(conn, "u2f and webauthn", U2f, &u2f());
        let kept = insert(conn, "u2f and webauthn", Webauthn, &v3());

        TwoFactor::migrate_u2f_to_webauthn(conn).unwrap();
        TwoFactor::migrate_credential_to_passkey(conn).unwrap();

        for user in ["u2f", "u2f without any since"] {
            assert_eq!(rows(user, conn), [(4, migrated_u2f()), (7, from_u2f())], "{user}");
        }
        assert_eq!(rows("u2f and webauthn", conn), [(4, u2f()), (7, from_v3())]);

        // Again, nothing changes
        let converted = all(conn);
        assert!(converted.iter().any(|(uuid, _)| *uuid == kept.uuid.0));
        TwoFactor::migrate_u2f_to_webauthn(conn).unwrap();
        TwoFactor::migrate_credential_to_passkey(conn).unwrap();
        assert_eq!(all(conn), converted);
    }
}

#[cfg(all(test, sqlite))]
mod tests {
    use diesel::connection::SimpleConnection;

    use super::{fixtures::rows, *};
    use crate::db::test_db;

    #[test]
    fn conversions_of_old_keys() {
        test_db::run(async |db| {
            db.conn()
                .run(|conn| {
                    // The accounts aren't needed for this
                    conn.batch_execute("PRAGMA foreign_keys = OFF").unwrap();
                    fixtures::assert_converts_once(conn);
                })
                .await;
        });
    }

    /// An account whose second write fails keeps its U2F keys as they were, so that the next start converts them.
    #[test]
    fn a_conversion_is_all_or_nothing() {
        test_db::run(async |db| {
            db.conn()
                .run(|conn| {
                    conn.batch_execute(
                        "PRAGMA foreign_keys = OFF;
                        CREATE TRIGGER refuse BEFORE INSERT ON twofactor WHEN NEW.atype = 7
                        BEGIN SELECT RAISE(ABORT, 'refused'); END",
                    )
                    .unwrap();
                    fixtures::insert(conn, "u2f", TwoFactorType::U2f, &fixtures::u2f());
                    TwoFactor::migrate_u2f_to_webauthn(conn).unwrap_err();
                    assert_eq!(rows("u2f", conn), [(4, fixtures::u2f())]);
                    conn.batch_execute("DROP TRIGGER refuse").unwrap();
                    TwoFactor::migrate_u2f_to_webauthn(conn).unwrap();
                    assert_eq!(rows("u2f", conn), [(4, fixtures::migrated_u2f()), (7, fixtures::from_u2f())]);
                })
                .await;
        });
    }

    /// What another server has changed or deleted since the row was loaded stands.
    #[test]
    fn data_is_only_replaced_if_it_is_unchanged() {
        test_db::run(async |db| {
            let conn = db.conn();
            let loaded = conn
                .run(|conn| {
                    conn.batch_execute("PRAGMA foreign_keys = OFF").unwrap();
                    fixtures::insert(conn, "user", TwoFactorType::Webauthn, &fixtures::v3())
                })
                .await;
            assert!(loaded.replace_data(&loaded.data, "[1]", &conn).await.unwrap());
            assert!(!loaded.replace_data(&loaded.data, "[2]", &conn).await.unwrap());
            assert_eq!(conn.run(|conn| rows("user", conn)).await, [(7, json!([1]))]);
            conn.run(|conn| diesel::delete(twofactor::table).execute(conn).unwrap()).await;
            assert!(!loaded.replace_data(&loaded.data, "[3]", &conn).await.unwrap());
            assert_eq!(conn.run(|conn| rows("user", conn)).await, []);
        });
    }
}
