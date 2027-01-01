//! Sequential full-text `.seg` writer and delta/shard/bulk/scattered flush entry points.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, IndexId, Result, TableId, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};
use rizzdb_log::{Vfs, crc32c, crc32c_append};

use crate::fts::automaton::BlockBloom;
use crate::fts::{encode_uvarint, encode_uvarint64};
use crate::pbitmap::Candidates;
use crate::segment::container::{
    SegWriter, encode_candidates_varint, put_seg_meta_header, put_seg_meta_ts_range,
};

use super::super::{
    DICT_BLOCK_TERMS, DOC_LEN_BLOCK_DOCS, DocLenBlock, FtsDelta, PositionList64, PostingList64,
    SortedFtsShard64, encode_positions64_blob, encode_posting64_blob,
};
use super::reader::{RawPositionsIter, RawPositionsSource};
use super::{
    DocLenBlockRef, FLAG_ALL_SINGLETON, FLAG_HAS_TITLE, FLAG_TITLE_SAME_AS_ALL,
    FLAG_TITLE_SINGLETON, FTS_FORMAT_VERSION, FtsAllRef, FtsDictEntry, FtsSparseBlockRef,
    FtsTitleRef,
};

/// Buffered sequential writer for one immutable full-text `.seg` file.
pub(super) struct FtsSegmentWriter {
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
    pub(super) fn create(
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

    pub(super) fn with_sync(mut self, sync: bool) -> Self {
        self.seg.set_sync(sync);
        self
    }

    /// Writes one term's posting/position/title blobs and queues its [`FtsDictEntry`].
    pub(super) fn push_term(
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "fts posting blob exceeds u32 length".to_owned(),
            })?;
            let blob = std::mem::take(&mut self.tmp);
            self.seg.write_bytes(&blob)?;
            self.tmp = blob;

            let pos_offset = self.seg.written();
            self.tmp.clear();
            encode_positions64_blob(positions, &mut self.tmp);
            let pos_len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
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

