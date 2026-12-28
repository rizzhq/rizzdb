//! Tiered base-build spill compaction and retryable post-commit build lifecycle for
//! [`SegmentedIndexStore`] (`ADR-0107`).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rizzdb_core::{Error, IndexDef, Result, TableDef, Timestamp};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::{SegmentDelta, SegmentReader};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::Checkpointer;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::IndexSegmentRef;
use rizzdb_sync::sync::{EngineMutex, engine_lock};

use crate::authority::lock_manifest;
use crate::registry::{MaintenancePurpose, PinKind, SnapshotRegistry};
use crate::{EngineInner, RepId};

use super::{
    BuildState, LiveSegmentIndex, SegmentFamily, SegmentedIndexStore, alloc_segment_file_id,
    remove_seg_file, uncached_segment_cache,
};

/// Maximum number of intermediate temporary `.seg` files retained during a base build before
/// tiered compaction folds them into one intermediate `.seg` file (`ADR-0107`).
pub(crate) const SPILL_MERGE_FANIN: usize = 8;

/// Shared context passed into [`SegmentFamily::build_base_segment`].
pub(crate) struct BuildContext<'a> {
    pub(crate) vfs: &'a dyn Vfs,
    pub(crate) manifest: &'a EngineMutex<Checkpointer>,
    pub(crate) cache: &'a Arc<dyn SegmentCache>,
    pub(crate) max_delta_bytes: u64,
    pub(crate) work_batch: usize,
    check_closing: Arc<dyn Fn() -> bool + Send + Sync>,
    spill_live: Option<&'a dyn Fn() -> Result<()>>,
}

impl<'a> BuildContext<'a> {
    pub(crate) fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a EngineMutex<Checkpointer>,
        cache: &'a Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        work_batch: usize,
        check_closing: Arc<dyn Fn() -> bool + Send + Sync>,
        spill_live: Option<&'a dyn Fn() -> Result<()>>,
    ) -> Self {
        Self {
            vfs,
            manifest,
            cache,
            max_delta_bytes,
            work_batch: work_batch.max(1),
            check_closing,
            spill_live,
        }
    }

    /// Clones the closing/dropped predicate for `'static` parallel build worker closures.
    #[inline]
    pub(crate) fn closing_checker(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::clone(&self.check_closing)
    }

    /// Checks whether the engine is closing or the index was dropped at a chunk boundary.
    #[inline]
    pub(crate) fn check_closing(&self) -> Result<()> {
        if (self.check_closing)() {
            return Err(Error::Closed);
        }
        Ok(())
    }

    /// Spills any frozen concurrent `> S` deltas accumulated on the building index into staged
    /// temp `.seg` files so RAM stays bounded during long base scans (`ADR-0107`).
    #[inline]
    pub(crate) fn maybe_spill_concurrent_deltas(&self) -> Result<()> {
        if let Some(f) = self.spill_live {
            f()?;
        }
        Ok(())
    }

    /// Registers an active `MaintenanceRecovery` consumer and returns `(consumer_guard, cap_bytes)`
    /// bounded by `MemoryManager::fair_budget(MaintenanceRecovery, min_bytes)` (`ADR-0113`).
    pub(crate) fn maintenance_budget(
        &self,
        max_cap: u64,
        min_bytes: u64,
    ) -> (rizzdb_core::ConsumerGuard, u64) {
        let mem = self.cache.memory();
        let consumer = mem.register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let fair = consumer.fair_budget(min_bytes);
        let cap = max_cap.min(fair);
        (consumer, cap)
    }

    /// Computes the current wave budget from `consumer.fair_budget` (capped at `max_cap`) and
    /// acquires a best-effort [`rizzdb_core::MemoryGuard`] in `MaintenanceRecovery` so concurrent
    /// base builds and LSM flushes share the budget (`ADR-0113`).
    pub(crate) fn reserve_build_wave(
        &self,
        consumer: &rizzdb_core::ConsumerGuard,
        max_cap: u64,
        min_bytes: u64,
    ) -> (usize, Option<rizzdb_core::MemoryGuard>) {
        let mem = self.cache.memory();
        let fair = consumer.fair_budget(min_bytes);
        let desired = max_cap.min(fair);
        if desired == 0 {
            return (0, None);
        }
        if let Some(g) = mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, desired) {
            return (usize::try_from(desired).unwrap_or(usize::MAX), Some(g));
        }
        let rem = mem.remaining(rizzdb_core::MemoryClass::MaintenanceRecovery);
        let fallback = rem.min(desired);
        let floor = min_bytes.min(desired);
        if fallback >= floor
            && let Some(g) =
                mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, fallback)
        {
            return (usize::try_from(fallback).unwrap_or(usize::MAX), Some(g));
        }
        let g = mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, floor);
        (usize::try_from(floor).unwrap_or(usize::MAX), g)
    }
}

