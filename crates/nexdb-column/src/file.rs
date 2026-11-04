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
//! the reason starting with the rule's name (`"S7: ..."`). Phase 14 invariant P1: a file that
//! passes them is the projection's state at its entry's `replay_from`.

use std::collections::BTreeSet;
use std::sync::Arc;

use nexdb_core::{
    ColumnId, DataType, Error, F64, Json, PartitionId, ProjectionDef, ProjectionId, Result, RowId,
    TableDef, TableId, Timestamp, Value,
};
use nexdb_log::codec::{Reader, Writer, get_value, put_value};
use nexdb_log::files::{
    FileId, FileKind, FileRef, HEADER_LEN, check_header, corrupted, encode_header, file_name,
};
use nexdb_log::manifest::RepKey;
use nexdb_log::state::DurableState;
use nexdb_log::testing::write_placeholder_derived_file;
use nexdb_log::vfs::Vfs;

use crate::log::{CHUNK_ENTRIES, DeltaWriter};
use crate::segment::{
    BLOCK_ROWS, Block, BlockColumn, BlockData, BlockEncoder, Packed, Segment, ZoneMap,
};
use crate::view::MergeCursor;

/// Length of the segment file footer.
pub const SEGMENT_FOOTER_LEN: usize = 32;
/// Magic of the segment file footer.
pub const SEGMENT_FOOTER_MAGIC: [u8; 4] = *b"NXSF";
/// The writer appends to the file once this many encoded bytes are buffered (the spec's
/// "buffer ≤ 1 MiB" plus one block).
const FLUSH_BYTES: usize = 1 << 20;

/// What a segment file records about its projection (the meta region's header fields).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFileHeader {
    /// The checkpoint timestamp the rows are the projection's state at (`C`). Not compared by
    /// [`load_segment_file`] beyond S6 (`written_at ≤ replay_from`): a raised entry keeps a
    /// file written earlier.
    pub written_at: Timestamp,
    /// The projection.
    pub projection: ProjectionId,
    /// Its table.
    pub table: TableId,
    /// The projected columns in projection order, with their types (ADR 0020: stable ids).
    pub columns: Vec<(ColumnId, DataType)>,
    /// The table's column slots at `written_at` (ADR 0020); the loader's expectation is the
    /// table's slots now, which the file's may not exceed (S5).
    pub schema_columns: u32,
    /// Rows per block (the last block may be shorter); not compared by the loader.
    pub block_rows: u32,
    /// The table's `next_sequence` at `written_at` (the capture's header): every row id is
    /// below it (S10). Not compared by the loader; recovery checks after replay that it is at
    /// most the recovered table's (Phase 14 spec, S10).
    pub next_sequence: u64,
}

impl SegmentFileHeader {
    /// The header of projection `def` over `table` as the catalog defines it now, with
    /// `block_rows` [`BLOCK_ROWS`] and `written_at`, `next_sequence` 0 (the loader's
    /// expectation; a writer sets both).
    ///
    /// # Panics
    ///
    /// If a projected column is not a slot of `table` (the catalog validated the definition).
    pub fn for_projection(def: &ProjectionDef, table: &TableDef) -> Self {
        Self {
            written_at: Timestamp::ZERO,
            projection: def.id,
            table: def.table,
            columns: def
                .columns
                .iter()
                .map(|c| (*c, table.columns[c.index()].data_type))
                .collect(),
            schema_columns: u32::try_from(table.columns.len()).expect("column slots fit a u32"),
            block_rows: u32::try_from(BLOCK_ROWS).expect("BLOCK_ROWS fits a u32"),
            next_sequence: 0,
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
}

/// A loaded segment file: the segment (its `t0` the caller's) and the file's own header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSegment {
    /// The decoded segment.
    pub segment: Segment,
    /// The file's header fields (`written_at`, `next_sequence` and `block_rows` as stored).
    pub header: SegmentFileHeader,
}

fn type_tag(t: DataType) -> u8 {
    // The catalog codec's tags (`nexdb_log::codec`).
    match t {
        DataType::Int64 => 0,
        DataType::Float64 => 1,
        DataType::Bool => 2,
        DataType::Text => 3,
        DataType::Json => 4,
    }
}

const TEXT_TAG: u8 = 3;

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
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.written_at);
        w.u32(self.projection);
        w.u32(self.table);
        w.u64(self.next_sequence);
        w.u32(self.block_rows);
        w.u64(self.rows);
        w.u32(self.schema_columns);
        w.u16(u16::try_from(self.columns.len()).expect("columns fit a u16"));
        for (id, tag) in &self.columns {
            w.u32(*id);
            w.u8(*tag);
        }
        for dict in &self.dicts {
            w.len(dict.len());
            for s in dict {
                let bytes: &[u8] = match s {
                    Ok(s) => s.as_bytes(),
                    Err(b) => b,
                };
                w.len(bytes.len());
                w.raw(bytes);
            }
        }
        w.len(self.blocks.len());
        for b in &self.blocks {
            w.u64(b.offset);
            w.u32(b.len);
            w.u32(b.rows);
            for z in &b.zones {
                w.u32(z.null_count);
                match &z.values {
                    None => w.u8(0),
                    Some((min, max)) => {
                        w.u8(1);
                        put_value(&mut w, min);
                        put_value(&mut w, max);
                    }
                }
            }
        }
        w.into_bytes()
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
        let mut dicts = Vec::new();
        for _ in columns.iter().filter(|(_, t)| *t == TEXT_TAG) {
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

/// Appends the encoded block `b` of `types` and its CRC.
fn encode_block(out: &mut Vec<u8>, b: &Block) {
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
                    let len = u32::try_from(text.len()).expect("a JSON value fits a u32 length");
                    out.extend_from_slice(&len.to_le_bytes());
                    out.extend_from_slice(text.as_bytes());
                }
            }
        }
    }
    let crc = crc32c::crc32c(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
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
    file: Box<dyn nexdb_log::vfs::VfsFile>,
    buf: Vec<u8>,
    /// Bytes appended to the file plus the buffer.
    len: u64,
}

