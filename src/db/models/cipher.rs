use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{NaiveDateTime, TimeDelta, Utc};
use derive_more::{AsRef, Deref, Display, From};
use diesel::prelude::*;
use serde_json::Value;

use crate::{
    CONFIG,
    api::{
        EmptyResult,
        core::{CipherData, CipherSyncData, CipherSyncType},
    },
    db::{
        DbConn, RevisionScope,
        schema::{
            ciphers, ciphers_collections, collections, collections_groups, folders, folders_ciphers, groups,
            groups_users, users_collections, users_organizations,
        },
    },
    error::{Error, MapResult},
    util::{LowerCase, convert_json_key_lcase_first},
};
use macros::UuidFromParam;

use super::{
    Archive, Attachment, CollectionCipher, CollectionId, Favorite, FolderCipher, FolderId, Group, Membership,
    MembershipStatus, OrganizationId, User, UserId, access_rank,
    organization::{ORG_ADMIN_ATYPES, custom_edit_any_collection},
};

#[derive(Identifiable, Queryable, QueryableByName, Insertable, AsChangeset)]
#[diesel(table_name = ciphers)]
#[cfg_attr(postgresql, diesel(check_for_backend(diesel::pg::Pg)))]
#[diesel(treat_none_as_null = true)]
#[diesel(primary_key(uuid))]
pub struct Cipher {
    pub uuid: CipherId,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,

    pub user_uuid: Option<UserId>,
    pub organization_uuid: Option<OrganizationId>,

    pub key: Option<String>,

    // See (v2026.7.0): https://github.com/bitwarden/server/blob/5d4461aa42cadbacfef8fe2166c5453a5c52773a/src/Core/Vault/Enums/CipherType.cs
    // Login = 1,
    // SecureNote = 2,
    // Card = 3,
    // Identity = 4,
    // SSHKey = 5
    // BankAccount = 6,
    // DriversLicense = 7,
    // Passport = 8,
    pub atype: i32,
    pub name: String,
    pub notes: Option<String>,
    pub fields: Option<String>,

    pub data: String,

    pub password_history: Option<String>,
    pub deleted_at: Option<NaiveDateTime>,
    pub reprompt: Option<i32>,
}

// OBS-01: payload-free process-local observations. OBS-02 can collect the cumulative
// counter from the rate-limited warning; restarting the process resets the counter.
static REVISION_LEAD_TOTAL: AtomicU64 = AtomicU64::new(0);
static REVISION_LEAD_LAST_WARNING: Mutex<Option<Instant>> = Mutex::new(None);

fn observe_revision_lead(stored: NaiveDateTime, now: NaiveDateTime) {
    record_revision_lead(stored.signed_duration_since(now), &REVISION_LEAD_TOTAL, &REVISION_LEAD_LAST_WARNING);
}

fn record_revision_lead(lead: TimeDelta, observations: &AtomicU64, warning_time: &Mutex<Option<Instant>>) {
    if lead <= TimeDelta::seconds(1) {
        return;
    }
    let total = observations.fetch_add(1, Ordering::Relaxed) + 1;
    let mut last = warning_time.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_none_or(|previous| previous.elapsed() >= Duration::from_secs(60)) {
        *last = Some(Instant::now());
        warn!(
            "Cipher revision exceeds the local clock by over one second: lead_ms={} revision_lead_total={total}; check clock skew or clock steps",
            lead.num_milliseconds()
        );
    }
}

/// Whether `data` is a v2 cipher blob, recognized like upstream by a top-level `format_version` key.
///
/// Ref: <https://github.com/bitwarden/server/blob/9030c42bf7d8f9ac2ff9fee85c39588d5eb81499/src/Core/Vault/Entities/Cipher.cs#L36-L41>
pub fn is_data_blob_encrypted(data: &str) -> bool {
    serde_json::from_str::<Value>(data).is_ok_and(|d| is_blob_value(&d))
}

/// [`is_data_blob_encrypted`] for `data` that was already parsed.
fn is_blob_value(data: &Value) -> bool {
    data.get("format_version").is_some()
}

pub enum RepromptType {
    None = 0,
    Password = 1,
}

/// Which access a cipher operation is authorized with.
///
/// The administrative cipher routes (`/ciphers/<id>/admin` and friends) are served by the same handlers as the
/// regular vault routes, so the handlers state which one applies. They only differ for a Custom member with Edit
/// any collection, who reaches every cipher of the organization on the administrative routes, but keeps their
/// own vault limited to the collections they are assigned to.
///
/// They also differ for the items stored only in a member's My Items collection: like upstream, members with
/// organization-wide cipher authority reach those through the administrative routes, never in their vault.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CipherAccessScope {
    User,
    OrganizationAdmin,
}

impl CipherAccessScope {
    /// Whether `member` reaches every cipher of their organization with this access.
    fn reaches_all_ciphers(self, member: &Membership) -> bool {
        match self {
            Self::User => member.has_full_access(),
            Self::OrganizationAdmin => member.can_edit_any_collection(),
        }
    }

    /// The access the v2 attachment upload asks for with `adminRequest`. The client picks it, so it grants nothing by
    /// itself: only a member who may edit any collection reaches more with the administrative one.
    pub fn requested(admin_request: Option<bool>) -> Self {
        if admin_request == Some(true) {
            Self::OrganizationAdmin
        } else {
            Self::User
        }
    }

    /// The access for a route that does not tell which one it is, from the member's own membership.
    pub fn for_member(member: Option<&Membership>) -> Self {
        if member.is_some_and(Membership::can_edit_any_collection) {
            Self::OrganizationAdmin
        } else {
            Self::User
        }
    }
}

