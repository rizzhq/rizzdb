//! Lock instrumentation (ADR-0019, measurement only).
//!
//! Every engine owns one [`LockStats`] table: per [`LockClass`] cache-padded sets of relaxed
//! atomic counters, one per thread stripe (so threads rarely share a counter cache line;
//! summed when read). The engine takes its locks through timed helpers that record the **wait**
//! time and, when the guard drops, the **hold** time and the work done under the hold
//! (`Timed::work`). `EngineConfig::lock_stats` (default off) switches recording on; under
//! `--cfg loom` the helpers record nothing.
//!
//! Only holds outside the commit section report work (ADR-0019 amendment 2): the commit
//! section's guard sets a thread-local flag in every build (`enter_commit_section`), and
//! `Timed::work` records nothing while it is set. The same flag lets authority reads assert
//! (debug builds) that the commit section never calls them (key uniqueness runs outside the
//! commit section).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use crate::sync::{
    Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, lock, read, write,
};

/// N of the lock-hold invariant (ADR-0019): at most this many work items per hold outside the
/// commit section. Every batch size defaults to it (`TestHooks::work_batch`).
pub const WORK_BOUND: usize = 1_024;

/// Where this thread is with respect to the commit section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// Outside: holds report work.
    Outside,
    /// Inside the commit section: holds report no work; authority reads are engine bugs.
    Inside,
    /// Inside the commit section, running the debug cross-check: holds report no work,
    /// authority reads are allowed.
    CrossCheck,
}

#[cfg(not(any(loom, shuttle)))]
std::thread_local! {
    static SECTION: std::cell::Cell<Section> = const { std::cell::Cell::new(Section::Outside) };
}
#[cfg(loom)]
loom::thread_local! {
    static SECTION: std::cell::Cell<Section> = std::cell::Cell::new(Section::Outside);
}
#[cfg(all(shuttle, not(loom)))]
shuttle::thread_local! {
    static SECTION: std::cell::Cell<Section> = const { std::cell::Cell::new(Section::Outside) };
}

/// Where this thread is in a WAL rollover inside the commit section: a directory sync is
/// allowed only right after a new segment's create and header sync (`wal::new_segment`:
/// create, append the header, sync, `sync_dir`). Read and set by `CheckedVfs` ([`rollover`],
/// [`set_rollover`]); reset with the section flag (it lives beside the flag it is reset with,
/// ADR-0041 decision 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum Rollover {
    /// No rollover in progress: a directory sync is flagged.
    Idle,
    /// A WAL segment was created (its header may be appended).
    Created,
    /// The new segment's header was synced: the next directory sync is the rollover's.
    Armed,
}

#[cfg(not(any(loom, shuttle)))]
std::thread_local! {
    static ROLLOVER: std::cell::Cell<Rollover> = const { std::cell::Cell::new(Rollover::Idle) };
}
#[cfg(loom)]
loom::thread_local! {
    static ROLLOVER: std::cell::Cell<Rollover> = std::cell::Cell::new(Rollover::Idle);
}
#[cfg(all(shuttle, not(loom)))]
shuttle::thread_local! {
    static ROLLOVER: std::cell::Cell<Rollover> = const { std::cell::Cell::new(Rollover::Idle) };
}

/// This thread's rollover state.
#[doc(hidden)]
pub fn rollover() -> Rollover {
    ROLLOVER.with(std::cell::Cell::get)
}

/// Sets this thread's rollover state.
#[doc(hidden)]
pub fn set_rollover(state: Rollover) {
    ROLLOVER.with(|c| c.set(state));
}

/// Forgets any rollover state (at commit-section entry and exit: a WAL operation of an
/// earlier section never allows a directory sync of a later one).
fn reset_rollover() {
    ROLLOVER.with(|c| c.set(Rollover::Idle));
}

/// Restores the thread's previous section state when dropped.
#[derive(Debug)]
#[must_use]
#[doc(hidden)]
pub struct SectionGuard {
    previous: Section,
}

impl Drop for SectionGuard {
    #[inline]
    fn drop(&mut self) {
        SECTION.with(|s| s.set(self.previous));
        reset_rollover();
    }
}

#[inline]
fn enter(section: Section) -> SectionGuard {
    reset_rollover();
    SectionGuard {
        previous: SECTION.with(|s| s.replace(section)),
    }
}

/// Marks this thread as inside the commit section until the guard drops (all builds).
#[doc(hidden)]
pub fn enter_commit_section() -> SectionGuard {
    enter(Section::Inside)
}

/// Marks this thread as running the debug cross-check inside the commit section: authority
/// reads are allowed, holds still report no work.
#[doc(hidden)]
pub fn enter_cross_check() -> SectionGuard {
    enter(Section::CrossCheck)
}

/// Whether this thread is inside the commit section (not in the cross-check). Authority read
/// methods `debug_assert!` that it is not.
#[doc(hidden)]
#[inline]
pub fn in_commit_section() -> bool {
    SECTION.with(|s| s.get() == Section::Inside)
}

/// Whether holds on this thread report work (outside the commit section).
#[inline]
fn reports_work() -> bool {
    SECTION.with(|s| s.get() == Section::Outside)
}

/// Lock ranks: a thread takes locks in strictly rising rank, except at:
/// - [`rank::GATE`] (another engine's gate, reached from inside a step; one engine's gate is taken
///   once per thread, `crate::close`),
/// - [`rank::AUTHORITY`] (a debug cross-check may read one authority while another's guard is
///   alive), and
/// - keyed locks (`KeyedRankedMutex` / `KeyedRankedEngineMutex`), which allow equal-rank nesting
///   **only** in strictly ascending `key` order (e.g. `IndexId` or shard index).
///
/// Arbitrary equal-rank [`rank::LEAF`] nesting is rejected. Debug, `shuttle`, and `loom` builds
/// check the order with a thread-local stack of held `(rank, Option<key>)` entries, pushed by typed
/// ranked locks and timed helpers before locking and popped after the underlying lock guard drops.
pub mod rank {
    /// The storage gate's shared side (docs/internals/mvcc-and-transactions.md): taken only at an outermost entry
    /// point, so with no engine lock held (`crate::close`).
    pub const GATE: u8 = 0;
    /// `EngineInner::checkpoint_run`.
    pub const CHECKPOINT_RUN: u8 = 1;
    /// The GC mutex.
    pub const GC: u8 = 2;
    /// A representation's maintenance mutex (and online index builds).
    pub const MAINTENANCE: u8 = 3;
    /// The bulk-load gate (`CommitPipeline::bulk_gate`, docs/internals/storage-and-wal.md): shared by commit sections,
    /// exclusive while direct `bulk_load` installs its manifest edit and advances commit
    /// watermarks.
    pub const BULK_GATE: u8 = 4;
    /// The commit mutex.
    pub const COMMIT: u8 = 5;
    /// Storage-layer LSM flush and per-tree compaction serializers (`rizzdb-store`): never taken
    /// inside a commit section, and never acquires `MAINTENANCE`, `BULK_GATE`, or `COMMIT`.
    pub const STORAGE_MAINT: u8 = 6;
    /// Segmented derived-index I/O serializer (`LiveSegmentIndex::io_lock`, keyed by ascending
    /// `IndexId`): taken under `GATE` / `CHECKPOINT_RUN` / `MAINTENANCE`, before `MANIFEST`, and
    /// never inside `COMMIT`.
    pub const SEG_IO: u8 = 7;
    /// The manifest mutex (`EngineInner::manifest`): never taken while a commit or authority
    /// lock is held.
    pub const MANIFEST: u8 = 8;
    /// An authority's lock (and its component cell).
    pub const AUTHORITY: u8 = 9;
    /// An LSM authority's `install` mutex (`LockClass::Lsm`).
    pub const LSM: u8 = 10;
    /// Root cells of the representations, and the LSM root cells (timed as `LockClass::Lsm`,
    /// ranked here because they are taken under `install`).
    pub const ROOT: u8 = 11;
    /// Segmented derived-index store registry (`SegmentedIndexStore::registry`): taken under
    /// `COMMIT` / `MANIFEST` / `SEG_IO`, and may acquire `SEG_STATE` and `LEAF` (`bytes_mu`).
    pub const SEG_REGISTRY: u8 = 12;
    /// Segmented derived-index in-memory state (`LiveSegmentIndex::state`).
    pub const SEG_STATE: u8 = 13;
    /// Segmented derived-index published snapshot cell (`LiveSegmentIndex::published`).
    pub const SEG_PUBLISHED: u8 = 14;
    /// Table-level lock shard (`RowLockTable::table_shards`, keyed by ascending shard index).
    pub const TABLE_LOCK_SHARD: u8 = 15;
    /// Row-level lock shard (`RowLockTable::row_shards`, keyed by ascending shard index).
    pub const ROW_LOCK_SHARD: u8 = 16;
    /// Deadlock wait-for graph (`RowLockTable::wait_graph`, acquired under a single shard lock).
    pub const WAIT_GRAPH: u8 = 17;
    /// LSM attached index-tree state table (`LsmAuthority::index_states`): taken under
    /// `COMMIT` / `MANIFEST` / `LSM` / `ROOT`, and may acquire `LsmAuthority::complete` (`LEAF`).
    pub const LSM_INDEX_STATES: u8 = 18;
    /// Leaves: registry, subscription queues, durability leader. Never nested with another leaf.
    pub const LEAF: u8 = 19;
}

