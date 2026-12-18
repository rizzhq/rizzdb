//! Checkpoints: the runtime checkpoint and its capture in the commit section, the component
//! writes and the install, the derived-file checks, and the test probes of the capture and the
//! chunk reads.

use rizzdb_core::{Error, Result, TableId, Timestamp};
#[cfg(feature = "testing")]
use rizzdb_log::DurableMeta;
use rizzdb_log::checkpoint::{CheckpointStats, manifest_name};
use rizzdb_log::components::write_system_file;
use rizzdb_log::files::corrupted;
use rizzdb_log::manifest::{
    DerivedState, EditOp, ManifestEdit, ManifestV2, RepKey, TableComponent,
};
use rizzdb_log::{Checkpointer, Vfs};

use crate::authority::{CheckpointTicket, ComponentEdit, ComponentFiles, lock_manifest};
use crate::{EngineInner, MaintenancePurpose, PinKind, SnapshotRegistry, anatomy, locks};
#[cfg(feature = "testing")]
use crate::{SnapshotPin, Subscription};
use rizzdb_index::persist::{CapturedRep, RepCapture};
use rizzdb_sync::locks::ranked;

/// Which checkpoint a capture belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointKind {
    /// `Engine::checkpoint`, the checkpoint task.
    Plain,
    /// `Engine::checkpoint_flushing`: every changed attached representation is written.
    Flushing,
    /// A stalled committer's help checkpoint (ADR-0014 amendment 12): no representation file
    /// is written ([`rizzdb_index::persist::decide_capture`]).
    Help,
}

impl EngineInner {
    /// Writes a checkpoint of the committed state: under the checkpoint-run mutex, the commit
    /// section is held only to capture the header, the catalog history, a maintenance pin at
    /// `C = visible_ts` and one O(1) ticket per table; then the system file and the files of
    /// every **dirty** table are written outside every engine lock (rows read from the pin in
    /// chunks of at most `work_batch` per authority hold; ids from short holds of the manifest
    /// mutex); the install, under the manifest mutex, applies each table's edit to its current
    /// entry (clean tables are carried forward: their files kept, `replay_from` raised to `C`,
    /// except LSM tables whose small active memtable the checkpoint keeps in the WAL: their
    /// entry is unchanged, so a reopen replays their memtable — at most about
    /// `1.5 × LsmConfig::checkpoint_wal_bytes` of WAL with the checkpoint task, plus a
    /// segment, the frames appended during a checkpoint and those in flight when the WAL
    /// position is read; the WAL-retention rule freezes a memtable whose first entry is
    /// `checkpoint_wal_bytes` of WAL old, ADR-0037; [`Self::checkpoint_flushing`] flushes every
    /// memtable). Every bitmap index of the catalog at `C` gets its derived entry: an attached
    /// one is written at `C` from its root, raised to `C` (its table unchanged since the entry)
    /// or kept (changed, holding back less than `max(checkpoint_wal_bytes / 2, F)` of WAL);
    /// one not attached at the capture becomes `rebuild-required` and releases the WAL it held.
    /// A no-op when the current manifest is at `C`, no table is dirty and no derived entry
    /// would change. An error leaves the engine usable and the previous manifest in force
    /// (ADR-0012); the files the attempt created are retired. A checkpoint entry point
    /// (`crate::close`): `Closed` after the close, and one in flight at the close finishes
    /// before the WAL is sealed.
    pub fn checkpoint(&self) -> Result<()> {
        self.close.check()?;
        // Reap dropped tables only at the outermost entry point (before entering `CloseState::gate`
        // and `checkpoint_run`) so `remove_storage_task -> task.stop()` can never deadlock with
        // `Engine::close()` or a storage worker waiting on `CloseState::gate` / `checkpoint_run`.
        if !self.close.is_held_here() {
            self.reap_dropped_tables();
        }
        let _gate = self.close.enter()?;
        let done = self.checkpoint_run_with(false);
        // Wake storage tasks for what the checkpoint froze or installed.
        self.wake_storage_news();
        done
    }

