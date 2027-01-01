//! Online backup (docs/internals/storage-and-wal.md): a held manifest, its immutable files and a sealed WAL tail
//! exported into another directory, which `Engine::open` recovers to exactly the commits at
//! or below the backup's timestamp `T`.
//!
//! The algorithm:
//! 1. `dest.lock()`; `dest` holds nothing but `LOCK` (else `DatabaseExists`); a poisoned engine
//!    refuses (`Poisoned`).
//! 2. **Hold** (manifest mutex): `M` = the current manifest and a [`FileHold`] on its files and
//!    on the WAL after `M.min_replay_from` (cleanup deletes none of them while it lives).
//! 3. **Seal:** a spare segment prepared outside every lock (best effort), then, in the commit
//!    section, `Durable::seal_wal_through`: the current segment is synced and a new one started
//!    if it holds frames. `T` is the WAL's `appended_through`. The hold comes first, so every
//!    component of `M` has `replay_from ≤ T` (README invariant 2 in the restore).
//! 4. **List** the source once; the segments from the one holding `M.min_replay_from + 1`
//!    through the last one starting at or below `T` (all sealed, so immutable).
//! 5. **Export** (outside every engine lock and the commit section) every file `M` references at
//!    its recorded length and each chosen segment at its length; then `dest.sync_dir()`.
//! 6. **Manifest last:** `MANIFEST-<M.n>`, a v8 snapshot of `M` under a fresh salt, synced,
//!    then `dest.sync_dir()`. Until then `dest` has no valid manifest (`open`:
//!    `ManifestMissing`).
//! 7. The hold drops. On an error the hold drops and the files this backup created in `dest`
//!    are removed (best effort): the manifest first, synced, then the data files; if the
//!    manifest's removal or that sync fails, nothing else.
//!
//! The backup syncs `dest`'s own entries; `dest`'s entry in its parent directory is made
//! durable when `dest` is created: `StdVfs::new` syncs the parent of each directory it
//! creates, as for `Engine::create`.
//!
//! [`FileHold`]: rizzdb_log::checkpoint::FileHold

use rizzdb_core::FxSet;

use rizzdb_core::{Error, Result, Timestamp};
use rizzdb_log::checkpoint::{manifest_name, parse_manifest_name};
use rizzdb_log::files::{FileId, corrupted, file_name};
use rizzdb_log::wal::list_segments;
use rizzdb_log::{LOCK_FILE, Vfs};

use crate::EngineInner;
use crate::authority::lock_manifest;

/// Options of [`EngineInner::backup`]. Currently empty: every file is copied
/// (`Vfs::export`; docs/internals/storage-and-wal.md amendment).
#[derive(Clone, Copy, Debug, Default)]
pub struct BackupOptions {}

/// What a backup wrote ([`EngineInner::backup`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupReport {
    /// `T`: every commit at or below it is in the backup, and none above it.
    pub backup_ts: Timestamp,
    /// Files of the held manifest exported (runs, `.sys`, `.seg`, `.tbl`).
    pub files: u64,
    /// WAL segments exported.
    pub wal_segments: u64,
    /// Bytes copied (the files, the segments and the manifest).
    pub copied_bytes: u64,
    /// Bytes of the held manifest's files that the source no longer references when the
    /// backup ends: retired during the backup, kept by its hold, deleted by the next cleanup.
    pub held_retired_bytes: u64,
}

/// **Test only:** where a backup is when its hook runs (`EngineInner::set_backup_hook`, with
/// `testing`).
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(feature = "testing")]
pub enum BackupPoint {
    /// The hold is taken; the WAL is not sealed yet.
    Held,
    /// The WAL is sealed at `T`; nothing is exported yet.
    Sealed,
    /// Before the export of this source file (an id-named file or a segment).
    Export(String),
}

/// **Test only:** a hook run at each [`BackupPoint`] of a backup, holding no engine lock (it
/// may commit, flush, compact, checkpoint and run DDL).
#[doc(hidden)]
#[cfg(feature = "testing")]
pub type BackupHook = std::sync::Arc<dyn Fn(&EngineInner, &BackupPoint) + Send + Sync>;

