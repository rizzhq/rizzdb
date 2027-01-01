//! Engine-level post-commit build, retry, and DDL publication glue for [`SegmentedIndexStore`]
//! (`docs/internals/indexes-and-segments.md`, `ADR-0041`).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rizzdb_core::{Error, IndexDef, Result, TableDef, Timestamp};
use rizzdb_index::segment::SegmentReader;
use rizzdb_log::files::FileKind;
use rizzdb_log::manifest::IndexSegmentRef;

use crate::authority::lock_manifest;
use crate::registry::{MaintenancePurpose, PinKind, SnapshotRegistry};
use crate::{EngineInner, RepId};

use super::{
    BuildContext, BuildExecutor, BuildState, ExecutorBuildAdapter, LiveSegmentIndex, SegmentFamily,
    SegmentedIndexStore, cleanup_temp_segs, remove_seg_file,
};

impl EngineInner {
    /// Commits `CREATE INDEX` for any segmented derived-index family `F`, pins `commit_ts` and
    /// registers an `ActiveScan` handle inside `CommitSection`, then runs the unified retryable
    /// post-commit base build (`docs/internals/indexes-and-segments.md`).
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
            let next_id = cat
                .catalog
                .indexes
                .iter()
                .map(|e| e.def.id.get())
                .max()
                .map_or(Some(0), |m| m.checked_add(1))
                .ok_or_else(|| Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "too many indexes".to_owned(),
                })?;
            let id = rizzdb_core::IndexId::new(next_id);
            let (def, spec) = make_def_and_spec(id, &table_def);
            def.validate(&table_def)?;
            if cat
                .catalog
                .index_by_name(latest, table_def.name.schema(), &def.name)
                .is_some()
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
    /// error handling for any [`SegmentFamily`] (`docs/internals/indexes-and-segments.md`).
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
    /// manifest entry and publishing the index immediately (`docs/internals/indexes-and-segments.md`).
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
    /// snapshot pinned inside a short `maintenance_section()` (`docs/internals/indexes-and-segments.md`).
    pub(crate) fn retry_pending_seg_build<F: SegmentFamily>(
        &self,
        store: &SegmentedIndexStore<F>,
        live: &Arc<LiveSegmentIndex<F>>,
    ) -> Result<bool> {
        let now = self.clock().now();
        {
            let st = live.state.lock();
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
            let mut st = live.state.lock();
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
        let lsm = tbl.storage().map(|s| Arc::clone(s.authority()));
        drop(cat);

        let closed_flag = self.close.closed_flag();
        let live_for_close = Arc::clone(live);
        let check_closing: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            closed_flag.load(Ordering::Acquire) || live_for_close.state.lock().dropped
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
        let exec_adapter = self.tasks.executor.as_deref().map(ExecutorBuildAdapter);
        let exec_ref: Option<&dyn BuildExecutor> =
            exec_adapter.as_ref().map(|a| a as &dyn BuildExecutor);

        let base_reader = F::build_base_segment(
            &live.def,
            &live.spec,
            table_def,
            reader.as_ref(),
            lsm.as_deref(),
            exec_ref,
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
                    let mut c = lock_manifest(&self.checkpoint.manifest);
                    c.retire_queue().retire_all(fids);
                    c.cleanup();
                }
                Err(e)
            }
        }
    }
}
