//! Shared parts of the column-primary row tree's runs: the column specs, the block format byte,
//! bit packing, and the zone maps with their conservative `may_match`. Run format 2's row groups
//! are [`crate::group`], their chunk encodings [`crate::encoding`]; legacy format-1 column blocks
//! (format byte 1) are refused (G0).

use std::sync::Arc;

use rizzdb_core::{
    Column, ColumnVec, DataType, F64, Physical, PhysicalType, Timestamp, Value, ValueRange,
};

/// Longest Text zone bound kept.
pub const ZONE_TEXT_LEN: usize = 16;

/// A table column as a column block sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColumnSpec {
    /// The column's type.
    pub data_type: DataType,
    /// Whether NULL is allowed (rule C8).
    pub nullable: bool,
}

/// How a run's data blocks are encoded (run header byte 17).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BlockFormat {
    /// Entries (key, ts, kind, value), row images as `put_row` (byte 0).
    Entries,
    /// Run format 2: row groups of column chunks, for the row tree of a table with these columns
    /// (byte 2; byte 1, the legacy column-block format, is refused: G0).
    Columns(Arc<[ColumnSpec]>),
}

impl BlockFormat {
    /// The persisted format byte.
    pub fn tag(&self) -> u8 {
        match self {
            BlockFormat::Entries => 0,
            BlockFormat::Columns(_) => 2,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Bit packing

/// Bits needed for `v` (0 for 0).
pub fn width_of(v: u64) -> u8 {
    u8::try_from(64 - v.leading_zeros()).expect("≤ 64")
}

/// Bytes of `count` values of `width` bits.
pub fn packed_len(count: usize, width: u8) -> usize {
    (count * usize::from(width)).div_ceil(8)
}

/// Appends `values` packed LSB-first at `width` bits each (padding bits 0).
pub fn pack(values: impl IntoIterator<Item = u64>, width: u8, out: &mut Vec<u8>) {
    pack_with(values, width, |b| out.push(b));
}

pub(crate) fn pack_with(
    values: impl IntoIterator<Item = u64>,
    width: u8,
    mut emit: impl FnMut(u8),
) {
    if width == 0 {
        return;
    }
    let mut acc: u128 = 0;
    let mut bits = 0u32;
    let w = u32::from(width);
    for v in values {
        debug_assert!(
            width == 64 || v >> width == 0,
            "value {v} exceeds {width} bits"
        );
        acc |= u128::from(v) << bits;
        bits += w;
        while bits >= 8 {
            emit((acc & 0xFF) as u8);
            acc >>= 8;
            bits -= 8;
        }
    }
    if bits > 0 {
        emit((acc & 0xFF) as u8);
    }
}

/// Value `i` of a packed array (`bytes` holds at least `packed_len(i + 1, width)` bytes).
pub fn unpack_one(bytes: &[u8], width: u8, i: usize) -> u64 {
    if width == 0 {
        return 0;
    }
    let w = usize::from(width);
    let bit = i * w;
    let first = bit / 8;
    // Item A10b: one unaligned 8-byte load when the window lies inside `bytes` (widths up to
    // 56 fit a word at any bit offset), as the word-wise decode does.
    if w <= 56
        && let Some(window) = bytes.get(first..first + 8)
    {
        let word = u64::from_le_bytes(window.try_into().expect("8 bytes"));
        return (word >> (bit % 8)) & ((1u64 << w) - 1);
    }
    let mut v: u128 = 0;
    let last = (bit + w - 1) / 8;
    for (k, b) in bytes[first..=last].iter().enumerate() {
        v |= u128::from(*b) << (8 * k);
    }
    let v = v >> (bit % 8);
    if w == 64 {
        v as u64
    } else {
        (v as u64) & ((1u64 << w) - 1)
    }
}

// ---------------------------------------------------------------------------------------------
// Zone maps

/// A zone bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneValue {
    /// The integer of an `I64` type (`Int64`, narrow decimal units, days, microseconds; docs/internals/sql-and-types.md:
    /// physical order is logical order).
    Int(i64),
    /// The integer of an `I128` type (wide decimal units; docs/internals/sql-and-types.md).
    Int128(i128),
    /// Float64 (canonical, `F64` order).
    Float(F64),
    /// Bool.
    Bool(bool),
    /// Text, as bytes (at most [`ZONE_TEXT_LEN`]).
    Bytes(Box<[u8]>),
}

/// The zone map of one slot of one block (rule C11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    /// NULL slots among the block's puts.
    pub nulls: u32,
    /// The minimum (`None` iff the slot has no non-NULL value).
    pub min: Option<ZoneValue>,
    /// The maximum or its rounding up; `None` if there is no value or the bound is unbounded.
    pub max: Option<ZoneValue>,
    /// Text: `max` was rounded up from a longer maximum.
    pub rounded: bool,
}

const ZF_VALUES: u8 = 1;
const ZF_ROUNDED: u8 = 2;
const ZF_UNBOUNDED: u8 = 4;

impl Zone {
    /// The zone of non-NULL `values` (one slot of a block) with `nulls` NULLs: tight bounds,
    /// Text truncated and rounded up (C11).
    pub fn of(values: &[&Value], nulls: u32) -> Self {
        let Some(min) = values.iter().min() else {
            return Zone {
                nulls,
                min: None,
                max: None,
                rounded: false,
            };
        };
        let max = values.iter().max().expect("non-empty");
        Self::from_physical_bounds(min.physical(), max.physical(), nulls)
    }