impl Out {
    fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.file.append(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn maybe_flush(&mut self) -> Result<()> {
        if self.buf.len() >= FLUSH_BYTES {
            self.flush()?;
        }
        Ok(())
    }
}

/// Writes segment file `<id>.seg` of the rows `source()` yields (Phase 14 spec, "Checkpoint
/// decisions", Write): `source` is called once per pass and must yield the same rows each
/// time, in strictly ascending `RowId` order (partition 0), below `header.next_sequence`, one
/// value per column of `header.columns` of its type or NULL. Pass 1 (only with `Text`
/// columns) collects each `Text` column's sorted dictionary; pass 2 encodes the blocks (as
/// [`Segment::builder`] would, with the final dictionary codes) and appends them, buffered up
/// to 1 MiB; then the meta region and the footer. The cursor is read in chunks that fill the
/// block being encoded, so memory is the dictionaries, the block index with its zone maps, one
/// block of values and the buffer. The file is synced (metadata included: it is new); the
/// caller syncs the directory before a manifest references it, and retires the file if this
/// fails (13a: an unreferenced file is an orphan).
///
/// # Errors
///
/// The file system's errors, or `CheckpointCorrupted` if the file's length after the sync is
/// not the length written.
///
/// # Panics
///
/// On a source that breaks the rules above (a caller bug), `header.block_rows` 0, or `id` 0.
pub fn write_segment_file(
    vfs: &dyn Vfs,
    id: FileId,
    header: &SegmentFileHeader,
    source: &dyn Fn() -> MergeCursor,
) -> Result<(FileRef, SegmentWriteStats)> {
    assert!(id.get() >= 1, "id 0 names no file");
    assert!(header.block_rows >= 1, "blocks hold at least one row");
    let block_rows = header.block_rows as usize;
    let types = header.types();
    let name = file_name(id, FileKind::Segment);
    let mut stats = SegmentWriteStats {
        passes: 1,
        ..SegmentWriteStats::default()
    };

    // Pass 1: the dictionaries.
    let text_columns: Vec<usize> = (0..types.len())
        .filter(|c| types[*c] == DataType::Text)
        .collect();
    let mut dicts: Vec<Option<Vec<Arc<str>>>> = vec![None; types.len()];
    if !text_columns.is_empty() {
        stats.passes = 2;
        let mut sets: Vec<BTreeSet<Arc<str>>> = vec![BTreeSet::new(); text_columns.len()];
        let mut cursor = source();
        while !cursor.is_done() {
            for (_, values) in cursor.next_chunk(block_rows) {
                for (set, c) in sets.iter_mut().zip(&text_columns) {
                    if let Some(Value::Text(s)) = values.get(*c)
                        && !set.contains(&**s)
                    {
                        set.insert(s.clone());
                    }
                }
            }
        }
        for (set, c) in sets.into_iter().zip(&text_columns) {
            stats.dict_values += set.len() as u64;
            dicts[*c] = Some(set.into_iter().collect());
        }
    }

    // Pass 2: the blocks.
    let mut file = vfs.create(&name)?;
    file.append(&encode_header(FileKind::Segment, id))?;
    let mut out = Out {
        file,
        buf: Vec::new(),
        len: HEADER_LEN as u64,
    };
    let mut encoder = BlockEncoder::new(&types, block_rows);
    let mut entries: Vec<BlockEntry> = Vec::new();
    let mut last: Option<RowId> = None;
    let mut seal = |encoder: &mut BlockEncoder, out: &mut Out| -> Result<()> {
        let Some(block) = encoder.seal() else {
            return Ok(());
        };
        let before = out.buf.len();
        encode_block(&mut out.buf, &block);
        let len = out.buf.len() - before;
        entries.push(BlockEntry {
            offset: out.len,
            len: u32::try_from(len).expect("a block fits a u32 length"),
            rows: u32::try_from(block.rows.len).expect("block rows fit a u32"),
            zones: stored_zones(&block.zones),
        });
        out.len += len as u64;
        out.maybe_flush()
    };
    let mut cursor = source();
    while !cursor.is_done() {
        let want = block_rows - encoder.pending();
        for (row, values) in cursor.next_chunk(want) {
            assert_eq!(
                row.partition_id,
                PartitionId::ZERO,
                "segments hold partition 0"
            );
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
                    v.data_type().is_none_or(|vt| vt == *t),
                    "{v:?} does not fit a {t:?} column"
                );
            }
            last = Some(row);
            stats.rows += 1;
            let full = encoder.push(row.sequence, &values, |c, s| {
                let dict = dicts[c].as_ref().expect("a text column has a dictionary");
                let code = dict
                    .binary_search_by(|d| (**d).cmp(&**s))
                    .expect("the source yields the rows of the dictionary pass");
                (
                    u32::try_from(code).expect("dictionary codes fit in u32"),
                    dict[code].clone(),
                )
            });
            if full {
                seal(&mut encoder, &mut out)?;
            }
        }
    }
    seal(&mut encoder, &mut out)?;
    drop(seal);

    stats.blocks = entries.len() as u64;
    let meta = Meta {
        written_at: header.written_at.get(),
        projection: header.projection.get(),
        table: header.table.get(),
        next_sequence: header.next_sequence,
        block_rows: header.block_rows,
        rows: stats.rows,
        schema_columns: header.schema_columns,
        columns: header
            .columns
            .iter()
            .map(|(c, t)| (u32::from(c.get()), type_tag(*t)))
            .collect(),
        dicts: dicts
            .into_iter()
            .flatten()
            .map(|d| d.into_iter().map(Ok).collect())
            .collect(),
        blocks: entries,
    }
    .encode();
    let footer = Footer {
        meta_offset: out.len,
        meta_len: meta.len() as u64,
        meta_crc: crc32c::crc32c(&meta),
    }
    .encode();
    out.buf.extend_from_slice(&meta);
    out.buf.extend_from_slice(&footer);
    out.len += (meta.len() + SEGMENT_FOOTER_LEN) as u64;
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
    Ok((0..rows)
        .map(|i| bytes[i / 8] >> (i % 8) & 1 == 1)
        .collect())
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