/// Runs budgeted, adaptive parallel waves over `(RunHandle, group_idx)` pairs for clean-run base
/// segment builds (`ADR-0107`, `ADR-0113`).
///
/// Each worker processes its slice up to `per_shard_budget` bytes while polling the closing/dropped
/// predicate, returning `(shard, consumed_groups, approx_bytes)`. Unconsumed tail groups are
/// re-queued into the next wave automatically so no single wave exceeds `wave_budget`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_clean_run_waves<T, FBuild, FWave>(
    ctx: &BuildContext<'_>,
    consumer: &rizzdb_core::ConsumerGuard,
    executor: Option<&dyn crate::Executor>,
    index_id: rizzdb_core::IndexId,
    all_groups: &[(Arc<rizzdb_lsm::RunHandle>, usize)],
    max_wave_cap: u64,
    min_wave_bytes: u64,
    mut build_shard: FBuild,
    mut on_wave: FWave,
) -> Result<()>
where
    T: Send + 'static,
    FBuild: FnMut(
        Vec<(Arc<rizzdb_lsm::RunHandle>, usize)>,
        u64,
        Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Box<dyn FnOnce() -> Result<(T, usize, u64)> + Send>,
    FWave: FnMut(Vec<T>, bool) -> Result<()>,
{
    let workers = executor.map_or(0, crate::Executor::concurrent_workers);
    let max_workers = if workers >= 1 {
        (1 + workers).min(8)
    } else {
        1
    };
    let mut cursor_idx = 0usize;
    let mut overflow_groups: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
    let mut groups_per_worker: usize = 8;

    while cursor_idx < all_groups.len() || !overflow_groups.is_empty() {
        ctx.check_closing()?;
        ctx.maybe_spill_concurrent_deltas()?;
        let (wave_budget, wave_guard) =
            ctx.reserve_build_wave(consumer, max_wave_cap, min_wave_bytes);
        let budget_workers = (wave_budget / (min_wave_bytes as usize).max(1)).clamp(1, max_workers);
        if wave_budget <= 256 * 1024 {
            groups_per_worker = groups_per_worker.min(2);
        }

        let mut wave_input: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
        if !overflow_groups.is_empty() {
            wave_input.append(&mut overflow_groups);
        }
        let max_wave = groups_per_worker.saturating_mul(budget_workers).max(1);
        if wave_input.len() < max_wave && cursor_idx < all_groups.len() {
            let take = (max_wave - wave_input.len()).min(all_groups.len() - cursor_idx);
            wave_input.extend_from_slice(&all_groups[cursor_idx..cursor_idx + take]);
            cursor_idx += take;
        }
        if wave_input.is_empty() {
            break;
        }

        let num_shards = budget_workers.min(wave_input.len()).max(1);
        let per_shard_budget = ((wave_budget / num_shards) as u64).max(min_wave_bytes);
        let wave_len = wave_input.len();
        let mut tasks = Vec::with_capacity(num_shards);
        let mut slices: Vec<Vec<(Arc<rizzdb_lsm::RunHandle>, usize)>> =
            Vec::with_capacity(num_shards);
        for s in 0..num_shards {
            let start = (s * wave_len) / num_shards;
            let end = ((s + 1) * wave_len) / num_shards;
            let slice = wave_input[start..end].to_vec();
            slices.push(slice.clone());
            tasks.push(build_shard(slice, per_shard_budget, ctx.closing_checker()));
        }

        let results =
            crate::executor::run_parallel(executor, crate::TaskName::Build(index_id), tasks)?;
        drop(wave_guard);

        let mut shards = Vec::with_capacity(results.len());
        let mut total_consumed = 0usize;
        let mut total_bytes = 0u64;
        for ((shard, consumed, est_bytes), slice) in results.into_iter().zip(slices) {
            total_consumed += consumed;
            total_bytes = total_bytes.saturating_add(est_bytes);
            if consumed < slice.len() {
                overflow_groups.extend_from_slice(&slice[consumed..]);
            }
            shards.push(shard);
        }
        if total_consumed > 0 && total_bytes > 0 {
            let avg_per_group = (total_bytes / total_consumed as u64).max(4096);
            groups_per_worker = usize::try_from(per_shard_budget / avg_per_group)
                .unwrap_or(64)
                .clamp(1, 64);
        }
        let is_final_wave = cursor_idx >= all_groups.len() && overflow_groups.is_empty();
        on_wave(shards, is_final_wave)?;
    }
    Ok(())
}

/// RAII manager for temporary `.seg` spill files during base-segment construction with tiered
/// compaction (`SPILL_MERGE_FANIN = 8`) and automatic disk cleanup on drop (`ADR-0107`).
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct TempSegSpill<'a, F: SegmentFamily> {
    vfs: &'a dyn Vfs,
    manifest: &'a EngineMutex<Checkpointer>,
    def: &'a IndexDef,
    spec: &'a F::Spec,
    at_ts: Timestamp,
    uncached: Arc<dyn SegmentCache>,
    segs: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
}

