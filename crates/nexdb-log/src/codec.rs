//! Deterministic little-endian binary encoding (Phase 1 spec, "Records and codec").
//!
//! Decoding is total: malformed input returns an error, never panics, and never allocates more
//! than the input length allows.

use std::sync::Arc;

use nexdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Date, Decimal, F64, IndexDef, IndexId,
    IndexKind, Json, MAX_KEY_COLUMNS, ProjectionDef, ProjectionId, Row, RowId, SchemaChange,
    TableDef, TableId, TableStorage, Timestamp, TimestampMicros, TxnId, Value,
};

use crate::record::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};

/// Record payload format version written by this binary (Phase 9 spec, "Payload"; format 3:
/// Phase 22, ADR 0025; format 4: Phase 23, ADR 0029/0030; format 5: Phase 24b, ADR 0033, a
/// bitmap `CreateIndex` with positions and bands). It is the payload format of WAL segment
/// format 6.
pub const FORMAT_VERSION: u8 = 5;
/// The payload format of Phase 23 (WAL segment format 5): written only by the test fixtures,
/// never read ([`decode_record`] refuses it, decision D2).
pub const PAYLOAD_FORMAT_4: u8 = 4;
/// The payload format of Phase 22 (WAL segment format 4): written only by the test fixtures,
/// never read ([`decode_record`] refuses it, decision D2).
pub const PAYLOAD_FORMAT_3: u8 = 3;
/// The payload format before Phase 22 (WAL segment formats 2 and 3): written only by the test
/// fixtures, never read ([`decode_record`] refuses it, decision D2).
pub const PAYLOAD_FORMAT_2: u8 = 2;
/// The P0 payload format: no `kind_version` byte. Written only by the test fixtures, never
/// read (Phase 19, decision D2: [`decode_record`] refuses it).
pub const FORMAT_1: u8 = 1;
/// Version of the record kinds' field layout, after the kind byte from format 2 on.
pub const KIND_VERSION: u8 = 1;
/// Version 2 of the catalog record kind (Phase 13b, "Storage kind in the catalog"): a
/// `CreateTable` is followed by its storage kind (`1` reference, `2` LSM). Written only for a
/// table stored as an LSM tree, so a database without LSM tables stays byte-identical to 13a's
/// (decided by agent judgment (delegated 2026-11-02)); the other catalog changes keep version 1
/// and decode under either version.
pub const CATALOG_KIND_VERSION_2: u8 = 2;
/// Record kind tag of a commit record.
pub const KIND_COMMIT: u8 = 1;
/// Record kind tag of a catalog record.
pub const KIND_CATALOG: u8 = 2;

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

    /// The encoded bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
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
    /// Writes an `i64`.
    pub fn i64(&mut self, v: i64) {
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
    pub fn bytes(&mut self, n: usize) -> DecodeResult<&'a [u8]> {
        if n > self.remaining() {
            return Err("unexpected end of input".to_owned());
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn array<const N: usize>(&mut self) -> DecodeResult<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.bytes(N)?);
        Ok(out)
    }

    /// Reads a byte.
    pub fn u8(&mut self) -> DecodeResult<u8> {
        Ok(self.array::<1>()?[0])
    }
    /// Reads a `u16`.
    pub fn u16(&mut self) -> DecodeResult<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    /// Reads a `u32`.
    pub fn u32(&mut self) -> DecodeResult<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    /// Reads a `u64`.
    pub fn u64(&mut self) -> DecodeResult<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    /// Reads an `i64`.
    pub fn i64(&mut self) -> DecodeResult<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    /// Reads a count of items that each occupy at least `min_size` bytes, rejecting counts the
    /// remaining input cannot hold.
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
        Value::Decimal(d) => {
            w.u8(6);
            w.u8(d.scale());
            w.i64(d.units());
        }
        Value::Date(d) => {
            w.u8(7);
            w.u32(u32::from_le_bytes(d.days().to_le_bytes()));
        }
        Value::Timestamp(t) => {
            w.u8(8);
            w.i64(t.micros());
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
            Value::decimal(r.i64()?, scale).map_err(|e| e.to_string())?
        }
        7 => Value::date_days(get_days(r)?).map_err(|e| e.to_string())?,
        8 => Value::timestamp_micros(r.i64()?).map_err(|e| e.to_string())?,
        t => return Err(format!("invalid value tag {t}")),
    })
}

/// Encodes a row.
pub fn put_row(w: &mut Writer, row: &Row) {
    w.len(row.values().len());
    for v in row.values() {
        put_value(w, v);
    }
}

/// The length [`put_value`] writes for `v`, without encoding it.
pub fn value_len(v: &Value) -> usize {
    1 + match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int64(_) | Value::Float64(_) => 8,
        Value::Text(s) => 4 + s.len(),
        Value::Json(j) => 4 + j.as_str().len(),
        Value::Decimal(_) => 9,
        Value::Date(_) => 4,
        Value::Timestamp(_) => 8,
    }
}

