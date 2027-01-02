use std::pin::pin;

use futures::poll;

use super::{
    upload::tests::{Folder, entries, failures, without_sync},
    *,
};

fn is_clean(folder: &Folder) -> bool {
    folder.staged() == 0 && entries(&folder.0.join(PROBE_FOLDER)) == 0
}

#[tokio::test]
async fn a_local_folder_is_capable_and_left_clean() {
    let folder = Folder::new();
    // Replicas that start together don't get in each other's way, and neither does a second run
    for verdict in <[Verdict; 2]>::from(tokio::join!(check(folder.path()), check(folder.path()))) {
        assert_eq!(verdict, Verdict::Capable);
    }
    assert_eq!(check(folder.path()).await, Verdict::Capable);
    assert!(is_clean(&folder));
}

#[tokio::test]
async fn both_uploads_are_staged_before_the_first_is_published() {
    let folder = Folder::new();
    let operator = upload::operator(folder.path()).unwrap();
    let mut probe = Probe::new(&operator, folder.path(), format!("{PROBE_FOLDER}/run/put"), 512);
    probe.stage().await.unwrap();
    assert_eq!(folder.staged(), 2);
    assert!(!folder.0.join(&probe.key).exists());
    // Given up before either was published, as at the time limit
    assert_eq!(probe.remove().await, Verdict::Capable);
    assert_eq!(folder.staged(), 0);
}

#[tokio::test]
async fn a_key_that_is_taken_is_no_proof() {
    let folder = Folder::new();
    let operator = upload::operator(folder.path()).unwrap();
    let key = format!("{PROBE_FOLDER}/run/put");
    std::fs::create_dir_all(folder.0.join(PROBE_FOLDER).join("run")).unwrap();
    std::fs::write(folder.0.join(&key), "other").unwrap();
    let mut probe = Probe::new(&operator, folder.path(), key, 512);
    assert_eq!(probe.run(REPLACED).await, Verdict::Incapable(REFUSED));
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_cannot_be_written_is_incapable() {
    use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

    let folder = Folder::new();
    upload::operator(folder.path()).unwrap();
    std::fs::set_permissions(&folder.0, Permissions::from_mode(0o500)).unwrap();
    // Permissions don't stop root
    let is_root = std::fs::create_dir(folder.0.join("test")).is_ok();
    let verdict = check(folder.path()).await;
    std::fs::set_permissions(&folder.0, Permissions::from_mode(0o700)).unwrap();
    if !is_root {
        assert_eq!(verdict, Verdict::Incapable(REFUSED));
    }
    assert!(is_clean(&folder));
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_cannot_be_synced_is_incapable() {
    let folder = Folder::new();
    if let Some(verdict) = without_sync(&folder.0, check(folder.path())).await {
        assert_eq!(verdict, Verdict::Incapable(NOT_SYNCED));
    }
    assert!(is_clean(&folder));
}

/// The time limit can end the check while it writes, before both are staged.
#[tokio::test]
async fn an_upload_that_is_interrupted_while_it_is_written_is_removed() {
    let folder = Folder::new();
    let operator = upload::operator(folder.path()).unwrap();
    let mut probe = Probe::new(&operator, folder.path(), format!("{PROBE_FOLDER}/run/put"), 64 * 1024 * 1024);
    let has_written = || {
        let staged = std::fs::read_dir(folder.0.join(".incomplete")).unwrap();
        staged.flatten().any(|file| file.metadata().is_ok_and(|file| file.len() > 0))
    };
    {
        let mut stage = pin!(probe.stage());
        while !has_written() {
            assert!(poll!(&mut stage).is_pending());
            tokio::task::yield_now().await;
        }
    }
    assert!(folder.staged() > 0);
    assert_eq!(probe.remove().await, Verdict::Capable);
    assert_eq!(folder.staged(), 0);
}

/// OpenDAL creates the folders that are missing when it is set up.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_cannot_be_set_up_is_incapable_only_if_that_is_a_refusal() {
    let parent = Folder::new();
    std::fs::write(parent.0.join("file"), "").unwrap();
    let verdict = check(parent.0.join("file/attachments").to_str().unwrap()).await;
    assert_eq!(verdict, Verdict::Incapable(REFUSED), "below a file");

    // An error that says nothing about the storage, like a full disk but without having to fill one
    let folder = parent.0.join("attachments");
    std::os::unix::fs::symlink(&folder, &folder).unwrap();
    assert_eq!(check(folder.to_str().unwrap()).await, Verdict::Unreachable);
    std::fs::remove_file(&folder).unwrap();
    assert_eq!(check(folder.to_str().unwrap()).await, Verdict::Capable, "a repeated check sets it up again");
}

#[test]
fn tells_an_outage_from_a_storage_that_cannot_do_it() {
    for (name, error, failure) in failures() {
        let verdict = match failure {
            Failure::Unavailable => Verdict::Unreachable,
            Failure::Unsupported => Verdict::Incapable(UNSUPPORTED),
            Failure::Exists | Failure::Refused => Verdict::Incapable(REFUSED),
        };
        assert_eq!(Verdict::of(&error), verdict, "{name}");
    }
}
