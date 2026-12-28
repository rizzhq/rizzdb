//! Row-primary (`Entries`) source handling and block-level fast path (split out of `colscan/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{Result, Value};

use super::{Handle, LsmColumnScan, Out, Source, Winner, row_id};

/// Current decoded block held by an [`EntriesSource`].
// mem-bounded: O(block) cached block row-id buffer
pub(super) enum EntriesCurrent {
    /// Block from (or inserted into) the block cache.
    Cached(Vec<u64>, Arc<crate::Block>),
    /// Zero-copy uncached block decoded into `EntriesSource::scratch`, borrowing `&span[range]`.
    Span(std::ops::Range<usize>),
}

/// An entries-format source: its runs in order, one block at a time.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub(super) struct EntriesSource {
    pub(super) runs: Vec<Handle>,
    pub(super) run: usize,
    /// The next block to load.
    pub(super) block: usize,
    pub(super) current: Option<EntriesCurrent>,
    /// Reusable decoded metadata for uncached (`!keep`) blocks borrowed from `span`.
    pub(super) scratch: crate::run::RowBlockScratch,
    pub(super) pos: usize,
    /// Blocks of `runs[run]` read ahead in one read, in order: `(block_idx, range_in_span)`.
    pub(super) ahead: std::collections::VecDeque<(usize, std::ops::Range<usize>)>,
    /// The read's buffer, kept between reads.
    pub(super) span: Vec<u8>,
    /// The bytes the next read ahead may take (it doubles up to `span_cap`).
    pub(super) span_max: usize,
    /// Upper bound on `span_max` for this source (scaled across concurrent L0 sources).
    pub(super) span_cap: usize,
    /// Whether the blocks this scan reads stay in the block cache
    /// ([`crate::RunHandle::scan_keeps`]).
    pub(super) keep: bool,
}

impl EntriesSource {
    #[inline]
    pub(super) fn current_seqs(&self) -> Option<&[u64]> {
        match self.current.as_ref()? {
            EntriesCurrent::Cached(seqs, _) => Some(seqs.as_slice()),
            EntriesCurrent::Span(_) => Some(self.scratch.seqs()),
        }
    }

    /// This source's head sequence, `None` at its end. When no block of `runs[run]` is loaded
    /// yet (`block == 0`), reads the exact first key from `RunProps::min_key` without reading or
    /// decompressing the run's first block.
    #[inline]
    pub(super) fn head_seq(&self) -> Result<Option<u64>> {
        if let Some(seqs) = self.current_seqs() {
            return Ok(Some(seqs[self.pos]));
        }
        let Some(run) = self.runs.get(self.run) else {
            return Ok(None);
        };
        debug_assert_eq!(self.block, 0, "unloaded entries run starts at block 0");
        crate::key::row_sequence(&run.props().min_key)
            .ok_or_else(|| run.corrupt_block(0, "non-row min_key".into()))
            .map(Some)
    }

    /// Drops span and decoded scratch buffers once a run finishes so exhausted L0 sources do not
    /// pin wide-row buffers for the remainder of the scan.
    pub(super) fn release_buffers(&mut self) {
        self.ahead.clear();
        self.span = Vec::new();
        self.scratch.release_buffers();
    }

    /// Whether the current block's `last_seq` is proven not to continue into the next block of
    /// this source (either the next block is already in `span` with a strictly larger first
    /// sequence, or this is the last block of the last run).
    #[inline]
    fn last_seq_complete(&self, last_seq: u64) -> bool {
        if let Some((next_b, next_range)) = self.ahead.front()
            && *next_b == self.block
        {
            let bytes = &self.span[next_range.clone()];
            if bytes.len() >= 12
                && u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes")) == 8
            {
                let next_first = u64::from_be_bytes(bytes[4..12].try_into().expect("8 bytes"));
                return next_first > last_seq;
            }
            return false;
        }
        self.run + 1 >= self.runs.len()
            && self
                .runs
                .get(self.run)
                .is_some_and(|r| self.block >= r.block_count())
    }
}

