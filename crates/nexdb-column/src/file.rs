//! Segment files `<id>.seg` (Phase 14 spec, "Data formats"; ADR 0022 amendment 8): a
//! projection persisted by a checkpoint at `written_at`, and its loader.
//!
//! Layout (little-endian, `nexdb_log::codec` primitives): the 13a envelope header (16 bytes,
//! magic `NXSEG\0\0\x01` and the file id), the data blocks, the meta region and a 32-byte
//! footer.
//!
//! ```text
//! data block b (rows_b = block_rows, the last one may be shorter):
//!   row ids    base: u64 | width: u8 | words: ⌈rows_b × width / 64⌉ × u64     // sequence − base
//!   per column c (projection order):
//!     validity  ⌈rows_b / 8⌉ bytes, bit i = row i is not NULL
//!     data      Int64:   base: i64 | width: u8 | words                        // value − base
//!               Text:    width: u8 | words                                    // codes into dict_c
//!               Float64: rows_b × u64 (canonical bits)   Bool: ⌈rows_b / 8⌉ bytes
//!               Json:    rows_b × (u32 len | canonical text)                  // NULL slots: len 0
//!   crc32c: u32 of the block's bytes above
//! meta region:
//!   written_at u64 | projection u32 | table u32 | next_sequence u64 | block_rows u32 | rows u64 | schema_columns u32
//!   column_count u16 | column_count × (ColumnId u32 | DataType u8)
//!   per Text column: dict_len u32 | dict_len × (u32 len | utf-8), strictly ascending
//!   block_count u32 | block_count × (offset u64 | len u32 | rows u32 |
//!                     per column: null_count u32 | has_values u8 | [min Value | max Value])
//! footer (32 bytes at len − 32):
//!   meta_offset u64 | meta_len u64 | meta_crc u32 | reserved u32 (0) | magic "NXSF" | footer_crc u32
//! ```
//!
//! A block is encoded exactly as the in-memory block of the [`Segment`] built from the same
//! rows (`crate::segment::BlockEncoder` is shared; NULL slots hold zero), so a loaded segment
//! equals the segment built from the rows the file was written from. The loader checks the
//! decode rules S1–S12 in order; every failure is `CheckpointCorrupted { file, reason }` with
//! the reason starting with the rule's name (`"S7: ..."`). The rules also require the one
//! canonical encoding of a segment (row-id and packed widths minimal, each block's base its
//! first row id, an `Int64` base the block's minimum, the engine's `block_rows`, every
//! dictionary entry used), so a file is accepted only if it is byte for byte the file the
//! writer produces for its segment and header (review of item 2, H1 and L1). Phase 14
//! invariant P1: a file that passes them is the projection's state at its entry's
//! `replay_from`.

use std::collections::BTreeSet;
use std::sync::Arc;

use nexdb_core::{
    ColumnId, DataType, Error, F64, Json, ProjectionDef, ProjectionId, Result, RowId, TableDef,
    TableId, Timestamp, Value,
};
use nexdb_log::codec::{Reader, Writer, get_value, p0_type_from_tag, p0_type_tag, put_value};
use nexdb_log::files::{
    FileId, FileKind, FileRef, HEADER_LEN, check_header, corrupted, encode_header, file_name,
};
use nexdb_log::manifest::RepKey;
use nexdb_log::state::DurableState;
use nexdb_log::testing::write_placeholder_derived_file;
use nexdb_log::vfs::{Vfs, VfsFile};

use crate::log::{CHUNK_ENTRIES, DeltaWriter};
use crate::segment::{
    BLOCK_ROWS, Block, BlockColumn, BlockData, BlockEncoder, Packed, Segment, ZoneMap,
};
use crate::view::DeltaRoot;

/// Length of the segment file footer.
pub const SEGMENT_FOOTER_LEN: usize = 32;
/// Magic of the segment file footer.
pub const SEGMENT_FOOTER_MAGIC: [u8; 4] = *b"NXSF";
/// The writer's buffer: appends reach the file in pieces of at most this many bytes, and a
/// piece this large or larger (one block, a long dictionary string or `Json` zone value) is
/// appended directly (the spec's "buffer ≤ 1 MiB").
const FLUSH_BYTES: usize = 1 << 20;

/// What a segment file records about its projection (the meta region's header fields): the
/// writer's input, and as [`LoadedSegment::header`] what a loaded file stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFileHeader {
    /// The checkpoint timestamp the rows are the projection's state at (`C`): the writer
    /// writes the rows of `root.merge_cursor(written_at)`. The loader checks only S6
    /// (`written_at ≤ replay_from`): a raised entry keeps a file written earlier.
    pub written_at: Timestamp,
    /// The projection.
    pub projection: ProjectionId,
    /// Its table.
    pub table: TableId,
    /// The projected columns in projection order, with their types (ADR 0020: stable ids).
    pub columns: Vec<(ColumnId, DataType)>,
    /// The table's column slots at `written_at` (ADR 0020); at most the table's slots at load
    /// (S5).
    pub schema_columns: u32,
    /// Rows per block (the last block may be shorter): the engine's `block_rows`, which the
    /// loader requires (S6).
    pub block_rows: u32,
    /// The table's `next_sequence` at `written_at` (the capture's header): every row id is
    /// below it (S10). Recovery checks after replay that it is at most the recovered table's
    /// (Phase 14 spec, S10; item 6 reads it from [`LoadedSegment::header`]).
    pub next_sequence: u64,
}

impl SegmentFileHeader {
    /// The expectation a file written with this header meets (tests; the loader's comes from
    /// the catalog and the engine's configuration, [`SegmentFileExpect::for_projection`]).
    pub fn expect(&self) -> SegmentFileExpect {
        SegmentFileExpect {
            projection: self.projection,
            table: self.table,
            columns: self.columns.clone(),
            schema_columns: self.schema_columns,
            block_rows: self.block_rows,
        }
    }

    fn types(&self) -> Vec<DataType> {
        self.columns.iter().map(|(_, t)| *t).collect()
    }
}

/// What [`load_segment_file`] expects of a file (review of item 2, L3: separate from the
/// stored [`SegmentFileHeader`], as item 4's `IndexFileExpect`): the projection's definition
/// in the catalog now and the engine's block size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFileExpect {
    /// The entry's projection (S4).
    pub projection: ProjectionId,
    /// Its table (S4).
    pub table: TableId,
    /// The projected columns and their types (S5).
    pub columns: Vec<(ColumnId, DataType)>,
    /// The table's column slots now; the file's may not exceed them (S5).
    pub schema_columns: u32,
    /// The engine's `block_rows` (`EngineConfig::block_rows`); the file's must equal it (S6),
    /// so the loaded segment is the one the engine builds from the same rows. A database
    /// reopened with another block size rebuilds its projections.
    pub block_rows: u32,
}

