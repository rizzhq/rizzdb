//! Index files `<id>.idx` (Phase 14 spec, "Data formats", "Index file"; ADR 0022 amendment 2):
//! the published [`IndexRoot`] of an attached index at a checkpoint timestamp — bitmaps in value
//! order, D as row sequences, `lower` and `rows` — in the 13a small-file envelope (magic
//! `NXIDX\0\0\x02` since Phase 24b, footer `count` = number of values over the positions,
//! `body_crc` over header and body). The writer's tables are not in the file:
//! [`LoadedIndexWriter::from_file`] reconstructs them (inversion, `UNKNOWN` latest values for the
//! rows of D).
//!
//! Body version 2 (Phase 24b, ADR 0033; little-endian, `nexdb_log::codec` primitives):
//!
//! ```text
//! written_at u64 | index u32 | table u32 | next_sequence u64 | schema_columns u32
//! lower u64 | rows u64 | position_count u8
//! position_count × {
//!   column u32 | type (put_data_type) | band_count u8 | band_count × value (codec tagged)
//!   value_count u32, then value_count × { value (codec tagged) | bitmap }   // strictly ascending
//!   dirty bitmap
//! }
//! bitmap = chunk_count u32 | chunk_count × (key u64 | len u32 | portable Roaring bytes)
//! ```
//!
//! Decode rules X1–X11 (each failure is `CheckpointCorrupted { file, reason }`, the reason
//! starting with the rule's name). Phase 14 invariant P1: a file that passes them is a valid
//! index state at its entry's `replay_from`. Phase 24b: X2's footer `count` is the sum of the
//! positions' `value_count`s; at a banded position X5 requires `Int64` band numbers in
//! `0..=band_count` and X6 `value_count ≤ min(limit, band_count + 1)`; X11 requires the
//! positions, their columns, types and bands to equal the definition's. This binary writes and
//! reads one position (the root has one until item 6 of Phase 24b).

// The checkpoint write (Phase 14 item 5b) and recovery (item 6) are the production callers.

use nexdb_core::{
    Bands, ColumnId, DataType, Error, IndexDef, IndexId, Result, TableId, Timestamp, Value,
};
use nexdb_log::Vfs;
use nexdb_log::codec::{
    DECIMAL_TYPE_TAG, Reader, Writer, get_data_type, get_value, put_data_type, put_value,
};
use nexdb_log::files::{
    FileId, FileKind, FileRef, SmallFileWriter, VerifiedSmallFile, corrupted, open_small_file,
};
use roaring::RoaringBitmap;

use crate::index::{IndexRoot, IndexShared, IndexStats, LoadedIndexWriter};
use crate::pbitmap::PBitmap;
use nexdb_base::sync::Arc;

/// Body bytes read per slice (as 13a's table reader).
pub const READ_SLICE: usize = 1 << 20;
/// Bytes the writer buffers before an append.
const WRITE_BUFFER: usize = 1 << 20;
/// Length of the fixed fields before the first position.
pub const FIXED_LEN: usize = 8 + 4 + 4 + 8 + 4 + 8 + 8 + 1;

/// The fixed fields of an index file that describe what it is (the capture's header).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexFileHeader {
    /// The checkpoint timestamp the root was taken at.
    pub written_at: Timestamp,
    /// The index.
    pub index: IndexId,
    /// Its table.
    pub table: TableId,
    /// The table's `next_sequence` at `written_at` (rule X8; after replay it must be at most
    /// the recovered table's, which the recovery checks).
    ///
    /// The loader bounds sequences only by this value of the file itself; its memory does not
    /// depend on it: the latest-value table is sparse in pages (`LatestValues`), so a crafted
    /// file naming a sequence near `2^64` costs one page per row present (code review of
    /// item 4, L2).
    pub next_sequence: u64,
    /// Phase 24b: the positions (column, type, bands), in the definition's order.
    pub positions: Vec<PositionHeader>,
    /// The table's column slots at `written_at` (ADR 0020).
    pub schema_columns: u32,
}

/// One position's fields of an index file (Phase 24b, body version 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionHeader {
    /// The indexed column.
    pub column: ColumnId,
    /// Its type.
    pub data_type: DataType,
    /// Its bands (`None`: unbanded).
    pub bands: Option<Bands>,
}