impl LockClass {
    /// The class's rank ([`rank`]).
    #[inline]
    pub fn rank(self) -> u8 {
        match self {
            LockClass::Commit => rank::COMMIT,
            LockClass::Catalog => rank::ROOT,
            LockClass::Authority => rank::AUTHORITY,
            LockClass::Index => rank::ROOT,
            LockClass::Registry | LockClass::Subscription | LockClass::Durability => rank::LEAF,
            LockClass::Lsm => rank::LSM,
        }
    }
}

#[cfg(all(debug_assertions, not(any(loom, shuttle))))]
std::thread_local! {
    static HELD: std::cell::RefCell<Vec<(u8, Option<u64>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}
#[cfg(loom)]
loom::thread_local! {
    static HELD: std::cell::RefCell<Vec<(u8, Option<u64>)>> =
        std::cell::RefCell::new(Vec::new());
}
#[cfg(all(shuttle, not(loom)))]
shuttle::thread_local! {
    static HELD: std::cell::RefCell<Vec<(u8, Option<u64>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A held rank (and optional ascending instance key) on this thread's stack (debug, shuttle, and
/// loom builds; zero-sized no-op in release non-model-checker builds). Dropped after the lock it
/// stands for is released.
#[derive(Debug)]
#[must_use]
pub struct RankGuard {
    #[cfg(any(debug_assertions, shuttle, loom))]
    rank: u8,
    #[cfg(any(debug_assertions, shuttle, loom))]
    key: Option<u64>,
}

impl RankGuard {
    /// Asserts that releasing and re-acquiring this lock across a condition-variable wait does not
    /// violate lock rank order against any other lock currently held by this thread.
    #[inline]
    fn assert_condvar_wait_safe(&self) {
        #[cfg(any(debug_assertions, shuttle, loom))]
        {
            let target = (self.rank, self.key);
            HELD.with(|held| {
                let held = held.borrow();
                let idx = held.iter().rposition(|&h| h == target).unwrap_or_else(|| {
                    panic!(
                        "engine bug: condvar wait on lock of rank {} (key={:?}) missing from HELD stack ({held:?})",
                        self.rank, self.key
                    )
                });
                for (i, &(rk, prev_key)) in held.iter().enumerate() {
                    if i == idx {
                        continue;
                    }
                    let ok = rk < self.rank
                        || (rk == self.rank
                            && matches!((self.key, prev_key), (Some(k), Some(pk)) if k > pk));
                    assert!(
                        ok,
                        "engine bug: condvar wait on lock of rank {} (key={:?}) while holding higher/conflicting rank {rk} (key={prev_key:?}) (held: {held:?})",
                        self.rank, self.key
                    );
                }
            });
        }
    }
}

#[inline]
fn push_rank(r: u8, key: Option<u64>) -> RankGuard {
    #[cfg(any(debug_assertions, shuttle, loom))]
    {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(top) = held.iter().map(|&(rk, _)| rk).max() {
                if r == top {
                    match key {
                        Some(k) => {
                            let same = held.iter().filter(|&&(rk, _)| rk == r);
                            let all_keyed = same.clone().all(|&(_, prev)| prev.is_some());
                            let max_key = same.map(|&(_, prev)| prev).max().flatten();
                            assert!(
                                all_keyed && max_key.is_some_and(|prev| k > prev),
                                "engine bug: keyed lock of rank {r} (key={k}) taken out of order while holding rank {top} (held: {held:?})"
                            );
                        }
                        None => assert!(
                            r == rank::GATE || r == rank::AUTHORITY,
                            "engine bug: lock of rank {r} taken while holding rank {top} (held: {held:?})"
                        ),
                    }
                } else {
                    assert!(
                        r > top,
                        "engine bug: lock of rank {r} taken while holding rank {top} (held: {held:?})"
                    );
                }
            }
            held.push((r, key));
        });
        RankGuard { rank: r, key }
    }
    #[cfg(not(any(debug_assertions, shuttle, loom)))]
    {
        let _ = (r, key);
        RankGuard {}
    }
}

/// Records that this thread takes a lock of rank `r`; panics (debug/shuttle/loom builds) if that
/// breaks the rank order: a rank below the highest held one, or an equal one other than
/// [`rank::GATE`] and [`rank::AUTHORITY`]. Equal-rank [`rank::LEAF`] nesting is rejected.
#[inline]
pub fn ranked(r: u8) -> RankGuard {
    push_rank(r, None)
}

/// Records that this thread takes a keyed lock of rank `r` with instance key `key`; allows
/// equal-rank nesting strictly in ascending `key` order (`prev_key < key`), rejecting both
/// out-of-order and duplicate-key acquisitions (debug/shuttle/loom builds).
#[inline]
pub fn ranked_keyed(r: u8, key: u64) -> RankGuard {
    push_rank(r, Some(key))
}

#[cfg(any(debug_assertions, shuttle, loom))]
fn held_ranks() -> Vec<u8> {
    HELD.with(|held| held.borrow().iter().map(|&(r, _)| r).collect())
}

/// Asserts (debug/shuttle/loom builds) that this thread holds no lock of a rank in `ranks` (the
/// manifest mutex is taken with no commit, store or authority lock held).
pub fn assert_not_held(ranks: &[u8], what: &str) {
    #[cfg(any(debug_assertions, shuttle, loom))]
    {
        let held = held_ranks();
        assert!(
            !held.iter().any(|r| ranks.contains(r)),
            "engine bug: {what} while holding ranks {held:?}"
        );
    }
    #[cfg(not(any(debug_assertions, shuttle, loom)))]
    let _ = (ranks, what);
}

/// Asserts (debug/shuttle/loom builds) that this thread currently holds a lock of `rank` (`ADR-0019`).
pub fn assert_held(rank: u8, what: &str) {
    #[cfg(any(debug_assertions, shuttle, loom))]
    {
        let held = held_ranks();
        assert!(
            held.contains(&rank),
            "engine bug: {what} without holding rank {rank} (held: {held:?})"
        );
    }
    #[cfg(not(any(debug_assertions, shuttle, loom)))]
    let _ = (rank, what);
}

impl Drop for RankGuard {
    #[inline]
    fn drop(&mut self) {
        #[cfg(all(any(debug_assertions, shuttle), not(loom)))]
        {
            let target = (self.rank, self.key);
            // `try_with`: a guard dropped during thread teardown records nothing.
            let _ = HELD.try_with(|held| {
                let mut held = held.borrow_mut();
                if let Some(i) = held.iter().rposition(|&h| h == target) {
                    held.remove(i);
                }
            });
        }
        #[cfg(loom)]
        {
            let target = (self.rank, self.key);
            HELD.with(|held| {
                let mut held = held.borrow_mut();
                if let Some(i) = held.iter().rposition(|&h| h == target) {
                    held.remove(i);
                }
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Type-enforced ranked locks (`ADR-0019`)
// ---------------------------------------------------------------------------

/// Guard holding an inner lock guard `G` and its rank token `_rank` (`ADR-0019`).
///
/// Field declaration order guarantees `guard` unlocks the underlying lock before `_rank` pops from
/// `HELD`.
#[derive(Debug)]
pub struct RankedGuard<G, const RANK: u8> {
    guard: G,
    _rank: RankGuard,
}

impl<G: std::ops::Deref, const RANK: u8> std::ops::Deref for RankedGuard<G, RANK> {
    type Target = G::Target;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<G: std::ops::DerefMut, const RANK: u8> std::ops::DerefMut for RankedGuard<G, RANK> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// Guard returned by [`RankedMutex::lock`] / [`KeyedRankedMutex::lock`].
pub type RankedMutexGuard<'a, T, const RANK: u8> = RankedGuard<MutexGuard<'a, T>, RANK>;

/// Guard returned by [`RankedEngineMutex::lock`] / [`KeyedRankedEngineMutex::lock`].
pub type RankedEngineMutexGuard<'a, T, const RANK: u8> =
    RankedGuard<crate::sync::EngineMutexGuard<'a, T>, RANK>;

/// Read guard returned by [`RankedRwLock::read`].
pub type RankedRwLockReadGuard<'a, T, const RANK: u8> = RankedGuard<RwLockReadGuard<'a, T>, RANK>;

/// Write guard returned by [`RankedRwLock::write`].
pub type RankedRwLockWriteGuard<'a, T, const RANK: u8> = RankedGuard<RwLockWriteGuard<'a, T>, RANK>;

#[inline]
fn unwrap_poison<T>(res: std::sync::LockResult<T>) -> T {
    res.unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[inline]
fn unwrap_try<G>(res: std::sync::TryLockResult<G>) -> Option<G> {
    match res {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

#[inline]
fn guard_blocking<G, const RANK: u8>(
    key: Option<u64>,
    acquire: impl FnOnce() -> G,
) -> RankedGuard<G, RANK> {
    let _rank = push_rank(RANK, key);
    RankedGuard {
        guard: acquire(),
        _rank,
    }
}

#[inline]
fn guard_try<G, const RANK: u8>(
    key: Option<u64>,
    guard: Option<G>,
) -> Option<RankedGuard<G, RANK>> {
    let guard = guard?;
    let _rank = push_rank(RANK, key);
    Some(RankedGuard { guard, _rank })
}

impl<'a, T, const RANK: u8> RankedGuard<crate::sync::EngineMutexGuard<'a, T>, RANK> {
    /// Blocks on `cv` until notified, asserting no higher-ranked lock is held across the
    /// condvar release/re-acquire boundary.
    #[inline]
    pub fn wait(self, cv: &crate::sync::EngineCondvar) -> Self {
        self._rank.assert_condvar_wait_safe();
        let Self { guard, _rank } = self;
        Self {
            guard: unwrap_poison(cv.wait(guard)),
            _rank,
        }
    }

    /// Blocks on `cv` for up to `dur`, asserting no higher-ranked lock is held across the
    /// condvar release/re-acquire boundary.
    #[inline]
    pub fn wait_timeout(
        self,
        cv: &crate::sync::EngineCondvar,
        dur: Duration,
    ) -> (Self, crate::sync::WaitTimeoutResult) {
        self._rank.assert_condvar_wait_safe();
        let Self { guard, _rank } = self;
        let (guard, res) = unwrap_poison(cv.wait_timeout(guard, dur));
        (Self { guard, _rank }, res)
    }
}

#[cfg(loom)]
impl<'a, T, const RANK: u8> RankedGuard<MutexGuard<'a, T>, RANK> {
    /// Blocks on `cv` until notified, asserting no higher-ranked lock is held across the
    /// condvar release/re-acquire boundary.
    #[inline]
    pub fn wait(self, cv: &crate::sync::Condvar) -> Self {
        self._rank.assert_condvar_wait_safe();
        let Self { guard, _rank } = self;
        Self {
            guard: unwrap_poison(cv.wait(guard)),
            _rank,
        }
    }

    /// Blocks on `cv` for up to `dur`, asserting no higher-ranked lock is held across the
    /// condvar release/re-acquire boundary.
    #[inline]
    pub fn wait_timeout(
        self,
        cv: &crate::sync::Condvar,
        dur: Duration,
    ) -> (Self, loom::sync::WaitTimeoutResult) {
        self._rank.assert_condvar_wait_safe();
        let Self { guard, _rank } = self;
        let (guard, res) = unwrap_poison(cv.wait_timeout(guard, dur));
        (Self { guard, _rank }, res)
    }
}

/// Internal mutex backend abstraction unifying [`Mutex`] and [`crate::sync::EngineMutex`] across
/// standard, `shuttle`, and `loom` builds.
#[doc(hidden)]
pub trait RawMutex {
    type Target;
    type Guard<'a>: std::ops::Deref<Target = Self::Target> + std::ops::DerefMut
    where
        Self: 'a;

    fn new_raw(val: Self::Target) -> Self;
    fn lock_raw(&self) -> Self::Guard<'_>;
    fn try_lock_raw(&self) -> Option<Self::Guard<'_>>;
    fn get_mut_raw(&mut self) -> &mut Self::Target;
    fn into_inner_raw(self) -> Self::Target;
}

macro_rules! impl_raw_mutex {
    ($mutex:path, $guard:path, $lock_fn:path) => {
        impl<T> RawMutex for $mutex {
            type Target = T;
            type Guard<'a>
                = $guard
            where
                T: 'a;

            #[inline]
            fn new_raw(val: T) -> Self {
                <$mutex>::new(val)
            }
            #[inline]
            fn lock_raw(&self) -> Self::Guard<'_> {
                $lock_fn(self)
            }
            #[inline]
            fn try_lock_raw(&self) -> Option<Self::Guard<'_>> {
                unwrap_try(self.try_lock())
            }
            #[inline]
            fn get_mut_raw(&mut self) -> &mut T {
                unwrap_poison(self.get_mut())
            }
            #[inline]
            fn into_inner_raw(self) -> T {
                unwrap_poison(self.into_inner())
            }
        }
    };
}

impl_raw_mutex!(Mutex<T>, MutexGuard<'a, T>, crate::sync::lock);
#[cfg(loom)]
impl_raw_mutex!(
    crate::sync::EngineMutex<T>,
    crate::sync::EngineMutexGuard<'a, T>,
    crate::sync::engine_lock
);

/// Generic mutex whose compile-time lock rank `RANK` is enforced on every acquisition (`ADR-0019`).
#[derive(Debug, Default)]
pub struct RankedMutexInner<M, const RANK: u8> {
    inner: M,
}

impl<M: RawMutex, const RANK: u8> RankedMutexInner<M, RANK> {
    /// Creates a new ranked mutex protecting `val` at compile-time rank `RANK`.
    #[inline]
    pub fn new(val: M::Target) -> Self {
        Self {
            inner: M::new_raw(val),
        }
    }

    /// Acquires the mutex after asserting rank order (`RANK`), ignoring poisoning.
    #[inline]
    pub fn lock(&self) -> RankedGuard<M::Guard<'_>, RANK> {
        guard_blocking(None, || self.inner.lock_raw())
    }

    /// Attempts to acquire the mutex without blocking, enforcing rank order (`RANK`) once acquired.
    #[inline]
    pub fn try_lock(&self) -> Option<RankedGuard<M::Guard<'_>, RANK>> {
        guard_try(None, self.inner.try_lock_raw())
    }

    /// Returns a mutable reference to the inner value when the caller has exclusive access.
    #[inline]
    pub fn get_mut(&mut self) -> &mut M::Target {
        self.inner.get_mut_raw()
    }

    /// Consumes this mutex, returning the inner value.
    #[inline]
    pub fn into_inner(self) -> M::Target {
        self.inner.into_inner_raw()
    }
}

/// `Mutex<T>` whose lock rank `RANK` is enforced by the type system on every acquisition.
pub type RankedMutex<T, const RANK: u8> = RankedMutexInner<Mutex<T>, RANK>;

/// `EngineMutex<T>` whose lock rank `RANK` is enforced by the type system on every acquisition.
pub type RankedEngineMutex<T, const RANK: u8> = RankedMutexInner<crate::sync::EngineMutex<T>, RANK>;

/// Multi-instance mutex at rank `RANK` whose equal-rank nesting is permitted strictly in ascending
/// `key` order (`ADR-0019`).
#[derive(Debug)]
pub struct KeyedRankedMutexInner<M, const RANK: u8> {
    inner: M,
    #[cfg(any(debug_assertions, shuttle, loom))]
    key: u64,
}

impl<M: RawMutex, const RANK: u8> KeyedRankedMutexInner<M, RANK> {
    /// Creates a new keyed ranked mutex at rank `RANK` with ascending ordering key `key`.
    #[inline]
    pub fn new(key: u64, val: M::Target) -> Self {
        #[cfg(not(any(debug_assertions, shuttle, loom)))]
        let _ = key;
        Self {
            inner: M::new_raw(val),
            #[cfg(any(debug_assertions, shuttle, loom))]
            key,
        }
    }

    #[inline]
    fn key_opt(&self) -> Option<u64> {
        #[cfg(any(debug_assertions, shuttle, loom))]
        {
            Some(self.key)
        }
        #[cfg(not(any(debug_assertions, shuttle, loom)))]
        {
            Some(0)
        }
    }

    /// Acquires the mutex after asserting rank order and strictly ascending key order.
    #[inline]
    pub fn lock(&self) -> RankedGuard<M::Guard<'_>, RANK> {
        guard_blocking(self.key_opt(), || self.inner.lock_raw())
    }

    /// Attempts to acquire the mutex without blocking, enforcing rank and ascending key order once
    /// acquired.
    #[inline]
    pub fn try_lock(&self) -> Option<RankedGuard<M::Guard<'_>, RANK>> {
        guard_try(self.key_opt(), self.inner.try_lock_raw())
    }
}

/// Multi-instance `Mutex<T>` at rank `RANK` ordered strictly by ascending `key` (`ADR-0019`).
pub type KeyedRankedMutex<T, const RANK: u8> = KeyedRankedMutexInner<Mutex<T>, RANK>;

/// Multi-instance `EngineMutex<T>` at rank `RANK` ordered strictly by ascending `key` (`ADR-0019`).
pub type KeyedRankedEngineMutex<T, const RANK: u8> =
    KeyedRankedMutexInner<crate::sync::EngineMutex<T>, RANK>;

/// `RwLock<T>` whose lock rank `RANK` is enforced by the type system on every read/write lock.
#[derive(Debug, Default)]
pub struct RankedRwLock<T, const RANK: u8> {
    inner: RwLock<T>,
}

impl<T, const RANK: u8> RankedRwLock<T, RANK> {
    /// Creates a new ranked read-write lock protecting `val` at compile-time rank `RANK`.
    #[inline]
    pub fn new(val: T) -> Self {
        Self {
            inner: RwLock::new(val),
        }
    }

    /// Acquires a shared read lock after asserting rank order (`RANK`), ignoring poisoning.
    #[inline]
    pub fn read(&self) -> RankedRwLockReadGuard<'_, T, RANK> {
        guard_blocking(None, || read(&self.inner))
    }

    /// Attempts to acquire a shared read lock without blocking, enforcing rank order (`RANK`) once
    /// acquired.
    #[inline]
    pub fn try_read(&self) -> Option<RankedRwLockReadGuard<'_, T, RANK>> {
        guard_try(None, unwrap_try(self.inner.try_read()))
    }

    /// Acquires an exclusive write lock after asserting rank order (`RANK`), ignoring poisoning.
    #[inline]
    pub fn write(&self) -> RankedRwLockWriteGuard<'_, T, RANK> {
        guard_blocking(None, || write(&self.inner))
    }

    /// Attempts to acquire an exclusive write lock without blocking, enforcing rank order (`RANK`)
    /// once acquired.
    #[inline]
    pub fn try_write(&self) -> Option<RankedRwLockWriteGuard<'_, T, RANK>> {
        guard_try(None, unwrap_try(self.inner.try_write()))
    }

    /// Returns a mutable reference to the inner value when the caller has exclusive access.
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        unwrap_poison(self.inner.get_mut())
    }

    /// Consumes this lock, returning the inner value.
    #[inline]
    pub fn into_inner(self) -> T {
        unwrap_poison(self.inner.into_inner())
    }
}