impl SegmentFileExpect {
    /// The expectation for projection `def` over `table` as the catalog defines it now, with
    /// the engine's `block_rows`.
    ///
    /// # Panics
    ///
    /// If a projected column is not a slot of `table` (the catalog validated the definition)
    /// or `block_rows` is not in `1..=u32::MAX` (an engine configuration error).
    pub fn for_projection(def: &ProjectionDef, table: &TableDef, block_rows: usize) -> Self {
        assert!(block_rows >= 1, "blocks hold at least one row");
        Self {
            projection: def.id,
            table: def.table,
            columns: def
                .columns
                .iter()
                .map(|c| (*c, table.columns[c.index()].data_type))
                .collect(),
            schema_columns: u32::try_from(table.columns.len()).expect("column slots fit a u32"),
            block_rows: u32::try_from(block_rows).expect("block_rows fits a u32"),
        }
    }

    /// The header a writer stores for this projection at `written_at`, with the table's
    /// `next_sequence` there.
    pub fn header(&self, written_at: Timestamp, next_sequence: u64) -> SegmentFileHeader {
        SegmentFileHeader {
            written_at,
            projection: self.projection,
            table: self.table,
            columns: self.columns.clone(),
            schema_columns: self.schema_columns,
            block_rows: self.block_rows,
            next_sequence,
        }
    }

    fn types(&self) -> Vec<DataType> {
        self.columns.iter().map(|(_, t)| *t).collect()
    }
}

/// What [`write_segment_file`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentWriteStats {
    /// Rows written.
    pub rows: u64,
    /// Data blocks written.
    pub blocks: u64,
    /// The file's length.
    pub bytes: u64,
    /// Passes over the source: 2 with `Text` columns (dictionaries, then blocks), else 1.
    pub passes: u32,
    /// Dictionary entries over every `Text` column.
    pub dict_values: u64,
    /// The writer's output buffer (its capacity, 1 MiB) or the largest piece it appended at
    /// once, if larger (one block or meta piece of at least 1 MiB; `CheckpointStats::
    /// max_buffered`, code review of item 5b, L6).
    pub max_buffered: usize,
}

/// A loaded segment file: the segment (its `t0` the caller's) and the file's own header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSegment {
    /// The decoded segment.
    pub segment: Segment,
    /// The file's header fields (`written_at`, `next_sequence` and `schema_columns` as stored;
    /// the rest equal the expectation).
    pub header: SegmentFileHeader,
}

/// The footer's fields (the reserved word is 0, the magic and the CRC are implied).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Footer {
    meta_offset: u64,
    meta_len: u64,
    meta_crc: u32,
}

impl Footer {
    fn encode(&self) -> [u8; SEGMENT_FOOTER_LEN] {
        let mut out = [0; SEGMENT_FOOTER_LEN];
        out[0..8].copy_from_slice(&self.meta_offset.to_le_bytes());
        out[8..16].copy_from_slice(&self.meta_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.meta_crc.to_le_bytes());
        // 20..24 reserved, 0.
        out[24..28].copy_from_slice(&SEGMENT_FOOTER_MAGIC);
        let crc = crc32c::crc32c(&out[..28]);
        out[28..32].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// The footer and its `footer_crc`; the error names the failed check.
    fn decode(bytes: &[u8]) -> std::result::Result<(Footer, u32), String> {
        let b: &[u8; SEGMENT_FOOTER_LEN] = bytes
            .try_into()
            .map_err(|_| "footer truncated".to_owned())?;
        if b[24..28] != SEGMENT_FOOTER_MAGIC {
            return Err("footer magic".to_owned());
        }
        let crc = u32::from_le_bytes(b[28..32].try_into().expect("4 bytes"));
        if crc32c::crc32c(&b[..28]) != crc {
            return Err("footer CRC".to_owned());
        }
        if b[20..24] != [0; 4] {
            return Err("footer reserved bytes".to_owned());
        }
        let footer = Footer {
            meta_offset: u64::from_le_bytes(b[0..8].try_into().expect("8 bytes")),
            meta_len: u64::from_le_bytes(b[8..16].try_into().expect("8 bytes")),
            meta_crc: u32::from_le_bytes(b[16..20].try_into().expect("4 bytes")),
        };
        Ok((footer, crc))
    }
}

/// A block's stored zone map of one column.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredZone {
    null_count: u32,
    /// `has_values == 1`: min and max.
    values: Option<(Value, Value)>,
}

/// A block index entry of the meta region.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockEntry {
    offset: u64,
    len: u32,
    rows: u32,
    zones: Vec<StoredZone>,
}

/// A dictionary entry as stored: valid UTF-8 (checked by S8, not by the parse) or the raw
/// bytes.
type DictEntry = std::result::Result<Arc<str>, Box<[u8]>>;

/// The meta region, parsed but not yet checked against the rules.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Meta {
    written_at: u64,
    projection: u32,
    table: u32,
    next_sequence: u64,
    block_rows: u32,
    rows: u64,
    schema_columns: u32,
    /// `(ColumnId, DataType tag)`, raw (S5 compares them).
    columns: Vec<(u32, u8)>,
    /// Per column with the `Text` tag, in column order.
    dicts: Vec<Vec<DictEntry>>,
    blocks: Vec<BlockEntry>,
}

impl Meta {
    /// The encoded meta region (the crafted files of the tests; the writer streams it).
    #[cfg(test)]
    fn encode(&self) -> Vec<u8> {
        let head = MetaHead {
            written_at: self.written_at,
            projection: self.projection,
            table: self.table,
            next_sequence: self.next_sequence,
            block_rows: self.block_rows,
            rows: self.rows,
            schema_columns: self.schema_columns,
        };
        let mut out = Vec::new();
        put_meta(
            &mut out,
            &head,
            &self.columns,
            self.dicts.iter().map(Vec::as_slice),
            &self.blocks,
        )
        .expect("a test meta region fits the format");
        out
    }

