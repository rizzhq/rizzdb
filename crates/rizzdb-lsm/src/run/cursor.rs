//! One reader's iteration state: [`RunCursor`] and the entries it yields.

use std::sync::Arc;

#[cfg(debug_assertions)]
use rizzdb_core::Error;
use rizzdb_core::{Result, Timestamp};

use super::{Block, RunHandle, RunValue, Seek};

/// An entry a cursor is on.
#[derive(Clone, Copy, Debug)]
pub struct EntryRef<'a> {
    /// The key.
    pub key: &'a [u8],
    /// The commit timestamp.
    pub ts: Timestamp,
    value: EntryValue<'a>,
}

/// Where an entry's value is.
#[derive(Clone, Copy, Debug)]
enum EntryValue<'a> {
    Tombstone,
    Value(&'a RunValue),
    /// Entry `i` of a decoded row group: values by index into its columns; the row is built
    /// only if asked for.
    Group(&'a Block, usize),
    /// Entry `i` of a block of cached chunks (a row-read cursor's): the row is built on the
    /// first call into the cursor's cell for its current entry.
    Built(&'a std::cell::OnceCell<Option<RunValue>>, &'a Block, usize),
    /// Entry `i` of a block of entries that keeps its puts' bytes (an isolated cursor's):
    /// checked when the cursor moved onto it, decoded only if the value is asked for.
    Stored(&'a Block, usize),
    /// Entry `i` of a lazy row-scan block: neither checked nor decoded until projected or
    /// materialized on a matching row.
    Lazy(&'a Block, usize),
}

impl<'a> EntryRef<'a> {
    /// An entry with `value` (`None`: a tombstone).
    pub fn new(key: &'a [u8], ts: Timestamp, value: Option<&'a RunValue>) -> Self {
        Self {
            key,
            ts,
            value: value.map_or(EntryValue::Tombstone, EntryValue::Value),
        }
    }

    /// Whether the entry is a put.
    pub fn is_put(&self) -> bool {
        match self.value {
            EntryValue::Tombstone => false,
            EntryValue::Value(_) => true,
            EntryValue::Group(b, i)
            | EntryValue::Built(_, b, i)
            | EntryValue::Stored(b, i)
            | EntryValue::Lazy(b, i) => b.is_put(i),
        }
    }

    /// The value (`None`: a tombstone). A row group's entry builds its row on the first call
    /// (kept by the cursor's group), as a lazy block does.
    pub fn value(&self) -> Option<&'a RunValue> {
        match self.value {
            EntryValue::Tombstone => None,
            EntryValue::Value(v) => Some(v),
            // A decoded group was checked whole (`CheckedGroup::check`): materializing it is
            // infallible.
            EntryValue::Group(b, i) => b.value(i).expect("a checked group materializes every row"),
            // Cached chunks are fully checked at insert (G6–G12, G16): every value reads.
            EntryValue::Built(cell, b, i) => cell
                .get_or_init(|| {
                    b.build_row(i)
                        .expect("a fully checked chunk hands out every value")
                })
                .as_ref(),
            // The cursor checked the bytes when it moved here: the decode takes them.
            EntryValue::Stored(b, i) => b.value(i).expect("bytes that passed the check decode"),
            EntryValue::Lazy(b, i) => b.value(i).expect("lazy entry decode"),
        }
    }

    /// Like [`EntryRef::value`], returning any decode/validation error for lazy entries instead
    /// of panicking.
    ///
    /// # Errors
    ///
    /// Returns a corruption reason string if a lazy row fails validation or decoding.
    pub fn try_value(&self) -> std::result::Result<Option<&'a RunValue>, String> {
        match self.value {
            EntryValue::Lazy(b, i) => b.value(i),
            _ => Ok(self.value()),
        }
    }

    /// The stored encoding of a put of a run of entries read by an isolated cursor (a
    /// compaction's input), checked as a decode checks it: an output of entries takes these
    /// bytes as they are. `None` for a tombstone and for any other entry.
    pub fn stored_bytes(&self) -> Option<&'a [u8]> {
        match self.value {
            EntryValue::Stored(b, i) => b.put_bytes(i),
            _ => None,
        }
    }

    /// A put of a decoded row group as its group's columns and its index into them (`None` for a
    /// tombstone and for entries of other runs). A compaction copies these with
    /// `Column::push_from`, building no `Row`.
    pub fn columns(&self) -> Option<(&'a [rizzdb_core::Column], usize)> {
        match self.value {
            EntryValue::Group(b, i) => {
                let g = b.column_block()?;
                if g.has_blobs() {
                    return None;
                }
                g.is_put(i).then(|| (&g.columns[..], g.put_of[i] as usize))
            }
            _ => None,
        }
    }

    /// Reads only `slots` from a row-tree put into `out` without decoding the rest of the row
    /// when stored lazily (`Lazy` / `Stored` / `Group` / `Built`). Returns `Ok(false)` for a
    /// tombstone.
    ///
    /// # Errors
    ///
    /// Returns a corruption reason string if a lazy row fails to decode.
    pub fn value_columns_into(
        &self,
        slots: &[usize],
        out: &mut Vec<Option<rizzdb_core::Value>>,
    ) -> std::result::Result<bool, String> {
        self.value_columns_into_with_blobs(slots, out, None)
            .map_err(|e| e.to_string())
    }

    /// Like [`EntryRef::value_columns_into`], resolving projected out-of-row blobs through
    /// `blobs` (`ADR-0089`).
    ///
    /// # Errors
    ///
    /// Returns [`rizzdb_core::DecodeError`] if a lazy row is corrupt or a blob read fails.
    pub fn value_columns_into_with_blobs(
        &self,
        slots: &[usize],
        out: &mut Vec<Option<rizzdb_core::Value>>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> std::result::Result<bool, rizzdb_core::DecodeError> {
        match self.value {
            EntryValue::Tombstone => Ok(false),
            EntryValue::Value(RunValue::Row(row)) => {
                out.clear();
                for &s in slots {
                    if let Some((kind, bref)) = row.blob_at(s) {
                        let reader = blobs.ok_or_else(|| {
                            rizzdb_core::DecodeError::Corrupt(format!(
                                "out-of-row blob ref (file {}, offset {}) read without BlobReader",
                                bref.file_id, bref.offset
                            ))
                        })?;
                        // blob-budget: storage leaf delegates to caller-supplied BudgetedBlobReader
                        let v = reader.read_blob(kind, bref)?;
                        out.push(Some(v));
                    } else {
                        out.push(row.values().get(s).cloned());
                    }
                }
                Ok(true)
            }
            EntryValue::Value(RunValue::Owner(_)) => Err(rizzdb_core::DecodeError::Corrupt(
                "value_columns_into of a key-tree entry".to_owned(),
            )),
            EntryValue::Group(b, i)
            | EntryValue::Built(_, b, i)
            | EntryValue::Stored(b, i)
            | EntryValue::Lazy(b, i) => b.value_columns_into_with_blobs(i, slots, out, blobs),
        }
    }
}

/// A cursor over a run's entries in entry order, one block in memory at a time.
#[derive(Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct RunCursor {
    run: Arc<RunHandle>,
    /// Block index hoisted once per cursor lifetime so block transitions avoid repeated cache
    /// lookups (released when the cursor drops).
    index: Arc<super::Index>,
    /// Format-2 group directory hoisted once per cursor lifetime (`None` for non-grouped runs) so
    /// isolated cursors do not re-read/re-decode the directory on every group transition.
    dir: Option<Arc<super::GroupDir>>,
    /// Whether this cursor is a compaction's or GC rewrite's input, which reads without the
    /// cache.
    isolated: bool,
    /// When true, entries in row-format blocks are read in coalesced spans without inserting into
    /// the block cache and left un-decoded on advance until projected or materialized via
    /// [`EntryRef::try_value`].
    lazy_values: bool,
    /// Coalesced raw block ranges prefetched into `span` for `lazy_values` scans.
    ahead: std::collections::VecDeque<(usize, std::ops::Range<usize>)>,
    span: Vec<u8>,
    span_max: usize,
    span_cap: usize,
    /// The block the cursor is in (`block_count` at the end).
    block_index: usize,
    block: Option<Arc<Block>>,
    pos: usize,
    /// A row-read cursor's current row over cached chunks, built on first use and dropped at the
    /// next move.
    row: std::cell::OnceCell<Option<RunValue>>,
    /// The current put's stored bytes failed their check (an isolated cursor's): the move
    /// returned the error and the cursor shows no entry.
    refused: bool,
    /// Entries passed since `Seek::First` (debug builds: checked against `props.entries` at
    /// the end; `None` for other seeks).
    #[cfg(debug_assertions)]
    scanned: Option<u64>,
}

