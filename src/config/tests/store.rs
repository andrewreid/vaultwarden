use std::{env, error::Error as _, fs, future::ready, path::PathBuf, sync::Mutex};

use super::{ConfigFileStatus, FixtureDir};
use crate::{
    config::{
        ConfigBuilder,
        store::{ConfigStore, JsonFileConfigStore},
    },
    error::Error,
    provider::Capability,
};

#[derive(Default)]
pub(super) struct InMemoryConfigStore {
    saved: Mutex<Option<ConfigBuilder>>,
}

impl ConfigStore for InMemoryConfigStore {
    fn load(&self) -> impl Future<Output = Result<(ConfigBuilder, ConfigFileStatus), Error>> + Send {
        let saved = self.saved.lock().unwrap().clone();
        ready(Ok(match saved {
            Some(builder) => (builder, ConfigFileStatus::Loaded),
            None => (ConfigBuilder::default(), ConfigFileStatus::NotFound),
        }))
    }

    fn save(&self, config_json: String) -> impl Future<Output = Result<(), Error>> + Send {
        let saved = serde_json::from_str(&config_json).map(|builder| {
            *self.saved.lock().unwrap() = Some(builder);
        });
        ready(saved.map_err(Error::from))
    }

    fn delete(&self) -> impl Future<Output = Result<(), Error>> + Send {
        *self.saved.lock().unwrap() = None;
        ready(Ok(()))
    }

    fn capabilities(&self) -> &'static [Capability] {
        &[]
    }
}

async fn assert_missing(store: &impl ConfigStore) {
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::NotFound));
    assert!(builder.signups_allowed.is_none());
    assert!(builder.domain.is_none());
}

async fn config_store_contract(store: &impl ConfigStore, capabilities: &[Capability]) {
    assert_eq!(store.capabilities(), capabilities);
    assert_missing(store).await;

    let json = r#"{"signups_allowed":false,"domain":"https://fixture.example"}"#;
    store.save(json.to_owned()).await.unwrap();
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::Loaded));
    assert_eq!(builder.signups_allowed, Some(false));
    assert_eq!(builder.domain.as_deref(), Some("https://fixture.example"));

    store.save(r#"{"signups_allowed":true}"#.to_owned()).await.unwrap();
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::Loaded));
    assert_eq!(builder.signups_allowed, Some(true));
    assert!(builder.domain.is_none());

    store.delete().await.unwrap();
    assert_missing(store).await;
    store.delete().await.unwrap();
    assert_missing(store).await;
}

#[tokio::test]
async fn in_memory_config_store_contract() {
    config_store_contract(&InMemoryConfigStore::default(), &[]).await;
}

pub(super) fn json_file_fixture() -> (FixtureDir, PathBuf, JsonFileConfigStore) {
    let root =
        env::temp_dir().canonicalize().unwrap().join(format!("vaultwarden-config-store-{}", crate::util::get_uuid()));
    fs::create_dir(&root).unwrap();
    let path = root.join("nested/preferences.json");
    let store = JsonFileConfigStore::new(path.to_str().unwrap().to_owned());
    (FixtureDir(root), path, store)
}

#[tokio::test]
async fn json_file_config_store_contract() {
    let (_fixture, _, store) = json_file_fixture();
    config_store_contract(&store, &[]).await;
}

#[tokio::test]
async fn json_file_load_handles_missing_valid_and_malformed_files() {
    let (_fixture, path, store) = json_file_fixture();
    let parent = path.parent().unwrap();
    assert_missing(&store).await;
    assert!(!parent.exists());

    fs::create_dir(parent).unwrap();
    assert_missing(&store).await;

    fs::write(&path, r#"{"signups_allowed":false,"unknown":42}"#).unwrap();
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::Loaded));
    assert_eq!(builder.signups_allowed, Some(false));

    fs::write(path, r#"{"signups_allowed":false"#).unwrap();
    let Err(error) = store.load().await else {
        panic!("malformed JSON loaded successfully");
    };
    assert!(error.source().unwrap().is::<serde_json::Error>(), "{error:?}");
}

#[tokio::test]
async fn json_file_save_preserves_bytes_and_delete_removes_file() {
    let (_fixture, path, store) = json_file_fixture();
    // Pass prepared bytes as Config does before validating and activating the update.
    let json = "{\n  \"signups_allowed\": false\n}";
    store.save(json.to_owned()).await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), json.as_bytes());

    store.delete().await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn json_file_storage_errors_keep_the_opendal_source() {
    let (_fixture, path, store) = json_file_fixture();
    // A nonempty directory at the destination fails each operation even with elevated privileges.
    fs::create_dir_all(&path).unwrap();
    let child = path.join("keep");
    fs::write(&child, b"fixture").unwrap();

    let Err(load_error) = store.load().await else {
        panic!("loading a directory succeeded");
    };
    let save_error = store.save("{}".to_owned()).await.unwrap_err();
    let delete_error = store.delete().await.unwrap_err();
    for error in [load_error, save_error, delete_error] {
        assert!(error.source().unwrap().is::<opendal::Error>(), "{error:?}");
    }
    assert_eq!(fs::read(&child).unwrap(), b"fixture");
}

#[cfg(unix)]
#[tokio::test]
async fn local_save_overwrites_in_place_with_existing_permissions() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let (_fixture, path, store) = json_file_fixture();
    store.save(r#"{"signups_allowed":false}"#.to_owned()).await.unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

    let original = fs::File::open(&path).unwrap();
    store.save("{}".to_owned()).await.unwrap();

    let updated = fs::metadata(&path).unwrap();
    assert_eq!(updated.ino(), original.metadata().unwrap().ino());
    assert_eq!(updated.permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::read(&path).unwrap(), b"{}");
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}
