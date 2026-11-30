//! Bitmap indexes as synchronous representations on a persistent root (Phase 11 spec, "Index on
//! a persistent root"; ADR 0008 as amended by ADR 0016), and the index read paths of [`Txn`].
//!
//! Every commit applies to an attached index inside the commit section ([`IndexWriter`], a
//! [`SyncWriter`]): bits, the dirty set D and D's timestamp order are path-copied into the
//! writer's next [`IndexRoot`], published through the index's root cell as one `Arc`. Readers
//! load one root and hold no lock while they read it, so bitmaps and D always come from the same
//! commit (ADR 0008: atomic capture). A new, recovered or rebuilt index is built through the
//! lifecycle handover ([`IndexBuild`]).
//!
//! Invariants (ADR 0008, Phase 7c): for every snapshot in coverage, every row whose visible
//! version has value `v` has its bit in `bitmaps[v]` (superset), and every row outside D has
//! exactly the bit of its visible value. The writer keeps per dirty row the codes it may have
//! bits for (`dirty_values`), so the per-row prune touches only the bits it removes.
//!
//! Locks: the index map is a leaf; readers take only the root cell (a leaf). The per-row prune
//! takes the index's maintenance mutex (GC by `try_lock`), reads its batch from a root and its
//! keep-sets from the authority outside every other lock, and installs under the commit section
//! (at most `work_batch` codes and [`PRUNE_INSTALL_CONTAINERS`] containers).

#[cfg(all(test, not(loom)))]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(all(test, not(loom)))]
use std::sync::atomic::AtomicUsize;

#[cfg(all(test, not(loom)))]
use rizzdb_core::Error;
#[cfg(all(test, loom))]
use rizzdb_core::IndexDef;
#[cfg(test)]
use rizzdb_core::{IndexId, Row, RowId, TableId, Timestamp, Value};
#[cfg(all(test, not(loom)))]
use rizzdb_log::CommitRecord;
#[cfg(test)]
use rizzdb_log::{MutationOp, Record, RowMutation};

#[cfg(all(test, not(loom)))]
use crate::EngineInner;
#[cfg(all(test, not(loom)))]
use crate::handover::SyncBuild;
#[cfg(all(test, not(loom)))]
use crate::repr::RepId;
#[cfg(doc)]
use crate::txn::Txn;
#[cfg(all(test, not(loom)))]
use rizzdb_base::locks::LockClass;
#[cfg(all(test, loom))]
use rizzdb_base::locks::LockStats;
#[cfg(test)]
use rizzdb_base::sync::{Arc, Ordering};
#[cfg(all(test, not(loom)))]
use rizzdb_index::rep::Lifecycle;
#[cfg(test)]
use rizzdb_index::rep::Root;
#[cfg(any(doc, all(test, loom)))]
use rizzdb_index::sync_rep::SyncWriter;

mod maintain;
mod read;

pub(crate) use maintain::Indexes;
#[cfg(any(doc, all(test, not(loom))))]
pub(crate) use maintain::*;
pub(crate) use read::*;
#[cfg(feature = "testing")]
pub(crate) use rizzdb_index::check::*;
pub(crate) use rizzdb_index::keep::*;
pub use rizzdb_index::keep::{RetainedBatch, RetainedValues};
pub(crate) use rizzdb_index::root::*;
pub use rizzdb_index::shared::*;
pub use rizzdb_index::source::*;
pub(crate) use rizzdb_index::writer::*;

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests;

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
pub(crate) mod loom_tests;
