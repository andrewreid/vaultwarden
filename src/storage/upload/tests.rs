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

/// As OpenDAL reports an answer of S3 that it has no kind for
fn answer(status: &str) -> opendal::Error {
    answer_of_kind(ErrorKind::Unexpected, status)
}

/// As OpenDAL reports an answer of S3 whose code it knows, which decides the kind whatever the status is
fn answer_of_kind(kind: ErrorKind, status: &str) -> opendal::Error {
    opendal::Error::new(kind, "S3Error { code: \"Other\" }")
        .with_context("uri", "http://localhost/bucket/item/file")
        .with_context("response", format!("Parts {{ status: {status}, version: HTTP/1.1, headers: {{}} }}"))
}

/// As OpenDAL reports an error of the system that it has no kind for
fn caused_by(kind: io::ErrorKind) -> opendal::Error {
    opendal::Error::new(ErrorKind::Unexpected, kind.to_string()).set_source(io::Error::from(kind))
}

/// Each error that a publication can end with, see docs/ha/FIL-03-upload-delete-recovery.md#failures
pub(in crate::storage) fn failures() -> Vec<(&'static str, opendal::Error, Failure)> {
    use Failure::{Exists, Refused, Unavailable, Unsupported};

    let error = |kind| opendal::Error::new(kind, "");
    vec![
        // The kinds of OpenDAL
        ("temporary", error(ErrorKind::Unexpected).set_temporary(), Unavailable),
        ("temporary, whatever its kind", error(ErrorKind::ConfigInvalid).set_temporary(), Unavailable),
        ("temporary, and repeated in vain", error(ErrorKind::Unexpected).set_persistent(), Unavailable),
        ("rate limited", error(ErrorKind::RateLimited), Unavailable),
        ("the condition is false", error(ErrorKind::ConditionNotMatch), Exists),
        ("409 that OpenDAL knows", error(ErrorKind::Conflict), Unavailable),
        ("no conditional rename", error(ErrorKind::Unsupported), Unsupported),
        ("denied", error(ErrorKind::PermissionDenied), Refused),
        ("no bucket", error(ErrorKind::ConfigInvalid), Refused),
        ("not found", error(ErrorKind::NotFound), Refused),
        ("a folder is a file", error(ErrorKind::NotADirectory), Refused),
        ("a file is a folder", error(ErrorKind::IsADirectory), Refused),
        ("damaged on its way", error(ErrorKind::ChecksumMismatch), Unavailable),
        ("something exists, but not by the condition", error(ErrorKind::AlreadyExists), Unavailable),
        ("the same file", error(ErrorKind::IsSameFile), Unavailable),
        ("a wrong range", error(ErrorKind::RangeNotSatisfied), Unavailable),
        ("nothing that is known, such as no credentials", error(ErrorKind::Unexpected), Unavailable),
        (
            "published, and the staged name stays",
            error(ErrorKind::PermissionDenied).with_context("service_operation", "RemoveStagedFile"),
            Unavailable,
        ),
        // Answers of S3 whose code decides the kind
        ("412 PreconditionFailed", answer_of_kind(ErrorKind::ConditionNotMatch, "412"), Exists),
        ("409 PreconditionFailed", answer_of_kind(ErrorKind::ConditionNotMatch, "409"), Unavailable),
        ("409 NoSuchBucket", answer_of_kind(ErrorKind::ConfigInvalid, "409"), Unavailable),
        ("500 PreconditionFailed", answer_of_kind(ErrorKind::ConditionNotMatch, "500"), Unavailable),
        ("500 NoSuchBucket", answer_of_kind(ErrorKind::ConfigInvalid, "500"), Unavailable),
        ("200 PreconditionFailed", answer_of_kind(ErrorKind::ConditionNotMatch, "200"), Unavailable),
        ("404 NoSuchBucket", answer_of_kind(ErrorKind::ConfigInvalid, "404"), Refused),
        ("403 AccessDenied", answer_of_kind(ErrorKind::PermissionDenied, "403"), Refused),
        // Answers of S3 without a kind
        ("408", answer("408"), Unavailable),
        ("429", answer("429"), Unavailable),
        ("599", answer("599"), Unavailable),
        ("409 with another code", answer("409"), Unavailable),
        ("412 with another code", answer("412"), Unavailable),
        ("the multipart upload is gone, perhaps completed", answer("404"), Unavailable),
        ("another region", answer("301"), Refused),
        ("an invalid request", answer("400"), Refused),
        ("no such method", answer("405"), Refused),
        ("no length", answer("411"), Refused),
        ("too large for the server", answer("413"), Refused),
        ("not implemented", answer("501"), Refused),
        ("501 PreconditionFailed", answer_of_kind(ErrorKind::ConditionNotMatch, "501"), Refused),
        ("502", answer("502"), Unavailable),
        ("503", answer("503"), Unavailable),
        ("504", answer("504"), Unavailable),
        ("505", answer("505"), Unavailable),
        ("a status that is not known", answer("418"), Unavailable),
        // Errors of the system: of the final rename, which are all permanent, and of a folder that is created
        ("timeout", caused_by(io::ErrorKind::TimedOut), Unavailable),
        ("interrupted", caused_by(io::ErrorKind::Interrupted), Unavailable),
        ("full disk", caused_by(io::ErrorKind::StorageFull), Unavailable),
        ("quota", caused_by(io::ErrorKind::QuotaExceeded), Unavailable),
        ("read-only, as after an error of the disk", caused_by(io::ErrorKind::ReadOnlyFilesystem), Unavailable),
        ("stale handle", caused_by(io::ErrorKind::StaleNetworkFileHandle), Unavailable),
        ("error of the disk", caused_by(io::ErrorKind::Other), Unavailable),
        ("the parent was removed", caused_by(io::ErrorKind::NotFound), Unavailable),
        ("another file system", caused_by(io::ErrorKind::CrossesDevices), Refused),
        ("folder is denied", caused_by(io::ErrorKind::PermissionDenied), Refused),
        ("folder below a file", caused_by(io::ErrorKind::NotADirectory), Refused),
        ("folder is a file", caused_by(io::ErrorKind::AlreadyExists), Refused),
        ("a folder is there", caused_by(io::ErrorKind::IsADirectory), Refused),
        ("too many links", caused_by(io::ErrorKind::TooManyLinks), Refused),
        ("name is too long", caused_by(io::ErrorKind::InvalidFilename), Refused),
        ("file is too large", caused_by(io::ErrorKind::FileTooLarge), Refused),
        ("invalid path", caused_by(io::ErrorKind::InvalidInput), Refused),
        ("not supported by the system", caused_by(io::ErrorKind::Unsupported), Refused),
    ]
}

#[test]
fn only_what_proves_a_refusal_is_one() {
    for (name, error, failure) in failures() {
        assert_eq!(Failure::of(&error), failure, "{name}");
        let (answer, code) = match failure {
            Failure::Exists => (publication_error(error), 400),
            Failure::Unavailable => (classify(error, true), 503),
            Failure::Refused | Failure::Unsupported => (classify(error, true), 400),
        };
        assert_eq!(answer.get_code(), code, "{name}");
        assert_eq!(answer.message() == ALREADY_UPLOADED, failure == Failure::Exists, "{name}");
    }
    for (name, error, _) in failures() {
        assert_eq!(classify(error, false).get_code(), 400, "{name}, standalone");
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