    /// Like [`Zone::of`], using `t`'s physical type so small-magnitude values in wide `I128`
    /// columns always emit [`ZoneValue::Int128`].
    pub fn of_typed(t: DataType, values: &[&Value], nulls: u32) -> Self {
        let Some(min) = values.iter().min() else {
            return Zone {
                nulls,
                min: None,
                max: None,
                rounded: false,
            };
        };
        let max = values.iter().max().expect("non-empty");
        Self::from_physical_bounds(min.physical_for(t), max.physical_for(t), nulls)
    }

    fn from_physical_bounds(min_p: Physical<'_>, max_p: Physical<'_>, nulls: u32) -> Self {
        let (min, max, rounded) = match (min_p, max_p) {
            (Physical::I16(a), Physical::I16(b)) => (
                ZoneValue::Int(i64::from(a)),
                Some(ZoneValue::Int(i64::from(b))),
                false,
            ),
            (Physical::I32(a), Physical::I32(b)) => (
                ZoneValue::Int(i64::from(a)),
                Some(ZoneValue::Int(i64::from(b))),
                false,
            ),
            (Physical::I64(a), Physical::I64(b)) => {
                (ZoneValue::Int(a), Some(ZoneValue::Int(b)), false)
            }
            (Physical::I128(a), Physical::I128(b)) => {
                (ZoneValue::Int128(a), Some(ZoneValue::Int128(b)), false)
            }
            (Physical::I64(a), Physical::I128(b)) => (
                ZoneValue::Int128(i128::from(a)),
                Some(ZoneValue::Int128(b)),
                false,
            ),
            (Physical::I128(a), Physical::I64(b)) => (
                ZoneValue::Int128(a),
                Some(ZoneValue::Int128(i128::from(b))),
                false,
            ),
            (Physical::Interval(a), Physical::Interval(b)) => (
                ZoneValue::Int128(a.span_micros()),
                Some(ZoneValue::Int128(b.span_micros())),
                false,
            ),
            (Physical::F32(a), Physical::F32(b)) => (
                ZoneValue::Float(F64::new(f64::from(a.get()))),
                Some(ZoneValue::Float(F64::new(f64::from(b.get())))),
                false,
            ),
            (Physical::F64(a), Physical::F64(b)) => {
                (ZoneValue::Float(a), Some(ZoneValue::Float(b)), false)
            }
            (Physical::Bool(a), Physical::Bool(b)) => {
                (ZoneValue::Bool(a), Some(ZoneValue::Bool(b)), false)
            }
            (Physical::Text(a), Physical::Text(b)) => Self::text_bounds(a.as_bytes(), b.as_bytes()),
            (a, b) => unreachable!("zone of {a:?} and {b:?}"),
        };
        Zone {
            nulls,
            min: Some(min),
            max,
            rounded,
        }
    }

    fn text_bounds(lo: &[u8], hi: &[u8]) -> (ZoneValue, Option<ZoneValue>, bool) {
        let lo = ZoneValue::Bytes(lo[..lo.len().min(ZONE_TEXT_LEN)].into());
        if hi.len() <= ZONE_TEXT_LEN {
            (lo, Some(ZoneValue::Bytes(hi.into())), false)
        } else {
            match round_up(&hi[..ZONE_TEXT_LEN]) {
                Some(up) => (lo, Some(ZoneValue::Bytes(up.into())), true),
                None => (lo, None, false),
            }
        }
    }

