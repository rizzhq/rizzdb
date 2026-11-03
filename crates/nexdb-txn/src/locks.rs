//! Lock instrumentation (ADR 0019, measurement only; Phase 8 spec, "Lock instrumentation").
//!
//! Every engine owns one [`LockStats`] table: per [`LockClass`] cache-padded sets of relaxed
//! atomic counters, one per thread stripe (so threads rarely share a counter cache line;
//! summed when read). The engine takes its locks through timed helpers that record the **wait**
//! time and, when the guard drops, the **hold** time and the work done under the hold
//! (`Timed::work`). `EngineConfig::lock_stats` (default off) switches recording on; under
//! `--cfg loom` the helpers record nothing.
//!
//! Only holds outside the commit section report work (ADR 0019 amendment 2): the commit
//! section's guard sets a thread-local flag in every build (`enter_commit_section`), and
//! `Timed::work` records nothing while it is set. The same flag lets authority reads assert
//! (debug builds) that the commit section never calls them (Phase 10 spec, "Key uniqueness
//! outside the commit section").

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use crate::sync::{
    Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, lock, read, write,
};

/// N of the lock-hold invariant (ADR 0019): at most this many work items per hold outside the
/// commit section. Every batch size defaults to it (`EngineConfig::work_batch`).
pub const WORK_BOUND: usize = 1_024;

/// Where this thread is with respect to the commit section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// Outside: holds report work.
    Outside,
    /// Inside the commit section: holds report no work; authority reads are engine bugs.
    Inside,
    /// Inside the commit section, running the Phase 8 debug cross-check: holds report no
    /// work, authority reads are allowed.
    CrossCheck,
}

#[cfg(not(loom))]
std::thread_local! {
    static SECTION: std::cell::Cell<Section> = const { std::cell::Cell::new(Section::Outside) };
}
#[cfg(loom)]
loom::thread_local! {
    static SECTION: std::cell::Cell<Section> = std::cell::Cell::new(Section::Outside);
}

/// Restores the thread's previous section state when dropped.
#[derive(Debug)]
#[must_use]
pub(crate) struct SectionGuard {
    previous: Section,
}

impl Drop for SectionGuard {
    fn drop(&mut self) {
        SECTION.with(|s| s.set(self.previous));
    }
}

fn enter(section: Section) -> SectionGuard {
    SectionGuard {
        previous: SECTION.with(|s| s.replace(section)),
    }
}

/// Marks this thread as inside the commit section until the guard drops (all builds).
pub(crate) fn enter_commit_section() -> SectionGuard {
    enter(Section::Inside)
}

/// Marks this thread as running the debug cross-check inside the commit section: authority
/// reads are allowed, holds still report no work.
pub(crate) fn enter_cross_check() -> SectionGuard {
    enter(Section::CrossCheck)
}

/// Whether this thread is inside the commit section (not in the cross-check). Authority read
/// methods `debug_assert!` that it is not.
pub(crate) fn in_commit_section() -> bool {
    SECTION.with(|s| s.get() == Section::Inside)
}

/// Whether holds on this thread report work (outside the commit section).
fn reports_work() -> bool {
    SECTION.with(|s| s.get() == Section::Outside)
}

/// Number of histogram buckets: bucket 0 counts holds under 1 µs, bucket `i > 0` holds in
/// `[2^(i-1), 2^i)` µs, the last bucket everything longer.
pub const BUCKETS: usize = 32;

/// The engine's lock classes (Phase 8 spec).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockClass {
    /// The commit mutex (the commit section).
    Commit,
    /// The store lock (catalog and authority map).
    Store,
    /// An authority's internal lock.
    Authority,
    /// A projection's state lock (the projection map is not timed).
    Projection,
    /// An index's state lock (the index map is not timed).
    Index,
    /// The snapshot registry.
    Registry,
    /// A commit-stream subscription queue.
    Subscription,
}

