use std::{cell::Cell, path::Path};

use super::*;
use crate::util::get_uuid;

/// A folder that is removed again
pub(in crate::storage) struct Folder(pub PathBuf);

impl Folder {
    pub(in crate::storage) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("vw-storage-{}", get_uuid()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub(in crate::storage) fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }

    pub(in crate::storage) fn staged(&self) -> usize {
        entries(&self.0.join(STAGING_FOLDER))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

pub(in crate::storage) fn entries(path: &Path) -> usize {
    std::fs::read_dir(path).map_or(0, Iterator::count)
}

fn file(content: &'static str) -> TempFile<'static> {
    TempFile::Buffered {
        content: content.as_bytes(),
    }
}

#[tokio::test]
async fn publishes_a_whole_file_once() {
    let folder = Folder::new();
    publish(folder.path(), "item/file", &file("first")).await.unwrap();
    let refused = publish(folder.path(), "item/file", &file("second, which is longer")).await.unwrap_err();
    assert_eq!((refused.get_code(), refused.message()), (400, ALREADY_UPLOADED));
    assert_eq!(std::fs::read(folder.0.join("item/file")).unwrap(), b"first");
    assert_eq!(folder.staged(), 0);
}

#[tokio::test]
async fn of_two_uploads_at_once_the_later_leaves_the_earlier() {
    let folder = Folder::new();
    let operator = operator(folder.path()).unwrap();
    let mut uploads = Vec::new();
    for content in ["first", "second"] {
        let mut upload = Publication::open(&operator, folder.path(), "item/file").await.unwrap();
        upload.write(content.into()).await.unwrap();
        uploads.push(upload);
    }
    assert_eq!(folder.staged(), 2);
    assert!(!folder.0.join("item/file").exists(), "nothing is at the key before it is closed");

    uploads[0].close().await.unwrap();
    assert_eq!(uploads[1].close().await.unwrap_err().kind(), ErrorKind::ConditionNotMatch);
    for upload in &mut uploads {
        upload.abort().await.unwrap();
    }
    assert_eq!(std::fs::read(folder.0.join("item/file")).unwrap(), b"first");
    assert_eq!(folder.staged(), 0);
}

#[tokio::test]
async fn an_upload_that_is_given_up_leaves_nothing() {
    let folder = Folder::new();
    let operator = operator(folder.path()).unwrap();
    let mut upload = Publication::open(&operator, folder.path(), "item/file").await.unwrap();
    upload.write("first".into()).await.unwrap();
    upload.abort().await.unwrap();
    assert_eq!(folder.staged(), 0);
    publish(folder.path(), "item/file", &file("second")).await.unwrap();
}

#[tokio::test]
async fn syncs_the_folders_of_the_file() {
    let folder = Folder::new();
    let operator = operator(folder.path()).unwrap();
    let upload = Publication::open(&operator, folder.path(), "item/file").await.unwrap();
    assert_eq!(upload.folders, [folder.0.join("item"), folder.0.clone()]);
    // A deletion can remove that of the item
    std::fs::remove_dir_all(folder.0.join("item")).ok();
    upload.sync_folders().await.unwrap();
}

/// Runs `action` while files can be created in `folder`, but the folder can't be opened to sync it. Returns nothing for
/// root, which permissions don't stop.
#[cfg(unix)]
pub(in crate::storage) async fn without_sync<T>(folder: &Path, action: impl Future<Output = T>) -> Option<T> {
    use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

    std::fs::set_permissions(folder, Permissions::from_mode(0o300)).unwrap();
    let is_root = std::fs::File::open(folder).is_ok();
    let result = action.await;
    std::fs::set_permissions(folder, Permissions::from_mode(0o700)).unwrap();
    (!is_root).then_some(result)
}

#[cfg(unix)]
#[tokio::test]
async fn an_upload_whose_folder_cannot_be_synced_is_not_acknowledged() {
    let folder = Folder::new();
    let item = folder.0.join("item");
    std::fs::create_dir(&item).unwrap();
    if let Some(result) = without_sync(&item, publish(folder.path(), "item/file", &file("first"))).await {
        assert_eq!(result.unwrap_err().get_code(), 503);
    }
    assert_eq!(std::fs::read(item.join("file")).unwrap(), b"first", "it may be there after a restart");
}

#[test]
fn only_an_outage_is_unavailable_and_only_in_ha_mode() {
    let error = |kind| opendal::Error::new(kind, "");
    let caused_by = |kind: io::ErrorKind| error(ErrorKind::Unexpected).set_source(io::Error::from(kind));
    for (name, error, code) in [
        ("temporary", error(ErrorKind::Unexpected).set_temporary(), 503),
        ("rate limited", error(ErrorKind::RateLimited).set_temporary(), 503),
        ("409 of a multipart completion, which OpenDAL calls permanent", error(ErrorKind::Conflict), 503),
        ("full disk at the final rename", caused_by(io::ErrorKind::StorageFull).set_permanent(), 503),
        ("quota at the final rename", caused_by(io::ErrorKind::QuotaExceeded).set_permanent(), 503),
        ("another file system", caused_by(io::ErrorKind::CrossesDevices), 400),
        ("denied", error(ErrorKind::PermissionDenied), 400),
        ("no bucket", error(ErrorKind::ConfigInvalid), 400),
        ("no conditional rename", error(ErrorKind::Unsupported), 400),
        ("not found", error(ErrorKind::NotFound), 400),
    ] {
        assert_eq!(classify(error, true).get_code(), code, "{name}");
    }
    for error in [error(ErrorKind::Unexpected).set_temporary(), error(ErrorKind::Conflict)] {
        assert_eq!(classify(error, false).get_code(), 400);
    }
}

#[tokio::test]
async fn removes_a_file_only_if_its_row_is_gone() {
    let outage = || Error::new_msg("outage").with_code(503);
    let gone = || Error::new_msg("gone").with_code(404);
    for (name, present, removal, code, removals) in [
        ("present", Ok(true), Ok(()), 200, 0),
        ("unknown", Err(outage()), Ok(()), 503, 0),
        // An error that isn't an outage doesn't say that the row is gone either
        ("refused", Err(Error::new_msg("refused")), Ok(()), 503, 0),
        ("gone", Ok(false), Ok(()), 404, 1),
        ("gone, and the storage is unavailable", Ok(false), Err(outage()), 503, 1),
        ("gone, and the storage refuses", Ok(false), Err(Error::new_msg("denied")), 404, 1),
    ] {
        let removed = Cell::new(0);
        let remove = || {
            removed.set(removed.get() + 1);
            async { removal }
        };
        let result = confirm("item/file", async || present, remove, REMOVAL_LIMIT, gone()).await;
        assert_eq!(result.map_or_else(|error| error.get_code(), |()| 200), code, "{name}");
        assert_eq!(removed.get(), removals, "{name}");
    }
}

#[tokio::test]
async fn a_removal_that_hangs_is_an_outage() {
    let gone = Error::new_msg("gone").with_code(404);
    let result = confirm("item/file", async || Ok(false), std::future::pending, Duration::from_millis(1), gone).await;
    assert_eq!(result.unwrap_err().get_code(), 503);
}
