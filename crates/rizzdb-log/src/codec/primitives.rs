//! Binary [`Writer`]/[`Reader`] primitives, value/blob/row codecs, and structural validators.

use std::sync::Arc;

use rizzdb_core::{
    BLOB_REF_LEN, BlobKind, BlobReader, BlobRef, Date, Decimal, DecodeError, F32, F64, Json,
    MAX_VALUE_BYTES, Row, TimestampMicros, Value,
};

use super::{CodecError, DecodeResult};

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
    pub(super) data: &'a [u8],
    pub(super) pos: usize,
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
            Err(CodecError::TrailingBytes {
                remaining: self.remaining(),
            })
        }
    }

    /// Reads `n` raw bytes.
    #[inline]
    pub fn bytes(&mut self, n: usize) -> DecodeResult<&'a [u8]> {
        if n > self.remaining() {
            return Err(CodecError::UnexpectedEof);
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
            return Err(CodecError::CountExceedsInput { count: n });
        }
        Ok(n)
    }
    /// Reads a string.
    pub fn str(&mut self) -> DecodeResult<String> {
        let n = self.count(1)?;
        String::from_utf8(self.bytes(n)?.to_vec()).map_err(|_| CodecError::InvalidUtf8)
    }
    /// Reads a boolean byte.
    #[inline]
    pub fn bool(&mut self) -> DecodeResult<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(CodecError::InvalidBool(b)),
        }
    }
}

/// Encodes a structured `(schema, name)` [`rizzdb_core::ObjectName`] (format 9+).
pub fn put_object_name(w: &mut Writer, name: &rizzdb_core::ObjectName) {
    w.str(&name.schema);
    w.str(&name.name);
}

/// Decodes a structured `(schema, name)` [`rizzdb_core::ObjectName`] (format 9+).
pub fn get_object_name(r: &mut Reader<'_>) -> DecodeResult<rizzdb_core::ObjectName> {
    let schema = r.str()?;
    let name = r.str()?;
    Ok(rizzdb_core::ObjectName::new(schema, name))
}

/// Canonical 1-byte value/blob wire tags for row and WAL encoding (`0..=23`).
///
/// Centralizing every inline and out-of-row tag in a single `#[repr(u8)]` enum eliminates raw
/// numeric tag drift across `put_value`, `get_value`, `skip_value`, `pass_value`, and `check_row`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueTag {
    /// `Value::Null`
    Null = 0,
    /// `Value::Bool`
    Bool = 1,
    /// `Value::Int64`
    Int64 = 2,
    /// `Value::Float64`
    Float64 = 3,
    /// `Value::Text`
    Text = 4,
    /// `Value::Json`
    Json = 5,
    /// Narrow `Value::Decimal` (`units` fits in `i64`)
    Decimal64 = 6,
    /// `Value::Date` (`i32` days since epoch)
    DateDays = 7,
    /// `Value::Timestamp` (`i64` microseconds since epoch)
    TimestampMicros = 8,
    /// `Value::Bytes`
    Bytes = 9,
    /// Wide `Value::Decimal` (`units` requires `i128`)
    Decimal128 = 10,
    /// Out-of-row `Value::Text` [`BlobRef`] (`ADR-0089`)
    BlobText = 11,
    /// Out-of-row `Value::Json` [`BlobRef`] (`ADR-0089`)
    BlobJson = 12,
    /// Out-of-row `Value::Bytes` [`BlobRef`] (`ADR-0089`)
    BlobBytes = 13,
    /// `Value::Int16`
    Int16 = 14,
    /// `Value::Int32`
    Int32 = 15,
    /// `Value::Float32`
    Float32 = 16,
    /// `Value::Uuid`
    Uuid = 17,
    /// `Value::Timestamptz`
    Timestamptz = 18,
    /// `Value::Array`
    Array = 19,
    /// Out-of-row `Value::Array` [`BlobRef`] (`ADR-0089`, `docs/internals/sql-and-types.md`)
    BlobArray = 20,
    /// `Value::Time` (`docs/internals/sql-and-types.md`)
    Time = 21,
    /// `Value::Interval` (`docs/internals/sql-and-types.md`)
    Interval = 22,
    /// `Value::Enum` (`docs/internals/sql-and-types.md`)
    Enum = 23,
}

