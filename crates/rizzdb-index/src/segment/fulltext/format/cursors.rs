//! Streaming term/doc-length cursors and k-way full-text segment compaction merge.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, IndexId, MemoryClass, Result, TableId, Timestamp};
use rizzdb_log::Vfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::IndexSegmentRef;

use super::super::{DOC_LEN_BLOCK_DOCS, DocLenBlock, PostingList64};
use super::reader::{FtsSegmentReader, RawPositionsSource};
use super::writer::FtsSegmentWriter;
use super::{FtsAllRef, FtsDictEntry};
use crate::pbitmap::Candidates;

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
            let blk = self
                .reader
                .read_dict_block_uncached_in(self.next_block, MemoryClass::MaintenanceRecovery)?;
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
            let blk = self.reader.read_doc_len_block_uncached_in(
                self.next_block,
                MemoryClass::MaintenanceRecovery,
            )?;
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

/// Computes `mask_above[i]`: documents deleted or rewritten in any strictly newer segment `j > i`.
fn compute_mask_above(inputs: &[&FtsSegmentReader], disjoint: bool) -> Vec<Candidates> {
    let n = inputs.len();
    let mut mask_above: Vec<Candidates> = vec![Candidates::new(); n];
    if disjoint {
        debug_assert!(
            inputs.iter().all(|r| r.meta.deleted.is_empty()),
            "disjoint FTS merge inputs must have empty deleted bitmaps"
        );
        return mask_above;
    }
    let mut running = Candidates::new();
    for i in (0..n).rev() {
        mask_above[i] = running.clone();
        running.or_assign(&inputs[i].meta.deleted);
        running.or_assign(&inputs[i].meta.written_docs);
    }
    mask_above
}

/// Merges postings, raw compressed position sources, and optional title postings for one term
/// across source segments under `MemoryClass::MaintenanceRecovery` (avoiding `PositionList64`
/// `Vec<u32>` expansion during compaction).
#[allow(clippy::type_complexity)]
fn merge_term_postings<'a>(
    inputs: &[&FtsSegmentReader],
    mask_above: &'a [Candidates],
    srcs: Vec<(usize, FtsDictEntry)>,
) -> Result<
    Option<(
        PostingList64,
        Vec<(RawPositionsSource, &'a Candidates)>,
        Option<PostingList64>,
    )>,
> {
    let mut merged_all: Option<PostingList64> = None;
    let mut raw_pos_sources: Vec<(RawPositionsSource, &'a Candidates)> = Vec::new();
    let mut merged_title: Option<PostingList64> = None;

    for (src, entry) in srcs {
        let reader = inputs[src];
        let mask = &mask_above[src];
        let raw_all =
            reader.read_all_posting_uncached_in(entry.all, MemoryClass::MaintenanceRecovery)?;
        let filtered_all = if mask.is_empty() {
            raw_all.clone()
        } else {
            let Some(fa) = raw_all.subtract_docs(mask) else {
                continue;
            };
            fa
        };
        let raw_pos =
            reader.read_positions_raw_uncached_in(entry.all, MemoryClass::MaintenanceRecovery)?;
        let filtered_title = match entry.title {
            Some(tr) => {
                let raw_t = reader.read_title_posting_uncached_in(
                    tr,
                    &raw_all,
                    MemoryClass::MaintenanceRecovery,
                )?;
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
        raw_pos_sources.push((raw_pos, mask));
        if let Some(ft) = filtered_title {
            merged_title = Some(match merged_title {
                None => ft,
                Some(acc) => acc.merge_disjoint(&ft),
            });
        }
    }
    Ok(merged_all.map(|all| (all, raw_pos_sources, merged_title)))
}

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

/// Pops one source entry from `term_cursors[src]` and re-enqueues its next term on `term_heap`.
fn take_and_advance_term(
    term_cursors: &mut [(FtsTermCursor<'_>, Option<FtsDictEntry>)],
    term_heap: &mut BinaryHeap<TermHeapItem>,
    src: usize,
    srcs: &mut Vec<(usize, FtsDictEntry)>,
) -> Result<()> {
    let (cur, slot) = &mut term_cursors[src];
    if let Some(e) = slot.take() {
        srcs.push((src, e));
    }
    *slot = cur.next_entry()?;
    if let Some(ref e) = *slot {
        term_heap.push(TermHeapItem {
            term: e.term.to_string(),
            src,
        });
    }
    Ok(())
}

/// Streaming k-way term merge across `inputs` (oldest -> newest so newer entries override older ones).
fn merge_terms_kway(
    inputs: &[&FtsSegmentReader],
    mask_above: &[Candidates],
    writer: &mut FtsSegmentWriter,
) -> Result<()> {
    let mut term_cursors: Vec<(FtsTermCursor<'_>, Option<FtsDictEntry>)> =
        Vec::with_capacity(inputs.len());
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
        take_and_advance_term(&mut term_cursors, &mut term_heap, top.src, &mut srcs)?;
        while term_heap.peek().is_some_and(|p| p.term == term) {
            let same = term_heap.pop().expect("peeked");
            take_and_advance_term(&mut term_cursors, &mut term_heap, same.src, &mut srcs)?;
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
        srcs.sort_unstable_by_key(|(s, _)| *s);
        if let Some((all, raw_pos_sources, title)) = merge_term_postings(inputs, mask_above, srcs)?
        {
            writer.push_term_with_raw_positions(&term, &all, &raw_pos_sources, title.as_ref())?;
        }
    }
    Ok(())
}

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

/// Streaming k-way document-length merge in sorted 64-bit `doc_id` order.
fn merge_doc_lens_kway(
    inputs: &[&FtsSegmentReader],
    mask_above: &[Candidates],
    into_base: bool,
    writer: &mut FtsSegmentWriter,
) -> Result<(u64, u64, Candidates)> {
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
    Ok((surviving_docs, surviving_total_dl, written_docs))
}

/// Combines tombstones and version-horizon-pruned dirty sets across merged input segments.
fn merge_tombstones_and_dirty(
    inputs: &[&FtsSegmentReader],
    into_base: bool,
    version_horizon: Timestamp,
) -> (Candidates, BTreeMap<Timestamp, Candidates>) {
    let mut deleted = Candidates::new();
    if !into_base {
        for r in inputs {
            deleted.or_assign(&r.meta.deleted);
        }
    }
    let mut dirty_by_ts: BTreeMap<Timestamp, Candidates> = BTreeMap::new();
    for r in inputs {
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
    (deleted, dirty_by_ts)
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "merge_fts_segments called with zero inputs".to_owned(),
        });
    }

    let mask_above = compute_mask_above(&inputs, disjoint);
    let max_ts = inputs
        .iter()
        .map(|r| r.meta.max_ts)
        .max()
        .unwrap_or(Timestamp::ZERO);
    let min_ts = if into_base {
        Timestamp::ZERO
    } else {
        inputs
            .iter()
            .map(|r| r.meta.min_ts)
            .filter(|&t| t != Timestamp::ZERO)
            .min()
            .unwrap_or(Timestamp::ZERO)
            .min(max_ts)
    };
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

    merge_terms_kway(&inputs, &mask_above, &mut writer)?;
    let (surviving_docs, surviving_total_dl, written_docs) =
        merge_doc_lens_kway(&inputs, &mask_above, into_base, &mut writer)?;
    let (deleted, dirty_by_ts) = merge_tombstones_and_dirty(&inputs, into_base, version_horizon);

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