    /// Parses the meta region; fails on a structure the bytes cannot hold or trailing bytes
    /// (S4, "meta fully consumed").
    fn parse(bytes: &[u8]) -> std::result::Result<Meta, String> {
        let mut r = Reader::new(bytes);
        let written_at = r.u64()?;
        let projection = r.u32()?;
        let table = r.u32()?;
        let next_sequence = r.u64()?;
        let block_rows = r.u32()?;
        let rows = r.u64()?;
        let schema_columns = r.u32()?;
        let column_count = usize::from(r.u16()?);
        if column_count * 5 > r.remaining() {
            return Err(format!("{column_count} columns exceed the meta region"));
        }
        let columns = (0..column_count)
            .map(|_| Ok((r.u32()?, r.u8()?)))
            .collect::<std::result::Result<Vec<_>, String>>()?;
        let text_tag = p0_type_tag(DataType::Text);
        let mut dicts = Vec::new();
        for _ in columns.iter().filter(|(_, t)| *t == text_tag) {
            let n = r.count(4)?;
            let mut dict: Vec<DictEntry> = Vec::with_capacity(n);
            for _ in 0..n {
                let len = r.count(1)?;
                let raw = r.bytes(len)?;
                dict.push(
                    std::str::from_utf8(raw).map_or_else(|_| Err(raw.into()), |s| Ok(s.into())),
                );
            }
            dicts.push(dict);
        }
        let block_count = r.count(16 + 5 * column_count)?;
        let mut blocks = Vec::with_capacity(block_count);
        for _ in 0..block_count {
            let offset = r.u64()?;
            let len = r.u32()?;
            let rows = r.u32()?;
            let mut zones = Vec::with_capacity(column_count);
            for _ in 0..column_count {
                let null_count = r.u32()?;
                let values = match r.u8()? {
                    0 => None,
                    1 => Some((get_value(&mut r)?, get_value(&mut r)?)),
                    b => return Err(format!("has_values {b}")),
                };
                zones.push(StoredZone { null_count, values });
            }
            blocks.push(BlockEntry {
                offset,
                len,
                rows,
                zones,
            });
        }
        r.finish()?;
        Ok(Meta {
            written_at,
            projection,
            table,
            next_sequence,
            block_rows,
            rows,
            schema_columns,
            columns,
            dicts,
            blocks,
        })
    }
}

/// A `u32` length or count of the format; a larger one cannot be written.
fn len_u32(n: usize, what: &str) -> Result<u32> {
    u32::try_from(n).map_err(|_| Error::Unsupported {
        message: format!("segment file: {what} {n} above u32::MAX"),
    })
}

/// Where the meta region's pieces go: a `Vec` (the tests' crafted files) or the file being
/// written ([`MetaSink`]).
trait Sink {
    fn put(&mut self, bytes: &[u8]) -> Result<()>;
}

impl Sink for Vec<u8> {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.extend_from_slice(bytes);
        Ok(())
    }
}

/// The meta region's fixed fields.
struct MetaHead {
    written_at: u64,
    projection: u32,
    table: u32,
    next_sequence: u64,
    block_rows: u32,
    rows: u64,
    schema_columns: u32,
}

/// The bytes of a dictionary entry.
trait DictBytes {
    fn dict_bytes(&self) -> &[u8];
}

impl DictBytes for Arc<str> {
    fn dict_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl DictBytes for DictEntry {
    fn dict_bytes(&self) -> &[u8] {
        match self {
            Ok(s) => s.as_bytes(),
            Err(b) => b,
        }
    }
}

/// Puts `v` as `nexdb_log::codec::put_value` encodes it; a `Text` or `Json` value's bytes go
/// to the sink straight from the value (no encoded copy).
fn put_value_to(s: &mut dyn Sink, v: &Value) -> Result<()> {
    // The codec's tags of `Text` and `Json` (`put_value`; a unit test compares).
    let (tag, text) = match v {
        Value::Text(t) => (4u8, &**t),
        Value::Json(j) => (5, j.as_str()),
        other => {
            let mut w = Writer::new();
            put_value(&mut w, other);
            return s.put(&w.into_bytes());
        }
    };
    let mut head = [tag, 0, 0, 0, 0];
    head[1..].copy_from_slice(&len_u32(text.len(), "value length")?.to_le_bytes());
    s.put(&head)?;
    s.put(text.as_bytes())
}

/// Streams the meta region into `s` in pieces (review of item 2, M1: no encoded copy of the
/// region): the fixed fields and columns, then each dictionary entry and each block entry
/// separately, strings and zone values straight from their values.
fn put_meta<'a, D: DictBytes + 'a>(
    s: &mut dyn Sink,
    head: &MetaHead,
    columns: &[(u32, u8)],
    dicts: impl Iterator<Item = &'a [D]>,
    blocks: &[BlockEntry],
) -> Result<()> {
    let mut w = Writer::new();
    w.u64(head.written_at);
    w.u32(head.projection);
    w.u32(head.table);
    w.u64(head.next_sequence);
    w.u32(head.block_rows);
    w.u64(head.rows);
    w.u32(head.schema_columns);
    w.u16(
        u16::try_from(columns.len()).map_err(|_| Error::Unsupported {
            message: format!("segment file: {} columns above u16::MAX", columns.len()),
        })?,
    );
    for (id, tag) in columns {
        w.u32(*id);
        w.u8(*tag);
    }
    s.put(&w.into_bytes())?;
    for dict in dicts {
        s.put(&len_u32(dict.len(), "dictionary length")?.to_le_bytes())?;
        for entry in dict {
            let bytes = entry.dict_bytes();
            s.put(&len_u32(bytes.len(), "dictionary entry length")?.to_le_bytes())?;
            s.put(bytes)?;
        }
    }
    s.put(&len_u32(blocks.len(), "block count")?.to_le_bytes())?;
    for b in blocks {
        let mut fixed = [0u8; 16];
        fixed[..8].copy_from_slice(&b.offset.to_le_bytes());
        fixed[8..12].copy_from_slice(&b.len.to_le_bytes());
        fixed[12..].copy_from_slice(&b.rows.to_le_bytes());
        s.put(&fixed)?;
        for z in &b.zones {
            let mut zone = [0u8; 5];
            zone[..4].copy_from_slice(&z.null_count.to_le_bytes());
            zone[4] = u8::from(z.values.is_some());
            s.put(&zone)?;
            if let Some((min, max)) = &z.values {
                put_value_to(s, min)?;
                put_value_to(s, max)?;
            }
        }
    }
    Ok(())
}

/// Appends `bools` as bytes, bit `i` of byte `i / 8` (least significant first) set for each
/// `true`; padding bits are 0.
fn put_bits(out: &mut Vec<u8>, bools: &[bool]) {
    for chunk in bools.chunks(8) {
        let mut byte = 0u8;
        for (i, b) in chunk.iter().enumerate() {
            byte |= u8::from(*b) << i;
        }
        out.push(byte);
    }
}

fn put_packed(out: &mut Vec<u8>, p: &Packed) {
    out.push(u8::try_from(p.width).expect("width ≤ 64"));
    for w in &p.words {
        out.extend_from_slice(&w.to_le_bytes());
    }
}

/// Appends the encoded block `b` and its CRC.
///
/// # Errors
///
/// `Unsupported` if a `Json` value is longer than a `u32` length.
fn encode_block(out: &mut Vec<u8>, b: &Block) -> Result<()> {
    let start = out.len();
    out.extend_from_slice(&b.base.to_le_bytes());
    put_packed(out, &b.rows);
    for col in &b.columns {
        put_bits(out, &col.validity);
        match &col.data {
            BlockData::Int64(base, p) => {
                out.extend_from_slice(&base.to_le_bytes());
                put_packed(out, p);
            }
            BlockData::Text(p) => put_packed(out, p),
            BlockData::Float64(v) => {
                for f in v {
                    out.extend_from_slice(&f.get().to_bits().to_le_bytes());
                }
            }
            BlockData::Bool(v) => put_bits(out, v),
            BlockData::Json(v) => {
                for (j, ok) in v.iter().zip(&col.validity) {
                    let text = if *ok { j.as_str() } else { "" };
                    out.extend_from_slice(&len_u32(text.len(), "JSON value length")?.to_le_bytes());
                    out.extend_from_slice(text.as_bytes());
                }
            }
        }
    }
    let crc = crc32c::crc32c(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(())
}

fn stored_zones(zones: &[ZoneMap]) -> Vec<StoredZone> {
    zones
        .iter()
        .map(|z| StoredZone {
            null_count: u32::try_from(z.null_count).expect("block rows fit a u32"),
            values: z.min.clone().zip(z.max.clone()),
        })
        .collect()
}

/// The file being written: appends buffered up to [`FLUSH_BYTES`].
struct Out {
    file: Box<dyn VfsFile>,
    buf: Vec<u8>,
    /// Bytes appended to the file plus the buffer.
    len: u64,
    /// The largest buffered or directly appended piece (`SegmentWriteStats::max_buffered`).
    peak: usize,
}

impl Out {
    fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.file.append(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    /// Appends `bytes` through the buffer, which never holds more than [`FLUSH_BYTES`]: it is
    /// flushed first if they would not fit, and a piece of at least `FLUSH_BYTES` goes to the
    /// file directly.
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        if self.buf.len() + bytes.len() > FLUSH_BYTES {
            self.flush()?;
        }
        if bytes.len() >= FLUSH_BYTES {
            self.file.append(bytes)?;
            self.peak = self.peak.max(bytes.len());
        } else {
            self.buf.extend_from_slice(bytes);
            self.peak = self.peak.max(self.buf.capacity());
        }
        self.len += bytes.len() as u64;
        Ok(())
    }
}

/// The meta region's sink: the pieces go through [`Out`], with a running CRC and length.
struct MetaSink<'a> {
    out: &'a mut Out,
    crc: u32,
    len: u64,
}

impl Sink for MetaSink<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.crc = crc32c::crc32c_append(self.crc, bytes);
        self.len += bytes.len() as u64;
        self.out.put(bytes)
    }
}

