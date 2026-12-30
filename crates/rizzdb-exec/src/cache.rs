//! The plan cache (ADR-0079): prepared plans keyed by statement text, parameter types and the
//! catalog version they were planned at. A DDL commit changes the catalog version, so a plan
//! of an older catalog is never found again; it ages out with the oldest entries.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use rizzdb_core::hash::SipMap;
use rizzdb_core::{CatalogVersion, DataType};

use crate::Prepared;

/// Maximum SQL statement length eligible for [`PlanCache`] storage (64 KiB).
pub const MAX_PLAN_CACHE_SQL_BYTES: usize = 64 * 1024;

/// What a plan is cached under.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
///
/// Uses per-engine keyed SipHash-1-3 (`SipMap`) and skips SQL texts longer than
/// [`MAX_PLAN_CACHE_SQL_BYTES`] (`ADR-0105`, `ADR-0011`).
pub struct PlanCache {
    capacity: usize,
    inner: Mutex<Inner>,
}

struct Inner {
    plans: SipMap<PlanKey, Cached>,
    order: VecDeque<PlanKey>,
}

impl PlanCache {
    /// An empty cache holding at most `capacity` entries, keyed with `hash_seed`.
    #[must_use]
    pub fn with_seed(capacity: usize, hash_seed: (u64, u64)) -> Self {
        Self {
            capacity,
            // lock: leaf — bounded LRU plan cache map
            inner: Mutex::new(Inner {
                plans: SipMap::with_seed(hash_seed),
                order: VecDeque::new(),
            }),
        }
    }

    /// The entry of `key`, if cached.
    pub fn get(&self, key: &PlanKey) -> Option<Cached> {
        if key.text.len() > MAX_PLAN_CACHE_SQL_BYTES {
            return None;
        }
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.plans.get(key).cloned()
    }

    /// Caches `value` under `key`, evicting the oldest entries past the capacity.
    pub fn insert(&self, key: PlanKey, value: Cached) {
        if self.capacity == 0 || key.text.len() > MAX_PLAN_CACHE_SQL_BYTES {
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
        let c = PlanCache::with_seed(2, (1, 2));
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

    #[test]
    fn skips_sql_texts_exceeding_64_kib_limit() {
        let c = PlanCache::with_seed(4, (11, 22));
        let exact = "x".repeat(MAX_PLAN_CACHE_SQL_BYTES);
        let over = "x".repeat(MAX_PLAN_CACHE_SQL_BYTES + 1);
        let exact_key = key(&exact, 1);
        let over_key = key(&over, 1);

        c.insert(exact_key.clone(), None);
        assert_eq!(c.len(), 1);
        assert!(c.get(&exact_key).is_some());

        c.insert(over_key.clone(), None);
        assert_eq!(c.len(), 1);
        assert!(c.get(&over_key).is_none());
    }

    #[test]
    fn distinct_engine_seeds_reorder_plan_cache_buckets() {
        let c1 = PlanCache::with_seed(64, (0x1111, 0x2222));
        let c2 = PlanCache::with_seed(64, (0x3333, 0x4444));
        for i in 0..32 {
            let k = key(&format!("SELECT {i}"), 1);
            c1.insert(k.clone(), None);
            c2.insert(k, None);
        }
        let order1: Vec<Arc<str>> = c1
            .inner
            .lock()
            .unwrap()
            .plans
            .iter()
            .map(|(k, _)| Arc::clone(&k.text))
            .collect();
        let order2: Vec<Arc<str>> = c2
            .inner
            .lock()
            .unwrap()
            .plans
            .iter()
            .map(|(k, _)| Arc::clone(&k.text))
            .collect();
        assert_ne!(order1, order2);
    }
}
