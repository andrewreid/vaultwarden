//! Checks at the start of a server in HA mode that its storage doesn't replace a file that exists. Nothing else keeps an
//! upload that was acknowledged from being overwritten by a delayed one.
//! See docs/ha/FIL-03-upload-delete-recovery.md#startup-check.

use std::{path::Path, sync::OnceLock, time::Duration};

use bytes::Bytes;
use opendal::{ErrorKind, Operator};
use rocket::http::Status;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::{
    ha_mode, is_fs_operator, upload,
    upload::{Failure, Publication},
};
use crate::{CONFIG, api::EmptyResult, config::PathType, crypto, error::Error};

const PROBE_FOLDER: &str = ".probe";
/// For all cases of a folder together
const LIMIT: Duration = Duration::from_mins(1);
const CLEANUP_LIMIT: Duration = Duration::from_secs(30);
const FIRST_REPEAT: Duration = Duration::from_secs(15);
const LAST_REPEAT: Duration = Duration::from_mins(5);

const REPLACED: &str = "a second write replaced an existing object";
const REPLACED_MULTIPART: &str = "a second multipart completion replaced an existing object";
const UNSUPPORTED: &str = "conditional publication is not supported by this filesystem";
const NOT_SYNCED: &str = "directories cannot be synced";
const REFUSED: &str = "the check object could not be written, read back or deleted (permissions or configuration)";

struct Root {
    setting: &'static str,
    path_type: PathType,
    /// Whether the storage is capable, once that is known. It isn't asked again.
    is_capable: OnceLock<bool>,
}

static ROOTS: [Root; 2] =
    [Root::new("ATTACHMENTS_FOLDER", PathType::Attachments), Root::new("SENDS_FOLDER", PathType::Sends)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Capable,
    Incapable(&'static str),
    Unreachable,
}

impl Verdict {
    fn of(error: &opendal::Error) -> Self {
        match Failure::of(error) {
            Failure::Unsupported => Self::Incapable(UNSUPPORTED),
            Failure::Exists | Failure::Refused => Self::Incapable(REFUSED),
            Failure::Unavailable => Self::Unreachable,
        }
    }
}

impl Root {
    const fn new(setting: &'static str, path_type: PathType) -> Self {
        Self {
            setting,
            path_type,
            is_capable: OnceLock::new(),
        }
    }

    fn warn_unreachable(&self) {
        warn!(
            "File storage for {} could not be checked, it is temporarily unavailable. For S3 the credentials can also be \
            missing, which looks the same. Uploads answer 503 until the check passes. It is repeated in the background.",
            self.setting
        );
    }

    /// Returns whether the verdict is final.
    async fn check(&self) -> Result<bool, String> {
        let verdict = match CONFIG.storage_path(&self.path_type) {
            Ok(folder) => check(&folder).await,
            Err(_) => Verdict::Incapable(REFUSED),
        };
        match verdict {
            Verdict::Capable => {
                self.is_capable.get_or_init(|| true);
                info!("File storage check passed for {}", self.setting);
                Ok(true)
            }
            Verdict::Unreachable => Ok(false),
            Verdict::Incapable(reason) => {
                self.is_capable.get_or_init(|| false);
                Err(format!(
                    "File storage check failed for {}: {reason}. High-availability mode needs storage that refuses to \
                    replace an existing object: If-None-Match on PutObject and CompleteMultipartUpload for S3, a \
                    no-replace rename or a hard link for a directory. See docs/ha/FIL-03-upload-delete-recovery.md.",
                    self.setting
                ))
            }
        }
    }
}

/// Runs before the server accepts requests. Returns why it can't start.
pub(crate) async fn at_start() -> Result<(), String> {
    if !ha_mode() {
        return Ok(());
    }
    info!(
        "File cleanup assumes that every server of this deployment runs this version or a newer one, and that database \
        and file storage were restored from the same point in time."
    );
    let mut unreachable = Vec::new();
    let mut local = Vec::new();
    for root in &ROOTS {
        if !CONFIG.storage_path(&root.path_type).is_ok_and(|folder| folder.starts_with("s3://")) {
            local.push(root.setting);
        }
        if !root.check().await? {
            root.warn_unreachable();
            unreachable.push(root);
        }
    }
    if !local.is_empty() {
        warn!(
            "{} {}. In high-availability mode this is supported only if all replicas run on one host and use the same \
            local filesystem. Network filesystems (NFS, SMB, CephFS and others) are not qualified in this release, also \
            where the storage check passes.",
            local.join(" and "),
            if local.len() == 1 {
                "is a local directory"
            } else {
                "are local directories"
            }
        );
    }
    if !unreachable.is_empty() {
        tokio::spawn(repeat(unreachable));
    }
    Ok(())
}

/// A verdict that comes this late doesn't stop the server: only uploads need the storage, and they are refused already.
async fn repeat(mut unreachable: Vec<&'static Root>) {
    let mut delay = FIRST_REPEAT;
    while !unreachable.is_empty() {
        sleep(delay).await;
        delay = (delay * 2).min(LAST_REPEAT);
        let mut remaining = Vec::new();
        for root in unreachable {
            match root.check().await {
                Ok(true) => {}
                Ok(false) => {
                    root.warn_unreachable();
                    remaining.push(root);
                }
                Err(message) => error!("{message} Uploads stay unavailable, and the next start will fail."),
            }
        }
        unreachable = remaining;
    }
}

/// Every upload and reservation in HA mode asks this first. Downloads and deletions don't depend on it.
pub(crate) fn admit(path_type: &PathType) -> EmptyResult {
    if !ha_mode() || is_capable(path_type) == Some(true) {
        return Ok(());
    }
    Err(Error::new_msg("The file storage has not passed its check").with_code(Status::ServiceUnavailable.code))
}

fn is_capable(path_type: &PathType) -> Option<bool> {
    let index = usize::from(matches!(path_type, PathType::Sends));
    ROOTS[index].is_capable.get().copied()
}

/// For the diagnostics of a managed server
pub(crate) fn states() -> serde_json::Value {
    let state = |path_type| match is_capable(path_type) {
        Some(true) => "verified",
        Some(false) => "incapable",
        None => "not verified yet",
    };
    json!({"attachments": state(&PathType::Attachments), "sends": state(&PathType::Sends)})
}

async fn check(folder: &str) -> Verdict {
    // Creates the folders that are missing, which a full disk can prevent
    let operator = match upload::operator(folder) {
        Ok(operator) => operator,
        Err(error) => return Verdict::of(&error),
    };
    let is_local = is_fs_operator(&operator);
    // For this run only: what is left of an earlier one, such as a write that arrives late, says nothing about the storage
    let run = format!("{PROBE_FOLDER}/{}", crypto::generate_id::<16>());
    let deadline = Instant::now() + LIMIT;
    let mut verdict = Verdict::Capable;
    for (case, size, replaced) in [("put", 512, REPLACED), ("multipart", 5 * 1024 * 1024 + 1, REPLACED_MULTIPART)] {
        // There are no parts on a file system
        if verdict != Verdict::Capable || is_local && case == "multipart" {
            break;
        }
        let mut probe = Probe::new(&operator, folder, format!("{run}/{case}"), size);
        verdict = timeout_at(deadline, probe.run(replaced)).await.unwrap_or(Verdict::Unreachable);
        let removed = timeout(CLEANUP_LIMIT, probe.remove()).await.unwrap_or(Verdict::Unreachable);
        match (verdict, removed) {
            (Verdict::Capable, Verdict::Unreachable) => {
                warn!("An object of the file storage check could not be removed, it stays below {PROBE_FOLDER}/");
            }
            (Verdict::Capable | Verdict::Unreachable, Verdict::Incapable(_)) => verdict = removed,
            _ => {}
        }
    }
    if is_local {
        // Only if it is empty
        drop(tokio::fs::remove_dir(Path::new(folder).join(run)).await);
    }
    verdict
}

/// Two uploads for the same key
struct Probe<'a> {
    operator: &'a Operator,
    folder: &'a str,
    key: String,
    contents: [Bytes; 2],
    writers: Vec<Publication>,
}

