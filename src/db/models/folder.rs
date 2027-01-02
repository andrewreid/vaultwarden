use chrono::{NaiveDateTime, Utc};
use derive_more::{AsRef, Deref, Display, From};
use diesel::prelude::*;
use serde_json::Value;

use crate::{
    api::EmptyResult,
    db::{
        DbConn, RevisionScope,
        schema::{folders, folders_ciphers},
    },
    error::MapResult,
};
use macros::UuidFromParam;

use super::{CipherId, User, UserId};

#[derive(Identifiable, Queryable, Insertable, AsChangeset)]
#[diesel(table_name = folders)]
#[diesel(primary_key(uuid))]
pub struct Folder {
    pub uuid: FolderId,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub user_uuid: UserId,
    pub name: String,
}

#[derive(Identifiable, Queryable, Insertable)]
#[diesel(table_name = folders_ciphers)]
#[diesel(primary_key(cipher_uuid, folder_uuid))]
pub struct FolderCipher {
    pub cipher_uuid: CipherId,
    pub folder_uuid: FolderId,
}

/// Local methods
impl Folder {
    pub fn new(user_uuid: UserId, name: String) -> Self {
        let now = Utc::now().naive_utc();

        Self {
            uuid: FolderId(crate::util::get_uuid()),
            created_at: now,
            updated_at: now,

            user_uuid,
            name,
        }
    }

    pub fn to_json(&self) -> Value {
        use crate::util::format_date;

        json!({
            "id": self.uuid,
            "revisionDate": format_date(&self.updated_at),
            "name": self.name,
            "object": "folder",
        })
    }
}

impl FolderCipher {
    pub fn new(folder_uuid: FolderId, cipher_uuid: CipherId) -> Self {
        Self {
            cipher_uuid,
            folder_uuid,
        }
    }
}

/// Database methods
impl Folder {
    pub async fn save(&mut self, conn: &DbConn) -> EmptyResult {
        conn.transaction(RevisionScope::user(&self.user_uuid), async || {
            User::try_update_uuid_revision(&self.user_uuid, conn).await?;
            self.updated_at = Utc::now().naive_utc();

            db_run! { conn:
                mysql {
                    diesel::insert_into(folders::table)
                        .values(&*self)
                        .on_conflict(diesel::dsl::DuplicatedKeys)
                        .do_update()
                        .set(&*self)
                        .execute(conn)
                        .map_res("Error saving folder")
                }
                postgresql, sqlite {
                    diesel::insert_into(folders::table)
                        .values(&*self)
                        .on_conflict(folders::uuid)
                        .do_update()
                        .set(&*self)
                        .execute(conn)
                        .map_res("Error saving folder")
                }
            }
        })
        .await
    }

    /// Only the name, in the transaction of a key rotation. Nothing happens if the user has no such folder anymore.
    pub async fn rotate_name(&self, conn: &DbConn) -> EmptyResult {
        let now = Utc::now().naive_utc();
        conn.run(|conn| {
            diesel::update(folders::table.find(&self.uuid).filter(folders::user_uuid.eq(&self.user_uuid)))
                .set((folders::name.eq(&self.name), folders::updated_at.eq(now)))
                .execute(conn)
                .map_res("Error saving folder")
        })
        .await
    }

    pub async fn delete(&self, conn: &DbConn) -> EmptyResult {
        conn.transaction(RevisionScope::user(&self.user_uuid), async || {
            User::try_update_uuid_revision(&self.user_uuid, conn).await?;
            FolderCipher::delete_all_by_folder(&self.uuid, conn).await?;

            conn.run(move |conn| {
                diesel::delete(folders::table.filter(folders::uuid.eq(&self.uuid)))
                    .execute(conn)
                    .map_res("Error deleting folder")
            })
            .await
        })
        .await
    }

    pub async fn delete_all_by_user(user_uuid: &UserId, conn: &DbConn) -> EmptyResult {
        for folder in Self::find_by_user(user_uuid, conn).await {
            folder.delete(conn).await?;
        }
        Ok(())
    }