/// Local methods
impl Cipher {
    /// Reload an existing item under its write lock. Call inside the transaction that checks
    /// access and writes it; an old model must never be upserted after a concurrent deletion.
    pub(crate) async fn lock(uuid: &CipherId, user: &UserId, conn: &DbConn) -> Result<Option<Self>, Error> {
        assert!(conn.in_transaction());
        #[cfg(postgresql)]
        let planned = conn.authority_orgs();
        #[cfg(postgresql)]
        let connection = conn;
        let cipher = db_run! { conn:
            postgresql {
                if planned.is_some() {
                    ciphers::table.find(uuid).for_update().first::<Self>(conn).optional()
                } else {
                    #[derive(QueryableByName)]
                    #[diesel(check_for_backend(diesel::pg::Pg))]
                    struct FencedCipher {
                        #[diesel(embed)]
                        cipher: Cipher,
                        #[diesel(sql_type = diesel::sql_types::Array<diesel::sql_types::Text>)]
                        authority_orgs: Vec<OrganizationId>,
                    }
                    #[derive(QueryableByName)]
                    #[diesel(check_for_backend(diesel::pg::Pg))]
                    struct Candidate {
                        #[diesel(embed)]
                        cipher: Cipher,
                        #[diesel(sql_type = diesel::sql_types::Bool)]
                        personal_locked: bool,
                        #[diesel(sql_type = diesel::sql_types::Bool)]
                        shared_candidate: bool,
                    }
                    let ids = connection.authority_cipher_ids(uuid);
                    // The personal branch never even references the membership table. If a concurrent
                    // transfer changes its predicate while we wait, no row is returned and the request aborts.
                    let candidate = diesel::sql_query(
                        "WITH selected AS MATERIALIZED (SELECT * FROM ciphers WHERE uuid = $1),
                         shared AS MATERIALIZED (SELECT EXISTS (SELECT 1 FROM ciphers planned
                             WHERE planned.uuid = ANY($3) AND planned.organization_uuid IS NOT NULL) AS needed),
                         personal AS MATERIALIZED (SELECT ciphers.* FROM ciphers, selected, shared
                             WHERE ciphers.uuid = selected.uuid AND ciphers.user_uuid = $2
                             AND ciphers.organization_uuid IS NULL AND selected.user_uuid = $2
                             AND selected.organization_uuid IS NULL AND NOT shared.needed FOR UPDATE OF ciphers)
                         SELECT personal.*, true AS personal_locked, false AS shared_candidate FROM personal
                         UNION ALL SELECT selected.*, false AS personal_locked, true AS shared_candidate
                             FROM selected, shared WHERE selected.organization_uuid IS NOT NULL OR shared.needed
                         UNION ALL SELECT selected.*, false AS personal_locked, false AS shared_candidate
                             FROM selected, shared WHERE selected.user_uuid = $2 AND selected.organization_uuid IS NULL
                             AND NOT shared.needed AND NOT EXISTS (SELECT 1 FROM personal)")
                        .bind::<diesel::sql_types::Text, _>(uuid.as_ref())
                        .bind::<diesel::sql_types::Text, _>(user.as_ref())
                        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(&ids)
                        .get_result::<Candidate>(conn).optional()?;
                    match candidate {
                        Some(candidate) if candidate.personal_locked => {
                            connection.set_personal_cipher_plan();
                            return Ok(Some(candidate.cipher));
                        }
                        Some(candidate) if !candidate.shared_candidate => {
                            // The locking predicate lost its original row. A fresh existence read
                            // preserves the missing-item result after deletion without replaying any write.
                            if ciphers::table.find(uuid).select(ciphers::uuid)
                                .first::<CipherId>(conn).optional()?.is_none() {
                                return Ok(None);
                            }
                            // An ownership transfer needs a new transaction and authority lock plan.
                            return Err(diesel::result::Error::DatabaseError(
                                diesel::result::DatabaseErrorKind::SerializationFailure,
                                Box::new("Cipher ownership changed during lock acquisition".to_owned())));
                        }
                        None => return Ok(None),
                        Some(_) => {}
                    }
                    let row = diesel::sql_query(
                        "WITH authority AS MATERIALIZED (SELECT uuid, org_uuid FROM users_organizations
                         WHERE user_uuid = $1 AND EXISTS (SELECT 1 FROM ciphers WHERE uuid = ANY($2)
                         AND organization_uuid IS NOT NULL) ORDER BY uuid FOR NO KEY UPDATE)
                         SELECT item.*, COALESCE(fence.authority_orgs, '{}'::text[]) AS authority_orgs
                         FROM (SELECT count(*) AS n, array_agg(org_uuid) AS authority_orgs FROM authority) fence
                         CROSS JOIN LATERAL (SELECT * FROM ciphers WHERE uuid = $3 AND fence.n >= 0 FOR UPDATE) item")
                        .bind::<diesel::sql_types::Text, _>(user.as_ref())
                        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(&ids)
                        .bind::<diesel::sql_types::Text, _>(uuid.as_ref())
                        .get_result::<FencedCipher>(conn).optional()?;
                    if let Some(row) = row {
                        connection.set_authority_orgs(row.authority_orgs);
                        Ok(Some(row.cipher))
                    } else { Ok(None) }
                }
            }
            mysql { ciphers::table.find(uuid).for_update().first::<Self>(conn).optional() }
            sqlite { ciphers::table.find(uuid).first::<Self>(conn).optional() }
        }
        .map_res("Error locking cipher")?;
        if let Some(cipher) = &cipher {
            cipher.lock_access(user, conn)?;
        }
        Ok(cipher)
    }

    /// The membership fence is acquired before any cipher lock, and retained through commit.
    pub(crate) fn lock_access(&self, user: &UserId, conn: &DbConn) -> EmptyResult {
        assert!(conn.in_transaction());
        #[cfg(postgresql)]
        if crate::db::ACTIVE_DB_TYPE.get() == Some(&crate::db::DbConnType::Postgresql)
            && self
                .organization_uuid
                .as_ref()
                .is_some_and(|org| !conn.authority_orgs().is_some_and(|orgs| orgs.contains(org)))
        {
            if !conn.personal_cipher_plan() {
                err!("Cipher is not accessible. Please resync before retrying.")
            }
            return Err::<(), _>(diesel::result::Error::DatabaseError(
                diesel::result::DatabaseErrorKind::SerializationFailure,
                Box::new("Cipher ownership changed during lock acquisition".to_owned()),
            ))
            .map_res("Error locking cipher authority");
        }
        let _ = user;
        Ok(())
    }

    /// The name is set when the data is saved, since a blob-encrypted cipher has it inside `data`
    pub fn new(atype: i32) -> Self {
        let now = Utc::now().naive_utc();

        Self {
            uuid: CipherId(crate::util::get_uuid()),
            created_at: now,
            updated_at: now,

            user_uuid: None,
            organization_uuid: None,

            key: None,

            atype,
            name: String::new(),

            notes: None,
            fields: None,

            data: String::new(),
            password_history: None,
            deleted_at: None,
            reprompt: None,
        }
    }

    pub fn validate_cipher_data(cipher_data: &[CipherData]) -> EmptyResult {
        let mut validation_errors = serde_json::Map::new();
        let max_note_size = CONFIG._max_note_size();
        let max_note_size_msg =
            format!("The field Notes exceeds the maximum encrypted value length of {max_note_size} characters.");
        for (index, cipher) in cipher_data.iter().enumerate() {
            // Validate the note size and if it is exceeded return a warning
            if let Some(note) = &cipher.notes
                && note.len() > max_note_size
            {
                validation_errors
                    .insert(format!("Ciphers[{index}].Notes"), serde_json::to_value([&max_note_size_msg]).unwrap());
            }

            let is_blob = cipher.is_blob();
            if let Err(e) = cipher.validate_content(is_blob) {
                validation_errors
                    .insert(format!("Ciphers[{index}].{}", e.field), serde_json::to_value([e.message]).unwrap());
            }
            if let Err(e) = cipher.validate_type_data(is_blob) {
                validation_errors
                    .insert(format!("Ciphers[{index}].Type"), serde_json::to_value([e.message()]).unwrap());
            }

            // Validate the password history if it contains `null` values and if so, return a warning
            if let Some(Value::Array(password_history)) = &cipher.password_history {
                for pwh in password_history {
                    if let Value::Object(pwo) = pwh
                        && pwo.get("password").is_some_and(|p| !p.is_string())
                    {
                        validation_errors.insert(
                            format!("Ciphers[{index}].Notes"),
                            serde_json::to_value([
                                "The password history contains a `null` value. Only strings are allowed.",
                            ])
                            .unwrap(),
                        );
                        break;
                    }
                }
            }
        }

        if !validation_errors.is_empty() {
            let err_json = json!({
                "message": "The model state is invalid.",
                "validationErrors" : validation_errors,
                "object": "error"
            });
            err_json!(err_json, "Import validation errors")
        }

        Ok(())
    }
}

/// Database methods
impl Cipher {
    pub async fn to_json(
        &self,
        host: &str,
        user_uuid: &UserId,
        cipher_sync_data: Option<&CipherSyncData>,
        sync_type: CipherSyncType,
        conn: &DbConn,
    ) -> Result<Value, Error> {
        self.to_json_scoped(host, user_uuid, cipher_sync_data, sync_type, CipherAccessScope::User, conn).await
    }

    /// [`Cipher::to_json`] for an administrative route, telling what the member may do with the cipher there.
    pub async fn to_json_org_admin(&self, host: &str, user_uuid: &UserId, conn: &DbConn) -> Result<Value, Error> {
        self.to_json_scoped(host, user_uuid, None, CipherSyncType::User, CipherAccessScope::OrganizationAdmin, conn)
            .await
    }

    pub async fn to_json_org_admin_collections(
        &self,
        host: &str,
        user_uuid: &UserId,
        conn: &DbConn,
    ) -> Result<Value, Error> {
        self.to_json_scoped(
            host,
            user_uuid,
            None,
            CipherSyncType::Organization,
            CipherAccessScope::OrganizationAdmin,
            conn,
        )
        .await
    }

