//! Flush, merge, GC-horizon unblocking, checkpoint staging, and clean-close orchestration for
//! [`SegmentedIndexStore`] (`docs/internals/indexes-and-segments.md`, `ADR-0083`).

use std::sync::Arc;

use rizzdb_core::{IndexId, Result, Timestamp};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::merge::{MergePlan, plan_merge};
use rizzdb_index::segment::{SegmentDelta, SegmentReader};
use rizzdb_log::Vfs;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{
    EditOp, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry, ManifestEdit, ManifestV2,
};
use rizzdb_store::authority::{ManifestMutex, lock_manifest};
use rizzdb_store::lsm::LsmEnv;

use super::{
    LiveSegmentIndex, SegmentFamily, SegmentedIndexStore, alloc_segment_file_id, remove_seg_file,
};

/// Snapshot of one segmented index captured inside `capture_checkpoint` (`O(1)`).
pub struct CapturedSegmentIndex<F: SegmentFamily> {
    /// Live index handle.
    pub live: Arc<LiveSegmentIndex<F>>,
    /// Frozen deltas captured with `max_ts <= checkpoint_ts`.
    pub frozen_up_to: Vec<Arc<F::Delta>>,
    /// Whether the index already had a base segment at capture time.
    pub has_base: bool,
    /// Lower coverage bound observed at capture time.
    pub lower: Timestamp,
}

/// One flushed frozen delta awaiting manifest commit.
pub type FlushedFrozen<F> = (
    Arc<<F as SegmentFamily>::Delta>,
    IndexSegmentRef,
    Arc<<F as SegmentFamily>::Reader>,
);

/// Snapshot of one index's manifest segment entry used to detect concurrent maintenance between
/// per-index checkpoint staging and final manifest installation.
pub type ManifestIndexStamp = Option<(Timestamp, Option<FileId>, Vec<FileId>)>;

/// Extracts the manifest concurrency stamp for `id`.
pub fn manifest_index_stamp(manifest: &ManifestV2, id: IndexId) -> ManifestIndexStamp {
    manifest.index_segments.get(&id).map(|e| {
        (
            e.replay_from,
            e.base.map(|b| b.file.id),
            e.deltas.iter().map(|d| d.file.id).collect(),
        )
    })
}

/// Staged checkpoint flush for one segmented derived index (files written to VFS, not yet
/// installed into the manifest or memory).
#[must_use = "StagedSegmentCheckpoint must call commit_in_memory or abort_files"]
pub struct StagedSegmentCheckpoint<F: SegmentFamily> {
    /// Live index handle.
    pub live: Arc<LiveSegmentIndex<F>>,
    /// Newly written segment files and opened readers for frozen deltas.
    pub flushed_frozen: Vec<FlushedFrozen<F>>,
    /// Manifest edit operations to install for this index.
    pub ops: Vec<EditOp>,
    base_stamp: ManifestIndexStamp,
    was_dropped: bool,
    bomb: rizzdb_core::DropBomb,
}

