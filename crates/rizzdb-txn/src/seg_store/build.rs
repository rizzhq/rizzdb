//! Tiered base-build spill compaction and retryable post-commit build lifecycle for
//! [`SegmentedIndexStore`] (`ADR-0107`).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rizzdb_core::{Error, IndexDef, Result, TableDef, Timestamp};
use rizzdb_index::segment::cache::SegmentCache;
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
    remove_seg_file,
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
    check_closing: &'a dyn Fn() -> bool,
    spill_live: Option<&'a dyn Fn() -> Result<()>>,
}

impl<'a> BuildContext<'a> {
    pub(crate) fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a EngineMutex<Checkpointer>,
        cache: &'a Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        work_batch: usize,
        check_closing: &'a dyn Fn() -> bool,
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

/// RAII manager for temporary `.seg` spill files during base-segment construction with tiered
/// compaction (`SPILL_MERGE_FANIN = 8`) and automatic disk cleanup on drop (`ADR-0107`).
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct TempSegSpill<'a, F: SegmentFamily> {
    vfs: &'a dyn Vfs,
    manifest: &'a EngineMutex<Checkpointer>,
    def: &'a IndexDef,
    spec: &'a F::Spec,
    at_ts: Timestamp,
    memory: Arc<rizzdb_core::MemoryManager>,
    segs: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
}

impl<'a, F: SegmentFamily> TempSegSpill<'a, F> {
    pub(crate) fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a EngineMutex<Checkpointer>,
        def: &'a IndexDef,
        spec: &'a F::Spec,
        at_ts: Timestamp,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        Self {
            vfs,
            manifest,
            def,
            spec,
            at_ts,
            memory,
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

    /// Spills an in-memory `delta` into a temporary `.seg` file and appends it.
    pub(crate) fn spill_delta(&mut self, delta: &mut F::Delta) -> Result<()> {
        if F::delta_is_empty(delta) {
            return Ok(());
        }
        let fid = alloc_segment_file_id(self.manifest)?;
        let seg_ref = match F::flush_delta(
            self.vfs, fid, self.def, self.spec, delta, false, self.at_ts, self.at_ts,
        ) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        let reader = match F::open_reader_uncached(
            self.vfs,
            self.def,
            self.spec,
            &seg_ref,
            Arc::clone(&self.memory),
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        *delta = F::empty_delta(self.spec);
        self.push(seg_ref, reader)
    }

    fn compact_tier(&mut self) -> Result<()> {
        let count = SPILL_MERGE_FANIN.min(self.segs.len());
        if count < 2 {
            return Ok(());
        }
        let readers: Vec<Arc<F::Reader>> = self.segs[..count]
            .iter()
            .map(|(_, r)| Arc::clone(r))
            .collect();
        let fid = alloc_segment_file_id(self.manifest)?;
        let (merged_ref, _) = match F::merge_segments(
            self.vfs, fid, self.def, self.spec, None, &readers, false, self.at_ts,
        ) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        let merged_reader = match F::open_reader_uncached(
            self.vfs,
            self.def,
            self.spec,
            &merged_ref,
            Arc::clone(&self.memory),
        ) {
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
        let readers: Vec<Arc<F::Reader>> = self.segs.iter().map(|(_, r)| Arc::clone(r)).collect();
        let fid = alloc_segment_file_id(self.manifest)?;
        let merged = F::merge_segments(
            self.vfs, fid, self.def, self.spec, None, &readers, true, self.at_ts,
        );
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
    match F::open_reader(ctx.vfs, def, spec, &base_ref, Arc::clone(ctx.cache)) {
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
            let seg_ref = match F::flush_delta(
                vfs, fid, &live.def, &live.spec, &delta, false, scan_ts, scan_ts,
            ) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(vfs, fid);
                    return Err(e);
                }
            };
            let reader = match F::open_reader(vfs, &live.def, &live.spec, &seg_ref, self.cache()) {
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

        let check_closing = || self.close.is_closed() || engine_lock(&live.state).dropped;
        let spill_live =
            || store.spill_frozen_during_scan(live, self.vfs.as_ref(), &self.checkpoint.manifest);
        let cache = store.cache();
        let ctx = BuildContext::new(
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
            &cache,
            store.max_delta_bytes(),
            self.config.test_work_batch().max(1),
            &check_closing,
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
                let fid = F::reader_file_id(&br);
                drop(br);
                remove_seg_file(self.vfs.as_ref(), fid);
            }
            return Err(e);
        }

        let staged = store.take_staged_scan_deltas(live);
        let base_ref = base_reader.as_ref().map(|r| F::reader_segment_ref(r));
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
                let fid = F::reader_file_id(&br);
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
