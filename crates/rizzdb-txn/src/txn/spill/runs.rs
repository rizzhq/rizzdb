//! Private sorted write-set and own-key spill runs and K-way merge iterator (`ADR-0081`).

use std::collections::{BTreeMap, BinaryHeap};

use rizzdb_core::{Key, Result, RowId, TableId};
use rizzdb_log::codec::{Reader, Writer};
use rizzdb_log::{FilePool, Vfs};

use super::super::WriteOp;
use super::SPILL_BLOCK_BYTES;
use super::frame::{
    SpillFrameWriter, TXN_SPILL_MAGIC, check_spill_magic, decode_key_entry, decode_write_entry,
    encode_key_entry, encode_write_entry, read_crc_block_exact, spill_corrupt,
};

/// One sorted private spill file of `(TableId, RowId) -> WriteOp` blocks.
#[derive(Debug)]
pub(super) struct SpillRun {
    pub(super) file: String,
    /// Sparse index: `(first_key_in_block, byte_offset, byte_len)`.
    pub(super) blocks: Vec<((TableId, RowId), u64, u32)>,
    /// Largest `(TableId, RowId)` in this run (`None` iff empty).
    last_key: Option<(TableId, RowId)>,
    /// Distinct tables present in this run (for exact recomputation on savepoint truncate).
    pub(super) tables: std::collections::BTreeSet<TableId>,
    /// Total file size in bytes.
    pub(super) bytes: u64,
    /// When `Some(base)`, decoded staged `TableId`s (`STAGED_ID_BIT | k`) are remapped on the fly
    /// to committed IDs (`base + k`). Because `STAGED_ID_BIT` sorts strictly after every committed
    /// `TableId` and `base + k` is strictly monotone in `k`, remapping preserves block & entry
    /// sort order without rewriting the spill file on disk.
    staged_table_base: Option<u32>,
}

impl SpillRun {
    #[inline]
    fn remap_tid(&self, t: TableId) -> TableId {
        match self.staged_table_base {
            Some(base) => t
                .remap_staged(base)
                .expect("validated committed table id range"),
            None => t,
        }
    }

    pub(super) fn remap_staged_tables(&mut self, base_table_count: u32) -> Option<()> {
        debug_assert!(
            self.staged_table_base.is_none(),
            "SpillRun::remap_staged_tables called more than once"
        );
        for ((t, _), _, _) in &mut self.blocks {
            *t = t.remap_staged(base_table_count)?;
        }
        if let Some((t, _)) = &mut self.last_key {
            *t = t.remap_staged(base_table_count)?;
        }
        let mut remapped_tables = std::collections::BTreeSet::new();
        for t in std::mem::take(&mut self.tables) {
            remapped_tables.insert(t.remap_staged(base_table_count)?);
        }
        self.tables = remapped_tables;
        self.staged_table_base = Some(base_table_count);
        Some(())
    }

    pub(super) fn write_from_iter<O: std::borrow::Borrow<WriteOp>>(
        vfs: &dyn Vfs,
        file: String,
        iter: impl Iterator<Item = Result<(TableId, RowId, O)>>,
    ) -> Result<Self> {
        let mut w = SpillFrameWriter::create(vfs, &file, &TXN_SPILL_MAGIC)?;
        let res = (|| -> Result<Self> {
            let mut blocks = Vec::new();
            let mut block = Writer::with_capacity(SPILL_BLOCK_BYTES);
            let mut block_first: Option<(TableId, RowId)> = None;
            let mut last_key: Option<(TableId, RowId)> = None;
            let mut tables = std::collections::BTreeSet::new();

            let flush_block = |w: &mut SpillFrameWriter,
                               block: &mut Writer,
                               block_first: &mut Option<(TableId, RowId)>,
                               blocks: &mut Vec<((TableId, RowId), u64, u32)>|
             -> Result<()> {
                let Some(first) = block_first.take() else {
                    return Ok(());
                };
                let bytes = std::mem::take(block).into_bytes();
                let len = u32::try_from(bytes.len()).expect("spill block fits u32");
                let offset = w.written;
                w.write_frame(&bytes)?;
                blocks.push((first, offset, len));
                Ok(())
            };

            for item in iter {
                let (t, id, op) = item?;
                if block_first.is_none() {
                    block_first = Some((t, id));
                }
                last_key = Some((t, id));
                tables.insert(t);
                encode_write_entry(&mut block, t, id, op.borrow());
                if block.byte_len() >= SPILL_BLOCK_BYTES {
                    flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
                }
            }
            flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
            w.check_poisoned()?;
            Ok(Self {
                file: file.clone(),
                blocks,
                last_key,
                tables,
                bytes: w.written,
                staged_table_base: None,
            })
        })();
        drop(w);
        if res.is_err() {
            let _ = vfs.remove(&file);
        }
        res
    }

