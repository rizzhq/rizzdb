//! Snapshot pins and the two horizons (docs/internals/mvcc-and-transactions.md as amended by ADR-0017).
//!
//! Every pin has a kind (read-write, read-only, maintenance) and a creation time from the
//! engine's clock. The **conflict horizon** is the oldest read-write pin (or `visible_ts`), the
//! **version horizon** the oldest pin of any kind (at most the conflict horizon). Every
//! operation takes the registry lock and loads `visible_ts` inside it, so a pin can never land
//! below a horizon that GC already used. The registry lock is a leaf: no other lock is held
//! while it is taken.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rizzdb_core::{Error, Result, Timestamp};

use crate::clock::{Clock, MonoTime};
use rizzdb_sync::locks::{LockClass, LockStats, WORK_BOUND};
use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64, Mutex, MutexGuard, Ordering};

/// Why the engine pins a snapshot for itself (ADR-0017: maintenance pins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MaintenancePurpose {
    /// A representation build (`subscribe_at_current`).
    Build,
    /// A checkpoint.
    Checkpoint,
    /// An online consistency verification (`Engine::verify`).
    Verify,
}

/// The kind of a pin (ADR-0017). Fixed when the pin is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PinKind {
    /// A read-write transaction: holds both horizons.
    ReadWrite,
    /// A read-only transaction: holds the version horizon only.
    ReadOnly,
    /// An internal pin: holds the version horizon only and is never revoked or expired.
    Maintenance(MaintenancePurpose),
}

/// The two GC horizons (ADR-0017), computed together under the registry lock.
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

/// Oldest pin ages per kind and maintenance purpose (ADR-0017 metrics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinAges {
    /// Read-write transactions.
    pub read_write: PinAge,
    /// Read-only transactions.
    pub read_only: PinAge,
    /// Representation builds.
    pub build: PinAge,
    /// Checkpoints.
    pub checkpoint: PinAge,
    /// Online consistency verifications.
    pub verify: PinAge,
}

/// Liveness of a pin, shared by the pin and its registry entry. Set once, under the registry
/// lock, when the pin is excluded.
#[derive(Debug, Default)]
pub(crate) struct PinState {
    /// Set (Release) after `horizon`; read with Acquire.
    excluded: AtomicBool,
    /// The version horizon right after the exclusion.
    horizon: AtomicU64,
}

#[derive(Debug)]
struct Entry {
    kind: PinKind,
    created: MonoTime,
    state: Arc<PinState>,
}

/// The outcome of [`SnapshotRegistry::revoke_horizon_holder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revocation {
    /// The oldest read-only pin at the version horizon was revoked.
    Revoked {
        /// Its snapshot.
        ts: Timestamp,
    },
    /// The horizon is held by a read-write, maintenance or guaranteed read-only pin: revoking
    /// a pin above it would free nothing (ADR-0017 amendment 2).
    HolderProtected,
    /// No pin holds the version horizon.
    NothingPinned,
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

    fn add(&mut self, ts: u64, kind: PinKind, created: MonoTime) -> (u64, Arc<PinState>) {
        if kind == PinKind::ReadWrite
            && let Some((&(last_ts, _), _)) = self.read_write.iter().next_back()
        {
            debug_assert!(
                ts >= last_ts,
                "read-write pins must be inserted in monotone ts order: new={ts} < last={last_ts}",
            );
        }
        let id = self.next_id;
        self.next_id += 1;
        let state = Arc::new(PinState::default());
        let entry = Entry {
            kind,
            created,
            state: state.clone(),
        };
        self.map(kind).insert((ts, id), entry);
        self.by_age.entry(kind).or_default().insert((created, id));
        (id, state)
    }

    /// Marks removed entries excluded: stores the version horizon computed after their
    /// removal, then `excluded` (Release), so a reader that sees the flag sees the horizon.
    fn mark_excluded(&self, excluded: &[Entry], visible: u64) -> Timestamp {
        let horizon = self.horizons(visible).version;
        for entry in excluded {
            entry.state.horizon.store(horizon.get(), Ordering::Relaxed);
            entry.state.excluded.store(true, Ordering::Release);
        }
        horizon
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
    /// Read-write pins excluded for their age (by GC or by their owner).
    expirations: std::sync::atomic::AtomicU64,
    /// Read-only pins revoked over budget.
    revocations: std::sync::atomic::AtomicU64,
    /// Pins released (dropped), for the GC task's due rule (docs/internals/storage-and-wal.md).
    releases: std::sync::atomic::AtomicU64,
    /// Lock statistics of the owning engine (disabled for a standalone registry).
    locks: std::sync::Arc<LockStats>,
}

