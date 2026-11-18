//! Column projections as synchronous representations on the delta log (Phase 11 spec,
//! "Projections on the delta log", "Generation swaps"; ADR 0016, ADR 0007), and the projection
//! read paths of [`Txn`].
//!
//! Every commit appends a projection's versions to its [`DeltaWriter`] inside the commit
//! section ([`ProjectionWriter`], a [`SyncWriter`]) and publishes a new [`ProjectionRoot`];
//! readers load one root ([`RepShared::covered`]) and hold no lock while they scan it. A new,
//! recovered or failed projection is built and attached through the handover
//! ([`ProjectionBuild`], a [`SyncBuild`]). Its task merges sorted runs (tiered, installed in
//! O(runs) under the commit section) and runs compactions; GC runs rewrites. Both swap kinds
//! build the next generation outside every lock, register it as a follower under the commit
//! section (≤ N entries copied, with maintenance priority) and install it in O(1).
//!
//! Locks: the projection map is a leaf; the task and GC hold the projection's maintenance
//! mutex (GC by `try_lock`) while they take the commit mutex for installs.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64 as StdAtomicU64, AtomicUsize};
use std::sync::atomic::{Ordering as StdOrdering, Ordering::Relaxed};

use nexdb_column::{DeltaWriter, GenerationBuild, Overlay, Segment, SwapKind};
use nexdb_core::{
    Batch, ColumnId, DataType, Error, ProjectionDef, ProjectionId, Result, Row, RowId,
    SnapshotInterval, TableDef, Timestamp, Value, ValueRange,
};
use nexdb_log::{MutationOp, Record};

use crate::EngineInner;
use crate::clock::MonoTime;
use crate::handover::SyncBuild;
use crate::locks::{LockClass, LockStats};
use crate::registry::{MaintenancePurpose, PinKind, SnapshotRegistry};
use crate::repr::RepId;
use crate::root::{HasLower, Lifecycle as RepLifecycle, RepControl, RepShared, Root};
use crate::sync::{Arc, RwLock, read};
use crate::synchronous::{Episode, Retired, SyncReps, SyncStats, SyncWriter, injection_point};
use crate::txn::{Txn, WriteOp};

/// Run-wide projection counters for tests and measurements.
#[derive(Debug, Default)]
pub struct ProjectionStats {
    /// Segment builds (handover builds and compactions).
    pub builds: AtomicUsize,
    /// Compactions installed.
    pub compactions: AtomicUsize,
    /// Rewrites (delta prunes) installed.
    pub rewrites: AtomicUsize,
    /// Compaction builds cancelled by GC (asynchronous cancellation, Phase 11).
    pub cancelled_builds: AtomicUsize,
    /// Compaction builds stopped by an authority read error (Phase 13b). The compaction is
    /// retried after a backoff (`rebuild_backoff × 2^(k−1)` after the `k`-th consecutive
    /// failure, clock seam); until then the projection's task step reports no progress.
    pub failed_builds: AtomicUsize,
    /// Column-path scans answered.
    pub column_scans: AtomicUsize,
    /// Column-path scans that merged a non-empty segment with delta rows.
    pub merged_scans: AtomicUsize,
    /// Column-path scans on a segment built by compaction, above its `T0`.
    pub post_compaction_scans: AtomicUsize,
    /// Scans that skipped at least one block by zone map.
    pub pruned_scans: AtomicUsize,
    /// Segment rows hidden by delta tombstones, summed over scans.
    pub hidden_by_tombstone: AtomicUsize,
    /// Rows written into segments by builds and compactions (Phase 7).
    pub rows_built: AtomicUsize,
    /// Time spent building segments, in nanoseconds (Phase 7).
    pub build_nanos: StdAtomicU64,
}

/// What a projection's readers load: one generation of its delta log and the lowest snapshot
/// it answers (`max(T0, last rewrite horizon)`; Phase 11 spec).
pub(crate) struct ProjectionRoot {
    /// The generation (segment, log, runs).
    pub delta: nexdb_column::DeltaRoot,
    /// Lower coverage bound.
    pub lower: Timestamp,
    /// The segment was built by a compaction (statistics).
    pub from_compaction: bool,
}

impl HasLower for ProjectionRoot {
    fn lower(&self) -> Timestamp {
        self.lower
    }
}

/// **Test only:** a hook run with the engine at a fixed point of a swap.
#[cfg(test)]
pub(crate) type Hook = Box<dyn FnMut(&EngineInner) + Send>;

/// **Test only:** deterministic interleaving points of the swap protocol.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Hooks {
    /// Before every chunk of a compaction's segment build (the pin is held).
    pub compaction_chunk: std::sync::Mutex<Option<Hook>>,
    /// After every catch-up round of a generation build.
    pub after_round: std::sync::Mutex<Option<Hook>>,
    /// Before every follower registration attempt.
    pub before_register: std::sync::Mutex<Option<Hook>>,
    /// Between the follower registration and the install.
    pub before_install: std::sync::Mutex<Option<Hook>>,
    /// The next follower append panics.
    pub follower_panic: AtomicBool,
}

#[cfg(test)]
impl Hooks {
    fn run(hook: &std::sync::Mutex<Option<Hook>>, engine: &EngineInner) {
        let mut hook = hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hook) = hook.as_mut() {
            hook(engine);
        }
    }
}

