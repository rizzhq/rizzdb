//! The `flush` mutex: the in-progress flush, the uninstalled flushes and the idle marks.

use rizzdb_core::FxSet;

use rizzdb_core::{Result, Timestamp};
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::{FlushJob, KeyLogRoot, Origin, RunOptions, Tree, TreeActivity};

use crate::authority::ManifestMutex;
use rizzdb_sync::clock::MonoTime;
use rizzdb_sync::locks::rank;
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, LsmRoot};

/// A flush installed in memory only (flush step 0, a replay spill): its runs are in the
/// `Version` and named by the table's next install.
#[derive(Clone, Debug)]
pub(super) struct Uninstalled {
    pub(super) freeze_ts: Timestamp,
    /// The flush's runs, one per tree that had entries.
    pub(super) runs: Vec<(Tree, RunRef)>,
}

impl Uninstalled {
    /// All runs of `tree` written by this flush/chunked install, oldest first.
    pub(super) fn runs_of(&self, tree: Tree) -> impl DoubleEndedIterator<Item = &RunRef> {
        self.runs
            .iter()
            .filter(move |(t, _)| *t == tree)
            .map(|(_, r)| r)
    }
}

#[derive(Debug)]
struct ActiveFlush {
    token: u64,
    job: FlushJob,
    _guard: rizzdb_core::MemoryGuard,
    _consumer: rizzdb_core::ConsumerGuard,
}

/// The in-progress flush (behind the `flush` mutex; review 13b-10): whoever holds the mutex
/// continues it.
#[derive(Debug)]
pub(super) struct FlushState {
    job: Option<ActiveFlush>,
    /// Consecutive failed attempts: the storage task and helpers back off
    /// (`backoff × 2^(k−1)`).
    failures: u32,
    /// The storage task retries no earlier (clock seam), nor does a stalled committer's help
    /// (`EngineInner::admit_storage`).
    retry_at: MonoTime,
    retire: rizzdb_log::checkpoint::RetireQueue,
}

impl FlushState {
    pub(super) fn new(retire: rizzdb_log::checkpoint::RetireQueue) -> Self {
        Self {
            job: None,
            failures: 0,
            retry_at: MonoTime::default(),
            retire,
        }
    }
}

impl Drop for FlushState {
    fn drop(&mut self) {
        if let Some(mut active) = self.job.take() {
            self.retire.retire_all(
                active
                    .job
                    .take_files()
                    .into_iter()
                    .map(|id| (id, rizzdb_log::files::FileKind::Run)),
            );
        }
    }
}

/// The idle marks of a table's trees (docs/internals/storage-and-wal.md; behind `LsmAuthority::flush_marks`).
#[derive(Debug, Default)]
pub(super) struct IdleMarks {
    /// Per tree, the WAL append counter at its last run-writing flush install (absent: 0).
    flushed: rizzdb_core::FxMap<Tree, u64>,
    /// The trees an explicit
    /// `Engine::checkpoint_flushing` marked idle. Such a tree counts as idle without the
    /// volume interval and the cost limit until its next run-writing flush, its next write
    /// (the traffic flag, seen by its next pick) or its next idle push-down from level 0,
    /// which consumes the mark: one bypass per explicit checkpoint.
    pub(super) explicit: FxSet<Tree>,
}

/// `backoff × 2^(failures − 1)` after `now`.
pub fn retry_after(now: MonoTime, backoff: std::time::Duration, failures: u32) -> MonoTime {
    let factor = 1u32 << failures.saturating_sub(1).min(16);
    now.saturating_add(backoff.saturating_mul(factor))
}

/// What one flush step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushStep {
    /// No frozen memtable (or, for a task step, the flush backs off).
    Nothing,
    /// A task step (`Engine::settle`) found the flush mutex held by another
    /// holder, who runs the flush.
    Busy,
    /// One bounded step of the oldest frozen memtable's flush.
    Stepped,
    /// The flush finished and installed (durably or in memory).
    Installed,
}

impl LsmAuthority {
    /// Effective cluster buffer size scaled dynamically across active `MaintenanceRecovery`
    /// consumers (`ADR-0113`).
    pub(super) fn effective_cluster_bytes(&self) -> usize {
        let fair = self
            .env
            .memory
            .fair_budget(rizzdb_core::MemoryClass::MaintenanceRecovery, 16 << 10);
        if fair == u64::MAX {
            self.config.cluster_bytes
        } else {
            let cap = usize::try_from(fair).unwrap_or(usize::MAX);
            self.config.cluster_bytes.min(cap).max(1)
        }
    }

