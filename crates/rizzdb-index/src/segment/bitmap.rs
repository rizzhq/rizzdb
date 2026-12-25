//! Immutable bitmap segment file format (`.seg`, `FileKind::IndexSegment`, `ADR-0083`).
//!
//! Layout:
//! ```text
//! [0..8]      header magic = "RZSEG\0\0\x01"
//! [8..meta]   data blocks: each is [payload bytes][crc32c(payload): u32]
//!             payload = entry_count: u32 | entry_count × (value | chunk_count: u32 | chunks)
//! [meta..eof-48] metadata section (covered by footer.meta_crc):
//!             format_version: u8 (=1) | family: u8 (=1) | is_base: u8 | flags: u8 (=0)
//!             index: u32 | table: u32 | min_ts: u64 | max_ts: u64 | lower_ts: u64
//!             row_count: u64 | live_ins_bitmap | live_del_bitmap
//!             position_count: u8 | position_count × PositionMeta
//! [eof-48..eof] 48-byte footer:
//!             meta_offset: u64 | meta_len: u32 | meta_crc: u32 | row_count: u64
//!             max_ts: u64 | block_count: u32 | reserved: u32 | "RZSF" | footer_crc: u32
//! ```
//!
//! Opening a segment reads only the 48-byte footer and the metadata section (no data blocks are
//! read until queried). Data blocks (~32 KiB target) are read on demand through [`SegmentCache`]
//! (the shared `BlockCache` governed by `MemoryManager`, `ADR-0088`).

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    Bands, ColumnId, DataType, Error, IndexDef, IndexId, Result, TableId, Timestamp, Value,
};
use rizzdb_log::codec::{Reader, Writer, get_data_type, get_value, put_data_type, put_value};
use rizzdb_log::files::{FileId, FileKind, FileRef, corrupted, file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};
use rizzdb_log::{Vfs, VfsFile, crc32c};

use crate::pbitmap::Candidates;
use crate::segment::cache::{NoopSegmentCache, SegmentCache, get_cached, insert_cached};
use crate::validate_and_deserialize_roaring;

/// One indexed position's schema metadata stored inside a bitmap segment (`ADR-0083`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionHeader {
    /// The indexed column.
    pub column: ColumnId,
    /// Its column data type.
    pub data_type: DataType,
    /// Its bands (`None`: unbanded).
    pub bands: Option<Bands>,
}

impl PositionHeader {
    /// Extracts the [`PositionHeader`] list of bitmap index `def` on `table`.
    pub fn positions_of(def: &IndexDef, table: &rizzdb_core::TableDef) -> Vec<PositionHeader> {
        debug_assert!(
            !def.is_ordered(),
            "a bitmap index (`bitmap_positions` is empty for an ordered one)"
        );
        def.bitmap_positions()
            .iter()
            .map(|p| PositionHeader {
                column: p.column,
                data_type: table.columns[p.column.index()].data_type,
                bands: p.bands.clone(),
            })
            .collect()
    }
}

fn io_err(file: &str, message: impl Into<String>) -> Error {
    Error::Io {
        op: "write",
        file: file.to_owned(),
        message: message.into(),
    }
}

/// Legacy format version 1 (no level-tree summary blocks; still readable).
const FORMAT_VERSION_V1: u8 = 1;
/// Current format version stored in the metadata section (adds optional level-tree summary blocks).
const FORMAT_VERSION: u8 = 2;
/// Branching factor for hierarchical roaring-bitmap level-trees (`ADR-0083`, Meilisearch
/// `FACET_GROUP_SIZE = 4`).
pub const LEVEL_FANOUT: usize = 4;
/// Footer size in bytes.
pub const FOOTER_LEN: usize = 48;
/// Footer magic at bytes `[40..44]` of the footer.
const FOOTER_MAGIC: [u8; 4] = *b"RZSF";
/// Target uncompressed payload bytes per [`BitmapBlock`].
pub const TARGET_BLOCK_BYTES: usize = 32 * 1024;
/// Buffer size before flushing to VFS during segment writes.
const WRITE_BUFFER_BYTES: usize = 256 * 1024;

/// Whether a block stream holds positive (`Add`) or negative (`Del`) signed-delta bitmaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polarity {
    /// Additions (or full live bitmaps in a base segment).
    Add = 0,
    /// Deletions (empty in a base segment).
    Del = 1,
}

/// One cached decoded data block of a bitmap segment: sorted `(Value, Candidates)` pairs.
#[derive(Clone, Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct BitmapBlock {
    /// Strictly ascending values with non-empty bitmaps.
    pub entries: Vec<(Value, Candidates)>,
    /// Fixed decoded heap charge in bytes for `BlockCache` accounting.
    pub charge: u64,
}

impl BitmapBlock {
    /// Computes the decoded heap charge of `entries` for `BlockCache` accounting.
    pub fn compute_charge(entries: &[(Value, Candidates)]) -> u64 {
        let mut bytes = std::mem::size_of::<Self>() as u64 + (entries.len() as u64) * 64;
        for (v, bm) in entries {
            bytes += value_heap_bytes(v) + bm.heap_bytes();
        }
        bytes.max(64)
    }

    /// Binary-searches this block for `value`.
    #[inline]
    pub fn get(&self, value: &Value) -> Option<&Candidates> {
        self.entries
            .binary_search_by(|(v, _)| v.cmp(value))
            .ok()
            .map(|i| &self.entries[i].1)
    }
}

/// One cached decoded level-tree summary bitmap covering a contiguous leaf-block range.
#[derive(Clone, Debug)]
pub struct LevelNodeBitmap {
    /// Exact union of every leaf bitmap in `add_blocks[block_start..block_end]`.
    pub bitmap: Candidates,
    /// Fixed decoded heap charge in bytes for `BlockCache` accounting.
    pub charge: u64,
}

impl LevelNodeBitmap {
    fn new(bitmap: Candidates) -> Self {
        let charge = (std::mem::size_of::<Self>() as u64 + bitmap.heap_bytes()).max(64);
        Self { bitmap, charge }
    }
}

/// Read statistics returned by [`BitmapSegmentReader::range_union_with_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeUnionStats {
    /// Number of internal level-tree summary blocks read.
    pub level_nodes_read: usize,
    /// Number of Level-0 leaf data blocks read.
    pub leaf_blocks_read: usize,
}

/// Approximate heap bytes of a [`Value`] (for cache charge and active-delta byte accounting).
pub(crate) fn value_heap_bytes(v: &Value) -> u64 {
    std::mem::size_of::<Value>() as u64 + v.heap_bytes() as u64
}

/// Directory entry for one data block in a segment's metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockIndexEntry {
    /// Byte offset of the block payload in the `.seg` file.
    pub offset: u64,
    /// Byte length of the block payload (excluding the trailing 4-byte CRC-32C).
    pub len: u32,
    /// Smallest value in the block.
    pub first_value: Value,
    /// Largest value in the block (`>= first_value`).
    pub last_value: Value,
    /// Number of `(Value, Candidates)` entries in the block (`>= 1`).
    pub entry_count: u32,
    /// Sum of `bm.len()` over all entries in the block.
    pub row_sum: u64,
}

/// Directory entry for one internal level-tree summary bitmap in a base segment (`ADR-0083`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelNodeEntry {
    /// Byte offset of the CRC-32C-framed roaring bitmap payload in the `.seg` file.
    pub offset: u64,
    /// Byte length of the payload (excluding trailing 4-byte CRC-32C).
    pub len: u32,
    /// First Level-0 `add_blocks` index covered (inclusive).
    pub block_start: u32,
    /// End Level-0 `add_blocks` index covered (exclusive, `block_start < block_end`).
    pub block_end: u32,
    /// Smallest value in `add_blocks[block_start..block_end]`.
    pub first_value: Value,
    /// Largest value in `add_blocks[block_start..block_end]`.
    pub last_value: Value,
    /// Exact cardinality of the summary bitmap (`bm.len()`).
    pub row_count: u64,
}