impl<'a, F: SegmentFamily> TempSegSpill<'a, F> {
    pub(crate) fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a EngineMutex<Checkpointer>,
        def: &'a IndexDef,
        spec: &'a F::Spec,
        at_ts: Timestamp,
        cache: &Arc<dyn SegmentCache>,
    ) -> Self {
        let uncached = uncached_segment_cache(cache.memory(), cache.file_pool());
        Self {
            vfs,
            manifest,
            def,
            spec,
            at_ts,
            uncached,
            segs: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    /// Appends a newly written temporary `.seg` file and compacts the oldest `SPILL_MERGE_FANIN`
    /// temp files into one intermediate `.seg` whenever `segs.len() >= SPILL_MERGE_FANIN`.
    pub(crate) fn push(&mut self, seg_ref: IndexSegmentRef, reader: Arc<F::Reader>) -> Result<()> {
        self.segs.push((seg_ref, reader));
        if self.segs.len() >= SPILL_MERGE_FANIN {
            self.compact_tier()?;
        }
        Ok(())
    }

    /// Allocates a file ID, writes one temporary `.seg` via `write_fn`, opens an uncached reader,
    /// cleans up the file on any failure, and appends it (compacting a tier if full).
    pub(crate) fn push_written(
        &mut self,
        write_fn: impl FnOnce(&dyn Vfs, FileId) -> Result<IndexSegmentRef>,
    ) -> Result<()> {
        let fid = alloc_segment_file_id(self.manifest)?;
        let seg_ref = match write_fn(self.vfs, fid) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        let reader = match F::open_reader(super::OpenSegParams {
            vfs: self.vfs,
            def: self.def,
            spec: self.spec,
            seg_ref: &seg_ref,
            cache: Arc::clone(&self.uncached),
        }) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        self.push(seg_ref, reader)
    }

    /// Spills an in-memory `delta` into a temporary `.seg` file and appends it.
    pub(crate) fn spill_delta(&mut self, delta: &mut F::Delta) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        let def = self.def;
        let spec = self.spec;
        let at_ts = self.at_ts;
        let taken = std::mem::replace(delta, F::empty_delta(spec));
        self.push_written(|vfs, fid| {
            F::flush_delta(super::FlushSegParams {
                vfs,
                file_id: fid,
                def,
                spec,
                delta: &taken,
                as_base: false,
                prev_lower: at_ts,
                version_horizon: at_ts,
            })
        })
    }

    fn reserve_merge_guard(
        &self,
        segs: &[(IndexSegmentRef, Arc<F::Reader>)],
    ) -> Option<rizzdb_core::MemoryGuard> {
        let mem = self.uncached.memory();
        let est = segs
            .iter()
            .map(|(s, _)| s.file.len)
            .fold(0u64, u64::saturating_add)
            .saturating_mul(3);
        if est == 0 {
            return None;
        }
        mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, est)
            .or_else(|| {
                let rem = mem.remaining(rizzdb_core::MemoryClass::MaintenanceRecovery);
                (rem > 0).then(|| {
                    mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, est.min(rem))
                })?
            })
    }

    fn compact_tier(&mut self) -> Result<()> {
        let count = SPILL_MERGE_FANIN.min(self.segs.len());
        if count < 2 {
            return Ok(());
        }
        let _merge_guard = self.reserve_merge_guard(&self.segs[..count]);
        let readers: Vec<Arc<F::Reader>> = self.segs[..count]
            .iter()
            .map(|(_, r)| Arc::clone(r))
            .collect();
        let fid = alloc_segment_file_id(self.manifest)?;
        let (merged_ref, _) = match F::merge_temp_segments(super::MergeSegParams {
            vfs: self.vfs,
            file_id: fid,
            def: self.def,
            spec: self.spec,
            base: None,
            deltas: &readers,
            as_base: false,
            version_horizon: self.at_ts,
        }) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        let merged_reader = match F::open_reader(super::OpenSegParams {
            vfs: self.vfs,
            def: self.def,
            spec: self.spec,
            seg_ref: &merged_ref,
            cache: Arc::clone(&self.uncached),
        }) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        drop(readers);
        let mut drained: Vec<_> = self.segs.drain(..count).collect();
        cleanup_temp_segs::<F>(self.vfs, &mut drained);
        self.segs.insert(0, (merged_ref, merged_reader));
        Ok(())
    }

    /// Merges all spilled temporary `.seg` files into the final base `.seg` file and removes all
    /// temporary files.
    pub(crate) fn finish_base(mut self) -> Result<IndexSegmentRef> {
        let _merge_guard = self.reserve_merge_guard(&self.segs);
        let readers: Vec<Arc<F::Reader>> = self.segs.iter().map(|(_, r)| Arc::clone(r)).collect();
        let fid = alloc_segment_file_id(self.manifest)?;
        let merged = F::merge_temp_segments(super::MergeSegParams {
            vfs: self.vfs,
            file_id: fid,
            def: self.def,
            spec: self.spec,
            base: None,
            deltas: &readers,
            as_base: true,
            version_horizon: self.at_ts,
        });
        drop(readers);
        cleanup_temp_segs::<F>(self.vfs, &mut self.segs);
        match merged {
            Ok((r, _)) => Ok(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                Err(e)
            }
        }
    }
}