impl<F: SegmentFamily> SegmentedIndexStore<F> {
    /// Syncs the directory, opens the newly written segment reader, and installs `edit` into the
    /// manifest. Returns `Ok(None)` if the index was dropped concurrently before installation.
    #[allow(clippy::too_many_arguments)]
    fn install_segment_edit(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        file_id: FileId,
        seg_ref: &IndexSegmentRef,
        edit: &ManifestEdit,
    ) -> Result<Option<Arc<F::Reader>>> {
        if let Err(e) = vfs.sync_dir() {
            remove_seg_file(vfs, file_id);
            return Err(e);
        }
        let reader = match F::open_reader(super::OpenSegParams {
            vfs,
            def: &live.def,
            spec: &live.spec,
            seg_ref,
            cache: self.cache(),
        }) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                remove_seg_file(vfs, file_id);
                return Err(e);
            }
        };
        let installed = {
            let mut c = lock_manifest(manifest);
            if live.state.lock().dropped {
                drop(reader);
                remove_seg_file(vfs, file_id);
                return Ok(None);
            }
            match c.install_edit(edit) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(reader)
                }
                Err(e) => {
                    drop(reader);
                    rizzdb_log::probe::code_probe(F::INSTALL_ERR_PROBE);
                    c.retire_queue().retire(file_id, FileKind::IndexSegment);
                    c.cleanup();
                    Err(e)
                }
            }
        }?;
        self.track_reader(&installed);
        Ok(Some(installed))
    }

    /// Flushes the oldest frozen delta of `live` to a `.seg` file and installs it in the manifest.
    /// Returns `Ok(true)` if a frozen delta was flushed.
    pub fn flush_oldest_frozen(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let (delta, as_base, prev_lower) = {
            let st = live.state.lock();
            if st.dropped || st.is_building() {
                return Ok(false);
            }
            let Some(oldest) = st.frozen.first().cloned() else {
                return Ok(false);
            };
            let as_base = st.base.is_none() && st.deltas.is_empty() && oldest.can_flush_as_base();
            (oldest, as_base, st.lower)
        };

        // Ensure WAL durability reaches `delta.max_ts` before registering this segment in the
        // manifest so an unsynced async commit can never become durable only in the index.
        lsm_env.make_durable(delta.max_ts())?;

        let file_id = alloc_segment_file_id(manifest)?;
        let seg_ref = match F::flush_delta(super::FlushSegParams {
            vfs,
            file_id,
            def: &live.def,
            spec: &live.spec,
            delta: &delta,
            as_base,
            prev_lower,
            version_horizon,
        }) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(vfs, file_id);
                return Err(e);
            }
        };
        let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
            index: live.def.id,
            edit: IndexSegmentsEdit::Flush {
                table: live.def.table,
                family: F::FAMILY,
                segment: seg_ref,
                replay_from: seg_ref.max_ts,
            },
        }]);
        let Some(reader) =
            self.install_segment_edit(live, vfs, manifest, file_id, &seg_ref, &edit)?
        else {
            return Ok(false);
        };
        let seg_lower = reader.lower_ts();

        let old_snap = {
            let mut st = live.state.lock();
            if st.dropped {
                return Ok(false);
            }
            if !st.frozen.is_empty() && Arc::ptr_eq(&st.frozen[0], &delta) {
                st.frozen.remove(0);
            }
            if seg_ref.is_base {
                st.base = Some(reader);
            } else {
                st.deltas.push(reader);
            }
            st.replay_from = st.replay_from.max(seg_ref.max_ts);
            st.lower = st.lower.max(seg_lower).min(st.upper);
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            self.adjust_bytes(old_bytes, new_bytes);
            live.publish_locked(&st)
        };
        drop(old_snap);
        Ok(true)
    }

    /// Runs one `ADR-0083` merge step for `live` when `plan_merge` requests a delta or base merge.
    /// Returns `Ok(true)` if a merge was installed.
    pub fn merge_if_needed(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        _lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let (plan, base_reader, delta_readers) = {
            let st = live.state.lock();
            if st.dropped || st.is_building() {
                return Ok(false);
            }
            let base_ref = st.base.as_ref().map(|b| b.segment_ref());
            let delta_refs: Vec<IndexSegmentRef> =
                st.deltas.iter().map(|d| d.segment_ref()).collect();
            let Some(plan) = plan_merge(base_ref.as_ref(), &delta_refs) else {
                return Ok(false);
            };
            (plan, st.base.clone(), st.deltas.clone())
        };

        let as_base = plan == MergePlan::BaseMerge;
        let merge_base = if as_base {
            base_reader.as_deref()
        } else {
            None
        };
        let mut removed_ids: Vec<FileId> = Vec::with_capacity(1 + delta_readers.len());
        if let Some(b) = merge_base {
            removed_ids.push(b.file_id());
        }
        for d in &delta_readers {
            removed_ids.push(d.file_id());
        }

        let file_id = alloc_segment_file_id(manifest)?;
        let (seg_ref, new_lower) = match F::merge_segments(super::MergeSegParams {
            vfs,
            file_id,
            def: &live.def,
            spec: &live.spec,
            base: merge_base,
            deltas: &delta_readers,
            as_base,
            version_horizon,
        }) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(vfs, file_id);
                return Err(e);
            }
        };
        let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
            index: live.def.id,
            edit: IndexSegmentsEdit::Merge {
                removed: removed_ids.clone(),
                added: seg_ref,
            },
        }]);
        let Some(reader) =
            self.install_segment_edit(live, vfs, manifest, file_id, &seg_ref, &edit)?
        else {
            return Ok(false);
        };
        let old_snap = {
            let mut st = live.state.lock();
            if st.dropped {
                return Ok(false);
            }
            if as_base {
                st.base = Some(reader);
                st.deltas.retain(|d| !removed_ids.contains(&d.file_id()));
            } else {
                st.deltas.retain(|d| !removed_ids.contains(&d.file_id()));
                st.deltas.push(reader);
                st.deltas.sort_by_key(|d| d.min_ts());
            }
            st.lower = st.lower.max(new_lower).min(st.upper);
            live.publish_locked(&st)
        };
        drop(base_reader);
        drop(delta_readers);
        drop(old_snap);
        lock_manifest(manifest).cleanup();
        Ok(true)
    }

    /// Raises `replay_from` to `version_horizon` (or freezes a non-empty active delta blocking GC)
    /// when a derived index lags behind `version_horizon` so LSM compaction is never pinned
    /// indefinitely (`ADR-0083`).
    fn unblock_gc_horizon(
        &self,
        live: &LiveSegmentIndex<F>,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let target = {
            let mut st = live.state.lock();
            if st.dropped || st.is_building() || st.replay_from >= version_horizon {
                None
            } else if !st.active.is_empty() {
                if st.active.max_ts() <= version_horizon {
                    let frozen = std::mem::replace(&mut st.active, F::empty_delta(&live.spec));
                    st.frozen.push(Arc::new(frozen));
                    let old = live.publish_locked(&st);
                    drop(st);
                    drop(old);
                    return Ok(true);
                }
                None
            } else if st.frozen.is_empty() {
                Some(version_horizon)
            } else {
                None
            }
        };
        let Some(target) = target else {
            return Ok(false);
        };

        lsm_env.make_durable(target)?;
        let raised = {
            let mut c = lock_manifest(manifest);
            let st = live.state.lock();
            if st.dropped
                || st.is_building()
                || !st.frozen.is_empty()
                || !st.active.is_empty()
                || st.replay_from >= target
            {
                false
            } else if let Some(entry) = c.current().index_segments.get(&live.def.id) {
                if entry.replay_from >= target {
                    drop(st);
                    let mut st = live.state.lock();
                    if !st.dropped {
                        st.replay_from = st.replay_from.max(entry.replay_from);
                    }
                    false
                } else {
                    drop(st);
                    let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
                        index: live.def.id,
                        edit: IndexSegmentsEdit::RaiseReplayFrom {
                            replay_from: target,
                        },
                    }]);
                    let outcome = c.install_edit(&edit)?;
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    true
                }
            } else {
                false
            }
        };
        if raised {
            let mut st = live.state.lock();
            if !st.dropped {
                st.replay_from = st.replay_from.max(target);
            }
        }
        Ok(raised)
    }

    /// Runs one maintenance pass for a single live index: unblocks GC horizons, flushes frozen
    /// deltas, and merges segments when `plan_merge` triggers.
    pub fn maintain_one(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let mut did_work = false;
        if self.unblock_gc_horizon(live, manifest, lsm_env, version_horizon)? {
            did_work = true;
        }
        while self.flush_oldest_frozen(live, vfs, manifest, lsm_env, version_horizon)? {
            did_work = true;
        }
        if self.merge_if_needed(live, vfs, manifest, lsm_env, version_horizon)? {
            did_work = true;
        }
        Ok(did_work)
    }

    /// Installs `EditOp::IndexSegments::Set` in the manifest for a newly created (or rebuilt)
    /// derived index, including any staged delta segments spilled during `ActiveScan` (`docs/internals/indexes-and-segments.md`).
    /// Returns `Ok(true)` if installed, `Ok(false)` if the index was already dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn install_created_manifest(
        &self,
        live: &LiveSegmentIndex<F>,
        base: Option<IndexSegmentRef>,
        staged_deltas: Vec<IndexSegmentRef>,
        at_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
    ) -> Result<bool> {
        let replay_from = staged_deltas
            .iter()
            .map(|d| d.max_ts)
            .fold(at_ts, Timestamp::max);
        lsm_env.make_durable(replay_from)?;
        let _io = live.lock_io();
        let entry = IndexSegmentsEntry {
            index: live.def.id,
            table: live.def.table,
            family: F::FAMILY,
            replay_from,
            base,
            deltas: staged_deltas.clone(),
        };
        let mut c = lock_manifest(manifest);
        if live.state.lock().dropped {
            if let Some(b) = base {
                remove_seg_file(vfs, b.file.id);
            }
            for d in staged_deltas {
                remove_seg_file(vfs, d.file.id);
            }
            return Ok(false);
        }
        let mut ops = vec![EditOp::IndexSegments {
            index: live.def.id,
            edit: IndexSegmentsEdit::Set(entry),
        }];
        let derived_key = rizzdb_log::manifest::RepKey::Index(live.def.id);
        if c.current().derived.contains_key(&derived_key) {
            ops.push(EditOp::Derived {
                key: derived_key,
                state: None,
            });
        }
        let edit = ManifestEdit::new(ops);
        let outcome = c.install_edit(&edit)?;
        self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
        c.cleanup();
        Ok(true)
    }

    /// Freezes active non-empty deltas of all live non-building indexes inside `capture_checkpoint`
    /// (`O(indexes)`, zero I/O, exact at `checkpoint_ts`).
    pub fn freeze_for_checkpoint(
        &self,
        checkpoint_ts: Timestamp,
        freeze_deltas: bool,
    ) -> Vec<CapturedSegmentIndex<F>> {
        let all = self.all_indexes();
        let mut out = Vec::with_capacity(all.len());
        let mut retired = Vec::new();
        for live in all {
            let entry = {
                let mut st = live.state.lock();
                if st.dropped || st.is_building() {
                    continue;
                }
                if freeze_deltas && !st.active.is_empty() {
                    let frozen = std::mem::replace(&mut st.active, F::empty_delta(&live.spec));
                    st.frozen.push(Arc::new(frozen));
                    if let Some(old) = live.publish_locked(&st) {
                        retired.push(old);
                    }
                }
                let frozen_up_to: Vec<Arc<F::Delta>> = st
                    .frozen
                    .iter()
                    .filter(|f| f.max_ts() <= checkpoint_ts)
                    .cloned()
                    .collect();
                CapturedSegmentIndex {
                    live: Arc::clone(&live),
                    frozen_up_to,
                    has_base: st.base.is_some(),
                    lower: st.lower,
                }
            };
            out.push(entry);
        }
        drop(retired);
        out.sort_unstable_by_key(|c| c.live.def.id);
        out
    }

    /// Clean-shutdown flush: freezes and flushes any non-empty deltas into `.seg` files and
    /// installs one manifest edit advancing `replay_from` to `close_ts`.
    pub fn flush_all_for_close(
        &self,
        close_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        version_horizon: Timestamp,
    ) -> Result<()> {
        let captured = self.freeze_for_checkpoint(close_ts, true);
        if captured.is_empty() {
            return Ok(());
        }
        let _io_guards: Vec<_> = captured.iter().map(|b| b.live.lock_io()).collect();
        let mut staged = Vec::new();
        let mut ops = Vec::new();
        let mut any_file = false;
        for b in &captured {
            if b.frozen_up_to.is_empty() {
                continue;
            }
            match b.stage_for_checkpoint(
                close_ts,
                false,
                vfs,
                manifest,
                &self.cache(),
                version_horizon,
            ) {
                Ok(s) => {
                    if !s.flushed_frozen.is_empty() {
                        any_file = true;
                    }
                    ops.extend(s.ops.iter().cloned());
                    staged.push(s);
                }
                Err(e) => {
                    for s in staged {
                        s.abort_files(vfs);
                    }
                    return Err(e);
                }
            }
        }
        if ops.is_empty() {
            return Ok(());
        }
        if any_file && let Err(e) = vfs.sync_dir() {
            for s in staged {
                s.abort_files(vfs);
            }
            return Err(e);
        }
        let mut staged = staged;
        let installed = {
            let mut c = lock_manifest(manifest);
            match c.install_edit(&ManifestEdit::new(ops)) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(())
                }
                Err(e) => {
                    let ids: Vec<_> = staged
                        .drain(..)
                        .flat_map(StagedSegmentCheckpoint::take_file_ids)
                        .collect();
                    rizzdb_log::probe::code_probe(F::INSTALL_ERR_PROBE);
                    c.retire_queue().retire_all(ids);
                    c.cleanup();
                    Err(e)
                }
            }
        };
        installed?;
        for s in staged {
            s.commit_in_memory(self, close_ts);
        }
        drop(_io_guards);
        Ok(())
    }
}

