//! The LSM row store of RizzDB (ADR-0014): key encodings, an in-house XXH64 and Bloom filter,
//! the run file format with its writer and reader, the block cache and the key log (the key
//! tree's memtable), levels and versions, read and merge iterators, flushes and leveled
//! compaction. The crate knows no transactions, locks or pins: it reads immutable files and
//! memtable roots and writes files; the authority in `rizzdb-txn` owns publication and horizons.
//!
//! [`memtable`] is the delta log (docs/internals/mvcc-and-transactions.md), the row tree's memtable of every LSM table.
//! [`colscan`] is the table-columns scan of an LSM table.

pub mod bloom;
pub mod cache;
pub mod colblock;
pub mod colscan;
pub mod compact;
pub mod decode_sink;
pub mod encoding;
pub mod files;
pub mod flush;
pub mod fsst;
pub mod group;
pub mod hash;
pub mod iter;
pub mod key;
pub mod keylog;
pub mod lz4;
pub mod memtable;
pub mod run;
pub mod scan_stats;
pub mod slab_cache;
mod sum;
#[cfg(kani)]
mod verify_kani;
pub mod version;

pub use bloom::{BloomDecodeError, BloomFilter, key_hash};
pub use cache::{BlockCache, CacheStats};
pub use colblock::ZoneDecodeError;
pub use compact::{
    Compaction, CompactionConfig, CompactionKind, CompactionOutput, CompactionPlan, Level0Rule,
    Picker, TreeActivity,
};
pub use decode_sink::DecodeBudgetError;
pub use encoding::{ColumnDecodeError, ForDecodeError, TsDecodeError};
pub use files::{DEFAULT_MAX_OPEN_RUNS, RunFiles, RunFilesStats};
pub use flush::{FlushJob, FlushOutput, StepWork, WriteStats};
pub use fsst::FsstDecodeError;
pub use iter::{
    ColumnFetch, KeyVersion, LevelCursor, Mem, MemCursor, MergeCursor, RevMergeCursor,
    multi_point_read, multi_point_read_columns, multi_point_read_columns_with_json,
    multi_point_read_columns_with_json_blobs, multi_point_read_columns_with_json_blobs_cache,
    multi_point_read_projected, multi_point_read_projected_with_cache, multi_prefix_probe,
    point_read, point_read_value, point_read_value_projected, prefix_probe, versions,
};
pub use keylog::{KeyLogCursor, KeyLogRoot, KeyLogWriter, MergedKeyRun, TOMBSTONE};
pub use run::{
    Block, BlockDecodeError, EntryRef, Origin, Retire, RunCursor, RunHandle, RunOptions, RunProps,
    RunValue, RunWriter, Seek, Tree,
};
pub use slab_cache::{
    DEFAULT_SLAB_CACHE_SHARDS, LruIndex, SizeClassSlabCache, SizeClassSlabStats, SlabCacheKey,
    SlabEntryTag, SlabInsertSkip, SlabPin,
};
pub use version::{
    LEVELS, LevelEdit, LevelShapeError, Levels, SourceOrderViolation, Version, deep_fingerprint,
};