/// Seals the encoder's block (if any), appends its encoding and records its index entry.
fn seal_block(
    encoder: &mut BlockEncoder,
    out: &mut Out,
    scratch: &mut Vec<u8>,
    entries: &mut Vec<BlockEntry>,
) -> Result<()> {
    let Some(block) = encoder.seal() else {
        return Ok(());
    };
    scratch.clear();
    encode_block(scratch, &block)?;
    entries.push(BlockEntry {
        offset: out.len,
        len: len_u32(scratch.len(), "block length")?,
        rows: u32::try_from(block.rows.len).expect("block rows fit a u32"),
        zones: stored_zones(&block.zones),
    });
    out.put(scratch)
}

/// Writes segment file `<id>.seg` of `root`'s rows at `header.written_at` (Phase 14 spec,
/// "Checkpoint decisions", Write; review of item 2, M2): both passes read
/// `root.merge_cursor(header.written_at)`, so they see the same rows. The rows must be below
/// `header.next_sequence` and the root's types those of `header.columns`. Pass 1 (only with
/// `Text` columns) reads the `Text` columns alone and collects each one's sorted dictionary;
/// pass 2 encodes the blocks (as [`Segment::builder`] would, with the final dictionary codes)
/// and appends them, then streams the meta region in pieces and the footer, all through a
/// buffer of at most 1 MiB. The cursor is read in chunks that fill the block being encoded.
/// Memory: the dictionaries (per `Text` column, a `BTreeSet` of its distinct values during
/// pass 1, then their sorted `Vec`; the strings are the root's), the block index with its
/// zone maps, one block of values and its encoding, the buffer and the cursor's sorted tail
/// copy. The file is synced (metadata included: it is new); the caller syncs the directory
/// before a manifest references it, and retires the file on every error (13a: an
/// unreferenced file is an orphan).
///
/// Item 5b calls it with the captured root and `written_at = C`; the fixture writer
/// [`write_fixture_derived_file`] with a root over the model's rows.
///
/// # Errors
///
/// The file system's errors; `CheckpointCorrupted` if the passes disagree (a `Text` value
/// missing from the dictionaries or another row count: the root is immutable, so only a
/// cursor bug can cause it) or the file's length after the sync is not the length written;
/// `Unsupported` if a length of the format (a block, a value, a dictionary) exceeds a `u32`.
///
/// # Panics
///
/// On rows that break the rules above (a header inconsistent with the root, a caller bug),
/// `header.block_rows` 0, or `id` 0.
pub fn write_segment_file(
    vfs: &dyn Vfs,
    id: FileId,
    header: &SegmentFileHeader,
    root: &DeltaRoot,
) -> Result<(FileRef, SegmentWriteStats)> {
    assert!(id.get() >= 1, "id 0 names no file");
    assert!(header.block_rows >= 1, "blocks hold at least one row");
    let block_rows = header.block_rows as usize;
    let at = header.written_at;
    let types = header.types();
    let name = file_name(id, FileKind::Segment);
    let mut stats = SegmentWriteStats {
        passes: 1,
        ..SegmentWriteStats::default()
    };

    // Pass 1: the dictionaries, from the Text columns alone.
    let text_columns: Vec<usize> = (0..types.len())
        .filter(|c| types[*c] == DataType::Text)
        .collect();
    let mut dicts: Vec<Option<Vec<Arc<str>>>> = vec![None; types.len()];
    let mut pass_one_rows = 0u64;
    if !text_columns.is_empty() {
        stats.passes = 2;
        let mut sets: Vec<BTreeSet<Arc<str>>> = vec![BTreeSet::new(); text_columns.len()];
        let mut cursor = root.merge_cursor(at);
        while !cursor.is_done() {
            for (_, values) in cursor.next_chunk_of(block_rows, &text_columns) {
                pass_one_rows += 1;
                for (set, v) in sets.iter_mut().zip(values) {
                    if let Value::Text(s) = v {
                        // A value already present is dropped (its `Arc`), not replaced.
                        set.insert(s);
                    }
                }
            }
        }
        for (set, c) in sets.into_iter().zip(&text_columns) {
            len_u32(set.len(), "dictionary length")?;
            stats.dict_values += set.len() as u64;
            dicts[*c] = Some(set.into_iter().collect());
        }
    }

    // Pass 2: the blocks.
    let mut file = vfs.create(&name)?;
    file.append(&encode_header(FileKind::Segment, id))?;
    let mut out = Out {
        file,
        buf: Vec::with_capacity(FLUSH_BYTES),
        len: HEADER_LEN as u64,
        peak: 0,
    };
    let mut encoder = BlockEncoder::new(&types, block_rows);
    let mut entries: Vec<BlockEntry> = Vec::new();
    let mut scratch = Vec::new();
    let mut last: Option<RowId> = None;
    let mut cursor = root.merge_cursor(at);
    while !cursor.is_done() {
        let want = block_rows - encoder.pending();
        for (row, values) in cursor.next_chunk(want) {
            assert!(
                last.is_none_or(|l| l < row),
                "rows in strictly ascending RowId order: {row:?} after {last:?}"
            );
            assert!(
                row.sequence < header.next_sequence,
                "row {row:?} at or above next_sequence {}",
                header.next_sequence
            );
            assert_eq!(values.len(), types.len(), "one value per column");
            for (t, v) in types.iter().zip(&values) {
                assert!(
                    matches!(v, Value::Null) || t.admits(v),
                    "{v:?} does not fit a {t:?} column"
                );
            }
            last = Some(row);
            stats.rows += 1;
            let mut missing = None;
            let full = encoder.push(row.sequence, &values, |c, s| {
                let dict = dicts[c].as_deref().unwrap_or_default();
                match dict.binary_search_by(|d| (**d).cmp(&**s)) {
                    Ok(code) => (
                        u32::try_from(code).expect("dictionary lengths checked after pass 1"),
                        dict[code].clone(),
                    ),
                    Err(_) => {
                        missing = Some(c);
                        (0, s.clone())
                    }
                }
            });
            if let Some(c) = missing {
                return Err(corrupted(
                    &name,
                    format!(
                        "column {c}: a Text value of row {row:?} is missing from the \
                         dictionary pass"
                    ),
                ));
            }
            if full {
                seal_block(&mut encoder, &mut out, &mut scratch, &mut entries)?;
            }
        }
    }
    seal_block(&mut encoder, &mut out, &mut scratch, &mut entries)?;
    drop((encoder, scratch));
    if stats.passes == 2 && pass_one_rows != stats.rows {
        return Err(corrupted(
            &name,
            format!(
                "the dictionary pass read {pass_one_rows} rows, the block pass {}",
                stats.rows
            ),
        ));
    }

    // The meta region, streamed, then the footer.
    stats.blocks = entries.len() as u64;
    let meta_offset = out.len;
    let head = MetaHead {
        written_at: header.written_at.get(),
        projection: header.projection.get(),
        table: header.table.get(),
        next_sequence: header.next_sequence,
        block_rows: header.block_rows,
        rows: stats.rows,
        schema_columns: header.schema_columns,
    };
    let columns: Vec<(u32, u8)> = header
        .columns
        .iter()
        .map(|(c, t)| (u32::from(c.get()), p0_type_tag(*t)))
        .collect();
    let mut sink = MetaSink {
        out: &mut out,
        crc: 0,
        len: 0,
    };
    put_meta(
        &mut sink,
        &head,
        &columns,
        dicts.iter().flatten().map(Vec::as_slice),
        &entries,
    )?;
    let footer = Footer {
        meta_offset,
        meta_len: sink.len,
        meta_crc: sink.crc,
    }
    .encode();
    drop((dicts, entries));
    out.put(&footer)?;
    out.flush()?;
    out.file.sync()?;
    let actual = out.file.len()?;
    if actual != out.len {
        return Err(corrupted(
            &name,
            format!("length {actual} after sync, expected {}", out.len),
        ));
    }
    stats.bytes = out.len;
    stats.max_buffered = out.peak;
    Ok((
        FileRef {
            id,
            len: out.len,
            footer_crc: u32::from_le_bytes(footer[28..32].try_into().expect("4 bytes")),
        },
        stats,
    ))
}

