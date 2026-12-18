//! Engine glue: the handover build, the index task's step, GC's prune, and
//! the index map with its accessors.

use std::collections::BTreeMap;

use rizzdb_core::{IndexId, Result, RowId, Timestamp};

use crate::EngineInner;
use crate::handover::SyncBuild;
use crate::repr::RepId;
use rizzdb_index::rep::{Lifecycle, RepControl, Root};
use rizzdb_index::sync_rep::{Episode, SyncWriter};
use rizzdb_sync::sync::{Arc, Ordering, RwLock, read};

#[cfg(feature = "testing")]
use super::{BatchHook, compare_with_fresh};
use super::{
    IndexShared, IndexStats, IndexWriter, InstallOutcome, PRUNE_TRIGGER_MIN, PruneCursor, bump,
    install_step, keeps_of, select_batch,
};

/// Per-index hook run by the prune between the batch selection and the keep-set capture
/// (defined here because it names the engine; [`EngineInner::set_index_prune_hook`]
/// wraps it in the engine-free closure the index's shared state holds).
#[cfg(feature = "testing")]
pub type PruneHook = Box<dyn FnMut(&EngineInner, &[u64]) + Send>;

/// The index map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Indexes = RwLock<BTreeMap<IndexId, Arc<IndexShared>>>;

/// The handover build of an index: bitmaps and the latest-value table from the authority at
/// `Tb`, read in chunks; D empty.
pub(crate) struct IndexBuild {
    pub(super) shared: Arc<IndexShared>,
    pub(super) stats: std::sync::Arc<IndexStats>,
    pub(super) limit: u32,
}

#[cfg(all(test, not(loom)))]
impl IndexBuild {
    /// The handover build of index `i` of `e` (tests: a fresh build to compare with).
    #[allow(dead_code)]
    pub(crate) fn for_tests(e: &EngineInner, i: IndexId) -> Self {
        Self {
            shared: e.index_state(i).expect("an index"),
            stats: e.reps.index_stats.clone(),
            limit: e.config.effective_max_index_codes(),
        }
    }
}

impl SyncBuild for IndexBuild {
    fn rep(&self) -> RepId {
        RepId::Index(self.shared.def.id)
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn build(&self, engine: &EngineInner, tb: Timestamp) -> Result<Box<dyn SyncWriter>> {
        let def = &self.shared.def;
        let cat = engine.catalog_snapshot();
        let version = cat.catalog.catalog_version_at(tb);
        let table_def = cat.catalog.table_def(version, def.table)?.clone();
        let authority = cat
            .tables
            .get(&def.table)
            .ok_or(rizzdb_core::Error::UnknownTable { table: def.table })?
            .reader
            .clone();
        drop(cat);
        engine.debug_assert_readable(tb);
        let writer = IndexWriter::build_from(
            self.shared.clone(),
            self.stats.clone(),
            self.limit,
            tb,
            &table_def,
            &*authority,
            engine.work_batch(),
        )?;
        Ok(Box::new(writer))
    }
}

/// Estimated retained heap bytes per dirty position-row entry in `(version_horizon, conflict_horizon]`:
/// `dirty_since` + `dirty_values` `BTreeMap`/`BTreeSet` overhead plus `dirty_by_ts` `PMap` leaf
/// slot and `dirty` bitmap entry (ADR-0017).
pub(crate) const DIRTY_ROW_BYTES: u64 = 224;

impl EngineInner {
    /// Fast `O(indexes)` sum of cached `root_bytes + tables_bytes` across attached bitmap indexes
    /// without cloning roots or allocating vectors.
    pub(crate) fn cached_bitmap_index_bytes(&self) -> u64 {
        let map = read(&self.reps.indexes);
        map.values()
            .filter(|s| s.rep.lifecycle() == Lifecycle::Attached)
            .map(|s| {
                s.root_bytes
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .saturating_add(s.tables_bytes.load(std::sync::atomic::Ordering::Relaxed))
            })
            .fold(0u64, u64::saturating_add)
    }