impl LockClass {
    /// Every class, in declaration order.
    pub const ALL: [LockClass; 7] = [
        LockClass::Commit,
        LockClass::Store,
        LockClass::Authority,
        LockClass::Projection,
        LockClass::Index,
        LockClass::Registry,
        LockClass::Subscription,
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

/// The histogram bucket of a hold time.
fn bucket(d: Duration) -> usize {
    let micros = u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
    let b = 64 - micros.leading_zeros() as usize;
    b.min(BUCKETS - 1)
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
    /// Most exempt work under one hold (rarely written: after the hot counters).
    max_exempt_work: AtomicU64,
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
            max_exempt_work: AtomicU64::new(0),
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
    fn record(&self, wait: Duration, hold: Duration, work: u64, exempt: u64) {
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
        if exempt > 0 {
            raise(&self.max_exempt_work, exempt);
        }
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
        out.max_exempt_work = out.max_exempt_work.max(self.max_exempt_work.load(Relaxed));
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
    /// Most work items (rows) reported under one hold (ADR 0019).
    pub max_work: u64,
    /// Most exempt work under one hold: whole-structure operations on projection and index
    /// locks, which the commit does not take in Phase 10 (ADR 0019 amendment, Phase 10 spec
    /// "Exempt work"), in the units of the exempt-work table. Not in `max_work`.
    pub max_exempt_work: u64,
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
            enabled: enabled && !cfg!(loom),
            classes: (0..LockClass::ALL.len() * STRIPES)
                .map(|_| ClassStats::default())
                .collect(),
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
    #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": measurement only
    fn acquire<'a, G>(
        &'a self,
        class: LockClass,
        try_acquire: impl FnOnce() -> Option<G>,
        acquire: impl FnOnce() -> G,
    ) -> Timed<'a, G> {
        if !self.enabled {
            return Timed {
                guard: Some(acquire()),
                stats: None,
                work: 0,
                exempt: 0,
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
            exempt: 0,
        }
    }

    /// Read-locks `l` (ignoring poisoning, like [`crate::sync::read`]), timed as `class`.
    pub(crate) fn read<'a, T>(
        &'a self,
        l: &'a RwLock<T>,
        class: LockClass,
    ) -> Timed<'a, RwLockReadGuard<'a, T>> {
        self.acquire(class, || l.try_read().ok(), || read(l))
    }

    /// Write-locks `l` (ignoring poisoning), timed as `class`.
    pub(crate) fn write<'a, T>(
        &'a self,
        l: &'a RwLock<T>,
        class: LockClass,
    ) -> Timed<'a, RwLockWriteGuard<'a, T>> {
        self.acquire(class, || l.try_write().ok(), || write(l))
    }

    /// Locks `m` (ignoring poisoning), timed as `class`.
    pub(crate) fn lock<'a, T>(
        &'a self,
        m: &'a Mutex<T>,
        class: LockClass,
    ) -> Timed<'a, MutexGuard<'a, T>> {
        self.acquire(class, || m.try_lock().ok(), || lock(m))
    }

    /// Locks a std mutex that reports poisoning (the commit mutex), timed as `class`; `None`
    /// if it is poisoned.
    pub(crate) fn lock_std<'a, T>(
        &'a self,
        m: &'a std::sync::Mutex<T>,
        class: LockClass,
    ) -> Option<Timed<'a, std::sync::MutexGuard<'a, T>>> {
        if m.is_poisoned() {
            return None;
        }
        let mut timed = self.acquire(class, || m.try_lock().ok().map(Ok), || m.lock());
        match timed.guard.take() {
            Some(Ok(guard)) => Some(Timed {
                guard: Some(guard),
                stats: timed.stats.take(),
                work: 0,
                exempt: 0,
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
pub(crate) struct Timed<'a, G> {
    /// Always `Some` until dropped.
    guard: Option<G>,
    /// The class counters, the wait and the acquisition time; `None` when not recording.
    stats: Option<(&'a ClassStats, Duration, std::time::Instant)>,
    work: u64,
    exempt: u64,
}

impl<G> Timed<'_, G> {
    /// Reports `n` work items done under this hold (ADR 0019); nothing inside the commit
    /// section.
    pub fn work(&mut self, n: usize) {
        if self.stats.is_none() || !reports_work() {
            return;
        }
        self.work = self
            .work
            .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
    }

    /// Reports `n` units of exempt work done under this hold (Phase 10 spec, "Exempt work":
    /// whole-structure projection and index operations, removed in Phase 11); recorded as
    /// [`LockStatsSnapshot::max_exempt_work`], not as work. Nothing inside the commit section.
    #[cfg_attr(any(not(test), loom), allow(dead_code))] // no exempt work since Phase 11; removed by item 8
    pub fn exempt_work(&mut self, n: usize) {
        if self.stats.is_none() || !reports_work() {
            return;
        }
        self.exempt = self
            .exempt
            .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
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
            stats.record(wait, hold, self.work, self.exempt);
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
        s.record(Duration::from_micros(5), Duration::from_micros(3), 10, 0);
        s.record(Duration::ZERO, Duration::from_micros(700), 2, 40);
        s.record(Duration::ZERO, Duration::from_nanos(10), 0, 0);
        let snap = s.snapshot();
        assert_eq!(snap.count, 3);
        assert_eq!(snap.hold_max, Duration::from_micros(700));
        assert_eq!(snap.wait_max, Duration::from_micros(5));
        assert_eq!(snap.max_work, 10);
        assert_eq!(snap.max_exempt_work, 40, "exempt work is recorded apart");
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
            g.exempt_work(500);
        }
        assert_eq!(**on.read(&l, LockClass::Store), 2);
        let snap: std::collections::BTreeMap<_, _> = on.snapshot().into_iter().collect();
        assert_eq!(snap[&LockClass::Index].count, 1);
        assert_eq!(snap[&LockClass::Index].max_work, 7);
        assert_eq!(snap[&LockClass::Index].max_exempt_work, 500);
        assert_eq!(snap[&LockClass::Store].count, 1);
        assert_eq!(snap[&LockClass::Commit].count, 0);
        let off = LockStats::new(false);
        drop(off.read(&l, LockClass::Store));
        assert!(off.snapshot().iter().all(|(_, s)| s.count == 0));
    }
}