/// Reads `rows` bits as booleans; S11 requires the padding bits to be 0.
fn get_bits(bytes: &[u8], rows: usize) -> std::result::Result<Vec<bool>, ()> {
    if !rows.is_multiple_of(8) && bytes[rows / 8] >> (rows % 8) != 0 {
        return Err(());
    }
    let mut out = Vec::with_capacity(rows);
    for (i, byte) in bytes.iter().enumerate() {
        let n = (rows - 8 * i).min(8);
        out.extend((0..n).map(|k| byte >> k & 1 == 1));
    }
    Ok(out)
}

/// Reads a packed sequence of `rows` values (`width: u8 | words`); S9 for the width and the
/// bytes.
fn get_packed(r: &mut Reader<'_>, rows: usize) -> std::result::Result<Packed, String> {
    let width = r.u8()?;
    if width > 64 {
        return Err(format!("width {width} above 64"));
    }
    let words = (rows * usize::from(width)).div_ceil(64);
    let raw = r.bytes(words * 8)?;
    Ok(Packed {
        width: u32::from(width),
        len: rows,
        words: raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|w| u64::from_le_bytes(*w))
            .collect(),
    })
}

/// Whether the bits of the last word past `len × width` are 0 (S11).
fn padding_clear(p: &Packed) -> bool {
    let used = p.len * p.width as usize % 64;
    used == 0 || p.words.last().is_none_or(|w| w >> used == 0)
}

