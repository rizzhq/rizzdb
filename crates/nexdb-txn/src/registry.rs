//! Snapshot pins and the two horizons (ADR 0006 as amended by ADR 0017; Phase 10 spec,
//! "Snapshot registry v2").
//!
//! Every pin has a kind (read-write, read-only, maintenance) and a creation time from the
//! engine's clock. The **conflict horizon** is the oldest read-write pin (or `visible_ts`), the
//! **version horizon** the oldest pin of any kind (at most the conflict horizon). Every
//! operation takes the registry lock and loads `visible_ts` inside it, so a pin can never land
//! below a horizon that GC already used. The registry lock is a leaf: no other lock is held
//! while it is taken.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use nexdb_core::{Error, Result, Timestamp};

use crate::clock::{Clock, MonoTime};
use crate::locks::{LockClass, LockStats};
use crate::sync::{Arc, AtomicU64, Mutex, MutexGuard, Ordering};

/// Why the engine pins a snapshot for itself (ADR 0017: maintenance pins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MaintenancePurpose {
    /// A representation build (`subscribe_at_current`).
    Build,
    /// A projection compaction (held by its `Pending` state until installed).
    Compaction,
    /// A checkpoint.
    Checkpoint,
}

/// The kind of a pin (ADR 0017). Fixed when the pin is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PinKind {
    /// A read-write transaction: holds both horizons.
    ReadWrite,
    /// A read-only transaction: holds the version horizon only.
    ReadOnly,
    /// An internal pin: holds the version horizon only and is never revoked or expired.
    Maintenance(MaintenancePurpose),
}

/// The two GC horizons (ADR 0017), computed together under the registry lock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Horizons {
    /// The oldest live snapshot of any kind (or `visible_ts`): versions, authority coverage
    /// and representations are pruned here.
    pub version: Timestamp,
    /// The oldest live read-write snapshot (or `visible_ts`): the recent-change table is
    /// pruned here. Never below `version`.
    pub conflict: Timestamp,
}

/// The oldest pin of one kind and the number of such pins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinAge {
    /// Age of the oldest pin (zero without pins).
    pub oldest: Duration,
    /// Number of pins.
    pub count: usize,
}

/// Oldest pin ages per kind and maintenance purpose (ADR 0017 metrics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinAges {
    /// Read-write transactions.
    pub read_write: PinAge,
    /// Read-only transactions.
    pub read_only: PinAge,
    /// Representation builds.
    pub build: PinAge,
    /// Pending compactions.
    pub compaction: PinAge,
    /// Checkpoints.
    pub checkpoint: PinAge,
}

#[derive(Debug)]
struct Entry {
    created: MonoTime,
}

/// The pins, behind the registry mutex. Keys are `(ts, id)`; `begin` pins `visible_ts` and
/// reads the clock under this lock, so `read_write` is also in creation order.
#[derive(Debug, Default)]
struct Pins {
    read_write: BTreeMap<(u64, u64), Entry>,
    /// Read-only and maintenance pins.
    other: BTreeMap<(u64, u64), Entry>,
    /// Per kind, `(created, id)` of its pins: oldest ages in O(log n).
    by_age: BTreeMap<PinKind, BTreeSet<(MonoTime, u64)>>,
    next_id: u64,
}

impl Pins {
    fn map(&mut self, kind: PinKind) -> &mut BTreeMap<(u64, u64), Entry> {
        match kind {
            PinKind::ReadWrite => &mut self.read_write,
            PinKind::ReadOnly | PinKind::Maintenance(_) => &mut self.other,
        }
    }

    fn add(&mut self, ts: u64, kind: PinKind, created: MonoTime) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.map(kind).insert((ts, id), Entry { created });
        self.by_age.entry(kind).or_default().insert((created, id));
        id
    }

    /// Removes the entry `(ts, id)` of `kind`, if present.
    fn remove(&mut self, kind: PinKind, ts: u64, id: u64) -> Option<Entry> {
        let entry = self.map(kind).remove(&(ts, id))?;
        if let Some(set) = self.by_age.get_mut(&kind) {
            set.remove(&(entry.created, id));
            if set.is_empty() {
                self.by_age.remove(&kind);
            }
        }
        Some(entry)
    }

    fn age(&self, kind: PinKind, now: MonoTime) -> PinAge {
        self.by_age
            .get(&kind)
            .map_or_else(PinAge::default, |set| PinAge {
                oldest: set.first().map_or(Duration::ZERO, |(created, _)| {
                    now.saturating_since(*created)
                }),
                count: set.len(),
            })
    }

    fn horizons(&self, visible: u64) -> Horizons {
        let conflict = self.read_write.keys().next().map_or(visible, |(ts, _)| *ts);
        let version = self
            .other
            .keys()
            .next()
            .map_or(conflict, |(ts, _)| conflict.min(*ts));
        Horizons {
            version: Timestamp::new(version),
            conflict: Timestamp::new(conflict),
        }
    }
}

