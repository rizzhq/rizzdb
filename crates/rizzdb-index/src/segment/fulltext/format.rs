//! Binary format (`RZSEG\0\0\x01`, `IndexSegmentFamily::Fulltext`), buffered writer, block-cached
//! reader (`SegmentCache`), deferred file retirement (`ADR-0036`), delta flush, parallel shard
//! writer, and streaming uncached k-way merge for full-text `.seg` files (`ADR-0083`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::{Arc, OnceLock};

use rizzdb_core::{
    ColumnId, Error, IndexId, MemoryClass, MemoryManager, Result, TableId, Timestamp,
};
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::{FileId, FileKind, FileRef};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};
use rizzdb_log::{Vfs, crc32c};

use crate::fts::automaton::{BLOCK_BLOOM_BYTES, BlockBloom};
use crate::fts::{decode_uvarint, decode_uvarint64, encode_uvarint, encode_uvarint64};
use crate::pbitmap::Candidates;
use crate::segment::cache::{NoopSegmentCache, SegmentCache, get_cached, insert_cached};
use crate::segment::container::{SegWriter, encode_candidates_varint, open_segment};

use super::{
    DICT_BLOCK_TERMS, DOC_LEN_BLOCK_DOCS, DocLenBlock, FtsDelta, PositionList64, PostingList64,
    SortedFtsShard64, WAND_BLOCK_SHIFT, decode_posting64_blob, encode_positions64_blob,
    encode_posting64_blob,
};

/// `SegmentCache` part tag for decoded 128-term dictionary blocks.
const PART_DICT_BLOCK: u32 = 1;
/// `SegmentCache` part tag for decoded 64-bit posting+TF blobs.
const PART_POSTING: u32 = 2;
/// `SegmentCache` part tag for decoded 64-bit phrase position blobs.
const PART_POSITIONS: u32 = 3;
/// `SegmentCache` part tag for decoded 4,096-doc document-length blocks.
const PART_DOC_LENS: u32 = 4;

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

/// Buffered sequential writer for one immutable full-text `.seg` file.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct FtsSegmentWriter {
    seg: SegWriter,
    index: IndexId,
    table: TableId,
    columns: Vec<ColumnId>,
    is_base: bool,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    pending_dict: Vec<FtsDictEntry>,
    dict_dir: Vec<FtsSparseBlockRef>,
    doc_len_dir: Vec<DocLenBlockRef>,
    vocab_size: u64,
    global_min_dl: u16,
    tmp: Vec<u8>,
}

impl FtsSegmentWriter {
    #[allow(clippy::too_many_arguments)]
    fn create(
        vfs: &dyn Vfs,
        file_id: FileId,
        index: IndexId,
        table: TableId,
        columns: Vec<ColumnId>,
        is_base: bool,
        min_ts: Timestamp,
        max_ts: Timestamp,
        lower_ts: Timestamp,
    ) -> Result<Self> {
        let seg = SegWriter::create(vfs, file_id, true)?;
        Ok(Self {
            seg,
            index,
            table,
            columns,
            is_base,
            min_ts,
            max_ts,
            lower_ts,
            pending_dict: Vec::with_capacity(DICT_BLOCK_TERMS),
            dict_dir: Vec::new(),
            doc_len_dir: Vec::new(),
            vocab_size: 0,
            global_min_dl: 0,
            tmp: Vec::new(),
        })
    }

    fn with_sync(mut self, sync: bool) -> Self {
        self.seg.set_sync(sync);
        self
    }

    /// Writes one term's posting/position/title blobs and queues its [`FtsDictEntry`].
    fn push_term(
        &mut self,
        term: &str,
        all: &PostingList64,
        positions: &PositionList64,
        title: Option<&PostingList64>,
    ) -> Result<()> {
        if all.bm.is_empty() {
            return Ok(());
        }
        let all_ref = if all.bm.len() == 1 && all.max_tf <= 1 {
            let doc_id = all.bm.iter().next().expect("non-empty singleton");
            let pos = positions.positions_of(doc_id).first().copied().unwrap_or(0);
            FtsAllRef::Singleton { doc_id, pos }
        } else {
            let offset = self.seg.written();
            self.tmp.clear();
            encode_posting64_blob(all, &mut self.tmp);
            let len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
                message: "fts posting blob exceeds u32 length".to_owned(),
            })?;
            let blob = std::mem::take(&mut self.tmp);
            self.seg.write_bytes(&blob)?;
            self.tmp = blob;