    /// [`Self::checkpoint`]; `flushing` forces a write of every changed attached
    /// representation ([`Self::checkpoint_flushing`]).
    fn checkpoint_run_with(&self, flushing: bool) -> Result<()> {
        let _rank = ranked(locks::rank::CHECKPOINT_RUN);
        let _run = self
            .checkpoint
            .checkpoint_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (result, recovered) = self.checkpoint_holding_run(if flushing {
            CheckpointKind::Flushing
        } else {
            CheckpointKind::Plain
        });
        drop(_run);
        drop(_rank);
        if let Some(event) = recovered {
            self.send_event(&event);
        }
        result?;
        if self.tasks.executor.is_some() {
            self.wake_bitmap_indexes();
        } else {
            let horizon = Timestamp::new(
                self.snapshots
                    .version_horizon
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            let _ = self.bitmap_segments.maintain_step(
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
                horizon,
            );
            let _ = self.json_bitmaps.maintain_step(
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
                horizon,
            );
            let _ = self.fts.maintain_step(
                self.vfs.as_ref(),
                &self.checkpoint.manifest,
                &self.lsm_env,
                horizon,
            );
        }
        self.reconcile_memory_budget();
        Ok(())
    }

    /// [`Self::checkpoint`] that first freezes the active memtable of every LSM table (one
    /// maintenance-priority commit-section step each), so the checkpoint flushes them all, and
    /// that writes every changed attached index: without concurrent commits every component's
    /// `replay_from` reaches the checkpoint (a representation not attached at the capture
    /// becomes `rebuild-required`, which holds no WAL) and a reopen right after it replays
    /// nothing from the WAL. Commits that land between a table's freeze and the checkpoint's
    /// capture go to a new active memtable, which the checkpoint may keep in the WAL like a
    /// plain one, so under concurrent commits it bounds the replay as a plain checkpoint does,
    /// from the freeze on. A plain checkpoint keeps small memtables in the WAL (a reopen then
    /// replays at most about `1.5 × LsmConfig::checkpoint_wal_bytes` of WAL for them, which the
    /// WAL-retention rule bounds by volume; ADR-0037). Afterwards every LSM tree without
    /// traffic counts as idle until its next flush, write or idle push-down from level 0, so a
    /// quiet tree's tombstone-heavy level 0 is pushed down by the next storage steps without
    /// the volume interval and the cost limit, once per call (ADR-0037 rule 4).
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine is poisoned; `Closed` after the engine's close (a checkpoint
    /// entry point); the checkpoint's errors.
    pub fn checkpoint_flushing(&self) -> Result<()> {
        self.close.check()?;
        if !self.close.is_held_here() {
            self.reap_dropped_tables();
        }
        let _gate = self.close.enter()?;
        for lsm in self.storage_tables() {
            let Some(section) = self.maintenance_section() else {
                return Err(Error::Poisoned);
            };
            // Drained: the freeze point is the section's `visible_ts`.
            lsm.freeze_at(self.drained_visible_ts(&section));
        }
        self.checkpoint_run_with(true)?;
        // ADR-0037 rule 4: an explicit flushing checkpoint marks the quiet trees idle, so the
        // next storage step may push their tombstone-heavy level 0 down (its own flushes just
        // reset the volume mark). The index build's checkpoint (`build.rs`) counts too: it is
        // rare (an install waiting for a table entry or `replay_from`), and costs at most one
        // push-down per quiet tree.
        for lsm in self.storage_tables() {
            lsm.mark_explicit_idle();
            // Wake the table's storage task for the frozen memtables and any push-down the
            // idle mark allows.
            lsm.take_news();
            self.wake_task(crate::StorageTask::Table(lsm.table()));
        }
        Ok(())
    }

    /// A stalled helper's checkpoint (ADR-0014 amendment 12): runs only if the checkpoint-run
    /// mutex is free and `still_needed` holds under it; `None` when skipped. A held mutex
    /// means a checkpoint is running (it, or the next one, names the runs; the helper waits on
    /// storage progress instead), possibly on this very thread (a checkpoint hook's commit),
    /// so the helper never waits for it.
    pub(crate) fn try_checkpoint(&self, still_needed: impl FnOnce() -> bool) -> Option<Result<()>> {
        let run = match self.checkpoint.checkpoint_run.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        // Ranked once held: a thread holding the mutex already never gets here.
        let rank = ranked(locks::rank::CHECKPOINT_RUN);
        let outcome = still_needed().then(|| self.checkpoint_holding_run(CheckpointKind::Help));
        drop(run);
        drop(rank);
        outcome.map(|(result, recovered)| {
            if let Some(event) = recovered {
                self.send_event(&event);
            }
            result
        })
    }

    /// [`Self::checkpoint`] with the checkpoint-run mutex held (asserted in debug builds:
    /// the mutex is held, by this caller since it is not reentrant). A failed run restores the
    /// WAL mark its capture moved, so the checkpoint task's volume rule stays due (the mutex
    /// keeps any other capture from moving the mark meanwhile). A successful run, of any kind,
    /// clears the checkpoint task's recorded failure and its backoff (the task may find
    /// nothing due afterwards); the returned
    /// [`Event::TaskRecovered`](crate::Event::TaskRecovered) is for the caller to send once
    /// the mutex is released.
    pub(crate) fn checkpoint_holding_run(
        &self,
        kind: CheckpointKind,
    ) -> (Result<()>, Option<crate::Event>) {
        rizzdb_sync::locks::assert_held(locks::rank::CHECKPOINT_RUN, "checkpoint_holding_run");
        let mark = self
            .checkpoint
            .checkpoint_wal_mark
            .load(std::sync::atomic::Ordering::Relaxed);
        let result = self.checkpoint_run_held(kind);
        if result.is_err() {
            self.checkpoint
                .checkpoint_wal_mark
                .store(mark, std::sync::atomic::Ordering::Relaxed);
            return (result, None);
        }
        let counters = &self.lsm_env.counters;
        counters
            .checkpoint_failures
            .store(0, std::sync::atomic::Ordering::Relaxed);
        *counters
            .checkpoint_retry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        (result, self.note_success(crate::TaskName::Checkpoint))
    }

    /// [`Self::checkpoint_holding_run`] without the WAL mark's restore.
    fn checkpoint_run_held(&self, kind: CheckpointKind) -> Result<()> {
        let capture = self.capture_checkpoint(kind)?;
        {
            let (mut manifest, _rank) = lock_manifest(&self.checkpoint.manifest);
            let current = manifest.current();
            let bitmaps_unchanged = current
                .index_segments
                .values()
                .filter(|e| e.family == rizzdb_log::manifest::IndexSegmentFamily::Bitmap)
                .count()
                == capture.bitmaps.len()
                && capture.bitmaps.iter().all(|b| {
                    current.index_segments.get(&b.live.def.id).is_some_and(|e| {
                        e.replay_from >= capture.header.visible_ts
                            && b.frozen_up_to.iter().all(|f| f.max_ts <= e.replay_from)
                    })
                });
            let json_bitmaps_unchanged = current
                .index_segments
                .values()
                .filter(|e| e.family == rizzdb_log::manifest::IndexSegmentFamily::JsonBitmap)
                .count()
                == capture.json_bitmaps.len()
                && capture.json_bitmaps.iter().all(|b| {
                    current.index_segments.get(&b.live.def.id).is_some_and(|e| {
                        e.replay_from >= capture.header.visible_ts
                            && b.frozen_up_to.iter().all(|f| f.max_ts <= e.replay_from)
                    })
                });
            let fts_unchanged = current
                .index_segments
                .values()
                .filter(|e| e.family == rizzdb_log::manifest::IndexSegmentFamily::Fulltext)
                .count()
                == capture.fts.len()
                && capture.fts.iter().all(|b| {
                    current.index_segments.get(&b.live.def.id).is_some_and(|e| {
                        e.replay_from >= capture.header.visible_ts
                            && b.frozen_up_to.iter().all(|f| f.max_ts <= e.replay_from)
                    })
                });
            if current.checkpoint_ts == capture.header.visible_ts
                && current.system.file.is_some()
                && current.tables.len() == capture.tables.len()
                && capture.tables.iter().all(|t| !t.ticket.dirty)
                && current.derived.len() == capture.reps.len()
                && capture
                    .reps
                    .iter()
                    .all(|r| derived_unchanged(r, current, capture.header.visible_ts))
                && bitmaps_unchanged
                && json_bitmaps_unchanged
                && fts_unchanged
            {
                return manifest.install_for_deferred();
            }
        }
        #[cfg(feature = "testing")]
        let hook = self
            .hooks
            .checkpoint_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        #[cfg(feature = "testing")]
        let before_read = hook.map(|hook| move || hook(self));
        #[cfg(feature = "testing")]
        let before_read: Option<&dyn Fn()> = before_read.as_ref().map(|f| f as &dyn Fn());
        #[cfg(not(feature = "testing"))]
        let before_read: Option<&dyn Fn()> = None;
        let result = write_and_install_with_bitmaps(
            &self.checkpoint.manifest,
            &self.vfs,
            &capture,
            before_read,
            Some(&self.bitmap_segments),
            Some(&self.json_bitmaps),
            Some(&self.fts),
            kind == CheckpointKind::Help,
            Timestamp::new(
                self.snapshots
                    .version_horizon
                    .load(std::sync::atomic::Ordering::Acquire),
            ),
            Vec::new(),
        );
        drop(capture); // the pin
        result
    }

    /// Checkpoint step 2 (commit section, O(tables + representations + catalog), no I/O and no
    /// row work).
    fn capture_checkpoint(&self, kind: CheckpointKind) -> Result<CheckpointCapture> {
        #[cfg(feature = "testing")]
        let probe = self.hooks.capture_probe.get(); // its mutex is never taken under the section
        let Some(mut section) = self.commit_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Checkpoint);
        if self.close.is_poisoned() || section.durable.poisoned() {
            return Err(Error::Poisoned);
        }
        #[cfg(feature = "testing")]
        if let Some(probe) = &probe {
            probe(true);
        }
        let header = section.durable.meta().clone();
        let wal_now = self
            .commit
            .wal_appended
            .load(std::sync::atomic::Ordering::Relaxed);
        self.checkpoint
            .checkpoint_wal_mark
            .store(wal_now, std::sync::atomic::Ordering::Relaxed);
        let history = section.history.clone();
        debug_assert_eq!(
            history.version_at(header.visible_ts),
            header.catalog_version,
            "the history follows the catalog"
        );
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Checkpoint),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), header.visible_ts, "published under the section");
        let store = section.catalog.clone();
        let tables = header
            .tables
            .iter()
            .filter_map(|(&id, meta)| {
                let table = store.tables.get(&id)?.clone();
                let ticket = table
                    .durable
                    .begin_checkpoint(header.visible_ts, meta.next_sequence);
                Some(CapturedTable { id, table, ticket })
            })
            .collect::<Vec<_>>();
        // Bitmap, JSON bitmap, and FTS indexes are manifest-registered segments (`ADR-0083`), frozen O(1) here.
        let _ = kind;
        let mut bitmaps = self
            .bitmap_segments
            .freeze_for_checkpoint(header.visible_ts, true);
        let mut json_bitmaps = self
            .json_bitmaps
            .freeze_for_checkpoint(header.visible_ts, true);
        let (mut fts, retired_fts) = self.fts.freeze_for_checkpoint();
        let reps = Vec::new();
        #[cfg(feature = "testing")]
        self.checkpoint.capture_steps.store(
            u64::try_from(tables.len() + bitmaps.len() + json_bitmaps.len() + fts.len())
                .unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        drop(store);
        #[cfg(feature = "testing")]
        if let Some(probe) = &probe {
            probe(false);
        }
        drop(section);
        drop(retired_fts);
        // Drop captures for indexes/tables already dropped at `header.visible_ts` (whose
        // in-memory removal runs outside `CommitSection`) so this checkpoint never stages a
        // `Flush` in the same `ManifestEdit` as `IndexSegmentsEdit::Remove`, which would orphan
        // the newly written `.seg` file (`ADR-0083`, `ADR-0036`).
        bitmaps.retain(|b| {
            !header.lifecycle.index_dropped.contains_key(&b.live.def.id)
                && !header
                    .lifecycle
                    .table_dropped
                    .contains_key(&b.live.def.table)
        });
        json_bitmaps.retain(|b| {
            !header.lifecycle.index_dropped.contains_key(&b.live.def.id)
                && !header
                    .lifecycle
                    .table_dropped
                    .contains_key(&b.live.def.table)
        });
        fts.retain(|b| {
            !header.lifecycle.index_dropped.contains_key(&b.live.def.id)
                && !header
                    .lifecycle
                    .table_dropped
                    .contains_key(&b.live.def.table)
        });
        Ok(CheckpointCapture::pinned(
            header,
            history,
            pin,
            tables,
            reps,
            bitmaps,
            json_bitmaps,
            fts,
            wal_now,
        ))
    }

    /// A representation's [`rizzdb_index::persist::RepPersist`] (the map locks are leaves; taken
    /// after the commit section).
    #[allow(dead_code)]
    fn rep_persist(
        &self,
        key: RepKey,
    ) -> Option<std::sync::Arc<rizzdb_index::persist::RepPersist>> {
        let RepKey::Index(i) = key;
        self.index_state(i).map(|s| s.rep.control().persist.clone())
    }

    /// **Test only:** the steps of the last checkpoint capture in the commit section, one per
    /// table and one per index (O(tables + representations), no row work).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn checkpoint_capture_steps(&self) -> u64 {
        self.checkpoint
            .capture_steps
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// **Test only:** sets a probe that the checkpoint capture calls with `true` right after
    /// it entered the commit section and with `false` right before it leaves it
    /// (`tests/capture_bound.rs` counts the capture's allocations with it). The probe runs
    /// under the commit section: it must not take engine locks.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_capture_probe(&self, probe: Option<CaptureProbe>) {
        self.hooks.capture_probe.set(probe);
    }

    /// What the checkpointer wrote and deleted since open (bytes per file kind, installs,
    /// `max_buffered`). Takes the manifest mutex.
    pub fn checkpoint_stats(&self) -> CheckpointStats {
        *lock_manifest(&self.checkpoint.manifest).0.stats()
    }

    /// **Test only:** the current manifest (the last one installed or chosen at recovery).
    /// Takes the manifest mutex.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn current_manifest(&self) -> ManifestV2 {
        lock_manifest(&self.checkpoint.manifest).0.current().clone()
    }

    /// **Test only:** closes the manifest's edit log, so the next install rolls to a new
    /// manifest file (used by fault tests of the roll path).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn close_manifest_log(&self) {
        lock_manifest(&self.checkpoint.manifest).0.close_log();
    }

    /// Under the commit section (O(catalog), no rows): the durable meta state as a checkpoint
    /// header, a maintenance pin at its `visible_ts`, and with `subscribe` a commit-stream
    /// subscription of unbounded capacity whose first record is `visible_ts + 1`.
    #[cfg(feature = "testing")]
    pub(crate) fn capture_header(
        &self,
        purpose: MaintenancePurpose,
        subscribe: bool,
    ) -> Result<(
        DurableMeta,
        SnapshotPin,
        Option<std::sync::Arc<Subscription>>,
    )> {
        let Some(mut section) = self.commit_section() else {
            return Err(Error::Poisoned);
        };
        if self.close.is_poisoned() || section.durable.poisoned() {
            return Err(Error::Poisoned);
        }
        let header = section.durable.meta().clone();
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(purpose),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), header.visible_ts, "published under the section");
        let subscription = subscribe.then(|| {
            let sub = std::sync::Arc::new(Subscription::with_locks(usize::MAX, self.locks.clone()));
            section.subscriptions.push(sub.clone());
            sub
        });
        Ok((header, pin, subscription))
    }

    /// **Test only:** sets a hook that runs before every checkpoint chunk read, with the
    /// checkpoint mutex held and no other engine lock (checkpoint interleaving tests: the hook
    /// may commit).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_checkpoint_hook(&self, hook: Option<CheckpointHook>) {
        *self
            .hooks
            .checkpoint_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }
}