    /// Shrinks an optional column-run `cluster_bytes` reservation so concurrent background flushes
    /// and compactions leave shared `MaintenanceRecovery` headroom (`min(share / 8, 512 KiB)`)
    /// for foreground derived-index builds and segment merges (`ADR-0113`).
    pub(super) fn shrink_column_cluster_for_headroom(
        &self,
        cluster_bytes: usize,
        min_cluster: u64,
        fixed_bytes: u64,
    ) -> usize {
        let share = self
            .env
            .memory
            .share(rizzdb_core::MemoryClass::MaintenanceRecovery);
        if share == u64::MAX {
            return cluster_bytes;
        }
        let headroom = (share / 8).min(512 << 10);
        let rem = self
            .env
            .memory
            .remaining(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let avail = rem.saturating_sub(headroom).saturating_sub(fixed_bytes);
        if avail >= min_cluster && (cluster_bytes as u64) > avail {
            usize::try_from(avail).unwrap_or(cluster_bytes).max(1)
        } else {
            cluster_bytes
        }
    }

    /// After recovery's re-persist (or at creation): flush installs of a table with an entry
    /// are durable from now on. Before it (replay spills, the re-persist's own flushes) every
    /// flush is installed in memory and named by the re-persist (no manifest mid-replay).
    pub fn start_storage(&self) {
        self.storage.store(true, Ordering::Release);
    }

    /// The run options of a flush, spill or backfill: the shallow group bounds (compactions
    /// pick theirs by output level, [`Self::group_bounds`]).
    pub(super) fn tuning_options(&self, origin: Origin, format: &BlockFormat) -> RunOptions {
        let [shallow, _] = self.group_bounds();
        RunOptions {
            block_bytes: self.config.block_bytes.max(1),
            bloom_bits_per_key: self.config.bloom_bits_per_key,
            origin,
            format: format.clone(),
            compression: rizzdb_lsm::run::BlockCompression::Lz4,
            group_entries: shallow.group_entries,
            group_bytes: shallow.group_bytes,
            max_group_entries: shallow.max_group_entries,
            max_group_bytes: shallow.max_group_bytes,
            cluster_bytes: self.effective_cluster_bytes(),
        }
    }

    /// Marks the table's storage task dead (it panicked): committers help from now on.
    pub fn mark_task_dead(&self) {
        self.task_dead.store(true, Ordering::Release);
    }

    /// Marks that the table has new storage work (a freeze or an install) for its task.
    pub fn note_storage_news(&self) {
        self.storage_news.store(true, Ordering::Release);
    }

    /// Takes the new-work mark (`true` once per mark; one load while unset).
    pub fn take_storage_news(&self) -> bool {
        self.storage_news.load(Ordering::Acquire) && self.storage_news.swap(false, Ordering::AcqRel)
    }

    /// Whether the table's storage task panicked.
    pub fn task_dead(&self) -> bool {
        self.task_dead.load(Ordering::Acquire)
    }

    /// Whether storage work may run (after recovery's re-persist; review 13b-3.2).
    pub fn storage_started(&self) -> bool {
        self.storage.load(Ordering::Acquire)
    }

    /// Flushes the oldest frozen memtable to completion and installs it (step 4 if the table
    /// has an entry and storage runs, else in memory, step 0). Returns whether there was one.
    ///
    /// # Errors
    ///
    /// The flush's I/O errors and install errors; the outputs are retired and the memtable
    /// stays frozen (step 5).
    pub fn flush_oldest(&self, manifest: &ManifestMutex) -> Result<bool> {
        let mut state = self.flush.lock();
        self.flush_locked(&mut state, manifest)
    }

    /// One step of the oldest frozen memtable's flush (storage step 1): at most one block
    /// written, or the install once the job is done. A **task**
    /// step (`task`) skips the flush while another holder has the `flush` mutex (it continues
    /// the same shared flush) or while a failed flush backs off (`backoff × 2^(k−1)`, clock
    /// seam); a helper's step waits for the mutex and ignores the backoff (its error goes to
    /// the committer).
    ///
    /// # Errors
    ///
    /// The flush's I/O and install errors (outputs retired, memtable still frozen).
    pub fn flush_step(&self, manifest: &ManifestMutex, task: bool) -> Result<FlushStep> {
        let mut state = if task {
            let Some(g) = self.flush.try_lock() else {
                return Ok(FlushStep::Busy);
            };
            g
        } else {
            self.flush.lock()
        };
        if task && state.failures > 0 && self.env.clock.now() < state.retry_at {
            return Ok(FlushStep::Nothing);
        }
        self.flush_step_locked(&mut state, manifest, task, false)
    }

    /// When the failed flush may be retried (clock seam), or `None` after a success.
    pub fn flush_retry_at(&self) -> Option<MonoTime> {
        let state = self.flush.lock();
        (state.failures > 0).then_some(state.retry_at)
    }

    /// Non-blocking read of [`Self::flush_retry_at`] for writer slowdown admission: returns `None`
    /// when a flush is actively holding `self.flush` (not parked in error backoff).
    pub fn try_flush_retry_at(&self) -> Option<MonoTime> {
        let state = self.flush.try_lock()?;
        (state.failures > 0).then_some(state.retry_at)
    }

    /// Replay spill: spills every frozen memtable to runs installed in memory
    /// (named by the re-persist), if `allowed` (the pre-replay lease has ids left); else the
    /// memtables stay frozen and the skip is counted.
    pub fn spill(&self, manifest: &ManifestMutex, allowed: &dyn Fn() -> bool) -> Result<()> {
        // The lease is checked before every flush (review of 13b item 5): a spill never
        // extends the lease mid-replay.
        while !self.load().frozen.is_empty() {
            if !allowed() {
                self.spills_skipped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            self.flush_oldest(manifest)?;
        }
        Ok(())
    }

    /// Drives the oldest frozen memtable's flush to its install (`flush` mutex held).
    pub(super) fn flush_locked(
        &self,
        state: &mut FlushState,
        manifest: &ManifestMutex,
    ) -> Result<bool> {
        self.flush_locked_with(state, manifest, false)
    }

    /// Drives the oldest frozen memtable's flush to its install without failing on simulated
    /// bounded-path allocation failure (`fail_allocations`), used by post-WAL-sequence chunked L0
    /// publish where aborting the pre-commit drain would poison the engine.
    pub(super) fn flush_locked_mandatory(
        &self,
        state: &mut FlushState,
        manifest: &ManifestMutex,
    ) -> Result<bool> {
        self.flush_locked_with(state, manifest, true)
    }

    fn flush_locked_with(
        &self,
        state: &mut FlushState,
        manifest: &ManifestMutex,
        mandatory_progress: bool,
    ) -> Result<bool> {
        loop {
            match self.flush_step_locked(state, manifest, false, mandatory_progress)? {
                FlushStep::Nothing | FlushStep::Busy => return Ok(false),
                FlushStep::Stepped => {}
                FlushStep::Installed => return Ok(true),
            }
        }
    }

    /// Counts a failed flush attempt (step 5) and sets its backoff.
    fn flush_failed(&self, state: &mut FlushState) {
        state.failures = state.failures.saturating_add(1);
        state.retry_at = retry_after(self.env.clock.now(), self.env.backoff, state.failures);
        self.env
            .counters
            .flush_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    /// One step of the shared in-progress flush of the oldest frozen memtable (`flush` mutex
    /// held; review 13b-10): continue it, or start it, or install it once done.
    fn flush_step_locked(
        &self,
        state: &mut FlushState,
        manifest: &ManifestMutex,
        task: bool,
        mandatory_progress: bool,
    ) -> Result<FlushStep> {
        rizzdb_sync::locks::assert_held(rank::STORAGE_MAINT, "flush_step_locked");
        let root = self.load();
        let Some(f) = root.frozen.last().cloned() else {
            return Ok(FlushStep::Nothing);
        };
        drop(root);
        if state.job.as_ref().is_some_and(|j| j.token != f.token) {
            // Engine bug: the in-progress flush is not of the oldest frozen memtable.
            debug_assert!(false, "engine bug: a flush of a memtable no longer frozen");
            if let Some(mut active) = state.job.take() {
                self.retire(active.job.take_files());
            }
        }
        if state.job.is_none() {
            let origin = if self.storage.load(Ordering::Acquire) && !f.spill_only {
                // The install raises `replay_from` to `freeze_ts`, which an apply
                // freeze may have taken at a not yet durable `Async` commit.
                if let Err(e) = self.env.make_durable(f.freeze_ts) {
                    self.flush_failed(state);
                    return Err(e);
                }
                Origin::Flush
            } else {
                Origin::Spill
            };
            let h = Timestamp::new(self.lower.load(Ordering::Acquire));
            // Use the memtable's own schema (a later `ADD` does not reach its rows).
            // A dropped index's log in a frozen memtable is not flushed.
            let attached = self.index_trees();
            let logs: Vec<(Tree, &KeyLogRoot)> = f
                .mem
                .logs
                .iter()
                .filter(|(t, _)| !matches!(t, Tree::Index(_)) || attached.contains(t))
                .map(|(t, l)| (*t, l))
                .collect();
            let consumer = self
                .env
                .memory
                .register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
            let mut opts = self.tuning_options(origin, &f.schema.format);
            let min_cluster = (self.config.block_bytes as u64).max(16 << 10);
            if matches!(opts.format, BlockFormat::Columns(_)) {
                let input_bound = (f.mem.bytes as u64).saturating_mul(2).max(min_cluster);
                opts.cluster_bytes = opts
                    .cluster_bytes
                    .min(usize::try_from(input_bound).unwrap_or(usize::MAX))
                    .max(1);
                if origin != Origin::Spill {
                    opts.cluster_bytes =
                        self.shrink_column_cluster_for_headroom(opts.cluster_bytes, min_cluster, 0);
                }
            }
            let reserve_bytes = match opts.format {
                BlockFormat::Columns(_) => opts.cluster_bytes as u64,
                BlockFormat::Entries => (opts.block_bytes as u64).saturating_mul(4),
            };
            let guard = if origin == Origin::Spill {
                // mem-mandatory: startup WAL replay spill runs while replay_guard holds MaintenanceRecovery
                self.env
                    .memory
                    .reserve_mandatory(rizzdb_core::MemoryClass::MaintenanceRecovery, reserve_bytes)
            } else if let Some(g) = self
                .env
                .memory
                .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, reserve_bytes)
            {
                g
            } else {
                let rem = self
                    .env
                    .memory
                    .remaining(rizzdb_core::MemoryClass::MaintenanceRecovery);
                let share = self
                    .env
                    .memory
                    .share(rizzdb_core::MemoryClass::MaintenanceRecovery);
                let headroom = if share == u64::MAX {
                    0
                } else {
                    (share / 8).min(512 << 10)
                };
                let target = if rem.saturating_sub(headroom) >= min_cluster {
                    rem.saturating_sub(headroom)
                } else {
                    rem
                };
                if matches!(opts.format, BlockFormat::Columns(_))
                    && target >= min_cluster
                    && target < reserve_bytes
                    && let Some(g) = self
                        .env
                        .memory
                        .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, target)
                {
                    opts.cluster_bytes = usize::try_from(target).unwrap_or(opts.cluster_bytes);
                    g
                } else if !mandatory_progress && self.env.memory.fail_allocations() {
                    self.flush_failed(state);
                    return Err(self.env.memory.budget_exceeded_error(
                        rizzdb_core::MemoryClass::MaintenanceRecovery,
                        reserve_bytes,
                    ));
                } else if task
                    && consumer.active_consumers() > 1
                    && self
                        .env
                        .memory
                        .used(rizzdb_core::MemoryClass::MaintenanceRecovery)
                        > 0
                {
                    return Ok(FlushStep::Busy);
                } else {
                    opts.cluster_bytes = opts.cluster_bytes.clamp(1, 16 << 10);
                    let min_reserve = match opts.format {
                        BlockFormat::Columns(_) => opts.cluster_bytes as u64,
                        BlockFormat::Entries => (opts.block_bytes as u64).saturating_mul(4),
                    };
                    // mem-mandatory: sole or post-WAL-sequence flush must make progress to free WriteBuffer
                    self.env.memory.reserve_mandatory(
                        rizzdb_core::MemoryClass::MaintenanceRecovery,
                        min_reserve,
                    )
                }
            };
            let job = FlushJob::of_trees(
                self.def.id,
                f.schema.slot_count(),
                &f.mem.rows,
                &logs,
                f.freeze_ts,
                h,
                opts,
            );
            state.job = Some(ActiveFlush {
                token: f.token,
                job,
                _guard: guard,
                _consumer: consumer,
            });
        }
        let active = state.job.as_mut().expect("set above");
        if !active.job.is_done() {
            if let Err(e) = active
                .job
                .step(&*self.env.vfs, &mut || Self::allocate(manifest))
            {
                let mut active = state.job.take().expect("in progress");
                self.retire(active.job.take_files());
                crate::authority::lock_manifest(manifest).cleanup();
                self.flush_failed(state);
                return Err(e);
            }
            if !active.job.is_done() {
                return Ok(FlushStep::Stepped);
            }
        }
        let active = state.job.take().expect("done");
        let out = active.job.finish();
        #[cfg(feature = "testing")]
        {
            let hook = self.flush_hook.lock().clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        let written = out.stats.bytes_written;
        let row_bytes = out.run(Tree::Rows).map_or(0, |r| r.file.len);
        match self.install_flush(manifest, &f, out) {
            Ok(()) => {
                state.failures = 0;
                self.flushes.fetch_add(1, Ordering::Relaxed);
                self.env.counters.flushes.fetch_add(1, Ordering::Relaxed);
                self.env
                    .counters
                    .flush_bytes
                    .fetch_add(written, Ordering::Relaxed);
                self.env
                    .counters
                    .row_tree_bytes
                    .fetch_add(row_bytes, Ordering::Relaxed);
                Ok(FlushStep::Installed)
            }
            Err(e) => {
                self.flush_failed(state);
                Err(e)
            }
        }
    }

    /// What GC picking may do with `tree`'s level 0 (docs/internals/storage-and-wal.md): the traffic flag; idle
    /// by volume once neither traffic nor a run-writing flush of the tree came for
    /// `checkpoint_wal_bytes` of global WAL, with the WAL since `idle_push_at` (the tree's
    /// previous idle push-down) for the cost limit.
    ///
    /// A tree an explicit flushing checkpoint marked ([`Self::mark_explicit_idle`]) is idle
    /// without a cost limit while it has no traffic; traffic clears the mark (spec note 70).
    pub(super) fn tree_activity(
        &self,
        tree: Tree,
        traffic: bool,
        idle_push_at: u64,
    ) -> TreeActivity {
        let now = self.env.wal_position();
        let mark = {
            let mut marks = self.flush_marks.lock();
            if traffic {
                marks.explicit.remove(&tree);
            } else if marks.explicit.contains(&tree) {
                return TreeActivity::IDLE;
            }
            marks.flushed.get(&tree).copied().unwrap_or(0)
        };
        let idle = !traffic && now.saturating_sub(mark) >= self.config.checkpoint_wal_bytes;
        TreeActivity {
            traffic,
            idle_wal: idle.then(|| now.saturating_sub(idle_push_at)),
        }
    }

    /// The idle marks of the trees `runs` wrote into (a flush install; docs/internals/storage-and-wal.md).
    pub(super) fn mark_flushed(&self, runs: &[(Tree, RunRef)]) {
        let now = self.env.wal_position();
        let mut marks = self.flush_marks.lock();
        for (tree, _) in runs {
            marks.flushed.insert(*tree, now);
            marks.explicit.remove(tree);
        }
    }

    /// Spec note 70 (26a/4 follow-up): an explicit flushing checkpoint marks every tree of the
    /// table without traffic idle until its next run-writing flush, write or idle push-down
    /// from level 0, so the next storage step may push its tombstone-heavy level 0 down
    /// without waiting `checkpoint_wal_bytes` of WAL and the cost limit (the checkpoint's own
    /// flushes just reset the volume mark). Called after the checkpoint, holding no lock.
    pub fn mark_explicit_idle(&self) {
        let root = self.load();
        let quiet: Vec<Tree> = self
            .trees()
            .into_iter()
            .filter(|t| !Self::tree_traffic(&root, *t))
            .collect();
        drop(root);
        self.flush_marks.lock().explicit.extend(quiet);
    }

    /// Rule B's traffic flag of `tree` (work item 9): this tree's part of the active or a
    /// frozen memtable holds an entry, so a flush into its level 0 is coming.
    pub(super) fn tree_traffic(root: &LsmRoot, tree: Tree) -> bool {
        std::iter::once(&root.mem)
            .chain(root.frozen.iter().map(|f| &f.mem))
            .any(|m| m.has_entries(tree))
    }
}