            let pos_offset = self.seg.written();
            self.tmp.clear();
            encode_positions64_blob(positions, &mut self.tmp);
            let pos_len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
                message: "fts positions blob exceeds u32 length".to_owned(),
            })?;
            let pblob = std::mem::take(&mut self.tmp);
            self.seg.write_bytes(&pblob)?;
            self.tmp = pblob;

            FtsAllRef::Range {
                df: all.bm.len(),
                max_tf: all.max_tf,
                offset,
                len,
                pos_offset,
                pos_len,
            }
        };

        let title_ref = match title {
            None => None,
            Some(tpl) if tpl.bm.is_empty() => None,
            Some(tpl) => {
                if tpl.bm.as_ref() == all.bm.as_ref() && tpl.extra_tf == all.extra_tf {
                    Some(FtsTitleRef::SameAsAll)
                } else if tpl.bm.len() == 1 && tpl.max_tf <= 1 {
                    let doc_id = tpl.bm.iter().next().expect("non-empty singleton");
                    Some(FtsTitleRef::Singleton(doc_id))
                } else {
                    let offset = self.seg.written();
                    self.tmp.clear();
                    encode_posting64_blob(tpl, &mut self.tmp);
                    let len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
                        message: "fts title posting blob exceeds u32 length".to_owned(),
                    })?;
                    let blob = std::mem::take(&mut self.tmp);
                    self.seg.write_bytes(&blob)?;
                    self.tmp = blob;
                    Some(FtsTitleRef::Range {
                        df: tpl.bm.len(),
                        max_tf: tpl.max_tf,
                        offset,
                        len,
                    })
                }
            }
        };

        self.vocab_size = self.vocab_size.saturating_add(1);
        self.pending_dict.push(FtsDictEntry {
            term: Box::from(term),
            all: all_ref,
            title: title_ref,
        });
        if self.pending_dict.len() >= DICT_BLOCK_TERMS {
            self.flush_dict_block()?;
        }
        Ok(())
    }

    /// Zero-allocation fast path for singleton terms (`df == 1`, `tf == 1`).
    fn push_singleton_term(
        &mut self,
        term: &str,
        doc_id: u64,
        pos: u32,
        is_title: bool,
    ) -> Result<()> {
        self.vocab_size = self.vocab_size.saturating_add(1);
        self.pending_dict.push(FtsDictEntry {
            term: Box::from(term),
            all: FtsAllRef::Singleton { doc_id, pos },
            title: is_title.then_some(FtsTitleRef::SameAsAll),
        });
        if self.pending_dict.len() >= DICT_BLOCK_TERMS {
            self.flush_dict_block()?;
        }
        Ok(())
    }

    fn flush_dict_block(&mut self) -> Result<()> {
        if self.pending_dict.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut self.pending_dict);
        let first_term = entries[0].term.clone();
        let mut bloom = BlockBloom::default();
        self.tmp.clear();
        let count = entries.len() as u16;
        self.tmp.extend_from_slice(&count.to_le_bytes());
        let mut prev: &[u8] = &[];
        for e in &entries {
            let tb = e.term.as_bytes();
            bloom.insert_bytes(tb);
            let shared = prev
                .iter()
                .zip(tb.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let suffix = &tb[shared..];
            self.tmp.extend_from_slice(&(shared as u16).to_le_bytes());
            self.tmp
                .extend_from_slice(&(suffix.len() as u16).to_le_bytes());
            self.tmp.extend_from_slice(suffix);

            let mut flags = 0u8;
            if matches!(e.all, FtsAllRef::Singleton { .. }) {
                flags |= FLAG_ALL_SINGLETON;
            }
            if let Some(tr) = e.title {
                flags |= FLAG_HAS_TITLE;
                match tr {
                    FtsTitleRef::SameAsAll => flags |= FLAG_TITLE_SAME_AS_ALL,
                    FtsTitleRef::Singleton(_) => flags |= FLAG_TITLE_SINGLETON,
                    FtsTitleRef::Range { .. } => {}
                }
            }
            self.tmp.push(flags);
            match e.all {
                FtsAllRef::Singleton { doc_id, pos } => {
                    encode_uvarint64(doc_id, &mut self.tmp);
                    encode_uvarint(pos, &mut self.tmp);
                }
                FtsAllRef::Range {
                    df,
                    max_tf,
                    offset,
                    len,
                    pos_offset,
                    pos_len,
                } => {
                    encode_uvarint64(df, &mut self.tmp);
                    self.tmp.extend_from_slice(&max_tf.to_le_bytes());
                    self.tmp.extend_from_slice(&offset.to_le_bytes());
                    self.tmp.extend_from_slice(&len.to_le_bytes());
                    self.tmp.extend_from_slice(&pos_offset.to_le_bytes());
                    self.tmp.extend_from_slice(&pos_len.to_le_bytes());
                }
            }
            if let Some(tr) = e.title {
                match tr {
                    FtsTitleRef::SameAsAll => {}
                    FtsTitleRef::Singleton(doc_id) => {
                        encode_uvarint64(doc_id, &mut self.tmp);
                    }
                    FtsTitleRef::Range {
                        df,
                        max_tf,
                        offset,
                        len,
                    } => {
                        encode_uvarint64(df, &mut self.tmp);
                        self.tmp.extend_from_slice(&max_tf.to_le_bytes());
                        self.tmp.extend_from_slice(&offset.to_le_bytes());
                        self.tmp.extend_from_slice(&len.to_le_bytes());
                    }
                }
            }
            prev = tb;
        }
        let crc = crc32c(&self.tmp);
        self.tmp.extend_from_slice(&crc.to_le_bytes());
        let block_off = self.seg.written();
        let block_len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
            message: "fts dict block exceeds u32 length".to_owned(),
        })?;
        let blk = std::mem::take(&mut self.tmp);
        self.seg.write_bytes(&blk)?;
        self.tmp = blk;
        self.dict_dir.push(FtsSparseBlockRef {
            first_term,
            block_off,
            block_len,
            bloom,
        });
        Ok(())
    }

    /// Writes one chunked document-length block (up to `DOC_LEN_BLOCK_DOCS` sorted `(doc_id, dl)`
    /// entries).
    fn write_doc_len_block(&mut self, pairs: &[(u64, u16)]) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let first_doc_id = pairs[0].0;
        let last_doc_id = pairs[pairs.len() - 1].0;
        let (block, min_dl) = DocLenBlock::from_sorted_pairs(pairs);
        if min_dl > 0 && (self.global_min_dl == 0 || min_dl < self.global_min_dl) {
            self.global_min_dl = min_dl;
        }
        self.tmp.clear();
        let dense = match &block {
            DocLenBlock::Dense {
                first_doc_id,
                lengths,
                sub_min_dl,
            } => {
                self.tmp.push(0u8); // kind = Dense
                self.tmp.extend_from_slice(&first_doc_id.to_le_bytes());
                self.tmp
                    .extend_from_slice(&(lengths.len() as u32).to_le_bytes());
                for &dl in lengths {
                    self.tmp.extend_from_slice(&dl.to_le_bytes());
                }
                self.tmp
                    .extend_from_slice(&(sub_min_dl.len() as u16).to_le_bytes());
                for &sm in sub_min_dl {
                    self.tmp.extend_from_slice(&sm.to_le_bytes());
                }
                true
            }
            DocLenBlock::Sparse { doc_ids, lengths } => {
                self.tmp.push(1u8); // kind = Sparse
                self.tmp
                    .extend_from_slice(&(doc_ids.len() as u32).to_le_bytes());
                let mut prev = 0u64;
                for (i, (&d, &dl)) in doc_ids.iter().zip(lengths.iter()).enumerate() {
                    let delta = if i == 0 { d } else { d - prev };
                    encode_uvarint64(delta, &mut self.tmp);
                    self.tmp.extend_from_slice(&dl.to_le_bytes());
                    prev = d;
                }
                false
            }
        };
        let crc = crc32c(&self.tmp);
        self.tmp.extend_from_slice(&crc.to_le_bytes());
        let block_off = self.seg.written();
        let block_len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
            message: "fts doc_len block exceeds u32 length".to_owned(),
        })?;
        let blk = std::mem::take(&mut self.tmp);
        self.seg.write_bytes(&blk)?;
        self.tmp = blk;
        self.doc_len_dir.push(DocLenBlockRef {
            first_doc_id,
            last_doc_id,
            count: pairs.len() as u32,
            min_dl,
            dense,
            block_off,
            block_len,
        });
        Ok(())
    }

    /// Finalizes metadata section, 48-byte `RZSF` footer, syncs file, and returns [`IndexSegmentRef`].
    #[allow(clippy::too_many_arguments)]
    fn finish(
        mut self,
        row_entries: u64,
        doc_count_delta: i64,
        total_doc_len_delta: i64,
        deleted: &Candidates,
        written_docs: &Candidates,
        dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
    ) -> Result<IndexSegmentRef> {
        self.flush_dict_block()?;

        let mut meta_buf = Vec::new();
        meta_buf.push(IndexSegmentFamily::Fulltext as u8);
        meta_buf.extend_from_slice(&self.index.get().to_le_bytes());
        meta_buf.extend_from_slice(&self.table.get().to_le_bytes());
        meta_buf.extend_from_slice(&(self.columns.len() as u32).to_le_bytes());
        for &c in &self.columns {
            meta_buf.extend_from_slice(&u32::from(c.get()).to_le_bytes());
        }
        meta_buf.push(u8::from(self.is_base));
        meta_buf.extend_from_slice(&self.min_ts.get().to_le_bytes());
        meta_buf.extend_from_slice(&self.max_ts.get().to_le_bytes());
        meta_buf.extend_from_slice(&self.lower_ts.get().to_le_bytes());
        meta_buf.extend_from_slice(&row_entries.to_le_bytes());
        meta_buf.extend_from_slice(&doc_count_delta.to_le_bytes());
        meta_buf.extend_from_slice(&total_doc_len_delta.to_le_bytes());
        meta_buf.extend_from_slice(&self.vocab_size.to_le_bytes());
        meta_buf.extend_from_slice(&self.global_min_dl.to_le_bytes());

        encode_candidates_varint(deleted, &mut meta_buf);
        encode_candidates_varint(written_docs, &mut meta_buf);

        encode_uvarint(dirty_by_ts.len() as u32, &mut meta_buf);
        for (&ts, bm) in dirty_by_ts {
            meta_buf.extend_from_slice(&ts.get().to_le_bytes());
            encode_candidates_varint(bm, &mut meta_buf);
        }

        encode_uvarint(self.doc_len_dir.len() as u32, &mut meta_buf);
        for d in &self.doc_len_dir {
            meta_buf.extend_from_slice(&d.first_doc_id.to_le_bytes());
            meta_buf.extend_from_slice(&d.last_doc_id.to_le_bytes());
            meta_buf.extend_from_slice(&d.count.to_le_bytes());
            meta_buf.extend_from_slice(&d.min_dl.to_le_bytes());
            meta_buf.push(u8::from(d.dense));
            meta_buf.extend_from_slice(&d.block_off.to_le_bytes());
            meta_buf.extend_from_slice(&d.block_len.to_le_bytes());
        }

        encode_uvarint(self.dict_dir.len() as u32, &mut meta_buf);
        for b in &self.dict_dir {
            let tb = b.first_term.as_bytes();
            meta_buf.extend_from_slice(&(tb.len() as u16).to_le_bytes());
            meta_buf.extend_from_slice(tb);
            meta_buf.extend_from_slice(&b.block_off.to_le_bytes());
            meta_buf.extend_from_slice(&b.block_len.to_le_bytes());
            meta_buf.extend_from_slice(&b.bloom.0);
        }

        let row_count = if self.is_base {
            doc_count_delta.max(0) as u64
        } else {
            row_entries
        };
        let footer_flags = [
            IndexSegmentFamily::Fulltext as u8,
            u8::from(self.is_base),
            0,
            0,
        ];
        self.seg.finish(
            &meta_buf,
            self.is_base,
            self.min_ts,
            self.max_ts,
            row_count,
            self.dict_dir.len() as u32,
            footer_flags,
        )
    }
}

/// Block-cached immutable reader for one full-text `.seg` file (`IndexSegmentFamily::Fulltext`).
///
/// Supports deferred file retirement (`ADR-0036`): calling [`Self::defer_retire`] ensures the
/// underlying VFS file handle closes before queuing deletion on final `Arc` drop.
pub struct FtsSegmentReader {
    file_name: String,
    file_ref: FileRef,
    meta_offset: u64,
    file: Option<crate::segment::cache::SegmentFile>,
    meta: FtsSegmentMeta,
    cache: Arc<dyn SegmentCache>,
    retire: OnceLock<RetireQueue>,
}

impl std::fmt::Debug for FtsSegmentReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtsSegmentReader")
            .field("file_name", &self.file_name)
            .field("file_id", &self.file_ref.id)
            .field("is_base", &self.meta.is_base)
            .field("vocab_size", &self.meta.vocab_size)
            .field("doc_count_delta", &self.meta.doc_count_delta)
            .finish()
    }
}

impl Drop for FtsSegmentReader {
    fn drop(&mut self) {
        // Close/forget the VFS file handle first (`ADR-0036`, `ADR-0106`), evict all cached
        // entries for this segment file (dict, doc_len, posting, and position blocks), then queue
        // deferred file deletion if retired.
        if let Some(f) = self.file.take() {
            f.close();
        }
        self.cache.evict_all_of_file(self.file_ref.id);
        if let Some(q) = self.retire.get() {
            q.retire(self.file_ref.id, FileKind::IndexSegment);
        }
    }
}

