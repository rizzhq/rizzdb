//! Deterministic little-endian binary encoding for WAL records and values.
//!
//! Decoding is total: malformed input returns an error, never panics, and never allocates more
//! than the input length allows.

use std::sync::Arc;

use rizzdb_core::{
    BLOB_REF_LEN, BlobKind, BlobReader, BlobRef, CatalogVersion, CheckConstraint, Column,
    ColumnDef, ColumnId, ColumnTypeBound, DataType, Date, Decimal, DecodeError, F32, F64, IndexDef,
    IndexId, IndexKind, Json, MAX_KEY_COLUMNS, MAX_VALUE_BYTES, Physical, Row, RowId, SchemaChange,
    TableConstraints, TableDef, TableId, TableStorage, TextFilter, Timestamp, TimestampMicros,
    TxnId, Value, ValueRange,
};

use crate::record::{
    CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation, TxnAbortRecord,
    TxnChunkRecord, TxnCommitRecord,
};

/// Record payload format version written by this binary (format 3: ADR-0025; format 4:
/// ADR-0029/ADR-0030; format 5: ADR-0033, bitmap `CreateIndex` with positions and bands;
/// format 6: ADR-0035, catalog change tags 1 and 7 for removed column projections are invalid;
/// format 7: ADR-0081, chunked multi-record transactions `KIND_TXN_CHUNK`/`KIND_TXN_COMMIT`/
/// `KIND_TXN_ABORT`). It is the payload format of WAL segment format 8; the WAL reader refuses a
/// frame of any other payload format with `Error::UnsupportedFormat` before decoding it.
pub const FORMAT_VERSION: u8 = 8;
/// Version of the record kinds' field layout, after the kind byte.
pub const KIND_VERSION: u8 = 1;
/// Version 2 of the catalog record kind: a `CreateTable` is followed by its storage kind
/// (`1` reference, `2` LSM). Written only for a table stored as an LSM tree, so a database
/// without LSM tables stays byte-identical to version 1
/// (decided by agent judgment (delegated 2026-11-02)); the other catalog changes keep version 1
/// and decode under either version.
pub const CATALOG_KIND_VERSION_2: u8 = 2;
/// Version 3 of the catalog record kind (ADR-0056): a `CreateTable` is followed by its storage
/// kind and its persisted [`TableConstraints`] (`default_exprs` and `checks`). Written only when
/// `constraints` is non-empty, keeping v1/v2 records byte-identical for tables without SQL defaults
/// or CHECK constraints.
pub const CATALOG_KIND_VERSION_3: u8 = 3;
/// Version 4 of the catalog record kind (ADR-0056 amendment): extends v3 with persisted
/// `FOREIGN KEY` constraints (`TableConstraints::foreign_keys`). Written only when `foreign_keys`
/// is non-empty, keeping v1/v2/v3 records byte-identical otherwise.
pub const CATALOG_KIND_VERSION_4: u8 = 4;
/// Version 5 of the catalog record kind: allows `CreateTable` with an empty `primary_key`
/// (`key_count == 0`). Written only when `primary_key` is empty, keeping v1–v4 records
/// byte-identical for tables with a primary key.
pub const CATALOG_KIND_VERSION_5: u8 = 5;
/// Version 6 of the catalog record kind (ADR-0056 amendment): adds change tag 11
/// (`CreateTableWithIndexes`) to persist a table together with its initially-ready ordered unique
/// indexes in one atomic WAL frame. Written only for `CreateTableWithIndexes`, keeping v1–v5
/// records byte-identical.
pub const CATALOG_KIND_VERSION_6: u8 = 6;
/// Version 7 of the catalog record kind (ADR-0012 amendment): adds change tag 12
/// (`CatalogChange::Batch`) to persist an ordered, non-empty sequence of atomic catalog changes
/// (such as `DROP TABLE` with indexes, `TRUNCATE`, or transactional DDL) in one WAL frame.
/// Written only for `Batch`, keeping v1–v6 records byte-identical.
pub const CATALOG_KIND_VERSION_7: u8 = 7;
/// Version 8 of the catalog record kind (ADR-0056 amendment): extends `TableConstraints` with
/// persisted [`ColumnTypeBound`] entries (`type_bounds`) and adds change tag 13
/// (`SchemaChange::AddColumnBounded`). Written only when a record carries column type bounds,
/// keeping v1–v7 records byte-identical.
pub const CATALOG_KIND_VERSION_8: u8 = 8;
/// Version 9 of the catalog record kind: adds change tags 14 (`CatalogChange::CreateView`) and
/// 15 (`CatalogChange::DropView`) to persist SQL views in the WAL and catalog history. Written
/// only when a record carries view DDL, keeping v1–v8 records byte-identical.
pub const CATALOG_KIND_VERSION_9: u8 = 9;
/// Version 10 of the catalog record kind: adds change tags 16–20 (`CreateSchema`, `DropSchema`,
/// `CreateSequence`, `AlterSequence`, `DropSequence`) to persist SQL schemas and sequences in
/// the WAL and catalog history. Written only when a record carries schema or sequence DDL,
/// keeping v1–v9 records byte-identical.
pub const CATALOG_KIND_VERSION_10: u8 = 10;
/// Version 11 of the catalog record kind: extends `CreateView` with explicit ID-based `deps` and
/// `CreateSequence`/`AlterSequence` with stable `owned_by_id: Option<(TableId, ColumnId)>`
/// (`ADR-0099`). Written only when a record carries v11 metadata, keeping v1–v10 records
/// byte-identical.
pub const CATALOG_KIND_VERSION_11: u8 = 11;
/// Record kind tag of a commit record.
pub const KIND_COMMIT: u8 = 1;
/// Record kind tag of a catalog record.
pub const KIND_CATALOG: u8 = 2;
/// Record kind tag of an atomic mixed catalog + commit WAL frame (ADR-0060).
pub const KIND_CATALOG_AND_COMMIT: u8 = 3;
/// Record kind tag of a chunked transaction mutation chunk (ADR-0081).
pub const KIND_TXN_CHUNK: u8 = 4;
/// Record kind tag of a chunked transaction final commit frame (ADR-0081).
pub const KIND_TXN_COMMIT: u8 = 5;
/// Record kind tag of a chunked transaction abort marker (ADR-0081).
pub const KIND_TXN_ABORT: u8 = 6;
/// Version 1 of [`KIND_CATALOG_AND_COMMIT`].
pub const MIXED_KIND_VERSION_1: u8 = 1;

/// Whether `(kind, kind_version)` is a known WAL record kind and version.
pub const fn is_known_kind_version(kind: u8, kind_version: u8) -> bool {
    (matches!(
        kind,
        KIND_COMMIT | KIND_CATALOG | KIND_TXN_CHUNK | KIND_TXN_COMMIT | KIND_TXN_ABORT
    ) && kind_version == KIND_VERSION)
        || (kind == KIND_CATALOG
            && matches!(
                kind_version,
                CATALOG_KIND_VERSION_2
                    | CATALOG_KIND_VERSION_3
                    | CATALOG_KIND_VERSION_4
                    | CATALOG_KIND_VERSION_5
                    | CATALOG_KIND_VERSION_6
                    | CATALOG_KIND_VERSION_7
                    | CATALOG_KIND_VERSION_8
                    | CATALOG_KIND_VERSION_9
                    | CATALOG_KIND_VERSION_10
                    | CATALOG_KIND_VERSION_11
            ))
        || (kind == KIND_CATALOG_AND_COMMIT && kind_version == MIXED_KIND_VERSION_1)
}

/// Folds one chunk's payload CRC into the running checksum carried by [`TxnCommitRecord::chunks_crc`]
/// (ADR-0081).
#[inline]
pub fn accumulate_chunks_crc(running: u32, chunk_crc: u32) -> u32 {
    crate::crc32c_append(running, &chunk_crc.to_le_bytes())
}

/// A decoding failure, with a short reason.
pub type DecodeResult<T> = Result<T, String>;

/// Appends encoded values to a buffer.
#[derive(Default, Debug)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// An empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty writer with room for `bytes`.
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
        }
    }

    /// The encoded bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Borrow the encoded bytes written so far.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Clears the buffer while keeping its allocated capacity.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Current encoded byte length.
    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    /// Writes a byte.
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    /// Writes a `u16`.
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes a `u32`.
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes a `u64`.
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes an `i16`.
    pub fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes an `i32`.
    pub fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes an `i64`.
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes an `i128`.
    pub fn i128(&mut self, v: i128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    /// Writes a length or count. A length above `u32::MAX` is written as `u32::MAX`; such a
    /// buffer is far above the 16 MiB record limit and is rejected before it is written.
    pub fn len(&mut self, n: usize) {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }
    /// Appends bytes another [`Writer`] encoded.
    pub fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }
    /// Writes a string.
    pub fn str(&mut self, s: &str) {
        self.len(s.len());
        self.buf.extend_from_slice(s.as_bytes());
    }
}

/// Reads encoded values from a byte slice.
#[derive(Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Reads `data` from the start.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bytes not read yet.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// Fails unless every byte was read.
    pub fn finish(&self) -> DecodeResult<()> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(format!("{} trailing bytes", self.remaining()))
        }
    }

    /// Reads `n` raw bytes.
    #[inline]
    pub fn bytes(&mut self, n: usize) -> DecodeResult<&'a [u8]> {
        if n > self.remaining() {
            return Err("unexpected end of input".to_owned());
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    #[inline]
    fn array<const N: usize>(&mut self) -> DecodeResult<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.bytes(N)?);
        Ok(out)
    }

    /// Reads a byte.
    #[inline]
    pub fn u8(&mut self) -> DecodeResult<u8> {
        Ok(self.array::<1>()?[0])
    }
    /// Reads a `u16`.
    pub fn u16(&mut self) -> DecodeResult<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    /// Reads an `i16`.
    #[inline]
    pub fn i16(&mut self) -> DecodeResult<i16> {
        Ok(i16::from_le_bytes(self.array()?))
    }
    /// Reads a `u32`.
    #[inline]
    pub fn u32(&mut self) -> DecodeResult<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    /// Reads an `i32`.
    #[inline]
    pub fn i32(&mut self) -> DecodeResult<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    /// Reads a `u64`.
    #[inline]
    pub fn u64(&mut self) -> DecodeResult<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    /// Reads an `i64`.
    #[inline]
    pub fn i64(&mut self) -> DecodeResult<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    /// Reads an `i128`.
    #[inline]
    pub fn i128(&mut self) -> DecodeResult<i128> {
        Ok(i128::from_le_bytes(self.array()?))
    }
    /// Reads a count of items that each occupy at least `min_size` bytes, rejecting counts the
    /// remaining input cannot hold.
    #[inline]
    pub fn count(&mut self, min_size: usize) -> DecodeResult<usize> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_size.max(1)) > self.remaining() {
            return Err(format!("count {n} exceeds remaining input"));
        }
        Ok(n)
    }
    /// Reads a string.
    pub fn str(&mut self) -> DecodeResult<String> {
        let n = self.count(1)?;
        String::from_utf8(self.bytes(n)?.to_vec()).map_err(|_| "invalid UTF-8".to_owned())
    }
    /// Reads a boolean byte.
    #[inline]
    pub fn bool(&mut self) -> DecodeResult<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(format!("invalid bool {b}")),
        }
    }
}

/// Encodes a value.
pub fn put_value(w: &mut Writer, v: &Value) {
    match v {
        Value::Null => w.u8(0),
        Value::Bool(b) => {
            w.u8(1);
            w.u8(u8::from(*b));
        }
        Value::Int64(n) => {
            w.u8(2);
            w.i64(*n);
        }
        Value::Float64(f) => {
            w.u8(3);
            w.u64(f.get().to_bits());
        }
        Value::Text(s) => {
            w.u8(4);
            w.str(s);
        }
        Value::Json(j) => {
            w.u8(5);
            w.str(j.as_str());
        }
        Value::Decimal(d) => match i64::try_from(d.units()) {
            Ok(units) => {
                w.u8(6);
                w.u8(d.scale());
                w.i64(units);
            }
            Err(_) => {
                w.u8(10);
                w.u8(d.scale());
                w.i128(d.units());
            }
        },
        Value::Date(d) => {
            w.u8(7);
            w.u32(u32::from_le_bytes(d.days().to_le_bytes()));
        }
        Value::Timestamp(t) => {
            w.u8(8);
            w.i64(t.micros());
        }
        Value::Bytes(b) => {
            w.u8(9);
            w.len(b.len());
            w.raw(b);
        }
        Value::Int16(n) => {
            w.u8(14);
            w.i16(*n);
        }
        Value::Int32(n) => {
            w.u8(15);
            w.i32(*n);
        }
        Value::Float32(f) => {
            w.u8(16);
            w.u32(f.get().to_bits());
        }
        Value::Uuid(b) => {
            w.u8(17);
            w.raw(b);
        }
        Value::Timestamptz(t) => {
            w.u8(18);
            w.i64(t.micros());
        }
        Value::Array(a) => {
            let bytes = a.as_bytes();
            w.u8(19);
            w.len(bytes.len());
            w.raw(bytes);
        }
    }
}

/// Reads a date's days (`i32`, little-endian).
fn get_days(r: &mut Reader<'_>) -> DecodeResult<i32> {
    Ok(i32::from_le_bytes(r.u32()?.to_le_bytes()))
}

/// Decodes a value.
pub fn get_value(r: &mut Reader<'_>) -> DecodeResult<Value> {
    Ok(match r.u8()? {
        0 => Value::Null,
        1 => Value::Bool(r.bool()?),
        2 => Value::Int64(r.i64()?),
        3 => {
            let bits = r.u64()?;
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err("non-canonical float".to_owned());
            }
            Value::Float64(f)
        }
        4 => Value::Text(Arc::from(r.str()?)),
        5 => {
            let text = r.str()?;
            let json = Json::parse(&text).map_err(|e| e.to_string())?;
            if json.as_str() != text {
                return Err("non-normalized JSON".to_owned());
            }
            Value::Json(json)
        }
        6 => {
            let scale = r.u8()?;
            Value::decimal(i128::from(r.i64()?), scale).map_err(|e| e.to_string())?
        }
        7 => Value::date_days(get_days(r)?).map_err(|e| e.to_string())?,
        8 => Value::timestamp_micros(r.i64()?).map_err(|e| e.to_string())?,
        9 => {
            let n = r.u32()? as usize;
            Value::bytes(r.bytes(n)?)
        }
        10 => {
            let scale = r.u8()?;
            let units = r.i128()?;
            if i64::try_from(units).is_ok() {
                return Err("non-canonical decimal128".to_owned());
            }
            Value::decimal(units, scale).map_err(|e| e.to_string())?
        }
        14 => Value::Int16(r.i16()?),
        15 => Value::Int32(r.i32()?),
        16 => {
            let bits = r.u32()?;
            let f = F32::new(f32::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err("non-canonical float32".to_owned());
            }
            Value::Float32(f)
        }
        17 => {
            let raw: [u8; 16] = r.bytes(16)?.try_into().expect("16 bytes");
            Value::Uuid(raw)
        }
        18 => Value::timestamptz_micros(r.i64()?).map_err(|e| e.to_string())?,
        19 => {
            let n = r.u32()? as usize;
            let raw = r.bytes(n)?;
            let arr =
                rizzdb_core::ArrayVal::from_bytes(Arc::from(raw)).map_err(|e| e.to_string())?;
            Value::Array(arr)
        }
        t => return Err(format!("invalid value tag {t}")),
    })
}

/// Value tag for an out-of-row [`Value::Text`] [`BlobRef`] (`ADR-0089`).
pub const TAG_BLOB_TEXT: u8 = 11;
/// Value tag for an out-of-row [`Value::Json`] [`BlobRef`] (`ADR-0089`).
pub const TAG_BLOB_JSON: u8 = 12;
/// Value tag for an out-of-row [`Value::Bytes`] [`BlobRef`] (`ADR-0089`).
pub const TAG_BLOB_BYTES: u8 = 13;
/// Value tag for an out-of-row [`Value::Array`] [`BlobRef`] (`ADR-0089`, `ADR-0104`).
pub const TAG_BLOB_ARRAY: u8 = 20;

/// Encodes an out-of-row blob reference (`1 + 24` bytes, `ADR-0089`).
pub fn put_blob_ref(w: &mut Writer, kind: BlobKind, bref: BlobRef) {
    w.u8(kind.codec_tag());
    w.raw(&bref.encode());
}

/// Decodes a 24-byte [`BlobRef`] body (after its tag byte) and checks its structural bounds.
pub fn get_blob_ref(r: &mut Reader<'_>) -> DecodeResult<BlobRef> {
    let raw = r.bytes(BLOB_REF_LEN)?;
    let bref = BlobRef::decode(raw).ok_or_else(|| "invalid blob ref bytes".to_owned())?;
    if bref.file_id == 0 {
        return Err("blob ref file_id 0 is invalid".to_owned());
    }
    if bref.len == 0 || (bref.len as usize) > MAX_VALUE_BYTES {
        return Err(format!("blob ref len {} out of bounds", bref.len));
    }
    Ok(bref)
}

/// Decodes one value, resolving an out-of-row blob tag (`11..=13`, `20`) through `blobs` when present.
pub fn get_value_or_blob(
    r: &mut Reader<'_>,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<Value, DecodeError> {
    if let Some(&tag @ (TAG_BLOB_TEXT..=TAG_BLOB_BYTES | TAG_BLOB_ARRAY)) = r.data.get(r.pos) {
        r.pos += 1;
        let kind = BlobKind::from_codec_tag(tag).expect("checked tag range");
        let bref = get_blob_ref(r)?;
        let reader = blobs.ok_or_else(|| {
            DecodeError::Corrupt(format!(
                "out-of-row blob ref (file {}, offset {}) encountered without a BlobReader",
                bref.file_id, bref.offset
            ))
        })?;
        return reader.read_blob(kind, bref).map_err(DecodeError::from);
    }
    get_value(r).map_err(DecodeError::from)
}

/// Scans an encoded row and appends every referenced out-of-row `.blb` `file_id` into `out`.
pub fn collect_blob_ids_from_row_bytes(r: &mut Reader<'_>, out: &mut Vec<u64>) -> DecodeResult<()> {
    let n = r.count(1)?;
    for _ in 0..n {
        if let Some(&(TAG_BLOB_TEXT..=TAG_BLOB_BYTES | TAG_BLOB_ARRAY)) = r.data.get(r.pos) {
            r.pos += 1;
            let bref = get_blob_ref(r)?;
            out.push(bref.file_id);
        } else {
            pass_value(r)?;
        }
    }
    Ok(())
}

/// Encodes a row.
pub fn put_row(w: &mut Writer, row: &Row) {
    let values = row.values();
    w.len(values.len());
    if !row.has_blobs() {
        for v in values {
            put_value(w, v);
        }
        return;
    }
    for (idx, v) in values.iter().enumerate() {
        if let Some((kind, bref)) = row.blob_at(idx) {
            put_blob_ref(w, kind, bref);
        } else {
            put_value(w, v);
        }
    }
}

/// The length [`put_value`] writes for `v`, without encoding it.
pub fn value_len(v: &Value) -> usize {
    1 + match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int16(_) => 2,
        Value::Int32(_) | Value::Float32(_) => 4,
        Value::Int64(_) | Value::Float64(_) => 8,
        Value::Text(s) => 4 + s.len(),
        Value::Json(j) => 4 + j.as_str().len(),
        Value::Decimal(d) => {
            if i64::try_from(d.units()).is_ok() {
                9
            } else {
                17
            }
        }
        Value::Date(_) => 4,
        Value::Timestamp(_) | Value::Timestamptz(_) => 8,
        Value::Bytes(b) => 4 + b.len(),
        Value::Uuid(_) => 16,
        Value::Array(a) => 4 + a.byte_len(),
    }
}

