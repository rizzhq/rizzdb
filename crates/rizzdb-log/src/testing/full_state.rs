//! The full-state writer path and `MirroredDurable` (Phase 19 spec, exit 2): test support that
//! drives `rizzdb-log`'s own recovery tests (the crash loops, `ManifestMissing`, replay gaps, the
//! lease and cleanup cases). The engine does not use it: its checkpoints carry components
//! forward and write only dirty ones.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{Error, Result, RowChunk, RowId, TableId};

use crate::checkpoint::{CheckpointSource, Checkpointer};
use crate::components::{TableFileHeader, TableFileWriter, write_system_file};
use crate::files::{FILE_ID_LEASE, FileId, FileKind, FileRef, corrupted, file_name};
use crate::history::CatalogHistory;
use crate::manifest::{
    DerivedState, FullStateEntry, ManifestV2, RepKey, SystemEntry, TableComponent,
};
use crate::meta::DurableMeta;
use crate::probe::{Phase, PhaseProbe, mark};
use crate::recovery::{
    FullStateTarget, InvalidRecordPolicy, RecoveryReport, extend_lease_before_replay, finish, plan,
    replay,
};
use crate::state::DurableState;
use crate::vfs::Vfs;
use crate::wal::WalWriter;
use crate::{Durable, DurableConfig, Record};

/// Rows per chunk when a [`DurableState`] is the source.
#[doc(hidden)]
pub const STATE_CHUNK_ROWS: usize = 1024;

/// A [`DurableState`] as a checkpoint source, at most `max_rows` rows per chunk.
#[doc(hidden)]
#[derive(Debug)]
pub struct StateSource<'a> {
    state: &'a DurableState,
    max_rows: usize,
}

impl<'a> StateSource<'a> {
    /// A source of `state` in chunks of [`STATE_CHUNK_ROWS`] rows.
    pub fn new(state: &'a DurableState) -> Self {
        Self::with_chunk_rows(state, STATE_CHUNK_ROWS)
    }

    /// A source of `state` in chunks of `max_rows` rows (at least 1).
    pub fn with_chunk_rows(state: &'a DurableState, max_rows: usize) -> Self {
        Self {
            state,
            max_rows: max_rows.max(1),
        }
    }
}

impl CheckpointSource for StateSource<'_> {
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk> {
        let rows = &self
            .state
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?
            .rows;
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut chunk = RowChunk::default();
        for (id, (ts, row)) in rows.range((lower, Bound::Unbounded)) {
            if chunk.rows.len() == self.max_rows {
                chunk.resume_after = chunk.rows.last().map(|(id, _, _)| *id);
                break;
            }
            chunk.rows.push((*id, *ts, row.clone()));
        }
        Ok(chunk)
    }
}

impl CheckpointSource for DurableState {
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk> {
        StateSource::new(self).next_chunk(table, after)
    }
}

/// The component file encoders the full-state wrappers ([`Checkpointer::write_from_with`]) use:
/// the system file codec and the streaming table writer (Phase 13a item 2), or synthetic
/// writers in tests. Each method creates the id-named file `id` in place, writes it completely
/// and syncs it (not the directory: the wrapper syncs it once), returning its reference.
#[doc(hidden)]
pub trait FullStateFiles {
    /// Writes the system file `id` for `header`: the catalog history of `header`,
    /// `replay_from = header.visible_ts` and `header.next_txn_id`.
    fn write_system(&mut self, vfs: &dyn Vfs, id: FileId, header: &DurableMeta) -> Result<FileRef>;

    /// Writes the full-state file `id` of `table` with `written_at = header.visible_ts`, its
    /// rows read from `source` in chunks. A broken chunk contract fails with
    /// `CheckpointCorrupted` naming the file. Returns the reference and the largest buffer
    /// the writer held.
    fn write_table(
        &mut self,
        vfs: &dyn Vfs,
        id: FileId,
        header: &DurableMeta,
        table: TableId,
        source: &mut dyn CheckpointSource,
    ) -> Result<(FileRef, usize)>;
}