        self.finish_term(term, all, all_ref, title)
    }

    /// Writes one merged term while stream-merging delta-varint position blobs directly into
    /// `self.seg` with incremental CRC-32C (zero `PositionList64` `Vec<u32>` expansion).
    pub(super) fn push_term_with_raw_positions(
        &mut self,
        term: &str,
        all: &PostingList64,
        raw_sources: &[(RawPositionsSource, &Candidates)],
        title: Option<&PostingList64>,
    ) -> Result<()> {
        if all.bm.is_empty() {
            return Ok(());
        }
        let all_ref =
            if all.bm.len() == 1 && all.max_tf <= 1 {
                let doc_id = all.bm.iter().next().expect("non-empty singleton");
                let pos = find_first_unmasked_pos(raw_sources, doc_id)?.unwrap_or(0);
                FtsAllRef::Singleton { doc_id, pos }
            } else {
                let offset = self.seg.written();
                self.tmp.clear();
                encode_posting64_blob(all, &mut self.tmp);
                let len = u32::try_from(self.tmp.len()).map_err(|_| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "fts posting blob exceeds u32 length".to_owned(),
                })?;
                let blob = std::mem::take(&mut self.tmp);
                self.seg.write_bytes(&blob)?;
                self.tmp = blob;

                let pos_offset = self.seg.written();
                self.write_merged_raw_positions(raw_sources, all.bm.len())?;
                let pos_len = u32::try_from(self.seg.written().saturating_sub(pos_offset))
                    .map_err(|_| Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "fts positions blob exceeds u32 length".to_owned(),
                    })?;

                FtsAllRef::Range {
                    df: all.bm.len(),
                    max_tf: all.max_tf,
                    offset,
                    len,
                    pos_offset,
                    pos_len,
                }
            };

        self.finish_term(term, all, all_ref, title)
    }

    fn write_merged_raw_positions(
        &mut self,
        raw_sources: &[(RawPositionsSource, &Candidates)],
        expected_docs: u64,
    ) -> Result<()> {
        enum SourceCursor<'a> {
            Singleton {
                pending: Option<(u64, u32)>,
            },
            Blob {
                iter: RawPositionsIter<'a>,
                mask: &'a Candidates,
                next: Option<(u64, &'a [u8])>,
            },
        }

        impl<'a> SourceCursor<'a> {
            fn peek_doc_id(&self) -> Option<u64> {
                match self {
                    Self::Singleton { pending } => pending.map(|(d, _)| d),
                    Self::Blob { next, .. } => next.map(|(d, _)| d),
                }
            }

            fn advance(&mut self) -> Result<()> {
                match self {
                    Self::Singleton { pending } => {
                        *pending = None;
                        Ok(())
                    }
                    Self::Blob { iter, mask, next } => {
                        *next = loop {
                            match iter.next_doc()? {
                                Some((d, tail)) if !mask.contains(d) => break Some((d, tail)),
                                Some(_) => continue,
                                None => break None,
                            }
                        };
                        Ok(())
                    }
                }
            }
        }

        fn build_cursors<'a>(
            raw_sources: &'a [(RawPositionsSource, &Candidates)],
            verify_crc: bool,
        ) -> Result<Vec<SourceCursor<'a>>> {
            let mut cursors: Vec<SourceCursor<'a>> = Vec::with_capacity(raw_sources.len());
            for (src, mask) in raw_sources {
                match src {
                    RawPositionsSource::Singleton { doc_id, pos } => {
                        let pending = (!mask.contains(*doc_id)).then_some((*doc_id, *pos));
                        cursors.push(SourceCursor::Singleton { pending });
                    }
                    RawPositionsSource::Blob { file_name, raw } => {
                        let iter = if verify_crc {
                            RawPositionsIter::verify_blob(file_name, raw)?
                        } else {
                            RawPositionsIter::from_verified_blob(file_name, raw)?
                        };
                        let mut c = SourceCursor::Blob {
                            iter,
                            mask,
                            next: None,
                        };
                        c.advance()?;
                        cursors.push(c);
                    }
                }
            }
            Ok(cursors)
        }

        // Pass 1: verify every blob once and count unique surviving unmasked doc_ids (O(1) RAM,
        // newest-wins deduplication matching `PostingList64::merge_disjoint`).
        let mut total_docs: u32 = 0;
        {
            let mut cursors = build_cursors(raw_sources, true)?;
            loop {
                let mut best_doc: Option<u64> = None;
                for c in &cursors {
                    if let Some(d) = c.peek_doc_id()
                        && best_doc.is_none_or(|b| d < b)
                    {
                        best_doc = Some(d);
                    }
                }
                let Some(doc) = best_doc else {
                    break;
                };
                total_docs = total_docs
                    .checked_add(1)
                    .ok_or_else(|| Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "fts positions doc count exceeds u32".to_owned(),
                    })?;
                for c in &mut cursors {
                    if c.peek_doc_id() == Some(doc) {
                        c.advance()?;
                    }
                }
            }
        }
        if u64::from(total_docs) != expected_docs {
            return Err(Error::checkpoint_corrupted(
                "fts_segment_merge".to_owned(),
                format!(
                    "fts merged positions doc count {total_docs} != posting list df {expected_docs}"
                ),
            ));
        }

        // Pass 2: k-way merge unique surviving docs in strictly ascending doc_id order straight to
        // `self.seg` (skipping redundant CRC-32C; on overlapping unmasked doc_ids, highest cursor
        // index = newest source wins and all tied cursors advance).
        let mut cursors = build_cursors(raw_sources, false)?;

        let mut crc = 0u32;
        let mut hdr = Vec::with_capacity(16);
        encode_uvarint(total_docs, &mut hdr);
        crc = crc32c_append(crc, &hdr);
        self.seg.write_bytes(&hdr)?;

        let mut prev_doc = 0u64;
        let mut emitted = 0u32;
        let mut varint_buf = Vec::with_capacity(24);
        loop {
            let mut best_idx: Option<usize> = None;
            let mut best_doc = u64::MAX;
            for (idx, c) in cursors.iter().enumerate() {
                if let Some(d) = c.peek_doc_id()
                    && (best_idx.is_none() || d < best_doc || d == best_doc)
                {
                    best_idx = Some(idx);
                    best_doc = d;
                }
            }
            let Some(win_idx) = best_idx else {
                break;
            };
            let delta = if emitted == 0 {
                best_doc
            } else {
                best_doc - prev_doc
            };
            prev_doc = best_doc;
            emitted += 1;

            varint_buf.clear();
            encode_uvarint64(delta, &mut varint_buf);
            match &cursors[win_idx] {
                SourceCursor::Singleton { pending } => {
                    let (_, pos) = pending.expect("peeked singleton");
                    encode_uvarint(1, &mut varint_buf);
                    encode_uvarint(pos, &mut varint_buf);
                    crc = crc32c_append(crc, &varint_buf);
                    self.seg.write_bytes(&varint_buf)?;
                }
                SourceCursor::Blob { next, .. } => {
                    let (_, tail) = next.expect("peeked blob");
                    crc = crc32c_append(crc, &varint_buf);
                    self.seg.write_bytes(&varint_buf)?;
                    crc = crc32c_append(crc, tail);
                    self.seg.write_bytes(tail)?;
                }
            }
            for c in &mut cursors {
                if c.peek_doc_id() == Some(best_doc) {
                    c.advance()?;
                }
            }
        }
        debug_assert_eq!(emitted, total_docs);
        self.seg.write_bytes(&crc.to_le_bytes())?;
        Ok(())
    }

    fn finish_term(
        &mut self,
        term: &str,
        all: &PostingList64,
        all_ref: FtsAllRef,
        title: Option<&PostingList64>,
    ) -> Result<()> {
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
                        kind: rizzdb_core::QueryErrorKind::Syntax,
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
    pub(super) fn push_singleton_term(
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
    pub(super) fn write_doc_len_block(&mut self, pairs: &[(u64, u16)]) -> Result<()> {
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
    pub(super) fn finish(
        mut self,
        row_entries: u64,
        doc_count_delta: i64,
        total_doc_len_delta: i64,
        deleted: &Candidates,
        written_docs: &Candidates,
        dirty_by_ts: &BTreeMap<Timestamp, Candidates>,
    ) -> Result<IndexSegmentRef> {
        self.flush_dict_block()?;

        let row_count = if self.is_base {
            doc_count_delta.max(0) as u64
        } else {
            row_entries
        };
        let mut hdr_w = rizzdb_log::codec::Writer::with_capacity(
            crate::segment::container::SEG_META_HEADER_LEN
                + crate::segment::container::SEG_META_TS_RANGE_LEN,
        );
        put_seg_meta_header(
            &mut hdr_w,
            FTS_FORMAT_VERSION,
            IndexSegmentFamily::Fulltext,
            self.is_base,
            self.index,
            self.table,
        );
        put_seg_meta_ts_range(
            &mut hdr_w,
            self.min_ts,
            self.max_ts,
            self.lower_ts,
            row_count,
        );
        let mut meta_buf = hdr_w.into_bytes();
        meta_buf.extend_from_slice(&(self.columns.len() as u32).to_le_bytes());
        for &c in &self.columns {
            meta_buf.extend_from_slice(&u32::from(c.get()).to_le_bytes());
        }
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

        self.seg.finish(
            IndexSegmentFamily::Fulltext,
            &meta_buf,
            self.is_base,
            self.min_ts,
            self.max_ts,
            row_count,
            self.dict_dir.len() as u32,
        )
    }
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
    let max_ts = delta.max_ts;
    let min_ts = if as_base {
        Timestamp::ZERO
    } else {
        delta.min_ts.min(max_ts)
    };
    let eff_lower = lower_ts.max(version_horizon).min(max_ts);
    let mut writer = FtsSegmentWriter::create(
        vfs,
        file_id,
        index,
        table,
        columns.to_vec(),
        as_base,
        min_ts,
        max_ts,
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
        iter: std::vec::IntoIter<super::super::ShardTermEntry64>,
        cur: Option<super::super::ShardTermEntry64>,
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
        let mut entries: Vec<super::super::ShardTermEntry64> = Vec::new();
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

    // Write sorted document lengths in 4,096-doc chunks and finish segment.
    all_dls.sort_unstable_by_key(|&(d, _)| d);
    all_dls.dedup_by(|a, b| a.0 == b.0);
    finish_doc_lengths_segment(writer, &all_dls, as_base)
}

/// Writes sorted document lengths in `DOC_LEN_BLOCK_DOCS` chunks and finishes an FTS segment.
fn finish_doc_lengths_segment(
    mut writer: FtsSegmentWriter,
    doc_lengths: &[(u64, u16)],
    as_base: bool,
) -> Result<IndexSegmentRef> {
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

/// Streams one scattered term slice into [`FtsSegmentWriter`], reusing caller scratch buffers.
#[allow(clippy::too_many_arguments)]
fn emit_scattered_term(
    writer: &mut FtsSegmentWriter,
    term: &str,
    slice: &mut [(u64, u32)],
    docs_sorted: bool,
    all_extra: &mut Vec<(u64, u16)>,
    pos_doc_ids: &mut Vec<u64>,
    pos_offsets: &mut Vec<u32>,
    pos_vals: &mut Vec<u32>,
    title_extra: &mut Vec<(u64, u16)>,
) -> Result<()> {
    if slice.len() == 1 {
        let (doc_id, pt) = slice[0];
        return writer.push_singleton_term(
            term,
            doc_id,
            pt & super::super::POS_MASK,
            (pt & super::super::TITLE_BIT) != 0,
        );
    }
    if !docs_sorted {
        slice.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| (a.1 & super::super::POS_MASK).cmp(&(b.1 & super::super::POS_MASK)))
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
            pos_vals.push(pt & super::super::POS_MASK);
            tf_all = tf_all.saturating_add(1);
            if (pt & super::super::TITLE_BIT) != 0 {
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
    let all_pl = PostingList64::from_parts(all_bm, std::mem::take(all_extra));
    let positions = PositionList64 {
        doc_ids: std::mem::take(pos_doc_ids),
        offsets: std::mem::take(pos_offsets),
        positions: std::mem::take(pos_vals),
    };
    let title_pl = if title_bm.is_empty() {
        None
    } else {
        Some(PostingList64::from_parts(
            title_bm,
            std::mem::take(title_extra),
        ))
    };
    writer.push_term(term, &all_pl, &positions, title_pl.as_ref())?;
    // Reclaim Vec allocations for the next term.
    if let Ok(ex) = Arc::try_unwrap(all_pl.extra_tf) {
        *all_extra = ex;
    }
    *pos_doc_ids = positions.doc_ids;
    *pos_offsets = positions.offsets;
    *pos_vals = positions.positions;
    if let Some(tpl) = title_pl
        && let Ok(ex) = Arc::try_unwrap(tpl.extra_tf)
    {
        *title_extra = ex;
    }
    Ok(())
}

/// Streams a [`super::super::FtsBulkBuilder64`] directly into a `.seg` file using `O(M)` counting-scatter,
/// zero-allocation singleton term emission, and reused scratch posting buffers.
#[allow(clippy::too_many_arguments)]
pub fn write_fts_bulk_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    builder: super::super::FtsBulkBuilder64,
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

/// Streams a pre-scattered [`super::super::ScatteredFtsShard64`] directly into a `.seg` file with
/// zero-allocation singleton term emission and reused scratch posting buffers.
#[allow(clippy::too_many_arguments)]
pub fn write_fts_scattered_to_segment(
    vfs: &dyn Vfs,
    file_id: FileId,
    index: IndexId,
    table: TableId,
    columns: &[ColumnId],
    shard: super::super::ScatteredFtsShard64,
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

    let super::super::ScatteredFtsShard64 {
        vocab_buf,
        vocab_spans,
        order,
        rank_starts,
        mut scattered,
        doc_lengths,
        docs_sorted,
    } = shard;

    let mut all_extra = Vec::new();
    let mut pos_doc_ids = Vec::new();
    let mut pos_offsets = Vec::new();
    let mut pos_vals = Vec::new();
    let mut title_extra = Vec::new();
    for (r, &tid) in order.iter().enumerate() {
        let start = rank_starts[r];
        let end = rank_starts[r + 1];
        if start == end {
            continue;
        }
        let (off, len) = vocab_spans[tid as usize];
        let term = std::str::from_utf8(&vocab_buf[off as usize..off as usize + len as usize])
            .expect("interned terms are valid UTF-8");
        emit_scattered_term(
            &mut writer,
            term,
            &mut scattered[start..end],
            docs_sorted,
            &mut all_extra,
            &mut pos_doc_ids,
            &mut pos_offsets,
            &mut pos_vals,
            &mut title_extra,
        )?;
    }

    finish_doc_lengths_segment(writer, &doc_lengths, as_base)
}

/// Finds the first position of unmasked `target_doc` across raw position sources without
/// materializing `PositionList64`.
fn find_first_unmasked_pos(
    raw_sources: &[(RawPositionsSource, &Candidates)],
    target_doc: u64,
) -> Result<Option<u32>> {
    for (src, mask) in raw_sources.iter().rev() {
        match src {
            RawPositionsSource::Singleton { doc_id, pos } => {
                if *doc_id == target_doc && !mask.contains(*doc_id) {
                    return Ok(Some(*pos));
                }
            }
            RawPositionsSource::Blob { file_name, raw } => {
                let mut it = RawPositionsIter::verify_blob(file_name, raw)?;
                while let Some((doc_id, tail)) = it.next_doc()? {
                    if doc_id == target_doc && !mask.contains(doc_id) {
                        return Ok(Some(RawPositionsIter::first_pos_of_tail(file_name, tail)?));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::fulltext::format::FtsSegmentExpect;
    use crate::segment::fulltext::format::reader::FtsSegmentReader;
    use rizzdb_core::MemoryManager;
    use rizzdb_log::SimVfs;

    #[test]
    fn raw_positions_merge_deduplicates_overlapping_unmasked_docs_newest_wins() {
        let vfs = SimVfs::new(42);
        let index = IndexId::new(1);
        let table = TableId::new(1);
        let columns = vec![ColumnId::new(1)];
        let ts = Timestamp::new(1);
        let expect = FtsSegmentExpect {
            index,
            table,
            columns: columns.clone(),
            is_base: true,
        };

        // Write an older segment containing docs [10 -> [1, 2], 20 -> [5]].
        let mut old_bm = Candidates::new();
        old_bm.insert(10);
        old_bm.insert(20);
        let old_all = PostingList64::from_parts(old_bm, vec![(10, 2)]);
        let old_pos = PositionList64 {
            doc_ids: vec![10, 20],
            offsets: vec![0, 2, 3],
            positions: vec![1, 2, 5],
        };
        let mut old_writer = FtsSegmentWriter::create(
            &vfs,
            FileId(1),
            index,
            table,
            columns.clone(),
            true,
            ts,
            ts,
            ts,
        )
        .unwrap();
        old_writer
            .push_term("rust", &old_all, &old_pos, None)
            .unwrap();
        old_writer.write_doc_len_block(&[(10, 3), (20, 4)]).unwrap();
        let old_ref = old_writer
            .finish(
                2,
                2,
                7,
                &Candidates::new(),
                &Candidates::new(),
                &BTreeMap::new(),
            )
            .unwrap();

        let mgr = MemoryManager::new(64 << 20);
        let old_reader =
            FtsSegmentReader::open_uncached(&vfs, &old_ref, &expect, mgr.clone()).unwrap();
        let old_entry = old_reader
            .lookup_term("rust")
            .unwrap()
            .expect("old term present");
        let old_raw = old_reader
            .read_positions_raw_uncached_in(
                old_entry.all,
                rizzdb_core::MemoryClass::MaintenanceRecovery,
            )
            .unwrap();

        // Newer source updates doc 10 -> [9] without masking doc 10 out of the older source.
        let empty_mask = Candidates::new();
        let raw_sources = vec![
            (old_raw, &empty_mask),
            (
                RawPositionsSource::Singleton { doc_id: 10, pos: 9 },
                &empty_mask,
            ),
        ];

        // Singleton lookup must also prefer newest unmasked source.
        assert_eq!(find_first_unmasked_pos(&raw_sources, 10).unwrap(), Some(9));

        let mut merged_bm = Candidates::new();
        merged_bm.insert(10);
        merged_bm.insert(20);
        let merged_all = PostingList64::from_parts(merged_bm, Vec::new());

        let mut writer =
            FtsSegmentWriter::create(&vfs, FileId(2), index, table, columns, true, ts, ts, ts)
                .unwrap();
        writer
            .push_term_with_raw_positions("rust", &merged_all, &raw_sources, None)
            .unwrap();
        writer.write_doc_len_block(&[(10, 3), (20, 4)]).unwrap();
        let seg_ref = writer
            .finish(
                2,
                2,
                7,
                &Candidates::new(),
                &Candidates::new(),
                &BTreeMap::new(),
            )
            .unwrap();

        let reader = FtsSegmentReader::open_uncached(&vfs, &seg_ref, &expect, mgr).unwrap();
        let entry = reader.lookup_term("rust").unwrap().expect("term present");
        let pos = reader.read_positions(entry.all).unwrap();
        assert_eq!(pos.doc_ids, vec![10, 20]);
        assert_eq!(pos.positions_of(10), &[9]);
        assert_eq!(pos.positions_of(20), &[5]);
    }
}
