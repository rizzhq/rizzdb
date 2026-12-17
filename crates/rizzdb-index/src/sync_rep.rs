//! The synchronous apply step of the commit section and its failure semantics (ADR-0016).
//!
//! Writers of attached synchronous representations live in the commit section
//! ([`SyncReps`], `CommitSection::sync`) as trait objects. Bitmap indexes are its only
//! representations (ADR-0035 decision 4), and the framework names their writer in one place:
//! the provided method [`SyncWriter::index_writer`] (ADR-0041), `None` for every other writer,
//! through which the index's prune install step and the engine's gated test support reach the
//! writer without a downcast. The apply, publish, attach and disconnect paths stay generic over
//! the trait. Every commit applies to each writer whose table it touches, under `catch_unwind`:
//! a panic disconnects only that representation (lifecycle `Disconnected`, empty root, rebuilt
//! by its task); then every attached writer's coverage advances. Only a panic in the authority
//! apply or the publication itself poisons the engine (the engine's `PoisonOnUnwind`). Old
//! roots and writers retired during a section are dropped after the commit mutex is released
//! ([`Retired`]).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64 as StdAtomicU64;

use rizzdb_core::{Row, Timestamp};
use rizzdb_log::Record;

use crate::rep::{RepControl, RepId};
use rizzdb_sync::locks::{LockStats, WaitHistogram};
#[cfg(all(test, loom))]
use rizzdb_sync::sync::Ordering;

/// The single writer of one attached synchronous representation (single-writer rule): it
/// changes the representation's published state only under the commit mutex.
pub trait SyncWriter: Send {
    /// The representation it writes.
    fn rep(&self) -> RepId;
    /// Its shared control state (`applied`, lifecycle, epoch).
    fn control(&self) -> &RepControl;
    /// Whether `record` touches this representation's table (catalog records: never).
    fn touches(&self, record: &Record) -> bool;
    /// Applies `record` to the writer's private state, publishing nothing (also the handover's
    /// catch-up and attach tail); may unwind. `images[i]` is mutation `i`'s after-image if it
    /// is a patch (empty for a catalog record).
    fn apply_private(&mut self, record: &Record, images: &[Option<Row>]);
    /// Fallible form of [`Self::apply_private`]: returns `Err` on a representation resource
    /// limit (e.g. `max_index_codes`) so the caller disconnects or fails the build attempt
    /// cleanly without unwinding.
    fn try_apply_private(
        &mut self,
        record: &Record,
        images: &[Option<Row>],
    ) -> rizzdb_core::Result<()> {
        self.apply_private(record, images);
        Ok(())
    }
    /// Publishes the private state as the new root; the previous root goes to `retired`.
    fn publish(&mut self, locks: &LockStats, retired: &mut Retired);
    /// Applies privately, then publishes the new root as its last action; may unwind (caught
    /// by the caller).
    fn apply(
        &mut self,
        record: &Record,
        images: &[Option<Row>],
        locks: &LockStats,
        retired: &mut Retired,
    ) {
        self.apply_private(record, images);
        self.publish(locks, retired);
    }
    /// Fallible form of [`Self::apply`]: returns `Err` without publishing when
    /// [`Self::try_apply_private`] hits a representation resource limit.
    fn try_apply(
        &mut self,
        record: &Record,
        images: &[Option<Row>],
        locks: &LockStats,
        retired: &mut Retired,
    ) -> rizzdb_core::Result<()> {
        self.try_apply_private(record, images)?;
        self.publish(locks, retired);
        Ok(())
    }
    /// Raises `applied` (Release) after the writer applied the commit at `ts` (only commits
    /// that touch its table; `applied` is a catch-up position, not a read bound).
    fn advance(&self, ts: Timestamp) {
        self.control().advance(ts);
    }
    /// Disconnect: lifecycle `Disconnected`, then `Root::Empty`, then `epoch += 1`.
    fn disconnect(&self, locks: &LockStats, retired: &mut Retired);
    /// Attach (handover): publishes the private state, then `Attached`, then `applied`.
    fn attach(&mut self, locks: &LockStats, retired: &mut Retired, applied: Timestamp);
    /// The concrete bitmap-index writer, for the prune install step
    /// ([`crate::writer::install_step`]) and the engine's gated test support (replaces a
    /// downcast through `Any`). `None` for every other writer; only the index writer overrides
    /// it.
    #[doc(hidden)]
    fn index_writer(&mut self) -> Option<&mut crate::writer::IndexWriter> {
        None
    }
    /// The root this writer last published (its state between commits, so the root at
    /// `applied = visible_ts` in the commit section), for a checkpoint's write; O(1). `None`
    /// for test writers.
    fn persist_root(&self) -> Option<crate::persist::RepRoot> {
        None
    }
    /// Whether [`Self::persist_root`] returns a root (the checkpoint capture decides with this
    /// and takes the root only for a `Write`). `false` for test writers, which the capture
    /// treats as not attached.
    fn persists(&self) -> bool {
        false
    }
}