impl<F: SegmentFamily> Drop for TempSegSpill<'_, F> {
    fn drop(&mut self) {
        cleanup_temp_segs::<F>(self.vfs, &mut self.segs);
    }
}

/// Drops readers and deletes temporary `.seg` files from `vfs`.
pub(crate) fn cleanup_temp_segs<F: SegmentFamily>(
    vfs: &dyn Vfs,
    temp_segs: &mut Vec<(IndexSegmentRef, Arc<F::Reader>)>,
) {
    let fids: Vec<FileId> = temp_segs
        .drain(..)
        .map(|(seg, reader)| {
            drop(reader);
            seg.file.id
        })
        .collect();
    for fid in fids {
        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
    }
}

/// Collects all `(RunHandle, group_idx)` pairs from clean column runs covering `slots` at `at_ts`,
/// returning `None` when clean-run direct scanning is unavailable.
pub(crate) fn collect_clean_run_groups(
    lsm_storage: Option<&crate::table::LsmStorage>,
    at_ts: Timestamp,
    slots: &[usize],
) -> Option<Vec<(Arc<rizzdb_lsm::RunHandle>, usize)>> {
    if !slots.iter().all(|&s| u16::try_from(s).is_ok()) {
        return None;
    }
    let runs = lsm_storage?.clean_column_runs_at(at_ts, slots)?;
    let mut all_groups = Vec::new();
    for run in runs {
        for g_idx in 0..run.group_count() {
            all_groups.push((Arc::clone(&run), g_idx));
        }
    }
    Some(all_groups)
}

/// Decodes one `ValueChunk` from `run`, mapping codec errors to `Error::StorageCorrupted`.
pub(crate) fn decode_run_chunk(
    run: &rizzdb_lsm::RunHandle,
    vc: &rizzdb_lsm::encoding::ValueChunk,
) -> Result<rizzdb_core::Column> {
    vc.decode_all_column()
        .map_err(|reason| Error::StorageCorrupted {
            file: run.name().to_owned(),
            offset: 0,
            reason,
        })
}

