//! Metadata codec and exhaustive block/level-tree verification for bitmap `.seg` files.

use std::sync::Arc;

use rizzdb_core::{
    Bands, ColumnId, IndexId, MemoryClass, MemoryGuard, MemoryManager, Result, TableId, Timestamp,
    Value,
};
use rizzdb_log::codec::{Reader, Writer, get_data_type, get_value, put_data_type, put_value};
use rizzdb_log::files::corrupted;
use rizzdb_log::manifest::IndexSegmentFamily;

use crate::pbitmap::Candidates;
use crate::segment::bitmap::{
    BitmapSegmentMeta, BitmapSegmentReader, BlockIndexEntry, FORMAT_VERSION, FORMAT_VERSION_V1,
    LevelNodeBitmap, LevelNodeEntry, PositionHeader, PositionMeta,
};
use crate::segment::container::{
    decode_err as seg_decode_err, get_candidates, get_candidates_guarded, get_dirty_by_ts_guarded,
    get_key_block_dir, get_seg_meta_header, get_seg_meta_ts_range, io_err, put_candidates,
    put_dirty_by_ts, put_key_block_dir, put_seg_meta_header, put_seg_meta_ts_range,
};

impl BitmapSegmentReader {
    /// Streams and CRC-verifies every data and level-tree block in this segment without
    /// populating `BlockCache`, returning the verified segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::CheckpointCorrupted` or `Error::Io` on any block checksum or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        self.verify_all_blocks_cancellable(&|| Ok(()))
    }

    /// Like [`Self::verify_all_blocks`], polling `check_cancel` before each block and level node.
    ///
    /// Verifies in a single streaming pass per position under `MemoryClass::MaintenanceRecovery`:
    /// - `live_ins` / `live_del` disjointness and base `row_count == live_ins.len()`
    /// - Every `add_blocks` and `del_blocks` CRC, ordering, and `BANDS` key domain (`0..=bands.len()`)
    /// - Exact `add_distinct_values` and `add_total_rows` totals
    /// - Exact bottom-up `level_trees` parent-child bitmap unions directly against leaf `add_blocks`
    ///
    /// # Errors
    ///
    /// `Error::Cancelled`, `Error::CheckpointCorrupted`, `Error::MemoryBudgetExceeded`, or `Error::Io`.
    pub fn verify_all_blocks_cancellable(
        &self,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<u64> {
        if self.meta.live_ins.and_len_candidates(&self.meta.live_del) != 0 {
            return Err(corrupted(
                &self.name,
                "bitmap segment live_ins and live_del overlap",
            ));
        }
        if self.meta.is_base && self.meta.row_count != self.meta.live_ins.len() {
            return Err(corrupted(
                &self.name,
                format!(
                    "base bitmap segment row_count {} differs from live_ins {}",
                    self.meta.row_count,
                    self.meta.live_ins.len()
                ),
            ));
        }
        let memory = self.cache.memory();
        for p in &self.meta.positions {
            self.verify_position_blocks(p, &memory, check_cancel)?;
        }
        Ok(self.file_ref.len)
    }

    fn verify_position_blocks(
        &self,
        p: &PositionMeta,
        memory: &Arc<MemoryManager>,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut add_distinct: u64 = 0;
        let mut add_total_rows: u64 = 0;
        let num_levels = p.level_trees.len();
        let mut acc: Vec<Option<Candidates>> = vec![None; num_levels];
        let mut cursors: Vec<usize> = vec![0; num_levels];
        let mut acc_guard =
            MemoryGuard::empty(Arc::clone(memory), MemoryClass::MaintenanceRecovery);

        for (blk_idx, entry) in p.add_blocks.iter().enumerate() {
            check_cancel()?;
            let blk = self.read_block_uncached_in(entry, MemoryClass::MaintenanceRecovery)?;
            add_distinct = add_distinct.saturating_add(blk.entries.len() as u64);
            let mut leaf_union = (num_levels > 0).then(Candidates::new);
            for (key, bm) in &blk.entries {
                check_band_key(&self.name, p.header.bands.as_ref(), key)?;
                add_total_rows = add_total_rows.saturating_add(bm.len());
                if let Some(u) = leaf_union.as_mut() {
                    u.or_assign(bm);
                }
            }
            if let Some(leaf_union) = leaf_union {
                self.advance_level_tree_verify(
                    p,
                    blk_idx,
                    &leaf_union,
                    &mut acc,
                    &mut cursors,
                    &mut acc_guard,
                    check_cancel,
                )?;
            }
        }
        for (li, level) in p.level_trees.iter().enumerate() {
            if cursors[li] != level.len() {
                return Err(corrupted(
                    &self.name,
                    format!(
                        "level_trees[{li}] has {} unverified nodes",
                        level.len() - cursors[li]
                    ),
                ));
            }
        }
        if add_distinct != p.add_distinct_values {
            return Err(corrupted(
                &self.name,
                format!(
                    "bitmap add_distinct_values {} differs from scanned {add_distinct}",
                    p.add_distinct_values
                ),
            ));
        }
        if add_total_rows != p.add_total_rows {
            return Err(corrupted(
                &self.name,
                format!(
                    "bitmap add_total_rows {} differs from scanned {add_total_rows}",
                    p.add_total_rows
                ),
            ));
        }
        for entry in &p.del_blocks {
            check_cancel()?;
            let blk = self.read_block_uncached_in(entry, MemoryClass::MaintenanceRecovery)?;
            for (key, _) in &blk.entries {
                check_band_key(&self.name, p.header.bands.as_ref(), key)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_level_tree_verify(
        &self,
        p: &PositionMeta,
        blk_idx: usize,
        leaf_union: &Candidates,
        acc: &mut [Option<Candidates>],
        cursors: &mut [usize],
        acc_guard: &mut MemoryGuard,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        for li in 0..p.level_trees.len() {
            let Some(node) = p.level_trees[li].get(cursors[li]) else {
                continue;
            };
            let start = node.block_start as usize;
            let end = node.block_end as usize;
            if blk_idx < start || blk_idx >= end {
                continue;
            }
            let slot = acc[li].get_or_insert_with(Candidates::new);
            let before = slot.heap_bytes();
            slot.or_assign(leaf_union);
            let after = slot.heap_bytes();
            if after > before {
                let grow = after - before;
                if !acc_guard.try_grow(grow) {
                    return Err(acc_guard.budget_exceeded_error(grow));
                }
            }
            if blk_idx + 1 == end {
                check_cancel()?;
                let expected = acc[li].take().unwrap_or_default();
                let drop_bytes = expected.heap_bytes();
                let lvl_blk =
                    self.read_level_node_uncached_in(node, MemoryClass::MaintenanceRecovery)?;
                if lvl_blk.bitmap != expected {
                    return Err(corrupted(
                        &self.name,
                        format!(
                            "level_trees[{}][{}] bitmap at offset {} does not match union of add_blocks[{}..{}]",
                            li, cursors[li], node.offset, start, end
                        ),
                    ));
                }
                drop(expected);
                acc_guard.shrink(acc_guard.bytes().saturating_sub(drop_bytes));
                cursors[li] += 1;
            }
        }
        Ok(())
    }
}

fn check_band_key(file: &str, bands: Option<&Bands>, key: &Value) -> Result<()> {
    let Some(bands) = bands else {
        return Ok(());
    };
    let max_band = bands.bounds().len() as i64;
    match key {
        Value::Int64(b) if *b >= 0 && *b <= max_band => Ok(()),
        _ => Err(corrupted(
            file,
            format!("bitmap BANDS key {key:?} outside valid band domain 0..={max_band}"),
        )),
    }
}

pub(super) fn decode_level_node(
    file: &str,
    payload: &[u8],
    entry: &LevelNodeEntry,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<LevelNodeBitmap> {
    let mut r = Reader::new(payload);
    let bm = get_candidates(&mut r, file, memory, class)?;
    if r.remaining() != 0 {
        return Err(corrupted(file, "trailing bytes in level node block"));
    }
    if bm.is_empty() {
        return Err(corrupted(file, "empty bitmap in level node block"));
    }
    if bm.len() != entry.row_count {
        return Err(corrupted(
            file,
            format!(
                "level node row_count {} differs from directory {}",
                bm.len(),
                entry.row_count
            ),
        ));
    }
    Ok(LevelNodeBitmap::new(bm))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encode_meta(
    file: &str,
    index: IndexId,
    table: TableId,
    is_base: bool,
    min_ts: Timestamp,
    max_ts: Timestamp,
    lower_ts: Timestamp,
    row_count: u64,
    live_ins: &Candidates,
    live_del: &Candidates,
    positions: &[PositionMeta],
) -> Result<Vec<u8>> {
    let mut w = Writer::new();
    put_seg_meta_header(
        &mut w,
        FORMAT_VERSION,
        IndexSegmentFamily::Bitmap,
        is_base,
        index,
        table,
    );
    put_seg_meta_ts_range(&mut w, min_ts, max_ts, lower_ts, row_count);
    put_candidates(&mut w, live_ins);
    put_candidates(&mut w, live_del);

    let pos_count =
        u8::try_from(positions.len()).map_err(|_| io_err(file, "position count exceeds u8"))?;
    w.u8(pos_count);
    for p in positions {
        w.u16(p.header.column.get());
        put_data_type(&mut w, p.header.data_type);
        match &p.header.bands {
            None => w.u8(0),
            Some(bands) => {
                let bounds = bands.bounds();
                let n = u8::try_from(bounds.len())
                    .map_err(|_| io_err(file, "band count exceeds u8"))?;
                w.u8(n);
                for b in bounds {
                    put_value(&mut w, b);
                }
            }
        }
        w.u64(p.add_distinct_values);
        w.u64(p.add_total_rows);
        put_block_dir(file, &mut w, &p.add_blocks)?;
        put_block_dir(file, &mut w, &p.del_blocks)?;
        put_dirty_by_ts(file, &mut w, &p.dirty_by_ts)?;
        put_level_trees(file, &mut w, &p.level_trees)?;
    }
    Ok(w.into_bytes())
}

fn put_level_trees(file: &str, w: &mut Writer, levels: &[Vec<LevelNodeEntry>]) -> Result<()> {
    let lc = u8::try_from(levels.len()).map_err(|_| io_err(file, "level tree depth exceeds u8"))?;
    w.u8(lc);
    for nodes in levels {
        let nc = u32::try_from(nodes.len())
            .map_err(|_| io_err(file, "level tree node count exceeds u32"))?;
        w.u32(nc);
        for n in nodes {
            w.u64(n.offset);
            w.u32(n.len);
            w.u32(n.block_start);
            w.u32(n.block_end);
            put_value(w, &n.first_value);
            put_value(w, &n.last_value);
            w.u64(n.row_count);
        }
    }
    Ok(())
}

fn get_level_trees(
    file: &str,
    r: &mut Reader<'_>,
    add_blocks: &[BlockIndexEntry],
    data_start: u64,
    data_end: u64,
    guard: &mut MemoryGuard,
) -> Result<Vec<Vec<LevelNodeEntry>>> {
    let level_count = r.u8().map_err(|e| seg_decode_err(file, e))? as usize;
    let mut levels = Vec::with_capacity(level_count.min(r.remaining() / 4));
    for _ in 0..level_count {
        let node_count = r.u32().map_err(|e| seg_decode_err(file, e))? as usize;
        let mut nodes = Vec::with_capacity(node_count.min(1024));
        let mut prev_end: u32 = 0;
        for _ in 0..node_count {
            let offset = r.u64().map_err(|e| seg_decode_err(file, e))?;
            let len = r.u32().map_err(|e| seg_decode_err(file, e))?;
            let block_start = r.u32().map_err(|e| seg_decode_err(file, e))?;
            let block_end = r.u32().map_err(|e| seg_decode_err(file, e))?;
            let first_value = get_value(r).map_err(|e| seg_decode_err(file, e))?;
            let last_value = get_value(r).map_err(|e| seg_decode_err(file, e))?;
            let row_count = r.u64().map_err(|e| seg_decode_err(file, e))?;
            if block_start >= block_end
                || (block_end as usize) > add_blocks.len()
                || row_count == 0
                || first_value > last_value
            {
                return Err(corrupted(file, "invalid level node directory entry"));
            }
            if !nodes.is_empty() && block_start < prev_end {
                return Err(corrupted(
                    file,
                    "level node directory blocks overlap or unsorted",
                ));
            }
            if first_value != add_blocks[block_start as usize].first_value
                || last_value != add_blocks[block_end as usize - 1].last_value
            {
                return Err(corrupted(
                    file,
                    "level node bounds disagree with leaf block directory",
                ));
            }
            let block_end_off = offset
                .checked_add(u64::from(len))
                .and_then(|e| e.checked_add(4))
                .ok_or_else(|| corrupted(file, "level node offset overflow"))?;
            if offset < data_start || block_end_off > data_end {
                return Err(corrupted(file, "level node out of data section bounds"));
            }
            let node_bytes = (std::mem::size_of::<LevelNodeEntry>()
                .saturating_add(first_value.heap_bytes())
                .saturating_add(last_value.heap_bytes())) as u64;
            if !guard.try_grow(node_bytes) {
                return Err(guard.budget_exceeded_error(node_bytes));
            }
            prev_end = block_end;
            nodes.push(LevelNodeEntry {
                offset,
                len,
                block_start,
                block_end,
                first_value,
                last_value,
                row_count,
            });
        }
        levels.push(nodes);
    }
    Ok(levels)
}

fn put_block_dir(file: &str, w: &mut Writer, dir: &[BlockIndexEntry]) -> Result<()> {
    put_key_block_dir(file, w, dir, |w, b| {
        w.u64(b.offset);
        w.u32(b.len);
        put_value(w, &b.first_value);
        put_value(w, &b.last_value);
        w.u32(b.entry_count);
        w.u64(b.row_sum);
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_meta(
    file: &str,
    bytes: &[u8],
    data_start: u64,
    data_end: u64,
    expected_index: IndexId,
    expected_table: TableId,
    expected_is_base: bool,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<BitmapSegmentMeta> {
    let mut r = Reader::new(bytes);
    let (version, is_base, index, table) = get_seg_meta_header(
        &mut r,
        file,
        &[FORMAT_VERSION_V1, FORMAT_VERSION],
        IndexSegmentFamily::Bitmap,
        expected_index,
        expected_table,
        expected_is_base,
    )?;
    let (min_ts, max_ts, lower_ts, row_count) = get_seg_meta_ts_range(&mut r, file)?;
    let mut meta_guard = MemoryGuard::empty(Arc::clone(memory), class);
    let live_ins = get_candidates_guarded(&mut r, file, memory, class, &mut meta_guard)?;
    let live_del = get_candidates_guarded(&mut r, file, memory, class, &mut meta_guard)?;
    if is_base && !live_del.is_empty() {
        return Err(corrupted(file, "base segment has non-empty live_del"));
    }

    let pos_count = r.u8().map_err(|e| seg_decode_err(file, e))? as usize;
    if pos_count == 0 {
        return Err(corrupted(file, "bitmap segment has zero positions"));
    }
    let mut positions = Vec::with_capacity(pos_count.min(r.remaining() / 8));
    for _ in 0..pos_count {
        positions.push(decode_position_meta(
            file,
            &mut r,
            version,
            is_base,
            data_start,
            data_end,
            memory,
            class,
            &mut meta_guard,
        )?);
    }
    if r.remaining() != 0 {
        return Err(corrupted(file, "trailing bytes in segment metadata"));
    }
    Ok(BitmapSegmentMeta {
        index,
        table,
        is_base,
        min_ts,
        max_ts,
        lower_ts,
        row_count,
        live_ins,
        live_del,
        positions,
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_position_meta(
    file: &str,
    r: &mut Reader<'_>,
    version: u8,
    is_base: bool,
    data_start: u64,
    data_end: u64,
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
    meta_guard: &mut MemoryGuard,
) -> Result<PositionMeta> {
    let column = ColumnId::new(r.u16().map_err(|e| seg_decode_err(file, e))?);
    let data_type = get_data_type(r).map_err(|e| seg_decode_err(file, e))?;
    let band_count = r.u8().map_err(|e| seg_decode_err(file, e))? as usize;
    let bands = if band_count == 0 {
        None
    } else {
        let mut bounds = Vec::with_capacity(band_count.min(r.remaining()));
        for _ in 0..band_count {
            bounds.push(get_value(r).map_err(|e| seg_decode_err(file, e))?);
        }
        Some(Bands::new(data_type, bounds).map_err(|e| seg_decode_err(file, e))?)
    };
    let add_distinct_values = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let add_total_rows = r.u64().map_err(|e| seg_decode_err(file, e))?;
    let parse_block_dir = |r: &mut Reader<'_>, guard: &mut MemoryGuard| {
        get_key_block_dir(
            r,
            file,
            data_start,
            data_end,
            guard,
            |r| get_value(r).map_err(|e| seg_decode_err(file, e)),
            |r, offset, len, first_value, last_value| {
                let entry_count = r.u32().map_err(|e| seg_decode_err(file, e))?;
                let row_sum = r.u64().map_err(|e| seg_decode_err(file, e))?;
                Ok((
                    entry_count,
                    BlockIndexEntry {
                        offset,
                        len,
                        first_value,
                        last_value,
                        entry_count,
                        row_sum,
                    },
                ))
            },
            |e: &BlockIndexEntry| {
                (std::mem::size_of::<BlockIndexEntry>()
                    .saturating_add(e.first_value.heap_bytes())
                    .saturating_add(e.last_value.heap_bytes())) as u64
            },
        )
    };
    let add_blocks = parse_block_dir(r, meta_guard)?;
    let del_blocks = parse_block_dir(r, meta_guard)?;
    if is_base && !del_blocks.is_empty() {
        return Err(corrupted(file, "base segment has non-empty del_blocks"));
    }
    let dirty_by_ts = get_dirty_by_ts_guarded(r, file, memory, class, true, meta_guard)?;
    let level_trees = if version >= FORMAT_VERSION {
        let lt = get_level_trees(file, r, &add_blocks, data_start, data_end, meta_guard)?;
        if !is_base && !lt.is_empty() {
            return Err(corrupted(file, "delta segment has non-empty level_trees"));
        }
        lt
    } else {
        Vec::new()
    };
    Ok(PositionMeta {
        header: PositionHeader {
            column,
            data_type,
            bands,
        },
        add_distinct_values,
        add_total_rows,
        add_blocks,
        del_blocks,
        level_trees,
        dirty_by_ts,
    })
}