impl<F: SegmentFamily> CapturedSegmentIndex<F> {
    /// Writes any frozen deltas covering `<= checkpoint_ts` to `.seg` files and builds the
    /// manifest edit ops (`Flush`, `RaiseReplayFrom`, or `Set`), without installing yet.
    ///
    /// **Precondition:** caller MUST hold `self.live.lock_io()` until after manifest install and
    /// `commit_in_memory` complete (or re-validate via [`StagedSegmentCheckpoint::is_fresh`] under
    /// `self.live.lock_io()` before installing).
    pub fn stage_for_checkpoint(
        &self,
        checkpoint_ts: Timestamp,
        _is_help: bool,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        cache: &Arc<dyn SegmentCache>,
        version_horizon: Timestamp,
    ) -> Result<StagedSegmentCheckpoint<F>> {
        let (base_stamp, in_manifest, manifest_rf, manifest_has_base, manifest_has_deltas) = {
            let c = lock_manifest(manifest);
            let stamp = manifest_index_stamp(c.current(), self.live.def.id);
            match c.current().index_segments.get(&self.live.def.id) {
                Some(e) => (
                    stamp,
                    true,
                    e.replay_from,
                    e.base.is_some(),
                    !e.deltas.is_empty(),
                ),
                None => (stamp, false, Timestamp::ZERO, false, false),
            }
        };
        let (live_frozen, live_has_base, live_lower, dropped) = {
            let st = self.live.state.lock();
            (
                st.frozen
                    .iter()
                    .filter(|f| f.max_ts() <= checkpoint_ts)
                    .cloned()
                    .collect::<Vec<_>>(),
                st.base.is_some(),
                st.lower,
                st.dropped,
            )
        };
        if dropped {
            return Ok(StagedSegmentCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen: Vec::new(),
                ops: Vec::new(),
                base_stamp,
                was_dropped: true,
                bomb: rizzdb_core::DropBomb::disarmed("StagedSegmentCheckpoint"),
            });
        }