/// Iterates clean-run groups with close checks and doc-ID extraction, stopping once `on_group`
/// returns `true` (budget reached). Returns the number of groups consumed.
pub(crate) fn for_each_clean_group(
    groups: &[(Arc<rizzdb_lsm::RunHandle>, usize)],
    closing: &(dyn Fn() -> bool + Send + Sync),
    mut on_group: impl FnMut(&rizzdb_lsm::RunHandle, usize, &[u32]) -> Result<bool>,
) -> Result<usize> {
    let mut doc_ids: Vec<u32> = Vec::new();
    let mut consumed = 0usize;
    for (idx, (run, g_idx)) in groups.iter().enumerate() {
        if closing() {
            return Err(Error::Closed);
        }
        let dir = run.groups()?;
        let g = &dir[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        let budget_hit = on_group(run, *g_idx, &doc_ids)?;
        consumed = idx + 1;
        if budget_hit {
            break;
        }
    }
    Ok(consumed)
}

/// Allocates one file ID and writes a single base `.seg` via `write_fn`, removing the file on error.
pub(crate) fn write_single_base_segment(
    ctx: &BuildContext<'_>,
    write_fn: impl FnOnce(&dyn Vfs, FileId) -> Result<IndexSegmentRef>,
) -> Result<IndexSegmentRef> {
    let fid = alloc_segment_file_id(ctx.manifest)?;
    match write_fn(ctx.vfs, fid) {
        Ok(r) => Ok(r),
        Err(e) => {
            remove_seg_file(ctx.vfs, fid);
            Err(e)
        }
    }
}

/// Streams a projected full-table scan at `at_ts` with close checks, concurrent delta spilling,
/// and fair `MaintenanceRecovery` budget tracking (`ADR-0107`, `ADR-0113`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_table_columns_bounded(
    ctx: &BuildContext<'_>,
    consumer: &rizzdb_core::ConsumerGuard,
    reader: &dyn crate::table::TableReader,
    table_def: &TableDef,
    cols: &[rizzdb_core::ColumnId],
    at_ts: Timestamp,
    batch_rows: usize,
    min_bytes: u64,
    max_cap: u64,
    mut on_batch: impl FnMut(rizzdb_core::Batch, u64, &mut rizzdb_core::MemoryGuard) -> Result<()>,
) -> Result<()> {
    let mut mem_guard = rizzdb_core::MemoryGuard::empty(
        ctx.cache.memory(),
        rizzdb_core::MemoryClass::MaintenanceRecovery,
    );
    let mut cursor = reader.scan(
        at_ts,
        crate::table::ScanRequest::columns(crate::table::RowIdRange::all(), table_def, cols, &[]),
    )?;
    loop {
        ctx.check_closing()?;
        ctx.maybe_spill_concurrent_deltas()?;
        let cur_cap = consumer.fair_budget(min_bytes).min(max_cap);
        let chunk = cursor.next_chunk(batch_rows.max(1))?;
        let batch = chunk
            .fetched
            .into_batch()
            .expect("projected scan gives batch");
        on_batch(batch, cur_cap, &mut mem_guard)?;
        if !chunk.more {
            break;
        }
    }
    mem_guard.clear();
    Ok(())
}

/// Syncs the directory and opens a freshly written base `.seg` file against `ctx.cache`,
/// removing the file on disk if either step fails (`ADR-0107`).
pub(crate) fn finish_base_segment_reader<F: SegmentFamily>(
    ctx: &BuildContext<'_>,
    def: &IndexDef,
    spec: &F::Spec,
    base_ref: IndexSegmentRef,
) -> Result<Option<Arc<F::Reader>>> {
    if let Err(e) = ctx.vfs.sync_dir() {
        remove_seg_file(ctx.vfs, base_ref.file.id);
        return Err(e);
    }
    match F::open_reader(super::OpenSegParams {
        vfs: ctx.vfs,
        def,
        spec,
        seg_ref: &base_ref,
        cache: Arc::clone(ctx.cache),
    }) {
        Ok(r) => Ok(Some(Arc::new(r))),
        Err(e) => {
            remove_seg_file(ctx.vfs, base_ref.file.id);
            Err(e)
        }
    }
}