/// Maximum distinct strings kept in a row-primary scan's per-column dictionary before spilling
/// back to plain `ColumnVec::Text`.
pub(super) const MAX_ROW_SCAN_DICT: usize = 2_048;

/// The most string bytes a row scan's text dictionary holds before it is materialized: the
/// dictionary lives across chunks, so wide strings would otherwise keep every distinct value of
/// the scan in memory (ADR-0067).
pub(super) const MAX_ROW_SCAN_DICT_BYTES: usize = 1 << 20;

/// Per-output-column dictionary state for row-primary (`Entries`) scans.
// mem-bounded: O(batch) pending dictionary strings
pub(super) enum EntriesTextDict {
    /// Not a `Text` column, or spilled past [`MAX_ROW_SCAN_DICT`].
    Off,
    /// Active dictionary-encoded text column; starts empty and promotes sorted strings (with a
    /// shared O(1) hash lookup table) lazily at the start of the next `next_chunk` (after the
    /// caller drops the previous chunk's `Batch`) so downstream `GROUP BY` / `DISTINCT` reuse
    /// `Arc::ptr_eq` without holding two dictionaries and lookup tables simultaneously.
    Active {
        dict: Arc<[Arc<str>]>,
        lookup: Option<Arc<[u32]>>,
        pending: Vec<Arc<str>>,
    },
}

/// The bytes of blocks an entries source reads ahead at once at first, and at most: a scan
/// that goes on reads its blocks in a few large reads, one that stops early reads little.
pub(super) const ENTRIES_SPAN_FIRST: usize = 16 << 10;
pub(super) const ENTRIES_SPAN: usize = 256 << 10;

impl LsmColumnScan {
    // ----- entries sources --------------------------------------------------------------

    /// Advances entries source `i` after its current block is consumed: loads the next block of
    /// the same run if one remains, or moves lazily to the next run and releases buffers without
    /// decompressing the next run until it wins the merge.
    pub(super) fn advance_entries_block(&mut self, i: usize) -> Result<()> {
        let need_next_block = {
            let Source::Entries(e) = &mut self.sources[i] else {
                return Ok(());
            };
            if e.current_seqs().is_some_and(|s| e.pos < s.len()) {
                return Ok(());
            }
            e.current = None;
            e.pos = 0;
            let more_in_run = e
                .runs
                .get(e.run)
                .is_some_and(|handle| e.block < handle.block_count());
            if !more_in_run {
                if e.run < e.runs.len() {
                    e.run += 1;
                }
                e.block = 0;
                e.release_buffers();
            }
            more_in_run
        };
        if need_next_block {
            self.fill_entries(i)?;
        }
        Ok(())
    }