impl EngineInner {
    /// Writes a backup of the database into `dest`, a separate directory that must hold no
    /// database (docs/internals/storage-and-wal.md), while commits, flushes, compactions, checkpoints and DDL continue.
    /// `Engine::open(dest)` recovers exactly the commits at or below the report's `backup_ts`.
    ///
    /// The backup holds the current manifest's files and WAL (cleanup keeps them until it ends;
    /// README invariant 6), seals the WAL in the commit section (one hold: three syncs and a
    /// rename with a prepared spare), exports the files outside every engine lock and writes the
    /// manifest last (README invariants 2 and 3 in the restore). It is an entry point of the
    /// close's storage gate.
    ///
    /// **An interrupted backup** (a crash or a halt before the manifest's write) leaves a
    /// directory without a manifest: `Engine::open` refuses it with `ManifestMissing`, and a new
    /// backup into it with `DatabaseExists`. Delete such a directory. A backup that fails
    /// without a crash removes the files it created, the manifest first; if the manifest's
    /// removal or the `sync_dir` after it fails, it removes nothing else, so a failed backup
    /// may then leave a complete backup behind (it opens) or, after a crash, a directory
    /// without a manifest.
    ///
    /// # Errors
    ///
    /// `DatabaseLocked` if `dest` is locked (also when it is the source's directory);
    /// `DatabaseExists` if `dest` holds any file but `LOCK`; `Poisoned` on a poisoned engine;
    /// `CommitOutcomeUnknown` if the seal failed (the engine is then poisoned); `Closed`; the
    /// exports' and `dest`'s I/O errors.
    pub fn backup(
        &self,
        dest: std::sync::Arc<dyn Vfs>,
        options: BackupOptions,
    ) -> Result<BackupReport> {
        self.backup_cancellable(dest, options, None)
    }

    /// Like [`Self::backup`], but checks `cancel` cooperatively between file exports and cleans
    /// up any partially written destination files on cancellation (`ADR-0110`).
    pub fn backup_cancellable(
        &self,
        dest: std::sync::Arc<dyn Vfs>,
        options: BackupOptions,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<BackupReport> {
        let check_cancel = || -> Result<()> {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                return Err(Error::query_cancelled(
                    rizzdb_core::CancelKind::UserRequest,
                    "backup cancelled",
                ));
            }
            Ok(())
        };
        self.backup_with_cancel(dest, options, &check_cancel)
    }