impl FtsSegmentReader {
    /// Opens and validates a full-text `.seg` file against `seg_ref` and `expect`, using `cache`
    /// for dictionary, posting, position, and document-length block reads.
    pub fn open(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &FtsSegmentExpect,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self> {
        let (opened, meta_bytes, _raw_meta_guard) = open_segment(vfs, seg_ref, cache.as_ref())?;
        if opened.footer.flags[0] != IndexSegmentFamily::Fulltext as u8 {
            return Err(corrupted(
                &opened.name,
                "unexpected segment family in footer",
            ));
        }
        let footer_is_base = opened.footer.flags[1] != 0;
        if footer_is_base != expect.is_base || footer_is_base != seg_ref.is_base {
            return Err(corrupted(&opened.name, "segment is_base mismatch"));
        }
        if opened.footer.row_count != seg_ref.row_count || opened.footer.max_ts != seg_ref.max_ts {
            return Err(corrupted(
                &opened.name,
                "segment footer summary differs from manifest",
            ));
        }

        let memory = cache.memory();
        let meta_offset = opened.footer.meta_offset;
        let meta = decode_meta(
            &opened.name,
            &meta_bytes,
            opened.footer.block_count,
            meta_offset,
            &memory,
        )?;
        if meta.index != expect.index
            || meta.table != expect.table
            || meta.columns != expect.columns
            || meta.is_base != expect.is_base
            || meta.min_ts != seg_ref.min_ts
            || meta.max_ts != seg_ref.max_ts
        {
            return Err(corrupted(
                &opened.name,
                "segment metadata identity mismatch",
            ));
        }

        Ok(Self {
            file_name: opened.name,
            file_ref: opened.file_ref,
            meta_offset,
            file: Some(opened.file),
            meta,
            cache,
            retire: OnceLock::new(),
        })
    }

    /// Opens a full-text `.seg` file without caching blocks (for streaming merges/spills) while
    /// still metering Roaring bitmap decoding against `memory` (`ADR-0113`).
    pub fn open_uncached(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &FtsSegmentExpect,
        memory: Arc<MemoryManager>,
    ) -> Result<Self> {
        Self::open(
            vfs,
            seg_ref,
            expect,
            Arc::new(NoopSegmentCache::new(memory)),
        )
    }

    /// Arms deferred deletion (`ADR-0036`) on final `Arc` drop.
    pub fn defer_retire(&self, queue: RetireQueue) {
        let _ = self.retire.set(queue);
    }

    /// Underlying `FileId`.
    #[inline]
    pub fn file_id(&self) -> FileId {
        self.file_ref.id
    }

    /// Manifest `IndexSegmentRef` corresponding to this reader.
    #[inline]
    pub fn segment_ref(&self) -> IndexSegmentRef {
        let row_count = if self.meta.is_base {
            self.meta.doc_count_delta.max(0) as u64
        } else {
            self.meta.row_entries
        };
        IndexSegmentRef {
            file: self.file_ref,
            is_base: self.meta.is_base,
            min_ts: self.meta.min_ts,
            max_ts: self.meta.max_ts,
            row_count,
        }
    }

    /// Segment metadata.
    #[inline]
    pub fn meta(&self) -> &FtsSegmentMeta {
        &self.meta
    }

    #[inline]
    fn file_handle(&self) -> Result<&crate::segment::cache::SegmentFile> {
        self.file
            .as_ref()
            .ok_or_else(|| corrupted(&self.file_name, "segment file closed"))
    }

    /// Returns the dictionary block index that could contain `term`, if any.
    #[inline]
    pub fn block_for_term(&self, term: &str) -> Option<usize> {
        if self.meta.dict_dir.is_empty() {
            return None;
        }
        match self
            .meta
            .dict_dir
            .binary_search_by(|b| b.first_term.as_ref().cmp(term))
        {
            Ok(i) => Some(i),
            Err(0) => None,
            Err(i) => Some(i - 1),
        }
    }

    /// Returns the first dictionary block index that could contain terms starting with `prefix`.
    #[inline]
    pub fn first_block_for_prefix(&self, prefix: &str) -> usize {
        match self
            .meta
            .dict_dir
            .binary_search_by(|b| b.first_term.as_ref().cmp(prefix))
        {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        }
    }

    /// Reads (or retrieves from `SegmentCache`) decoded dictionary block `block_idx`.
    pub fn read_dict_block(&self, block_idx: usize) -> Result<Arc<Vec<FtsDictEntry>>> {
        let b = &self.meta.dict_dir[block_idx];
        if let Some(hit) = get_cached::<Vec<FtsDictEntry>>(
            self.cache.as_ref(),
            self.file_ref.id,
            b.block_off,
            PART_DICT_BLOCK,
        ) {
            return Ok(hit);
        }
        let entries = self.read_dict_block_uncached(block_idx)?;
        let charge: u64 = entries
            .iter()
            .map(|e| (e.term.len() as u64) + std::mem::size_of::<FtsDictEntry>() as u64)
            .sum::<u64>()
            .saturating_add(64);
        let arc = Arc::new(entries);
        insert_cached(
            self.cache.as_ref(),
            self.file_ref.id,
            b.block_off,
            PART_DICT_BLOCK,
            Arc::clone(&arc),
            charge,
        );
        Ok(arc)
    }

    /// Reads dictionary block `block_idx` directly from VFS without populating `SegmentCache`.
    pub fn read_dict_block_uncached(&self, block_idx: usize) -> Result<Vec<FtsDictEntry>> {
        let b = &self.meta.dict_dir[block_idx];
        let memory = self.cache.memory();
        let raw = self
            .file_handle()?
            .read_at(b.block_off, b.block_len as usize, &memory)?;
        let entries = decode_dict_block(&self.file_name, &raw, self.meta_offset, &memory)?;
        if entries
            .first()
            .is_none_or(|e| e.term.as_ref() != b.first_term.as_ref())
        {
            return Err(corrupted(
                &self.file_name,
                "fts dict block first_term differs from directory",
            ));
        }
        Ok(entries)
    }

    /// Looks up one exact term in this segment's dictionary (using the per-block Bloom filter).
    pub fn lookup_term(&self, term: &str) -> Result<Option<FtsDictEntry>> {
        let Some(bidx) = self.block_for_term(term) else {
            return Ok(None);
        };
        if !self.meta.dict_dir[bidx].bloom.may_contain(term) {
            return Ok(None);
        }
        let blk = self.read_dict_block(bidx)?;
        match blk.binary_search_by(|e| e.term.as_ref().cmp(term)) {
            Ok(i) => Ok(Some(blk[i].clone())),
            Err(_) => Ok(None),
        }
    }

    /// Reads (or retrieves from `SegmentCache`) the `all` [`PostingList64`] referenced by `all_ref`.
    pub fn read_all_posting(&self, all_ref: FtsAllRef) -> Result<Arc<PostingList64>> {
        match all_ref {
            FtsAllRef::Singleton { doc_id, .. } => Ok(Arc::new(PostingList64::singleton(doc_id))),
            FtsAllRef::Range { offset, len, .. } => self.read_posting_blob_cached(offset, len),
        }
    }

    /// Reads `all` [`PostingList64`] uncached (for streaming merges).
    pub fn read_all_posting_uncached(&self, all_ref: FtsAllRef) -> Result<PostingList64> {
        match all_ref {
            FtsAllRef::Singleton { doc_id, .. } => Ok(PostingList64::singleton(doc_id)),
            FtsAllRef::Range { offset, len, .. } => self.read_posting_blob_uncached(offset, len),
        }
    }

    /// Reads (or retrieves from `SegmentCache`) the `title` [`PostingList64`] referenced by `tr`.
    pub fn read_title_posting(
        &self,
        tr: FtsTitleRef,
        all_posting: &Arc<PostingList64>,
    ) -> Result<Arc<PostingList64>> {
        match tr {
            FtsTitleRef::SameAsAll => Ok(Arc::clone(all_posting)),
            FtsTitleRef::Singleton(doc_id) => Ok(Arc::new(PostingList64::singleton(doc_id))),
            FtsTitleRef::Range { offset, len, .. } => self.read_posting_blob_cached(offset, len),
        }
    }

    /// Reads `title` [`PostingList64`] uncached (for streaming merges).
    pub fn read_title_posting_uncached(
        &self,
        tr: FtsTitleRef,
        all_posting: &PostingList64,
    ) -> Result<PostingList64> {
        match tr {
            FtsTitleRef::SameAsAll => Ok(all_posting.clone()),
            FtsTitleRef::Singleton(doc_id) => Ok(PostingList64::singleton(doc_id)),
            FtsTitleRef::Range { offset, len, .. } => self.read_posting_blob_uncached(offset, len),
        }
    }

    fn read_posting_blob_cached(&self, offset: u64, len: u32) -> Result<Arc<PostingList64>> {
        if let Some(hit) =
            get_cached::<PostingList64>(self.cache.as_ref(), self.file_ref.id, offset, PART_POSTING)
        {
            return Ok(hit);
        }
        let pl = self.read_posting_blob_uncached(offset, len)?;
        let charge = pl.approx_bytes();
        let arc = Arc::new(pl);
        insert_cached(
            self.cache.as_ref(),
            self.file_ref.id,
            offset,
            PART_POSTING,
            Arc::clone(&arc),
            charge,
        );
        Ok(arc)
    }

    fn read_posting_blob_uncached(&self, offset: u64, len: u32) -> Result<PostingList64> {
        let memory = self.cache.memory();
        let raw = self.file_handle()?.read_at(offset, len as usize, &memory)?;
        decode_posting64_blob(&self.file_name, &raw, &memory)
    }

    /// Reads (or retrieves from `SegmentCache`) the lazy [`PositionList64`] referenced by `all_ref`.
    pub fn read_positions(&self, all_ref: FtsAllRef) -> Result<Arc<PositionList64>> {
        match all_ref {
            FtsAllRef::Singleton { doc_id, pos } => {
                Ok(Arc::new(PositionList64::singleton(doc_id, pos)))
            }
            FtsAllRef::Range { pos_offset, .. } => {
                if let Some(hit) = get_cached::<PositionList64>(
                    self.cache.as_ref(),
                    self.file_ref.id,
                    pos_offset,
                    PART_POSITIONS,
                ) {
                    return Ok(hit);
                }
                let pl = self.read_positions_uncached(all_ref)?;
                let charge = pl.approx_bytes();
                let arc = Arc::new(pl);
                insert_cached(
                    self.cache.as_ref(),
                    self.file_ref.id,
                    pos_offset,
                    PART_POSITIONS,
                    Arc::clone(&arc),
                    charge,
                );
                Ok(arc)
            }
        }
    }

    /// Reads [`PositionList64`] uncached (for streaming merges).
    pub fn read_positions_uncached(&self, all_ref: FtsAllRef) -> Result<PositionList64> {
        match all_ref {
            FtsAllRef::Singleton { doc_id, pos } => Ok(PositionList64::singleton(doc_id, pos)),
            FtsAllRef::Range {
                pos_offset,
                pos_len,
                ..
            } => {
                let memory = self.cache.memory();
                let raw = self
                    .file_handle()?
                    .read_at(pos_offset, pos_len as usize, &memory)?;
                super::decode_positions64_blob_metered(
                    &self.file_name,
                    &raw,
                    &memory,
                    MemoryClass::Query,
                )
            }
        }
    }

    /// Reads (or retrieves from `SegmentCache`) chunked document-length block `idx`.
    pub fn read_doc_len_block(&self, idx: usize) -> Result<Arc<DocLenBlock>> {
        let d = &self.meta.doc_len_dir[idx];
        if let Some(hit) = get_cached::<DocLenBlock>(
            self.cache.as_ref(),
            self.file_ref.id,
            d.block_off,
            PART_DOC_LENS,
        ) {
            return Ok(hit);
        }
        let blk = self.read_doc_len_block_uncached(idx)?;
        let charge = blk.approx_bytes();
        let arc = Arc::new(blk);
        insert_cached(
            self.cache.as_ref(),
            self.file_ref.id,
            d.block_off,
            PART_DOC_LENS,
            Arc::clone(&arc),
            charge,
        );
        Ok(arc)
    }

    /// Reads document-length block `idx` uncached (for streaming merges).
    pub fn read_doc_len_block_uncached(&self, idx: usize) -> Result<DocLenBlock> {
        let d = &self.meta.doc_len_dir[idx];
        let memory = self.cache.memory();
        let raw = self
            .file_handle()?
            .read_at(d.block_off, d.block_len as usize, &memory)?;
        let blk = decode_doc_len_block(&self.file_name, &raw, &memory)?;
        let (blk_first, blk_last) = match &blk {
            DocLenBlock::Dense {
                first_doc_id,
                lengths,
                ..
            } => {
                if lengths.is_empty() {
                    return Err(corrupted(&self.file_name, "empty dense doc_len block"));
                }
                let last = first_doc_id
                    .checked_add((lengths.len() - 1) as u64)
                    .ok_or_else(|| {
                        corrupted(&self.file_name, "fts dense doc_len range overflow")
                    })?;
                (*first_doc_id, last)
            }
            DocLenBlock::Sparse { doc_ids, .. } => (
                *doc_ids
                    .first()
                    .ok_or_else(|| corrupted(&self.file_name, "empty sparse doc_len block"))?,
                *doc_ids
                    .last()
                    .ok_or_else(|| corrupted(&self.file_name, "empty sparse doc_len block"))?,
            ),
        };
        if blk_first != d.first_doc_id || blk_last != d.last_doc_id {
            return Err(corrupted(
                &self.file_name,
                "fts doc_len block range does not match doc_len_dir",
            ));
        }
        Ok(blk)
    }

    /// Streams and verifies every doc-length block, dictionary block, posting list, and position
    /// list in this full-text segment without populating `SegmentCache`, returning the verified
    /// segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::CheckpointCorrupted` or `Error::Io` on any framing, checksum, or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        self.verify_all_blocks_cancellable(&|| Ok(()))
    }

