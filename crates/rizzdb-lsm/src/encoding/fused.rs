//! Fused single-pass chunk validation ([`FusedCheck`]) and shared low-level codec helpers.

use std::ops::Range;
use std::sync::Arc;

use rizzdb_core::{DataType, F64, Json, Physical, PhysicalType, Value};

use crate::colblock::{Zone, packed_len, unpack_one};
use crate::fsst::FsstEncoder;

use super::error::ColumnDecodeError;
use super::for_pack::{ForHdr, check_for_extremes, put_for_u64, unbias, unpack_block};
use super::{Data, FSST_MIN_BYTES, ValueChunk};

/// The values [`ValueChunk::unpack_for`] unpacks between two checks.
pub(super) const FOR_BLOCK: usize = 64;

/// The fused check of one chunk across a scan's contiguous slices (findings R2-H1, R3-M1),
/// held by the scan per (source, group, slot), never by the chunk. It is folded inside
/// [`ValueChunk::decode_range`], [`ValueChunk::select`] and [`ValueChunk::select_i64`], in
/// their decode loops, from the raw
/// encoded values (R4-M4): FOR deltas, FLOAT values, BOOL values, DICT codes (with the minimum
/// and maximum from the used entries), PLAIN offsets, and the NULL count. PLAIN Text and Json
/// are exempt from the fused G13 (their zone is left to the full check).
#[derive(Clone, Debug)]
pub struct FusedCheck {
    /// The next slot the check expects; a slice starting elsewhere abandons it.
    pub(super) next: usize,
    pub(super) alive: bool,
    /// FOR: the extreme deltas; DICT: the extreme codes used.
    pub(super) min: u64,
    pub(super) max: u64,
    pub(super) fmin: Option<F64>,
    pub(super) fmax: Option<F64>,
    pub(super) i128_min: Option<i128>,
    pub(super) i128_max: Option<i128>,
    pub(super) any_false: bool,
    pub(super) any_true: bool,
    /// DICT: the codes used.
    pub(super) used: Vec<u64>,
    pub(super) nulls: u32,
    /// The first F-rule violation the fold met.
    pub(super) violation: Option<Box<ColumnDecodeError>>,
}

impl FusedCheck {
    /// A check of `chunk` from its first slot.
    pub fn new(chunk: &ValueChunk) -> Self {
        let k = match &chunk.data {
            Data::DictI64 { k, .. } | Data::DictText { k, .. } => *k,
            _ => 0,
        };
        Self {
            next: 0,
            alive: true,
            min: u64::MAX,
            max: 0,
            fmin: None,
            fmax: None,
            i128_min: None,
            i128_max: None,
            any_false: false,
            any_true: false,
            // alloc-bounded: resident dictionary entry bitset (k / 64 words)
            used: vec![0; k.div_ceil(64)],
            nulls: 0,
            violation: None,
        }
    }

    /// Whether the check is still alive (no slice has skipped slots).
    pub fn alive(&self) -> bool {
        self.alive
    }

    /// Whether every slot of `chunk` has been folded.
    pub fn complete(&self, chunk: &ValueChunk) -> bool {
        self.alive && self.next == chunk.puts
    }

    /// Whether slots `r` can be folded: false (and the check abandoned) unless `r` starts at
    /// the next expected slot. `next` moves only when the slice has been folded whole
    /// ([`FusedCheck::folded`]; review of A3–A4, L6).
    pub(super) fn begin(&mut self, r: &Range<usize>) -> bool {
        if !self.alive || r.start != self.next {
            self.alive = false;
            return false;
        }
        true
    }

    /// Ends a slice begun by [`FusedCheck::begin`]: on success the next expected slot is
    /// `end`; on an error the check is abandoned (a slice folded in part never completes it).
    pub(super) fn folded(&mut self, end: usize, ok: bool) {
        if ok {
            self.next = end;
        } else {
            self.alive = false;
        }
    }

    pub(super) fn fold_raw(&mut self, raw: u64) {
        self.min = self.min.min(raw);
        self.max = self.max.max(raw);
    }