    /// Unbounded Text zone (`min = ""`, `max = None`) with exact `nulls` count, used for
    /// [`crate::encoding::Encoding::BlobMixed`] Text columns so zone pruning never drops rows
    /// while `IS NULL` / `IS NOT NULL` checks remain exact (`ADR-0089`).
    #[must_use]
    pub fn unbounded_text(nulls: u32) -> Self {
        Self {
            nulls,
            min: Some(ZoneValue::Bytes(Box::from(&[][..]))),
            max: None,
            rounded: false,
        }
    }

    /// Computes a zone map directly over `col`'s physical vector and validity mask with zero
    /// `Value` clones or temporary `Vec` allocations.
    pub fn of_column(col: &Column) -> Self {
        let validity = col.validity();
        let mut nulls = 0u32;
        match col.data() {
            ColumnVec::Int16(v) => {
                let mut bounds: Option<(i16, i16)> = None;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Int(i64::from(lo))),
                        max: Some(ZoneValue::Int(i64::from(hi))),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Int32(v) => {
                let mut bounds: Option<(i32, i32)> = None;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Int(i64::from(lo))),
                        max: Some(ZoneValue::Int(i64::from(hi))),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Int64(v) => {
                let mut bounds: Option<(i64, i64)> = None;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Int(lo)),
                        max: Some(ZoneValue::Int(hi)),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Int128(v) => {
                let mut bounds: Option<(i128, i128)> = None;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Int128(lo)),
                        max: Some(ZoneValue::Int128(hi)),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Interval(v) => {
                let mut bounds: Option<(i128, i128)> = None;
                for (&iv, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    let x = iv.span_micros();
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Int128(lo)),
                        max: Some(ZoneValue::Int128(hi)),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Float32(v) => {
                let mut bounds: Option<(rizzdb_core::F32, rizzdb_core::F32)> = None;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Float(F64::new(f64::from(lo.get())))),
                        max: Some(ZoneValue::Float(F64::new(f64::from(hi.get())))),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Float64(v) => {
                let mut bounds: Option<(F64, F64)> = None;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(x), hi.max(x)),
                        None => (x, x),
                    });
                }
                match bounds {
                    Some((lo, hi)) => Zone {
                        nulls,
                        min: Some(ZoneValue::Float(lo)),
                        max: Some(ZoneValue::Float(hi)),
                        rounded: false,
                    },
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Bool(v) => {
                let mut has_false = false;
                let mut has_true = false;
                for (&x, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    if x {
                        has_true = true;
                    } else {
                        has_false = true;
                    }
                }
                if !has_false && !has_true {
                    Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    }
                } else {
                    Zone {
                        nulls,
                        min: Some(ZoneValue::Bool(!has_false)),
                        max: Some(ZoneValue::Bool(has_true)),
                        rounded: false,
                    }
                }
            }
            ColumnVec::Text(v) => {
                let mut bounds: Option<(&str, &str)> = None;
                for (s, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    let sr = s.as_ref();
                    bounds = Some(match bounds {
                        Some((lo, hi)) => {
                            (if sr < lo { sr } else { lo }, if sr > hi { sr } else { hi })
                        }
                        None => (sr, sr),
                    });
                }
                match bounds {
                    Some((lo, hi)) => {
                        let (min, max, rounded) = Self::text_bounds(lo.as_bytes(), hi.as_bytes());
                        Zone {
                            nulls,
                            min: Some(min),
                            max,
                            rounded,
                        }
                    }
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            ColumnVec::Dict(d) => {
                let mut bounds: Option<(&str, &str)> = None;
                for (&code, &ok) in d.codes.iter().zip(validity.iter()) {
                    if !ok {
                        nulls += 1;
                        continue;
                    }
                    let sr = d.string(code).as_ref();
                    bounds = Some(match bounds {
                        Some((lo, hi)) => {
                            (if sr < lo { sr } else { lo }, if sr > hi { sr } else { hi })
                        }
                        None => (sr, sr),
                    });
                }
                match bounds {
                    Some((lo, hi)) => {
                        let (min, max, rounded) = Self::text_bounds(lo.as_bytes(), hi.as_bytes());
                        Zone {
                            nulls,
                            min: Some(min),
                            max,
                            rounded,
                        }
                    }
                    None => Zone {
                        nulls,
                        min: None,
                        max: None,
                        rounded: false,
                    },
                }
            }
            other => unreachable!("zone of {other:?}"),
        }
    }

