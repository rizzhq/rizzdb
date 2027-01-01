//! Order-preserving prefix-free key codec for [`ArrayVal`] (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;

use crate::array::MAX_ARRAY_DIMS;
use crate::array_val::ArrayVal;
use crate::types::{ArrayElemType, Date, Decimal, Interval, TimeMicros, TimestampMicros};
use crate::value::{EnumVal, F32, F64, Value};

const ARR_KEY_END: u8 = 0x00;
const ARR_KEY_ELEM: u8 = 0x01;
const ARR_KEY_NULL: u8 = 0x02;

const TEXT_TERMINATOR: u8 = 0x01;
const TEXT_ESCAPE: u8 = 0xFF;
const SIGN16: u16 = 1 << 15;
const SIGN32: u32 = 1 << 31;
const SIGN64: u64 = 1 << 63;
const SIGN128: u128 = 1 << 127;

const DEC_NEG_TAG: u8 = 0x40;
const DEC_ZERO_TAG: u8 = 0x80;
const DEC_POS_TAG: u8 = 0xC0;
const DEC_EXP_BIAS: i16 = 64;

/// Appends the prefix-free, order-preserving key encoding of `arr` to `out` (`docs/internals/sql-and-types.md`).
///
/// Format:
/// - For each element in row-major order: `0x01` + self-delimiting element key (non-null) or
///   `0x02` (null; sorts LAST per PostgreSQL `array_cmp`).
/// - `0x00` end-of-elements marker (shorter arrays sort first).
/// - Dimensionality tie-breaker: `ndim: u8`, `dims[i]` (`u32` BE), `lbounds[i]` (sign-flipped
///   `i32` BE).
pub(crate) fn encode_array_key(out: &mut Vec<u8>, arr: &ArrayVal) {
    for v in arr.iter() {
        if matches!(v, Value::Null) {
            out.push(ARR_KEY_NULL);
            continue;
        }
        out.push(ARR_KEY_ELEM);
        encode_key_elem(out, &v);
    }
    out.push(ARR_KEY_END);
    let ndim = arr.ndims() as u8;
    out.push(ndim);
    for d in arr.dims() {
        out.extend_from_slice(&(d as u32).to_be_bytes());
    }
    for lb in arr.lbounds() {
        let bits = u32::from_ne_bytes(lb.to_ne_bytes()) ^ SIGN32;
        out.extend_from_slice(&bits.to_be_bytes());
    }
}

/// Byte length of the lossless `(months, days)` trailer appended for an `INTERVAL[]` ordered-index
/// component (`8` bytes per non-NULL element; `0` for non-interval arrays; `docs/internals/sql-and-types.md`).
pub(crate) fn array_interval_trailer_len(arr: &ArrayVal) -> usize {
    if arr.elem_tag() != ArrayElemType::TAG_INTERVAL {
        return 0;
    }
    let non_null = arr.iter().filter(|v| !matches!(v, Value::Null)).count();
    non_null.saturating_mul(8)
}

/// Appends the unflipped lossless `(months: i32 BE, days: i32 BE)` trailer for every non-NULL
/// element of an `INTERVAL[]` value (`docs/internals/sql-and-types.md`).
pub(crate) fn push_array_interval_trailer(arr: &ArrayVal, mut push: impl FnMut(&[u8])) {
    debug_assert_eq!(arr.elem_tag(), ArrayElemType::TAG_INTERVAL);
    for v in arr.iter() {
        if let Value::Interval(iv) = v {
            push(&iv.months().to_be_bytes());
            push(&iv.days().to_be_bytes());
        }
    }
}

/// Parsed sort-key portion of an `INTERVAL[]` component awaiting its post-tuple lossless trailer.
pub(crate) struct IntervalArraySortParts {
    dims: Vec<usize>,
    lbounds: Vec<i32>,
    spans: Vec<Option<i128>>,
}