impl<F: SegmentFamily> SegmentedIndexStore<F> {
    /// Spills any frozen concurrent `> S` deltas accumulated on an `ActiveScan` index into staged
    /// temp `.seg` files (not yet registered in manifest) so RAM stays bounded during long base
    /// scans (`ADR-0107`).
    pub(crate) fn spill_frozen_during_scan(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
    ) -> Result<()> {
        loop {
            let (delta, scan_ts) = {
                let st = engine_lock(&live.state);
                if st.dropped {
                    return Err(Error::Closed);
                }
                let BuildState::ActiveScan { scan_ts, .. } = &st.build_state else {
                    return Ok(());
                };
                let Some(oldest) = st.frozen.first().cloned() else {
                    return Ok(());
                };
                (oldest, *scan_ts)
            };
            let fid = alloc_segment_file_id(manifest)?;
            let seg_ref = match F::flush_delta(super::FlushSegParams {
                vfs,
                file_id: fid,
                def: &live.def,
                spec: &live.spec,
                delta: &delta,
                as_base: false,
                prev_lower: scan_ts,
                version_horizon: scan_ts,
            }) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(vfs, fid);
                    return Err(e);
                }
            };
            let reader = match F::open_reader(super::OpenSegParams {
                vfs,
                def: &live.def,
                spec: &live.spec,
                seg_ref: &seg_ref,
                cache: self.cache(),
            }) {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    remove_seg_file(vfs, fid);
                    return Err(e);
                }
            };
            let mut st = engine_lock(&live.state);
            if st.dropped || !st.build_state.is_active_scan() {
                drop(st);
                drop(reader);
                remove_seg_file(vfs, fid);
                return Ok(());
            }
            if !st.frozen.is_empty() && Arc::ptr_eq(&st.frozen[0], &delta) {
                st.frozen.remove(0);
            }
            if let BuildState::ActiveScan { staged_deltas, .. } = &mut st.build_state {
                staged_deltas.push((seg_ref, reader));
            }
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            self.adjust_bytes(old_bytes, new_bytes);
        }
    }

    /// Takes all `staged_deltas` accumulated during `ActiveScan` (leaving `staged_deltas` empty).
    pub(crate) fn take_staged_scan_deltas(
        &self,
        live: &LiveSegmentIndex<F>,
    ) -> Vec<(IndexSegmentRef, Arc<F::Reader>)> {
        let mut st = engine_lock(&live.state);
        if let BuildState::ActiveScan { staged_deltas, .. } = &mut st.build_state {
            std::mem::take(staged_deltas)
        } else {
            Vec::new()
        }
    }
}