    /// `O(positions * log |D|)` estimate of bitmap-index dirty-set bytes retained between
    /// `horizons.version` and `horizons.conflict` (ADR-0017), enabling `retention_budget`
    /// revocation even on `INSERT`-only workloads with zero superseded row versions.
    pub(crate) fn index_dirty_retained_bytes(&self, horizons: crate::Horizons) -> u64 {
        if horizons.conflict <= horizons.version {
            return 0;
        }
        let mut entries = 0u64;
        for shared in self.index_states() {
            if shared.rep.lifecycle() != Lifecycle::Attached {
                continue;
            }
            let root = shared.rep.root.load(&self.locks);
            let Root::Live(r) = &*root else {
                continue;
            };
            for pos in r.positions.iter() {
                let hi = pos.dirty_by_ts.count_le(&(horizons.conflict, u64::MAX));
                let lo = pos.dirty_by_ts.count_le(&(horizons.version, u64::MAX));
                entries = entries.saturating_add(hi.saturating_sub(lo) as u64);
            }
        }
        entries.saturating_mul(DIRTY_ROW_BYTES)
    }

    /// Sheds `shared`'s dirty set up to `visible_ts` when a protected snapshot holds
    /// `version_horizon` and leaves `shared.dirty_bytes` above `EngineConfig::max_index_dirty_bytes`
    /// (`ADR-0017`). Caller holds the index's maintenance mutex.
    ///
    /// When called outside `gc()` (`from_gc == false`), first prunes at the live
    /// `self.horizons().version` so normal queries at or above the live version horizon keep
    /// bitmap-index coverage whenever horizon pruning suffices, and wakes `StorageTask::Gc` instead
    /// of shedding ahead of revocation when the horizon holder is an expired-guarantee read-only
    /// snapshot over `retention_budget`.
    fn maybe_shed_dirty_index(
        &self,
        shared: &IndexShared,
        from_gc: bool,
        between: &mut dyn FnMut(),
    ) -> bool {
        rizzdb_sync::locks::assert_held(
            crate::locks::rank::MAINTENANCE,
            "EngineInner::maybe_shed_dirty_index",
        );
        if shared.rep.lifecycle() != Lifecycle::Attached
            || shared
                .dirty_bytes
                .load(std::sync::atomic::Ordering::Relaxed)
                <= self.config.max_index_dirty_bytes
        {
            return false;
        }
        let mut pruned = false;
        if !from_gc {
            let horizons = self.horizons();
            if horizons.version.get() > 0 {
                pruned |= self.prune_index(shared, horizons.version, between);
            }
            if shared
                .dirty_bytes
                .load(std::sync::atomic::Ordering::Relaxed)
                <= self.config.max_index_dirty_bytes
            {
                return pruned;
            }
            // Do not shed `D` ahead of `gc()` when an expired-guarantee read-only snapshot holds
            // `horizons.version` over `retention_budget` (`gc()` revokes it so LSM compaction can
            // reclaim authority versions too).
            let policy = self.config.pin_policy;
            if self.snapshots.registry.horizon_holder_revocable(
                &self.commit.visible_ts,
                self.clock().now(),
                policy.read_only_guarantee,
            ) && self.retained_bytes(horizons) > policy.retention_budget.bytes(self.live_bytes())
            {
                self.wake_task(crate::StorageTask::Gc);
                return pruned;
            }
        }
        let shed_to = self.visible_ts();
        let live_version = self.horizons().version;
        if shed_to <= live_version {
            return pruned;
        }
        let has_work = (0..shared.positions.len()).any(|p| {
            shed_to.get() > shared.pruned_through[p].load(std::sync::atomic::Ordering::Acquire)
        });
        if !has_work {
            return pruned;
        }
        let shed = self.prune_index(shared, shed_to, between);
        if shed {
            bump(&self.reps.index_stats.dirty_shed_prunes, 1);
        }
        pruned || shed
    }

