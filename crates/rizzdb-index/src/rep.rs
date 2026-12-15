//! Published roots of synchronous representations (ADR-0016 amendments 4, 6, 7 and 11).
//!
//! A synchronous representation publishes immutable roots through a [`RootCell`]; readers load
//! one root and hold no lock while they read it. Its [`Lifecycle`] says whether it answers
//! queries at all. Per ADR-0024 decision 5, a commit applies only the writers of the tables it
//! touches, so an `Attached` representation with a live root covers every `read_ts` in
//! `[lower, visible_ts]`; [`RepControl::applied`] is the last commit it applied (the catch-up
//! position), not a read bound. The orders are the protocol:
//!
//! - writer (commit section): data → [`RootCell::swap`] → `applied` (Release) → `visible_ts`;
//! - reader ([`RepShared::covered`]): `read_ts` (Acquire of `visible_ts`) → root →
//!   `lifecycle` (Acquire);
//! - disconnect and reset: `lifecycle` (Release) → swap in [`Root::Empty`] → `epoch += 1`;
//! - attach and re-attach: swap in the new root → `lifecycle = Attached` → `applied`.
//!
//! An [`Root::Empty`] root is never covered, whatever `applied` and `lifecycle` say.

use rizzdb_core::{IndexId, SnapshotInterval, Timestamp};

use rizzdb_sync::clock::{Clock, MonoTime};
use rizzdb_sync::locks::{LockClass, LockStats};
use rizzdb_sync::sync::{Arc, AtomicU8, AtomicU32, AtomicU64, Ordering};

use rizzdb_sync::cell::RootCell;

/// An asynchronous representation, the unit of maintenance (one task per representation).
/// Per ADR-0035 decision 4, bitmap indexes are the only synchronous representations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepId {
    /// A bitmap index.
    Index(IndexId),
}

/// Lifecycle of a synchronous representation (supersedes ADR-0008's `CATCHING_UP → READY`;
/// ADR-0016 amendment 7). Only `Attached` answers queries. `Failed` is terminal until an
/// explicit rebuild request or a reopen.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// Waiting for a build (new, recovered, rebuild requested, or after a backoff).
    Registered,
    /// Building a private writer from a pinned snapshot.
    Building,
    /// Applying the commit stream to the private writer, outside the commit section.
    CatchingUp,
    /// Applied synchronously by every commit; answers queries.
    Attached,
    /// Its apply failed; waiting for its task to schedule a rebuild.
    Disconnected,
    /// `max_rebuilds` consecutive attempts failed; not rebuilt until requested.
    Failed,
}

impl Lifecycle {
    const ALL: [Lifecycle; 6] = [
        Lifecycle::Registered,
        Lifecycle::Building,
        Lifecycle::CatchingUp,
        Lifecycle::Attached,
        Lifecycle::Disconnected,
        Lifecycle::Failed,
    ];

    fn from_u8(v: u8) -> Self {
        Self::ALL[usize::from(v)]
    }

    /// Whether a forced query waits for this state to end, given failed attempts: true while the
    /// representation is being rebuilt after a failure.
    fn rebuilding(self, rebuilds: u32) -> bool {
        rebuilds > 0
            && matches!(
                self,
                Lifecycle::Disconnected
                    | Lifecycle::Registered
                    | Lifecycle::Building
                    | Lifecycle::CatchingUp
                    // During a re-attach: `rebuilds` is reset after `applied` is stored.
                    | Lifecycle::Attached
            )
    }
}

/// Every published root. `Empty` (after a disconnect or a reset, and before the first attach)
/// is never covered, so a failed generation's memory is released once its last reader drops
/// it (ADR-0016 amendment 11).
pub enum Root<T> {
    /// No data.
    Empty,
    /// A published state.
    Live(T),
}

/// The lower coverage bound a root answers from.
pub trait HasLower {
    /// Lowest answerable read timestamp of this root.
    fn lower(&self) -> Timestamp;
}