/// What readers, the writer, the task and GC share for one projection.
pub(crate) struct ProjectionShared {
    pub def: ProjectionDef,
    pub types: Vec<DataType>,
    /// Phase 16: the projected columns' defaults (`TableDef::default_of`), for stored rows
    /// too short to hold a column.
    pub defaults: Vec<Value>,
    pub rep: RepShared<ProjectionRoot>,
    /// `Engine::compact` was called; the task compacts at its next step.
    pub compact_requested: AtomicBool,
    /// Set by GC to cancel a compaction build holding the horizon; the build checks it
    /// between chunks (Phase 11 spec, GC, "cancellation").
    pub cancel_build: AtomicBool,
    /// Creation time and timestamp of the running compaction build's pin (GC's cancellation
    /// rule); `None` while no compaction build holds a pin.
    compaction_pin: std::sync::Mutex<Option<(MonoTime, Timestamp)>>,
    /// The pin timestamp of the last cancelled compaction: a forced compaction is not
    /// retried until the version horizon passed it.
    cancelled_at: StdAtomicU64,
    /// Consecutive compaction builds that failed with a read error (reset by a successful
    /// build), and the clock time before which no compaction is attempted (Phase 13b: a
    /// permanent read error must not make the task busy-loop).
    compaction_failures: StdAtomicU64,
    compaction_retry_at: StdAtomicU64,
    /// The next generation number: unique for the projection's lifetime (never restarted by
    /// rebuilds), so a generation build never mistakes another log for its source.
    next_generation: StdAtomicU64,
    #[cfg(test)]
    pub hooks: Hooks,
}

impl ProjectionShared {
    /// A `Registered` projection of `table` with an empty root.
    pub fn new(def: ProjectionDef, table: &TableDef) -> Self {
        let types = def
            .columns
            .iter()
            .map(|c| table.columns[c.index()].data_type)
            .collect();
        let defaults = def
            .columns
            .iter()
            .map(|c| table.default_of(*c).clone())
            .collect();
        Self {
            def,
            types,
            defaults,
            rep: RepShared::new(LockClass::Projection),
            compact_requested: AtomicBool::new(false),
            cancel_build: AtomicBool::new(false),
            compaction_pin: std::sync::Mutex::new(None),
            cancelled_at: StdAtomicU64::new(0),
            compaction_failures: StdAtomicU64::new(0),
            compaction_retry_at: StdAtomicU64::new(0),
            next_generation: StdAtomicU64::new(0),
            #[cfg(test)]
            hooks: Hooks::default(),
        }
    }

    fn rep_id(&self) -> RepId {
        RepId::Projection(self.def.id)
    }

    fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Relaxed)
    }

    fn set_compaction_pin(&self, pin: Option<(MonoTime, Timestamp)>) {
        *self
            .compaction_pin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pin;
    }
}

/// A generation registered beside the live one between follower registration and install.
struct Follower {
    delta: DeltaWriter,
    lower: Timestamp,
    /// `Some(true)` for a compaction; a rewrite keeps the live flag.
    from_compaction: Option<bool>,
}

/// The single writer of an attached projection (commit section; private during a build).
pub(crate) struct ProjectionWriter {
    shared: std::sync::Arc<ProjectionShared>,
    delta: DeltaWriter,
    lower: Timestamp,
    from_compaction: bool,
    /// Generation `g+1` of a swap between follower registration and install.
    follower: Option<Follower>,
    /// A follower whose append panicked, retired at the next publication.
    dropped: Option<DeltaWriter>,
    stats: std::sync::Arc<SyncStats>,
}

impl ProjectionWriter {
    /// A loaded projection's private writer (Phase 14 recovery step 2): generation
    /// `shared.next_generation()` over the segment loaded from its file at `t0 = replay_from`,
    /// an empty delta, `lower = replay_from`. Replay appends to it ([`Self::apply_commit`]);
    /// the engine start attaches it (P4).
    pub(crate) fn loaded(
        shared: std::sync::Arc<ProjectionShared>,
        segment: Segment,
        chunk_entries: usize,
        work_batch: usize,
        stats: std::sync::Arc<SyncStats>,
    ) -> Self {
        let lower = segment.t0();
        let delta = DeltaWriter::new(
            std::sync::Arc::new(segment),
            shared.next_generation(),
            chunk_entries,
            work_batch,
        );
        Self {
            shared,
            delta,
            lower,
            from_compaction: false,
            follower: None,
            dropped: None,
            stats,
        }
    }

    /// Merges the delta's sorted runs by `policy` until none is due (Phase 14 recovery step 4:
    /// replay seals runs without the task that merges them; spec review finding 14-28).
    /// Private: nothing is published. Returns the merges installed.
    pub(crate) fn merge_runs_private(&mut self, policy: nexdb_column::RunMergePolicy) -> usize {
        let mut merges = 0;
        while let Some(merged) = self.delta.root().merge_runs(policy) {
            if !self.delta.install_merged_run(merged) {
                break;
            }
            merges += 1;
        }
        merges
    }