impl IntervalArraySortParts {
    /// Consumes `(months, days)` trailer entries for each non-NULL element from `trailer` and
    /// reconstructs the exact [`ArrayVal`] (`docs/internals/sql-and-types.md`).
    pub(crate) fn finish_with_trailer(self, trailer: &mut &[u8]) -> Option<ArrayVal> {
        let mut values = Vec::with_capacity(self.spans.len());
        for opt_span in self.spans {
            match opt_span {
                None => values.push(Value::Null),
                Some(span) => {
                    let (m_bytes, rest) = trailer.split_first_chunk::<4>()?;
                    let (d_bytes, rest) = rest.split_first_chunk::<4>()?;
                    *trailer = rest;
                    let months = i32::from_be_bytes(*m_bytes);
                    let days = i32::from_be_bytes(*d_bytes);
                    let iv = Interval::from_span_and_months_days(span, months, days)?;
                    values.push(Value::Interval(iv));
                }
            }
        }
        ArrayVal::from_values(ArrayElemType::Interval, &self.dims, &self.lbounds, &values).ok()
    }
}

/// Decodes the sort-key component of an `INTERVAL[]` column (without yet consuming its lossless
/// trailer) into `(IntervalArraySortParts, remaining_bytes)`.
pub(crate) fn decode_interval_array_sort_xor(
    mut bytes: &[u8],
    flip: u8,
) -> Option<(IntervalArraySortParts, &[u8])> {
    let mask128 = if flip != 0 { u128::MAX } else { 0 };
    let mut spans = Vec::new();
    loop {
        let (&tag_raw, rest) = bytes.split_first()?;
        bytes = rest;
        match tag_raw ^ flip {
            ARR_KEY_END => break,
            ARR_KEY_NULL => spans.push(None),
            ARR_KEY_ELEM => {
                let (head, next) = bytes.split_first_chunk::<16>()?;
                let raw = (u128::from_be_bytes(*head) ^ mask128) ^ SIGN128;
                let span = i128::from_ne_bytes(raw.to_ne_bytes());
                spans.push(Some(span));
                bytes = next;
            }
            _ => return None,
        }
    }
    let (dims, lbounds, bytes) = decode_array_dims_xor(bytes, flip)?;
    validate_array_dims_for_len(&dims, spans.len())?;
    Some((
        IntervalArraySortParts {
            dims,
            lbounds,
            spans,
        },
        bytes,
    ))
}

fn decode_array_dims_xor(mut bytes: &[u8], flip: u8) -> Option<(Vec<usize>, Vec<i32>, &[u8])> {
    let (&ndim_raw, rest) = bytes.split_first()?;
    bytes = rest;
    let ndim = (ndim_raw ^ flip) as usize;
    if ndim > MAX_ARRAY_DIMS {
        return None;
    }
    let mask32 = if flip != 0 { u32::MAX } else { 0 };
    let mut dims = Vec::with_capacity(ndim);
    for _ in 0..ndim {
        let (head, rest) = bytes.split_first_chunk::<4>()?;
        bytes = rest;
        dims.push((u32::from_be_bytes(*head) ^ mask32) as usize);
    }
    let mut lbounds = Vec::with_capacity(ndim);
    for _ in 0..ndim {
        let (head, rest) = bytes.split_first_chunk::<4>()?;
        bytes = rest;
        let bits = (u32::from_be_bytes(*head) ^ mask32) ^ SIGN32;
        lbounds.push(i32::from_ne_bytes(bits.to_ne_bytes()));
    }
    Some((dims, lbounds, bytes))
}

fn validate_array_dims_for_len(dims: &[usize], len: usize) -> Option<()> {
    if dims.is_empty() {
        return (len == 0).then_some(());
    }
    let mut total = 1usize;
    for &d in dims {
        if d == 0 {
            return None;
        }
        total = total.checked_mul(d)?;
    }
    (total == len).then_some(())
}

