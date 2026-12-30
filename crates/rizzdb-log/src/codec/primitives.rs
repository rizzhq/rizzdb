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
        Value::Time(t) => {
            w.u8(TAG_TIME);
            w.i64(t.micros());
        }
        Value::Interval(iv) => {
            w.u8(TAG_INTERVAL);
            w.i64(iv.micros());
            w.i32(iv.days());
            w.i32(iv.months());
        }
        Value::Enum(ev) => {
            w.u8(TAG_ENUM);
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
    Ok(match r.u8()? {
        0 => Value::Null,
        1 => Value::Bool(r.bool()?),
        2 => Value::Int64(r.i64()?),
        3 => {
            let bits = r.u64()?;
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(CodecError::NonCanonicalFloat);
            }
            Value::Float64(f)
        }
        4 => Value::Text(Arc::from(r.str()?)),
        5 => {
            let text = r.str()?;
            let json = Json::parse(&text).map_err(|_| CodecError::InvalidJson)?;
            if json.as_str() != text {
                return Err(CodecError::InvalidJson);
            }
            Value::Json(json)
        }
        6 => {
            let scale = r.u8()?;
            Value::decimal(i128::from(r.i64()?), scale).map_err(|_| CodecError::InvalidDecimal)?
        }
        7 => Value::date_days(get_days(r)?).map_err(|_| CodecError::InvalidDate)?,
        8 => Value::timestamp_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?,
        9 => {
            let n = r.u32()? as usize;
            Value::bytes(r.bytes(n)?)
        }
        10 => {
            let scale = r.u8()?;
            let units = r.i128()?;
            if i64::try_from(units).is_ok() {
                return Err(CodecError::NonCanonicalDecimal128);
            }
            Value::decimal(units, scale).map_err(|_| CodecError::InvalidDecimal)?
        }
        14 => Value::Int16(r.i16()?),
        15 => Value::Int32(r.i32()?),
        16 => {
            let bits = r.u32()?;
            let f = F32::new(f32::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(CodecError::NonCanonicalFloat32);
            }
            Value::Float32(f)
        }
        17 => {
            let raw: [u8; 16] = r.bytes(16)?.try_into().expect("16 bytes");
            Value::Uuid(raw)
        }
        18 => Value::timestamptz_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?,
        19 => {
            let n = r.u32()? as usize;
            let raw = r.bytes(n)?;
            let arr = rizzdb_core::ArrayVal::from_bytes(Arc::from(raw))
                .map_err(|_| CodecError::InvalidArray)?;
            Value::Array(arr)
        }
        TAG_TIME => Value::time_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?,
        TAG_INTERVAL => {
            let micros = r.i64()?;
            let days = r.i32()?;
            let months = r.i32()?;
            Value::interval(months, days, micros)
        }
        TAG_ENUM => {
            let type_id = rizzdb_core::EnumTypeId::new(r.u32()?);
            let sort_order = r.i64()?;
            Value::enum_val(type_id, sort_order)
        }
        t => {
            return Err(CodecError::InvalidTag {
                what: "value tag",
                tag: t,
            });
        }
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
/// Value tag for [`Value::Time`] (`ADR-0127`).
const TAG_TIME: u8 = 21;
/// Value tag for [`Value::Interval`] (`ADR-0127`).
const TAG_INTERVAL: u8 = 22;
/// Value tag for [`Value::Enum`] (`ADR-0130`).
const TAG_ENUM: u8 = 23;

const _: () = {
    assert!(
        TAG_TIME != TAG_BLOB_TEXT
            && TAG_TIME != TAG_BLOB_JSON
            && TAG_TIME != TAG_BLOB_BYTES
            && TAG_TIME != TAG_BLOB_ARRAY
    );
    assert!(
        TAG_INTERVAL != TAG_BLOB_TEXT
            && TAG_INTERVAL != TAG_BLOB_JSON
            && TAG_INTERVAL != TAG_BLOB_BYTES
            && TAG_INTERVAL != TAG_BLOB_ARRAY
    );
    assert!(
        TAG_ENUM != TAG_BLOB_TEXT
            && TAG_ENUM != TAG_BLOB_JSON
            && TAG_ENUM != TAG_BLOB_BYTES
            && TAG_ENUM != TAG_BLOB_ARRAY
    );
    assert!(TAG_TIME != TAG_INTERVAL && TAG_TIME != TAG_ENUM && TAG_INTERVAL != TAG_ENUM);
};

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
        if let Some(&tag @ (TAG_BLOB_TEXT..=TAG_BLOB_BYTES | TAG_BLOB_ARRAY)) = r.data.get(r.pos) {
            r.pos += 1;
            let kind = BlobKind::from_codec_tag(tag).expect("checked tag range");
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
                return Err(CodecError::NonCanonicalFloat);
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
            Decimal::new(i128::from(r.i64()?), scale).map_err(|_| CodecError::InvalidDecimal)?;
            0
        }
        7 => {
            Date::from_days(get_days(r)?).map_err(|_| CodecError::InvalidDate)?;
            0
        }
        8 => {
            TimestampMicros::from_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?;
            0
        }
        10 => {
            let scale = r.u8()?;
            let units = r.i128()?;
            if i64::try_from(units).is_ok() {
                return Err(CodecError::NonCanonicalDecimal128);
            }
            Decimal::new(units, scale).map_err(|_| CodecError::InvalidDecimal)?;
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
                return Err(CodecError::NonCanonicalFloat32);
            }
            0
        }
        17 => {
            r.bytes(16)?;
            0
        }
        18 => {
            TimestampMicros::from_micros(r.i64()?).map_err(|_| CodecError::InvalidTimestamp)?;
            0
        }
        19 => {
            let n = r.u32()? as usize;
            let raw = r.bytes(n)?;
            let _ = rizzdb_core::ArrayVal::from_bytes(Arc::from(raw))
                .map_err(|_| CodecError::InvalidArray)?;
            arc_str_heap(n)
        }
        TAG_TIME => {
            rizzdb_core::TimeMicros::from_micros(r.i64()?)
                .map_err(|_| CodecError::InvalidTimestamp)?;
            0
        }
        TAG_INTERVAL => {
            r.bytes(16)?;
            0
        }
        TAG_ENUM => {
            r.bytes(12)?;
            0
        }
        t => {
            return Err(CodecError::InvalidTag {
                what: "value tag",
                tag: t,
            });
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
                std::str::from_utf8(r.bytes(len)?).map_err(|_| CodecError::InvalidUtf8)?;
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
pub(super) fn pass_value(r: &mut Reader<'_>) -> DecodeResult<()> {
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
        Some(&(17 | TAG_INTERVAL)) if rest >= 17 => {
            r.pos = p + 17;
            return Ok(());
        }
        Some(&(18 | TAG_TIME)) if rest >= 9 => {
            r.pos = p + 9;
            return Ok(());
        }
        Some(&TAG_ENUM) if rest >= 13 => {
            r.pos = p + 13;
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
        2 | 3 | 8 | 18 | TAG_TIME => 8,
        TAG_ENUM => 12,
        4 | 5 | 9 | 19 => r.count(1)?,
        6 => 9,
        17 | TAG_INTERVAL => 16,
        10 => 17,
        TAG_BLOB_TEXT | TAG_BLOB_JSON | TAG_BLOB_BYTES | TAG_BLOB_ARRAY => BLOB_REF_LEN,
        t => {
            return Err(CodecError::InvalidTag {
                what: "value tag",
                tag: t,
            });
        }
    };
    r.bytes(n)?;
    Ok(())
}
