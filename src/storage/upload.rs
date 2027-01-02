//! How uploads are stored in HA mode: whole, once, and only for as long as their row exists.
//! See docs/ha/FIL-03-upload-delete-recovery.md.

use std::{error::Error as _, io, path::PathBuf, sync::LazyLock, time::Duration};

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use opendal::{ErrorKind, Operator, services::Fs};
use rocket::{fs::TempFile, http::Status};
use tokio::{io::AsyncReadExt as _, time::timeout};

use super::{ha_mode, is_fs_operator, operator_for_path};
use crate::{CONFIG, api::EmptyResult, config::PathType, error::Error, provider::error_label};

/// Where the files of unfinished uploads are, below the folder that they will be in. It has to be on the same file system.
const STAGING_FOLDER: &str = ".incomplete";
/// How long the removal of an upload can take whose row is gone
const REMOVAL_LIMIT: Duration = Duration::from_secs(30);
const CHUNK: usize = 256 * 1024;

pub(crate) const ALREADY_UPLOADED: &str = "File has already been uploaded.";

/// The operator for the attachments and the file Sends in HA mode, which stages on a local folder.
pub(crate) fn operator(folder: &str) -> opendal::Result<Operator> {
    static STAGING_OPERATORS: LazyLock<DashMap<String, Operator>> = LazyLock::new(DashMap::new);

    if folder.starts_with("s3://") {
        return operator_for_path(folder);
    }
    if let Some(operator) = STAGING_OPERATORS.get(folder) {
        return Ok(operator.clone());
    }
    let staging = super::join_path(folder, STAGING_FOLDER);
    let operator = Operator::new(Fs::default().root(folder).atomic_write_dir(&staging))?;
    STAGING_OPERATORS.insert(folder.to_owned(), operator.clone());
    Ok(operator)
}

/// What an error of the storage says about the operation that failed
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// The storage evaluated the condition of a create-only write: something is at the key
    Exists,
    /// The storage can't do it at all
    Unsupported,
    /// The storage is set up so that it won't do it, now or later
    Refused,
    /// An outage, or nothing that is known. It may have been done, and may work later.
    Unavailable,
}

impl Failure {
    /// Only what proves a refusal is one. OpenDAL's own "permanent" doesn't: it also says so for each failure of the final
    /// rename, and for a 409, which means that the store did not decide.
    pub(super) fn of(error: &opendal::Error) -> Self {
        let status = http_status(error);
        // OpenDAL lets a code in the answer that it knows decide the kind, whatever the status is: a 409 or a 500 with
        // `PreconditionFailed` becomes `ConditionNotMatch`. So the status comes first
        if status == Some(501) {
            // The store doesn't have the condition, which no repeat changes
            return Self::Refused;
        }
        if error.is_temporary() || status.is_some_and(|status| matches!(status, 408 | 409 | 429 | 500..=599)) {
            return Self::Unavailable;
        }
        match error.kind() {
            // Only a 412 says that the store evaluated the condition. A local folder has no status, there the file exists
            ErrorKind::ConditionNotMatch if status.is_none_or(|status| status == 412) => Self::Exists,
            ErrorKind::Unsupported => Self::Unsupported,
            // OpenDAL reports this after the file was published, if only the staged name of it is left
            _ if error.to_string().contains("service_operation: RemoveStagedFile") => Self::Unavailable,
            ErrorKind::PermissionDenied
            | ErrorKind::NotFound
            | ErrorKind::ConfigInvalid
            | ErrorKind::IsADirectory
            | ErrorKind::NotADirectory => Self::Refused,
            // 401, 403 and 404 have a kind of their own
            ErrorKind::Unexpected
                if is_refused_by_system(error) || matches!(status, Some(301 | 400 | 405 | 411 | 413)) =>
            {
                Self::Refused
            }
            _ => Self::Unavailable,
        }
    }
}

fn is_refused_by_system(error: &opendal::Error) -> bool {
    error.source().and_then(|source| source.downcast_ref::<io::Error>()).is_some_and(is_refusal)
}

/// Whether an error of the system is about the folder or its file system, and not about its state
pub(super) fn is_refusal(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::CrossesDevices
            | io::ErrorKind::TooManyLinks
            | io::ErrorKind::InvalidFilename
            | io::ErrorKind::FileTooLarge
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::Unsupported
    )
}

/// The status that an S3 server answered with. OpenDAL has it only in the text of the error, before the answer itself.
fn http_status(error: &opendal::Error) -> Option<u16> {
    error.to_string().split_once("response: Parts { status: ")?.1.get(..3)?.parse().ok()
}

/// In HA mode a storage that is unavailable answers like any other dependency. Standalone it stays a 400.
pub(crate) fn file_error(error: opendal::Error) -> Error {
    classify(error, ha_mode())
}

fn classify(error: opendal::Error, ha_mode: bool) -> Error {
    let is_outage = ha_mode && Failure::of(&error) == Failure::Unavailable;
    let error = Error::from(error);
    if is_outage {
        error.with_code(Status::ServiceUnavailable.code)
    } else {
        error
    }
}

