//! Unified WAL recovery and Step 5b finalization for all segmented derived-index families
//! (`docs/internals/indexes-and-segments.md`).
//!
//! Collapses manifest-open, DDL replay, chunked-commit pre-spill, row-mutation replay, and Step 5b
//! flush/base-rebuild paths into one generic [`RecoveredSegMap<F>`], applying tight-disk
//! `Error::Io` (`ENOSPC`) fallback uniformly across Bitmap, JsonBitmap, and Fulltext for both
//! delta flushes and base rebuilds on reopen.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{
    BlobReader, ColumnId, Error, IndexDef, IndexId, MemoryClass, MemoryGuard, Result, Row, RowId,
    TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::{SegmentDelta, SegmentReader};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{
    EditOp, IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry, ManifestV2,
    RepKey,
};
use rizzdb_log::recovery::{DerivedRebuildKind, OwnedPrev};
use rizzdb_log::{CommitRecord, MutationOp, RowMutation, Vfs};
use rizzdb_store::authority::{Applied, ManifestMutex, lock_manifest};
use rizzdb_store::blobs::resolve_slot_cow;
use rizzdb_store::lsm::LsmAuthority;
use rizzdb_store::table::{Projection, ReadCache, TableReader};

use super::{
    BuildContext, SegmentFamily, alloc_segment_file_id, projected_row_bytes, remove_seg_file,
};

/// In-flight recovered state for one segmented derived index during WAL replay.
pub struct RecoveredSeg<F: SegmentFamily> {
    /// Index definition.
    pub def: IndexDef,
    /// Family-specific specification.
    pub spec: F::Spec,
    /// Loaded base segment reader, if present.
    pub base: Option<Arc<F::Reader>>,
    /// Loaded delta segment readers, oldest first.
    pub deltas: Vec<Arc<F::Reader>>,
    /// Active in-memory replay delta.
    pub active: F::Delta,
    /// Intermediate `.seg` files spilled during WAL replay before Step 5b manifest commit.
    pub spilled: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
    /// Highest commit timestamp durably covered by manifest segments.
    pub replay_from: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this index.
    pub lower: Timestamp,
    /// Highest commit timestamp applied during replay.
    pub upper: Timestamp,
    /// Total segment bytes read during open.
    pub bytes_read: u64,
    /// Set when a same-timestamp spilled tail cannot be sealed before a later commit arrives
    /// (`ENOSPC` / lease exhaustion), deferring this index to `PendingRetry` in Step 5b (`docs/internals/indexes-and-segments.md`).
    pub force_pending_retry: bool,
}

/// Finalized recovered segmented index handed from `recovery::open` to `EngineInner::from_parts`.
pub struct RecoveredSegLive<F: SegmentFamily> {
    /// Index definition.
    pub def: IndexDef,
    /// Family-specific specification.
    pub spec: F::Spec,
    /// Base segment reader, if present.
    pub base: Option<Arc<F::Reader>>,
    /// Chronologically ordered delta segment readers.
    pub deltas: Vec<Arc<F::Reader>>,
    /// Active in-memory delta (non-empty only on tight-disk `ENOSPC` fallback).
    pub active: F::Delta,
    /// Durable manifest `replay_from` watermark.
    pub replay_from: Timestamp,
    /// Lower MVCC coverage timestamp.
    pub lower: Timestamp,
    /// Upper MVCC coverage timestamp.
    pub upper: Timestamp,
    /// When `true`, base rebuild on reopen hit `Error::Io` (`ENOSPC`); register in
    /// `BuildState::PendingRetry` so `Engine::open` succeeds and background maintenance rebuilds
    /// once disk space is available (`docs/internals/indexes-and-segments.md`).
    pub pending_retry: bool,
    /// When `Some(rf)`, a stale `manifest.index_segments` entry at `replay_from = rf` remains on
    /// disk while this index is in `PendingRetry`; caps LSM GC until rebuilt (`ADR-0083`).
    pub stale_manifest_replay_from: Option<Timestamp>,
}

/// Mutable Step 5b output accumulator shared across all segment families in `recovery::open`.
pub struct Step5bAcc {
    /// Manifest edit operations staged during Step 5b.
    pub extra_ops: Vec<EditOp>,
    /// File IDs of `.seg` files staged during Step 5b (removed on abort).
    pub staged_seg_files: Vec<FileId>,
    /// Derived representations successfully loaded from existing segments.
    pub derived_loaded: Vec<RepKey>,
    /// Derived representations rebuilt during reopen, with human-readable reasons.
    pub derived_rebuilt: Vec<(RepKey, String)>,
    /// Machine-readable rebuild classification matching `derived_rebuilt`.
    pub derived_rebuild_kinds: Vec<(RepKey, DerivedRebuildKind)>,
    /// Total bytes read from existing `.seg` files.
    pub bytes_read: u64,
    /// Total bytes written to newly flushed/rebuilt `.seg` files.
    pub bytes_written: u64,
}

/// Generic per-family map of recovered segmented indexes used by `recovery::open`.
pub struct RecoveredSegMap<F: SegmentFamily> {
    /// Indexes currently loaded and receiving WAL replay.
    pub active: BTreeMap<IndexId, RecoveredSeg<F>>,
    /// Manifest entries whose `CreateIndex` record lies after the checkpoint in the WAL.
    pub uncreated: BTreeMap<IndexId, IndexSegmentsEntry>,
    vfs: Option<Arc<dyn Vfs>>,
    file_pool: Option<Arc<rizzdb_log::FilePool>>,
}

impl<F: SegmentFamily> Default for RecoveredSegMap<F> {
    fn default() -> Self {
        Self {
            active: BTreeMap::new(),
            uncreated: BTreeMap::new(),
            vfs: None,
            file_pool: None,
        }
    }
}

impl<F: SegmentFamily> Drop for RecoveredSegMap<F> {
    fn drop(&mut self) {
        let Some(vfs) = self.vfs.as_ref() else {
            return;
        };
        let pool = self.file_pool.as_ref();
        for (_, seg) in std::mem::take(&mut self.active) {
            let fids: Vec<FileId> = seg.spilled.iter().map(|(r, _)| r.file.id).collect();
            drop(seg);
            for fid in fids {
                if let Some(p) = pool {
                    p.forget(fid, FileKind::IndexSegment);
                }
                remove_seg_file(vfs.as_ref(), fid);
            }
        }
    }
}