/// The length [`put_row`] writes for `row`, without encoding it (Phase 10: retained and live
/// bytes are measured in encoded sizes).
pub fn row_len(row: &Row) -> usize {
    4 + row.values().iter().map(value_len).sum::<usize>()
}

/// Decodes a row.
pub fn get_row(r: &mut Reader<'_>) -> DecodeResult<Row> {
    let n = r.count(1)?;
    let values = (0..n)
        .map(|_| get_value(r))
        .collect::<DecodeResult<Vec<_>>>()?;
    Ok(Row::new(values))
}

/// Heap bytes of an `Arc<str>` of `len` bytes (counts, then the bytes, padded to 8): what a
/// decoded text or JSON value holds outside its slot.
pub fn arc_str_heap(len: usize) -> usize {
    (16 + len).next_multiple_of(8)
}

/// Walks one encoded value without allocating (Phase 21, lazy blocks): the tag, the lengths
/// and the fixed-size parts are checked as [`get_value`] checks them (canonical floats
/// included); text is not checked for UTF-8 and JSON is not parsed. Returns the heap bytes
/// the decoded value holds outside its slot (an `Arc<str>` per text and JSON value: exact,
/// since stored JSON is normalized).
///
/// # Errors
///
/// The framing rule that failed.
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
        4 | 5 => {
            let n = r.count(1)?;
            r.bytes(n)?;
            arc_str_heap(n)
        }
        6 => {
            let scale = r.u8()?;
            Decimal::new(r.i64()?, scale).map_err(|e| e.to_string())?;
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
    for _ in 0..n {
        heap += skip_value(r)?;
    }
    Ok((n, heap))
}

/// Decodes the values of `slots` of one encoded row, skipping the others without allocating
/// (Phase 21, projected decode): `out[i]` is slot `slots[i]`'s value, `None` for a slot the
/// stored row does not have (stored under an older definition). Decoded values get
/// [`get_value`]'s full checks; the whole row's framing is checked.
///
/// # Errors
///
/// The rule that failed.
pub fn get_row_slots(r: &mut Reader<'_>, slots: &[usize]) -> DecodeResult<Vec<Option<Value>>> {
    let n = r.count(1)?;
    let mut out = vec![None; slots.len()];
    for slot in 0..n {
        if slots.contains(&slot) {
            let v = get_value(r)?;
            for (o, s) in out.iter_mut().zip(slots) {
                if *s == slot {
                    *o = Some(v.clone());
                }
            }
        } else {
            skip_value(r)?;
        }
    }
    Ok(out)
}

/// Encodes a row id: its sequence, 8 bytes (ADR 0025 decision 5).
pub fn put_row_id(w: &mut Writer, id: RowId) {
    w.u64(id.sequence);
}

/// Decodes a row id ([`put_row_id`]).
pub fn get_row_id(r: &mut Reader<'_>) -> DecodeResult<RowId> {
    Ok(RowId::new(r.u64()?))
}

/// The data-type tag of `Decimal`, after which [`put_data_type`] writes precision and scale.
pub const DECIMAL_TYPE_TAG: u8 = 5;

/// Encodes a data type (catalog records, the Phase 14 index files): a tag (0 `Int64`,
/// 1 `Float64`, 2 `Bool`, 3 `Text`, 4 `Json`, 5 `Decimal` followed by `precision: u8` and
/// `scale: u8`, 6 `Date`, 7 `Timestamp`; ADR 0026 decision 7).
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
    }
}

/// Decodes a data type ([`put_data_type`]).
///
/// # Errors
///
/// An unknown tag, or a decimal outside `1 ≤ precision ≤ 18`, `scale ≤ precision`.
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
        t => return Err(format!("invalid data type tag {t}")),
    })
}

/// The one-byte tag of a P0 data type in projection segment files ([`put_data_type`]'s tags
/// 0–4; projections hold only the five P0 types, ADR 0026 decision 6).
///
/// # Panics
///
/// Panics for any other type (a projection definition refuses them).
pub fn p0_type_tag(t: DataType) -> u8 {
    assert!(t.is_projectable(), "{t:?} is not a projection type");
    let mut w = Writer::new();
    put_data_type(&mut w, t);
    w.into_bytes()[0]
}

/// The P0 data type of a one-byte projection-file tag ([`p0_type_tag`]).
///
/// # Errors
///
/// An unknown tag or the tag of a non-P0 type.
pub fn p0_type_from_tag(tag: u8) -> DecodeResult<DataType> {
    let t = get_data_type(&mut Reader::new(&[tag]))?;
    if t.is_projectable() {
        Ok(t)
    } else {
        Err(format!("data type tag {tag} is not a projection type"))
    }
}

/// The catalog record's tag of a storage kind.
fn storage_tag(storage: TableStorage) -> u8 {
    match storage {
        TableStorage::Reference => 1,
        TableStorage::Lsm => 2,
        TableStorage::Column => 3,
    }
}