    async fn to_json_scoped(
        &self,
        host: &str,
        user_uuid: &UserId,
        cipher_sync_data: Option<&CipherSyncData>,
        sync_type: CipherSyncType,
        scope: CipherAccessScope,
        conn: &DbConn,
    ) -> Result<Value, Error> {
        use crate::util::{format_date, validate_and_format_date};

        // Parsed once, since `data` can be large and this runs for every cipher in a sync
        let type_data = serde_json::from_str::<Value>(&self.data);
        let is_blob_encrypted = type_data.as_ref().is_ok_and(is_blob_value);

        let mut attachments_json: Value = Value::Null;
        if let Some(cipher_sync_data) = cipher_sync_data {
            if let Some(attachments) = cipher_sync_data.cipher_attachments.get(&self.uuid)
                && !attachments.is_empty()
            {
                let mut attachments_json_vec = vec![];
                for attachment in attachments {
                    attachments_json_vec.push(attachment.to_json(host));
                }
                attachments_json = Value::Array(attachments_json_vec);
            }
        } else {
            let attachments = Attachment::try_find_by_cipher(&self.uuid, conn).await.map_err(Error::auth_storage)?;
            if !attachments.is_empty() {
                let mut attachments_json_vec = vec![];
                for attachment in attachments {
                    attachments_json_vec.push(attachment.to_json(host));
                }
                attachments_json = Value::Array(attachments_json_vec);
            }
        }

        // We don't need these values at all for Organizational syncs
        // Skip any other database calls if this is the case and just return false.
        let (read_only, hide_passwords, manage) = if sync_type == CipherSyncType::User {
            if let Some((ro, hp, mn)) = self.get_access_restrictions(user_uuid, scope, cipher_sync_data, conn).await {
                (ro, hp, mn)
            } else {
                error!("Cipher ownership assertion failure");
                (true, true, false)
            }
        } else {
            (false, false, false)
        };

        let fields_json: Vec<_> = self
            .fields
            .as_ref()
            .and_then(|s| {
                serde_json::from_str::<Vec<LowerCase<Value>>>(s)
                    .inspect_err(|e| warn!("Error parsing fields {e:?} for {}", self.uuid))
                    .ok()
            })
            .map_or_default(|d| {
                d.into_iter()
                    .map(|mut f| {
                        // Check if the `type` key is a number, strings break some clients
                        // The fallback type is the hidden type `1`. this should prevent accidental data disclosure
                        // If not try to convert the string value to a number and fallback to `1`
                        // If it is both not a number and not a string, fallback to `1`
                        match f.data.get("type") {
                            Some(t) if t.is_number() => {}
                            Some(t) if t.is_string() => {
                                let type_num = &t.as_str().unwrap_or("1").parse::<u8>().unwrap_or(1);
                                f.data["type"] = json!(type_num);
                            }
                            _ => {
                                f.data["type"] = json!(1);
                            }
                        }
                        f.data
                    })
                    .collect()
            });

        let password_history_json: Vec<_> = self
            .password_history
            .as_ref()
            .and_then(|s| {
                serde_json::from_str::<Vec<LowerCase<Value>>>(s)
                    .inspect_err(|e| warn!("Error parsing password history {e:?} for {}", self.uuid))
                    .ok()
            })
            .map_or_default(|d| {
                // Check every password history item if they are valid and return it.
                // If a password field has the type `null` skip it, it breaks newer Bitwarden clients
                // A second check is done to verify the lastUsedDate exists and is a valid DateTime string, if not the epoch start time will be used
                d.into_iter()
                    .filter_map(|d| match d.data.get("password") {
                        Some(p) if p.is_string() => Some(d.data),
                        _ => None,
                    })
                    .map(|mut d| {
                        let lud = if let Some(l) = d.get("lastUsedDate").and_then(|l| l.as_str()) {
                            validate_and_format_date(l)
                        } else {
                            "1970-01-01T00:00:00.000000Z".to_owned()
                        };
                        d["lastUsedDate"] = json!(lud);
                        d
                    })
                    .collect()
            });

        // Like upstream, fields and password history stored as NULL are sent as null, not `[]`
        let fields_json = self.fields.is_some().then_some(fields_json);
        let password_history_json = self.password_history.is_some().then_some(password_history_json);

        let collection_ids = if let Some(cipher_sync_data) = cipher_sync_data {
            cipher_sync_data.cipher_collections.get(&self.uuid).map_or_default(Cow::from)
        } else if scope == CipherAccessScope::User {
            // Like the sync and upstream's CollectionCipher_ReadByUserIdCipherId, the read only ones as well
            Cow::from(self.try_get_accessible_collections(user_uuid.clone(), conn).await.map_err(Error::auth_storage)?)
        } else {
            Cow::from(self.get_admin_collections(user_uuid.clone(), scope, conn).await)
        };

        // There are three types of cipher response models in upstream
        // Bitwarden: "cipherMini", "cipher", and "cipherDetails" (in order
        // of increasing level of detail). vaultwarden currently only
        // supports the "cipherDetails" type, though it seems like the
        // Bitwarden clients will ignore extra fields.
        //
        // Ref: https://github.com/bitwarden/server/blob/9ebe16587175b1c0e9208f84397bb75d0d595510/src/Api/Vault/Models/Response/CipherResponseModel.cs#L14
        let mut json_object = json!({
            "object": "cipherDetails",
            "id": self.uuid,
            "type": self.atype,
            "creationDate": format_date(&self.created_at),
            "revisionDate": format_date(&self.updated_at),
            "deletedDate": self.deleted_at.map_or(Value::Null, |d| Value::String(format_date(&d))),
            "reprompt": self.reprompt.filter(|r| *r == RepromptType::None as i32 || *r == RepromptType::Password as i32).unwrap_or(RepromptType::None as i32),
            "organizationId": self.organization_uuid,
            "key": self.key,
            "attachments": attachments_json,
            // We have UseTotp set to true by default within the Organization model.
            // This variable together with UsersGetPremium is used to show or hide the TOTP counter.
            "organizationUseTotp": true,

            // This field is specific to the cipherDetails type.
            "collectionIds": collection_ids,

            "name": self.name,
            "notes": self.notes,
            "fields": fields_json,

            "passwordHistory": password_history_json,

            // All Cipher types are included by default as null, but only the matching one will be populated
            "login": null,
            "secureNote": null,
            "card": null,
            "identity": null,
            "sshKey": null,
            "bankAccount": null,
            "driversLicense": null,
            "passport": null,
        });

        // These values are only needed for user/default syncs
        // Not during an organizational sync like `get_org_details`
        // Skip adding these fields in that case
        if sync_type == CipherSyncType::User {
            json_object["folderId"] = json!(if let Some(cipher_sync_data) = cipher_sync_data {
                cipher_sync_data.cipher_folders.get(&self.uuid).cloned()
            } else {
                self.get_folder_uuid(user_uuid, conn).await.map_err(Error::auth_storage)?
            });
            json_object["favorite"] = json!(if let Some(cipher_sync_data) = cipher_sync_data {
                cipher_sync_data.cipher_favorites.contains(&self.uuid)
            } else {
                Favorite::try_is_favorite(&self.uuid, user_uuid, conn).await.map_err(Error::auth_storage)?
            });
            json_object["archivedDate"] = json!(if let Some(cipher_sync_data) = cipher_sync_data {
                cipher_sync_data.cipher_archives.get(&self.uuid).map_or(Value::Null, |d| Value::String(format_date(d)))
            } else {
                Archive::get_archived_at(&self.uuid, user_uuid, conn)
                    .await
                    .map_err(Error::auth_storage)?
                    .map_or(Value::Null, |d| Value::String(format_date(&d)))
            });
            // These values are true by default, but can be false if the
            // cipher belongs to a collection or group where the org owner has enabled
            // the "Read Only" or "Hide Passwords" restrictions for the user.
            json_object["edit"] = json!(!read_only);
            json_object["viewPassword"] = json!(!hide_passwords);
            // The new key used by clients since v2025.6.0, like upstream's NormalCipherPermissions.CanDelete
            json_object["permissions"] = json!({
                "delete": !read_only || manage,
                "restore": !read_only || manage,
            });
        }

        let key = match self.atype {
            1 => "login",
            2 => "secureNote",
            3 => "card",
            4 => "identity",
            5 => "sshKey",
            6 => "bankAccount",
            7 => "driversLicense",
            8 => "passport",
            _ => err!(format!("Cipher {} has an invalid type {}", self.uuid, self.atype)),
        };

        if is_blob_encrypted {
            // Like upstream, sent as-is with the structured fields null
            json_object["data"] = json!(self.data);
            json_object["name"] = Value::Null;
        } else {
            json_object[key] = self.legacy_type_data_json(type_data);
        }
        Ok(json_object)
    }

    /// The per-type data of a legacy cipher, with fixups for values known to break clients.
    fn legacy_type_data_json(&self, type_data: Result<Value, serde_json::Error>) -> Value {
        use crate::util::validate_and_format_date;

        // Get the type_data or a default to an empty json object '{}'.
        // If not passing an empty object, mobile clients will crash.
        let mut type_data_json = if let Ok(data @ Value::Object(_)) = type_data {
            convert_json_key_lcase_first(data)
        } else {
            warn!("Error parsing data field for {}", self.uuid);
            Value::Object(serde_json::Map::new())
        };

        // NOTE: This was marked as *Backwards Compatibility Code*, but as of January 2021 this is still being used by upstream
        // Set the first element of the Uris array as Uri, this is needed several (mobile) clients.
        if self.atype == 1 {
            // Upstream always has an `uri` key/value
            type_data_json["uri"] = Value::Null;
            if let Some(uris) = type_data_json["uris"].as_array_mut()
                && !uris.is_empty()
            {
                // Fix uri match values first, they are only allowed to be a number or null
                // If it is a string, convert it to an int or null if that fails
                for uri in &mut *uris {
                    if uri["match"].is_string() {
                        let match_value = match uri["match"].as_str().unwrap_or_default().parse::<u8>() {
                            Ok(n) => json!(n),
                            _ => Value::Null,
                        };
                        uri["match"] = match_value;
                    }
                }
                type_data_json["uri"] = uris[0]["uri"].clone();
            }

            // Check if `passwordRevisionDate` is a valid date, else convert it
            if let Some(pw_revision) = type_data_json["passwordRevisionDate"].as_str() {
                type_data_json["passwordRevisionDate"] = json!(validate_and_format_date(pw_revision));
            }
        }

        // Fix secure note issues when data is invalid
        // This breaks at least the native mobile clients
        if self.atype == 2 {
            match type_data_json {
                Value::Object(ref t) if t.get("type").is_some_and(Value::is_number) => {}
                _ => {
                    type_data_json = json!({"type": 0});
                }
            }
        }

        // Fix invalid SSH Entries
        // This breaks at least the native mobile client if invalid
        // The only way to fix this is by setting type_data_json to `null`
        // Opening this ssh-key in the mobile client will probably crash the client, but you can edit, save and afterwards delete it
        if self.atype == 5
            && (type_data_json["keyFingerprint"].as_str().is_none_or(str::is_empty)
                || type_data_json["privateKey"].as_str().is_none_or(str::is_empty)
                || type_data_json["publicKey"].as_str().is_none_or(str::is_empty))
        {
            warn!("Error parsing ssh-key, mandatory fields are invalid for {}", self.uuid);
            type_data_json = Value::Null;
        }

        type_data_json
    }

    pub async fn revision_users(&self, conn: &DbConn) -> QueryResult<Vec<UserId>> {
        if let Some(user_uuid) = &self.user_uuid {
            return Ok(vec![user_uuid.clone()]);
        }
        let Some(org_uuid) = &self.organization_uuid else {
            return Ok(Vec::new());
        };

        // My Items-only ciphers belong in the owner's revision stream, even if other members have
        // organization-wide access.
        if let Some(owners) = CollectionCipher::try_find_my_items_owners_if_only(&self.uuid, conn).await? {
            return Membership::confirmed_revision_users(owners.into_iter().collect(), org_uuid, conn).await;
        }

        let mut users = Membership::revision_users_by_cipher_and_org(&self.uuid, org_uuid, conn).await?;
        if CONFIG.org_groups_enabled() {
            users.extend(Membership::revision_users_by_cipher_and_org_with_group(&self.uuid, org_uuid, conn).await?);
            // Members with both kinds of access are told once
            User::sort_revision_users(&mut users);
        }
        Ok(users)
    }

    pub async fn revise_users(&self, conn: &DbConn) -> Result<Vec<UserId>, Error> {
        let users = self.revision_users(conn).await.map_res("Error resolving cipher revision recipients")?;
        User::try_update_uuid_revisions(&users, conn).await?;
        Ok(users)
    }

    pub async fn save(&mut self, conn: &DbConn) -> Result<Vec<UserId>, Error> {
        conn.transaction(RevisionScope::for_cipher(self, None), async || {
            let users = self.revise_users(conn).await?;
            self.save_row(conn).await?;
            Ok(users)
        })
        .await
    }