    pub async fn find_by_uuid_and_user(uuid: &FolderId, user_uuid: &UserId, conn: &DbConn) -> Option<Self> {
        conn.run(move |conn| {
            folders::table
                .filter(folders::uuid.eq(uuid))
                .filter(folders::user_uuid.eq(user_uuid))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub(crate) async fn lock(uuid: &FolderId, user: &UserId, conn: &DbConn) -> Result<Option<Self>, crate::Error> {
        assert!(conn.in_transaction());
        db_run! { conn:
            postgresql {
                folders::table.filter(folders::uuid.eq(uuid)).filter(folders::user_uuid.eq(user))
                    .for_share().first::<Self>(conn).optional()
            }
            mysql, sqlite {
                folders::table.filter(folders::uuid.eq(uuid)).filter(folders::user_uuid.eq(user))
                    .first::<Self>(conn).optional()
            }
        }
        .map_res("Error locking folder")
    }

    pub(crate) async fn lock_for_update(
        uuid: &FolderId,
        user: &UserId,
        conn: &DbConn,
    ) -> Result<Option<Self>, crate::Error> {
        assert!(conn.in_transaction());
        db_run! { conn:
            mysql, postgresql {
                folders::table.filter(folders::uuid.eq(uuid)).filter(folders::user_uuid.eq(user))
                    .for_update().first::<Self>(conn).optional()
            }
            sqlite {
                folders::table.filter(folders::uuid.eq(uuid)).filter(folders::user_uuid.eq(user))
                    .first::<Self>(conn).optional()
            }
        }
        .map_res("Error locking folder")
    }

    pub async fn find_by_user(user_uuid: &UserId, conn: &DbConn) -> Vec<Self> {
        Self::try_find_by_user(user_uuid, conn).await.expect("Error loading folders")
    }

    pub(crate) async fn try_find_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<Self>> {
        conn.run(move |conn| folders::table.filter(folders::user_uuid.eq(user_uuid)).load::<Self>(conn)).await
    }
}

impl FolderCipher {
    pub async fn save(&self, conn: &DbConn) -> EmptyResult {
        db_run! { conn:
            mysql {
                diesel::insert_into(folders_ciphers::table)
                    .values(self)
                    .on_conflict(diesel::dsl::DuplicatedKeys)
                    .do_nothing()
                    .execute(conn)
                    .map_res("Error adding cipher to folder")
            }
            postgresql, sqlite {
                diesel::insert_into(folders_ciphers::table)
                    .values(self)
                    .on_conflict((folders_ciphers::cipher_uuid, folders_ciphers::folder_uuid))
                    .do_nothing()
                    .execute(conn)
                    .map_res("Error adding cipher to folder")
            }
        }
    }

    pub async fn delete(self, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(
                folders_ciphers::table
                    .filter(folders_ciphers::cipher_uuid.eq(self.cipher_uuid))
                    .filter(folders_ciphers::folder_uuid.eq(self.folder_uuid)),
            )
            .execute(conn)
            .map_res("Error removing cipher from folder")
        })
        .await
    }

    pub async fn delete_all_by_cipher(cipher_uuid: &CipherId, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(folders_ciphers::table.filter(folders_ciphers::cipher_uuid.eq(cipher_uuid)))
                .execute(conn)
                .map_res("Error removing cipher from folders")
        })
        .await
    }

    pub async fn delete_all_by_folder(folder_uuid: &FolderId, conn: &DbConn) -> EmptyResult {
        conn.run(move |conn| {
            diesel::delete(folders_ciphers::table.filter(folders_ciphers::folder_uuid.eq(folder_uuid)))
                .execute(conn)
                .map_res("Error removing ciphers from folder")
        })
        .await
    }

    pub async fn find_by_folder_and_cipher(
        folder_uuid: &FolderId,
        cipher_uuid: &CipherId,
        conn: &DbConn,
    ) -> Option<Self> {
        conn.run(move |conn| {
            folders_ciphers::table
                .filter(folders_ciphers::folder_uuid.eq(folder_uuid))
                .filter(folders_ciphers::cipher_uuid.eq(cipher_uuid))
                .first::<Self>(conn)
                .ok()
        })
        .await
    }

    pub async fn find_by_folder(folder_uuid: &FolderId, conn: &DbConn) -> Vec<Self> {
        conn.run(move |conn| {
            folders_ciphers::table
                .filter(folders_ciphers::folder_uuid.eq(folder_uuid))
                .load::<Self>(conn)
                .expect("Error loading folders")
        })
        .await
    }

    /// Return a vec with (cipher_uuid, folder_uuid)
    /// This is used during a full sync so we only need one query for all folder matches.
    pub async fn find_by_user(user_uuid: &UserId, conn: &DbConn) -> QueryResult<Vec<(CipherId, FolderId)>> {
        conn.run(move |conn| {
            folders_ciphers::table
                .inner_join(folders::table)
                .filter(folders::user_uuid.eq(user_uuid))
                .select(folders_ciphers::all_columns)
                .load::<(CipherId, FolderId)>(conn)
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
pub struct FolderId(String);