    /// The zone of a `Text` slot from its minimum and maximum UTF-8 byte slices and `nulls`
    /// NULLs (C11), without allocating `Value`s for every row.
    pub(crate) fn of_text_bytes(min: Option<&[u8]>, max: Option<&[u8]>, nulls: u32) -> Self {
        let (Some(lo), Some(hi)) = (min, max) else {
            return Zone {
                nulls,
                min: None,
                max: None,
                rounded: false,
            };
        };
        let lo = ZoneValue::Bytes(lo[..lo.len().min(ZONE_TEXT_LEN)].into());
        let (max, rounded) = if hi.len() <= ZONE_TEXT_LEN {
            (Some(ZoneValue::Bytes(hi.into())), false)
        } else {
            match round_up(&hi[..ZONE_TEXT_LEN]) {
                Some(up) => (Some(ZoneValue::Bytes(up.into())), true),
                None => (None, false),
            }
        };
        Zone {
            nulls,
            min: Some(lo),
            max,
            rounded,
        }
    }

    /// The prefix with its last byte below 0xFF incremented and the bytes after it dropped:
    /// greater than every byte string that starts with `prefix`; `None` if all are 0xFF.
    #[cfg(test)]
    pub(crate) fn rounded_up(prefix: &[u8]) -> Option<Vec<u8>> {
        round_up(prefix)
    }

    /// Whether some non-NULL value of the slot could lie in `range` (no false negatives).
    pub fn may_match(&self, range: &ValueRange) -> bool {
        use std::cmp::Ordering;
        // The range has the column's type (`ValueRange::validate`), so physical values
        // compare as logical ones.
        let cmp = |z: &ZoneValue, v: &Value| -> Option<Ordering> {
            match (z, v.physical()) {
                (ZoneValue::Int(a), Physical::I16(b)) => Some(a.cmp(&i64::from(b))),
                (ZoneValue::Int(a), Physical::I32(b)) => Some(a.cmp(&i64::from(b))),
                (ZoneValue::Int(a), Physical::I64(b)) => Some(a.cmp(&b)),
                (ZoneValue::Int128(a), Physical::I128(b)) => Some(a.cmp(&b)),
                (ZoneValue::Int128(a), Physical::I64(b)) => Some(a.cmp(&i128::from(b))),
                (ZoneValue::Int128(a), Physical::Interval(b)) => Some(a.cmp(&b.span_micros())),
                (ZoneValue::Float(a), Physical::F32(b)) => {
                    Some(a.cmp(&F64::new(f64::from(b.get()))))
                }
                (ZoneValue::Float(a), Physical::F64(b)) => Some(a.cmp(&b)),
                (ZoneValue::Bool(a), Physical::Bool(b)) => Some(a.cmp(&b)),
                (ZoneValue::Bytes(a), Physical::Text(b)) => Some((**a).cmp(b.as_bytes())),
                _ => None,
            }
        };
        self.may_match_cmp(range.lower.as_ref(), range.upper.as_ref(), cmp)
    }

    /// `Int64` equivalent of [`Self::may_match`] (shared bound logic, zero `Value` drop glue).
    #[cfg(kani)]
    pub(crate) fn may_match_i64(
        &self,
        lower: std::ops::Bound<&i64>,
        upper: std::ops::Bound<&i64>,
    ) -> bool {
        self.may_match_cmp(lower, upper, |z, v| match z {
            ZoneValue::Int(a) => Some(a.cmp(v)),
            _ => None,
        })
    }

    /// `F64` equivalent of [`Self::may_match`] (shared bound logic, zero `Value` drop glue).
    #[cfg(kani)]
    pub(crate) fn may_match_f64(
        &self,
        lower: std::ops::Bound<&F64>,
        upper: std::ops::Bound<&F64>,
    ) -> bool {
        self.may_match_cmp(lower, upper, |z, v| match z {
            ZoneValue::Float(a) => Some(a.cmp(v)),
            _ => None,
        })
    }