    fn advance_revision(&mut self) {
        // The wire revision must change even for two writes in the same millisecond or a slow clock.
        let now = Utc::now().naive_utc();
        observe_revision_lead(self.updated_at, now);
        self.updated_at = now.max(
            chrono::DateTime::from_timestamp_millis(self.updated_at.and_utc().timestamp_millis() + 1)
                .expect("cipher revision is in range")
                .naive_utc(),
        );
    }

    /// Only what is encrypted, in the transaction of a key rotation. Nothing happens if the item is gone, or isn't a personal
    /// one of the same user anymore.
    pub async fn rotate_content(&mut self, conn: &DbConn) -> EmptyResult {
        self.advance_revision();
        conn.run(|conn| {
            diesel::update(
                ciphers::table
                    .find(&self.uuid)
                    .filter(ciphers::user_uuid.eq(&self.user_uuid))
                    .filter(ciphers::organization_uuid.is_null()),
            )
            .set((
                ciphers::updated_at.eq(self.updated_at),
                ciphers::key.eq(&self.key),
                ciphers::name.eq(&self.name),
                ciphers::notes.eq(&self.notes),
                ciphers::fields.eq(&self.fields),
                ciphers::data.eq(&self.data),
                ciphers::password_history.eq(&self.password_history),
                ciphers::reprompt.eq(self.reprompt),
            ))
            .execute(conn)
            .map_res("Error saving cipher")
        })
        .await
    }

    pub async fn save_row(&mut self, conn: &DbConn) -> EmptyResult {
        self.advance_revision();

        db_run! { conn:
            mysql {
                diesel::insert_into(ciphers::table)
                    .values(&*self)
                    .on_conflict(diesel::dsl::DuplicatedKeys)
                    .do_update()
                    .set(&*self)
                    .execute(conn)
                    .map_res("Error saving cipher")
            }
            postgresql, sqlite {
                diesel::insert_into(ciphers::table)
                    .values(&*self)
                    .on_conflict(ciphers::uuid)
                    .do_update()
                    .set(&*self)
                    .execute(conn)
                    .map_res("Error saving cipher")
            }
        }
    }

    pub async fn delete(&self, conn: &DbConn) -> Result<Vec<UserId>, Error> {
        let (users, attachments) =
            conn.transaction(RevisionScope::for_cipher(self, None), async || self.delete_rows(conn).await).await?;
        Self::delete_attachment_files(attachments).await?;
        Ok(users)
    }

    pub(crate) async fn delete_attachment_files(attachments: Vec<Attachment>) -> EmptyResult {
        let mut result = Ok(());
        for attachment in attachments {
            result = result.and(attachment.delete_file().await);
        }
        result
    }

    pub(crate) async fn delete_rows(&self, conn: &DbConn) -> Result<(Vec<UserId>, Vec<Attachment>), Error> {
        let users = self.revise_users(conn).await?;
        db_run! { conn:
            mysql, postgresql {
                ciphers::table.find(&self.uuid).select(ciphers::uuid).for_update().first::<CipherId>(conn)
                    .optional().map(|_| ())
            }
            sqlite { let _ = conn; QueryResult::Ok(()) }
        }
        .map_res("Error locking cipher for deletion")?;
        let attachments = self.delete_locked_rows(conn).await?;
        Ok((users, attachments))
    }

    /// The parent is already locked and its recipient revisions have been queued by the caller.
    async fn delete_locked_rows(&self, conn: &DbConn) -> Result<Vec<Attachment>, Error> {
        assert!(conn.in_transaction());
        FolderCipher::delete_all_by_cipher(&self.uuid, conn).await?;
        CollectionCipher::delete_all_by_cipher(&self.uuid, conn).await?;
        let attachments =
            Attachment::try_find_by_cipher(&self.uuid, conn).await.map_res("Error reading attachments for deletion")?;
        for attachment in &attachments {
            attachment.delete_row(conn).await?;
        }
        Favorite::delete_all_by_cipher(&self.uuid, conn).await?;
        Archive::delete_all_by_cipher(&self.uuid, conn).await?;

        let () = conn
            .run(|conn| {
                diesel::delete(ciphers::table.filter(ciphers::uuid.eq(&self.uuid)))
                    .execute(conn)
                    .map_res("Error deleting cipher")
            })
            .await?;
        Ok(attachments)
    }

    pub async fn delete_all_by_organization(org_uuid: &OrganizationId, conn: &DbConn) -> EmptyResult {
        // TODO: Optimize this by executing a DELETE directly on the database, instead of first fetching.
        for cipher in Self::find_by_org(org_uuid, conn).await {
            cipher.delete(conn).await?;
        }
        Ok(())
    }

    /// Purges the organization vault like upstream's `Cipher_DeleteByOrganizationId`: the items stored in a
    /// member's My Items collection are kept, they are only removed from the shared collections. Commit the SQL
    /// changes before deleting attachment files so slow object storage does not hold database locks.
    pub async fn purge_organization(
        org_uuid: &OrganizationId,
        actor: &UserId,
        conn: &DbConn,
    ) -> Result<Vec<Attachment>, Error> {
        #[cfg(postgresql)]
        let postgres = crate::db::ACTIVE_DB_TYPE.get() == Some(&crate::db::DbConnType::Postgresql);
        #[cfg(not(postgresql))]
        let postgres = false;
        let attachments = conn
            .transaction(RevisionScope::OrganizationPurge(org_uuid.clone(), actor.clone()), async || {
                if !Membership::lock_by_user_and_org(actor, org_uuid, conn).await?.is_some_and(|member| {
                    member.status == MembershipStatus::Confirmed as i32 && member.atype == super::MembershipType::Owner
                }) {
                    err!("You don't have permission to purge the organization vault")
                }
                let ciphers = Self::lock_purge_snapshot(org_uuid, actor, conn).await?;
                // Read My Items assignments only after item locks protect their collection changes.
                let my_items = CollectionCipher::find_my_items_by_org(org_uuid, conn).await;
                let mut attachments = Vec::new();
                let mut protected = Vec::new();
                for cipher in ciphers {
                    if my_items.contains_key(&cipher.uuid) {
                        protected.push(cipher.uuid);
                    } else {
                        let files = if postgres {
                            cipher.revise_users(conn).await?;
                            cipher.delete_locked_rows(conn).await?
                        } else {
                            cipher.delete_rows(conn).await?.1
                        };
                        attachments.extend(files);
                    }
                }

                let snapshot = postgres.then_some(protected.as_slice());
                if snapshot.map_or(!my_items.is_empty(), |ids: &[CipherId]| !ids.is_empty()) {
                    CollectionCipher::delete_shared_by_organization(org_uuid, snapshot, conn).await?;
                    let members = Membership::find_by_org(org_uuid, conn).await;
                    let users: Vec<_> = members.into_iter().map(|m| m.user_uuid).collect();
                    User::try_update_uuid_revisions(&users, conn).await?;
                }
                Ok(attachments)
            })
            .await?;
        Ok(attachments)
    }

    async fn lock_purge_snapshot(org_uuid: &OrganizationId, actor: &UserId, conn: &DbConn) -> Result<Vec<Self>, Error> {
        #[cfg(postgresql)]
        if crate::db::ACTIVE_DB_TYPE.get() == Some(&crate::db::DbConnType::Postgresql) {
            return db_run! { conn:
                postgresql {
                    ciphers::table.filter(ciphers::organization_uuid.eq(org_uuid))
                        .order(ciphers::uuid).for_update().load::<Self>(conn)
                }
                mysql, sqlite { let _ = conn; unreachable!("PostgreSQL purge snapshot") }
            }
            .map_res("Error locking organization ciphers for purge");
        }

        let mut selected = Self::find_by_org(org_uuid, conn).await;
        selected.sort_by(|a, b| a.uuid.as_ref().cmp(b.uuid.as_ref()));
        let mut ciphers = Vec::with_capacity(selected.len());
        for selected in selected {
            if let Some(cipher) = Self::lock(&selected.uuid, actor, conn).await?
                && cipher.organization_uuid.as_ref() == Some(org_uuid)
            {
                ciphers.push(cipher);
            }
        }
        Ok(ciphers)
    }

    pub async fn delete_all_by_user(user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        for cipher in Self::find_owned_by_user(user_uuid, conn).await {
            cipher.delete(conn).await?;
        }
        Ok(())
    }

    /// Purge all ciphers that are old enough to be auto-deleted.
    pub async fn purge_trash(conn: &DbConn) {
        let Some(auto_delete_days) = CONFIG.trash_auto_delete_days().filter(|&d| d != 0) else {
            debug!("trash_auto_delete_days is not configured or set to 0, skipping");
            return;
        };

        let Some(days) = TimeDelta::try_days(i64::from(auto_delete_days)) else {
            error!("Unable to calculate auto delete days!");
            return;
        };
        let now = crate::jobs::now().naive_utc();
        let Some(dt) = now.checked_sub_signed(days) else {
            error!("Unable to calculate trash purge date!");
            return;
        };
        for listed in Self::find_deleted_before(&dt, conn).await {
            let result = conn
                .transaction(RevisionScope::for_cipher(&listed, None), async || {
                    let actor = listed.user_uuid.clone().unwrap_or_else(|| String::new().into());
                    let Some(current) = Self::lock(&listed.uuid, &actor, conn).await? else {
                        return Ok(Vec::new());
                    };
                    if current.deleted_at.is_none_or(|deleted| deleted >= dt) {
                        return Ok(Vec::new());
                    }
                    let (_, attachments) = current.delete_rows(conn).await?;
                    Ok(attachments)
                })
                .await;
            match result {
                Ok(attachments) => {
                    if let Err(error) = Self::delete_attachment_files(attachments).await {
                        warn!("Scheduled cipher byte cleanup failed: {error}");
                    }
                }
                Err(error) => warn!("Scheduled cipher deletion failed: {error}"),
            }
        }
    }

