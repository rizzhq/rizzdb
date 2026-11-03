//! The LSM row store of NexDB (ADR 0014; Phase 13b spec): key encodings, an in-house XXH64
//! and Bloom filter, the run file format with its writer and reader, the block cache and the
//! key log (the key tree's memtable). The crate knows no transactions, locks or pins: it reads
//! immutable files and memtable roots and writes files; the authority in `nexdb-txn` owns
//! publication and horizons.

pub mod bloom;
pub mod cache;
pub mod hash;
pub mod key;
pub mod keylog;
pub mod run;

pub use bloom::{BloomFilter, key_hash};
pub use cache::{BlockCache, CacheStats};
pub use keylog::{KeyLogCursor, KeyLogRoot, KeyLogWriter, MergedKeyRun, TOMBSTONE};
pub use run::{
    Block, EntryRef, Origin, Retire, RunCursor, RunHandle, RunOptions, RunProps, RunValue,
    RunWriter, Seek, Tree,
};