impl<F: SegmentFamily> RecoveredSegMap<F> {
    /// Creates an empty recovery map wired to `vfs` and `file_pool` so any un-installed
    /// `seg.spilled` files are deleted automatically if recovery aborts or returns an error.
    #[must_use]
    pub fn new(vfs: Arc<dyn Vfs>, file_pool: Option<Arc<rizzdb_log::FilePool>>) -> Self {
        Self {
            active: BTreeMap::new(),
            uncreated: BTreeMap::new(),
            vfs: Some(vfs),
            file_pool,
        }
    }

    /// Total approximate in-memory bytes across all active replay deltas in this map.
    #[must_use]
    pub fn active_delta_bytes(&self) -> u64 {
        self.active
            .values()
            .map(|s| s.active.approx_bytes())
            .fold(0u64, u64::saturating_add)
    }
}

fn classify_segment_load_err(err: Error) -> Result<(DerivedRebuildKind, Error)> {
    match err.recovery_class() {
        rizzdb_core::ErrorRecoveryClass::CancelledOrBudget => Err(err),
        rizzdb_core::ErrorRecoveryClass::Io => Ok((DerivedRebuildKind::IoError, err)),
        rizzdb_core::ErrorRecoveryClass::SnapshotOrClosed
        | rizzdb_core::ErrorRecoveryClass::Other => Ok((DerivedRebuildKind::Corrupted, err)),
    }
}

impl<F: SegmentFamily> RecoveredSegMap<F> {
    /// Opens a single manifest `IndexSegmentsEntry` into a [`RecoveredSeg<F>`].
    pub fn open_entry(
        vfs: &dyn Vfs,
        def: &IndexDef,
        spec: F::Spec,
        entry: &IndexSegmentsEntry,
        cache: &Arc<dyn SegmentCache>,
    ) -> Result<RecoveredSeg<F>> {
        let mut bytes_read = 0u64;
        let mut lower = entry.replay_from;
        let base = match entry.base {
            Some(ref b) => {
                let r = Arc::new(F::open_reader(super::OpenSegParams {
                    vfs,
                    def,
                    spec: &spec,
                    seg_ref: b,
                    cache: Arc::clone(cache),
                })?);
                bytes_read = bytes_read.saturating_add(b.file.len);
                lower = r.lower_ts();
                Some(r)
            }
            None => None,
        };
        let mut deltas = Vec::with_capacity(entry.deltas.len());
        for d in &entry.deltas {
            let r = Arc::new(F::open_reader(super::OpenSegParams {
                vfs,
                def,
                spec: &spec,
                seg_ref: d,
                cache: Arc::clone(cache),
            })?);
            bytes_read = bytes_read.saturating_add(d.file.len);
            if base.is_none() && deltas.is_empty() {
                lower = r.lower_ts();
            }
            deltas.push(r);
        }
        let active = F::empty_delta(&spec);
        Ok(RecoveredSeg {
            def: def.clone(),
            spec,
            base,
            deltas,
            active,
            spilled: Vec::new(),
            replay_from: entry.replay_from,
            lower,
            upper: entry.replay_from,
            bytes_read,
            force_pending_retry: false,
        })
    }

    /// Loads one manifest entry belonging to family `F`: opens it if present and live in the
    /// checkpoint catalog, or stashes it in `uncreated` for post-checkpoint `CreateIndex` replay.
    #[allow(clippy::too_many_arguments)]
    pub fn load_manifest_entry(
        &mut self,
        idx_id: IndexId,
        entry: &IndexSegmentsEntry,
        catalog_def: Option<&IndexDef>,
        is_dropped_or_failed: bool,
        table_def: Option<&TableDef>,
        vfs: &dyn Vfs,
        cache: &Arc<dyn SegmentCache>,
        rebuilt: &mut Vec<(RepKey, String)>,
        rebuilt_kinds: &mut Vec<(RepKey, DerivedRebuildKind)>,
    ) -> Result<()> {
        debug_assert_eq!(entry.family, F::FAMILY);
        let Some(def) = catalog_def else {
            self.uncreated.insert(idx_id, entry.clone());
            return Ok(());
        };
        if is_dropped_or_failed || def.table != entry.table {
            return Ok(());
        }
        let Some(tdef) = table_def else {
            return Ok(());
        };
        let Some(spec) = F::spec_from_def(def, tdef) else {
            return Ok(());
        };
        match Self::open_entry(vfs, def, spec, entry, cache) {
            Ok(seg) => {
                self.active.insert(idx_id, seg);
            }
            Err(e) => {
                let (kind, e) = classify_segment_load_err(e)?;
                let key = RepKey::Index(idx_id);
                rebuilt.push((
                    key,
                    format!("{} segment load failed: {e}", family_label(F::FAMILY)),
                ));
                rebuilt_kinds.push((key, kind));
            }
        }
        Ok(())
    }

    /// Returns `true` if any active recovered index belongs to `table`.
    #[must_use]
    pub fn keep_row(&self, table: TableId) -> bool {
        self.active.values().any(|s| s.def.table == table)
    }