/// Decodes one order-preserving array key component (with bytes XORed by `flip`: `0x00` ASC,
/// `0xFF` DESC) back into `(ArrayVal, remaining_bytes)`.
///
/// For `ArrayElemType::Interval` without a lossless trailer (prefix decoding), reconstructs each
/// element via [`Interval::from_span_micros_canonical`]. Full entry decoding uses
/// [`decode_interval_array_sort_xor`] + [`IntervalArraySortParts::finish_with_trailer`].
pub(crate) fn decode_array_key_xor(
    mut bytes: &[u8],
    elem: ArrayElemType,
    flip: u8,
) -> Option<(ArrayVal, &[u8])> {
    if matches!(elem, ArrayElemType::Json) {
        return None;
    }
    let mut values = Vec::new();
    loop {
        let (&tag_raw, rest) = bytes.split_first()?;
        bytes = rest;
        match tag_raw ^ flip {
            ARR_KEY_END => break,
            ARR_KEY_NULL => values.push(Value::Null),
            ARR_KEY_ELEM => {
                let (v, next) = decode_key_elem_xor(bytes, elem, flip)?;
                values.push(v);
                bytes = next;
            }
            _ => return None,
        }
    }
    let (dims, lbounds, bytes) = decode_array_dims_xor(bytes, flip)?;
    let arr = ArrayVal::from_values(elem, &dims, &lbounds, &values).ok()?;
    Some((arr, bytes))
}

fn push_escaped_bytes(out: &mut Vec<u8>, mut rest: &[u8]) {
    while let Some(at) = rest.iter().position(|&b| b == 0) {
        out.extend_from_slice(&rest[..=at]);
        out.push(TEXT_ESCAPE);
        rest = &rest[at + 1..];
    }
    out.extend_from_slice(rest);
    out.extend_from_slice(&[0, TEXT_TERMINATOR]);
}

fn decode_escaped_bytes_xor(bytes: &[u8], flip: u8) -> Option<(Vec<u8>, &[u8])> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        match *bytes.get(i)? ^ flip {
            0 => match *bytes.get(i + 1)? ^ flip {
                TEXT_TERMINATOR => return Some((out, &bytes[i + 2..])),
                TEXT_ESCAPE => {
                    out.push(0);
                    i += 2;
                }
                _ => return None,
            },
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
}

fn encode_decimal_key(out: &mut Vec<u8>, d: Decimal) {
    let (scale, units) = d.canonical_key();
    if units == 0 {
        out.push(DEC_ZERO_TAG);
        return;
    }
    let neg = units < 0;
    let abs_u = units.unsigned_abs();
    let digits = abs_u.to_string();
    let exp = (digits.len() as i16) - i16::from(scale);
    let exp_byte = (exp + DEC_EXP_BIAS) as u8;
    if neg {
        out.push(DEC_NEG_TAG);
        out.push(!exp_byte);
        for b in digits.bytes() {
            out.push(!b);
        }
        out.push(!0u8);
    } else {
        out.push(DEC_POS_TAG);
        out.push(exp_byte);
        out.extend_from_slice(digits.as_bytes());
        out.push(0u8);
    }
}

fn decode_decimal_key_xor(bytes: &[u8], flip: u8) -> Option<(Decimal, &[u8])> {
    let (&tag_raw, rest) = bytes.split_first()?;
    match tag_raw ^ flip {
        DEC_ZERO_TAG => Some((Decimal::new(0, 0).ok()?, rest)),
        tag @ (DEC_POS_TAG | DEC_NEG_TAG) => {
            let neg = tag == DEC_NEG_TAG;
            let inner_flip = if neg { flip ^ 0xFF } else { flip };
            let (&exp_raw, mut rest) = rest.split_first()?;
            let exp = i16::from(exp_raw ^ inner_flip) - DEC_EXP_BIAS;
            let mut digits = Vec::new();
            loop {
                let (&b_raw, next) = rest.split_first()?;
                rest = next;
                let b = b_raw ^ inner_flip;
                if b == 0 {
                    break;
                }
                if !b.is_ascii_digit() {
                    return None;
                }
                digits.push(b);
            }
            if digits.is_empty() || digits[0] == b'0' {
                return None;
            }
            let digits_str = core::str::from_utf8(&digits).ok()?;
            let mag: i128 = digits_str.parse().ok()?;
            let dlen = digits.len() as i16;
            let scale = if exp >= dlen {
                if exp != dlen {
                    return None;
                }
                0u8
            } else {
                if *digits.last()? == b'0' {
                    return None;
                }
                u8::try_from(dlen - exp).ok()?
            };
            let signed = if neg { mag.checked_neg()? } else { mag };
            let dec = Decimal::new(signed, scale).ok()?;
            Some((dec, rest))
        }
        _ => None,
    }
}