impl IndexFileHeader {
    /// The positions of `def` on `table` (the capture's and the fixtures' header).
    pub fn positions_of(def: &IndexDef, table: &nexdb_core::TableDef) -> Vec<PositionHeader> {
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

/// What the manifest entry and the catalog say the file must be (rules X3, X4, X6).
#[derive(Clone, Debug)]
pub struct IndexFileExpect {
    /// The entry's index definition (catalog at the manifest's `checkpoint_ts`).
    pub def: IndexDef,
    /// Per position, its column's type.
    pub data_types: Vec<DataType>,
    /// The table's column slots.
    pub column_slots: u32,
    /// The entry's `replay_from`.
    pub replay_from: Timestamp,
    /// The index's code limit (`TestHooks::max_index_codes`).
    pub max_codes: u32,
}

/// A decoded index file that passed X1–X8 and X11 (X9 and X10 are checked by the inversion).
pub struct LoadedIndex {
    /// The fixed fields.
    pub header: IndexFileHeader,
    /// The root's coverage lower bound.
    pub lower: Timestamp,
    /// The root's row count.
    pub rows: u64,
    /// Per position (Phase 24b), its values and D.
    pub positions: Vec<LoadedPosition>,
}

/// One position of a decoded index file.
pub struct LoadedPosition {
    /// Values (codes) in ascending order with their bitmaps (each non-empty).
    pub values: Vec<(Value, PBitmap)>,
    /// `D_p`.
    pub dirty: PBitmap,
}

/// Appends `bitmap` in the file's layout.
fn put_bitmap(out: &mut Vec<u8>, bitmap: &PBitmap) {
    let count = u32::try_from(bitmap.chunk_count()).expect("chunk keys are below 2^48");
    out.extend_from_slice(&count.to_le_bytes());
    for (key, chunk) in bitmap.chunks() {
        out.extend_from_slice(&key.to_le_bytes());
        let len = u32::try_from(chunk.serialized_size()).expect("a chunk is at most 8 KiB");
        out.extend_from_slice(&len.to_le_bytes());
        chunk
            .serialize_into(&mut *out)
            .expect("writing to a Vec cannot fail");
    }
}

/// Writes index file `id` from `root` (Phase 14, "Checkpoint decisions", write: values in
/// `PMap` order, each bitmap's chunks serialized, D the same way; no authority read and no
/// writer access) and syncs it; the caller syncs the directory before a manifest names it.
/// Buffers at most about 1 MiB plus one bitmap.
///
/// # Errors
///
/// I/O errors (the caller retires the file).
#[cfg(feature = "testing")]
pub fn write_index_file(
    vfs: &dyn Vfs,
    id: FileId,
    header: &IndexFileHeader,
    root: &IndexRoot,
) -> Result<FileRef> {
    write_index_file_buffered(vfs, id, header, root).map(|(file, _)| file)
}

/// [`write_index_file`], also returning the largest buffer it held (its capacity before each
/// append; `CheckpointStats::max_buffered`, code review of item 5b, L6).
pub fn write_index_file_buffered(
    vfs: &dyn Vfs,
    id: FileId,
    header: &IndexFileHeader,
    root: &IndexRoot,
) -> Result<(FileRef, usize)> {
    debug_assert!(root.lower <= header.written_at, "lower ≤ written_at");
    debug_assert_eq!(
        root.positions.len(),
        header.positions.len(),
        "one header per position"
    );
    let mut file = SmallFileWriter::create(vfs, FileKind::Index, id)?;
    let mut w = Writer::new();
    w.u64(header.written_at.get());
    w.u32(header.index.get());
    w.u32(header.table.get());
    w.u64(header.next_sequence);
    w.u32(header.schema_columns);
    w.u64(root.lower.get());
    w.u64(root.rows);
    // Body version 2 (Phase 24b): the positions, each with its header, values and D.
    w.u8(u8::try_from(header.positions.len()).expect("at most 16 positions"));
    let mut buf = w.into_bytes();
    let mut peak = 0;
    let mut count = 0_u64;
    for (position, part) in header.positions.iter().zip(root.positions.iter()) {
        let mut w = Writer::new();
        w.u32(u32::from(position.column.get()));
        put_data_type(&mut w, position.data_type);
        let bounds = position.bands.as_ref().map_or(&[][..], Bands::bounds);
        w.u8(u8::try_from(bounds.len()).expect("at most 255 bounds"));
        for b in bounds {
            put_value(&mut w, b);
        }
        w.len(part.bitmaps.len());
        buf.extend_from_slice(&w.into_bytes());
        count += part.bitmaps.len() as u64;
        for (value, bitmap) in part.bitmaps.iter() {
            let mut w = Writer::new();
            put_value(&mut w, value);
            buf.extend_from_slice(&w.into_bytes());
            put_bitmap(&mut buf, bitmap);
            if buf.len() >= WRITE_BUFFER {
                peak = peak.max(buf.capacity());
                file.append(&buf)?;
                buf.clear();
            }
        }
        put_bitmap(&mut buf, &part.dirty);
    }
    peak = peak.max(buf.capacity());
    file.append(&buf)?;
    Ok((file.finish(count)?, peak))
}

/// Rule X7: portable Roaring bytes that deserialized hold exactly one container, of key 0
/// (values `< 2^16`). roaring 0.10.12's `deserialize_from` checks neither that container keys
/// ascend nor that they are unique, and `max()` reads only the last container, so a chunk with
/// containers keyed `[1, 0]`, `[0xFFFF, 0]` or `[0, 0]` would pass the other checks and yield
/// sequences beyond its chunk (code review of item 4, M1). The header is checked on the bytes:
/// without run containers (cookie 12346) `size: u32 = 1` and the first key `0`; with them
/// (cookie 12347 in the low half) `cookie >> 16 = size − 1 = 0`, one byte of run flags, then
/// the key `0`.
fn one_container_of_key_zero(bytes: &[u8]) -> bool {
    const NO_RUNS: u32 = 12_346;
    const RUNS: u32 = 12_347;
    let u16_at = |i: usize| {
        bytes
            .get(i..i + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |i: usize| {
        bytes
            .get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    match u32_at(0) {
        Some(NO_RUNS) => u32_at(4) == Some(1) && u16_at(8) == Some(0),
        Some(cookie) if cookie & 0xFFFF == RUNS => cookie >> 16 == 0 && u16_at(5) == Some(0),
        _ => false,
    }
}

/// The body of a verified small file, read in slices of [`READ_SLICE`] with a running CRC.
struct Body {
    file: VerifiedSmallFile,
    buf: Vec<u8>,
    pos: usize,
    /// Body bytes read from the file.
    read: u64,
    crc: u32,
}

impl Body {
    fn fail(&self, reason: impl Into<String>) -> Error {
        corrupted(&self.file.name, reason)
    }

    fn buffered(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn unread(&self) -> u64 {
        self.file.footer.body_len - self.read
    }

    /// Ensures `n` bytes are buffered; reading never goes past the body (X2).
    fn fill(&mut self, n: usize, what: &str) -> Result<()> {
        if self.buffered() >= n {
            return Ok(());
        }
        let need = (n - self.buffered()) as u64;
        if need > self.unread() {
            return Err(self.fail(format!("X2: body ends inside {what}")));
        }
        self.buf.drain(..self.pos);
        self.pos = 0;
        let len = usize::try_from(need.max(READ_SLICE as u64).min(self.unread()))
            .expect("bounded by a slice or a fill request");
        let slice = self.file.read_body_at(self.read, len)?;
        self.crc = crc32c::crc32c_append(self.crc, &slice);
        self.read += len as u64;
        self.buf.extend_from_slice(&slice);
        Ok(())
    }

    fn take(&mut self, n: usize, what: &str) -> Result<&[u8]> {
        self.fill(n, what)?;
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u8(&mut self, what: &str) -> Result<u8> {
        Ok(self.take(1, what)?[0])
    }

    fn u32(&mut self, what: &str) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4, what)?.try_into().expect("4 bytes"),
        ))
    }

    fn u64(&mut self, what: &str) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8, what)?.try_into().expect("8 bytes"),
        ))
    }

    /// A codec tagged value (its encoded length from the tag, then `get_value` on exactly it).
    fn value(&mut self, i: u32) -> Result<Value> {
        let what = format!("value {i}");
        self.fill(1, &what)?;
        let len = match self.buf[self.pos] {
            0 => 1,
            1 => 2,
            2 | 3 | 8 => 9,
            // Phase 24b: a decimal (scale and units) and a date (days), as bounds of a banded
            // position or values of an unbanded one.
            6 => 10,
            7 => 5,
            4 | 5 => {
                self.fill(5, &what)?;
                let n = u32::from_le_bytes(
                    self.buf[self.pos + 1..self.pos + 5]
                        .try_into()
                        .expect("4 bytes"),
                );
                5 + usize::try_from(n).expect("u32 fits in usize")
            }
            tag => return Err(self.fail(format!("X5: value {i}: invalid value tag {tag}"))),
        };
        let bytes = self.take(len, &what)?;
        let mut r = Reader::new(bytes);
        let value = get_value(&mut r).and_then(|v| r.finish().map(|()| v));
        value.map_err(|e| self.fail(format!("X5: value {i}: {e}")))
    }

    /// A band bound of position `p`'s header (X11 compares the bands with the definition's).
    fn bound(&mut self, p: usize, i: u8) -> Result<Value> {
        self.value(u32::from(i)).map_err(|e| match e {
            Error::CheckpointCorrupted { file, reason } => Error::CheckpointCorrupted {
                file,
                reason: format!(
                    "X11: position {p}: band bound {i}: {}",
                    reason.trim_start_matches("X5: ")
                ),
            },
            e => e,
        })
    }

    /// A bitmap (X7, X8): `nonempty` requires at least one chunk.
    fn bitmap(&mut self, what: &str, nonempty: bool, next_sequence: u64) -> Result<PBitmap> {
        let chunks = self.u32(what)?;
        if nonempty && chunks == 0 {
            return Err(self.fail(format!("X7: {what}: no chunk")));
        }
        let mut out = PBitmap::new();
        let mut last: Option<u64> = None;
        for _ in 0..chunks {
            let key = self.u64(what)?;
            if last.is_some_and(|l| key <= l) {
                return Err(self.fail(format!("X7: {what}: chunk keys not strictly ascending")));
            }
            last = Some(key);
            let len = usize::try_from(self.u32(what)?).expect("u32 fits in usize");
            let bytes = self.take(len, what)?;
            let mut slice = bytes;
            let chunk = RoaringBitmap::deserialize_from(&mut slice);
            let consumed = slice.is_empty();
            let one_container = one_container_of_key_zero(bytes);
            let chunk = match chunk {
                Ok(c) if consumed => c,
                Ok(_) => {
                    return Err(self.fail(format!(
                        "X7: {what}: chunk {key}: Roaring bytes not consumed exactly"
                    )));
                }
                Err(e) => {
                    return Err(self.fail(format!("X7: {what}: chunk {key}: {e}")));
                }
            };
            let Some(max) = chunk.max() else {
                return Err(self.fail(format!("X7: {what}: chunk {key} empty")));
            };
            if max >= 1 << 16 {
                return Err(self.fail(format!("X7: {what}: chunk {key} holds {max} ≥ 2^16")));
            }
            // `max()` above is the chunk's maximum only for one container (of key 0).
            if !one_container {
                return Err(self.fail(format!(
                    "X7: {what}: chunk {key}: not one Roaring container of key 0"
                )));
            }
            let top = key
                .checked_mul(1 << 16)
                .map(|base| base | u64::from(max))
                .filter(|seq| *seq < next_sequence);
            if top.is_none() {
                return Err(self.fail(format!(
                    "X8: {what}: chunk {key} holds a row at or above next_sequence {next_sequence}"
                )));
            }
            out.push_chunk(key, chunk);
        }
        Ok(out)
    }

    /// After the last item: the body consumed exactly (X2), its CRC (X1).
    fn finish(&mut self) -> Result<()> {
        if self.buffered() != 0 || self.unread() != 0 {
            let trailing = self.buffered() as u64 + self.unread();
            return Err(self.fail(format!("X2: {trailing} trailing body bytes")));
        }
        if self.crc != self.file.footer.body_crc {
            return Err(self.fail("X1: body CRC"));
        }
        Ok(())
    }
}