    /// After the slice that ends the chunk, verifies (finding R3-M2): G7 (base = minimum,
    /// width minimal, padding 0); G8 (every dictionary entry used, the entries sorted, the code
    /// width); G9 (offsets non-decreasing to the byte count, folded per value); G13 (`zone`,
    /// if given, equals the folded minimum, maximum and NULL count), for every encoding but
    /// PLAIN Text and Json.
    ///
    /// # Errors
    ///
    /// The violated rule; `fused check incomplete` if a slice was skipped or the chunk's last
    /// slot was not folded.
    pub fn finish(self, chunk: &ValueChunk, zone: Option<&Zone>) -> Result<(), ColumnDecodeError> {
        if !self.complete(chunk) {
            return Err(ColumnDecodeError::Rule("fused check incomplete"));
        }
        if let Some(v) = self.violation {
            return Err(*v);
        }
        let b = chunk.body();
        let t = chunk.spec.data_type;
        let (min, max): (Option<Value>, Option<Value>) = match &chunk.data {
            Data::For(h) => {
                if chunk.q == 0 {
                    h.check_full(b, "slot")?;
                    (None, None)
                } else {
                    check_for_extremes(h, self.min, self.max, "slot")?;
                    h.check_full_padding(b, "slot")?;
                    let lo = unbias(h.base);
                    let hi = unbias(h.base.wrapping_add(self.max));
                    (Some(i64_value(t, lo)?), Some(i64_value(t, hi)?))
                }
            }
            Data::Int128(_) => (
                self.i128_min
                    .map(|x| Value::from_physical(t, Physical::I128(x))),
                self.i128_max
                    .map(|x| Value::from_physical(t, Physical::I128(x))),
            ),
            Data::Interval(_) => {
                if let Some(z) = zone {
                    let want = Zone {
                        nulls: self.nulls,
                        min: self.i128_min.map(crate::colblock::ZoneValue::Int128),
                        max: self.i128_max.map(crate::colblock::ZoneValue::Int128),
                        rounded: false,
                    };
                    if &want != z {
                        return Err(ColumnDecodeError::ZoneMismatch {
                            what: "zone does not match",
                            data_type: t,
                        });
                    }
                }
                return Ok(());
            }
            Data::Float32(_) => (
                self.fmin.map(|f| Value::float32(f.get() as f32)),
                self.fmax.map(|f| Value::float32(f.get() as f32)),
            ),
            Data::Float(_) => (
                self.fmin.map(|f| Value::from_physical(t, Physical::F64(f))),
                self.fmax.map(|f| Value::from_physical(t, Physical::F64(f))),
            ),
            Data::Bool(at) => {
                check_bitmap_padding(b, *at, chunk.q, "G7: BOOL")?;
                let lo = (chunk.q > 0).then_some(Value::Bool(!self.any_false));
                let hi = (chunk.q > 0).then_some(Value::Bool(self.any_true));
                (lo, hi)
            }
            Data::DictI64 { .. } | Data::DictText { .. } => {
                chunk.check_dict_full(b, Some(&self.used))?;
                let lo = chunk.dict_entry(b, self.min as usize)?;
                let hi = chunk.dict_entry(b, self.max as usize)?;
                (Some(lo), Some(hi))
            }
            Data::Plain { offsets, bytes } | Data::Fsst { offsets, bytes, .. } => {
                chunk.check_plain_offsets_canonical(offsets, bytes)?;
                return Ok(()); // G13 exempt (R4-M4)
            }
            Data::RleI64 { runs, ends, values } => {
                let (lo, hi) = chunk.check_rle_i64_full(b, *runs, ends, values)?;
                (Some(lo), Some(hi))
            }
            Data::RleBool { runs, ends, first } => {
                chunk.check_rle_ends_full(b, *runs, ends)?;
                let any_false = !*first || *runs >= 2;
                let any_true = *first || *runs >= 2;
                (Some(Value::Bool(!any_false)), Some(Value::Bool(any_true)))
            }
            Data::JsonShredded { .. } => {
                chunk.check_all(None, false)?;
                return Ok(()); // JSON slots are not zoned at the outer chunk level
            }
            Data::Delta2 { offsets, bytes } => {
                chunk.check_plain_offsets_canonical(offsets, bytes)?;
                let lo = unbias(self.min);
                let hi = unbias(self.max);
                (Some(i64_value(t, lo)?), Some(i64_value(t, hi)?))
            }
            Data::FloatXor { offsets, bytes } => {
                chunk.check_plain_offsets_canonical(offsets, bytes)?;
                (
                    self.fmin.map(|f| Value::from_physical(t, Physical::F64(f))),
                    self.fmax.map(|f| Value::from_physical(t, Physical::F64(f))),
                )
            }
            Data::BlobMixed {
                inline_offsets,
                inline_bytes,
                ..
            } => {
                if let Some(offsets) = inline_offsets {
                    chunk.check_plain_offsets_canonical(offsets, inline_bytes)?;
                }
                if let Some(z) = zone {
                    let want = crate::colblock::Zone::unbounded_text(self.nulls);
                    if &want != z {
                        return Err(ColumnDecodeError::ZoneMismatch {
                            what: "zone does not match",
                            data_type: t,
                        });
                    }
                }
                return Ok(());
            }
        };
        if let Some(z) = zone {
            let values: Vec<&Value> = min.iter().chain(max.iter()).collect();
            let want = Zone::of_typed(t, &values, self.nulls);
            if &want != z {
                return Err(ColumnDecodeError::ZoneMismatch {
                    what: "zone does not match",
                    data_type: t,
                });
            }
        }
        Ok(())
    }
}

