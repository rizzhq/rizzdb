//! Tiered base-build spill compaction and clean-run parallel build helpers for
//! [`SegmentedIndexStore`] (`docs/internals/indexes-and-segments.md`).

use std::sync::Arc;

use rizzdb_core::{
    Batch, Column, ColumnId, ConsumerGuard, Error, IndexDef, IndexId, MemoryClass, MemoryGuard,
    Result, TableDef, Timestamp,
};
use rizzdb_index::segment::SegmentDelta;
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_log::Vfs;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::IndexSegmentRef;
use rizzdb_lsm::RunHandle;
use rizzdb_lsm::encoding::ValueChunk;
use rizzdb_store::authority::ManifestMutex;
use rizzdb_store::lsm::{LsmAuthority, clean_group_doc_ids};
use rizzdb_store::table::{RowIdRange, ScanRequest, TableReader};
use rizzdb_sync::locks::{RankedEngineMutex, rank};

use super::{
    BuildState, LiveSegmentIndex, SegmentFamily, SegmentedIndexStore, alloc_segment_file_id,
    remove_seg_file, uncached_segment_cache,
};

/// Maximum number of intermediate temporary `.seg` files retained during a base build before
/// tiered compaction folds them into one intermediate `.seg` file (`docs/internals/indexes-and-segments.md`).
pub const SPILL_MERGE_FANIN: usize = 8;

/// Parallel execution hook supplied by the engine executor for multi-threaded base-segment builds.
pub trait BuildExecutor: Send + Sync {
    /// Number of background worker threads available alongside the calling thread (`0` = inline).
    fn concurrent_workers(&self) -> usize;

    /// Executes `tasks` across the calling thread and available workers, returning the first error
    /// if any task fails.
    fn run_build_tasks(
        &self,
        index: IndexId,
        tasks: Vec<Box<dyn FnOnce() -> Result<()> + Send>>,
    ) -> Result<()>;
}

/// Shared context passed into [`SegmentFamily::build_base_segment`].
pub struct BuildContext<'a> {
    /// Backing VFS.
    pub vfs: &'a dyn Vfs,
    /// Engine manifest mutex for allocating segment file IDs.
    pub manifest: &'a ManifestMutex,
    /// Backing segment cache and memory manager.
    pub cache: &'a Arc<dyn SegmentCache>,
    /// Per-index active delta byte threshold.
    pub max_delta_bytes: u64,
    /// Table-scan batch row count.
    pub work_batch: usize,
    check_closing: Arc<dyn Fn() -> bool + Send + Sync>,
    spill_live: Option<&'a dyn Fn() -> Result<()>>,
}

impl<'a> BuildContext<'a> {
    /// Creates a new build context.
    pub fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a ManifestMutex,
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
    pub fn closing_checker(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::clone(&self.check_closing)
    }

    /// Checks whether the engine is closing or the index was dropped at a chunk boundary.
    #[inline]
    pub fn check_closing(&self) -> Result<()> {
        if (self.check_closing)() {
            return Err(Error::Closed);
        }
        Ok(())
    }

    /// Spills any frozen concurrent `> S` deltas accumulated on the building index into staged
    /// temp `.seg` files so RAM stays bounded during long base scans (`docs/internals/indexes-and-segments.md`).
    #[inline]
    pub fn maybe_spill_concurrent_deltas(&self) -> Result<()> {
        if let Some(f) = self.spill_live {
            f()?;
        }
        Ok(())
    }

    /// Registers an active `MaintenanceRecovery` consumer and returns `(consumer_guard, cap_bytes)`
    /// bounded by `MemoryManager::fair_budget(MaintenanceRecovery, min_bytes)` (`ADR-0113`).
    pub fn maintenance_budget(&self, max_cap: u64, min_bytes: u64) -> (ConsumerGuard, u64) {
        let mem = self.cache.memory();
        let consumer = mem.register_consumer(MemoryClass::MaintenanceRecovery);
        let fair = consumer.fair_budget(min_bytes);
        let cap = max_cap.min(fair);
        (consumer, cap)
    }

