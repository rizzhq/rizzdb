//! Durability for NexDB (ADR 0002, 0011, 0012, 0018): the `Vfs` I/O seam, a simulated file
//! system, the logical WAL, component files, manifests (format 2; format 1 read for the
//! upgrade), the checkpointer and recovery v2.

pub mod checkpoint;
pub mod codec;
pub mod components;
pub mod files;
pub mod history;
pub mod manifest;
pub mod meta;
pub mod probe;
pub mod record;
pub mod recovery;
pub mod sim;
pub mod state;
pub mod testing;
pub mod vfs;
pub mod wal;

pub use checkpoint::{CheckpointSource, Checkpointer, StateSource};
pub use history::CatalogHistory;
pub use meta::{DurableMeta, TableMeta};
pub use probe::{Phase, PhaseProbe};
pub use record::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};
pub use recovery::{InvalidRecordPolicy, RecoveryReport, Truncation};
pub use sim::{SimHold, SimHolds, SimVfs};
pub use state::{DurableState, TableState};
#[cfg(unix)]
pub use vfs::StdVfs;
pub use vfs::{Vfs, VfsFile, VfsReadFile};

use std::sync::Arc;

use nexdb_core::{Error, Result, Timestamp};

use crate::checkpoint::bootstrap;
use crate::recovery::recover_full_state;
use crate::wal::WalWriter;

/// Configuration of a [`Durable`] database.
#[derive(Clone, Debug)]
pub struct DurableConfig {
    /// WAL segment size in bytes.
    pub segment_size: u64,
    /// Test instrumentation; `None` in production.
    pub phase_probe: Option<PhaseProbe>,
    /// What recovery does with a WAL record that fails validation (default `Fail`; see
    /// [`InvalidRecordPolicy::StopBefore`] for the operator option, which loses commits).
    pub invalid_record: InvalidRecordPolicy,
}

impl Default for DurableConfig {
    fn default() -> Self {
        Self {
            segment_size: 64 * 1024 * 1024,
            phase_probe: None,
            invalid_record: InvalidRecordPolicy::Fail,
        }
    }
}

/// The WAL writer of a durable database and its row-free meta state (Phase 10 spec,
/// "Checkpoints from a pinned snapshot"). Checkpoints are written by a separate
/// [`Checkpointer`], which the caller locks on its own: the two touch disjoint files except
/// for cleanup, which deletes only rolled-over segments the writer never reopens.
///
/// [`Durable::commit`] checks only the meta rules ([`DurableMeta::validate`]); the row-level
/// rules are the caller's (ADR 0017 amendment 8) and are checked again by recovery, which fails
/// hard on a violating record.
pub struct Durable {
    meta: DurableMeta,
    wal: WalWriter,
    report: RecoveryReport,
}

impl Durable {
    /// Creates a database in an empty directory (or one holding only leftovers of an
    /// interrupted `create`): `<1>.sys` and `MANIFEST-1` in format 2 (Phase 13a exit criterion
    /// 1) and the first WAL segment.
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<(Durable, Checkpointer)> {
        let probe = config.phase_probe;
        let checkpointer = bootstrap(vfs.clone(), probe.clone())?;
        let wal =
            WalWriter::create(vfs, Timestamp::new(1), config.segment_size, None)?.with_probe(probe);
        let durable = Self {
            meta: DurableMeta::default(),
            wal,
            report: RecoveryReport::default(),
        };
        Ok((durable, checkpointer))
    }

    /// The durable layer of a recovered database: its meta state at the recovered
    /// `visible_ts`, the WAL writer on the fresh segment ([`recovery::finish`]) and the report.
    /// Recovery itself is driven by the caller (Phase 13a spec, "Recovery v2": the engine opens
    /// its authorities from the components; [`MirroredDurable::open`] uses a
    /// [`recovery::FullStateTarget`]).
    pub fn from_recovered(meta: DurableMeta, wal: WalWriter, report: RecoveryReport) -> Self {
        Self { meta, wal, report }
    }

    /// The meta state at the last committed record; also the header of a checkpoint at its
    /// `visible_ts`.
    pub fn meta(&self) -> &DurableMeta {
        &self.meta
    }

    /// Validates a record against the meta state, appends it durably, then applies it to the
    /// meta state. The caller assigns `commit_ts = meta().visible_ts + 1`.
    ///
    /// # Errors
    ///
    /// `Poisoned` after an earlier I/O failure, `InvalidRecord` naming the violated meta rule,
    /// or the WAL's append errors.
    pub fn commit(&mut self, record: &Record) -> Result<()> {
        if self.wal.poisoned() {
            return Err(Error::Poisoned);
        }
        self.meta
            .validate(record)
            .map_err(|reason| Error::InvalidRecord { reason })?;
        self.append_validated(record)
    }

    /// Appends a record that passed validation and applies it to the meta state.
    fn append_validated(&mut self, record: &Record) -> Result<()> {
        self.wal.append(record)?;
        self.meta.apply(record);
        Ok(())
    }

    /// Whether an earlier WAL failure poisoned the database (restart required).
    pub fn poisoned(&self) -> bool {
        self.wal.poisoned()
    }

    /// What the last recovery found (default after `create`).
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.report
    }

    /// Durations of the WAL's `sync_data` calls since open (measurement; Phase 10 spec,
    /// "Group commit decision").
    pub fn wal_sync_stats(&self) -> &wal::SyncStats {
        self.wal.sync_stats()
    }

    /// The last WAL append's sync duration and rollover (measurement; Phase 13b item 2a).
    pub fn wal_last_write(&self) -> wal::LastWrite {
        self.wal.last_write()
    }

    /// Encoded WAL frame bytes appended since open (Phase 13b: ADR 0018's "checkpoint
    /// frequency follows WAL volume").
    pub fn appended_bytes(&self) -> u64 {
        self.wal.appended_bytes()
    }

    /// The shared counter behind [`Durable::appended_bytes`], readable without the commit
    /// section.
    pub fn appended_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.wal.appended_counter()
    }
}

/// The P0 facade: [`Durable`], a full [`DurableState`] mirror and checkpoints written from the
/// mirror under the caller's lock, as full-state components for every table (no carry-forward:
/// it has no dirty tracking). Kept for `nexdb-log`'s own tests. It validates every record
/// against the full state, row-level rules included, before the append; recovery replays into
/// a [`recovery::FullStateTarget`].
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

    /// Opens and recovers an existing database of either manifest format with the full-state
    /// recovery driver (Phase 13a spec, "Recovery v2", with a [`recovery::FullStateTarget`]):
    /// every table's rows are loaded and the WAL replayed into them; a format 1 database is
    /// upgraded (re-persisted in format 2).
    ///
    /// # Errors
    ///
    /// The errors of [`recovery::plan`], [`recovery::replay`] and [`recovery::finish`].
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
        debug_assert_eq!(self.durable.meta.validate(&record), Ok(()));
        self.durable.append_validated(&record)?;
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
