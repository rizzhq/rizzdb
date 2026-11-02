//! Snapshot pins and the GC horizon (ADR 0006).
//!
//! Every operation takes the registry lock and loads `visible_ts` inside it, so a pin can never
//! land below a horizon that GC already used. The registry lock is a leaf: no other lock is held
//! while it is taken.

use std::collections::BTreeMap;

use nexdb_core::{Error, Result, Timestamp};

use crate::locks::{LockClass, LockStats};
use crate::sync::{Arc, AtomicU64, Mutex, MutexGuard, Ordering};

/// Pinned read timestamps with their pin counts.
#[derive(Debug, Default)]
pub struct SnapshotRegistry {
    pins: Mutex<BTreeMap<u64, usize>>,
    /// Lock statistics of the owning engine (disabled for a standalone registry).
    locks: std::sync::Arc<LockStats>,
}

/// Keeps a read timestamp pinned until dropped.
#[derive(Debug)]
pub struct SnapshotPin {
    ts: Timestamp,
    registry: Arc<SnapshotRegistry>,
}

impl SnapshotPin {
    /// The pinned read timestamp.
    pub fn ts(&self) -> Timestamp {
        self.ts
    }
}

impl Drop for SnapshotPin {
    fn drop(&mut self) {
        let mut pins = self.registry.pins();
        let ts = self.ts.get();
        let count = pins.get_mut(&ts).expect("pinned timestamp is registered");
        *count -= 1;
        if *count == 0 {
            pins.remove(&ts);
        }
    }
}

fn add(pins: &mut BTreeMap<u64, usize>, ts: u64) {
    *pins.entry(ts).or_default() += 1;
}

impl SnapshotRegistry {
    /// A new, empty registry.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A new, empty registry recording its lock holds in `locks` (ADR 0019).
    pub(crate) fn with_locks(locks: std::sync::Arc<LockStats>) -> Arc<Self> {
        Arc::new(Self {
            pins: Mutex::default(),
            locks,
        })
    }

    fn pins(&self) -> crate::locks::Timed<'_, MutexGuard<'_, BTreeMap<u64, usize>>> {
        self.locks.lock(&self.pins, LockClass::Registry)
    }

    /// Pins the current `visible_ts`.
    pub fn pin_current(this: &Arc<Self>, visible: &AtomicU64) -> SnapshotPin {
        let mut pins = this.pins();
        let ts = visible.load(Ordering::Acquire);
        add(&mut pins, ts);
        SnapshotPin {
            ts: Timestamp::new(ts),
            registry: this.clone(),
        }
    }

    /// Pins a historical timestamp, which must be at or above the horizon and at or below
    /// `visible_ts`.
    pub fn pin_at(this: &Arc<Self>, ts: Timestamp, visible: &AtomicU64) -> Result<SnapshotPin> {
        let mut pins = this.pins();
        let current = visible.load(Ordering::Acquire);
        if ts.get() > current {
            return Err(Error::SnapshotInFuture {
                requested: ts,
                visible: Timestamp::new(current),
            });
        }
        let horizon = Self::horizon_locked(&pins, current);
        if ts.get() < horizon {
            return Err(Error::SnapshotTooOld {
                requested: ts,
                horizon: Timestamp::new(horizon),
            });
        }
        add(&mut pins, ts.get());
        Ok(SnapshotPin {
            ts,
            registry: this.clone(),
        })
    }

    /// The GC horizon: the lowest pinned timestamp, or `visible_ts` when nothing is pinned.
    pub fn horizon(&self, visible: &AtomicU64) -> Timestamp {
        let pins = self.pins();
        Timestamp::new(Self::horizon_locked(&pins, visible.load(Ordering::Acquire)))
    }

    fn horizon_locked(pins: &BTreeMap<u64, usize>, visible: u64) -> u64 {
        pins.keys().next().copied().unwrap_or(visible)
    }

    /// Number of pins (tests).
    pub fn pin_count(&self) -> usize {
        self.pins().values().sum()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn pins_and_horizon() {
        let visible = AtomicU64::new(5);
        let r = SnapshotRegistry::new();
        assert_eq!(r.horizon(&visible), Timestamp::new(5));
        let a = SnapshotRegistry::pin_current(&r, &visible);
        assert_eq!(a.ts(), Timestamp::new(5));
        visible.store(9, Ordering::Release);
        let b = SnapshotRegistry::pin_at(&r, Timestamp::new(7), &visible).unwrap();
        assert_eq!(r.horizon(&visible), Timestamp::new(5));
        assert_eq!(
            SnapshotRegistry::pin_at(&r, Timestamp::new(4), &visible).unwrap_err(),
            Error::SnapshotTooOld {
                requested: Timestamp::new(4),
                horizon: Timestamp::new(5)
            }
        );
        assert!(matches!(
            SnapshotRegistry::pin_at(&r, Timestamp::new(10), &visible),
            Err(Error::SnapshotInFuture { .. })
        ));
        let a2 = SnapshotRegistry::pin_current(&r, &visible);
        drop(a);
        assert_eq!(r.horizon(&visible), Timestamp::new(7));
        drop(b);
        assert_eq!(r.horizon(&visible), Timestamp::new(9));
        assert_eq!(r.pin_count(), 1);
        drop(a2);
        assert_eq!(r.pin_count(), 0);
    }

    #[test]
    fn same_timestamp_pinned_twice() {
        let visible = AtomicU64::new(3);
        let r = SnapshotRegistry::new();
        let a = SnapshotRegistry::pin_current(&r, &visible);
        let b = SnapshotRegistry::pin_current(&r, &visible);
        visible.store(8, Ordering::Release);
        drop(a);
        assert_eq!(r.horizon(&visible), Timestamp::new(3));
        drop(b);
        assert_eq!(r.horizon(&visible), Timestamp::new(8));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    fn model(f: impl Fn() + Sync + Send + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(f);
    }

    /// (a) A pin that stays registered is never below a horizon computed concurrently with it:
    /// either the horizon came first (it was `visible_ts`, and the pin loads a value at least as
    /// large) or the pin came first (the horizon is at most the pin).
    #[test]
    fn loom_pin_never_below_concurrent_horizon() {
        model(|| {
            let visible = Arc::new(AtomicU64::new(1));
            let r = SnapshotRegistry::new();
            let (v1, r1) = (visible.clone(), r.clone());
            let pinner = loom::thread::spawn(move || SnapshotRegistry::pin_current(&r1, &v1));
            let v2 = visible.clone();
            let publisher = loom::thread::spawn(move || v2.store(2, Ordering::Release));
            let horizon = r.horizon(&visible);
            publisher.join().unwrap();
            let pin = pinner.join().unwrap();
            assert!(
                pin.ts() >= horizon,
                "pin {:?} below horizon {horizon:?}",
                pin.ts()
            );
        });
    }

    /// (b) Successive horizons never decrease while a pin comes and goes and commits publish.
    #[test]
    fn loom_horizon_is_monotonic() {
        model(|| {
            let visible = Arc::new(AtomicU64::new(1));
            let r = SnapshotRegistry::new();
            let (v1, r1) = (visible.clone(), r.clone());
            let pinner = loom::thread::spawn(move || drop(SnapshotRegistry::pin_current(&r1, &v1)));
            let v2 = visible.clone();
            let publisher = loom::thread::spawn(move || v2.store(2, Ordering::Release));
            let first = r.horizon(&visible);
            let second = r.horizon(&visible);
            assert!(second >= first);
            pinner.join().unwrap();
            publisher.join().unwrap();
            assert!(r.horizon(&visible) >= second);
        });
    }
}
