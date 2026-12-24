//! The ordered-index trees: their states, the backfill and its install.

use std::collections::HashSet;

use rizzdb_core::{Error, Result, Timestamp};
use rizzdb_log::Checkpointer;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{IndexTreeState, RunRef};
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::{LEVELS, MergeCursor, Origin, RunValue, Tree};

use crate::authority::{ComponentEdit, TableComponent, lock_manifest};

use super::{LsmAuthority, std_lock};

impl LsmAuthority {
    /// The attached ordered indexes and their tree states, by id.
    pub(super) fn index_list(&self) -> Vec<(rizzdb_core::IndexId, IndexTreeState)> {
        std_lock(&self.index_states)
            .iter()
            .map(|(i, s)| (*i, *s))
            .collect()
    }

    /// Whether `tree` is an index tree in `Building` (ADR-0030 decision 3).
    pub(super) fn index_building(&self, tree: Tree) -> bool {
        match tree {
            Tree::Index(i) => {
                std_lock(&self.index_states).get(&i) == Some(&IndexTreeState::Building)
            }
            Tree::Rows => false,
        }
    }

    /// Writes `entries` (ADR-0030 decision 3; sorted, distinct keys, each with its
    /// owner) of index `index` as runs of entries at `t0`: one temporary run (`split = false`,
    /// an unsynced spill never registered in the manifest), or final synced runs closed at
    /// `run_target_bytes` (`split = true`, synced along with the directory). Every file created
    /// is in `files` (retired by the caller on an error, or once merged).
    ///
    /// # Errors
    ///
    /// `Io` from the writes or the id allocation.
    pub fn backfill_write(
        &self,
        index: rizzdb_core::IndexId,
        t0: Timestamp,
        entries: &mut dyn Iterator<Item = Result<(Box<[u8]>, u64)>>,
        split: bool,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        let tree = Tree::Index(index);
        let schema = self.schema();
        let options = self.tuning_options(Origin::Backfill, &BlockFormat::Entries);
        let target = self.config.compaction().run_target_bytes.max(1);
        let mut out = Vec::new();
        let mut writer: Option<rizzdb_lsm::RunWriter> = None;
        for e in entries {
            let (key, owner) = e?;
            if writer.is_none() {
                let id = Self::allocate(manifest)?;
                files.push(id);
                writer = Some(rizzdb_lsm::RunWriter::new(
                    &*self.env.vfs,
                    id,
                    tree,
                    self.def.id,
                    schema.slot_count(),
                    options.clone(),
                )?);
            }
            let w = writer.as_mut().expect("created above");
            w.push(&key, t0, Some(&owner.to_le_bytes()))?;
            if split && w.bytes() >= target {
                out.push(writer.take().expect("open").finish()?);
            }
        }
        if let Some(w) = writer {
            out.push(if split {
                w.finish()?
            } else {
                w.finish_unsynced()?
            });
        }
        if split && !out.is_empty() {
            self.env.vfs.sync_dir()?;
        }
        Ok(out)
    }

