use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use super::{
    ConfigFileStatus,
    store::{InMemoryConfigStore, json_file_fixture},
};
use crate::{
    config::{
        ConfigBuilder,
        manager::{ConfigManager, EffectiveConfig},
        store::ConfigStore,
    },
    error::Error,
    provider::Capability,
};

/// A store that fails on demand and counts the changes that it has completed.
struct Probe<S> {
    inner: S,
    failing: AtomicBool,
    completed: AtomicUsize,
}

impl<S: ConfigStore> Probe<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            failing: AtomicBool::new(false),
            completed: AtomicUsize::new(0),
        }
    }

    fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    fn completed(&self) -> usize {
        self.completed.load(Ordering::SeqCst)
    }

    fn check(&self) -> Result<(), Error> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(Error::new("Fixture store unavailable", "Fixture store unavailable"));
        }
        Ok(())
    }
}

impl<S: ConfigStore> ConfigStore for &Probe<S> {
    async fn load(&self) -> Result<(ConfigBuilder, ConfigFileStatus), Error> {
        self.check()?;
        self.inner.load().await
    }

    async fn save(&self, config_json: String) -> Result<(), Error> {
        self.check()?;
        self.inner.save(config_json).await?;
        self.completed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn delete(&self) -> Result<(), Error> {
        self.check()?;
        self.inner.delete().await?;
        self.completed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn capabilities(&self) -> &'static [Capability] {
        self.inner.capabilities()
    }
}

fn environment() -> ConfigBuilder {
    let database_url = if cfg!(sqlite) {
        "sqlite://manager-fixture.sqlite3"
    } else if cfg!(postgresql) {
        "postgresql://localhost/fixture"
    } else {
        "mysql://localhost/fixture"
    };
    ConfigBuilder {
        database_url: Some(database_url.to_owned()),
        invitation_org_name: Some("environment".to_owned()),
        signups_allowed: Some(true),
        ..ConfigBuilder::default()
    }
}

fn settings(json: &str) -> ConfigBuilder {
    serde_json::from_str(json).unwrap()
}

async fn load<S: ConfigStore>(store: &Probe<S>) -> ConfigManager<&Probe<S>> {
    ConfigManager::load(environment(), store, "fixture").await.unwrap()
}

/// Panics unless everything in the snapshot belongs to the environment without saved settings.
fn assert_environment(active: &EffectiveConfig) {
    assert!(active.config.signups_allowed);
    assert_eq!(active.config.invitation_org_name, "environment");
    assert!(active.config.sends_allowed);
    assert_eq!(active.overrides, Vec::<&str>::new());
    assert!(matches!(active.status, ConfigFileStatus::NotFound));
}

const SAVED: &str = r#"{"invitation_org_name":"saved","sends_allowed":false,"signups_allowed":false}"#;

/// Panics unless everything in the snapshot belongs to `SAVED`.
fn assert_saved(active: &EffectiveConfig) {
    assert!(!active.config.signups_allowed);
    assert_eq!(active.config.invitation_org_name, "saved");
    assert!(!active.config.sends_allowed);
    assert_eq!(active.overrides, ["SIGNUPS_ALLOWED", "INVITATION_ORG_NAME"]);
    assert!(matches!(active.status, ConfigFileStatus::Loaded));
}

/// The behavior of the manager with any store that is empty at first.
async fn config_manager_contract(store: impl ConfigStore) {
    let store = Probe::new(store);
    let manager = load(&store).await;
    let initial = manager.active();
    assert_environment(&initial);

    // A change that isn't valid reaches neither the store nor the snapshot.
    let invalid = settings(r#"{"domain":"no-scheme.example.test","signups_allowed":false}"#);
    let error = manager.save(invalid, || panic!("refreshed without a change")).await.unwrap_err();
    assert!(error.to_string().contains("DOMAIN variable"), "{error:?}");
    assert!(Arc::ptr_eq(&initial, &manager.active()));
    assert_eq!(store.completed(), 0);

    let mut refreshed = 0;
    let after_save = || {
        refreshed += 1;
        assert_eq!(store.completed(), 1);
        assert_saved(&manager.active());
    };
    manager.save(settings(SAVED), after_save).await.unwrap();
    assert_eq!(refreshed, 1);
    let saved = manager.active();
    assert_saved(&saved);
    // Whoever still holds the previous snapshot doesn't see any of it.
    assert_environment(&initial);

    // The next start assembles the same settings.
    assert_saved(&load(&store).await.active());

    // A save replaces all saved settings. Those that it leaves out return to the environment.
    manager.save(settings(r#"{"signups_allowed":false}"#), || ()).await.unwrap();
    let replaced = manager.active();
    assert!(!replaced.config.signups_allowed);
    assert_eq!(replaced.config.invitation_org_name, "environment");
    assert!(replaced.config.sends_allowed);
    assert_eq!(replaced.overrides, ["SIGNUPS_ALLOWED"]);

    let after_reset = || {
        refreshed += 1;
        assert_eq!(store.completed(), 3);
        assert_environment(&manager.active());
    };
    manager.reset(after_reset).await.unwrap();
    assert_eq!(refreshed, 2);
    assert_environment(&manager.active());
    assert_environment(&load(&store).await.active());
    assert_saved(&saved);
    assert_eq!(manager.environment().invitation_org_name, "environment");

    // Nothing is left to delete. That isn't an error.
    manager.reset(|| ()).await.unwrap();
    assert_environment(&manager.active());

    // Settings that can't be loaded are ignored, and the snapshot tells so.
    manager.save(settings(SAVED), || ()).await.unwrap();
    store.set_failing(true);
    let manager = load(&store).await;
    let unavailable = manager.active();
    assert!(unavailable.config.signups_allowed);
    assert_eq!(unavailable.overrides, Vec::<&str>::new());
    assert!(matches!(unavailable.status, ConfigFileStatus::Error));

    // The next successful change recovers the status.
    store.set_failing(false);
    manager.save(settings(SAVED), || ()).await.unwrap();
    assert_saved(&manager.active());
}

#[tokio::test]
async fn in_memory_config_manager_contract() {
    config_manager_contract(InMemoryConfigStore::default()).await;
}

#[tokio::test]
async fn json_file_config_manager_contract() {
    let (_fixture, _, store) = json_file_fixture();
    config_manager_contract(store).await;
}

#[test]
fn readers_only_see_whole_snapshots() {
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let store = Probe::new(InMemoryConfigStore::default());
    let manager = runtime.block_on(load(&store));
    let done = AtomicBool::new(false);

    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let active = manager.active();
                    if active.config.signups_allowed {
                        assert_environment(&active);
                    } else {
                        assert_saved(&active);
                    }
                }
            });
        }

        let changed = runtime.block_on(async {
            for _ in 0..500 {
                manager.save(settings(SAVED), || ()).await?;
                manager.reset(|| ()).await?;
            }
            Ok::<_, Error>(())
        });
        // The readers have to stop before this can fail.
        done.store(true, Ordering::SeqCst);
        changed.unwrap();
    });
}