    /// Byte-slice equivalent of [`Self::may_match`] for `Text` zones (shared bound logic, zero
    /// `Value`/`Arc<str>` allocation).
    #[cfg(kani)]
    pub(crate) fn may_match_text_bytes(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> bool {
        self.may_match_cmp(lower, upper, |z, b| match z {
            ZoneValue::Bytes(a) => Some((**a).cmp(b)),
            _ => None,
        })
    }

    fn may_match_cmp<T: ?Sized>(
        &self,
        lower: std::ops::Bound<&T>,
        upper: std::ops::Bound<&T>,
        cmp: impl Fn(&ZoneValue, &T) -> Option<std::cmp::Ordering>,
    ) -> bool {
        use std::cmp::Ordering;
        use std::ops::Bound;
        let Some(min) = &self.min else {
            return false; // only NULLs: NULL never matches
        };
        // Below the upper bound: min ≤ u (or < u).
        let above = match upper {
            Bound::Unbounded => true,
            Bound::Included(u) => cmp(min, u).is_none_or(|o| o != Ordering::Greater),
            Bound::Excluded(u) => cmp(min, u).is_none_or(|o| o == Ordering::Less),
        };
        // Above the lower bound: max ≥ l (or > l); an unbounded max always is.
        let below = match (lower, &self.max) {
            (Bound::Unbounded, _) | (_, None) => true,
            (Bound::Included(l), Some(max)) => cmp(max, l).is_none_or(|o| o != Ordering::Less),
            (Bound::Excluded(l), Some(max)) => cmp(max, l).is_none_or(|o| o == Ordering::Greater),
        };
        above && below
    }

    /// Whether some non-NULL value of a `Text` slot could satisfy `filter` (no false negatives).
    pub fn may_match_text(&self, filter: &rizzdb_core::TextFilter) -> bool {
        let Some(ZoneValue::Bytes(min_b)) = &self.min else {
            return false; // only NULLs: NULL never matches
        };
        let max_b = match &self.max {
            Some(ZoneValue::Bytes(b)) => Some(&**b),
            _ => None,
        };
        // Non-rounded equal bounds imply every non-NULL value equals `min_b` exactly.
        if !self.rounded
            && max_b == Some(&**min_b)
            && let Ok(s) = std::str::from_utf8(min_b)
        {
            return filter.matches_str(s);
        }
        if !filter.negated {
            match &filter.pattern {
                rizzdb_core::LikePattern::Exact(p) => {
                    let pb = p.as_bytes();
                    if &**min_b > pb {
                        return false;
                    }
                    if let Some(mb) = max_b
                        && mb < pb
                    {
                        return false;
                    }
                }
                rizzdb_core::LikePattern::Pieces { prefix, .. } if !prefix.is_empty() => {
                    let pb = prefix.as_bytes();
                    if let Some(mb) = max_b
                        && mb < pb
                    {
                        return false;
                    }
                    if let Some(upper) = round_up(pb)
                        && &**min_b >= upper.as_slice()
                    {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }

    /// Heap bytes outside the struct (Text bounds).
    pub fn heap_bytes(&self) -> usize {
        [&self.min, &self.max]
            .into_iter()
            .flatten()
            .map(|v| match v {
                ZoneValue::Bytes(b) => b.len(),
                ZoneValue::Int(_)
                | ZoneValue::Int128(_)
                | ZoneValue::Float(_)
                | ZoneValue::Bool(_) => 0,
            })
            .sum()
    }

    /// Appends the zone (a group's directory entry part; C11's form).
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.nulls.to_le_bytes());
        let mut flags = 0;
        if self.min.is_some() {
            flags |= ZF_VALUES;
            if self.rounded {
                flags |= ZF_ROUNDED;
            }
            if self.max.is_none() {
                flags |= ZF_UNBOUNDED;
            }
        }
        out.push(flags);
        for v in [&self.min, &self.max].into_iter().flatten() {
            match v {
                ZoneValue::Int(i) => out.extend_from_slice(&i.to_le_bytes()),
                ZoneValue::Int128(i) => out.extend_from_slice(&i.to_le_bytes()),
                ZoneValue::Float(f) => out.extend_from_slice(&f.get().to_bits().to_le_bytes()),
                ZoneValue::Bool(b) => out.push(u8::from(*b)),
                ZoneValue::Bytes(b) => {
                    out.push(u8::try_from(b.len()).expect("≤ 16"));
                    out.extend_from_slice(b);
                }
            }
        }
    }

    /// Decodes a zone of type `t` at `*at` (C11's form).
    pub(crate) fn decode(
        bytes: &[u8],
        at: &mut usize,
        t: DataType,
    ) -> Result<Self, ZoneDecodeError> {
        let take = |at: &mut usize, n: usize| -> Result<&[u8], ZoneDecodeError> {
            let end = at.checked_add(n).ok_or(ZoneDecodeError::Truncated)?;
            let s = bytes.get(*at..end).ok_or(ZoneDecodeError::Truncated)?;
            *at = end;
            Ok(s)
        };
        let nulls = u32::from_le_bytes(take(at, 4)?.try_into().expect("4"));
        let flags = take(at, 1)?[0];
        if flags & !(ZF_VALUES | ZF_ROUNDED | ZF_UNBOUNDED) != 0 {
            return Err(ZoneDecodeError::InvalidFlags {
                flags,
                data_type: None,
            });
        }
        let text = t.physical() == PhysicalType::Text;
        if (!text && flags & (ZF_ROUNDED | ZF_UNBOUNDED) != 0)
            || flags & (ZF_ROUNDED | ZF_UNBOUNDED) == (ZF_ROUNDED | ZF_UNBOUNDED)
            || (flags & ZF_VALUES == 0 && flags != 0)
        {
            return Err(ZoneDecodeError::InvalidFlags {
                flags,
                data_type: Some(t),
            });
        }
        if flags & ZF_VALUES == 0 {
            return Ok(Zone {
                nulls,
                min: None,
                max: None,
                rounded: false,
            });
        }
        let value = |at: &mut usize| -> Result<ZoneValue, ZoneDecodeError> {
            Ok(match t.physical() {
                PhysicalType::I16 => {
                    let i = i64::from_le_bytes(take(at, 8)?.try_into().expect("8"));
                    let Ok(narrow) = i16::try_from(i) else {
                        return Err(ZoneDecodeError::IntOutOfRange {
                            value: i,
                            data_type: t,
                        });
                    };
                    if Value::try_from_physical(t, Physical::I16(narrow)).is_none() {
                        return Err(ZoneDecodeError::IntOutOfRange {
                            value: i,
                            data_type: t,
                        });
                    }
                    ZoneValue::Int(i)
                }
                PhysicalType::I32 => {
                    let i = i64::from_le_bytes(take(at, 8)?.try_into().expect("8"));
                    let Ok(narrow) = i32::try_from(i) else {
                        return Err(ZoneDecodeError::IntOutOfRange {
                            value: i,
                            data_type: t,
                        });
                    };
                    if Value::try_from_physical(t, Physical::I32(narrow)).is_none() {
                        return Err(ZoneDecodeError::IntOutOfRange {
                            value: i,
                            data_type: t,
                        });
                    }
                    ZoneValue::Int(i)
                }
                PhysicalType::I64 => {
                    let i = i64::from_le_bytes(take(at, 8)?.try_into().expect("8"));
                    if Value::try_from_physical(t, Physical::I64(i)).is_none() {
                        return Err(ZoneDecodeError::IntOutOfRange {
                            value: i,
                            data_type: t,
                        });
                    }
                    ZoneValue::Int(i)
                }
                PhysicalType::I128 => {
                    let i = i128::from_le_bytes(take(at, 16)?.try_into().expect("16"));
                    if Value::try_from_physical(t, Physical::I128(i)).is_none() {
                        return Err(ZoneDecodeError::Int128OutOfRange {
                            value: i,
                            data_type: t,
                        });
                    }
                    ZoneValue::Int128(i)
                }
                PhysicalType::Interval => {
                    let i = i128::from_le_bytes(take(at, 16)?.try_into().expect("16"));
                    ZoneValue::Int128(i)
                }
                PhysicalType::F32 | PhysicalType::F64 => {
                    let bits = u64::from_le_bytes(take(at, 8)?.try_into().expect("8"));
                    let f = F64::new(f64::from_bits(bits));
                    if f.get().to_bits() != bits {
                        return Err(ZoneDecodeError::NonCanonicalFloat);
                    }
                    ZoneValue::Float(f)
                }
                PhysicalType::Bool => match take(at, 1)?[0] {
                    0 => ZoneValue::Bool(false),
                    1 => ZoneValue::Bool(true),
                    b => return Err(ZoneDecodeError::InvalidBool(b)),
                },
                PhysicalType::Text => {
                    let len = usize::from(take(at, 1)?[0]);
                    if len > ZONE_TEXT_LEN {
                        return Err(ZoneDecodeError::TextTooLong(len));
                    }
                    ZoneValue::Bytes(take(at, len)?.into())
                }
                PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array => {
                    unreachable!("Json/Bytes/Array is not zoned")
                }
            })
        };
        let min = value(at)?;
        let max = if flags & ZF_UNBOUNDED == 0 {
            Some(value(at)?)
        } else {
            None
        };
        if let Some(ref max) = max {
            let inverted = match (&min, max) {
                (ZoneValue::Int(a), ZoneValue::Int(b)) => a > b,
                (ZoneValue::Int128(a), ZoneValue::Int128(b)) => a > b,
                (ZoneValue::Float(a), ZoneValue::Float(b)) => a > b,
                (ZoneValue::Bool(a), ZoneValue::Bool(b)) => a > b,
                (ZoneValue::Bytes(a), ZoneValue::Bytes(b)) => a > b,
                _ => true,
            };
            if inverted {
                return Err(ZoneDecodeError::MinAboveMax);
            }
        }
        Ok(Zone {
            nulls,
            min: Some(min),
            max,
            rounded: flags & ZF_ROUNDED != 0,
        })
    }
}

/// Zero-allocation `Copy` error returned by `Zone::decode` (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneDecodeError {
    /// Zone block truncated before completing the record (C12).
    Truncated,
    /// Invalid zone flag bits or flag combination for the column type (C11).
    InvalidFlags {
        /// Observed flag byte.
        flags: u8,
        /// Column type when the flag combination is incompatible with the type.
        data_type: Option<DataType>,
    },
    /// Signed 64-bit zone bound outside the column's legal domain (C11).
    IntOutOfRange {
        /// Observed integer value.
        value: i64,
        /// Column data type.
        data_type: DataType,
    },
    /// Signed 128-bit zone bound outside the column's legal domain (C11).
    Int128OutOfRange {
        /// Observed 128-bit integer value.
        value: i128,
        /// Column data type.
        data_type: DataType,
    },
    /// Zone float bound is `-0.0` or non-canonical NaN (C11).
    NonCanonicalFloat,
    /// Zone bool byte is not `0` or `1` (C11).
    InvalidBool(u8),
    /// Zone text bound length exceeds [`ZONE_TEXT_LEN`] (C11).
    TextTooLong(usize),
    /// Zone `min` bound exceeds `max` bound (C11).
    MinAboveMax,
}

impl std::fmt::Display for ZoneDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Truncated => f.write_str("C12: zone block truncated"),
            Self::InvalidFlags {
                flags,
                data_type: None,
            } => write!(f, "C11: zone flags {flags:#x}"),
            Self::InvalidFlags {
                flags,
                data_type: Some(t),
            } => write!(f, "C11: zone flags {flags:#x} for {t:?}"),
            Self::IntOutOfRange { value, data_type } => {
                write!(f, "C11: zone value {value} is not a {data_type:?}")
            }
            Self::Int128OutOfRange { value, data_type } => {
                write!(f, "C11: zone value {value} is not a {data_type:?}")
            }
            Self::NonCanonicalFloat => f.write_str("C11: zone float not canonical"),
            Self::InvalidBool(b) => write!(f, "C11: zone bool {b}"),
            Self::TextTooLong(len) => write!(f, "C11: zone text length {len}"),
            Self::MinAboveMax => f.write_str("C11: zone min above max"),
        }
    }
}

impl std::error::Error for ZoneDecodeError {}

fn round_up(prefix: &[u8]) -> Option<Vec<u8>> {
    let i = prefix.iter().rposition(|b| *b < 0xFF)?;
    let mut out = prefix[..=i].to_vec();
    out[i] += 1;
    Some(out)
}

/// Whether column type `t` has zone maps (every type but Json, Bytes, and Array).
pub fn zoned(t: DataType) -> bool {
    !matches!(
        t.physical(),
        PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array
    )
}

/// The sequence, ts and kind sections of a block or row group (rules G3–G5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockKeys {
    /// Entry sequences.
    pub sequences: Vec<u64>,
    /// Entry timestamps.
    pub ts: Vec<Timestamp>,
    /// `true` for a put.
    pub puts: Vec<bool>,
}

#[cfg(test)]
mod tests;