/// The real component encoders (Phase 13a item 2's codecs): the system file from the catalog
/// history of the header ([`CatalogHistory::from_meta`]) and the streaming [`TableFileWriter`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ComponentFileWriters;

impl FullStateFiles for ComponentFileWriters {
    fn write_system(&mut self, vfs: &dyn Vfs, id: FileId, header: &DurableMeta) -> Result<FileRef> {
        let history = CatalogHistory::from_meta(header)
            .map_err(|e| corrupted(&file_name(id, FileKind::System), e))?;
        write_system_file(vfs, id, header.visible_ts, header.next_txn_id, &history)
    }

    fn write_table(
        &mut self,
        vfs: &dyn Vfs,
        id: FileId,
        header: &DurableMeta,
        table: TableId,
        source: &mut dyn CheckpointSource,
    ) -> Result<(FileRef, usize)> {
        let meta = header
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?;
        let mut writer = TableFileWriter::new(
            vfs,
            id,
            TableFileHeader {
                table,
                created_at: meta.created_at,
                written_at: header.visible_ts,
                next_sequence: meta.next_sequence,
            },
        )?;
        writer.push_all(|after| source.next_chunk(table, after))?;
        let buffered = writer.max_buffered();
        Ok((writer.finish()?, buffered))
    }
}

/// The full-state writer path (test support, Phase 19 spec exit 2).
impl Checkpointer {
    /// [`Checkpointer::write_from`] with `state` as both the header and the source.
    #[doc(hidden)]
    pub fn write(&mut self, state: &DurableState) -> Result<bool> {
        self.write_with(state, &mut ComponentFileWriters)
    }

    /// [`Checkpointer::write`] with the given component encoders (tests).
    #[doc(hidden)]
    pub fn write_with(
        &mut self,
        state: &DurableState,
        files: &mut dyn FullStateFiles,
    ) -> Result<bool> {
        self.write_from_with(&state.meta(), &mut StateSource::new(state), files)
    }

    /// The full-state wrapper with the real component encoders ([`ComponentFileWriters`]); see
    /// [`Checkpointer::write_from_with`].
    ///
    /// # Errors
    ///
    /// As [`Checkpointer::write_from_with`].
    #[doc(hidden)]
    pub fn write_from(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
    ) -> Result<bool> {
        self.write_from_with(header, source, &mut ComponentFileWriters)
    }

    /// The full-state wrapper (`MirroredDurable`; Phase 13a spec): writes a system
    /// file and one full-state file for **every** table of `header` (no carry-forward), syncs
    /// the directory, and installs a manifest of full-state components at `header.visible_ts`
    /// with a `rebuild-required` derived entry per bitmap index. Then retires the files
    /// the previous manifest referenced. Returns `false` without doing anything if every
    /// component of the current manifest is already at `header.visible_ts`. The caller runs
    /// [`Checkpointer::cleanup`] afterwards.
    ///
    /// # Errors
    ///
    /// The writers' and the install's errors; the files this attempt created are retired (the
    /// checkpointer keeps the ones a possibly surviving manifest references) and the previous
    /// manifest stays in force.
    #[doc(hidden)]
    pub fn write_from_with(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
        files: &mut dyn FullStateFiles,
    ) -> Result<bool> {
        let ts = header.visible_ts;
        // A no-op only if every component is at `ts` (a lagging table's records above its
        // `replay_from` are in the WAL alone, code review of item 4).
        if self.current().checkpoint_ts == ts && self.current().min_replay_from() == ts {
            return Ok(false);
        }
        mark(self.probe(), Phase::CheckpointWrite);
        let mut created = Vec::new();
        let installed = self
            .write_components(header, source, files, &mut created)
            .and_then(|next| self.install(next));
        match installed {
            Ok(outcome) => self.retire_queue().retire_all(outcome.unreferenced),
            Err(e) => {
                self.retire_queue().retire_all(created);
                return Err(e);
            }
        }
        Ok(true)
    }