/// Decodes block `b` (`bytes` including its CRC) and checks S9–S12. `last` is the previous
/// block's last row sequence.
#[allow(clippy::too_many_arguments)]
fn decode_block(
    bytes: &[u8],
    entry: &BlockEntry,
    types: &[DataType],
    dicts: &[Option<Arc<[Arc<str>]>>],
    next_sequence: u64,
    last: Option<u64>,
    null_json: &Json,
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
    let mut raw = Vec::with_capacity(types.len());
    for (c, t) in types.iter().enumerate() {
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
        };
        raw.push((validity, data));
    }
    r.finish()
        .map_err(|e| s9(format!("not consumed exactly: {e}")))?;

    // S10: row ids strictly ascending within and across blocks, below next_sequence.
    let mut prev = last;
    for j in 0..rows {
        let Some(seq) = base.checked_add(ids.get(j)) else {
            return Err((10, format!("row id of row {j} overflows")));
        };
        if prev.is_some_and(|p| p >= seq) {
            return Err((10, format!("row id {seq} not above {prev:?}")));
        }
        if seq >= next_sequence {
            return Err((
                10,
                format!("row id {seq} at or above next_sequence {next_sequence}"),
            ));
        }
        prev = Some(seq);
    }

    // S11: slot values.
    let s11 = |c: usize, e: &str| (11, format!("column {c}: {e}"));
    if !padding_clear(&ids) {
        return Err((11, "row id padding bits".to_owned()));
    }
    let mut columns = Vec::with_capacity(types.len());
    for (c, (validity, data)) in raw.into_iter().enumerate() {
        let validity = get_bits(validity, rows).map_err(|()| s11(c, "validity padding bits"))?;
        let null_zero =
            |nonzero: &dyn Fn(usize) -> bool| (0..rows).all(|j| validity[j] || !nonzero(j));
        let data = match data {
            RawData::Int64(b, p) => {
                if !padding_clear(&p) {
                    return Err(s11(c, "packed padding bits"));
                }
                let max = i128::from(i64::MAX);
                if (0..rows).any(|j| validity[j] && i128::from(b) + i128::from(p.get(j)) > max) {
                    return Err(s11(c, "Int64 value above i64::MAX"));
                }
                if !null_zero(&|j| p.get(j) != 0) {
                    return Err(s11(c, "NULL slot not zero"));
                }
                BlockData::Int64(b, p)
            }
            RawData::Text(p) => {
                if !padding_clear(&p) {
                    return Err(s11(c, "packed padding bits"));
                }
                let dict_len = dicts[c].as_ref().map_or(0, |d| d.len()) as u64;
                if (0..rows).any(|j| p.get(j) >= dict_len && (validity[j] || p.get(j) != 0)) {
                    return Err(s11(c, "Text code not below dict_len"));
                }
                if !null_zero(&|j| p.get(j) != 0) {
                    return Err(s11(c, "NULL slot not zero"));
                }
                BlockData::Text(p)
            }
            RawData::Float64(bytes) => {
                let mut v = Vec::with_capacity(rows);
                for w in bytes.as_chunks::<8>().0 {
                    let bits = u64::from_le_bytes(*w);
                    let f = F64::new(f64::from_bits(bits));
                    if f.get().to_bits() != bits {
                        return Err(s11(c, "non-canonical float"));
                    }
                    v.push(f);
                }
                if !null_zero(&|j| v[j].get().to_bits() != 0) {
                    return Err(s11(c, "NULL slot not zero"));
                }
                BlockData::Float64(v)
            }
            RawData::Bool(bytes) => {
                let v = get_bits(bytes, rows).map_err(|()| s11(c, "Bool padding bits"))?;
                if !null_zero(&|j| v[j]) {
                    return Err(s11(c, "NULL slot not zero"));
                }
                BlockData::Bool(v)
            }
            RawData::Json(slots) => {
                let mut v = Vec::with_capacity(rows);
                for (j, slot) in slots.into_iter().enumerate() {
                    if !validity[j] {
                        if !slot.is_empty() {
                            return Err(s11(c, "NULL slot with a JSON length"));
                        }
                        v.push(null_json.clone());
                        continue;
                    }
                    let text = std::str::from_utf8(slot).map_err(|_| s11(c, "JSON not UTF-8"))?;
                    let json = Json::parse(text).map_err(|_| s11(c, "invalid JSON"))?;
                    if json.as_str() != text {
                        return Err(s11(c, "non-canonical JSON"));
                    }
                    v.push(json);
                }
                BlockData::Json(v)
            }
        };
        columns.push(BlockColumn { validity, data });
    }

    // S12: zone maps recomputed from the decoded block equal the stored ones.
    let mut zones = Vec::with_capacity(types.len());
    for (c, col) in columns.iter().enumerate() {
        let stored = &entry.zones[c];
        if stored.values.is_none() != (stored.null_count as usize == rows) {
            return Err((
                12,
                format!("column {c}: has_values with {} NULLs", stored.null_count),
            ));
        }
        let zone = recompute_zone(col, dicts[c].as_deref());
        let matches = stored.null_count as usize == zone.null_count
            && stored.values == zone.min.clone().zip(zone.max.clone());
        if !matches {
            return Err((12, format!("column {c}: zone map differs from the block")));
        }
        zones.push(zone);
    }
    Ok(Block {
        base,
        rows: ids,
        columns,
        zones,
    })
}