    /// Like [`Self::backfill_write`], reading sorted keys directly from a contiguous byte arena
    /// `bytes` indexed by `(offset, len, owner)` entries with zero per-entry heap allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn backfill_write_arena(
        &self,
        index: rizzdb_core::IndexId,
        t0: Timestamp,
        bytes: &[u8],
        entries: &[(u32, u32, u64)],
        split: bool,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        let tree = Tree::Index(index);
        let schema = self.schema();
        let options = self.tuning_options(Origin::Backfill, &BlockFormat::Entries);
        let target = self.config.compaction().run_target_bytes.max(1);
        let mut out = Vec::new();
        let mut writer: Option<rizzdb_lsm::RunWriter> = None;
        for &(off, len, owner) in entries {
            let key = &bytes[off as usize..off as usize + len as usize];
            if writer.is_none() {
                let id = Self::allocate(manifest)?;
                files.push(id);
                writer = Some(rizzdb_lsm::RunWriter::new(
                    &*self.env.vfs,
                    id,
                    tree,
                    self.def.id,
                    schema.slot_count(),
                    options.clone(),
                )?);
            }
            let w = writer.as_mut().expect("created above");
            w.push(key, t0, Some(&owner.to_le_bytes()))?;
            if split && w.bytes() >= target {
                out.push(writer.take().expect("open").finish()?);
            }
        }
        if let Some(w) = writer {
            out.push(if split {
                w.finish()?
            } else {
                w.finish_unsynced()?
            });
        }
        if split && !out.is_empty() {
            self.env.vfs.sync_dir()?;
        }
        Ok(out)
    }

    /// The entries of temporary backfill runs `spills` of index `index`, merged in
    /// key order (one block resident per run).
    ///
    /// # Errors
    ///
    /// A run's open or block read errors.
    pub fn backfill_merge(
        &self,
        index: rizzdb_core::IndexId,
        spills: &[RunRef],
    ) -> Result<crate::table::BackfillEntries> {
        let tree = Tree::Index(index);
        // Without the environment's retire hook: the builder retires the temporary runs once.
        let handles = spills
            .iter()
            .map(|r| {
                rizzdb_lsm::RunHandle::open_format(
                    &*self.env.vfs,
                    r,
                    tree,
                    self.def.id,
                    &BlockFormat::Entries,
                )
                .map(|h| std::sync::Arc::new(h.with_files(self.env.files.clone())))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut cursor = MergeCursor::over_runs(&handles, &[])?;
        Ok(Box::new(std::iter::from_fn(move || {
            let e = cursor.entry()?;
            let item = match e.value() {
                Some(RunValue::Owner(o)) => Ok((Box::<[u8]>::from(e.key), *o)),
                _ => Err(Error::StorageCorrupted {
                    file: "backfill".to_owned(),
                    offset: 0,
                    reason: "a backfill entry without its owner".to_owned(),
                }),
            };
            if let Err(err) = cursor.advance() {
                return Some(Err(err));
            }
            Some(item)
        })))
    }

    /// Installs index `index`'s backfill `runs` (ADR-0030 decision 3, build step 4)
    /// as its tree's last level and its state `Backfilled`, in one manifest edit. `Ok(false)`
    /// (nothing changed) while the table has no entry, its `replay_from` is below `t0` (the
    /// runs' timestamp; a flush or checkpoint raises it) or the tree is not in the entry yet.
    ///
    /// # Errors
    ///
    /// A run's open, or the install's errors.
    pub fn install_backfill(
        &self,
        index: rizzdb_core::IndexId,
        t0: Timestamp,
        runs: &[RunRef],
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        let tree = Tree::Index(index);
        let ready = |m: &Checkpointer| {
            matches!(
                m.current().tables.get(&self.def.id),
                Some(TableComponent::Lsm(e)) if e.replay_from >= t0 && e.index_state(index).is_some()
            )
        };
        // Checked before the runs are opened: a dropped handle of an uninstalled run retires
        // (deletes) its file. Once true it stays true (`replay_from` only rises, and the
        // entry lists the tree from then on).
        if !ready(&lock_manifest(manifest).0) {
            return Ok(false);
        }
        // On an error every run is retired here, once: an opened one by its handle's drop, the
        // others explicitly (as `install_flush`; review of 6b/7a, 5).
        let mut handles = Vec::new();
        for r in runs {
            match self
                .env
                .open_run(r, tree, self.def.id, &BlockFormat::Entries)
            {
                Ok(h) => handles.push(h),
                Err(e) => {
                    let opened: HashSet<FileId> = handles.iter().map(|h| h.id()).collect();
                    self.retire(
                        runs.iter()
                            .map(|r| r.file.id)
                            .filter(|f| !opened.contains(f)),
                    );
                    return Err(e);
                }
            }
        }
        let (mut m, _rank) = lock_manifest(manifest);
        // Review of 8, 7b, 9 (M1): an index dropped since the build began installs nothing;
        // the runs' handles drop here and retire them. Check before `debug_assert!(ready(&m))`
        // because a concurrent `DROP INDEX` + flush removes the tree from the manifest entry.
        if !std_lock(&self.index_states).contains_key(&index) {
            drop(m);
            drop(handles);
            return Err(Error::UnknownIndex { index });
        }
        debug_assert!(ready(&m), "an install's preconditions stay true");
        let edit = ComponentEdit::InstallBackfill {
            index,
            runs: runs.to_vec(),
        };
        let entry = self.install_edit(&mut m, &edit)?;
        if let Some(st) = std_lock(&self.index_states).get_mut(&index) {
            *st = IndexTreeState::Backfilled;
        }
        self.installed_locked(&entry, &handles, None);
        drop(m);
        Ok(true)
    }

    /// Retires backfill files (temporary runs, or outputs of a failed attempt).
    pub fn retire_files(&self, ids: &[FileId]) {
        self.retire(ids.iter().copied());
    }

    /// The attached ordered indexes' trees, by id.
    pub(super) fn index_trees(&self) -> Vec<Tree> {
        std_lock(&self.index_states)
            .keys()
            .map(|i| Tree::Index(*i))
            .collect()
    }

    /// Number of ordered-index trees currently attached to this table.
    pub fn index_tree_count(&self) -> usize {
        std_lock(&self.index_states).len()
    }

    /// Bytes of index `index`'s tree above its last level (`None`: no such tree).
    pub fn index_upper_bytes(&self, index: rizzdb_core::IndexId) -> Option<u64> {
        let root = self.load();
        let levels = root.version.get(Tree::Index(index))?;
        Some((0..LEVELS - 1).map(|l| levels.level_bytes(l)).sum())
    }
}