    pub(super) fn get(&self, pool: &FilePool, t: TableId, id: RowId) -> Result<Option<WriteOp>> {
        let Some(last) = self.last_key else {
            return Ok(None);
        };
        let target = (t, id);
        if target < self.blocks[0].0 || target > last {
            return Ok(None);
        }
        let idx = match self.blocks.binary_search_by_key(&target, |b| b.0) {
            Ok(i) => i,
            Err(0) => return Ok(None),
            Err(i) => i - 1,
        };
        let (_, offset, len) = self.blocks[idx];
        let rf = pool.get_named(&self.file)?;
        check_spill_magic(rf.as_ref(), &self.file, &TXN_SPILL_MAGIC)?;
        let bytes = read_crc_block_exact(rf.as_ref(), &self.file, offset, len)?;
        let mut r = Reader::new(&bytes);
        while r.remaining() > 0 {
            let (raw_t, eid, op) =
                decode_write_entry(&mut r).map_err(|e| spill_corrupt(&self.file, offset, e))?;
            let et = self.remap_tid(raw_t);
            if (et, eid) == target {
                return Ok(Some(op));
            }
            if (et, eid) > target {
                break;
            }
        }
        Ok(None)
    }

    pub(super) fn cursor<'a>(&'a self, pool: &'a FilePool) -> SpillRunCursor<'a> {
        SpillRunCursor {
            run: self,
            pool,
            next_block: 0,
            magic_checked: false,
            stop_table: None,
            start_row: None,
            buf: Vec::new(),
            pos: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn cursor_for_table<'a>(
        &'a self,
        pool: &'a FilePool,
        table: TableId,
    ) -> SpillRunCursor<'a> {
        self.cursor_for_table_from(pool, table, RowId::new(0))
    }

    pub(super) fn cursor_for_table_from<'a>(
        &'a self,
        pool: &'a FilePool,
        table: TableId,
        start_row: RowId,
    ) -> SpillRunCursor<'a> {
        if self.blocks.is_empty() || !self.tables.contains(&table) {
            return SpillRunCursor {
                run: self,
                pool,
                next_block: self.blocks.len(),
                magic_checked: false,
                stop_table: Some(table),
                start_row: Some(start_row),
                buf: Vec::new(),
                pos: 0,
            };
        }
        let target = (table, start_row);
        let start_block = match self.blocks.binary_search_by_key(&target, |b| b.0) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        SpillRunCursor {
            run: self,
            pool,
            next_block: start_block,
            magic_checked: false,
            stop_table: Some(table),
            start_row: Some(start_row),
            buf: Vec::new(),
            pos: 0,
        }
    }
}

pub(super) struct SpillRunCursor<'a> {
    run: &'a SpillRun,
    pool: &'a FilePool,
    pub(super) next_block: usize,
    magic_checked: bool,
    stop_table: Option<TableId>,
    start_row: Option<RowId>,
    buf: Vec<u8>,
    pos: usize,
}