    /// Computes the current wave budget from `consumer.fair_budget` (capped at `max_cap`) and
    /// acquires a best-effort [`MemoryGuard`] in `MaintenanceRecovery` so concurrent
    /// base builds and LSM flushes share the budget (`ADR-0113`).
    pub fn reserve_build_wave(
        &self,
        consumer: &ConsumerGuard,
        max_cap: u64,
        min_bytes: u64,
    ) -> (usize, Option<MemoryGuard>) {
        let mem = self.cache.memory();
        let fair = consumer.fair_budget(min_bytes);
        let desired = max_cap.min(fair);
        if desired == 0 {
            return (0, None);
        }
        if let Some(g) = mem.try_reserve(MemoryClass::MaintenanceRecovery, desired) {
            return (usize::try_from(desired).unwrap_or(usize::MAX), Some(g));
        }
        let rem = mem.remaining(MemoryClass::MaintenanceRecovery);
        let fallback = rem.min(desired);
        let floor = min_bytes.min(desired);
        if fallback >= floor
            && let Some(g) = mem.try_reserve(MemoryClass::MaintenanceRecovery, fallback)
        {
            return (usize::try_from(fallback).unwrap_or(usize::MAX), Some(g));
        }
        let g = mem.try_reserve(MemoryClass::MaintenanceRecovery, floor);
        (usize::try_from(floor).unwrap_or(usize::MAX), g)
    }
}

/// Runs budgeted, adaptive parallel waves over `(RunHandle, group_idx)` pairs for clean-run base
/// segment builds (`docs/internals/indexes-and-segments.md`, `ADR-0113`).
///
/// Each worker processes its slice up to `per_shard_budget` bytes while polling the closing/dropped
/// predicate, returning `(shard, consumed_groups, approx_bytes)`. Unconsumed tail groups are
/// re-queued into the next wave automatically so no single wave exceeds `wave_budget`.
#[allow(clippy::too_many_arguments)]
pub fn run_clean_run_waves<T, FBuild, FWave>(
    ctx: &BuildContext<'_>,
    consumer: &ConsumerGuard,
    executor: Option<&dyn BuildExecutor>,
    index_id: IndexId,
    all_groups: &[(Arc<RunHandle>, usize)],
    max_wave_cap: u64,
    min_wave_bytes: u64,
    mut build_shard: FBuild,
    mut on_wave: FWave,
) -> Result<()>
where
    T: Send + 'static,
    FBuild: FnMut(
        Vec<(Arc<RunHandle>, usize)>,
        u64,
        Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Box<dyn FnOnce() -> Result<(T, usize, u64)> + Send>,
    FWave: FnMut(Vec<T>, bool) -> Result<()>,
{
    let workers = executor.map_or(0, BuildExecutor::concurrent_workers);
    let max_workers = if workers >= 1 {
        (1 + workers).min(8)
    } else {
        1
    };
    let mut cursor_idx = 0usize;
    let mut overflow_groups: Vec<(Arc<RunHandle>, usize)> = Vec::new();
    let mut groups_per_worker: usize = 8;

    while cursor_idx < all_groups.len() || !overflow_groups.is_empty() {
        ctx.check_closing()?;
        ctx.maybe_spill_concurrent_deltas()?;
        let (wave_budget, mut wave_guard) =
            ctx.reserve_build_wave(consumer, max_wave_cap, min_wave_bytes);
        let budget_workers = (wave_budget / (min_wave_bytes as usize).max(1)).clamp(1, max_workers);
        if wave_budget <= 256 * 1024 {
            groups_per_worker = groups_per_worker.min(2);
        }

        let mut wave_input: Vec<(Arc<RunHandle>, usize)> = Vec::new();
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
        let mut raw_tasks = Vec::with_capacity(num_shards);
        let mut slices: Vec<Vec<(Arc<RunHandle>, usize)>> = Vec::with_capacity(num_shards);
        for s in 0..num_shards {
            let start = (s * wave_len) / num_shards;
            let end = ((s + 1) * wave_len) / num_shards;
            let slice = wave_input[start..end].to_vec();
            slices.push(slice.clone());
            raw_tasks.push(build_shard(slice, per_shard_budget, ctx.closing_checker()));
        }

        let results: Vec<(T, usize, u64)> = if workers == 0 || raw_tasks.len() <= 1 {
            let mut out = Vec::with_capacity(raw_tasks.len());
            for task in raw_tasks {
                out.push(task()?);
            }
            out
        } else {
            type ShardSlot<T> = Arc<RankedEngineMutex<Option<(T, usize, u64)>, { rank::LEAF }>>;
            let slots: Vec<ShardSlot<T>> = (0..raw_tasks.len())
                .map(|_| Arc::new(RankedEngineMutex::new(None)))
                .collect();
            let unit_tasks: Vec<Box<dyn FnOnce() -> Result<()> + Send>> = raw_tasks
                .into_iter()
                .zip(slots.iter())
                .map(|(task, slot)| {
                    let slot = Arc::clone(slot);
                    Box::new(move || {
                        let val = task()?;
                        *slot.lock() = Some(val);
                        Ok(())
                    }) as Box<dyn FnOnce() -> Result<()> + Send>
                })
                .collect();
            executor
                .expect("workers > 0 implies executor")
                .run_build_tasks(index_id, unit_tasks)?;
            slots
                .into_iter()
                .map(|slot| slot.lock().take().expect("build task produced result"))
                .collect()
        };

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
        // Keep `wave_guard` alive across `on_wave` serialization for the actual materialized shard
        // bytes, while releasing excess speculative headroom so metered `TempSegSpill` merges
        // inside `on_wave` retain at least half of `MaintenanceRecovery`'s share.
        if let Some(guard) = wave_guard.as_mut() {
            let max_hold = ctx.cache.memory().share(MemoryClass::MaintenanceRecovery) / 2;
            let keep = total_bytes.min(max_hold).min(guard.bytes());
            if keep < guard.bytes() {
                guard.shrink(guard.bytes() - keep);
            }
        }
        let is_final_wave = cursor_idx >= all_groups.len() && overflow_groups.is_empty();
        on_wave(shards, is_final_wave)?;
        drop(wave_guard);
    }
    Ok(())
}

/// One temporary `.seg` file tracked by generation tier (`0` = direct spill, `t + 1` = result of
/// merging `SPILL_MERGE_FANIN` tier-`t` segments) for `O(N log_F N)` base-build write amplification.
struct TieredTempSeg<F: SegmentFamily> {
    tier: u8,
    seg: IndexSegmentRef,
    reader: Arc<F::Reader>,
}

/// RAII manager for temporary `.seg` spill files during base-segment construction with
/// generation/size-tiered compaction (`SPILL_MERGE_FANIN = 8`) and automatic disk cleanup on drop
/// (`docs/internals/indexes-and-segments.md`).
pub struct TempSegSpill<'a, F: SegmentFamily> {
    vfs: &'a dyn Vfs,
    manifest: &'a ManifestMutex,
    def: &'a IndexDef,
    spec: &'a F::Spec,
    at_ts: Timestamp,
    uncached: Arc<dyn SegmentCache>,
    segs: Vec<TieredTempSeg<F>>,
}