impl RunCursor {
    const DEFAULT_MAX_SPAN: usize = 256 * 1024;

    /// A cursor at the first entry that `to` selects (at the end if there is none).
    pub fn seek(run: Arc<RunHandle>, to: Seek<'_>) -> Result<Self> {
        Self::seek_as(run, to, false)
    }

    /// [`RunCursor::seek`] for a compaction's or a GC rewrite's input: a format-2 group is read
    /// from the file and checked whole, outside the cache, and its entries expose their columns
    /// ([`EntryRef::columns`]).
    ///
    /// # Errors
    ///
    /// As [`RunCursor::seek`].
    pub fn seek_isolated(run: Arc<RunHandle>, to: Seek<'_>) -> Result<Self> {
        Self::seek_as(run, to, true)
    }

    /// Like [`RunCursor::seek_isolated`], leaving row-format entries un-decoded on advance so a
    /// filtered row scan only decodes filter slots for non-matching rows.
    ///
    /// # Errors
    ///
    /// As [`RunCursor::seek`].
    pub fn seek_lazy(run: Arc<RunHandle>, to: Seek<'_>) -> Result<Self> {
        Self::seek_mode(run, to, true, true)
    }

    /// Like [`RunCursor::seek_lazy`], capping coalesced read-ahead spans at `span_cap` bytes
    /// (used by multi-run merge cursors to bound aggregate read-ahead memory).
    ///
    /// # Errors
    ///
    /// As [`RunCursor::seek`].
    pub(crate) fn seek_lazy_capped(
        run: Arc<RunHandle>,
        to: Seek<'_>,
        span_cap: usize,
    ) -> Result<Self> {
        Self::seek_mode_capped(run, to, true, true, span_cap)
    }