impl SpillRunCursor<'_> {
    pub(super) fn next_item(&mut self) -> Result<Option<(TableId, RowId, WriteOp)>> {
        loop {
            if self.pos < self.buf.len() {
                let slice = &self.buf[self.pos..];
                let mut r = Reader::new(slice);
                let mut item = decode_write_entry(&mut r)
                    .map_err(|e| spill_corrupt(&self.run.file, self.pos as u64, e))?;
                item.0 = self.run.remap_tid(item.0);
                let consumed = slice.len() - r.remaining();
                self.pos += consumed;
                if let Some(want) = self.stop_table {
                    if item.0 < want {
                        continue;
                    }
                    if item.0 > want {
                        self.pos = self.buf.len();
                        self.next_block = self.run.blocks.len();
                        return Ok(None);
                    }
                }
                if let Some(min_row) = self.start_row
                    && item.1 < min_row
                {
                    continue;
                }
                return Ok(Some(item));
            }
            if self.next_block >= self.run.blocks.len() {
                return Ok(None);
            }
            let (first_key, offset, len) = self.run.blocks[self.next_block];
            if let Some(want) = self.stop_table
                && first_key.0 > want
            {
                self.next_block = self.run.blocks.len();
                return Ok(None);
            }
            let rf = self.pool.get_named(&self.run.file)?;
            if !self.magic_checked {
                check_spill_magic(rf.as_ref(), &self.run.file, &TXN_SPILL_MAGIC)?;
                self.magic_checked = true;
            }
            self.next_block += 1;
            self.buf = read_crc_block_exact(rf.as_ref(), &self.run.file, offset, len)?;
            self.pos = 0;
        }
    }
}

/// One sorted private spill file of `(TableId, Key) -> (u32, RowId)` blocks.
#[derive(Debug)]
pub(super) struct KeySpillRun {
    pub(super) file: String,
    blocks: Vec<((TableId, Key), u64, u32)>,
    /// Largest `(TableId, Key)` in this run (`None` iff empty).
    last_key: Option<(TableId, Key)>,
    /// Total file size in bytes.
    pub(super) bytes: u64,
}

impl KeySpillRun {
    pub(super) fn write_from_sorted<K: std::borrow::Borrow<Key>>(
        vfs: &dyn Vfs,
        file: String,
        iter: impl Iterator<Item = Result<(TableId, K, u32, RowId)>>,
    ) -> Result<Self> {
        let mut w = SpillFrameWriter::create(vfs, &file, &TXN_SPILL_MAGIC)?;
        let res = (|| -> Result<Self> {
            let mut blocks = Vec::new();
            let mut block = Writer::with_capacity(SPILL_BLOCK_BYTES);
            let mut block_first: Option<(TableId, Key)> = None;
            let mut last_key: Option<(TableId, Key)> = None;

            let flush_block = |w: &mut SpillFrameWriter,
                               block: &mut Writer,
                               block_first: &mut Option<(TableId, Key)>,
                               blocks: &mut Vec<((TableId, Key), u64, u32)>|
             -> Result<()> {
                let Some(first) = block_first.take() else {
                    return Ok(());
                };
                let bytes = std::mem::take(block).into_bytes();
                let len = u32::try_from(bytes.len()).expect("key spill block fits u32");
                let offset = w.written;
                w.write_frame(&bytes)?;
                blocks.push((first, offset, len));
                Ok(())
            };

            for item in iter {
                let (t, key, count, row_id) = item?;
                let key_ref = key.borrow();
                if block_first.is_none() {
                    block_first = Some((t, key_ref.clone()));
                }
                encode_key_entry(&mut block, t, key_ref, count, row_id);
                last_key = Some((t, key_ref.clone()));
                if block.byte_len() >= SPILL_BLOCK_BYTES {
                    flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
                }
            }
            flush_block(&mut w, &mut block, &mut block_first, &mut blocks)?;
            w.check_poisoned()?;
            Ok(Self {
                file: file.clone(),
                blocks,
                last_key,
                bytes: w.written,
            })
        })();
        drop(w);
        if res.is_err() {
            let _ = vfs.remove(&file);
        }
        res
    }