/// In-memory metadata for one indexed position of a bitmap segment.
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct PositionMeta {
    /// Column, type, and optional bands (cross-checked against catalog on open).
    pub header: PositionHeader,
    /// Distinct values in `add_blocks`.
    pub add_distinct_values: u64,
    /// Sum of row bits across `add_blocks`.
    pub add_total_rows: u64,
    /// Sorted, non-overlapping block directory for `Polarity::Add`.
    pub add_blocks: Vec<BlockIndexEntry>,
    /// Sorted, non-overlapping block directory for `Polarity::Del` (empty for base).
    pub del_blocks: Vec<BlockIndexEntry>,
    /// Optional hierarchical summary levels (`level_trees[0]` = Level 1, `level_trees[1]` = Level 2,
    /// ...) over `add_blocks` in base segments (`ADR-0083`). Empty for deltas and v1 segments.
    pub level_trees: Vec<Vec<LevelNodeEntry>>,
    /// Rows modified at each commit timestamp covered by this segment, ascending by `Timestamp`.
    pub dirty_by_ts: BTreeMap<Timestamp, Candidates>,
}

/// Fixed metadata of a bitmap segment header.
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct BitmapSegmentMeta {
    /// The index.
    pub index: IndexId,
    /// Owning table.
    pub table: TableId,
    /// `true` for a base segment (`min_ts == 0`, no `Del` blocks), `false` for a delta.
    pub is_base: bool,
    /// Smallest commit timestamp covered.
    pub min_ts: Timestamp,
    /// Largest commit timestamp covered.
    pub max_ts: Timestamp,
    /// Minimum MVCC snapshot timestamp for which this segment's dirty set is complete.
    pub lower_ts: Timestamp,
    /// Live row count (base) or changed row-entry count (delta).
    pub row_count: u64,
    /// Live rows (for base) or newly inserted rows not also deleted (for delta).
    pub live_ins: Candidates,
    /// Deleted rows not also inserted (always empty for base).
    pub live_del: Candidates,
    /// Per-position metadata and block directories.
    pub positions: Vec<PositionMeta>,
}

/// Expected identity and schema passed to [`BitmapSegmentReader::open`].
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct BitmapSegmentExpect {
    /// Owning index definition from catalog.
    pub def: IndexDef,
    /// Expected position headers (column, data type, bands) in definition order.
    pub positions: Vec<PositionHeader>,
}

/// One in-progress level-tree node held in O(log N) streaming RAM during segment writes.
struct PendingLevelNode {
    block_start: u32,
    block_end: u32,
    first_value: Value,
    last_value: Value,
    children: u32,
    leaf_entries: u32,
    bitmap: Candidates,
}

/// Writer for one immutable bitmap `.seg` file.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct BitmapSegmentWriter {
    file: Box<dyn VfsFile>,
    file_id: FileId,
    name: String,
    buf: Vec<u8>,
    written: u64,
    total_blocks: u32,
    positions: Vec<PositionMeta>,
    current_pos: Option<(usize, Polarity)>,
    pending_entries: Vec<(Value, Candidates)>,
    pending_payload_est: usize,
    last_value_in_stream: Option<Value>,
    sync_on_finish: bool,
    build_level_trees: bool,
    pending_levels: Vec<Option<PendingLevelNode>>,
}

impl BitmapSegmentWriter {
    /// Creates `<file_id>.seg` and writes the 8-byte `RZSEG\0\0\x01` header.
    pub fn create(vfs: &dyn Vfs, file_id: FileId, positions: Vec<PositionHeader>) -> Result<Self> {
        let name = file_name(file_id, FileKind::IndexSegment);
        let file = vfs.create(&name)?;
        let mut buf = Vec::with_capacity(WRITE_BUFFER_BYTES);
        buf.extend_from_slice(&FileKind::IndexSegment.magic());
        let pos_meta = positions
            .into_iter()
            .map(|header| PositionMeta {
                header,
                add_distinct_values: 0,
                add_total_rows: 0,
                add_blocks: Vec::new(),
                del_blocks: Vec::new(),
                level_trees: Vec::new(),
                dirty_by_ts: BTreeMap::new(),
            })
            .collect();
        Ok(Self {
            file,
            file_id,
            name,
            buf,
            written: FileKind::IndexSegment.magic().len() as u64,
            total_blocks: 0,
            positions: pos_meta,
            current_pos: None,
            pending_entries: Vec::new(),
            pending_payload_est: 0,
            last_value_in_stream: None,
            sync_on_finish: true,
            build_level_trees: false,
            pending_levels: Vec::new(),
        })
    }

    /// Configures whether [`Self::finish`] calls `sync()` (set `false` only for temporary spill
    /// segments never registered in the manifest).
    pub fn with_sync(mut self, sync: bool) -> Self {
        self.sync_on_finish = sync;
        self
    }

    /// Configures whether `Polarity::Add` streams build hierarchical roaring-bitmap level-trees
    /// (`true` for durable base segments; `false` for delta segments and temporary spills).
    pub fn with_level_trees(mut self, build: bool) -> Self {
        self.build_level_trees = build;
        self
    }

    /// Starts streaming sorted `(Value, Candidates)` entries for `(pos, polarity)`.
    pub fn begin_stream(&mut self, pos: usize, polarity: Polarity) -> Result<()> {
        self.flush_pending_block()?;
        if let Some((prev_pos, Polarity::Add)) = self.current_pos {
            self.finish_level_stream(prev_pos)?;
        }
        assert!(pos < self.positions.len(), "position {pos} out of bounds");
        self.current_pos = Some((pos, polarity));
        self.last_value_in_stream = None;
        Ok(())
    }

    /// Appends one `(value, bitmap)` entry to the current stream (values must be strictly ascending,
    /// bitmap non-empty).
    pub fn push_entry(&mut self, value: Value, bitmap: Candidates) -> Result<()> {
        if bitmap.is_empty() {
            return Ok(());
        }
        let (pos, polarity) = self
            .current_pos
            .expect("begin_stream called before push_entry");
        if let Some(prev) = &self.last_value_in_stream {
            assert!(
                &value > prev,
                "bitmap segment stream values must be strictly ascending"
            );
        }
        let entry_est = estimate_encoded_entry_bytes(&value, &bitmap);
        if !self.pending_entries.is_empty()
            && self.pending_payload_est.saturating_add(entry_est) > TARGET_BLOCK_BYTES
        {
            self.flush_pending_block()?;
        }
        if polarity == Polarity::Add {
            self.positions[pos].add_distinct_values += 1;
            self.positions[pos].add_total_rows += bitmap.len();
        }
        self.last_value_in_stream = Some(value.clone());
        self.pending_entries.push((value, bitmap));
        self.pending_payload_est = self.pending_payload_est.saturating_add(entry_est);
        if self.pending_payload_est >= TARGET_BLOCK_BYTES {
            self.flush_pending_block()?;
        }
        Ok(())
    }

    /// Sets the `dirty_by_ts` map for position `pos`.
    pub fn set_dirty(&mut self, pos: usize, dirty: BTreeMap<Timestamp, Candidates>) {
        self.positions[pos].dirty_by_ts = dirty;
    }