/// Reads and checks index file `file` of the entry `expect` describes (rules X1–X8 in order,
/// streaming 1 MiB slices; X9 and X10 are checked by [`LoadedIndexWriter::from_loaded`]).
///
/// # Errors
///
/// `CheckpointCorrupted` naming the file and the rule; I/O errors.
pub fn read_index_file(
    vfs: &dyn Vfs,
    names: &[String],
    file: &FileRef,
    expect: &IndexFileExpect,
) -> Result<LoadedIndex> {
    // X1: the 13a FileRef and small-file checks.
    let verified = open_small_file(vfs, names, FileKind::Index, file).map_err(|e| match e {
        Error::CheckpointCorrupted { file, reason } => Error::CheckpointCorrupted {
            file,
            reason: format!("X1: {reason}"),
        },
        e => e,
    })?;
    let crc = verified.header_crc();
    let mut body = Body {
        file: verified,
        buf: Vec::new(),
        pos: 0,
        read: 0,
        crc,
    };
    if body.file.footer.body_len < FIXED_LEN as u64 {
        return Err(body.fail("X2: body shorter than its fixed fields"));
    }
    let what = "the fixed fields";
    let written_at = Timestamp::new(body.u64(what)?);
    let index = IndexId::new(body.u32(what)?);
    let table = TableId::new(body.u32(what)?);
    let next_sequence = body.u64(what)?;
    let schema_columns = body.u32(what)?;
    let lower = Timestamp::new(body.u64(what)?);
    let rows = body.u64(what)?;
    let position_count = body.u8(what)?;
    // X3: identity against the entry and the catalog.
    let def = &expect.def;
    if index != def.id || table != def.table {
        return Err(body.fail(format!(
            "X3: index {index} of table {table}, entry index {} of table {}",
            def.id, def.table
        )));
    }
    if schema_columns > expect.column_slots {
        return Err(body.fail(format!(
            "X3: schema_columns {schema_columns} above the table's {} column slots",
            expect.column_slots
        )));
    }
    // X4: the points.
    if written_at > expect.replay_from {
        return Err(body.fail(format!(
            "X4: written_at {written_at} above replay_from {}",
            expect.replay_from
        )));
    }
    if lower > written_at {
        return Err(body.fail(format!("X4: lower {lower} above written_at {written_at}")));
    }
    // X11: the positions equal the definition's.
    let positions = def.bitmap_positions();
    if usize::from(position_count) != positions.len() || expect.data_types.len() != positions.len()
    {
        return Err(body.fail(format!(
            "X11: {position_count} positions, index {} has {}",
            def.id,
            positions.len()
        )));
    }
    let mut headers = Vec::with_capacity(positions.len());
    let mut loaded = Vec::with_capacity(positions.len());
    let mut values_seen = 0_u64;
    for (p, position) in positions.iter().enumerate() {
        let what = format!("position {p}");
        let column = body.u32(&what)?;
        // The data type (`put_data_type`): its tag, and precision and scale after a decimal's.
        let mut type_bytes = vec![body.u8(&what)?];
        if type_bytes[0] == DECIMAL_TYPE_TAG {
            type_bytes.push(body.u8(&what)?);
            type_bytes.push(body.u8(&what)?);
        }
        let band_count = body.u8(&what)?;
        let mut bounds = Vec::with_capacity(usize::from(band_count));
        for i in 0..band_count {
            bounds.push(body.bound(p, i)?);
        }
        let bands = if band_count == 0 {
            None
        } else {
            // Type-free rules here; X11 below compares them with the definition (Phase 29a).
            let bands = Bands::from_decoded(bounds)
                .map_err(|e| body.fail(format!("X11: position {p}: band bounds: {e}")))?;
            Some(bands)
        };
        let expected_type = expect.data_types[p];
        let column = u16::try_from(column)
            .ok()
            .map(ColumnId::new)
            .filter(|c| *c == position.column);
        let data_type = get_data_type(&mut Reader::new(&type_bytes))
            .ok()
            .filter(|t| *t == expected_type);
        let (Some(column), Some(data_type)) = (column, data_type) else {
            return Err(body.fail(format!(
                "X11: position {p}: column or type does not match index {} (column {:?} of type {:?})",
                def.id, position.column, expected_type
            )));
        };
        if bands != position.bands {
            return Err(body.fail(format!(
                "X11: position {p}: bands {bands:?}, index {} has {:?}",
                def.id, position.bands
            )));
        }
        let value_count = body.u32(&what)?;
        // X2: the footer's count is the sum over the positions (checked as it grows, and at
        // the end).
        values_seen += u64::from(value_count);
        if values_seen > body.file.footer.count {
            return Err(body.fail(format!(
                "X2: value_count sum {values_seen} at position {p} above footer count {}",
                body.file.footer.count
            )));
        }
        // X6: the code limit, before any value is decoded or interned; a banded position has
        // at most band_count + 1 values.
        let limit = match &bands {
            Some(b) => expect
                .max_codes
                .min(u32::try_from(b.len() + 1).expect("at most 256")),
            None => expect.max_codes,
        };
        if value_count > limit.min(u32::MAX - 1) {
            return Err(body.fail(format!(
                "X6: position {p}: {value_count} values above the code limit {limit}"
            )));
        }
        let mut values: Vec<(Value, PBitmap)> = Vec::new();
        for i in 0..value_count {
            let value = body.value(i)?;
            // X5: ascending, of the column's type or NULL; at a banded position a band number.
            match &bands {
                Some(b) => {
                    let max = i64::try_from(b.len()).expect("at most 255");
                    if !matches!(value, Value::Int64(n) if (0..=max).contains(&n)) {
                        return Err(body.fail(format!(
                            "X5: position {p}: value {i} {value:?} is not a band of 0..={max}"
                        )));
                    }
                }
                None if !matches!(value, Value::Null) && !data_type.admits(&value) => {
                    return Err(body.fail(format!(
                        "X5: position {p}: value {i} {value:?} is not of type {data_type:?}"
                    )));
                }
                None => {}
            }
            if values.last().is_some_and(|(prev, _)| *prev >= value) {
                return Err(body.fail(format!(
                    "X5: position {p}: value {i} not strictly ascending"
                )));
            }
            let bitmap = body.bitmap(
                &format!("position {p}: bitmap of value {i}"),
                true,
                next_sequence,
            )?;
            values.push((value, bitmap));
        }
        let dirty = body.bitmap(&format!("position {p}: D"), false, next_sequence)?;
        headers.push(PositionHeader {
            column,
            data_type,
            bands,
        });
        loaded.push(LoadedPosition { values, dirty });
    }
    if values_seen != body.file.footer.count {
        return Err(body.fail(format!(
            "X2: value_count sum {values_seen}, footer count {}",
            body.file.footer.count
        )));
    }
    body.finish()?;
    Ok(LoadedIndex {
        header: IndexFileHeader {
            written_at,
            index,
            table,
            next_sequence,
            positions: headers,
            schema_columns,
        },
        lower,
        rows,
        positions: loaded,
    })
}