    pub async fn move_to_folder(
        &self,
        folder_uuid: Option<FolderId>,
        user_uuid: &UserId,
        conn: &DbConn,
    ) -> EmptyResult {
        conn.transaction(RevisionScope::user(user_uuid), async || {
            User::try_update_uuid_revision(user_uuid, conn).await?;
            self.move_to_folder_without_revision_update(folder_uuid, user_uuid, conn).await
        })
        .await
    }

    /// Same as `move_to_folder`, but the caller is responsible for updating the user's revision.
    pub async fn move_to_folder_without_revision_update(
        &self,
        folder_uuid: Option<FolderId>,
        user_uuid: &UserId,
        conn: &DbConn,
    ) -> EmptyResult {
        match (self.get_folder_uuid(user_uuid, conn).await.map_err(Error::auth_storage)?, folder_uuid) {
            // No changes
            (None, None) => Ok(()),
            (Some(ref old_folder), Some(ref new_folder)) if old_folder == new_folder => Ok(()),

            // Add to folder
            (None, Some(new_folder)) => FolderCipher::new(new_folder, self.uuid.clone()).save(conn).await,

            // Remove from folder
            (Some(old_folder), None) => {
                if let Some(old_folder) = FolderCipher::find_by_folder_and_cipher(&old_folder, &self.uuid, conn).await {
                    old_folder.delete(conn).await
                } else {
                    err!("Couldn't move from previous folder")
                }
            }

            // Move to another folder
            (Some(old_folder), Some(new_folder)) => {
                if let Some(old_folder) = FolderCipher::find_by_folder_and_cipher(&old_folder, &self.uuid, conn).await {
                    old_folder.delete(conn).await?;
                }
                FolderCipher::new(new_folder, self.uuid.clone()).save(conn).await
            }
        }
    }

    /// Returns whether this cipher is directly owned by the user.
    pub fn is_owned_by_user(&self, user_uuid: &UserId) -> bool {
        self.user_uuid.as_ref().is_some_and(|u| u == user_uuid)
    }

    /// Returns whether this cipher is owned by an org in which the user reaches every cipher with `scope`.
    async fn is_in_full_access_org(
        &self,
        user_uuid: &UserId,
        scope: CipherAccessScope,
        cipher_sync_data: Option<&CipherSyncData>,
        conn: &DbConn,
    ) -> bool {
        if let Some(ref org_uuid) = self.organization_uuid {
            if let Some(cipher_sync_data) = cipher_sync_data {
                if let Some(cached_member) = cipher_sync_data.members.get(org_uuid) {
                    return scope.reaches_all_ciphers(cached_member);
                }
            } else if let Some(member) = Membership::find_confirmed_by_user_and_org(user_uuid, org_uuid, conn).await {
                return scope.reaches_all_ciphers(&member);
            }
        }
        false
    }

    /// Whether the cipher is assigned to My Items collections only.
    async fn is_my_items_only(&self, cipher_sync_data: Option<&CipherSyncData>, conn: &DbConn) -> bool {
        if let Some(cipher_sync_data) = cipher_sync_data {
            cipher_sync_data.my_items_only_ciphers.contains(&self.uuid)
        } else {
            CollectionCipher::find_my_items_owners_if_only(&self.uuid, conn).await.is_some()
        }
    }

    /// Returns whether this cipher is owned by an group in which the user has full access.
    async fn is_in_full_access_group(
        &self,
        user_uuid: &UserId,
        cipher_sync_data: Option<&CipherSyncData>,
        conn: &DbConn,
    ) -> bool {
        if !CONFIG.org_groups_enabled() {
            return false;
        }
        if let Some(ref org_uuid) = self.organization_uuid {
            if let Some(cipher_sync_data) = cipher_sync_data {
                return cipher_sync_data.user_group_full_access_for_organizations.contains(org_uuid);
            }
            return Group::is_in_full_access_group(user_uuid, org_uuid, conn).await;
        }
        false
    }

    /// Returns the user's access restrictions to this cipher. A return value
    /// of None means that this cipher does not belong to the user, and is
    /// not in any collection the user has access to. Otherwise, the user has
    /// access to this cipher, and Some(read_only, hide_passwords, manage) represents
    /// the access restrictions.
    ///
    /// A cipher can be in multiple collections, and each can give access through several assignments. Like upstream's
    /// CipherDetails_ReadByUserId and CipherDetails_ReadByIdUserId, the highest ranked of them decides as a whole.
    pub async fn get_access_restrictions(
        &self,
        user_uuid: &UserId,
        scope: CipherAccessScope,
        cipher_sync_data: Option<&CipherSyncData>,
        conn: &DbConn,
    ) -> Option<(bool, bool, bool)> {
        self.get_access_grants(user_uuid, scope, cipher_sync_data, conn)
            .await?
            .into_iter()
            .max_by_key(|&access| access_rank(access))
    }

    /// The assignments that give the user access to this cipher, as (read_only, hide_passwords, manage): per collection
    /// their own, or else their groups'. `None` if they have no access.
    async fn get_access_grants(
        &self,
        user_uuid: &UserId,
        scope: CipherAccessScope,
        cipher_sync_data: Option<&CipherSyncData>,
        conn: &DbConn,
    ) -> Option<Vec<(bool, bool, bool)>> {
        if let Some(org_uuid) = self.organization_uuid.as_ref()
            && let Some(cipher_sync_data) = cipher_sync_data
            && !cipher_sync_data.members.contains_key(org_uuid)
        {
            // Cached collection rows can outlive a revoked membership. They are not effective without a confirmed
            // membership in the same organization.
            return None;
        }

        // Check whether this cipher is directly owned by the user, or is in
        // a collection that the user has full access to. If so, there are no
        // access restrictions.
        if self.is_owned_by_user(user_uuid) {
            return Some(vec![(false, false, true)]);
        }
        // Organization-wide access doesn't reach the items stored only in a member's My Items collection. Like
        // upstream, only the administrative routes open those, for members with organization-wide cipher authority,
        // which is what reaching every cipher with `CipherAccessScope::OrganizationAdmin` means.
        let reaches_org = self.is_in_full_access_org(user_uuid, scope, cipher_sync_data, conn).await;
        if (reaches_org && scope == CipherAccessScope::OrganizationAdmin)
            || ((reaches_org || self.is_in_full_access_group(user_uuid, cipher_sync_data, conn).await)
                && !self.is_my_items_only(cipher_sync_data, conn).await)
        {
            return Some(vec![(false, false, true)]);
        }

        let rows = if let Some(cipher_sync_data) = cipher_sync_data {
            let mut rows: Vec<(bool, bool, bool)> = Vec::new();
            if let Some(collections) = cipher_sync_data.cipher_collections.get(&self.uuid) {
                for collection in collections {
                    // User permissions
                    if let Some(cu) = cipher_sync_data.user_collections.get(collection) {
                        rows.push((cu.read_only, cu.hide_passwords, cu.manage));
                    // Group permissions
                    } else if let Some(cg) = cipher_sync_data.user_collections_groups.get(collection) {
                        rows.push((cg.read_only, cg.hide_passwords, cg.manage));
                    }
                }
            }
            rows
        } else {
            // Like the sync above and upstream's UserCipherDetails, per collection: the user's own assignment, or else
            // their groups' assignments
            let mut rows = self.get_user_collections_access_flags(user_uuid, conn).await;
            rows.extend(self.get_group_collections_access_flags(user_uuid, conn).await);
            rows
        };

        if rows.is_empty() {
            // This cipher isn't in any collections accessible to the user.
            return None;
        }

        Some(rows)
    }

    async fn get_user_collections_access_flags(&self, user_uuid: &UserId, conn: &DbConn) -> Vec<(bool, bool, bool)> {
        let user_uuid = user_uuid.to_string();
        conn.run(move |conn| {
            // Check whether this cipher is in any collections accessible to the
            // user. If so, retrieve the access flags for each collection.
            // The user must have a confirmed membership in the cipher's
            // organization, since users_collections rows are kept when a
            // membership is revoked or not confirmed yet.
            ciphers::table
                .filter(ciphers::uuid.eq(&self.uuid))
                .inner_join(ciphers_collections::table.on(ciphers::uuid.eq(ciphers_collections::cipher_uuid)))
                .inner_join(
                    users_organizations::table.on(ciphers::organization_uuid
                        .eq(users_organizations::org_uuid.nullable())
                        .and(users_organizations::user_uuid.eq(user_uuid))
                        .and(users_organizations::status.eq(MembershipStatus::Confirmed as i32))),
                )
                .inner_join(
                    users_collections::table.on(ciphers_collections::collection_uuid
                        .eq(users_collections::collection_uuid)
                        // Only allow collection access via the confirmed membership.
                        .and(users_organizations::user_uuid.eq(users_collections::user_uuid))),
                )
                .select((users_collections::read_only, users_collections::hide_passwords, users_collections::manage))
                .load::<(bool, bool, bool)>(conn)
                .expect("Error getting user access restrictions")
        })
        .await
    }