    fn write_components(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
        files: &mut dyn FullStateFiles,
        created: &mut Vec<(FileId, FileKind)>,
    ) -> Result<ManifestV2> {
        let ts = header.visible_ts;
        let vfs = self.vfs().clone();
        let id = self.allocate()?;
        created.push((id, FileKind::System));
        let system = files.write_system(vfs.as_ref(), id, header)?;
        let mut tables = BTreeMap::new();
        for (&table, meta) in &header.tables {
            let id = self.allocate()?;
            created.push((id, FileKind::Table));
            let (file, buffered) = files.write_table(vfs.as_ref(), id, header, table, source)?;
            self.note_buffered(buffered);
            let entry = FullStateEntry {
                table,
                replay_from: ts,
                next_sequence: meta.next_sequence,
                file: Some(file),
            };
            tables.insert(table, TableComponent::FullState(entry));
        }
        vfs.sync_dir()?;
        let derived = header
            .bitmap_indexes()
            .map(|(&id, _)| RepKey::Index(id))
            .map(|key| (key, DerivedState::RebuildRequired))
            .collect();
        Ok(ManifestV2 {
            n: 0,
            checkpoint_ts: ts,
            next_file_id: self.current().next_file_id,
            system: SystemEntry {
                replay_from: ts,
                file: Some(system),
            },
            tables,
            derived,
        })
    }
}

/// The full-state facade: [`Durable`], a full [`DurableState`] mirror and checkpoints written
/// from the mirror under the caller's lock, as full-state components for every table (no
/// carry-forward: it has no dirty tracking). Kept for `rizzdb-log`'s own tests. It validates
/// every record against the full state, row-level rules included, before the append; recovery
/// replays into a [`FullStateTarget`].
#[doc(hidden)]
pub struct MirroredDurable {
    durable: Durable,
    checkpointer: Checkpointer,
    state: DurableState,
}

impl MirroredDurable {
    /// Creates a database in an empty directory (see [`Durable::create`]).
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Self> {
        let (durable, checkpointer) = Durable::create(vfs, config)?;
        Ok(Self {
            durable,
            checkpointer,
            state: DurableState::default(),
        })
    }

    /// Opens and recovers an existing database with the full-state recovery driver (Phase 13a
    /// spec, "Recovery v2", with a [`FullStateTarget`]): every table's rows are loaded and the
    /// WAL replayed into them.
    ///
    /// # Errors
    ///
    /// The errors of [`plan`], [`replay`] and [`finish`].
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Self> {
        let r = recover_full_state(
            &vfs,
            config.segment_size,
            config.invalid_record,
            config.phase_probe.as_ref(),
        )?;
        Ok(Self {
            durable: Durable::from_recovered(r.meta, r.wal, r.report),
            checkpointer: r.checkpointer,
            state: r.state,
        })
    }

    /// The checkpointer (tests: its current manifest).
    pub fn checkpointer(&self) -> &Checkpointer {
        &self.checkpointer
    }

    /// The row-free durable layer, its checkpointer and the mirror, separated (tests: commit a
    /// record that only the meta rules check).
    pub fn into_parts(self) -> (Durable, Checkpointer, DurableState) {
        (self.durable, self.checkpointer, self.state)
    }

    /// The durable state.
    pub fn state(&self) -> &DurableState {
        &self.state
    }

    /// The meta state (equal to `state().meta()`).
    pub fn meta(&self) -> &DurableMeta {
        self.durable.meta()
    }

    /// Validates a record against the full state, appends it durably, then applies it. The
    /// caller assigns `commit_ts = state().visible_ts + 1`.
    pub fn commit(&mut self, record: Record) -> Result<()> {
        if self.durable.poisoned() {
            return Err(Error::Poisoned);
        }
        self.state
            .validate(&record)
            .map_err(|reason| Error::InvalidRecord { reason })?;
        // The full rules include the meta rules.
        debug_assert_eq!(self.durable.meta().validate(&record), Ok(()));
        self.durable.append_validated(&record)?;
        self.durable.sync_point()?.sync()?;
        self.state.apply(&record);
        Ok(())
    }