/// A covered root: a `Live` root, dereferencing to its state. Readers keep it for one `Txn`
/// call only (an old generation lives at most as long as one query).
pub struct LiveRoot<T>(Arc<Root<T>>);

impl<T> std::ops::Deref for LiveRoot<T> {
    type Target = T;
    fn deref(&self) -> &T {
        match &*self.0 {
            Root::Live(t) => t,
            Root::Empty => unreachable!("a LiveRoot is constructed from a Live root only"),
        }
    }
}

impl<T> LiveRoot<T> {
    /// **Test support**: the published root itself (tests: `Weak` reclamation checks).
    #[cfg(all(feature = "testing", not(loom)))]
    pub fn arc(&self) -> &Arc<Root<T>> {
        &self.0
    }
}

/// The part of a representation's shared state that does not depend on its root type: what
/// the commit section, the handover and forced queries coordinate on.
pub struct RepControl {
    /// Coverage upper bound; stored (Release) after the root it covers is published.
    pub(crate) applied: AtomicU64,
    /// [`Lifecycle`], Release/Acquire; stored through [`RepControl::set_lifecycle`] only.
    lifecycle: AtomicU8,
    /// Bumped by every disconnect and rebuild request; builds and installs check it.
    pub epoch: AtomicU64,
    /// Failed attempts (disconnects, build panics) since the last attach: reattach wait,
    /// backoff and `Failed`.
    pub rebuilds: AtomicU32,
    /// Clock-seam time before which the task does not start the next attempt (backoff).
    pub retry_at: AtomicU64,
    /// Notified on every lifecycle store (forced-query waits). An engine pair (std normally,
    /// shuttle's under `--cfg shuttle`, so a simulated wait yields to the schedule): no loom
    /// model waits on it, and it is held only for a check or a notify.
    changed: (
        rizzdb_sync::sync::EngineMutex<()>,
        rizzdb_sync::sync::EngineCondvar,
    ),
    /// The representation's entry in the current manifest: written under the manifest mutex,
    /// read by checkpoint captures. Lives as long as the representation (rebuilds keep it; the
    /// epoch tells incarnations apart).
    pub persist: std::sync::Arc<crate::persist::RepPersist>,
}

impl RepControl {
    fn new() -> Self {
        Self {
            applied: AtomicU64::new(0),
            lifecycle: AtomicU8::new(Lifecycle::Registered as u8),
            epoch: AtomicU64::new(0),
            rebuilds: AtomicU32::new(0),
            retry_at: AtomicU64::new(0),
            // lock: leaf (representation lifecycle condvar)
            changed: (
                rizzdb_sync::sync::EngineMutex::new(()),
                rizzdb_sync::sync::EngineCondvar::new(),
            ),
            persist: std::sync::Arc::default(),
        }
    }

    /// The current lifecycle (Acquire).
    #[inline]
    pub fn lifecycle(&self) -> Lifecycle {
        Lifecycle::from_u8(self.lifecycle.load(Ordering::Acquire))
    }

    /// Stores the lifecycle (Release) and wakes forced queries waiting for a re-attach.
    pub fn set_lifecycle(&self, lifecycle: Lifecycle) {
        self.lifecycle.store(lifecycle as u8, Ordering::Release);
        self.notify();
    }

    /// Wakes every forced query waiting on this representation, so it re-checks coverage and
    /// its deadline (also the `SimClock` test hook after advancing the clock).
    pub fn notify(&self) {
        let _guard = self
            .changed
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.changed.1.notify_all();
    }