    /// Like [`Self::verify_all_blocks`], polling `check_cancel` before each block and term entry.
    ///
    /// # Errors
    ///
    /// `Error::Cancelled`, `Error::CheckpointCorrupted`, or `Error::Io`.
    pub fn verify_all_blocks_cancellable(
        &self,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<u64> {
        for idx in 0..self.meta.doc_len_dir.len() {
            check_cancel()?;
            let _ = self.read_doc_len_block_uncached(idx)?;
        }
        for bidx in 0..self.meta.dict_dir.len() {
            check_cancel()?;
            let entries = self.read_dict_block_uncached(bidx)?;
            for entry in entries {
                check_cancel()?;
                let all_posting = self.read_all_posting_uncached(entry.all)?;
                let _ = self.read_positions_uncached(entry.all)?;
                if let Some(title_ref) = entry.title {
                    let _ = self.read_title_posting_uncached(title_ref, &all_posting)?;
                }
            }
        }
        Ok(self.file_ref.len)
    }

    /// Looks up the document length of 64-bit `doc_id` in this segment (`None` if absent).
    pub fn doc_len(&self, doc_id: u64) -> Result<Option<u16>> {
        let dir = &self.meta.doc_len_dir;
        if dir.is_empty() {
            return Ok(None);
        }
        let idx = match dir.binary_search_by_key(&doc_id, |b| b.first_doc_id) {
            Ok(i) => i,
            Err(0) => return Ok(None),
            Err(i) => i - 1,
        };
        if doc_id > dir[idx].last_doc_id {
            return Ok(None);
        }
        let blk = self.read_doc_len_block(idx)?;
        Ok(blk.get(doc_id))
    }

    /// Accumulates all rows dirty strictly after `read_ts` (`ts > read_ts`) into `out`.
    pub fn accumulate_dirty_after(&self, read_ts: Timestamp, out: &mut Candidates) {
        for (_, bm) in self.meta.dirty_by_ts.range((
            std::ops::Bound::Excluded(read_ts),
            std::ops::Bound::Unbounded,
        )) {
            out.or_assign(bm);
        }
    }
}

struct FtsBytesCursor<'a> {
    file: &'a str,
    buf: &'a [u8],
    pos: usize,
}

impl<'a> FtsBytesCursor<'a> {
    fn new(file: &'a str, buf: &'a [u8]) -> Self {
        Self { file, buf, pos: 0 }
    }

    fn u8(&mut self, ctx: &str) -> Result<u8> {
        let v = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| corrupted(self.file, ctx))?;
        self.pos += 1;
        Ok(v)
    }

    fn u16(&mut self, ctx: &str) -> Result<u16> {
        let end = self
            .pos
            .checked_add(2)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(|| corrupted(self.file, ctx))?;
        let v = u16::from_le_bytes(self.buf[self.pos..end].try_into().expect("2"));
        self.pos = end;
        Ok(v)
    }

    fn u32(&mut self, ctx: &str) -> Result<u32> {
        let end = self
            .pos
            .checked_add(4)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(|| corrupted(self.file, ctx))?;
        let v = u32::from_le_bytes(self.buf[self.pos..end].try_into().expect("4"));
        self.pos = end;
        Ok(v)
    }

    fn u64(&mut self, ctx: &str) -> Result<u64> {
        let end = self
            .pos
            .checked_add(8)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(|| corrupted(self.file, ctx))?;
        let v = u64::from_le_bytes(self.buf[self.pos..end].try_into().expect("8"));
        self.pos = end;
        Ok(v)
    }

    fn i64(&mut self, ctx: &str) -> Result<i64> {
        Ok(self.u64(ctx)? as i64)
    }
}

fn decode_dict_block(
    file_name: &str,
    raw: &[u8],
    meta_offset: u64,
    memory: &Arc<MemoryManager>,
) -> Result<Vec<FtsDictEntry>> {
    if raw.len() < 6 {
        return Err(corrupted(file_name, "truncated fts dict block"));
    }
    let body_len = raw.len() - 4;
    let expected_crc = u32::from_le_bytes(raw[body_len..].try_into().expect("4"));
    if crc32c(&raw[..body_len]) != expected_crc {
        return Err(corrupted(file_name, "fts dict block crc mismatch"));
    }
    let body = &raw[..body_len];
    let mut cur = FtsBytesCursor::new(file_name, body);

    let entry_count = cur.u16("truncated u16 in dict block")? as usize;
    if entry_count == 0 || entry_count > DICT_BLOCK_TERMS {
        return Err(corrupted(file_name, "fts dict block entry_count invalid"));
    }
    let cap = entry_count.min(DICT_BLOCK_TERMS);
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), MemoryClass::Query);
    let init_bytes = (cap.saturating_mul(std::mem::size_of::<FtsDictEntry>())) as u64;
    if !guard.try_grow(init_bytes) {
        return Err(guard.budget_exceeded_error(init_bytes));
    }
    let mut entries: Vec<FtsDictEntry> = Vec::with_capacity(cap);
    let mut prev_bytes: Vec<u8> = Vec::new();
    let check_range = |off: u64, len: u32| -> Result<()> {
        if off < 8
            || len < 5
            || off
                .checked_add(u64::from(len))
                .is_none_or(|e| e > meta_offset)
        {
            return Err(corrupted(file_name, "fts blob range out of bounds"));
        }
        Ok(())
    };

    for _ in 0..entry_count {
        let shared = cur.u16("truncated u16 in dict block")? as usize;
        let suff_len = cur.u16("truncated u16 in dict block")? as usize;
        if shared > prev_bytes.len() {
            return Err(corrupted(
                file_name,
                "fts dict prefix exceeds previous term",
            ));
        }
        let suff_end = cur
            .pos
            .checked_add(suff_len)
            .filter(|&e| e <= body_len)
            .ok_or_else(|| corrupted(file_name, "truncated term suffix"))?;
        let term_len = shared.saturating_add(suff_len);
        if term_len > 0 && !guard.try_grow(term_len as u64) {
            return Err(guard.budget_exceeded_error(term_len as u64));
        }
        prev_bytes.truncate(shared);
        prev_bytes.extend_from_slice(&body[cur.pos..suff_end]);
        cur.pos = suff_end;
        let term = std::str::from_utf8(&prev_bytes)
            .map_err(|_| corrupted(file_name, "non-utf8 fts term"))?;
        if let Some(prev) = entries.last()
            && term <= prev.term.as_ref()
        {
            return Err(corrupted(
                file_name,
                "fts dict block terms not strictly ascending",
            ));
        }

        let flags = cur.u8("truncated u8 in dict block")?;
        let all = if (flags & FLAG_ALL_SINGLETON) != 0 {
            let doc_id = decode_uvarint64(body, &mut cur.pos)
                .ok_or_else(|| corrupted(file_name, "truncated singleton doc_id"))?;
            let tok_pos = decode_uvarint(body, &mut cur.pos)
                .ok_or_else(|| corrupted(file_name, "truncated singleton pos"))?;
            FtsAllRef::Singleton {
                doc_id,
                pos: tok_pos,
            }
        } else {
            let df = decode_uvarint64(body, &mut cur.pos)
                .ok_or_else(|| corrupted(file_name, "truncated all df"))?;
            let max_tf = cur.u16("truncated u16 in dict block")?;
            let offset = cur.u64("truncated u64 in dict block")?;
            let len = cur.u32("truncated u32 in dict block")?;
            let pos_offset = cur.u64("truncated u64 in dict block")?;
            let pos_len = cur.u32("truncated u32 in dict block")?;
            check_range(offset, len)?;
            check_range(pos_offset, pos_len)?;
            FtsAllRef::Range {
                df,
                max_tf,
                offset,
                len,
                pos_offset,
                pos_len,
            }
        };

        let title = if (flags & FLAG_HAS_TITLE) == 0 {
            None
        } else if (flags & FLAG_TITLE_SAME_AS_ALL) != 0 {
            Some(FtsTitleRef::SameAsAll)
        } else if (flags & FLAG_TITLE_SINGLETON) != 0 {
            let doc_id = decode_uvarint64(body, &mut cur.pos)
                .ok_or_else(|| corrupted(file_name, "truncated title singleton doc_id"))?;
            Some(FtsTitleRef::Singleton(doc_id))
        } else {
            let df = decode_uvarint64(body, &mut cur.pos)
                .ok_or_else(|| corrupted(file_name, "truncated title df"))?;
            let max_tf = cur.u16("truncated u16 in dict block")?;
            let offset = cur.u64("truncated u64 in dict block")?;
            let len = cur.u32("truncated u32 in dict block")?;
            check_range(offset, len)?;
            Some(FtsTitleRef::Range {
                df,
                max_tf,
                offset,
                len,
            })
        };

        entries.push(FtsDictEntry {
            term: Box::from(term),
            all,
            title,
        });
    }
    if cur.pos != body_len {
        return Err(corrupted(file_name, "trailing bytes in fts dict block"));
    }
    Ok(entries)
}