impl EngineInner {
    /// Commits `CREATE INDEX` for any segmented derived-index family `F`, pins `commit_ts` and
    /// registers an `ActiveScan` handle inside `CommitSection`, then runs the unified retryable
    /// post-commit base build (`ADR-0107`).
    pub(crate) fn create_seg_index_inner<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        table: rizzdb_core::TableId,
        what: &str,
        make_def_and_spec: impl FnOnce(rizzdb_core::IndexId, &TableDef) -> (IndexDef, F::Spec),
    ) -> Result<(rizzdb_core::IndexId, Timestamp)> {
        let mut section = self.ddl_section()?;
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, spec, table_def, version) = {
            let cat = section.catalog.clone();
            let latest = cat.catalog.latest_catalog_version();
            let table_def = cat.catalog.table_def(latest, table)?.clone();
            let id = rizzdb_core::IndexId::new(u32::try_from(cat.catalog.indexes.len()).map_err(
                |_| Error::InvalidSchema {
                    message: "too many indexes".to_owned(),
                },
            )?);
            let (def, spec) = make_def_and_spec(id, &table_def);
            def.validate(&table_def)?;
            if cat
                .catalog
                .indexes
                .iter()
                .any(|e| e.def.name == def.name && !cat.catalog.index_dropped(latest, e.def.id))
            {
                return Err(Error::TableExists { name: def.name });
            }
            (def, spec, table_def, latest.next())
        };

        let create = rizzdb_log::Record::Catalog(rizzdb_log::CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: rizzdb_log::CatalogChange::CreateIndex(def.clone()),
        });
        self.ddl_append(&mut section, &create, what)?;
        section.push_history(&create);
        let _poison = self.poison_on_unwind();

        let entry_def = def.clone();
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_index(crate::catalog::IndexEntry {
                    commit_ts,
                    version,
                    def: entry_def,
                });
            },
            |section| section.publish(&create, &[]),
        );
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), commit_ts, "published under CommitSection");
        let live = store.register_building(def.clone(), spec, commit_ts);
        drop(section);
        drop(previous);

        let _ = self.finish_staged_seg_build(store, &table_def, commit_ts, &live);
        drop(pin);
        Ok((def.id, commit_ts))
    }

    /// Unified post-commit base-segment build, manifest installation, publication, and retryable
    /// error handling for any [`SegmentFamily`] (`ADR-0107`).
    ///
    /// Gates with `close.enter()`, checks closing/dropped at chunk boundaries, spills concurrent
    /// `> S` deltas during the scan, installs `base + staged_deltas` atomically in the manifest,
    /// and parks in `BuildState::PendingRetry` (releasing RAM and `SnapshotPin` during backoff)
    /// on transient errors such as `ENOSPC`.
    fn handle_seg_build_outcome<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        live: &Arc<LiveSegmentIndex<F>>,
        gate: impl Drop,
        res: Result<bool>,
        count_stat: bool,
    ) -> Result<()> {
        match res {
            Ok(true) => {
                if count_stat && F::count_build_stat() {
                    self.reps.index_stats.builds.fetch_add(1, Ordering::Relaxed);
                }
                self.add_rep(RepId::Index(live.def.id));
                self.spawn_task(RepId::Index(live.def.id));
                drop(gate);
                if store.get(live.def.id).is_none() {
                    rizzdb_log::probe::code_probe("seg_store.finish_build_dropped_race");
                    self.remove_rep(RepId::Index(live.def.id));
                }
                self.reconcile_memory_budget();
                Ok(())
            }
            Ok(false) => {
                store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
                drop(gate);
                self.reconcile_memory_budget();
                Ok(())
            }
            Err(Error::Closed) => {
                store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
                drop(gate);
                self.reconcile_memory_budget();
                Err(Error::Closed)
            }
            Err(e) => {
                let next_retry = self
                    .clock()
                    .now()
                    .saturating_add(self.config.rebuild_backoff);
                store.park_pending_retry(live, self.vfs.as_ref(), Some(next_retry));
                self.add_rep(RepId::Index(live.def.id));
                self.spawn_task(RepId::Index(live.def.id));
                self.wake_rep(RepId::Index(live.def.id), Some(next_retry));
                drop(gate);
                if store.get(live.def.id).is_none() {
                    self.remove_rep(RepId::Index(live.def.id));
                }
                self.reconcile_memory_budget();
                Err(e)
            }
        }
    }

    pub(crate) fn finish_staged_seg_build<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        table_def: &TableDef,
        commit_ts: Timestamp,
        live: &Arc<LiveSegmentIndex<F>>,
    ) -> Result<()> {
        let Ok(gate) = self.close.enter() else {
            store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
            return Ok(());
        };
        let res = self.run_staged_seg_build_inner(store, table_def, commit_ts, live);
        self.handle_seg_build_outcome(store, live, gate, res, true)
    }

    /// Runs a build for an empty newly created table (zero rows to scan), installing an empty
    /// manifest entry and publishing the index immediately (`ADR-0107`).
    pub(crate) fn finish_empty_seg_build<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        commit_ts: Timestamp,
        live: &Arc<LiveSegmentIndex<F>>,
    ) {
        let Ok(gate) = self.close.enter() else {
            store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
            return;
        };
        let res = store
            .install_created_manifest(
                live,
                None,
                Vec::new(),
                commit_ts,
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
            )
            .inspect(|&installed| {
                if installed {
                    store.finish_building(live, None, Vec::new(), commit_ts);
                }
            });
        let _ = self.handle_seg_build_outcome(store, live, gate, res, false);
    }

    /// Retries a `BuildState::PendingRetry` index from background maintenance using a fresh
    /// snapshot pinned inside a short `maintenance_section()` (`ADR-0107`).
    pub(crate) fn retry_pending_seg_build<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        live: &Arc<LiveSegmentIndex<F>>,
    ) -> Result<bool> {
        let now = self.clock().now();
        {
            let st = engine_lock(&live.state);
            if st.dropped {
                return Ok(false);
            }
            match &st.build_state {
                BuildState::PendingRetry { next_retry, .. } => {
                    if next_retry.is_some_and(|at| now < at) {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
        let Some(_io_guard) = live.try_lock_io() else {
            return Ok(false);
        };
        drop(_io_guard);

        let Some(section) = self.maintenance_section() else {
            return Ok(false);
        };
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        let at_ts = pin.ts();
        let table_def = {
            let latest = section.catalog.catalog.latest_catalog_version();
            if section.catalog.catalog.index_dropped(latest, live.def.id) {
                drop(section);
                drop(pin);
                store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
                return Ok(false);
            }
            match section.catalog.catalog.table_def(latest, live.def.table) {
                Ok(td) => td.clone(),
                Err(_) => {
                    drop(section);
                    drop(pin);
                    store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
                    return Ok(false);
                }
            }
        };
        {
            let mut st = engine_lock(&live.state);
            if st.dropped || !st.build_state.is_pending_retry() {
                drop(st);
                drop(section);
                drop(pin);
                return Ok(false);
            }
            st.base = None;
            st.deltas.clear();
            st.frozen.clear();
            st.active = F::empty_delta(&live.spec);
            st.lower = at_ts;
            st.upper = at_ts;
            st.replay_from = at_ts;
            st.build_state = BuildState::ActiveScan {
                scan_ts: at_ts,
                staged_deltas: Vec::new(),
            };
        }
        drop(section);

        let res = self.run_staged_seg_build_inner(store, &table_def, at_ts, live);
        drop(pin);
        match res {
            Ok(true) => {
                self.reconcile_memory_budget();
                Ok(true)
            }
            Ok(false) => {
                store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
                self.reconcile_memory_budget();
                Ok(false)
            }
            Err(Error::Closed) => {
                store.remove_with_vfs(live.def.id, Some(self.vfs.as_ref()));
                Ok(false)
            }
            Err(e) => {
                let next_retry = self
                    .clock()
                    .now()
                    .saturating_add(self.config.rebuild_backoff);
                store.park_pending_retry(live, self.vfs.as_ref(), Some(next_retry));
                self.reconcile_memory_budget();
                Err(e)
            }
        }
    }

    /// Core scan + staged-delta spill + manifest install + `finish_building` body shared by
    /// initial builds and `PendingRetry` retries. Returns `Ok(true)` if published, `Ok(false)`
    /// if dropped concurrently.
    fn run_staged_seg_build_inner<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        table_def: &TableDef,
        at_ts: Timestamp,
        live: &Arc<LiveSegmentIndex<F>>,
    ) -> Result<bool> {
        let cat = self.catalog_snapshot();
        let tbl = cat
            .tables
            .get(&live.def.table)
            .ok_or(Error::UnknownTable {
                table: live.def.table,
            })?
            .clone();
        let reader = tbl.reader.clone();
        let lsm = tbl.storage();
        drop(cat);

        let closed_flag = self.close.closed_flag();
        let live_for_close = Arc::clone(live);
        let check_closing: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            closed_flag.load(Ordering::Acquire) || engine_lock(&live_for_close.state).dropped
        });
        let spill_live =
            || store.spill_frozen_during_scan(live, self.vfs.as_ref(), &self.checkpoint.manifest);
        let cache = store.cache();
        let ctx = BuildContext::new(
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
            &cache,
            store.max_delta_bytes(),
            self.config.test_work_batch().max(1),
            check_closing,
            Some(&spill_live),
        );

        let base_reader = F::build_base_segment(
            &live.def,
            &live.spec,
            table_def,
            reader.as_ref(),
            lsm,
            self.tasks.executor.as_deref(),
            at_ts,
            &ctx,
        )?;
        // Spill any final frozen deltas accumulated during the tail of the scan.
        if let Err(e) = spill_live() {
            if let Some(br) = base_reader {
                let fid = br.file_id();
                drop(br);
                remove_seg_file(self.vfs.as_ref(), fid);
            }
            return Err(e);
        }

        let staged = store.take_staged_scan_deltas(live);
        let base_ref = base_reader.as_ref().map(|r| r.segment_ref());
        let staged_refs: Vec<IndexSegmentRef> = staged.iter().map(|(sr, _)| *sr).collect();
        let staged_readers: Vec<Arc<F::Reader>> =
            staged.iter().map(|(_, r)| Arc::clone(r)).collect();
        if !staged_refs.is_empty()
            && let Err(e) = self.vfs.sync_dir()
        {
            drop(staged_readers);
            let mut staged = staged;
            cleanup_temp_segs::<F>(self.vfs.as_ref(), &mut staged);
            if let Some(br) = base_reader {
                let fid = br.file_id();
                drop(br);
                remove_seg_file(self.vfs.as_ref(), fid);
            }
            return Err(e);
        }

        let replay_from = staged_refs
            .iter()
            .map(|d| d.max_ts)
            .fold(at_ts, Timestamp::max);

        match store.install_created_manifest(
            live,
            base_ref,
            staged_refs.clone(),
            at_ts,
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
            &self.lsm_env,
        ) {
            Ok(true) => {
                drop(staged);
                store.finish_building(live, base_reader, staged_readers, replay_from);
                Ok(true)
            }
            Ok(false) => {
                drop(base_reader);
                drop(staged_readers);
                let mut staged = staged;
                cleanup_temp_segs::<F>(self.vfs.as_ref(), &mut staged);
                if let Some(sr) = base_ref {
                    remove_seg_file(self.vfs.as_ref(), sr.file.id);
                }
                Ok(false)
            }
            Err(e) => {
                drop(base_reader);
                drop(staged_readers);
                let mut fids = Vec::new();
                if let Some(sr) = base_ref {
                    fids.push((sr.file.id, FileKind::IndexSegment));
                }
                for (sr, r) in staged {
                    drop(r);
                    fids.push((sr.file.id, FileKind::IndexSegment));
                }
                if !fids.is_empty() {
                    let (mut c, _rank) = lock_manifest(&self.checkpoint.manifest);
                    c.retire_queue().retire_all(fids);
                    c.cleanup();
                }
                Err(e)
            }
        }
    }
}