/// The length [`put_row`] writes for `row`, without encoding it (retained and live
/// bytes are measured in encoded sizes).
pub fn row_len(row: &Row) -> usize {
    let values = row.values();
    if !row.has_blobs() {
        return 4 + values.iter().map(value_len).sum::<usize>();
    }
    4 + values
        .iter()
        .enumerate()
        .map(|(idx, v)| {
            if row.blob_at(idx).is_some() {
                1 + BLOB_REF_LEN
            } else {
                value_len(v)
            }
        })
        .sum::<usize>()
}

/// Decodes a row.
pub fn get_row(r: &mut Reader<'_>) -> DecodeResult<Row> {
    let n = r.count(1)?;
    let mut values = Vec::with_capacity(n);
    let mut blobs: Vec<(u16, BlobKind, BlobRef)> = Vec::new();
    for slot in 0..n {
        if let Some(&tag @ (TAG_BLOB_TEXT..=TAG_BLOB_BYTES | TAG_BLOB_ARRAY)) = r.data.get(r.pos) {
            r.pos += 1;
            let kind = BlobKind::from_codec_tag(tag).expect("checked tag range");
            let bref = get_blob_ref(r)?;
            let slot_u16 = u16::try_from(slot).map_err(|_| "blob slot exceeds u16::MAX")?;
            values.push(Value::Null);
            blobs.push((slot_u16, kind, bref));
        } else {
            values.push(get_value(r)?);
        }
    }
    if blobs.is_empty() {
        Ok(Row::new(values))
    } else {
        Ok(Row::with_blobs(values, blobs))
    }
}

/// Heap bytes of an `Arc<str>` of `len` bytes (counts, then the bytes, padded to 8): what a
/// decoded text or JSON value holds outside its slot.
pub fn arc_str_heap(len: usize) -> usize {
    (16 + len).next_multiple_of(8)
}

/// Walks one encoded value without allocating (for lazy blocks): the tag, the lengths
/// and the fixed-size parts are checked as [`get_value`] checks them (canonical floats
/// included); text is not checked for UTF-8 and JSON is not parsed. Returns the heap bytes
/// the decoded value holds outside its slot (an `Arc<str>` per text and JSON value: exact,
/// since stored JSON is normalized).
///
/// # Errors
///
/// The framing rule that failed.
#[inline]
pub fn skip_value(r: &mut Reader<'_>) -> DecodeResult<usize> {
    Ok(match r.u8()? {
        0 => 0,
        1 => {
            r.bool()?;
            0
        }
        2 => {
            r.i64()?;
            0
        }
        3 => {
            let bits = r.u64()?;
            if F64::new(f64::from_bits(bits)).get().to_bits() != bits {
                return Err("non-canonical float".to_owned());
            }
            0
        }
        4 | 5 | 9 => {
            let n = r.count(1)?;
            r.bytes(n)?;
            arc_str_heap(n)
        }
        6 => {
            let scale = r.u8()?;
            Decimal::new(i128::from(r.i64()?), scale).map_err(|e| e.to_string())?;
            0
        }
        7 => {
            Date::from_days(get_days(r)?).map_err(|e| e.to_string())?;
            0
        }
        8 => {
            TimestampMicros::from_micros(r.i64()?).map_err(|e| e.to_string())?;
            0
        }
        10 => {
            let scale = r.u8()?;
            let units = r.i128()?;
            if i64::try_from(units).is_ok() {
                return Err("non-canonical decimal128".to_owned());
            }
            Decimal::new(units, scale).map_err(|e| e.to_string())?;
            0
        }
        TAG_BLOB_TEXT | TAG_BLOB_JSON | TAG_BLOB_BYTES | TAG_BLOB_ARRAY => {
            let _ = get_blob_ref(r)?;
            32
        }
        14 => {
            r.i16()?;
            0
        }
        15 => {
            r.i32()?;
            0
        }
        16 => {
            let bits = r.u32()?;
            if F32::new(f32::from_bits(bits)).get().to_bits() != bits {
                return Err("non-canonical float32".to_owned());
            }
            0
        }
        17 => {
            r.bytes(16)?;
            0
        }
        18 => {
            TimestampMicros::from_micros(r.i64()?).map_err(|e| e.to_string())?;
            0
        }
        19 => {
            let n = r.u32()? as usize;
            let raw = r.bytes(n)?;
            let _ = rizzdb_core::ArrayVal::from_bytes(Arc::from(raw)).map_err(|e| e.to_string())?;
            arc_str_heap(n)
        }
        t => return Err(format!("invalid value tag {t}")),
    })
}

/// Walks one encoded row without allocating ([`skip_value`] per slot). Returns its slot count
/// and the heap bytes the decoded [`Row`] holds (its `Arc<[Value]>` and every `Arc<str>`).
///
/// # Errors
///
/// The framing rule that failed.
pub fn skip_row(r: &mut Reader<'_>) -> DecodeResult<(usize, usize)> {
    let n = r.count(1)?;
    let mut heap = 16 + n * std::mem::size_of::<Value>();
    let data = r.data;
    for _ in 0..n {
        // The common values in place, by [`skip_value`]'s rules and with its errors; the
        // others, and any value that is cut short or malformed, by `skip_value` itself.
        let p = r.pos;
        let rest = data.len() - p;
        match data.get(p) {
            Some(0) => r.pos = p + 1,
            Some(2) if rest >= 9 => r.pos = p + 9,
            Some(14) if rest >= 3 => r.pos = p + 3,
            Some(15) if rest >= 5 => r.pos = p + 5,
            Some(17) if rest >= 17 => r.pos = p + 17,
            Some(1) if rest >= 2 && data[p + 1] <= 1 => r.pos = p + 2,
            Some(4 | 5 | 9) if rest >= 5 => {
                let len = u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes"));
                let len = len as usize;
                if len > rest - 5 {
                    heap += skip_value(r)?;
                } else {
                    r.pos = p + 5 + len;
                    heap += arc_str_heap(len);
                }
            }
            _ => heap += skip_value(r)?,
        }
    }
    Ok((n, heap))
}

/// Like [`skip_row`], checking the exact same framing rules without computing the unused heap
/// estimate (used when decoding uncached row-tree scan blocks).
///
/// # Errors
///
/// The framing rule that failed.
pub fn skip_row_framing(r: &mut Reader<'_>) -> DecodeResult<usize> {
    let n = r.count(1)?;
    let data = r.data;
    for _ in 0..n {
        let p = r.pos;
        let rest = data.len() - p;
        match data.get(p) {
            Some(0) => r.pos = p + 1,
            Some(2) if rest >= 9 => r.pos = p + 9,
            Some(14) if rest >= 3 => r.pos = p + 3,
            Some(15) if rest >= 5 => r.pos = p + 5,
            Some(17) if rest >= 17 => r.pos = p + 17,
            Some(1) if rest >= 2 && data[p + 1] <= 1 => r.pos = p + 2,
            Some(4 | 5 | 9) if rest >= 5 => {
                let len =
                    u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
                if len > rest - 5 {
                    skip_value(r)?;
                } else {
                    r.pos = p + 5 + len;
                }
            }
            _ => {
                skip_value(r)?;
            }
        }
    }
    Ok(n)
}

/// Checks one encoded row as [`get_row`] checks it, building no [`Row`]: the framing by
/// [`skip_value`], text for UTF-8, JSON by its parse. The encoding is canonical ([`get_row`]
/// refuses any other form of a value), so a row that passes is the bytes [`put_row`] writes
/// for the row decoded from it, and a copy of them needs no decode.
///
/// # Errors
///
/// The rule that failed.
pub fn check_row(r: &mut Reader<'_>) -> DecodeResult<()> {
    let n = r.count(1)?;
    for _ in 0..n {
        match r.data.get(r.pos) {
            Some(4) => {
                r.pos += 1;
                let len = r.count(1)?;
                std::str::from_utf8(r.bytes(len)?).map_err(|_| "invalid UTF-8".to_owned())?;
            }
            Some(5) => {
                get_value(r)?;
            }
            _ => {
                skip_value(r)?;
            }
        }
    }
    Ok(())
}

/// Passes one encoded value of a row that [`skip_row`] has walked: by its tag and length
/// alone (the fixed-size parts were checked then).
#[inline]
fn pass_value(r: &mut Reader<'_>) -> DecodeResult<()> {
    let data = r.data;
    let p = r.pos;
    let rest = data.len() - p;
    match data.get(p) {
        Some(0) => {
            r.pos = p + 1;
            return Ok(());
        }
        Some(1) if rest >= 2 => {
            r.pos = p + 2;
            return Ok(());
        }
        Some(14) if rest >= 3 => {
            r.pos = p + 3;
            return Ok(());
        }
        Some(7 | 15 | 16) if rest >= 5 => {
            r.pos = p + 5;
            return Ok(());
        }
        Some(2 | 3 | 8) if rest >= 9 => {
            r.pos = p + 9;
            return Ok(());
        }
        Some(4 | 5 | 9) if rest >= 5 => {
            let len = u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
            if len <= rest - 5 {
                r.pos = p + 5 + len;
                return Ok(());
            }
        }
        Some(6) if rest >= 10 => {
            r.pos = p + 10;
            return Ok(());
        }
        Some(17) if rest >= 17 => {
            r.pos = p + 17;
            return Ok(());
        }
        Some(18) if rest >= 9 => {
            r.pos = p + 9;
            return Ok(());
        }
        Some(19) if rest >= 5 => {
            let len = u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
            if len <= rest - 5 {
                r.pos = p + 5 + len;
                return Ok(());
            }
        }
        Some(10) if rest >= 18 => {
            r.pos = p + 18;
            return Ok(());
        }
        Some(&(TAG_BLOB_TEXT | TAG_BLOB_JSON | TAG_BLOB_BYTES | TAG_BLOB_ARRAY))
            if rest > BLOB_REF_LEN =>
        {
            r.pos = p + 1 + BLOB_REF_LEN;
            return Ok(());
        }
        _ => {}
    }
    let n = match r.u8()? {
        0 => 0,
        1 => 1,
        14 => 2,
        7 | 15 | 16 => 4,
        2 | 3 | 8 | 18 => 8,
        4 | 5 | 9 | 19 => r.count(1)?,
        6 => 9,
        17 => 16,
        10 => 17,
        TAG_BLOB_TEXT | TAG_BLOB_JSON | TAG_BLOB_BYTES | TAG_BLOB_ARRAY => BLOB_REF_LEN,
        t => return Err(format!("invalid value tag {t}")),
    };
    r.bytes(n)?;
    Ok(())
}

/// Decodes the values of `slots` of one encoded row that [`skip_row`] has walked (a lazy
/// block's entry, for projected decode): `out[i]` is slot `slots[i]`'s value, `None`
/// for a slot the stored row does not have (stored under an older definition). The slots
/// before the last one of `slots` are passed by their lengths and the ones after it are not
/// read, so the cost follows the position of the columns read, not the row's width.
/// Decoded values get [`get_value`]'s full checks.
///
/// # Errors
///
/// The rule that failed.
pub fn get_walked_row_slots(
    r: &mut Reader<'_>,
    slots: &[usize],
) -> DecodeResult<Vec<Option<Value>>> {
    get_walked_row_slots_with_blobs(r, slots, None).map_err(|e| e.to_string())
}

/// Like [`get_walked_row_slots`], resolving out-of-row blob references via `blobs` only for
/// requested slots.
pub fn get_walked_row_slots_with_blobs(
    r: &mut Reader<'_>,
    slots: &[usize],
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<Vec<Option<Value>>, DecodeError> {
    let mut out = Vec::with_capacity(slots.len());
    get_walked_row_slots_into_with_blobs(r, slots, &mut out, blobs)?;
    Ok(out)
}

/// Like [`get_walked_row_slots`], writing into `out` to avoid a per-row vector allocation.
///
/// # Errors
///
/// The rule that failed.
pub fn get_walked_row_slots_into(
    r: &mut Reader<'_>,
    slots: &[usize],
    out: &mut Vec<Option<Value>>,
) -> DecodeResult<()> {
    get_walked_row_slots_into_with_blobs(r, slots, out, None).map_err(|e| e.to_string())
}

/// Like [`get_walked_row_slots_into`], resolving out-of-row blob references via `blobs` only for
/// requested slots.
pub fn get_walked_row_slots_into_with_blobs(
    r: &mut Reader<'_>,
    slots: &[usize],
    out: &mut Vec<Option<Value>>,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<(), DecodeError> {
    let n = r.count(1)?;
    out.clear();
    out.resize(slots.len(), None);
    let Some(last) = slots.iter().max() else {
        return Ok(());
    };
    for slot in 0..n.min(last + 1) {
        if slots.contains(&slot) {
            let v = get_value_or_blob(r, blobs)?;
            for (o, s) in out.iter_mut().zip(slots) {
                if *s == slot {
                    *o = Some(v.clone());
                }
            }
        } else {
            pass_value(r)?;
        }
    }
    Ok(())
}

/// Decodes one value from a walked row directly into `cols[first]` (and any duplicate target
/// columns in `dups`) without constructing a boxed [`Value`] for common types.
#[inline]
fn push_walked_value(
    r: &mut Reader<'_>,
    cols: &mut [Column],
    first: usize,
    dups: &[(usize, usize)],
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<usize, DecodeError> {
    let data = r.data;
    let p = r.pos;
    let rest = data.len() - p;
    let expected_type = cols[first].data_type();
    match data.get(p) {
        Some(0) => {
            r.pos = p + 1;
            cols[first].push_null();
            for &(_, c) in dups {
                cols[c].push_null();
            }
            return Ok(0);
        }
        Some(1) if rest >= 2 && data[p + 1] <= 1 => {
            if expected_type != DataType::Bool {
                return Err(DecodeError::Corrupt(format!(
                    "row slot Bool does not match column type {expected_type:?}"
                )));
            }
            let b = data[p + 1] != 0;
            r.pos = p + 2;
            cols[first].push_bool(b);
            for &(_, c) in dups {
                cols[c].push_bool(b);
            }
            return Ok(0);
        }
        Some(2) if rest >= 9 => {
            if expected_type != DataType::Int64 {
                return Err(DecodeError::Corrupt(format!(
                    "row slot Int64 does not match column type {expected_type:?}"
                )));
            }
            let x = i64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
            r.pos = p + 9;
            cols[first].push_i64(x);
            for &(_, c) in dups {
                cols[c].push_i64(x);
            }
            return Ok(0);
        }
        Some(3) if rest >= 9 => {
            if expected_type != DataType::Float64 {
                return Err(DecodeError::Corrupt(format!(
                    "row slot Float64 does not match column type {expected_type:?}"
                )));
            }
            let bits = u64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(DecodeError::Corrupt("non-canonical float".to_owned()));
            }
            r.pos = p + 9;
            cols[first].push_f64(f);
            for &(_, c) in dups {
                cols[c].push_f64(f);
            }
            return Ok(0);
        }
        Some(4) if rest >= 5 && expected_type == DataType::Text => {
            let len = u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
            if len <= rest - 5 {
                let s = std::str::from_utf8(&data[p + 5..p + 5 + len])
                    .map_err(|_| DecodeError::Corrupt("invalid UTF-8".to_owned()))?;
                r.pos = p + 5 + len;
                cols[first].push_str(s);
                for &(_, c) in dups {
                    cols[c].push_str(s);
                }
                return Ok(0);
            }
        }
        _ => {}
    }
    let is_blob = matches!(
        data.get(p),
        Some(&(TAG_BLOB_TEXT | TAG_BLOB_JSON | TAG_BLOB_BYTES | TAG_BLOB_ARRAY))
    );
    let v = get_value_or_blob(r, blobs)?;
    let extra = if is_blob {
        let len = match &v {
            Value::Text(s) => s.len(),
            Value::Json(j) => j.as_str().len(),
            Value::Bytes(b) => b.len(),
            Value::Array(a) => a.byte_len(),
            _ => 0,
        };
        len.saturating_mul(1 + dups.len())
    } else {
        0
    };
    cols[first].try_push(&v)?;
    for &(_, c) in dups {
        cols[c].try_push(&v)?;
    }
    Ok(extra)
}

/// One predicate evaluated in place by [`eval_walked_row_filters`].
pub enum RowSlotFilter<'a> {
    /// Range predicate on a column of logical type `DataType`.
    Range(&'a ValueRange, DataType),
    /// Text predicate (`LIKE` / `NOT LIKE`).
    Text(&'a TextFilter),
}

impl RowSlotFilter<'_> {
    #[inline]
    fn expected_type(&self) -> DataType {
        match self {
            RowSlotFilter::Range(_, dt) => *dt,
            RowSlotFilter::Text(_) => DataType::Text,
        }
    }

    #[inline]
    fn matches_value(&self, v: &Value) -> bool {
        match self {
            RowSlotFilter::Range(range, _) => range.matches(v),
            RowSlotFilter::Text(tf) => tf.matches(v),
        }
    }

    #[inline]
    fn matches_physical(&self, p: Physical<'_>) -> bool {
        match self {
            RowSlotFilter::Range(range, dt) => range.matches_physical(*dt, p),
            RowSlotFilter::Text(tf) => match p {
                Physical::Text(s) => tf.matches_str(s),
                _ => false,
            },
        }
    }
}

/// Evaluates `filters` (sorted ascending by `stored_slot`) directly against a walked encoded
/// row without allocating `Arc<str>` or boxing common values. Each entry is
/// `(stored_slot, filter, dropped, default_value)`. Returns `Ok(true)` if every filter matches
/// and adds the number of evaluated predicates to `evals`.
///
/// # Errors
///
/// The rule that failed while decoding a filtered slot (e.g. invalid UTF-8 or type mismatch).
pub fn eval_walked_row_filters(
    r: &mut Reader<'_>,
    filters: &[(usize, RowSlotFilter<'_>, bool, &Value)],
    evals: &mut u64,
) -> DecodeResult<bool> {
    eval_walked_row_filters_with_blobs(r, filters, evals, None).map_err(|e| e.to_string())
}

/// Like [`eval_walked_row_filters`], resolving out-of-row blob references via `blobs` only for
/// filtered slots.
pub fn eval_walked_row_filters_with_blobs(
    r: &mut Reader<'_>,
    filters: &[(usize, RowSlotFilter<'_>, bool, &Value)],
    evals: &mut u64,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<bool, DecodeError> {
    let n = r.count(1)?;
    let mut slot = 0usize;
    let mut f = 0usize;
    while f < filters.len() {
        let (want, _, dropped, default_val) = filters[f];
        let mut end = f + 1;
        while end < filters.len() && filters[end].0 == want {
            end += 1;
        }
        if dropped || want >= n {
            let val = if dropped { &Value::Null } else { default_val };
            for item in &filters[f..end] {
                *evals += 1;
                if !item.1.matches_value(val) {
                    return Ok(false);
                }
            }
            f = end;
            continue;
        }
        while slot < want {
            pass_value(r)?;
            slot += 1;
        }
        let data = r.data;
        let p = r.pos;
        let rest = data.len() - p;
        let matched = match data.get(p) {
            Some(0) => {
                r.pos = p + 1;
                *evals += 1;
                false
            }
            Some(1) if rest >= 2 && data[p + 1] <= 1 => {
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if expected != DataType::Bool {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot Bool does not match column type {expected:?}"
                        )));
                    }
                }
                let b = data[p + 1] != 0;
                r.pos = p + 2;
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_physical(Physical::Bool(b)) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
            Some(2) if rest >= 9 => {
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if expected != DataType::Int64 {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot Int64 does not match column type {expected:?}"
                        )));
                    }
                }
                let x = i64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
                r.pos = p + 9;
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_physical(Physical::I64(x)) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
            Some(3) if rest >= 9 => {
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if expected != DataType::Float64 {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot Float64 does not match column type {expected:?}"
                        )));
                    }
                }
                let bits = u64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
                let fl = F64::new(f64::from_bits(bits));
                if fl.get().to_bits() != bits {
                    return Err(DecodeError::Corrupt("non-canonical float".to_owned()));
                }
                r.pos = p + 9;
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_physical(Physical::F64(fl)) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
            Some(4)
                if rest >= 5
                    && filters[f..end]
                        .iter()
                        .all(|item| item.1.expected_type() == DataType::Text) =>
            {
                let len =
                    u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
                if len <= rest - 5 {
                    let s = std::str::from_utf8(&data[p + 5..p + 5 + len])
                        .map_err(|_| DecodeError::Corrupt("invalid UTF-8".to_owned()))?;
                    r.pos = p + 5 + len;
                    let mut ok = true;
                    for item in &filters[f..end] {
                        *evals += 1;
                        if !item.1.matches_physical(Physical::Text(s)) {
                            ok = false;
                            break;
                        }
                    }
                    ok
                } else {
                    let v = get_value_or_blob(r, blobs)?;
                    for item in &filters[f..end] {
                        let expected = item.1.expected_type();
                        if v != Value::Null && !expected.admits(&v) {
                            return Err(DecodeError::Corrupt(format!(
                                "row slot value {v:?} does not match column type {expected:?}"
                            )));
                        }
                    }
                    let mut ok = true;
                    for item in &filters[f..end] {
                        *evals += 1;
                        if !item.1.matches_value(&v) {
                            ok = false;
                            break;
                        }
                    }
                    ok
                }
            }
            _ => {
                let v = get_value_or_blob(r, blobs)?;
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if v != Value::Null && !expected.admits(&v) {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot value {v:?} does not match column type {expected:?}"
                        )));
                    }
                }
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_value(&v) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
        };
        if !matched {
            return Ok(false);
        }
        slot += 1;
        f = end;
    }
    Ok(true)
}