    /// Appends the commit's versions of the projected table to the live generation (the
    /// injection point after half of them), then to the follower under its own
    /// `catch_unwind`: a follower panic drops only the follower (Phase 11 spec, step 4). The
    /// commit-path apply and recovery's replay into a loaded writer (Phase 14 step 3).
    ///
    /// Phase 22: a patch appends its after-image `images[i]` (projected).
    ///
    /// # Errors
    ///
    /// `Unsupported` ("patch in derived replay") for a patch without an image (a record replayed
    /// only for derived components, Phase 22 decision 10), before anything is appended: the
    /// loaded writer is dropped and the projection rebuilt.
    pub(crate) fn apply_commit(
        &mut self,
        c: &nexdb_log::CommitRecord,
        images: &[Option<nexdb_core::Row>],
    ) -> nexdb_core::Result<()> {
        let ts = c.commit_ts;
        // Every version is newer than the generation's segment (a build at `Tb` catches up
        // from `Tb + 1`; a loaded writer replays only records above its `replay_from`).
        debug_assert!(
            ts > self.delta.segment().t0(),
            "{:?}: a commit at {ts} at or below the segment's T0 {}",
            self.shared.rep_id(),
            self.delta.segment().t0()
        );
        let def = &self.shared.def;
        debug_assert_eq!(images.len(), c.mutations.len(), "one image per mutation");
        let mut versions: Vec<(RowId, Option<Vec<Value>>)> = Vec::new();
        for (m, image) in c.mutations.iter().zip(images) {
            if m.table != def.table {
                continue;
            }
            let values = match (&m.op, image) {
                (MutationOp::Put(row), _) | (MutationOp::Patch { .. }, Some(row)) => {
                    Some(project(&def.columns, row))
                }
                (MutationOp::Patch { .. }, None) => {
                    return Err(nexdb_core::Error::Unsupported {
                        message: "patch in derived replay".to_owned(),
                    });
                }
                (MutationOp::Delete, _) => None,
            };
            versions.push((m.row_id, values));
        }
        let seals = self.delta.seal_stats().seals;
        for (i, (row, values)) in versions.iter().enumerate() {
            if i == versions.len() / 2 {
                injection_point();
            }
            self.delta.append(*row, ts, values.as_deref());
        }
        self.stats
            .seals
            .fetch_add(self.delta.seal_stats().seals - seals, Relaxed);
        self.stats.max_seal.fetch_max(
            u64::try_from(self.delta.seal_stats().max_sorted).unwrap_or(u64::MAX),
            Relaxed,
        );
        if let Some(follower) = &mut self.follower {
            #[cfg(test)]
            let inject = self.shared.hooks.follower_panic.swap(false, Relaxed);
            let appended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                #[cfg(test)]
                assert!(!inject, "{}", crate::synchronous::INJECTED_PANIC);
                for (row, values) in &versions {
                    follower.delta.append(*row, ts, values.as_deref());
                }
            }));
            if appended.is_err() {
                self.dropped = self.follower.take().map(|f| f.delta);
                self.stats.followers_dropped.fetch_add(1, Relaxed);
            }
        }
        Ok(())
    }

    fn root(&self) -> Arc<Root<ProjectionRoot>> {
        Arc::new(Root::Live(ProjectionRoot {
            delta: self.delta.root(),
            lower: self.lower,
            from_compaction: self.from_compaction,
        }))
    }
}

/// The projected values of `row`.
pub(crate) fn project(columns: &[ColumnId], row: &Row) -> Vec<Value> {
    let mut out = Vec::with_capacity(columns.len());
    project_into(columns, row, &mut out);
    out
}

/// [`project`] into a reused vector (cleared first).
pub(crate) fn project_into(columns: &[ColumnId], row: &Row, out: &mut Vec<Value>) {
    out.clear();
    // slot: rows of a commit record, of replay or conformed by `Txn` hold every projected slot
    out.extend(columns.iter().map(|c| row.values()[c.index()].clone()));
}

/// Phase 16: [`project_into`] of a stored row (a build's scan): a slot the row is too short to
/// hold reads its default (`defaults[i]` for `columns[i]`).
pub(crate) fn project_stored_into(
    columns: &[ColumnId],
    defaults: &[Value],
    row: &Row,
    out: &mut Vec<Value>,
) {
    out.clear();
    out.extend(
        columns
            .iter()
            .zip(defaults)
            .map(|(c, d)| row.get_or(c.index(), d).clone()),
    );
}