    pub(crate) fn seek_as(run: Arc<RunHandle>, to: Seek<'_>, isolated: bool) -> Result<Self> {
        Self::seek_mode(run, to, isolated, false)
    }

    fn load_block(&mut self, b: usize) -> Result<Arc<Block>> {
        if !self.lazy_values || self.run.grouped() {
            return self.run.block_for_cursor_with(
                b,
                self.isolated,
                &self.index,
                self.dir.as_deref(),
            );
        }
        if self.ahead.front().is_some_and(|(at, _)| *at != b) {
            self.ahead.clear();
        }
        if let Some(block) = self.run.block_if_cached_with(b, &self.index) {
            self.ahead.pop_front();
            return Ok(block);
        }
        if self.ahead.is_empty() {
            let ranges =
                self.run
                    .read_block_span_with(b, self.span_max, &mut self.span, &self.index)?;
            self.span_max = (2 * self.span_max).min(self.span_cap);
            for (k, r) in ranges.into_iter().enumerate() {
                self.ahead.push_back((b + k, r));
            }
        }
        match self.ahead.pop_front() {
            Some((_, range)) => {
                self.run
                    .block_from_with(b, self.span[range].to_vec(), false, &self.index)
            }
            None => self.run.block_with(b, &self.index),
        }
    }

    pub(crate) fn seek_mode(
        run: Arc<RunHandle>,
        to: Seek<'_>,
        isolated: bool,
        lazy_values: bool,
    ) -> Result<Self> {
        Self::seek_mode_capped(run, to, isolated, lazy_values, Self::DEFAULT_MAX_SPAN)
    }