#[cfg(feature = "testing")]
impl EngineInner {
    /// **Test only:** sets a probe that the checkpoint task's step runs after its due and
    /// backoff checks, before it takes the checkpoint-run mutex, with no engine lock held (the
    /// probe may checkpoint and commit).
    #[doc(hidden)]
    pub fn set_checkpoint_step_probe(&self, probe: Option<CheckpointHook>) {
        *self
            .hooks
            .checkpoint_step_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }

    /// Runs the checkpoint step's probe, if set, without holding its mutex.
    pub(crate) fn run_checkpoint_step_probe(&self) {
        let probe = self
            .hooks
            .checkpoint_step_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(probe) = probe {
            probe(self);
        }
    }
}

/// A test probe of the checkpoint capture (`EngineInner::set_capture_probe`, with `testing`).
#[cfg(feature = "testing")]
pub type CaptureProbe = std::sync::Arc<dyn Fn(bool) + Send + Sync>;

/// The capture probe's cell: a leaf mutex read once per capture, before the commit section.
#[cfg(feature = "testing")]
#[derive(Default)]
pub(crate) struct CaptureProbeCell(std::sync::Mutex<Option<CaptureProbe>>);

#[cfg(feature = "testing")]
impl CaptureProbeCell {
    fn get(&self) -> Option<CaptureProbe> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set(&self, probe: Option<CaptureProbe>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }
}