impl SyncWriter for ProjectionWriter {
    fn rep(&self) -> RepId {
        self.shared.rep_id()
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn touches(&self, record: &Record) -> bool {
        match record {
            Record::Commit(c) => c.mutations.iter().any(|m| m.table == self.shared.def.table),
            Record::Catalog(_) => false,
        }
    }

    /// Appends the record's versions of the projected table to the live generation (the
    /// injection point after half of them), then to the follower under its own
    /// `catch_unwind`: a follower panic drops only the follower (Phase 11 spec, step 4).
    fn apply_private(&mut self, record: &Record, images: &[Option<nexdb_core::Row>]) {
        if let Record::Commit(c) = record {
            // The commit path and the handover catch-up have every patch's image.
            self.apply_commit(c, images)
                .expect("a published patch has its after-image");
        }
    }

    fn publish(&mut self, locks: &LockStats, retired: &mut Retired) {
        retired.push(self.shared.rep.root.swap(locks, self.root()));
        if let Some(dropped) = self.dropped.take() {
            retired.push(dropped);
        }
    }

    fn disconnect(&self, locks: &LockStats, retired: &mut Retired) {
        retired.push(self.shared.rep.disconnect(locks));
    }

    fn attach(&mut self, locks: &LockStats, retired: &mut Retired, applied: Timestamp) {
        retired.push(self.shared.rep.attach(locks, self.root(), applied));
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn persists(&self) -> bool {
        true
    }

    /// The live generation as `publish` last published it (`Arc` clones; a follower is not
    /// part of the published root).
    fn persist_root(&self) -> Option<crate::persist::RepRoot> {
        Some(crate::persist::RepRoot::Projection(std::sync::Arc::new(
            ProjectionRoot {
                delta: self.delta.root(),
                lower: self.lower,
                from_compaction: self.from_compaction,
            },
        )))
    }
}

/// How the handover builds a projection: a segment at `Tb` and an empty generation.
pub(crate) struct ProjectionBuild {
    shared: std::sync::Arc<ProjectionShared>,
    stats: std::sync::Arc<SyncStats>,
}

impl SyncBuild for ProjectionBuild {
    fn rep(&self) -> RepId {
        self.shared.rep_id()
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn build(&self, engine: &EngineInner, tb: Timestamp) -> Result<Box<dyn SyncWriter>> {
        let segment = engine
            .build_segment(&self.shared, tb, false)?
            .expect("a handover build is never cancelled");
        let delta = DeltaWriter::new(
            segment,
            self.shared.next_generation(),
            engine.chunk_entries(),
            engine.work_batch(),
        );
        Ok(Box::new(ProjectionWriter {
            shared: self.shared.clone(),
            delta,
            lower: tb,
            from_compaction: false,
            follower: None,
            dropped: None,
            stats: self.stats.clone(),
        }))
    }
}

/// The attached writer of projection `p`, for an install.
fn writer_of(sync: &mut SyncReps, p: ProjectionId) -> Option<&mut ProjectionWriter> {
    sync.get_mut(RepId::Projection(p))?
        .as_any_mut()
        .downcast_mut::<ProjectionWriter>()
}

/// Follower registration attempts of one swap; the last copies the whole remaining tail under
/// the commit section (code review of items 6 and 7, finding 2).
pub(crate) const REGISTRATION_ATTEMPTS: u32 = 3;

/// Run merges one projection task step installs at most.
const MERGES_PER_STEP: usize = 8;

/// Catch-up rounds of one registration attempt before it registers anyway (see
/// [`REGISTRATION_ATTEMPTS`]).
const CATCH_UP_ROUNDS: u32 = 8;

/// The two generation swaps (Phase 11 spec, "Generation swaps").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwapRequest {
    /// Compaction at `T' = max(version horizon, T0)`; `requested` by `Engine::compact`
    /// (re-requested if the swap is abandoned) or forced by the size rule.
    Compact { requested: bool },
    /// Rewrite (delta prune) at the version horizon `H`.
    Rewrite(Timestamp),
}

/// The projection map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Projections = RwLock<BTreeMap<ProjectionId, std::sync::Arc<ProjectionShared>>>;

impl EngineInner {
    /// Entries per delta-log chunk: [`nexdb_column::CHUNK_ENTRIES`], at most `work_batch`
    /// (tests lower it).
    pub(crate) fn chunk_entries(&self) -> usize {
        nexdb_column::CHUNK_ENTRIES.min(self.work_batch())
    }

    /// Builds a segment of the projection from the authority at `ts` (the caller holds a pin
    /// at `ts`), in chunks of `work_batch` rows with no lock held between them. A compaction
    /// (`cancellable`) checks `cancel_build` before every chunk and returns `None` once set.
    ///
    /// # Errors
    ///
    /// An authority read error (Phase 13b): the build stops; nothing was published.
    fn build_segment(
        &self,
        shared: &ProjectionShared,
        ts: Timestamp,
        cancellable: bool,
    ) -> Result<Option<std::sync::Arc<Segment>>> {
        #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": build_nanos only
        let started = std::time::Instant::now();
        let def = &shared.def;
        let authority = self
            .table(def.table)
            .expect("projected table exists")
            .reader
            .clone();
        // Phase 14 item 1: rows stream into the builder chunk by chunk (no row set in memory:
        // the transient heap is one chunk, one projected row and the builder's open block).
        let mut builder = Segment::builder(ts, &shared.types, self.config.block_rows);
        let mut projected: Vec<Value> = Vec::with_capacity(def.columns.len());
        self.debug_assert_readable(ts);
        let mut cursor = authority.scan(
            ts,
            crate::table::RowIdRange::all(),
            crate::table::Projection::Rows,
            None,
        )?;
        loop {
            if cancellable {
                #[cfg(test)]
                Hooks::run(&shared.hooks.compaction_chunk, self);
                if shared.cancel_build.load(StdOrdering::Acquire) {
                    return Ok(None);
                }
            }
            let chunk = cursor.next_chunk(self.work_batch())?;
            for (id, _, row) in &chunk.fetched.into_rows() {
                project_stored_into(&def.columns, &shared.defaults, row, &mut projected);
                builder.push(*id, &projected);
            }
            if !chunk.more {
                break;
            }
        }
        let n = builder.len();
        let segment = std::sync::Arc::new(builder.finish());
        let stats = &self.projection_stats;
        stats.builds.fetch_add(1, Relaxed);
        stats.rows_built.fetch_add(n, Relaxed);
        stats.build_nanos.fetch_add(
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            Relaxed,
        );
        Ok(Some(segment))
    }

    /// One task step of a projection (the caller holds its maintenance mutex): the handover
    /// until attached; then run merges, and a compaction if requested or due. Returns
    /// whether it made progress.
    pub(crate) fn maintain_projection(&self, shared: &std::sync::Arc<ProjectionShared>) -> bool {
        if shared.rep.lifecycle() != RepLifecycle::Attached {
            let build = ProjectionBuild {
                shared: shared.clone(),
                stats: self.sync_stats.clone(),
            };
            return self.handover_step(&build) == crate::executor::Step::Progress;
        }
        let mut progress = self.merge_projection_runs(shared);
        if self.compaction_backing_off(shared) {
            // After a failed build (a read error): a request stays pending until the backoff
            // ends, and the step reports only its merges, so a permanent error never makes
            // the task loop on `Progress`.
            return progress;
        }
        let requested = shared.compact_requested.swap(false, StdOrdering::AcqRel);
        if requested || self.compaction_due(shared) {
            self.swap_projection(shared, SwapRequest::Compact { requested });
            // A build that just failed made no progress (its backoff started).
            progress |= !self.compaction_backing_off(shared);
        }
        progress
    }

    /// Whether a compaction waits for the backoff of its last failed build.
    fn compaction_backing_off(&self, shared: &ProjectionShared) -> bool {
        self.clock().now().0 < shared.compaction_retry_at.load(Relaxed)
    }

    /// A compaction build failed with a read error: the `k`-th consecutive failure delays the
    /// next attempt by `rebuild_backoff × 2^(k−1)` (as rebuilds, without a terminal state:
    /// compaction is optional work and the projection keeps answering from its delta).
    fn compaction_failed(&self, shared: &ProjectionShared) {
        self.projection_stats.failed_builds.fetch_add(1, Relaxed);
        let k = shared.compaction_failures.fetch_add(1, Relaxed) + 1;
        let shift = u32::try_from(k - 1).unwrap_or(u32::MAX).min(20);
        let backoff = self.config.rebuild_backoff.saturating_mul(1u32 << shift);
        let at = self.clock().now().saturating_add(backoff);
        shared.compaction_retry_at.store(at.0, Relaxed);
    }

    /// The forced-compaction rule (Phase 11 spec): the delta holds more than
    /// `max(compaction_threshold, segment rows / 8)` entries and at least half of them are at
    /// or below the version horizon (and the horizon passed the last cancelled compaction).
    fn compaction_due(&self, shared: &ProjectionShared) -> bool {
        let Some(root) = shared.rep.attached_root(&self.locks) else {
            return false;
        };
        let len = root.delta.version_count();
        if len
            <= self
                .config
                .compaction_threshold
                .max(root.delta.segment.len() / 8)
        {
            return false;
        }
        let horizon = self.registry.horizon(&self.visible_ts);
        horizon.get() > shared.cancelled_at.load(Relaxed)
            && root.delta.entries_at_or_below(horizon) >= len / 2
    }

    /// Merges sorted runs by the tiered policy, one merge at a time (outside every lock), each
    /// installed in O(runs) under the commit section. Returns whether one was installed.
    fn merge_projection_runs(&self, shared: &ProjectionShared) -> bool {
        let mut progress = false;
        // At most `MERGES_PER_STEP` per task step: under sustained writes new runs keep
        // arriving, and an unbounded loop would starve the step's compaction (found by the
        // strengthened saturation test, code review of items 6 and 7, finding 2).
        for _ in 0..MERGES_PER_STEP {
            let Some(root) = shared.rep.attached_root(&self.locks) else {
                return progress;
            };
            let Some(merged) = root.delta.merge_runs(self.config.run_merge_policy) else {
                return progress;
            };
            drop(root);
            let inputs = u64::try_from(merged.inputs()).unwrap_or(u64::MAX);
            let tier = usize::try_from(merged.tier()).unwrap_or(usize::MAX).min(7);
            // Maintenance priority, as follower registrations (code review of items 6 and 7,
            // finding 2): the install cannot starve behind the unfair commit mutex.
            let Some(mut section) = self.maintenance_section() else {
                return progress;
            };
            let mut retired = Retired::default();
            let installed = writer_of(&mut section.sync, shared.def.id).is_some_and(|w| {
                let installed = w.delta.install_merged_run(merged);
                if installed {
                    w.publish(&self.locks, &mut retired);
                }
                installed
            });
            section.sync.retired.push(retired);
            drop(section);
            if !installed {
                return progress;
            }
            self.sync_stats.run_merges.fetch_add(1, Relaxed);
            self.sync_stats.run_merges_by_tier[tier].fetch_add(1, Relaxed);
            self.sync_stats.max_run_install.fetch_max(inputs, Relaxed);
            progress = true;
        }
        progress
    }

    /// One generation swap (Phase 11 spec, "Generation swaps", steps 1–5; the caller holds
    /// the projection's maintenance mutex): build the next generation outside every lock,
    /// catch up until the last round copied ≤ N entries, register it as a follower under the
    /// commit section (≤ N entries copied, maintenance priority; retried while more are
    /// behind), then install it in O(1) in the next section. Returns whether it installed.
    pub(crate) fn swap_projection(
        &self,
        shared: &std::sync::Arc<ProjectionShared>,
        request: SwapRequest,
    ) -> bool {
        let n = self.work_batch();
        let epoch = shared.rep.epoch();
        let stats = &self.sync_stats;
        let abandon = |requested: bool| {
            stats.swaps_abandoned.fetch_add(1, Relaxed);
            if requested {
                shared.compact_requested.store(true, StdOrdering::Release);
            }
            false
        };
        let requested = matches!(request, SwapRequest::Compact { requested: true });
        let Some(root0) = shared.rep.attached_root(&self.locks) else {
            return abandon(requested);
        };
        // 1. The new generation's segment and bounds.
        let (kind, horizon, lower, from_compaction) = match request {
            SwapRequest::Compact { .. } => {
                shared.cancel_build.store(false, StdOrdering::Release);
                let pin = SnapshotRegistry::pin_at_or_above_horizon(
                    &self.registry,
                    root0.delta.segment.t0(),
                    &self.visible_ts,
                    PinKind::Maintenance(MaintenancePurpose::Compaction),
                    self.clock(),
                );
                let t = pin.ts();
                shared.set_compaction_pin(Some((pin.created(), t)));
                let segment = self.build_segment(shared, t, true);
                shared.set_compaction_pin(None);
                drop(pin);
                let segment = match segment {
                    Ok(segment) => segment,
                    // A read error (Phase 13b): optional work, abandoned and requested again.
                    Err(_) => {
                        self.compaction_failed(shared);
                        return abandon(requested);
                    }
                };
                shared.compaction_failures.store(0, Relaxed);
                let Some(segment) = segment else {
                    // Cancelled by GC: optional work, requested again later.
                    shared.cancelled_at.fetch_max(t.get(), Relaxed);
                    self.projection_stats.cancelled_builds.fetch_add(1, Relaxed);
                    stats.swaps_abandoned.fetch_add(1, Relaxed);
                    return false;
                };
                (
                    SwapKind::Compact { segment },
                    t,
                    t.max(root0.lower),
                    Some(true),
                )
            }
            SwapRequest::Rewrite(h) => (SwapKind::Rewrite, h, root0.lower.max(h), None),
        };
        // 2. Copy the retained entries of the current root.
        let mut build =
            GenerationBuild::start(&root0.delta, horizon, kind, shared.next_generation(), n);
        drop(root0);
        let mut rounds = 0u64;
        let mut attempts = 0u32;
        let tail = loop {
            // 3. Catch up outside the section until a round copied at most N entries. No
            // commit-section step between rounds (a run-merge install there could wait long
            // on the unfair commit mutex while the gap grows); merges resume after the swap.
            let mut attempt_rounds = 0u32;
            loop {
                if shared.rep.epoch() != epoch {
                    return abandon(requested);
                }
                let Some(root) = shared.rep.attached_root(&self.locks) else {
                    return abandon(requested);
                };
                let Ok(copied) = build.catch_up(&root.delta) else {
                    return abandon(requested);
                };
                drop(root);
                rounds += 1;
                #[cfg(test)]
                Hooks::run(&shared.hooks.after_round, self);
                attempt_rounds += 1;
                // Also stop after `CATCH_UP_ROUNDS` rounds: when more than N entries arrive
                // during every round (multi-row commits), the gap never falls to N, and the
                // registration's last attempt copies what is left (code review of items 6
                // and 7, finding 2).
                if copied <= n || attempt_rounds >= CATCH_UP_ROUNDS {
                    break;
                }
                std::thread::yield_now();
            }
            // 4. Register the follower under the commit section.
            #[cfg(test)]
            Hooks::run(&shared.hooks.before_register, self);
            let Some(mut section) = self.maintenance_section() else {
                return false; // poisoned
            };
            let Some(w) = writer_of(&mut section.sync, shared.def.id) else {
                drop(section);
                return abandon(requested);
            };
            if shared.rep.epoch() != epoch {
                drop(section);
                return abandon(requested);
            }
            attempts += 1;
            match build.remaining(&w.delta) {
                Err(_) => {
                    drop(section);
                    return abandon(requested);
                }
                // After `REGISTRATION_ATTEMPTS - 1` attempts found more than N entries behind
                // (commits already queued behind the waiting install can hold far more than N
                // entries), the last attempt copies the whole remaining tail under the section
                // so the swap cannot retry forever (code review of items 6 and 7, finding 2);
                // its size is recorded apart (`max_forced_tail`).
                Ok(behind) if behind > n && attempts < REGISTRATION_ATTEMPTS => {
                    drop(section);
                    stats.registration_retries.fetch_add(1, Relaxed);
                }
                Ok(behind) => {
                    if behind > n {
                        stats.forced_registrations.fetch_add(1, Relaxed);
                        stats
                            .max_forced_tail
                            .fetch_max(u64::try_from(behind).unwrap_or(u64::MAX), Relaxed);
                    }
                    let Ok(delta) = build.into_follower(&w.delta) else {
                        drop(section);
                        return abandon(requested);
                    };
                    w.follower = Some(Follower {
                        delta,
                        lower,
                        from_compaction,
                    });
                    break behind;
                }
            }
        };
        // A follower is registered until the install below (latency windows).
        let _episode = Episode::start(stats);
        stats.follower_registrations.fetch_add(1, Relaxed);
        stats
            .max_registration_attempts
            .fetch_max(u64::from(attempts), Relaxed);
        stats
            .max_follower_tail
            .fetch_max(u64::try_from(tail).unwrap_or(u64::MAX), Relaxed);
        stats.swap_rounds.fetch_add(rounds, Relaxed);
        stats.max_swap_rounds.fetch_max(rounds, Relaxed);
        #[cfg(test)]
        Hooks::run(&shared.hooks.before_install, self);
        // 5. Install: the follower becomes the live generation (O(1)).
        let Some(mut section) = self.maintenance_section() else {
            return false; // poisoned
        };
        let mut retired = Retired::default();
        let installed = match writer_of(&mut section.sync, shared.def.id) {
            // Disconnected or rebuilt: the follower went with the writer.
            None => false,
            Some(_) if shared.rep.epoch() != epoch => false,
            Some(w) => match w.follower.take() {
                None => false, // its append panicked: dropped (counted by the writer)
                Some(f) => {
                    retired.push(std::mem::replace(&mut w.delta, f.delta));
                    w.lower = f.lower;
                    if let Some(c) = f.from_compaction {
                        w.from_compaction = c;
                    }
                    w.publish(&self.locks, &mut retired);
                    true
                }
            },
        };
        section.sync.retired.push(retired);
        drop(section);
        if !installed {
            return abandon(requested);
        }
        stats.swaps.fetch_add(1, Relaxed);
        let counter = match request {
            SwapRequest::Compact { .. } => &self.projection_stats.compactions,
            SwapRequest::Rewrite(_) => &self.projection_stats.rewrites,
        };
        counter.fetch_add(1, Relaxed);
        true
    }

    /// GC's projection step at `horizon` (Phase 11 spec, GC): a rewrite of every attached
    /// projection whose delta holds at least `max(N, len / 2)` entries a rewrite at `horizon`
    /// would drop ([`nexdb_column::DeltaRoot::reclaimable_at`]); a projection whose task is
    /// busy (maintenance mutex, `try_lock`) is skipped until the next pass.
    pub(crate) fn prune_projections(&self, horizon: Timestamp) {
        let n = self.work_batch();
        for shared in self.projection_states() {
            let Some(mutex) = self.rep_mutex(shared.rep_id()) else {
                continue;
            };
            let _guard = match mutex.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };
            let due = shared.rep.attached_root(&self.locks).is_some_and(|root| {
                let len = root.delta.version_count();
                len > 0 && root.delta.reclaimable_at(horizon) >= n.max(len / 2)
            });
            if due {
                self.swap_projection(&shared, SwapRequest::Rewrite(horizon));
            }
        }
    }

    /// Cancels every running compaction build whose pin satisfies `cancel(pin age, pin ts)`
    /// by setting its `cancel_build` flag (asynchronous: the build drops its pin at its next
    /// chunk boundary, and the horizon advances on the next GC pass; Phase 11 spec, GC). Counts
    /// and returns only `false → true` transitions.
    pub(crate) fn cancel_compactions(
        &self,
        cancel: impl Fn(std::time::Duration, Timestamp) -> bool,
    ) -> u64 {
        let now = self.clock().now();
        let n = self
            .projection_states()
            .iter()
            .filter(|shared| {
                let pin = shared
                    .compaction_pin
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pin.is_some_and(|(created, ts)| cancel(now.saturating_since(created), ts))
                    && !shared.cancel_build.swap(true, StdOrdering::AcqRel)
            })
            .count() as u64;
        self.retention.cancelled_compactions.fetch_add(n, Relaxed);
        n
    }

    /// Requests a compaction of `p` (its task performs it). A compaction cancelled by GC
    /// must be requested again.
    pub(crate) fn request_compaction(&self, p: ProjectionId) {
        if let Some(shared) = self.projection_state(p) {
            shared.compact_requested.store(true, StdOrdering::Release);
        }
    }

    pub(crate) fn projection_states(&self) -> Vec<std::sync::Arc<ProjectionShared>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.projections).values().cloned().collect()
    }

    pub(crate) fn projection_state(
        &self,
        p: ProjectionId,
    ) -> Option<std::sync::Arc<ProjectionShared>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.projections).get(&p).cloned()
    }

    /// A projection's coverage `[lower, visible_ts]` while attached (`None` inside otherwise);
    /// `None` for an unknown projection.
    pub(crate) fn projection_interval(&self, p: ProjectionId) -> Option<Option<SnapshotInterval>> {
        let visible = self.visible_ts();
        Some(self.projection_state(p)?.rep.coverage(&self.locks, visible))
    }

    /// Sorted runs and unsealed tail entries of a projection's delta log (measurements; `(0,
    /// 0)` while not attached; `None` for an unknown projection).
    pub fn projection_delta_runs(&self, p: ProjectionId) -> Option<(usize, usize)> {
        let shared = self.projection_state(p)?;
        Some(
            shared
                .rep
                .attached_root(&self.locks)
                .map_or((0, 0), |root| {
                    (root.delta.run_tiers().len(), root.delta.tail_len())
                }),
        )
    }
}