/// [`get_walked_row_slots`] into columns: appends to `cols[c]` the value of stored slot `s`
/// for every `(s, c)` of `wanted` (ascending by `s`), without a list of values per row.
/// The columns of slots the stored row does not have are appended to `missing` and get no
/// value here.
///
/// # Errors
///
/// The rule that failed; the columns may then hold a part of the row.
pub fn append_walked_row_slots(
    r: &mut Reader<'_>,
    wanted: &[(usize, usize)],
    cols: &mut [Column],
    missing: &mut Vec<usize>,
) -> DecodeResult<()> {
    append_walked_row_slots_with_blobs(r, wanted, cols, missing, None)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Like [`append_walked_row_slots`], resolving out-of-row blob references via `blobs` only for
/// requested slots. Returns total payload bytes materialized from out-of-row blobs (`0` when all
/// requested slots are inline).
pub fn append_walked_row_slots_with_blobs(
    r: &mut Reader<'_>,
    wanted: &[(usize, usize)],
    cols: &mut [Column],
    missing: &mut Vec<usize>,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<usize, DecodeError> {
    let n = r.count(1)?;
    let mut slot = 0;
    let mut w = 0;
    let mut blob_bytes = 0usize;
    while w < wanted.len() && wanted[w].0 < n {
        let (want, first) = wanted[w];
        while slot < want {
            pass_value(r)?;
            slot += 1;
        }
        let mut end = w + 1;
        while end < wanted.len() && wanted[end].0 == want {
            end += 1;
        }
        blob_bytes = blob_bytes.saturating_add(push_walked_value(
            r,
            cols,
            first,
            &wanted[w + 1..end],
            blobs,
        )?);
        slot += 1;
        w = end;
    }
    missing.extend(wanted[w..].iter().map(|(_, c)| *c));
    Ok(blob_bytes)
}

/// Encodes a row id: its sequence, 8 bytes (ADR-0025 decision 5).
pub fn put_row_id(w: &mut Writer, id: RowId) {
    w.u64(id.sequence);
}

/// Decodes a row id ([`put_row_id`]).
pub fn get_row_id(r: &mut Reader<'_>) -> DecodeResult<RowId> {
    Ok(RowId::new(r.u64()?))
}

/// The data-type tag of `Decimal`, after which [`put_data_type`] writes precision and scale.
pub const DECIMAL_TYPE_TAG: u8 = 5;

/// Encodes a data type (catalog records and persisted index files): a tag (0 `Int64`,
/// 1 `Float64`, 2 `Bool`, 3 `Text`, 4 `Json`, 5 `Decimal` followed by `precision: u8` and
/// `scale: u8`, 6 `Date`, 7 `Timestamp`, 8 `Bytes`, 9 `Int16`, 10 `Int32`, 11 `Float32`;
/// ADR-0026 decision 7).
pub fn put_data_type(w: &mut Writer, t: DataType) {
    match t {
        DataType::Int64 => w.u8(0),
        DataType::Float64 => w.u8(1),
        DataType::Bool => w.u8(2),
        DataType::Text => w.u8(3),
        DataType::Json => w.u8(4),
        DataType::Decimal { precision, scale } => {
            w.u8(DECIMAL_TYPE_TAG);
            w.u8(precision);
            w.u8(scale);
        }
        DataType::Date => w.u8(6),
        DataType::Timestamp => w.u8(7),
        DataType::Bytes => w.u8(8),
        DataType::Int16 => w.u8(9),
        DataType::Int32 => w.u8(10),
        DataType::Float32 => w.u8(11),
        DataType::Array(elem) => {
            w.u8(12);
            put_data_type(w, elem.to_data_type());
        }
        DataType::Uuid => w.u8(13),
        DataType::Timestamptz => w.u8(14),
    }
}

/// Decodes a data type ([`put_data_type`]).
///
/// # Errors
///
/// An unknown tag, or a decimal outside `1 ≤ precision ≤ 38`, `scale ≤ precision`.
pub fn get_data_type(r: &mut Reader<'_>) -> DecodeResult<DataType> {
    Ok(match r.u8()? {
        0 => DataType::Int64,
        1 => DataType::Float64,
        2 => DataType::Bool,
        3 => DataType::Text,
        4 => DataType::Json,
        DECIMAL_TYPE_TAG => {
            let precision = r.u8()?;
            DataType::decimal(precision, r.u8()?).map_err(|e| e.to_string())?
        }
        6 => DataType::Date,
        7 => DataType::Timestamp,
        8 => DataType::Bytes,
        9 => DataType::Int16,
        10 => DataType::Int32,
        11 => DataType::Float32,
        12 => {
            let elem = get_data_type(r)?;
            DataType::array_of(elem)
                .ok_or_else(|| format!("nested or unsupported array element type {elem:?}"))?
        }
        13 => DataType::Uuid,
        14 => DataType::Timestamptz,
        t => return Err(format!("invalid data type tag {t}")),
    })
}

/// The catalog record's tag of a storage kind.
fn storage_tag(storage: TableStorage) -> u8 {
    match storage {
        TableStorage::Reference => 1,
        TableStorage::Lsm => 2,
        TableStorage::Column => 3,
    }
}

/// Decodes a patch's body (after its tag 2, ADR-0027): `base_ts: u64`, `count: u32 ≥ 1`, then
/// per slot `column: u16` and a value. Total: a zero count, a `base_ts` of 0 or not below the
/// record's `commit_ts`, and unsorted or repeated slots are decode errors.
fn get_patch(r: &mut Reader<'_>, commit_ts: Timestamp) -> DecodeResult<MutationOp> {
    let base_ts = Timestamp::new(r.u64()?);
    if base_ts == Timestamp::ZERO || base_ts >= commit_ts {
        return Err(format!("patch base_ts {base_ts} not in 1..{commit_ts}"));
    }
    let n = r.count(3)?;
    if n == 0 {
        return Err("patch without slots".to_owned());
    }
    let mut slots: Vec<(ColumnId, Value)> = Vec::with_capacity(n);
    for _ in 0..n {
        let c = ColumnId::new(r.u16()?);
        if slots.last().is_some_and(|(last, _)| *last >= c) {
            return Err(format!("patch slots not strictly ascending at {c}"));
        }
        slots.push((c, get_value(r)?));
    }
    Ok(MutationOp::Patch { base_ts, slots })
}

/// Encodes a table definition (without its storage kind, which only a version 2 catalog
/// record carries). Per ADR-0025, the primary key is `key_count: u8` (1–16), then the
/// key column ids (`u16` each).
///
/// # Panics
///
/// Panics for a key of more than 255 columns (a validated definition has at most 16).
pub fn put_table_def(w: &mut Writer, def: &TableDef) {
    w.u32(def.id.get());
    w.str(&def.name);
    w.len(def.columns.len());
    for c in &def.columns {
        w.str(&c.name);
        put_data_type(w, c.data_type);
        w.u8(u8::from(c.nullable));
    }
    w.u8(u8::try_from(def.primary_key.len()).expect("a validated key has at most 16 columns"));
    for c in &def.primary_key {
        w.u16(c.get());
    }
    match def.primary_key_index {
        None => w.u8(0),
        Some(idx) => {
            w.u8(1);
            w.u32(idx.get());
        }
    }
}

/// Decodes a table definition (structure only; validation is the caller's).
pub fn get_table_def(r: &mut Reader<'_>) -> DecodeResult<TableDef> {
    let id = TableId::new(r.u32()?);
    let name = r.str()?;
    let n = r.count(6)?;
    let mut columns = Vec::with_capacity(n);
    for _ in 0..n {
        let name = r.str()?;
        let data_type = get_data_type(r)?;
        columns.push(ColumnDef {
            name,
            data_type,
            nullable: r.bool()?,
        });
    }
    let key_count = usize::from(r.u8()?);
    if key_count > MAX_KEY_COLUMNS {
        return Err(format!("primary key of {key_count} columns (0 to 16)"));
    }
    let primary_key = (0..key_count)
        .map(|_| r.u16().map(ColumnId::new))
        .collect::<DecodeResult<_>>()?;
    let primary_key_index = match r.u8()? {
        0 => None,
        1 => Some(IndexId::new(r.u32()?)),
        tag => return Err(format!("invalid primary_key_index tag {tag}")),
    };
    Ok(TableDef {
        id,
        name,
        columns,
        primary_key,
        primary_key_index,
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    })
}

/// Encodes an index definition.
pub fn put_index_def(w: &mut Writer, def: &IndexDef) {
    w.u32(def.id.get());
    w.str(&def.name);
    w.u32(def.table.get());
    // Payload format 4+: the kind tag, then the kind's columns.
    match &def.kind {
        IndexKind::Bitmap { columns } => {
            // Payload format 5+: `count u8`, then per position `column u16 |
            // band_count u8 (0: unbanded) | band_count × value`.
            w.u8(1);
            w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            for p in columns {
                w.u16(p.column.get());
                let bounds = p.bands.as_ref().map_or(&[][..], rizzdb_core::Bands::bounds);
                w.u8(u8::try_from(bounds.len()).expect("at most 255 bounds"));
                for b in bounds {
                    put_value(w, b);
                }
            }
        }
        IndexKind::Ordered {
            columns,
            desc,
            unique,
        } => {
            let mut desc_mask = 0u16;
            for (i, &d) in desc.iter().enumerate() {
                if d && i < 16 {
                    desc_mask |= 1u16 << i;
                }
            }
            if desc_mask == 0 {
                w.u8(2);
                w.u8(u8::from(*unique));
                w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            } else {
                w.u8(4);
                w.u8(u8::from(*unique));
                w.u16(desc_mask);
                w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            }
            for c in columns {
                w.u16(c.get());
            }
        }
        IndexKind::Fulltext { columns } => {
            w.u8(3);
            w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            for c in columns {
                w.u16(c.get());
            }
        }
        IndexKind::JsonBitmap { column } => {
            w.u8(5);
            w.u16(column.get());
        }
    }
}

/// Decodes an index definition (structure only).
pub fn get_index_def(r: &mut Reader<'_>) -> DecodeResult<IndexDef> {
    Ok(IndexDef {
        id: IndexId::new(r.u32()?),
        name: r.str()?,
        table: TableId::new(r.u32()?),
        kind: match r.u8()? {
            1 => IndexKind::Bitmap {
                columns: get_bitmap_columns(r)?,
            },
            2 => {
                let unique = r.bool()?;
                let n = r.u8()?;
                let columns = (0..n)
                    .map(|_| r.u16().map(ColumnId::new))
                    .collect::<DecodeResult<Vec<_>>>()?;
                let desc = vec![false; columns.len()];
                IndexKind::Ordered {
                    columns,
                    desc,
                    unique,
                }
            }
            3 => {
                let n = r.u8()?;
                let columns = (0..n)
                    .map(|_| r.u16().map(ColumnId::new))
                    .collect::<DecodeResult<Vec<_>>>()?;
                IndexKind::Fulltext { columns }
            }
            4 => {
                let unique = r.bool()?;
                let desc_mask = r.u16()?;
                let n = r.u8()?;
                if usize::from(n) > rizzdb_core::MAX_INDEX_COLUMNS {
                    return Err(format!("an ordered index of {n} columns"));
                }
                let allowed = if n == 16 {
                    u16::MAX
                } else {
                    (1u16 << n).saturating_sub(1)
                };
                if desc_mask == 0 || (desc_mask & !allowed) != 0 {
                    return Err(format!("invalid ordered index desc mask {desc_mask:#x}"));
                }
                let columns = (0..n)
                    .map(|_| r.u16().map(ColumnId::new))
                    .collect::<DecodeResult<Vec<_>>>()?;
                let desc = (0..usize::from(n))
                    .map(|i| (desc_mask & (1u16 << i)) != 0)
                    .collect();
                IndexKind::Ordered {
                    columns,
                    desc,
                    unique,
                }
            }
            5 => IndexKind::JsonBitmap {
                column: ColumnId::new(r.u16()?),
            },
            t => return Err(format!("invalid index kind {t}")),
        },
    })
}

/// The positions of a bitmap `CreateIndex` (structure only: 1 to 16 positions, value tags, and
/// bounds by [`rizzdb_core::Bands::from_decoded`]'s type-free rules; the catalog checks
/// columns, types and the bounds' type).
fn get_bitmap_columns(r: &mut Reader<'_>) -> DecodeResult<Vec<rizzdb_core::BitmapColumn>> {
    let n = r.u8()?;
    if n == 0 || usize::from(n) > rizzdb_core::MAX_BITMAP_COLUMNS {
        return Err(format!("a bitmap index of {n} columns"));
    }
    (0..n)
        .map(|_| {
            let column = ColumnId::new(r.u16()?);
            let band_count = r.u8()?;
            let bands = if band_count == 0 {
                None
            } else {
                let bounds = (0..band_count)
                    .map(|_| get_value(r))
                    .collect::<DecodeResult<Vec<_>>>()?;
                // Type-free rules here; the catalog checks the column type.
                Some(
                    rizzdb_core::Bands::from_decoded(bounds)
                        .map_err(|e| format!("band bounds of column {}: {e}", column.get()))?,
                )
            };
            Ok(rizzdb_core::BitmapColumn { column, bands })
        })
        .collect()
}

fn put_mutations(w: &mut Writer, mutations: &[RowMutation]) {
    w.len(mutations.len());
    for m in mutations {
        w.u32(m.table.get());
        put_row_id(w, m.row_id);
        match &m.op {
            MutationOp::Put(row) => {
                w.u8(0);
                put_row(w, row);
            }
            MutationOp::Delete => w.u8(1),
            MutationOp::Patch { base_ts, slots } => {
                w.u8(2);
                w.u64(base_ts.get());
                w.len(slots.len());
                for (c, v) in slots {
                    w.u16(c.get());
                    put_value(w, v);
                }
            }
        }
    }
}

/// Encodes a record payload (without framing) in [`FORMAT_VERSION`].
pub fn encode_record(record: &Record) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    match record {
        Record::Commit(c) => {
            w.u8(KIND_COMMIT);
            w.u8(KIND_VERSION);
            w.u64(c.commit_ts.get());
            w.u64(c.txn_id.get());
            w.u64(c.catalog_version.get());
            put_mutations(&mut w, &c.mutations);
        }
        Record::Catalog(c) => {
            w.u8(KIND_CATALOG);
            let has_views = catalog_change_has_views(&c.change);
            let has_type_bounds = catalog_change_has_type_bounds(&c.change);
            let is_batch = matches!(&c.change, CatalogChange::Batch(_));
            let with_indexes = matches!(&c.change, CatalogChange::CreateTableWithIndexes { .. });
            let keyless = matches!(
                &c.change,
                CatalogChange::CreateTable(d) if !d.has_primary_key()
            );
            let has_fks = matches!(
                &c.change,
                CatalogChange::CreateTable(d) if !d.constraints.foreign_keys.is_empty()
            );
            let has_constraints =
                matches!(&c.change, CatalogChange::CreateTable(d) if !d.constraints.is_empty());
            let lsm = matches!(&c.change, CatalogChange::CreateTable(d) if d.storage.is_lsm());
            let has_v11_deps = catalog_change_has_v11_deps(&c.change);
            let has_schemas_or_seqs = catalog_change_has_schemas_or_sequences(&c.change);
            let kind_version = if has_v11_deps {
                CATALOG_KIND_VERSION_11
            } else if has_schemas_or_seqs {
                CATALOG_KIND_VERSION_10
            } else if has_views {
                CATALOG_KIND_VERSION_9
            } else if has_type_bounds {
                CATALOG_KIND_VERSION_8
            } else if is_batch {
                CATALOG_KIND_VERSION_7
            } else if with_indexes {
                CATALOG_KIND_VERSION_6
            } else if keyless {
                CATALOG_KIND_VERSION_5
            } else if has_fks {
                CATALOG_KIND_VERSION_4
            } else if has_constraints {
                CATALOG_KIND_VERSION_3
            } else if lsm {
                CATALOG_KIND_VERSION_2
            } else {
                KIND_VERSION
            };
            w.u8(kind_version);
            w.u64(c.commit_ts.get());
            w.u64(c.catalog_version.get());
            match &c.change {
                CatalogChange::Batch(ops) => {
                    w.u8(12);
                    w.len(ops.len());
                    for op in ops {
                        put_single_catalog_change(&mut w, op, kind_version);
                    }
                }
                single => put_single_catalog_change(&mut w, single, kind_version),
            }
        }
    }
    w.into_bytes()
}

fn catalog_change_has_v11_deps(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateView(def) => !def.deps.is_empty(),
        CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
            def.owned_by_id.is_some()
        }
        CatalogChange::AlterTable {
            change:
                SchemaChange::DropForeignKeysReferencing { .. } | SchemaChange::DropColumnDefault { .. },
            ..
        } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_v11_deps),
        _ => false,
    }
}

fn catalog_change_has_schemas_or_sequences(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateSchema { .. }
        | CatalogChange::DropSchema { .. }
        | CatalogChange::CreateSequence(_)
        | CatalogChange::AlterSequence(_)
        | CatalogChange::DropSequence { .. } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_schemas_or_sequences),
        _ => false,
    }
}

fn catalog_change_has_views(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateView(_) | CatalogChange::DropView { .. } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_views),
        _ => false,
    }
}

fn catalog_change_has_type_bounds(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateTable(d) => !d.constraints.type_bounds.is_empty(),
        CatalogChange::CreateTableWithIndexes { table, .. } => {
            !table.constraints.type_bounds.is_empty()
        }
        CatalogChange::AlterTable {
            change: SchemaChange::AddColumnBounded { .. },
            ..
        } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_type_bounds),
        _ => false,
    }
}

fn put_column_type_bound(w: &mut Writer, bound: ColumnTypeBound) {
    w.u8(bound.tag());
    match bound {
        ColumnTypeBound::Varchar(n) | ColumnTypeBound::Char(n) => w.u32(n),
    }
}

fn get_column_type_bound(r: &mut Reader<'_>) -> DecodeResult<ColumnTypeBound> {
    match r.u8()? {
        3 => {
            let n = r.u32()?;
            if n == 0 {
                return Err("varchar type bound length must be >= 1".to_owned());
            }
            Ok(ColumnTypeBound::Varchar(n))
        }
        4 => {
            let n = r.u32()?;
            if n == 0 {
                return Err("char type bound length must be >= 1".to_owned());
            }
            Ok(ColumnTypeBound::Char(n))
        }
        t => Err(format!("invalid column type bound tag {t}")),
    }
}