    /// Makes entries source `i` hold its next entry (loading its next block or run); a no-op
    /// for other sources or at the end.
    pub(super) fn fill_entries(&mut self, i: usize) -> Result<()> {
        loop {
            let Source::Entries(e) = &mut self.sources[i] else {
                return Ok(());
            };
            if e.current_seqs().is_some_and(|s| e.pos < s.len()) {
                return Ok(());
            }
            e.current = None;
            e.pos = 0;
            let Some(handle) = e.runs.get(e.run).cloned() else {
                e.release_buffers();
                return Ok(());
            };
            if e.block >= handle.block_count() {
                e.run += 1;
                e.block = 0;
                e.release_buffers();
                continue;
            }
            let b = e.block;
            e.block += 1;
            if e.ahead.front().is_some_and(|(at, _)| *at != b) {
                e.ahead.clear();
            }
            let encoded_len = match handle.block_if_cached(b) {
                Some(block) => {
                    if e.ahead.front().is_some_and(|(at, _)| *at == b) {
                        e.ahead.pop_front();
                    }
                    let seqs = (0..block.len())
                        .map(|k| {
                            crate::key::row_sequence(block.key(k)).ok_or_else(|| {
                                handle.corrupt_block(
                                    b,
                                    format!("row key length {} != 8", block.key(k).len()),
                                )
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let len = block.encoded_len();
                    e.current = Some(EntriesCurrent::Cached(seqs, block));
                    len
                }
                None => {
                    if e.ahead.is_empty() {
                        // The blocks from `b` on in one read, kept in `e.span` without copying.
                        let ranges = handle.read_block_span(b, e.span_max, &mut e.span)?;
                        e.span_max = (2 * e.span_max).min(e.span_cap);
                        for (k, r) in ranges.into_iter().enumerate() {
                            e.ahead.push_back((b + k, r));
                        }
                    }
                    match e.ahead.pop_front() {
                        Some((_, range)) if !e.keep => {
                            handle.decode_row_block_into(
                                b,
                                &e.span[range.clone()],
                                &mut e.scratch,
                            )?;
                            let len = e.scratch.encoded_len();
                            e.current = Some(EntriesCurrent::Span(range));
                            len
                        }
                        Some((_, range)) => {
                            let block = handle.block_from(b, e.span[range].to_vec(), true)?;
                            let seqs = (0..block.len())
                                .map(|k| {
                                    crate::key::row_sequence(block.key(k)).ok_or_else(|| {
                                        handle.corrupt_block(
                                            b,
                                            format!("row key length {} != 8", block.key(k).len()),
                                        )
                                    })
                                })
                                .collect::<Result<Vec<_>>>()?;
                            let len = block.encoded_len();
                            e.current = Some(EntriesCurrent::Cached(seqs, block));
                            len
                        }
                        None => {
                            let block = handle.block(b)?;
                            let seqs = (0..block.len())
                                .map(|k| {
                                    crate::key::row_sequence(block.key(k)).ok_or_else(|| {
                                        handle.corrupt_block(
                                            b,
                                            format!("row key length {} != 8", block.key(k).len()),
                                        )
                                    })
                                })
                                .collect::<Result<Vec<_>>>()?;
                            let len = block.encoded_len();
                            e.current = Some(EntriesCurrent::Cached(seqs, block));
                            len
                        }
                    }
                }
            };
            self.stats.blocks_read += 1;
            self.stats.scan.chunks_read += 1;
            self.stats.bytes_read += encoded_len as u64;
        }
    }

    /// The sequences at entries source `i`'s position that lie below `b` (every other
    /// source's head) and before its block's last one (whose entries may go on in the next
    /// block), at most `units`: each resolved as the merge resolves it (its newest entry
    /// `≤ T`; a put is emitted if it passes the filters), a put's values decoded straight into
    /// the output columns. Returns the sequences examined and the last one.
    pub(super) fn entries_run(
        &mut self,
        i: usize,
        b: u64,
        units: usize,
        out: &mut Out,
    ) -> Result<(usize, Option<u64>)> {
        self.fill_entries(i)?;
        let Source::Entries(e) = &mut self.sources[i] else {
            return Ok((0, None));
        };
        let Some(current) = e.current.take() else {
            return Ok((0, None));
        };
        let (run, at) = (e.runs[e.run].clone(), e.block.saturating_sub(1));
        let mut pos = e.pos;
        let out_slots = self.columns as u64;
        let all_slots = self.slots.len() as u64;
        let has_filters = !self.entries_filter_order.is_empty();
        let filters_arc = self.filters.clone();
        let text_filters_arc = self.text_filters.clone();
        let filter_defaults: Vec<(bool, Value)> = if has_filters {
            self.entries_filter_order
                .iter()
                .map(|&(_, is_text, idx)| {
                    let fk = if is_text {
                        text_filters_arc[idx].0
                    } else {
                        filters_arc[idx].0
                    };
                    self.reads[fk].clone()
                })
                .collect()
        } else {
            Vec::new()
        };
        let filter_specs: Vec<(usize, rizzdb_log::codec::RowSlotFilter<'_>, bool, &Value)> =
            if has_filters {
                self.entries_filter_order
                    .iter()
                    .zip(&filter_defaults)
                    .map(|(&(stored, is_text, idx), (dropped, def_val))| {
                        let pred = if is_text {
                            rizzdb_log::codec::RowSlotFilter::Text(&text_filters_arc[idx].1)
                        } else {
                            rizzdb_log::codec::RowSlotFilter::Range(
                                &filters_arc[idx].1,
                                self.types[stored],
                            )
                        };
                        (stored, pred, *dropped, def_val)
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let mut done = 0usize;
        let mut last = None;
        let mut rows_decoded = 0u64;
        let mut result = Ok(());

        match &current {
            EntriesCurrent::Span(range) => {
                let block_bytes = &e.span[range.clone()];
                let seqs = e.scratch.seqs();
                let last_seq = *seqs.last().expect("a block holds an entry");
                let finish_last = e.last_seq_complete(last_seq);
                while done < units
                    && !out.full()
                    && pos < seqs.len()
                    && seqs[pos] < b
                    && (finish_last || seqs[pos] != last_seq)
                {
                    let s = seqs[pos];
                    let mut end = pos + 1;
                    while end < seqs.len() && seqs[end] == s {
                        end += 1;
                    }
                    let newest = (pos..end).find(|&k| e.scratch.ts(k) <= self.ts);
                    pos = end;
                    done += 1;
                    last = Some(s);
                    self.stats.scan.rows_merged += 1;
                    self.stats.scan.rows_examined += 1;
                    let Some(k) = newest else {
                        continue;
                    };
                    let Some(raw) = e.scratch.put_bytes(block_bytes, k) else {
                        continue;
                    };
                    let has_blob_reader = self.blobs.as_deref();
                    if has_filters {
                        let mut r = rizzdb_log::codec::Reader::new(raw);
                        match rizzdb_log::codec::eval_walked_row_filters_with_blobs(
                            &mut r,
                            &filter_specs,
                            &mut self.stats.scan.filter_evaluations,
                            has_blob_reader,
                        ) {
                            Ok(true) => {}
                            Ok(false) => {
                                rows_decoded += 1;
                                self.stats.values_decoded += (all_slots - out_slots).max(1);
                                continue;
                            }
                            Err(reason) => {
                                result = Err(run.decode_err_block(at, reason));
                                break;
                            }
                        }
                    }
                    rows_decoded += 1;
                    let mut blob_bytes = 0usize;
                    if !self.entries_wanted.is_empty() {
                        let mut r = rizzdb_log::codec::Reader::new(raw);
                        self.entries_missing.clear();
                        match rizzdb_log::codec::append_walked_row_slots_with_blobs(
                            &mut r,
                            &self.entries_wanted,
                            &mut out.columns,
                            &mut self.entries_missing,
                            has_blob_reader,
                        ) {
                            Ok(extra) => blob_bytes = extra,
                            Err(reason) => {
                                result = Err(run.decode_err_block(at, reason));
                                break;
                            }
                        }
                        for c in self.entries_missing.drain(..) {
                            out.columns[c].push(&self.reads[c].1);
                        }
                    }
                    for &c in &self.entries_dropped_out {
                        out.columns[c].push_null();
                    }
                    self.stats.values_decoded += all_slots;
                    self.stats.scan.values_boxed += all_slots;
                    out.row_ids.push(row_id(s));
                    out.bytes = out
                        .bytes
                        .saturating_add(raw.len().saturating_add(blob_bytes) + 16);
                    self.stats.scan.rows_emitted += 1;
                }
            }
            EntriesCurrent::Cached(seqs, block) => {
                let last_seq = *seqs.last().expect("a block holds an entry");
                let finish_last = e.last_seq_complete(last_seq);
                while done < units
                    && !out.full()
                    && pos < seqs.len()
                    && seqs[pos] < b
                    && (finish_last || seqs[pos] != last_seq)
                {
                    let s = seqs[pos];
                    let mut end = pos + 1;
                    while end < seqs.len() && seqs[end] == s {
                        end += 1;
                    }
                    let newest = (pos..end).find(|&k| block.ts(k) <= self.ts);
                    pos = end;
                    done += 1;
                    last = Some(s);
                    self.stats.scan.rows_merged += 1;
                    self.stats.scan.rows_examined += 1;
                    let Some(k) = newest.filter(|&k| block.is_put(k)) else {
                        continue;
                    };
                    let has_blob_reader = self.blobs.as_deref();
                    if let Some(raw) = block.raw_put_bytes(k) {
                        if has_filters {
                            let mut r = rizzdb_log::codec::Reader::new(raw);
                            match rizzdb_log::codec::eval_walked_row_filters_with_blobs(
                                &mut r,
                                &filter_specs,
                                &mut self.stats.scan.filter_evaluations,
                                has_blob_reader,
                            ) {
                                Ok(true) => {}
                                Ok(false) => {
                                    self.stats.values_decoded += (all_slots - out_slots).max(1);
                                    continue;
                                }
                                Err(reason) => {
                                    result = Err(run.decode_err_block(at, reason));
                                    break;
                                }
                            }
                        }
                        let mut blob_bytes = 0usize;
                        if !self.entries_wanted.is_empty() {
                            let mut r = rizzdb_log::codec::Reader::new(raw);
                            self.entries_missing.clear();
                            match rizzdb_log::codec::append_walked_row_slots_with_blobs(
                                &mut r,
                                &self.entries_wanted,
                                &mut out.columns,
                                &mut self.entries_missing,
                                has_blob_reader,
                            ) {
                                Ok(extra) => blob_bytes = extra,
                                Err(reason) => {
                                    result = Err(run.decode_err_block(at, reason));
                                    break;
                                }
                            }
                            for c in self.entries_missing.drain(..) {
                                out.columns[c].push(&self.reads[c].1);
                            }
                        }
                        for &c in &self.entries_dropped_out {
                            out.columns[c].push_null();
                        }
                        self.stats.values_decoded += all_slots;
                        self.stats.scan.values_boxed += all_slots;
                        out.row_ids.push(row_id(s));
                        out.bytes = out
                            .bytes
                            .saturating_add(raw.len().saturating_add(blob_bytes) + 16);
                        self.stats.scan.rows_emitted += 1;
                    } else {
                        // A row decoded before (a cached block's): its values as the merge reads them.
                        match block.value_columns_with_blobs(k, &self.slots, has_blob_reader) {
                            Ok(values) => {
                                let values = values.expect("a put of the row tree");
                                self.stats.values_decoded += all_slots;
                                self.stats.scan.values_boxed += all_slots;
                                let values = values
                                    .into_iter()
                                    .zip(&self.reads)
                                    .map(|(v, (dropped, d))| match (dropped, v) {
                                        (true, _) => Value::Null,
                                        (false, Some(v)) => v,
                                        (false, None) => d.clone(),
                                    })
                                    .collect();
                                if let Err(err) = self.emit_winner(Winner::Values(values), s, out) {
                                    result = Err(err);
                                    break;
                                }
                            }
                            Err(r) => {
                                result = Err(run.decode_err_block(at, r));
                                break;
                            }
                        }
                    }
                }
            }
        }
        if rows_decoded > 0 {
            run.count_entry_values_decoded(rows_decoded);
        }
        for (c, state) in self.entries_dicts.iter_mut().enumerate() {
            if matches!(state, EntriesTextDict::Active { .. })
                && out.columns[c]
                    .materialize_dict_if_over_limits(MAX_ROW_SCAN_DICT, MAX_ROW_SCAN_DICT_BYTES)
            {
                *state = EntriesTextDict::Off;
            }
        }
        let exhausted = {
            let Source::Entries(e) = &mut self.sources[i] else {
                unreachable!("an entries source")
            };
            e.pos = pos;
            e.current = Some(current);
            e.current_seqs().is_some_and(|s| e.pos >= s.len())
        };
        if result.is_ok() && exhausted {
            result = self.advance_entries_block(i);
        }
        result.map(|()| (done, last))
    }
}
