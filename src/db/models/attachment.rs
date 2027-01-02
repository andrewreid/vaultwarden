use std::time::Duration;

use bigdecimal::{BigDecimal, ToPrimitive};
use derive_more::{AsRef, Deref, Display};
use diesel::prelude::*;
use serde_json::Value;

use crate::{
    CONFIG,
    api::EmptyResult,
    auth::{encode_jwt, generate_file_download_claims},
    config::PathType,
    db::{
        DbConn, RevisionScope,
        schema::{attachments, ciphers},
    },
    error::MapResult,
    storage::upload::file_error,
};
use macros::IdFromParam;

use super::{Cipher, CipherId, OrganizationId, UserId};

#[derive(Identifiable, Queryable, Insertable, AsChangeset)]
#[diesel(table_name = attachments)]
#[diesel(treat_none_as_null = true)]
#[diesel(primary_key(id))]
pub struct Attachment {
    pub id: AttachmentId,
    pub cipher_uuid: CipherId,
    pub file_name: String, // encrypted
    pub file_size: i64,
    pub akey: Option<String>,
}

/// Local methods
impl Attachment {
    pub const fn new(
        id: AttachmentId,
        cipher_uuid: CipherId,
        file_name: String,
        file_size: i64,
        akey: Option<String>,
    ) -> Self {
        Self {
            id,
            cipher_uuid,
            file_name,
            file_size,
            akey,
        }
    }

    pub fn get_file_path(&self) -> String {
        format!("{}/{}", self.cipher_uuid, self.id)
    }

    pub async fn get_url(&self, host: &str) -> Result<String, crate::Error> {
        let operator = CONFIG.opendal_operator_for_path_type(&PathType::Attachments)?;

        if crate::storage::is_fs_operator(&operator) {
            let token = encode_jwt(&generate_file_download_claims(self.cipher_uuid.clone(), self.id.clone()));
            Ok(format!("{host}/attachments/{}/{}?token={token}", self.cipher_uuid, self.id))
        } else {
            Ok(operator.presign_read(&self.get_file_path(), Duration::from_mins(1)).await?.uri().to_string())
        }
    }

    /// The attachment as sync and the cipher responses list it. Its `url` is a leftover from the old download flow.
    /// Clients get a signed URL from the attachment routes (`to_json_for_download`) instead, only the web vault and the
    /// CLI read this one, as a fallback when those routes answer 404.
    ///
    /// Ref: <https://github.com/bitwarden/server/blob/341acc9d3d8988cec8fe05debfa6d557cf5ab749/src/Api/Vault/Models/Response/AttachmentResponseModel.cs#L24-L29>
    pub fn to_json(&self, host: &str) -> Value {
        self.json_with_url(&format!("{host}/attachments/{}/{}", self.cipher_uuid, self.id))
    }

    /// The attachment with a `url` the client can download it from for a short while, for the attachment routes
    /// (`GET /ciphers/{id}/attachment/{attachmentId}`, its admin variant, the emergency access one).
    ///
    /// Ref: <https://github.com/bitwarden/server/blob/341acc9d3d8988cec8fe05debfa6d557cf5ab749/src/Api/Vault/Controllers/CiphersController.cs#L1699-L1717>
    pub async fn to_json_for_download(&self, host: &str) -> Result<Value, crate::Error> {
        Ok(self.json_with_url(&self.get_url(host).await?))
    }

    fn json_with_url(&self, url: &str) -> Value {
        json!({
            "id": self.id,
            "url": url,
            "fileName": self.file_name,
            "size": self.file_size.to_string(),
            "sizeName": crate::util::get_display_size(self.file_size),
            "key": self.akey,
            "object": "attachment"
        })
    }
}

/// Database methods
impl Attachment {
    pub async fn save_with_revision(&self, cipher: &Cipher, conn: &DbConn) -> Result<Vec<UserId>, crate::Error> {
        conn.transaction(RevisionScope::for_cipher(cipher, None), async || {
            let users = cipher.revise_users(conn).await?;
            self.save(conn).await?;
            Ok(users)
        })
        .await
    }

    pub async fn delete_with_revision(&self, cipher: &Cipher, conn: &DbConn) -> Result<Vec<UserId>, crate::Error> {
        let users = conn
            .transaction(RevisionScope::for_cipher(cipher, None), async || {
                let users = cipher.revise_users(conn).await?;
                self.delete_row(conn).await?;
                Ok(users)
            })
            .await?;
        self.delete_file().await?;
        Ok(users)
    }

    pub async fn save(&self, conn: &DbConn) -> EmptyResult {
        db_run! { conn:
            mysql {
                diesel::insert_into(attachments::table)
                    .values(self)
                    .on_conflict(diesel::dsl::DuplicatedKeys)
                    .do_update()
                    .set(self)
                    .execute(conn)
                    .map_res("Error saving attachment")
            }
            postgresql {
                Self::require_saved(self.postgresql_write().execute(conn)).map_res("Error saving attachment")
            }
            sqlite {
                diesel::insert_into(attachments::table)
                    .values(self)
                    .on_conflict(attachments::id)
                    .do_update()
                    .set(self)
                    .execute(conn)
                    .map_res("Error saving attachment")
            }
        }
    }

