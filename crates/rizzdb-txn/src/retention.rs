//! Version GC and retention (ADR-0017): GC passes, live and
//! retained bytes, the retention metrics and their counters.

use crate::clock::MonoTime;
use crate::{
    EngineInner, GcStats, Horizons, PinAges, Revocation, Step, StorageTask, TaskName, locks,
};
use rizzdb_sync::locks::ranked;

/// Retention metrics (ADR-0017; the engine has no logger, so over-budget is a flag and a
/// counter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionStats {
    /// Both horizons now.
    pub horizons: Horizons,
    /// Oldest pin ages per kind and maintenance purpose.
    pub ages: PinAges,
    /// Retained bytes between the horizons now (all authorities).
    pub retained_bytes: u64,
    /// Live data size now (all authorities).
    pub live_bytes: u64,
    /// The budget for that live size.
    pub budget: u64,
    /// The last GC ended over budget with nothing revocable (the guarantee won).
    pub over_budget: bool,
    /// Read-only snapshots revoked.
    pub revocations: u64,
    /// GC passes that ended over budget.
    pub over_budget_passes: u64,
    /// Read-write transactions excluded for their age.
    pub expirations: u64,
    /// GC passes run, including the GC task's and `gc()` calls (ADR-0042 decision 3).
    pub gc_passes: u64,
    /// Versions those passes removed from the authorities.
    pub gc_versions_removed: u64,
}

/// Counters behind [`RetentionStats`].
#[derive(Debug, Default)]
pub(crate) struct RetentionCounters {
    over_budget: std::sync::atomic::AtomicBool,
    over_budget_passes: std::sync::atomic::AtomicU64,
    gc_passes: std::sync::atomic::AtomicU64,
    gc_versions_removed: std::sync::atomic::AtomicU64,
}

/// The GC task's due rule (ADR-0042 decision 3).
#[derive(Debug, Default)]
pub(crate) struct GcTaskState {
    /// When the last pass ended (the engine's start before the first).
    last_end: Option<MonoTime>,
    /// The commit count, pin-release count and schema version the last pass started from
    /// (at the start: the engine's).
    seen: Option<GcMark>,
}

/// What the GC task compares: `(assigned_ts, pin releases, catalog version)`.
type GcMark = (u64, u64, u64);

impl EngineInner {
    /// The GC task's mark now (three loads).
    fn gc_mark(&self) -> GcMark {
        (
            self.commit
                .assigned_ts
                .load(std::sync::atomic::Ordering::Acquire),
            self.snapshots.registry.releases(),
            self.catalog_snapshot()
                .catalog
                .latest_catalog_version()
                .get(),
        )
    }

    /// Spawns the GC task with a background executor (ADR-0042 decision 3); the
    /// engine's start is its first interval's start.
    pub(crate) fn spawn_gc_task(&self) {
        let Some(executor) = &self.tasks.executor else {
            return;
        };
        *rizzdb_sync::sync::lock(&self.tasks.gc_task) = GcTaskState {
            last_end: Some(self.clock().now()),
            seen: Some(self.gc_mark()),
        };
        let weak = self.tasks.weak.clone();
        crate::spawn_into(&self.tasks.storage_tasks, StorageTask::Gc, true, || {
            executor.spawn(
                TaskName::Gc,
                Box::new(move || {
                    weak.upgrade().map_or(Step::Done, |e| {
                        e.guarded_step(TaskName::Gc, |seen| {
                            let step = e.gc_task_step();
                            e.note_step(TaskName::Gc, step, false, seen);
                            step
                        })
                    })
                }),
            )
        });
    }

