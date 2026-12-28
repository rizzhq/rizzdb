//! Unified WAL recovery and Step 5b finalization for all segmented derived-index families
//! (`ADR-0107`).
//!
//! Collapses the 3× duplicated manifest-open, DDL replay, chunked-commit pre-spill, row-mutation
//! replay, and Step 5b flush/base-rebuild paths in `recovery.rs` into one generic
//! [`RecoveredSegMap<F>`], applying tight-disk `Error::Io` (`ENOSPC`) fallback uniformly across
//! Bitmap, JsonBitmap, and Fulltext for both delta flushes and base rebuilds on reopen.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{
    ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::{SegmentDelta, SegmentReader};
use rizzdb_log::checkpoint::Checkpointer;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{
    EditOp, IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry, ManifestV2,
    RepKey,
};
use rizzdb_log::recovery::OwnedPrev;
use rizzdb_log::{CommitRecord, MutationOp, Vfs};
use rizzdb_sync::sync::EngineMutex;

use crate::authority::lock_manifest;
use crate::table::{LsmStorage, Projection, TableReader};
use rizzdb_core::BlobReader;

use super::{BuildContext, SegmentFamily, alloc_segment_file_id, remove_seg_file};

/// In-flight recovered state for one segmented derived index during WAL replay.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct RecoveredSeg<F: SegmentFamily> {
    pub(crate) def: IndexDef,
    pub(crate) spec: F::Spec,
    pub(crate) base: Option<Arc<F::Reader>>,
    pub(crate) deltas: Vec<Arc<F::Reader>>,
    pub(crate) active: F::Delta,
    pub(crate) spilled: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) upper: Timestamp,
    pub(crate) bytes_read: u64,
}

/// Finalized recovered segmented index handed from `recovery::open` to `EngineInner::from_parts`.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct RecoveredSegLive<F: SegmentFamily> {
    pub(crate) def: IndexDef,
    pub(crate) spec: F::Spec,
    pub(crate) base: Option<Arc<F::Reader>>,
    pub(crate) deltas: Vec<Arc<F::Reader>>,
    pub(crate) active: F::Delta,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) upper: Timestamp,
    /// When `true`, base rebuild on reopen hit `Error::Io` (`ENOSPC`); register in
    /// `BuildState::PendingRetry` so `Engine::open` succeeds and background maintenance rebuilds
    /// once disk space is available (`ADR-0107`).
    pub(crate) pending_retry: bool,
}

/// Mutable Step 5b output accumulator shared across all 3 families in `recovery::open`.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct Step5bAcc {
    pub(crate) extra_ops: Vec<EditOp>,
    pub(crate) staged_seg_files: Vec<FileId>,
    pub(crate) derived_loaded: Vec<RepKey>,
    pub(crate) derived_rebuilt: Vec<(RepKey, String)>,
    pub(crate) derived_rebuild_kinds: Vec<(RepKey, rizzdb_log::recovery::DerivedRebuildKind)>,
    pub(crate) bytes_read: u64,
    pub(crate) bytes_written: u64,
}

/// Generic per-family map of recovered segmented indexes used by `recovery::open`.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct RecoveredSegMap<F: SegmentFamily> {
    pub(crate) active: BTreeMap<IndexId, RecoveredSeg<F>>,
    pub(crate) uncreated: BTreeMap<IndexId, IndexSegmentsEntry>,
}

impl<F: SegmentFamily> Default for RecoveredSegMap<F> {
    fn default() -> Self {
        Self {
            active: BTreeMap::new(),
            uncreated: BTreeMap::new(),
        }
    }
}

fn classify_segment_load_err(
    err: Error,
) -> Result<(rizzdb_log::recovery::DerivedRebuildKind, Error)> {
    match err {
        e @ (Error::MemoryBudgetExceeded { .. } | Error::QueryCancelled { .. }) => Err(e),
        e @ Error::Io { .. } => Ok((rizzdb_log::recovery::DerivedRebuildKind::IoError, e)),
        e => Ok((rizzdb_log::recovery::DerivedRebuildKind::Corrupted, e)),
    }
}