fn put_single_catalog_change(w: &mut Writer, change: &CatalogChange, kind_version: u8) {
    match change {
        CatalogChange::CreateTable(def) => {
            w.u8(0);
            put_table_def(w, def);
            if kind_version >= CATALOG_KIND_VERSION_8 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, true);
            } else if kind_version >= CATALOG_KIND_VERSION_4 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, false);
            } else if kind_version >= CATALOG_KIND_VERSION_3 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, false, false);
            } else if kind_version >= CATALOG_KIND_VERSION_2 {
                w.u8(storage_tag(def.storage));
            }
        }
        CatalogChange::CreateTableWithIndexes { table, indexes } => {
            w.u8(11);
            put_table_def(w, table);
            w.u8(storage_tag(table.storage));
            put_table_constraints(
                w,
                &table.constraints,
                true,
                kind_version >= CATALOG_KIND_VERSION_8,
            );
            w.len(indexes.len());
            for idx in indexes {
                put_index_def(w, idx);
            }
        }
        CatalogChange::CreateIndex(def) => {
            w.u8(2);
            put_index_def(w, def);
        }
        CatalogChange::AlterTable { table, change } => match change {
            SchemaChange::AddColumn { column, default } => {
                w.u8(3);
                w.u32(table.get());
                w.str(&column.name);
                put_data_type(w, column.data_type);
                w.u8(u8::from(column.nullable));
                put_value(w, default);
            }
            SchemaChange::AddColumnBounded {
                column,
                default,
                type_bound,
            } => {
                w.u8(13);
                w.u32(table.get());
                w.str(&column.name);
                put_data_type(w, column.data_type);
                w.u8(u8::from(column.nullable));
                put_value(w, default);
                put_column_type_bound(w, *type_bound);
            }
            SchemaChange::RenameColumn { column, name } => {
                w.u8(4);
                w.u32(table.get());
                w.u16(column.get());
                w.str(name);
            }
            SchemaChange::DropColumn { column } => {
                w.u8(5);
                w.u32(table.get());
                w.u16(column.get());
            }
            SchemaChange::DropForeignKeysReferencing { parent_table } => {
                w.u8(22);
                w.u32(table.get());
                w.u32(parent_table.get());
            }
            SchemaChange::DropColumnDefault { column } => {
                w.u8(23);
                w.u32(table.get());
                w.u16(column.get());
            }
        },
        CatalogChange::DropIndex { index } => {
            w.u8(6);
            w.u32(index.get());
        }
        CatalogChange::IndexReady { index } => {
            w.u8(8);
            w.u32(index.get());
        }
        CatalogChange::DropTable { table } => {
            w.u8(9);
            w.u32(table.get());
        }
        CatalogChange::IndexFailed { index, reason } => {
            w.u8(10);
            w.u32(index.get());
            w.str(reason);
        }
        CatalogChange::CreateView(def) => {
            w.u8(14);
            w.str(&def.name);
            w.str(&def.sql);
            w.len(def.columns.len());
            for (col_name, dt) in &def.columns {
                w.str(col_name);
                put_data_type(w, *dt);
            }
            if kind_version >= CATALOG_KIND_VERSION_11 {
                w.len(def.deps.len());
                for dep in &def.deps {
                    match dep {
                        rizzdb_core::ViewDep::Table {
                            table_id,
                            column_id,
                        } => {
                            w.u8(0);
                            w.u32(table_id.get());
                            match column_id {
                                Some(cid) => {
                                    w.u8(1);
                                    w.u16(cid.get());
                                }
                                None => w.u8(0),
                            }
                        }
                        rizzdb_core::ViewDep::View { name } => {
                            w.u8(1);
                            w.str(name);
                        }
                        rizzdb_core::ViewDep::Sequence { name } => {
                            w.u8(2);
                            w.str(name);
                        }
                    }
                }
            }
        }
        CatalogChange::DropView { name } => {
            w.u8(15);
            w.str(name);
        }
        CatalogChange::CreateSchema { name } => {
            w.u8(16);
            w.str(name);
        }
        CatalogChange::DropSchema { name } => {
            w.u8(17);
            w.str(name);
        }
        CatalogChange::CreateSequence(def) => {
            w.u8(18);
            put_sequence_def(w, def, kind_version >= CATALOG_KIND_VERSION_11);
        }
        CatalogChange::AlterSequence(def) => {
            w.u8(19);
            put_sequence_def(w, def, kind_version >= CATALOG_KIND_VERSION_11);
        }
        CatalogChange::DropSequence { name } => {
            w.u8(20);
            w.str(name);
        }
        CatalogChange::Batch(_) => {
            unreachable!("nested CatalogChange::Batch is not encodable")
        }
    }
}

fn put_sequence_def(w: &mut Writer, def: &rizzdb_core::SequenceDef, include_owned_by_id: bool) {
    w.str(&def.name);
    put_data_type(w, def.data_type);
    w.i64(def.increment);
    w.i64(def.min_value);
    w.i64(def.max_value);
    w.i64(def.start_value);
    w.i64(def.cache);
    w.u8(u8::from(def.cycle));
    w.i64(def.last_value);
    w.u8(u8::from(def.is_called));
    match &def.owned_by {
        Some((tbl, col)) => {
            w.u8(1);
            w.str(tbl);
            w.str(col);
        }
        None => w.u8(0),
    }
    w.u8(def.identity.map_or(0, rizzdb_core::IdentityKind::to_u8));
    if include_owned_by_id {
        match def.owned_by_id {
            Some((tid, cid)) => {
                w.u8(1);
                w.u32(tid.get());
                w.u16(cid.get());
            }
            None => w.u8(0),
        }
    }
}

fn get_sequence_def(
    r: &mut Reader<'_>,
    include_owned_by_id: bool,
) -> DecodeResult<rizzdb_core::SequenceDef> {
    let name = r.str()?;
    let data_type = get_data_type(r)?;
    let increment = r.i64()?;
    let min_value = r.i64()?;
    let max_value = r.i64()?;
    let start_value = r.i64()?;
    let cache = r.i64()?;
    let cycle = match r.u8()? {
        0 => false,
        1 => true,
        other => return Err(format!("invalid sequence cycle flag {other}")),
    };
    let last_value = r.i64()?;
    let is_called = match r.u8()? {
        0 => false,
        1 => true,
        other => return Err(format!("invalid sequence is_called flag {other}")),
    };
    let owned_by = match r.u8()? {
        0 => None,
        1 => Some((r.str()?, r.str()?)),
        other => return Err(format!("invalid sequence owned_by flag {other}")),
    };
    let identity = match r.u8()? {
        0 => None,
        tag => Some(
            rizzdb_core::IdentityKind::from_u8(tag)
                .ok_or_else(|| format!("invalid sequence identity tag {tag}"))?,
        ),
    };
    let owned_by_id = if include_owned_by_id {
        match r.u8()? {
            0 => None,
            1 => {
                let tid = TableId::new(r.u32()?);
                let cid = ColumnId::new(r.u16()?);
                Some((tid, cid))
            }
            other => return Err(format!("invalid sequence owned_by_id flag {other}")),
        }
    } else {
        None
    };
    Ok(rizzdb_core::SequenceDef {
        name,
        data_type,
        increment,
        min_value,
        max_value,
        start_value,
        cache,
        cycle,
        last_value,
        is_called,
        owned_by,
        owned_by_id,
        identity,
    })
}

fn get_single_catalog_change(
    r: &mut Reader<'_>,
    kind_version: u8,
    allow_batch: bool,
) -> DecodeResult<CatalogChange> {
    match r.u8()? {
        0 => {
            let mut def = get_table_def(r)?;
            if def.primary_key.is_empty() && kind_version < CATALOG_KIND_VERSION_5 {
                return Err(format!(
                    "primary key of 0 columns requires catalog record version {CATALOG_KIND_VERSION_5}"
                ));
            }
            if kind_version >= CATALOG_KIND_VERSION_2 {
                def.storage = match r.u8()? {
                    1 => TableStorage::Reference,
                    2 => TableStorage::Lsm,
                    3 => TableStorage::Column,
                    t => return Err(format!("invalid storage kind {t}")),
                };
            }
            if kind_version >= CATALOG_KIND_VERSION_3 {
                def.constraints = get_table_constraints(
                    r,
                    kind_version >= CATALOG_KIND_VERSION_4,
                    kind_version >= CATALOG_KIND_VERSION_8,
                )?;
            }
            Ok(CatalogChange::CreateTable(def))
        }
        2 => Ok(CatalogChange::CreateIndex(get_index_def(r)?)),
        // ALTER TABLE (structure only; `validate_meta` checks the change).
        3 => {
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            let data_type = get_data_type(r)?;
            let nullable = r.bool()?;
            let default = get_value(r)?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::AddColumn {
                    column: ColumnDef {
                        name,
                        data_type,
                        nullable,
                    },
                    default,
                },
            })
        }
        4 => Ok(CatalogChange::AlterTable {
            table: TableId::new(r.u32()?),
            change: SchemaChange::RenameColumn {
                column: ColumnId::new(r.u16()?),
                name: r.str()?,
            },
        }),
        5 => Ok(CatalogChange::AlterTable {
            table: TableId::new(r.u32()?),
            change: SchemaChange::DropColumn {
                column: ColumnId::new(r.u16()?),
            },
        }),
        // Drops, readiness, and permanent build failure (ADR-0030; structure only;
        // `validate_meta` checks them).
        6 => Ok(CatalogChange::DropIndex {
            index: IndexId::new(r.u32()?),
        }),
        8 => Ok(CatalogChange::IndexReady {
            index: IndexId::new(r.u32()?),
        }),
        9 => Ok(CatalogChange::DropTable {
            table: TableId::new(r.u32()?),
        }),
        10 => Ok(CatalogChange::IndexFailed {
            index: IndexId::new(r.u32()?),
            reason: r.str()?,
        }),
        11 => {
            if kind_version < CATALOG_KIND_VERSION_6 {
                return Err(format!(
                    "CreateTableWithIndexes requires catalog record version {CATALOG_KIND_VERSION_6}"
                ));
            }
            let mut table = get_table_def(r)?;
            table.storage = match r.u8()? {
                1 => TableStorage::Reference,
                2 => TableStorage::Lsm,
                3 => TableStorage::Column,
                t => return Err(format!("invalid storage kind {t}")),
            };
            table.constraints =
                get_table_constraints(r, true, kind_version >= CATALOG_KIND_VERSION_8)?;
            let n_idx = r.count(12)?;
            if n_idx == 0 {
                return Err("CreateTableWithIndexes must include at least one index".to_owned());
            }
            let mut indexes = Vec::with_capacity(n_idx);
            for _ in 0..n_idx {
                indexes.push(get_index_def(r)?);
            }
            Ok(CatalogChange::CreateTableWithIndexes { table, indexes })
        }
        12 => {
            if !allow_batch {
                return Err("nested CatalogChange::Batch is not allowed".to_owned());
            }
            if kind_version < CATALOG_KIND_VERSION_7 {
                return Err(format!(
                    "CatalogChange::Batch requires catalog record version {CATALOG_KIND_VERSION_7}"
                ));
            }
            // Smallest valid sub-op (`DropIndex`/`DropTable`/`IndexReady`) is 5 bytes.
            let n_ops = r.count(5)?;
            if n_ops == 0 {
                return Err("CatalogChange::Batch must include at least one op".to_owned());
            }
            let mut ops = Vec::with_capacity(n_ops);
            for _ in 0..n_ops {
                ops.push(get_single_catalog_change(r, kind_version, false)?);
            }
            Ok(CatalogChange::Batch(ops))
        }
        13 => {
            if kind_version < CATALOG_KIND_VERSION_8 {
                return Err(format!(
                    "AddColumnBounded requires catalog record version {CATALOG_KIND_VERSION_8}"
                ));
            }
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            let data_type = get_data_type(r)?;
            let nullable = r.bool()?;
            let default = get_value(r)?;
            let type_bound = get_column_type_bound(r)?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::AddColumnBounded {
                    column: ColumnDef {
                        name,
                        data_type,
                        nullable,
                    },
                    default,
                    type_bound,
                },
            })
        }
        14 => {
            if kind_version < CATALOG_KIND_VERSION_9 {
                return Err(format!(
                    "CreateView requires catalog record version {CATALOG_KIND_VERSION_9}"
                ));
            }
            let name = r.str()?;
            let sql = r.str()?;
            let n_cols = r.count(5)?;
            let mut columns = Vec::with_capacity(n_cols);
            for _ in 0..n_cols {
                let col_name = r.str()?;
                let dt = get_data_type(r)?;
                columns.push((col_name, dt));
            }
            let deps = if kind_version >= CATALOG_KIND_VERSION_11 {
                let n_deps = r.count(5)?;
                let mut deps = Vec::with_capacity(n_deps);
                for _ in 0..n_deps {
                    match r.u8()? {
                        0 => {
                            let table_id = TableId::new(r.u32()?);
                            let column_id = match r.u8()? {
                                0 => None,
                                1 => Some(ColumnId::new(r.u16()?)),
                                other => {
                                    return Err(format!("invalid view dep column_id flag {other}"));
                                }
                            };
                            deps.push(rizzdb_core::ViewDep::Table {
                                table_id,
                                column_id,
                            });
                        }
                        1 => deps.push(rizzdb_core::ViewDep::View { name: r.str()? }),
                        2 => deps.push(rizzdb_core::ViewDep::Sequence { name: r.str()? }),
                        other => return Err(format!("invalid view dep tag {other}")),
                    }
                }
                deps
            } else {
                Vec::new()
            };
            Ok(CatalogChange::CreateView(rizzdb_core::ViewDef {
                name,
                sql,
                columns,
                deps,
            }))
        }
        15 => {
            if kind_version < CATALOG_KIND_VERSION_9 {
                return Err(format!(
                    "DropView requires catalog record version {CATALOG_KIND_VERSION_9}"
                ));
            }
            let name = r.str()?;
            Ok(CatalogChange::DropView { name })
        }
        16 => {
            if kind_version < CATALOG_KIND_VERSION_10 {
                return Err(format!(
                    "CreateSchema requires catalog record version {CATALOG_KIND_VERSION_10}"
                ));
            }
            let name = r.str()?;
            Ok(CatalogChange::CreateSchema { name })
        }
        17 => {
            if kind_version < CATALOG_KIND_VERSION_10 {
                return Err(format!(
                    "DropSchema requires catalog record version {CATALOG_KIND_VERSION_10}"
                ));
            }
            let name = r.str()?;
            Ok(CatalogChange::DropSchema { name })
        }
        18 => {
            if kind_version < CATALOG_KIND_VERSION_10 {
                return Err(format!(
                    "CreateSequence requires catalog record version {CATALOG_KIND_VERSION_10}"
                ));
            }
            Ok(CatalogChange::CreateSequence(get_sequence_def(
                r,
                kind_version >= CATALOG_KIND_VERSION_11,
            )?))
        }
        19 => {
            if kind_version < CATALOG_KIND_VERSION_10 {
                return Err(format!(
                    "AlterSequence requires catalog record version {CATALOG_KIND_VERSION_10}"
                ));
            }
            Ok(CatalogChange::AlterSequence(get_sequence_def(
                r,
                kind_version >= CATALOG_KIND_VERSION_11,
            )?))
        }
        20 => {
            if kind_version < CATALOG_KIND_VERSION_10 {
                return Err(format!(
                    "DropSequence requires catalog record version {CATALOG_KIND_VERSION_10}"
                ));
            }
            let name = r.str()?;
            Ok(CatalogChange::DropSequence { name })
        }
        22 => {
            if kind_version < CATALOG_KIND_VERSION_11 {
                return Err(format!(
                    "DropForeignKeysReferencing requires catalog record version {CATALOG_KIND_VERSION_11}"
                ));
            }
            let table = TableId::new(r.u32()?);
            let parent_table = TableId::new(r.u32()?);
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::DropForeignKeysReferencing { parent_table },
            })
        }
        23 => {
            if kind_version < CATALOG_KIND_VERSION_11 {
                return Err(format!(
                    "DropColumnDefault requires catalog record version {CATALOG_KIND_VERSION_11}"
                ));
            }
            let table = TableId::new(r.u32()?);
            let column = ColumnId::new(r.u16()?);
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::DropColumnDefault { column },
            })
        }
        // Per ADR-0035 decision 5, a column projection's create (1) and drop (7)
        // are no longer catalog changes.
        t @ (1 | 7) => Err(format!(
            "invalid catalog change tag {t} (removed column projection, ADR-0035)"
        )),
        t => Err(format!("invalid catalog change tag {t}")),
    }
}

fn put_table_constraints(
    w: &mut Writer,
    c: &TableConstraints,
    include_fks: bool,
    include_type_bounds: bool,
) {
    w.len(c.default_exprs.len());
    for (col, expr) in &c.default_exprs {
        w.u16(col.get());
        w.str(expr);
    }
    w.len(c.checks.len());
    for ck in &c.checks {
        match &ck.name {
            None => w.u8(0),
            Some(name) => {
                w.u8(1);
                w.str(name);
            }
        }
        w.str(&ck.expr);
    }
    if include_fks {
        w.len(c.foreign_keys.len());
        for fk in &c.foreign_keys {
            match &fk.name {
                None => w.u8(0),
                Some(name) => {
                    w.u8(1);
                    w.str(name);
                }
            }
            w.u32(fk.parent_table.get());
            w.u8(fk.on_delete.to_u8());
            w.u8(fk.on_update.to_u8());
            w.len(fk.columns.len());
            for &col in &fk.columns {
                w.u16(col.get());
            }
            w.len(fk.parent_columns.len());
            for &pcol in &fk.parent_columns {
                w.u16(pcol.get());
            }
        }
    }
    if include_type_bounds {
        w.len(c.type_bounds.len());
        for (&col, &bound) in &c.type_bounds {
            w.u16(col.get());
            put_column_type_bound(w, bound);
        }
    }
}

fn get_table_constraints(
    r: &mut Reader<'_>,
    include_fks: bool,
    include_type_bounds: bool,
) -> DecodeResult<TableConstraints> {
    let n_defaults = r.count(6)?;
    let mut default_exprs = std::collections::BTreeMap::new();
    let mut prev_col: Option<ColumnId> = None;
    for _ in 0..n_defaults {
        let col = ColumnId::new(r.u16()?);
        if prev_col.is_some_and(|p| col <= p) {
            return Err("default_exprs column ids not strictly ascending".to_owned());
        }
        prev_col = Some(col);
        let expr = r.str()?;
        default_exprs.insert(col, expr);
    }
    let n_checks = r.count(5)?;
    let mut checks = Vec::with_capacity(n_checks);
    for _ in 0..n_checks {
        let name = match r.u8()? {
            0 => None,
            1 => Some(r.str()?),
            t => return Err(format!("invalid check constraint name tag {t}")),
        };
        let expr = r.str()?;
        checks.push(CheckConstraint { name, expr });
    }
    let mut foreign_keys = Vec::new();
    if include_fks {
        let n_fks = r.count(15)?;
        foreign_keys.reserve(n_fks);
        for _ in 0..n_fks {
            let name = match r.u8()? {
                0 => None,
                1 => Some(r.str()?),
                t => return Err(format!("invalid foreign key name tag {t}")),
            };
            let parent_table = TableId::new(r.u32()?);
            let on_delete_tag = r.u8()?;
            let on_delete = rizzdb_core::ForeignKeyAction::from_u8(on_delete_tag)
                .ok_or_else(|| format!("invalid foreign key on_delete tag {on_delete_tag}"))?;
            let on_update_tag = r.u8()?;
            let on_update = rizzdb_core::ForeignKeyAction::from_u8(on_update_tag)
                .ok_or_else(|| format!("invalid foreign key on_update tag {on_update_tag}"))?;
            let n_cols = r.count(2)?;
            let mut columns = Vec::with_capacity(n_cols);
            for _ in 0..n_cols {
                columns.push(ColumnId::new(r.u16()?));
            }
            let n_pcols = r.count(2)?;
            let mut parent_columns = Vec::with_capacity(n_pcols);
            for _ in 0..n_pcols {
                parent_columns.push(ColumnId::new(r.u16()?));
            }
            foreign_keys.push(rizzdb_core::ForeignKeyConstraint {
                name,
                columns,
                parent_table,
                parent_columns,
                on_delete,
                on_update,
            });
        }
    }
    let mut type_bounds = std::collections::BTreeMap::new();
    if include_type_bounds {
        let n_bounds = r.count(3)?;
        let mut prev_bcol: Option<ColumnId> = None;
        for _ in 0..n_bounds {
            let col = ColumnId::new(r.u16()?);
            if prev_bcol.is_some_and(|p| col <= p) {
                return Err("type_bounds column ids not strictly ascending".to_owned());
            }
            prev_bcol = Some(col);
            let bound = get_column_type_bound(r)?;
            type_bounds.insert(col, bound);
        }
    }
    Ok(TableConstraints {
        default_exprs,
        checks,
        foreign_keys,
        type_bounds,
    })
}