    /// Returns the lowest `replay_from` among active recovered indexes on `table`.
    #[must_use]
    pub fn min_replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.active
            .values()
            .filter(|s| s.def.table == table)
            .map(|s| s.replay_from)
            .min()
    }

    /// Attaches a post-checkpoint manifest entry when WAL replay encounters its `CreateIndex`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_create_index(
        &mut self,
        def: &IndexDef,
        table_def: Option<&TableDef>,
        load_reps: bool,
        vfs: &dyn Vfs,
        cache: &Arc<dyn SegmentCache>,
        rebuilt: &mut Vec<(RepKey, String)>,
        rebuilt_kinds: &mut Vec<(RepKey, DerivedRebuildKind)>,
    ) -> Result<()> {
        if !load_reps {
            return Ok(());
        }
        let Some(tdef) = table_def else {
            return Ok(());
        };
        let Some(spec) = F::spec_from_def(def, tdef) else {
            return Ok(());
        };
        let Some(entry) = self.uncreated.remove(&def.id) else {
            return Ok(());
        };
        if entry.table != def.table {
            return Ok(());
        }
        match Self::open_entry(vfs, def, spec, &entry, cache) {
            Ok(seg) => {
                self.active.insert(def.id, seg);
            }
            Err(e) => {
                let (kind, e) = classify_segment_load_err(e)?;
                let key = RepKey::Index(def.id);
                rebuilt.push((
                    key,
                    format!("{} segment load failed: {e}", family_label(F::FAMILY)),
                ));
                rebuilt_kinds.push((key, kind));
            }
        }
        Ok(())
    }

    /// Drops an index from in-flight recovery state on `DropIndex`, deleting any spilled files.
    pub fn on_drop_index(&mut self, index: IndexId, vfs: &dyn Vfs) {
        self.uncreated.remove(&index);
        if let Some(seg) = self.active.remove(&index) {
            cleanup_recovered_spills(vfs, seg);
        }
    }

    /// Drops all indexes of `table` from in-flight recovery state on `DropTable`/`TruncateTable`,
    /// deleting any spilled files.
    pub fn on_drop_or_truncate_table(&mut self, table: TableId, vfs: &dyn Vfs) {
        self.uncreated.retain(|_, e| e.table != table);
        let removed_ids: Vec<IndexId> = self
            .active
            .iter()
            .filter(|(_, s)| s.def.table == table)
            .map(|(&id, _)| id)
            .collect();
        for id in removed_ids {
            if let Some(seg) = self.active.remove(&id) {
                cleanup_recovered_spills(vfs, seg);
            }
        }
    }

    /// Pre-spills active deltas with `min_ts < ts` before a chunked commit so no single `.seg`
    /// mixes commits before `ts` with partial chunks at `ts` (`docs/internals/indexes-and-segments.md`). Returns `true` if any
    /// spill could not proceed due to lease exhaustion or transient `Error::Io`.
    pub fn pre_spill_before_chunked(
        &mut self,
        ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        cache: &Arc<dyn SegmentCache>,
    ) -> Result<bool> {
        let mut blocked = false;
        for seg in self.active.values_mut() {
            if seg.force_pending_retry {
                continue;
            }
            if !seal_same_ts_tail_before(seg, ts, vfs, manifest, cache)? {
                continue;
            }
            if seg.active.is_empty() || !seg.active.min_ts().is_some_and(|m| m < ts) {
                continue;
            }
            if !lease_has_room(manifest)
                || !try_spill_recovered_seg(seg, vfs, manifest, cache, true)?
            {
                blocked = true;
            }
        }
        Ok(blocked)
    }

    /// Replays one `CommitRecord`'s mutations into every loaded index of family `F` whose
    /// `replay_from < record.commit_ts`, spilling if `active >= replay_spill_bytes`.
    ///
    /// Pre-image maps (`old_by_row`, `after_patch_by_row`) are metered in
    /// `MemoryClass::MaintenanceRecovery` via `cache.memory()` (`ADR-0113`).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_commit<FApplies, FTable>(
        &mut self,
        record: &CommitRecord,
        prevs: &[Option<OwnedPrev>],
        images: &[Option<Row>],
        applies_table: FApplies,
        table_info: FTable,
        blob_reader: &dyn BlobReader,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        cache: &Arc<dyn SegmentCache>,
        replay_spill_bytes: u64,
        derived_spill_blocked: bool,
        in_chunked_commit: bool,
    ) -> Result<()>
    where
        FApplies: Fn(TableId) -> bool,
        FTable: Fn(TableId) -> Option<(TableDef, Arc<dyn TableReader>)>,
    {
        if self.active.is_empty() {
            return Ok(());
        }
        let ts = record.commit_ts;
        const SUB_BATCH: usize = 256;
        // Identify each table's final run in this `CommitRecord` and whether any table spans
        // multiple runs or sub-batches. For non-chunked commits (`!in_chunked_commit`), a mid-commit
        // spill may only emit a single-timestamp `[ts, ts]` delta (never `[T_prev, ts]` or base
        // `[0, ts]`) so subsequent spills at `ts` satisfy `IndexSegmentsEntry::check()` (`ADR-0083`).
        let mut last_run_for_table: BTreeMap<TableId, usize> = BTreeMap::new();
        let mut multi_step_tables: BTreeSet<TableId> = BTreeSet::new();
        for (run_idx, run) in record
            .mutations
            .chunk_by(|a, b| a.table == b.table)
            .enumerate()
        {
            let tid = run[0].table;
            if last_run_for_table.insert(tid, run_idx).is_some() || run.len() > SUB_BATCH {
                multi_step_tables.insert(tid);
            }
        }
        // Single-authority monotonicity guard: before merging `ts` into any touched index's
        // `seg.active`, seal any unflushed `[T1, T1]` tail (`T1 < ts`) whose `T1` already appears
        // in `seg.spilled.last()`. Otherwise merging `ts` would turn `seg.active` into `[T1, ts]`
        // right after `delta[T1, T1]`, violating `IndexSegmentsEntry::check()` (`ADR-0083`).
        for &tid in last_run_for_table.keys() {
            for idx_id in self.target_indexes_for_run(tid, ts) {
                if let Some(seg) = self.active.get_mut(&idx_id) {
                    let _ = seal_same_ts_tail_before(seg, ts, vfs, manifest, cache)?;
                }
            }
        }
        let mut mid_spill_allowed: BTreeSet<IndexId> = BTreeSet::new();
        if !in_chunked_commit && !multi_step_tables.is_empty() {
            for &tid in &multi_step_tables {
                for idx_id in self.target_indexes_for_run(tid, ts) {
                    let Some(seg) = self.active.get_mut(&idx_id) else {
                        continue;
                    };
                    if !seg.active.is_empty() && !derived_spill_blocked && lease_has_room(manifest)
                    {
                        let _ = try_spill_recovered_seg(seg, vfs, manifest, cache, true)?;
                    }
                    if !derived_spill_blocked && seg.active.is_empty() {
                        mid_spill_allowed.insert(idx_id);
                    }
                }
            }
        }

        let mut run_at = 0;
        for (run_idx, run) in record
            .mutations
            .chunk_by(|a, b| a.table == b.table)
            .enumerate()
        {
            let run_prevs = &prevs[run_at..run_at + run.len()];
            let run_images = &images[run_at..run_at + run.len()];
            run_at += run.len();
            let table_id = run[0].table;
            let target_ids = self.target_indexes_for_run(table_id, ts);
            if target_ids.is_empty() {
                continue;
            }
            let Some((table_def, reader)) = table_info(table_id) else {
                continue;
            };
            let proj_cols = self.collect_projected_columns(&target_ids);
            let table_replayed = applies_table(table_id);
            let is_last_run_for_table = last_run_for_table.get(&table_id) == Some(&run_idx);
            for start in (0..run.len()).step_by(SUB_BATCH) {
                let end = (start + SUB_BATCH).min(run.len());
                let is_final_for_table =
                    !in_chunked_commit && is_last_run_for_table && end == run.len();
                let mut mem_guard =
                    MemoryGuard::empty(cache.memory(), MemoryClass::MaintenanceRecovery);
                let resolved = resolve_run_mutations(
                    &run[start..end],
                    &run_prevs[start..end],
                    &run_images[start..end],
                    table_id,
                    &table_def,
                    reader.as_ref(),
                    &proj_cols,
                    ts,
                    table_replayed,
                    blob_reader,
                    &mut mem_guard,
                )?;
                self.apply_resolved_to_targets(
                    &target_ids,
                    &proj_cols,
                    &resolved,
                    ts,
                    vfs,
                    manifest,
                    cache,
                    replay_spill_bytes,
                    derived_spill_blocked,
                    in_chunked_commit,
                    is_final_for_table,
                    &mid_spill_allowed,
                )?;
                drop(resolved);
                drop(mem_guard);
            }
        }
        Ok(())
    }

    fn target_indexes_for_run(&self, table_id: TableId, ts: Timestamp) -> Vec<IndexId> {
        self.active
            .iter()
            .filter(|(_, s)| {
                !s.force_pending_retry && s.def.table == table_id && s.replay_from < ts
            })
            .map(|(&id, _)| id)
            .collect()
    }

    fn collect_projected_columns(&self, target_ids: &[IndexId]) -> Vec<ColumnId> {
        let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
        for &idx_id in target_ids {
            if let Some(seg) = self.active.get(&idx_id) {
                for c in F::indexed_columns(&seg.def, &seg.spec) {
                    col_set.insert(c);
                }
            }
        }
        col_set.into_iter().collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_resolved_to_targets(
        &mut self,
        target_ids: &[IndexId],
        proj_cols: &[ColumnId],
        resolved: &[ResolvedRowValues],
        ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        cache: &Arc<dyn SegmentCache>,
        replay_spill_bytes: u64,
        derived_spill_blocked: bool,
        in_chunked_commit: bool,
        is_final_for_table: bool,
        mid_spill_allowed: &BTreeSet<IndexId>,
    ) -> Result<()> {
        for &idx_id in target_ids {
            let Some(seg) = self.active.get_mut(&idx_id) else {
                continue;
            };
            if seg.force_pending_retry {
                continue;
            }
            let mut changes = Vec::with_capacity(resolved.len());
            for (rid, old_v, new_v) in resolved {
                if let Some(ch) = F::extract_recovery_change(
                    &seg.def,
                    &seg.spec,
                    *rid,
                    proj_cols,
                    old_v.as_deref(),
                    new_v.as_deref(),
                ) {
                    changes.push(ch);
                }
            }
            if changes.is_empty() {
                continue;
            }
            debug_assert!(
                seg.spilled.last().is_none_or(|(r, _)| {
                    seg.active
                        .min_ts()
                        .is_none_or(|m| m > r.max_ts || (m == r.max_ts && m == ts))
                }),
                "active delta min_ts overlaps prior spilled segment max_ts across distinct timestamps"
            );
            seg.active.apply_row_changes(ts, &changes);
            seg.upper = seg.upper.max(ts);
            let can_spill = !derived_spill_blocked
                && (in_chunked_commit || is_final_for_table || mid_spill_allowed.contains(&idx_id));
            if can_spill
                && seg.active.approx_bytes() >= replay_spill_bytes
                && lease_has_room(manifest)
            {
                let _ = try_spill_recovered_seg(seg, vfs, manifest, cache, is_final_for_table)?;
            }
        }
        Ok(())
    }

    /// Unified Step 5b finalization for all live indexes of family `F` (`docs/internals/indexes-and-segments.md`):
    /// - Loaded indexes: stages spilled segments + flushes remaining `active` delta (with
    ///   tight-disk `Error::Io` fallback keeping `active` in RAM and `replay_from` unchanged).
    /// - Missing indexes: rebuilds base `.seg` at `visible_ts` (with tight-disk `Error::Io`
    ///   fallback registering `pending_retry = true` so `Engine::open` succeeds and background
    ///   maintenance retries).
    #[allow(clippy::too_many_arguments)]
    pub fn finalize_step_5b<FTable>(
        self,
        live_indexes: &[(IndexId, IndexDef)],
        table_defs: &BTreeMap<TableId, TableDef>,
        table_lookup: FTable,
        visible_ts: Timestamp,
        needed: bool,
        load_reps: bool,
        plan_manifest: &ManifestV2,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        cache: &Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        work_batch: usize,
        acc: &mut Step5bAcc,
    ) -> Result<Vec<RecoveredSegLive<F>>>
    where
        FTable: Fn(TableId) -> Option<(Arc<dyn TableReader>, Option<Arc<LsmAuthority>>)>,
    {
        self.finalize_step_5b_cancellable(
            live_indexes,
            table_defs,
            table_lookup,
            visible_ts,
            needed,
            load_reps,
            plan_manifest,
            vfs,
            manifest,
            cache,
            max_delta_bytes,
            work_batch,
            &|| Ok(()),
            acc,
        )
    }

    /// Cooperative-cancel variant of [`Self::finalize_step_5b`], polling `check_cancel` before
    /// every index finalize/rebuild and immediately after rebuilds.
    #[allow(clippy::too_many_arguments)]
    pub fn finalize_step_5b_cancellable<FTable>(
        mut self,
        live_indexes: &[(IndexId, IndexDef)],
        table_defs: &BTreeMap<TableId, TableDef>,
        table_lookup: FTable,
        visible_ts: Timestamp,
        needed: bool,
        load_reps: bool,
        plan_manifest: &ManifestV2,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        cache: &Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        work_batch: usize,
        check_cancel: &dyn Fn() -> Result<()>,
        acc: &mut Step5bAcc,
    ) -> Result<Vec<RecoveredSegLive<F>>>
    where
        FTable: Fn(TableId) -> Option<(Arc<dyn TableReader>, Option<Arc<LsmAuthority>>)>,
    {
        let mut recovered = Vec::new();
        let never_closing: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);

        for (idx_id, def) in live_indexes {
            check_cancel()?;
            let idx_id = *idx_id;
            if let Some(seg) = self.active.remove(&idx_id) {
                let live =
                    finalize_loaded_seg(idx_id, def, seg, visible_ts, vfs, manifest, cache, acc)?;
                recovered.push(live);
            } else if let Some(live) = rebuild_missing_seg(
                idx_id,
                def,
                table_defs,
                &table_lookup,
                visible_ts,
                needed,
                load_reps,
                plan_manifest,
                vfs,
                manifest,
                cache,
                max_delta_bytes,
                work_batch,
                &never_closing,
                acc,
            )? {
                check_cancel()?;
                recovered.push(live);
            }
        }

        // Clean up any leftover dropped entries' spilled files.
        for (_, seg) in std::mem::take(&mut self.active) {
            cleanup_recovered_spills(vfs, seg);
        }
        Ok(recovered)
    }
}