/// Number of histogram buckets: bucket 0 counts holds under 1 µs, bucket `i > 0` holds in
/// `[2^(i-1), 2^i)` µs, the last bucket everything longer.
pub const BUCKETS: usize = 32;

/// The engine's lock classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockClass {
    /// The commit mutex (the commit section).
    Commit,
    /// The catalog root cell: one `Arc` clone or swap, no work; no storage lock is taken under
    /// it.
    Catalog,
    /// An authority's internal lock.
    Authority,
    /// An index's state lock (the index map is not timed).
    Index,
    /// The snapshot registry.
    Registry,
    /// A commit-stream subscription queue.
    Subscription,
    /// An LSM authority's root publication: its `install` mutex and root cell (work: runs or
    /// frozen memtables copied per install).
    Lsm,
    /// The durability leader's state: the sync point and the in-progress flag (ADR-0023
    /// decision 8). A leaf, O(1) holds: nothing is locked under it and no thread waits for
    /// another while holding it (the condition variable releases it).
    Durability,
}

impl LockClass {
    /// Every class, in declaration order.
    pub const ALL: [LockClass; 8] = [
        LockClass::Commit,
        LockClass::Catalog,
        LockClass::Authority,
        LockClass::Index,
        LockClass::Registry,
        LockClass::Subscription,
        LockClass::Lsm,
        LockClass::Durability,
    ];
}