    fn seek_mode_capped(
        run: Arc<RunHandle>,
        to: Seek<'_>,
        isolated: bool,
        lazy_values: bool,
        span_cap: usize,
    ) -> Result<Self> {
        let index = run.load_index_as(!isolated)?;
        let dir = if run.grouped() {
            Some(run.load_dir_with_index(!isolated, Some(&index))?)
        } else {
            None
        };
        let before = to.before();
        let span_cap = span_cap.max(16 * 1024);
        let block_count = index.count;
        let mut c = Self {
            isolated,
            lazy_values,
            ahead: std::collections::VecDeque::new(),
            span: Vec::new(),
            span_max: (64 * 1024).min(span_cap),
            span_cap,
            block_index: block_count,
            run,
            index,
            dir,
            block: None,
            pos: 0,
            row: std::cell::OnceCell::new(),
            refused: false,
            #[cfg(debug_assertions)]
            scanned: matches!(to, Seek::First).then_some(0),
        };
        if let Some(b) = c.index.search(&before) {
            let block = c.load_block(b)?;
            c.pos = block.search(&before);
            debug_assert!(c.pos < block.len(), "the block's last entry is not before");
            c.block_index = b;
            c.block = Some(block);
        }
        if !lazy_values {
            c.check_value()?;
        }
        Ok(c)
    }