    pub(super) fn get(
        &self,
        pool: &FilePool,
        t: TableId,
        key: &Key,
    ) -> Result<Option<(u32, RowId)>> {
        let Some((last_t, last_k)) = &self.last_key else {
            return Ok(None);
        };
        let (first_t, first_k) = &self.blocks[0].0;
        if t.cmp(first_t).then_with(|| key.cmp(first_k)).is_lt()
            || t.cmp(last_t).then_with(|| key.cmp(last_k)).is_gt()
        {
            return Ok(None);
        }
        let idx = match self
            .blocks
            .binary_search_by(|(k, _, _)| k.0.cmp(&t).then_with(|| k.1.cmp(key)))
        {
            Ok(i) => i,
            Err(0) => return Ok(None),
            Err(i) => i - 1,
        };
        let (_, offset, len) = self.blocks[idx];
        let rf = pool.get_named(&self.file)?;
        check_spill_magic(rf.as_ref(), &self.file, &TXN_SPILL_MAGIC)?;
        let bytes = read_crc_block_exact(rf.as_ref(), &self.file, offset, len)?;
        let mut r = Reader::new(&bytes);
        while r.remaining() > 0 {
            let (et, ek, count, row_id) =
                decode_key_entry(&mut r).map_err(|e| spill_corrupt(&self.file, offset, e))?;
            match et.cmp(&t).then_with(|| ek.cmp(key)) {
                std::cmp::Ordering::Equal => return Ok(Some((count, row_id))),
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Less => {}
            }
        }
        Ok(None)
    }

    pub(super) fn cursor<'a>(&'a self, pool: &'a FilePool) -> KeySpillCursor<'a> {
        KeySpillCursor {
            run: self,
            pool,
            next_block: 0,
            magic_checked: false,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

pub(super) struct KeySpillCursor<'a> {
    run: &'a KeySpillRun,
    pool: &'a FilePool,
    next_block: usize,
    magic_checked: bool,
    buf: Vec<u8>,
    pos: usize,
}

impl KeySpillCursor<'_> {
    pub(super) fn next_item(&mut self) -> Result<Option<(TableId, Key, u32, RowId)>> {
        loop {
            if self.pos < self.buf.len() {
                let slice = &self.buf[self.pos..];
                let mut r = Reader::new(slice);
                let item = decode_key_entry(&mut r)
                    .map_err(|e| spill_corrupt(&self.run.file, self.pos as u64, e))?;
                let consumed = slice.len() - r.remaining();
                self.pos += consumed;
                return Ok(Some(item));
            }
            if self.next_block >= self.run.blocks.len() {
                return Ok(None);
            }
            let (_, offset, len) = self.run.blocks[self.next_block];
            let rf = self.pool.get_named(&self.run.file)?;
            if !self.magic_checked {
                check_spill_magic(rf.as_ref(), &self.run.file, &TXN_SPILL_MAGIC)?;
                self.magic_checked = true;
            }
            self.next_block += 1;
            self.buf = read_crc_block_exact(rf.as_ref(), &self.run.file, offset, len)?;
            self.pos = 0;
        }
    }
}

/// Heap item for k-way merge of write runs: smaller `(table, row_id)` first, then higher
/// `priority` (newer run wins on tie).
struct WriteMergeItem {
    table: TableId,
    row_id: RowId,
    /// Higher = newer (`usize::MAX` for in-memory `writes`, `0..runs.len()` for spill runs).
    priority: usize,
    op: WriteOp,
}

impl PartialEq for WriteMergeItem {
    fn eq(&self, other: &Self) -> bool {
        (self.table, self.row_id, self.priority) == (other.table, other.row_id, other.priority)
    }
}
impl Eq for WriteMergeItem {}

impl Ord for WriteMergeItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reverse order for BinaryHeap (min-heap on `(table, row_id)`, max-heap on `priority`).
        other
            .table
            .cmp(&self.table)
            .then_with(|| other.row_id.cmp(&self.row_id))
            .then_with(|| self.priority.cmp(&other.priority))
    }
}

