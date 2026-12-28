//! The plan cache (ADR-0079): prepared plans keyed by statement text, parameter types and the
//! catalog version they were planned at. A DDL commit changes the catalog version, so a plan
//! of an older catalog is never found again; it ages out with the oldest entries.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use rizzdb_core::hash::FxMap;
use rizzdb_core::{CatalogVersion, DataType};

use crate::Prepared;

/// What a plan is cached under.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub struct PlanKey {
    /// The statement's text.
    pub text: Arc<str>,
    /// The parameter types it was bound with.
    pub params: Vec<DataType>,
    /// The catalog version it was planned at.
    pub version: CatalogVersion,
}

/// A cached outcome: the plan, or `None` for a statement the engine does not cover.
pub type Cached = Option<Arc<Prepared>>;

/// Plans by key, at most `capacity` of them; the oldest entry leaves first.
pub struct PlanCache {
    capacity: usize,
    inner: Mutex<Inner>,
}

#[derive(Default)]
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
struct Inner {
    plans: FxMap<PlanKey, Cached>,
    order: VecDeque<PlanKey>,
}

impl PlanCache {
    /// An empty cache holding at most `capacity` entries.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            // lock: leaf — bounded LRU plan cache map
            inner: Mutex::default(),
        }
    }

    /// The entry of `key`, if cached.
    pub fn get(&self, key: &PlanKey) -> Option<Cached> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.plans.get(key).cloned()
    }

    /// Caches `value` under `key`, evicting the oldest entries past the capacity.
    pub fn insert(&self, key: PlanKey, value: Cached) {
        if self.capacity == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.plans.insert(key.clone(), value).is_none() {
            inner.order.push_back(key);
        }
        while inner.order.len() > self.capacity {
            if let Some(old) = inner.order.pop_front() {
                inner.plans.remove(&old);
            }
        }
    }

    /// How many entries the cache holds.
    #[must_use]
    pub fn len(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.plans.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str, version: u64) -> PlanKey {
        PlanKey {
            text: Arc::from(text),
            params: vec![DataType::Int64],
            version: CatalogVersion::new(version),
        }
    }

    #[test]
    fn hits_misses_versions_and_capacity() {
        let c = PlanCache::new(2);
        assert!(c.get(&key("a", 1)).is_none());
        c.insert(key("a", 1), None);
        assert_eq!(c.get(&key("a", 1)).map(|p| p.is_none()), Some(true));
        // Another catalog version or parameter type is another plan.
        assert!(c.get(&key("a", 2)).is_none());
        let mut other = key("a", 1);
        other.params = vec![DataType::Text];
        assert!(c.get(&other).is_none());
        c.insert(key("b", 1), None);
        c.insert(key("c", 1), None);
        assert_eq!(c.len(), 2);
        assert!(c.get(&key("a", 1)).is_none(), "the oldest entry left first");
        assert!(c.get(&key("c", 1)).is_some());
    }
}