/// Decodes a patch's body (after its tag 2, ADR 0027): `base_ts: u64`, `count: u32 ≥ 1`, then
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
/// record carries). Phase 22 (ADR 0025): the primary key is `key_count: u8` (1–16), then the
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
    if !(1..=MAX_KEY_COLUMNS).contains(&key_count) {
        return Err(format!("primary key of {key_count} columns (1 to 16)"));
    }
    let primary_key = (0..key_count)
        .map(|_| r.u16().map(ColumnId::new))
        .collect::<DecodeResult<_>>()?;
    Ok(TableDef {
        id,
        name,
        columns,
        primary_key,
        storage: Default::default(),
        evolution: Default::default(),
    })
}

/// Encodes a projection definition.
pub fn put_projection_def(w: &mut Writer, def: &ProjectionDef) {
    w.u32(def.id.get());
    w.str(&def.name);
    w.u32(def.table.get());
    w.len(def.columns.len());
    for c in &def.columns {
        w.u16(c.get());
    }
}

/// Decodes a projection definition (structure only).
pub fn get_projection_def(r: &mut Reader<'_>) -> DecodeResult<ProjectionDef> {
    let id = ProjectionId::new(r.u32()?);
    let name = r.str()?;
    let table = TableId::new(r.u32()?);
    let n = r.count(2)?;
    let columns = (0..n)
        .map(|_| r.u16().map(ColumnId::new))
        .collect::<DecodeResult<Vec<_>>>()?;
    Ok(ProjectionDef {
        id,
        name,
        table,
        columns,
    })
}

/// Encodes an index definition.
pub fn put_index_def(w: &mut Writer, def: &IndexDef) {
    w.u32(def.id.get());
    w.str(&def.name);
    w.u32(def.table.get());
    // Phase 23 (payload format 4): the kind tag, then the kind's columns.
    match &def.kind {
        IndexKind::Bitmap { columns } => {
            // Phase 24b (payload format 5): `count u8`, then per position `column u16 |
            // band_count u8 (0: unbanded) | band_count × value`.
            w.u8(1);
            w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            for p in columns {
                w.u16(p.column.get());
                let bounds = p.bands.as_ref().map_or(&[][..], nexdb_core::Bands::bounds);
                w.u8(u8::try_from(bounds.len()).expect("at most 255 bounds"));
                for b in bounds {
                    put_value(w, b);
                }
            }
        }
        IndexKind::Ordered { columns, unique } => {
            w.u8(2);
            w.u8(u8::from(*unique));
            w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            for c in columns {
                w.u16(c.get());
            }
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
                IndexKind::Ordered { columns, unique }
            }
            t => return Err(format!("invalid index kind {t}")),
        },
    })
}

/// The positions of a bitmap `CreateIndex` (structure only: 1 to 16 positions, value tags; the
/// catalog checks columns, types and bounds, Phase 24b).
fn get_bitmap_columns(r: &mut Reader<'_>) -> DecodeResult<Vec<nexdb_core::BitmapColumn>> {
    let n = r.u8()?;
    if n == 0 || usize::from(n) > nexdb_core::MAX_BITMAP_COLUMNS {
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
                Some(nexdb_core::Bands::decoded(bounds))
            };
            Ok(nexdb_core::BitmapColumn { column, bands })
        })
        .collect()
}

/// Encodes a record payload (without framing) in [`FORMAT_VERSION`].
pub fn encode_record(record: &Record) -> Vec<u8> {
    encode_record_as(record, FORMAT_VERSION)
}