impl ValueTag {
    /// Decodes a raw wire tag byte into a [`ValueTag`].
    #[inline]
    #[must_use]
    pub const fn from_u8(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::Null,
            1 => Self::Bool,
            2 => Self::Int64,
            3 => Self::Float64,
            4 => Self::Text,
            5 => Self::Json,
            6 => Self::Decimal64,
            7 => Self::DateDays,
            8 => Self::TimestampMicros,
            9 => Self::Bytes,
            10 => Self::Decimal128,
            11 => Self::BlobText,
            12 => Self::BlobJson,
            13 => Self::BlobBytes,
            14 => Self::Int16,
            15 => Self::Int32,
            16 => Self::Float32,
            17 => Self::Uuid,
            18 => Self::Timestamptz,
            19 => Self::Array,
            20 => Self::BlobArray,
            21 => Self::Time,
            22 => Self::Interval,
            23 => Self::Enum,
            _ => return None,
        })
    }

    /// Raw wire byte representation of `self`.
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Whether this tag represents an out-of-row [`BlobRef`] (`ADR-0089`).
    #[inline]
    #[must_use]
    pub const fn is_blob(self) -> bool {
        matches!(
            self,
            Self::BlobText | Self::BlobJson | Self::BlobBytes | Self::BlobArray
        )
    }

    /// Converts an out-of-row blob tag to its [`BlobKind`], or `None` for inline tags.
    #[inline]
    #[must_use]
    pub const fn blob_kind(self) -> Option<BlobKind> {
        match self {
            Self::BlobText => Some(BlobKind::Text),
            Self::BlobJson => Some(BlobKind::Json),
            Self::BlobBytes => Some(BlobKind::Bytes),
            Self::BlobArray => Some(BlobKind::Array),
            _ => None,
        }
    }
}

/// Value tag for an out-of-row [`Value::Text`] [`BlobRef`] (`ADR-0089`).
pub const TAG_BLOB_TEXT: u8 = ValueTag::BlobText.as_u8();
/// Value tag for an out-of-row [`Value::Json`] [`BlobRef`] (`ADR-0089`).
pub const TAG_BLOB_JSON: u8 = ValueTag::BlobJson.as_u8();
/// Value tag for an out-of-row [`Value::Bytes`] [`BlobRef`] (`ADR-0089`).
pub const TAG_BLOB_BYTES: u8 = ValueTag::BlobBytes.as_u8();
/// Value tag for an out-of-row [`Value::Array`] [`BlobRef`] (`ADR-0089`, `docs/internals/sql-and-types.md`).
pub const TAG_BLOB_ARRAY: u8 = ValueTag::BlobArray.as_u8();

const _: () = {
    let mut b = 0u8;
    while b <= 23 {
        let Some(tag) = ValueTag::from_u8(b) else {
            panic!("missing ValueTag discriminant");
        };
        assert!(tag.as_u8() == b);
        b += 1;
    }
    assert!(ValueTag::from_u8(24).is_none());
    assert!(BlobKind::Text.codec_tag() == TAG_BLOB_TEXT);
    assert!(BlobKind::Json.codec_tag() == TAG_BLOB_JSON);
    assert!(BlobKind::Bytes.codec_tag() == TAG_BLOB_BYTES);
    assert!(BlobKind::Array.codec_tag() == TAG_BLOB_ARRAY);
};