/// Keeps a snapshot pinned until dropped or excluded (an expired read-write pin, a revoked
/// read-only pin). An excluded pin counts in neither horizon; its owner's reads fail with
/// `SnapshotTooOld` (the read guard).
#[derive(Debug)]
pub struct SnapshotPin {
    ts: Timestamp,
    id: u64,
    kind: PinKind,
    created: MonoTime,
    state: Arc<PinState>,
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

    /// Whether the registry excluded the pin (Acquire: the prunes that relied on the exclusion
    /// happen after it).
    pub fn excluded(&self) -> bool {
        self.state.excluded.load(Ordering::Acquire)
    }

    /// `Ok` while the pin is live, else `SnapshotTooOld` with the horizon stored at the
    /// exclusion. Used at both ends of the read guard.
    pub fn check_live(&self) -> Result<()> {
        if !self.excluded() {
            return Ok(());
        }
        Err(Error::SnapshotTooOld {
            requested: self.ts,
            horizon: Timestamp::new(self.state.horizon.load(Ordering::Relaxed)),
        })
    }
}

impl Drop for SnapshotPin {
    fn drop(&mut self) {
        // An excluded pin is no longer registered.
        let mut pins = self.registry.pins();
        let removed = pins.remove(self.kind, self.ts.get(), self.id);
        self.registry
            .releases
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        debug_assert!(
            removed.is_some() || self.excluded(),
            "a live pin is registered"
        );
    }
}

impl SnapshotRegistry {
    /// A new, empty registry.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A new, empty registry recording its lock holds in `locks` (ADR-0019).
    pub(crate) fn with_locks(locks: std::sync::Arc<LockStats>) -> Arc<Self> {
        Arc::new(Self {
            pins: Mutex::default(),
            expirations: std::sync::atomic::AtomicU64::new(0),
            revocations: std::sync::atomic::AtomicU64::new(0),
            releases: std::sync::atomic::AtomicU64::new(0),
            locks,
        })
    }

    fn pins(&self) -> rizzdb_sync::locks::Timed<'_, MutexGuard<'_, Pins>> {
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
        let (id, state) = pins.add(ts, kind, created);
        SnapshotPin {
            ts: Timestamp::new(ts),
            id,
            kind,
            created,
            state,
            registry: this.clone(),
        }
    }