pub(super) fn decode_doc_len_block(
    file_name: &str,
    raw: &[u8],
    memory: &Arc<MemoryManager>,
) -> Result<DocLenBlock> {
    if raw.len() < 9 {
        return Err(corrupted(file_name, "truncated fts doc_len block"));
    }
    let body_len = raw.len() - 4;
    let expected = u32::from_le_bytes(raw[body_len..].try_into().expect("4"));
    if crc32c(&raw[..body_len]) != expected {
        return Err(corrupted(file_name, "fts doc_len block crc mismatch"));
    }
    let body = &raw[..body_len];
    let kind = body[0];
    let mut pos = 1usize;
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), MemoryClass::Query);
    match kind {
        0 => {
            if body_len < 1 + 8 + 4 + 2 {
                return Err(corrupted(file_name, "truncated dense doc_len header"));
            }
            let first_doc_id = u64::from_le_bytes(body[pos..pos + 8].try_into().expect("8"));
            pos += 8;
            let count = u32::from_le_bytes(body[pos..pos + 4].try_into().expect("4")) as usize;
            pos += 4;
            if count == 0
                || count > DOC_LEN_BLOCK_DOCS
                || first_doc_id.checked_add((count - 1) as u64).is_none()
            {
                return Err(corrupted(
                    file_name,
                    "dense doc_len range invalid or overflow",
                ));
            }
            let need = count
                .checked_mul(2)
                .and_then(|n| pos.checked_add(n))
                .and_then(|n| n.checked_add(2))
                .filter(|&e| e <= body_len)
                .ok_or_else(|| corrupted(file_name, "dense doc_len count out of bounds"))?;
            let _ = need;
            let expected_sub = count.div_ceil(1 << WAND_BLOCK_SHIFT);
            let alloc_bytes = count
                .saturating_add(expected_sub)
                .saturating_mul(std::mem::size_of::<u16>()) as u64;
            if !guard.try_grow(alloc_bytes) {
                return Err(guard.budget_exceeded_error(alloc_bytes));
            }
            let mut lengths = Vec::with_capacity(count.min(body_len.saturating_sub(pos) / 2));
            for _ in 0..count {
                lengths.push(u16::from_le_bytes(
                    body[pos..pos + 2].try_into().expect("2"),
                ));
                pos += 2;
            }
            let n_sub = u16::from_le_bytes(body[pos..pos + 2].try_into().expect("2")) as usize;
            pos += 2;
            if n_sub != expected_sub || pos + n_sub * 2 != body_len {
                return Err(corrupted(file_name, "dense doc_len sub_min_dl mismatch"));
            }
            let mut sub_min_dl = Vec::with_capacity(n_sub.min(body_len.saturating_sub(pos) / 2));
            for _ in 0..n_sub {
                sub_min_dl.push(u16::from_le_bytes(
                    body[pos..pos + 2].try_into().expect("2"),
                ));
                pos += 2;
            }
            Ok(DocLenBlock::Dense {
                first_doc_id,
                lengths,
                sub_min_dl,
            })
        }
        1 => {
            if body_len < 1 + 4 {
                return Err(corrupted(file_name, "truncated sparse doc_len header"));
            }
            let count = u32::from_le_bytes(body[pos..pos + 4].try_into().expect("4")) as usize;
            pos += 4;
            if count == 0 || count > DOC_LEN_BLOCK_DOCS {
                return Err(corrupted(file_name, "invalid sparse doc_len block count"));
            }
            let cap = count.min(body_len.saturating_sub(pos) / 3);
            let alloc_bytes =
                cap.saturating_mul(std::mem::size_of::<u64>() + std::mem::size_of::<u16>()) as u64;
            if !guard.try_grow(alloc_bytes) {
                return Err(guard.budget_exceeded_error(alloc_bytes));
            }
            let mut doc_ids = Vec::with_capacity(cap);
            let mut lengths = Vec::with_capacity(cap);
            let mut prev = 0u64;
            for i in 0..count {
                let delta = decode_uvarint64(body, &mut pos)
                    .ok_or_else(|| corrupted(file_name, "truncated sparse doc_id"))?;
                let d = if i == 0 {
                    delta
                } else {
                    if delta == 0 {
                        return Err(corrupted(
                            file_name,
                            "sparse doc_len doc_ids not strictly ascending",
                        ));
                    }
                    prev.checked_add(delta)
                        .ok_or_else(|| corrupted(file_name, "sparse doc_id overflow"))?
                };
                if pos + 2 > body_len {
                    return Err(corrupted(file_name, "truncated sparse dl"));
                }
                let dl = u16::from_le_bytes(body[pos..pos + 2].try_into().expect("2"));
                pos += 2;
                doc_ids.push(d);
                lengths.push(dl);
                prev = d;
            }
            if pos != body_len {
                return Err(corrupted(
                    file_name,
                    "trailing bytes in sparse doc_len block",
                ));
            }
            Ok(DocLenBlock::Sparse { doc_ids, lengths })
        }
        _ => Err(corrupted(file_name, "unknown doc_len block kind")),
    }
}

fn decode_meta(
    file_name: &str,
    buf: &[u8],
    footer_blocks: u32,
    meta_offset: u64,
    memory: &Arc<MemoryManager>,
) -> Result<FtsSegmentMeta> {
    let mut cur = FtsBytesCursor::new(file_name, buf);

    let family = cur.u8("truncated meta u8")?;
    if family != IndexSegmentFamily::Fulltext as u8 {
        return Err(corrupted(file_name, "meta family mismatch"));
    }
    let index = IndexId::new(cur.u32("truncated meta u32")?);
    let table = TableId::new(cur.u32("truncated meta u32")?);
    let col_count = cur.u32("truncated meta u32")? as usize;
    let mut columns = Vec::with_capacity(col_count.min(buf.len().saturating_sub(cur.pos) / 4));
    for _ in 0..col_count {
        let raw_c = cur.u32("truncated meta u32")?;
        let c_u16 = u16::try_from(raw_c)
            .map_err(|_| corrupted(file_name, "fts column id out of u16 range"))?;
        columns.push(ColumnId::new(c_u16));
    }
    let is_base = cur.u8("truncated meta u8")? != 0;
    let min_ts = Timestamp::new(cur.u64("truncated meta u64")?);
    let max_ts = Timestamp::new(cur.u64("truncated meta u64")?);
    if min_ts > max_ts {
        return Err(corrupted(file_name, "fts segment min_ts > max_ts"));
    }
    let lower_ts = Timestamp::new(cur.u64("truncated meta u64")?);
    let row_entries = cur.u64("truncated meta u64")?;
    let doc_count_delta = cur.i64("truncated meta u64")?;
    let total_doc_len_delta = cur.i64("truncated meta u64")?;
    let vocab_size = cur.u64("truncated meta u64")?;
    let global_min_dl = cur.u16("truncated meta u16")?;
    let mut meta_guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), MemoryClass::Query);
    let deleted = crate::segment::container::decode_candidates_varint_guarded(
        buf,
        &mut cur.pos,
        file_name,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    let written_docs = crate::segment::container::decode_candidates_varint_guarded(
        buf,
        &mut cur.pos,
        file_name,
        memory,
        MemoryClass::Query,
        &mut meta_guard,
    )?;
    if is_base && (!deleted.is_empty() || !written_docs.is_empty()) {
        return Err(corrupted(
            file_name,
            "fts base segment must not carry deleted or written_docs",
        ));
    }

    let dirty_n = decode_uvarint(buf, &mut cur.pos)
        .ok_or_else(|| corrupted(file_name, "truncated dirty_by_ts count"))?
        as usize;
    let mut dirty_by_ts = BTreeMap::new();
    let mut prev_ts: Option<Timestamp> = None;
    for _ in 0..dirty_n {
        let ts = Timestamp::new(cur.u64("truncated meta u64")?);
        if let Some(p) = prev_ts
            && ts <= p
        {
            return Err(corrupted(
                file_name,
                "dirty timestamps not strictly ascending",
            ));
        }
        prev_ts = Some(ts);
        let bm = crate::segment::container::decode_candidates_varint_guarded(
            buf,
            &mut cur.pos,
            file_name,
            memory,
            MemoryClass::Query,
            &mut meta_guard,
        )?;
        dirty_by_ts.insert(ts, bm);
    }

    let dl_n = decode_uvarint(buf, &mut cur.pos)
        .ok_or_else(|| corrupted(file_name, "truncated doc_len_dir count"))?
        as usize;
    let mut doc_len_dir: Vec<DocLenBlockRef> =
        Vec::with_capacity(dl_n.min(buf.len().saturating_sub(cur.pos) / 32));
    for _ in 0..dl_n {
        let first_doc_id = cur.u64("truncated meta u64")?;
        let last_doc_id = cur.u64("truncated meta u64")?;
        let count = cur.u32("truncated meta u32")?;
        let min_dl = cur.u16("truncated meta u16")?;
        let dense = cur.u8("truncated meta u8")? != 0;
        let block_off = cur.u64("truncated meta u64")?;
        let block_len = cur.u32("truncated meta u32")?;
        if count == 0 || first_doc_id > last_doc_id {
            return Err(corrupted(file_name, "doc_len_dir entry range invalid"));
        }
        if let Some(prev) = doc_len_dir.last()
            && first_doc_id <= prev.last_doc_id
        {
            return Err(corrupted(
                file_name,
                "doc_len_dir entries not strictly ascending",
            ));
        }
        if block_off < 8
            || block_off
                .checked_add(u64::from(block_len))
                .is_none_or(|e| e > meta_offset)
        {
            return Err(corrupted(file_name, "doc_len block out of bounds"));
        }
        let entry_bytes = std::mem::size_of::<DocLenBlockRef>() as u64;
        if !meta_guard.try_grow(entry_bytes) {
            return Err(meta_guard.budget_exceeded_error(entry_bytes));
        }
        doc_len_dir.push(DocLenBlockRef {
            first_doc_id,
            last_doc_id,
            count,
            min_dl,
            dense,
            block_off,
            block_len,
        });
    }

    let dict_n = decode_uvarint(buf, &mut cur.pos)
        .ok_or_else(|| corrupted(file_name, "truncated dict_dir count"))? as usize;
    if dict_n != footer_blocks as usize {
        return Err(corrupted(file_name, "dict_dir count differs from footer"));
    }
    let mut dict_dir: Vec<FtsSparseBlockRef> =
        Vec::with_capacity(dict_n.min(buf.len().saturating_sub(cur.pos) / 14));
    for _ in 0..dict_n {
        let tlen = cur.u16("truncated meta u16")? as usize;
        let tend = cur
            .pos
            .checked_add(tlen)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| corrupted(file_name, "truncated dict_dir term"))?;
        let first_term = std::str::from_utf8(&buf[cur.pos..tend])
            .map_err(|_| corrupted(file_name, "non-utf8 dict_dir first_term"))?;
        cur.pos = tend;
        if let Some(prev) = dict_dir.last()
            && first_term <= prev.first_term.as_ref()
        {
            return Err(corrupted(
                file_name,
                "dict_dir first_term not strictly ascending",
            ));
        }
        let block_off = cur.u64("truncated meta u64")?;
        let block_len = cur.u32("truncated meta u32")?;
        if block_off < 8
            || block_off
                .checked_add(u64::from(block_len))
                .is_none_or(|e| e > meta_offset)
        {
            return Err(corrupted(file_name, "dict block out of bounds"));
        }
        let bend = cur
            .pos
            .checked_add(BLOCK_BLOOM_BYTES)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| corrupted(file_name, "truncated block bloom"))?;
        let mut bloom_bytes = [0u8; BLOCK_BLOOM_BYTES];
        bloom_bytes.copy_from_slice(&buf[cur.pos..bend]);
        cur.pos = bend;
        let entry_bytes =
            (std::mem::size_of::<FtsSparseBlockRef>().saturating_add(first_term.len())) as u64;
        if !meta_guard.try_grow(entry_bytes) {
            return Err(meta_guard.budget_exceeded_error(entry_bytes));
        }
        dict_dir.push(FtsSparseBlockRef {
            first_term: Box::from(first_term),
            block_off,
            block_len,
            bloom: BlockBloom(bloom_bytes),
        });
    }
    if cur.pos != buf.len() {
        return Err(corrupted(
            file_name,
            "trailing bytes in fts segment metadata",
        ));
    }

    Ok(FtsSegmentMeta {
        index,
        table,
        columns,
        is_base,
        min_ts,
        max_ts,
        lower_ts,
        row_entries,
        doc_count_delta,
        total_doc_len_delta,
        vocab_size,
        global_min_dl,
        deleted,
        written_docs,
        dirty_by_ts,
        doc_len_dir,
        dict_dir,
    })
}