fn encode_key_elem(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Bool(b) => out.push(u8::from(*b)),
        Value::Int16(n) => {
            out.extend_from_slice(&(u16::from_ne_bytes(n.to_ne_bytes()) ^ SIGN16).to_be_bytes());
        }
        Value::Int32(n) => {
            out.extend_from_slice(&(u32::from_ne_bytes(n.to_ne_bytes()) ^ SIGN32).to_be_bytes());
        }
        Value::Int64(n) => {
            out.extend_from_slice(&(u64::from_ne_bytes(n.to_ne_bytes()) ^ SIGN64).to_be_bytes());
        }
        Value::Float32(f) => {
            let bits = f.get().to_bits();
            let enc = if bits & SIGN32 == 0 {
                bits ^ SIGN32
            } else {
                !bits
            };
            out.extend_from_slice(&enc.to_be_bytes());
        }
        Value::Float64(f) => {
            let bits = f.get().to_bits();
            let enc = if bits & SIGN64 == 0 {
                bits ^ SIGN64
            } else {
                !bits
            };
            out.extend_from_slice(&enc.to_be_bytes());
        }
        Value::Text(s) => push_escaped_bytes(out, s.as_bytes()),
        Value::Bytes(b) => push_escaped_bytes(out, b),
        Value::Decimal(d) => encode_decimal_key(out, *d),
        Value::Date(d) => {
            let days = d.days();
            out.extend_from_slice(&(u32::from_ne_bytes(days.to_ne_bytes()) ^ SIGN32).to_be_bytes());
        }
        Value::Timestamp(t) | Value::Timestamptz(t) => {
            let m = t.micros();
            out.extend_from_slice(&(u64::from_ne_bytes(m.to_ne_bytes()) ^ SIGN64).to_be_bytes());
        }
        Value::Time(t) => {
            let m = t.micros();
            out.extend_from_slice(&(u64::from_ne_bytes(m.to_ne_bytes()) ^ SIGN64).to_be_bytes());
        }
        Value::Interval(iv) => {
            let span = iv.span_micros();
            out.extend_from_slice(
                &(u128::from_ne_bytes(span.to_ne_bytes()) ^ SIGN128).to_be_bytes(),
            );
        }
        Value::Uuid(u) => out.extend_from_slice(u),
        Value::Enum(ev) => {
            out.extend_from_slice(
                &(u64::from_ne_bytes(ev.sort_order.to_ne_bytes()) ^ SIGN64).to_be_bytes(),
            );
        }
        Value::Null | Value::Json(_) | Value::Array(_) => {
            panic!("{v:?} cannot be an ordered array key element (docs/internals/sql-and-types.md)")
        }
    }
}

