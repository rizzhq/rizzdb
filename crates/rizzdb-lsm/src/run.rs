//! Run files (`<id>.run`): the immutable sorted files of an LSM tree (sorted block table
//! format without restart points or compression in Format 0).
//!
//! All integers are little-endian. Layout:
//!
//! | Region | Layout |
//! | --- | --- |
//! | Header (32 bytes) | File envelope (`RZRUN\0\0\x01`, `file_id: u64`) \| `tree: u8` (1 rows, 2 primary keys, 3 ordered index) \| `format: u8` (0 raw entries; 3 prefix+LZ4 entries, ADR-0014; 4 delta entries; 2 row groups, `crate::group`; 1 is refused: G0) \| 2 bytes 0 \| `table: u32` \| `index: u32` (0 unless `tree = 3`) \| `header_crc: u32` |
//! | Data blocks | consecutive; each `payload ‖ count_and_flags: u32 ‖ crc: u32` with `crc = crc32c(payload ‖ count_and_flags)` |
//! | Index block | `count: u32` \| `count × u32` entry offsets \| per block `last_key: u32 len + bytes \| last_ts: u64 \| offset: u64 \| len: u32` |
//! | Filter block | [`crate::bloom::BloomFilter`] |
//! | Properties block | [`RunProps`] |
//! | Directory block (format 2) | the row groups' directory ([`crate::group`]) |
//! | Footer (64 bytes) | offsets and lengths of the three meta blocks, the directory's length (bytes 24–28; 0 for an entries run), `meta_crc`, `block_count`, `file_id`, `RZRF`, `footer_crc` |
//!
//! An entry is `key_len: u32 | key | ts: u64 | kind: u8 (0 tombstone, 1 put) | value_len: u32
//! | value` (no `value_len` and value for a tombstone); entries are sorted by key ascending,
//! then `ts` descending, with at most one entry per `(key, ts)`. The row tree's keys are
//! [`crate::key::row_key`]s and its values `put_row` encodings; the key tree's values are an
//! owner `RowId.sequence` as `u64`. An ordered index tree (ADR-0029) has entry keys
//! `tuple ‖ seq` (`seq` big-endian), the owner `u64` as value (equal to the key's last 8
//! bytes, checked at decode), and its Bloom filter over the keys without their last 8 bytes
//! (the tuple prefixes). Format 3 (ADR-0014) prefix-compresses keys with restart points every
//! [`RESTART_INTERVAL`] entries, varint-encodes lengths/timestamps/owners (omitting the
//! redundant owner on ordered-index puts), and LZ4-compresses blocks when smaller.
//!
//! When a [`BlockCache`] is attached ([`RunHandle::with_cache`]), the handle pins only
//! [`RunProps`] and constant-size section descriptors, reading the block index, Bloom filter,
//! and format-2 group directory through the cache so they can be evicted under memory pressure
//! (ADR-0014); standalone handles without a cache keep them pinned. Every check failure is
//! [`Error::StorageCorrupted`] naming the file, the offset and the check; I/O failures stay
//! [`Error::Io`].

use std::sync::Arc;

#[cfg(doc)]
use rizzdb_core::Error;
use rizzdb_core::TableId;
use rizzdb_log::VfsReadFile;
use rizzdb_log::manifest::RunRef;

use crate::cache::BlockCache;
use crate::colblock::BlockFormat;
use crate::files::RunFiles;

mod block;
mod cursor;
mod error;
mod fetch;
mod format;
mod handle;
mod writer;

pub use block::*;
pub use cursor::*;
pub use error::BlockDecodeError;
pub use fetch::*;
pub use format::*;
pub use handle::*;
pub use writer::*;

/// An open run: the file's shared read handle, constant-size metadata descriptors, and
/// properties. Immutable; shared by every root that names the run. When attached to a
/// [`BlockCache`], its block index, Bloom filter, and group directory are read through the
/// cache and evictable (ADR-0014).
pub struct RunHandle {
    file: RunFile,
    name: String,
    run: RunRef,
    tree: Tree,
    table: TableId,
    props: RunProps,
    meta: handle::RunMetaLoc,
    pinned: Option<handle::PinnedMeta>,
    retire: Option<Retire>,
    cache: Option<Arc<BlockCache>>,
    /// The data block format; for column runs, paired with the group directory.
    format: BlockFormat,
    /// Entries-format block encoding (`0` raw, `3` prefix+LZ4, `4` delta key/index+LZ4).
    entries_format: u8,
    /// Whether the underlying [`VfsReadFile`] executes `read_many` concurrently.
    parallel_reads: bool,
    /// Whether the underlying [`VfsReadFile`] supports native or simulated batch reads (`ADR-0123`).
    batch_reads: bool,
    /// Optional out-of-row blob reader (`ADR-0089`), populated automatically via [`RunFiles`].
    blobs: Option<Arc<dyn rizzdb_core::BlobReader>>,
}

/// Where a [`RunHandle`] reads its file from (docs/internals/memory-and-io.md).
enum RunFile {
    /// Its own open file (a handle without [`RunHandle::with_files`]).
    Own(Arc<dyn VfsReadFile>),
    /// The environment's bounded cache of open run files.
    Shared(Arc<RunFiles>),
}
