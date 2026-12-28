//! Full-text segment file format (`IndexSegmentFamily::Fulltext`): metadata, writer, reader, and merge cursors.

mod cursors;
mod reader;
mod writer;

use std::collections::BTreeMap;

use rizzdb_core::{ColumnId, Error, IndexId, TableId, Timestamp};

#[cfg(doc)]
use super::FtsDelta;
use crate::fts::automaton::BlockBloom;
use crate::pbitmap::Candidates;

pub use cursors::{merge_fts_segments, merge_fts_segments_with_sync};
pub use reader::FtsSegmentReader;
#[cfg(all(test, not(loom)))]
pub(in crate::segment::fulltext) use reader::decode_doc_len_block;
pub use writer::{
    flush_fts_delta_to_segment, write_fts_bulk_to_segment, write_fts_scattered_to_segment,
    write_fts_shards_to_segment,
};

/// `SegmentCache` part tag for decoded 128-term dictionary blocks.
const PART_DICT_BLOCK: u32 = 1;
/// `SegmentCache` part tag for decoded 64-bit posting+TF blobs.
const PART_POSTING: u32 = 2;
/// `SegmentCache` part tag for decoded 64-bit phrase position blobs.
const PART_POSITIONS: u32 = 3;
/// `SegmentCache` part tag for decoded 4,096-doc document-length blocks.
const PART_DOC_LENS: u32 = 4;

/// Metadata header format version for full-text `.seg` files (`ADR-0053`).
const FTS_FORMAT_VERSION: u8 = 1;

const FLAG_ALL_SINGLETON: u8 = 1 << 0;
const FLAG_HAS_TITLE: u8 = 1 << 1;
const FLAG_TITLE_SAME_AS_ALL: u8 = 1 << 2;
const FLAG_TITLE_SINGLETON: u8 = 1 << 3;

fn corrupted(file: &str, reason: impl Into<String>) -> Error {
    Error::StorageCorrupted {
        file: file.to_owned(),
        offset: 0,
        reason: reason.into(),
    }
}

/// Expected identity checked when opening an [`FtsSegmentReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct FtsSegmentExpect {
    /// Expected index ID.
    pub index: IndexId,
    /// Expected table ID.
    pub table: TableId,
    /// Expected indexed column list (order matters: `columns[0]` is the title field).
    pub columns: Vec<ColumnId>,
    /// Expected base vs delta flag.
    pub is_base: bool,
}

/// On-disk `all` posting pointer inside a decoded dictionary entry (64-bit `doc_id`s).
#[derive(Clone, Copy, Debug)]
pub enum FtsAllRef {
    /// Singleton (`df == 1, tf == 1`): 64-bit `doc_id` and token position stored inline.
    Singleton {
        /// Matching 64-bit row sequence.
        doc_id: u64,
        /// Token position in the document.
        pos: u32,
    },
    /// Multi-doc (or `tf >= 2`): separate CRC-32C posting+TF blob and lazy positions blob.
    Range {
        /// Document frequency inside this segment.
        df: u64,
        /// Maximum term frequency in this segment.
        max_tf: u16,
        /// Byte offset of the posting+TF blob.
        offset: u64,
        /// Byte length of the posting+TF blob (including trailing 4-byte CRC-32C).
        len: u32,
        /// Byte offset of the lazy positions blob.
        pos_offset: u64,
        /// Byte length of the lazy positions blob (including trailing 4-byte CRC-32C).
        pos_len: u32,
    },
}

impl FtsAllRef {
    /// Document frequency in this segment.
    #[inline]
    pub fn df(self) -> u64 {
        match self {
            Self::Singleton { .. } => 1,
            Self::Range { df, .. } => df,
        }
    }
}

/// On-disk `title` posting pointer inside a decoded dictionary entry.
#[derive(Clone, Copy, Debug)]
pub enum FtsTitleRef {
    /// Identical 64-bit bitmap and `extra_tf` as `all` (zero extra bytes on disk).
    SameAsAll,
    /// Singleton (`df == 1, tf == 1`) stored inline.
    Singleton(u64),
    /// Multi-doc (or `tf >= 2`) title posting+TF blob.
    Range {
        /// Document frequency in title field.
        df: u64,
        /// Maximum title term frequency.
        max_tf: u16,
        /// Byte offset of the title posting+TF blob.
        offset: u64,
        /// Byte length of the title posting+TF blob (including trailing 4-byte CRC-32C).
        len: u32,
    },
}