/// Flushes an in-memory [`FtsDelta`] to an immutable full-text `.seg` file, pruning settled dirty
/// entries `<= version_horizon`.
#[allow(clippy::too_many_arguments)]
pub fn flush_fts_delta_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    delta: &FtsDelta,
    as_base: bool,
    lower_ts: Timestamp,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    let eff_lower = lower_ts.max(version_horizon).min(delta.max_ts);
    let mut writer = FtsSegmentWriter::create(
        vfs,
        file_id,
        index,
        table,
        columns.to_vec(),
        as_base,
        delta.min_ts,
        delta.max_ts,
        eff_lower,
    )?;

    // Stream terms in sorted order from `delta.terms`.
    for (term, td) in delta.terms.iter() {
        let all = td.to_all_posting();
        let positions = td.to_position_list();
        let title = td.to_title_posting();
        writer.push_term(term.as_ref(), &all, &positions, title.as_ref())?;
    }

    // Stream document lengths in sorted `doc_id: u64` order into 4,096-doc blocks.
    let mut dl_chunk: Vec<(u64, u16)> = Vec::with_capacity(DOC_LEN_BLOCK_DOCS);
    for (&doc_id, &dl) in delta.doc_lengths.iter() {
        dl_chunk.push((doc_id, dl));
        if dl_chunk.len() >= DOC_LEN_BLOCK_DOCS {
            writer.write_doc_len_block(&dl_chunk)?;
            dl_chunk.clear();
        }
    }
    if !dl_chunk.is_empty() {
        writer.write_doc_len_block(&dl_chunk)?;
    }

    let deleted = if as_base {
        Candidates::new()
    } else {
        Candidates::from_pbitmap(&delta.deleted)
    };
    let written_docs = if as_base {
        Candidates::new()
    } else {
        Candidates::from_pbitmap(&delta.written)
    };
    let mut dirty_by_ts = BTreeMap::new();
    for (&ts, bm) in delta.dirty_by_ts.range((
        std::ops::Bound::Excluded(version_horizon),
        std::ops::Bound::Unbounded,
    )) {
        if !bm.is_empty() {
            dirty_by_ts.insert(ts, Candidates::from_pbitmap(bm));
        }
    }

    let (row_entries, doc_count_delta, total_doc_len_delta) = if as_base {
        let docs = delta.doc_lengths.len() as u64;
        let tot: u64 = delta.doc_lengths.iter().map(|(_, &dl)| u64::from(dl)).sum();
        (docs, docs as i64, tot as i64)
    } else {
        (
            delta.row_entries,
            delta.doc_count_delta,
            delta.total_doc_len_delta,
        )
    };

    writer.finish(
        row_entries,
        doc_count_delta,
        total_doc_len_delta,
        &deleted,
        &written_docs,
        &dirty_by_ts,
    )
}

/// Streams one or more disjoint-document [`SortedFtsShard64`]s directly into one immutable
/// full-text `.seg` file (used by `CREATE FULLTEXT INDEX` base build and parallel shard spills).
#[allow(clippy::too_many_arguments)]
pub fn write_fts_shards_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    shards: Vec<SortedFtsShard64>,
    as_base: bool,
    at_ts: Timestamp,
) -> Result<IndexSegmentRef> {
    let mut writer = FtsSegmentWriter::create(
        vfs,
        file_id,
        index,
        table,
        columns.to_vec(),
        as_base,
        at_ts,
        at_ts,
        at_ts,
    )?;

    // Merge terms across shards in lexicographic order via min-heap.
    struct ShardCursor {
        idx: usize,
        iter: std::vec::IntoIter<super::ShardTermEntry64>,
        cur: Option<super::ShardTermEntry64>,
    }
    #[derive(Eq, PartialEq)]
    struct HeapItem {
        term: String,
        shard_idx: usize,
    }
    impl Ord for HeapItem {
        fn cmp(&self, other: &Self) -> Ordering {
            other
                .term
                .cmp(&self.term)
                .then_with(|| other.shard_idx.cmp(&self.shard_idx))
        }
    }
    impl PartialOrd for HeapItem {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }

    let mut all_dls: Vec<(u64, u16)> = Vec::new();
    let mut cursors: Vec<ShardCursor> = Vec::with_capacity(shards.len());
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    for (idx, shard) in shards.into_iter().enumerate() {
        all_dls.extend(shard.doc_lengths);
        let mut iter = shard.terms.into_iter();
        let cur = iter.next();
        if let Some(ref e) = cur {
            heap.push(HeapItem {
                term: e.term.clone(),
                shard_idx: idx,
            });
        }
        cursors.push(ShardCursor { idx, iter, cur });
    }

    while let Some(top) = heap.pop() {
        let term = top.term;
        let mut entries: Vec<super::ShardTermEntry64> = Vec::new();
        let first_c = &mut cursors[top.shard_idx];
        if let Some(e) = first_c.cur.take() {
            entries.push(e);
        }
        first_c.cur = first_c.iter.next();
        if let Some(ref next_e) = first_c.cur {
            heap.push(HeapItem {
                term: next_e.term.clone(),
                shard_idx: first_c.idx,
            });
        }
        while let Some(peek) = heap.peek() {
            if peek.term != term {
                break;
            }
            let same = heap.pop().expect("peeked");
            let c = &mut cursors[same.shard_idx];
            if let Some(e) = c.cur.take() {
                entries.push(e);
            }
            c.cur = c.iter.next();
            if let Some(ref next_e) = c.cur {
                heap.push(HeapItem {
                    term: next_e.term.clone(),
                    shard_idx: c.idx,
                });
            }
        }
        if entries.len() == 1 {
            let e = entries.pop().expect("len 1");
            writer.push_term(&e.term, &e.all, &e.positions, e.title.as_ref())?;
        } else {
            let mut merged_all = entries[0].all.clone();
            let mut merged_pos = entries[0].positions.clone();
            let mut merged_title = entries[0].title.clone();
            for e in entries.into_iter().skip(1) {
                merged_all = merged_all.merge_disjoint(&e.all);
                merged_pos = PositionList64::merge_disjoint(&merged_pos, &e.positions);
                merged_title = match (merged_title, e.title) {
                    (None, None) => None,
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (Some(a), Some(b)) => Some(a.merge_disjoint(&b)),
                };
            }
            writer.push_term(&term, &merged_all, &merged_pos, merged_title.as_ref())?;
        }
    }

    // Write sorted document lengths in 4,096-doc chunks.
    all_dls.sort_unstable_by_key(|&(d, _)| d);
    all_dls.dedup_by(|a, b| a.0 == b.0);
    let doc_count = all_dls.len() as u64;
    let total_dl: u64 = all_dls.iter().map(|&(_, dl)| u64::from(dl)).sum();
    let mut written_docs = Candidates::new();
    for chunk in all_dls.chunks(DOC_LEN_BLOCK_DOCS) {
        writer.write_doc_len_block(chunk)?;
        if !as_base {
            for &(d, _) in chunk {
                written_docs.insert(d);
            }
        }
    }

    writer.finish(
        doc_count,
        doc_count as i64,
        total_dl as i64,
        &Candidates::new(),
        &written_docs,
        &BTreeMap::new(),
    )
}