/// Counter sets per class; a thread records into stripe `thread index % STRIPES`.
const STRIPES: usize = 8;

/// This thread's stripe, assigned round-robin at first use.
fn stripe() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static STRIPE: usize = NEXT.fetch_add(1, Relaxed) % STRIPES;
    }
    STRIPE.with(|s| *s)
}

/// The histogram bucket of a hold (or wait) time.
pub fn bucket(d: Duration) -> usize {
    let micros = u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
    let b = 64 - micros.leading_zeros() as usize;
    b.min(BUCKETS - 1)
}

/// A log2 histogram of durations (bucket `i > 0` counts `[2^(i-1), 2^i)` µs, as the lock
/// statistics).
#[derive(Debug, Default)]
pub struct WaitHistogram {
    buckets: [AtomicU64; BUCKETS],
}

impl WaitHistogram {
    /// Records one duration (the engine's side; `#[doc(hidden)]`, and named apart from any
    /// common method so that the dependency lint can forbid it to the crates above, ADR-0041
    /// decision 7).
    #[doc(hidden)]
    pub fn record_wait(&self, d: Duration) {
        self.buckets[bucket(d)].fetch_add(1, Relaxed);
    }

    /// The counts per bucket.
    pub fn counts(&self) -> [u64; BUCKETS] {
        std::array::from_fn(|i| self.buckets[i].load(Relaxed))
    }
}