    fn flush_pending_block(&mut self) -> Result<()> {
        if self.pending_entries.is_empty() {
            return Ok(());
        }
        let (pos, polarity) = self.current_pos.expect("current stream set");
        let entries = std::mem::take(&mut self.pending_entries);
        self.pending_payload_est = 0;

        let first_value = entries[0].0.clone();
        let last_value = entries[entries.len() - 1].0.clone();
        let entry_count = u32::try_from(entries.len())
            .map_err(|_| io_err(&self.name, "bitmap block entry count exceeds u32"))?;
        let mut row_sum = 0u64;

        let mut w = Writer::new();
        w.u32(entry_count);
        for (v, bm) in &entries {
            row_sum += bm.len();
            put_value(&mut w, v);
            put_candidates(&mut w, bm);
        }
        let payload = w.into_bytes();
        let payload_len = u32::try_from(payload.len())
            .map_err(|_| io_err(&self.name, "bitmap block payload exceeds u32"))?;
        let crc = crc32c(&payload);

        let offset = self.written;
        self.write_bytes(&payload)?;
        self.write_bytes(&crc.to_le_bytes())?;
        self.total_blocks = self
            .total_blocks
            .checked_add(1)
            .ok_or_else(|| io_err(&self.name, "bitmap segment block count overflow"))?;

        let dir_entry = BlockIndexEntry {
            offset,
            len: payload_len,
            first_value: first_value.clone(),
            last_value: last_value.clone(),
            entry_count,
            row_sum,
        };
        match polarity {
            Polarity::Add => {
                let block_idx = u32::try_from(self.positions[pos].add_blocks.len())
                    .map_err(|_| io_err(&self.name, "bitmap block index exceeds u32"))?;
                self.positions[pos].add_blocks.push(dir_entry);
                if self.build_level_trees {
                    let mut block_union = Candidates::new();
                    for (_, bm) in entries {
                        block_union.or_assign(&bm);
                    }
                    self.push_level_leaf(
                        pos,
                        block_idx,
                        first_value,
                        last_value,
                        entry_count,
                        block_union,
                    )?;
                }
            }
            Polarity::Del => self.positions[pos].del_blocks.push(dir_entry),
        }
        Ok(())
    }

