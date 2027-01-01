use std::{
    fs, mem,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use futures::{StreamExt as _, stream};
use tokio::task::yield_now;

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

/// A store that fails or takes its time on demand, and counts the changes that it has completed.
struct Probe<S> {
    inner: S,
    failing: AtomicBool,
    /// How often each of the next changes yields before it starts, in order.
    yields: Mutex<Vec<usize>>,
    writing: AtomicBool,
    completed: AtomicUsize,
}

impl<S: ConfigStore> Probe<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            failing: AtomicBool::new(false),
            yields: Mutex::default(),
            writing: AtomicBool::new(false),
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

    fn delay_changes(&self, yields: &[usize]) {
        *self.yields.lock().unwrap() = yields.to_vec();
    }

    async fn change(&self, operation: impl Future<Output = Result<(), Error>> + Send) -> Result<(), Error> {
        assert!(!self.writing.swap(true, Ordering::SeqCst), "two changes reached the store at the same time");
        let yields = {
            let mut pending = self.yields.lock().unwrap();
            if pending.is_empty() {
                0
            } else {
                pending.remove(0)
            }
        };
        for _ in 0..yields {
            yield_now().await;
        }
        let result = match self.check() {
            Ok(()) => operation.await,
            failed => failed,
        };
        self.writing.store(false, Ordering::SeqCst);
        result?;
        self.completed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl<S: ConfigStore> ConfigStore for &Probe<S> {
    async fn load(&self) -> Result<(ConfigBuilder, ConfigFileStatus), Error> {
        self.check()?;
        self.inner.load().await
    }

    async fn save(&self, config_json: String) -> Result<(), Error> {
        // The in-memory store already writes when it is called, not when it is awaited.
        self.change(async { self.inner.save(config_json).await }).await
    }

    async fn delete(&self) -> Result<(), Error> {
        self.change(async { self.inner.delete().await }).await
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

/// Runs `change` to its end, and checks that the active snapshot stays the same until the store has completed it.
async fn assert_active_until_stored<S: ConfigStore>(
    store: &Probe<S>,
    manager: &ConfigManager<&Probe<S>>,
    change: impl Future<Output = Result<(), Error>>,
) {
    let before = manager.active();
    let completed = store.completed();
    store.delay_changes(&[9]);
    let mut change = std::pin::pin!(change);
    let mut checks = 0;
    loop {
        tokio::select! {
            biased;
            changed = &mut change => break changed.unwrap(),
            () = yield_now() => {
                assert!(Arc::ptr_eq(&before, &manager.active()), "active before it was stored");
                checks += 1;
            }
        }
    }
    assert!(checks > 0);
    assert_eq!(store.completed(), completed + 1);
}

async fn changes_are_stored_before_they_are_active(store: impl ConfigStore) {
    let store = Probe::new(store);
    let manager = load(&store).await;

    assert_active_until_stored(&store, &manager, manager.save(settings(SAVED), || ())).await;
    assert_saved(&manager.active());
    assert_active_until_stored(&store, &manager, manager.reset(|| ())).await;
    assert_environment(&manager.active());
}

#[tokio::test]
async fn in_memory_changes_are_stored_before_they_are_active() {
    changes_are_stored_before_they_are_active(InMemoryConfigStore::default()).await;
}

#[tokio::test]
async fn json_file_changes_are_stored_before_they_are_active() {
    let (_fixture, _, store) = json_file_fixture();
    changes_are_stored_before_they_are_active(store).await;
}

async fn failed_changes_keep_the_active_snapshot(store: impl ConfigStore) {
    let store = Probe::new(store);
    let manager = load(&store).await;
    let refresh = || panic!("refreshed without a change");

    let initial = manager.active();
    store.set_failing(true);
    let error = manager.save(settings(SAVED), refresh).await.unwrap_err();
    assert!(error.to_string().contains("Fixture store unavailable"), "{error:?}");
    assert!(Arc::ptr_eq(&initial, &manager.active()));
    assert_environment(&initial);

    // A failed change doesn't block the next one.
    store.set_failing(false);
    manager.save(settings(SAVED), || ()).await.unwrap();
    let saved = manager.active();
    assert_saved(&saved);

    store.set_failing(true);
    manager.save(settings("{}"), refresh).await.unwrap_err();
    manager.reset(refresh).await.unwrap_err();
    assert!(Arc::ptr_eq(&saved, &manager.active()));

    store.set_failing(false);
    assert_saved(&load(&store).await.active());
}

#[tokio::test]
async fn in_memory_failed_changes_keep_the_active_snapshot() {
    failed_changes_keep_the_active_snapshot(InMemoryConfigStore::default()).await;
}

#[tokio::test]
async fn json_file_failed_changes_keep_the_active_snapshot() {
    let (_fixture, _, store) = json_file_fixture();
    failed_changes_keep_the_active_snapshot(store).await;
}

async fn concurrent_changes_reach_the_store_one_at_a_time(store: impl ConfigStore) {
    let store = Probe::new(store);
    let manager = load(&store).await;

    // Without an order, the change that starts first would be stored last.
    store.delay_changes(&[9, 5, 1]);
    let (first, second, third) = tokio::join!(
        manager.save(settings(SAVED), || ()),
        manager.reset(|| ()),
        manager.save(settings(r#"{"invitation_org_name":"last"}"#), || ()),
    );
    first.and(second).and(third).unwrap();
    assert_eq!(store.completed(), 3);

    let active = manager.active();
    let stored = load(&store).await.active();
    assert_eq!(active.config.invitation_org_name, "last");
    assert_eq!(active.config.invitation_org_name, stored.config.invitation_org_name);
    assert_eq!(active.config.signups_allowed, stored.config.signups_allowed);
    assert_eq!(active.overrides, stored.overrides);
    assert_eq!(mem::discriminant(&active.status), mem::discriminant(&stored.status));
}

#[tokio::test]
async fn in_memory_concurrent_changes_reach_the_store_one_at_a_time() {
    concurrent_changes_reach_the_store_one_at_a_time(InMemoryConfigStore::default()).await;
}

#[tokio::test]
async fn json_file_concurrent_changes_reach_the_store_one_at_a_time() {
    let (_fixture, _, store) = json_file_fixture();
    concurrent_changes_reach_the_store_one_at_a_time(store).await;
}

/// The JSON store on its own can't keep overlapping saves apart. They truncate and write the same file.
#[tokio::test]
async fn overlapping_saves_leave_the_active_settings_in_the_json_file() {
    let (_fixture, path, store) = json_file_fixture();
    let manager = ConfigManager::load(environment(), store, "fixture").await.unwrap();
    let manager = &manager;

    for burst in 0..5 {
        let results: Vec<_> = stream::iter(0..40)
            .map(async |save| {
                // Different lengths, so that an overlap leaves more than one document.
                let name = format!("{burst}-{save}-{}", "x".repeat(save * 97 % 400));
                manager.save(settings(&serde_json::json!({"invitation_org_name": name}).to_string()), || ()).await
            })
            .buffer_unordered(8)
            .collect()
            .await;

        let saved = fs::read_to_string(&path).unwrap();
        let document: serde_json::Value = serde_json::from_str(&saved).unwrap_or_else(|e| panic!("{e}: {saved}"));
        assert_eq!(document["invitation_org_name"], manager.active().config.invitation_org_name);
        for result in results {
            result.unwrap();
        }
    }
}