/// A test hook run before every checkpoint chunk read (`EngineInner::set_checkpoint_hook`,
/// with `testing`).
#[cfg(feature = "testing")]
pub type CheckpointHook = std::sync::Arc<dyn Fn(&EngineInner) + Send + Sync>;

/// Checkpoint steps 4–6 (the runtime checkpoint and recovery's re-persist): write the system
/// file, the dirty tables' files and the files of the representations decided `Write`, sync
/// the directory, install the next manifest (derived entries by the decisions), then
/// (manifest mutex still held) `installed` for every table, each representation's
/// `RepPersist` set to describe its installed entry, retire the replaced files and clean up.
/// On an error the files this attempt created are retired, the previous manifest stays in
/// force and no `RepPersist` changes.
#[allow(dead_code)]
pub(crate) fn write_and_install(
    manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    before_read: Option<&dyn Fn()>,
) -> Result<()> {
    write_and_install_with_bitmaps(
        manifest,
        vfs,
        capture,
        before_read,
        None,
        None,
        None,
        false,
        Timestamp::ZERO,
        Vec::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_and_install_with_bitmaps(
    manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    before_read: Option<&dyn Fn()>,
    bitmap_store: Option<&crate::bitmap_segments::BitmapSegmentStore>,
    jbm_store: Option<&crate::json_bitmap::JsonBitmapStore>,
    fts_store: Option<&crate::fts::FtsStore>,
    is_help: bool,
    version_horizon: Timestamp,
    extra_ops: Vec<EditOp>,
) -> Result<()> {
    let queue = lock_manifest(manifest).0.retire_queue();
    let mut attempt = Attempt {
        queue,
        files: ComponentFiles::new(manifest, vfs.as_ref(), before_read),
        installed: false,
    };
    install_capture(
        manifest,
        vfs,
        capture,
        &mut attempt.files,
        &mut attempt.installed,
        bitmap_store,
        jbm_store,
        fts_store,
        is_help,
        version_horizon,
        extra_ops,
    )
}

/// The files of one checkpoint attempt, retired when it ends without an installed manifest
/// (an error or a panic mid-write), so they do not stay on disk as orphans until the next
/// recovery's scan.
struct Attempt<'a> {
    queue: rizzdb_log::checkpoint::RetireQueue,
    files: ComponentFiles<'a>,
    /// Set right after `Checkpointer::install` succeeded: the files are referenced.
    installed: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.installed {
            self.queue.retire_all(self.files.created().iter().copied());
        }
    }
}