    /// Used by `wait_until_covered`: calls `done` under the mutex every lifecycle store
    /// and [`RepControl::notify`] take, and waits for the next of them, until `done` answers
    /// (`Some`) or `deadline` passes on `clock` (`None`). No wake-up is lost: `done` runs
    /// with the mutex held.
    pub fn wait_for<R>(
        &self,
        clock: &dyn Clock,
        deadline: MonoTime,
        mut done: impl FnMut() -> Option<R>,
    ) -> Option<R> {
        let (mutex, condvar) = &self.changed;
        loop {
            let guard = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(answer) = done() {
                return Some(answer);
            }
            let now = clock.now();
            if now >= deadline {
                return None;
            }
            let rem = deadline.saturating_since(now);
            // Release `mutex` before `clock.before_wait` because `SimClock::advance` invokes
            // registered `on_advance` wake hooks (which lock `self.changed.0` in `notify`).
            drop(guard);
            let slice = clock.before_wait(rem);
            if slice.is_zero() {
                continue;
            }
            let guard = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(answer) = done() {
                return Some(answer);
            }
            if clock.now() >= deadline {
                return None;
            }
            let _ = condvar
                .wait_timeout(guard, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// The last commit the writer applied, at attach the attach point (Acquire): the
    /// catch-up position (not a read bound).
    #[inline]
    pub fn applied(&self) -> Timestamp {
        Timestamp::new(self.applied.load(Ordering::Acquire))
    }

    /// Raises `applied` to `ts` after the root holding commit `ts` was published (Release).
    pub(crate) fn advance(&self, ts: Timestamp) {
        self.applied.store(ts.get(), Ordering::Release);
    }

    /// The current epoch.
    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Failed attempts since the last attach.
    #[inline]
    pub fn rebuilds(&self) -> u32 {
        self.rebuilds.load(Ordering::Acquire)
    }

    /// The backoff deadline of the next attempt.
    #[inline]
    pub fn retry_at(&self) -> MonoTime {
        MonoTime(self.retry_at.load(Ordering::Acquire))
    }
}

/// What readers, tasks and the writer share for one synchronous representation. Derefs to its
/// [`RepControl`] (`applied`, `lifecycle`, `epoch`, `rebuilds`).
pub struct RepShared<T> {
    /// The published root; [`Root::Empty`] until the first attach.
    pub root: RootCell<Root<T>>,
    ctl: RepControl,
}

impl<T> std::ops::Deref for RepShared<T> {
    type Target = RepControl;
    fn deref(&self) -> &RepControl {
        &self.ctl
    }
}

impl<T: HasLower> RepShared<T> {
    /// A `Registered` representation with an empty root, timed as `class`.
    pub fn new(class: LockClass) -> Self {
        Self {
            root: RootCell::new(class, Arc::new(Root::Empty)),
            ctl: RepControl::new(),
        }
    }

    /// The type-erased control part.
    pub fn control(&self) -> &RepControl {
        &self.ctl
    }

    /// Reader protocol: the caller's `ts` (at or below a loaded `visible_ts`), then the root,
    /// then `lifecycle` (Acquire). `Err(coverage)` unless the root is `Live`, the
    /// representation `Attached` and `lower ≤ ts`; the coverage is `None` unless the root is
    /// `Live` and `Attached`, else `[lower, max(lower, applied)]` (diagnostic: `ts` is below
    /// the lower bound).
    pub fn covered(
        &self,
        locks: &LockStats,
        ts: Timestamp,
    ) -> Result<LiveRoot<T>, Option<SnapshotInterval>> {
        let root = self.root.load(locks);
        let lifecycle = self.lifecycle();
        let Root::Live(live) = &*root else {
            return Err(None); // never covered, by construction
        };
        if lifecycle != Lifecycle::Attached {
            return Err(None);
        }
        let lower = live.lower();
        if lower <= ts {
            Ok(LiveRoot(root))
        } else {
            Err(Some(SnapshotInterval {
                lower,
                upper: lower.max(self.applied()),
            }))
        }
    }

    /// The published root if it is `Live` and the representation `Attached`, whatever the
    /// snapshot (maintenance: prunes, triggers).
    pub fn attached_root(&self, locks: &LockStats) -> Option<LiveRoot<T>> {
        let root = self.root.load(locks);
        (matches!(&*root, Root::Live(_)) && self.lifecycle() == Lifecycle::Attached)
            .then(|| LiveRoot(root))
    }

    /// [`RepShared::covered`] for a forced query: if the representation is being rebuilt after
    /// a failure ([`RepControl::rebuilds`] `> 0`, lifecycle `Disconnected`, `Registered`,
    /// `Building` or `CatchingUp`), waits for the re-attach until `wait` has passed on `clock`
    /// (re-checking after every lifecycle store or [`RepControl::notify`]), then returns
    /// `Err(None)`. Otherwise (never attached since create or open, `Failed`, attached but `ts`
    /// outside) it answers at once. It also returns `Err(None)` once `closed` holds (the
    /// engine's close stops the tasks that would re-attach it, and notifies every representation
    /// after setting its flag).
    pub fn covered_or_wait(
        &self,
        locks: &LockStats,
        ts: Timestamp,
        clock: &dyn Clock,
        wait: std::time::Duration,
        closed: &dyn Fn() -> bool,
    ) -> Result<LiveRoot<T>, Option<SnapshotInterval>> {
        if let Ok(root) = self.covered(locks, ts) {
            return Ok(root);
        }
        if !self.lifecycle().rebuilding(self.rebuilds()) {
            // An attach may have completed after the check above: `rebuilds = 0` is stored
            // after `applied`, so checking again sees its coverage.
            return self.covered(locks, ts);
        }
        let deadline = clock.now().saturating_add(wait);
        let (mutex, condvar) = &self.ctl.changed;
        let mut guard = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            // Checked under the mutex every lifecycle store notifies through: no lost wake-up.
            let coverage = match self.covered(locks, ts) {
                Ok(root) => return Ok(root),
                Err(coverage) => coverage,
            };
            if !self.lifecycle().rebuilding(self.rebuilds()) {
                return self.covered(locks, ts).map_err(|_| coverage);
            }
            let now = clock.now();
            if now >= deadline || closed() {
                return Err(None);
            }
            guard = condvar
                .wait_timeout(guard, deadline.saturating_since(now))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Publishes `root` as an attached representation's first root (attach and re-attach,
    /// commit section): root → `lifecycle = Attached` → `applied`, in that order; then resets
    /// the failed-attempt count and wakes forced queries waiting for the re-attach (they wait
    /// while `rebuilds > 0`, so they see `applied` once they see the reset; code review of
    /// items 1–5b, finding 3). Returns the previous root (dropped outside the commit mutex).
    #[must_use]
    pub fn attach(
        &self,
        locks: &LockStats,
        root: Arc<Root<T>>,
        applied: Timestamp,
    ) -> Arc<Root<T>> {
        let old = self.root.swap(locks, root);
        self.set_lifecycle(Lifecycle::Attached);
        self.advance(applied);
        self.ctl.retry_at.store(0, Ordering::Release);
        self.ctl.rebuilds.store(0, Ordering::Release);
        self.notify();
        old
    }

    /// Disconnect after a failed apply (commit section): counts the failure, stores
    /// `Disconnected`, then swaps in [`Root::Empty`], then `epoch += 1`. `applied` stays at
    /// the last commit published. Returns the old root (dropped outside the commit mutex).
    #[must_use]
    pub(crate) fn disconnect(&self, locks: &LockStats) -> Arc<Root<T>> {
        self.ctl.rebuilds.fetch_add(1, Ordering::AcqRel);
        self.empty(locks, Lifecycle::Disconnected)
    }

    /// Rebuild request (commit section): stores `Registered`, then swaps in [`Root::Empty`],
    /// then `epoch += 1`; a `Failed` representation gets a fresh set of attempts. Returns the
    /// old root.
    #[must_use]
    pub fn reset(&self, locks: &LockStats) -> Arc<Root<T>> {
        if self.lifecycle() == Lifecycle::Failed {
            self.ctl.rebuilds.store(0, Ordering::Release);
        }
        self.ctl.retry_at.store(0, Ordering::Release);
        self.empty(locks, Lifecycle::Registered)
    }

    fn empty(&self, locks: &LockStats, lifecycle: Lifecycle) -> Arc<Root<T>> {
        self.set_lifecycle(lifecycle);
        let old = self.root.swap(locks, Arc::new(Root::Empty));
        self.ctl.epoch.fetch_add(1, Ordering::AcqRel);
        old
    }
}