    fn push_level_leaf(
        &mut self,
        pos: usize,
        block_idx: u32,
        first_value: Value,
        last_value: Value,
        leaf_entries: u32,
        bitmap: Candidates,
    ) -> Result<()> {
        let fanout = u32::try_from(LEVEL_FANOUT).expect("LEVEL_FANOUT fits u32");
        if self.pending_levels.is_empty() {
            self.pending_levels.push(None);
        }
        if leaf_entries >= fanout {
            if let Some(prev) = self.pending_levels[0].take() {
                if prev.leaf_entries >= 2 {
                    self.write_level_node(
                        pos,
                        0,
                        prev.block_start,
                        prev.block_end,
                        prev.first_value.clone(),
                        prev.last_value.clone(),
                        &prev.bitmap,
                    )?;
                }
                self.push_level_up(
                    pos,
                    1,
                    prev.block_start,
                    prev.block_end,
                    prev.first_value,
                    prev.last_value,
                    prev.leaf_entries,
                    prev.bitmap,
                )?;
            }
            self.write_level_node(
                pos,
                0,
                block_idx,
                block_idx + 1,
                first_value.clone(),
                last_value.clone(),
                &bitmap,
            )?;
            self.push_level_up(
                pos,
                1,
                block_idx,
                block_idx + 1,
                first_value,
                last_value,
                leaf_entries,
                bitmap,
            )?;
            return Ok(());
        }

        let merged = match self.pending_levels[0].take() {
            None => PendingLevelNode {
                block_start: block_idx,
                block_end: block_idx + 1,
                first_value,
                last_value,
                children: 1,
                leaf_entries,
                bitmap,
            },
            Some(mut p) => {
                p.block_end = block_idx + 1;
                p.last_value = last_value;
                p.children += 1;
                p.leaf_entries = p.leaf_entries.saturating_add(leaf_entries);
                p.bitmap.or_assign(&bitmap);
                p
            }
        };
        if merged.children >= fanout || merged.leaf_entries >= fanout {
            self.write_level_node(
                pos,
                0,
                merged.block_start,
                merged.block_end,
                merged.first_value.clone(),
                merged.last_value.clone(),
                &merged.bitmap,
            )?;
            self.push_level_up(
                pos,
                1,
                merged.block_start,
                merged.block_end,
                merged.first_value,
                merged.last_value,
                merged.leaf_entries,
                merged.bitmap,
            )?;
        } else {
            self.pending_levels[0] = Some(merged);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn push_level_up(
        &mut self,
        pos: usize,
        level_idx: usize,
        block_start: u32,
        block_end: u32,
        first_value: Value,
        last_value: Value,
        leaf_entries: u32,
        bitmap: Candidates,
    ) -> Result<()> {
        let fanout = u32::try_from(LEVEL_FANOUT).expect("LEVEL_FANOUT fits u32");
        if self.pending_levels.len() <= level_idx {
            self.pending_levels.resize_with(level_idx + 1, || None);
        }
        let merged = match self.pending_levels[level_idx].take() {
            None => PendingLevelNode {
                block_start,
                block_end,
                first_value,
                last_value,
                children: 1,
                leaf_entries,
                bitmap,
            },
            Some(mut p) => {
                p.block_end = block_end;
                p.last_value = last_value;
                p.children += 1;
                p.leaf_entries = p.leaf_entries.saturating_add(leaf_entries);
                p.bitmap.or_assign(&bitmap);
                p
            }
        };
        if merged.children >= fanout {
            self.write_level_node(
                pos,
                level_idx,
                merged.block_start,
                merged.block_end,
                merged.first_value.clone(),
                merged.last_value.clone(),
                &merged.bitmap,
            )?;
            self.push_level_up(
                pos,
                level_idx + 1,
                merged.block_start,
                merged.block_end,
                merged.first_value,
                merged.last_value,
                merged.leaf_entries,
                merged.bitmap,
            )?;
        } else {
            self.pending_levels[level_idx] = Some(merged);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_level_node(
        &mut self,
        pos: usize,
        level_idx: usize,
        block_start: u32,
        block_end: u32,
        first_value: Value,
        last_value: Value,
        bitmap: &Candidates,
    ) -> Result<()> {
        debug_assert!(!bitmap.is_empty(), "level node bitmap must be non-empty");
        let mut w = Writer::new();
        put_candidates(&mut w, bitmap);
        let payload = w.into_bytes();
        let payload_len = u32::try_from(payload.len())
            .map_err(|_| io_err(&self.name, "level node payload exceeds u32"))?;
        let crc = crc32c(&payload);
        let offset = self.written;
        self.write_bytes(&payload)?;
        self.write_bytes(&crc.to_le_bytes())?;
        self.total_blocks = self
            .total_blocks
            .checked_add(1)
            .ok_or_else(|| io_err(&self.name, "bitmap segment block count overflow"))?;

        let levels = &mut self.positions[pos].level_trees;
        if levels.len() <= level_idx {
            levels.resize_with(level_idx + 1, Vec::new);
        }
        levels[level_idx].push(LevelNodeEntry {
            offset,
            len: payload_len,
            block_start,
            block_end,
            first_value,
            last_value,
            row_count: bitmap.len(),
        });
        Ok(())
    }

    fn finish_level_stream(&mut self, pos: usize) -> Result<()> {
        if !self.build_level_trees || self.pending_levels.is_empty() {
            self.pending_levels.clear();
            return Ok(());
        }
        let fanout = u32::try_from(LEVEL_FANOUT).expect("LEVEL_FANOUT fits u32");
        let mut level_idx = 0usize;
        while level_idx < self.pending_levels.len() {
            if let Some(p) = self.pending_levels[level_idx].take() {
                let emit_here = if level_idx == 0 {
                    let has_l1 = self.positions[pos]
                        .level_trees
                        .first()
                        .is_some_and(|l| !l.is_empty());
                    (has_l1 && p.leaf_entries >= 2) || p.leaf_entries >= fanout
                } else {
                    p.children >= 2
                };
                if emit_here {
                    self.write_level_node(
                        pos,
                        level_idx,
                        p.block_start,
                        p.block_end,
                        p.first_value.clone(),
                        p.last_value.clone(),
                        &p.bitmap,
                    )?;
                }
                if level_idx + 1 < self.pending_levels.len() {
                    self.push_level_up(
                        pos,
                        level_idx + 1,
                        p.block_start,
                        p.block_end,
                        p.first_value,
                        p.last_value,
                        p.leaf_entries,
                        p.bitmap,
                    )?;
                }
            }
            level_idx += 1;
        }
        self.pending_levels.clear();
        let levels = &mut self.positions[pos].level_trees;
        while levels.last().is_some_and(Vec::is_empty) {
            levels.pop();
        }
        Ok(())
    }

    fn write_bytes(&mut self, data: &[u8]) -> Result<()> {
        if self.buf.len() + data.len() > WRITE_BUFFER_BYTES {
            self.flush_buf()?;
        }
        if data.len() >= WRITE_BUFFER_BYTES {
            self.file.append(data)?;
        } else {
            self.buf.extend_from_slice(data);
        }
        self.written = self
            .written
            .checked_add(data.len() as u64)
            .ok_or_else(|| io_err(&self.name, "file length overflow"))?;
        Ok(())
    }

    fn flush_buf(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.file.append(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    /// Finalizes metadata + 48-byte footer, syncs the file, and returns its [`IndexSegmentRef`].
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        mut self,
        index: IndexId,
        table: TableId,
        is_base: bool,
        min_ts: Timestamp,
        max_ts: Timestamp,
        lower_ts: Timestamp,
        row_count: u64,
        live_ins: Candidates,
        live_del: Candidates,
    ) -> Result<IndexSegmentRef> {
        self.flush_pending_block()?;
        if let Some((prev_pos, Polarity::Add)) = self.current_pos {
            self.finish_level_stream(prev_pos)?;
        }
        if is_base {
            debug_assert!(live_del.is_empty(), "base segment must have empty live_del");
            for p in &self.positions {
                debug_assert!(
                    p.del_blocks.is_empty(),
                    "base segment must have no del blocks"
                );
            }
        } else {
            for p in &self.positions {
                debug_assert!(
                    p.level_trees.is_empty(),
                    "delta segment must not carry level trees"
                );
            }
        }

        let meta_offset = self.written;
        let meta_bytes = encode_meta(
            &self.name,
            index,
            table,
            is_base,
            min_ts,
            max_ts,
            lower_ts,
            row_count,
            &live_ins,
            &live_del,
            &self.positions,
        )?;
        let meta_len = u32::try_from(meta_bytes.len())
            .map_err(|_| io_err(&self.name, "bitmap segment metadata exceeds u32"))?;
        let meta_crc = crc32c(&meta_bytes);
        self.write_bytes(&meta_bytes)?;

        let mut footer = [0u8; FOOTER_LEN];
        footer[0..8].copy_from_slice(&meta_offset.to_le_bytes());
        footer[8..12].copy_from_slice(&meta_len.to_le_bytes());
        footer[12..16].copy_from_slice(&meta_crc.to_le_bytes());
        footer[16..24].copy_from_slice(&row_count.to_le_bytes());
        footer[24..32].copy_from_slice(&max_ts.get().to_le_bytes());
        footer[32..36].copy_from_slice(&self.total_blocks.to_le_bytes());
        footer[36..40].copy_from_slice(&0u32.to_le_bytes());
        footer[40..44].copy_from_slice(&FOOTER_MAGIC);
        let footer_crc = crc32c(&footer[..44]);
        footer[44..48].copy_from_slice(&footer_crc.to_le_bytes());

        self.write_bytes(&footer)?;
        self.flush_buf()?;
        if self.sync_on_finish {
            self.file.sync()?;
        }

        Ok(IndexSegmentRef {
            file: FileRef {
                id: self.file_id,
                len: self.written,
                footer_crc,
            },
            is_base,
            min_ts,
            max_ts,
            row_count,
        })
    }
}

/// Reader for one immutable bitmap `.seg` file. Thread-safe, lock-free reads through [`SegmentCache`].
pub struct BitmapSegmentReader {
    file: Option<crate::segment::cache::SegmentFile>,
    file_ref: FileRef,
    name: String,
    meta: BitmapSegmentMeta,
    cache: Arc<dyn SegmentCache>,
    evict_on_drop: bool,
    retire_on_drop: std::sync::OnceLock<rizzdb_log::checkpoint::RetireQueue>,
}

impl std::fmt::Debug for BitmapSegmentReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BitmapSegmentReader")
            .field("file", &self.file_ref)
            .field("is_base", &self.meta.is_base)
            .field("min_ts", &self.meta.min_ts)
            .field("max_ts", &self.meta.max_ts)
            .field("row_count", &self.meta.row_count)
            .finish()
    }
}

impl Drop for BitmapSegmentReader {
    fn drop(&mut self) {
        if self.evict_on_drop {
            self.evict_from_cache();
        }
        // Close/forget the underlying read handle before retiring the file (ADR-0036, ADR-0106).
        if let Some(f) = self.file.take() {
            f.close();
        }
        if let Some(queue) = self.retire_on_drop.take() {
            queue.retire(self.file_ref.id, FileKind::IndexSegment);
        }
    }
}

impl BitmapSegmentReader {
    /// Marks this segment to be queued into `queue` once the last `Arc<BitmapSegmentReader>` drops
    /// and closes its file handle (`ADR-0036`).
    pub fn defer_retire(&self, queue: rizzdb_log::checkpoint::RetireQueue) {
        let _ = self.retire_on_drop.set(queue);
    }

    /// Opens `<seg.file.id>.seg`, verifies magic, footer CRC, metadata CRC, manifest cross-checks,
    /// and schema expectations without reading any data blocks.
    pub fn open(
        vfs: &dyn Vfs,
        seg: &IndexSegmentRef,
        expect: &BitmapSegmentExpect,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self> {
        Self::open_inner(vfs, seg, expect, cache, true)
    }

    /// Opens a segment bypassing `BlockCache` (for isolated background merges/compactions).
    pub fn open_uncached(
        vfs: &dyn Vfs,
        seg: &IndexSegmentRef,
        expect: &BitmapSegmentExpect,
    ) -> Result<Self> {
        Self::open_inner(vfs, seg, expect, Arc::new(NoopSegmentCache), false)
    }

    fn open_inner(
        vfs: &dyn Vfs,
        seg: &IndexSegmentRef,
        expect: &BitmapSegmentExpect,
        cache: Arc<dyn SegmentCache>,
        evict_on_drop: bool,
    ) -> Result<Self> {
        let name = file_name(seg.file.id, FileKind::IndexSegment);
        let file = vfs.open_read(&name)?;
        let actual_len = file.len()?;
        let magic_len = FileKind::IndexSegment.magic().len() as u64;
        if actual_len != seg.file.len {
            return Err(corrupted(
                &name,
                format!(
                    "length {} differs from manifest {}",
                    actual_len, seg.file.len
                ),
            ));
        }
        if actual_len < magic_len + FOOTER_LEN as u64 {
            return Err(corrupted(
                &name,
                format!("truncated file ({actual_len} bytes)"),
            ));
        }
        let header = file.read_at(0, magic_len as usize)?;
        if header.as_slice() != FileKind::IndexSegment.magic() {
            return Err(corrupted(&name, "bad header magic"));
        }
        let footer_offset = actual_len - FOOTER_LEN as u64;
        let footer = file.read_at(footer_offset, FOOTER_LEN)?;
        if footer[40..44] != FOOTER_MAGIC {
            return Err(corrupted(&name, "bad footer magic"));
        }
        let stored_footer_crc = u32::from_le_bytes(footer[44..48].try_into().expect("4 bytes"));
        let calc_footer_crc = crc32c(&footer[..44]);
        if stored_footer_crc != calc_footer_crc {
            return Err(corrupted(&name, "footer CRC mismatch"));
        }
        if stored_footer_crc != seg.file.footer_crc {
            return Err(corrupted(
                &name,
                format!(
                    "footer CRC {stored_footer_crc:#x} differs from manifest {:#x}",
                    seg.file.footer_crc
                ),
            ));
        }
        let meta_offset = u64::from_le_bytes(footer[0..8].try_into().expect("8 bytes"));
        let meta_len = u32::from_le_bytes(footer[8..12].try_into().expect("4 bytes"));
        let meta_crc = u32::from_le_bytes(footer[12..16].try_into().expect("4 bytes"));
        let footer_rows = u64::from_le_bytes(footer[16..24].try_into().expect("8 bytes"));
        let footer_max_ts = Timestamp::new(u64::from_le_bytes(
            footer[24..32].try_into().expect("8 bytes"),
        ));
        let footer_blocks = u32::from_le_bytes(footer[32..36].try_into().expect("4 bytes"));

        if meta_offset < magic_len
            || meta_offset
                .checked_add(u64::from(meta_len))
                .is_none_or(|end| end != footer_offset)
        {
            return Err(corrupted(&name, "invalid metadata offset/length in footer"));
        }
        let meta_bytes = file.read_at(meta_offset, meta_len as usize)?;
        if crc32c(&meta_bytes) != meta_crc {
            return Err(corrupted(&name, "metadata CRC mismatch"));
        }
        let meta = decode_meta(&meta_bytes, magic_len, meta_offset)
            .map_err(|reason| corrupted(&name, reason))?;

        // Cross-check metadata against footer, manifest ref, and catalog definition.
        if meta.index != expect.def.id || meta.table != expect.def.table {
            return Err(corrupted(
                &name,
                format!(
                    "index/table ({:?}, {:?}) differs from expected ({:?}, {:?})",
                    meta.index, meta.table, expect.def.id, expect.def.table
                ),
            ));
        }
        if meta.is_base != seg.is_base
            || meta.min_ts != seg.min_ts
            || meta.max_ts != seg.max_ts
            || meta.row_count != seg.row_count
            || meta.max_ts != footer_max_ts
            || meta.row_count != footer_rows
        {
            return Err(corrupted(&name, "metadata disagrees with footer/manifest"));
        }
        let counted_blocks: usize = meta
            .positions
            .iter()
            .map(|p| {
                p.add_blocks.len()
                    + p.del_blocks.len()
                    + p.level_trees.iter().map(Vec::len).sum::<usize>()
            })
            .sum();
        if counted_blocks != footer_blocks as usize {
            return Err(corrupted(
                &name,
                format!("block count {counted_blocks} differs from footer {footer_blocks}"),
            ));
        }
        if meta.positions.len() != expect.positions.len()
            || meta
                .positions
                .iter()
                .zip(&expect.positions)
                .any(|(a, b)| a.header != *b)
        {
            return Err(corrupted(&name, "segment positions differ from catalog"));
        }

        let seg_file = crate::segment::cache::SegmentFile::from_open(
            cache.as_ref(),
            seg.file.id,
            seg.file.len,
            file,
        );
        Ok(Self {
            file: Some(seg_file),
            file_ref: seg.file,
            name,
            meta,
            cache,
            evict_on_drop,
            retire_on_drop: std::sync::OnceLock::new(),
        })
    }

    /// The segment's [`FileRef`].
    #[inline]
    pub fn file_ref(&self) -> FileRef {
        self.file_ref
    }

    /// The segment's metadata.
    #[inline]
    pub fn meta(&self) -> &BitmapSegmentMeta {
        &self.meta
    }

    /// The segment's [`IndexSegmentRef`] reconstructed from its verified header & footer.
    pub fn segment_ref(&self) -> IndexSegmentRef {
        IndexSegmentRef {
            file: self.file_ref,
            is_base: self.meta.is_base,
            min_ts: self.meta.min_ts,
            max_ts: self.meta.max_ts,
            row_count: self.meta.row_count,
        }
    }

    /// Evicts every data and level-tree block of this segment from the shared cache.
    pub fn evict_from_cache(&self) {
        let mut keys = Vec::new();
        for p in &self.meta.positions {
            for b in p.add_blocks.iter().chain(&p.del_blocks) {
                keys.push((b.offset, 0));
            }
            for level in &p.level_trees {
                for n in level {
                    keys.push((n.offset, 0));
                }
            }
        }
        if !keys.is_empty() {
            self.cache.evict_file(self.file_ref.id, &keys);
        }
    }

    /// Block directory for `(pos, polarity)`.
    #[inline]
    pub fn blocks(&self, pos: usize, polarity: Polarity) -> &[BlockIndexEntry] {
        match polarity {
            Polarity::Add => &self.meta.positions[pos].add_blocks,
            Polarity::Del => &self.meta.positions[pos].del_blocks,
        }
    }

    /// Hierarchical level-tree directories for position `pos` (empty for deltas and v1 segments).
    #[inline]
    pub fn level_trees(&self, pos: usize) -> &[Vec<LevelNodeEntry>] {
        &self.meta.positions[pos].level_trees
    }

    /// Streams and CRC-verifies every data and level-tree block in this segment without
    /// populating `BlockCache`, returning the verified segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::CheckpointCorrupted` or `Error::Io` on any block checksum or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        for p in &self.meta.positions {
            for entry in p.add_blocks.iter().chain(&p.del_blocks) {
                let _ = self.read_block_uncached(entry)?;
            }
            for level in &p.level_trees {
                for node in level {
                    let _ = self.read_level_node_uncached(node)?;
                }
            }
        }
        Ok(self.file_ref.len)
    }

    /// Reads and decodes the block at `entry`, using the shared `BlockCache`.
    pub fn read_block(&self, entry: &BlockIndexEntry) -> Result<Arc<BitmapBlock>> {
        if let Some(cached) =
            get_cached::<BitmapBlock>(self.cache.as_ref(), self.file_ref.id, entry.offset, 0)
        {
            return Ok(cached);
        }
        let block = Arc::new(self.read_block_uncached(entry)?);
        insert_cached(
            self.cache.as_ref(),
            self.file_ref.id,
            entry.offset,
            0,
            Arc::clone(&block),
            block.charge,
        );
        Ok(block)
    }

    /// Reads and verifies a data block directly from VFS without inserting into `BlockCache`.
    pub fn read_block_uncached(&self, entry: &BlockIndexEntry) -> Result<BitmapBlock> {
        let raw_len = entry.len as usize + 4;
        let file = self
            .file
            .as_ref()
            .expect("segment reader file is live until Drop");
        let raw = file.read_at(entry.offset, raw_len)?;
        if raw.len() != raw_len {
            return Err(corrupted(
                &self.name,
                format!("short block read at offset {}", entry.offset),
            ));
        }
        let payload = &raw[..entry.len as usize];
        let stored_crc = u32::from_le_bytes(raw[entry.len as usize..].try_into().expect("4 bytes"));
        if crc32c(payload) != stored_crc {
            return Err(corrupted(
                &self.name,
                format!("block CRC mismatch at offset {}", entry.offset),
            ));
        }
        decode_bitmap_block(payload, entry).map_err(|reason| corrupted(&self.name, reason))
    }

    /// Reads and decodes a level-tree summary bitmap through the shared `BlockCache`.
    pub fn read_level_node(&self, entry: &LevelNodeEntry) -> Result<Arc<LevelNodeBitmap>> {
        if let Some(cached) =
            get_cached::<LevelNodeBitmap>(self.cache.as_ref(), self.file_ref.id, entry.offset, 0)
        {
            return Ok(cached);
        }
        let node = Arc::new(self.read_level_node_uncached(entry)?);
        insert_cached(
            self.cache.as_ref(),
            self.file_ref.id,
            entry.offset,
            0,
            Arc::clone(&node),
            node.charge,
        );
        Ok(node)
    }

    /// Reads and CRC-verifies a level-tree summary bitmap directly from VFS without caching.
    pub fn read_level_node_uncached(&self, entry: &LevelNodeEntry) -> Result<LevelNodeBitmap> {
        let raw_len = entry.len as usize + 4;
        let file = self
            .file
            .as_ref()
            .expect("segment reader file is live until Drop");
        let raw = file.read_at(entry.offset, raw_len)?;
        if raw.len() != raw_len {
            return Err(corrupted(
                &self.name,
                format!("short level node read at offset {}", entry.offset),
            ));
        }
        let payload = &raw[..entry.len as usize];
        let stored_crc = u32::from_le_bytes(raw[entry.len as usize..].try_into().expect("4 bytes"));
        if crc32c(payload) != stored_crc {
            return Err(corrupted(
                &self.name,
                format!("level node CRC mismatch at offset {}", entry.offset),
            ));
        }
        decode_level_node(payload, entry).map_err(|reason| corrupted(&self.name, reason))
    }

    /// Point lookup for a single `value` at `(pos, polarity)`. Returns `Ok(None)` if absent.
    pub fn get_value(
        &self,
        pos: usize,
        polarity: Polarity,
        value: &Value,
    ) -> Result<Option<Candidates>> {
        let dir = self.blocks(pos, polarity);
        // Find the first block with `last_value >= value`.
        let idx = dir.partition_point(|b| &b.last_value < value);
        let Some(entry) = dir.get(idx) else {
            return Ok(None);
        };
        if value < &entry.first_value {
            return Ok(None);
        }
        let block = self.read_block(entry)?;
        Ok(block.get(value).cloned())
    }

    /// Unions all non-NULL entry bitmaps at `(pos, polarity)` whose value falls in `(lower, upper)`
    /// into `out`, exploiting the hierarchical level-tree when available (`O(log N)` block unions).
    pub fn range_union(
        &self,
        pos: usize,
        polarity: Polarity,
        lower: std::ops::Bound<&Value>,
        upper: std::ops::Bound<&Value>,
        out: &mut Candidates,
    ) -> Result<()> {
        let _ = self.range_union_with_stats(pos, polarity, lower, upper, out)?;
        Ok(())
    }

    /// Like [`Self::range_union`], also returning internal vs leaf block read counts.
    pub fn range_union_with_stats(
        &self,
        pos: usize,
        polarity: Polarity,
        lower: std::ops::Bound<&Value>,
        upper: std::ops::Bound<&Value>,
        out: &mut Candidates,
    ) -> Result<RangeUnionStats> {
        let mut stats = RangeUnionStats::default();
        // Exclude `Value::Null` (which sorts first in `Value::Ord`) when lower is unbounded.
        let eff_lo = match lower {
            std::ops::Bound::Unbounded => std::ops::Bound::Excluded(&Value::Null),
            other => other,
        };
        if is_empty_value_range(eff_lo, upper) {
            return Ok(stats);
        }
        let dir = self.blocks(pos, polarity);
        let mut blk_lo = dir.partition_point(|b| is_below_lower(&b.last_value, eff_lo));
        let mut blk_hi = dir.partition_point(|b| !is_above_upper(&b.first_value, upper));
        if blk_lo >= blk_hi {
            return Ok(stats);
        }

        // Handle partially overlapping left edge block at Level 0.
        if is_below_lower(&dir[blk_lo].first_value, eff_lo)
            || is_above_upper(&dir[blk_lo].last_value, upper)
        {
            let block = self.read_block(&dir[blk_lo])?;
            stats.leaf_blocks_read += 1;
            union_block_range(&block, eff_lo, upper, out);
            blk_lo += 1;
        }
        // Handle partially overlapping right edge block at Level 0.
        if blk_lo < blk_hi
            && (is_below_lower(&dir[blk_hi - 1].first_value, eff_lo)
                || is_above_upper(&dir[blk_hi - 1].last_value, upper))
        {
            let block = self.read_block(&dir[blk_hi - 1])?;
            stats.leaf_blocks_read += 1;
            union_block_range(&block, eff_lo, upper, out);
            blk_hi -= 1;
        }
        if blk_lo >= blk_hi {
            return Ok(stats);
        }

        let levels = if polarity == Polarity::Add {
            self.level_trees(pos)
        } else {
            &[]
        };
        let top_level = levels.len().checked_sub(1);
        self.cover_blocks(dir, levels, top_level, blk_lo, blk_hi, out, &mut stats)?;
        Ok(stats)
    }

    #[allow(clippy::too_many_arguments)]
    fn cover_blocks(
        &self,
        dir: &[BlockIndexEntry],
        levels: &[Vec<LevelNodeEntry>],
        level_idx: Option<usize>,
        lo: usize,
        hi: usize,
        out: &mut Candidates,
        stats: &mut RangeUnionStats,
    ) -> Result<()> {
        if lo >= hi {
            return Ok(());
        }
        let Some(li) = level_idx else {
            for b in &dir[lo..hi] {
                let block = self.read_block(b)?;
                stats.leaf_blocks_read += 1;
                for (_, bm) in &block.entries {
                    out.or_assign(bm);
                }
            }
            return Ok(());
        };
        let nodes = &levels[li];
        let next_level = li.checked_sub(1);
        let first = nodes.partition_point(|n| (n.block_start as usize) < lo);
        let mut cur = lo;
        for node in &nodes[first..] {
            let n_start = node.block_start as usize;
            let n_end = node.block_end as usize;
            if n_start >= hi || n_end > hi {
                break;
            }
            if n_start > cur {
                self.cover_blocks(dir, levels, next_level, cur, n_start, out, stats)?;
            }
            let nb = self.read_level_node(node)?;
            stats.level_nodes_read += 1;
            out.or_assign(&nb.bitmap);
            cur = n_end;
        }
        if cur < hi {
            self.cover_blocks(dir, levels, next_level, cur, hi, out, stats)?;
        }
        Ok(())
    }

    /// Zero-I/O metadata upper bound on the number of rows matching non-NULL values in
    /// `(lower, upper)` at `(pos, polarity)`.
    pub fn range_cardinality_upper_bound(
        &self,
        pos: usize,
        polarity: Polarity,
        lower: std::ops::Bound<&Value>,
        upper: std::ops::Bound<&Value>,
    ) -> u64 {
        let eff_lo = match lower {
            std::ops::Bound::Unbounded => std::ops::Bound::Excluded(&Value::Null),
            other => other,
        };
        if is_empty_value_range(eff_lo, upper) {
            return 0;
        }
        let dir = self.blocks(pos, polarity);
        let blk_lo = dir.partition_point(|b| is_below_lower(&b.last_value, eff_lo));
        let blk_hi = dir.partition_point(|b| !is_above_upper(&b.first_value, upper));
        if blk_lo >= blk_hi {
            return 0;
        }
        let mut sum = 0u64;
        for b in &dir[blk_lo..blk_hi] {
            sum = sum.saturating_add(b.row_sum);
        }
        sum
    }

    /// Unions every dirty bitmap of position `pos` with `touch_ts > read_ts` into `out`.
    pub fn accumulate_dirty_after(&self, pos: usize, read_ts: Timestamp, out: &mut Candidates) {
        if read_ts >= self.meta.max_ts {
            return;
        }
        let map = &self.meta.positions[pos].dirty_by_ts;
        for (&ts, bm) in map.range((
            std::ops::Bound::Excluded(read_ts),
            std::ops::Bound::Unbounded,
        )) {
            debug_assert!(ts > read_ts);
            out.or_assign(bm);
        }
    }
}

#[inline]
pub(crate) fn is_below_lower(v: &Value, lower: std::ops::Bound<&Value>) -> bool {
    match lower {
        std::ops::Bound::Unbounded => false,
        std::ops::Bound::Included(lo) => v < lo,
        std::ops::Bound::Excluded(lo) => v <= lo,
    }
}

#[inline]
pub(crate) fn is_above_upper(v: &Value, upper: std::ops::Bound<&Value>) -> bool {
    match upper {
        std::ops::Bound::Unbounded => false,
        std::ops::Bound::Included(hi) => v > hi,
        std::ops::Bound::Excluded(hi) => v >= hi,
    }
}

#[inline]
pub(crate) fn is_empty_value_range(
    lower: std::ops::Bound<&Value>,
    upper: std::ops::Bound<&Value>,
) -> bool {
    match (lower, upper) {
        (std::ops::Bound::Included(lo), std::ops::Bound::Included(hi)) => lo > hi,
        (
            std::ops::Bound::Included(lo) | std::ops::Bound::Excluded(lo),
            std::ops::Bound::Excluded(hi),
        )
        | (std::ops::Bound::Excluded(lo), std::ops::Bound::Included(hi)) => lo >= hi,
        _ => false,
    }
}

fn union_block_range(
    block: &BitmapBlock,
    lower: std::ops::Bound<&Value>,
    upper: std::ops::Bound<&Value>,
    out: &mut Candidates,
) {
    let start = block
        .entries
        .partition_point(|(v, _)| is_below_lower(v, lower));
    for (v, bm) in &block.entries[start..] {
        if is_above_upper(v, upper) {
            break;
        }
        out.or_assign(bm);
    }
}

// ---- codec helpers --------------------------------------------------------------------------

fn estimate_encoded_entry_bytes(value: &Value, bm: &Candidates) -> usize {
    let val_bytes = 16 + value.heap_bytes();
    let bm_bytes: usize = bm.chunks().map(|(_, c)| 12 + c.serialized_size()).sum();
    val_bytes + 4 + bm_bytes
}

pub(crate) fn put_candidates(w: &mut Writer, bm: &Candidates) {
    let count = u32::try_from(bm.chunk_count()).expect("chunk count fits u32");
    w.u32(count);
    let mut scratch = Vec::new();
    for (hi, chunk) in bm.chunks() {
        scratch.clear();
        chunk
            .serialize_into(&mut scratch)
            .expect("Vec<u8> write cannot fail");
        w.u64(hi);
        w.len(scratch.len());
        w.raw(&scratch);
    }
}

pub(crate) fn get_candidates(r: &mut Reader<'_>) -> std::result::Result<Candidates, String> {
    let count = r.u32().map_err(decode_err)?;
    let mut out = Candidates::new();
    let mut prev_hi: Option<u64> = None;
    for _ in 0..count {
        let hi = r.u64().map_err(decode_err)?;
        if let Some(p) = prev_hi
            && hi <= p
        {
            return Err("roaring chunk keys not strictly ascending".to_owned());
        }
        prev_hi = Some(hi);
        let len = r.u32().map_err(decode_err)? as usize;
        let bytes = r.bytes(len).map_err(decode_err)?;
        let chunk = validate_and_deserialize_roaring(bytes)
            .map_err(|reason| format!("invalid roaring chunk: {reason}"))?;
        if chunk.is_empty() {
            return Err("empty roaring chunk in segment".to_owned());
        }
        if chunk.max().is_some_and(|m| m >= 1 << 16) {
            return Err("roaring chunk has value >= 2^16".to_owned());
        }
        out.push_chunk(hi, chunk);
    }
    Ok(out)
}

fn decode_err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn decode_bitmap_block(
    payload: &[u8],
    entry: &BlockIndexEntry,
) -> std::result::Result<BitmapBlock, String> {
    let mut r = Reader::new(payload);
    let count = r.u32().map_err(decode_err)?;
    if count != entry.entry_count || count == 0 {
        return Err(format!(
            "block entry count {count} differs from directory {}",
            entry.entry_count
        ));
    }
    let mut entries = Vec::with_capacity((count as usize).min(r.remaining() / 2));
    let mut row_sum = 0u64;
    for i in 0..count {
        let val = get_value(&mut r).map_err(decode_err)?;
        if let Some((prev, _)) = entries.last()
            && &val <= prev
        {
            return Err("block values not strictly ascending".to_owned());
        }
        let bm = get_candidates(&mut r)?;
        if bm.is_empty() {
            return Err("empty bitmap entry in block".to_owned());
        }
        if i == 0 && val != entry.first_value {
            return Err("block first value differs from directory".to_owned());
        }
        if i + 1 == count && val != entry.last_value {
            return Err("block last value differs from directory".to_owned());
        }
        row_sum += bm.len();
        entries.push((val, bm));
    }
    if r.remaining() != 0 {
        return Err("trailing bytes in bitmap block".to_owned());
    }
    if row_sum != entry.row_sum {
        return Err(format!(
            "block row_sum {row_sum} differs from directory {}",
            entry.row_sum
        ));
    }
    let charge = BitmapBlock::compute_charge(&entries);
    Ok(BitmapBlock { entries, charge })
}

fn decode_level_node(
    payload: &[u8],
    entry: &LevelNodeEntry,
) -> std::result::Result<LevelNodeBitmap, String> {
    let mut r = Reader::new(payload);
    let bm = get_candidates(&mut r)?;
    if r.remaining() != 0 {
        return Err("trailing bytes in level node block".to_owned());
    }
    if bm.is_empty() {
        return Err("empty bitmap in level node block".to_owned());
    }
    if bm.len() != entry.row_count {
        return Err(format!(
            "level node row_count {} differs from directory {}",
            bm.len(),
            entry.row_count
        ));
    }
    Ok(LevelNodeBitmap::new(bm))
}

#[allow(clippy::too_many_arguments)]
fn encode_meta(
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
    w.u8(FORMAT_VERSION);
    w.u8(IndexSegmentFamily::Bitmap.tag());
    w.u8(u8::from(is_base));
    w.u8(0); // flags
    w.u32(index.get());
    w.u32(table.get());
    w.u64(min_ts.get());
    w.u64(max_ts.get());
    w.u64(lower_ts.get());
    w.u64(row_count);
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
        let dirty_count = u32::try_from(p.dirty_by_ts.len())
            .map_err(|_| io_err(file, "dirty timestamp count exceeds u32"))?;
        w.u32(dirty_count);
        for (&ts, bm) in &p.dirty_by_ts {
            w.u64(ts.get());
            put_candidates(&mut w, bm);
        }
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
    r: &mut Reader<'_>,
    add_blocks: &[BlockIndexEntry],
    data_start: u64,
    data_end: u64,
) -> std::result::Result<Vec<Vec<LevelNodeEntry>>, String> {
    let level_count = r.u8().map_err(decode_err)? as usize;
    let mut levels = Vec::with_capacity(level_count.min(r.remaining() / 4));
    for _ in 0..level_count {
        let node_count = r.u32().map_err(decode_err)? as usize;
        let mut nodes = Vec::with_capacity(node_count.min(1024));
        let mut prev_end: u32 = 0;
        for _ in 0..node_count {
            let offset = r.u64().map_err(decode_err)?;
            let len = r.u32().map_err(decode_err)?;
            let block_start = r.u32().map_err(decode_err)?;
            let block_end = r.u32().map_err(decode_err)?;
            let first_value = get_value(r).map_err(decode_err)?;
            let last_value = get_value(r).map_err(decode_err)?;
            let row_count = r.u64().map_err(decode_err)?;
            if block_start >= block_end
                || (block_end as usize) > add_blocks.len()
                || row_count == 0
                || first_value > last_value
            {
                return Err("invalid level node directory entry".to_owned());
            }
            if !nodes.is_empty() && block_start < prev_end {
                return Err("level node directory blocks overlap or unsorted".to_owned());
            }
            if first_value != add_blocks[block_start as usize].first_value
                || last_value != add_blocks[block_end as usize - 1].last_value
            {
                return Err("level node bounds disagree with leaf block directory".to_owned());
            }
            let block_end_off = offset
                .checked_add(u64::from(len))
                .and_then(|e| e.checked_add(4))
                .ok_or_else(|| "level node offset overflow".to_owned())?;
            if offset < data_start || block_end_off > data_end {
                return Err("level node out of data section bounds".to_owned());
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
    let n =
        u32::try_from(dir.len()).map_err(|_| io_err(file, "block directory length exceeds u32"))?;
    w.u32(n);
    for b in dir {
        w.u64(b.offset);
        w.u32(b.len);
        put_value(w, &b.first_value);
        put_value(w, &b.last_value);
        w.u32(b.entry_count);
        w.u64(b.row_sum);
    }
    Ok(())
}

fn get_block_dir(
    r: &mut Reader<'_>,
    data_start: u64,
    data_end: u64,
) -> std::result::Result<Vec<BlockIndexEntry>, String> {
    let n = r.u32().map_err(decode_err)? as usize;
    let mut dir = Vec::with_capacity(n.min(1024));
    let mut prev_last: Option<Value> = None;
    for _ in 0..n {
        let offset = r.u64().map_err(decode_err)?;
        let len = r.u32().map_err(decode_err)?;
        let first_value = get_value(r).map_err(decode_err)?;
        let last_value = get_value(r).map_err(decode_err)?;
        let entry_count = r.u32().map_err(decode_err)?;
        let row_sum = r.u64().map_err(decode_err)?;
        if entry_count == 0 || first_value > last_value {
            return Err("invalid block directory entry".to_owned());
        }
        if let Some(pl) = &prev_last
            && &first_value <= pl
        {
            return Err("block directory values overlap or unsorted".to_owned());
        }
        let block_end = offset
            .checked_add(u64::from(len))
            .and_then(|e| e.checked_add(4))
            .ok_or_else(|| "block offset overflow".to_owned())?;
        if offset < data_start || block_end > data_end {
            return Err("block out of data section bounds".to_owned());
        }
        prev_last = Some(last_value.clone());
        dir.push(BlockIndexEntry {
            offset,
            len,
            first_value,
            last_value,
            entry_count,
            row_sum,
        });
    }
    Ok(dir)
}

fn decode_meta(
    bytes: &[u8],
    data_start: u64,
    data_end: u64,
) -> std::result::Result<BitmapSegmentMeta, String> {
    let mut r = Reader::new(bytes);
    let version = r.u8().map_err(decode_err)?;
    if version != FORMAT_VERSION_V1 && version != FORMAT_VERSION {
        return Err(format!(
            "unsupported bitmap segment format version {version}"
        ));
    }
    let family = r.u8().map_err(decode_err)?;
    if family != IndexSegmentFamily::Bitmap.tag() {
        return Err(format!("expected bitmap segment family 1, got {family}"));
    }
    let is_base = match r.u8().map_err(decode_err)? {
        0 => false,
        1 => true,
        other => return Err(format!("invalid is_base flag {other}")),
    };
    let flags = r.u8().map_err(decode_err)?;
    if flags != 0 {
        return Err(format!("unsupported segment flags {flags}"));
    }
    let index = IndexId::new(r.u32().map_err(decode_err)?);
    let table = TableId::new(r.u32().map_err(decode_err)?);
    let min_ts = Timestamp::new(r.u64().map_err(decode_err)?);
    let max_ts = Timestamp::new(r.u64().map_err(decode_err)?);
    let lower_ts = Timestamp::new(r.u64().map_err(decode_err)?);
    let row_count = r.u64().map_err(decode_err)?;
    if min_ts > max_ts {
        return Err("min_ts > max_ts in segment metadata".to_owned());
    }
    let live_ins = get_candidates(&mut r)?;
    let live_del = get_candidates(&mut r)?;
    if is_base && !live_del.is_empty() {
        return Err("base segment has non-empty live_del".to_owned());
    }

    let pos_count = r.u8().map_err(decode_err)? as usize;
    if pos_count == 0 {
        return Err("bitmap segment has zero positions".to_owned());
    }
    let mut positions = Vec::with_capacity(pos_count.min(r.remaining() / 8));
    for _ in 0..pos_count {
        let column = ColumnId::new(r.u16().map_err(decode_err)?);
        let data_type = get_data_type(&mut r).map_err(decode_err)?;
        let band_count = r.u8().map_err(decode_err)? as usize;
        let bands = if band_count == 0 {
            None
        } else {
            let mut bounds = Vec::with_capacity(band_count.min(r.remaining()));
            for _ in 0..band_count {
                bounds.push(get_value(&mut r).map_err(decode_err)?);
            }
            Some(Bands::new(data_type, bounds).map_err(|e| e.to_string())?)
        };
        let add_distinct_values = r.u64().map_err(decode_err)?;
        let add_total_rows = r.u64().map_err(decode_err)?;
        let add_blocks = get_block_dir(&mut r, data_start, data_end)?;
        let del_blocks = get_block_dir(&mut r, data_start, data_end)?;
        if is_base && !del_blocks.is_empty() {
            return Err("base segment has non-empty del_blocks".to_owned());
        }
        let dirty_count = r.u32().map_err(decode_err)? as usize;
        let mut dirty_by_ts = BTreeMap::new();
        let mut prev_ts: Option<Timestamp> = None;
        for _ in 0..dirty_count {
            let ts = Timestamp::new(r.u64().map_err(decode_err)?);
            if let Some(p) = prev_ts
                && ts <= p
            {
                return Err("dirty timestamps not strictly ascending".to_owned());
            }
            prev_ts = Some(ts);
            let bm = get_candidates(&mut r)?;
            if bm.is_empty() {
                return Err("empty dirty bitmap in segment metadata".to_owned());
            }
            dirty_by_ts.insert(ts, bm);
        }
        let level_trees = if version >= FORMAT_VERSION {
            let lt = get_level_trees(&mut r, &add_blocks, data_start, data_end)?;
            if !is_base && !lt.is_empty() {
                return Err("delta segment has non-empty level_trees".to_owned());
            }
            lt
        } else {
            Vec::new()
        };
        positions.push(PositionMeta {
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
        });
    }
    if r.remaining() != 0 {
        return Err("trailing bytes in segment metadata".to_owned());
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