/// [`write_and_install`] without the retirement on error; sets `installed` once the manifest
/// is installed.
#[allow(clippy::too_many_arguments)]
fn install_capture(
    manifest_mutex: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    files: &mut ComponentFiles<'_>,
    installed: &mut bool,
    bitmap_store: Option<&crate::bitmap_segments::BitmapSegmentStore>,
    jbm_store: Option<&crate::json_bitmap::JsonBitmapStore>,
    fts_store: Option<&crate::fts::FtsStore>,
    is_help: bool,
    version_horizon: Timestamp,
    extra_ops: Vec<EditOp>,
) -> Result<()> {
    let c = capture.header.visible_ts;
    let pin_ts = capture.pin_ts();
    debug_assert_eq!(pin_ts, c, "the pin is at the checkpoint timestamp");
    let id = files.allocate(rizzdb_log::files::FileKind::System)?;
    let system = write_system_file(
        files.vfs(),
        id,
        c,
        capture.header.next_txn_id,
        &capture.history,
    )?;
    let mut edits = std::collections::BTreeMap::new();
    for t in capture.tables.iter().filter(|t| t.ticket.dirty) {
        edits.insert(
            t.id,
            t.table.durable.write_checkpoint(&t.ticket, pin_ts, files)?,
        );
    }
    let mut written = std::collections::BTreeMap::new();
    for r in &capture.reps {
        if let RepCapture::Write(root) = &r.decision {
            let id = files.allocate(r.key.file_kind())?;
            files.before_read();
            let (file, buffered) = rizzdb_index::persist::write_rep_file(
                files.vfs(),
                id,
                r.key,
                &capture.header,
                root,
            )?;
            files.note_buffered(buffered);
            written.insert(r.key, file);
        }
    }

    struct StagedSegmentsGuard {
        queue: rizzdb_log::checkpoint::RetireQueue,
        bitmaps: Vec<crate::bitmap_segments::StagedBitmapCheckpoint>,
        json_bitmaps: Vec<crate::json_bitmap::StagedJsonBitmapCheckpoint>,
        fts: Vec<crate::fts::StagedFtsCheckpoint>,
        committed: bool,
    }
    impl Drop for StagedSegmentsGuard {
        fn drop(&mut self) {
            if !self.committed {
                let mut ids: Vec<_> = self
                    .bitmaps
                    .iter()
                    .flat_map(|s| {
                        s.flushed_frozen
                            .iter()
                            .map(|(_, r, _)| (r.file.id, rizzdb_log::files::FileKind::IndexSegment))
                    })
                    .collect();
                ids.extend(self.json_bitmaps.iter().flat_map(|s| {
                    s.flushed_frozen
                        .iter()
                        .map(|(_, r, _)| (r.file.id, rizzdb_log::files::FileKind::IndexSegment))
                }));
                ids.extend(self.fts.iter().flat_map(|s| {
                    s.flushed_frozen
                        .iter()
                        .map(|(_, r, _)| (r.file.id, rizzdb_log::files::FileKind::IndexSegment))
                }));
                self.bitmaps.clear();
                self.json_bitmaps.clear();
                self.fts.clear();
                self.queue.retire_all(ids);
            }
        }
    }

    // Stage segmented bitmap, JSON bitmap, and FTS deltas (`ADR-0083`) before syncing the directory.
    let mut staged_guard = StagedSegmentsGuard {
        queue: lock_manifest(manifest_mutex).0.retire_queue(),
        bitmaps: Vec::new(),
        json_bitmaps: Vec::new(),
        fts: Vec::new(),
        committed: false,
    };
    // Acquire per-index `io_lock`s in ascending `IndexId` order across staging, manifest install,
    // and in-memory commit so background `flush_oldest_frozen` / `merge_if_needed` / `CREATE INDEX`
    // cannot interleave with this checkpoint's manifest edits (lock order: `io_lock` -> `manifest`
    // -> `state`; `CommitSection` is already released).
    let _bitmap_io_guards: Vec<_> = if bitmap_store.is_some() {
        capture.bitmaps.iter().map(|b| b.live.lock_io()).collect()
    } else {
        Vec::new()
    };
    let _jbm_io_guards: Vec<_> = if jbm_store.is_some() {
        capture
            .json_bitmaps
            .iter()
            .map(|b| b.live.lock_io())
            .collect()
    } else {
        Vec::new()
    };
    let _fts_io_guards: Vec<_> = if fts_store.is_some() {
        capture.fts.iter().map(|b| b.live.lock_io()).collect()
    } else {
        Vec::new()
    };

    if let Some(store) = bitmap_store {
        let cache = store.cache();
        for b in &capture.bitmaps {
            files.before_read();
            let s = b.stage_for_checkpoint(
                c,
                is_help,
                vfs.as_ref(),
                manifest_mutex,
                &cache,
                version_horizon,
            )?;
            for (_, seg_ref, _) in &s.flushed_frozen {
                files.note_buffered(usize::try_from(seg_ref.file.len).unwrap_or(usize::MAX));
            }
            staged_guard.bitmaps.push(s);
        }
    }
    if let Some(store) = jbm_store {
        let cache = store.cache();
        for b in &capture.json_bitmaps {
            files.before_read();
            let s =
                b.stage_for_checkpoint(c, vfs.as_ref(), manifest_mutex, &cache, version_horizon)?;
            for (_, seg_ref, _) in &s.flushed_frozen {
                files.note_buffered(usize::try_from(seg_ref.file.len).unwrap_or(usize::MAX));
            }
            staged_guard.json_bitmaps.push(s);
        }
    }
    if let Some(store) = fts_store {
        let cache = store.cache();
        for b in &capture.fts {
            files.before_read();
            let s =
                b.stage_for_checkpoint(c, vfs.as_ref(), manifest_mutex, &cache, version_horizon)?;
            for (_, seg_ref, _) in &s.flushed_frozen {
                files.note_buffered(usize::try_from(seg_ref.file.len).unwrap_or(usize::MAX));
            }
            staged_guard.fts.push(s);
        }
    }

    vfs.sync_dir()?;

    let (mut manifest, _rank) = lock_manifest(manifest_mutex);
    manifest.note_buffered(files.max_buffered());
    let created: std::collections::BTreeSet<_> =
        files.created().iter().map(|(id, _)| *id).collect();
    let edit_res: Result<(ManifestEdit, usize)> = (|| {
        let previous = manifest.current();
        let name = manifest_name(previous.n);
        let mut ops = vec![EditOp::Checkpoint {
            checkpoint_ts: c,
            system,
        }];
        let mut fallbacks = 0;
        for r in &capture.reps {
            let state = match derived_entry(r, c, previous, &written) {
                Ok(state) => state,
                Err(reason) => {
                    fallbacks += 1;
                    debug_assert!(false, "{:?}: {reason}", r.key);
                    DerivedState::RebuildRequired
                }
            };
            check_derived_file(&name, r.key, state, previous, &created)?;
            if previous.derived.get(&r.key) != Some(&state) {
                ops.push(EditOp::Derived {
                    key: r.key,
                    state: Some(state),
                });
            }
        }
        for key in previous.derived.keys() {
            if !capture.reps.iter().any(|r| r.key == *key) {
                ops.push(EditOp::Derived {
                    key: *key,
                    state: None,
                });
            }
        }
        for s in &staged_guard.bitmaps {
            ops.extend(s.ops.iter().cloned());
        }
        for s in &staged_guard.json_bitmaps {
            ops.extend(s.ops.iter().cloned());
        }
        for s in &staged_guard.fts {
            ops.extend(s.ops.iter().cloned());
        }
        ops.extend(extra_ops);
        // Any bitmap index still in initial `building` state at `c` has neither a staged nor an
        // existing `index_segments` entry yet; record `RebuildRequired` in `derived` so a crash
        // before `install_created_manifest` passes manifest validation and rebuilds cleanly.
        let mut covered_seg_ids: std::collections::BTreeSet<rizzdb_core::IndexId> =
            previous.index_segments.keys().copied().collect();
        for op in &ops {
            if let EditOp::IndexSegments { index, edit } = op {
                match edit {
                    rizzdb_log::manifest::IndexSegmentsEdit::Remove => {
                        covered_seg_ids.remove(index);
                    }
                    _ => {
                        covered_seg_ids.insert(*index);
                    }
                }
            }
        }
        for (&idx_id, _) in capture.header.bitmap_indexes() {
            if !covered_seg_ids.contains(&idx_id) {
                let key = RepKey::Index(idx_id);
                if previous.derived.get(&key) != Some(&DerivedState::RebuildRequired) {
                    ops.push(EditOp::Derived {
                        key,
                        state: Some(DerivedState::RebuildRequired),
                    });
                }
            }
        }
        // Remove manifest `index_segments` entries ONLY for derived indexes actually dropped (or
        // whose table was dropped) at or before `c`. Indexes created at `ts > c` may already have
        // installed their `index_segments` entry before this checkpoint locked `manifest` and must
        // never be removed!
        for (&idx_id, entry) in &previous.index_segments {
            if matches!(
                entry.family,
                rizzdb_log::manifest::IndexSegmentFamily::Bitmap
                    | rizzdb_log::manifest::IndexSegmentFamily::JsonBitmap
                    | rizzdb_log::manifest::IndexSegmentFamily::Fulltext
            ) && (capture.header.lifecycle.index_dropped.contains_key(&idx_id)
                || capture
                    .header
                    .lifecycle
                    .table_dropped
                    .contains_key(&entry.table))
            {
                ops.push(EditOp::IndexSegments {
                    index: idx_id,
                    edit: rizzdb_log::manifest::IndexSegmentsEdit::Remove,
                });
            }
        }
        for t in &capture.tables {
            let edit = edits.remove(&t.id).unwrap_or(if t.ticket.keeps_wal {
                ComponentEdit::RaiseReplayFrom {
                    ts: Timestamp::ZERO,
                    next_sequence: 0,
                }
            } else {
                ComponentEdit::RaiseReplayFrom {
                    ts: c,
                    next_sequence: t.ticket.next_sequence,
                }
            });
            let entry = edit
                .apply(t.id, previous.tables.get(&t.id))
                .map_err(|reason| corrupted(&name, format!("table {}: {reason}", t.id)))?;
            check_full_state_file(&name, t.id, &entry, previous, &created)?;
            if previous.tables.get(&t.id) != Some(&entry) {
                ops.push(EditOp::Table { table: t.id, edit });
            }
        }
        for table in previous.tables.keys() {
            if !capture.tables.iter().any(|t| t.id == *table) {
                ops.push(EditOp::RemoveTable { table: *table });
            }
        }
        Ok((ManifestEdit::new(ops), fallbacks))
    })();
    let (edit, fallbacks) = edit_res?;
    for _ in 0..fallbacks {
        manifest.note_derived_mismatch();
    }
    let outcome = manifest.install_edit(&edit)?;
    *installed = true;
    staged_guard.committed = true;
    for t in &capture.tables {
        t.table.durable.installed(&manifest.current().tables[&t.id]);
        t.table.durable.checkpoint_installed(c);
    }
    let wal_now = capture.wal_now;
    for r in &capture.reps {
        let Some(handle) = &r.persist else {
            continue;
        };
        let installed = manifest.current().derived.get(&r.key).copied();
        match (&r.decision, installed) {
            (RepCapture::Write(_), Some(DerivedState::Persisted(e))) => {
                handle.set(rizzdb_index::persist::PersistState {
                    replay_from: c,
                    file_bytes: e.file.len,
                    replay_wal: wal_now,
                    epoch: r.epoch,
                });
            }
            (RepCapture::Raise, Some(DerivedState::Persisted(_))) => {
                handle.set(rizzdb_index::persist::PersistState {
                    replay_from: c,
                    replay_wal: wal_now,
                    epoch: r.epoch,
                    ..r.persisted
                });
            }
            (RepCapture::Keep, Some(DerivedState::Persisted(_))) => {}
            _ => handle.clear(),
        }
    }
    let queue = manifest.retire_queue();
    let mut rem = outcome.unreferenced;
    if let Some(store) = bitmap_store {
        rem = store.defer_retire_owned(&queue, rem);
    }
    if let Some(store) = jbm_store {
        rem = store.defer_retire_owned(&queue, rem);
    }
    if let Some(store) = fts_store {
        rem = store.defer_retire_owned(&queue, rem);
    }
    if !rem.is_empty() {
        queue.retire_all(rem);
    }
    manifest.cleanup();
    drop(manifest);
    drop(_rank);
    let had_staged_segments = !staged_guard.bitmaps.is_empty()
        || !staged_guard.json_bitmaps.is_empty()
        || !staged_guard.fts.is_empty();
    if let Some(store) = bitmap_store {
        for s in staged_guard.bitmaps.drain(..) {
            s.commit_in_memory(store, c);
        }
    }
    if let Some(store) = jbm_store {
        for s in staged_guard.json_bitmaps.drain(..) {
            s.commit_in_memory(store, c);
        }
    }
    if let Some(store) = fts_store {
        for s in staged_guard.fts.drain(..) {
            s.commit_in_memory(store, c);
        }
    }
    drop(_fts_io_guards);
    drop(_jbm_io_guards);
    drop(_bitmap_io_guards);
    if had_staged_segments {
        lock_manifest(manifest_mutex).0.cleanup();
    }
    Ok(())
}