        let mut ops = Vec::new();
        let mut flushed_frozen = Vec::new();
        let to_flush: Vec<Arc<F::Delta>> = live_frozen
            .into_iter()
            .filter(|f| {
                let mts = f.max_ts();
                mts > manifest_rf && mts <= checkpoint_ts
            })
            .collect();

        if to_flush.is_empty() {
            if !in_manifest {
                ops.push(EditOp::IndexSegments {
                    index: self.live.def.id,
                    edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
                        index: self.live.def.id,
                        table: self.live.def.table,
                        family: F::FAMILY,
                        replay_from: checkpoint_ts,
                        base: None,
                        deltas: Vec::new(),
                    }),
                });
            } else if manifest_rf < checkpoint_ts {
                ops.push(EditOp::IndexSegments {
                    index: self.live.def.id,
                    edit: IndexSegmentsEdit::RaiseReplayFrom {
                        replay_from: checkpoint_ts,
                    },
                });
            }
            return Ok(StagedSegmentCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen,
                ops,
                base_stamp,
                was_dropped: false,
                bomb: rizzdb_core::DropBomb::disarmed("StagedSegmentCheckpoint"),
            });
        }

        let mut has_base = manifest_has_base || live_has_base || self.has_base;
        let mut has_deltas = manifest_has_deltas;
        let lower = live_lower.max(self.lower);
        let last_idx = to_flush.len() - 1;

        for (i, delta) in to_flush.into_iter().enumerate() {
            let fid = alloc_segment_file_id(manifest)?;
            let as_base = !has_base && !has_deltas && delta.can_flush_as_base();
            let seg_ref = match F::flush_delta(super::FlushSegParams {
                vfs,
                file_id: fid,
                def: &self.live.def,
                spec: &self.live.spec,
                delta: &delta,
                as_base,
                prev_lower: lower,
                version_horizon,
            }) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(vfs, fid);
                    for (_, sr, r) in flushed_frozen {
                        drop(r);
                        remove_seg_file(vfs, sr.file.id);
                    }
                    return Err(e);
                }
            };
            let reader = match F::open_reader(super::OpenSegParams {
                vfs,
                def: &self.live.def,
                spec: &self.live.spec,
                seg_ref: &seg_ref,
                cache: Arc::clone(cache),
            }) {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    remove_seg_file(vfs, fid);
                    for (_, sr, r) in flushed_frozen {
                        drop(r);
                        remove_seg_file(vfs, sr.file.id);
                    }
                    return Err(e);
                }
            };
            if seg_ref.is_base {
                has_base = true;
            } else {
                has_deltas = true;
            }
            let rf = if i == last_idx {
                checkpoint_ts.max(seg_ref.max_ts)
            } else {
                seg_ref.max_ts
            };
            ops.push(EditOp::IndexSegments {
                index: self.live.def.id,
                edit: IndexSegmentsEdit::Flush {
                    table: self.live.def.table,
                    family: F::FAMILY,
                    segment: seg_ref,
                    replay_from: rf,
                },
            });
            flushed_frozen.push((delta, seg_ref, reader));
        }

        let bomb = if flushed_frozen.is_empty() {
            rizzdb_core::DropBomb::disarmed("StagedSegmentCheckpoint")
        } else {
            rizzdb_core::DropBomb::new("StagedSegmentCheckpoint")
        };
        Ok(StagedSegmentCheckpoint {
            live: Arc::clone(&self.live),
            flushed_frozen,
            ops,
            base_stamp,
            was_dropped: false,
            bomb,
        })
    }
}