impl<'a> Probe<'a> {
    fn new(operator: &'a Operator, folder: &'a str, key: String, size: usize) -> Self {
        Self {
            operator,
            folder,
            key,
            contents: [vec![b'a'; size].into(), vec![b'b'; size + 1].into()],
            writers: Vec::with_capacity(2),
        }
    }

    /// Opens and writes both. A writer for a local folder gives up as soon as it finds a file when it is opened, so one that
    /// is only opened after the other was closed would say nothing about the rename that protects the file.
    async fn stage(&mut self) -> opendal::Result<()> {
        for content in &self.contents {
            // `remove()` has to find it even if the time limit ends this while it writes
            self.writers.push(Publication::open(self.operator, self.folder, &self.key).await?);
            self.writers.last_mut().expect("it was just added").write(content.clone()).await?;
        }
        Ok(())
    }

    async fn run(&mut self, replaced: &'static str) -> Verdict {
        self.try_run(replaced).await.unwrap_or_else(|error| Verdict::of(&error))
    }

    async fn try_run(&mut self, replaced: &'static str) -> opendal::Result<Verdict> {
        self.stage().await?;
        let [first, second] = self.writers.as_mut_slice() else {
            unreachable!("both were opened")
        };
        first.close().await?;
        match second.close().await {
            Ok(()) => return Ok(Verdict::Incapable(replaced)),
            Err(error) if error.kind() == ErrorKind::ConditionNotMatch => {}
            Err(error) => return Err(error),
        }
        // A storage can refuse the second and replace the first nevertheless
        if self.operator.read(&self.key).await?.to_bytes() != self.contents[0] {
            return Ok(Verdict::Incapable(replaced));
        }
        if let Err(error) = first.sync_folders().await {
            return Ok(if upload::is_refusal(&error) {
                Verdict::Incapable(NOT_SYNCED)
            } else {
                Verdict::Unreachable
            });
        }
        Ok(Verdict::Capable)
    }

    /// Returns whether all could be removed.
    async fn remove(&mut self) -> Verdict {
        let mut verdict = Verdict::Capable;
        for writer in &mut self.writers {
            if let Err(error) = writer.abort().await {
                verdict = Verdict::of(&error);
            }
        }
        match self.operator.delete(&self.key).await {
            Err(error) if error.kind() != ErrorKind::NotFound => Verdict::of(&error),
            _ => verdict,
        }
    }
}

#[cfg(test)]
mod tests;