    /// Writes a checkpoint at `visible_ts` and deletes files it makes obsolete.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.checkpoint_rows().map(|_| ())
    }

    /// [`MirroredDurable::checkpoint`], returning the number of rows written (0 when nothing
    /// changed since the last checkpoint): the work done under the caller's commit lock (ADR
    /// 0019).
    pub fn checkpoint_rows(&mut self) -> Result<usize> {
        if self.durable.poisoned() {
            return Err(Error::Poisoned);
        }
        let header = self.durable.meta();
        if self
            .checkpointer
            .write_from(header, &mut StateSource::new(&self.state))?
        {
            self.checkpointer.cleanup();
            return Ok(self.state.tables.values().map(|t| t.rows.len()).sum());
        }
        Ok(0)
    }

    /// Whether an earlier WAL failure poisoned the database.
    pub fn poisoned(&self) -> bool {
        self.durable.poisoned()
    }

    /// What the last recovery found (default after `create`).
    pub fn recovery_report(&self) -> &RecoveryReport {
        self.durable.recovery_report()
    }
}

/// The result of [`recover_full_state`].
#[doc(hidden)]
pub struct FullRecovery {
    /// The recovered state, rows included.
    pub state: DurableState,
    /// Its meta state.
    pub meta: DurableMeta,
    /// The checkpointer the process continues with.
    pub checkpointer: Checkpointer,
    /// The WAL writer on the fresh segment.
    pub wal: WalWriter,
    /// What recovery found and did.
    pub report: RecoveryReport,
}

/// The full-state recovery driver of [`MirroredDurable`] (the steps of the Phase 13a spec with
/// a [`FullStateTarget`]): plan, open, pre-replay lease, replay, re-persist through
/// [`Checkpointer::write`] if anything was replayed, the tail was torn or the recovery was
/// truncated (after a torn tail, a lease extension if that write was a no-op and no manifest
/// of this process is current: Phase 30a item 4), then [`finish`].
///
/// # Errors
///
/// The errors of [`plan`], [`replay`] and [`finish`], and the re-persist's.
#[doc(hidden)]
pub fn recover_full_state(
    vfs: &Arc<dyn Vfs>,
    segment_size: u64,
    policy: InvalidRecordPolicy,
    probe: Option<&PhaseProbe>,
) -> Result<FullRecovery> {
    mark(probe, Phase::RecoveryRead);
    let mut plan = plan(vfs)?;
    let mut checkpointer = plan.checkpointer(vfs.clone());
    let mut target = FullStateTarget::open(&mut plan, vfs.as_ref())?;
    let leased = extend_lease_before_replay(&plan, &mut checkpointer, None)?;
    let replayed = replay(vfs.as_ref(), &mut plan, &mut target, policy)?;
    let state = target.into_state(&replayed);

    mark(probe, Phase::RecoveryRepersist);
    let needed = replayed.replayed > 0 || replayed.torn_tail || replayed.truncated.is_some();
    let checkpointed = needed && checkpointer.write(&state)?;
    plan.report.checkpointed = checkpointed;
    // Phase 30a item 4: after a torn tail a no-op write leaves the loaded manifest, which is
    // not known durable; if a later crash lost it, recovery would fall back to an older one
    // that needs the torn segment, by then not the last one and refused as corrupted. A lease
    // extension installs the same state durably (`finish` requires it), as the engine's
    // recovery always installs one.
    let reinstalled = replayed.torn_tail && !checkpointer.is_durable();
    if reinstalled {
        checkpointer.extend_lease(FILE_ID_LEASE)?;
    }
    mark(probe, Phase::RecoveryRepersist);

    checkpointer.set_probe(probe.cloned());
    let (wal, report) = finish(
        vfs,
        plan,
        &replayed,
        &mut checkpointer,
        segment_size,
        false,
        leased || checkpointed || reinstalled,
    )?;
    Ok(FullRecovery {
        meta: replayed.meta,
        state,
        checkpointer,
        wal: wal.with_probe(probe.cloned()),
        report,
    })
}