impl<F: SegmentFamily> StagedSegmentCheckpoint<F> {
    /// Returns whether the index's manifest entry and dropped flag are unchanged since staging.
    pub fn is_fresh(&self, manifest: &ManifestV2) -> bool {
        self.base_stamp == manifest_index_stamp(manifest, self.live.def.id)
            && self.was_dropped == self.live.state.lock().dropped
    }

    /// Commits staged checkpoint segment readers into memory after the manifest install succeeds.
    pub fn commit_in_memory(mut self, store: &SegmentedIndexStore<F>, checkpoint_ts: Timestamp) {
        self.bomb.disarm();
        for (_, _, reader) in &self.flushed_frozen {
            store.track_reader(reader);
        }
        let old_snap = {
            let mut st = self.live.state.lock();
            if st.dropped {
                return;
            }
            for (delta, seg_ref, reader) in self.flushed_frozen {
                let seg_lower = reader.lower_ts();
                if let Some(pos) = st.frozen.iter().position(|f| Arc::ptr_eq(f, &delta)) {
                    st.frozen.remove(pos);
                }
                if seg_ref.is_base {
                    st.base = Some(reader);
                } else {
                    st.deltas.push(reader);
                }
                st.lower = st.lower.max(seg_lower).min(st.upper);
            }
            st.replay_from = st.replay_from.max(checkpoint_ts);
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            store.adjust_bytes(old_bytes, new_bytes);
            self.live.publish_locked(&st)
        };
        drop(old_snap);
    }

    /// Cleans up newly written `.seg` files if the checkpoint manifest install failed.
    pub fn abort_files(mut self, vfs: &dyn Vfs) {
        self.bomb.disarm();
        for (_, seg_ref, reader) in self.flushed_frozen {
            drop(reader);
            let _ = vfs.remove(&file_name(seg_ref.file.id, FileKind::IndexSegment));
        }
    }

    /// Disarms the obligation guard and returns the staged `.seg` file IDs for deferred retirement.
    pub fn take_file_ids(mut self) -> Vec<(FileId, FileKind)> {
        self.bomb.disarm();
        self.flushed_frozen
            .into_iter()
            .map(|(_, seg_ref, _)| (seg_ref.file.id, FileKind::IndexSegment))
            .collect()
    }
}
