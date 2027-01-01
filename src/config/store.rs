use std::path::Path;

use super::ConfigBuilder;
use crate::{error::Error, provider::Capability, storage};

#[derive(Clone, Copy, Serialize)]
pub enum ConfigFileStatus {
    NotFound,
    Loaded,
    Error,
}

pub(crate) trait ConfigStore: Send + Sync {
    /// A missing file returns an empty builder and `NotFound`. Read and parse errors retain their source.
    fn load(&self) -> impl Future<Output = Result<(ConfigBuilder, ConfigFileStatus), Error>> + Send;

    /// Writes the JSON prepared before validation and activation.
    fn save(&self, config_json: String) -> impl Future<Output = Result<(), Error>> + Send;

    fn delete(&self) -> impl Future<Output = Result<(), Error>> + Send;
    #[allow(dead_code, reason = "pending provider integration")]
    fn capabilities(&self) -> &'static [Capability];
}

pub(super) struct JsonFileConfigStore {
    path: String,
    parent_dir: String,
    filename: String,
}

impl JsonFileConfigStore {
    pub(super) fn new(path: String) -> Self {
        let parent_dir = storage::parent(&path).unwrap_or_else(|| "data".to_owned());
        let filename = storage::file_name(&path).unwrap_or_else(|| "config.json".to_owned());
        Self {
            path,
            parent_dir,
            filename,
        }
    }

    pub(super) fn path(&self) -> &str {
        &self.path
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
        &[]
    }
}