impl<F: SegmentFamily> RecoveredSegMap<F> {
    /// Opens a single manifest `IndexSegmentsEntry` into a [`RecoveredSeg<F>`].
    pub(crate) fn open_entry(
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
        })
    }

    /// Loads one manifest entry belonging to family `F`: opens it if present and live in the
    /// checkpoint catalog, or stashes it in `uncreated` for post-checkpoint `CreateIndex` replay.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load_manifest_entry(
        &mut self,
        idx_id: IndexId,
        entry: &IndexSegmentsEntry,
        catalog_def: Option<&IndexDef>,
        is_dropped_or_failed: bool,
        table_def: Option<&TableDef>,
        vfs: &dyn Vfs,
        cache: &Arc<dyn SegmentCache>,
        rebuilt: &mut Vec<(RepKey, String)>,
        rebuilt_kinds: &mut Vec<(RepKey, rizzdb_log::recovery::DerivedRebuildKind)>,
    ) -> Result<()> {
        debug_assert_eq!(entry.family, F::FAMILY);
        if let Some(def) = catalog_def {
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
        } else {
            self.uncreated.insert(idx_id, entry.clone());
        }
        Ok(())
    }

    pub(crate) fn keep_row(&self, table: TableId) -> bool {
        self.active.values().any(|s| s.def.table == table)
    }

    pub(crate) fn min_replay_from(&self, table: TableId) -> Option<Timestamp> {
        self.active
            .values()
            .filter(|s| s.def.table == table)
            .map(|s| s.replay_from)
            .min()
    }

    /// Attaches a post-checkpoint manifest entry when WAL replay encounters its `CreateIndex`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_create_index(
        &mut self,
        def: &IndexDef,
        table_def: Option<&TableDef>,
        load_reps: bool,
        vfs: &dyn Vfs,
        cache: &Arc<dyn SegmentCache>,
        rebuilt: &mut Vec<(RepKey, String)>,
        rebuilt_kinds: &mut Vec<(RepKey, rizzdb_log::recovery::DerivedRebuildKind)>,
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

    /// Removes a dropped index during WAL replay and cleans up any spilled temp `.seg` files.
    pub(crate) fn on_drop_index(&mut self, index: IndexId, vfs: &dyn Vfs) {
        if let Some(seg) = self.active.remove(&index) {
            let fids: Vec<FileId> = seg.spilled.iter().map(|(r, _)| r.file.id).collect();
            drop(seg);
            for fid in fids {
                remove_seg_file(vfs, fid);
            }
        }
        self.uncreated.remove(&index);
    }

    /// Removes all indexes on a dropped table during WAL replay.
    pub(crate) fn on_drop_table(&mut self, table: TableId, vfs: &dyn Vfs) {
        let ids: Vec<IndexId> = self
            .active
            .iter()
            .filter(|(_, s)| s.def.table == table)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.on_drop_index(id, vfs);
        }
        self.uncreated.retain(|_, e| e.table != table);
    }

    /// Pre-spills any non-empty delta carrying commits strictly older than `ts` before a chunked
    /// commit begins. Returns `Ok(true)` if any pre-spill was skipped due to exhausted lease or
    /// `Error::Io` (setting `derived_spill_blocked`).
    pub(crate) fn pre_spill_before_chunked(
        &mut self,
        ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        cache: &Arc<dyn SegmentCache>,
    ) -> Result<bool> {
        let mut blocked = false;
        for seg in self.active.values_mut() {
            if seg.active.is_empty() || !seg.active.min_ts().is_some_and(|m| m < ts) {
                continue;
            }
            if !lease_has_room(manifest) {
                blocked = true;
                continue;
            }
            if !try_spill_recovered_seg(seg, vfs, manifest, cache, true)? {
                blocked = true;
            }
        }
        Ok(blocked)
    }

    /// Replays one `CommitRecord`'s mutations into every loaded index of family `F` whose
    /// `replay_from < record.commit_ts`, spilling if `active >= replay_spill_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_commit<FApplies, FTable>(
        &mut self,
        record: &CommitRecord,
        prevs: &[Option<OwnedPrev>],
        images: &[Option<Row>],
        applies_table: FApplies,
        table_info: FTable,
        blob_reader: &dyn BlobReader,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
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
        let mut run_at = 0;
        for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
            let run_prevs = &prevs[run_at..run_at + run.len()];
            let run_images = &images[run_at..run_at + run.len()];
            run_at += run.len();
            let table_id = run[0].table;
            let target_ids: Vec<IndexId> = self
                .active
                .iter()
                .filter(|(_, s)| s.def.table == table_id && s.replay_from < ts)
                .map(|(&id, _)| id)
                .collect();
            if target_ids.is_empty() {
                continue;
            }
            let table_replayed = applies_table(table_id);
            let Some((table_def, reader)) = table_info(table_id) else {
                continue;
            };

            let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
            for &idx_id in &target_ids {
                if let Some(seg) = self.active.get(&idx_id) {
                    for c in F::indexed_columns(&seg.def, &seg.spec) {
                        col_set.insert(c);
                    }
                }
            }
            let proj_cols: Vec<ColumnId> = col_set.into_iter().collect();

            let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            let mut after_patch_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            if !table_replayed {
                fetch_projected_rows(
                    reader.as_ref(),
                    &table_def,
                    &proj_cols,
                    Timestamp::new(ts.get().saturating_sub(1)),
                    &run.iter().map(|m| m.row_id).collect::<Vec<_>>(),
                    table_id,
                    &mut old_by_row,
                )?;
                let patch_ids: Vec<RowId> = run
                    .iter()
                    .filter(|m| matches!(m.op, MutationOp::Patch { .. }))
                    .map(|m| m.row_id)
                    .collect();
                if !patch_ids.is_empty() {
                    fetch_projected_rows(
                        reader.as_ref(),
                        &table_def,
                        &proj_cols,
                        ts,
                        &patch_ids,
                        table_id,
                        &mut after_patch_by_row,
                    )?;
                }
            }

            // Resolve old/new projected values once per mutation in `run`.
            let mut resolved = Vec::with_capacity(run.len());
            for (i, m) in run.iter().enumerate() {
                let old_vals = if table_replayed {
                    match run_prevs[i].as_ref().and_then(|p| p.row.as_ref()) {
                        Some(r) => Some(resolve_proj_row(r, &table_def, &proj_cols, blob_reader)?),
                        None => None,
                    }
                } else {
                    old_by_row.get(&m.row_id).cloned()
                };
                let new_vals = if table_replayed {
                    match crate::authority::Applied::new(m, run_images[i].as_ref(), None).row {
                        Some(r) => Some(resolve_proj_row(r, &table_def, &proj_cols, blob_reader)?),
                        None => None,
                    }
                } else {
                    match &m.op {
                        MutationOp::Put(row) => {
                            Some(resolve_proj_row(row, &table_def, &proj_cols, blob_reader)?)
                        }
                        MutationOp::Patch { .. } => after_patch_by_row.get(&m.row_id).cloned(),
                        MutationOp::Delete => None,
                    }
                };
                resolved.push((m.row_id, old_vals, new_vals));
            }

            for idx_id in target_ids {
                let Some(seg) = self.active.get_mut(&idx_id) else {
                    continue;
                };
                let mut changes = Vec::with_capacity(resolved.len());
                for (rid, old_v, new_v) in &resolved {
                    if let Some(ch) = F::extract_recovery_change(
                        &seg.def,
                        &seg.spec,
                        *rid,
                        &proj_cols,
                        old_v.as_deref(),
                        new_v.as_deref(),
                    ) {
                        changes.push(ch);
                    }
                }
                if !changes.is_empty() {
                    seg.active.apply_row_changes(ts, &changes);
                    seg.upper = seg.upper.max(ts);
                    if !derived_spill_blocked
                        && seg.active.approx_bytes() >= replay_spill_bytes
                        && lease_has_room(manifest)
                    {
                        let _ =
                            try_spill_recovered_seg(seg, vfs, manifest, cache, !in_chunked_commit)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Unified Step 5b finalization for all live indexes of family `F` (`ADR-0107`):
    /// - Loaded indexes: stages spilled segments + flushes remaining `active` delta (with
    ///   tight-disk `Error::Io` fallback keeping `active` in RAM and `replay_from` unchanged).
    /// - Missing indexes: rebuilds base `.seg` at `visible_ts` (with tight-disk `Error::Io`
    ///   fallback registering `pending_retry = true` so `Engine::open` succeeds and background
    ///   maintenance retries).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finalize_step_5b<FTable>(
        mut self,
        live_indexes: &[(IndexId, IndexDef)],
        table_defs: &BTreeMap<TableId, TableDef>,
        table_lookup: FTable,
        visible_ts: Timestamp,
        needed: bool,
        load_reps: bool,
        plan_manifest: &ManifestV2,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        cache: &Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        work_batch: usize,
        acc: &mut Step5bAcc,
    ) -> Result<Vec<RecoveredSegLive<F>>>
    where
        FTable: Fn(TableId) -> Option<(Arc<dyn TableReader>, Option<LsmStorage>)>,
    {
        let mut recovered = Vec::new();
        let never_closing: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);

        for (idx_id, def) in live_indexes {
            let idx_id = *idx_id;
            let key = RepKey::Index(idx_id);
            if let Some(mut seg) = self.active.remove(&idx_id) {
                acc.bytes_read = acc.bytes_read.saturating_add(seg.bytes_read);
                let mut has_base = seg.base.is_some();
                let mut has_deltas = !seg.deltas.is_empty();
                let spilled: Vec<(IndexSegmentRef, Arc<F::Reader>)> =
                    std::mem::take(&mut seg.spilled);

                let stage_spilled = |items: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
                                     seg: &mut RecoveredSeg<F>,
                                     acc: &mut Step5bAcc| {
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
                                table: def.table,
                                family: F::FAMILY,
                                segment: seg_ref,
                                replay_from: seg_ref.max_ts,
                            },
                        });
                        seg.replay_from = seg.replay_from.max(seg_ref.max_ts);
                    }
                };
                let discard_spilled = |items: Vec<(IndexSegmentRef, Arc<F::Reader>)>| {
                    for (seg_ref, seg_reader) in items {
                        drop(seg_reader);
                        remove_seg_file(vfs, seg_ref.file.id);
                    }
                };

                if !seg.active.is_empty() {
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
                    let flush_res: Result<(FileId, IndexSegmentRef, Arc<F::Reader>)> = (|| {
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
                    })(
                    );

                    match flush_res {
                        Ok((fid, seg_ref, reader)) => {
                            stage_spilled(safe_spilled, &mut seg, acc);
                            stage_spilled(same_ts_spilled, &mut seg, acc);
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
                        Err(Error::Io { .. }) if same_ts_spilled.is_empty() => {
                            // Tight-disk fallback (`ADR-0107`): safe prefix spills have
                            // `max_ts < active_min_ts`, so staging them keeps `seg.replay_from`
                            // strictly below `seg.active`'s earliest commit while retaining
                            // `seg.active` in RAM for a later flush.
                            stage_spilled(safe_spilled, &mut seg, acc);
                        }
                        Err(Error::Io { .. }) => {
                            // A chunked commit at `active_min_ts` spilled earlier chunks to disk
                            // but its tail hit `ENOSPC` (`ADR-0107`). Never advance `replay_from`
                            // past a partial chunked commit: discard unmanifested spilled `.seg`
                            // files and transition to `PendingRetry` so reads fall back cleanly
                            // and maintenance rebuilds a fresh base once disk space returns.
                            discard_spilled(same_ts_spilled);
                            discard_spilled(safe_spilled);
                            acc.derived_loaded.push(key);
                            let empty = F::empty_delta(&seg.spec);
                            recovered.push(RecoveredSegLive {
                                def: seg.def,
                                spec: seg.spec,
                                base: None,
                                deltas: Vec::new(),
                                active: empty,
                                replay_from: seg.replay_from,
                                lower: visible_ts,
                                upper: visible_ts,
                                pending_retry: true,
                            });
                            continue;
                        }
                        Err(e) => {
                            discard_spilled(same_ts_spilled);
                            discard_spilled(safe_spilled);
                            cleanup_file_ids(vfs, &acc.staged_seg_files);
                            return Err(e);
                        }
                    }
                } else {
                    stage_spilled(spilled, &mut seg, acc);
                    if seg.replay_from < visible_ts {
                        seg.replay_from = visible_ts;
                        acc.extra_ops.push(EditOp::IndexSegments {
                            index: idx_id,
                            edit: IndexSegmentsEdit::RaiseReplayFrom {
                                replay_from: visible_ts,
                            },
                        });
                    }
                }

                acc.derived_loaded.push(key);
                recovered.push(RecoveredSegLive {
                    def: seg.def,
                    spec: seg.spec,
                    base: seg.base,
                    deltas: seg.deltas,
                    active: seg.active,
                    replay_from: seg.replay_from,
                    lower: visible_ts,
                    upper: visible_ts,
                    pending_retry: false,
                });
            } else {
                if !acc.derived_rebuilt.iter().any(|(k, _)| *k == key) {
                    let reason = if !load_reps {
                        "loading disabled"
                    } else {
                        "no manifest segment entry"
                    };
                    acc.derived_rebuilt.push((key, reason.to_owned()));
                    acc.derived_rebuild_kinds
                        .push((key, rizzdb_log::recovery::DerivedRebuildKind::Normal));
                }
                let Some(table_def) = table_defs.get(&def.table) else {
                    cleanup_file_ids(vfs, &acc.staged_seg_files);
                    return Err(Error::CheckpointCorrupted {
                        file: format!("index {}", def.id),
                        reason: format!("index references missing table def {}", def.table),
                    });
                };
                let Some((reader, lsm)) = table_lookup(def.table) else {
                    cleanup_file_ids(vfs, &acc.staged_seg_files);
                    return Err(Error::CheckpointCorrupted {
                        file: format!("index {}", def.id),
                        reason: format!("index references missing table {}", def.table),
                    });
                };
                let Some(spec) = F::spec_from_def(def, table_def) else {
                    continue;
                };
                let ctx = BuildContext::new(
                    vfs,
                    manifest,
                    cache,
                    max_delta_bytes,
                    work_batch,
                    Arc::clone(&never_closing),
                    None,
                );
                match F::build_base_segment(
                    def,
                    &spec,
                    table_def,
                    reader.as_ref(),
                    lsm.as_ref(),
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
                        if F::FAMILY == IndexSegmentFamily::Bitmap
                            && !needed
                            && plan_manifest.derived.contains_key(&key)
                        {
                            acc.extra_ops.push(EditOp::Derived { key, state: None });
                        }
                        let empty = F::empty_delta(&spec);
                        recovered.push(RecoveredSegLive {
                            def: def.clone(),
                            spec,
                            base: base_reader,
                            deltas: Vec::new(),
                            active: empty,
                            replay_from: visible_ts,
                            lower: visible_ts,
                            upper: visible_ts,
                            pending_retry: false,
                        });
                    }
                    Err(Error::Io { .. }) => {
                        // Tight-disk fallback (`ADR-0107`): register in `PendingRetry` so reopen
                        // succeeds cleanly, reads return `NotCovered`, and background maintenance
                        // rebuilds once disk space is available.
                        let empty = F::empty_delta(&spec);
                        recovered.push(RecoveredSegLive {
                            def: def.clone(),
                            spec,
                            base: None,
                            deltas: Vec::new(),
                            active: empty,
                            replay_from: visible_ts,
                            lower: visible_ts,
                            upper: visible_ts,
                            pending_retry: true,
                        });
                    }
                    Err(e) => {
                        cleanup_file_ids(vfs, &acc.staged_seg_files);
                        return Err(e);
                    }
                }
            }
        }

        // Clean up any leftover dropped entries' spilled files.
        for (_, seg) in self.active {
            let fids: Vec<FileId> = seg.spilled.iter().map(|(r, _)| r.file.id).collect();
            drop(seg);
            for fid in fids {
                remove_seg_file(vfs, fid);
            }
        }
        Ok(recovered)
    }
}