/// A file on its way to its key. It appears there whole when it is closed, and only if nothing is there.
pub(super) struct Publication {
    writer: opendal::Writer,
    /// The folders that have to be synced for the name of the file to last. None on S3.
    folders: Vec<PathBuf>,
    is_closed: bool,
}

impl Publication {
    pub(super) async fn open(operator: &Operator, folder: &str, name: &str) -> opendal::Result<Self> {
        let folders = if is_fs_operator(operator) {
            let root = PathBuf::from(folder);
            root.join(name).ancestors().skip(1).take_while(|path| path.starts_with(&root)).map(Into::into).collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            writer: operator.writer_with(name).if_not_exists(true).await?,
            folders,
            is_closed: false,
        })
    }

    pub(super) async fn write(&mut self, mut bytes: Bytes) -> opendal::Result<()> {
        while !bytes.is_empty() {
            self.writer.write(bytes.split_to(bytes.len().min(CHUNK))).await?;
        }
        Ok(())
    }

    /// Fails with `ConditionNotMatch` if something is at the key. What is there stays as it is.
    pub(super) async fn close(&mut self) -> opendal::Result<()> {
        self.writer.close().await?;
        self.is_closed = true;
        Ok(())
    }

    /// After `close()`. Without it a power failure can take the name of the file back.
    pub(super) async fn sync_folders(&self) -> io::Result<()> {
        for folder in &self.folders {
            match tokio::fs::File::open(folder).await {
                Ok(folder) => folder.sync_all().await?,
                // A deletion has removed it meanwhile, with the file
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Removes the staged file or the parts, unless it was published.
    pub(super) async fn abort(&mut self) -> opendal::Result<()> {
        if self.is_closed {
            return Ok(());
        }
        match self.writer.abort().await {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// An error says nothing about what is at the key: this upload may be there, or another one.
async fn publish(folder: &str, name: &str, file: &TempFile<'_>) -> EmptyResult {
    let operator = operator(folder).map_err(file_error)?;
    let mut publication = Publication::open(&operator, folder, name).await.map_err(publication_error)?;
    let unavailable = |error: io::Error| Error::from(error).with_code(Status::ServiceUnavailable.code);
    let published = async {
        let mut source = file.open().await.map_err(unavailable)?;
        let mut buffer = BytesMut::new();
        loop {
            buffer.reserve(CHUNK);
            if source.read_buf(&mut buffer).await.map_err(unavailable)? == 0 {
                break;
            }
            publication.write(buffer.split().freeze()).await.map_err(publication_error)?;
        }
        publication.close().await.map_err(publication_error)
    }
    .await;
    if let Err(error) = published {
        if let Err(cleanup) = publication.abort().await {
            warn!("The parts of an unfinished upload could not be removed: {}", error_label(&cleanup));
        }
        return Err(error);
    }
    publication.sync_folders().await.map_err(unavailable)
}

fn publication_error(error: opendal::Error) -> Error {
    if Failure::of(&error) == Failure::Exists {
        error!("{ALREADY_UPLOADED}");
        return Error::new_msg(ALREADY_UPLOADED);
    }
    file_error(error)
}

/// Stores an upload whose row was committed before, in HA mode only.
///
/// `is_present` tells from a transaction of its own whether the row is still there. Only once it has is the upload
/// acknowledged, and only if it says no is the file removed again: a deletion that was committed meanwhile may have looked
/// for it before it was there. If it fails the file stays, as the row may be there.
pub(crate) async fn store<P, PFut, R, RFut>(
    path_type: &PathType,
    name: &str,
    file: &TempFile<'_>,
    is_present: P,
    remove: R,
    gone: Error,
) -> EmptyResult
where
    P: FnOnce() -> PFut,
    PFut: Future<Output = Result<bool, Error>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = EmptyResult>,
{
    publish(&CONFIG.storage_path(path_type)?, name, file).await?;
    confirm(name, is_present, remove, REMOVAL_LIMIT, gone).await
}

async fn confirm<P, PFut, R, RFut>(
    name: &str,
    is_present: P,
    remove: R,
    removal_limit: Duration,
    gone: Error,
) -> EmptyResult
where
    P: FnOnce() -> PFut,
    PFut: Future<Output = Result<bool, Error>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = EmptyResult>,
{
    if is_present().await.map_err(|error| error.with_code(Status::ServiceUnavailable.code))? {
        return Ok(());
    }
    let removed = timeout(removal_limit, remove()).await.unwrap_or_else(|_| {
        Err(Error::new_msg("The storage took too long").with_code(Status::ServiceUnavailable.code))
    });
    if let Err(error) = removed {
        error!("The upload {name} was deleted while it was stored, and its file could not be removed");
        if error.get_code() == Status::ServiceUnavailable.code {
            return Err(error);
        }
    }
    Err(gone)
}

#[cfg(test)]
pub(super) mod tests;