    async fn get_group_collections_access_flags(&self, user_uuid: &UserId, conn: &DbConn) -> Vec<(bool, bool, bool)> {
        if !CONFIG.org_groups_enabled() {
            return Vec::new();
        }
        conn.run(move |conn| {
            ciphers::table
                .filter(ciphers::uuid.eq(&self.uuid))
                .inner_join(ciphers_collections::table.on(ciphers::uuid.eq(ciphers_collections::cipher_uuid)))
                .inner_join(
                    collections_groups::table
                        .on(collections_groups::collections_uuid.eq(ciphers_collections::collection_uuid)),
                )
                .inner_join(groups_users::table.on(groups_users::groups_uuid.eq(collections_groups::groups_uuid)))
                .inner_join(
                    users_organizations::table.on(users_organizations::uuid.eq(groups_users::users_organizations_uuid)),
                )
                .inner_join(
                    groups::table.on(groups::uuid
                        .eq(collections_groups::groups_uuid)
                        .and(groups::organizations_uuid.eq(users_organizations::org_uuid))),
                )
                // Only the collections the user isn't assigned to themselves
                .left_join(
                    users_collections::table.on(users_collections::collection_uuid
                        .eq(ciphers_collections::collection_uuid)
                        .and(users_collections::user_uuid.eq(users_organizations::user_uuid))),
                )
                .filter(users_collections::user_uuid.is_null())
                .filter(users_organizations::user_uuid.eq(user_uuid))
                // Only allow group access via a confirmed membership, since
                // groups_users rows are kept when a membership is revoked.
                .filter(users_organizations::status.eq(MembershipStatus::Confirmed as i32))
                .filter(ciphers::organization_uuid.eq(users_organizations::org_uuid.nullable()))
                .select((collections_groups::read_only, collections_groups::hide_passwords, collections_groups::manage))
                .load::<(bool, bool, bool)>(conn)
                .expect("Error getting group access restrictions")
        })
        .await
    }

    /// Whether the user may edit the cipher. Like upstream's Cipher_ReadCanEditByIdUserId, any of their assignments
    /// that may write counts, not only the highest ranked one, and the manage option doesn't by itself.
    pub async fn is_write_accessible_to_user(
        &self,
        user_uuid: &UserId,
        scope: CipherAccessScope,
        conn: &DbConn,
    ) -> bool {
        self.get_access_grants(user_uuid, scope, None, conn)
            .await
            .is_some_and(|grants| grants.iter().any(|&(read_only, _, _)| !read_only))
            && !self.is_personal_to_another_member(user_uuid, conn).await
    }

    /// Whether the user may delete or restore the cipher, like upstream's NormalCipherPermissions.CanDelete with Limit
    /// item deletion off, as the clients are told: the highest ranked assignment may manage or edit it.
    pub async fn is_deletable_by_user(&self, user_uuid: &UserId, scope: CipherAccessScope, conn: &DbConn) -> bool {
        self.get_access_restrictions(user_uuid, scope, None, conn)
            .await
            .is_some_and(|(read_only, _hide_passwords, manage)| !read_only || manage)
            && !self.is_personal_to_another_member(user_uuid, conn).await
    }

    /// Whether the cipher is only in another member's My Items, as in upstream's
    /// `AnyCipherIsPersonalToAnotherMemberAsync`. The administrative routes read those too, but only their owner may
    /// change, share, delete or restore them.
    pub async fn is_personal_to_another_member(&self, user_uuid: &UserId, conn: &DbConn) -> bool {
        CollectionCipher::find_my_items_owners_if_only(&self.uuid, conn)
            .await
            .is_some_and(|owners| owners.iter().any(|owner| owner != user_uuid))
    }

    // used for checking if collection can be edited (only if user has access to a collection they
    // can write to and also passwords are not hidden to prevent privilege escalation), like upstream's
    // `/ciphers/{id}/shared-folders_v2`: one assignment writes, and the highest ranked one shows the passwords
    pub async fn is_in_editable_collection_by_user(
        &self,
        user_uuid: &UserId,
        scope: CipherAccessScope,
        conn: &DbConn,
    ) -> bool {
        self.get_access_grants(user_uuid, scope, None, conn).await.is_some_and(|grants| {
            grants.iter().any(|&(read_only, _, _)| !read_only)
                && grants
                    .iter()
                    .max_by_key(|&&access| access_rank(access))
                    .is_some_and(|&(_read_only, hide_passwords, _manage)| !hide_passwords)
        })
    }

    pub async fn is_accessible_to_user(&self, user_uuid: &UserId, scope: CipherAccessScope, conn: &DbConn) -> bool {
        self.get_access_restrictions(user_uuid, scope, None, conn).await.is_some()
    }

    // Returns whether this cipher is a favorite of the specified user.

    // Sets whether this cipher is a favorite of the specified user.
    pub async fn set_favorite(&self, favorite: Option<bool>, user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        match favorite {
            None => Ok(()), // No change requested.
            Some(status) => Favorite::set_favorite(status, &self.uuid, user_uuid, conn).await,
        }
    }

    pub async fn set_archived_at(&self, archived_at: NaiveDateTime, user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        Archive::save(user_uuid, &self.uuid, archived_at, conn).await
    }

    pub async fn unarchive(&self, user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        Archive::delete_by_cipher(user_uuid, &self.uuid, conn).await
    }

    async fn get_folder_uuid(&self, user_uuid: &UserId, conn: &DbConn) -> QueryResult<Option<FolderId>> {
        conn.run(move |conn| {
            folders_ciphers::table
                .inner_join(folders::table)
                .filter(folders::user_uuid.eq(&user_uuid))
                .filter(folders_ciphers::cipher_uuid.eq(&self.uuid))
                .select(folders_ciphers::folder_uuid)
                .first::<FolderId>(conn)
                .optional()
        })
        .await
    }

    pub async fn find_by_uuid(uuid: &CipherId, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_uuid(uuid, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_uuid(uuid: &CipherId, conn: &DbConn) -> QueryResult<Option<Self>> {
        conn.run(move |conn| ciphers::table.filter(ciphers::uuid.eq(uuid)).first::<Self>(conn).optional()).await
    }

    pub async fn find_by_uuid_and_org(
        cipher_uuid: &CipherId,
        org_uuid: &OrganizationId,
        conn: &DbConn,
    ) -> Option<Self> {
        conn.run(move |conn| {
            ciphers::table
                .filter(ciphers::uuid.eq(cipher_uuid))
                .filter(ciphers::organization_uuid.eq(org_uuid))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    // Find all ciphers accessible or visible to the specified user.
    //
    // "Accessible" means the user has read access to the cipher, either via
    // direct ownership, collection or via group access.
    //
    // "Visible" usually means the same as accessible, except when an org
    // owner/admin sets their account or group to have access to only selected
    // collections in the org (presumably because they aren't interested in
    // the other collections in the org). In this case, if `visible_only` is
    // true, then the non-interesting ciphers will not be returned. As a
    // result, those ciphers will not appear in "My Vault" for the org
    // owner/admin, but they can still be accessed via the org vault view.
    pub async fn find_by_user(
        user_uuid: &UserId,
        visible_only: bool,
        cipher_uuids: &Vec<CipherId>,
        conn: &DbConn,
    ) -> Vec<Self> {
        Self::try_find_by_user(user_uuid, visible_only, cipher_uuids, conn).await.expect("Error loading ciphers")
    }

    pub(crate) async fn try_find_by_user(
        user_uuid: &UserId,
        visible_only: bool,
        cipher_uuids: &Vec<CipherId>,
        conn: &DbConn,
    ) -> QueryResult<Vec<Self>> {
        // access_all and admin rights don't reach the items stored only in another member's My Items collection
        if CONFIG.org_groups_enabled() {
            conn.run(move |conn| {
                let mut query = ciphers::table
                    .left_join(ciphers_collections::table.on(ciphers::uuid.eq(ciphers_collections::cipher_uuid)))
                    .left_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                    .left_join(
                        users_organizations::table.on(ciphers::organization_uuid
                            .eq(users_organizations::org_uuid.nullable())
                            .and(users_organizations::user_uuid.eq(user_uuid))
                            .and(users_organizations::status.eq(MembershipStatus::Confirmed as i32))),
                    )
                    .left_join(
                        users_collections::table.on(ciphers_collections::collection_uuid
                            .eq(users_collections::collection_uuid)
                            // Ensure that users_collections::user_uuid is NULL for unconfirmed users.
                            .and(users_organizations::user_uuid.eq(users_collections::user_uuid))),
                    )
                    .left_join(
                        groups_users::table.on(groups_users::users_organizations_uuid.eq(users_organizations::uuid)),
                    )
                    .left_join(
                        groups::table.on(groups::uuid
                            .eq(groups_users::groups_uuid)
                            // Ensure that group and membership belong to the same org
                            .and(groups::organizations_uuid.eq(users_organizations::org_uuid))),
                    )
                    .left_join(
                        collections_groups::table.on(collections_groups::collections_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(collections_groups::groups_uuid.eq(groups::uuid))),
                    )
                    .filter(ciphers::user_uuid.eq(user_uuid)) // Cipher owner
                    .or_filter(users_organizations::access_all.eq(true).and(collections::default_user_uuid.is_null())) // access_all in org
                    .or_filter(users_collections::user_uuid.eq(user_uuid)) // Access to collection
                    .or_filter(groups::access_all.eq(true).and(collections::default_user_uuid.is_null())) // Access via groups
                    .or_filter(collections_groups::collections_uuid.is_not_null()) // Access via groups
                    .into_boxed();

                if !visible_only {
                    query = query.or_filter(
                        users_organizations::atype
                            .eq_any(ORG_ADMIN_ATYPES) // Org admin/owner
                            .and(collections::default_user_uuid.is_null()),
                    );
                }

                // Only filter for one specific cipher
                if !cipher_uuids.is_empty() {
                    query = query.filter(ciphers::uuid.eq_any(cipher_uuids));
                }

                query.select(ciphers::all_columns).distinct().load::<Self>(conn)
            })
            .await
        } else {
            conn.run(move |conn| {
                let mut query = ciphers::table
                    .left_join(ciphers_collections::table.on(ciphers::uuid.eq(ciphers_collections::cipher_uuid)))
                    .left_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                    .left_join(
                        users_organizations::table.on(ciphers::organization_uuid
                            .eq(users_organizations::org_uuid.nullable())
                            .and(users_organizations::user_uuid.eq(user_uuid))
                            .and(users_organizations::status.eq(MembershipStatus::Confirmed as i32))),
                    )
                    .left_join(
                        users_collections::table.on(ciphers_collections::collection_uuid
                            .eq(users_collections::collection_uuid)
                            // Ensure that users_collections::user_uuid is NULL for unconfirmed users.
                            .and(users_organizations::user_uuid.eq(users_collections::user_uuid))),
                    )
                    .filter(ciphers::user_uuid.eq(user_uuid)) // Cipher owner
                    .or_filter(users_organizations::access_all.eq(true).and(collections::default_user_uuid.is_null())) // access_all in org
                    .or_filter(users_collections::user_uuid.eq(user_uuid)) // Access to collection
                    .into_boxed();

                if !visible_only {
                    query = query.or_filter(
                        users_organizations::atype
                            .eq_any(ORG_ADMIN_ATYPES) // Org admin/owner
                            .and(collections::default_user_uuid.is_null()),
                    );
                }

                // Only filter for one specific cipher
                if !cipher_uuids.is_empty() {
                    query = query.filter(ciphers::uuid.eq_any(cipher_uuids));
                }

                query.select(ciphers::all_columns).distinct().load::<Self>(conn)
            })
            .await
        }
    }

    // Find all ciphers visible to the specified user.
    pub async fn find_by_user_visible(user_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        Self::find_by_user(user_uuid, true, &vec![], conn).await
    }

    pub(crate) async fn try_find_by_user_visible(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        Self::try_find_by_user(user_uuid, true, &vec![], conn).await
    }

    pub async fn find_by_user_and_ciphers(
        user_uuid: &UserId,
        cipher_uuids: &Vec<CipherId>,
        conn: &DbConn,
    ) -> Vec<Self> {
        Self::find_by_user(user_uuid, true, cipher_uuids, conn).await
    }

    pub async fn find_by_user_and_cipher(user_uuid: &UserId, cipher_uuid: &CipherId, conn: &DbConn) -> Option<Self> {
        Self::find_by_user(user_uuid, true, &vec![cipher_uuid.clone()], conn).await.pop()
    }

    // Find all ciphers directly owned by the specified user.
    pub async fn find_owned_by_user(user_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        Self::try_find_owned_by_user(user_uuid, conn).await.expect("Error loading ciphers")
    }

    pub(crate) async fn try_find_owned_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| {
            ciphers::table
                .filter(ciphers::user_uuid.eq(user_uuid).and(ciphers::organization_uuid.is_null()))
                .load::<Self>(conn)
        })
        .await
    }

    pub async fn count_owned_by_user(user_uuid: &UserId, conn: &DbConn) -> i64 {
        conn.run(move |conn| {
            ciphers::table.filter(ciphers::user_uuid.eq(user_uuid)).count().first::<i64>(conn).ok().unwrap_or(0)
        })
        .await
    }

    pub async fn count_owned_by_all_users(conn: &DbConn) -> Vec<(UserId, i64)> {
        conn.run(move |conn| {
            ciphers::table
                .filter(ciphers::user_uuid.is_not_null())
                .group_by(ciphers::user_uuid)
                .select((ciphers::user_uuid.assume_not_null(), diesel::dsl::count_star()))
                .load::<(UserId, i64)>(conn)
                .unwrap_or_default()
        })
        .await
    }

    pub async fn find_by_org(org_uuid: &OrganizationId, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            ciphers::table
                .filter(ciphers::organization_uuid.eq(org_uuid))
                .load::<Self>(conn)
                .expect("Error loading ciphers")
        })
        .await
    }

    pub async fn count_by_org(org_uuid: &OrganizationId, conn: &DbConn) -> i64 {
        conn.run(move |conn| {
            ciphers::table.filter(ciphers::organization_uuid.eq(org_uuid)).count().first::<i64>(conn).ok().unwrap_or(0)
        })
        .await
    }

    pub async fn find_by_folder(folder_uuid: &FolderId, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            folders_ciphers::table
                .inner_join(ciphers::table)
                .filter(folders_ciphers::folder_uuid.eq(folder_uuid))
                .select(ciphers::all_columns)
                .load::<Self>(conn)
                .expect("Error loading ciphers")
        })
        .await
    }

