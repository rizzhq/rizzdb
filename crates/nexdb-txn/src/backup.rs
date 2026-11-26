//! Online backup (Phase 26 spec, "Backup"; ADR 0040): a held manifest, its immutable files and
//! a sealed WAL tail exported into another directory, which `Engine::open` recovers to exactly
//! the commits at or below the backup's timestamp `T`.
//!
//! The algorithm (spec, "Backup", steps 1–7):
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
//!    are removed (best effort): the manifest first, synced, then the data files.
//!
//! The backup syncs `dest`'s own entries, not `dest`'s entry in its parent directory: a caller
//! that creates `dest` for the backup syncs the parent itself before it relies on the backup
//! surviving a power loss (as with `Engine::create`).
//!
//! [`FileHold`]: nexdb_log::checkpoint::FileHold

use std::collections::HashSet;

use nexdb_core::{Error, Result, Timestamp};
use nexdb_log::checkpoint::manifest_name;
use nexdb_log::files::{FileId, corrupted, file_name};
use nexdb_log::wal::list_segments;
use nexdb_log::{LOCK_FILE, Vfs};

use crate::EngineInner;
use crate::authority::lock_manifest;

/// Options of [`EngineInner::backup`]. None remain: every file is copied (`Vfs::export`;
/// Phase 26's cut-list item 1), and Phase 29a removed the export mode (ADR 0040 amendment).
#[derive(Clone, Copy, Debug, Default)]
pub struct BackupOptions {}

/// What a backup wrote ([`EngineInner::backup`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupReport {
    /// `T`: every commit at or below it is in the backup, and none above it.
    pub backup_ts: Timestamp,
    /// Files of the held manifest exported (runs, `.sys`, `.idx`, `.tbl`).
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
    /// database (ADR 0040), while commits, flushes, compactions, checkpoints and DDL continue.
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
    /// without a crash removes the files it created.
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
        let _gate = self.close.enter()?;
        let _lock = dest.lock()?;
        if self.poisoned() {
            return Err(Error::Poisoned);
        }
        if dest.list()?.iter().any(|n| n != LOCK_FILE) {
            return Err(Error::DatabaseExists);
        }
        let mut created = Vec::new();
        // No option remains. This destructuring fails to compile once a field is added to
        // `BackupOptions`, so a new option cannot go unread here.
        let BackupOptions {} = options;
        let result = self.backup_into(&*dest, &mut created);
        if result.is_err() {
            // Best effort (a halted or crashed `dest` keeps them: an interrupted backup). The
            // manifest goes first and its removal is synced before any data file goes, so a
            // crash during this cleanup never leaves a manifest without its files.
            let mut names = created.iter().rev();
            if let Some(last) = names.next() {
                let _ = dest.remove(last);
                let _ = dest.sync_dir();
            }
            for name in names {
                let _ = dest.remove(name);
            }
            let _ = dest.sync_dir();
        }
        result
    }

    /// Steps 2–7 of [`EngineInner::backup`]; `created` collects the names this backup created
    /// (or may have created) in `dest`.
    fn backup_into(&self, dest: &dyn Vfs, created: &mut Vec<String>) -> Result<BackupReport> {
        #[cfg(feature = "testing")]
        let hook = self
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
        // 2. The hold, before the seal.
        let hold = lock_manifest(&self.manifest).0.hold();
        #[cfg(feature = "testing")]
        at(BackupPoint::Held);
        // 3. A spare first (outside every lock; best effort), then the seal.
        self.wal_spare_step();
        let backup_ts = self.seal_for_backup()?;
        #[cfg(feature = "testing")]
        at(BackupPoint::Sealed);
        let held = hold.manifest();
        // 4. One listing: the segments from the one holding `min_replay_from + 1` through the
        // last one starting at or below `T` (the next one starts at `T + 1`).
        let start = hold.min_replay_from().next();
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
        for name in &chosen {
            let len = self.vfs.open_read(name)?.len()?;
            export(name, len, &mut report)?;
            report.wal_segments += 1;
        }
        dest.sync_dir()?;
        // 6. The manifest last.
        let name = manifest_name(held.n);
        let bytes = held
            .encode(dest.random_u64())
            .map_err(|rule| corrupted(&name, rule))?;
        created.push(name.clone());
        let mut file = dest.create(&name)?;
        file.append(&bytes)?;
        file.sync()?;
        dest.sync_dir()?;
        report.copied_bytes += bytes.len() as u64;
        // What the hold kept that the source no longer references.
        let current: HashSet<FileId> = {
            let (manifest, _rank) = lock_manifest(&self.manifest);
            manifest.current().files().map(|(_, f)| f.id).collect()
        };
        report.held_retired_bytes = held
            .files()
            .filter(|(_, f)| !current.contains(&f.id))
            .map(|(_, f)| f.len)
            .sum();
        // 7. The hold drops here.
        drop(hold);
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
        // Measurement: the anatomy reads the seal's hold apart from the installs (exit 8).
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
            .backup_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }
}
