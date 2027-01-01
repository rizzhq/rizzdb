//! Block-cached immutable full-text `.seg` reader and block/metadata decoders.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use rizzdb_core::{ColumnId, IndexId, MemoryClass, MemoryManager, Result, TableId, Timestamp};
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::{FileId, FileKind, FileRef};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};
use rizzdb_log::{Vfs, crc32c};

use crate::fts::automaton::{BLOCK_BLOOM_BYTES, BlockBloom};
use crate::fts::{decode_uvarint, decode_uvarint64};
use crate::pbitmap::Candidates;
use crate::segment::cache::{
    MeteredBuf, NoopSegmentCache, SegmentCache, get_cached, insert_cached,
};
use crate::segment::container::{
    SEG_META_HEADER_LEN, SEG_META_TS_RANGE_LEN, get_seg_meta_header, get_seg_meta_ts_range,
    open_segment_in, verify_seg_ref_matches,
};

use super::super::{
    DICT_BLOCK_TERMS, DOC_LEN_BLOCK_DOCS, DocLenBlock, PositionList64, PostingList64,
    WAND_BLOCK_SHIFT, decode_posting64_blob_in,
};
use super::{
    DocLenBlockRef, FLAG_ALL_SINGLETON, FLAG_HAS_TITLE, FLAG_TITLE_SAME_AS_ALL,
    FLAG_TITLE_SINGLETON, FTS_FORMAT_VERSION, FtsAllRef, FtsDictEntry, FtsSegmentExpect,
    FtsSegmentMeta, FtsSparseBlockRef, FtsTitleRef, PART_DICT_BLOCK, PART_DOC_LENS, PART_POSITIONS,
    PART_POSTING, corrupted,
};

/// Uncompressed-avoidance handle to a term's on-disk position list for streaming compaction merges
/// and O(1)-memory integrity verification.
pub(super) enum RawPositionsSource {
    Singleton { doc_id: u64, pos: u32 },
    Blob { file_name: String, raw: MeteredBuf },
}

/// Zero-allocation streaming iterator and structural validator over a CRC-32C-verified
/// `PositionList64` blob.
pub(super) struct RawPositionsIter<'a> {
    file: &'a str,
    body: &'a [u8],
    pos: usize,
    remaining: usize,
    prev_doc: u64,
    first: bool,
}

impl<'a> RawPositionsIter<'a> {
    /// Verifies the trailing CRC-32C and header of `raw` and returns a streaming doc cursor.
    pub(super) fn verify_blob(file: &'a str, raw: &'a [u8]) -> Result<Self> {
        if raw.len() < 5 {
            return Err(corrupted(file, "truncated fts positions blob"));
        }
        let body_len = raw.len() - 4;
        let expected = u32::from_le_bytes(raw[body_len..].try_into().expect("4 bytes"));
        if crc32c(&raw[..body_len]) != expected {
            return Err(corrupted(file, "fts positions blob crc mismatch"));
        }
        Self::from_verified_blob(file, raw)
    }