/// Decodes a record payload of format [`FORMAT_VERSION`]; the whole input must be consumed. A
/// payload of another format byte is an error (the WAL reader refuses one first), and
/// so is an unknown `kind_version`. Catalog change tags 1 and 7 (removed column projections'
/// create and drop) are invalid (ADR-0035 decision 5).
pub fn decode_record(data: &[u8]) -> DecodeResult<Record> {
    let mut r = Reader::new(data);
    let version = r.u8()?;
    if version != FORMAT_VERSION {
        return Err(format!("unknown format version {version}"));
    }
    let kind = r.u8()?;
    let kind_version = r.u8()?;
    if !is_known_kind_version(kind, kind_version) {
        return Err(format!(
            "unknown version {kind_version} of record kind {kind}"
        ));
    }
    let record = match kind {
        KIND_COMMIT => {
            let commit_ts = Timestamp::new(r.u64()?);
            let txn_id = TxnId::new(r.u64()?);
            let catalog_version = CatalogVersion::new(r.u64()?);
            let n = r.count(13)?;
            let mut mutations = Vec::with_capacity(n);
            for _ in 0..n {
                let table = TableId::new(r.u32()?);
                let row_id = get_row_id(&mut r)?;
                let op = match r.u8()? {
                    0 => MutationOp::Put(get_row(&mut r)?),
                    1 => MutationOp::Delete,
                    2 => get_patch(&mut r, commit_ts)?,
                    t => return Err(format!("invalid mutation tag {t}")),
                };
                mutations.push(RowMutation { table, row_id, op });
            }
            Record::Commit(CommitRecord {
                commit_ts,
                txn_id,
                catalog_version,
                mutations,
            })
        }
        KIND_CATALOG => {
            let commit_ts = Timestamp::new(r.u64()?);
            let catalog_version = CatalogVersion::new(r.u64()?);
            let change = get_single_catalog_change(&mut r, kind_version, true)?;
            Record::Catalog(CatalogRecord {
                commit_ts,
                catalog_version,
                change,
            })
        }
        k => return Err(format!("unknown record kind {k}")),
    };
    r.finish()?;
    Ok(record)
}

fn get_mutations(
    r: &mut Reader<'_>,
    commit_ts: Option<Timestamp>,
) -> DecodeResult<Vec<RowMutation>> {
    let n = r.count(13)?;
    let mut mutations = Vec::with_capacity(n);
    for _ in 0..n {
        let table = TableId::new(r.u32()?);
        let row_id = get_row_id(r)?;
        let op = match r.u8()? {
            0 => MutationOp::Put(get_row(r)?),
            1 => MutationOp::Delete,
            2 => get_patch(r, commit_ts.unwrap_or(Timestamp::new(u64::MAX)))?,
            t => return Err(format!("invalid mutation tag {t}")),
        };
        mutations.push(RowMutation { table, row_id, op });
    }
    Ok(mutations)
}

/// Decoded contents of one WAL frame payload (`ADR-0060`, `ADR-0081`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalFrame {
    /// A single `Commit` or `Catalog` WAL record.
    Single(Record),
    /// An atomic mixed transactional DDL + DML pair committed in one CRC32C WAL frame:
    /// `cat` at `commit_ts = T`, followed by `commit` at `commit_ts = T + 1` with
    /// `commit.catalog_version == cat.catalog_version`.
    Pair(CatalogRecord, CommitRecord),
    /// One mutation chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081).
    TxnChunk(TxnChunkRecord),
    /// Final timestamped commit frame of a chunked transaction (`KIND_TXN_COMMIT`, ADR-0081).
    TxnCommit(TxnCommitRecord),
    /// Optional abort marker for an uncommitted chunked transaction (`KIND_TXN_ABORT`, ADR-0081).
    TxnAbort(TxnAbortRecord),
}

impl WalFrame {
    /// First commit timestamp carried by this frame (`None` for non-timestamped chunk/abort frames).
    pub fn first_ts(&self) -> Option<Timestamp> {
        match self {
            WalFrame::Single(r) => Some(r.commit_ts()),
            WalFrame::Pair(cat, _) => Some(cat.commit_ts),
            WalFrame::TxnCommit(tc) => Some(tc.commit_ts),
            WalFrame::TxnChunk(_) | WalFrame::TxnAbort(_) => None,
        }
    }
}

/// Encodes a `(CatalogRecord, CommitRecord)` pair into a single atomic WAL frame payload
/// (`KIND_CATALOG_AND_COMMIT`, `ADR-0060`).
pub fn encode_catalog_and_commit(cat: &CatalogRecord, commit: &CommitRecord) -> Vec<u8> {
    let cat_bytes = encode_record(&Record::Catalog(cat.clone()));
    let commit_bytes = encode_record(&Record::Commit(commit.clone()));
    let mut w = Writer::default();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_CATALOG_AND_COMMIT);
    w.u8(MIXED_KIND_VERSION_1);
    w.u64(cat.commit_ts.get());
    w.len(cat_bytes.len());
    w.raw(&cat_bytes);
    w.len(commit_bytes.len());
    w.raw(&commit_bytes);
    w.into_bytes()
}

/// Encodes one chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081).
pub fn encode_txn_chunk(chunk: &TxnChunkRecord) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_TXN_CHUNK);
    w.u8(KIND_VERSION);
    w.u64(chunk.txn_id.get());
    w.u32(chunk.chunk_no);
    put_mutations(&mut w, &chunk.mutations);
    w.into_bytes()
}

/// Encodes the final commit frame of a chunked transaction (`KIND_TXN_COMMIT`, ADR-0081).
pub fn encode_txn_commit(commit: &TxnCommitRecord) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_TXN_COMMIT);
    w.u8(KIND_VERSION);
    w.u64(commit.commit_ts.get());
    w.u64(commit.txn_id.get());
    w.u64(commit.catalog_version.get());
    w.u32(commit.chunk_count);
    w.u32(commit.chunks_crc);
    put_mutations(&mut w, &commit.mutations);
    w.into_bytes()
}

/// Encodes an abort marker for an uncommitted chunked transaction (`KIND_TXN_ABORT`, ADR-0081).
pub fn encode_txn_abort(abort: &TxnAbortRecord) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_TXN_ABORT);
    w.u8(KIND_VERSION);
    w.u64(abort.txn_id.get());
    w.into_bytes()
}

/// Decodes a `KIND_TXN_CHUNK` payload (used when streaming chunked commits during recovery).
pub fn decode_txn_chunk(data: &[u8]) -> DecodeResult<TxnChunkRecord> {
    match decode_wal_frame(data)? {
        WalFrame::TxnChunk(c) => Ok(c),
        other => Err(format!("expected txn chunk frame, got {other:?}")),
    }
}

/// Decodes one WAL frame payload into a single record, catalog+commit pair, or chunked-txn frame.
pub fn decode_wal_frame(data: &[u8]) -> DecodeResult<WalFrame> {
    match data.get(1).copied() {
        Some(KIND_CATALOG_AND_COMMIT) => {}
        Some(KIND_TXN_CHUNK) => {
            let mut r = Reader::new(data);
            let version = r.u8()?;
            if version != FORMAT_VERSION {
                return Err(format!("unknown format version {version}"));
            }
            let kind = r.u8()?;
            let kind_version = r.u8()?;
            if !is_known_kind_version(kind, kind_version) {
                return Err(format!(
                    "unknown version {kind_version} of record kind {kind}"
                ));
            }
            let txn_id = TxnId::new(r.u64()?);
            let chunk_no = r.u32()?;
            let mutations = get_mutations(&mut r, None)?;
            r.finish()?;
            if mutations.is_empty() {
                return Err("txn chunk must carry at least one mutation".to_owned());
            }
            return Ok(WalFrame::TxnChunk(TxnChunkRecord {
                txn_id,
                chunk_no,
                mutations,
            }));
        }
        Some(KIND_TXN_COMMIT) => {
            let mut r = Reader::new(data);
            let version = r.u8()?;
            if version != FORMAT_VERSION {
                return Err(format!("unknown format version {version}"));
            }
            let kind = r.u8()?;
            let kind_version = r.u8()?;
            if !is_known_kind_version(kind, kind_version) {
                return Err(format!(
                    "unknown version {kind_version} of record kind {kind}"
                ));
            }
            let commit_ts = Timestamp::new(r.u64()?);
            let txn_id = TxnId::new(r.u64()?);
            let catalog_version = CatalogVersion::new(r.u64()?);
            let chunk_count = r.u32()?;
            let chunks_crc = r.u32()?;
            let mutations = get_mutations(&mut r, Some(commit_ts))?;
            r.finish()?;
            if chunk_count == 0 && mutations.is_empty() {
                return Err("chunked commit must carry chunks or mutations".to_owned());
            }
            return Ok(WalFrame::TxnCommit(TxnCommitRecord {
                commit_ts,
                txn_id,
                catalog_version,
                chunk_count,
                chunks_crc,
                mutations,
            }));
        }
        Some(KIND_TXN_ABORT) => {
            let mut r = Reader::new(data);
            let version = r.u8()?;
            if version != FORMAT_VERSION {
                return Err(format!("unknown format version {version}"));
            }
            let kind = r.u8()?;
            let kind_version = r.u8()?;
            if !is_known_kind_version(kind, kind_version) {
                return Err(format!(
                    "unknown version {kind_version} of record kind {kind}"
                ));
            }
            let txn_id = TxnId::new(r.u64()?);
            r.finish()?;
            return Ok(WalFrame::TxnAbort(TxnAbortRecord { txn_id }));
        }
        _ => return decode_record(data).map(WalFrame::Single),
    }
    let mut r = Reader::new(data);
    let version = r.u8()?;
    if version != FORMAT_VERSION {
        return Err(format!("unknown format version {version}"));
    }
    let kind = r.u8()?;
    let kind_version = r.u8()?;
    if !is_known_kind_version(kind, kind_version) {
        return Err(format!(
            "unknown version {kind_version} of record kind {kind}"
        ));
    }
    let header_ts = Timestamp::new(r.u64()?);
    let cat_len = r.u32()? as usize;
    let cat_slice = r.bytes(cat_len)?;
    let commit_len = r.u32()? as usize;
    let commit_slice = r.bytes(commit_len)?;
    r.finish()?;
    let Record::Catalog(cat) = decode_record(cat_slice)? else {
        return Err("mixed frame first payload must be a catalog record".to_owned());
    };
    let Record::Commit(commit) = decode_record(commit_slice)? else {
        return Err("mixed frame second payload must be a commit record".to_owned());
    };
    if cat.commit_ts != header_ts {
        return Err(format!(
            "mixed frame header ts {header_ts} differs from catalog ts {}",
            cat.commit_ts
        ));
    }
    let Some(expected_commit_ts) = cat.commit_ts.checked_next() else {
        return Err(format!(
            "mixed frame catalog ts {} overflows u64::MAX",
            cat.commit_ts
        ));
    };
    if commit.commit_ts != expected_commit_ts {
        return Err(format!(
            "mixed frame commit ts {} does not follow catalog ts {}",
            commit.commit_ts, cat.commit_ts
        ));
    }
    if commit.catalog_version != cat.catalog_version {
        return Err(format!(
            "mixed frame commit catalog_version {} differs from catalog {}",
            commit.catalog_version, cat.catalog_version
        ));
    }
    Ok(WalFrame::Pair(cat, commit))
}

#[cfg(test)]
pub(crate) mod strategies {
    //! Proptest strategies shared by the crate's tests.

    use super::*;
    use proptest::prelude::*;