/// Encodes a value.
pub fn put_value(w: &mut Writer, v: &Value) {
    match v {
        Value::Null => w.u8(ValueTag::Null.as_u8()),
        Value::Bool(b) => {
            w.u8(ValueTag::Bool.as_u8());
            w.u8(u8::from(*b));
        }
        Value::Int64(n) => {
            w.u8(ValueTag::Int64.as_u8());
            w.i64(*n);
        }
        Value::Float64(f) => {
            w.u8(ValueTag::Float64.as_u8());
            w.u64(f.get().to_bits());
        }
        Value::Text(s) => {
            w.u8(ValueTag::Text.as_u8());
            w.str(s);
        }
        Value::Json(j) => {
            w.u8(ValueTag::Json.as_u8());
            w.str(j.as_str());
        }
        Value::Decimal(d) => match i64::try_from(d.units()) {
            Ok(units) => {
                w.u8(ValueTag::Decimal64.as_u8());
                w.u8(d.scale());
                w.i64(units);
            }
            Err(_) => {
                w.u8(ValueTag::Decimal128.as_u8());
                w.u8(d.scale());
                w.i128(d.units());
            }
        },
        Value::Date(d) => {
            w.u8(ValueTag::DateDays.as_u8());
            w.u32(u32::from_le_bytes(d.days().to_le_bytes()));
        }
        Value::Timestamp(t) => {
            w.u8(ValueTag::TimestampMicros.as_u8());
            w.i64(t.micros());
        }
        Value::Bytes(b) => {
            w.u8(ValueTag::Bytes.as_u8());
            w.len(b.len());
            w.raw(b);
        }
        Value::Int16(n) => {
            w.u8(ValueTag::Int16.as_u8());
            w.i16(*n);
        }
        Value::Int32(n) => {
            w.u8(ValueTag::Int32.as_u8());
            w.i32(*n);
        }
        Value::Float32(f) => {
            w.u8(ValueTag::Float32.as_u8());
            w.u32(f.get().to_bits());
        }
        Value::Uuid(b) => {
            w.u8(ValueTag::Uuid.as_u8());
            w.raw(b);
        }
        Value::Timestamptz(t) => {
            w.u8(ValueTag::Timestamptz.as_u8());
            w.i64(t.micros());
        }
        Value::Array(a) => {
            let bytes = a.as_bytes();
            w.u8(ValueTag::Array.as_u8());
            w.len(bytes.len());
            w.raw(bytes);
        }
        Value::Time(t) => {
            w.u8(ValueTag::Time.as_u8());
            w.i64(t.micros());
        }
        Value::Interval(iv) => {
            w.u8(ValueTag::Interval.as_u8());
            w.i64(iv.micros());
            w.i32(iv.days());
            w.i32(iv.months());
        }
        Value::Enum(ev) => {
            w.u8(ValueTag::Enum.as_u8());
            w.u32(ev.type_id.get());
            w.i64(ev.sort_order);
        }
    }
}

/// Reads a date's days (`i32`, little-endian).
fn get_days(r: &mut Reader<'_>) -> DecodeResult<i32> {
    Ok(i32::from_le_bytes(r.u32()?.to_le_bytes()))
}