/// Projection read paths of [`Txn`]: one root load, no lock held while reading.
impl Txn<'_> {
    /// Resolves and validates a projection scan: projection in the snapshot's catalog, then the
    /// filter column (must be projected) and its type.
    fn projection_query(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<(ProjectionDef, Vec<DataType>, Option<usize>)> {
        let store = &*self.catalog;
        let def = store
            .catalog
            .projection_def(self.snapshot.catalog_version, p)?
            .clone();
        let table = store
            .catalog
            .table_def(self.snapshot.catalog_version, def.table)?;
        let types = def
            .columns
            .iter()
            .map(|c| table.columns[c.index()].data_type)
            .collect();
        let position = match filter {
            None => None,
            Some(f) => {
                let pos = def
                    .columns
                    .iter()
                    .position(|c| *c == f.column)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "filter column is not in the projection".to_owned(),
                    })?;
                f.validate(table.columns[f.column.index()].data_type)?;
                Some(pos)
            }
        };
        Ok((def, types, position))
    }

    /// The write-set overlay for projected rows: own rows of the table are removed, then own
    /// inserted and updated rows are added projected and filtered.
    fn overlay_projected(
        &self,
        def: &ProjectionDef,
        rows: Vec<(RowId, Vec<Value>)>,
        filter: Option<(usize, &ValueRange)>,
    ) -> Vec<(RowId, Vec<Value>)> {
        let mut out: BTreeMap<RowId, Vec<Value>> = rows.into_iter().collect();
        for ((t, id), op) in &self.writes {
            if *t != def.table {
                continue;
            }
            out.remove(id);
            if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) = op {
                let values = project(&def.columns, row);
                if filter.is_none_or(|(c, f)| f.matches(&values[c])) {
                    out.insert(*id, values);
                }
            }
        }
        out.into_iter().collect()
    }

    /// The transaction's own writes to the projection's table, projected (Phase 7b spec).
    fn projected_overlay(&self, def: &ProjectionDef) -> Overlay {
        self.writes
            .range((def.table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == def.table)
            .map(|((_, id), op)| {
                let values = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        Some(project(&def.columns, row))
                    }
                    WriteOp::Delete(..) => None,
                };
                (*id, values)
            })
            .collect()
    }

    /// Projection scan through the column path (ADR 0007); `NotCovered` if the projection cannot
    /// answer this snapshot (after the bounded re-attach wait). Rows in `RowId` order, with the
    /// write-set overlay.
    pub(crate) fn scan_projection_unguarded(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, _, position) = self.projection_query(p, filter)?;
        let all: Vec<usize> = (0..def.columns.len()).collect();
        self.scan_positions(p, &def, &all, position.zip(filter), true)
    }

    /// [`Txn::scan_projection`] returning only `columns` (projected columns, in this order;
    /// Phase 7b spec, "Transaction API"); only they are decoded. `wait`: a forced query waits
    /// for a projection being rebuilt after a failure (Phase 11 spec, "Queries during a
    /// rebuild"); the automatic planner does not.
    pub(crate) fn scan_projection_columns_unguarded(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
        wait: bool,
    ) -> Result<Batch> {
        let (def, _, position) = self.projection_query(p, filter)?;
        let positions = columns
            .iter()
            .map(|c| {
                def.columns
                    .iter()
                    .position(|x| x == c)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "column is not in the projection".to_owned(),
                    })
            })
            .collect::<Result<Vec<usize>>>()?;
        self.scan_positions(p, &def, &positions, position.zip(filter), wait)
    }

    fn scan_positions(
        &self,
        p: ProjectionId,
        def: &ProjectionDef,
        positions: &[usize],
        filter: Option<(usize, &ValueRange)>,
        wait: bool,
    ) -> Result<Batch> {
        let overlay = self.projected_overlay(def);
        let ts = self.snapshot.read_ts;
        // Phase 23 (ADR 0030 decision 7): dropped since the snapshot's catalog: `NotCovered`.
        let shared = self.engine.projection_state(p).ok_or(Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage: None,
        })?;
        let engine = self.engine;
        let covered = if wait {
            shared.rep.covered_or_wait(
                &engine.locks,
                ts,
                engine.clock(),
                engine.config.reattach_wait,
            )
        } else {
            shared.rep.covered(&engine.locks, ts)
        };
        let root = covered.map_err(|coverage| Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage,
        })?;
        let (batch, stats) = root.delta.merge_scan(ts, positions, filter, &overlay);
        let counters = &engine.projection_stats;
        counters.column_scans.fetch_add(1, Relaxed);
        let segment = &root.delta.segment;
        if !segment.is_empty() && stats.delta_rows > 0 {
            counters.merged_scans.fetch_add(1, Relaxed);
        }
        if root.from_compaction && ts > segment.t0() {
            counters.post_compaction_scans.fetch_add(1, Relaxed);
        }
        if stats.pruned_blocks > 0 {
            counters.pruned_scans.fetch_add(1, Relaxed);
        }
        counters
            .hidden_by_tombstone
            .fetch_add(stats.hidden_by_tombstone, Relaxed);
        Ok(batch)
    }

    /// The projection scan computed from the row store: the reference and fallback path.
    pub(crate) fn scan_projected_unguarded(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, types, position) = self.projection_query(p, filter)?;
        let rows: Vec<(RowId, Vec<Value>)> = self
            .scan_committed(&*self.reader_of(def.table), def.table)?
            .into_iter()
            .map(|(id, row)| (id, project(&def.columns, &row)))
            .filter(|(_, values)| {
                position
                    .zip(filter)
                    .is_none_or(|(c, f)| f.matches(&values[c]))
            })
            .collect();
        Ok(Batch::from_rows(
            &types,
            self.overlay_projected(&def, rows, position.zip(filter)),
        ))
    }

    /// Values of `ids` from the first projection that covers `read_ts`; `None` if none does
    /// (or, counted in `fetch_fallbacks`, if the projection lacks a row).
    pub(crate) fn fetch_from_projections(
        &self,
        projections: &[ProjectionDef],
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Option<Batch> {
        let ts = self.snapshot.read_ts;
        let stats = &self.engine.index_stats;
        for p in projections {
            let Some(shared) = self.engine.projection_state(p.id) else {
                continue;
            };
            let Ok(root) = shared.rep.covered(&self.engine.locks, ts) else {
                continue;
            };
            let positions: Vec<usize> = columns
                .iter()
                .map(|c| p.columns.iter().position(|x| x == c).expect("projected"))
                .collect();
            return match root.delta.fetch(ts, ids, &positions) {
                Some(batch) => {
                    stats.projection_fetches.fetch_add(1, Relaxed);
                    Some(batch)
                }
                None => {
                    debug_assert!(false, "projection {} lacks an index row", p.id);
                    stats.fetch_fallbacks.fetch_add(1, Relaxed);
                    None
                }
            };
        }
        None
    }

    /// Whether projection `p` covers the snapshot now, without waiting (the test a bitmap
    /// scan makes before fetching from a projection; Phase 24 review of items 9–10, M1: the
    /// planner keys its fraction on it).
    pub fn projection_covers(&self, p: ProjectionId) -> bool {
        self.engine.projection_state(p).is_some_and(|shared| {
            shared
                .rep
                .covered(&self.engine.locks, self.snapshot.read_ts)
                .is_ok()
        })
    }
}

#[cfg(all(test, not(loom)))]
#[path = "projection_tests.rs"]
mod tests;

#[cfg(all(test, loom))]
#[path = "projection_loom.rs"]
pub(crate) mod loom_tests;