type ResolvedRowValues = (RowId, Option<Vec<Value>>, Option<Vec<Value>>);

fn cleanup_recovered_spills<F: SegmentFamily>(vfs: &dyn Vfs, seg: RecoveredSeg<F>) {
    let fids: Vec<FileId> = seg.spilled.iter().map(|(r, _)| r.file.id).collect();
    drop(seg);
    for fid in fids {
        remove_seg_file(vfs, fid);
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_run_mutations(
    run: &[RowMutation],
    run_prevs: &[Option<OwnedPrev>],
    run_images: &[Option<Row>],
    table_id: TableId,
    table_def: &TableDef,
    reader: &dyn TableReader,
    proj_cols: &[ColumnId],
    ts: Timestamp,
    table_replayed: bool,
    blob_reader: &dyn BlobReader,
    mem_guard: &mut MemoryGuard,
) -> Result<Vec<ResolvedRowValues>> {
    let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
    let mut after_patch_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
    if !table_replayed {
        let all_ids: Vec<RowId> = run.iter().map(|m| m.row_id).collect();
        fetch_projected_rows(
            reader,
            table_def,
            proj_cols,
            Timestamp::new(ts.get().saturating_sub(1)),
            &all_ids,
            table_id,
            &mut old_by_row,
            mem_guard,
        )?;
        let patch_ids: Vec<RowId> = run
            .iter()
            .filter(|m| matches!(m.op, MutationOp::Patch { .. }))
            .map(|m| m.row_id)
            .collect();
        if !patch_ids.is_empty() {
            fetch_projected_rows(
                reader,
                table_def,
                proj_cols,
                ts,
                &patch_ids,
                table_id,
                &mut after_patch_by_row,
                mem_guard,
            )?;
        }
    }

    let mut resolved = Vec::with_capacity(run.len());
    let mut extra_bytes = 0u64;
    for (i, m) in run.iter().enumerate() {
        let old_vals = if table_replayed {
            match run_prevs[i].as_ref().and_then(|p| p.row.as_ref()) {
                Some(r) => {
                    let vals = resolve_proj_row(r, table_def, proj_cols, blob_reader)?;
                    extra_bytes = extra_bytes.saturating_add(projected_row_bytes(&vals));
                    Some(vals)
                }
                None => None,
            }
        } else {
            let vals = old_by_row.get(&m.row_id).cloned();
            if let Some(v) = &vals {
                extra_bytes = extra_bytes.saturating_add(projected_row_bytes(v));
            }
            vals
        };
        let new_vals = if table_replayed {
            match Applied::new(m, run_images[i].as_ref(), None).row {
                Some(r) => {
                    let vals = resolve_proj_row(r, table_def, proj_cols, blob_reader)?;
                    extra_bytes = extra_bytes.saturating_add(projected_row_bytes(&vals));
                    Some(vals)
                }
                None => None,
            }
        } else {
            match &m.op {
                MutationOp::Put(row) => {
                    let vals = resolve_proj_row(row, table_def, proj_cols, blob_reader)?;
                    extra_bytes = extra_bytes.saturating_add(projected_row_bytes(&vals));
                    Some(vals)
                }
                MutationOp::Patch { .. } => {
                    let vals = after_patch_by_row.get(&m.row_id).cloned();
                    if let Some(v) = &vals {
                        extra_bytes = extra_bytes.saturating_add(projected_row_bytes(v));
                    }
                    vals
                }
                MutationOp::Delete => None,
            }
        };
        resolved.push((m.row_id, old_vals, new_vals));
    }
    drop(old_by_row);
    drop(after_patch_by_row);
    // Reconcile guard to exact live `resolved` footprint once intermediate maps are dropped.
    mem_guard.clear();
    if extra_bytes > 0 {
        // mem-mandatory: startup WAL replay resolved sub-batch cannot fail on budget exhaustion
        mem_guard.grow_mandatory(extra_bytes);
    }
    Ok(resolved)
}

fn stage_spilled_items<F: SegmentFamily>(
    idx_id: IndexId,
    table: TableId,
    items: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
    seg: &mut RecoveredSeg<F>,
    acc: &mut Step5bAcc,
) {
    for (seg_ref, seg_reader) in items {
        acc.staged_seg_files.push(seg_ref.file.id);
        acc.bytes_written = acc.bytes_written.saturating_add(seg_ref.file.len);
        if seg_ref.is_base {
            seg.base = Some(seg_reader);
        } else {
            seg.deltas.push(seg_reader);
        }
        acc.extra_ops.push(EditOp::IndexSegments {
            index: idx_id,
            edit: IndexSegmentsEdit::Flush {
                table,
                family: F::FAMILY,
                segment: seg_ref,
                replay_from: seg_ref.max_ts,
            },
        });
        seg.replay_from = seg.replay_from.max(seg_ref.max_ts);
    }
}

fn discard_spilled_items<F: SegmentFamily>(
    vfs: &dyn Vfs,
    items: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
) {
    for (seg_ref, seg_reader) in items {
        drop(seg_reader);
        remove_seg_file(vfs, seg_ref.file.id);
    }
}

fn flush_recovered_active_delta<F: SegmentFamily>(
    seg: &RecoveredSeg<F>,
    as_base: bool,
    visible_ts: Timestamp,
    vfs: &dyn Vfs,
    manifest: &ManifestMutex,
    cache: &Arc<dyn SegmentCache>,
) -> Result<(FileId, IndexSegmentRef, Arc<F::Reader>)> {
    let fid = alloc_segment_file_id(manifest)?;
    let seg_ref = match F::flush_delta(super::FlushSegParams {
        vfs,
        file_id: fid,
        def: &seg.def,
        spec: &seg.spec,
        delta: &seg.active,
        as_base,
        prev_lower: visible_ts,
        version_horizon: visible_ts,
    }) {
        Ok(r) => r,
        Err(e) => {
            remove_seg_file(vfs, fid);
            return Err(e);
        }
    };
    let reader = match F::open_reader(super::OpenSegParams {
        vfs,
        def: &seg.def,
        spec: &seg.spec,
        seg_ref: &seg_ref,
        cache: Arc::clone(cache),
    }) {
        Ok(r) => Arc::new(r),
        Err(e) => {
            remove_seg_file(vfs, fid);
            return Err(e);
        }
    };
    Ok((fid, seg_ref, reader))
}

#[allow(clippy::too_many_arguments)]
fn finalize_loaded_seg<F: SegmentFamily>(
    idx_id: IndexId,
    def: &IndexDef,
    mut seg: RecoveredSeg<F>,
    visible_ts: Timestamp,
    vfs: &dyn Vfs,
    manifest: &ManifestMutex,
    cache: &Arc<dyn SegmentCache>,
    acc: &mut Step5bAcc,
) -> Result<RecoveredSegLive<F>> {
    let key = RepKey::Index(idx_id);
    acc.bytes_read = acc.bytes_read.saturating_add(seg.bytes_read);
    let spilled = std::mem::take(&mut seg.spilled);

    if seg.force_pending_retry {
        discard_spilled_items::<F>(vfs, spilled);
        acc.derived_rebuilt.push((
            key,
            "tight-disk ENOSPC sealing spilled segment tail".to_owned(),
        ));
        acc.derived_rebuild_kinds
            .push((key, DerivedRebuildKind::IoError));
        let empty = F::empty_delta(&seg.spec);
        return Ok(RecoveredSegLive {
            def: seg.def,
            spec: seg.spec,
            base: None,
            deltas: Vec::new(),
            active: empty,
            replay_from: seg.replay_from,
            lower: visible_ts,
            upper: visible_ts,
            pending_retry: true,
            stale_manifest_replay_from: Some(seg.replay_from),
        });
    }

    if seg.active.is_empty() {
        stage_spilled_items::<F>(idx_id, def.table, spilled, &mut seg, acc);
        if seg.replay_from < visible_ts {
            seg.replay_from = visible_ts;
            acc.extra_ops.push(EditOp::IndexSegments {
                index: idx_id,
                edit: IndexSegmentsEdit::RaiseReplayFrom {
                    replay_from: visible_ts,
                },
            });
        }
        acc.derived_loaded.push(key);
        return Ok(RecoveredSegLive {
            def: seg.def,
            spec: seg.spec,
            base: seg.base,
            deltas: seg.deltas,
            active: seg.active,
            replay_from: seg.replay_from,
            lower: visible_ts,
            upper: visible_ts,
            pending_retry: false,
            stale_manifest_replay_from: None,
        });
    }

    let mut has_base = seg.base.is_some();
    let mut has_deltas = !seg.deltas.is_empty();
    let active_min_ts = seg.active.min_ts().unwrap_or(visible_ts);
    let mut safe_spilled = Vec::new();
    let mut same_ts_spilled = Vec::new();
    for item in spilled {
        if item.0.is_base {
            has_base = true;
        } else {
            has_deltas = true;
        }
        if item.0.max_ts < active_min_ts {
            safe_spilled.push(item);
        } else {
            same_ts_spilled.push(item);
        }
    }
    let as_base = !has_base && !has_deltas && seg.active.can_flush_as_base();
    match flush_recovered_active_delta(&seg, as_base, visible_ts, vfs, manifest, cache) {
        Ok((fid, seg_ref, reader)) => {
            stage_spilled_items::<F>(idx_id, def.table, safe_spilled, &mut seg, acc);
            stage_spilled_items::<F>(idx_id, def.table, same_ts_spilled, &mut seg, acc);
            #[cfg(debug_assertions)]
            if let Err(reason) = check_next_segment_monotonic(&seg, &seg_ref) {
                panic!("Step 5b flush violated IndexSegmentsEntry monotonicity: {reason}");
            }
            acc.staged_seg_files.push(fid);
            acc.bytes_written = acc.bytes_written.saturating_add(seg_ref.file.len);
            if seg_ref.is_base {
                seg.base = Some(reader);
            } else {
                seg.deltas.push(reader);
            }
            seg.active = F::empty_delta(&seg.spec);
            seg.replay_from = visible_ts;
            acc.extra_ops.push(EditOp::IndexSegments {
                index: idx_id,
                edit: IndexSegmentsEdit::Flush {
                    table: def.table,
                    family: F::FAMILY,
                    segment: seg_ref,
                    replay_from: visible_ts,
                },
            });
        }
        Err(Error::Io(_) | Error::MemoryBudgetExceeded { .. }) if same_ts_spilled.is_empty() => {
            // Tight-disk / tight-memory fallback (`docs/internals/indexes-and-segments.md`): safe prefix spills have
            // `max_ts < active_min_ts`, so staging them keeps `seg.replay_from` strictly below
            // `seg.active`'s earliest commit while retaining `seg.active` in RAM for a later flush.
            stage_spilled_items::<F>(idx_id, def.table, safe_spilled, &mut seg, acc);
        }
        Err(Error::Io(_) | Error::MemoryBudgetExceeded { .. }) => {
            // A chunked commit at `active_min_ts` spilled earlier chunks to disk but its tail hit
            // `ENOSPC` or tight-memory budget (`docs/internals/indexes-and-segments.md`). Never advance `replay_from` past a
            // partial chunked commit, and record the stale manifest `replay_from` so LSM GC
            // preserves pre-images until rebuilt.
            discard_spilled_items::<F>(vfs, same_ts_spilled);
            discard_spilled_items::<F>(vfs, safe_spilled);
            acc.derived_rebuilt.push((
                key,
                "tight-resource fallback on chunked-commit segment tail".to_owned(),
            ));
            acc.derived_rebuild_kinds
                .push((key, DerivedRebuildKind::IoError));
            let empty = F::empty_delta(&seg.spec);
            return Ok(RecoveredSegLive {
                def: seg.def,
                spec: seg.spec,
                base: None,
                deltas: Vec::new(),
                active: empty,
                replay_from: seg.replay_from,
                lower: visible_ts,
                upper: visible_ts,
                pending_retry: true,
                stale_manifest_replay_from: Some(seg.replay_from),
            });
        }
        Err(e) => {
            discard_spilled_items::<F>(vfs, same_ts_spilled);
            discard_spilled_items::<F>(vfs, safe_spilled);
            cleanup_file_ids(vfs, &acc.staged_seg_files);
            return Err(e);
        }
    }

    acc.derived_loaded.push(key);
    Ok(RecoveredSegLive {
        def: seg.def,
        spec: seg.spec,
        base: seg.base,
        deltas: seg.deltas,
        active: seg.active,
        replay_from: seg.replay_from,
        lower: visible_ts,
        upper: visible_ts,
        pending_retry: false,
        stale_manifest_replay_from: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn rebuild_missing_seg<F: SegmentFamily, FTable>(
    idx_id: IndexId,
    def: &IndexDef,
    table_defs: &BTreeMap<TableId, TableDef>,
    table_lookup: &FTable,
    visible_ts: Timestamp,
    _needed: bool,
    load_reps: bool,
    plan_manifest: &ManifestV2,
    vfs: &dyn Vfs,
    manifest: &ManifestMutex,
    cache: &Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    work_batch: usize,
    never_closing: &Arc<dyn Fn() -> bool + Send + Sync>,
    acc: &mut Step5bAcc,
) -> Result<Option<RecoveredSegLive<F>>>
where
    FTable: Fn(TableId) -> Option<(Arc<dyn TableReader>, Option<Arc<LsmAuthority>>)>,
{
    let key = RepKey::Index(idx_id);
    if !acc.derived_rebuilt.iter().any(|(k, _)| *k == key) {
        let reason = if !load_reps {
            "loading disabled"
        } else {
            "no manifest segment entry"
        };
        acc.derived_rebuilt.push((key, reason.to_owned()));
        acc.derived_rebuild_kinds
            .push((key, DerivedRebuildKind::Normal));
    }
    let Some(table_def) = table_defs.get(&def.table) else {
        cleanup_file_ids(vfs, &acc.staged_seg_files);
        return Err(Error::checkpoint_corrupted(
            format!("index {}", def.id),
            format!("index references missing table def {}", def.table),
        ));
    };
    let Some((reader, lsm)) = table_lookup(def.table) else {
        cleanup_file_ids(vfs, &acc.staged_seg_files);
        return Err(Error::checkpoint_corrupted(
            format!("index {}", def.id),
            format!("index references missing table {}", def.table),
        ));
    };
    let Some(spec) = F::spec_from_def(def, table_def) else {
        return Ok(None);
    };
    let ctx = BuildContext::new(
        vfs,
        manifest,
        cache,
        max_delta_bytes,
        work_batch,
        Arc::clone(never_closing),
        None,
    );
    match F::build_base_segment(
        def,
        &spec,
        table_def,
        reader.as_ref(),
        lsm.as_deref(),
        None,
        visible_ts,
        &ctx,
    ) {
        Ok(base_reader) => {
            let base_ref = base_reader.as_ref().map(|r| {
                let sr = r.segment_ref();
                acc.staged_seg_files.push(sr.file.id);
                acc.bytes_written = acc.bytes_written.saturating_add(sr.file.len);
                sr
            });
            acc.extra_ops.push(EditOp::IndexSegments {
                index: idx_id,
                edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
                    index: idx_id,
                    table: def.table,
                    family: F::FAMILY,
                    replay_from: visible_ts,
                    base: base_ref,
                    deltas: Vec::new(),
                }),
            });
            if plan_manifest.derived.contains_key(&key) {
                acc.extra_ops.push(EditOp::Derived { key, state: None });
            }
            let empty = F::empty_delta(&spec);
            Ok(Some(RecoveredSegLive {
                def: def.clone(),
                spec,
                base: base_reader,
                deltas: Vec::new(),
                active: empty,
                replay_from: visible_ts,
                lower: visible_ts,
                upper: visible_ts,
                pending_retry: false,
                stale_manifest_replay_from: None,
            }))
        }
        Err(Error::Io(_)) => {
            // Tight-disk fallback (`docs/internals/indexes-and-segments.md`): register in `PendingRetry` so reopen succeeds
            // cleanly, reads return `NotCovered`, and background maintenance retries. If an older
            // `manifest.index_segments` entry still exists on disk, preserve its `replay_from` so
            // LSM GC cannot compact away pre-images below it before the retry replaces the entry.
            let stale_rf = plan_manifest
                .index_segments
                .get(&idx_id)
                .map(|e| e.replay_from);
            let empty = F::empty_delta(&spec);
            Ok(Some(RecoveredSegLive {
                def: def.clone(),
                spec,
                base: None,
                deltas: Vec::new(),
                active: empty,
                replay_from: stale_rf.unwrap_or(visible_ts),
                lower: visible_ts,
                upper: visible_ts,
                pending_retry: true,
                stale_manifest_replay_from: stale_rf,
            }))
        }
        Err(e) => {
            cleanup_file_ids(vfs, &acc.staged_seg_files);
            Err(e)
        }
    }
}

fn lease_has_room(manifest: &ManifestMutex) -> bool {
    let c = lock_manifest(manifest);
    c.next_id().get() < c.current().next_file_id.get()
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegmentMonotonicityError {
    BaseAfterExisting,
    DeltaNotMonotonic {
        next_min: Timestamp,
        next_max: Timestamp,
        prev_is_base: bool,
        prev_min: Timestamp,
        prev_max: Timestamp,
    },
}

#[cfg(debug_assertions)]
impl std::fmt::Display for SegmentMonotonicityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BaseAfterExisting => {
                f.write_str("cannot install base segment after existing segments")
            }
            Self::DeltaNotMonotonic {
                next_min,
                next_max,
                prev_is_base,
                prev_min,
                prev_max,
            } => write!(
                f,
                "delta [{next_min}, {next_max}] violates monotonicity after {}[{prev_min}, {prev_max}]",
                if *prev_is_base { "base" } else { "delta" }
            ),
        }
    }
}

#[cfg(debug_assertions)]
fn check_next_segment_monotonic<F: SegmentFamily>(
    seg: &RecoveredSeg<F>,
    next: &IndexSegmentRef,
) -> std::result::Result<(), SegmentMonotonicityError> {
    let prev = if let Some((last_ref, _)) = seg.spilled.last() {
        Some((last_ref.is_base, last_ref.min_ts, last_ref.max_ts))
    } else if let Some(last_delta) = seg.deltas.last() {
        let r = last_delta.segment_ref();
        Some((r.is_base, r.min_ts, r.max_ts))
    } else if let Some(base) = &seg.base {
        let r = base.segment_ref();
        Some((r.is_base, r.min_ts, r.max_ts))
    } else {
        None
    };
    if next.is_base {
        if prev.is_some() {
            return Err(SegmentMonotonicityError::BaseAfterExisting);
        }
        return Ok(());
    }
    if let Some((prev_is_base, prev_min, prev_max)) = prev {
        let same_single_ts = !prev_is_base
            && prev_min == prev_max
            && next.min_ts == next.max_ts
            && next.min_ts == prev_max;
        if next.min_ts <= prev_max && !same_single_ts {
            return Err(SegmentMonotonicityError::DeltaNotMonotonic {
                next_min: next.min_ts,
                next_max: next.max_ts,
                prev_is_base,
                prev_min,
                prev_max,
            });
        }
    }
    Ok(())
}

/// Seals `seg.active` as a single-timestamp `[T1, T1]` delta when it holds an unflushed tail
/// sharing `T1 = seg.spilled.last().max_ts` (`< ts`). Never allows `ts > T1` to merge into such
/// a tail (which would emit `[T1, ts]` after `delta[T1, T1]`, violating
/// `IndexSegmentsEntry::check()`). If sealing fails under `ENOSPC` or lease exhaustion, discards
/// partial spills, clears `seg.active`, and sets `seg.force_pending_retry = true` (`docs/internals/indexes-and-segments.md`).
fn seal_same_ts_tail_before<F: SegmentFamily>(
    seg: &mut RecoveredSeg<F>,
    ts: Timestamp,
    vfs: &dyn Vfs,
    manifest: &ManifestMutex,
    cache: &Arc<dyn SegmentCache>,
) -> Result<bool> {
    if seg.force_pending_retry {
        return Ok(false);
    }
    let Some(active_min) = seg.active.min_ts() else {
        return Ok(true);
    };
    if active_min >= ts {
        return Ok(true);
    }
    if !seg
        .spilled
        .last()
        .is_some_and(|(r, _)| r.max_ts == active_min)
    {
        return Ok(true);
    }
    let sealed =
        lease_has_room(manifest) && try_spill_recovered_seg(seg, vfs, manifest, cache, false)?;
    if !sealed {
        let spilled = std::mem::take(&mut seg.spilled);
        discard_spilled_items::<F>(vfs, spilled);
        seg.active = F::empty_delta(&seg.spec);
        seg.force_pending_retry = true;
        return Ok(false);
    }
    Ok(true)
}

fn try_spill_recovered_seg<F: SegmentFamily>(
    seg: &mut RecoveredSeg<F>,
    vfs: &dyn Vfs,
    manifest: &ManifestMutex,
    cache: &Arc<dyn SegmentCache>,
    allow_as_base: bool,
) -> Result<bool> {
    let fid = alloc_segment_file_id(manifest)?;
    let as_base = allow_as_base
        && seg.base.is_none()
        && seg.deltas.is_empty()
        && seg.spilled.is_empty()
        && seg.active.can_flush_as_base();
    let spill_ts = seg.active.max_ts();
    let seg_ref = match F::flush_delta(super::FlushSegParams {
        vfs,
        file_id: fid,
        def: &seg.def,
        spec: &seg.spec,
        delta: &seg.active,
        as_base,
        prev_lower: seg.lower,
        version_horizon: spill_ts,
    }) {
        Ok(r) => r,
        Err(e) => {
            remove_seg_file(vfs, fid);
            if matches!(e, Error::Io(_) | Error::MemoryBudgetExceeded { .. }) {
                return Ok(false);
            }
            return Err(e);
        }
    };
    #[cfg(debug_assertions)]
    if let Err(reason) = check_next_segment_monotonic(seg, &seg_ref) {
        remove_seg_file(vfs, fid);
        panic!("replay spill violated IndexSegmentsEntry monotonicity: {reason}");
    }
    match F::open_reader(super::OpenSegParams {
        vfs,
        def: &seg.def,
        spec: &seg.spec,
        seg_ref: &seg_ref,
        cache: Arc::clone(cache),
    }) {
        Ok(r) => {
            seg.spilled.push((seg_ref, Arc::new(r)));
            seg.active = F::empty_delta(&seg.spec);
            seg.lower = seg.lower.max(spill_ts);
            Ok(true)
        }
        Err(e) => {
            remove_seg_file(vfs, fid);
            if matches!(e, Error::Io(_) | Error::MemoryBudgetExceeded { .. }) {
                return Ok(false);
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_projected_rows(
    reader: &dyn TableReader,
    table_def: &TableDef,
    proj_cols: &[ColumnId],
    at_ts: Timestamp,
    ids: &[RowId],
    table_id: TableId,
    out: &mut BTreeMap<RowId, Vec<Value>>,
    mem_guard: &mut MemoryGuard,
) -> Result<()> {
    if at_ts == Timestamp::ZERO || ids.is_empty() {
        return Ok(());
    }
    for chunk in ids.chunks(4096) {
        let batch = reader
            .multi_get(
                at_ts,
                chunk,
                Projection::Columns {
                    def: table_def,
                    columns: proj_cols,
                },
                ReadCache::Fill,
                None,
            )?
            .into_batch()
            .ok_or_else(|| {
                Error::checkpoint_corrupted(
                    format!("table {table_id}"),
                    "projected multi_get did not return column batch".to_owned(),
                )
            })?;
        let mut chunk_bytes = 0u64;
        let mut rows_out = Vec::with_capacity(batch.row_ids.len());
        for (j, &rid) in batch.row_ids.iter().enumerate() {
            let vals: Vec<Value> = batch.columns.iter().map(|c| c.get(j)).collect();
            chunk_bytes = chunk_bytes.saturating_add(projected_row_bytes(&vals));
            rows_out.push((rid, vals));
        }
        // mem-mandatory: startup WAL replay derived pre-image map cannot fail on budget exhaustion
        mem_guard.grow_mandatory(chunk_bytes);
        for (rid, vals) in rows_out {
            out.insert(rid, vals);
        }
    }
    Ok(())
}

fn resolve_proj_row(
    row: &Row,
    table_def: &TableDef,
    proj_cols: &[ColumnId],
    blob_reader: &dyn BlobReader,
) -> Result<Vec<Value>> {
    let mut vals = Vec::with_capacity(proj_cols.len());
    for &col in proj_cols {
        // blob-budget: segment recovery/rebuild runs outside query ReadBudget
        let v = resolve_slot_cow(row, table_def, col, blob_reader)?;
        vals.push(v.into_owned());
    }
    Ok(vals)
}

/// Removes `.seg` files listed in `fids` (best-effort cleanup on Step 5b abort).
pub fn cleanup_file_ids(vfs: &dyn Vfs, fids: &[FileId]) {
    for &fid in fids {
        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
    }
}

fn family_label(family: IndexSegmentFamily) -> &'static str {
    match family {
        IndexSegmentFamily::Bitmap => "bitmap",
        IndexSegmentFamily::JsonBitmap => "json",
        IndexSegmentFamily::Fulltext => "fts",
    }
}