fn lease_has_room(manifest: &EngineMutex<Checkpointer>) -> bool {
    let (c, _rank) = lock_manifest(manifest);
    c.next_id().get() < c.current().next_file_id.get()
}

fn try_spill_recovered_seg<F: SegmentFamily>(
    seg: &mut RecoveredSeg<F>,
    vfs: &dyn Vfs,
    manifest: &EngineMutex<Checkpointer>,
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
            if matches!(e, Error::Io { .. }) {
                return Ok(false);
            }
            return Err(e);
        }
    };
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
            if matches!(e, Error::Io { .. }) {
                return Ok(false);
            }
            Err(e)
        }
    }
}

fn fetch_projected_rows(
    reader: &dyn TableReader,
    table_def: &TableDef,
    proj_cols: &[ColumnId],
    at_ts: Timestamp,
    ids: &[RowId],
    table_id: TableId,
    out: &mut BTreeMap<RowId, Vec<Value>>,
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
                crate::table::ReadCache::Fill,
                None,
            )?
            .into_batch()
            .ok_or_else(|| Error::CheckpointCorrupted {
                file: format!("table {table_id}"),
                reason: "projected multi_get did not return column batch".to_owned(),
            })?;
        for (j, &rid) in batch.row_ids.iter().enumerate() {
            out.insert(rid, batch.columns.iter().map(|c| c.get(j)).collect());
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
        let v = crate::blobs::resolve_slot_cow(row, table_def, col, blob_reader)?;
        vals.push(v.into_owned());
    }
    Ok(vals)
}

/// Removes `.seg` files listed in `fids` (best-effort cleanup on Step 5b abort).
pub(crate) fn cleanup_file_ids(vfs: &dyn Vfs, fids: &[FileId]) {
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
