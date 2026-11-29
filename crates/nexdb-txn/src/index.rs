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

use std::sync::atomic::AtomicUsize;

#[cfg(all(test, not(loom)))]
use std::collections::{BTreeMap, BTreeSet};

#[cfg(all(test, not(loom)))]
use nexdb_core::Error;
#[cfg(all(test, loom))]
use nexdb_core::IndexDef;
#[cfg(test)]
use nexdb_core::{IndexId, Row, RowId, TableId, Timestamp, Value};
#[cfg(all(test, not(loom)))]
use nexdb_log::CommitRecord;
#[cfg(test)]
use nexdb_log::{MutationOp, Record, RowMutation};

#[cfg(all(test, not(loom)))]
use crate::EngineInner;
#[cfg(all(test, not(loom), debug_assertions))]
use crate::authority::put_row;
#[cfg(all(test, not(loom)))]
use crate::handover::SyncBuild;
#[cfg(all(test, not(loom)))]
use crate::repr::RepId;
#[cfg(any(doc, all(test, loom)))]
use crate::synchronous::SyncWriter;
#[cfg(doc)]
use crate::txn::Txn;
#[cfg(all(test, not(loom)))]
use nexdb_base::locks::LockClass;
#[cfg(all(test, loom))]
use nexdb_base::locks::LockStats;
#[cfg(test)]
use nexdb_base::sync::{Arc, Ordering};
#[cfg(all(test, not(loom)))]
use nexdb_index::rep::Lifecycle;
#[cfg(test)]
use nexdb_index::rep::Root;

mod check;
mod keep;
mod maintain;
mod read;
mod source;
mod writer;

#[cfg(feature = "testing")]
pub(crate) use check::*;
pub(crate) use keep::*;
pub use keep::{RetainedBatch, RetainedValues};
pub(crate) use maintain::Indexes;
#[cfg(any(doc, feature = "testing"))]
pub(crate) use maintain::*;
pub(crate) use nexdb_index::codes::*;
pub(crate) use nexdb_index::root::*;
pub use nexdb_index::shared::*;
pub(crate) use read::*;
pub use source::*;
pub(crate) use writer::*;

fn bump(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests;

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
pub(crate) mod loom_tests;