pub(super) fn check_bitmap_padding(
    b: &[u8],
    at: usize,
    n: usize,
    what: &'static str,
) -> Result<(), ColumnDecodeError> {
    let rem = n % 8;
    if rem != 0 && b[at + n.div_ceil(8) - 1] >> rem != 0 {
        return Err(ColumnDecodeError::BitmapPadding(what));
    }
    Ok(())
}

/// The value of integer-backed type `t` (`I16`, `I32`, `I64`) with integer `v`, checked (G12).
pub(super) fn i64_value(t: DataType, v: i64) -> Result<Value, ColumnDecodeError> {
    match t.physical() {
        PhysicalType::I16 => i16::try_from(v)
            .ok()
            .and_then(|x| Value::try_from_physical(t, Physical::I16(x))),
        PhysicalType::I32 => i32::try_from(v)
            .ok()
            .and_then(|x| Value::try_from_physical(t, Physical::I32(x))),
        _ => Value::try_from_physical(t, Physical::I64(v)),
    }
    .ok_or(ColumnDecodeError::IntOutOfRange {
        value: v,
        data_type: t,
    })
}

/// Whether `v` is an integer of `I64` type `t` (G12), without building a `Value` (item A10b:
/// `DataType::i64_range`, equal to `Value::try_from_physical`; building a `Value` cost about
/// 8 ns a decimal).
pub(super) fn i64_ok(t: DataType, v: i64) -> bool {
    t.i64_range().is_some_and(|(lo, hi)| lo <= v && v <= hi)
}

/// A Text, Json, Bytes, or Array value from its bytes, checked (G12).
pub(super) fn text_value(t: DataType, raw: &[u8]) -> Result<Value, ColumnDecodeError> {
    if t.physical() == PhysicalType::Bytes {
        return Ok(Value::bytes(raw));
    }
    if t.physical() == PhysicalType::Array {
        let a = rizzdb_core::ArrayVal::from_bytes(Arc::from(raw))
            .map_err(|_| ColumnDecodeError::InvalidArray("malformed array payload"))?;
        if let DataType::Array(elem) = t
            && !a.matches_elem_type(elem)
        {
            return Err(ColumnDecodeError::ArrayElemMismatch {
                found: Some(a.elem_tag()),
                expected: t,
            });
        }
        return Ok(Value::Array(a));
    }
    let s = std::str::from_utf8(raw).map_err(|_| ColumnDecodeError::InvalidUtf8)?;
    match t.physical() {
        PhysicalType::Text => Ok(Value::Text(Arc::from(s))),
        _ => {
            let j = Json::parse(s).map_err(|_| ColumnDecodeError::InvalidJson)?;
            if j.as_str() != s {
                return Err(ColumnDecodeError::JsonNotNormalized);
            }
            Ok(Value::Json(j))
        }
    }
}