/// Encodes a record payload in `format`. Format 1 is written only by tests (the P0 writer
/// kept for compatibility tests). The older formats 2 to 4 are written only by the format-gate
/// fixtures, with this binary's layout of every record kind (a bitmap `CreateIndex` in payload
/// format 5's positions layout, for instance): those payloads are never decoded, only refused
/// by their format byte (decision D2), so their layouts are not kept (review of items 2–3).
pub(crate) fn encode_record_as(record: &Record, format: u8) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(format);
    let kind_version = |w: &mut Writer, version: u8| {
        if format != FORMAT_1 {
            w.u8(version);
        }
    };
    match record {
        Record::Commit(c) => {
            w.u8(KIND_COMMIT);
            kind_version(&mut w, KIND_VERSION);
            w.u64(c.commit_ts.get());
            w.u64(c.txn_id.get());
            w.u64(c.catalog_version.get());
            w.len(c.mutations.len());
            for m in &c.mutations {
                w.u32(m.table.get());
                put_row_id(&mut w, m.row_id);
                match &m.op {
                    MutationOp::Put(row) => {
                        w.u8(0);
                        put_row(&mut w, row);
                    }
                    MutationOp::Delete => w.u8(1),
                    MutationOp::Patch { base_ts, slots } => {
                        w.u8(2);
                        w.u64(base_ts.get());
                        w.len(slots.len());
                        for (c, v) in slots {
                            w.u16(c.get());
                            put_value(&mut w, v);
                        }
                    }
                }
            }
        }
        Record::Catalog(c) => {
            w.u8(KIND_CATALOG);
            let lsm = format != FORMAT_1
                && matches!(&c.change, CatalogChange::CreateTable(d) if d.storage.is_lsm());
            kind_version(
                &mut w,
                if lsm {
                    CATALOG_KIND_VERSION_2
                } else {
                    KIND_VERSION
                },
            );
            w.u64(c.commit_ts.get());
            w.u64(c.catalog_version.get());
            match &c.change {
                CatalogChange::CreateTable(def) => {
                    w.u8(0);
                    put_table_def(&mut w, def);
                    if lsm {
                        w.u8(storage_tag(def.storage));
                    }
                }
                CatalogChange::CreateProjection(def) => {
                    w.u8(1);
                    put_projection_def(&mut w, def);
                }
                CatalogChange::CreateIndex(def) => {
                    w.u8(2);
                    put_index_def(&mut w, def);
                }
                CatalogChange::AlterTable { table, change } => match change {
                    SchemaChange::AddColumn { column, default } => {
                        w.u8(3);
                        w.u32(table.get());
                        w.str(&column.name);
                        put_data_type(&mut w, column.data_type);
                        w.u8(u8::from(column.nullable));
                        put_value(&mut w, default);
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
                },
                CatalogChange::DropIndex { index } => {
                    w.u8(6);
                    w.u32(index.get());
                }
                CatalogChange::DropProjection { projection } => {
                    w.u8(7);
                    w.u32(projection.get());
                }
                CatalogChange::IndexReady { index } => {
                    w.u8(8);
                    w.u32(index.get());
                }
            }
        }
    }
    w.into_bytes()
}