    /// Pins a historical timestamp as [`PinKind::ReadOnly`]. It must be at or above the version
    /// horizon (else `SnapshotTooOld`) and at or below `visible_ts` (else `SnapshotInFuture`).
    ///
    /// Historical pins are restricted to read-only so `pins.read_write` preserves monotone
    /// `(ts, created)` ordering required by [`Self::horizons`]'s prefix expiration scan.
    pub fn pin_at(
        this: &Arc<Self>,
        ts: Timestamp,
        visible: &AtomicU64,
        clock: &dyn Clock,
    ) -> Result<SnapshotPin> {
        Self::pin_non_rw_at(this, ts, visible, PinKind::ReadOnly, clock)
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn pin_maintenance_at(
        this: &Arc<Self>,
        ts: Timestamp,
        visible: &AtomicU64,
        purpose: MaintenancePurpose,
        clock: &dyn Clock,
    ) -> Result<SnapshotPin> {
        Self::pin_non_rw_at(this, ts, visible, PinKind::Maintenance(purpose), clock)
    }

    fn pin_non_rw_at(
        this: &Arc<Self>,
        ts: Timestamp,
        visible: &AtomicU64,
        kind: PinKind,
        clock: &dyn Clock,
    ) -> Result<SnapshotPin> {
        debug_assert!(
            kind != PinKind::ReadWrite,
            "historical timestamps must never be pinned as ReadWrite"
        );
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
        let (id, state) = pins.add(ts.get(), kind, created);
        Ok(SnapshotPin {
            ts,
            id,
            kind,
            created,
            state,
            registry: this.clone(),
        })
    }

    /// Excludes every read-write pin older than `limit` at `now`, then returns both horizons
    /// (ADR-0017). Expired pins form a prefix of `read_write` (it is in creation order); at
    /// most [`WORK_BOUND`] are excluded per registry hold, so a long prefix takes several
    /// holds before the horizons are returned (ADR-0019).
    pub fn horizons(&self, visible: &AtomicU64, now: MonoTime, limit: Duration) -> Horizons {
        loop {
            let mut pins = self.pins();
            let visible = visible.load(Ordering::Acquire);
            let expired: Vec<(u64, u64)> = pins
                .read_write
                .iter()
                .take(WORK_BOUND)
                .take_while(|(_, e)| now.saturating_since(e.created) > limit)
                .map(|(key, _)| *key)
                .collect();
            let full = expired.len() == WORK_BOUND;
            let removed: Vec<Entry> = expired
                .iter()
                .filter_map(|(ts, id)| pins.remove(PinKind::ReadWrite, *ts, *id))
                .collect();
            pins.mark_excluded(&removed, visible);
            pins.work(removed.len());
            self.expirations
                .fetch_add(removed.len() as u64, std::sync::atomic::Ordering::Relaxed);
            if !full {
                return pins.horizons(visible);
            }
        }
    }

    /// Excludes `pin` (its owner found it expired) if it is still registered; returns the
    /// horizon stored at its exclusion.
    pub fn exclude(&self, pin: &SnapshotPin, visible: &AtomicU64) -> Timestamp {
        let mut pins = self.pins();
        if let Some(entry) = pins.remove(pin.kind, pin.ts.get(), pin.id) {
            let horizon = pins.mark_excluded(&[entry], visible.load(Ordering::Acquire));
            pins.work(1);
            self.expirations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return horizon;
        }
        Timestamp::new(pin.state.horizon.load(Ordering::Relaxed))
    }

    /// Checks (in holds of at most [`WORK_BOUND`] pins, mutating nothing) whether every pin at the
    /// current version horizon is a revocable read-only pin older than `guarantee`. Returns `Ok(v)`
    /// with that horizon timestamp when revocable, or `Err(HolderProtected | NothingPinned)`.
    fn check_horizon_holder(
        &self,
        visible: &AtomicU64,
        now: MonoTime,
        guarantee: Duration,
    ) -> std::result::Result<u64, Revocation> {
        let protected =
            |e: &Entry| e.kind != PinKind::ReadOnly || now.saturating_since(e.created) <= guarantee;
        let mut v = 0;
        let mut after: Option<u64> = None;
        loop {
            let mut pins = self.pins();
            let h = pins.horizons(visible.load(Ordering::Acquire)).version.get();
            if after.is_some() && h != v {
                after = None; // the horizon moved (holders dropped): check again
            }
            v = h;
            if after.is_none() {
                if pins
                    .read_write
                    .range((v, 0)..=(v, u64::MAX))
                    .next()
                    .is_some()
                {
                    pins.work(1);
                    return Err(Revocation::HolderProtected);
                }
                if pins.other.range((v, 0)..=(v, u64::MAX)).next().is_none() {
                    pins.work(1);
                    return Err(Revocation::NothingPinned);
                }
            }
            let start = after.map_or(0, |id| id.saturating_add(1));
            let (mut checked, mut more) = (0, false);
            for ((_, id), e) in pins.other.range((v, start)..=(v, u64::MAX)) {
                if checked == WORK_BOUND {
                    more = true;
                    break;
                }
                checked += 1;
                if protected(e) {
                    pins.work(checked);
                    return Err(Revocation::HolderProtected);
                }
                after = Some(*id);
            }
            pins.work(checked.max(1));
            if !more {
                return Ok(v);
            }
        }
    }

    /// Whether the current version horizon is held solely by expired-guarantee read-only pins
    /// eligible for revocation on the next `gc()` pass.
    pub fn horizon_holder_revocable(
        &self,
        visible: &AtomicU64,
        now: MonoTime,
        guarantee: Duration,
    ) -> bool {
        self.check_horizon_holder(visible, now, guarantee).is_ok()
    }

    /// Revokes the read-only pins holding the version horizon if every pin at the horizon is a
    /// read-only pin older than `guarantee` (ADR-0017 amendment 2). All of them go in one call
    /// (revoking only some frees nothing; the one exception, a young pin registered at the
    /// horizon between two holds, is described in the revoke loop), in registry holds of at
    /// most [`WORK_BOUND`] pins:
    /// first the holders are checked (a protected one ends the call with `HolderProtected`
    /// and nothing revoked), then removed (review finding 2: O(K) for K holders, not O(K²)).
    /// Callers loop while over budget.
    pub fn revoke_horizon_holder(
        &self,
        visible: &AtomicU64,
        now: MonoTime,
        guarantee: Duration,
    ) -> Revocation {
        let v = match self.check_horizon_holder(visible, now, guarantee) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let protected =
            |e: &Entry| e.kind != PinKind::ReadOnly || now.saturating_since(e.created) <= guarantee;
        // Revoke, at most WORK_BOUND per hold.
        loop {
            let mut pins = self.pins();
            let visible = visible.load(Ordering::Acquire);
            let window: Vec<(u64, bool)> = pins
                .other
                .range((v, 0)..=(v, u64::MAX))
                .take(WORK_BOUND)
                .map(|((_, id), e)| (*id, protected(e)))
                .collect();
            let entries: Vec<Entry> = window
                .iter()
                .filter(|(_, p)| !p)
                .filter_map(|(id, _)| pins.remove(PinKind::ReadOnly, v, *id))
                .collect();
            pins.work(window.len().max(1));
            pins.mark_excluded(&entries, visible);
            self.revocations
                .fetch_add(entries.len() as u64, std::sync::atomic::Ordering::Relaxed);
            // Done when the window was the last one, or a protected pin appeared at `v` since
            // the check (a young read-only pin `read_at(v)`, registered between two holds): it
            // keeps the horizon at `v`, so revoking more would free nothing. The revocation is
            // then partial: the pins revoked by earlier windows stay revoked (each was older
            // than the guarantee, so eligible), but freed nothing either; the remaining old
            // pins at `v` stay live, and the caller's next call sees the young pin and returns
            // `HolderProtected` (review of items 6b–10, finding 8; kept: it needs more than
            // `WORK_BOUND` holders at one timestamp and a concurrent `read_at` of exactly `v`).
            if window.len() < WORK_BOUND || entries.len() < window.len() {
                break;
            }
        }
        Revocation::Revoked {
            ts: Timestamp::new(v),
        }
    }

    /// Read-write pins excluded for their age, and read-only pins revoked, so far.
    pub fn exclusions(&self) -> (u64, u64) {
        (
            self.expirations.load(std::sync::atomic::Ordering::Relaxed),
            self.revocations.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Pins released so far (the GC task runs after a release).
    pub fn releases(&self) -> u64 {
        self.releases.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Both horizons without excluding anything (metrics).
    pub fn current_horizons(&self, visible: &AtomicU64) -> Horizons {
        let pins = self.pins();
        pins.horizons(visible.load(Ordering::Acquire))
    }

    /// The version horizon without excluding anything: the oldest pin of any kind, or
    /// `visible_ts` when nothing is pinned.
    pub fn horizon(&self, visible: &AtomicU64) -> Timestamp {
        let pins = self.pins();
        pins.horizons(visible.load(Ordering::Acquire)).version
    }

    /// The oldest pin age and the pin count per kind and maintenance purpose.
    pub fn ages(&self, now: MonoTime) -> PinAges {
        let pins = self.pins();
        let maintenance = |p| pins.age(PinKind::Maintenance(p), now);
        PinAges {
            read_write: pins.age(PinKind::ReadWrite, now),
            read_only: pins.age(PinKind::ReadOnly, now),
            build: maintenance(MaintenancePurpose::Build),
            checkpoint: maintenance(MaintenancePurpose::Checkpoint),
            verify: maintenance(MaintenancePurpose::Verify),
        }
    }

    /// Number of pins (tests).
    #[cfg(feature = "testing")]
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
        let b = SnapshotRegistry::pin_at(&r, Timestamp::new(7), &visible, &*clock).unwrap();
        assert_eq!(r.horizon(&visible), Timestamp::new(5));
        assert_eq!(
            SnapshotRegistry::pin_at(&r, Timestamp::new(4), &visible, &*clock).unwrap_err(),
            Error::SnapshotTooOld {
                requested: Timestamp::new(4),
                horizon: Timestamp::new(5)
            }
        );
        assert!(matches!(
            SnapshotRegistry::pin_at(&r, Timestamp::new(10), &visible, &*clock),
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
        assert_eq!(r.horizons(&visible, clock.now(), Duration::MAX), h(2, 6));
        drop(ro);
        assert_eq!(r.horizons(&visible, clock.now(), Duration::MAX), h(4, 6));
        drop(rw);
        assert_eq!(r.horizons(&visible, clock.now(), Duration::MAX), h(4, 9));
        drop(build);
        assert_eq!(r.horizons(&visible, clock.now(), Duration::MAX), h(9, 9));
    }

    const LIMIT: Duration = Duration::from_secs(10);

    /// Expired read-write pins form a prefix and are excluded by `horizons`; read-only and
    /// maintenance pins never expire; an excluded pin reports `SnapshotTooOld` with the horizon
    /// after its exclusion, and dropping it is harmless.
    #[test]
    fn expired_read_write_pins_are_excluded() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(2);
        let r = SnapshotRegistry::new();
        let old_rw = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        let old_ro = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        visible.store(4, Ordering::Release);
        clock.advance(Duration::from_secs(5));
        let young_rw = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        visible.store(6, Ordering::Release);
        clock.advance(LIMIT); // old pins are 15 s old, the young one exactly LIMIT
        let h = r.horizons(&visible, clock.now(), LIMIT);
        assert_eq!(
            h,
            Horizons {
                version: Timestamp::new(2),
                conflict: Timestamp::new(4)
            },
            "the read-only pin still holds the version horizon"
        );
        assert!(old_rw.excluded() && !young_rw.excluded() && !old_ro.excluded());
        assert_eq!(
            old_rw.check_live(),
            Err(Error::SnapshotTooOld {
                requested: Timestamp::new(2),
                horizon: Timestamp::new(2)
            })
        );
        assert_eq!(r.pin_count(), 2);
        clock.advance(Duration::from_nanos(1));
        drop(old_ro);
        assert_eq!(
            r.horizons(&visible, clock.now(), LIMIT),
            Horizons {
                version: Timestamp::new(6),
                conflict: Timestamp::new(6)
            }
        );
        assert!(young_rw.excluded());
        // `exclude` on an excluded pin returns its stored horizon.
        assert_eq!(r.exclude(&old_rw, &visible), Timestamp::new(2));
        drop((old_rw, young_rw));
        assert_eq!(r.pin_count(), 0);
        assert!(SnapshotRegistry::pin_at(&r, Timestamp::new(5), &visible, &*clock).is_err());
    }

    /// Historical `pin_at` is strictly read-only, so taking a young historical pin at an older
    /// timestamp can never stall `horizons()`'s monotone prefix expiry of older read-write pins.
    #[test]
    fn historical_pin_at_does_not_block_rw_pin_expiry() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(5);
        let r = SnapshotRegistry::new();
        let old_ro_anchor = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        visible.store(10, Ordering::Release);
        let old_rw = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        visible.store(20, Ordering::Release);
        // Advance past LIMIT: `old_rw` is now expired, then take a young historical `pin_at(5)`.
        clock.advance(LIMIT + Duration::from_secs(1));
        let young_hist =
            SnapshotRegistry::pin_at(&r, Timestamp::new(5), &visible, &*clock).unwrap();
        assert_eq!(young_hist.kind(), PinKind::ReadOnly);
        let h = r.horizons(&visible, clock.now(), LIMIT);
        assert!(
            old_rw.excluded(),
            "expired RW pin must be excluded despite younger historical pin at earlier ts"
        );
        assert!(!young_hist.excluded());
        assert_eq!(h.conflict, Timestamp::new(20));
        assert_eq!(h.version, Timestamp::new(5));
        drop((old_rw, young_hist, old_ro_anchor));
        assert_eq!(r.pin_count(), 0);
    }

    /// `exclude` removes a pin its owner found expired; the horizon moves past it.
    #[test]
    fn exclude_by_owner() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(3);
        let r = SnapshotRegistry::new();
        let a = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        visible.store(7, Ordering::Release);
        assert_eq!(r.exclude(&a, &visible), Timestamp::new(7));
        assert!(a.excluded());
        assert_eq!(r.horizon(&visible), Timestamp::new(7));
    }

    /// 3 000 expired read-write pins are excluded in registry holds of at most 1 024
    /// exclusions each (review finding 4a; ADR-0019).
    #[test]
    fn long_expired_prefix_is_excluded_in_bounded_holds() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(1);
        let locks = std::sync::Arc::new(LockStats::new(true));
        let r = SnapshotRegistry::with_locks(locks.clone());
        let pins: Vec<SnapshotPin> = (0..3_000)
            .map(|i| {
                visible.store(i / 10 + 1, Ordering::Release);
                SnapshotRegistry::pin_current(&r, &visible, RW, &*clock)
            })
            .collect();
        clock.advance(LIMIT * 2);
        let h = r.horizons(&visible, clock.now(), LIMIT);
        assert_eq!(h.conflict, Timestamp::new(300));
        assert!(pins.iter().all(SnapshotPin::excluded));
        assert_eq!(r.pin_count(), 0);
        let stats: BTreeMap<_, _> = locks.snapshot().into_iter().collect();
        assert_eq!(stats[&LockClass::Registry].max_work, WORK_BOUND as u64);
    }

    /// Revocation outcomes (ADR-0017 amendment 2): only old read-only pins at the version
    /// horizon are revoked, all of them at once; any other holder protects them and the pins
    /// above them.
    #[test]
    fn revocation_outcomes() {
        const GUARANTEE: Duration = Duration::from_secs(100);
        let clock = SimClock::new();
        let visible = AtomicU64::new(2);
        let r = SnapshotRegistry::new();
        let revoke = |r: &SnapshotRegistry, clock: &SimClock| {
            r.revoke_horizon_holder(&visible, clock.now(), GUARANTEE)
        };
        assert_eq!(revoke(&r, &clock), Revocation::NothingPinned);
        let a = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        clock.advance(Duration::from_secs(1));
        let b = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        visible.store(5, Ordering::Release);
        let above = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        clock.advance(GUARANTEE);
        // `a` is older than the guarantee, `b` exactly at it: `b` protects the horizon.
        assert_eq!(revoke(&r, &clock), Revocation::HolderProtected);
        clock.advance(Duration::from_nanos(1));
        assert_eq!(
            revoke(&r, &clock),
            Revocation::Revoked {
                ts: Timestamp::new(2)
            }
        );
        assert!(
            a.excluded() && b.excluded(),
            "every holder at the horizon in one call (review finding 2)"
        );
        assert_eq!(
            b.check_live().unwrap_err(),
            Error::SnapshotTooOld {
                requested: Timestamp::new(2),
                horizon: Timestamp::new(5),
            }
        );
        // A maintenance or read-write holder protects; so does a young read-only one.
        let build = SnapshotRegistry::pin_maintenance_at(
            &r,
            Timestamp::new(5),
            &visible,
            MaintenancePurpose::Build,
            &*clock,
        )
        .unwrap();
        assert_eq!(revoke(&r, &clock), Revocation::HolderProtected);
        drop(build);
        let rw = SnapshotRegistry::pin_current(&r, &visible, RW, &*clock);
        assert_eq!(revoke(&r, &clock), Revocation::HolderProtected);
        drop(rw);
        assert_eq!(
            revoke(&r, &clock),
            Revocation::Revoked {
                ts: Timestamp::new(5)
            }
        );
        assert!(above.excluded());
        assert_eq!(r.exclusions(), (0, 3));
        assert_eq!(r.pin_count(), 0);
    }

    /// 3 000 read-only holders at one timestamp are checked and revoked in one call, in
    /// registry holds of at most 1 024 pins (review finding 2); a single young holder among
    /// them protects all of them.
    #[test]
    fn many_holders_at_one_timestamp_are_revoked_in_bounded_holds() {
        const GUARANTEE: Duration = Duration::from_secs(100);
        let clock = SimClock::new();
        let visible = AtomicU64::new(1);
        let locks = std::sync::Arc::new(LockStats::new(true));
        let r = SnapshotRegistry::with_locks(locks.clone());
        let pins: Vec<SnapshotPin> = (0..3_000)
            .map(|_| SnapshotRegistry::pin_current(&r, &visible, RO, &*clock))
            .collect();
        clock.advance(GUARANTEE * 2);
        let young = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        visible.store(4, Ordering::Release);
        assert_eq!(
            r.revoke_horizon_holder(&visible, clock.now(), GUARANTEE),
            Revocation::HolderProtected
        );
        assert!(pins.iter().all(|p| !p.excluded()), "nothing revoked");
        drop(young);
        assert_eq!(
            r.revoke_horizon_holder(&visible, clock.now(), GUARANTEE),
            Revocation::Revoked {
                ts: Timestamp::new(1)
            }
        );
        assert!(pins.iter().all(SnapshotPin::excluded));
        assert_eq!(r.pin_count(), 0);
        assert_eq!(r.exclusions(), (0, 3_000));
        let stats: BTreeMap<_, _> = locks.snapshot().into_iter().collect();
        assert_eq!(stats[&LockClass::Registry].max_work, WORK_BOUND as u64);
    }

    #[test]
    fn ages_per_kind_and_purpose() {
        let clock = SimClock::new();
        let visible = AtomicU64::new(2);
        let r = SnapshotRegistry::new();
        let checkpoint = PinKind::Maintenance(MaintenancePurpose::Checkpoint);
        let a = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        clock.advance(Duration::from_secs(3));
        let b = SnapshotRegistry::pin_current(&r, &visible, RO, &*clock);
        let c = SnapshotRegistry::pin_current(&r, &visible, checkpoint, &*clock);
        clock.advance(Duration::from_secs(1));
        let ages = r.ages(clock.now());
        let age = |secs, count| PinAge {
            oldest: Duration::from_secs(secs),
            count,
        };
        assert_eq!(ages.read_only, age(4, 2));
        assert_eq!(ages.checkpoint, age(1, 1));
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

    const LIMIT: Duration = Duration::from_secs(1);

    fn model(name: &str, f: impl Fn() + Sync + Send + 'static) {
        rizzdb_sync::sync::check_model(name, 4, f);
    }

    /// A registry with an expired read-write pin at 1 (`visible_ts` 1, clock past the limit).
    fn with_expired_pin() -> (
        Arc<AtomicU64>,
        Arc<SnapshotRegistry>,
        std::sync::Arc<SimClock>,
        SnapshotPin,
    ) {
        let clock = SimClock::new();
        let visible = Arc::new(AtomicU64::new(1));
        let r = SnapshotRegistry::new();
        let expired = SnapshotRegistry::pin_current(&r, &visible, PinKind::ReadWrite, &*clock);
        clock.advance(LIMIT * 2);
        (visible, r, clock, expired)
    }

    /// (a) A pin that stays registered is never below a horizon computed concurrently with it:
    /// either the horizon came first (it was `visible_ts`, and the pin loads a value at least as
    /// large) or the pin came first (the horizon is at most the pin), including when an expired
    /// read-write pin is concurrently excluded by `horizons()`.
    #[test]
    fn loom_pin_never_below_concurrent_horizon() {
        model("registry_pin_never_below_concurrent_horizon", || {
            let (visible, r, clock, expired) = with_expired_pin();
            let (v1, r1, c1) = (visible.clone(), r.clone(), clock.clone());
            let pinner = loom::thread::spawn(move || {
                SnapshotRegistry::pin_current(&r1, &v1, PinKind::ReadWrite, &*c1)
            });
            let v2 = visible.clone();
            let publisher = loom::thread::spawn(move || v2.store(2, Ordering::Release));
            let horizons = r.horizons(&visible, clock.now(), LIMIT);
            publisher.join().unwrap();
            let pin = pinner.join().unwrap();
            assert!(expired.excluded(), "the expired pin was excluded");
            assert!(!pin.excluded(), "the new pin is young");
            assert!(
                pin.ts() >= horizons.conflict && pin.ts() >= horizons.version,
                "pin {:?} below horizons {horizons:?}",
                pin.ts()
            );
        });
    }

    /// (b) Successive horizons never decrease while a pin comes and goes, commits publish and
    /// an expired pin is excluded (by GC or by its owner).
    #[test]
    fn loom_horizon_is_monotonic() {
        model("registry_horizon_is_monotonic", || {
            let (visible, r, clock, expired) = with_expired_pin();
            let expired = Arc::new(expired);
            let (v1, r1, c1) = (visible.clone(), r.clone(), clock.clone());
            let pinner = loom::thread::spawn(move || {
                drop(SnapshotRegistry::pin_current(
                    &r1,
                    &v1,
                    PinKind::ReadWrite,
                    &*c1,
                ))
            });
            let (v2, r2, e2) = (visible.clone(), r.clone(), expired.clone());
            let owner = loom::thread::spawn(move || {
                v2.store(2, Ordering::Release);
                r2.exclude(&e2, &v2);
            });
            let first = r.horizons(&visible, clock.now(), LIMIT);
            let second = r.horizons(&visible, clock.now(), LIMIT);
            assert!(second.version >= first.version && second.conflict >= first.conflict);
            pinner.join().unwrap();
            owner.join().unwrap();
            let third = r.horizons(&visible, clock.now(), LIMIT);
            assert!(third.version >= second.version && third.conflict >= second.conflict);
            assert_eq!(third.version, Timestamp::new(2));
        });
    }

    /// (c) Maintenance pins (`PinKind::Maintenance`) are immune to `max_rw_age` exclusion while
    /// expired `ReadWrite` pins are concurrently excluded/dropped and young `ReadOnly` pins
    /// arrive: `horizons.version` never advances past the live maintenance pin, `horizons.conflict`
    /// advances once no young `ReadWrite` pin holds it back, and dropping every pin leaves all
    /// age counters at zero.
    #[test]
    fn loom_registry_concurrent_pin_exclude_and_drop_horizons() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        rizzdb_sync::sync::check_builder(
            "registry_concurrent_pin_exclude_and_drop_horizons",
            builder,
            4,
            || {
                let clock = SimClock::new();
                let visible = Arc::new(AtomicU64::new(1));
                let r = SnapshotRegistry::new();
                let expired_rw =
                    SnapshotRegistry::pin_current(&r, &visible, PinKind::ReadWrite, &*clock);
                let maint = SnapshotRegistry::pin_current(
                    &r,
                    &visible,
                    PinKind::Maintenance(MaintenancePurpose::Build),
                    &*clock,
                );
                clock.advance(LIMIT * 3);
                visible.store(3, Ordering::Release);

                let (v1, r1, c1) = (visible.clone(), r.clone(), clock.clone());
                let ro_worker = loom::thread::spawn(move || {
                    let ro = SnapshotRegistry::pin_current(&r1, &v1, PinKind::ReadOnly, &*c1);
                    assert_eq!(ro.ts(), Timestamp::new(3));
                    assert!(!ro.excluded());
                    drop(ro);
                });

                let (v2, r2) = (visible.clone(), r.clone());
                let rw_owner = loom::thread::spawn(move || {
                    r2.exclude(&expired_rw, &v2);
                    assert!(expired_rw.excluded());
                    drop(expired_rw);
                });

                let mid = r.horizons(&visible, clock.now(), LIMIT);
                assert!(!maint.excluded(), "maintenance pin must never be excluded");
                assert_eq!(
                    mid.version,
                    Timestamp::new(1),
                    "version horizon protected by maintenance pin: {mid:?}"
                );
                assert_eq!(
                    mid.conflict,
                    Timestamp::new(3),
                    "expired ReadWrite pin must not hold back conflict horizon: {mid:?}"
                );

                ro_worker.join().unwrap();
                rw_owner.join().unwrap();
                drop(maint);

                let after = r.horizons(&visible, clock.now(), LIMIT);
                assert_eq!(after.version, Timestamp::new(3));
                assert_eq!(after.conflict, Timestamp::new(3));
                assert_eq!(r.ages(clock.now()), PinAges::default());
            },
        );
    }
}