    /// Find all ciphers that were deleted before the specified datetime.
    pub async fn find_deleted_before(dt: &NaiveDateTime, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            ciphers::table.filter(ciphers::deleted_at.lt(dt)).load::<Self>(conn).expect("Error loading ciphers")
        })
        .await
    }

    pub async fn get_collections(&self, user_uuid: UserId, conn: &DbConn) -> Vec<CollectionId> {
        if CONFIG.org_groups_enabled() {
            conn.run(move |conn| {
                ciphers_collections::table
                    .filter(ciphers_collections::cipher_uuid.eq(&self.uuid))
                    .inner_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                    .left_join(
                        users_organizations::table.on(users_organizations::org_uuid
                            .eq(collections::org_uuid)
                            .and(users_organizations::user_uuid.eq(user_uuid.clone()))),
                    )
                    .left_join(
                        users_collections::table.on(users_collections::collection_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(users_collections::user_uuid.eq(user_uuid.clone()))),
                    )
                    .left_join(
                        groups_users::table.on(groups_users::users_organizations_uuid.eq(users_organizations::uuid)),
                    )
                    .left_join(
                        groups::table.on(groups::uuid
                            .eq(groups_users::groups_uuid)
                            .and(groups::organizations_uuid.eq(users_organizations::org_uuid))),
                    )
                    .left_join(
                        collections_groups::table.on(collections_groups::collections_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(collections_groups::groups_uuid.eq(groups::uuid))),
                    )
                    .filter(users_organizations::status.eq(MembershipStatus::Confirmed as i32))
                    .filter(
                        users_organizations::access_all
                            .eq(true) // User has access all
                            .and(collections::default_user_uuid.is_null())
                            .or(users_collections::user_uuid
                                .eq(user_uuid) // User has access to collection
                                .and(users_collections::read_only.eq(false)))
                            .or(groups::access_all.eq(true).and(collections::default_user_uuid.is_null())) // Access via groups
                            .or(collections_groups::collections_uuid
                                .is_not_null() // Access via groups
                                .and(collections_groups::read_only.eq(false))
                                // Like upstream's CollectionCipher_UpdateCollections, only without an own assignment
                                .and(users_collections::user_uuid.is_null())),
                    )
                    .select(ciphers_collections::collection_uuid)
                    .load::<CollectionId>(conn)
                    .unwrap_or_default()
            })
            .await
        } else {
            conn.run(move |conn| {
                ciphers_collections::table
                    .filter(ciphers_collections::cipher_uuid.eq(&self.uuid))
                    .inner_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                    .inner_join(
                        users_organizations::table.on(users_organizations::org_uuid
                            .eq(collections::org_uuid)
                            .and(users_organizations::user_uuid.eq(user_uuid.clone()))),
                    )
                    .left_join(
                        users_collections::table.on(users_collections::collection_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(users_collections::user_uuid.eq(user_uuid.clone()))),
                    )
                    .filter(users_organizations::status.eq(MembershipStatus::Confirmed as i32))
                    .filter(
                        users_organizations::access_all
                            .eq(true) // User has access all
                            .and(collections::default_user_uuid.is_null())
                            .or(users_collections::user_uuid
                                .eq(user_uuid) // User has access to collection
                                .and(users_collections::read_only.eq(false))),
                    )
                    .select(ciphers_collections::collection_uuid)
                    .load::<CollectionId>(conn)
                    .unwrap_or_default()
            })
            .await
        }
    }

    /// The cipher's collections the user sees it in, whatever they may do there: its `collectionIds` in the user's
    /// sync, and upstream's `GetManyByUserIdCipherIdAsync`. Unlike `get_collections()`, whose callers need the
    /// writable assignments.
    pub async fn get_accessible_collections(&self, user_uuid: UserId, conn: &DbConn) -> Vec<CollectionId> {
        self.try_get_accessible_collections(user_uuid, conn).await.unwrap_or_default()
    }

    async fn try_get_accessible_collections(&self, user_uuid: UserId, conn: &DbConn) -> QueryResult<Vec<CollectionId>> {
        Ok(Self::get_collections_with_cipher_by_user(user_uuid, Some(self.uuid.clone()), conn)
            .await?
            .into_iter()
            .map(|(_, collection_uuid)| collection_uuid)
            .collect())
    }

    pub async fn get_admin_collections(
        &self,
        user_uuid: UserId,
        scope: CipherAccessScope,
        conn: &DbConn,
    ) -> Vec<CollectionId> {
        if CONFIG.org_groups_enabled() {
            conn.run(move |conn| {
                ciphers_collections::table
                    .filter(ciphers_collections::cipher_uuid.eq(&self.uuid))
                    .inner_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                    .left_join(
                        users_organizations::table.on(users_organizations::org_uuid
                            .eq(collections::org_uuid)
                            .and(users_organizations::user_uuid.eq(user_uuid.clone()))),
                    )
                    .left_join(
                        users_collections::table.on(users_collections::collection_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(users_collections::user_uuid.eq(user_uuid.clone()))),
                    )
                    .left_join(
                        groups_users::table.on(groups_users::users_organizations_uuid.eq(users_organizations::uuid)),
                    )
                    .left_join(
                        groups::table.on(groups::uuid
                            .eq(groups_users::groups_uuid)
                            .and(groups::organizations_uuid.eq(users_organizations::org_uuid))),
                    )
                    .left_join(
                        collections_groups::table.on(collections_groups::collections_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(collections_groups::groups_uuid.eq(groups::uuid))),
                    )
                    .filter(users_organizations::status.eq(MembershipStatus::Confirmed as i32))
                    .filter(
                        users_organizations::access_all
                            .eq(true) // User has access all
                            .and(collections::default_user_uuid.is_null())
                            .or(users_collections::user_uuid
                                .eq(user_uuid) // User has access to collection
                                .and(users_collections::read_only.eq(false)))
                            .or(groups::access_all.eq(true).and(collections::default_user_uuid.is_null())) // Access via groups
                            .or(collections_groups::collections_uuid
                                .is_not_null() // Access via groups
                                .and(collections_groups::read_only.eq(false))
                                // Only without an own assignment, like in get_collections()
                                .and(users_collections::user_uuid.is_null()))
                            .or(users_organizations::atype
                                .eq_any(ORG_ADMIN_ATYPES) // User is admin or owner
                                .and(collections::default_user_uuid.is_null()))
                            .or(custom_edit_any_collection()
                                .and(collections::default_user_uuid.is_null())
                                .and::<_, diesel::sql_types::Bool>(scope == CipherAccessScope::OrganizationAdmin)),
                    )
                    .select(ciphers_collections::collection_uuid)
                    .load::<CollectionId>(conn)
                    .unwrap_or_default()
            })
            .await
        } else {
            conn.run(move |conn| {
                ciphers_collections::table
                    .filter(ciphers_collections::cipher_uuid.eq(&self.uuid))
                    .inner_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                    .inner_join(
                        users_organizations::table.on(users_organizations::org_uuid
                            .eq(collections::org_uuid)
                            .and(users_organizations::user_uuid.eq(user_uuid.clone()))),
                    )
                    .left_join(
                        users_collections::table.on(users_collections::collection_uuid
                            .eq(ciphers_collections::collection_uuid)
                            .and(users_collections::user_uuid.eq(user_uuid.clone()))),
                    )
                    .filter(users_organizations::status.eq(MembershipStatus::Confirmed as i32))
                    .filter(
                        users_organizations::access_all
                            .eq(true) // User has access all
                            .and(collections::default_user_uuid.is_null())
                            .or(users_collections::user_uuid
                                .eq(user_uuid) // User has access to collection
                                .and(users_collections::read_only.eq(false)))
                            .or(users_organizations::atype
                                .eq_any(ORG_ADMIN_ATYPES) // User is admin or owner
                                .and(collections::default_user_uuid.is_null()))
                            .or(custom_edit_any_collection()
                                .and(collections::default_user_uuid.is_null())
                                .and::<_, diesel::sql_types::Bool>(scope == CipherAccessScope::OrganizationAdmin)),
                    )
                    .select(ciphers_collections::collection_uuid)
                    .load::<CollectionId>(conn)
                    .unwrap_or_default()
            })
            .await
        }
    }

    /// Return a Vec with (cipher_uuid, collection_uuid)
    /// This is used during a full sync so we only need one query for all collections accessible.
    /// With `cipher_uuid`, only the ones of that cipher.
    pub async fn get_collections_with_cipher_by_user(
        user_uuid: UserId,
        cipher_uuid: Option<CipherId>,
        conn: &DbConn,
    ) -> QueryResult<Vec<(CipherId, CollectionId)>> {
        let groups_enabled = CONFIG.org_groups_enabled();
        conn.run(move |conn| {
            let mut query = ciphers_collections::table
                .inner_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                .inner_join(
                    users_organizations::table.on(users_organizations::org_uuid
                        .eq(collections::org_uuid)
                        .and(users_organizations::user_uuid.eq(user_uuid.clone()))),
                )
                .left_join(
                    users_collections::table.on(users_collections::collection_uuid
                        .eq(ciphers_collections::collection_uuid)
                        .and(users_collections::user_uuid.eq(user_uuid.clone()))),
                )
                .left_join(groups_users::table.on(groups_users::users_organizations_uuid.eq(users_organizations::uuid)))
                .left_join(
                    groups::table.on(groups::uuid
                        .eq(groups_users::groups_uuid)
                        .and(groups::organizations_uuid.eq(users_organizations::org_uuid))),
                )
                .left_join(
                    collections_groups::table.on(collections_groups::collections_uuid
                        .eq(ciphers_collections::collection_uuid)
                        .and(collections_groups::groups_uuid.eq(groups::uuid))),
                )
                // access_all and admin rights don't reach another member's My Items collection
                .or_filter(users_collections::user_uuid.eq(user_uuid)) // User has access to collection
                .or_filter(users_organizations::access_all.eq(true).and(collections::default_user_uuid.is_null())) // User has access all
                .or_filter(
                    users_organizations::atype
                        .eq_any(ORG_ADMIN_ATYPES) // User is admin or owner
                        .and(collections::default_user_uuid.is_null()),
                )
                // Groups only give access while they are enabled
                .or_filter(
                    groups::access_all
                        .eq(true)
                        .and(collections::default_user_uuid.is_null())
                        .and::<_, diesel::sql_types::Bool>(groups_enabled),
                ) //Access via group
                .or_filter(
                    collections_groups::collections_uuid
                        .is_not_null()
                        .and::<_, diesel::sql_types::Bool>(groups_enabled),
                ) //Access via group
                .filter(users_organizations::status.eq(MembershipStatus::Confirmed as i32))
                .into_boxed();
            // After the alternatives above, so it narrows all of them
            if let Some(cipher_uuid) = cipher_uuid {
                query = query.filter(ciphers_collections::cipher_uuid.eq(cipher_uuid));
            }
            query.select(ciphers_collections::all_columns).distinct().load::<(CipherId, CollectionId)>(conn)
        })
        .await
    }

    /// Every collection of every cipher of the organization, for the members who may see all of them.
    pub async fn get_collections_with_cipher_by_organization(
        org_uuid: &OrganizationId,
        conn: &DbConn,
    ) -> QueryResult<Vec<(CipherId, CollectionId)>> {
        conn.run(move |conn| {
            ciphers_collections::table
                .inner_join(collections::table.on(collections::uuid.eq(ciphers_collections::collection_uuid)))
                .filter(collections::org_uuid.eq(org_uuid))
                .select(ciphers_collections::all_columns)
                .load::<(CipherId, CollectionId)>(conn)
        })
        .await
    }

    /// The ciphers of the organization of `member` the Admin Console lists when they may not edit every cipher, like
    /// Bitwarden does: the ones in the member's own vault, then, for a member who may edit any collection, the ones in
    /// no collection at all.
    pub async fn find_assigned_to_member(member: &Membership, conn: &DbConn) -> (Vec<Self>, Vec<Self>) {
        let assigned: Vec<Self> = Self::find_by_user_visible(&member.user_uuid, conn)
            .await
            .into_iter()
            .filter(|cipher| cipher.organization_uuid.as_ref() == Some(&member.org_uuid))
            .collect();
        if !member.can_edit_any_collection() {
            return (assigned, Vec::new());
        }

        let listed: HashSet<&CipherId> = assigned.iter().map(|cipher| &cipher.uuid).collect();
        let in_collections: HashSet<CipherId> =
            Self::get_collections_with_cipher_by_organization(&member.org_uuid, conn)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(cipher, _)| cipher)
                .collect();
        let unassigned = Self::find_by_org(&member.org_uuid, conn)
            .await
            .into_iter()
            .filter(|cipher| !in_collections.contains(&cipher.uuid) && !listed.contains(&cipher.uuid))
            .collect();
        (assigned, unassigned)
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
pub struct CipherId(String);

