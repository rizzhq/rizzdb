//! Durability for NexDB (ADR 0002, 0011, 0012): the `Vfs` I/O seam, a simulated file system,
//! the logical WAL, checkpoints, manifests and recovery.

pub mod checkpoint;
pub mod codec;
pub mod probe;
pub mod record;
pub mod sim;
pub mod state;
pub mod vfs;
pub mod wal;

pub use probe::{Phase, PhaseProbe};
pub use record::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};
pub use sim::SimVfs;
pub use state::{DurableState, TableState};
pub use vfs::{StdVfs, Vfs, VfsFile};