/// The derived entry a decision installs, relative to the current manifest's entry: `Write` at
/// `c` with the file this checkpoint wrote; `Raise` to `c` with the current entry's file;
/// `Keep` the current entry; `RebuildRequired` kind 4. `Raise` and `Keep` need the current
/// entry to be the persisted one the capture read; an `Err` (that mismatch, or a `Write`
/// without its file) is an engine bug, which the install turns into kind 4.
pub(crate) fn derived_entry(
    r: &CapturedRep,
    c: Timestamp,
    current: &ManifestV2,
    written: &std::collections::BTreeMap<RepKey, rizzdb_log::files::FileRef>,
) -> std::result::Result<DerivedState, String> {
    let entry = || match current.derived.get(&r.key) {
        Some(DerivedState::Persisted(e)) if e.replay_from == r.persisted.replay_from => Ok(*e),
        other => Err(format!(
            "the capture read an entry at {} but the current manifest has {other:?}",
            r.persisted.replay_from
        )),
    };
    Ok(match &r.decision {
        RepCapture::Write(_) => DerivedState::Persisted(rizzdb_log::manifest::DerivedEntry {
            replay_from: c,
            file: *written.get(&r.key).ok_or("written file missing")?,
        }),
        RepCapture::Raise => DerivedState::Persisted(rizzdb_log::manifest::DerivedEntry {
            replay_from: c,
            ..entry()?
        }),
        RepCapture::Keep => DerivedState::Persisted(entry()?),
        RepCapture::RebuildRequired => DerivedState::RebuildRequired,
    })
}

