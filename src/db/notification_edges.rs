//! Commit-scoped coverage metadata, enabled only by the PostgreSQL notification adapter.
use super::models::UserId;
use chrono::NaiveDateTime;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

static ENABLED: AtomicBool = AtomicBool::new(false);
pub(crate) fn enable() {
    ENABLED.store(true, Ordering::Release);
}
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Edge {
    pub user: UserId,
    pub previous: NaiveDateTime,
    pub committed: NaiveDateTime,
}

#[derive(Default)]
pub(crate) struct Store(Mutex<HashMap<UserId, Vec<Edge>>>);
impl Store {
    fn add(&self, edges: impl IntoIterator<Item = Edge>) {
        let mut store = self.0.lock().unwrap();
        for edge in edges {
            store.entry(edge.user.clone()).or_default().push(edge);
        }
    }
    /// Consume once. Do not bridge a revision step that this request did not capture.
    pub(crate) fn take(&self, user: &UserId) -> Option<Edge> {
        let mut store = self.0.lock().unwrap();
        let mut steps = if mutant("consume-twice") {
            store.get(user).cloned()?
        } else {
            store.remove(user)?
        };
        drop(store);
        steps.sort_unstable_by_key(|step| step.previous);
        let mut steps = steps.into_iter();
        let mut edge = steps.next()?;
        for next in steps {
            if next.previous != edge.committed && !mutant("merge-missing-step") {
                // Preserve a valid suffix; never certify the step belonging to another request.
                edge = next;
            } else {
                edge.committed = next.committed;
            }
        }
        Some(edge)
    }
    pub(crate) fn withhold(&self, user: &UserId) {
        self.0.lock().unwrap().remove(user);
    }
    pub(crate) fn users(&self) -> Vec<UserId> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
    #[cfg(test)]
    fn drain(&self) -> Vec<Edge> {
        self.0.lock().unwrap().drain().flat_map(|(_, v)| v).collect()
    }
}

#[derive(Clone, Default)]
pub(crate) struct Capture {
    pending: Arc<Mutex<Vec<Edge>>>,
    pub(crate) store: Arc<Store>,
}
impl Capture {
    pub(crate) fn record(&self, edges: Vec<Edge>, transaction: bool) {
        if mutant("capture-missing") {
            return;
        }
        if transaction && !mutant("before-commit") {
            self.pending.lock().unwrap().extend(edges);
        } else {
            self.store.add(edges);
        }
    }
    pub(crate) fn commit(&self) {
        self.store.add(self.pending.lock().unwrap().drain(..));
    }
    pub(crate) fn discard(&self) {
        if !mutant("retain-pending") {
            self.pending.lock().unwrap().clear();
        }
    }
    #[cfg(test)]
    pub(crate) fn drain_committed(&self) -> Vec<Edge> {
        self.store.drain()
    }
}

// Fault controls exist only in the lab/test executable. Shipping code cannot select a mutant.
#[cfg(test)]
pub(crate) fn mutant(name: &str) -> bool {
    static SELECTED: std::sync::LazyLock<Option<String>> =
        std::sync::LazyLock::new(|| std::env::var("VW_BUS05_MUTANT").ok());
    SELECTED.as_deref() == Some(name)
}
#[cfg(not(test))]
pub(crate) const fn mutant(_name: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coverage_is_commit_scoped_once_and_never_bridges_missing_steps() {
        let capture = Capture::default();
        let user = UserId::from("user".to_owned());
        let date = |n| chrono::DateTime::from_timestamp(n, 0).unwrap().naive_utc();
        let edge = |p, n| Edge {
            user: user.clone(),
            previous: date(p),
            committed: date(n),
        };
        capture.record(vec![edge(1, 2)], true);
        assert!(capture.store.take(&user).is_none());
        capture.discard();
        capture.commit();
        assert!(capture.store.take(&user).is_none());
        capture.record(vec![edge(1, 2), edge(2, 3)], true);
        capture.commit();
        assert_eq!(capture.store.take(&user), Some(edge(1, 3)));
        assert!(capture.store.take(&user).is_none());
        capture.record(vec![edge(3, 4), edge(5, 6)], false);
        assert_eq!(capture.store.take(&user), Some(edge(5, 6)));
        capture.record(vec![edge(6, 7)], false);
        capture.store.withhold(&user);
        assert!(capture.store.take(&user).is_none());
    }
}