    /// One task step of an index (the caller holds its maintenance mutex): the handover while
    /// not attached; once attached, a per-row prune pass of each position whose D is large
    /// (`|D_p| > max(4 096, rows / 8)`) at the version horizon GC last pruned the
    /// authorities at (skipping positions already pruned through that horizon), followed by
    /// bounded dirty-set shedding up to `visible_ts` if `dirty_bytes` still exceeds
    /// `max_index_dirty_bytes`. Returns whether it made progress.
    pub(crate) fn maintain_index(&self, shared: &Arc<IndexShared>) -> bool {
        rizzdb_sync::locks::assert_held(
            crate::locks::rank::MAINTENANCE,
            "EngineInner::maintain_index",
        );
        let build = IndexBuild {
            shared: shared.clone(),
            stats: self.reps.index_stats.clone(),
            limit: self.config.effective_max_index_codes(),
        };
        if self.handover_step(&build) == crate::Step::Progress {
            return true;
        }
        if shared.rep.lifecycle() != Lifecycle::Attached {
            return false;
        }
        let horizon = Timestamp::new(self.snapshots.version_horizon.load(Ordering::Acquire));
        // The size trigger is per position (`|D_p| > max(4 096, rows / 8)`), and only positions
        // with unpruned dirty entries at or below `horizon` run a `size_prunes` pass.
        let large: Vec<usize> = {
            let root = shared.rep.root.load(&self.locks);
            match &*root {
                Root::Live(r) => (0..r.positions.len())
                    .filter(|&p| {
                        let pos = r.position(p);
                        pos.dirty.len() > PRUNE_TRIGGER_MIN.max(r.rows / 8)
                            && horizon.get()
                                > shared.pruned_through[p]
                                    .load(std::sync::atomic::Ordering::Acquire)
                            && pos
                                .dirty_by_ts
                                .iter()
                                .next()
                                .is_some_and(|((ts, _), ())| *ts <= horizon)
                    })
                    .collect(),
                Root::Empty => Vec::new(),
            }
        };
        let mut pruned = false;
        if !large.is_empty() {
            bump(&self.reps.index_stats.size_prunes, 1);
            for p in large {
                pruned |= self.prune_position(shared, p, horizon, &mut std::thread::yield_now);
            }
            if pruned {
                shared.rep.control().notify();
            }
        }
        pruned |= self.maybe_shed_dirty_index(shared, false, &mut std::thread::yield_now);
        pruned
    }