/// Streams a [`super::FtsBulkBuilder64`] directly into a `.seg` file using `O(M)` counting-scatter,
/// zero-allocation singleton term emission, and reused scratch posting buffers.
#[allow(clippy::too_many_arguments)]
pub fn write_fts_bulk_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    builder: super::FtsBulkBuilder64,
    as_base: bool,
    at_ts: Timestamp,
    sync: bool,
) -> Result<IndexSegmentRef> {
    write_fts_scattered_to_segment(
        vfs,
        file_id,
        index,
        table,
        columns,
        builder.into_scattered_shard(),
        as_base,
        at_ts,
        sync,
    )
}

/// Streams a pre-scattered [`super::ScatteredFtsShard64`] directly into a `.seg` file with
/// zero-allocation singleton term emission and reused scratch posting buffers.
#[allow(clippy::too_many_arguments)]
pub fn write_fts_scattered_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    shard: super::ScatteredFtsShard64,
    as_base: bool,
    at_ts: Timestamp,
    sync: bool,
) -> Result<IndexSegmentRef> {
    let mut writer = FtsSegmentWriter::create(
        vfs,
        file_id,
        index,
        table,
        columns.to_vec(),
        as_base,
        at_ts,
        at_ts,
        at_ts,
    )?
    .with_sync(sync);

    let super::ScatteredFtsShard64 {
        vocab_buf,
        vocab_spans,
        order,
        rank_starts,
        mut scattered,
        doc_lengths,
        docs_sorted,
    } = shard;

    let mut all_extra: Vec<(u64, u16)> = Vec::new();
    let mut pos_doc_ids: Vec<u64> = Vec::new();
    let mut pos_offsets: Vec<u32> = Vec::new();
    let mut pos_vals: Vec<u32> = Vec::new();
    let mut title_extra: Vec<(u64, u16)> = Vec::new();

    for (r, &tid) in order.iter().enumerate() {
        let start = rank_starts[r];
        let end = rank_starts[r + 1];
        if start == end {
            continue;
        }
        let (off, len) = vocab_spans[tid as usize];
        let term = std::str::from_utf8(&vocab_buf[off as usize..off as usize + len as usize])
            .expect("interned terms are valid UTF-8");
        let slice = &mut scattered[start..end];
        if slice.len() == 1 {
            let (doc_id, pt) = slice[0];
            writer.push_singleton_term(
                term,
                doc_id,
                pt & super::POS_MASK,
                (pt & super::TITLE_BIT) != 0,
            )?;
            continue;
        }
        if !docs_sorted {
            slice.sort_unstable_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| (a.1 & super::POS_MASK).cmp(&(b.1 & super::POS_MASK)))
            });
        }
        let mut all_bm = Candidates::new();
        all_extra.clear();
        pos_doc_ids.clear();
        pos_offsets.clear();
        pos_offsets.push(0);
        pos_vals.clear();
        let mut title_bm = Candidates::new();
        title_extra.clear();

        let mut i = 0usize;
        while i < slice.len() {
            let doc_id = slice[i].0;
            let mut tf_all: u32 = 0;
            let mut tf_title: u32 = 0;
            while i < slice.len() && slice[i].0 == doc_id {
                let pt = slice[i].1;
                pos_vals.push(pt & super::POS_MASK);
                tf_all = tf_all.saturating_add(1);
                if (pt & super::TITLE_BIT) != 0 {
                    tf_title = tf_title.saturating_add(1);
                }
                i += 1;
            }
            all_bm.insert(doc_id);
            let tf_a16 = tf_all.min(u32::from(u16::MAX)) as u16;
            if tf_a16 >= 2 {
                all_extra.push((doc_id, tf_a16));
            }
            pos_doc_ids.push(doc_id);
            pos_offsets.push(pos_vals.len() as u32);
            if tf_title > 0 {
                title_bm.insert(doc_id);
                let tf_t16 = tf_title.min(u32::from(u16::MAX)) as u16;
                if tf_t16 >= 2 {
                    title_extra.push((doc_id, tf_t16));
                }
            }
        }
        let all_pl = PostingList64::from_parts(all_bm, std::mem::take(&mut all_extra));
        let positions = PositionList64 {
            doc_ids: std::mem::take(&mut pos_doc_ids),
            offsets: std::mem::take(&mut pos_offsets),
            positions: std::mem::take(&mut pos_vals),
        };
        let title_pl = if title_bm.is_empty() {
            None
        } else {
            Some(PostingList64::from_parts(
                title_bm,
                std::mem::take(&mut title_extra),
            ))
        };
        writer.push_term(term, &all_pl, &positions, title_pl.as_ref())?;
        // Reclaim Vec allocations for the next term.
        if let Ok(ex) = Arc::try_unwrap(all_pl.extra_tf) {
            all_extra = ex;
        }
        pos_doc_ids = positions.doc_ids;
        pos_offsets = positions.offsets;
        pos_vals = positions.positions;
        if let Some(tpl) = title_pl
            && let Ok(ex) = Arc::try_unwrap(tpl.extra_tf)
        {
            title_extra = ex;
        }
    }

    let doc_count = doc_lengths.len() as u64;
    let total_dl: u64 = doc_lengths.iter().map(|&(_, dl)| u64::from(dl)).sum();
    let mut written_docs = Candidates::new();
    for chunk in doc_lengths.chunks(DOC_LEN_BLOCK_DOCS) {
        writer.write_doc_len_block(chunk)?;
        if !as_base {
            for &(d, _) in chunk {
                written_docs.insert(d);
            }
        }
    }

    writer.finish(
        doc_count,
        doc_count as i64,
        total_dl as i64,
        &Candidates::new(),
        &written_docs,
        &BTreeMap::new(),
    )
}

/// Streaming uncached term cursor over one [`FtsSegmentReader`].
struct FtsTermCursor<'a> {
    reader: &'a FtsSegmentReader,
    next_block: usize,
    entries: std::vec::IntoIter<FtsDictEntry>,
}

impl<'a> FtsTermCursor<'a> {
    fn new(reader: &'a FtsSegmentReader) -> Self {
        Self {
            reader,
            next_block: 0,
            entries: Vec::new().into_iter(),
        }
    }

    fn next_entry(&mut self) -> Result<Option<FtsDictEntry>> {
        loop {
            if let Some(e) = self.entries.next() {
                return Ok(Some(e));
            }
            if self.next_block >= self.reader.meta.dict_dir.len() {
                return Ok(None);
            }
            let blk = self.reader.read_dict_block_uncached(self.next_block)?;
            self.next_block += 1;
            self.entries = blk.into_iter();
        }
    }
}

/// Streaming uncached `(doc_id, dl)` cursor over one [`FtsSegmentReader`].
struct FtsDocLenCursor<'a> {
    reader: &'a FtsSegmentReader,
    next_block: usize,
    pairs: std::vec::IntoIter<(u64, u16)>,
}

impl<'a> FtsDocLenCursor<'a> {
    fn new(reader: &'a FtsSegmentReader) -> Self {
        Self {
            reader,
            next_block: 0,
            pairs: Vec::new().into_iter(),
        }
    }

    fn next_pair(&mut self) -> Result<Option<(u64, u16)>> {
        loop {
            if let Some(p) = self.pairs.next() {
                return Ok(Some(p));
            }
            if self.next_block >= self.reader.meta.doc_len_dir.len() {
                return Ok(None);
            }
            let blk = self.reader.read_doc_len_block_uncached(self.next_block)?;
            self.next_block += 1;
            let vec: Vec<(u64, u16)> = match blk {
                DocLenBlock::Dense {
                    first_doc_id,
                    lengths,
                    ..
                } => lengths
                    .into_iter()
                    .enumerate()
                    .map(|(i, dl)| (first_doc_id + i as u64, dl))
                    .collect(),
                DocLenBlock::Sparse { doc_ids, lengths } => {
                    doc_ids.into_iter().zip(lengths).collect()
                }
            };
            self.pairs = vec.into_iter();
        }
    }
}

/// Streaming uncached k-way merge of `base` (optional) and `deltas` (chronological, oldest first)
/// into a single new base (`into_base = true`) or merged delta (`into_base = false`) `.seg` file.
#[allow(clippy::too_many_arguments)]
pub fn merge_fts_segments(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    base: Option<&FtsSegmentReader>,
    deltas: &[Arc<FtsSegmentReader>],
    into_base: bool,
    version_horizon: Timestamp,
) -> Result<IndexSegmentRef> {
    merge_fts_segments_with_sync(
        vfs,
        file_id,
        index,
        table,
        columns,
        base,
        deltas,
        into_base,
        version_horizon,
        true,
        false,
    )
}