#[cfg(all(test, sqlite))]
mod tests {
    use super::*;
    use crate::db::test_db;
    use diesel::connection::SimpleConnection;

    #[test]
    fn revision_lead_observations_are_counted_and_warnings_are_rate_limited() {
        // Independent observations keep this proof isolated from concurrent clock-skew model tests.
        let total = AtomicU64::new(0);
        let warning_time = Mutex::new(None);
        record_revision_lead(TimeDelta::seconds(1), &total, &warning_time);
        assert_eq!(total.load(Ordering::Relaxed), 0);
        record_revision_lead(TimeDelta::seconds(2), &total, &warning_time);
        let first = *warning_time.lock().unwrap();
        assert!(first.is_some());
        record_revision_lead(TimeDelta::days(1), &total, &warning_time);
        assert_eq!(total.load(Ordering::Relaxed), 2);
        assert_eq!(*warning_time.lock().unwrap(), first);
    }

    #[test]
    fn deleting_cipher_removes_archives() {
        test_db::run(async |db| {
            let conn = db.conn();
            // Bundled libsqlite3-sys compiles with SQLITE_DEFAULT_FOREIGN_KEYS=1, while system
            // SQLite (`sqlite_system`) defaults to OFF; test without relying on ON DELETE CASCADE.
            conn.run(|c| c.batch_execute("PRAGMA foreign_keys = OFF")).await.unwrap();

            let mut user = User::new("archive-cipher@example.com", None);
            user.save(&conn).await.unwrap();

            let mut cipher = Cipher::new(2);
            cipher.name = "Archived".into();
            cipher.user_uuid = Some(user.uuid.clone());
            cipher.save(&conn).await.unwrap();
            cipher.set_archived_at(Utc::now().naive_utc(), &user.uuid, &conn).await.unwrap();

            assert_eq!(Archive::find_by_user(&user.uuid, &conn).await.unwrap().len(), 1);

            cipher.delete(&conn).await.unwrap();

            assert_eq!(Archive::find_by_user(&user.uuid, &conn).await.unwrap(), Vec::new());
        });
    }
}