/// Counters of one class and stripe, on their own cache lines. `repr(C)` keeps the totals,
/// the maxima and the short-hold buckets in the first line, so a typical record touches one
/// line (the engine's working set evicts these lines between holds).
#[derive(Debug)]
#[repr(C, align(128))]
struct ClassStats {
    hold_total_ns: AtomicU64,
    hold_max_ns: AtomicU64,
    max_work: AtomicU64,
    wait_total_ns: AtomicU64,
    wait_max_ns: AtomicU64,
    histogram: [AtomicU64; BUCKETS],
}

impl Default for ClassStats {
    fn default() -> Self {
        Self {
            hold_total_ns: AtomicU64::new(0),
            hold_max_ns: AtomicU64::new(0),
            max_work: AtomicU64::new(0),
            wait_total_ns: AtomicU64::new(0),
            wait_max_ns: AtomicU64::new(0),
            histogram: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Raises `max` to `v` (a plain load when it is not larger).
fn raise(max: &AtomicU64, v: u64) {
    if v > max.load(Relaxed) {
        max.fetch_max(v, Relaxed);
    }
}

impl ClassStats {
    /// Records one hold. Maxima are read first and written only when exceeded, and a zero
    /// wait writes nothing, so a typical hold costs two uncontended additions.
    fn record(&self, wait: Duration, hold: Duration, work: u64) {
        let hold_ns = nanos(hold);
        self.histogram[bucket(hold)].fetch_add(1, Relaxed);
        self.hold_total_ns.fetch_add(hold_ns, Relaxed);
        raise(&self.hold_max_ns, hold_ns);
        if !wait.is_zero() {
            let wait_ns = nanos(wait);
            self.wait_total_ns.fetch_add(wait_ns, Relaxed);
            raise(&self.wait_max_ns, wait_ns);
        }
        raise(&self.max_work, work);
    }

    /// Adds this stripe's counters to `out`.
    fn add_to(&self, out: &mut LockStatsSnapshot) {
        out.hold_total += Duration::from_nanos(self.hold_total_ns.load(Relaxed));
        out.hold_max = out
            .hold_max
            .max(Duration::from_nanos(self.hold_max_ns.load(Relaxed)));
        for (h, c) in out.histogram.iter_mut().zip(&self.histogram) {
            let n = c.load(Relaxed);
            *h += n;
            out.count += n;
        }
        out.wait_total += Duration::from_nanos(self.wait_total_ns.load(Relaxed));
        out.wait_max = out
            .wait_max
            .max(Duration::from_nanos(self.wait_max_ns.load(Relaxed)));
        out.max_work = out.max_work.max(self.max_work.load(Relaxed));
    }

    #[cfg(all(test, not(loom)))]
    fn snapshot(&self) -> LockStatsSnapshot {
        let mut out = LockStatsSnapshot::default();
        self.add_to(&mut out);
        out
    }
}

/// A copy of one class's counters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockStatsSnapshot {
    /// Number of holds.
    pub count: u64,
    /// Sum of hold times.
    pub hold_total: Duration,
    /// Longest hold.
    pub hold_max: Duration,
    /// Hold-time histogram (see [`BUCKETS`]).
    pub histogram: [u64; BUCKETS],
    /// Sum of wait times (from asking for the lock to holding it).
    pub wait_total: Duration,
    /// Longest wait.
    pub wait_max: Duration,
    /// Most work items (rows) reported under one hold (ADR-0019).
    pub max_work: u64,
}

impl LockStatsSnapshot {
    /// The upper bound of the histogram bucket holding quantile `q` (0..=1) of the hold
    /// times; zero without holds.
    pub fn hold_quantile(&self, q: f64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let rank = ((self.count as f64 * q.clamp(0.0, 1.0)).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, n) in self.histogram.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Duration::from_micros(1u64 << i).min(self.hold_max);
            }
        }
        self.hold_max
    }

    /// Mean hold time.
    pub fn hold_mean(&self) -> Duration {
        self.hold_total
            .checked_div(u32::try_from(self.count).unwrap_or(u32::MAX))
            .unwrap_or_default()
    }
}

/// Per-engine lock statistics, one counter set per [`LockClass`].
#[derive(Debug)]
pub struct LockStats {
    enabled: bool,
    /// Per class, one counter set per thread stripe: `class * STRIPES + stripe` (built on
    /// the heap; loom's coroutine stacks are small).
    classes: Box<[ClassStats]>,
}

impl Default for LockStats {
    /// Disabled statistics (records nothing).
    fn default() -> Self {
        Self::new(false)
    }
}

