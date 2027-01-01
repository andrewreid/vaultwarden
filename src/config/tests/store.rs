use std::{
    env,
    error::Error as _,
    fs,
    path::{Path, PathBuf},
};

use super::{ConfigFileStatus, FixtureDir};
use crate::config::store::{ConfigStore, JsonFileConfigStore};

fn fixture() -> (FixtureDir, PathBuf) {
    let root =
        env::temp_dir().canonicalize().unwrap().join(format!("vaultwarden-config-store-{}", crate::util::get_uuid()));
    fs::create_dir(&root).unwrap();
    let path = root.join("nested/preferences.json");
    (FixtureDir(root), path)
}

async fn check_load(store: &impl ConfigStore, path: &Path) {
    assert_eq!(store.capabilities(), []);

    let parent = path.parent().unwrap();
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::NotFound));
    assert!(builder.signups_allowed.is_none());
    assert!(!parent.exists());

    fs::create_dir(parent).unwrap();
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::NotFound));
    assert!(builder.signups_allowed.is_none());

    fs::write(path, r#"{"signups_allowed":false,"unknown":42}"#).unwrap();
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::Loaded));
    assert_eq!(builder.signups_allowed, Some(false));

    fs::write(path, r#"{"signups_allowed":false"#).unwrap();
    let Err(error) = store.load().await else {
        panic!("malformed JSON loaded successfully");
    };
    assert!(error.source().unwrap().is::<serde_json::Error>(), "{error:?}");
}

async fn check_save_and_delete(store: &impl ConfigStore, path: &Path) {
    // Pass prepared bytes as Config does before validating and activating the update.
    let json = "{\n  \"signups_allowed\": false\n}";
    store.save(json.to_owned()).await.unwrap();
    assert_eq!(fs::read(path).unwrap(), json.as_bytes());
    let (builder, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::Loaded));
    assert_eq!(builder.signups_allowed, Some(false));

    store.delete().await.unwrap();
    assert!(!path.exists());
    store.delete().await.unwrap();
    let (_, status) = store.load().await.unwrap();
    assert!(matches!(status, ConfigFileStatus::NotFound));
}

async fn check_storage_errors(store: &impl ConfigStore, path: &Path) {
    // A nonempty directory at the destination fails each operation even with elevated privileges.
    fs::create_dir_all(path).unwrap();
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

async fn config_store_contract<S: ConfigStore>(open: impl Fn(&Path) -> S) {
    let (_load_fixture, path) = fixture();
    check_load(&open(&path), &path).await;

    let (_save_fixture, path) = fixture();
    check_save_and_delete(&open(&path), &path).await;

    let (_error_fixture, path) = fixture();
    check_storage_errors(&open(&path), &path).await;
}

#[tokio::test]
async fn json_file_config_store_contract() {
    config_store_contract(|path| JsonFileConfigStore::new(path.to_str().unwrap().to_owned())).await;
}

#[cfg(unix)]
#[tokio::test]
async fn local_save_overwrites_in_place_with_existing_permissions() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let (_fixture, path) = fixture();
    let store = JsonFileConfigStore::new(path.to_str().unwrap().to_owned());
    store.save(r#"{"signups_allowed":false}"#.to_owned()).await.unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let original = fs::File::open(&path).unwrap();
    store.save("{}".to_owned()).await.unwrap();

    let updated = fs::metadata(&path).unwrap();
    assert_eq!(updated.ino(), original.metadata().unwrap().ino());
    assert_eq!(updated.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&path).unwrap(), b"{}");
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}