/// Decodes a record payload of a segment in `expected_format`; the whole input must be
/// consumed. A payload of the other format, or an unknown `kind_version`, is an error, and so
/// is any format 1 (P0), format 2 (before Phase 22), format 3 (before Phase 23) or format 4
/// (before Phase 24b) payload: they are no longer read (Phases 19, 22, 23 and 24b, decision
/// D2).
pub fn decode_record(data: &[u8], expected_format: u8) -> DecodeResult<Record> {
    let mut r = Reader::new(data);
    let version = r.u8()?;
    if version == FORMAT_1 || expected_format == FORMAT_1 {
        return Err("payload format 1 (P0) is no longer read".to_owned());
    }
    if version == PAYLOAD_FORMAT_2 || expected_format == PAYLOAD_FORMAT_2 {
        return Err("payload format 2 (before Phase 22) is no longer read".to_owned());
    }
    if version == PAYLOAD_FORMAT_3 || expected_format == PAYLOAD_FORMAT_3 {
        return Err("payload format 3 (before Phase 23) is no longer read".to_owned());
    }
    if version == PAYLOAD_FORMAT_4 || expected_format == PAYLOAD_FORMAT_4 {
        return Err("payload format 4 (before Phase 24b) is no longer read".to_owned());
    }
    if version != FORMAT_VERSION {
        return Err(format!("unknown format version {version}"));
    }
    if version != expected_format {
        return Err(format!(
            "payload format {version} in a format {expected_format} segment"
        ));
    }
    let kind = r.u8()?;
    let kind_version = r.u8()?;
    let known = kind_version == KIND_VERSION
        || (kind == KIND_CATALOG && kind_version == CATALOG_KIND_VERSION_2);
    if !known {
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
            let change = match r.u8()? {
                0 => {
                    let mut def = get_table_def(&mut r)?;
                    if kind_version == CATALOG_KIND_VERSION_2 {
                        def.storage = match r.u8()? {
                            1 => TableStorage::Reference,
                            2 => TableStorage::Lsm,
                            3 => TableStorage::Column,
                            t => return Err(format!("invalid storage kind {t}")),
                        };
                    }
                    CatalogChange::CreateTable(def)
                }
                1 => CatalogChange::CreateProjection(get_projection_def(&mut r)?),
                2 => CatalogChange::CreateIndex(get_index_def(&mut r)?),
                // Phase 16: ALTER TABLE (structure only; `validate_meta` checks the change).
                3 => {
                    let table = TableId::new(r.u32()?);
                    let name = r.str()?;
                    let data_type = get_data_type(&mut r)?;
                    let nullable = r.bool()?;
                    let default = get_value(&mut r)?;
                    CatalogChange::AlterTable {
                        table,
                        change: SchemaChange::AddColumn {
                            column: ColumnDef {
                                name,
                                data_type,
                                nullable,
                            },
                            default,
                        },
                    }
                }
                4 => CatalogChange::AlterTable {
                    table: TableId::new(r.u32()?),
                    change: SchemaChange::RenameColumn {
                        column: ColumnId::new(r.u16()?),
                        name: r.str()?,
                    },
                },
                5 => CatalogChange::AlterTable {
                    table: TableId::new(r.u32()?),
                    change: SchemaChange::DropColumn {
                        column: ColumnId::new(r.u16()?),
                    },
                },
                // Phase 23 (ADR 0030): drops and readiness (structure only; `validate_meta`
                // checks them).
                6 => CatalogChange::DropIndex {
                    index: IndexId::new(r.u32()?),
                },
                7 => CatalogChange::DropProjection {
                    projection: ProjectionId::new(r.u32()?),
                },
                8 => CatalogChange::IndexReady {
                    index: IndexId::new(r.u32()?),
                },
                t => return Err(format!("invalid catalog change tag {t}")),
            };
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
                -999_999_999_999_999_999i64..=999_999_999_999_999_999,
                0u8..=18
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
            (1u8..=18, 0u8..=18).prop_map(|(p, s)| DataType::decimal(p, s.min(p)).unwrap()),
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
        )
            .prop_map(|(id, name, columns, primary_key)| TableDef {
                id: TableId::new(id),
                name,
                columns,
                primary_key,
                storage: Default::default(),
                evolution: Default::default(),
            })
    }

    /// A mutation of a record at `commit_ts`: a put, a delete or (Phase 22) a canonical patch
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
            (
                any::<u64>(),
                any::<u64>(),
                any::<u32>(),
                "[a-z]{0,4}",
                any::<u32>(),
                prop::collection::vec(any::<u16>(), 0..4)
            )
                .prop_map(|(ts, cv, id, name, table, cols)| Record::Catalog(
                    CatalogRecord {
                        commit_ts: Timestamp::new(ts),
                        catalog_version: CatalogVersion::new(cv),
                        change: CatalogChange::CreateProjection(ProjectionDef {
                            id: ProjectionId::new(id),
                            name,
                            table: TableId::new(table),
                            columns: cols.into_iter().map(ColumnId::new).collect(),
                        }),
                    }
                )),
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
            // Phase 23: readiness and drops.
            (any::<u64>(), any::<u64>(), any::<u32>(), 0u8..3).prop_map(|(ts, cv, id, kind)| {
                Record::Catalog(CatalogRecord {
                    commit_ts: Timestamp::new(ts),
                    catalog_version: CatalogVersion::new(cv),
                    change: match kind {
                        0 => CatalogChange::DropIndex {
                            index: IndexId::new(id),
                        },
                        1 => CatalogChange::DropProjection {
                            projection: ProjectionId::new(id),
                        },
                        _ => CatalogChange::IndexReady {
                            index: IndexId::new(id),
                        },
                    },
                })
            }),
            // Phase 16: the three schema changes.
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

    /// Phase 23: both index kinds (an ordered index with 0–16 columns: the codec checks
    /// structure only).
    pub fn index_kind() -> impl Strategy<Value = IndexKind> {
        prop_oneof![
            // Phase 24b: 1–16 positions, each unbanded or with 1–3 tagged bounds (the codec
            // checks structure only).
            prop::collection::vec(
                (
                    any::<u16>(),
                    prop::option::of(prop::collection::vec(value(), 1..=3))
                ),
                1..=16
            )
            .prop_map(|ps| IndexKind::Bitmap {
                columns: ps
                    .into_iter()
                    .map(|(c, bounds)| nexdb_core::BitmapColumn {
                        column: ColumnId::new(c),
                        bands: bounds.map(nexdb_core::Bands::decoded),
                    })
                    .collect(),
            }),
            (prop::collection::vec(any::<u16>(), 0..=16), any::<bool>()).prop_map(
                |(cols, unique)| IndexKind::Ordered {
                    columns: cols.into_iter().map(ColumnId::new).collect(),
                    unique,
                }
            ),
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
        #![proptest_config(nexdb_model::seed::proptest_config())]

        #[test]
        fn row_len_is_the_encoded_length(values in prop::collection::vec(value(), 0..6)) {
            let row = Row::new(values);
            let mut w = Writer::new();
            put_row(&mut w, &row);
            prop_assert_eq!(row_len(&row), w.into_bytes().len());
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
            prop_assert_eq!(decode_record(&bytes, FORMAT_VERSION).unwrap(), rec.clone());
            let v1 = encode_record_as(&rec, FORMAT_1);
            prop_assert_eq!((v1[0], v1[1]), (FORMAT_1, bytes[1]));
            prop_assert_eq!(&v1[2..], &bytes[3..], "format 2 adds only the kind_version byte");
            // Phase 19: a format 1 payload is no longer read.
            prop_assert!(decode_record(&v1, FORMAT_1).is_err());
            // A payload of the other format is rejected in both directions.
            prop_assert!(decode_record(&bytes, FORMAT_1).is_err());
            prop_assert!(decode_record(&v1, FORMAT_VERSION).is_err());
        }

        #[test]
        fn decoding_arbitrary_bytes_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
            let _ = decode_record(&bytes, FORMAT_1);
            let _ = decode_record(&bytes, FORMAT_VERSION);
            let _ = get_table_def(&mut Reader::new(&bytes));
        }

        #[test]
        fn decoding_mutated_records_never_panics(
            rec in record(), v1 in any::<bool>(), pos in any::<usize>(), byte in any::<u8>()
        ) {
            let format = if v1 { FORMAT_1 } else { FORMAT_VERSION };
            let mut bytes = encode_record_as(&rec, format);
            if !bytes.is_empty() {
                let i = pos % bytes.len();
                bytes[i] = byte;
                let _ = decode_record(&bytes, format);
                bytes.truncate(i);
                let _ = decode_record(&bytes, format);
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
            decode_record(&w.into_bytes(), FORMAT_VERSION)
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
                storage: Default::default(),
                evolution: Default::default(),
            }),
        });
        let mut bytes = encode_record(&rec);
        bytes.push(0);
        assert!(
            decode_record(&bytes, FORMAT_VERSION)
                .unwrap_err()
                .contains("trailing")
        );
    }

    /// Phase 22 item 3 (ADR 0026 decision 7): value tags 6 (`Decimal`: scale, units), 7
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
        assert_eq!(p0_type_tag(DataType::Json), 4);
        assert_eq!(p0_type_from_tag(3), Ok(DataType::Text));
        assert!(
            p0_type_from_tag(6).is_err(),
            "Date is not a projection type"
        );

        let reject = |bytes: &[u8]| {
            let mut r = Reader::new(bytes);
            assert!(get_value(&mut r).is_err(), "{bytes:?}");
            let mut r = Reader::new(bytes);
            assert!(skip_value(&mut r).is_err(), "{bytes:?}");
        };
        let mut above = vec![6, 0];
        above.extend_from_slice(&1_000_000_000_000_000_000i64.to_le_bytes());
        reject(&above);
        let mut scale = vec![6, 19];
        scale.extend_from_slice(&1i64.to_le_bytes());
        reject(&scale);
        let mut date = vec![7];
        date.extend_from_slice(&(Date::MAX.days() + 1).to_le_bytes());
        reject(&date);
        let mut ts = vec![8];
        ts.extend_from_slice(&(TimestampMicros::MIN.micros() - 1).to_le_bytes());
        reject(&ts);
        reject(&[9]);
        for bad in [[5, 0, 0], [5, 19, 2], [5, 4, 5]] {
            assert!(get_data_type(&mut Reader::new(&bad)).is_err(), "{bad:?}");
        }
        assert!(get_data_type(&mut Reader::new(&[8])).is_err());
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
        let mut expected = vec![5, 1, 1];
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
                storage: Default::default(),
                evolution: Default::default(),
            }),
        });
        let mut expected = vec![5, 2, 1];
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.push(0);
        expected.extend_from_slice(&[
            0, 0, 0, 0, 1, 0, 0, 0, b't', 1, 0, 0, 0, 1, 0, 0, 0, b'k', 4, 1, 1, 0, 0,
        ]);
        assert_eq!(encode_record(&catalog), expected);
    }

    /// Phase 22 item 7a (ADR 0025): a `CreateTable` with a composite key of new types encodes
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
            storage: Default::default(),
            evolution: Default::default(),
        };
        assert_eq!(def.validate(), Ok(()));
        let catalog = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(def.clone()),
        });
        let mut expected = vec![5, 2, 1];
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.push(0);
        let table = [
            1, 0, 0, 0, 1, 0, 0, 0, b'l', 3, 0, 0, 0, // id, name, column count
            1, 0, 0, 0, b'd', 6, 0, // d Date NOT NULL
            1, 0, 0, 0, b'p', 5, 12, 2, 0, // p Decimal(12, 2) NOT NULL
            1, 0, 0, 0, b'n', 0, 0, // n Int64 NOT NULL
            3, 2, 0, 0, 0, 1, 0, // key (n, d, p)
        ];
        expected.extend_from_slice(&table);
        assert_eq!(encode_record(&catalog), expected);
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(catalog));
        let key_at = expected.len() - 7;
        for bad in [0u8, 17] {
            let mut bytes = expected[..key_at].to_vec();
            bytes.push(bad);
            bytes.extend(std::iter::repeat_n(0u8, 2 * usize::from(bad)));
            assert!(
                decode_record(&bytes, FORMAT_VERSION)
                    .unwrap_err()
                    .contains(&format!("primary key of {bad} columns")),
                "{bad}"
            );
        }
    }

    /// Phase 22 item 8a (ADR 0027; exit 5): a patch is mutation tag 2, `base_ts: u64`,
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
        let mut head = vec![5, 1, 1];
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
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(record));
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
            decode_record(&b, FORMAT_VERSION).unwrap_err()
        };
        assert!(bad(5, &[]).contains("without slots"));
        assert!(bad(0, &[(1, 1)]).contains("base_ts"));
        assert!(bad(7, &[(1, 1)]).contains("base_ts"));
        assert!(bad(9, &[(1, 1)]).contains("base_ts"));
        assert!(bad(5, &[(2, 1), (1, 1)]).contains("strictly ascending"));
        assert!(bad(5, &[(1, 1), (1, 2)]).contains("strictly ascending"));
    }

    /// Phase 16: `AlterTable` change tags 3 (add: table, column as in `put_table_def`,
    /// default value), 4 (rename: table, slot u16, name), 5 (drop: table, slot u16), catalog
    /// `kind_version` 1; a Phase 15 decoder, which knows tags 0–2, rejects them ("invalid
    /// catalog change tag").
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
            let mut v = vec![5, 2, 1];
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
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(add));
        let rename = rec(SchemaChange::RenameColumn {
            column: ColumnId::new(2),
            name: "d".to_owned(),
        });
        let mut expected = head(4);
        expected.extend_from_slice(&[2, 0, 1, 0, 0, 0, b'd']);
        assert_eq!(encode_record(&rename), expected);
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(rename));
        let drop = rec(SchemaChange::DropColumn {
            column: ColumnId::new(2),
        });
        let mut expected = head(5);
        expected.extend_from_slice(&[2, 0]);
        assert_eq!(encode_record(&drop), expected);
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(drop));
        let mut unknown = head(9);
        unknown.extend_from_slice(&[2, 0]);
        assert!(
            decode_record(&unknown, FORMAT_VERSION)
                .unwrap_err()
                .contains("invalid catalog change tag 9")
        );
    }

    /// Phase 24b (exit 4): golden bytes of a bitmap `CreateIndex` with one position, seven
    /// positions and banded `Decimal`, `Date` and `Timestamp` positions (written by hand), and
    /// the decoder's structural refusals: a count of 0 or 17 and an unknown value tag in a
    /// bound.
    #[test]
    fn phase_24b_bitmap_positions_golden_bytes() {
        use nexdb_core::{Bands, BitmapColumn};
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
            let mut v = vec![5, 2, 1];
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
            assert_eq!(decode_record(expected, FORMAT_VERSION).as_ref(), Ok(record));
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
            bands: Some(Bands::decoded(vec![Value::Int64(1)])),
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
        let money = |units: i64| Value::decimal(units, 2).unwrap();
        let banded = rec(vec![
            BitmapColumn {
                column: ColumnId::new(6),
                bands: Some(Bands::decoded(vec![money(1_000), money(2_000)])),
            },
            BitmapColumn {
                column: ColumnId::new(9),
                bands: Some(Bands::decoded(vec![Value::date_days(3).unwrap()])),
            },
            BitmapColumn {
                column: ColumnId::new(10),
                bands: Some(Bands::decoded(vec![Value::timestamp_micros(-1).unwrap()])),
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
                decode_record(&bad, FORMAT_VERSION)
                    .unwrap_err()
                    .contains(&format!("a bitmap index of {n} columns")),
                "{n}"
            );
        }
        let mut bad = head();
        bad.extend_from_slice(&[1, 1, 0, 1, 99]);
        assert!(
            decode_record(&bad, FORMAT_VERSION)
                .unwrap_err()
                .contains("99"),
            "an unknown bound tag"
        );
    }

    /// Phase 23: golden bytes of the index kinds and of the three lifecycle changes (tags 6–8,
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
            let mut v = vec![5, 2, 1];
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
            columns: vec![nexdb_core::BitmapColumn::plain(ColumnId::new(5))],
        })));
        // Phase 24b (payload format 5): count 1, column 5, no bands.
        let mut expected = def_head();
        expected.extend_from_slice(&[1, 1, 5, 0, 0]);
        assert_eq!(encode_record(&bitmap), expected);
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(bitmap));
        let ordered = rec(CatalogChange::CreateIndex(index(IndexKind::Ordered {
            columns: vec![ColumnId::new(2), ColumnId::new(0x0103)],
            unique: true,
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[2, 1, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&ordered), expected);
        assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(ordered));
        let mut bad_kind = def_head();
        bad_kind.extend_from_slice(&[3, 0]);
        assert!(
            decode_record(&bad_kind, FORMAT_VERSION)
                .unwrap_err()
                .contains("invalid index kind 3")
        );
        for (tag, change) in [
            (
                6,
                CatalogChange::DropIndex {
                    index: IndexId::new(0x0102),
                },
            ),
            (
                7,
                CatalogChange::DropProjection {
                    projection: ProjectionId::new(0x0102),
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
            assert_eq!(decode_record(&expected, FORMAT_VERSION), Ok(record));
        }
    }

    #[test]
    fn format_1_golden_bytes_and_kind_version() {
        let commit = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        });
        let mut v1 = vec![1, 1];
        for n in [7u64, 8, 1] {
            v1.extend_from_slice(&n.to_le_bytes());
        }
        v1.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(encode_record_as(&commit, FORMAT_1), v1);
        // Phase 19 (decision D2): written by the fixtures only, never read.
        assert_eq!(
            decode_record(&v1, FORMAT_1),
            Err("payload format 1 (P0) is no longer read".to_owned())
        );
        let mut v2 = encode_record(&commit);
        assert_eq!(v2[..3], [FORMAT_VERSION, KIND_COMMIT, KIND_VERSION]);
        v2[2] = KIND_VERSION + 1;
        assert!(
            decode_record(&v2, FORMAT_VERSION)
                .unwrap_err()
                .contains("unknown version 2 of record kind 1")
        );
        assert!(
            decode_record(&[6, 1, 1], 6)
                .unwrap_err()
                .contains("unknown format version 6")
        );
        // Phase 22 (decision D2): payload format 2 is written by the fixtures only, never read.
        let v2 = encode_record_as(&commit, PAYLOAD_FORMAT_2);
        assert_eq!(v2[..3], [PAYLOAD_FORMAT_2, KIND_COMMIT, KIND_VERSION]);
        for expected_format in [PAYLOAD_FORMAT_2, FORMAT_VERSION] {
            assert_eq!(
                decode_record(&v2, expected_format),
                Err("payload format 2 (before Phase 22) is no longer read".to_owned())
            );
        }
        // Phase 24b (decision D2): payload format 4 likewise.
        let v4 = encode_record_as(&commit, PAYLOAD_FORMAT_4);
        assert_eq!(v4[..3], [PAYLOAD_FORMAT_4, KIND_COMMIT, KIND_VERSION]);
        for expected_format in [PAYLOAD_FORMAT_4, FORMAT_VERSION] {
            assert_eq!(
                decode_record(&v4, expected_format),
                Err("payload format 4 (before Phase 24b) is no longer read".to_owned())
            );
        }
        // Phase 23 (decision D2): payload format 3 likewise.
        let v3 = encode_record_as(&commit, PAYLOAD_FORMAT_3);
        assert_eq!(v3[..3], [PAYLOAD_FORMAT_3, KIND_COMMIT, KIND_VERSION]);
        for expected_format in [PAYLOAD_FORMAT_3, FORMAT_VERSION] {
            assert_eq!(
                decode_record(&v3, expected_format),
                Err("payload format 3 (before Phase 23) is no longer read".to_owned())
            );
        }
    }

    /// Phase 13b, "Storage kind in the catalog": an LSM table's `CreateTable` is written with
    /// catalog `kind_version` 2 and its storage byte and round-trips; a reference table's stays
    /// version 1 and byte-identical; a version 1 record decodes as the reference authority; a
    /// version 2 record with a reference byte is accepted, an unknown byte rejected, and
    /// version 2 of a commit record stays unknown. Phase 15: a column-primary table (byte 3)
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
            storage,
            evolution: Default::default(),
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
        assert_eq!(
            decode_record(&lsm, FORMAT_VERSION),
            Ok(rec(TableStorage::Lsm))
        );
        assert_eq!(
            decode_record(&reference, FORMAT_VERSION),
            Ok(rec(TableStorage::Reference))
        );
        let mut explicit = lsm.clone();
        *explicit.last_mut().unwrap() = 1;
        assert_eq!(
            decode_record(&explicit, FORMAT_VERSION),
            Ok(rec(TableStorage::Reference))
        );
        // Phase 15: tag 3 is a column-primary table and round-trips; 4 is unknown.
        let column = encode_record(&rec(TableStorage::Column));
        assert_eq!(column[2], CATALOG_KIND_VERSION_2);
        assert_eq!(*column.last().unwrap(), 3);
        assert_eq!(
            decode_record(&column, FORMAT_VERSION),
            Ok(rec(TableStorage::Column))
        );
        *explicit.last_mut().unwrap() = 4;
        assert!(
            decode_record(&explicit, FORMAT_VERSION)
                .unwrap_err()
                .contains("invalid storage kind 4")
        );
        let mut truncated = lsm.clone();
        truncated.pop();
        assert!(decode_record(&truncated, FORMAT_VERSION).is_err());
        let mut commit = encode_record(&Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        }));
        commit[2] = CATALOG_KIND_VERSION_2;
        assert!(decode_record(&commit, FORMAT_VERSION).is_err());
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

    proptest! {
        #![proptest_config(nexdb_model::seed::proptest_config())]

        #[test]
        fn decoding_bytes_after_a_valid_prefix_never_panics(
            kind in 1u8..=2, tail in prop::collection::vec(any::<u8>(), 0..300)
        ) {
            let mut bytes = vec![FORMAT_VERSION, kind, KIND_VERSION];
            bytes.extend_from_slice(&tail);
            let _ = decode_record(&bytes, FORMAT_VERSION);
            let mut bytes = vec![FORMAT_1, kind];
            bytes.extend_from_slice(&tail);
            let _ = decode_record(&bytes, FORMAT_1);
        }
    }
}