/// Pinned snapshots with their kinds and creation times.
#[derive(Debug, Default)]
pub struct SnapshotRegistry {
    pins: Mutex<Pins>,
    /// Lock statistics of the owning engine (disabled for a standalone registry).
    locks: std::sync::Arc<LockStats>,
}

/// Keeps a snapshot pinned until dropped.
#[derive(Debug)]
pub struct SnapshotPin {
    ts: Timestamp,
    id: u64,
    kind: PinKind,
    created: MonoTime,
    registry: Arc<SnapshotRegistry>,
}

impl SnapshotPin {
    /// The pinned read timestamp.
    pub fn ts(&self) -> Timestamp {
        self.ts
    }

    /// The pin's kind.
    pub fn kind(&self) -> PinKind {
        self.kind
    }

    /// When the pin was taken (engine clock).
    pub fn created(&self) -> MonoTime {
        self.created
    }
}

impl Drop for SnapshotPin {
    fn drop(&mut self) {
        let mut pins = self.registry.pins();
        let removed = pins.remove(self.kind, self.ts.get(), self.id);
        debug_assert!(removed.is_some(), "a pin is registered until dropped");
    }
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

    fn pins(&self) -> crate::locks::Timed<'_, MutexGuard<'_, Pins>> {
        self.locks.lock(&self.pins, LockClass::Registry)
    }

    /// Pins the current `visible_ts` as `kind`; the creation time is read under the registry
    /// lock (so read-write pins are created in `ts` order).
    pub fn pin_current(
        this: &Arc<Self>,
        visible: &AtomicU64,
        kind: PinKind,
        clock: &dyn Clock,
    ) -> SnapshotPin {
        let mut pins = this.pins();
        let ts = visible.load(Ordering::Acquire);
        let created = clock.now();
        let id = pins.add(ts, kind, created);
        SnapshotPin {
            ts: Timestamp::new(ts),
            id,
            kind,
            created,
            registry: this.clone(),
        }
    }

    /// Pins a historical timestamp as `kind`. It must be at or above the version horizon
    /// (else `SnapshotTooOld`) and at or below `visible_ts` (else `SnapshotInFuture`).
    pub fn pin_at(
        this: &Arc<Self>,
        ts: Timestamp,
        visible: &AtomicU64,
        kind: PinKind,
        clock: &dyn Clock,
    ) -> Result<SnapshotPin> {
        let mut pins = this.pins();
        let current = visible.load(Ordering::Acquire);
        if ts.get() > current {
            return Err(Error::SnapshotInFuture {
                requested: ts,
                visible: Timestamp::new(current),
            });
        }
        let horizon = pins.horizons(current).version;
        if ts < horizon {
            return Err(Error::SnapshotTooOld {
                requested: ts,
                horizon,
            });
        }
        let created = clock.now();
        let id = pins.add(ts.get(), kind, created);
        Ok(SnapshotPin {
            ts,
            id,
            kind,
            created,
            registry: this.clone(),
        })
    }

    /// Both horizons, computed now.
    pub fn horizons(&self, visible: &AtomicU64) -> Horizons {
        let pins = self.pins();
        pins.horizons(visible.load(Ordering::Acquire))
    }

    /// The version horizon: the oldest pin of any kind, or `visible_ts` when nothing is pinned.
    pub fn horizon(&self, visible: &AtomicU64) -> Timestamp {
        self.horizons(visible).version
    }

    /// The oldest pin age and the pin count per kind and maintenance purpose.
    pub fn ages(&self, now: MonoTime) -> PinAges {
        let pins = self.pins();
        let maintenance = |p| pins.age(PinKind::Maintenance(p), now);
        PinAges {
            read_write: pins.age(PinKind::ReadWrite, now),
            read_only: pins.age(PinKind::ReadOnly, now),
            build: maintenance(MaintenancePurpose::Build),
            compaction: maintenance(MaintenancePurpose::Compaction),
            checkpoint: maintenance(MaintenancePurpose::Checkpoint),
        }
    }