/// Checks a Text, Json, Bytes, or Array slice (G12) without allocating a `Value` for Text, Bytes, or Array.
pub(super) fn check_text_bytes(t: DataType, raw: &[u8]) -> Result<(), ColumnDecodeError> {
    if t.physical() == PhysicalType::Bytes {
        return Ok(());
    }
    if t.physical() == PhysicalType::Array {
        rizzdb_core::ArrayVal::validate_bytes(raw)
            .map_err(|_| ColumnDecodeError::InvalidArray("malformed array payload"))?;
        if let DataType::Array(elem) = t
            && raw.first().copied() != Some(elem.tag())
        {
            return Err(ColumnDecodeError::ArrayElemMismatch {
                found: raw.first().copied(),
                expected: t,
            });
        }
        return Ok(());
    }
    let s = std::str::from_utf8(raw).map_err(|_| ColumnDecodeError::InvalidUtf8)?;
    if t.physical() == PhysicalType::Json {
        let j = Json::parse(s).map_err(|_| ColumnDecodeError::InvalidJson)?;
        if j.as_str() != s {
            return Err(ColumnDecodeError::JsonNotNormalized);
        }
    }
    Ok(())
}

impl FusedCheck {
    pub(super) fn fold_code(&mut self, code: usize) {
        self.used[code / 64] |= 1 << (code % 64);
        self.fold_raw(code as u64);
    }
}

/// The ends rule (G9, structural) of a PLAIN or DICT Text offsets array: the first offset 0 and
/// the bytes it spans present; returns the byte count (the last offset).
pub(super) fn plain_ends(
    b: &[u8],
    offsets: &ForHdr,
    what: &'static str,
) -> Result<usize, ColumnDecodeError> {
    let first = offsets.get(b, 0, what)?;
    let last = offsets.get(b, offsets.n - 1, what)?;
    if first != 0 {
        return Err(ColumnDecodeError::PlainFirstOffset { what, first });
    }
    let len = usize::try_from(last)
        .map_err(|_| ColumnDecodeError::PlainLastOffsetOverflow { what, last })?;
    let end = offsets
        .at
        .checked_add(packed_len(offsets.n, offsets.width))
        .and_then(|start| start.checked_add(len))
        .ok_or(ColumnDecodeError::PlainLastOffsetOverflow { what, last })?;
    if b.len() < end {
        return Err(ColumnDecodeError::PlainLastOffsetBeyond { what, last });
    }
    Ok(len)
}

/// Value `i`'s bytes of an offsets array (G9 per accessed value: non-decreasing, in bounds).
pub(super) fn slice_at<'a>(
    b: &'a [u8],
    offsets: &ForHdr,
    bytes: &Range<usize>,
    i: usize,
    what: &'static str,
) -> Result<&'a [u8], ColumnDecodeError> {
    let lo = offsets.get(b, i, what)?;
    let hi = offsets.get(b, i + 1, what)?;
    if lo > hi || hi > bytes.len() as u64 {
        return Err(ColumnDecodeError::PlainOffsetRange {
            what,
            lo,
            hi,
            len: bytes.len(),
        });
    }
    Ok(&b[bytes.start + lo as usize..bytes.start + hi as usize])
}

