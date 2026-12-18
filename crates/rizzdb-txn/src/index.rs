//! Bitmap indexes as synchronous representations on a persistent root (ADR-0008 as amended by
//! ADR-0016), and the index read paths of [`Txn`].
//!
//! Every commit applies to an attached index inside the commit section ([`IndexWriter`], a
//! [`SyncWriter`]): bits, the dirty set D and D's timestamp order are path-copied into the
//! writer's next [`IndexRoot`], published through the index's root cell as one `Arc`. Readers
//! load one root and hold no lock while they read it, so bitmaps and D always come from the same
//! commit (ADR-0008: atomic capture). A new, recovered or rebuilt index is built through the
//! lifecycle handover ([`IndexBuild`]).
//!
//! Invariants (ADR-0008): for every snapshot in coverage, every row whose visible
//! version has value `v` has its bit in `bitmaps[v]` (superset), and every row outside D has
//! exactly the bit of its visible value. The writer keeps per dirty row the codes it may have
//! bits for (`dirty_values`), so the per-row prune touches only the bits it removes.
//!
//! Locks: the index map is a leaf; readers take only the root cell (a leaf). The per-row prune
//! takes the index's maintenance mutex (GC by `try_lock`), reads its batch from a root and its
//! keep-sets from the authority outside every other lock, and installs under the commit section
//! (at most `work_batch` codes and [`PRUNE_INSTALL_CONTAINERS`] containers).

#[cfg(all(test, loom))]
use rizzdb_core::{IndexDef, IndexId, Row, RowId, TableId, Timestamp, Value};
#[cfg(all(test, loom))]
use rizzdb_log::{MutationOp, Record, RowMutation};

#[cfg(doc)]
use crate::txn::Txn;
#[cfg(all(test, loom))]
use rizzdb_index::rep::Root;
#[cfg(any(doc, all(test, loom)))]
use rizzdb_index::sync_rep::SyncWriter;
#[cfg(all(test, loom))]
use rizzdb_sync::locks::LockStats;
#[cfg(all(test, loom))]
use rizzdb_sync::sync::{Arc, Ordering};

mod maintain;
mod read;

pub(crate) use maintain::Indexes;
#[cfg(doc)]
pub(crate) use maintain::*;
pub(crate) use read::*;
#[cfg(feature = "testing")]
pub(crate) use rizzdb_index::check::*;
pub(crate) use rizzdb_index::keep::*;
pub use rizzdb_index::keep::{RetainedBatch, RetainedValues};
#[allow(unused_imports)]
pub(crate) use rizzdb_index::root::*;
pub use rizzdb_index::shared::*;
pub use rizzdb_index::source::*;
pub(crate) use rizzdb_index::writer::*;

// Legacy resident IndexWriter unit tests disabled once bitmap indexes use segments (ADR-0083).

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
pub(crate) mod loom_tests;
