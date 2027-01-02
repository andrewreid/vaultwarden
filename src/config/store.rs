use std::{future::ready, path::Path};

use super::{
    ConfigBuilder,
    release::{ExpectedRelease, Release, ReleaseError, check_s3_path},
};
use crate::{error::Error, provider::Capability, storage};

#[derive(Clone, Copy, Serialize)]
pub enum ConfigFileStatus {
    NotFound,
    Loaded,
    Error,
}

pub(crate) trait ConfigStore: Send + Sync {
    /// The writable JSON store treats an absent file as `NotFound`. The managed store requires a pinned release.
    fn load(&self) -> impl Future<Output = Result<(ConfigBuilder, ConfigFileStatus), Error>> + Send;

    /// Writes the JSON prepared before validation and activation.
    fn save(&self, config_json: String) -> impl Future<Output = Result<(), Error>> + Send;

    fn delete(&self) -> impl Future<Output = Result<(), Error>> + Send;
    fn capabilities(&self) -> &'static [Capability];
}

pub(crate) struct JsonFileConfigStore {
    path: String,
    parent_dir: String,
    filename: String,
}

impl JsonFileConfigStore {
    pub(crate) const CAPABILITIES: &'static [Capability] = &[];

    pub(super) fn new(path: String) -> Self {
        let parent_dir = storage::parent(&path).unwrap_or_else(|| "data".to_owned());
        let filename = storage::file_name(&path).unwrap_or_else(|| "config.json".to_owned());
        Self {
            path,
            parent_dir,
            filename,
        }
    }
}

impl ConfigStore for JsonFileConfigStore {
    async fn load(&self) -> Result<(ConfigBuilder, ConfigFileStatus), Error> {
        // The Fs operator would create the folder if it doesn't exist, which we never want
        if !self.parent_dir.starts_with("s3://") && !Path::new(&self.parent_dir).is_dir() {
            return Ok((ConfigBuilder::default(), ConfigFileStatus::NotFound));
        }
        let operator = storage::operator_for_path(&self.parent_dir)?;
        let config_bytes = match operator.read(&self.filename).await {
            Ok(bytes) => bytes,
            // No config file is fine, should not return any error
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => {
                return Ok((ConfigBuilder::default(), ConfigFileStatus::NotFound));
            }
            // Any other error might be an issue and should be passed back to the caller
            Err(e) => return Err(e.into()),
        };
        let builder = serde_json::from_slice(&config_bytes.to_vec())?;
        println!("[INFO] Using saved config from `{}` for configuration.\n", self.path);
        Ok((builder, ConfigFileStatus::Loaded))
    }

    async fn save(&self, config_json: String) -> Result<(), Error> {
        let operator = storage::operator_for_path(&self.parent_dir)?;
        operator.write(&self.filename, config_json).await?;
        Ok(())
    }

    async fn delete(&self) -> Result<(), Error> {
        let operator = storage::operator_for_path(&self.parent_dir)?;
        operator.delete(&self.filename).await?;
        Ok(())
    }

    fn capabilities(&self) -> &'static [Capability] {
        Self::CAPABILITIES
    }
}

pub(crate) struct ManagedJsonRelease {
    path: String,
    expected: ExpectedRelease,
}

/// Reads a file of a managed server. Unlike the Fs operator this doesn't create its folder.
pub(super) async fn read_file(path: &str) -> Result<Vec<u8>, ReleaseError> {
    if path.starts_with("s3://") {
        let parent = storage::parent(path).ok_or(ReleaseError::Unavailable)?;
        let filename = storage::file_name(path).ok_or(ReleaseError::Unavailable)?;
        let operator = storage::operator_for_path(&parent).map_err(|_| ReleaseError::Unavailable)?;
        match operator.read(&filename).await {
            Ok(bytes) => Ok(bytes.to_vec()),
            Err(error) if error.kind() == opendal::ErrorKind::NotFound => Err(ReleaseError::NotFound),
            Err(_) => Err(ReleaseError::Unavailable),
        }
    } else {
        match tokio::fs::read(path).await {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(ReleaseError::NotFound),
            Err(_) => Err(ReleaseError::Unavailable),
        }
    }
}

impl ManagedJsonRelease {
    pub(crate) const CAPABILITIES: &'static [Capability] = &[Capability::Managed];

    pub(super) fn new(path: String, expected: ExpectedRelease) -> Self {
        Self {
            path,
            expected,
        }
    }

    pub(super) async fn load_release(&self) -> Result<Release, ReleaseError> {
        check_s3_path("CONFIG_FILE", &self.path)?;
        Release::from_bytes(&read_file(&self.path).await?, &self.expected)
    }

    fn mutation_refusal(&self) -> Error {
        Error::new_msg(format!(
            "Configuration is managed. Release {} is read-only. Deploy a new release to change it.",
            self.expected.revision
        ))
    }
}

impl ConfigStore for ManagedJsonRelease {
    async fn load(&self) -> Result<(ConfigBuilder, ConfigFileStatus), Error> {
        let release = self.load_release().await.map_err(|error| Error::new_msg(error.to_string()))?;
        Ok((release.into_policy(), ConfigFileStatus::Loaded))
    }

    fn save(&self, _config_json: String) -> impl Future<Output = Result<(), Error>> + Send {
        ready(Err(self.mutation_refusal()))
    }

    fn delete(&self) -> impl Future<Output = Result<(), Error>> + Send {
        ready(Err(self.mutation_refusal()))
    }

    fn capabilities(&self) -> &'static [Capability] {
        Self::CAPABILITIES
    }
}

/// The store that `VW_HA_CONFIG_MODE` selects
pub(super) enum SelectedConfigStore {
    Json(JsonFileConfigStore),
    Managed(ManagedJsonRelease),
}

impl ConfigStore for SelectedConfigStore {
    async fn load(&self) -> Result<(ConfigBuilder, ConfigFileStatus), Error> {
        match self {
            Self::Json(store) => store.load().await,
            Self::Managed(store) => store.load().await,
        }
    }

    async fn save(&self, config_json: String) -> Result<(), Error> {
        match self {
            Self::Json(store) => store.save(config_json).await,
            Self::Managed(store) => store.save(config_json).await,
        }
    }

    async fn delete(&self) -> Result<(), Error> {
        match self {
            Self::Json(store) => store.delete().await,
            Self::Managed(store) => store.delete().await,
        }
    }

    fn capabilities(&self) -> &'static [Capability] {
        match self {
            Self::Json(store) => store.capabilities(),
            Self::Managed(store) => store.capabilities(),
        }
    }
}