    pub fn value() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::Int64),
            prop_oneof![
                any::<f64>(),
                Just(f64::NAN),
                Just(-0.0),
                Just(f64::INFINITY)
            ]
            .prop_map(Value::float),
            ".{0,6}".prop_map(|s| Value::text(&s)),
            prop_oneof![Just("{\"b\":[1,2],\"a\":null}"), Just("\"x\""), Just("3.5")]
                .prop_map(|t| Value::Json(Json::parse(t).unwrap())),
            (
                -999_999_999_999_999_999i128..=999_999_999_999_999_999i128,
                0u8..=18
            )
                .prop_map(|(u, s)| Value::decimal(u, s).unwrap()),
            (
                -99_999_999_999_999_999_999_999_999_999_999_999_999i128
                    ..=99_999_999_999_999_999_999_999_999_999_999_999_999i128,
                0u8..=38
            )
                .prop_map(|(u, s)| Value::decimal(u, s).unwrap()),
            (Date::MIN.days()..=Date::MAX.days()).prop_map(|d| Value::date_days(d).unwrap()),
            (TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros())
                .prop_map(|t| Value::timestamp_micros(t).unwrap()),
        ]
    }

    /// Every data type, decimals of every valid precision and scale.
    pub fn data_type() -> impl Strategy<Value = DataType> {
        prop_oneof![
            Just(DataType::Int64),
            Just(DataType::Float64),
            Just(DataType::Bool),
            Just(DataType::Text),
            Just(DataType::Json),
            (1u8..=38, 0u8..=38).prop_map(|(p, s)| DataType::decimal(p, s.min(p)).unwrap()),
            Just(DataType::Date),
            Just(DataType::Timestamp),
        ]
    }

    pub fn row() -> impl Strategy<Value = Row> {
        prop::collection::vec(value(), 0..5).prop_map(Row::new)
    }

    pub fn table_def() -> impl Strategy<Value = TableDef> {
        let column =
            ("[a-z]{0,4}", data_type(), any::<bool>()).prop_map(|(name, t, nullable)| ColumnDef {
                name,
                data_type: t,
                nullable,
            });
        (
            any::<u32>(),
            "[a-z]{0,6}",
            prop::collection::vec(column, 0..4),
            prop::collection::vec(any::<u16>().prop_map(ColumnId::new), 1..=MAX_KEY_COLUMNS),
            proptest::option::of(any::<u32>().prop_map(IndexId::new)),
        )
            .prop_map(
                |(id, name, columns, primary_key, primary_key_index)| TableDef {
                    id: TableId::new(id),
                    name,
                    columns,
                    primary_key,
                    primary_key_index,
                    storage: Default::default(),
                    evolution: Default::default(),
                    constraints: Default::default(),
                },
            )
    }

    /// A mutation of a record at `commit_ts`: a put, a delete or a canonical patch
    /// (`0 < base_ts < commit_ts`, 1–3 strictly ascending slots), the latter only above 1.
    pub fn mutation(commit_ts: u64) -> impl Strategy<Value = RowMutation> {
        let patch = (
            1..commit_ts.max(2),
            prop::collection::btree_map(any::<u16>(), value(), 1..4),
        )
            .prop_map(|(base_ts, slots)| MutationOp::Patch {
                base_ts: Timestamp::new(base_ts),
                slots: slots
                    .into_iter()
                    .map(|(c, v)| (ColumnId::new(c), v))
                    .collect(),
            });
        let op = if commit_ts > 1 {
            prop_oneof![
                row().prop_map(MutationOp::Put),
                Just(MutationOp::Delete),
                patch
            ]
            .boxed()
        } else {
            prop_oneof![row().prop_map(MutationOp::Put), Just(MutationOp::Delete)].boxed()
        };
        (any::<u32>(), any::<u64>(), op).prop_map(|(table, sequence, op)| RowMutation {
            table: TableId::new(table),
            row_id: RowId::new(sequence),
            op,
        })
    }

    pub fn record() -> impl Strategy<Value = Record> {
        prop_oneof![
            (any::<u64>(), any::<u64>(), any::<u64>())
                .prop_flat_map(|(ts, txn, cv)| (
                    Just((ts, txn, cv)),
                    prop::collection::vec(mutation(ts), 0..4)
                ))
                .prop_map(|((ts, txn, cv), mutations)| Record::Commit(CommitRecord {
                    commit_ts: Timestamp::new(ts),
                    txn_id: TxnId::new(txn),
                    catalog_version: CatalogVersion::new(cv),
                    mutations,
                })),
            (any::<u64>(), any::<u64>(), table_def()).prop_map(|(ts, cv, def)| Record::Catalog(
                CatalogRecord {
                    commit_ts: Timestamp::new(ts),
                    catalog_version: CatalogVersion::new(cv),
                    change: CatalogChange::CreateTable(def),
                }
            )),
            (
                any::<u64>(),
                any::<u64>(),
                any::<u32>(),
                "[a-z]{0,4}",
                any::<u32>(),
                index_kind()
            )
                .prop_map(|(ts, cv, id, name, table, kind)| Record::Catalog(
                    CatalogRecord {
                        commit_ts: Timestamp::new(ts),
                        catalog_version: CatalogVersion::new(cv),
                        change: CatalogChange::CreateIndex(IndexDef {
                            id: IndexId::new(id),
                            name,
                            table: TableId::new(table),
                            kind,
                        }),
                    }
                )),
            // Readiness, failures, and drops.
            (any::<u64>(), any::<u64>(), any::<u32>(), 0u8..3, ".{0,16}").prop_map(
                |(ts, cv, id, kind, reason)| {
                    Record::Catalog(CatalogRecord {
                        commit_ts: Timestamp::new(ts),
                        catalog_version: CatalogVersion::new(cv),
                        change: match kind {
                            0 => CatalogChange::DropIndex {
                                index: IndexId::new(id),
                            },
                            1 => CatalogChange::IndexReady {
                                index: IndexId::new(id),
                            },
                            _ => CatalogChange::IndexFailed {
                                index: IndexId::new(id),
                                reason,
                            },
                        },
                    })
                },
            ),
            // The three schema changes.
            (any::<u64>(), any::<u64>(), any::<u32>(), schema_change()).prop_map(
                |(ts, cv, table, change)| Record::Catalog(CatalogRecord {
                    commit_ts: Timestamp::new(ts),
                    catalog_version: CatalogVersion::new(cv),
                    change: CatalogChange::AlterTable {
                        table: TableId::new(table),
                        change,
                    },
                })
            ),
        ]
    }

    /// Both index kinds (an ordered index with 0–16 columns: the codec checks
    /// structure only).
    pub fn index_kind() -> impl Strategy<Value = IndexKind> {
        prop_oneof![
            // 1–16 positions, each unbanded or with 1–3 tagged bounds; the bounds are
            // strictly ascending values of one variant (`from_decoded`'s
            // type-free rules; the catalog checks the column type).
            prop::collection::vec(
                (
                    any::<u16>(),
                    prop::option::of(prop::collection::btree_set(value(), 1..=3).prop_map(|set| {
                        // A `BTreeSet` iterates ascending; keep the first value's variant.
                        let first = set.first().map(std::mem::discriminant);
                        set.into_iter()
                            .filter(|v| Some(std::mem::discriminant(v)) == first)
                            .collect::<Vec<_>>()
                    }))
                ),
                1..=16
            )
            .prop_map(|ps| IndexKind::Bitmap {
                columns: ps
                    .into_iter()
                    .map(|(c, bounds)| rizzdb_core::BitmapColumn {
                        column: ColumnId::new(c),
                        bands: bounds.map(|b| rizzdb_core::Bands::from_decoded(b).unwrap()),
                    })
                    .collect(),
            }),
            (
                prop::collection::vec((any::<u16>(), any::<bool>()), 0..=16),
                any::<bool>(),
            )
                .prop_map(|(cols, unique)| {
                    let (columns, desc): (Vec<_>, Vec<_>) =
                        cols.into_iter().map(|(c, d)| (ColumnId::new(c), d)).unzip();
                    IndexKind::Ordered {
                        columns,
                        desc,
                        unique,
                    }
                }),
        ]
    }

    pub fn schema_change() -> impl Strategy<Value = SchemaChange> {
        let column =
            ("[a-z]{0,4}", data_type(), any::<bool>()).prop_map(|(name, t, nullable)| ColumnDef {
                name,
                data_type: t,
                nullable,
            });
        prop_oneof![
            (column, value())
                .prop_map(|(column, default)| SchemaChange::AddColumn { column, default }),
            (any::<u16>(), "[a-z]{0,4}").prop_map(|(c, name)| SchemaChange::RenameColumn {
                column: ColumnId::new(c),
                name
            }),
            any::<u16>().prop_map(|c| SchemaChange::DropColumn {
                column: ColumnId::new(c)
            }),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::strategies::*;
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn row_len_is_the_encoded_length(values in prop::collection::vec(value(), 0..6)) {
            let row = Row::new(values);
            let mut w = Writer::new();
            put_row(&mut w, &row);
            prop_assert_eq!(row_len(&row), w.into_bytes().len());
        }

        /// `check_row` accepts exactly what `get_row` accepts: an encoded row, and the same
        /// bytes with one changed, cut short or followed by another.
        #[test]
        fn check_row_accepts_what_get_row_accepts(
            values in prop::collection::vec(value(), 0..6),
            at in any::<prop::sample::Index>(),
            byte in any::<u8>(),
            cut in any::<bool>(),
        ) {
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(values));
            let good = w.into_bytes();
            let mut changed = good.clone();
            let i = at.index(changed.len());
            if cut {
                changed.truncate(i);
            } else {
                changed[i] = byte;
            }
            let mut longer = good.clone();
            longer.push(byte);
            for bytes in [good, changed, longer] {
                let decode = {
                    let mut r = Reader::new(&bytes);
                    get_row(&mut r).and_then(|_| r.finish())
                };
                let check = {
                    let mut r = Reader::new(&bytes);
                    check_row(&mut r).and_then(|()| r.finish())
                };
                prop_assert_eq!(decode.is_ok(), check.is_ok(), "{:?} / {:?}", decode, check);
            }
        }

        /// The projected decode of a walked row equals the whole row's slots, for any slots
        /// (repeated, out of order, beyond the row).
        #[test]
        fn walked_row_slots_are_the_rows(
            values in prop::collection::vec(value(), 0..8),
            slots in prop::collection::vec(0usize..10, 0..5),
        ) {
            let row = Row::new(values);
            let mut w = Writer::new();
            put_row(&mut w, &row);
            let bytes = w.into_bytes();
            prop_assert!(skip_row(&mut Reader::new(&bytes)).is_ok());
            let got = get_walked_row_slots(&mut Reader::new(&bytes), &slots).unwrap();
            let expected: Vec<Option<Value>> =
                slots.iter().map(|s| row.values().get(*s).cloned()).collect();
            prop_assert_eq!(got, expected);
        }

        /// The decode of a walked row into columns appends, per wanted slot, the row's value
        /// to its column, and names the columns of slots beyond the row.
        #[test]
        fn walked_row_slots_into_columns(
            values in prop::collection::vec(prop::option::of(any::<i64>()), 0..8),
            slots in prop::collection::vec(0usize..10, 0..5),
        ) {
            let row = Row::new(values.iter().map(|v| v.map_or(Value::Null, Value::Int64)).collect());
            let mut w = Writer::new();
            put_row(&mut w, &row);
            let bytes = w.into_bytes();
            let mut wanted: Vec<(usize, usize)> =
                slots.iter().enumerate().map(|(c, s)| (*s, c)).collect();
            wanted.sort_unstable();
            let mut cols: Vec<Column> =
                slots.iter().map(|_| Column::empty(DataType::Int64)).collect();
            let mut missing = Vec::new();
            for _ in 0..2 {
                append_walked_row_slots(&mut Reader::new(&bytes), &wanted, &mut cols, &mut missing)
                    .unwrap();
            }
            for (c, s) in slots.iter().enumerate() {
                match row.values().get(*s) {
                    Some(v) => {
                        prop_assert_eq!(cols[c].len(), 2);
                        prop_assert_eq!(&cols[c].get(0), v);
                        prop_assert_eq!(&cols[c].get(1), v);
                    }
                    None => {
                        prop_assert_eq!(cols[c].len(), 0);
                        prop_assert_eq!(missing.iter().filter(|m| **m == c).count(), 2);
                    }
                }
            }
        }

        /// The walk of a row equals a walk value by value (`skip_value`): the same count,
        /// heap bytes and position, or the same error, for a row, each of its prefixes and
        /// the row with a byte changed.
        #[test]
        fn the_walk_of_a_row_equals_the_walk_of_its_values(
            values in prop::collection::vec(value(), 0..8),
            cut in any::<prop::sample::Index>(),
            (at, byte) in (any::<prop::sample::Index>(), any::<u8>()),
        ) {
            let reference = |bytes: &[u8]| {
                let mut r = Reader::new(bytes);
                let walked = (|| {
                    let n = r.count(1)?;
                    let mut heap = 16 + n * std::mem::size_of::<Value>();
                    for _ in 0..n {
                        heap += skip_value(&mut r)?;
                    }
                    Ok::<_, String>((n, heap))
                })();
                (walked, r.remaining())
            };
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(values));
            let bytes = w.into_bytes();
            let mut changed = bytes.clone();
            let i = at.index(changed.len());
            changed[i] = byte;
            for case in [&bytes[..], &bytes[..cut.index(bytes.len() + 1)], &changed[..]] {
                let mut r = Reader::new(case);
                let walked = skip_row(&mut r);
                prop_assert_eq!((walked, r.remaining()), reference(case));
            }
        }

        #[test]
        fn value_round_trip(v in value()) {
            let mut w = Writer::new();
            put_value(&mut w, &v);
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            prop_assert_eq!(get_value(&mut r).unwrap(), v);
            prop_assert!(r.finish().is_ok());
        }

        #[test]
        fn table_def_round_trip(def in table_def()) {
            let mut w = Writer::new();
            put_table_def(&mut w, &def);
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            prop_assert_eq!(get_table_def(&mut r).unwrap(), def);
            prop_assert!(r.finish().is_ok());
        }

        #[test]
        fn record_round_trip_and_determinism(rec in record()) {
            let bytes = encode_record(&rec);
            prop_assert_eq!(&bytes, &encode_record(&rec.clone()));
            prop_assert_eq!(decode_record(&bytes).unwrap(), rec.clone());
            // Any other payload format byte is rejected.
            for other in [0u8, 1, 6, 7, 9, 255] {
                let mut bytes = bytes.clone();
                bytes[0] = other;
                prop_assert!(decode_record(&bytes).is_err());
            }
        }

        #[test]
        fn decoding_arbitrary_bytes_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
            let _ = decode_record(&bytes);
            let _ = get_table_def(&mut Reader::new(&bytes));
        }

        #[test]
        fn decoding_mutated_records_never_panics(
            rec in record(), pos in any::<usize>(), byte in any::<u8>()
        ) {
            let mut bytes = encode_record(&rec);
            if !bytes.is_empty() {
                let i = pos % bytes.len();
                bytes[i] = byte;
                let _ = decode_record(&bytes);
                bytes.truncate(i);
                let _ = decode_record(&bytes);
            }
        }
    }

    #[test]
    fn rejects_non_canonical_values() {
        let mut w = Writer::new();
        w.u8(3);
        w.u64((-0.0f64).to_bits());
        assert!(get_value(&mut Reader::new(&w.into_bytes())).is_err());
        let mut w = Writer::new();
        w.u8(5);
        w.str("{ \"a\": 1 }");
        assert_eq!(
            get_value(&mut Reader::new(&w.into_bytes())),
            Err("non-normalized JSON".to_owned())
        );
    }

    #[test]
    fn rejects_huge_counts_without_allocating() {
        let mut w = Writer::new();
        w.u8(FORMAT_VERSION);
        w.u8(KIND_COMMIT);
        w.u8(KIND_VERSION);
        w.u64(1);
        w.u64(1);
        w.u64(1);
        w.u32(u32::MAX);
        assert!(
            decode_record(&w.into_bytes())
                .unwrap_err()
                .contains("exceeds")
        );
    }

    #[test]
    fn rejects_trailing_bytes() {
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::ZERO,
                name: "t".to_owned(),
                columns: vec![],
                primary_key: vec![ColumnId::ZERO],
                primary_key_index: Some(IndexId::ZERO),
                storage: Default::default(),
                evolution: Default::default(),
                constraints: Default::default(),
            }),
        });
        let mut bytes = encode_record(&rec);
        bytes.push(0);
        assert!(decode_record(&bytes).unwrap_err().contains("trailing"));
    }

    /// Value tags 6 (`Decimal`: scale, units), 7 (ADR-0026 decision 7),
    /// (`Date`: days `i32`), 8 (`Timestamp`: micros `i64`), and the data-type encoding (tag,
    /// then precision and scale for `Decimal`); out-of-range values and invalid decimal types
    /// are decode errors.
    #[test]
    fn new_type_golden_bytes() {
        let mut w = Writer::new();
        put_value(&mut w, &Value::decimal(-1_250, 2).unwrap());
        put_value(&mut w, &Value::date_days(-2).unwrap());
        put_value(&mut w, &Value::timestamp_micros(7).unwrap());
        let mut expected = vec![6, 2];
        expected.extend_from_slice(&(-1_250i64).to_le_bytes());
        expected.push(7);
        expected.extend_from_slice(&(-2i32).to_le_bytes());
        expected.push(8);
        expected.extend_from_slice(&7i64.to_le_bytes());
        assert_eq!(w.into_bytes(), expected);
        let mut r = Reader::new(&expected);
        for want in [10, 5, 9] {
            let before = r.remaining();
            let v = get_value(&mut r).unwrap();
            assert_eq!(before - r.remaining(), want);
            assert_eq!(value_len(&v), want);
        }
        let mut r = Reader::new(&expected);
        for _ in 0..3 {
            assert_eq!(skip_value(&mut r), Ok(0));
        }

        let mut w = Writer::new();
        for t in [
            DataType::Int64,
            DataType::Json,
            DataType::decimal(14, 2).unwrap(),
            DataType::Date,
            DataType::Timestamp,
        ] {
            put_data_type(&mut w, t);
        }
        let bytes = w.into_bytes();
        assert_eq!(bytes, [0, 4, 5, 14, 2, 6, 7]);
        let mut r = Reader::new(&bytes);
        let decoded: Vec<_> = (0..5).map(|_| get_data_type(&mut r).unwrap()).collect();
        assert_eq!(decoded[2], DataType::decimal(14, 2).unwrap());
        assert_eq!(decoded[4], DataType::Timestamp);

        let reject = |bytes: &[u8]| {
            let mut r = Reader::new(bytes);
            assert!(get_value(&mut r).is_err(), "{bytes:?}");
            let mut r = Reader::new(bytes);
            assert!(skip_value(&mut r).is_err(), "{bytes:?}");
        };
        let mut above = vec![10, 0];
        above.extend_from_slice(&10i128.pow(38).to_le_bytes());
        reject(&above);
        let mut scale = vec![6, 39];
        scale.extend_from_slice(&1i64.to_le_bytes());
        reject(&scale);
        let mut scale128 = vec![10, 39];
        scale128.extend_from_slice(&10i128.pow(20).to_le_bytes());
        reject(&scale128);
        let mut date = vec![7];
        date.extend_from_slice(&(Date::MAX.days() + 1).to_le_bytes());
        reject(&date);
        let mut ts = vec![8];
        ts.extend_from_slice(&(TimestampMicros::MIN.micros() - 1).to_le_bytes());
        reject(&ts);
        reject(&[10]);
        reject(&[11]);
        for bad in [[5, 0, 0], [5, 39, 2], [5, 4, 5]] {
            assert!(get_data_type(&mut Reader::new(&bad)).is_err(), "{bad:?}");
        }
        assert!(get_data_type(&mut Reader::new(&[12])).is_err());

        // Narrow numerics: Int16 (tag 9 / value tag 14), Int32 (tag 10 / value tag 15),
        // Float32 (tag 11 / value tag 16).
        let mut w = Writer::new();
        for t in [DataType::Int16, DataType::Int32, DataType::Float32] {
            put_data_type(&mut w, t);
        }
        let dt_bytes = w.into_bytes();
        assert_eq!(dt_bytes, [9, 10, 11]);
        let mut r = Reader::new(&dt_bytes);
        assert_eq!(get_data_type(&mut r).unwrap(), DataType::Int16);
        assert_eq!(get_data_type(&mut r).unwrap(), DataType::Int32);
        assert_eq!(get_data_type(&mut r).unwrap(), DataType::Float32);

        let mut w = Writer::new();
        put_value(&mut w, &Value::Int16(-32000));
        put_value(&mut w, &Value::Int32(1_000_000));
        put_value(&mut w, &Value::float32(1.5));
        let val_bytes = w.into_bytes();
        let mut r = Reader::new(&val_bytes);
        assert_eq!(get_value(&mut r).unwrap(), Value::Int16(-32000));
        assert_eq!(get_value(&mut r).unwrap(), Value::Int32(1_000_000));
        assert_eq!(get_value(&mut r).unwrap(), Value::float32(1.5));
        assert!(r.finish().is_ok());
    }

    #[test]
    fn golden_bytes_pin_the_format() {
        let mut w = Writer::new();
        for v in [
            Value::Null,
            Value::Bool(true),
            Value::Int64(-2),
            Value::float(1.5),
            Value::text("é"),
        ] {
            put_value(&mut w, &v);
        }
        put_value(&mut w, &Value::Json(Json::parse("[1]").unwrap()));
        let mut expected = vec![0, 1, 1, 2];
        expected.extend_from_slice(&(-2i64).to_le_bytes());
        expected.push(3);
        expected.extend_from_slice(&1.5f64.to_bits().to_le_bytes());
        expected.extend_from_slice(&[4, 2, 0, 0, 0, 0xc3, 0xa9, 5, 3, 0, 0, 0, b'[', b'1', b']']);
        assert_eq!(w.into_bytes(), expected);

        let commit = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::new(2),
                row_id: RowId::new(3),
                op: MutationOp::Delete,
            }],
        });
        let mut expected = vec![FORMAT_VERSION, 1, 1];
        for n in [7u64, 8, 1] {
            expected.extend_from_slice(&n.to_le_bytes());
        }
        expected.extend_from_slice(&1u32.to_le_bytes());
        expected.extend_from_slice(&2u32.to_le_bytes());
        expected.extend_from_slice(&3u64.to_le_bytes());
        expected.push(1);
        assert_eq!(encode_record(&commit), expected);

        let catalog = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::ZERO,
                name: "t".to_owned(),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                }],
                primary_key: vec![ColumnId::ZERO],
                primary_key_index: Some(IndexId::ZERO),
                storage: Default::default(),
                evolution: Default::default(),
                constraints: Default::default(),
            }),
        });
        let mut expected = vec![FORMAT_VERSION, 2, 1];
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.push(0);
        expected.extend_from_slice(&[
            0, 0, 0, 0, 1, 0, 0, 0, b't', 1, 0, 0, 0, 1, 0, 0, 0, b'k', 4, 1, 1, 0, 0, 1, 0, 0, 0,
            0,
        ]);
        assert_eq!(encode_record(&catalog), expected);
    }

    /// A `CreateTable` with a composite key of new types (ADR-0025) encodes
    /// `key_count: u8`, then the key column ids (`u16` each), in key order; a key count of 0
    /// or above 16 is a decode error.
    #[test]
    fn composite_key_create_table_golden_bytes() {
        let column = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: false,
        };
        let def = TableDef {
            id: TableId::new(1),
            name: "l".to_owned(),
            columns: vec![
                column("d", DataType::Date),
                column("p", DataType::decimal(12, 2).unwrap()),
                column("n", DataType::Int64),
            ],
            primary_key: vec![ColumnId::new(2), ColumnId::ZERO, ColumnId::new(1)],
            primary_key_index: Some(IndexId::new(3)),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        assert_eq!(def.validate(), Ok(()));
        let catalog = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(def.clone()),
        });
        let mut expected = vec![FORMAT_VERSION, 2, 1];
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.push(0);
        let table = [
            1, 0, 0, 0, 1, 0, 0, 0, b'l', 3, 0, 0, 0, // id, name, column count
            1, 0, 0, 0, b'd', 6, 0, // d Date NOT NULL
            1, 0, 0, 0, b'p', 5, 12, 2, 0, // p Decimal(12, 2) NOT NULL
            1, 0, 0, 0, b'n', 0, 0, // n Int64 NOT NULL
            3, 2, 0, 0, 0, 1, 0, // key (n, d, p)
            1, 3, 0, 0, 0, // primary_key_index = Some(IndexId(3))
        ];
        expected.extend_from_slice(&table);
        assert_eq!(encode_record(&catalog), expected);
        assert_eq!(decode_record(&expected), Ok(catalog));
        let key_at = expected.len() - 12;
        for bad in [0u8, 17] {
            let mut bytes = expected[..key_at].to_vec();
            bytes.push(bad);
            bytes.extend(std::iter::repeat_n(0u8, 2 * usize::from(bad)));
            bytes.push(0); // primary_key_index = None
            assert!(
                decode_record(&bytes)
                    .unwrap_err()
                    .contains(&format!("primary key of {bad} columns")),
                "{bad}"
            );
        }
    }

    /// A patch (ADR-0027) is mutation tag 2, `base_ts: u64`,
    /// `count: u32`, then per slot `column: u16` and a value. The e-shop's stock decrement (one
    /// `Int64` slot) is a 36-byte mutation. Non-canonical patches are decode errors.
    #[test]
    fn patch_golden_bytes() {
        let stock = RowMutation {
            table: TableId::new(4),
            row_id: RowId::new(9),
            op: MutationOp::Patch {
                base_ts: Timestamp::new(5),
                slots: vec![(ColumnId::new(6), Value::Int64(-1))],
            },
        };
        let record = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![stock],
        });
        let mut head = vec![FORMAT_VERSION, 1, 1];
        for n in [7u64, 8, 1] {
            head.extend_from_slice(&n.to_le_bytes());
        }
        head.extend_from_slice(&1u32.to_le_bytes());
        let mut mutation = Vec::new();
        mutation.extend_from_slice(&4u32.to_le_bytes());
        mutation.extend_from_slice(&9u64.to_le_bytes());
        mutation.push(2);
        mutation.extend_from_slice(&5u64.to_le_bytes());
        mutation.extend_from_slice(&1u32.to_le_bytes());
        mutation.extend_from_slice(&6u16.to_le_bytes());
        mutation.push(2);
        mutation.extend_from_slice(&(-1i64).to_le_bytes());
        assert_eq!(mutation.len(), 36, "exit 5: the stock decrement's mutation");
        let expected = [head.clone(), mutation].concat();
        assert_eq!(encode_record(&record), expected);
        assert_eq!(decode_record(&expected), Ok(record));
        // Non-canonical: no slots, base_ts 0 or not below commit_ts, unsorted or repeated slots.
        let bad = |base_ts: u64, slots: &[(u16, i64)]| {
            let mut b = head.clone();
            b.extend_from_slice(&4u32.to_le_bytes());
            b.extend_from_slice(&9u64.to_le_bytes());
            b.push(2);
            b.extend_from_slice(&base_ts.to_le_bytes());
            b.extend_from_slice(&u32::try_from(slots.len()).unwrap().to_le_bytes());
            for (c, v) in slots {
                b.extend_from_slice(&c.to_le_bytes());
                b.push(2);
                b.extend_from_slice(&v.to_le_bytes());
            }
            decode_record(&b).unwrap_err()
        };
        assert!(bad(5, &[]).contains("without slots"));
        assert!(bad(0, &[(1, 1)]).contains("base_ts"));
        assert!(bad(7, &[(1, 1)]).contains("base_ts"));
        assert!(bad(9, &[(1, 1)]).contains("base_ts"));
        assert!(bad(5, &[(2, 1), (1, 1)]).contains("strictly ascending"));
        assert!(bad(5, &[(1, 1), (1, 2)]).contains("strictly ascending"));
    }

    /// `AlterTable` change tags 3 (add: table, column as in `put_table_def`, default value),
    /// 4 (rename: table, slot u16, name), 5 (drop: table, slot u16), catalog `kind_version` 1;
    /// an older decoder that knows only tags 0–2 rejects them ("invalid catalog change tag").
    #[test]
    fn alter_table_golden_bytes() {
        let rec = |change| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(3),
                change: CatalogChange::AlterTable {
                    table: TableId::new(1),
                    change,
                },
            })
        };
        let head = |tag: u8| {
            let mut v = vec![FORMAT_VERSION, 2, 1];
            v.extend_from_slice(&2u64.to_le_bytes());
            v.extend_from_slice(&3u64.to_le_bytes());
            v.push(tag);
            v.extend_from_slice(&1u32.to_le_bytes());
            v
        };
        let add = rec(SchemaChange::AddColumn {
            column: ColumnDef {
                name: "c".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            default: Value::Int64(5),
        });
        let mut expected = head(3);
        expected.extend_from_slice(&[1, 0, 0, 0, b'c', 0, 0, 2]);
        expected.extend_from_slice(&5i64.to_le_bytes());
        assert_eq!(encode_record(&add), expected);
        assert_eq!(decode_record(&expected), Ok(add));
        let rename = rec(SchemaChange::RenameColumn {
            column: ColumnId::new(2),
            name: "d".to_owned(),
        });
        let mut expected = head(4);
        expected.extend_from_slice(&[2, 0, 1, 0, 0, 0, b'd']);
        assert_eq!(encode_record(&rename), expected);
        assert_eq!(decode_record(&expected), Ok(rename));
        let drop = rec(SchemaChange::DropColumn {
            column: ColumnId::new(2),
        });
        let mut expected = head(5);
        expected.extend_from_slice(&[2, 0]);
        assert_eq!(encode_record(&drop), expected);
        assert_eq!(decode_record(&expected), Ok(drop));
        let drop_tbl = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::DropTable {
                table: TableId::new(1),
            },
        });
        assert_eq!(encode_record(&drop_tbl), head(9));
        assert_eq!(decode_record(&head(9)), Ok(drop_tbl));
        let idx_failed = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::IndexFailed {
                index: IndexId::new(1),
                reason: "bad".to_owned(),
            },
        });
        let mut expected = head(10);
        expected.extend_from_slice(&[3, 0, 0, 0, b'b', b'a', b'd']);
        assert_eq!(encode_record(&idx_failed), expected);
        assert_eq!(decode_record(&expected), Ok(idx_failed));
        let mut unknown = head(21);
        unknown.extend_from_slice(&[2, 0]);
        assert!(
            decode_record(&unknown)
                .unwrap_err()
                .contains("invalid catalog change tag 21")
        );
    }

    /// Golden bytes of a bitmap `CreateIndex` with one position, seven
    /// positions and banded `Decimal`, `Date` and `Timestamp` positions (written by hand), and
    /// the decoder's structural refusals: a count of 0 or 17 and an unknown value tag in a
    /// bound.
    #[test]
    fn phase_24b_bitmap_positions_golden_bytes() {
        use rizzdb_core::{Bands, BitmapColumn};
        let rec = |columns: Vec<BitmapColumn>| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(3),
                change: CatalogChange::CreateIndex(IndexDef {
                    id: IndexId::new(1),
                    name: "i".to_owned(),
                    table: TableId::new(4),
                    kind: IndexKind::Bitmap { columns },
                }),
            })
        };
        let head = || {
            let mut v = vec![FORMAT_VERSION, 2, 1];
            v.extend_from_slice(&2u64.to_le_bytes());
            v.extend_from_slice(&3u64.to_le_bytes());
            v.push(2); // CreateIndex
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&[1, 0, 0, 0, b'i']);
            v.extend_from_slice(&4u32.to_le_bytes());
            v.push(1); // kind: bitmap
            v
        };
        let round_trip = |record: &Record, expected: &[u8]| {
            assert_eq!(encode_record(record), expected);
            assert_eq!(decode_record(expected).as_ref(), Ok(record));
        };
        // One position: count 1, column 0x0102, band_count 0.
        let one = rec(vec![BitmapColumn::plain(ColumnId::new(0x0102))]);
        let mut expected = head();
        expected.extend_from_slice(&[1, 2, 1, 0]);
        round_trip(&one, &expected);
        // Seven positions, the last banded at [1] (Int64 tag 2).
        let mut seven: Vec<BitmapColumn> = (1..=6)
            .map(|c| BitmapColumn::plain(ColumnId::new(c)))
            .collect();
        seven.push(BitmapColumn {
            column: ColumnId::new(8),
            bands: Some(Bands::from_decoded(vec![Value::Int64(1)]).unwrap()),
        });
        let mut expected = head();
        expected.push(7);
        for c in 1..=6u8 {
            expected.extend_from_slice(&[c, 0, 0]);
        }
        expected.extend_from_slice(&[8, 0, 1, 2]);
        expected.extend_from_slice(&1i64.to_le_bytes());
        round_trip(&rec(seven), &expected);
        // Banded Decimal(14, 2) at [10.00, 20.00], Date at [day 3], Timestamp at [-1 µs].
        let money = |units: i64| Value::decimal(i128::from(units), 2).unwrap();
        let banded = rec(vec![
            BitmapColumn {
                column: ColumnId::new(6),
                bands: Some(Bands::from_decoded(vec![money(1_000), money(2_000)]).unwrap()),
            },
            BitmapColumn {
                column: ColumnId::new(9),
                bands: Some(Bands::from_decoded(vec![Value::date_days(3).unwrap()]).unwrap()),
            },
            BitmapColumn {
                column: ColumnId::new(10),
                bands: Some(
                    Bands::from_decoded(vec![Value::timestamp_micros(-1).unwrap()]).unwrap(),
                ),
            },
        ]);
        let mut expected = head();
        expected.extend_from_slice(&[3, 6, 0, 2]);
        for units in [1_000i64, 2_000] {
            expected.extend_from_slice(&[6, 2]); // Decimal tag, scale
            expected.extend_from_slice(&units.to_le_bytes());
        }
        expected.extend_from_slice(&[9, 0, 1, 7]); // Date tag, days
        expected.extend_from_slice(&3u32.to_le_bytes());
        expected.extend_from_slice(&[10, 0, 1, 8]); // Timestamp tag, micros
        expected.extend_from_slice(&(-1i64).to_le_bytes());
        round_trip(&banded, &expected);
        // Structure: 0 or 17 positions, an unknown tag in a bound.
        for n in [0u8, 17] {
            let mut bad = head();
            bad.push(n);
            bad.extend(std::iter::repeat_n([1u8, 0, 0], usize::from(n)).flatten());
            assert!(
                decode_record(&bad)
                    .unwrap_err()
                    .contains(&format!("a bitmap index of {n} columns")),
                "{n}"
            );
        }
        let mut bad = head();
        bad.extend_from_slice(&[1, 1, 0, 1, 99]);
        assert!(
            decode_record(&bad).unwrap_err().contains("99"),
            "an unknown bound tag"
        );
    }

    /// A bitmap position's bounds that are not strictly ascending
    /// values of one variant fail at decode (the WAL reader's `WalCorrupted`), not at the
    /// catalog's check. A count of 0 is an unbanded position and a count is a `u8`, so an empty
    /// or a 256-entry list cannot be encoded (`Bands::from_decoded`'s own tests cover both).
    #[test]
    fn invalid_band_bounds_fail_at_decode() {
        let bytes = |bounds: &[Value]| {
            let mut w = Writer::new();
            w.u8(FORMAT_VERSION); // format
            w.u8(2); // catalog
            w.u8(1); // kind version
            w.u64(2);
            w.u64(3);
            w.u8(2); // CreateIndex
            w.u32(1);
            w.str("i");
            w.u32(4);
            w.u8(1); // kind: bitmap
            w.u8(1); // one position
            w.u16(0);
            w.u8(u8::try_from(bounds.len()).unwrap());
            for b in bounds {
                put_value(&mut w, b);
            }
            w.into_bytes()
        };
        let ints = |b: &[i64]| b.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>();
        let all: Vec<i64> = (0..255).collect();
        assert!(decode_record(&bytes(&ints(&[1, 2]))).is_ok());
        assert!(decode_record(&bytes(&ints(&all))).is_ok());
        for bad in [
            ints(&[3, 1]),
            ints(&[1, 1]),
            ints(&[1, 5, 5]),
            vec![Value::Int64(1), Value::text("a")],
            vec![Value::Null, Value::Int64(1)],
            vec![Value::Int64(1), Value::date_days(2).unwrap()],
        ] {
            let err = decode_record(&bytes(&bad)).unwrap_err();
            assert!(err.contains("band bounds of column 0"), "{bad:?}: {err}");
        }
    }

    /// Golden bytes of the index kinds and of the three lifecycle changes (tags 6–8,
    /// `u32` id), and refusal of an unknown index kind.
    #[test]
    fn phase_23_catalog_golden_bytes() {
        let rec = |change: CatalogChange| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(3),
                change,
            })
        };
        let head = |tag: u8| {
            let mut v = vec![FORMAT_VERSION, 2, 1];
            v.extend_from_slice(&2u64.to_le_bytes());
            v.extend_from_slice(&3u64.to_le_bytes());
            v.push(tag);
            v
        };
        let index = |kind: IndexKind| IndexDef {
            id: IndexId::new(1),
            name: "i".to_owned(),
            table: TableId::new(4),
            kind,
        };
        let def_head = || {
            let mut v = head(2);
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&[1, 0, 0, 0, b'i']);
            v.extend_from_slice(&4u32.to_le_bytes());
            v
        };
        let bitmap = rec(CatalogChange::CreateIndex(index(IndexKind::Bitmap {
            columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(5))],
        })));
        // Payload format 5+: count 1, column 5, no bands.
        let mut expected = def_head();
        expected.extend_from_slice(&[1, 1, 5, 0, 0]);
        assert_eq!(encode_record(&bitmap), expected);
        assert_eq!(decode_record(&expected), Ok(bitmap));
        let ordered = rec(CatalogChange::CreateIndex(index(IndexKind::Ordered {
            columns: vec![ColumnId::new(2), ColumnId::new(0x0103)],
            desc: vec![false, false],
            unique: true,
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[2, 1, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&ordered), expected);
        assert_eq!(decode_record(&expected), Ok(ordered));
        let ordered_desc = rec(CatalogChange::CreateIndex(index(IndexKind::Ordered {
            columns: vec![ColumnId::new(2), ColumnId::new(0x0103)],
            desc: vec![true, false],
            unique: false,
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[4, 0, 1, 0, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&ordered_desc), expected);
        assert_eq!(decode_record(&expected), Ok(ordered_desc));
        let fulltext = rec(CatalogChange::CreateIndex(index(IndexKind::Fulltext {
            columns: vec![ColumnId::new(2), ColumnId::new(0x0103)],
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[3, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&fulltext), expected);
        assert_eq!(decode_record(&expected), Ok(fulltext));
        let json_bm = rec(CatalogChange::CreateIndex(index(IndexKind::JsonBitmap {
            column: ColumnId::new(0x0104),
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[5, 4, 1]);
        assert_eq!(encode_record(&json_bm), expected);
        assert_eq!(decode_record(&expected), Ok(json_bm));
        let mut bad_kind = def_head();
        bad_kind.extend_from_slice(&[6, 0]);
        assert!(
            decode_record(&bad_kind)
                .unwrap_err()
                .contains("invalid index kind 6")
        );
        for (tag, change) in [
            (
                6,
                CatalogChange::DropIndex {
                    index: IndexId::new(0x0102),
                },
            ),
            (
                8,
                CatalogChange::IndexReady {
                    index: IndexId::new(0x0102),
                },
            ),
        ] {
            let record = rec(change);
            let mut expected = head(tag);
            expected.extend_from_slice(&0x0102u32.to_le_bytes());
            assert_eq!(encode_record(&record), expected);
            assert_eq!(decode_record(&expected), Ok(record));
        }
        let failed = rec(CatalogChange::IndexFailed {
            index: IndexId::new(0x0102),
            reason: "bad crc".to_owned(),
        });
        let mut expected_failed = head(10);
        expected_failed.extend_from_slice(&0x0102u32.to_le_bytes());
        expected_failed.extend_from_slice(&7u32.to_le_bytes());
        expected_failed.extend_from_slice(b"bad crc");
        assert_eq!(encode_record(&failed), expected_failed);
        assert_eq!(decode_record(&expected_failed), Ok(failed));
        // Tags 1 and 7 (removed column projection create/drop, ADR-0035) are invalid in
        // payload format 6 (the WAL's corruption error).
        for tag in [1u8, 7] {
            let mut bytes = head(tag);
            bytes.extend_from_slice(&0x0102u32.to_le_bytes());
            assert_eq!(
                decode_record(&bytes),
                Err(format!(
                    "invalid catalog change tag {tag} (removed column projection, ADR-0035)"
                ))
            );
        }
    }

    /// The payload's format byte is checked first (any value but 6 is an error the
    /// WAL reader never lets through), then the record kind's `kind_version`.
    #[test]
    fn format_byte_and_kind_version() {
        let commit = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        });
        let mut v2 = encode_record(&commit);
        assert_eq!(v2[..3], [FORMAT_VERSION, KIND_COMMIT, KIND_VERSION]);
        for other in [0u8, 1, 2, 3, 4, 5, 6, 7, 9, 255] {
            let mut bytes = v2.clone();
            bytes[0] = other;
            assert_eq!(
                decode_record(&bytes),
                Err(format!("unknown format version {other}"))
            );
        }
        v2[2] = KIND_VERSION + 1;
        assert!(
            decode_record(&v2)
                .unwrap_err()
                .contains("unknown version 2 of record kind 1")
        );
    }

    /// Storage kind in the catalog: an LSM table's `CreateTable` is written with catalog
    /// `kind_version` 2 and its storage byte and round-trips; a reference table's stays
    /// version 1 and byte-identical; a version 1 record decodes as the reference authority; a
    /// version 2 record with a reference byte is accepted, an unknown byte rejected, and
    /// version 2 of a commit record stays unknown. A column-primary table (byte 3) also
    /// round-trips.
    #[test]
    fn create_table_records_the_storage_kind() {
        let def = |storage| TableDef {
            id: TableId::new(4),
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let rec = |storage| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(1),
                catalog_version: CatalogVersion::new(1),
                change: CatalogChange::CreateTable(def(storage)),
            })
        };
        let reference = encode_record(&rec(TableStorage::Reference));
        assert_eq!(reference[2], KIND_VERSION);
        let lsm = encode_record(&rec(TableStorage::Lsm));
        assert_eq!(lsm[2], CATALOG_KIND_VERSION_2);
        assert_eq!(lsm.len(), reference.len() + 1);
        assert_eq!(*lsm.last().unwrap(), 2);
        assert_eq!(&lsm[3..lsm.len() - 1], &reference[3..]);
        assert_eq!(decode_record(&lsm), Ok(rec(TableStorage::Lsm)));
        assert_eq!(decode_record(&reference), Ok(rec(TableStorage::Reference)));
        let mut explicit = lsm.clone();
        *explicit.last_mut().unwrap() = 1;
        assert_eq!(decode_record(&explicit), Ok(rec(TableStorage::Reference)));
        // Tag 3 is a column-primary table and round-trips; 4 is unknown.
        let column = encode_record(&rec(TableStorage::Column));
        assert_eq!(column[2], CATALOG_KIND_VERSION_2);
        assert_eq!(*column.last().unwrap(), 3);
        assert_eq!(decode_record(&column), Ok(rec(TableStorage::Column)));
        *explicit.last_mut().unwrap() = 4;
        assert!(
            decode_record(&explicit)
                .unwrap_err()
                .contains("invalid storage kind 4")
        );
        let mut truncated = lsm.clone();
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
        let mut commit = encode_record(&Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        }));
        commit[2] = CATALOG_KIND_VERSION_2;
        assert!(decode_record(&commit).is_err());
    }

    #[test]
    fn rejects_non_canonical_nan() {
        let mut w = Writer::new();
        w.u8(3);
        w.u64(0x7ff8_0000_0000_0001);
        assert_eq!(
            get_value(&mut Reader::new(&w.into_bytes())),
            Err("non-canonical float".to_owned())
        );
    }

    #[test]
    fn catalog_version_3_constraints_round_trip() {
        let mut constraints = TableConstraints::default();
        constraints
            .default_exprs
            .insert(ColumnId::new(1), "CURRENT_TIMESTAMP".to_owned());
        constraints.checks.push(CheckConstraint {
            name: Some("ck_pos".to_owned()),
            expr: "id > 0".to_owned(),
        });
        constraints.checks.push(CheckConstraint {
            name: None,
            expr: "val >= 0".to_owned(),
        });
        let def = TableDef {
            id: TableId::new(0),
            name: "events".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "ts".to_owned(),
                    data_type: DataType::Timestamp,
                    nullable: false,
                },
                ColumnDef {
                    name: "val".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints,
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_3);
        assert_eq!(decode_record(&bytes).unwrap(), rec);
        // Truncated v3 record fails cleanly.
        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_version_4_foreign_keys_round_trip() {
        let mut constraints = TableConstraints::default();
        constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: Some("orders_user_fkey".to_owned()),
                columns: vec![ColumnId::new(1)],
                parent_table: TableId::new(0),
                parent_columns: vec![ColumnId::ZERO],
                on_delete: rizzdb_core::ForeignKeyAction::Cascade,
                on_update: rizzdb_core::ForeignKeyAction::SetNull,
            });
        constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: None,
                columns: vec![ColumnId::new(1), ColumnId::new(2)],
                parent_table: TableId::new(7),
                parent_columns: vec![ColumnId::ZERO, ColumnId::new(1)],
                on_delete: rizzdb_core::ForeignKeyAction::Restrict,
                on_update: rizzdb_core::ForeignKeyAction::Restrict,
            });
        let def = TableDef {
            id: TableId::new(1),
            name: "orders".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "user_id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
                ColumnDef {
                    name: "org_id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints,
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_4);
        assert_eq!(decode_record(&bytes).unwrap(), rec);
        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_v5_keyless_table_round_trip() {
        let mut constraints = rizzdb_core::TableConstraints::default();
        constraints
            .default_exprs
            .insert(ColumnId::new(1), "'x'".to_owned());
        let def = TableDef {
            id: TableId::new(3),
            name: "events".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "ts".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "tag".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: Vec::new(),
            primary_key_index: None,
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints,
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(4),
            catalog_version: CatalogVersion::new(4),
            change: CatalogChange::CreateTable(def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_5);
        assert_eq!(decode_record(&bytes).unwrap(), rec);
        // Keyless table under an older catalog version byte is refused.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_4;
        assert!(decode_record(&downgraded).is_err());
        let mut truncated = bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_v6_create_table_with_indexes_round_trip() {
        let mut constraints = rizzdb_core::TableConstraints::default();
        constraints
            .default_exprs
            .insert(ColumnId::new(1), "'u'".to_owned());
        constraints.checks.push(CheckConstraint {
            name: Some("c_pos".to_owned()),
            expr: "id > 0".to_owned(),
        });
        constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: Some("fk_parent".to_owned()),
                columns: vec![ColumnId::new(0)],
                parent_table: TableId::new(1),
                parent_columns: vec![ColumnId::new(0)],
                on_delete: rizzdb_core::ForeignKeyAction::Restrict,
                on_update: rizzdb_core::ForeignKeyAction::Cascade,
            });
        let table = TableDef {
            id: TableId::new(2),
            name: "users".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "email".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "handle".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(0)),
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints,
        };
        let indexes = vec![
            IndexDef {
                id: IndexId::new(0),
                name: "users_email_key".to_owned(),
                table: TableId::new(2),
                kind: IndexKind::Ordered {
                    columns: vec![ColumnId::new(1)],
                    desc: vec![false],
                    unique: true,
                },
            },
            IndexDef {
                id: IndexId::new(1),
                name: "users_handle_key".to_owned(),
                table: TableId::new(2),
                kind: IndexKind::Ordered {
                    columns: vec![ColumnId::new(2)],
                    desc: vec![false],
                    unique: true,
                },
            },
        ];
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(7),
            catalog_version: CatalogVersion::new(5),
            change: CatalogChange::CreateTableWithIndexes {
                table: table.clone(),
                indexes: indexes.clone(),
            },
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_6);
        assert_eq!(decode_record(&bytes).unwrap(), rec);

        // Keyless table with unique index also round-trips cleanly under v6.
        let mut keyless_table = table;
        keyless_table.primary_key.clear();
        keyless_table.primary_key_index = None;
        let keyless_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(8),
            catalog_version: CatalogVersion::new(6),
            change: CatalogChange::CreateTableWithIndexes {
                table: keyless_table.clone(),
                indexes: vec![indexes[0].clone()],
            },
        });
        let keyless_bytes = encode_record(&keyless_rec);
        assert_eq!(keyless_bytes[2], CATALOG_KIND_VERSION_6);
        assert_eq!(decode_record(&keyless_bytes).unwrap(), keyless_rec);

        // Empty index list under tag 11 is rejected cleanly.
        let empty_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(9),
            catalog_version: CatalogVersion::new(7),
            change: CatalogChange::CreateTableWithIndexes {
                table: keyless_table,
                indexes: Vec::new(),
            },
        });
        let empty_bytes = encode_record(&empty_rec);
        assert!(decode_record(&empty_bytes).is_err());

        // Older catalog version byte is rejected.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_5;
        assert!(decode_record(&downgraded).is_err());

        // Truncated payload is rejected cleanly.
        let mut truncated = bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_batch_v7_codec_and_rejects_malformed() {
        let new_table = TableDef {
            id: TableId::new(1),
            name: "items".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "code".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(0)),
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let new_idx = IndexDef {
            id: IndexId::new(1),
            name: "items_code_key".to_owned(),
            table: TableId::new(1),
            kind: IndexKind::Ordered {
                columns: vec![ColumnId::new(1)],
                desc: vec![false],
                unique: true,
            },
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(5),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::Batch(vec![
                CatalogChange::DropIndex {
                    index: IndexId::new(0),
                },
                CatalogChange::DropTable {
                    table: TableId::new(0),
                },
                CatalogChange::CreateTable(new_table),
                CatalogChange::CreateIndex(new_idx),
                CatalogChange::IndexReady {
                    index: IndexId::new(1),
                },
            ]),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_7);
        assert_eq!(decode_record(&bytes).unwrap(), rec);

        // Downgraded catalog version byte is rejected.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_6;
        assert!(decode_record(&downgraded).is_err());

        // Empty batch is rejected.
        let empty = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(6),
            catalog_version: CatalogVersion::new(4),
            change: CatalogChange::Batch(Vec::new()),
        });
        assert!(decode_record(&encode_record(&empty)).is_err());

        // Nested batch (tag 12 inside tag 12) is rejected on decode.
        let mut nested = Writer::new();
        nested.u8(FORMAT_VERSION);
        nested.u8(KIND_CATALOG);
        nested.u8(CATALOG_KIND_VERSION_7);
        nested.u64(6);
        nested.u64(4);
        nested.u8(12); // outer Batch
        nested.len(1);
        nested.u8(12); // nested Batch
        nested.len(1);
        nested.u8(9); // DropTable
        nested.u32(0);
        assert!(decode_record(&nested.into_bytes()).is_err());

        // Truncated payload is rejected cleanly.
        let mut truncated = bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn decimal_value_tag_6_and_10_canonical_codec() {
        let narrow = Value::decimal(123_456_789_012_345_678, 4).unwrap();
        let wide = Value::decimal(1_234_567_890_123_456_789_012_345, 5).unwrap();
        let max_units = 10i128.pow(38) - 1;
        let wide_max = Value::decimal(max_units, 10).unwrap();
        let wide_min = Value::decimal(-max_units, 10).unwrap();

        let mut w = Writer::new();
        put_value(&mut w, &narrow);
        let narrow_bytes = w.into_bytes();
        assert_eq!(narrow_bytes[0], 6);
        assert_eq!(narrow_bytes.len(), value_len(&narrow));
        let mut r = Reader::new(&narrow_bytes);
        assert_eq!(get_value(&mut r).unwrap(), narrow);
        let mut r_skip = Reader::new(&narrow_bytes);
        skip_value(&mut r_skip).unwrap();
        assert!(r_skip.finish().is_ok());

        for v in [&wide, &wide_max, &wide_min] {
            let mut w = Writer::new();
            put_value(&mut w, v);
            let bytes = w.into_bytes();
            assert_eq!(bytes[0], 10);
            assert_eq!(bytes.len(), 18);
            assert_eq!(bytes.len(), value_len(v));
            let mut r = Reader::new(&bytes);
            assert_eq!(get_value(&mut r).unwrap(), *v);
            assert!(r.finish().is_ok());
            let mut r_skip = Reader::new(&bytes);
            skip_value(&mut r_skip).unwrap();
            assert!(r_skip.finish().is_ok());
        }

        // Non-canonical tag 10 carrying i64-fitting units must be rejected by both get_value
        // and skip_value to preserve the canonical 1-to-1 bijection.
        let mut bad = Writer::new();
        bad.u8(10);
        bad.u8(2);
        bad.i128(12_345);
        let bad_bytes = bad.into_bytes();
        assert!(get_value(&mut Reader::new(&bad_bytes)).is_err());
        assert!(skip_value(&mut Reader::new(&bad_bytes)).is_err());
    }

    #[test]
    fn catalog_v8_type_bounds_and_add_column_bounded_roundtrip() {
        use rizzdb_core::{ColumnTypeBound, TableConstraints};
        use std::collections::BTreeMap;

        let mut type_bounds = BTreeMap::new();
        type_bounds.insert(ColumnId::new(2), ColumnTypeBound::Varchar(16));
        type_bounds.insert(ColumnId::new(3), ColumnTypeBound::Char(4));

        let table = TableDef {
            id: TableId::new(5),
            name: "bounded".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "s".to_owned(),
                    data_type: DataType::Int16,
                    nullable: false,
                },
                ColumnDef {
                    name: "i".to_owned(),
                    data_type: DataType::Int32,
                    nullable: true,
                },
                ColumnDef {
                    name: "vc".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
                ColumnDef {
                    name: "ch".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(0)),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: TableConstraints {
                default_exprs: BTreeMap::new(),
                checks: Vec::new(),
                foreign_keys: Vec::new(),
                type_bounds,
            },
        };

        // CreateTable with type_bounds emits CATALOG_KIND_VERSION_8 and round-trips.
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(10),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(table.clone()),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&bytes), Ok(rec));

        // CreateTable without type_bounds stays below v8 for backward compatibility.
        let mut plain_table = table.clone();
        plain_table.constraints.type_bounds.clear();
        let plain_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(11),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::CreateTable(plain_table),
        });
        let plain_bytes = encode_record(&plain_rec);
        assert!(plain_bytes[2] < CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&plain_bytes), Ok(plain_rec));

        // CreateTableWithIndexes + Batch carrying type_bounds also round-trip on v8.
        let batch_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(12),
            catalog_version: CatalogVersion::new(4),
            change: CatalogChange::Batch(vec![
                CatalogChange::CreateTableWithIndexes {
                    table: table.clone(),
                    indexes: vec![IndexDef {
                        id: IndexId::new(1),
                        name: "idx_bounded_i".to_owned(),
                        table: TableId::new(5),
                        kind: IndexKind::Ordered {
                            columns: vec![ColumnId::new(1)],
                            desc: vec![false],
                            unique: true,
                        },
                    }],
                },
                CatalogChange::AlterTable {
                    table: TableId::new(5),
                    change: SchemaChange::AddColumnBounded {
                        column: ColumnDef {
                            name: "extra".to_owned(),
                            data_type: DataType::Text,
                            nullable: true,
                        },
                        default: Value::text("ok"),
                        type_bound: ColumnTypeBound::Char(2),
                    },
                },
            ]),
        });
        let batch_bytes = encode_record(&batch_rec);
        assert_eq!(batch_bytes[2], CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&batch_bytes), Ok(batch_rec));

        // Standalone AlterTable(AddColumnBounded) emits v8 and rejects truncated payloads.
        let alter_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(13),
            catalog_version: CatalogVersion::new(5),
            change: CatalogChange::AlterTable {
                table: TableId::new(5),
                change: SchemaChange::AddColumnBounded {
                    column: ColumnDef {
                        name: "code".to_owned(),
                        data_type: DataType::Text,
                        nullable: true,
                    },
                    default: Value::text("ok"),
                    type_bound: ColumnTypeBound::Varchar(8),
                },
            },
        });
        let alter_bytes = encode_record(&alter_rec);
        assert_eq!(alter_bytes[2], CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&alter_bytes), Ok(alter_rec));

        let mut truncated = alter_bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_v9_views_round_trip_and_version_gate() {
        let create_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(20),
            catalog_version: CatalogVersion::new(7),
            change: CatalogChange::CreateView(rizzdb_core::ViewDef {
                name: "v_sales".to_owned(),
                sql: "SELECT id, amount FROM orders".to_owned(),
                columns: vec![
                    ("id".to_owned(), DataType::Int64),
                    (
                        "amount".to_owned(),
                        DataType::Decimal {
                            precision: 10,
                            scale: 2,
                        },
                    ),
                ],
                deps: Vec::new(),
            }),
        });
        let create_bytes = encode_record(&create_rec);
        assert_eq!(create_bytes[2], CATALOG_KIND_VERSION_9);
        assert_eq!(decode_record(&create_bytes), Ok(create_rec.clone()));

        let mut downgraded = create_bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_8;
        assert!(decode_record(&downgraded).is_err());

        let drop_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(21),
            catalog_version: CatalogVersion::new(8),
            change: CatalogChange::DropView {
                name: "v_sales".to_owned(),
            },
        });
        let drop_bytes = encode_record(&drop_rec);
        assert_eq!(drop_bytes[2], CATALOG_KIND_VERSION_9);
        assert_eq!(decode_record(&drop_bytes), Ok(drop_rec));

        let batch_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(22),
            catalog_version: CatalogVersion::new(9),
            change: CatalogChange::Batch(vec![
                CatalogChange::CreateView(rizzdb_core::ViewDef {
                    name: "v_b".to_owned(),
                    sql: "SELECT 1 AS x".to_owned(),
                    columns: vec![("x".to_owned(), DataType::Int64)],
                    deps: Vec::new(),
                }),
                CatalogChange::DropView {
                    name: "v_b".to_owned(),
                },
            ]),
        });
        let batch_bytes = encode_record(&batch_rec);
        assert_eq!(batch_bytes[2], CATALOG_KIND_VERSION_9);
        assert_eq!(decode_record(&batch_bytes), Ok(batch_rec));
    }

    #[test]
    fn catalog_v10_schema_and_sequence_roundtrip_and_version_gate() {
        let seq = rizzdb_core::SequenceDef {
            name: "app.orders_id_seq".to_owned(),
            data_type: DataType::Int64,
            increment: 2,
            min_value: 1,
            max_value: 1_000_000,
            start_value: 10,
            cache: 1,
            cycle: true,
            last_value: 14,
            is_called: true,
            owned_by: Some(("app.orders".to_owned(), "id".to_owned())),
            owned_by_id: None,
            identity: Some(rizzdb_core::IdentityKind::Always),
        };
        let cases = vec![
            CatalogChange::CreateSchema {
                name: "app".to_owned(),
            },
            CatalogChange::DropSchema {
                name: "app".to_owned(),
            },
            CatalogChange::CreateSequence(seq.clone()),
            CatalogChange::AlterSequence(seq.clone()),
            CatalogChange::DropSequence {
                name: "app.orders_id_seq".to_owned(),
            },
            CatalogChange::Batch(vec![
                CatalogChange::CreateSchema {
                    name: "app".to_owned(),
                },
                CatalogChange::CreateSequence(seq),
            ]),
        ];
        for (i, change) in cases.into_iter().enumerate() {
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(30 + i as u64),
                catalog_version: CatalogVersion::new(10 + i as u64),
                change,
            });
            let bytes = encode_record(&rec);
            assert_eq!(bytes[2], CATALOG_KIND_VERSION_10);
            assert_eq!(decode_record(&bytes), Ok(rec));
            let mut downgraded = bytes.clone();
            downgraded[2] = CATALOG_KIND_VERSION_9;
            assert!(
                decode_record(&downgraded).is_err(),
                "downgraded v10 record must fail under v9"
            );
        }
    }

    #[test]
    fn catalog_v11_deps_and_cascade_roundtrip_and_version_gate() {
        let view = rizzdb_core::ViewDef {
            name: "v_deps".to_owned(),
            sql: "SELECT \"t\".\"a\", nextval('s_id') FROM t".to_owned(),
            columns: vec![
                ("a".to_owned(), DataType::Int64),
                ("n".to_owned(), DataType::Int64),
            ],
            deps: vec![
                rizzdb_core::ViewDep::Table {
                    table_id: TableId::new(7),
                    column_id: Some(ColumnId::new(0)),
                },
                rizzdb_core::ViewDep::Table {
                    table_id: TableId::new(7),
                    column_id: None,
                },
                rizzdb_core::ViewDep::View {
                    name: "v_base".to_owned(),
                },
                rizzdb_core::ViewDep::Sequence {
                    name: "s_id".to_owned(),
                },
            ],
        };
        let seq = rizzdb_core::SequenceDef {
            name: "app.orders_id_seq".to_owned(),
            data_type: DataType::Int64,
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            start_value: 1,
            cache: 1,
            cycle: false,
            last_value: 1,
            is_called: false,
            owned_by: Some(("app.orders".to_owned(), "id".to_owned())),
            owned_by_id: Some((TableId::new(11), ColumnId::new(0))),
            identity: None,
        };
        let cases = vec![
            CatalogChange::CreateView(view),
            CatalogChange::CreateSequence(seq.clone()),
            CatalogChange::AlterSequence(seq),
            CatalogChange::AlterTable {
                table: TableId::new(12),
                change: rizzdb_core::SchemaChange::DropForeignKeysReferencing {
                    parent_table: TableId::new(11),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(12),
                change: rizzdb_core::SchemaChange::DropColumnDefault {
                    column: ColumnId::new(1),
                },
            },
        ];
        for (i, change) in cases.into_iter().enumerate() {
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(50 + i as u64),
                catalog_version: CatalogVersion::new(20 + i as u64),
                change,
            });
            let bytes = encode_record(&rec);
            assert_eq!(bytes[2], CATALOG_KIND_VERSION_11);
            assert_eq!(decode_record(&bytes), Ok(rec));
            let mut downgraded = bytes.clone();
            downgraded[2] = CATALOG_KIND_VERSION_10;
            assert!(
                decode_record(&downgraded).is_err(),
                "downgraded v11 record must fail under v10"
            );
        }
    }

    #[test]
    fn append_walked_row_slots_rejects_physical_and_logical_type_mismatches() {
        let cases: &[(&str, Value, DataType)] = &[
            ("text into int64", Value::text("oops"), DataType::Int64),
            ("int64 into text", Value::Int64(42), DataType::Text),
            ("int64 into date", Value::Int64(42), DataType::Date),
            (
                "int64 into timestamp",
                Value::Int64(42),
                DataType::Timestamp,
            ),
            (
                "wrong decimal scale",
                Value::Decimal(rizzdb_core::Decimal::new(123, 3).expect("valid decimal")),
                DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
            ),
            (
                "bytes into text",
                Value::Bytes(vec![1, 2, 3].into()),
                DataType::Text,
            ),
            ("bool into float64", Value::Bool(true), DataType::Float64),
        ];
        for (label, val, expected) in cases {
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(vec![val.clone()]));
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            let mut cols = vec![Column::empty(*expected)];
            let mut missing = Vec::new();
            let res = append_walked_row_slots(&mut r, &[(0, 0)], &mut cols, &mut missing);
            assert!(
                res.is_err(),
                "{label}: expected decode error for mismatched slot type, got Ok"
            );
        }
    }

    #[test]
    fn eval_walked_row_filters_rejects_physical_and_logical_type_mismatches() {
        use std::ops::Bound;

        let cases: &[(&str, Value, DataType, Value)] = &[
            (
                "int64 into text",
                Value::Int64(42),
                DataType::Text,
                Value::text("a"),
            ),
            (
                "int64 into date",
                Value::Int64(42),
                DataType::Date,
                Value::date_ymd(2025, 1, 1).expect("date"),
            ),
            (
                "int64 into timestamp",
                Value::Int64(42),
                DataType::Timestamp,
                Value::timestamp_micros(0).expect("ts"),
            ),
            (
                "int64 into decimal",
                Value::Int64(42),
                DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
                Value::Decimal(rizzdb_core::Decimal::new(100, 2).expect("dec")),
            ),
            (
                "bool into int64",
                Value::Bool(true),
                DataType::Int64,
                Value::Int64(1),
            ),
            (
                "float64 into text",
                Value::float(1.5),
                DataType::Text,
                Value::text("a"),
            ),
            (
                "text into int64",
                Value::text("oops"),
                DataType::Int64,
                Value::Int64(1),
            ),
            (
                "wrong decimal scale",
                Value::Decimal(rizzdb_core::Decimal::new(123, 3).expect("dec")),
                DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
                Value::Decimal(rizzdb_core::Decimal::new(100, 2).expect("dec")),
            ),
        ];
        for (label, val, expected, bound_val) in cases {
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(vec![val.clone()]));
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            let range = rizzdb_core::ValueRange {
                column: rizzdb_core::ColumnId::ZERO,
                lower: Bound::Included(bound_val.clone()),
                upper: Bound::Unbounded,
            };
            let filters = [(
                0usize,
                RowSlotFilter::Range(&range, *expected),
                false,
                &Value::Null,
            )];
            let mut evals = 0u64;
            let res = eval_walked_row_filters(&mut r, &filters, &mut evals);
            assert!(
                res.is_err(),
                "{label}: expected decode error in eval_walked_row_filters, got {res:?}"
            );
        }

        // TextFilter on a non-Text Int64 slot must also return Err instead of false/panic.
        let mut w = Writer::new();
        put_row(&mut w, &Row::new(vec![Value::Int64(7)]));
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        let tf = rizzdb_core::TextFilter::like(rizzdb_core::ColumnId::ZERO, "%a%", false);
        let filters = [(0usize, RowSlotFilter::Text(&tf), false, &Value::Null)];
        let mut evals = 0u64;
        assert!(eval_walked_row_filters(&mut r, &filters, &mut evals).is_err());
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn decoding_bytes_after_a_valid_prefix_never_panics(
            kind in 1u8..=2, tail in prop::collection::vec(any::<u8>(), 0..300)
        ) {
            let mut bytes = vec![FORMAT_VERSION, kind, KIND_VERSION];
            bytes.extend_from_slice(&tail);
            let _ = decode_record(&bytes);
        }
    }
}