    /// Only the key and the name, in the transaction of a key rotation. Nothing happens if the item has no such attachment
    /// anymore.
    pub async fn rotate_key(&self, conn: &DbConn) -> EmptyResult {
        conn.run(|conn| {
            diesel::update(attachments::table.find(&self.id).filter(attachments::cipher_uuid.eq(&self.cipher_uuid)))
                .set((attachments::akey.eq(&self.akey), attachments::file_name.eq(&self.file_name)))
                .execute(conn)
                .map_res("Error saving attachment")
        })
        .await
    }

    #[cfg(postgresql)]
    fn postgresql_write(
        &self,
    ) -> impl diesel::query_builder::QueryFragment<diesel::pg::Pg>
    + diesel::query_builder::QueryId
    + RunQueryDsl<PgConnection>
    + '_ {
        use diesel::sql_types::{BigInt, Nullable, Text, Untyped};

        // Take the cipher lock before the attachment upsert. Hard deletion takes the same parent lock
        // before deleting attachments, so it cannot hold the parent while this write holds a child.
        diesel::dsl::sql::<Untyped>("INSERT INTO \"attachments\" (id, cipher_uuid, file_name, file_size, akey) SELECT ")
            .bind::<Text, _>(&self.id)
            .sql(", ciphers.uuid, ")
            .bind::<Text, _>(&self.file_name)
            .sql(", ")
            .bind::<BigInt, _>(self.file_size)
            .sql(", ")
            .bind::<Nullable<Text>, _>(&self.akey)
            .sql(" FROM ciphers WHERE ciphers.uuid = ")
            .bind::<Text, _>(&self.cipher_uuid)
            .sql(
                " FOR KEY SHARE ON CONFLICT (id) DO UPDATE SET cipher_uuid = EXCLUDED.cipher_uuid, \
                  file_name = EXCLUDED.file_name, file_size = EXCLUDED.file_size, akey = EXCLUDED.akey",
            )
    }

    #[cfg(postgresql)]
    fn require_saved(rows: QueryResult<usize>) -> QueryResult<()> {
        match rows? {
            0 => Err(diesel::result::Error::NotFound),
            _ => Ok(()),
        }
    }

    pub(crate) async fn delete_row(&self, conn: &DbConn) -> EmptyResult {
        let tries = conn.max_tries(10);
        conn.run(move |conn| {
            crate::util::retry(
                || diesel::delete(attachments::table.filter(attachments::id.eq(&self.id))).execute(conn),
                tries,
            )
            .map(|_| ())
            .map_res("Error deleting attachment")
        })
        .await
    }

    pub(crate) async fn delete_file(&self) -> EmptyResult {
        Self::delete_file_of(&self.cipher_uuid, &self.id).await
    }

    pub(crate) async fn delete_file_of(cipher_uuid: &CipherId, id: &AttachmentId) -> EmptyResult {
        let operator = CONFIG.opendal_operator_for_path_type(&PathType::Attachments)?;
        let file_path = format!("{cipher_uuid}/{id}");

        if let Err(e) = operator.delete(&file_path).await {
            if e.kind() == opendal::ErrorKind::NotFound {
                debug!("File '{file_path}' already deleted.");
            } else {
                return Err(file_error(e));
            }
        }

        Ok(())
    }

    /// Whether the upload of this attachment can be acknowledged, as of a transaction that started after the file was
    /// stored. Everything that deletes the attachment locks its cipher, and so does this.
    ///
    /// Only without the row is the answer no. Without a cipher that `user` can lock it is an error if the row is there.
    pub(crate) async fn confirm_upload(
        id: &AttachmentId,
        cipher_id: &CipherId,
        user: &UserId,
        conn: &DbConn,
    ) -> Result<bool, crate::Error> {
        conn.transaction(RevisionScope::Cipher(cipher_id.clone(), user.clone()), async || {
            let is_locked = Cipher::lock(cipher_id, user, conn).await?.is_some();
            let is_present = Self::try_find_by_id(id, conn)
                .await
                .map_res("Error reading attachment after its upload")?
                .is_some_and(|attachment| &attachment.cipher_uuid == cipher_id);
            if is_present && !is_locked {
                err!("The attachment exists, but not its cipher")
            }
            Ok(is_present)
        })
        .await
    }

    pub async fn find_by_id(id: &AttachmentId, conn: &DbConn) -> Option<Self> {
        Self::try_find_by_id(id, conn).await.ok().flatten()
    }

    pub(crate) async fn try_find_by_id(id: &AttachmentId, conn: &DbConn) -> QueryResult<Option<Self>> {
        conn.run(move |conn| {
            attachments::table.filter(attachments::id.eq(id.to_lowercase())).first::<Self>(conn).optional()
        })
        .await
    }

    pub async fn find_by_cipher(cipher_uuid: &CipherId, conn: &DbConn) -> Vec<Self> {
        Self::try_find_by_cipher(cipher_uuid, conn).await.expect("Error loading attachments")
    }

    pub(crate) async fn try_find_by_cipher(cipher_uuid: &CipherId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| attachments::table.filter(attachments::cipher_uuid.eq(cipher_uuid)).load::<Self>(conn))
            .await
    }

    /// The attachments of the user's own items.
    pub(crate) async fn try_find_owned_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| {
            attachments::table
                .inner_join(ciphers::table)
                .filter(ciphers::user_uuid.eq(user_uuid))
                .filter(ciphers::organization_uuid.is_null())
                .select(attachments::all_columns)
                .load::<Self>(conn)
        })
        .await
    }

    pub async fn size_by_user(user_uuid: &UserId, conn: &DbConn) -> i64 {
        Self::try_size_by_user(user_uuid, conn).await.expect("Error loading user attachment total size")
    }

    pub(crate) async fn try_size_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<i64> {
        conn.run(move |conn| {
            attachments::table
                .left_join(ciphers::table.on(ciphers::uuid.eq(attachments::cipher_uuid)))
                .filter(ciphers::user_uuid.eq(user_uuid))
                .select(diesel::dsl::sum(attachments::file_size))
                .first(conn)
                .map(total_size)
        })
        .await
    }

    pub async fn count_by_user(user_uuid: &UserId, conn: &DbConn) -> i64 {
        conn.run(move |conn| {
            attachments::table
                .left_join(ciphers::table.on(ciphers::uuid.eq(attachments::cipher_uuid)))
                .filter(ciphers::user_uuid.eq(user_uuid))
                .count()
                .first(conn)
                .unwrap_or(0)
        })
        .await
    }

    /// Returns the amount and total size of the attachments per user, for every user who has at least one
    pub async fn count_and_size_by_all_users(conn: &DbConn) -> Vec<(UserId, i64, i64)> {
        conn.run(move |conn| {
            attachments::table
                .inner_join(ciphers::table.on(ciphers::uuid.eq(attachments::cipher_uuid)))
                .filter(ciphers::user_uuid.is_not_null())
                .group_by(ciphers::user_uuid)
                .select((
                    ciphers::user_uuid.assume_not_null(),
                    diesel::dsl::count_star(),
                    diesel::dsl::sum(attachments::file_size),
                ))
                .load::<(UserId, i64, Option<BigDecimal>)>(conn)
                .expect("Error loading attachment count and size per user")
                .into_iter()
                .map(|(user_uuid, count, size)| (user_uuid, count, total_size(size)))
                .collect()
        })
        .await
    }

    pub async fn size_by_org(org_uuid: &OrganizationId, conn: &DbConn) -> i64 {
        Self::try_size_by_org(org_uuid, conn).await.expect("Error loading user attachment total size")
    }

    pub(crate) async fn try_size_by_org(org_uuid: &OrganizationId, conn: &DbConn) -> QueryResult<i64> {
        conn.run(move |conn| {
            attachments::table
                .left_join(ciphers::table.on(ciphers::uuid.eq(attachments::cipher_uuid)))
                .filter(ciphers::organization_uuid.eq(org_uuid))
                .select(diesel::dsl::sum(attachments::file_size))
                .first(conn)
                .map(total_size)
        })
        .await
    }

    pub async fn count_by_org(org_uuid: &OrganizationId, conn: &DbConn) -> i64 {
        conn.run(move |conn| {
            attachments::table
                .left_join(ciphers::table.on(ciphers::uuid.eq(attachments::cipher_uuid)))
                .filter(ciphers::organization_uuid.eq(org_uuid))
                .count()
                .first(conn)
                .unwrap_or(0)
        })
        .await
    }

    // This will return all attachments linked to the user or org
    // There is no filtering done here if the user actually has access!
    // It is used to speed up the sync process, and the matching is done in a different part.
    pub async fn find_all_by_user_and_orgs(
        user_uuid: &UserId,
        org_uuids: &Vec<OrganizationId>,
        conn: &DbConn,
    ) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| {
            attachments::table
                .left_join(ciphers::table.on(ciphers::uuid.eq(attachments::cipher_uuid)))
                .filter(ciphers::user_uuid.eq(user_uuid))
                .or_filter(ciphers::organization_uuid.eq_any(org_uuids))
                .select(attachments::all_columns)
                .load::<Self>(conn)
        })
        .await
    }
}

fn total_size(sum: Option<BigDecimal>) -> i64 {
    sum.map_or(0, |sum| sum.to_i64().unwrap_or(i64::MAX))
}

#[derive(
    Clone,
    Debug,
    AsRef,
    Deref,
    DieselNewType,
    Display,
    FromForm,
    Hash,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    IdFromParam,
)]
pub struct AttachmentId(pub String);