impl LockStats {
    /// A table that records when `enabled` (and never under `--cfg loom`).
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: enabled && !cfg!(loom) && !cfg!(shuttle),
            classes: (0..LockClass::ALL.len() * STRIPES)
                .map(|_| ClassStats::default())
                .collect(),
        }
    }

    /// Whether holds are recorded (`EngineConfig::lock_stats`, never under loom); the other
    /// measurement-only timings of the engine follow it.
    #[inline]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Resets the maxima (longest hold, longest wait, most work) of every class, so a
    /// measurement window reports its own maxima.
    pub fn reset_maxima(&self) {
        for c in &self.classes {
            c.hold_max_ns.store(0, Relaxed);
            c.wait_max_ns.store(0, Relaxed);
            c.max_work.store(0, Relaxed);
        }
    }

    /// The counters of every class.
    pub fn snapshot(&self) -> Vec<(LockClass, LockStatsSnapshot)> {
        LockClass::ALL
            .iter()
            .map(|c| {
                let mut out = LockStatsSnapshot::default();
                let first = *c as usize * STRIPES;
                for stripe in &self.classes[first..first + STRIPES] {
                    stripe.add_to(&mut out);
                }
                (*c, out)
            })
            .collect()
    }

    /// Acquires a lock through `try_acquire` (no wait) or else `acquire` (timing the wait),
    /// recording as `class` when enabled.
    fn acquire<'a, G>(
        &'a self,
        class: LockClass,
        try_acquire: impl FnOnce() -> Option<G>,
        acquire: impl FnOnce() -> G,
    ) -> Timed<'a, G> {
        self.acquire_ranked(class, class.rank(), try_acquire, acquire)
    }

    /// [`LockStats::acquire`] with an explicit rank (a lock timed as `class` but ranked apart,
    /// such as the LSM root cells).
    #[allow(clippy::disallowed_methods)] // clock seam (ADR-0017): measurement only
    fn acquire_ranked<'a, G>(
        &'a self,
        class: LockClass,
        rank: u8,
        try_acquire: impl FnOnce() -> Option<G>,
        acquire: impl FnOnce() -> G,
    ) -> Timed<'a, G> {
        let rank = ranked(rank);
        if !self.enabled {
            return Timed {
                guard: Some(acquire()),
                stats: None,
                work: 0,
                _rank: Some(rank),
            };
        }
        // No clock read inside the hold: an uncontended acquisition reuses the time taken
        // before trying as its acquisition time.
        let start = std::time::Instant::now();
        let (guard, wait, acquired) = match try_acquire() {
            Some(guard) => (guard, Duration::ZERO, start),
            None => {
                let guard = acquire();
                let acquired = std::time::Instant::now();
                (guard, acquired - start, acquired)
            }
        };
        Timed {
            guard: Some(guard),
            stats: Some((
                &self.classes[class as usize * STRIPES + stripe()],
                wait,
                acquired,
            )),
            work: 0,
            _rank: Some(rank),
        }
    }

    /// Read-locks `l` (ignoring poisoning, like [`crate::sync::read`]), timed as `class`.
    #[doc(hidden)]
    pub fn read<'a, T>(
        &'a self,
        l: &'a RwLock<T>,
        class: LockClass,
    ) -> Timed<'a, RwLockReadGuard<'a, T>> {
        self.acquire(class, || l.try_read().ok(), || read(l))
    }

    /// Write-locks `l` (ignoring poisoning), timed as `class`.
    #[doc(hidden)]
    pub fn write<'a, T>(
        &'a self,
        l: &'a RwLock<T>,
        class: LockClass,
    ) -> Timed<'a, RwLockWriteGuard<'a, T>> {
        self.acquire(class, || l.try_write().ok(), || write(l))
    }

    /// Locks `m` (ignoring poisoning), timed as `class`.
    #[doc(hidden)]
    pub fn lock<'a, T>(
        &'a self,
        m: &'a Mutex<T>,
        class: LockClass,
    ) -> Timed<'a, MutexGuard<'a, T>> {
        self.acquire(class, || m.try_lock().ok(), || lock(m))
    }

    /// [`LockStats::lock`] ranked as `rank` instead of the class's rank.
    #[doc(hidden)]
    pub fn lock_ranked<'a, T>(
        &'a self,
        m: &'a Mutex<T>,
        class: LockClass,
        rank: u8,
    ) -> Timed<'a, MutexGuard<'a, T>> {
        self.acquire_ranked(class, rank, || m.try_lock().ok(), || lock(m))
    }

    /// Locks a std (or shuttle under `--cfg shuttle`) mutex that reports poisoning (the commit
    /// mutex), timed as `class`; `None` if it is poisoned.
    #[doc(hidden)]
    pub fn lock_std<'a, T>(
        &'a self,
        m: &'a crate::sync::EngineMutex<T>,
        class: LockClass,
    ) -> Option<Timed<'a, crate::sync::EngineMutexGuard<'a, T>>> {
        if m.is_poisoned() {
            return None;
        }
        let mut timed = self.acquire(class, || m.try_lock().ok().map(Ok), || m.lock());
        match timed.guard.take() {
            Some(Ok(guard)) => Some(Timed {
                guard: Some(guard),
                stats: timed.stats.take(),
                work: 0,
                _rank: timed._rank.take(),
            }),
            _ => {
                // Poisoned while waiting: no hold to record.
                timed.stats = None;
                None
            }
        }
    }
}

/// A lock guard that records its wait and hold time when dropped; the lock is released before
/// the clock is read and the counters are written.
#[derive(Debug)]
pub struct Timed<'a, G> {
    /// Always `Some` until dropped.
    guard: Option<G>,
    /// The class counters, the wait and the acquisition time; `None` when not recording.
    stats: Option<(&'a ClassStats, Duration, std::time::Instant)>,
    work: u64,
    /// This hold's rank on the thread's stack; dropped after `guard` (field order).
    _rank: Option<RankGuard>,
}

impl<G> Timed<'_, G> {
    /// Reports `n` work items done under this hold (ADR-0019); nothing inside the commit
    /// section.
    pub fn work(&mut self, n: usize) {
        if self.stats.is_none() || !reports_work() {
            return;
        }
        self.work = self
            .work
            .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
    }
}

impl<'a, T> Timed<'a, MutexGuard<'a, T>> {
    /// Waits on `condvar`, which releases the mutex: the hold so far is recorded (its work
    /// included), and the re-acquisition starts a new hold whose wait is the time waited. The
    /// rank stays on this thread's stack (nothing else is taken while waiting).
    #[allow(clippy::disallowed_methods)] // clock seam (ADR-0017): measurement only
    pub fn wait(mut self, condvar: &Condvar) -> Self {
        if let Some(ref r) = self._rank {
            r.assert_condvar_wait_safe();
        }
        let guard = self.guard.take().expect("held until dropped");
        let stats = self.stats.take();
        let rank = self._rank.take();
        let held = stats.map(|(class, wait, acquired)| (class, wait, acquired.elapsed()));
        let asked = held.map(|_| std::time::Instant::now());
        let guard = condvar
            .wait(guard)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((class, wait, hold)) = held {
            class.record(wait, hold, self.work);
        }
        let stats = held.zip(asked).map(|((class, _, _), asked)| {
            let acquired = std::time::Instant::now();
            (class, acquired - asked, acquired)
        });
        Timed {
            guard: Some(guard),
            stats,
            work: 0,
            _rank: rank,
        }
    }
}

impl<G> std::ops::Deref for Timed<'_, G> {
    type Target = G;
    fn deref(&self) -> &G {
        self.guard.as_ref().expect("held until dropped")
    }
}

impl<G> std::ops::DerefMut for Timed<'_, G> {
    fn deref_mut(&mut self) -> &mut G {
        self.guard.as_mut().expect("held until dropped")
    }
}