/// Old roots and writers, dropped after the commit mutex is released (`CommitGuard::drop`),
/// so freeing an old generation never happens under the commit mutex.
#[derive(Default)]
pub struct Retired(Vec<Box<dyn Any + Send>>);

impl Retired {
    /// Keeps `value` alive until the commit mutex is released.
    pub fn push<T: Any + Send>(&mut self, value: T) {
        self.0.push(Box::new(value));
    }

    /// **Test only:** whether nothing is retired (the prune install step hands its old roots
    /// back to the set).
    #[cfg(feature = "testing")]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// **Test support**: the message of an injected representation panic
/// (`TestHooks::inject_rep_panic`).
#[cfg(feature = "testing")]
pub const INJECTED_PANIC: &str = "injected representation panic";

#[cfg(all(feature = "testing", not(loom)))]
std::thread_local! {
    static INJECT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(all(feature = "testing", loom))]
loom::thread_local! {
    static INJECT: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Clears the injection flag when the apply ends (or unwinds). Without the `testing` feature
/// there is no flag and the guard does nothing.
struct InjectGuard;

impl InjectGuard {
    #[inline]
    fn set(inject: bool) -> Self {
        #[cfg(feature = "testing")]
        INJECT.with(|i| i.set(inject));
        #[cfg(not(feature = "testing"))]
        let _ = inject;
        Self
    }
}

#[cfg(feature = "testing")]
impl Drop for InjectGuard {
    fn drop(&mut self) {
        INJECT.with(|i| i.set(false));
    }
}

/// Runs `f` with the injection flag set to `inject` (cleared when `f` returns or unwinds): the
/// commit-path apply and recovery's replay into loaded writers (recovery step 3, reason
/// "replay panic").
pub(crate) fn with_injection<R>(inject: bool, f: impl FnOnce() -> R) -> R {
    let _inject = InjectGuard::set(inject);
    f()
}

/// Test hook (`TestHooks::inject_rep_panic`): a writer calls this in the middle of its
/// synchronous apply (after half of a record's mutations were appended, or for an index
/// after the first path copy); it panics when the hook names this representation and commit.
#[inline]
pub(crate) fn injection_point() {
    #[cfg(feature = "testing")]
    if INJECT.with(|i| i.replace(false)) {
        panic!("{INJECTED_PANIC}");
    }
}

/// Run-wide counters of the synchronous framework.
#[derive(Debug, Default)]
pub struct SyncStats {
    /// Representations disconnected by a failed synchronous apply.
    pub disconnects: StdAtomicU64,
    /// Representations that became `Failed` after `max_rebuilds` consecutive failures.
    pub failed: StdAtomicU64,
    /// Failed build attempts (a panic or an authority read error in the build, a panic in
    /// its catch-up or its attach tail).
    pub build_failures: StdAtomicU64,
    /// Builds restarted from step 1: subscription overflow, or an epoch change (rebuild
    /// request) during the catch-up or at the attach.
    pub build_restarts: StdAtomicU64,
    /// Handover attaches.
    pub attaches: StdAtomicU64,
    /// Attaches retried because more than N records (or more than 4 N mutations) were queued.
    pub attach_retries: StdAtomicU64,
    /// Most records an attach applied under the commit section (≤ N).
    pub max_attach_records: StdAtomicU64,
    /// Most mutations an attach of at most N records applied under the commit section (≤ 4 N).
    pub max_attach_mutations: StdAtomicU64,
    /// Attaches that applied more than N records: the last of 3 attach attempts applies the
    /// whole queue, so a handover cannot retry forever behind queued commits.
    pub forced_attaches: StdAtomicU64,
    /// Most records one such forced attach applied under the commit section.
    pub max_forced_attach_records: StdAtomicU64,
    /// Handovers restarted (after `rebuild_backoff`) because the last attach attempt found more
    /// than 4 N mutations queued.
    pub attach_overflows: StdAtomicU64,
    /// Handover attempts whose catch-up slowed committers: after applying what was queued,
    /// more than N records had arrived.
    pub catch_up_slowdowns: StdAtomicU64,
    /// Slowed catch-ups that reached `catch_up_slowdown` still more than N records behind.
    pub catch_up_timeouts: StdAtomicU64,
    /// Most mutations one forced attach applied under the commit section (≤ 4 N).
    pub max_forced_attach_mutations: StdAtomicU64,
    /// Committers that waited for a maintenance install (maintenance priority).
    pub priority_waits: StdAtomicU64,
    /// Index prune installs.
    pub prune_installs: StdAtomicU64,
    /// Codes handled by index prune installs, in total.
    pub prune_codes: StdAtomicU64,
    /// Most codes one prune install handled (≤ N).
    pub max_prune_install: StdAtomicU64,
    /// Bitmap containers prune installs copied, in total (each at most 8 KiB).
    pub prune_containers: StdAtomicU64,
    /// Most containers one prune install copied (≤ `PRUNE_INSTALL_CONTAINERS`).
    pub max_prune_containers: StdAtomicU64,
    /// Persistent-map nodes prune installs copied, in total.
    pub prune_nodes: StdAtomicU64,
    /// Synchronous applies under the commit section (measurement only: counted with
    /// `EngineConfig::lock_stats` on; bitmap indexes only).
    pub applies: StdAtomicU64,
    /// Mutations of the records those applies received (lock statistics only).
    pub apply_mutations: StdAtomicU64,
    /// Time spent in those applies, in nanoseconds (lock statistics only).
    pub apply_nanos: StdAtomicU64,
    /// Commit-section holds by maintenance installs (handover attach, index prune install):
    /// incremented when one takes the
    /// section and again when it releases it, so it is odd while one holds it.
    pub maintenance_holds: StdAtomicU64,
    /// Committers' waits for the commit mutex (lock statistics only).
    pub commit_waits: WaitHistogram,
    /// The subset of `commit_waits` that overlapped a section held by a maintenance install
    /// (the commit-mutex wait attributable to maintenance).
    pub maintenance_waits: WaitHistogram,
    /// Maintenance episodes in progress: an index prune pass with at least one install
    /// (latency windows).
    pub maintenance_active: StdAtomicU64,
    /// Maintenance episodes started (with `maintenance_active`, tells whether a commit
    /// overlapped one).
    pub maintenance_episodes: StdAtomicU64,
}

/// Counts one maintenance episode while it lives (`SyncStats::maintenance_active`).
pub struct Episode<'a>(&'a SyncStats);

impl<'a> Episode<'a> {
    /// Starts an episode.
    pub fn start(stats: &'a SyncStats) -> Self {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        stats.maintenance_episodes.fetch_add(1, relaxed);
        stats.maintenance_active.fetch_add(1, relaxed);
        Self(stats)
    }
}

impl Drop for Episode<'_> {
    fn drop(&mut self) {
        self.0
            .maintenance_active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SyncStats {
    /// Resets the per-event maxima (measurement windows).
    pub fn reset_maxima(&self) {
        for m in [
            &self.max_attach_records,
            &self.max_attach_mutations,
            &self.max_forced_attach_records,
            &self.max_forced_attach_mutations,
            &self.max_prune_install,
            &self.max_prune_containers,
        ] {
            m.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Records one index prune install: codes handled, containers and nodes copied.
    pub(crate) fn record_prune_install(&self, codes: usize, containers: u64, nodes: u64) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let codes = u64::try_from(codes).unwrap_or(u64::MAX);
        self.prune_installs.fetch_add(1, relaxed);
        self.prune_codes.fetch_add(codes, relaxed);
        self.max_prune_install.fetch_max(codes, relaxed);
        self.prune_containers.fetch_add(containers, relaxed);
        self.max_prune_containers.fetch_max(containers, relaxed);
        self.prune_nodes.fetch_add(nodes, relaxed);
    }
}

/// The writers of attached synchronous representations (`CommitSection::sync`).
#[derive(Default)]
pub struct SyncReps {
    writers: BTreeMap<RepId, Box<dyn SyncWriter>>,
    /// Retired during the current section; taken by `CommitGuard::drop`.
    pub retired: Retired,
    /// **Test support**: `TestHooks::inject_rep_panic`.
    #[cfg(feature = "testing")]
    inject: Option<(RepId, Timestamp)>,
}

impl SyncReps {
    /// No writers; `inject` is the panic-injection hook.
    pub fn new(inject: Option<(RepId, Timestamp)>) -> Self {
        #[cfg(not(feature = "testing"))]
        let _ = inject;
        Self {
            #[cfg(feature = "testing")]
            inject,
            ..Self::default()
        }
    }

    /// Whether no synchronous representations are attached.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.writers.is_empty()
    }

    /// Step 3 of `Txn::publish`: applies `record` to every writer whose table it touches,
    /// each under `catch_unwind` (an unwind disconnects only that representation), and raises
    /// each of their `applied` to the record's `commit_ts`. Writers of other tables are not
    /// called (ADR-0024 decision 5): their coverage upper bound is `visible_ts`.
    #[allow(clippy::disallowed_methods)] // measurement only (clock seam)
    #[inline]
    pub fn apply(
        &mut self,
        record: &Record,
        images: &[Option<Row>],
        locks: &LockStats,
        stats: &SyncStats,
    ) {
        let ts = record.commit_ts();
        let mut failed = Vec::new();
        let timed = locks.enabled();
        for (rep, writer) in &mut self.writers {
            if !writer.touches(record) {
                continue;
            }
            #[cfg(feature = "testing")]
            let inject = self.inject == Some((*rep, ts));
            #[cfg(not(feature = "testing"))]
            let inject = false;
            let retired = &mut self.retired;
            let started = timed.then(std::time::Instant::now);
            let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _inject = InjectGuard::set(inject);
                writer.try_apply(record, images, locks, retired)
            }));
            if let Some(started) = started {
                let relaxed = std::sync::atomic::Ordering::Relaxed;
                let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let mutations = match record {
                    Record::Commit(c) => u64::try_from(c.mutations.len()).unwrap_or(u64::MAX),
                    Record::Catalog(_) => 0,
                };
                stats.applies.fetch_add(1, relaxed);
                stats.apply_mutations.fetch_add(mutations, relaxed);
                stats.apply_nanos.fetch_add(nanos, relaxed);
            }
            if !matches!(applied, Ok(Ok(()))) {
                failed.push(*rep);
            } else {
                writer.advance(ts);
            }
        }
        for rep in failed {
            if let Some(writer) = self.writers.remove(&rep) {
                writer.disconnect(locks, &mut self.retired);
                self.retired.push(writer);
                stats
                    .disconnects
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Adds an attached writer (handover attach).
    pub fn insert(&mut self, writer: Box<dyn SyncWriter>) {
        let previous = self.writers.insert(writer.rep(), writer);
        debug_assert!(previous.is_none(), "one writer per representation");
    }

    /// Removes and retires `rep`'s writer (rebuild request); returns whether it was attached.
    pub fn retire(&mut self, rep: RepId) -> bool {
        match self.writers.remove(&rep) {
            Some(writer) => {
                self.retired.push(writer);
                true
            }
            None => false,
        }
    }

    /// The attached writer of `rep` (a representation is attached exactly while its writer
    /// is here), for a checkpoint's capture.
    pub fn get(&self, rep: RepId) -> Option<&dyn SyncWriter> {
        self.writers.get(&rep).map(|w| &**w)
    }

    /// The attached writer of `rep`, for an install (through [`SyncWriter::index_writer`]).
    pub(crate) fn get_mut_inner(&mut self, rep: RepId) -> Option<&mut (dyn SyncWriter + 'static)> {
        self.writers.get_mut(&rep).map(|w| &mut **w)
    }

    /// **Test support** (review of item 7, F2): the attached writer of `rep` (the install
    /// step's lookup), for the engine's gated checks and the tests.
    #[cfg(feature = "testing")]
    pub fn get_mut(&mut self, rep: RepId) -> Option<&mut (dyn SyncWriter + 'static)> {
        self.get_mut_inner(rep)
    }

    /// Takes what was retired during the section (dropped after the commit mutex).
    pub fn take_retired(&mut self) -> Retired {
        std::mem::take(&mut self.retired)
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use rizzdb_core::{CatalogVersion, RowId, TableId, TxnId};
    use rizzdb_log::{CommitRecord, MutationOp, RowMutation};

    use super::*;
    use crate::testing::{LogShared, LogWriter, quiet_injected_panics, shared};
    use rizzdb_sync::sync::{Arc, AtomicU64};

    const T: TableId = TableId::ZERO;

    pub(crate) fn record(ts: u64) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(ts),
                op: MutationOp::Delete,
            }],
        })
    }

    /// A writer attached at 1 holding commit 1; `visible_ts = 1`.
    fn attached(panic_at: Option<Timestamp>) -> (Arc<LogShared>, SyncReps, Arc<AtomicU64>) {
        let shared = shared();
        let rep = RepId::Index(rizzdb_core::IndexId::new(100));
        let mut writer = LogWriter::new(rep, T, shared.clone(), Timestamp::ZERO);
        writer.panic_at = panic_at;
        writer.apply_private(&record(1), &[None]);
        let mut sync = SyncReps::new(None);
        writer.attach(&LockStats::default(), &mut sync.retired, Timestamp::new(1));
        sync.insert(Box::new(writer));
        (shared, sync, Arc::new(AtomicU64::new(1)))
    }

    /// The commit's publication steps after the authority apply: synchronous apply (root,
    /// then `applied`), then `visible_ts` (the order of `Txn::publish`).
    fn commit(sync: &mut SyncReps, visible: &AtomicU64, ts: u64) {
        sync.apply(
            &record(ts),
            &[None],
            &LockStats::default(),
            &SyncStats::default(),
        );
        visible.store(ts, Ordering::Release);
    }

    /// Commit ∥ reader: a reader at a fresh `read_ts` is always covered, and its root holds
    /// every commit at or below it; so does a reader at the loaded `applied`. Fails with
    /// `applied` stored before the root, or `visible_ts` before `applied` (checked by hand).
    #[test]
    fn loom_fresh_snapshot_is_covered() {
        loom::model(|| {
            let (shared, mut sync, visible) = attached(None);
            let v = visible.clone();
            let writer = loom::thread::spawn(move || {
                commit(&mut sync, &v, 2);
                drop(sync);
            });
            let ts = Timestamp::new(visible.load(Ordering::Acquire));
            let root = shared
                .covered(&LockStats::default(), ts)
                .unwrap_or_else(|c| panic!("fresh snapshot {ts} not covered: {c:?}"));
            let expected: Vec<(Timestamp, u64)> =
                (1..=ts.get()).map(|t| (Timestamp::new(t), t)).collect();
            assert_eq!(root.at(ts), expected);
            drop(root);
            // A reader at the published coverage bound (as `read_at` may be) sees an exact
            // root too.
            let applied = shared.applied();
            let root = shared.covered(&LockStats::default(), applied).unwrap();
            assert!(
                root.at(applied).contains(&(applied, applied.get())),
                "coverage {applied} published before its root"
            );
            drop(root);
            writer.join().unwrap();
        });
    }

    /// The apply of commit 2 fails (a panic) and disconnects: a reader at 2 (after loading
    /// `visible_ts = 2`) is never covered; a reader at 1 gets the exact answer or `NotCovered`. Fails if `applied` is stored before
    /// the apply's result is known (checked by hand).
    #[test]
    fn loom_disconnect_never_claims_coverage() {
        quiet_injected_panics();
        loom::model(|| {
            let (shared, mut sync, visible) = attached(Some(Timestamp::new(2)));
            let v = visible.clone();
            let writer = loom::thread::spawn(move || {
                commit(&mut sync, &v, 2);
                drop(sync);
            });
            let locks = LockStats::default();
            let ts = Timestamp::new(visible.load(Ordering::Acquire));
            match shared.covered(&locks, ts) {
                Ok(root) => {
                    assert_eq!(ts, Timestamp::new(1), "the failed commit is never covered");
                    assert_eq!(root.at(ts), vec![(ts, 1)]);
                }
                Err(_) => {}
            }
            // A reader asks at 2 only once it loaded `visible_ts >= 2`.
            if visible.load(Ordering::Acquire) >= 2
                && let Ok(root) = shared.covered(&locks, Timestamp::new(2))
            {
                panic!(
                    "covered at the failed commit: {:?}",
                    root.at(Timestamp::new(2))
                );
            }
            writer.join().unwrap();
            assert_eq!(shared.lifecycle(), crate::rep::Lifecycle::Disconnected);
            assert!(shared.covered(&locks, Timestamp::new(1)).is_err());
        });
    }
}