/// One column of a block as read, before the S11 checks.
enum RawData<'a> {
    Int64(i64, Packed),
    Text(Packed),
    Float64(&'a [u8]),
    Bool(&'a [u8]),
    Json(Vec<&'a [u8]>),
}

/// The decoder of a file's blocks (S9–S12), in file order.
struct Decoder<'a> {
    types: &'a [DataType],
    /// Per column, the sorted dictionary of a `Text` column (S8 checked).
    dicts: &'a [Option<Arc<[Arc<str>]>>],
    next_sequence: u64,
    /// The previous block's last row sequence.
    last: Option<u64>,
    /// Per `Text` column, whether each dictionary entry is some non-NULL slot's code so far
    /// (S11: every entry is used).
    used: Vec<Vec<bool>>,
    /// Unpacking scratch (one block).
    scratch: Vec<u64>,
    null_json: Json,
}

impl Decoder<'_> {
    /// Decodes block `entry` (`bytes` including its CRC) and checks S9–S12. Each packed
    /// sequence is unpacked once, and one pass over it checks its slots (S11) and computes
    /// the zone map that S12 compares (review of item 2, L2).
    #[allow(clippy::too_many_lines)]
    fn block(
        &mut self,
        bytes: &[u8],
        entry: &BlockEntry,
    ) -> std::result::Result<Block, (u8, String)> {
        let s9 = |e: String| (9, e);
        let rows = entry.rows as usize;
        // S9: CRC, then the layout consumed exactly.
        let Some(body_len) = bytes.len().checked_sub(4) else {
            return Err(s9("block shorter than its CRC".to_owned()));
        };
        let (body, crc) = bytes.split_at(body_len);
        if crc32c::crc32c(body) != u32::from_le_bytes(crc.try_into().expect("4 bytes")) {
            return Err(s9("block CRC".to_owned()));
        }
        let mut r = Reader::new(body);
        let base = r.u64().map_err(s9)?;
        let ids = get_packed(&mut r, rows).map_err(|e| s9(format!("row ids: {e}")))?;
        let bit_bytes = rows.div_ceil(8);
        let mut raw = Vec::with_capacity(self.types.len());
        for (c, t) in self.types.iter().enumerate() {
            let col = |e: String| s9(format!("column {c}: {e}"));
            let validity = r.bytes(bit_bytes).map_err(col)?;
            let data = match t {
                DataType::Int64 => {
                    let b = r.i64().map_err(col)?;
                    RawData::Int64(b, get_packed(&mut r, rows).map_err(col)?)
                }
                DataType::Text => RawData::Text(get_packed(&mut r, rows).map_err(col)?),
                DataType::Float64 => RawData::Float64(r.bytes(rows * 8).map_err(col)?),
                DataType::Bool => RawData::Bool(r.bytes(bit_bytes).map_err(col)?),
                DataType::Json => {
                    let mut slots = Vec::with_capacity(rows.min(r.remaining() / 4));
                    for _ in 0..rows {
                        let len = r.count(1).map_err(col)?;
                        slots.push(r.bytes(len).map_err(col)?);
                    }
                    RawData::Json(slots)
                }
                DataType::Decimal { .. } | DataType::Date | DataType::Timestamp => unreachable!(
                    "phase-22/5: Decimal, Date and Timestamp columns are refused by the schema gate"
                ),
            };
            raw.push((validity, data));
        }
        r.finish()
            .map_err(|e| s9(format!("not consumed exactly: {e}")))?;

        // S10: the base is the first row id (the in-memory `position` searches the bases);
        // row ids strictly ascending within and across blocks, below next_sequence.
        ids.unpack_into(&mut self.scratch);
        let offsets = &self.scratch;
        if offsets[0] != 0 {
            return Err((
                10,
                format!(
                    "base {base} is not the first row id (offset {})",
                    offsets[0]
                ),
            ));
        }
        let mut prev = self.last;
        for (j, offset) in offsets.iter().enumerate() {
            let Some(seq) = base.checked_add(*offset) else {
                return Err((10, format!("row id of row {j} overflows")));
            };
            if prev.is_some_and(|p| p >= seq) {
                return Err((10, format!("row id {seq} not above {prev:?}")));
            }
            if seq >= self.next_sequence {
                return Err((
                    10,
                    format!(
                        "row id {seq} at or above next_sequence {}",
                        self.next_sequence
                    ),
                ));
            }
            prev = Some(seq);
        }

        // S11: slot values and the canonical encoding.
        let s11 = |c: usize, e: &str| (11, format!("column {c}: {e}"));
        if !padding_clear(&ids) {
            return Err((11, "row id padding bits".to_owned()));
        }
        if ids.width != Packed::width_of(offsets[rows - 1]) {
            return Err((11, "row id width not minimal".to_owned()));
        }
        let mut columns = Vec::with_capacity(self.types.len());
        let mut zones = Vec::with_capacity(self.types.len());
        for (c, (validity, data)) in raw.into_iter().enumerate() {
            let validity =
                get_bits(validity, rows).map_err(|()| s11(c, "validity padding bits"))?;
            let mut valid = 0usize;
            let (data, values) = match data {
                RawData::Int64(b, p) => {
                    if !padding_clear(&p) {
                        return Err(s11(c, "packed padding bits"));
                    }
                    p.unpack_into(&mut self.scratch);
                    let (mut lo, mut hi) = (u64::MAX, 0u64);
                    for (v, ok) in self.scratch.iter().zip(&validity) {
                        if *ok {
                            lo = lo.min(*v);
                            hi = hi.max(*v);
                            valid += 1;
                        } else if *v != 0 {
                            return Err(s11(c, "NULL slot not zero"));
                        }
                    }
                    // The largest offset decides: one check per block, none per row.
                    let max = i128::from(b) + i128::from(hi);
                    if valid > 0 && max > i128::from(i64::MAX) {
                        return Err(s11(c, "Int64 value above i64::MAX"));
                    }
                    if (valid > 0 && lo != 0) || (valid == 0 && b != 0) {
                        return Err(s11(c, "Int64 base not the block's minimum"));
                    }
                    if p.width != Packed::width_of(hi) {
                        return Err(s11(c, "packed width not minimal"));
                    }
                    // `max ≤ i64::MAX` was checked.
                    #[allow(clippy::cast_possible_truncation)]
                    let values = (valid > 0).then_some((Value::Int64(b), Value::Int64(max as i64)));
                    (BlockData::Int64(b, p), values)
                }
                RawData::Text(p) => {
                    if !padding_clear(&p) {
                        return Err(s11(c, "packed padding bits"));
                    }
                    let dict = self.dicts[c].as_deref().unwrap_or_default();
                    let used = &mut self.used[c];
                    p.unpack_into(&mut self.scratch);
                    let (mut lo, mut hi) = (u64::MAX, 0u64);
                    for (v, ok) in self.scratch.iter().zip(&validity) {
                        if *ok {
                            let Some(u) = usize::try_from(*v).ok().and_then(|i| used.get_mut(i))
                            else {
                                return Err(s11(c, "Text code not below dict_len"));
                            };
                            *u = true;
                            lo = lo.min(*v);
                            hi = hi.max(*v);
                            valid += 1;
                        } else if *v != 0 {
                            return Err(s11(c, "NULL slot not zero"));
                        }
                    }
                    if p.width != Packed::width_of(hi) {
                        return Err(s11(c, "packed width not minimal"));
                    }
                    // Codes are below the dictionary's length, a `usize`.
                    #[allow(clippy::cast_possible_truncation)]
                    let at = |i: u64| Value::Text(dict[i as usize].clone());
                    let values = (valid > 0).then(|| (at(lo), at(hi)));
                    (BlockData::Text(p), values)
                }
                RawData::Float64(bytes) => {
                    let mut v = Vec::with_capacity(rows);
                    let mut lohi: Option<(F64, F64)> = None;
                    for (w, ok) in bytes.as_chunks::<8>().0.iter().zip(&validity) {
                        let bits = u64::from_le_bytes(*w);
                        let f = F64::new(f64::from_bits(bits));
                        if f.get().to_bits() != bits {
                            return Err(s11(c, "non-canonical float"));
                        }
                        if *ok {
                            lohi = Some(lohi.map_or((f, f), |(lo, hi)| (lo.min(f), hi.max(f))));
                            valid += 1;
                        } else if bits != 0 {
                            return Err(s11(c, "NULL slot not zero"));
                        }
                        v.push(f);
                    }
                    let values = lohi.map(|(lo, hi)| (Value::Float64(lo), Value::Float64(hi)));
                    (BlockData::Float64(v), values)
                }
                RawData::Bool(bytes) => {
                    let v = get_bits(bytes, rows).map_err(|()| s11(c, "Bool padding bits"))?;
                    let (mut any_false, mut any_true) = (false, false);
                    for (x, ok) in v.iter().zip(&validity) {
                        if *ok {
                            any_false |= !*x;
                            any_true |= *x;
                            valid += 1;
                        } else if *x {
                            return Err(s11(c, "NULL slot not zero"));
                        }
                    }
                    let values =
                        (valid > 0).then_some((Value::Bool(!any_false), Value::Bool(any_true)));
                    (BlockData::Bool(v), values)
                }
                RawData::Json(slots) => {
                    let mut v = Vec::with_capacity(rows);
                    let mut lohi: Option<(usize, usize)> = None;
                    for (j, (slot, ok)) in slots.into_iter().zip(&validity).enumerate() {
                        if !*ok {
                            if !slot.is_empty() {
                                return Err(s11(c, "NULL slot with a JSON length"));
                            }
                            v.push(self.null_json.clone());
                            continue;
                        }
                        let text =
                            std::str::from_utf8(slot).map_err(|_| s11(c, "JSON not UTF-8"))?;
                        let json = Json::parse(text).map_err(|_| s11(c, "invalid JSON"))?;
                        if json.as_str() != text {
                            return Err(s11(c, "non-canonical JSON"));
                        }
                        lohi = Some(lohi.map_or((j, j), |(lo, hi): (usize, usize)| {
                            (
                                if json < v[lo] { j } else { lo },
                                if json > v[hi] { j } else { hi },
                            )
                        }));
                        valid += 1;
                        v.push(json);
                    }
                    let values = lohi
                        .map(|(lo, hi)| (Value::Json(v[lo].clone()), Value::Json(v[hi].clone())));
                    (BlockData::Json(v), values)
                }
            };
            let (min, max) = values.unzip();
            zones.push(ZoneMap {
                min,
                max,
                null_count: rows - valid,
            });
            columns.push(BlockColumn { validity, data });
        }

        // S12: the stored zone maps equal the ones recomputed from the decoded block.
        for (c, zone) in zones.iter().enumerate() {
            let stored = &entry.zones[c];
            if stored.values.is_none() != (stored.null_count as usize == rows) {
                return Err((
                    12,
                    format!("column {c}: has_values with {} NULLs", stored.null_count),
                ));
            }
            let matches = stored.null_count as usize == zone.null_count
                && stored.values.as_ref().map(|(a, b)| (a, b))
                    == zone.min.as_ref().zip(zone.max.as_ref());
            if !matches {
                return Err((12, format!("column {c}: zone map differs from the block")));
            }
        }
        self.last = prev;
        Ok(Block {
            base,
            rows: ids,
            columns,
            zones,
        })
    }
}