/// Decodes a value.
pub fn get_value(r: &mut Reader<'_>) -> DecodeResult<Value> {
    let raw_tag = r.u8()?;
    let tag = ValueTag::from_u8(raw_tag).ok_or(CodecError::InvalidTag {
        what: "value tag",
        tag: raw_tag,
    })?;
    Ok(match tag {
        ValueTag::Null => Value::Null,
        ValueTag::Bool => Value::Bool(r.bool()?),
        ValueTag::Int64 => Value::Int64(r.i64()?),
        ValueTag::Float64 => {
            let bits = r.u64()?;
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(CodecError::NonCanonicalFloat);
            }
            Value::Float64(f)
        }
        ValueTag::Text => Value::Text(Arc::from(r.str()?)),
        ValueTag::Json => {
            let text = r.str()?;
            let json = Json::parse(&text).map_err(|_| CodecError::InvalidJson)?;
            if json.as_str() != text {
                return Err(CodecError::InvalidJson);
            }
            Value::Json(json)
        }
        ValueTag::Decimal64 => {
            let scale = r.u8()?;
            Value::decimal(i128::from(r.i64()?), scale).map_err(|_| CodecError::InvalidDecimal)?
        }
        ValueTag::DateDays => {
            Value::date_days(get_days(r)?).map_err(|_| CodecError::InvalidDate)?
        }
        ValueTag::TimestampMicros => {
            Value::timestamp_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?
        }
        ValueTag::Bytes => {
            let n = r.u32()? as usize;
            Value::bytes(r.bytes(n)?)
        }
        ValueTag::Decimal128 => {
            let scale = r.u8()?;
            let units = r.i128()?;
            if i64::try_from(units).is_ok() {
                return Err(CodecError::NonCanonicalDecimal128);
            }
            Value::decimal(units, scale).map_err(|_| CodecError::InvalidDecimal)?
        }
        ValueTag::Int16 => Value::Int16(r.i16()?),
        ValueTag::Int32 => Value::Int32(r.i32()?),
        ValueTag::Float32 => {
            let bits = r.u32()?;
            let f = F32::new(f32::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(CodecError::NonCanonicalFloat32);
            }
            Value::Float32(f)
        }
        ValueTag::Uuid => {
            let raw: [u8; 16] = r.bytes(16)?.try_into().expect("16 bytes");
            Value::Uuid(raw)
        }
        ValueTag::Timestamptz => {
            Value::timestamptz_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?
        }
        ValueTag::Array => {
            let n = r.u32()? as usize;
            let raw = r.bytes(n)?;
            let arr = rizzdb_core::ArrayVal::from_bytes(Arc::from(raw))
                .map_err(|_| CodecError::InvalidArray)?;
            Value::Array(arr)
        }
        ValueTag::Time => Value::time_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?,
        ValueTag::Interval => {
            let micros = r.i64()?;
            let days = r.i32()?;
            let months = r.i32()?;
            Value::interval(months, days, micros)
        }
        ValueTag::Enum => {
            let type_id = rizzdb_core::EnumTypeId::try_new(r.u32()?)
                .ok_or(CodecError::Corrupt("enum type id out of range"))?;
            let sort_order = r.i64()?;
            Value::enum_val(type_id, sort_order)
        }
        ValueTag::BlobText | ValueTag::BlobJson | ValueTag::BlobBytes | ValueTag::BlobArray => {
            return Err(CodecError::InvalidTag {
                what: "value tag",
                tag: raw_tag,
            });
        }
    })
}

/// Encodes an out-of-row blob reference (`1 + 24` bytes, `ADR-0089`).
pub fn put_blob_ref(w: &mut Writer, kind: BlobKind, bref: BlobRef) {
    w.u8(kind.codec_tag());
    w.raw(&bref.encode());
}

/// Decodes a 24-byte [`BlobRef`] body (after its tag byte) and checks its structural bounds.
pub fn get_blob_ref(r: &mut Reader<'_>) -> DecodeResult<BlobRef> {
    let raw = r.bytes(BLOB_REF_LEN)?;
    let bref = BlobRef::decode(raw).ok_or(CodecError::Corrupt("invalid blob ref bytes"))?;
    if bref.file_id == 0 {
        return Err(CodecError::InvalidBlobRef {
            what: "file_id",
            value: 0,
        });
    }
    if bref.len == 0 || (bref.len as usize) > MAX_VALUE_BYTES {
        return Err(CodecError::InvalidBlobRef {
            what: "len",
            value: u64::from(bref.len),
        });
    }
    Ok(bref)
}