/// One decoded term entry from a 128-term front-coded dictionary block.
#[derive(Clone, Debug)]
pub struct FtsDictEntry {
    /// Normalized term string.
    pub term: Box<str>,
    /// All-field posting reference.
    pub all: FtsAllRef,
    /// Optional title-field posting reference.
    pub title: Option<FtsTitleRef>,
}

/// Sparse index entry pointing to one 128-term front-coded dictionary block on disk, paired with
/// a 1024-bit Bloom filter for O(1) negative lookups and typo pruning.
#[derive(Clone, Debug)]
pub struct FtsSparseBlockRef {
    /// Lexicographically first term in this dictionary block.
    pub first_term: Box<str>,
    /// Byte offset of the dictionary block in the `.seg` file.
    pub block_off: u64,
    /// Byte length of the dictionary block (including trailing 4-byte CRC-32C).
    pub block_len: u32,
    /// 1024-bit Bloom filter over all terms in this block.
    pub(crate) bloom: BlockBloom,
}

/// Directory entry for one chunked 4,096-doc document-length block on disk.
#[derive(Clone, Copy, Debug)]
pub struct DocLenBlockRef {
    /// Smallest 64-bit `doc_id` in this block.
    pub first_doc_id: u64,
    /// Largest 64-bit `doc_id` in this block.
    pub last_doc_id: u64,
    /// Number of document entries in this block (`1..=DOC_LEN_BLOCK_DOCS`).
    pub count: u32,
    /// Minimum non-zero document length across this block.
    pub min_dl: u16,
    /// Whether this block uses dense contiguous encoding (`last - first + 1 == count`).
    pub dense: bool,
    /// Byte offset of the CRC-32C block in the `.seg` file.
    pub block_off: u64,
    /// Byte length of the CRC-32C block.
    pub block_len: u32,
}

/// Metadata parsed from the metadata section of a full-text `.seg` file on open.
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct FtsSegmentMeta {
    /// Index ID.
    pub index: IndexId,
    /// Table ID.
    pub table: TableId,
    /// Indexed column IDs (`columns[0]` = title field).
    pub columns: Vec<ColumnId>,
    /// Whether this segment is a base segment (`true`) or delta segment (`false`).
    pub is_base: bool,
    /// Earliest commit timestamp covered by this segment.
    pub min_ts: Timestamp,
    /// Latest commit timestamp covered by this segment.
    pub max_ts: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this segment's retained dirty sets.
    pub lower_ts: Timestamp,
    /// Row entries counter (`doc_count` for base, mutation entries for delta; drives `plan_merge`).
    pub row_entries: u64,
    /// Signed document count contribution (`doc_count` for base, net delta for delta).
    pub doc_count_delta: i64,
    /// Signed total document length contribution (`total_doc_len` for base, net delta for delta).
    pub total_doc_len_delta: i64,
    /// Number of distinct terms in this segment's dictionary.
    pub vocab_size: u64,
    /// Minimum non-zero document length across all docs written in this segment (`0` if none).
    pub global_min_dl: u16,
    /// 64-bit tombstone bitmap masking older versions in earlier segments (empty on base segments).
    pub deleted: Candidates,
    /// 64-bit bitmap of documents written in this delta segment (empty on base segments).
    pub written_docs: Candidates,
    /// Retained dirty sets (`ts -> rows mutated at ts`) above `version_horizon` for MVCC reads.
    pub dirty_by_ts: BTreeMap<Timestamp, Candidates>,
    /// Directory of chunked document-length blocks.
    pub doc_len_dir: Vec<DocLenBlockRef>,
    /// Sparse directory of 128-term front-coded dictionary blocks + Bloom filters.
    pub dict_dir: Vec<FtsSparseBlockRef>,
}

impl FtsSegmentMeta {
    /// Approximate resident heap memory occupied by this segment's in-memory metadata directories
    /// (excluding block-cached blocks governed by `BlockCache`).
    pub fn memory_bytes(&self) -> u64 {
        let dict_b: u64 = self
            .dict_dir
            .iter()
            .map(|b| (b.first_term.len() as u64) + std::mem::size_of::<FtsSparseBlockRef>() as u64)
            .sum();
        let dl_b = (self.doc_len_dir.len() as u64)
            .saturating_mul(std::mem::size_of::<DocLenBlockRef>() as u64);
        let del_b = self.deleted.heap_bytes();
        let wr_b = self.written_docs.heap_bytes();
        let dirty_b: u64 = self
            .dirty_by_ts
            .values()
            .map(|bm| bm.heap_bytes().saturating_add(32))
            .sum();
        dict_b
            .saturating_add(dl_b)
            .saturating_add(del_b)
            .saturating_add(wr_b)
            .saturating_add(dirty_b)
            .saturating_add(128)
    }
}