/// Loads the segment file `file` references and checks the decode rules S1–S12 in order
/// (Phase 14 spec, "Segment decode rules"; Phase 14 invariant P1): `names` is the directory
/// listing (sorted), `expect` the projection's definition from the catalog and the engine's
/// block size ([`SegmentFileExpect::for_projection`]), `t0` the entry's `replay_from`, which
/// becomes the segment's `t0`. The file is read one block at a time (`read_at`), so the
/// transient memory is the meta region and one block besides the segment being filled.
///
/// # Errors
///
/// `CheckpointCorrupted { file, reason }` with `reason` starting with the failed rule
/// (`"S1: "` … `"S12: "`); the file system's read errors.
pub fn load_segment_file(
    vfs: &dyn Vfs,
    names: &[String],
    file: &FileRef,
    expect: &SegmentFileExpect,
    t0: Timestamp,
) -> Result<LoadedSegment> {
    let name = file_name(file.id, FileKind::Segment);
    let fail =
        |rule: u8, reason: String| -> Error { corrupted(&name, format!("S{rule}: {reason}")) };

    // S1: 13a's FileRef checks.
    if names.binary_search(&name).is_err() {
        return Err(fail(1, "file missing".to_owned()));
    }
    let f = vfs.open_read(&name)?;
    let len = f.len()?;
    if len != file.len {
        return Err(fail(1, format!("length {len}, manifest says {}", file.len)));
    }
    if len < (HEADER_LEN + SEGMENT_FOOTER_LEN) as u64 {
        return Err(fail(1, "shorter than header and footer".to_owned()));
    }
    let footer_at = len - SEGMENT_FOOTER_LEN as u64;
    let (footer, footer_crc) =
        Footer::decode(&f.read_at(footer_at, SEGMENT_FOOTER_LEN)?).map_err(|e| fail(1, e))?;
    if footer_crc != file.footer_crc {
        return Err(fail(1, "footer CRC does not match the manifest".to_owned()));
    }

    // S2: header magic and id.
    let header = f.read_at(0, HEADER_LEN)?;
    check_header(&header, FileKind::Segment, file.id).map_err(|e| fail(2, e))?;

    // S3: the meta region ends at the footer, and its CRC.
    if footer.meta_offset < HEADER_LEN as u64
        || footer.meta_offset.checked_add(footer.meta_len) != Some(footer_at)
    {
        return Err(fail(3, "meta region layout".to_owned()));
    }
    let meta_len =
        usize::try_from(footer.meta_len).map_err(|_| fail(3, "meta region too long".to_owned()))?;
    let meta_bytes = f.read_at(footer.meta_offset, meta_len)?;
    if meta_bytes.len() != meta_len {
        return Err(fail(3, "meta region truncated".to_owned()));
    }
    if crc32c::crc32c(&meta_bytes) != footer.meta_crc {
        return Err(fail(3, "meta CRC".to_owned()));
    }

    // S4: meta fully consumed; the representation.
    let meta = Meta::parse(&meta_bytes).map_err(|e| fail(4, format!("meta: {e}")))?;
    drop(meta_bytes);
    if meta.projection != expect.projection.get() || meta.table != expect.table.get() {
        return Err(fail(
            4,
            format!(
                "projection {} of table {}, the entry is projection {} of table {}",
                meta.projection, meta.table, expect.projection, expect.table
            ),
        ));
    }

    // S5: columns and schema_columns against the catalog.
    let columns_match = meta.columns.len() == expect.columns.len()
        && meta
            .columns
            .iter()
            .zip(&expect.columns)
            .all(|((id, tag), (eid, et))| {
                *id == u32::from(eid.get()) && p0_type_from_tag(*tag).as_ref() == Ok(et)
            });
    if !columns_match {
        return Err(fail(
            5,
            format!("columns {:?} differ from the projection", meta.columns),
        ));
    }
    if meta.schema_columns > expect.schema_columns {
        return Err(fail(
            5,
            format!(
                "schema_columns {} above the table's {}",
                meta.schema_columns, expect.schema_columns
            ),
        ));
    }

    // S6: written_at and block_rows (the engine's: one encoding per segment).
    if meta.written_at > t0.get() {
        return Err(fail(
            6,
            format!("written_at {} after replay_from {t0}", meta.written_at),
        ));
    }
    if meta.block_rows == 0 {
        return Err(fail(6, "block_rows 0".to_owned()));
    }
    if meta.block_rows != expect.block_rows {
        return Err(fail(
            6,
            format!(
                "block_rows {}, the engine's is {}",
                meta.block_rows, expect.block_rows
            ),
        ));
    }

    // S7: the block index.
    let mut at = HEADER_LEN as u64;
    let mut rows = 0u64;
    for (b, e) in meta.blocks.iter().enumerate() {
        if e.offset != at {
            return Err(fail(7, format!("block {b} at {}, expected {at}", e.offset)));
        }
        let last = b + 1 == meta.blocks.len();
        if e.rows == 0 || e.rows > meta.block_rows || (!last && e.rows != meta.block_rows) {
            return Err(fail(
                7,
                format!(
                    "block {b} of {} rows, block_rows {}",
                    e.rows, meta.block_rows
                ),
            ));
        }
        at += u64::from(e.len);
        rows += u64::from(e.rows);
    }
    if at != footer.meta_offset {
        return Err(fail(
            7,
            format!(
                "blocks end at {at}, the meta region starts at {}",
                footer.meta_offset
            ),
        ));
    }
    if rows != meta.rows {
        return Err(fail(
            7,
            format!("blocks hold {rows} rows, meta says {}", meta.rows),
        ));
    }

    // S8: dictionaries valid UTF-8, strictly ascending.
    let types = expect.types();
    let mut dicts: Vec<Option<Arc<[Arc<str>]>>> = vec![None; types.len()];
    let text_columns = (0..types.len()).filter(|c| types[*c] == DataType::Text);
    for (c, stored) in text_columns.zip(meta.dicts) {
        let mut dict: Vec<Arc<str>> = Vec::with_capacity(stored.len());
        for (i, s) in stored.into_iter().enumerate() {
            let s = s.map_err(|_| fail(8, format!("column {c}: entry {i} not UTF-8")))?;
            if dict.last().is_some_and(|p| *p >= s) {
                return Err(fail(8, format!("column {c}: entry {i} not ascending")));
            }
            dict.push(s);
        }
        dicts[c] = Some(dict.into());
    }

    // S9–S12, block by block.
    let mut decoder = Decoder {
        types: &types,
        dicts: &dicts,
        next_sequence: meta.next_sequence,
        last: None,
        used: dicts
            .iter()
            .map(|d| vec![false; d.as_ref().map_or(0, |d| d.len())])
            .collect(),
        scratch: Vec::with_capacity(meta.block_rows as usize),
        null_json: Json::parse("null").expect("valid JSON"),
    };
    let mut blocks = Vec::with_capacity(meta.blocks.len());
    for (b, e) in meta.blocks.iter().enumerate() {
        let bytes = f.read_at(e.offset, e.len as usize)?;
        if bytes.len() != e.len as usize {
            return Err(fail(9, format!("block {b} truncated")));
        }
        let block = decoder
            .block(&bytes, e)
            .map_err(|(rule, reason)| fail(rule, format!("block {b}: {reason}")))?;
        blocks.push(block);
    }
    // S11, over the whole file: every dictionary entry is some row's value (the writer's
    // dictionaries hold exactly the values of the rows).
    for (c, used) in decoder.used.iter().enumerate() {
        if let Some(i) = used.iter().position(|u| !*u) {
            return Err(fail(11, format!("column {c}: dictionary entry {i} unused")));
        }
    }
    drop(decoder);
    let len = usize::try_from(meta.rows).map_err(|_| fail(7, "rows exceed memory".to_owned()))?;
    let segment = Segment::from_parts(t0, meta.block_rows as usize, types, len, dicts, blocks);
    Ok(LoadedSegment {
        segment,
        header: SegmentFileHeader {
            written_at: Timestamp::new(meta.written_at),
            projection: expect.projection,
            table: expect.table,
            columns: expect.columns.clone(),
            schema_columns: meta.schema_columns,
            block_rows: meta.block_rows,
            next_sequence: meta.next_sequence,
        },
    })
}