    /// GC's index step: a per-row prune pass at `horizon` over every
    /// attached index whose maintenance mutex is free (`try_lock`; a busy index is skipped),
    /// yielding between installs, plus dirty-set shedding when a protected horizon leaves an
    /// index over `max_index_dirty_bytes`.
    pub(crate) fn prune_indexes(&self, horizon: Timestamp) {
        for shared in self.index_states() {
            let Some(mutex) = self.rep_mutex(RepId::Index(shared.def.id)) else {
                continue;
            };
            let _guard = match mutex.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    bump(&self.reps.index_stats.prunes_busy, 1);
                    continue;
                }
            };
            let _rank = rizzdb_sync::locks::ranked(crate::locks::rank::MAINTENANCE);
            self.prune_index(&shared, horizon, &mut std::thread::yield_now);
            self.maybe_shed_dirty_index(&shared, true, &mut std::thread::yield_now);
        }
    }

    /// One per-row prune pass of `shared` at `horizon` (RFC 8.4 rule; the caller holds the
    /// index's maintenance mutex). Per install: (1) a batch of at most `work_batch` dirty rows
    /// last touched at or below `horizon`, from a root (no lock); (2) their keep-sets at
    /// `horizon` (one authority hold of at most `work_batch` versions); (3) the install under
    /// the commit section, which stops if the index was rebuilt or disconnected; then
    /// `between` runs (GC yields). Returns whether it removed a bit or a row left D.
    ///
    /// Runs one pass per position, in order ([`Self::prune_position`]); returns whether
    /// any pruned.
    pub(crate) fn prune_index(
        &self,
        shared: &IndexShared,
        horizon: Timestamp,
        between: &mut dyn FnMut(),
    ) -> bool {
        let mut pruned = false;
        for p in 0..shared.positions.len() {
            pruned |= self.prune_position(shared, p, horizon, between);
        }
        // An install may have raised the index's lower bound (coverage changed):
        // coverage waits re-check (`wait_until_covered`).
        shared.rep.control().notify();
        pruned
    }

    /// One per-row prune pass of position `p` of `shared` at `horizon`: the batch from
    /// `D_p`'s order, keep-sets mapped to `p`'s codes (bands), and
    /// installs of `p` only into the one root, each raising the index-wide `lower` (which only
    /// narrows coverage: the other positions stay supersets above it). Two positions'
    /// installs never interleave within one install; the cursor is this pass's, of `p`.
    pub(crate) fn prune_position(
        &self,
        shared: &IndexShared,
        p: usize,
        horizon: Timestamp,
        between: &mut dyn FnMut(),
    ) -> bool {
        let rep = RepId::Index(shared.def.id);
        let epoch = shared.rep.epoch();
        if shared.rep.lifecycle() != Lifecycle::Attached {
            return false;
        }
        if horizon.get() <= shared.pruned_through[p].load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let Some(authority) = self.table(shared.def.table) else {
            return false;
        };
        // Every commit with `commit_ts <= stable_through` is already in any root loaded below
        // (`Catalog::publish` applies `SyncReps` before publishing `visible_ts`).
        let stable_through = horizon.min(self.visible_ts());
        let mut pruned = false;
        let mut any_skipped = false;
        let max = self.work_batch();
        let mut cursor = PruneCursor::default();
        // A prune install in progress, from the first install to the pass's end (latency
        // windows).
        let mut episode = None;
        loop {
            // 1. The batch, from a root.
            let batch = {
                let root = shared.rep.root.load(&self.locks);
                let Root::Live(root) = &*root else {
                    if pruned {
                        self.reconcile_memory_budget();
                    }
                    return pruned;
                };
                select_batch(root, p, horizon, &cursor, max)
            };
            if batch.is_empty() {
                if !any_skipped && shared.rep.epoch() == epoch {
                    shared.pruned_through[p]
                        .fetch_max(stable_through.get(), std::sync::atomic::Ordering::Release);
                }
                if pruned {
                    self.reconcile_memory_budget();
                }
                return pruned;
            }
            let seqs: Vec<u64> = batch.iter().map(|(_, seq)| *seq).collect();
            #[cfg(feature = "testing")]
            if let Some(hook) = shared
                .prune_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                hook(&seqs);
            }
            // 2. Keep-sets (at most `work_batch` versions walked: possibly only a prefix).
            // A read error ends the pass: nothing
            // of this batch was installed; the next pass selects it again.
            let ids: Vec<RowId> = seqs.iter().map(|seq| RowId::new(*seq)).collect();
            let position = &shared.positions[p];
            let Ok(retained) = authority.gc.retained_values(
                horizon,
                position.column,
                &shared.defaults[p],
                &ids,
                max,
            ) else {
                bump(&self.reps.index_stats.prune_read_errors, 1);
                if pruned {
                    self.reconcile_memory_budget();
                }
                return pruned;
            };
            let keeps = keeps_of(retained, position);
            debug_assert!(keeps.examined >= 1, "a non-empty batch makes progress");
            let rows = &batch[..keeps.examined.clamp(1, batch.len())];
            // 3. The install.
            if episode.is_none() {
                episode = Some(Episode::start(&self.reps.sync_stats));
            }
            // Maintenance priority (code review of items 6 and 7, finding 2).
            let Some(mut guard) = self.maintenance_section() else {
                return pruned; // poisoned
            };
            let section = &mut *guard;
            match install_step(
                &mut section.sync,
                rep,
                epoch,
                shared,
                p,
                horizon,
                rows,
                &keeps,
                cursor,
                max,
                &self.locks,
                &self.reps.sync_stats,
            ) {
                InstallOutcome::Installed { next, done } => {
                    pruned |= done.pruned;
                    any_skipped |= done.skipped > 0;
                    shared.prune_installs[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    shared.rows_cleaned[p]
                        .fetch_add(done.rows_cleaned, std::sync::atomic::Ordering::Relaxed);
                    drop(guard); // retired roots are dropped here, outside the commit mutex
                    cursor = next;
                    between();
                }
                InstallOutcome::Skipped => {
                    drop(guard);
                    bump(&self.reps.index_stats.prunes_skipped, 1);
                    if pruned {
                        self.reconcile_memory_budget();
                    }
                    return pruned; // rebuilt or disconnected meanwhile: the rebuild starts clean
                }
                InstallOutcome::Disconnected => {
                    drop(guard);
                    self.reconcile_memory_budget();
                    return pruned;
                }
            }
        }
    }

    /// Resets an index (a rebuild request, commit section); its task rebuilds it through the
    /// handover.
    pub(crate) fn request_rebuild(&self, i: IndexId) {
        if let Some(shared) = self.index_state(i) {
            if shared.rep.lifecycle() == Lifecycle::Attached {
                bump(&self.reps.index_stats.resets, 1);
            }
            if self
                .request_sync_rebuild_with(RepId::Index(i), &shared.rep, || {
                    shared.clear_cached_bytes();
                })
                .is_ok()
            {
                bump(&self.reps.index_stats.rebuilds, 1);
            }
        }
    }

    /// **Test only:** sets a hook that runs in every prune install step of index `i` between
    /// the batch selection and the keep-set capture, with the batch's row sequences, holding
    /// the index's maintenance mutex (and, from GC, the GC mutex) but not the commit mutex:
    /// the hook may commit (deterministic interleavings of the RFC 8.4 per-row rule).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_index_prune_hook(&self, i: IndexId, hook: Option<PruneHook>) {
        if let Some(shared) = self.index_state(i) {
            // Every caller of the pass holds the engine, so the upgrade succeeds; a silent
            // skip could make a hook test vacuous.
            let weak = self.tasks.weak.clone();
            let hook = hook.map(|mut hook| -> BatchHook {
                Box::new(move |seqs: &[u64]| {
                    let engine = weak
                        .upgrade()
                        .expect("the engine is alive during its own prune");
                    hook(&engine, seqs);
                })
            });
            *shared
                .prune_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
        }
    }

    pub(crate) fn index_states(&self) -> Vec<Arc<IndexShared>> {
        // The map lock is not an ADR-0019 subject: untimed.
        read(&self.reps.indexes).values().cloned().collect()
    }

    pub(crate) fn index_state(&self, i: IndexId) -> Option<Arc<IndexShared>> {
        // The map lock is not an ADR-0019 subject: untimed.
        read(&self.reps.indexes).get(&i).cloned()
    }
}