/// Decodes one value, resolving an out-of-row blob tag (`11..=13`, `20`) through `blobs` when present.
pub fn get_value_or_blob(
    r: &mut Reader<'_>,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<Value, DecodeError> {
    if let Some(kind) = r
        .data
        .get(r.pos)
        .copied()
        .and_then(ValueTag::from_u8)
        .and_then(ValueTag::blob_kind)
    {
        r.pos += 1;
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
        if r.data
            .get(r.pos)
            .copied()
            .and_then(ValueTag::from_u8)
            .is_some_and(ValueTag::is_blob)
        {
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
        Value::Timestamp(_) | Value::Timestamptz(_) | Value::Time(_) => 8,
        Value::Enum(_) => 12,
        Value::Interval(_) => 16,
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
        if let Some(kind) = r
            .data
            .get(r.pos)
            .copied()
            .and_then(ValueTag::from_u8)
            .and_then(ValueTag::blob_kind)
        {
            r.pos += 1;
            let bref = get_blob_ref(r)?;
            let slot_u16 = u16::try_from(slot)
                .map_err(|_| CodecError::Corrupt("blob slot exceeds u16::MAX"))?;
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
    let raw_tag = r.u8()?;
    let tag = ValueTag::from_u8(raw_tag).ok_or(CodecError::InvalidTag {
        what: "value tag",
        tag: raw_tag,
    })?;
    Ok(match tag {
        ValueTag::Null => 0,
        ValueTag::Bool => {
            r.bool()?;
            0
        }
        ValueTag::Int64 => {
            r.i64()?;
            0
        }
        ValueTag::Float64 => {
            let bits = r.u64()?;
            if F64::new(f64::from_bits(bits)).get().to_bits() != bits {
                return Err(CodecError::NonCanonicalFloat);
            }
            0
        }
        ValueTag::Text | ValueTag::Json | ValueTag::Bytes => {
            let n = r.count(1)?;
            r.bytes(n)?;
            arc_str_heap(n)
        }
        ValueTag::Decimal64 => {
            let scale = r.u8()?;
            Decimal::new(i128::from(r.i64()?), scale).map_err(|_| CodecError::InvalidDecimal)?;
            0
        }
        ValueTag::DateDays => {
            Date::from_days(get_days(r)?).map_err(|_| CodecError::InvalidDate)?;
            0
        }
        ValueTag::TimestampMicros => {
            TimestampMicros::from_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?;
            0
        }
        ValueTag::Decimal128 => {
            let scale = r.u8()?;
            let units = r.i128()?;
            if i64::try_from(units).is_ok() {
                return Err(CodecError::NonCanonicalDecimal128);
            }
            Decimal::new(units, scale).map_err(|_| CodecError::InvalidDecimal)?;
            0
        }
        ValueTag::BlobText | ValueTag::BlobJson | ValueTag::BlobBytes | ValueTag::BlobArray => {
            let _ = get_blob_ref(r)?;
            32
        }
        ValueTag::Int16 => {
            r.i16()?;
            0
        }
        ValueTag::Int32 => {
            r.i32()?;
            0
        }
        ValueTag::Float32 => {
            let bits = r.u32()?;
            if F32::new(f32::from_bits(bits)).get().to_bits() != bits {
                return Err(CodecError::NonCanonicalFloat32);
            }
            0
        }
        ValueTag::Uuid => {
            r.bytes(16)?;
            0
        }
        ValueTag::Timestamptz => {
            TimestampMicros::from_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?;
            0
        }
        ValueTag::Array => {
            let n = r.u32()? as usize;
            let raw = r.bytes(n)?;
            let _ = rizzdb_core::ArrayVal::from_bytes(Arc::from(raw))
                .map_err(|_| CodecError::InvalidArray)?;
            arc_str_heap(n)
        }
        ValueTag::Time => {
            rizzdb_core::TimeMicros::from_micros(r.i64()?)
                .map_err(|_| CodecError::InvalidTimestamp)?;
            0
        }
        ValueTag::Interval => {
            r.bytes(16)?;
            0
        }
        ValueTag::Enum => {
            r.bytes(12)?;
            0
        }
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
        match data.get(p).copied().and_then(ValueTag::from_u8) {
            Some(ValueTag::Null) => r.pos = p + 1,
            Some(ValueTag::Int64) if rest >= 9 => r.pos = p + 9,
            Some(ValueTag::Int16) if rest >= 3 => r.pos = p + 3,
            Some(ValueTag::Int32) if rest >= 5 => r.pos = p + 5,
            Some(ValueTag::Uuid) if rest >= 17 => r.pos = p + 17,
            Some(ValueTag::Bool) if rest >= 2 && data[p + 1] <= 1 => r.pos = p + 2,
            Some(ValueTag::Text | ValueTag::Json | ValueTag::Bytes) if rest >= 5 => {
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
        match data.get(p).copied().and_then(ValueTag::from_u8) {
            Some(ValueTag::Null) => r.pos = p + 1,
            Some(ValueTag::Int64) if rest >= 9 => r.pos = p + 9,
            Some(ValueTag::Int16) if rest >= 3 => r.pos = p + 3,
            Some(ValueTag::Int32) if rest >= 5 => r.pos = p + 5,
            Some(ValueTag::Uuid) if rest >= 17 => r.pos = p + 17,
            Some(ValueTag::Bool) if rest >= 2 && data[p + 1] <= 1 => r.pos = p + 2,
            Some(ValueTag::Text | ValueTag::Json | ValueTag::Bytes) if rest >= 5 => {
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
        match r.data.get(r.pos).copied().and_then(ValueTag::from_u8) {
            Some(ValueTag::Text) => {
                r.pos += 1;
                let len = r.count(1)?;
                std::str::from_utf8(r.bytes(len)?).map_err(|_| CodecError::InvalidUtf8)?;
            }
            Some(ValueTag::Json) => {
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
pub(super) fn pass_value(r: &mut Reader<'_>) -> DecodeResult<()> {
    let data = r.data;
    let p = r.pos;
    let rest = data.len() - p;
    if let Some(tag) = data.get(p).copied().and_then(ValueTag::from_u8) {
        match tag {
            ValueTag::Null => {
                r.pos = p + 1;
                return Ok(());
            }
            ValueTag::Bool if rest >= 2 => {
                r.pos = p + 2;
                return Ok(());
            }
            ValueTag::Int16 if rest >= 3 => {
                r.pos = p + 3;
                return Ok(());
            }
            ValueTag::DateDays | ValueTag::Int32 | ValueTag::Float32 if rest >= 5 => {
                r.pos = p + 5;
                return Ok(());
            }
            ValueTag::Int64
            | ValueTag::Float64
            | ValueTag::TimestampMicros
            | ValueTag::Timestamptz
            | ValueTag::Time
                if rest >= 9 =>
            {
                r.pos = p + 9;
                return Ok(());
            }
            ValueTag::Text | ValueTag::Json | ValueTag::Bytes | ValueTag::Array if rest >= 5 => {
                let len =
                    u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
                if len <= rest - 5 {
                    r.pos = p + 5 + len;
                    return Ok(());
                }
            }
            ValueTag::Decimal64 if rest >= 10 => {
                r.pos = p + 10;
                return Ok(());
            }
            ValueTag::Enum if rest >= 13 => {
                r.pos = p + 13;
                return Ok(());
            }
            ValueTag::Uuid | ValueTag::Interval if rest >= 17 => {
                r.pos = p + 17;
                return Ok(());
            }
            ValueTag::Decimal128 if rest >= 18 => {
                r.pos = p + 18;
                return Ok(());
            }
            ValueTag::BlobText | ValueTag::BlobJson | ValueTag::BlobBytes | ValueTag::BlobArray
                if rest > BLOB_REF_LEN =>
            {
                r.pos = p + 1 + BLOB_REF_LEN;
                return Ok(());
            }
            _ => {}
        }
    }
    let raw_tag = r.u8()?;
    let tag = ValueTag::from_u8(raw_tag).ok_or(CodecError::InvalidTag {
        what: "value tag",
        tag: raw_tag,
    })?;
    let n = match tag {
        ValueTag::Null => 0,
        ValueTag::Bool => 1,
        ValueTag::Int16 => 2,
        ValueTag::DateDays | ValueTag::Int32 | ValueTag::Float32 => 4,
        ValueTag::Int64
        | ValueTag::Float64
        | ValueTag::TimestampMicros
        | ValueTag::Timestamptz
        | ValueTag::Time => 8,
        ValueTag::Decimal64 => 9,
        ValueTag::Enum => 12,
        ValueTag::Uuid | ValueTag::Interval => 16,
        ValueTag::Decimal128 => 17,
        ValueTag::Text | ValueTag::Json | ValueTag::Bytes | ValueTag::Array => r.count(1)?,
        ValueTag::BlobText | ValueTag::BlobJson | ValueTag::BlobBytes | ValueTag::BlobArray => {
            BLOB_REF_LEN
        }
    };
    r.bytes(n)?;
    Ok(())
}