/// The no-op rule's per-representation part: `Raise` or `Keep` leaving the entry unchanged, or
/// `RebuildRequired` with a kind 4 entry already.
fn derived_unchanged(r: &CapturedRep, current: &ManifestV2, c: Timestamp) -> bool {
    match (&r.decision, current.derived.get(&r.key)) {
        (RepCapture::Keep, Some(DerivedState::Persisted(_))) => true,
        (RepCapture::Raise, Some(DerivedState::Persisted(e))) => e.replay_from == c,
        (RepCapture::RebuildRequired, Some(DerivedState::RebuildRequired)) => true,
        _ => false,
    }
}

/// The install assertion for derived entries (release builds too): a kind 5 entry names a file
/// of its kind that the current manifest references or that this checkpoint attempt created
/// (per attempt, not per checkpointer).
pub(crate) fn check_derived_file(
    manifest: &str,
    key: RepKey,
    state: DerivedState,
    current: &ManifestV2,
    created: &std::collections::BTreeSet<rizzdb_log::files::FileId>,
) -> Result<()> {
    let DerivedState::Persisted(e) = state else {
        return Ok(());
    };
    let kind = key.file_kind();
    // O(1), the representation's own current entry (a file is referenced once, so no other
    // entry can name it).
    let same = current
        .derived
        .get(&key)
        .and_then(DerivedState::persisted)
        .is_some_and(|c| c.file == e.file);
    if created.contains(&e.file.id) || same {
        Ok(())
    } else {
        Err(corrupted(
            manifest,
            format!(
                "{key:?}: file {} neither in the current manifest as {} nor written by this \
                 checkpoint",
                e.file.id.0,
                kind.ext()
            ),
        ))
    }
}