impl<G> Drop for Timed<'_, G> {
    fn drop(&mut self) {
        if let Some((stats, wait, acquired)) = self.stats.take() {
            drop(self.guard.take()); // release first: no clock read inside the hold
            let hold = acquired.elapsed();
            stats.record(wait, hold, self.work);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_log2_microseconds() {
        assert_eq!(bucket(Duration::from_nanos(999)), 0);
        assert_eq!(bucket(Duration::from_micros(1)), 1);
        assert_eq!(bucket(Duration::from_micros(3)), 2);
        assert_eq!(bucket(Duration::from_micros(4)), 3);
        assert_eq!(bucket(Duration::from_millis(1)), 10);
        assert_eq!(bucket(Duration::from_secs(1 << 40)), BUCKETS - 1);
    }

    #[test]
    fn records_count_max_histogram_and_work() {
        let s = ClassStats::default();
        s.record(Duration::from_micros(5), Duration::from_micros(3), 10);
        s.record(Duration::ZERO, Duration::from_micros(700), 2);
        s.record(Duration::ZERO, Duration::from_nanos(10), 0);
        let snap = s.snapshot();
        assert_eq!(snap.count, 3);
        assert_eq!(snap.hold_max, Duration::from_micros(700));
        assert_eq!(snap.wait_max, Duration::from_micros(5));
        assert_eq!(snap.max_work, 10);
        assert_eq!(snap.histogram[0], 1);
        assert_eq!(snap.histogram[2], 1);
        assert_eq!(snap.histogram[10], 1);
        assert_eq!(snap.histogram.iter().sum::<u64>(), 3);
        assert_eq!(snap.hold_quantile(0.3), Duration::from_micros(1));
        assert_eq!(snap.hold_quantile(0.5), Duration::from_micros(4));
        assert_eq!(snap.hold_quantile(1.0), Duration::from_micros(700));
    }

    #[test]
    fn helpers_record_holds_and_work_only_when_enabled() {
        let l = RwLock::new(1);
        let on = LockStats::new(true);
        {
            let mut g = on.write(&l, LockClass::Index);
            **g = 2;
            g.work(7);
        }
        assert_eq!(**on.read(&l, LockClass::Catalog), 2);
        let snap: std::collections::BTreeMap<_, _> = on.snapshot().into_iter().collect();
        assert_eq!(snap[&LockClass::Index].count, 1);
        assert_eq!(snap[&LockClass::Index].max_work, 7);
        assert_eq!(snap[&LockClass::Catalog].count, 1);
        assert_eq!(snap[&LockClass::Commit].count, 0);
        let off = LockStats::new(false);
        drop(off.read(&l, LockClass::Catalog));
        assert!(off.snapshot().iter().all(|(_, s)| s.count == 0));
    }

    /// Entering the commit section forgets a rollover state armed before it (the reset in
    /// `enter`, pinned on its own: the guard's drop cannot mask it here).
    #[test]
    fn entering_the_commit_section_resets_the_rollover_state() {
        set_rollover(Rollover::Armed);
        assert_eq!(rollover(), Rollover::Armed);
        let guard = enter_commit_section();
        assert_eq!(rollover(), Rollover::Idle);
        drop(guard);
    }

    /// Dropping the section guard forgets a rollover state armed inside the section (the reset
    /// in `SectionGuard::drop`, pinned on its own: read before any later `enter`).
    #[test]
    fn leaving_the_commit_section_resets_the_rollover_state() {
        let guard = enter_commit_section();
        set_rollover(Rollover::Armed);
        assert_eq!(rollover(), Rollover::Armed);
        drop(guard);
        assert_eq!(rollover(), Rollover::Idle);
        set_rollover(Rollover::Idle);
    }
    /// Review of 29c items 4-5, finding 9: the section flag follows its guards. Outside, then
    /// inside; the cross-check nested in the section is not "inside" (authority reads are
    /// allowed there); each guard restores the state it found.
    #[test]
    fn section_guards_set_and_restore_the_flag() {
        assert!(!in_commit_section());
        let section = enter_commit_section();
        assert!(in_commit_section());
        let check = enter_cross_check();
        assert!(!in_commit_section(), "the cross-check is not the section");
        drop(check);
        assert!(in_commit_section(), "the section's state restored");
        drop(section);
        assert!(!in_commit_section());
        let check = enter_cross_check();
        assert!(!in_commit_section());
        drop(check);
        assert!(!in_commit_section());
    }

    /// Review of 29c items 4-5, finding 10: a hold reports its work outside the commit section
    /// only; inside it and inside the cross-check, `work` records nothing (ADR-0019: the
    /// section's holds are bounded by the commit, not by work items).
    #[test]
    fn holds_report_work_only_outside_the_section() {
        let m = Mutex::new(());
        let stats = LockStats::new(true);
        let max_work = |class| {
            let snap: std::collections::BTreeMap<_, _> = stats.snapshot().into_iter().collect();
            snap[&class].max_work
        };
        stats.lock(&m, LockClass::Index).work(5);
        assert_eq!(max_work(LockClass::Index), 5);
        let section = enter_commit_section();
        stats.lock(&m, LockClass::Catalog).work(5);
        let check = enter_cross_check();
        stats.lock(&m, LockClass::Registry).work(5);
        drop(check);
        drop(section);
        assert_eq!(max_work(LockClass::Catalog), 0, "inside the section");
        assert_eq!(max_work(LockClass::Registry), 0, "inside the cross-check");
    }

    /// Debug builds: ranks rise; equal ranks are allowed only at `GATE` and `AUTHORITY`;
    /// a dropped guard frees its rank.
    #[cfg(debug_assertions)]
    #[test]
    fn ranks_rise_and_equal_ranks_are_allowed_where_listed() {
        for r in [rank::GATE, rank::AUTHORITY] {
            let a = ranked(r);
            let b = ranked(r);
            drop((b, a));
        }
        let gc = ranked(rank::GC);
        let commit = ranked(rank::COMMIT);
        drop(commit);
        let commit = ranked(rank::COMMIT);
        assert_not_held(&[rank::MANIFEST], "a check of another rank");
        drop((commit, gc));
        let manifest = ranked(rank::MANIFEST);
        drop(manifest);
        assert_not_held(&[rank::MANIFEST], "after the guard dropped");
    }

    /// Equal-rank `rank::LEAF` nesting is rejected (`ADR-0019`).
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lock of rank 19 taken while holding rank 19")]
    fn equal_rank_leaf_nesting_panics() {
        let _a = ranked(rank::LEAF);
        let _b = ranked(rank::LEAF);
    }

    /// Typed ranked locks enforce strictly rising ranks and ascending instance keys.
    #[cfg(debug_assertions)]
    #[test]
    fn typed_ranked_and_keyed_locks_enforce_order() {
        let m_gc: RankedEngineMutex<u32, { rank::GC }> = RankedEngineMutex::new(1);
        let rw_pub: RankedRwLock<u32, { rank::SEG_PUBLISHED }> = RankedRwLock::new(2);
        let k1: KeyedRankedMutex<u32, { rank::TABLE_LOCK_SHARD }> = KeyedRankedMutex::new(1, 10);
        let k2: KeyedRankedMutex<u32, { rank::TABLE_LOCK_SHARD }> = KeyedRankedMutex::new(2, 20);
        let wg: RankedMutex<u32, { rank::WAIT_GRAPH }> = RankedMutex::new(30);

        let g_gc = m_gc.lock();
        let g_pub = rw_pub.read();
        let g_k1 = k1.lock();
        let g_k2 = k2.lock();
        let g_wg = wg.lock();
        assert_eq!(*g_gc + *g_pub + *g_k1 + *g_k2 + *g_wg, 63);
        drop((g_wg, g_k2, g_k1, g_pub, g_gc));

        // Dropping releases all ranks so acquiring `k2` alone afterwards succeeds.
        let _again = k2.lock();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "taken out of order")]
    fn keyed_ranked_lock_descending_key_panics() {
        let k1: KeyedRankedEngineMutex<(), { rank::SEG_IO }> = KeyedRankedEngineMutex::new(1, ());
        let k2: KeyedRankedEngineMutex<(), { rank::SEG_IO }> = KeyedRankedEngineMutex::new(2, ());
        let _g2 = k2.lock();
        let _g1 = k1.lock();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "taken out of order")]
    fn keyed_ranked_lock_equal_key_panics() {
        let k1a: KeyedRankedMutex<(), { rank::ROW_LOCK_SHARD }> = KeyedRankedMutex::new(5, ());
        let k1b: KeyedRankedMutex<(), { rank::ROW_LOCK_SHARD }> = KeyedRankedMutex::new(5, ());
        let _ga = k1a.lock();
        let _gb = k1b.lock();
    }

    /// A lower rank after a higher one panics (debug builds).
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lock of rank 2 taken while holding rank 5")]
    fn a_lower_rank_after_a_higher_one_panics() {
        let _commit = ranked(rank::COMMIT);
        let _gc = ranked(rank::GC);
    }

    /// An equal rank other than the gate and the authority panics (debug builds).
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lock of rank 5 taken while holding rank 5")]
    fn an_equal_rank_elsewhere_panics() {
        let _a = ranked(rank::COMMIT);
        let _b = ranked(rank::COMMIT);
    }

    /// `assert_not_held` panics while a listed rank is held (debug builds).
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "engine bug: the manifest while holding ranks [5]")]
    fn assert_not_held_panics_for_a_held_rank() {
        let _commit = ranked(rank::COMMIT);
        assert_not_held(&[rank::COMMIT, rank::AUTHORITY], "the manifest");
    }

    /// `assert_held` succeeds when the named rank is anywhere on the thread's held stack.
    #[test]
    fn assert_held_succeeds_while_rank_is_held() {
        let _maint = ranked(rank::MAINTENANCE);
        let _commit = ranked(rank::COMMIT);
        assert_held(rank::MAINTENANCE, "maintenance work");
        assert_held(rank::COMMIT, "commit work");
    }

    /// `assert_held` panics when the required rank is not held (debug builds).
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "engine bug: checkpoint_holding_run without holding rank 1")]
    fn assert_held_panics_when_rank_is_missing() {
        let _maint = ranked(rank::MAINTENANCE);
        assert_held(rank::CHECKPOINT_RUN, "checkpoint_holding_run");
    }

    /// `try_lock` on an already-held lock returns `None` without triggering a rank violation.
    #[test]
    fn try_lock_on_already_held_returns_none() {
        let run: RankedEngineMutex<(), { rank::CHECKPOINT_RUN }> = RankedEngineMutex::new(());
        let _held = run.lock();
        assert!(run.try_lock().is_none());
    }

    /// `try_lock` that actually acquires a lower-rank lock while holding a higher rank panics.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lock of rank 1 taken while holding rank 8")]
    fn try_lock_out_of_order_panics() {
        let manifest: RankedEngineMutex<(), { rank::MANIFEST }> = RankedEngineMutex::new(());
        let run: RankedEngineMutex<(), { rank::CHECKPOINT_RUN }> = RankedEngineMutex::new(());
        let _m = manifest.lock();
        let _r = run.try_lock();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "condvar wait on lock of rank 5")]
    fn ranked_guard_wait_timeout_while_holding_higher_rank_panics() {
        let commit: RankedEngineMutex<(), { rank::COMMIT }> = RankedEngineMutex::new(());
        let leaf: RankedEngineMutex<(), { rank::LEAF }> = RankedEngineMutex::new(());
        let cv = crate::sync::EngineCondvar::new();
        let g_commit = commit.lock();
        let _g_leaf = leaf.lock();
        let _ = g_commit.wait_timeout(&cv, Duration::from_millis(1));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "condvar wait on lock of rank 16")]
    fn keyed_ranked_guard_wait_while_holding_higher_key_panics() {
        let s1: KeyedRankedEngineMutex<(), { rank::ROW_LOCK_SHARD }> =
            KeyedRankedEngineMutex::new(1, ());
        let s2: KeyedRankedEngineMutex<(), { rank::ROW_LOCK_SHARD }> =
            KeyedRankedEngineMutex::new(2, ());
        let cv = crate::sync::EngineCondvar::new();
        let g1 = s1.lock();
        let _g2 = s2.lock();
        let _ = g1.wait_timeout(&cv, Duration::from_millis(1));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "condvar wait on lock of rank 5")]
    fn timed_wait_while_holding_higher_rank_panics() {
        let m = Mutex::new(());
        let cv = Condvar::new();
        let stats = LockStats::default();
        let g_commit = stats.lock(&m, LockClass::Commit);
        let _leaf = ranked(rank::LEAF);
        let _ = g_commit.wait(&cv);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "condvar wait on lock of rank 9")]
    fn duplicate_unkeyed_authority_condvar_wait_panics() {
        let a1: RankedEngineMutex<(), { rank::AUTHORITY }> = RankedEngineMutex::new(());
        let a2: RankedEngineMutex<(), { rank::AUTHORITY }> = RankedEngineMutex::new(());
        let cv = crate::sync::EngineCondvar::new();
        let g1 = a1.lock();
        let _g2 = a2.lock();
        let _ = g1.wait_timeout(&cv, Duration::from_millis(1));
    }

    #[test]
    fn ranked_guard_wait_timeout_while_holding_only_lower_rank_succeeds() {
        let commit: RankedEngineMutex<(), { rank::COMMIT }> = RankedEngineMutex::new(());
        let leaf: RankedEngineMutex<(), { rank::LEAF }> = RankedEngineMutex::new(());
        let cv = crate::sync::EngineCondvar::new();
        let _g_commit = commit.lock();
        let g_leaf = leaf.lock();
        let (_g_leaf, res) = g_leaf.wait_timeout(&cv, Duration::from_millis(1));
        assert!(res.timed_out());
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    #[test]
    fn loom_rank_order_and_rollover_reset_across_iterations() {
        crate::sync::check_model("rank_order_and_rollover_reset", 2, || {
            // Every iteration starts with clean ROLLOVER and empty HELD stack.
            assert_eq!(rollover(), Rollover::Idle);
            assert_not_held(&[rank::COMMIT, rank::LEAF], "fresh loom iteration");

            let m_commit = loom::sync::Arc::new(RankedMutex::<u32, { rank::COMMIT }>::new(0));
            let m_leaf = loom::sync::Arc::new(RankedMutex::<u32, { rank::LEAF }>::new(0));

            let mc = loom::sync::Arc::clone(&m_commit);
            let ml = loom::sync::Arc::clone(&m_leaf);
            let t1 = loom::thread::spawn(move || {
                let _sec = enter_commit_section();
                set_rollover(Rollover::Armed);
                assert_eq!(rollover(), Rollover::Armed);
                let mut gc = mc.lock();
                let mut gl = ml.lock();
                assert_held(rank::COMMIT, "loom worker");
                *gc += 1;
                *gl += 1;
            });

            {
                let _sec = enter_commit_section();
                assert_eq!(rollover(), Rollover::Idle);
                let mut gc = m_commit.lock();
                let mut gl = m_leaf.lock();
                *gc += 1;
                *gl += 1;
            }
            assert_eq!(rollover(), Rollover::Idle);

            t1.join().expect("worker");
            assert_eq!(*m_commit.lock(), 2);
            assert_eq!(*m_leaf.lock(), 2);
        });
    }

    #[test]
    #[should_panic(expected = "lock of rank 2 taken while holding rank 5")]
    fn loom_rank_inversion_panics() {
        loom::model(|| {
            let _commit = ranked(rank::COMMIT);
            let _gc = ranked(rank::GC);
        });
    }
}

