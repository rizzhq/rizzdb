//! Durability for NexDB (ADR 0002, 0011, 0012): the `Vfs` I/O seam, a simulated file system,
//! the logical WAL, checkpoints, manifests and recovery.

pub mod checkpoint;
pub mod codec;
pub mod probe;
pub mod record;
mod recovery;
pub mod sim;
pub mod state;
pub mod vfs;
pub mod wal;

pub use probe::{Phase, PhaseProbe};
pub use record::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};
pub use recovery::RecoveryReport;
pub use sim::SimVfs;
pub use state::{DurableState, TableState};
pub use vfs::{StdVfs, Vfs, VfsFile};

use std::sync::Arc;

use nexdb_core::{Error, Result, Timestamp};

use crate::checkpoint::{Checkpointer, bootstrap};
use crate::probe::mark;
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

/// The durable layer: validated records in, durable state out (Phase 1 spec, "Durable facade").
pub struct Durable {
    state: DurableState,
    wal: WalWriter,
    checkpointer: Checkpointer,
    report: RecoveryReport,
}

impl Durable {
    /// Creates a database in an empty directory (or one holding only leftovers of an
    /// interrupted `create`).
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Self> {
        let probe = config.phase_probe;
        let checkpointer = bootstrap(vfs.clone(), probe.clone())?;
        let wal = WalWriter::create(vfs, Timestamp::new(1), config.segment_size, None)?
            .with_probe(probe.clone());
        mark(probe.as_ref(), Phase::Idle);
        Ok(Self {
            state: DurableState::default(),
            wal,
            checkpointer,
            report: RecoveryReport::default(),
        })
    }

    /// Opens and recovers an existing database.
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Self> {
        let r = recovery::recover(vfs, config.segment_size, config.phase_probe)?;
        Ok(Self {
            state: r.state,
            wal: r.wal,
            checkpointer: r.checkpointer,
            report: r.report,
        })
    }

    /// The durable state.
    pub fn state(&self) -> &DurableState {
        &self.state
    }

    /// Validates a record, appends it durably, then applies it. The caller assigns
    /// `commit_ts = state().visible_ts + 1`.
    pub fn commit(&mut self, record: Record) -> Result<()> {
        if self.wal.poisoned() {
            return Err(Error::Poisoned);
        }
        self.state
            .validate(&record)
            .map_err(|reason| Error::InvalidRecord { reason })?;
        self.wal.append(&record)?;
        self.state.apply(&record);
        Ok(())
    }

    /// Writes a checkpoint at `visible_ts` and deletes files it makes obsolete.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.wal.poisoned() {
            return Err(Error::Poisoned);
        }
        if self.checkpointer.write(&self.state)? {
            self.checkpointer.cleanup();
        }
        Ok(())
    }

    /// What the last recovery found (default after `create`).
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.report
    }
}