impl LoadedIndexWriter {
    /// `IndexWriter::from_file` of the spec (Phase 14 item 4): reads index file `file` (rules
    /// X1–X8, [`read_index_file`]) and reconstructs the writer from it (inversion, X9, X10;
    /// [`LoadedIndexWriter::from_loaded`]). The writer is private (not attached, nothing
    /// published) and of its own type, so it can only be replayed into
    /// ([`LoadedIndexWriter::apply_replay`]) and settled ([`LoadedIndexWriter::settle`], which
    /// returns the [`IndexWriter`](crate::index::IndexWriter) to attach; code review of item
    /// 4, L1). Returns the file's
    /// fixed fields with it (the caller checks `next_sequence` against the recovered table
    /// after replay, X8).
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file and the rule; I/O errors. Both make the index
    /// rebuild instead (Phase 14 invariant P3).
    pub fn from_file(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        vfs: &dyn Vfs,
        names: &[String],
        file: &FileRef,
        expect: &IndexFileExpect,
    ) -> Result<(Self, IndexFileHeader)> {
        let loaded = read_index_file(vfs, names, file, expect)?;
        let header = loaded.header.clone();
        let name = nexdb_log::files::file_name(file.id, FileKind::Index);
        let writer = Self::from_loaded(shared, stats, expect.max_codes, loaded)
            .map_err(|reason| corrupted(&name, reason))?;
        Ok((writer, header))
    }
}

#[cfg(all(test, not(loom)))]
#[path = "index_file_tests.rs"]
mod tests;

#[cfg(all(test, not(loom)))]
#[path = "index_file_engine_tests.rs"]
mod engine_tests;