pub(crate) use capture::CheckpointCapture;

/// The checkpoint capture in its own module so its `pin` is private: only the two
/// constructors set it, and only [`CheckpointCapture::for_recovery`] leaves it empty.
mod capture {
    use rizzdb_core::Timestamp;
    use rizzdb_log::{CatalogHistory, DurableMeta};

    use crate::CapturedTable;
    use crate::registry::SnapshotPin;
    use rizzdb_index::persist::CapturedRep;

    /// What a checkpoint captured in the commit section (or, for recovery's re-persist, from the
    /// recovered state).
    pub(crate) struct CheckpointCapture {
        pub header: DurableMeta,
        pub history: std::sync::Arc<CatalogHistory>,
        /// The maintenance pin at `header.visible_ts`, dropped with the capture after the install;
        /// `None` only for recovery's re-persist (nothing commits or collects garbage before the
        /// engine starts). Private: set by the constructors only.
        pin: Option<SnapshotPin>,
        /// Every table of `header` with its storage and ticket.
        pub tables: Vec<CapturedTable>,
        /// Every bitmap index of `header` with its decision.
        pub reps: Vec<CapturedRep>,
        /// Every segmented bitmap index captured at `header.visible_ts` (`ADR-0083`).
        pub bitmaps: Vec<crate::bitmap_segments::CapturedBitmapIndex>,
        /// Every segmented JSON bitmap index captured at `header.visible_ts` (`ADR-0083`).
        pub json_bitmaps: Vec<crate::json_bitmap::CapturedJsonBitmapIndex>,
        /// Every segmented FTS index captured at `header.visible_ts` (`ADR-0083`).
        pub fts: Vec<crate::fts::CapturedFtsIndex>,
        /// The WAL appended-bytes counter at the capture (`RepPersist::replay_wal`).
        pub wal_now: u64,
    }

    impl CheckpointCapture {
        /// A runtime checkpoint's capture, pinned at `header.visible_ts`.
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn pinned(
            header: DurableMeta,
            history: std::sync::Arc<CatalogHistory>,
            pin: SnapshotPin,
            tables: Vec<CapturedTable>,
            reps: Vec<CapturedRep>,
            bitmaps: Vec<crate::bitmap_segments::CapturedBitmapIndex>,
            json_bitmaps: Vec<crate::json_bitmap::CapturedJsonBitmapIndex>,
            fts: Vec<crate::fts::CapturedFtsIndex>,
            wal_now: u64,
        ) -> Self {
            debug_assert_eq!(pin.ts(), header.visible_ts, "pinned at the checkpoint");
            Self {
                header,
                history,
                pin: Some(pin),
                tables,
                reps,
                bitmaps,
                json_bitmaps,
                fts,
                wal_now,
            }
        }

        /// The timestamp rows are read at: the pin's, or `C` for recovery's pinless capture.
        pub(crate) fn pin_ts(&self) -> Timestamp {
            self.pin
                .as_ref()
                .map_or(self.header.visible_ts, SnapshotPin::ts)
        }

        /// The capture of recovery's re-persist: no maintenance pin, which is sound only
        /// because the engine has not started yet (no commit, GC pass or maintenance task can
        /// run against the authorities). Runtime checkpoints capture through
        /// `EngineInner::checkpoint`, which always pins.
        pub(crate) fn for_recovery(
            header: DurableMeta,
            history: std::sync::Arc<CatalogHistory>,
            tables: Vec<CapturedTable>,
            reps: Vec<CapturedRep>,
        ) -> Self {
            Self {
                header,
                history,
                pin: None,
                tables,
                reps,
                bitmaps: Vec::new(),
                json_bitmaps: Vec::new(),
                fts: Vec::new(),
                wal_now: 0,
            }
        }
    }
}

pub(crate) struct CapturedTable {
    pub id: TableId,
    pub table: std::sync::Arc<crate::Table>,
    pub ticket: CheckpointTicket,
}

/// The install assertion (release builds too): a full-state entry names a file that the
/// current manifest references or that this checkpoint wrote.
pub(crate) fn check_full_state_file(
    manifest: &str,
    table: TableId,
    entry: &TableComponent,
    current: &ManifestV2,
    created: &std::collections::BTreeSet<rizzdb_log::files::FileId>,
) -> Result<()> {
    let TableComponent::FullState(e) = entry else {
        return Ok(());
    };
    match e.file {
        None => Err(corrupted(
            manifest,
            format!("table {table}: full-state entry without a file"),
        )),
        // O(1), the table's own current entry (a file is referenced once).
        Some(f)
            if created.contains(&f.id)
                || current
                    .tables
                    .get(&table)
                    .is_some_and(|c| c.files().any(|(_, g)| g == f)) =>
        {
            Ok(())
        }
        Some(f) => Err(corrupted(
            manifest,
            format!(
                "table {table}: file {} neither in the current manifest nor written by this \
                 checkpoint",
                f.id.0
            ),
        )),
    }
}
