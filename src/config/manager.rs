//! Assembles, validates and activates the configuration. See docs/ha/CFG-03-config-manager.md.

use std::sync::{Arc, RwLock, atomic::Ordering};

use tokio::sync::Mutex;

use super::{
    ConfigBuilder, ConfigItems, SKIP_CONFIG_VALIDATION,
    release::{ReleaseError, validate_managed},
    store::{ConfigFileStatus, ConfigStore},
    validate_config,
};
use crate::{error::Error, provider::Capability};

/// The settings in effect, with where they came from. It never changes, a save or reset replaces it as a whole.
pub(super) struct EffectiveConfig {
    pub(super) config: ConfigItems,
    /// The environment variables that the saved settings override.
    pub(super) overrides: Vec<&'static str>,
    /// What the saved settings of this snapshot were based on. The store only reports the outcome of a single load.
    pub(super) status: ConfigFileStatus,
}

pub(super) struct ConfigManager<S> {
    store: S,
    /// The environment as it was at startup, which a save or reset doesn't read again.
    env: ConfigBuilder,
    active: RwLock<Arc<EffectiveConfig>>,
    /// Held while a change is stored and activated, so that they have one order. Readers never wait for it.
    changes: Mutex<()>,
}

impl<S: ConfigStore> ConfigManager<S> {
    /// Activates the legacy environment with the settings in `store` on top. If those can't be loaded, this reports `location`
    /// and continues without them.
    pub(super) async fn load(env: ConfigBuilder, store: S, location: &str) -> Result<Self, Error> {
        if store.capabilities().contains(&Capability::Managed) {
            return Err(Error::new_msg("Managed configuration requires release assembly"));
        }
        let (saved, status) = match store.load().await {
            Ok(loaded) => loaded,
            Err(e) => {
                println!(
                    "[ERROR] Failed to load configuration from `{location}`\n\
                    #####################################################################################\n\
                    # The file seems to exist but might contain invalid JSON or invalid values.         #\n\
                    # Check the syntax and make sure every value is valid and within its allowed range. #\n\
                    # This file is not used until those errors are resolved.                            #\n\
                    #####################################################################################\n\
                {e:?}\n"
                );
                (ConfigBuilder::default(), ConfigFileStatus::Error)
            }
        };

        // Create merged config, config file overwrites env
        let mut overrides = Vec::new();
        let builder = env.merge(&saved, true, &mut overrides);

        if builder.icon_blacklist_regex.is_some() || builder.icon_blacklist_non_global_ips.is_some() {
            // We can't use warn! here because logging isn't setup yet.
            println!(
                "[DEPRECATED]: `ICON_BLACKLIST_REGEX` or `ICON_BLACKLIST_NON_GLOBAL_IPS` is set. Please use \
                 `HTTP_REQUEST_BLOCK_REGEX` and `HTTP_REQUEST_BLOCK_NON_GLOBAL_IPS` instead."
            );
        }

        // Fill any missing with defaults
        let config = builder.build();
        if !SKIP_CONFIG_VALIDATION.load(Ordering::Relaxed) {
            builder.warn_test_only_options();
            validate_config(&config, false)?;
        }

        Ok(Self::with_snapshot(
            env,
            store,
            EffectiveConfig {
                config,
                overrides,
                status,
            },
        ))
    }

    /// Activates a preassembled release. Never reads a store or falls back to another builder.
    pub(super) fn activate(builder: ConfigBuilder, store: S, status: ConfigFileStatus) -> Result<Self, ReleaseError> {
        let config = builder.build();
        if !SKIP_CONFIG_VALIDATION.load(Ordering::Relaxed) {
            builder.warn_test_only_options();
            validate_managed(&config, builder.http_request_block_non_global_ips == Some(false))?;
        }
        Ok(Self::with_snapshot(
            builder,
            store,
            EffectiveConfig {
                config,
                overrides: Vec::new(),
                status,
            },
        ))
    }

    fn with_snapshot(env: ConfigBuilder, store: S, snapshot: EffectiveConfig) -> Self {
        Self {
            store,
            env,
            active: RwLock::new(Arc::new(snapshot)),
            changes: Mutex::new(()),
        }
    }

    /// The snapshot that is active now. Keep it to read several settings that have to belong together.
    pub(super) fn active(&self) -> Arc<EffectiveConfig> {
        Arc::clone(&self.active.read().unwrap())
    }

    /// The settings without anything saved.
    pub(super) fn environment(&self) -> ConfigItems {
        self.env.build()
    }

    /// Replaces the saved settings with `saved`. `refresh` runs after they are stored and active.
    /// If this fails, the active snapshot stays as it was.
    pub(super) async fn save(&self, saved: ConfigBuilder, refresh: impl FnOnce()) -> Result<(), Error> {
        let config_json = serde_json::to_string_pretty(&saved)?;
        let next = self.assemble(&saved, ConfigFileStatus::Loaded);
        validate_config(&next.config, true)?;

        let _change = self.changes.lock().await;
        self.store.save(config_json).await?;
        self.publish(next);
        refresh();
        Ok(())
    }

    /// Deletes the saved settings. `refresh` runs after they are gone and the environment is active.
    /// If this fails, the active snapshot stays as it was.
    pub(super) async fn reset(&self, refresh: impl FnOnce()) -> Result<(), Error> {
        let _change = self.changes.lock().await;
        self.store.delete().await?;
        self.publish(self.assemble(&ConfigBuilder::default(), ConfigFileStatus::NotFound));
        refresh();
        Ok(())
    }

    fn assemble(&self, saved: &ConfigBuilder, status: ConfigFileStatus) -> EffectiveConfig {
        let mut overrides = Vec::new();
        let config = self.env.merge(saved, false, &mut overrides).build();
        EffectiveConfig {
            config,
            overrides,
            status,
        }
    }

    fn publish(&self, next: EffectiveConfig) {
        *self.active.write().unwrap() = Arc::new(next);
    }
}