    /// The current entry, `None` at the end. Its value was decoded when the cursor moved
    /// onto it ([`RunCursor::seek`], [`RunCursor::advance`] fail on a corrupt value); after
    /// such a failed move it is `None` as well.
    #[inline]
    pub fn entry(&self) -> Option<EntryRef<'_>> {
        let block = self.block.as_ref()?;
        let (key, ts) = (block.key(self.pos), block.ts(self.pos));
        if self.run.grouped() {
            let value = if self.isolated {
                EntryValue::Group(block, self.pos)
            } else {
                EntryValue::Built(&self.row, block, self.pos)
            };
            return Some(EntryRef { key, ts, value });
        }
        if block.is_raw_keys() {
            let value = EntryValue::Built(&self.row, block, self.pos);
            return Some(EntryRef { key, ts, value });
        }
        if self.lazy_values && !block.is_eager() {
            let value = EntryValue::Lazy(block, self.pos);
            return Some(EntryRef { key, ts, value });
        }
        if self.isolated && !block.is_eager() {
            // Bytes that failed the check: the move onto them returned the error, and the
            // cursor shows no entry there (never a panic).
            if self.refused {
                return None;
            }
            let value = EntryValue::Stored(block, self.pos);
            return Some(EntryRef { key, ts, value });
        }
        // A value that failed to decode: the move onto it returned the error, and the
        // cursor shows no entry there (never a panic).
        Some(EntryRef::new(key, ts, block.value(self.pos).ok()?))
    }

    /// Decodes the current entry's value (lazy blocks), mapping a failure to
    /// `StorageCorrupted` naming the run and the block.
    fn check_value(&mut self) -> Result<()> {
        let checked = match &self.block {
            Some(block) if !self.run.grouped() && !block.is_eager() => {
                if self.isolated {
                    block.check_put_bytes(self.pos)
                } else {
                    block.value(self.pos).map(|_| ())
                }
            }
            _ => Ok(()),
        };
        self.refused = checked.is_err();
        checked.map_err(|r| {
            self.run
                .corrupt_at(self.index.entry(self.block_index).offset, r)
        })
    }

    /// Moves to the next entry (reading the next block when the current one ends). At the end
    /// it stays at the end.
    pub fn advance(&mut self) -> Result<()> {
        let Some(block) = &self.block else {
            return Ok(());
        };
        self.pos += 1;
        if self.run.grouped() || block.is_raw_keys() {
            self.row = std::cell::OnceCell::new();
        }
        #[cfg(debug_assertions)]
        if let Some(n) = &mut self.scanned {
            *n += 1;
        }
        if self.pos < block.len() {
            if block.is_eager() || self.lazy_values {
                return Ok(());
            }
            return self.check_value();
        }
        self.block = None;
        self.pos = 0;
        self.block_index += 1;
        if self.block_index < self.index.count {
            self.block = Some(self.load_block(self.block_index)?);
            if !self.lazy_values {
                self.check_value()?;
            }
        }
        #[cfg(debug_assertions)]
        if self.block.is_none()
            && let Some(n) = self.scanned
            && n != self.run.props.entries
        {
            return Err(Error::StorageCorrupted {
                file: self.run.name.clone(),
                offset: 0,
                reason: format!(
                    "{n} entries in the blocks, properties {}",
                    self.run.props.entries
                ),
            });
        }
        Ok(())
    }

    /// A cursor positioned at the last entry whose key satisfies `upper` (or at the end if no
    /// entry satisfies `upper`). Use [`RunCursor::retreat`] to walk backwards in
    /// `(key DESC, ts ASC)` order.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn seek_last(run: Arc<RunHandle>, upper: std::ops::Bound<&[u8]>) -> Result<Self> {
        let index = run.load_index()?;
        let dir = if run.grouped() {
            Some(run.load_dir_with_index(true, Some(&index))?)
        } else {
            None
        };
        let block_count = index.count;
        let mut c = Self {
            isolated: false,
            lazy_values: false,
            ahead: std::collections::VecDeque::new(),
            span: Vec::new(),
            span_max: 64 * 1024,
            span_cap: Self::DEFAULT_MAX_SPAN,
            block_index: block_count,
            run,
            index,
            dir,
            block: None,
            pos: 0,
            row: std::cell::OnceCell::new(),
            refused: false,
            #[cfg(debug_assertions)]
            scanned: None,
        };
        if c.index.count == 0 {
            return Ok(c);
        }
        let target: Option<(usize, Option<usize>)> = match upper {
            std::ops::Bound::Unbounded => Some((c.index.count - 1, None)),
            std::ops::Bound::Included(hi) => {
                let before = |k: &[u8], _ts: Timestamp| k <= hi;
                match c.index.search(&before) {
                    None => Some((c.index.count - 1, None)),
                    Some(b) => {
                        let block =
                            c.run
                                .block_for_cursor_with(b, false, &c.index, c.dir.as_deref())?;
                        let p = block.search(&before);
                        if p > 0 {
                            c.block_index = b;
                            c.pos = p - 1;
                            c.block = Some(block);
                            c.check_value()?;
                            return Ok(c);
                        }
                        b.checked_sub(1).map(|prev| (prev, None))
                    }
                }
            }
            std::ops::Bound::Excluded(hi) => {
                let before = |k: &[u8], _ts: Timestamp| k < hi;
                match c.index.search(&before) {
                    None => Some((c.index.count - 1, None)),
                    Some(b) => {
                        let block =
                            c.run
                                .block_for_cursor_with(b, false, &c.index, c.dir.as_deref())?;
                        let p = block.search(&before);
                        if p > 0 {
                            c.block_index = b;
                            c.pos = p - 1;
                            c.block = Some(block);
                            c.check_value()?;
                            return Ok(c);
                        }
                        b.checked_sub(1).map(|prev| (prev, None))
                    }
                }
            }
        };
        if let Some((b, pos_opt)) = target {
            let block = c
                .run
                .block_for_cursor_with(b, false, &c.index, c.dir.as_deref())?;
            debug_assert!(!block.is_empty(), "run blocks are non-empty");
            c.block_index = b;
            c.pos = pos_opt.unwrap_or(block.len() - 1);
            c.block = Some(block);
            c.check_value()?;
        }
        Ok(c)
    }

    /// Moves to the previous entry (reading the previous block when the current one begins).
    /// At the end it stays at the end.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn retreat(&mut self) -> Result<()> {
        let Some(block) = &self.block else {
            return Ok(());
        };
        if self.run.grouped() || block.is_raw_keys() {
            self.row = std::cell::OnceCell::new();
        }
        if self.pos > 0 {
            self.pos -= 1;
            if block.is_eager() {
                return Ok(());
            }
            return self.check_value();
        }
        self.block = None;
        self.pos = 0;
        if self.block_index > 0 {
            self.block_index -= 1;
            let block = self.run.block_for_cursor_with(
                self.block_index,
                self.isolated,
                &self.index,
                self.dir.as_deref(),
            )?;
            debug_assert!(!block.is_empty(), "run blocks are non-empty");
            self.pos = block.len() - 1;
            self.block = Some(block);
            self.check_value()?;
        }
        Ok(())
    }

    /// The run.
    pub fn run(&self) -> &Arc<RunHandle> {
        &self.run
    }
}
