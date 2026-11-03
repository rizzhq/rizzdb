//! Durability for NexDB (ADR 0002, 0011, 0012): the `Vfs` I/O seam, a simulated file system,
//! the logical WAL, checkpoints, manifests and recovery.

pub mod checkpoint;
pub mod codec;
pub mod components;
pub mod files;
pub mod history;
pub mod manifest;
pub mod meta;
pub mod probe;
pub mod record;
mod recovery;
pub mod sim;
pub mod state;
pub mod vfs;
pub mod wal;

pub use checkpoint::{CheckpointSource, Checkpointer, StateSource};
pub use history::CatalogHistory;
pub use meta::{DurableMeta, TableMeta};
pub use probe::{Phase, PhaseProbe};
pub use record::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};
pub use recovery::RecoveryReport;
pub use sim::SimVfs;
pub use state::{DurableState, TableState};
#[cfg(unix)]
pub use vfs::StdVfs;
pub use vfs::{Vfs, VfsFile, VfsReadFile};

use std::sync::Arc;

use nexdb_core::{Error, Result, Timestamp};

use crate::checkpoint::bootstrap;
use crate::wal::WalWriter;

/// Configuration of a [`Durable`] database.
#[derive(Clone, Debug)]
pub struct DurableConfig {
    /// WAL segment size in bytes.
    pub segment_size: u64,
    /// Test instrumentation; `None` in production.
    pub phase_probe: Option<PhaseProbe>,
}

impl Default for DurableConfig {
    fn default() -> Self {
        Self {
            segment_size: 64 * 1024 * 1024,
            phase_probe: None,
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

/// A recovered database: the WAL writer, the checkpointer, and the recovered full state, which
/// is handed over once (the caller builds its row store from it and drops it).
pub struct Opened {
    /// WAL writer and meta state.
    pub durable: Durable,
    /// The checkpointer, based on the manifest recovery chose or wrote.
    pub checkpointer: Checkpointer,
    /// The recovered state at `durable.meta().visible_ts`.
    pub state: DurableState,
}

impl Durable {
    /// Creates a database in an empty directory (or one holding only leftovers of an
    /// interrupted `create`).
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

    /// Opens and recovers an existing database (Phase 1 recovery, unchanged).
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Opened> {
        let r = recovery::recover(vfs, config.segment_size, config.phase_probe)?;
        let durable = Self {
            meta: r.state.meta(),
            wal: r.wal,
            report: r.report,
        };
        Ok(Opened {
            durable,
            checkpointer: r.checkpointer,
            state: r.state,
        })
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
}

/// The P0 facade: [`Durable`], a full [`DurableState`] mirror and checkpoints written from the
/// mirror under the caller's lock. Kept for `nexdb-log`'s own tests and as the reference of the
/// checkpoint byte-equality test (Phase 10 spec). It validates every record against the full
/// state, row-level rules included, before the append.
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

    /// Opens and recovers an existing database (see [`Durable::open`]).
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Self> {
        let Opened {
            durable,
            checkpointer,
            state,
        } = Durable::open(vfs, config)?;
        Ok(Self {
            durable,
            checkpointer,
            state,
        })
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