impl PartialOrd for WriteMergeItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Streaming k-way merge over in-memory writes and spilled private runs, yielding each distinct
/// `(TableId, RowId)` once with its newest [`WriteOp`] in strict ascending `(TableId, RowId)`
/// order.
pub(crate) struct MergedWriteIter<'a> {
    mem: std::collections::btree_map::Range<'a, (TableId, RowId), WriteOp>,
    stop_table: Option<TableId>,
    cursors: Vec<SpillRunCursor<'a>>,
    heap: BinaryHeap<WriteMergeItem>,
}

impl<'a> MergedWriteIter<'a> {
    pub(super) fn new(
        pool: &'a FilePool,
        runs: &'a [SpillRun],
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Result<Self> {
        let mut cursors = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len() + 1);
        for (idx, run) in runs.iter().enumerate() {
            let mut c = run.cursor(pool);
            if let Some((table, row_id, op)) = c.next_item()? {
                heap.push(WriteMergeItem {
                    table,
                    row_id,
                    priority: idx,
                    op,
                });
            }
            cursors.push(c);
        }
        let mut mem_iter = mem.range(..);
        if let Some((&(table, row_id), op)) = mem_iter.next() {
            heap.push(WriteMergeItem {
                table,
                row_id,
                priority: usize::MAX,
                op: op.clone(),
            });
        }
        Ok(Self {
            mem: mem_iter,
            stop_table: None,
            cursors,
            heap,
        })
    }

    pub(super) fn for_table_from(
        pool: &'a FilePool,
        runs: &'a [SpillRun],
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
        table: TableId,
        start_row: RowId,
    ) -> Result<Self> {
        let mut cursors = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len() + 1);
        for (idx, run) in runs.iter().enumerate() {
            let mut c = run.cursor_for_table_from(pool, table, start_row);
            if let Some((wt, row_id, op)) = c.next_item()? {
                heap.push(WriteMergeItem {
                    table: wt,
                    row_id,
                    priority: idx,
                    op,
                });
            }
            cursors.push(c);
        }
        let mut mem_iter = mem.range((table, start_row)..);
        if let Some((&(wt, row_id), op)) = mem_iter.next()
            && wt == table
        {
            heap.push(WriteMergeItem {
                table: wt,
                row_id,
                priority: usize::MAX,
                op: op.clone(),
            });
        }
        Ok(Self {
            mem: mem_iter,
            stop_table: Some(table),
            cursors,
            heap,
        })
    }

    fn advance_source(&mut self, priority: usize) -> Result<()> {
        if priority == usize::MAX {
            if let Some((&(table, row_id), op)) = self.mem.next()
                && self.stop_table.is_none_or(|want| table == want)
            {
                self.heap.push(WriteMergeItem {
                    table,
                    row_id,
                    priority: usize::MAX,
                    op: op.clone(),
                });
            }
        } else if let Some((table, row_id, op)) = self.cursors[priority].next_item()? {
            self.heap.push(WriteMergeItem {
                table,
                row_id,
                priority,
                op,
            });
        }
        Ok(())
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<(TableId, RowId, WriteOp)>> {
        let Some(top) = self.heap.pop() else {
            return Ok(None);
        };
        let key = (top.table, top.row_id);
        self.advance_source(top.priority)?;
        // Discard any older versions of the same `(table, row_id)`.
        while let Some(peek) = self.heap.peek() {
            if (peek.table, peek.row_id) != key {
                break;
            }
            let dup = self.heap.pop().expect("peeked");
            self.advance_source(dup.priority)?;
        }
        Ok(Some((top.table, top.row_id, top.op)))
    }
}
