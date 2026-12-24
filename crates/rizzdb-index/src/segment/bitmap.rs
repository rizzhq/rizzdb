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

/// Format version stored in the metadata section.
const FORMAT_VERSION: u8 = 1;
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

/// Approximate heap bytes of a [`Value`] (for cache charge and active-delta byte accounting).
pub(crate) fn value_heap_bytes(v: &Value) -> u64 {
    let extra = match v {
        Value::Text(s) => s.len() as u64,
        Value::Bytes(b) => b.len() as u64,
        Value::Json(j) => j.as_str().len() as u64,
        _ => 0,
    };
    std::mem::size_of::<Value>() as u64 + extra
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

/// In-memory metadata for one indexed position of a bitmap segment.
#[derive(Clone, Debug)]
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
    /// Rows modified at each commit timestamp covered by this segment, ascending by `Timestamp`.
    pub dirty_by_ts: BTreeMap<Timestamp, Candidates>,
}

/// Fixed metadata of a bitmap segment header.
#[derive(Clone, Debug)]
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
pub struct BitmapSegmentExpect {
    /// Owning index definition from catalog.
    pub def: IndexDef,
    /// Expected position headers (column, data type, bands) in definition order.
    pub positions: Vec<PositionHeader>,
}

/// Writer for one immutable bitmap `.seg` file.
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
        })
    }

    /// Configures whether [`Self::finish`] calls `sync()` (set `false` only for temporary spill
    /// segments never registered in the manifest).
    pub fn with_sync(mut self, sync: bool) -> Self {
        self.sync_on_finish = sync;
        self
    }

    /// Starts streaming sorted `(Value, Candidates)` entries for `(pos, polarity)`.
    pub fn begin_stream(&mut self, pos: usize, polarity: Polarity) -> Result<()> {
        self.flush_pending_block()?;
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
            first_value,
            last_value,
            entry_count,
            row_sum,
        };
        match polarity {
            Polarity::Add => self.positions[pos].add_blocks.push(dir_entry),
            Polarity::Del => self.positions[pos].del_blocks.push(dir_entry),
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
        if is_base {
            debug_assert!(live_del.is_empty(), "base segment must have empty live_del");
            for p in &self.positions {
                debug_assert!(
                    p.del_blocks.is_empty(),
                    "base segment must have no del blocks"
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
            .map(|p| p.add_blocks.len() + p.del_blocks.len())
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

    /// Evicts every data block of this segment from the shared cache.
    pub fn evict_from_cache(&self) {
        let mut keys = Vec::new();
        for p in &self.meta.positions {
            for b in p.add_blocks.iter().chain(&p.del_blocks) {
                keys.push((b.offset, 0));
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

    /// Streams and CRC-verifies every data block in this segment without populating `BlockCache`,
    /// returning the verified segment byte length.
    ///
    /// # Errors
    ///
    /// `Error::CheckpointCorrupted` or `Error::Io` on any block checksum or decode failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        for p in &self.meta.positions {
            for entry in p.add_blocks.iter().chain(&p.del_blocks) {
                let _ = self.read_block_uncached(entry)?;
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

// ---- codec helpers --------------------------------------------------------------------------

fn estimate_encoded_entry_bytes(value: &Value, bm: &Candidates) -> usize {
    let val_bytes = match value {
        Value::Text(s) => 8 + s.len(),
        Value::Bytes(b) => 8 + b.len(),
        Value::Json(j) => 8 + j.as_str().len(),
        _ => 16,
    };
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
    let mut entries = Vec::with_capacity(count as usize);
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
    }
    Ok(w.into_bytes())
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
    if version != FORMAT_VERSION {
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
    let mut positions = Vec::with_capacity(pos_count);
    for _ in 0..pos_count {
        let column = ColumnId::new(r.u16().map_err(decode_err)?);
        let data_type = get_data_type(&mut r).map_err(decode_err)?;
        let band_count = r.u8().map_err(decode_err)? as usize;
        let bands = if band_count == 0 {
            None
        } else {
            let mut bounds = Vec::with_capacity(band_count);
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