impl<'a, F: SegmentFamily> TempSegSpill<'a, F> {
    /// Creates an empty temporary spill manager for a base-segment build at `at_ts`.
    pub fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a ManifestMutex,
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

    /// Returns `true` if no temporary `.seg` files have been spilled yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    /// Appends a newly written temporary `.seg` file at tier 0 and runs generation-tiered
    /// compaction whenever any tier accumulates `SPILL_MERGE_FANIN` segments.
    pub fn push(&mut self, seg_ref: IndexSegmentRef, reader: Arc<F::Reader>) -> Result<()> {
        self.segs.push(TieredTempSeg {
            tier: 0,
            seg: seg_ref,
            reader,
        });
        self.compact_full_tiers()
    }

    /// Allocates a file ID, writes one temporary `.seg` via `write_fn`, opens an uncached reader,
    /// cleans up the file on any failure, and appends it (compacting a tier if full).
    pub fn push_written(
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
    pub fn spill_delta(&mut self, delta: &mut F::Delta) -> Result<()> {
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

    fn reserve_merge_guard(&self, segs: &[TieredTempSeg<F>]) -> Option<MemoryGuard> {
        // Leave headroom for per-block metered decoders (`decode_dict_block`,
        // `decode_key_block_entries`) that charge `MaintenanceRecovery` directly during merges.
        const DECODER_HEADROOM: u64 = 16 * 1024;
        let mem = self.uncached.memory();
        let est = segs
            .iter()
            .map(|s| s.seg.file.len)
            .fold(0u64, u64::saturating_add)
            .saturating_mul(3);
        let avail = mem
            .remaining(MemoryClass::MaintenanceRecovery)
            .saturating_sub(DECODER_HEADROOM);
        let cap = est.min(avail / 2);
        (cap > 0)
            .then(|| mem.try_reserve(MemoryClass::MaintenanceRecovery, cap))
            .flatten()
    }

    fn cleanup_batch(&self, batch: &mut Vec<TieredTempSeg<F>>) {
        let pool = self.uncached.file_pool();
        let fids: Vec<FileId> = batch
            .drain(..)
            .map(|t| {
                drop(t.reader);
                t.seg.file.id
            })
            .collect();
        for fid in fids {
            if let Some(p) = &pool {
                p.forget(fid, FileKind::IndexSegment);
            }
            let _ = self.vfs.remove(&file_name(fid, FileKind::IndexSegment));
        }
    }

    fn merge_batch(&self, batch: &[TieredTempSeg<F>]) -> Result<(IndexSegmentRef, Arc<F::Reader>)> {
        let _merge_guard = self.reserve_merge_guard(batch);
        let readers: Vec<Arc<F::Reader>> = batch.iter().map(|s| Arc::clone(&s.reader)).collect();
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
        Ok((merged_ref, merged_reader))
    }

    /// Generation-tiered `O(N log_F N)` compaction: whenever any tier `t` accumulates
    /// `SPILL_MERGE_FANIN` temporary segments, merges **only those `SPILL_MERGE_FANIN` segments
    /// of tier `t`** into a single tier `t + 1` segment (never re-merging large higher-tier
    /// segments with small tier-0 spills).
    fn compact_full_tiers(&mut self) -> Result<()> {
        const MAX_TIER_SLOTS: usize = 32;
        loop {
            let mut counts = [0usize; MAX_TIER_SLOTS];
            for s in &self.segs {
                counts[usize::from(s.tier).min(MAX_TIER_SLOTS - 1)] += 1;
            }
            let Some(target_tier) = counts
                .iter()
                .position(|&c| c >= SPILL_MERGE_FANIN)
                .map(|t| t as u8)
            else {
                break;
            };
            let mut batch = Vec::with_capacity(SPILL_MERGE_FANIN);
            let mut remaining =
                Vec::with_capacity(self.segs.len().saturating_sub(SPILL_MERGE_FANIN));
            for s in self.segs.drain(..) {
                let slot = s.tier.min((MAX_TIER_SLOTS - 1) as u8);
                if slot == target_tier && batch.len() < SPILL_MERGE_FANIN {
                    batch.push(s);
                } else {
                    remaining.push(s);
                }
            }
            self.segs = remaining;
            match self.merge_batch(&batch) {
                Ok((merged_ref, merged_reader)) => {
                    self.cleanup_batch(&mut batch);
                    self.segs.push(TieredTempSeg {
                        tier: target_tier
                            .saturating_add(1)
                            .min((MAX_TIER_SLOTS - 1) as u8),
                        seg: merged_ref,
                        reader: merged_reader,
                    });
                }
                Err(e) => {
                    // Re-attach unremoved batch segments so `Drop` deletes every temp file.
                    self.segs.extend(batch);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Merges all spilled temporary `.seg` files into the final base `.seg` file (folding the
    /// `SPILL_MERGE_FANIN` smallest segments first whenever `segs.len() > SPILL_MERGE_FANIN`) and
    /// removes all temporary files.
    pub fn finish_base(mut self) -> Result<IndexSegmentRef> {
        while self.segs.len() > SPILL_MERGE_FANIN {
            self.segs.sort_by_key(|s| s.seg.file.len);
            let mut batch: Vec<TieredTempSeg<F>> = self.segs.drain(..SPILL_MERGE_FANIN).collect();
            let next_tier = batch
                .iter()
                .map(|s| s.tier)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            match self.merge_batch(&batch) {
                Ok((merged_ref, merged_reader)) => {
                    self.cleanup_batch(&mut batch);
                    self.segs.push(TieredTempSeg {
                        tier: next_tier,
                        seg: merged_ref,
                        reader: merged_reader,
                    });
                }
                Err(e) => {
                    self.segs.extend(batch);
                    return Err(e);
                }
            }
        }
        let _merge_guard = self.reserve_merge_guard(&self.segs);
        let readers: Vec<Arc<F::Reader>> =
            self.segs.iter().map(|s| Arc::clone(&s.reader)).collect();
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
        let mut all = std::mem::take(&mut self.segs);
        self.cleanup_batch(&mut all);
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
        let mut all = std::mem::take(&mut self.segs);
        self.cleanup_batch(&mut all);
    }
}

/// Drops readers and deletes temporary `.seg` files from `vfs`.
pub fn cleanup_temp_segs<F: SegmentFamily>(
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
pub fn collect_clean_run_groups(
    lsm_storage: Option<&LsmAuthority>,
    at_ts: Timestamp,
    slots: &[usize],
) -> Option<Vec<(Arc<RunHandle>, usize)>> {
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
pub fn decode_run_chunk(run: &RunHandle, vc: &ValueChunk) -> Result<Column> {
    vc.decode_all_column().map_err(|e| {
        e.into_error(|reason| Error::storage_corrupted(run.name().to_owned(), 0, reason))
    })
}

/// Iterates clean-run groups with close checks and doc-ID extraction, stopping once `on_group`
/// returns `true` (budget reached). Returns the number of groups consumed.
pub fn for_each_clean_group(
    groups: &[(Arc<RunHandle>, usize)],
    closing: &(dyn Fn() -> bool + Send + Sync),
    mut on_group: impl FnMut(&RunHandle, usize, &[u32]) -> Result<bool>,
) -> Result<usize> {
    let mut doc_ids: Vec<u32> = Vec::new();
    let mut consumed = 0usize;
    for (idx, (run, g_idx)) in groups.iter().enumerate() {
        if closing() {
            return Err(Error::Closed);
        }
        let dir = run.groups()?;
        let g = &dir[*g_idx];
        clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        let budget_hit = on_group(run, *g_idx, &doc_ids)?;
        consumed = idx + 1;
        if budget_hit {
            break;
        }
    }
    Ok(consumed)
}

/// Allocates one file ID and writes a single base `.seg` via `write_fn`, removing the file on error.
pub fn write_single_base_segment(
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
/// and fair `MaintenanceRecovery` budget tracking (`docs/internals/indexes-and-segments.md`, `ADR-0113`).
#[allow(clippy::too_many_arguments)]
pub fn scan_table_columns_bounded(
    ctx: &BuildContext<'_>,
    consumer: &ConsumerGuard,
    reader: &dyn TableReader,
    table_def: &TableDef,
    cols: &[ColumnId],
    at_ts: Timestamp,
    batch_rows: usize,
    min_bytes: u64,
    max_cap: u64,
    mut on_batch: impl FnMut(Batch, u64, &mut MemoryGuard) -> Result<()>,
) -> Result<()> {
    let mut mem_guard = MemoryGuard::empty(ctx.cache.memory(), MemoryClass::MaintenanceRecovery);
    let mut cursor = reader.scan(
        at_ts,
        ScanRequest::columns(RowIdRange::all(), table_def, cols, &[]),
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
/// removing the file on disk if either step fails (`docs/internals/indexes-and-segments.md`).
pub fn finish_base_segment_reader<F: SegmentFamily>(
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
    /// scans (`docs/internals/indexes-and-segments.md`).
    pub fn spill_frozen_during_scan(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
    ) -> Result<()> {
        loop {
            let (delta, scan_ts) = {
                let st = live.state.lock();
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
            let mut st = live.state.lock();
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
    pub fn take_staged_scan_deltas(
        &self,
        live: &LiveSegmentIndex<F>,
    ) -> Vec<(IndexSegmentRef, Arc<F::Reader>)> {
        let mut st = live.state.lock();
        if let BuildState::ActiveScan { staged_deltas, .. } = &mut st.build_state {
            std::mem::take(staged_deltas)
        } else {
            Vec::new()
        }
    }
}
