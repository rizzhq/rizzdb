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

#[cfg(not(all(shuttle, not(loom))))]
std::thread_local! {
    static ROLLOVER: std::cell::Cell<Rollover> = const { std::cell::Cell::new(Rollover::Idle) };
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
#[cfg(not(loom))]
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
        #[cfg(not(loom))]
        reset_rollover();
    }
}

#[inline]
fn enter(section: Section) -> SectionGuard {
    #[cfg(not(loom))]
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

/// Lock ranks: a thread takes locks in non-decreasing rank; equal ranks are allowed only at
/// [`rank::GATE`] (another engine's gate, reached from inside a step; one engine's gate is taken
/// once per thread, `crate::close`), [`rank::AUTHORITY`] (a debug cross-check may read one
/// authority while another's guard is alive) and [`rank::LEAF`].
/// Debug builds check the order with a thread-local stack of held ranks, pushed by the timed
/// helpers (and by `ranked` for the untimed mutexes) and popped when the guard drops.
pub mod rank {
    /// The storage gate's shared side (ADR-0039 decision 3): taken only at an outermost entry
    /// point, so with no engine lock held (`crate::close`).
    pub const GATE: u8 = 0;
    /// `EngineInner::checkpoint_run`.
    pub const CHECKPOINT_RUN: u8 = 1;
    /// The GC mutex.
    pub const GC: u8 = 2;
    /// A representation's maintenance mutex (and online index builds).
    pub const MAINTENANCE: u8 = 3;
    /// The bulk-load gate (`CommitPipeline::bulk_gate`, ADR-0051): shared by commit sections,
    /// exclusive while direct `bulk_load` installs its manifest edit and advances commit
    /// watermarks.
    pub const BULK_GATE: u8 = 4;
    /// The commit mutex.
    pub const COMMIT: u8 = 5;
    /// Storage-layer LSM flush and per-tree compaction serializers (`rizzdb-store`): never taken
    /// inside a commit section, and never acquires `MAINTENANCE`, `BULK_GATE`, or `COMMIT`.
    pub const STORAGE_MAINT: u8 = 6;
    /// The manifest mutex (`EngineInner::manifest`): never taken while a commit or authority
    /// lock is held.
    pub const MANIFEST: u8 = 7;
    /// An authority's lock (and its component cell).
    pub const AUTHORITY: u8 = 8;
    /// An LSM authority's `install` mutex (`LockClass::Lsm`).
    pub const LSM: u8 = 9;
    /// Root cells of the representations, and the LSM root cells (timed as `LockClass::Lsm`,
    /// ranked here because they are taken under `install`).
    pub const ROOT: u8 = 10;
    /// Leaves: registry, subscription queues, retire queue, representation map locks, the
    /// durability leader.
    pub const LEAF: u8 = 11;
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
    static HELD: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}
#[cfg(all(debug_assertions, shuttle, not(loom)))]
shuttle::thread_local! {
    static HELD: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A held rank on this thread's stack (debug builds; nothing in release builds and under
/// loom). Dropped after the lock it stands for is released.
#[derive(Debug)]
#[must_use]
pub struct RankGuard {
    #[cfg(all(debug_assertions, not(loom)))]
    rank: u8,
}

/// Records that this thread takes a lock of rank `r`; panics (debug builds) if that breaks
/// the rank order: a rank below the highest held one, or an equal one other than
/// [`rank::GATE`], [`rank::AUTHORITY`] and [`rank::LEAF`].
#[inline]
pub fn ranked(r: u8) -> RankGuard {
    #[cfg(all(debug_assertions, not(loom)))]
    {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(&top) = held.iter().max() {
                assert!(
                    r > top
                        || (r == top
                            && (r == rank::GATE || r == rank::AUTHORITY || r == rank::LEAF)),
                    "engine bug: lock of rank {r} taken while holding rank {top} (held: {held:?})"
                );
            }
            held.push(r);
        });
        RankGuard { rank: r }
    }
    #[cfg(not(all(debug_assertions, not(loom))))]
    {
        let _ = r;
        RankGuard {}
    }
}

/// Asserts (debug builds) that this thread holds no lock of a rank in `ranks` (the manifest
/// mutex is taken with no commit, store or authority lock held).
pub fn assert_not_held(ranks: &[u8], what: &str) {
    #[cfg(all(debug_assertions, not(loom)))]
    HELD.with(|held| {
        let held = held.borrow();
        assert!(
            !held.iter().any(|r| ranks.contains(r)),
            "engine bug: {what} while holding ranks {held:?}"
        );
    });
    #[cfg(not(all(debug_assertions, not(loom))))]
    let _ = (ranks, what);
}

/// Asserts (debug builds) that this thread currently holds a lock of `rank` (`ADR-0019`).
pub fn assert_held(rank: u8, what: &str) {
    #[cfg(all(debug_assertions, not(loom)))]
    HELD.with(|held| {
        let held = held.borrow();
        assert!(
            held.contains(&rank),
            "engine bug: {what} without holding rank {rank} (held: {held:?})"
        );
    });
    #[cfg(not(all(debug_assertions, not(loom))))]
    let _ = (rank, what);
}

impl Drop for RankGuard {
    #[inline]
    fn drop(&mut self) {
        #[cfg(all(debug_assertions, not(loom)))]
        {
            let r = self.rank;
            // `try_with`: a guard dropped during thread teardown records nothing.
            let _ = HELD.try_with(|held| {
                let mut held = held.borrow_mut();
                if let Some(i) = held.iter().rposition(|h| *h == r) {
                    held.remove(i);
                }
            });
        }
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

    /// Review of 29c items 4-5, finding 9 (debug builds): ranks rise; equal ranks are allowed
    /// at the gate, the authority and the leaves; a dropped guard frees its rank.
    #[cfg(debug_assertions)]
    #[test]
    fn ranks_rise_and_equal_ranks_are_allowed_where_listed() {
        for r in [rank::GATE, rank::AUTHORITY, rank::LEAF] {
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

    /// A lower rank after a higher one panics (debug builds).
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lock of rank 2 taken while holding rank 5")]
    fn a_lower_rank_after_a_higher_one_panics() {
        let _commit = ranked(rank::COMMIT);
        let _gc = ranked(rank::GC);
    }

    /// An equal rank other than the gate, the authority and the leaves panics (debug builds).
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
}
