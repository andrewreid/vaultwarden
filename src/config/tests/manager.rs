use std::{
    fs,
    future::pending,
    mem,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Wake, Waker},
    thread,
    time::Duration,
};

use futures::{StreamExt as _, stream};
use tokio::{sync::Notify, task::yield_now};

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
    /// Whether a change never returns after the store has committed it.
    withholding: AtomicBool,
    committed: Notify,
    completed: AtomicUsize,
}

/// Clears the flag when a change ends, also if it is dropped halfway.
struct Writing<'a>(&'a AtomicBool);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl<S: ConfigStore> Probe<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            failing: AtomicBool::new(false),
            yields: Mutex::default(),
            writing: AtomicBool::new(false),
            withholding: AtomicBool::new(false),
            committed: Notify::new(),
            completed: AtomicUsize::new(0),
        }
    }

    fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    fn set_withholding(&self, withholding: bool) {
        self.withholding.store(withholding, Ordering::SeqCst);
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
        let _writing = Writing(&self.writing);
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
        self.check()?;
        operation.await?;
        if self.withholding.load(Ordering::SeqCst) {
            self.committed.notify_one();
            pending::<()>().await;
        }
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
    // Whether each reader saw the saved settings last.
    let saw_saved = [AtomicBool::new(false), AtomicBool::new(false)];

    thread::scope(|scope| {
        let (manager, done) = (&manager, &done);
        let readers = saw_saved.each_ref().map(|saw_saved| {
            scope.spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    let active = manager.active();
                    let saved = !active.config.signups_allowed;
                    if saved {
                        assert_saved(&active);
                    } else {
                        assert_environment(&active);
                    }
                    saw_saved.store(saved, Ordering::SeqCst);
                }
            })
        });
        // Each change waits until every reader has seen the one before it, so they all read on both sides of each swap.
        // A reader that has panicked doesn't see anything anymore.
        let wait_for_readers = |saved: bool| {
            for (reader, saw_saved) in readers.iter().zip(&saw_saved) {
                while saw_saved.load(Ordering::SeqCst) != saved && !reader.is_finished() {
                    thread::yield_now();
                }
            }
        };

        let changed = runtime.block_on(async {
            for _ in 0..500 {
                manager.save(settings(SAVED), || ()).await?;
                wait_for_readers(true);
                manager.reset(|| ()).await?;
                wait_for_readers(false);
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
    let mut change = pin!(change);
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

/// Panics unless the next start would activate the settings that are active now.
async fn assert_active_is_stored<S: ConfigStore>(store: &Probe<S>, manager: &ConfigManager<&Probe<S>>) {
    let active = manager.active();
    let stored = load(store).await.active();
    assert_eq!(active.config.invitation_org_name, stored.config.invitation_org_name);
    assert_eq!(active.config.signups_allowed, stored.config.signups_allowed);
    assert_eq!(active.config.sends_allowed, stored.config.sends_allowed);
    assert_eq!(active.overrides, stored.overrides);
    assert_eq!(mem::discriminant(&active.status), mem::discriminant(&stored.status));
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

    assert_eq!(manager.active().config.invitation_org_name, "last");
    assert_active_is_stored(&store, &manager).await;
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

const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Change {
    Save(&'static str),
    Reset,
}

impl Change {
    async fn apply<S: ConfigStore>(self, manager: &ConfigManager<S>) -> Result<(), Error> {
        match self {
            Self::Save(json) => manager.save(settings(json), || ()).await,
            Self::Reset => manager.reset(|| ()).await,
        }
    }
}

/// Wakes a queued change, and returns only once that change has ended.
struct Handoff {
    woken: mpsc::Sender<()>,
    finished: Mutex<mpsc::Receiver<()>>,
}

impl Wake for Handoff {
    fn wake(self: Arc<Self>) {
        self.woken.send(()).unwrap();
        self.finished.lock().unwrap().recv_timeout(DEADLINE).expect("the queued change didn't end");
    }
}

/// Queues `second` while `first` is in the store, and runs all of `second` at the moment that `first` lets it continue.
/// If `first` does that before it has activated its settings, it does so after `second`, over what is stored by then.
fn assert_handoff_follows_activation<S: ConfigStore>(store: S, first: Change, second: Change) {
    let runtime = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let main = runtime();
    let store = Probe::new(store);
    let manager = main.block_on(load(&store));

    store.delay_changes(&[1]);
    let mut first = pin!(first.apply(&manager));
    {
        let _context = main.enter();
        assert!(first.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    }

    let (queued, is_queued) = mpsc::channel();
    let (woken, is_woken) = mpsc::channel();
    let (finished, is_finished) = mpsc::channel();
    let waker = Waker::from(Arc::new(Handoff {
        woken,
        finished: Mutex::new(is_finished),
    }));
    thread::scope(|scope| {
        let manager = &manager;
        scope.spawn(move || {
            let runtime = runtime();
            let mut second = pin!(second.apply(manager));
            {
                let _context = runtime.enter();
                assert!(second.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
            }
            queued.send(()).unwrap();
            is_woken.recv_timeout(DEADLINE).expect("the first change didn't let the second one continue");
            runtime.block_on(second).unwrap();
            finished.send(()).unwrap();
        });
        is_queued.recv_timeout(DEADLINE).expect("the second change wasn't queued");
        main.block_on(first).unwrap();
    });

    assert_eq!(store.completed(), 2);
    main.block_on(assert_active_is_stored(&store, &manager));
}

const LAST: Change = Change::Save(r#"{"invitation_org_name":"last"}"#);

#[test]
fn in_memory_next_change_waits_for_activation() {
    for (first, second) in [(Change::Save(SAVED), LAST), (Change::Save(SAVED), Change::Reset), (Change::Reset, LAST)] {
        assert_handoff_follows_activation(InMemoryConfigStore::default(), first, second);
    }
}

#[test]
fn json_file_next_change_waits_for_activation() {
    for (first, second) in [(Change::Save(SAVED), LAST), (Change::Save(SAVED), Change::Reset), (Change::Reset, LAST)] {
        let (_fixture, _, store) = json_file_fixture();
        assert_handoff_follows_activation(store, first, second);
    }
}

/// Drops `change` after the store has committed it, but before the manager hears about that.
async fn cancel_before_acknowledgement<S: ConfigStore>(
    store: &Probe<S>,
    change: impl Future<Output = Result<(), Error>>,
) {
    store.set_withholding(true);
    tokio::select! {
        biased;
        _ = change => panic!("the store acknowledged the change"),
        () = store.committed.notified() => (),
    }
    store.set_withholding(false);
}

async fn cancelled_changes_can_be_stored_without_being_active(store: impl ConfigStore) {
    let store = Probe::new(store);
    let manager = load(&store).await;
    let refresh = || panic!("refreshed without an acknowledged change");

    let initial = manager.active();
    cancel_before_acknowledgement(&store, manager.save(settings(SAVED), refresh)).await;
    assert!(Arc::ptr_eq(&initial, &manager.active()));
    assert_saved(&load(&store).await.active());

    // The cancelled change doesn't block the next one, after which the store and the snapshot agree again.
    manager.save(settings(SAVED), || ()).await.unwrap();
    let saved = manager.active();
    assert_active_is_stored(&store, &manager).await;

    cancel_before_acknowledgement(&store, manager.reset(refresh)).await;
    assert!(Arc::ptr_eq(&saved, &manager.active()));
    assert_saved(&saved);
    assert_environment(&load(&store).await.active());

    manager.reset(|| ()).await.unwrap();
    assert_active_is_stored(&store, &manager).await;
}

#[tokio::test]
async fn in_memory_cancelled_changes_can_be_stored_without_being_active() {
    cancelled_changes_can_be_stored_without_being_active(InMemoryConfigStore::default()).await;
}

#[tokio::test]
async fn json_file_cancelled_changes_can_be_stored_without_being_active() {
    let (_fixture, _, store) = json_file_fixture();
    cancelled_changes_can_be_stored_without_being_active(store).await;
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