/// Like [`merge_fts_segments`], allowing callers to skip `fsync` on temporary spill files
/// (`sync = false`) and skip cross-segment overwrite masking when `disjoint = true` (e.g.
/// parallel base-build shards from one MVCC snapshot with pairwise-disjoint `doc_id`s).
#[allow(clippy::too_many_arguments)]
pub fn merge_fts_segments_with_sync(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    base: Option<&FtsSegmentReader>,
    deltas: &[Arc<FtsSegmentReader>],
    into_base: bool,
    version_horizon: Timestamp,
    sync: bool,
    disjoint: bool,
) -> Result<IndexSegmentRef> {
    if base.is_some() && !into_base {
        return Err(Error::InvalidQuery {
            message: "merge_fts_segments cannot include base segment when into_base is false"
                .to_owned(),
        });
    }
    let mut inputs: Vec<&FtsSegmentReader> = Vec::with_capacity(deltas.len() + 1);
    if let Some(b) = base {
        inputs.push(b);
    }
    for d in deltas {
        inputs.push(d.as_ref());
    }
    if inputs.is_empty() {
        return Err(Error::InvalidQuery {
            message: "merge_fts_segments called with zero inputs".to_owned(),
        });
    }

    let n = inputs.len();
    // Compute `mask_above[i]`: documents deleted or rewritten in any strictly newer segment `j > i`.
    // Disjoint snapshot base-build shards have zero deletes and pairwise-disjoint documents.
    let mut mask_above: Vec<Candidates> = vec![Candidates::new(); n];
    if disjoint {
        debug_assert!(
            inputs.iter().all(|r| r.meta.deleted.is_empty()),
            "disjoint FTS merge inputs must have empty deleted bitmaps"
        );
    } else {
        let mut running = Candidates::new();
        for i in (0..n).rev() {
            mask_above[i] = running.clone();
            running.or_assign(&inputs[i].meta.deleted);
            running.or_assign(&inputs[i].meta.written_docs);
        }
    }

    let min_ts = inputs
        .iter()
        .map(|r| r.meta.min_ts)
        .filter(|&t| t != Timestamp::ZERO)
        .min()
        .unwrap_or(Timestamp::ZERO);
    let max_ts = inputs
        .iter()
        .map(|r| r.meta.max_ts)
        .max()
        .unwrap_or(Timestamp::ZERO);
    let max_lower = inputs
        .iter()
        .map(|r| r.meta.lower_ts)
        .max()
        .unwrap_or(Timestamp::ZERO);
    let eff_lower = max_lower.max(version_horizon).min(max_ts);

    let mut writer = FtsSegmentWriter::create(
        vfs,
        file_id,
        index,
        table,
        columns.to_vec(),
        into_base,
        min_ts,
        max_ts,
        eff_lower,
    )?
    .with_sync(sync);

    // 1. Streaming k-way term merge (oldest -> newest so newer entries override masked older ones).
    #[derive(Eq, PartialEq)]
    struct TermHeapItem {
        term: String,
        src: usize,
    }
    impl Ord for TermHeapItem {
        fn cmp(&self, other: &Self) -> Ordering {
            other
                .term
                .cmp(&self.term)
                .then_with(|| other.src.cmp(&self.src))
        }
    }
    impl PartialOrd for TermHeapItem {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }

    let mut term_cursors: Vec<(FtsTermCursor<'_>, Option<FtsDictEntry>)> = Vec::with_capacity(n);
    let mut term_heap: BinaryHeap<TermHeapItem> = BinaryHeap::new();
    for (src, &reader) in inputs.iter().enumerate() {
        let mut cur = FtsTermCursor::new(reader);
        let next = cur.next_entry()?;
        if let Some(ref e) = next {
            term_heap.push(TermHeapItem {
                term: e.term.to_string(),
                src,
            });
        }
        term_cursors.push((cur, next));
    }

    while let Some(top) = term_heap.pop() {
        let term = top.term;
        let mut srcs: Vec<(usize, FtsDictEntry)> = Vec::new();
        {
            let (cur, slot) = &mut term_cursors[top.src];
            if let Some(e) = slot.take() {
                srcs.push((top.src, e));
            }
            *slot = cur.next_entry()?;
            if let Some(ref e) = *slot {
                term_heap.push(TermHeapItem {
                    term: e.term.to_string(),
                    src: top.src,
                });
            }
        }
        while let Some(peek) = term_heap.peek() {
            if peek.term != term {
                break;
            }
            let same = term_heap.pop().expect("peeked");
            let (cur, slot) = &mut term_cursors[same.src];
            if let Some(e) = slot.take() {
                srcs.push((same.src, e));
            }
            *slot = cur.next_entry()?;
            if let Some(ref e) = *slot {
                term_heap.push(TermHeapItem {
                    term: e.term.to_string(),
                    src: same.src,
                });
            }
        }
        // Zero-allocation fast path for singleton terms appearing in only one source segment.
        if srcs.len() == 1 {
            let (src, ref entry) = srcs[0];
            if let FtsAllRef::Singleton { doc_id, pos } = entry.all {
                if !mask_above[src].contains(doc_id) {
                    writer.push_singleton_term(&term, doc_id, pos, entry.title.is_some())?;
                }
                continue;
            }
        }
        // Sort ascending by `src` (oldest -> newest).
        srcs.sort_unstable_by_key(|(s, _)| *s);

        let mut merged_all: Option<PostingList64> = None;
        let mut merged_pos: Option<PositionList64> = None;
        let mut merged_title: Option<PostingList64> = None;

        for (src, entry) in srcs {
            let reader = inputs[src];
            let mask = &mask_above[src];
            let raw_all = reader.read_all_posting_uncached(entry.all)?;
            let filtered_all = if mask.is_empty() {
                raw_all.clone()
            } else {
                let Some(fa) = raw_all.subtract_docs(mask) else {
                    continue;
                };
                fa
            };
            let raw_pos = reader.read_positions_uncached(entry.all)?;
            let filtered_pos = if mask.is_empty() {
                raw_pos
            } else {
                raw_pos.filter_out(mask)
            };
            let filtered_title = match entry.title {
                Some(tr) => {
                    let raw_t = reader.read_title_posting_uncached(tr, &raw_all)?;
                    if mask.is_empty() {
                        Some(raw_t)
                    } else {
                        raw_t.subtract_docs(mask)
                    }
                }
                None => None,
            };
            merged_all = Some(match merged_all {
                None => filtered_all,
                Some(acc) => acc.merge_disjoint(&filtered_all),
            });
            merged_pos = Some(match merged_pos {
                None => filtered_pos,
                Some(acc) => PositionList64::merge_disjoint(&acc, &filtered_pos),
            });
            if let Some(ft) = filtered_title {
                merged_title = Some(match merged_title {
                    None => ft,
                    Some(acc) => acc.merge_disjoint(&ft),
                });
            }
        }
        if let (Some(all), Some(pos)) = (merged_all, merged_pos) {
            writer.push_term(&term, &all, &pos, merged_title.as_ref())?;
        }
    }

    // 2. Streaming k-way document-length merge in sorted 64-bit `doc_id` order.
    #[derive(Eq, PartialEq)]
    struct DlHeapItem {
        doc_id: u64,
        src: usize,
        dl: u16,
    }
    impl Ord for DlHeapItem {
        fn cmp(&self, other: &Self) -> Ordering {
            other
                .doc_id
                .cmp(&self.doc_id)
                .then_with(|| other.src.cmp(&self.src))
        }
    }
    impl PartialOrd for DlHeapItem {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }

    let mut dl_cursors: Vec<FtsDocLenCursor<'_>> =
        inputs.iter().map(|&r| FtsDocLenCursor::new(r)).collect();
    let mut dl_heap: BinaryHeap<DlHeapItem> = BinaryHeap::new();
    for (src, cur) in dl_cursors.iter_mut().enumerate() {
        if let Some((doc_id, dl)) = cur.next_pair()? {
            dl_heap.push(DlHeapItem { doc_id, src, dl });
        }
    }

    let mut dl_chunk: Vec<(u64, u16)> = Vec::with_capacity(DOC_LEN_BLOCK_DOCS);
    let mut surviving_docs: u64 = 0;
    let mut surviving_total_dl: u64 = 0;
    let mut written_docs = Candidates::new();

    while let Some(item) = dl_heap.pop() {
        if let Some((next_d, next_dl)) = dl_cursors[item.src].next_pair()? {
            dl_heap.push(DlHeapItem {
                doc_id: next_d,
                src: item.src,
                dl: next_dl,
            });
        }
        if mask_above[item.src].contains(item.doc_id) {
            continue;
        }
        surviving_docs = surviving_docs.saturating_add(1);
        surviving_total_dl = surviving_total_dl.saturating_add(u64::from(item.dl));
        if !into_base {
            written_docs.insert(item.doc_id);
        }
        dl_chunk.push((item.doc_id, item.dl));
        if dl_chunk.len() >= DOC_LEN_BLOCK_DOCS {
            writer.write_doc_len_block(&dl_chunk)?;
            dl_chunk.clear();
        }
    }
    if !dl_chunk.is_empty() {
        writer.write_doc_len_block(&dl_chunk)?;
    }

    // 3. Combine tombstones, dirty sets (pruned above `version_horizon`), and signed stats.
    let mut deleted = Candidates::new();
    if !into_base {
        for r in &inputs {
            deleted.or_assign(&r.meta.deleted);
        }
    }
    let mut dirty_by_ts: BTreeMap<Timestamp, Candidates> = BTreeMap::new();
    for r in &inputs {
        for (&ts, bm) in r.meta.dirty_by_ts.range((
            std::ops::Bound::Excluded(version_horizon),
            std::ops::Bound::Unbounded,
        )) {
            if !bm.is_empty() {
                dirty_by_ts
                    .entry(ts)
                    .and_modify(|acc| acc.or_assign(bm))
                    .or_insert_with(|| bm.clone());
            }
        }
    }

    let (row_entries, doc_count_delta, total_doc_len_delta) = if into_base {
        (
            surviving_docs,
            surviving_docs as i64,
            surviving_total_dl as i64,
        )
    } else {
        let re: u64 = inputs.iter().map(|r| r.meta.row_entries).sum();
        let dc: i64 = inputs.iter().map(|r| r.meta.doc_count_delta).sum();
        let dl: i64 = inputs.iter().map(|r| r.meta.total_doc_len_delta).sum();
        (re, dc, dl)
    };

    writer.finish(
        row_entries,
        doc_count_delta,
        total_doc_len_delta,
        &deleted,
        &written_docs,
        &dirty_by_ts,
    )
}

impl crate::segment::SegmentReader for FtsSegmentReader {
    #[inline]
    fn reader_info(&self) -> crate::segment::SegmentReaderInfo {
        let m = self.meta();
        crate::segment::SegmentReaderInfo {
            seg_ref: self.segment_ref(),
            lower_ts: m.lower_ts,
            min_ts: m.min_ts,
        }
    }
    fn metadata_bytes(&self) -> u64 {
        self.meta().memory_bytes()
    }
    fn defer_retire(&self, queue: rizzdb_log::checkpoint::RetireQueue) {
        Self::defer_retire(self, queue);
    }
}