/// Unpacks offsets `1..offsets.n` (given `offsets.base == 0` from `plain_ends`) in blocks of 64
/// and passes each to `f`.
#[inline]
pub(super) fn for_each_offset(
    b: &[u8],
    offsets: &ForHdr,
    f: impl FnMut(u64) -> Result<(), ColumnDecodeError>,
) -> Result<(), ColumnDecodeError> {
    if offsets.n <= 1 {
        return Ok(());
    }
    for_each_offset_range(b, offsets, 1..offsets.n, f)
}

/// Unpacks offsets in `range` (given `offsets.base == 0` from `plain_ends`) in blocks of 64
/// and passes each to `f`.
#[inline]
pub(super) fn for_each_offset_range(
    b: &[u8],
    offsets: &ForHdr,
    range: Range<usize>,
    mut f: impl FnMut(u64) -> Result<(), ColumnDecodeError>,
) -> Result<(), ColumnDecodeError> {
    if range.is_empty() {
        return Ok(());
    }
    let w = usize::from(offsets.width);
    if w == 0 {
        for _ in range {
            f(0)?;
        }
        return Ok(());
    }
    let packed = offsets.packed(b);
    let mut i = range.start;
    let end = range.end;
    if (1..=56).contains(&w) && packed.len() >= 8 {
        let wide = (packed.len() - 8) * 8 / w + 1;
        // Advance to a multiple of 8 so `i * w` is byte-aligned for every width `w`.
        let first_aligned = ((i + 7) & !7).min(end);
        while i < first_aligned {
            f(unpack_one(packed, offsets.width, i))?;
            i += 1;
        }
        let mut block = [0u64; FOR_BLOCK];
        while i + FOR_BLOCK <= end && i + FOR_BLOCK <= wide {
            unpack_block(&packed[i * w / 8..], w, &mut block);
            for &hi_u64 in &block {
                f(hi_u64)?;
            }
            i += FOR_BLOCK;
        }
    }
    while i < end {
        f(unpack_one(packed, offsets.width, i))?;
        i += 1;
    }
    Ok(())
}

/// Inline lexicographical byte-slice `<`, avoiding per-row `memcmp` call overhead on short slices.
#[inline]
pub(super) fn slice_lt(a: &[u8], b: &[u8]) -> bool {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n {
        let aw = u64::from_be_bytes(a[i..i + 8].try_into().expect("8 bytes"));
        let bw = u64::from_be_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        if aw != bw {
            return aw < bw;
        }
        i += 8;
    }
    while i < n {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
        i += 1;
    }
    a.len() < b.len()
}

/// Binary-searches sorted RLE run ends (`0 < ends[0] < ... < ends[runs - 1] == q`) for the
/// run containing non-NULL index `j`. Total even on unverified structural chunks.
pub(super) fn rle_run_of(
    b: &[u8],
    ends: &ForHdr,
    runs: usize,
    j: usize,
) -> Result<usize, ColumnDecodeError> {
    let target = j as u64;
    let mut lo = 0usize;
    let mut hi = runs;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let e = ends.get(b, mid, "RLE ends")?;
        if e <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= runs {
        return Err(ColumnDecodeError::RleIndexPastRuns { index: j, runs });
    }
    Ok(lo)
}

/// Encodes FSST-compressed values: `FsstTable | FOR_u64(n + 1) offsets | compressed bytes`.
pub(super) fn fsst_encode_slice(values: &[&[u8]]) -> Option<Vec<u8>> {
    let total: usize = values.iter().map(|v| v.len()).sum();
    if total < FSST_MIN_BYTES {
        return None;
    }
    let encoder = FsstEncoder::train(values)?;
    let mut offsets = Vec::with_capacity(values.len() + 1);
    let mut payload = Vec::with_capacity((total / 2).min(1 << 20));
    offsets.push(0u64);
    for v in values {
        encoder.compress_one(v, &mut payload);
        offsets.push(payload.len() as u64);
    }
    let mut data = Vec::with_capacity(1024 + payload.len() + values.len() * 2);
    encoder.table().encode(&mut data);
    put_for_u64(&offsets, &mut data);
    data.extend_from_slice(&payload);
    Some(data)
}