#[cfg(all(test, shuttle, not(loom)))]
mod shuttle_tests {
    use super::*;

    #[test]
    fn shuttle_rank_and_rollover_isolation() {
        crate::sync::check_pct("rank_and_rollover_isolation", 3, 32, || {
            assert_eq!(rollover(), Rollover::Idle);
            let m_commit = shuttle::sync::Arc::new(RankedMutex::<u32, { rank::COMMIT }>::new(0));
            let m_leaf = shuttle::sync::Arc::new(RankedMutex::<u32, { rank::LEAF }>::new(0));

            let mc = shuttle::sync::Arc::clone(&m_commit);
            let ml = shuttle::sync::Arc::clone(&m_leaf);
            let t1 = shuttle::thread::spawn(move || {
                let _sec = enter_commit_section();
                set_rollover(Rollover::Armed);
                let mut gc = mc.lock();
                let mut gl = ml.lock();
                assert_held(rank::COMMIT, "shuttle worker");
                *gc += 1;
                *gl += 1;
            });

            {
                let _sec = enter_commit_section();
                assert_eq!(rollover(), Rollover::Idle);
                let mut gc = m_commit.lock();
                let mut gl = m_leaf.lock();
                *gc += 1;
                *gl += 1;
            }
            assert_eq!(rollover(), Rollover::Idle);
            t1.join().expect("worker");
            assert_eq!(*m_commit.lock(), 2);
            assert_eq!(*m_leaf.lock(), 2);
        });
    }
}
