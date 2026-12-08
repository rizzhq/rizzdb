//! Checkpoints (Phase 19 split of `lib.rs`): the runtime checkpoint and its capture in the
//! commit section, the component writes and the install, the derived-file checks, and the
//! test probes of the capture and the chunk reads.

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
use crate::{EngineInner, MaintenancePurpose, PinKind, RepId, SnapshotRegistry, anatomy, locks};
#[cfg(feature = "testing")]
use crate::{SnapshotPin, Subscription};
use rizzdb_base::locks::ranked;
use rizzdb_base::sync::Ordering;
use rizzdb_index::persist::{CapturedRep, RepCapture};

/// Which checkpoint a capture belongs to (Phase 14 decision table, code review of item 5b,
/// M1).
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
    /// Writes a checkpoint of the committed state (Phase 13a spec, "Engine checkpoint",
    /// amending Phase 10's protocol): under the checkpoint-run mutex, the commit section is
    /// held only to capture the header, the catalog history, a maintenance pin at `C =
    /// visible_ts` and one O(1) ticket per table; then the system file and the files of every
    /// **dirty** table are written outside every engine lock (rows read from the pin in chunks
    /// of at most `work_batch` per authority hold; ids from short holds of the manifest mutex);
    /// the install, under the manifest mutex, applies each table's edit to its current entry
    /// (clean tables are carried forward: their files kept, `replay_from` raised to `C`, except
    /// LSM tables whose small active memtable the checkpoint keeps in the WAL, Phase 13b work
    /// item 9: their entry is unchanged, so a reopen replays their memtable — at most about
    /// `1.5 × LsmConfig::checkpoint_wal_bytes` of WAL with the checkpoint task, plus a
    /// segment, the frames appended during a checkpoint and those in flight when the WAL
    /// position is read; Phase 26's WAL-retention rule freezes a memtable whose first entry is
    /// `checkpoint_wal_bytes` of WAL old, ADR-0037; [`Self::checkpoint_flushing`] flushes every
    /// memtable). Every bitmap index of the catalog at `C` gets its
    /// derived entry by the Phase 14 decision table ("Checkpoint decisions"): an attached one
    /// is written at `C` from its root, raised to `C` (its table unchanged since the entry) or
    /// kept (changed, holding back less than `max(checkpoint_wal_bytes / 2, F)` of WAL); one
    /// not attached at the capture becomes `rebuild-required` and releases the WAL it held
    /// (Phase 14 invariant P2). A no-op when the current manifest is at `C`, no table is dirty
    /// and no derived entry would change. An error leaves the engine usable and the previous
    /// manifest in force (ADR-0012); the files the attempt created are retired. A checkpoint
    /// entry point (Phase 26, `crate::close`): `Closed` after the close, and one in flight at
    /// the close finishes before the WAL is sealed.
    pub fn checkpoint(&self) -> Result<()> {
        let _gate = self.close.enter()?;
        let done = self.checkpoint_run_with(false);
        // Phase 30b (wake points): what the checkpoint froze or installed.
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
        let ts = self.visible_ts();
        self.fts.persist_dirty(self.vfs.as_ref(), ts)?;
        self.json_bitmaps.persist_dirty(self.vfs.as_ref(), ts)
    }

    /// [`Self::checkpoint`] that first freezes the active memtable of every LSM table (one
    /// maintenance-priority commit-section step each), so the checkpoint flushes them all, and
    /// that writes every changed attached index (Phase 14 decision table): without
    /// concurrent commits every component's `replay_from` reaches the checkpoint (a
    /// representation not attached at the capture becomes `rebuild-required`, which holds no
    /// WAL) and a reopen right after it replays nothing from the WAL. Commits that land between a
    /// table's freeze and the checkpoint's capture go to a new active memtable, which the
    /// checkpoint may keep in the WAL like a plain one (rule A; code review of item 9, L1), so
    /// under concurrent commits it bounds the replay as a plain checkpoint does, from the
    /// freeze on. A plain checkpoint keeps small memtables in the WAL
    /// (Phase 13b work item 9; a reopen then replays at most about `1.5 ×
    /// LsmConfig::checkpoint_wal_bytes` of WAL for them, which the WAL-retention rule bounds
    /// by volume; ADR-0037). Afterwards every LSM tree without traffic counts as idle until
    /// its next flush, write or idle push-down from level 0, so a quiet tree's tombstone-heavy
    /// level 0 is pushed down by the next storage steps without the volume interval and the
    /// cost limit, once per call (ADR-0037 rule 4; spec note 70).
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine is poisoned; `Closed` after the engine's close (Phase 26: a
    /// checkpoint entry point); the checkpoint's errors.
    pub fn checkpoint_flushing(&self) -> Result<()> {
        let _gate = self.close.enter()?;
        for lsm in self.storage_tables() {
            let Some(section) = self.maintenance_section() else {
                return Err(Error::Poisoned);
            };
            // Drained: the freeze point is the section's `visible_ts` (P7).
            lsm.freeze_at(self.drained_visible_ts(&section));
        }
        self.checkpoint_run_with(true)?;
        // Spec note 70 (ADR-0037 rule 4): an explicit flushing checkpoint marks the quiet trees
        // idle, so the next storage step may push their tombstone-heavy level 0 down (its own
        // flushes just reset the volume mark). The index build's checkpoint (`build.rs`) counts
        // too: it is rare (an install waiting for a table entry or `replay_from`), and costs at
        // most one push-down per quiet tree.
        for lsm in self.storage_tables() {
            lsm.mark_explicit_idle();
            // Phase 30b (wake points): the frozen memtables, and a push-down the mark allows.
            lsm.take_news();
            self.wake_task(crate::StorageTask::Table(lsm.table()));
        }
        Ok(())
    }

    /// A stalled helper's checkpoint (ADR-0014 amendment 12): runs only if the checkpoint-run
    /// mutex is free and `still_needed` holds under it; `None` when skipped. A held mutex
    /// means a checkpoint is running (it, or the next one, names the runs; the helper waits on
    /// storage progress instead), possibly on this very thread (a checkpoint hook's commit),
    /// so the helper never waits for it (agent code review of item 7).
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
    /// WAL mark its capture moved, so the checkpoint task's volume rule stays due (Phase 30a
    /// item 26; the mutex keeps any other capture from moving the mark meanwhile). A
    /// successful run, of any kind, clears the checkpoint task's recorded failure and its
    /// backoff (review of 30b, D1: the task may find nothing due afterwards); the returned
    /// [`Event::TaskRecovered`](crate::Event::TaskRecovered) is for the caller to send once
    /// the mutex is released.
    pub(crate) fn checkpoint_holding_run(
        &self,
        kind: CheckpointKind,
    ) -> (Result<()>, Option<crate::Event>) {
        debug_assert!(
            matches!(
                self.checkpoint.checkpoint_run.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "a checkpoint runs with the checkpoint-run mutex held"
        );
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
            // P0 rule, extended by 13a step 3 and Phase 14 ("No-op rule"): a checkpoint at an
            // unchanged state is a no-op; a representation that attached since the manifest
            // is written even without commits.
            if current.checkpoint_ts == capture.header.visible_ts
                && current.system.file.is_some()
                && capture.tables.iter().all(|t| !t.ticket.dirty)
                && capture
                    .reps
                    .iter()
                    .all(|r| derived_unchanged(r, current, capture.header.visible_ts))
            {
                // Phase 25a (review of A1–A2, M2): frozen orphans of a quiet reopen wait for
                // an install; with nothing else to install, a copy of the current manifest.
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
        let result = write_and_install(&self.checkpoint.manifest, &self.vfs, &capture, before_read);
        drop(capture); // the pin
        result
    }

    /// Checkpoint step 2 (commit section, O(tables + representations + catalog), no I/O and no
    /// row work): the header, the catalog history, the pin, one ticket per table and one
    /// decision per bitmap index of the header (Phase 14 spec, "Checkpoint
    /// decisions": the attached writers are the ones in `section.sync`; per representation one
    /// root clone, one epoch load and the `RepPersist` and last-mutation loads).
    fn capture_checkpoint(&self, kind: CheckpointKind) -> Result<CheckpointCapture> {
        let flushing = kind == CheckpointKind::Flushing;
        #[cfg(feature = "testing")]
        let probe = self.hooks.capture_probe.get(); // its mutex is never taken under the section
        let Some(mut section) = self.commit_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Checkpoint);
        if self.poisoned.load(Ordering::Acquire) || section.durable.poisoned() {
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
            .map(|(&id, meta)| {
                let table = store.table(id).clone();
                let ticket = table
                    .durable
                    .begin_checkpoint(header.visible_ts, meta.next_sequence);
                CapturedTable { id, table, ticket }
            })
            .collect::<Vec<_>>();
        // Phase 23: representations only (bitmap indexes; Phase 25b: no projections).
        let reps = header
            .bitmap_indexes()
            .map(|(&i, (def, _))| (RepId::Index(i), def.table))
            .map(|(rep, table)| {
                let key = rizzdb_index::persist::rep_key(rep);
                // Decide first; only a `Write` takes the root (code review of item 5a, L2).
                let attached = section.sync.get(rep).filter(|w| w.persists()).map(|w| {
                    let control = w.control();
                    (w, control.epoch(), control.persist.clone())
                });
                let Some((writer, epoch, handle)) = attached else {
                    // Not attached (also a representation without state yet): its handle is
                    // looked up after the section.
                    return CapturedRep {
                        key,
                        decision: RepCapture::RebuildRequired,
                        epoch: 0,
                        persisted: rizzdb_index::persist::PersistState::default(),
                        persist: None,
                    };
                };
                let persisted = handle.load();
                let inputs = rizzdb_index::persist::Inputs {
                    epoch,
                    persisted,
                    last_mut: store.last_mutation(table),
                    flushing,
                    wal_now,
                    checkpoint_wal_bytes: self.config.lsm.checkpoint_wal_bytes,
                    help: kind == CheckpointKind::Help,
                };
                let decision = match rizzdb_index::persist::decide_capture(&inputs) {
                    rizzdb_index::persist::Decided::Write => RepCapture::Write(
                        writer
                            .persist_root()
                            .expect("a writer that persists has a root"),
                    ),
                    rizzdb_index::persist::Decided::Raise => RepCapture::Raise,
                    rizzdb_index::persist::Decided::Keep => RepCapture::Keep,
                    rizzdb_index::persist::Decided::RebuildRequired => RepCapture::RebuildRequired,
                };
                CapturedRep {
                    key,
                    decision,
                    epoch,
                    persisted,
                    persist: Some(handle),
                }
            })
            .collect::<Vec<_>>();
        #[cfg(feature = "testing")]
        self.checkpoint.capture_steps.store(
            u64::try_from(tables.len() + reps.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        drop(store);
        #[cfg(feature = "testing")]
        if let Some(probe) = &probe {
            probe(false);
        }
        drop(section);
        let mut reps = reps;
        for r in reps.iter_mut().filter(|r| r.persist.is_none()) {
            r.persist = self.rep_persist(r.key);
        }
        Ok(CheckpointCapture::pinned(
            header, history, pin, tables, reps, wal_now,
        ))
    }

    /// A representation's [`rizzdb_index::persist::RepPersist`] (the map locks are leaves; taken
    /// after the commit section).
    fn rep_persist(
        &self,
        key: RepKey,
    ) -> Option<std::sync::Arc<rizzdb_index::persist::RepPersist>> {
        let RepKey::Index(i) = key;
        self.index_state(i).map(|s| s.rep.control().persist.clone())
    }

    /// **Test only:** the steps of the last checkpoint capture in the commit section, one per
    /// table and one per index (Phase 14 exit criterion 8: O(tables +
    /// representations), no row work).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn checkpoint_capture_steps(&self) -> u64 {
        self.checkpoint
            .capture_steps
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// **Test only:** sets a probe that the checkpoint capture calls with `true` right after
    /// it entered the commit section and with `false` right before it leaves it (Phase 14
    /// exit criterion 8: `tests/capture_bound.rs` counts the capture's allocations with it).
    /// The probe runs under the commit section: it must not take engine locks.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_capture_probe(&self, probe: Option<CaptureProbe>) {
        self.hooks.capture_probe.set(probe);
    }

    /// What the checkpointer wrote and deleted since open (bytes per file kind, installs,
    /// `max_buffered`; Phase 13a exit criteria 2 and 9). Takes the manifest mutex.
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
    /// manifest file (Phase 26; the fault tests of the roll path).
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
        if self.poisoned.load(Ordering::Acquire) || section.durable.poisoned() {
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
    /// checkpoint mutex held and no other engine lock (Phase 10 spec, checkpoint interleaving
    /// tests: the hook may commit).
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
    /// **Test only** (Phase 30a item 11): sets a probe that the checkpoint task's step runs
    /// after its due and backoff checks, before it takes the checkpoint-run mutex, with no
    /// engine lock held (the probe may checkpoint and commit).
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
/// the directory, install the next manifest (derived entries by the decisions, Phase 14), then
/// (manifest mutex still held) `installed` for every table, each representation's
/// `RepPersist` set to describe its installed entry, retire the replaced files and clean up.
/// On an error the files this attempt created are retired, the previous manifest stays in
/// force and no `RepPersist` changes.
pub(crate) fn write_and_install(
    manifest: &std::sync::Mutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    before_read: Option<&dyn Fn()>,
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
    )
    // `attempt` drops here: unless the manifest was installed, its files are retired (an
    // error, or a panic unwinding through a write; code review of item 5b, L1).
}

/// The files of one checkpoint attempt, retired when it ends without an installed manifest
/// (an error or a panic mid-write), so they do not stay on disk as orphans until the next
/// recovery's scan (code review of item 5b, L1).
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
fn install_capture(
    manifest_mutex: &std::sync::Mutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    files: &mut ComponentFiles<'_>,
    installed: &mut bool,
) -> Result<()> {
    let c = capture.header.visible_ts;
    // Rows are read at the checkpoint pin (`= C`, the `visible_ts` of the capture's drained
    // section, so at or below `visible_ts`: the coverage upper bound); recovery's re-persist
    // has no pin: no commit or GC runs before the engine starts.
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
    // Phase 14 "Write": outside every engine lock but the manifest mutex's short `allocate`
    // holds; the captured root keeps its generation alive until the write ends.
    // The test hook runs before each representation write too, so commits, swaps and prunes
    // interleave with it (the content-equality tests).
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
    vfs.sync_dir()?;

    let (mut manifest, _rank) = lock_manifest(manifest_mutex);
    manifest.note_buffered(files.max_buffered());
    // Phase 26 (ADR-0036 decision 2): the checkpoint is one edit computed against the current
    // manifest, O(tables + representations + the dirty entries), without a clone of it.
    let created: std::collections::BTreeSet<_> =
        files.created().iter().map(|(id, _)| *id).collect();
    let edit = {
        let previous = manifest.current();
        let name = manifest_name(previous.n);
        let mut ops = vec![EditOp::Checkpoint {
            checkpoint_ts: c,
            system,
        }];
        // The derived map from the decisions, applied to the entries current at install time
        // (only checkpoints write derived entries, and they are serialized); an entry of no
        // captured representation is removed, as a full replacement did.
        let mut fallbacks = 0;
        for r in &capture.reps {
            let state = match derived_entry(r, c, previous, &written) {
                Ok(state) => state,
                Err(reason) => {
                    // An engine bug (only serialized checkpoints write derived entries and
                    // `RepPersist`). Failing the checkpoint would make every later one fail
                    // the same way and the WAL grow without bound (code review of item 5a,
                    // L4), so release builds install kind 4 instead: it names no file and
                    // holds no WAL, and `RepPersist` is cleared below, so the next attached
                    // capture writes.
                    fallbacks += 1; // counted (code review of item 5b, L2)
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
        for t in &capture.tables {
            // Carried forward: for a full-state table no mutation was committed in
            // `(replay_from, C]` and `next_sequence` moves only with committed mutations, so
            // its file is its state; for an LSM table every commit `≤ C` is in its runs. A
            // ticket that keeps the WAL (an LSM table whose active memtable was not frozen at
            // `C`, Phase 13b work item 9) is carried forward unchanged: the WAL after its
            // `replay_from` still holds that memtable.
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
        // A table missing from the capture (dropped) loses its entry, as a full replacement
        // did.
        for table in previous.tables.keys() {
            if !capture.tables.iter().any(|t| t.id == *table) {
                ops.push(EditOp::RemoveTable { table: *table });
            }
        }
        (ManifestEdit::new(ops), fallbacks)
    };
    let (edit, fallbacks) = edit;
    for _ in 0..fallbacks {
        manifest.note_derived_mismatch();
    }
    let outcome = manifest.install_edit(&edit)?;
    *installed = true;
    for t in &capture.tables {
        t.table.durable.installed(&manifest.current().tables[&t.id]);
        t.table.durable.checkpoint_installed(c);
    }
    // Phase 14: `RepPersist` describes the installed entry (still under the manifest mutex).
    // A representation rebuilt between the capture and here gets the capture's (old) epoch,
    // so its next capture writes instead of raising.
    let wal_now = capture.wal_now;
    for r in &capture.reps {
        let Some(handle) = &r.persist else {
            continue; // recovery's re-persist: the engine start initializes it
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
            // `RebuildRequired`, or the fallback above.
            _ => handle.clear(),
        }
    }
    // Phase 26: the replaced system, table and index files, from the install's outcome (none
    // of them is used in memory once replaced).
    manifest.retire_queue().retire_all(outcome.unreferenced);
    manifest.cleanup();
    Ok(())
}

/// The derived entry a decision installs (Phase 14 decision table), relative to the current
/// manifest's entry: `Write` at `c` with the file this checkpoint wrote; `Raise` to `c` with the
/// current entry's file; `Keep` the current entry; `RebuildRequired` kind 4. `Raise` and
/// `Keep` need the current entry to be the persisted one the capture read; an `Err` (that
/// mismatch, or a `Write` without its file) is an engine bug, which the install turns into
/// kind 4 (code review of item 5a, L4).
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

/// The no-op rule's per-representation part (Phase 14 spec, "No-op rule"): `Raise` or `Keep`
/// leaving the entry unchanged, or `RebuildRequired` with a kind 4 entry already.
fn derived_unchanged(r: &CapturedRep, current: &ManifestV2, c: Timestamp) -> bool {
    match (&r.decision, current.derived.get(&r.key)) {
        (RepCapture::Keep, Some(DerivedState::Persisted(_))) => true,
        (RepCapture::Raise, Some(DerivedState::Persisted(e))) => e.replay_from == c,
        (RepCapture::RebuildRequired, Some(DerivedState::RebuildRequired)) => true,
        _ => false,
    }
}

/// The install assertion for derived entries (Phase 14 spec, "Install"; release builds too):
/// a kind 5 entry names a file of its kind that the current manifest references or that this
/// checkpoint attempt created (review of item 3, L1: per attempt, not per checkpointer).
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
    // Phase 26: O(1), the representation's own current entry (a file is referenced once, so
    // no other entry can name it).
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
/// constructors set it, and only [`CheckpointCapture::for_recovery`] leaves it empty (13a
/// item 6 review).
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
        /// Every bitmap index of `header` with its decision (Phase 14).
        pub reps: Vec<CapturedRep>,
        /// The WAL appended-bytes counter at the capture (`RepPersist::replay_wal`).
        pub wal_now: u64,
    }

    impl CheckpointCapture {
        /// A runtime checkpoint's capture, pinned at `header.visible_ts`.
        pub(crate) fn pinned(
            header: DurableMeta,
            history: std::sync::Arc<CatalogHistory>,
            pin: SnapshotPin,
            tables: Vec<CapturedTable>,
            reps: Vec<CapturedRep>,
            wal_now: u64,
        ) -> Self {
            debug_assert_eq!(pin.ts(), header.visible_ts, "pinned at the checkpoint");
            Self {
                header,
                history,
                pin: Some(pin),
                tables,
                reps,
                wal_now,
            }
        }

        /// The timestamp rows are read at: the pin's, or `C` for recovery's pinless capture.
        pub(crate) fn pin_ts(&self) -> Timestamp {
            self.pin
                .as_ref()
                .map_or(self.header.visible_ts, SnapshotPin::ts)
        }

        /// The capture of recovery's re-persist (code review of item 5b): no maintenance pin,
        /// which is sound only because the engine has not started yet (no commit, GC pass or
        /// maintenance task can run against the authorities). Runtime checkpoints capture through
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

/// The install assertion (review 13a-2, 13a-2.6; release builds too): a full-state entry names
/// a file that the current manifest references or that this checkpoint wrote.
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
        // Phase 26: O(1), the table's own current entry (a file is referenced once).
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

/// Retires files created by an aborted direct-run bulk load when dropped without installation.
struct BulkFileGuard {
    queue: rizzdb_log::checkpoint::RetireQueue,
    files: Vec<(rizzdb_log::files::FileId, rizzdb_log::files::FileKind)>,
    installed: bool,
}

impl Drop for BulkFileGuard {
    fn drop(&mut self) {
        if !self.installed && !self.files.is_empty() {
            self.queue.retire_all(self.files.iter().copied());
        }
    }
}

impl EngineInner {
    /// Bulk-loads `rows` into `table`, returning the number of rows loaded.
    ///
    /// When `table` is an empty LSM or column-primary table with storage active, no indexes on
    /// `table`, and no persisted derived bitmap entries in the manifest, rows are validated and
    /// streamed directly into sorted deep-level (`LEVELS - 1`) `Tree::Rows` and `Tree::Keys` runs
    /// and installed atomically through the manifest (skipping WAL row frames, memtable inserts,
    /// L0 flushes, and L0→L1 compaction) while preserving full crash atomicity and MVCC snapshot
    /// isolation. Otherwise falls back to batched transactions of 5,000 rows each.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `Closed`, `Poisoned`, `DuplicateKey`, `ArityMismatch`, `TypeMismatch`,
    /// `NullViolation`, `WriteConflict` (if a concurrent commit raced during a direct bulk load),
    /// or a storage/manifest I/O error.
    pub fn bulk_load(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = rizzdb_core::Row>,
    ) -> Result<usize> {
        let gate = self.close.enter()?;
        let eligible_lsm = {
            let snap = self.catalog_snapshot();
            let def = snap
                .catalog
                .table_def(snap.catalog.latest_catalog_version(), table)?;
            let tbl = snap.table(table).clone();
            if def.storage.is_lsm()
                && let Some(lsm) = tbl.storage().cloned()
                && lsm.can_bulk_load()
            {
                Some((def.clone(), lsm))
            } else {
                None
            }
        };
        let Some((def, lsm)) = eligible_lsm else {
            drop(gate);
            return self.bulk_load_batched(table, rows);
        };

        // Bring all existing tables and manifest entries up to a clean checkpoint before
        // installing direct runs at `t0 + 1`.
        self.checkpoint_flushing()?;

        let _rank = ranked(locks::rank::CHECKPOINT_RUN);
        let _run = self
            .checkpoint
            .checkpoint_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let (t0, load_ts, history, next_txn_id, still_ok) = {
            let derived_empty = lock_manifest(&self.checkpoint.manifest)
                .0
                .current()
                .derived
                .is_empty();
            let Some(section) = self.commit_section() else {
                return Err(Error::Poisoned);
            };
            if self.poisoned.load(Ordering::Acquire) || section.durable.poisoned() {
                return Err(Error::Poisoned);
            }
            let meta = section.durable.meta();
            let has_index = meta.indexes.values().any(|(ix, _)| ix.table == table);
            let cur_def_matches = meta.tables.get(&table).is_some_and(|m| m.def == def)
                && !meta.lifecycle.table_dropped.contains_key(&table);
            let ok = derived_empty && !has_index && cur_def_matches && lsm.can_bulk_load();
            let t0 = Timestamp::new(self.commit.assigned_ts.load(Ordering::Acquire));
            (t0, t0.next(), section.history.clone(), meta.next_txn_id, ok)
        };
        if !still_ok {
            drop(_run);
            drop(_rank);
            drop(gate);
            return self.bulk_load_batched(table, rows);
        }

        let retire_queue = lock_manifest(&self.checkpoint.manifest).0.retire_queue();
        let mut guard = BulkFileGuard {
            queue: retire_queue,
            files: Vec::new(),
            installed: false,
        };
        let mut run_ids = Vec::new();
        let write_res = lsm.bulk_load_write(
            &def,
            load_ts,
            rows,
            &self.checkpoint.manifest,
            self.tasks.executor.as_deref(),
            &mut run_ids,
        );
        guard.files.extend(
            run_ids
                .into_iter()
                .map(|id| (id, rizzdb_log::files::FileKind::Run)),
        );
        let built = write_res?;
        if built.count == 0 {
            return Ok(0);
        }

        let sys_id = lock_manifest(&self.checkpoint.manifest).0.allocate()?;
        guard
            .files
            .push((sys_id, rizzdb_log::files::FileKind::System));
        let system = write_system_file(self.vfs.as_ref(), sys_id, load_ts, next_txn_id, &history)?;
        self.vfs.sync_dir()?;
        let (entry, version) = lsm.open_bulk_runs(load_ts, &built)?;

        // Hold `bulk_gate` exclusively across manifest install (rank 6) and commit watermark
        // advancement (rank 4) so no commit can interleave at `load_ts` or `load_ts + 1`, while
        // never holding `COMMIT` across `MANIFEST`.
        let _bulk_write = self
            .commit
            .bulk_gate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.commit.assigned_ts.load(Ordering::Acquire) != t0.get()
            || self.commit.visible_ts.load(Ordering::Acquire) != t0.get()
            || !lsm.can_bulk_load()
        {
            return Err(Error::WriteConflict {
                table,
                target: rizzdb_core::ConflictTarget::Row(rizzdb_core::RowId::new(0)),
            });
        }

        let installed_entry = {
            let (mut manifest, _mrank) = lock_manifest(&self.checkpoint.manifest);
            let previous = manifest.current();
            if previous.checkpoint_ts != t0 || !previous.derived.is_empty() {
                return Err(Error::WriteConflict {
                    table,
                    target: rizzdb_core::ConflictTarget::Row(rizzdb_core::RowId::new(0)),
                });
            }
            let mut ops = vec![EditOp::Checkpoint {
                checkpoint_ts: load_ts,
                system,
            }];
            if previous.tables.contains_key(&table) {
                ops.push(EditOp::Table {
                    table,
                    edit: ComponentEdit::AddL0Runs {
                        runs: Vec::new(),
                        indexes: Vec::new(),
                        ts: load_ts,
                        next_sequence: built.count,
                        live_bytes: built.live_bytes,
                    },
                });
                ops.push(EditOp::Table {
                    table,
                    edit: ComponentEdit::ApplyLevelEdit {
                        tree: rizzdb_log::manifest::LsmTreeKind::Rows,
                        removed: Vec::new(),
                        level: rizzdb_lsm::LEVELS - 1,
                        added: built.rows.clone(),
                    },
                });
                ops.push(EditOp::Table {
                    table,
                    edit: ComponentEdit::ApplyLevelEdit {
                        tree: rizzdb_log::manifest::LsmTreeKind::Keys,
                        removed: Vec::new(),
                        level: rizzdb_lsm::LEVELS - 1,
                        added: built.keys.clone(),
                    },
                });
            } else {
                ops.push(EditOp::Table {
                    table,
                    edit: ComponentEdit::Replace(TableComponent::Lsm(entry.clone())),
                });
            }
            for (&other_id, comp) in &previous.tables {
                if other_id == table {
                    continue;
                }
                let next_seq = match comp {
                    TableComponent::Lsm(e) => e.next_sequence,
                    TableComponent::FullState(e) => e.next_sequence,
                };
                ops.push(EditOp::Table {
                    table: other_id,
                    edit: ComponentEdit::RaiseReplayFrom {
                        ts: load_ts,
                        next_sequence: next_seq,
                    },
                });
            }
            manifest.install_edit(&ManifestEdit::new(ops))?;
            guard.installed = true;
            let snap = self.catalog_snapshot();
            for (&other_id, t) in &snap.tables {
                if other_id != table
                    && let Some(comp) = manifest.current().tables.get(&other_id)
                {
                    t.durable.installed(comp);
                    t.durable.checkpoint_installed(load_ts);
                }
            }
            match manifest.current().tables.get(&table) {
                Some(TableComponent::Lsm(e)) => e.clone(),
                _ => entry,
            }
        };

        {
            let Some(mut section) = self.commit_section_under_bulk_gate() else {
                self.poison();
                return Err(Error::CommitOutcomeUnknown);
            };
            let wal_now = self
                .commit
                .wal_appended
                .load(std::sync::atomic::Ordering::Relaxed);
            if let Err(e) = section
                .durable
                .advance_for_bulk_load(table, load_ts, built.count)
            {
                self.poison();
                return Err(e);
            }
            lsm.install_bulk_load(installed_entry, version, load_ts, wal_now);
            self.note_durable_append(&section, load_ts);
            self.commit
                .visible_ts
                .store(load_ts.get(), Ordering::Release);
        }

        Ok(usize::try_from(built.count).expect("row count fits usize"))
    }

    fn bulk_load_batched(
        &self,
        table: TableId,
        rows: impl IntoIterator<Item = rizzdb_core::Row>,
    ) -> Result<usize> {
        const BATCH: usize = 5_000;
        let mut iter = rows.into_iter().peekable();
        let mut total = 0usize;
        while iter.peek().is_some() {
            let mut tx = self.begin();
            let mut in_batch = 0usize;
            while in_batch < BATCH
                && let Some(row) = iter.next()
            {
                tx.insert(table, row)?;
                in_batch += 1;
            }
            tx.commit()?;
            total += in_batch;
        }
        Ok(total)
    }
}