    /// Like [`Self::backup`], but calls `check_cancel` cooperatively before locking `dest`,
    /// around the WAL seal, between file exports, before syncing, and before writing the manifest,
    /// cleaning up any partially written destination files on cancellation (`ADR-0110`).
    pub fn backup_with_cancel(
        &self,
        dest: std::sync::Arc<dyn Vfs>,
        options: BackupOptions,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<BackupReport> {
        let _gate = self.close.enter()?;
        check_cancel()?;
        let _lock = dest.lock()?;
        if self.poisoned() {
            return Err(Error::Poisoned);
        }
        check_cancel()?;
        if dest.list()?.iter().any(|n| n != LOCK_FILE) || !dest.list_other()?.is_empty() {
            return Err(Error::DatabaseExists);
        }
        let mut created = Vec::new();
        // No option remains. This destructuring fails to compile once a field is added to
        // `BackupOptions`, so a new option cannot go unread here.
        let BackupOptions {} = options;
        let result = self.backup_into(&*dest, &mut created, check_cancel);
        if result.is_err() {
            remove_created(&*dest, &created);
        }
        result
    }

    /// Steps 2–7 of [`EngineInner::backup`]; `created` collects the names this backup created
    /// (or may have created) in `dest`.
    fn backup_into(
        &self,
        dest: &dyn Vfs,
        created: &mut Vec<String>,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<BackupReport> {
        #[cfg(feature = "testing")]
        let hook = self
            .hooks
            .backup_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        #[cfg(feature = "testing")]
        let at = |point: BackupPoint| {
            if let Some(hook) = &hook {
                hook(self, &point);
            }
        };
        check_cancel()?;
        // 2. The holds, before the seal: pin both manifest files and committed `.blb` files so
        // blob GC cannot retire any `.blb` file referenced by WAL commits up to `backup_ts`.
        let _blob_gc_hold = self.blobs.acquire_gc_hold();
        let hold = lock_manifest(&self.checkpoint.manifest).hold();
        #[cfg(feature = "testing")]
        at(BackupPoint::Held);
        check_cancel()?;
        // 3. A spare first (outside every lock; best effort), then the seal.
        self.wal_spare_step();
        let backup_ts = self.seal_for_backup()?;
        #[cfg(feature = "testing")]
        at(BackupPoint::Sealed);
        check_cancel()?;
        let held = hold.manifest();
        // Committed `.blb` files created at or before `backup_ts` that were not yet registered in
        // `held.blobs` (WAL tail references them, ADR-0089).
        let extra_blobs: Vec<rizzdb_log::manifest::BlobEntry> = self
            .blobs
            .entries_up_to(backup_ts)
            .into_iter()
            .filter(|e| !held.blobs.contains_key(&e.file.id))
            .collect();
        // 4. One listing: the segments from the effective WAL floor (covering held manifest
        // replay_from plus any active/committed chunked-commit spans) through the last segment
        // starting at or below `T` (the next one starts at `T + 1`).
        let start = hold.wal_min_replay_from().next();
        let segments = list_segments(&*self.vfs)?;
        let first = segments
            .iter()
            .rposition(|(ts, _)| *ts <= start)
            .unwrap_or(0);
        let chosen: Vec<String> = segments[first..]
            .iter()
            .filter(|(ts, _)| *ts <= backup_ts)
            .map(|(_, name)| name.clone())
            .collect();
        // 5. The exports, outside every engine lock.
        let mut report = BackupReport {
            backup_ts,
            ..BackupReport::default()
        };
        let mut export = |name: &str, len: u64, report: &mut BackupReport| -> Result<()> {
            check_cancel()?;
            #[cfg(feature = "testing")]
            at(BackupPoint::Export(name.to_owned()));
            created.push(name.to_owned());
            report.copied_bytes += self.vfs.export(name, len, dest, name)?;
            Ok(())
        };
        for (kind, file) in held.files() {
            export(&file_name(file.id, kind), file.len, &mut report)?;
            report.files += 1;
        }
        for entry in &extra_blobs {
            export(
                &file_name(entry.file.id, rizzdb_log::files::FileKind::Blob),
                entry.file.len,
                &mut report,
            )?;
            report.files += 1;
        }
        for name in &chosen {
            check_cancel()?;
            // Verify header, frame lengths, CRCs, and zero tail before exporting so corrupt
            // sealed segments cannot silently produce truncated backups.
            let len = rizzdb_log::wal::verified_frames_end(&*self.vfs, name)?;
            export(name, len, &mut report)?;
            report.wal_segments += 1;
        }
        if chosen.is_empty() {
            check_cancel()?;
            if hold.min_replay_from() < backup_ts {
                return Err(Error::wal_corrupted(
                    String::new(),
                    0,
                    format!(
                        "missing WAL segments covering ({}, {}]",
                        hold.min_replay_from(),
                        backup_ts
                    ),
                ));
            }
            let next_ts = backup_ts.next();
            created.push(rizzdb_log::wal::segment_name(next_ts));
            let (_seg_name, seg_len) = rizzdb_log::wal::write_empty_segment(dest, next_ts)?;
            report.copied_bytes += seg_len;
            report.wal_segments += 1;
        }
        check_cancel()?;
        dest.sync_dir()?;
        // 5b. Pre-ack verification (read-only on `dest`, before writing the manifest): confirm
        // every referenced data/blob file exists at its exact manifest length and every exported
        // WAL segment decodes cleanly with complete chunked commits through `backup_ts`.
        let mut dest_manifest = held.clone();
        for entry in &extra_blobs {
            dest_manifest.blobs.insert(entry.file.id, *entry);
            if entry.file.id >= dest_manifest.next_file_id {
                dest_manifest.next_file_id = FileId(entry.file.id.0.saturating_add(1));
            }
        }
        let name = manifest_name(dest_manifest.n);
        for (kind, file) in dest_manifest.files() {
            let fname = file_name(file.id, kind);
            let actual_len = dest.open_read(&fname)?.len()?;
            if actual_len != file.len {
                return Err(corrupted(
                    &name,
                    format!(
                        "exported file {fname} has {actual_len} bytes, manifest expects {}",
                        file.len
                    ),
                ));
            }
        }
        rizzdb_log::wal::verify_backup_wal(dest, hold.min_replay_from(), backup_ts)?;
        // 6. The manifest last.
        let bytes = dest_manifest
            .encode(dest.random_u64())
            .map_err(|rule| corrupted(&name, rule))?;
        // Named in `created` once its `create` succeeded: only then can it hold a snapshot, and
        // only then does the cleanup need its synced removal before the data files go. A failed
        // `create` leaves at most an empty file, which no open takes for a manifest (torn); its
        // removal is best effort.
        check_cancel()?;
        let mut file = dest.create(&name).inspect_err(|_| {
            let _ = dest.remove(&name);
        })?;
        created.push(name.clone());
        file.append(&bytes)?;
        file.sync()?;
        drop(file);
        dest.sync_dir()?;
        // Confirm the synced manifest decodes cleanly from `dest` before acknowledging.
        let verified_manifest =
            rizzdb_log::checkpoint::newest_valid_manifest(dest, std::slice::from_ref(&name))?;
        if verified_manifest.as_ref().map(|m| m.n) != Some(dest_manifest.n) {
            return Err(corrupted(
                &name,
                "exported manifest failed post-write decode verification".to_owned(),
            ));
        }
        report.copied_bytes += bytes.len() as u64;
        // What the hold kept that the source no longer references.
        let current: FxSet<FileId> = {
            let manifest = lock_manifest(&self.checkpoint.manifest);
            manifest.current().files().map(|(_, f)| f.id).collect()
        };
        report.held_retired_bytes = held
            .files()
            .filter(|(_, f)| !current.contains(&f.id))
            .map(|(_, f)| f.len)
            .sum();
        // 7. The holds drop here.
        drop(hold);
        drop(_blob_gc_hold);
        Ok(report)
    }

    /// Step 3's seal: in a drained commit section (maintenance priority), the WAL's current
    /// segment is synced and a new one started if it holds frames; returns `T`, the WAL's
    /// `appended_through`. A failed seal fails the WAL (as every failed WAL sync does) and
    /// poisons the engine.
    fn seal_for_backup(&self) -> Result<Timestamp> {
        let Some(mut section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        // Measurement: the anatomy reads the seal's hold apart from the installs.
        section.set_kind(crate::anatomy::SectionKind::Seal);
        let sealed = section.durable.seal_wal_through();
        if let Ok(t) = sealed {
            debug_assert_eq!(
                t,
                self.assigned_ts(),
                "drained: the WAL ends at assigned_ts"
            );
        }
        drop(section);
        if sealed.is_err() {
            self.poison();
        }
        sealed
    }

    /// **Test only:** sets a hook run at each [`BackupPoint`] of a backup.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_backup_hook(&self, hook: Option<BackupHook>) {
        *self
            .hooks
            .backup_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }
}

/// The cleanup of a failed backup: removes the files it created in `dest`, newest first (best
/// effort; a halted or crashed `dest` keeps them: an interrupted backup). The manifest, if it
/// was created (`created` names it only after its `create` succeeded), goes first and its
/// removal is synced before any data file goes, so a crash during this cleanup never leaves a
/// manifest without its files. If that removal or its `sync_dir` fails, nothing else is
/// removed: the manifest may survive, so its files stay, and `dest` may then hold a complete
/// backup. Without a manifest no barrier is needed and every file is removed.
fn remove_created(dest: &dyn Vfs, created: &[String]) {
    let mut names = created.iter().rev();
    if let Some(last) = names.next() {
        // A name that is not there (a `remove` that took effect and then failed) counts as
        // removed.
        let barrier = dest
            .remove(last)
            .or_else(|e| match dest.exists(last) {
                Ok(false) => Ok(()),
                _ => Err(e),
            })
            .and_then(|()| dest.sync_dir());
        if barrier.is_err() && parse_manifest_name(last).is_some() {
            return;
        }
    }
    for name in names {
        let _ = dest.remove(name);
    }
    let _ = dest.sync_dir();
}