    /// One step of the GC task: a pass if `gc_interval` has passed since the last one ended
    /// and the mark changed since it started (`Progress`), else `Idle` (with a timer at the
    /// interval's end when only the interval holds it back). A GC entry point: `Done` after
    /// the close. `gc` cannot fail; a panic ends the task (the pool keeps its message).
    fn gc_task_step(&self) -> Step {
        let step = {
            let Ok(_gate) = self.close.enter() else {
                return Step::Done;
            };
            let mark = self.gc_mark();
            let due = {
                let state = rizzdb_sync::sync::lock(&self.tasks.gc_task);
                if state.seen == Some(mark) {
                    return Step::Idle;
                }
                state
                    .last_end
                    .map(|end| end.saturating_add(self.config.gc_interval))
            };
            if let Some(due) = due
                && self.clock().now() < due
            {
                self.wake_task_at(StorageTask::Gc, Some(due));
                return Step::Idle;
            }
            let stats = self.gc_inner();
            self.gc_blobs(stats.horizon);
            let end = self.clock().now();
            *rizzdb_sync::sync::lock(&self.tasks.gc_task) = GcTaskState {
                last_end: Some(end),
                seen: Some(mark),
            };
            Step::Progress
        };
        // Outside `CloseState::gate`: `reap_dropped_tables` stops reaped tables' storage tasks.
        self.reap_dropped_tables();
        step
    }

    /// Publishes the conflict horizon (commits prune the recent-change table up to it) and
    /// reclaims versions below the version horizon (ADR-0017).
    pub fn gc(&self) -> GcStats {
        let stats = self.gc_inner();
        if let Ok(_gate) = self.close.enter() {
            self.gc_blobs(stats.horizon);
        }
        // Defer dropped-table reaping (which calls `TaskHandle::stop()`) if the caller is
        // re-entering `gc()` from inside a `CloseState::gate`-held entry point; the next
        // top-level `gc()`, DDL, or maintenance tick reaps it outside the gate.
        if !self.close.is_held_here() {
            self.reap_dropped_tables();
        }
        stats
    }

    /// Reclaims `.blb` files that are no longer referenced by any live/retained table memtable,
    /// run, or version once `observed_dead_ts <= min(manifest.min_replay_from(), horizon)` and no
    /// online backup holds blob GC (`ADR-0089`). Also flushes any pending committed `.blb` entries
    /// into the manifest when needed.
    fn gc_blobs(&self, horizon: rizzdb_core::Timestamp) {
        if self.close.is_closed() || self.close.is_poisoned() || !self.blobs.has_tracked_blobs() {
            return;
        }
        // Capture `scan_ts` BEFORE scanning live blob ids so any commit publishing after `scan_ts`
        // has `created_ts > scan_ts` and is never falsely marked dead.
        let scan_ts = self.visible_ts();
        let mut live_ids = std::collections::HashSet::new();
        for table in self.tables() {
            table.gc.collect_live_blob_ids(&mut live_ids);
        }
        // Best-effort: skip if a checkpoint or compaction currently holds the manifest mutex
        // across VFS I/O (`ADR-0089`); the next `gc()` or maintenance tick will reclaim.
        let Some((mut manifest, _rank)) =
            crate::authority::try_lock_manifest(&self.checkpoint.manifest)
        else {
            return;
        };
        let current = manifest.current();
        let pending_add: Vec<rizzdb_log::manifest::BlobEntry> = self
            .blobs
            .pending_add_entries()
            .into_iter()
            .filter(|e| !current.blobs.contains_key(&e.file.id))
            .collect();
        let safe_ts = current.min_replay_from().min(horizon);
        let reclaimable =
            self.blobs
                .collect_reclaimable(&live_ids, scan_ts, safe_ts, &current.blobs);
        if pending_add.is_empty() && reclaimable.is_empty() {
            return;
        }
        let added_ids: Vec<rizzdb_log::files::FileId> =
            pending_add.iter().map(|e| e.file.id).collect();
        let mut ops = Vec::new();
        if !pending_add.is_empty() {
            ops.push(rizzdb_log::manifest::EditOp::AddBlobs { blobs: pending_add });
        }
        if !reclaimable.is_empty() {
            ops.push(rizzdb_log::manifest::EditOp::RemoveBlobs {
                ids: reclaimable.clone(),
            });
        }
        if let Ok(outcome) = manifest.install_edit(&rizzdb_log::manifest::ManifestEdit::new(ops)) {
            for &fid in &reclaimable {
                self.lsm_env
                    .files
                    .pool()
                    .forget(fid, rizzdb_log::files::FileKind::Blob);
            }
            manifest.retire_queue().retire_all(outcome.unreferenced);
            manifest.cleanup();
            self.blobs.confirm_manifested(&added_ids);
            self.blobs.confirm_removed(&reclaimable);
        }
    }