/// The zone map of one decoded block column (`Text` values are the dictionary's `Arc`s).
fn recompute_zone(col: &BlockColumn, dict: Option<&[Arc<str>]>) -> ZoneMap {
    let rows = col.validity.len();
    let valid = || (0..rows).filter(|j| col.validity[*j]);
    let null_count = rows - valid().count();
    let (min, max) = match &col.data {
        BlockData::Text(p) => {
            let dict = dict.expect("a text column has a dictionary");
            let codes = || valid().map(|j| p.get(j) as usize);
            let at = |i: Option<usize>| i.map(|i| Value::Text(dict[i].clone()));
            (at(codes().min()), at(codes().max()))
        }
        data => {
            let value = |j: usize| match data {
                BlockData::Int64(b, p) => {
                    Value::Int64((i128::from(*b) + i128::from(p.get(j))) as i64)
                }
                BlockData::Float64(v) => Value::Float64(v[j]),
                BlockData::Bool(v) => Value::Bool(v[j]),
                BlockData::Json(v) => Value::Json(v[j].clone()),
                BlockData::Text(_) => unreachable!("handled above"),
            };
            (valid().map(value).min(), valid().map(value).max())
        }
    };
    ZoneMap {
        min,
        max,
        null_count,
    }
}

/// Loads the segment file `file` references and checks the decode rules S1–S12 in order
/// (Phase 14 spec, "Segment decode rules"; Phase 14 invariant P1): `names` is the directory
/// listing (sorted), `expect` the projection's definition from the catalog
/// ([`SegmentFileHeader::for_projection`]; its `written_at`, `block_rows` and `next_sequence`
/// are not compared), `t0` the entry's `replay_from`, which becomes the segment's `t0`. The
/// file is read one block at a time (`read_at`), so the transient memory is the meta region
/// and one block besides the segment being filled.
///
/// # Errors
///
/// `CheckpointCorrupted { file, reason }` with `reason` starting with the failed rule
/// (`"S1: "` … `"S12: "`); the file system's read errors.
pub fn load_segment_file(
    vfs: &dyn Vfs,
    names: &[String],
    file: &FileRef,
    expect: &SegmentFileHeader,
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
            .all(|((id, tag), (eid, et))| *id == u32::from(eid.get()) && *tag == type_tag(*et));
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

    // S6: written_at and block_rows.
    if meta.written_at > t0.get() {
        return Err(fail(
            6,
            format!("written_at {} after replay_from {t0}", meta.written_at),
        ));
    }
    if meta.block_rows == 0 {
        return Err(fail(6, "block_rows 0".to_owned()));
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
    let null_json = Json::parse("null").expect("valid JSON");
    let mut blocks = Vec::with_capacity(meta.blocks.len());
    let mut last: Option<u64> = None;
    for (b, e) in meta.blocks.iter().enumerate() {
        let bytes = f.read_at(e.offset, e.len as usize)?;
        if bytes.len() != e.len as usize {
            return Err(fail(9, format!("block {b} truncated")));
        }
        let block = decode_block(
            &bytes,
            e,
            &types,
            &dicts,
            meta.next_sequence,
            last,
            &null_json,
        )
        .map_err(|(rule, reason)| fail(rule, format!("block {b}: {reason}")))?;
        last = Some(block.base + block.rows.get(block.rows.len - 1));
        blocks.push(block);
    }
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
/// `next_sequence` there and [`BLOCK_ROWS`]; the placeholder for an index (item 4 adds the
/// index file). Synced; the builder syncs the directory.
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
    let mut header = SegmentFileHeader::for_projection(def, &table.def);
    header.written_at = state.visible_ts;
    header.next_sequence = table.next_sequence;
    let rows = table
        .rows
        .iter()
        .map(|(id, (_, row))| {
            let values = def
                .columns
                .iter()
                .map(|c| row.values()[c.index()].clone())
                .collect();
            (*id, values)
        })
        .collect();
    let segment = Segment::build(state.visible_ts, &header.types(), BLOCK_ROWS, rows);
    let root = DeltaWriter::new(Arc::new(segment), 1, CHUNK_ENTRIES, CHUNK_ENTRIES).root();
    let at = state.visible_ts;
    write_segment_file(vfs, id, &header, &|| root.merge_cursor(at)).map(|(r, _)| r)
}

#[cfg(test)]
mod tests;