    /// Creates a streaming doc cursor over a blob whose CRC-32C was already verified in Pass 1.
    pub(super) fn from_verified_blob(file: &'a str, raw: &'a [u8]) -> Result<Self> {
        let body = &raw[..raw.len() - 4];
        let mut pos = 0usize;
        let remaining = decode_uvarint(body, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts positions doc count"))?
            as usize;
        Ok(Self {
            file,
            body,
            pos,
            remaining,
            prev_doc: 0,
            first: true,
        })
    }

    /// Returns the next `(doc_id, encoded_positions_tail)` pair, validating ascending `doc_id`
    /// deltas, non-empty strictly ascending position deltas, and absence of trailing bytes at EOF.
    pub(super) fn next_doc(&mut self) -> Result<Option<(u64, &'a [u8])>> {
        if self.remaining == 0 {
            if self.pos != self.body.len() {
                return Err(corrupted(self.file, "trailing bytes in fts positions blob"));
            }
            return Ok(None);
        }
        let delta = decode_uvarint64(self.body, &mut self.pos)
            .ok_or_else(|| corrupted(self.file, "truncated fts positions doc delta"))?;
        let doc_id = if self.first {
            self.first = false;
            delta
        } else {
            if delta == 0 {
                return Err(corrupted(
                    self.file,
                    "fts positions doc_ids not strictly ascending",
                ));
            }
            self.prev_doc
                .checked_add(delta)
                .ok_or_else(|| corrupted(self.file, "fts positions doc_id overflow"))?
        };
        self.prev_doc = doc_id;
        let tail_start = self.pos;
        let n_pos = decode_uvarint(self.body, &mut self.pos)
            .ok_or_else(|| corrupted(self.file, "truncated fts positions count"))?
            as usize;
        if n_pos == 0 {
            return Err(corrupted(
                self.file,
                "fts positions entry has zero positions",
            ));
        }
        if n_pos > self.body.len().saturating_sub(self.pos) {
            return Err(corrupted(
                self.file,
                "fts positions count exceeds remaining bytes",
            ));
        }
        let mut prev_p = 0u32;
        for j in 0..n_pos {
            let pd = decode_uvarint(self.body, &mut self.pos)
                .ok_or_else(|| corrupted(self.file, "truncated fts position delta"))?;
            let p = if j == 0 {
                pd
            } else {
                if pd == 0 {
                    return Err(corrupted(
                        self.file,
                        "fts positions not strictly ascending within document",
                    ));
                }
                prev_p
                    .checked_add(pd)
                    .ok_or_else(|| corrupted(self.file, "fts position overflow"))?
            };
            prev_p = p;
        }
        self.remaining -= 1;
        Ok(Some((doc_id, &self.body[tail_start..self.pos])))
    }

    /// Validates in O(1) RAM that every document entry in this positions blob matches
    /// `all_posting` 1:1 in `doc_id` order and per-document term frequency.
    pub(super) fn verify_against_posting(&mut self, all_posting: &PostingList64) -> Result<()> {
        let mut posting_docs = all_posting.bm.iter();
        while let Some((doc_id, tail)) = self.next_doc()? {
            let Some(expected_doc) = posting_docs.next() else {
                return Err(corrupted(
                    self.file,
                    format!("fts positions contains extra doc_id {doc_id} absent from posting"),
                ));
            };
            if doc_id != expected_doc {
                return Err(corrupted(
                    self.file,
                    format!(
                        "fts positions doc_id {doc_id} differs from posting doc_id {expected_doc}"
                    ),
                ));
            }
            let mut pos = 0usize;
            let n_pos = decode_uvarint(tail, &mut pos)
                .ok_or_else(|| corrupted(self.file, "truncated fts positions count"))?;
            let pos_tf = u16::try_from(n_pos).unwrap_or(u16::MAX);
            let want_tf = all_posting.tf_present(doc_id);
            if pos_tf != want_tf {
                return Err(corrupted(
                    self.file,
                    format!(
                        "fts positions count {n_pos} (clamped {pos_tf}) for doc_id {doc_id} != posting tf {want_tf}"
                    ),
                ));
            }
        }
        if let Some(missing_doc) = posting_docs.next() {
            return Err(corrupted(
                self.file,
                format!("fts positions missing posting doc_id {missing_doc}"),
            ));
        }
        Ok(())
    }

    /// Decodes the first position `u32` (or `0` if empty) from an encoded per-doc tail slice.
    pub(super) fn first_pos_of_tail(file: &str, tail: &[u8]) -> Result<u32> {
        let mut pos = 0usize;
        let n_pos = decode_uvarint(tail, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts positions count"))?;
        if n_pos == 0 {
            return Ok(0);
        }
        decode_uvarint(tail, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts position delta"))
    }
}

/// Block-cached immutable reader for one full-text `.seg` file (`IndexSegmentFamily::Fulltext`).
///
/// Supports deferred file retirement (`ADR-0036`): calling [`Self::defer_retire`] ensures the
/// underlying VFS file handle closes before queuing deletion on final `Arc` drop.
pub struct FtsSegmentReader {
    pub(super) file_name: String,
    pub(super) file_ref: FileRef,
    meta_offset: u64,
    file: Option<crate::segment::cache::SegmentFile>,
    pub(super) meta: FtsSegmentMeta,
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
        Self::open_in(vfs, seg_ref, expect, cache, MemoryClass::Query)
    }

    /// Like [`Self::open`], charging metadata read and decode buffers explicitly to `class`.
    pub fn open_in(
        vfs: &dyn Vfs,
        seg_ref: &IndexSegmentRef,
        expect: &FtsSegmentExpect,
        cache: Arc<dyn SegmentCache>,
        class: MemoryClass,
    ) -> Result<Self> {
        let (opened, meta_bytes, _raw_meta_guard) = open_segment_in(
            vfs,
            seg_ref,
            IndexSegmentFamily::Fulltext,
            cache.as_ref(),
            class,
        )?;
        let memory = cache.memory();
        let meta_offset = opened.footer.meta_offset;
        let (meta, meta_row_count) = decode_meta(
            &opened.name,
            &meta_bytes,
            opened.footer.block_count,
            meta_offset,
            expect.index,
            expect.table,
            expect.is_base,
            &memory,
            class,
        )?;
        let derived_row_count = if meta.is_base {
            meta.doc_count_delta.max(0) as u64
        } else {
            meta.row_entries
        };
        if meta.columns != expect.columns || meta_row_count != derived_row_count {
            return Err(corrupted(
                &opened.name,
                "segment metadata identity mismatch",
            ));
        }
        verify_seg_ref_matches(
            &opened.name,
            IndexSegmentFamily::Fulltext,
            meta.is_base,
            meta.min_ts,
            meta.max_ts,
            meta_row_count,
            seg_ref,
            &opened.footer,
            meta.dict_dir.len(),
        )?;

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
        self.decode_dict_block_checked(b, &raw, &memory, MemoryClass::Query)
    }

    /// Like [`Self::read_dict_block_uncached`], charging raw and decoded buffers explicitly to
    /// `class`.
    pub(super) fn read_dict_block_uncached_in(
        &self,
        block_idx: usize,
        class: MemoryClass,
    ) -> Result<Vec<FtsDictEntry>> {
        let b = &self.meta.dict_dir[block_idx];
        let memory = self.cache.memory();
        let raw =
            self.file_handle()?
                .read_at_in(b.block_off, b.block_len as usize, &memory, class)?;
        self.decode_dict_block_checked(b, &raw, &memory, class)
    }

    fn decode_dict_block_checked(
        &self,
        b: &FtsSparseBlockRef,
        raw: &[u8],
        memory: &Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Vec<FtsDictEntry>> {
        let entries = decode_dict_block(&self.file_name, raw, self.meta_offset, memory, class)?;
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

    /// Reads `all` [`PostingList64`] uncached under `MemoryClass::Query`.
    pub fn read_all_posting_uncached(&self, all_ref: FtsAllRef) -> Result<PostingList64> {
        self.read_all_posting_uncached_in(all_ref, MemoryClass::Query)
    }

    /// Reads `all` [`PostingList64`] uncached, charging decoded memory to `class`.
    pub(super) fn read_all_posting_uncached_in(
        &self,
        all_ref: FtsAllRef,
        class: MemoryClass,
    ) -> Result<PostingList64> {
        match all_ref {
            FtsAllRef::Singleton { doc_id, .. } => Ok(PostingList64::singleton(doc_id)),
            FtsAllRef::Range { offset, len, .. } => {
                self.read_posting_blob_uncached(offset, len, class)
            }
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

    /// Reads `title` [`PostingList64`] uncached under `MemoryClass::Query`.
    pub fn read_title_posting_uncached(
        &self,
        tr: FtsTitleRef,
        all_posting: &PostingList64,
    ) -> Result<PostingList64> {
        self.read_title_posting_uncached_in(tr, all_posting, MemoryClass::Query)
    }

    /// Reads `title` [`PostingList64`] uncached, charging decoded memory to `class`.
    pub(super) fn read_title_posting_uncached_in(
        &self,
        tr: FtsTitleRef,
        all_posting: &PostingList64,
        class: MemoryClass,
    ) -> Result<PostingList64> {
        match tr {
            FtsTitleRef::SameAsAll => Ok(all_posting.clone()),
            FtsTitleRef::Singleton(doc_id) => Ok(PostingList64::singleton(doc_id)),
            FtsTitleRef::Range { offset, len, .. } => {
                self.read_posting_blob_uncached(offset, len, class)
            }
        }
    }

    fn read_posting_blob_cached(&self, offset: u64, len: u32) -> Result<Arc<PostingList64>> {
        if let Some(hit) =
            get_cached::<PostingList64>(self.cache.as_ref(), self.file_ref.id, offset, PART_POSTING)
        {
            return Ok(hit);
        }
        let memory = self.cache.memory();
        let raw = self.file_handle()?.read_at(offset, len as usize, &memory)?;
        let pl = decode_posting64_blob_in(&self.file_name, &raw, &memory, MemoryClass::Query)?;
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

    fn read_posting_blob_uncached(
        &self,
        offset: u64,
        len: u32,
        class: MemoryClass,
    ) -> Result<PostingList64> {
        let memory = self.cache.memory();
        let raw = self
            .file_handle()?
            .read_at_in(offset, len as usize, &memory, class)?;
        decode_posting64_blob_in(&self.file_name, &raw, &memory, class)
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

    /// Reads [`PositionList64`] uncached under `MemoryClass::Query`.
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
                super::super::decode_positions64_blob_metered(
                    &self.file_name,
                    &raw,
                    &memory,
                    MemoryClass::Query,
                )
            }
        }
    }

    /// Reads the raw delta-varint positions blob uncached, charging the raw buffer explicitly to
    /// `class` (for zero-expansion streaming merges and integrity verification).
    pub(super) fn read_positions_raw_uncached_in(
        &self,
        all_ref: FtsAllRef,
        class: MemoryClass,
    ) -> Result<RawPositionsSource> {
        match all_ref {
            FtsAllRef::Singleton { doc_id, pos } => {
                Ok(RawPositionsSource::Singleton { doc_id, pos })
            }
            FtsAllRef::Range {
                pos_offset,
                pos_len,
                ..
            } => {
                let memory = self.cache.memory();
                let raw =
                    self.file_handle()?
                        .read_at_in(pos_offset, pos_len as usize, &memory, class)?;
                Ok(RawPositionsSource::Blob {
                    file_name: self.file_name.clone(),
                    raw,
                })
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
        self.decode_doc_len_block_checked(d, &raw, &memory, MemoryClass::Query)
    }

    /// Like [`Self::read_doc_len_block_uncached`], charging raw and decoded buffers explicitly to
    /// `class`.
    pub(super) fn read_doc_len_block_uncached_in(
        &self,
        idx: usize,
        class: MemoryClass,
    ) -> Result<DocLenBlock> {
        let d = &self.meta.doc_len_dir[idx];
        let memory = self.cache.memory();
        let raw =
            self.file_handle()?
                .read_at_in(d.block_off, d.block_len as usize, &memory, class)?;
        self.decode_doc_len_block_checked(d, &raw, &memory, class)
    }

    fn decode_doc_len_block_checked(
        &self,
        d: &DocLenBlockRef,
        raw: &[u8],
        memory: &Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<DocLenBlock> {
        let blk = decode_doc_len_block_in(&self.file_name, raw, memory, class)?;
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

fn check_fts_blob_range(file_name: &str, meta_offset: u64, off: u64, len: u32) -> Result<()> {
    if off < 8
        || len < 5
        || off
            .checked_add(u64::from(len))
            .is_none_or(|e| e > meta_offset)
    {
        return Err(corrupted(file_name, "fts blob range out of bounds"));
    }
    Ok(())
}

fn decode_dict_entry(
    file_name: &str,
    body: &[u8],
    meta_offset: u64,
    cur: &mut FtsBytesCursor<'_>,
    prev_bytes: &mut Vec<u8>,
    last_term: Option<&str>,
    guard: &mut rizzdb_core::MemoryGuard,
) -> Result<FtsDictEntry> {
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
        .filter(|&e| e <= body.len())
        .ok_or_else(|| corrupted(file_name, "truncated term suffix"))?;
    let term_len = shared.saturating_add(suff_len);
    if term_len > 0 && !guard.try_grow(term_len as u64) {
        return Err(guard.budget_exceeded_error(term_len as u64));
    }
    prev_bytes.truncate(shared);
    prev_bytes.extend_from_slice(&body[cur.pos..suff_end]);
    cur.pos = suff_end;
    let term =
        std::str::from_utf8(prev_bytes).map_err(|_| corrupted(file_name, "non-utf8 fts term"))?;
    if let Some(prev) = last_term
        && term <= prev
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
        check_fts_blob_range(file_name, meta_offset, offset, len)?;
        check_fts_blob_range(file_name, meta_offset, pos_offset, pos_len)?;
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
        check_fts_blob_range(file_name, meta_offset, offset, len)?;
        Some(FtsTitleRef::Range {
            df,
            max_tf,
            offset,
            len,
        })
    };

    Ok(FtsDictEntry {
        term: Box::from(term),
        all,
        title,
    })
}

fn decode_dict_block(
    file_name: &str,
    raw: &[u8],
    meta_offset: u64,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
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
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    let init_bytes = (cap.saturating_mul(std::mem::size_of::<FtsDictEntry>())) as u64;
    if !guard.try_grow(init_bytes) {
        return Err(guard.budget_exceeded_error(init_bytes));
    }
    let mut entries: Vec<FtsDictEntry> = Vec::with_capacity(cap);
    let mut prev_bytes: Vec<u8> = Vec::new();
    for _ in 0..entry_count {
        let last_term = entries.last().map(|e| e.term.as_ref());
        let entry = decode_dict_entry(
            file_name,
            body,
            meta_offset,
            &mut cur,
            &mut prev_bytes,
            last_term,
            &mut guard,
        )?;
        entries.push(entry);
    }
    if cur.pos != body_len {
        return Err(corrupted(file_name, "trailing bytes in fts dict block"));
    }
    Ok(entries)
}

fn decode_dense_doc_len_block(
    file_name: &str,
    body: &[u8],
    cur: &mut FtsBytesCursor<'_>,
    guard: &mut rizzdb_core::MemoryGuard,
) -> Result<DocLenBlock> {
    let body_len = body.len();
    if body_len < 1 + 8 + 4 + 2 {
        return Err(corrupted(file_name, "truncated dense doc_len header"));
    }
    let first_doc_id = cur.u64("truncated dense doc_len header")?;
    let count = cur.u32("truncated dense doc_len header")? as usize;
    if count == 0
        || count > DOC_LEN_BLOCK_DOCS
        || first_doc_id.checked_add((count - 1) as u64).is_none()
    {
        return Err(corrupted(
            file_name,
            "dense doc_len range invalid or overflow",
        ));
    }
    let _ = count
        .checked_mul(2)
        .and_then(|n| cur.pos.checked_add(n))
        .and_then(|n| n.checked_add(2))
        .filter(|&e| e <= body_len)
        .ok_or_else(|| corrupted(file_name, "dense doc_len count out of bounds"))?;
    let expected_sub = count.div_ceil(1 << WAND_BLOCK_SHIFT);
    let alloc_bytes = count
        .saturating_add(expected_sub)
        .saturating_mul(std::mem::size_of::<u16>()) as u64;
    if !guard.try_grow(alloc_bytes) {
        return Err(guard.budget_exceeded_error(alloc_bytes));
    }
    let mut lengths = Vec::with_capacity(count.min(body_len.saturating_sub(cur.pos) / 2));
    for _ in 0..count {
        lengths.push(cur.u16("truncated dense doc_len entry")?);
    }
    let n_sub = cur.u16("truncated dense doc_len sub count")? as usize;
    if n_sub != expected_sub || cur.pos + n_sub * 2 != body_len {
        return Err(corrupted(file_name, "dense doc_len sub_min_dl mismatch"));
    }
    let mut sub_min_dl = Vec::with_capacity(n_sub.min(body_len.saturating_sub(cur.pos) / 2));
    for _ in 0..n_sub {
        sub_min_dl.push(cur.u16("truncated dense doc_len sub entry")?);
    }
    Ok(DocLenBlock::Dense {
        first_doc_id,
        lengths,
        sub_min_dl,
    })
}

fn decode_sparse_doc_len_block(
    file_name: &str,
    body: &[u8],
    cur: &mut FtsBytesCursor<'_>,
    guard: &mut rizzdb_core::MemoryGuard,
) -> Result<DocLenBlock> {
    let body_len = body.len();
    if body_len < 1 + 4 {
        return Err(corrupted(file_name, "truncated sparse doc_len header"));
    }
    let count = cur.u32("truncated sparse doc_len header")? as usize;
    if count == 0 || count > DOC_LEN_BLOCK_DOCS {
        return Err(corrupted(file_name, "invalid sparse doc_len block count"));
    }
    let cap = count.min(body_len.saturating_sub(cur.pos) / 3);
    let alloc_bytes =
        cap.saturating_mul(std::mem::size_of::<u64>() + std::mem::size_of::<u16>()) as u64;
    if !guard.try_grow(alloc_bytes) {
        return Err(guard.budget_exceeded_error(alloc_bytes));
    }
    let mut doc_ids = Vec::with_capacity(cap);
    let mut lengths = Vec::with_capacity(cap);
    let mut prev = 0u64;
    for i in 0..count {
        let delta = decode_uvarint64(body, &mut cur.pos)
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
        let dl = cur.u16("truncated sparse dl")?;
        doc_ids.push(d);
        lengths.push(dl);
        prev = d;
    }
    if cur.pos != body_len {
        return Err(corrupted(
            file_name,
            "trailing bytes in sparse doc_len block",
        ));
    }
    Ok(DocLenBlock::Sparse { doc_ids, lengths })
}

#[cfg(all(test, not(loom)))]
pub(in crate::segment::fulltext) fn decode_doc_len_block(
    file_name: &str,
    raw: &[u8],
    memory: &Arc<MemoryManager>,
) -> Result<DocLenBlock> {
    decode_doc_len_block_in(file_name, raw, memory, MemoryClass::Query)
}

pub(in crate::segment::fulltext) fn decode_doc_len_block_in(
    file_name: &str,
    raw: &[u8],
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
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
    let mut cur = FtsBytesCursor::new(file_name, body);
    let kind = cur.u8("truncated fts doc_len block kind")?;
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    match kind {
        0 => decode_dense_doc_len_block(file_name, body, &mut cur, &mut guard),
        1 => decode_sparse_doc_len_block(file_name, body, &mut cur, &mut guard),
        _ => Err(corrupted(file_name, "unknown doc_len block kind")),
    }
}

fn decode_dirty_by_ts(
    file_name: &str,
    buf: &[u8],
    cur: &mut FtsBytesCursor<'_>,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    meta_guard: &mut rizzdb_core::MemoryGuard,
) -> Result<BTreeMap<Timestamp, Candidates>> {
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
            class,
            meta_guard,
        )?;
        dirty_by_ts.insert(ts, bm);
    }
    Ok(dirty_by_ts)
}

fn decode_doc_len_dir(
    file_name: &str,
    buf: &[u8],
    cur: &mut FtsBytesCursor<'_>,
    meta_offset: u64,
    meta_guard: &mut rizzdb_core::MemoryGuard,
) -> Result<Vec<DocLenBlockRef>> {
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
    Ok(doc_len_dir)
}

fn decode_dict_dir(
    file_name: &str,
    buf: &[u8],
    cur: &mut FtsBytesCursor<'_>,
    footer_blocks: u32,
    meta_offset: u64,
    meta_guard: &mut rizzdb_core::MemoryGuard,
) -> Result<Vec<FtsSparseBlockRef>> {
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
    Ok(dict_dir)
}

#[allow(clippy::too_many_arguments)]
fn decode_meta(
    file_name: &str,
    buf: &[u8],
    footer_blocks: u32,
    meta_offset: u64,
    expected_index: IndexId,
    expected_table: TableId,
    expected_is_base: bool,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<(FtsSegmentMeta, u64)> {
    let mut hdr_r = rizzdb_log::codec::Reader::new(buf);
    let (_version, is_base, index, table) = get_seg_meta_header(
        &mut hdr_r,
        file_name,
        &[FTS_FORMAT_VERSION],
        IndexSegmentFamily::Fulltext,
        expected_index,
        expected_table,
        expected_is_base,
    )?;
    let (min_ts, max_ts, lower_ts, row_count) = get_seg_meta_ts_range(&mut hdr_r, file_name)?;
    let mut cur = FtsBytesCursor::new(file_name, buf);
    cur.pos = SEG_META_HEADER_LEN + SEG_META_TS_RANGE_LEN;

    let col_count = cur.u32("truncated meta u32")? as usize;
    let mut columns = Vec::with_capacity(col_count.min(buf.len().saturating_sub(cur.pos) / 4));
    for _ in 0..col_count {
        let raw_c = cur.u32("truncated meta u32")?;
        let c_u16 = u16::try_from(raw_c)
            .map_err(|_| corrupted(file_name, "fts column id out of u16 range"))?;
        columns.push(ColumnId::new(c_u16));
    }
    let row_entries = cur.u64("truncated meta u64")?;
    let doc_count_delta = cur.i64("truncated meta u64")?;
    let total_doc_len_delta = cur.i64("truncated meta u64")?;
    let vocab_size = cur.u64("truncated meta u64")?;
    let global_min_dl = cur.u16("truncated meta u16")?;
    let mut meta_guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    let deleted = crate::segment::container::decode_candidates_varint_guarded(
        buf,
        &mut cur.pos,
        file_name,
        memory,
        class,
        &mut meta_guard,
    )?;
    let written_docs = crate::segment::container::decode_candidates_varint_guarded(
        buf,
        &mut cur.pos,
        file_name,
        memory,
        class,
        &mut meta_guard,
    )?;
    if is_base && (!deleted.is_empty() || !written_docs.is_empty()) {
        return Err(corrupted(
            file_name,
            "fts base segment must not carry deleted or written_docs",
        ));
    }

    let dirty_by_ts = decode_dirty_by_ts(file_name, buf, &mut cur, memory, class, &mut meta_guard)?;
    let doc_len_dir = decode_doc_len_dir(file_name, buf, &mut cur, meta_offset, &mut meta_guard)?;
    let dict_dir = decode_dict_dir(
        file_name,
        buf,
        &mut cur,
        footer_blocks,
        meta_offset,
        &mut meta_guard,
    )?;
    if cur.pos != buf.len() {
        return Err(corrupted(
            file_name,
            "trailing bytes in fts segment metadata",
        ));
    }

    Ok((
        FtsSegmentMeta {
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
        },
        row_count,
    ))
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