    fn gc_inner(&self) -> GcStats {
        // Serialized: concurrent callers wait.
        let _rank = ranked(locks::rank::GC);
        let _gc = self
            .snapshots
            .gc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = self.config.pin_policy;
        // 1. Compute current horizons (excluding expired read-write pins).
        let now = self.clock().now();
        let mut horizons = self.horizons(); // excludes expired read-write pins
        // 2. The budget loop (ADR-0017): revoke old read-only horizon holders while over.
        let mut over_budget = false;
        loop {
            let retained = self.retained_bytes(horizons);
            if retained <= policy.retention_budget.bytes(self.live_bytes()) {
                break;
            }
            match self.snapshots.registry.revoke_horizon_holder(
                &self.commit.visible_ts,
                now,
                policy.read_only_guarantee,
            ) {
                Revocation::Revoked { .. } => {}
                Revocation::HolderProtected => {
                    over_budget = true;
                    self.snapshots
                        .retention
                        .over_budget_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                Revocation::NothingPinned => break,
            }
            horizons = self.horizons();
        }
        self.snapshots
            .retention
            .over_budget
            .store(over_budget, std::sync::atomic::Ordering::Relaxed);
        // 3. Publish the conflict horizon; commits prune the recent-change table up to it.
        self.snapshots.conflict_horizon.fetch_max(
            horizons.conflict.get(),
            std::sync::atomic::Ordering::Release,
        );
        let horizon = horizons.version;
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        // 4. Prune at the version horizon. Cap per-table GC horizon at the earliest unflushed
        // bitmap segment `replay_from` so LSM compaction never drops pre-images needed for WAL
        // tail replay (`ADR-0083`).
        let mut wake_bitmap_flush = false;
        for table in self.tables() {
            let mut table_horizon = horizon;
            let mut needs_derived = false;
            for store in self.derived_stores() {
                let (h, nf) = store.cap_gc_horizon(table.id, table_horizon);
                table_horizon = h;
                needs_derived |= nf;
            }
            if needs_derived {
                wake_bitmap_flush = true;
            }
            loop {
                let step = table.gc.prune(table_horizon, self.work_batch());
                stats.versions_removed += step.stats.versions_removed;
                stats.rows_removed += step.stats.rows_removed;
                if !step.more {
                    break;
                }
            }
        }
        self.snapshots
            .version_horizon
            .fetch_max(horizon.get(), std::sync::atomic::Ordering::Release);
        for store in self.derived_stores() {
            store.prune_horizon(horizon);
        }
        if wake_bitmap_flush {
            self.wake_bitmap_indexes();
        }
        let retention = &self.snapshots.retention;
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        retention.gc_passes.fetch_add(1, relaxed);
        retention
            .gc_versions_removed
            .fetch_add(stats.versions_removed as u64, relaxed);
        stats
    }

    /// Retained bytes of every authority between `horizons` (ADR-0017).
    pub(crate) fn retained_bytes(&self, horizons: Horizons) -> u64 {
        self.tables()
            .iter()
            .map(|t| t.gc.retained_bytes(horizons.version, horizons.conflict))
            .fold(0u64, u64::saturating_add)
    }

    /// Live data size of every authority.
    pub(crate) fn live_bytes(&self) -> u64 {
        self.tables().iter().map(|t| t.gc.live_bytes()).sum()
    }

    /// Retention metrics now (ADR-0017).
    pub fn retention(&self) -> RetentionStats {
        let horizons = self
            .snapshots
            .registry
            .current_horizons(&self.commit.visible_ts);
        let live_bytes = self.live_bytes();
        let (expirations, revocations) = self.snapshots.registry.exclusions();
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        RetentionStats {
            horizons,
            ages: self.pin_ages(),
            retained_bytes: self.retained_bytes(horizons),
            live_bytes,
            budget: self.config.pin_policy.retention_budget.bytes(live_bytes),
            over_budget: self.snapshots.retention.over_budget.load(relaxed),
            revocations,
            over_budget_passes: self.snapshots.retention.over_budget_passes.load(relaxed),
            expirations,
            gc_passes: self.snapshots.retention.gc_passes.load(relaxed),
            gc_versions_removed: self.snapshots.retention.gc_versions_removed.load(relaxed),
        }
    }
}