    /// Number of pins (tests).
    pub fn pin_count(&self) -> usize {
        let pins = self.pins();
        pins.read_write.len() + pins.other.len()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::clock::SimClock;

    const RW: PinKind = PinKind::ReadWrite;
    const RO: PinKind = PinKind::ReadOnly;

    #[test]
    fn pins_and_horizon() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(5);
        let r = SnapshotRegistry::new();
        assert_eq!(r.horizon(&visible), Timestamp::new(5));
        let a = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        assert_eq!(a.ts(), Timestamp::new(5));
        visible.store(9, Ordering::Release);
        let b = SnapshotRegistry::pin_at(&r, Timestamp::new(7), &visible, RO, &*clock).unwrap();
        assert_eq!(r.horizon(&visible), Timestamp::new(5));
        assert_eq!(
            SnapshotRegistry::pin_at(&r, Timestamp::new(4), &visible, RO, &*clock).unwrap_err(),
            Error::SnapshotTooOld {
                requested: Timestamp::new(4),
                horizon: Timestamp::new(5)
            }
        );
        assert!(matches!(
            SnapshotRegistry::pin_at(&r, Timestamp::new(10), &visible, RO, &*clock),
            Err(Error::SnapshotInFuture { .. })
        ));
        let a2 = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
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
        let clock = SimClock::new();
        let visible = AtomicU64::new(3);
        let r = SnapshotRegistry::new();
        let a = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        let b = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        visible.store(8, Ordering::Release);
        drop(a);
        assert_eq!(r.horizon(&visible), Timestamp::new(3));
        drop(b);
        assert_eq!(r.horizon(&visible), Timestamp::new(8));
    }

    /// The conflict horizon follows read-write pins only; the version horizon every kind.
    #[test]
    fn horizons_with_mixed_kinds() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(2);
        let r = SnapshotRegistry::new();
        let ro = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        visible.store(4, Ordering::Release);
        let build = SnapshotRegistry::pin_current(
            &r,
            &visible,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*clock,
        );
        visible.store(6, Ordering::Release);
        let rw = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        visible.store(9, Ordering::Release);
        let h = |version, conflict| Horizons {
            version: Timestamp::new(version),
            conflict: Timestamp::new(conflict),
        };
        assert_eq!(r.horizons(&visible), h(2, 6));
        drop(ro);
        assert_eq!(r.horizons(&visible), h(4, 6));
        drop(rw);
        assert_eq!(r.horizons(&visible), h(4, 9));
        drop(build);
        assert_eq!(r.horizons(&visible), h(9, 9));
    }

    #[test]
    fn ages_per_kind_and_purpose() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(2);
        let r = SnapshotRegistry::new();
        let compaction = PinKind::Maintenance(MaintenancePurpose::Compaction);
        let a = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        clock.advance(Duration::from_secs(3));
        let b = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        let c = SnapshotRegistry::pin_current(&r, &visible, compaction, &*clock);
        clock.advance(Duration::from_secs(1));
        let ages = r.ages(clock.now());
        let age = |secs, count| PinAge {
            oldest: Duration::from_secs(secs),
            count,
        };
        assert_eq!(ages.read_only, age(4, 2));
        assert_eq!(ages.compaction, age(1, 1));
        assert_eq!(ages.read_write, PinAge::default());
        drop(a);
        assert_eq!(r.ages(clock.now()).read_only, age(1, 1));
        drop((b, c));
        assert_eq!(r.ages(clock.now()), PinAges::default());
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::clock::SimClock;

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
            let clock = SimClock::new();
            let visible = Arc::new(AtomicU64::new(1));
            let r = SnapshotRegistry::new();
            let (v1, r1, c1) = (visible.clone(), r.clone(), clock.clone());
            let pinner = loom::thread::spawn(move || {
                SnapshotRegistry::pin_current(&r1, &v1, PinKind::ReadWrite, &*c1)
            });
            let v2 = visible.clone();
            let publisher = loom::thread::spawn(move || v2.store(2, Ordering::Release));
            let horizons = r.horizons(&visible);
            publisher.join().unwrap();
            let pin = pinner.join().unwrap();
            assert!(
                pin.ts() >= horizons.conflict && pin.ts() >= horizons.version,
                "pin {:?} below horizons {horizons:?}",
                pin.ts()
            );
        });
    }

    /// (b) Successive horizons never decrease while a pin comes and goes and commits publish.
    #[test]
    fn loom_horizon_is_monotonic() {
        model(|| {
            let clock = SimClock::new();
            let visible = Arc::new(AtomicU64::new(1));
            let r = SnapshotRegistry::new();
            let (v1, r1, c1) = (visible.clone(), r.clone(), clock.clone());
            let pinner = loom::thread::spawn(move || {
                drop(SnapshotRegistry::pin_current(
                    &r1,
                    &v1,
                    PinKind::ReadWrite,
                    &*c1,
                ))
            });
            let v2 = visible.clone();
            let publisher = loom::thread::spawn(move || v2.store(2, Ordering::Release));
            let first = r.horizons(&visible);
            let second = r.horizons(&visible);
            assert!(second.version >= first.version && second.conflict >= first.conflict);
            pinner.join().unwrap();
            publisher.join().unwrap();
            let third = r.horizons(&visible);
            assert!(third.version >= second.version && third.conflict >= second.conflict);
        });
    }
}