/// The derived file writer of `nexdb_log::testing::FixtureBuilder::derived_files` (Phase
/// 14 test plan, recovery matrix): a real segment file for a projection, the projection of
/// `state`'s table rows at `state.visible_ts` (the entry's `written_at`), with the table's
/// `next_sequence` there and [`BLOCK_ROWS`] (a loader expects [`BLOCK_ROWS`] then); the
/// placeholder for an index (item 4 adds the index file). Synced; the builder syncs the
/// directory.
///
/// # Errors
///
/// I/O errors.
///
/// # Panics
///
/// If `state` lacks the representation or its table (the builder checked both).
#[doc(hidden)]
pub fn write_fixture_derived_file(
    vfs: &dyn Vfs,
    id: FileId,
    key: RepKey,
    state: &DurableState,
) -> Result<FileRef> {
    let RepKey::Projection(p) = key else {
        return write_placeholder_derived_file(vfs, id, key, state);
    };
    let (def, _) = &state.projections[&p];
    let table = &state.tables[&def.table];
    let header = SegmentFileExpect::for_projection(def, &table.def, BLOCK_ROWS)
        .header(state.visible_ts, table.next_sequence);
    let rows = table
        .rows
        .iter()
        .map(|(id, (_, row))| {
            let values = def
                .columns
                .iter()
                .map(|c| row.slot(&table.def, *c).clone())
                .collect();
            (*id, values)
        })
        .collect();
    let segment = Segment::build(state.visible_ts, &header.types(), BLOCK_ROWS, rows);
    let root = DeltaWriter::new(Arc::new(segment), 1, CHUNK_ENTRIES, CHUNK_ENTRIES).root();
    write_segment_file(vfs, id, &header, &root).map(|(r, _)| r)
}

#[cfg(test)]
mod tests;