fn decode_key_elem_xor(bytes: &[u8], elem: ArrayElemType, flip: u8) -> Option<(Value, &[u8])> {
    let mask16 = if flip != 0 { u16::MAX } else { 0 };
    let mask32 = if flip != 0 { u32::MAX } else { 0 };
    let mask64 = if flip != 0 { u64::MAX } else { 0 };
    let mask128 = if flip != 0 { u128::MAX } else { 0 };
    match elem {
        ArrayElemType::Bool => match *bytes.first()? ^ flip {
            0 => Some((Value::Bool(false), &bytes[1..])),
            1 => Some((Value::Bool(true), &bytes[1..])),
            _ => None,
        },
        ArrayElemType::Int16 => {
            let (head, rest) = bytes.split_first_chunk::<2>()?;
            let raw = (u16::from_be_bytes(*head) ^ mask16) ^ SIGN16;
            Some((Value::Int16(i16::from_ne_bytes(raw.to_ne_bytes())), rest))
        }
        ArrayElemType::Int32 => {
            let (head, rest) = bytes.split_first_chunk::<4>()?;
            let raw = (u32::from_be_bytes(*head) ^ mask32) ^ SIGN32;
            Some((Value::Int32(i32::from_ne_bytes(raw.to_ne_bytes())), rest))
        }
        ArrayElemType::Int64 => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let raw = (u64::from_be_bytes(*head) ^ mask64) ^ SIGN64;
            Some((Value::Int64(i64::from_ne_bytes(raw.to_ne_bytes())), rest))
        }
        ArrayElemType::Float32 => {
            let (head, rest) = bytes.split_first_chunk::<4>()?;
            let enc = u32::from_be_bytes(*head) ^ mask32;
            let bits = if enc & SIGN32 == 0 {
                !enc
            } else {
                enc ^ SIGN32
            };
            let f = F32::new(f32::from_bits(bits));
            if f.get().to_bits() != bits {
                return None;
            }
            Some((Value::Float32(f), rest))
        }
        ArrayElemType::Float64 => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let enc = u64::from_be_bytes(*head) ^ mask64;
            let bits = if enc & SIGN64 == 0 {
                !enc
            } else {
                enc ^ SIGN64
            };
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return None;
            }
            Some((Value::Float64(f), rest))
        }
        ArrayElemType::Text => {
            let (raw, rest) = decode_escaped_bytes_xor(bytes, flip)?;
            let s = core::str::from_utf8(&raw).ok()?;
            Some((Value::Text(Arc::from(s)), rest))
        }
        ArrayElemType::Bytes => {
            let (raw, rest) = decode_escaped_bytes_xor(bytes, flip)?;
            Some((Value::Bytes(Arc::from(raw)), rest))
        }
        ArrayElemType::Decimal { .. } => {
            let (d, rest) = decode_decimal_key_xor(bytes, flip)?;
            Some((Value::Decimal(d), rest))
        }
        ArrayElemType::Date => {
            let (head, rest) = bytes.split_first_chunk::<4>()?;
            let raw = (u32::from_be_bytes(*head) ^ mask32) ^ SIGN32;
            let d = Date::from_days(i32::from_ne_bytes(raw.to_ne_bytes())).ok()?;
            Some((Value::Date(d), rest))
        }
        ArrayElemType::Timestamp => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let raw = (u64::from_be_bytes(*head) ^ mask64) ^ SIGN64;
            let t = TimestampMicros::from_micros(i64::from_ne_bytes(raw.to_ne_bytes())).ok()?;
            Some((Value::Timestamp(t), rest))
        }
        ArrayElemType::Timestamptz => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let raw = (u64::from_be_bytes(*head) ^ mask64) ^ SIGN64;
            let t = TimestampMicros::from_micros(i64::from_ne_bytes(raw.to_ne_bytes())).ok()?;
            Some((Value::Timestamptz(t), rest))
        }
        ArrayElemType::Time => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let raw = (u64::from_be_bytes(*head) ^ mask64) ^ SIGN64;
            let t = TimeMicros::from_micros(i64::from_ne_bytes(raw.to_ne_bytes())).ok()?;
            Some((Value::Time(t), rest))
        }
        ArrayElemType::Interval => {
            let (head, rest) = bytes.split_first_chunk::<16>()?;
            let raw = (u128::from_be_bytes(*head) ^ mask128) ^ SIGN128;
            let span = i128::from_ne_bytes(raw.to_ne_bytes());
            let iv = Interval::from_span_micros_canonical(span)?;
            Some((Value::Interval(iv), rest))
        }
        ArrayElemType::Enum(id) => {
            let (head, rest) = bytes.split_first_chunk::<8>()?;
            let raw = (u64::from_be_bytes(*head) ^ mask64) ^ SIGN64;
            let sort_order = i64::from_ne_bytes(raw.to_ne_bytes());
            Some((Value::Enum(EnumVal::new(id, sort_order)), rest))
        }
        ArrayElemType::Uuid => {
            let (head, rest) = bytes.split_first_chunk::<16>()?;
            let mut u = *head;
            if flip != 0 {
                for b in &mut u {
                    *b ^= flip;
                }
            }
            Some((Value::Uuid(u), rest))
        }
        ArrayElemType::Json => None,
    }
}
