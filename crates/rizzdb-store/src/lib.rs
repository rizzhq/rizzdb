//! Table storage authorities for RizzDB (`docs/internals/storage-and-wal.md`, `docs/internals/storage-and-wal.md`):
//!
//! - The narrowed storage traits ([`TableReader`], [`ApplySink`], [`DurableComponent`], [`Gc`],
//!   [`TableProbe`]) and shared mutation/checkpoint types ([`authority`]).
//! - The production LSM row/column/index storage authority ([`lsm::LsmAuthority`],
//!   [`lsm::LsmEnv`], [`lsm::LsmConfig`], [`lsm::RowStorage`]).
//! - Shared blob catalog and row-blob helpers ([`blobs`]), commit-section `Vfs` checker
//!   ([`checked_vfs`]), chunked read cursors ([`chunked`]), and storage stats ([`stats`]).
//! - Under `feature = "testing"` only: the in-memory reference oracle (`reference::RefAuthority`)
//!   and `RowStorage::Reference`.

pub mod authority;
pub mod blobs;
pub mod checked_vfs;
pub mod chunked;
pub mod lsm;
#[cfg(feature = "testing")]
pub mod reference;
pub mod stats;
pub mod table;

pub use authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, FullStateEntry, IndexDelta,
    ManifestGuard, ManifestMutex, Prev, RetainedBatch, RetainedValues, TableComponent,
    assert_outside_commit_section, lock_manifest, put_row, retained_cost,
};
#[cfg(feature = "testing")]
pub use authority::{FullStateDurability, write_full_state};
pub use lsm::{
    BulkEncoderPool, BulkLoadRuns, ChunkedL0Builder, CompactStep, FlushStep, LsmAuthority,
    LsmConfig, LsmEnv, LsmEnvConfig, LsmStatus, MemMerge, MemtableOverride, RowCache, RowStorage,
    STORAGE_VAR, StorageView, lsm_tiny, retry_after,
};
#[cfg(feature = "testing")]
pub use lsm::{InstallHook, with_merge_all_scan};
pub use stats::{GcStats, LsmStats, PruneStep, StorageCounters, StorageProgress};
pub use table::{
    ApplySink, BackfillEntries, ChunkedRead, DurableComponent, EstimateRequest, Fetched, Gc,
    IndexChunk, Projection, ReadCache, ReadChunk, RowIdRange, ScanDir, ScanRequest, TableProbe,
    TableReader, TableReaderExt, read_all, scan_chunk,
};
#[cfg(feature = "testing")]
pub use table::{SinkCalls, latest_rows};