impl EngineInner {
    /// **Test support:** verifies that the attached writer of bitmap
    /// index `i` equals a fresh build of its table at `visible_ts`: the same number of
    /// positions, and at each its whole image except `lower` (bitmaps, D, the dirty rows'
    /// values, latest and unresolved codes by value, the root's row count) and its bit
    /// counters. Call it with no commit in flight (the build reads the table at `visible_ts`
    /// before the comparison takes the commit section; a commit between them is reported as a
    /// moved `visible_ts`), and only where D is exact: with no commit since the recovery (or
    /// the last full prune), since a commit's D keeps rows a fresh build has clean.
    ///
    /// # Errors
    ///
    /// What differs, the build's errors, or an index that is not attached.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn check_bitmap_index_fresh(&self, i: IndexId) -> std::result::Result<(), String> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return self.check_segmented_bitmap_exact(&live);
        }
        let shared = self.index_state(i).ok_or("no such index")?;
        let ts = self.visible_ts();
        let mut fresh = IndexBuild {
            shared,
            stats: std::sync::Arc::default(),
            limit: self.config.test_max_index_codes(),
        }
        .build(self, ts)
        .map_err(|e| format!("fresh build: {e}"))?;
        let fresh: &mut IndexWriter = fresh
            .index_writer()
            .ok_or("an index build is an index writer")?;
        let mut guard = self.commit_section().ok_or("poisoned")?;
        if self.visible_ts() != ts {
            return Err(format!("visible_ts moved from {ts} during the check"));
        }
        let writer = guard
            .sync
            .get_mut(RepId::Index(i))
            .and_then(|w| w.index_writer())
            .ok_or("the index is not attached")?;
        compare_with_fresh(writer, fresh, i, ts)
    }

    /// **Test support:** verifies an attached bitmap index against a fresh build at `visible_ts`
    /// even when `D` holds unpruned dirty rows after ordinary commits (`ADR-0008`): clean rows
    /// (`seq ∉ D_p`) must match `fresh` bit-for-bit (`bitmaps` and `latest`), while dirty rows
    /// (`seq ∈ D_p`) must be a superset of their live bit at `visible_ts` with exact row count
    /// and internal bit counters.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn check_bitmap_index_clean_rows(&self, i: IndexId) -> std::result::Result<(), String> {
        if let Some(live) = self.bitmap_segments.get(i) {
            return self.check_segmented_bitmap_exact(&live);
        }
        let shared = self.index_state(i).ok_or("no such index")?;
        let ts = self.visible_ts();
        let mut fresh = IndexBuild {
            shared,
            stats: std::sync::Arc::default(),
            limit: self.config.test_max_index_codes(),
        }
        .build(self, ts)
        .map_err(|e| format!("fresh build: {e}"))?;
        let fresh: &mut IndexWriter = fresh
            .index_writer()
            .ok_or("an index build is an index writer")?;
        let mut guard = self.commit_section().ok_or("poisoned")?;
        if self.visible_ts() != ts {
            return Err(format!("visible_ts moved from {ts} during the check"));
        }
        let writer = guard
            .sync
            .get_mut(RepId::Index(i))
            .and_then(|w| w.index_writer())
            .ok_or("the index is not attached")?;
        super::compare_clean_rows_with_fresh(writer, fresh, i, ts)
    }

    #[cfg(feature = "testing")]
    fn check_segmented_bitmap_exact(
        &self,
        live: &crate::bitmap_segments::LiveBitmapIndex,
    ) -> std::result::Result<(), String> {
        let ts = self.visible_ts();
        let snap = live
            .load_snapshot()
            .ok_or_else(|| "the index is not attached".to_owned())?;
        let catalog = self.catalog_snapshot();
        let ver = catalog.catalog.latest_catalog_version();
        let table_def = catalog
            .catalog
            .table_def(ver, live.def.table)
            .map_err(|e| format!("table def: {e}"))?;
        let reader = &catalog.table(live.def.table).reader;
        let mut cursor = reader
            .scan(
                ts,
                crate::table::RowIdRange::all(),
                crate::table::Projection::Rows,
                &[],
            )
            .map_err(|e| format!("table scan: {e}"))?;
        let mut expected_live = rizzdb_index::pbitmap::Candidates::new();
        let positions = live.def.bitmap_positions();
        let mut expected: Vec<std::collections::BTreeMap<rizzdb_core::Value, Vec<u64>>> =
            vec![std::collections::BTreeMap::new(); positions.len()];
        loop {
            let chunk = cursor
                .next_chunk(4096)
                .map_err(|e| format!("table scan chunk: {e}"))?;
            for (rid, _, row) in chunk.fetched.into_rows() {
                expected_live.insert(rid.sequence);
                for (p_idx, pos) in positions.iter().enumerate() {
                    let code = pos.code_of(row.slot(table_def, pos.column));
                    expected[p_idx].entry(code).or_default().push(rid.sequence);
                }
            }
            if !chunk.more {
                break;
            }
        }
        let got_live = snap.live_rows_at_upper();
        if got_live != expected_live {
            return Err(format!(
                "index {} live rows mismatch: got {} rows, expected {}",
                live.def.id,
                got_live.len(),
                expected_live.len()
            ));
        }
        let empty_dirty = rizzdb_index::pbitmap::Candidates::new();
        let dense = rizzdb_index::pbitmap::DenseCandidates::new(&expected_live);
        for (p_idx, exp_map) in expected.iter().enumerate() {
            let got_counts: std::collections::BTreeMap<rizzdb_core::Value, usize> = snap
                .clean_value_counts(p_idx, Some(&dense), &empty_dirty)
                .map_err(|e| format!("clean_value_counts: {e}"))?
                .into_iter()
                .collect();
            let exp_counts: std::collections::BTreeMap<rizzdb_core::Value, usize> =
                exp_map.iter().map(|(v, r)| (v.clone(), r.len())).collect();
            if got_counts != exp_counts {
                return Err(format!(
                    "index {} pos {p_idx} count mismatch at {ts}: got {} values, expected {}",
                    live.def.id,
                    got_counts.len(),
                    exp_counts.len()
                ));
            }
            for (code, exp_rows) in exp_map {
                let bits = snap
                    .effective_bitmap_at_upper(p_idx, code)
                    .map_err(|e| format!("effective_bitmap_at_upper: {e}"))?;
                let got_rows: Vec<u64> = bits.iter().collect();
                if &got_rows != exp_rows {
                    return Err(format!(
                        "index {} pos {p_idx} value {code:?} mismatch at {ts}: got {} rows, expected {}",
                        live.def.id,
                        got_rows.len(),
                        exp_rows.len()
                    ));
                }
            }
        }
        Ok(())
    }
}
