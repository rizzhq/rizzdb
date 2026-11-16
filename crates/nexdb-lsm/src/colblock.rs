//! Column data blocks (Phase 15 spec, "Data formats"): the row tree of a column-primary table
//! stores each data block column-wise (PAX). This module is the block-local codec: the
//! builder (canonical encoding), the raw block with its directory, the key sections, the full
//! check of every slot (rules C2–C11 that need no run context) with the rank and offset arrays
//! that make row materialization infallible, per-column decoding for columnar scans, and the
//! per-block zone maps with their conservative `may_match`.
//!
//! Layout (integers little-endian; bitmaps LSB-first, bit `i` in byte `i / 8`, padding 0):
//!
//! | Part | Layout |
//! | --- | --- |
//! | Counts | `n: u32` \| `p: u32` \| `s: u16` \| `0: u16` |
//! | Directory | `(offset: u32, len: u32)` × (3 + `s`), contiguous after the directory |
//! | Sequences, timestamps | FOR of `n` values each |
//! | Kinds | bitmap of `n` bits (1 = put) |
//! | Slot `c` | `encoding: u8` \| validity bitmap of `p` bits \| data over the non-NULL slots |
//! | Trailer | `crc: u32` over everything before it |
//!
//! FOR: `base: u64 | width: u8 | ⌈count × width / 8⌉` bytes of `value − base`, `base` the
//! minimum and `width` minimal; zero values: base 0, width 0, no bytes. The integers of `I64`
//! types (`Int64`; `Decimal` units, `Date` days and `Timestamp` microseconds, ADR 0026) are
//! FOR-encoded as `v XOR 2^63` (order-preserving), so `base` is the biased minimum; each must be
//! a value of its column's type (C9). Encodings: `I64` FOR (1), Float64 plain canonical (2), Bool bitmap (3), Text and Json dictionary (4: `k:
//! u32 | k × (len: u32, bytes)` sorted, unique, every entry used, then the codes FOR-packed with
//! base 0) or plain (5: `(len: u32, bytes)` per non-NULL slot); dictionary iff `q > 0` and twice
//! the distinct values are at most `q`.

use std::sync::Arc;

use nexdb_core::{
    Column, DataType, F64, Json, Physical, PhysicalType, Row, Timestamp, Value, ValueRange,
};

/// The format constant bounding a block's entries (13b `MAX_BLOCK_ENTRIES`, rule C2).
pub const MAX_ENTRIES: usize = crate::run::MAX_BLOCK_ENTRIES;
/// Bytes of the counts part.
const COUNTS_LEN: usize = 12;
/// Bytes of one directory entry.
const DIR_ENTRY_LEN: usize = 8;
/// Longest Text zone bound kept.
pub const ZONE_TEXT_LEN: usize = 16;

/// Encoding bytes.
const ENC_FOR: u8 = 1;
const ENC_FLOAT: u8 = 2;
const ENC_BOOL: u8 = 3;
const ENC_DICT: u8 = 4;
const ENC_PLAIN: u8 = 5;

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
    /// 13b: entries (key, ts, kind, value), row images as `put_row` (byte 0).
    Entries,
    /// Phase 15: column-wise, for the row tree of a table with these columns (byte 1).
    Columns(Arc<[ColumnSpec]>),
}

impl BlockFormat {
    /// The persisted format byte.
    pub fn tag(&self) -> u8 {
        match self {
            BlockFormat::Entries => 0,
            BlockFormat::Columns(_) => 1,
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
            out.push((acc & 0xFF) as u8);
            acc >>= 8;
            bits -= 8;
        }
    }
    if bits > 0 {
        out.push((acc & 0xFF) as u8);
    }
}

/// Value `i` of a packed array (`bytes` holds at least `packed_len(i + 1, width)` bytes).
pub fn unpack_one(bytes: &[u8], width: u8, i: usize) -> u64 {
    if width == 0 {
        return 0;
    }
    let w = usize::from(width);
    let bit = i * w;
    let mut v: u128 = 0;
    let first = bit / 8;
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

/// Checks that the padding bits after `count × width` bits of `bytes` are zero.
fn padding_zero(bytes: &[u8], used_bits: usize) -> bool {
    let rem = used_bits % 8;
    rem == 0 || bytes.last().is_none_or(|b| b >> rem == 0)
}

/// Appends a bitmap of `bits` (LSB-first).
fn put_bitmap(bits: impl IntoIterator<Item = bool>, out: &mut Vec<u8>) {
    pack(bits.into_iter().map(u64::from), 1, out);
}

fn bit(bytes: &[u8], i: usize) -> bool {
    bytes[i / 8] >> (i % 8) & 1 == 1
}

/// FOR encoding of unsigned values (`base` the minimum, `width` minimal).
fn put_for(values: &[u64], out: &mut Vec<u8>) {
    let base = values.iter().copied().min().unwrap_or(0);
    let width = values
        .iter()
        .map(|v| width_of(v.wrapping_sub(base)))
        .max()
        .unwrap_or(0);
    out.extend_from_slice(&base.to_le_bytes());
    out.push(width);
    pack(values.iter().map(|v| v.wrapping_sub(base)), width, out);
}

/// A decoded FOR header and its packed bytes.
#[derive(Clone, Copy, Debug)]
struct For<'a> {
    base: u64,
    width: u8,
    packed: &'a [u8],
}

impl For<'_> {
    fn get(&self, i: usize) -> u64 {
        self.base
            .wrapping_add(unpack_one(self.packed, self.width, i))
    }
}

/// Parses a FOR of `count` values from the front of `bytes` (rule C5), returning it and the
/// bytes after it.
fn parse_for<'a>(bytes: &'a [u8], count: usize, what: &str) -> Result<(For<'a>, usize), String> {
    if bytes.len() < 9 {
        return Err(format!("C5: {what}: FOR header truncated"));
    }
    let base = u64::from_le_bytes(bytes[..8].try_into().expect("8"));
    let width = bytes[8];
    if width > 64 {
        return Err(format!("C5: {what}: width {width}"));
    }
    let len = packed_len(count, width);
    let Some(packed) = bytes.get(9..9 + len) else {
        return Err(format!("C5: {what}: packed values truncated"));
    };
    if !padding_zero(packed, count * usize::from(width)) {
        return Err(format!("C5: {what}: padding bits"));
    }
    let f = For {
        base,
        width,
        packed,
    };
    if count == 0 {
        if base != 0 || width != 0 {
            return Err(format!("C5: {what}: empty FOR not canonical"));
        }
    } else {
        let mut min = u64::MAX;
        let mut max = 0;
        for i in 0..count {
            let d = unpack_one(packed, width, i);
            min = min.min(d);
            max = max.max(d);
        }
        if min != 0 {
            return Err(format!("C5: {what}: base is not the minimum"));
        }
        if width_of(max) != width {
            return Err(format!("C5: {what}: width {width} not minimal"));
        }
        if base.checked_add(max).is_none() {
            return Err(format!(
                "C5: {what}: base + delta overflows (base not the minimum)"
            ));
        }
    }
    Ok((f, 9 + len))
}

// ---------------------------------------------------------------------------------------------
// Values

/// Bytes a value of a Text or Json slot sorts and is stored by.
fn text_bytes(v: &Value) -> &[u8] {
    match v {
        Value::Text(s) => s.as_bytes(),
        Value::Json(j) => j.as_str().as_bytes(),
        _ => unreachable!("text bytes of a non-text value"),
    }
}

/// Estimated encoded bytes of one value (the builder's size bound).
fn value_estimate(v: &Value) -> usize {
    match v.physical() {
        Physical::Null => 0,
        Physical::Bool(_) => 1,
        Physical::I64(_) | Physical::F64(_) => 8,
        Physical::Text(s) => 4 + s.len(),
        Physical::Json(j) => 4 + j.as_str().len(),
    }
}

// ---------------------------------------------------------------------------------------------
// Zone maps

/// A zone bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneValue {
    /// The integer of an `I64` type (`Int64`, decimal units, days, microseconds; ADR 0026:
    /// physical order is logical order).
    Int(i64),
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
        let (min, max, rounded) = match (min.physical(), max.physical()) {
            (Physical::I64(a), Physical::I64(b)) => {
                (ZoneValue::Int(a), Some(ZoneValue::Int(b)), false)
            }
            (Physical::F64(a), Physical::F64(b)) => {
                (ZoneValue::Float(a), Some(ZoneValue::Float(b)), false)
            }
            (Physical::Bool(a), Physical::Bool(b)) => {
                (ZoneValue::Bool(a), Some(ZoneValue::Bool(b)), false)
            }
            (Physical::Text(a), Physical::Text(b)) => {
                let lo = a.as_bytes();
                let lo = ZoneValue::Bytes(lo[..lo.len().min(ZONE_TEXT_LEN)].into());
                let hi = b.as_bytes();
                if hi.len() <= ZONE_TEXT_LEN {
                    (lo, Some(ZoneValue::Bytes(hi.into())), false)
                } else {
                    match round_up(&hi[..ZONE_TEXT_LEN]) {
                        Some(up) => (lo, Some(ZoneValue::Bytes(up.into())), true),
                        None => (lo, None, false),
                    }
                }
            }
            (a, b) => unreachable!("zone of {a:?} and {b:?}"),
        };
        Zone {
            nulls,
            min: Some(min),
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
        use std::ops::Bound;
        let Some(min) = &self.min else {
            return false; // only NULLs: NULL never matches
        };
        // The range has the column's type (`ValueRange::validate`), so physical values
        // compare as logical ones.
        let cmp = |z: &ZoneValue, v: &Value| -> Option<Ordering> {
            match (z, v.physical()) {
                (ZoneValue::Int(a), Physical::I64(b)) => Some(a.cmp(&b)),
                (ZoneValue::Float(a), Physical::F64(b)) => Some(a.cmp(&b)),
                (ZoneValue::Bool(a), Physical::Bool(b)) => Some(a.cmp(&b)),
                (ZoneValue::Bytes(a), Physical::Text(b)) => Some((**a).cmp(b.as_bytes())),
                _ => None,
            }
        };
        // Below the upper bound: min ≤ u (or < u).
        let above = match &range.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => cmp(min, u).is_none_or(|o| o != Ordering::Greater),
            Bound::Excluded(u) => cmp(min, u).is_none_or(|o| o == Ordering::Less),
        };
        // Above the lower bound: max ≥ l (or > l); an unbounded max always is.
        let below = match (&range.lower, &self.max) {
            (Bound::Unbounded, _) | (_, None) => true,
            (Bound::Included(l), Some(max)) => cmp(max, l).is_none_or(|o| o != Ordering::Less),
            (Bound::Excluded(l), Some(max)) => cmp(max, l).is_none_or(|o| o == Ordering::Greater),
        };
        above && below
    }

    /// Heap bytes outside the struct (Text bounds).
    pub fn heap_bytes(&self) -> usize {
        [&self.min, &self.max]
            .into_iter()
            .flatten()
            .map(|v| match v {
                ZoneValue::Bytes(b) => b.len(),
                _ => 0,
            })
            .sum()
    }

    fn encode(&self, out: &mut Vec<u8>) {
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
                ZoneValue::Float(f) => out.extend_from_slice(&f.get().to_bits().to_le_bytes()),
                ZoneValue::Bool(b) => out.push(u8::from(*b)),
                ZoneValue::Bytes(b) => {
                    out.push(u8::try_from(b.len()).expect("≤ 16"));
                    out.extend_from_slice(b);
                }
            }
        }
    }

    fn decode(bytes: &[u8], at: &mut usize, t: DataType) -> Result<Self, String> {
        let take = |at: &mut usize, n: usize| -> Result<&[u8], String> {
            let s = bytes
                .get(*at..*at + n)
                .ok_or_else(|| "C12: zone block truncated".to_owned())?;
            *at += n;
            Ok(s)
        };
        let nulls = u32::from_le_bytes(take(at, 4)?.try_into().expect("4"));
        let flags = take(at, 1)?[0];
        if flags & !(ZF_VALUES | ZF_ROUNDED | ZF_UNBOUNDED) != 0 {
            return Err(format!("C11: zone flags {flags:#x}"));
        }
        let text = t.physical() == PhysicalType::Text;
        if (!text && flags & (ZF_ROUNDED | ZF_UNBOUNDED) != 0)
            || flags & (ZF_ROUNDED | ZF_UNBOUNDED) == (ZF_ROUNDED | ZF_UNBOUNDED)
            || (flags & ZF_VALUES == 0 && flags != 0)
        {
            return Err(format!("C11: zone flags {flags:#x} for {t:?}"));
        }
        if flags & ZF_VALUES == 0 {
            return Ok(Zone {
                nulls,
                min: None,
                max: None,
                rounded: false,
            });
        }
        let value = |at: &mut usize| -> Result<ZoneValue, String> {
            Ok(match t.physical() {
                PhysicalType::I64 => {
                    let i = i64::from_le_bytes(take(at, 8)?.try_into().expect("8"));
                    if Value::try_from_physical(t, Physical::I64(i)).is_none() {
                        return Err(format!("C11: zone value {i} is not a {t:?}"));
                    }
                    ZoneValue::Int(i)
                }
                PhysicalType::F64 => {
                    let bits = u64::from_le_bytes(take(at, 8)?.try_into().expect("8"));
                    let f = F64::new(f64::from_bits(bits));
                    if f.get().to_bits() != bits {
                        return Err("C11: zone float not canonical".to_owned());
                    }
                    ZoneValue::Float(f)
                }
                PhysicalType::Bool => match take(at, 1)?[0] {
                    0 => ZoneValue::Bool(false),
                    1 => ZoneValue::Bool(true),
                    b => return Err(format!("C11: zone bool {b}")),
                },
                PhysicalType::Text => {
                    let len = usize::from(take(at, 1)?[0]);
                    if len > ZONE_TEXT_LEN {
                        return Err(format!("C11: zone text length {len}"));
                    }
                    ZoneValue::Bytes(take(at, len)?.into())
                }
                PhysicalType::Json => unreachable!("Json is not zoned"),
            })
        };
        let min = value(at)?;
        let max = if flags & ZF_UNBOUNDED == 0 {
            Some(value(at)?)
        } else {
            None
        };
        Ok(Zone {
            nulls,
            min: Some(min),
            max,
            rounded: flags & ZF_ROUNDED != 0,
        })
    }
}

fn round_up(prefix: &[u8]) -> Option<Vec<u8>> {
    let i = prefix.iter().rposition(|b| *b < 0xFF)?;
    let mut out = prefix[..=i].to_vec();
    out[i] += 1;
    Some(out)
}

/// Whether column type `t` has zone maps (every type but Json).
pub fn zoned(t: DataType) -> bool {
    t.physical() != PhysicalType::Json
}

/// Encodes one block's zone entry: `s: u16` then a [`Zone`] per zoned slot of the block's
/// first `s` slots (Phase 16: a block's slot count is its rows').
pub fn encode_zones(specs: &[ColumnSpec], s: usize, zones: &[Zone], out: &mut Vec<u8>) {
    out.extend_from_slice(&u16::try_from(s).expect("slots fit").to_le_bytes());
    let mut z = zones.iter();
    for spec in &specs[..s] {
        if zoned(spec.data_type) {
            z.next().expect("one zone per zoned slot").encode(out);
        }
    }
}

/// Decodes one block's zone entry at `*at` for a table of `specs` (rules C11, C12).
pub fn decode_zones(
    bytes: &[u8],
    at: &mut usize,
    specs: &[ColumnSpec],
) -> Result<(u16, Vec<Zone>), String> {
    let s = bytes
        .get(*at..*at + 2)
        .ok_or_else(|| "C12: zone block truncated".to_owned())?;
    let s = u16::from_le_bytes(s.try_into().expect("2"));
    *at += 2;
    if usize::from(s) > specs.len() {
        return Err(format!("C11: zone slot count {s} above {}", specs.len()));
    }
    let mut zones = Vec::new();
    for spec in &specs[..usize::from(s)] {
        if zoned(spec.data_type) {
            zones.push(Zone::decode(bytes, at, spec.data_type)?);
        }
    }
    Ok((s, zones))
}

// ---------------------------------------------------------------------------------------------
// Builder

/// Accumulates the entries of one column block and encodes it canonically.
#[derive(Debug)]
pub struct ColumnBlockBuilder {
    specs: Arc<[ColumnSpec]>,
    /// Phase 16: the block's slot count, fixed by its first put (a row's slot count; rows
    /// stored before an `ADD COLUMN` are short); `None` until then (a block of tombstones only
    /// has the specs' count).
    s: Option<usize>,
    sequences: Vec<u64>,
    ts: Vec<u64>,
    puts: Vec<bool>,
    /// Per slot, one value per put (NULL included).
    slots: Vec<Vec<Value>>,
    estimate: usize,
}

impl ColumnBlockBuilder {
    /// An empty builder for a table of `specs`.
    pub fn new(specs: Arc<[ColumnSpec]>) -> Self {
        let slots = vec![Vec::new(); specs.len()];
        let estimate = Self::empty_estimate(specs.len());
        Self {
            specs,
            s: None,
            sequences: Vec::new(),
            ts: Vec::new(),
            puts: Vec::new(),
            slots,
            estimate,
        }
    }

    /// The fixed bytes of a block of `s` slots: counts, directory, the two FOR headers, the
    /// trailer, and per slot its encoding byte and a FOR or dictionary header.
    fn empty_estimate(s: usize) -> usize {
        COUNTS_LEN + (3 + s) * DIR_ENTRY_LEN + 2 * 9 + 4 + s * (1 + 9)
    }

    /// The estimated encoded bytes one entry adds (the writer's block bound uses the same
    /// measure as [`ColumnBlockBuilder::estimated_bytes`]).
    pub fn entry_estimate(row: Option<&Row>) -> usize {
        17 + row.map_or(0, |r| {
            r.values().iter().map(value_estimate).sum::<usize>() + r.values().len().div_ceil(8)
        })
    }

    /// Entries pushed.
    pub fn len(&self) -> usize {
        self.sequences.len()
    }

    /// Whether no entry was pushed.
    pub fn is_empty(&self) -> bool {
        self.sequences.is_empty()
    }

    /// The estimated encoded size (the writer's `column_block_bytes` bound and `bytes()`).
    pub fn estimated_bytes(&self) -> usize {
        self.estimate
    }

    /// The last entry's sequence and ts.
    pub fn last(&self) -> Option<(u64, u64)> {
        Some((*self.sequences.last()?, *self.ts.last()?))
    }

    /// Appends an entry (in entry order: sequence ascending, then ts descending; the caller's
    /// order is checked by the run writer). A put's row must type-check against the specs:
    /// its width, each value admitted by its column's type (`DataType::admits`: a decimal's
    /// scale and precision included), no NULL in a NOT NULL column.
    ///
    /// # Errors
    ///
    /// A row that does not fit the format (a caller bug, reported, never a panic).
    pub fn push(&mut self, sequence: u64, ts: Timestamp, row: Option<&Row>) -> Result<(), String> {
        if let Some(row) = row {
            let values = row.values();
            if values.len() > self.specs.len() || self.s.is_some_and(|s| s != values.len()) {
                return Err(format!(
                    "row of {} values in a block of {} slots (format {})",
                    values.len(),
                    self.s.unwrap_or(values.len()),
                    self.specs.len()
                ));
            }
            self.s = Some(values.len());
            for (i, (v, spec)) in values.iter().zip(self.specs.iter()).enumerate() {
                match v {
                    Value::Null if !spec.nullable => {
                        return Err(format!("NULL in NOT NULL column {i}"));
                    }
                    Value::Null => {}
                    v if !spec.data_type.admits(v) => {
                        return Err(format!("{v:?} in {:?} column {i}", spec.data_type));
                    }
                    _ => {}
                }
            }
            for (slot, v) in self.slots.iter_mut().zip(values) {
                slot.push(v.clone());
            }
        }
        self.estimate += Self::entry_estimate(row);
        self.sequences.push(sequence);
        self.ts.push(ts.get());
        self.puts.push(row.is_some());
        Ok(())
    }

    /// Encodes the block (CRC included) and its zones, and empties the builder.
    pub fn finish(&mut self) -> (Vec<u8>, Vec<Zone>) {
        let n = self.sequences.len();
        let p = self
            .slots
            .first()
            .map_or_else(|| self.puts.iter().filter(|p| **p).count(), Vec::len);
        let s = self.s.take().unwrap_or(self.specs.len());
        let mut sections: Vec<Vec<u8>> = Vec::with_capacity(3 + s);
        let mut sec = Vec::new();
        put_for(&self.sequences, &mut sec);
        sections.push(std::mem::take(&mut sec));
        put_for(&self.ts, &mut sec);
        sections.push(std::mem::take(&mut sec));
        put_bitmap(self.puts.iter().copied(), &mut sec);
        sections.push(std::mem::take(&mut sec));
        let mut zones = Vec::new();
        for (slot, spec) in self.slots.iter().zip(self.specs.iter()).take(s) {
            let present: Vec<&Value> = slot.iter().filter(|v| **v != Value::Null).collect();
            let nulls = u32::try_from(slot.len() - present.len()).expect("≤ 1024");
            encode_slot(spec.data_type, slot, &present, &mut sec);
            sections.push(std::mem::take(&mut sec));
            if zoned(spec.data_type) {
                zones.push(Zone::of(&present, nulls));
            }
        }
        let dir_len = (3 + s) * DIR_ENTRY_LEN;
        let mut out = Vec::with_capacity(
            COUNTS_LEN + dir_len + sections.iter().map(Vec::len).sum::<usize>() + 4,
        );
        out.extend_from_slice(&u32::try_from(n).expect("≤ 1024").to_le_bytes());
        out.extend_from_slice(&u32::try_from(p).expect("≤ 1024").to_le_bytes());
        out.extend_from_slice(&u16::try_from(s).expect("slots fit").to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let mut offset = COUNTS_LEN + dir_len;
        for section in &sections {
            out.extend_from_slice(&u32::try_from(offset).expect("block fits").to_le_bytes());
            out.extend_from_slice(&u32::try_from(section.len()).expect("fits").to_le_bytes());
            offset += section.len();
        }
        for section in &sections {
            out.extend_from_slice(section);
        }
        let crc = crc32c::crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        self.sequences.clear();
        self.ts.clear();
        self.puts.clear();
        for slot in &mut self.slots {
            slot.clear();
        }
        self.estimate = Self::empty_estimate(self.specs.len());
        (out, zones)
    }

    /// The block's slot count so far: its puts' (Phase 16), the specs' count before any put.
    pub fn slot_count(&self) -> usize {
        self.s.unwrap_or(self.specs.len())
    }

    /// Whether a put of `slots` values must start a new block (Phase 16: a block's rows have
    /// one slot count).
    pub fn breaks_block(&self, slots: usize) -> bool {
        self.s.is_some_and(|s| s != slots)
    }
}

/// Encodes one slot: encoding byte, validity, data (canonical choice, C7).
fn encode_slot(t: DataType, slot: &[Value], present: &[&Value], out: &mut Vec<u8>) {
    match t.physical() {
        PhysicalType::I64 => out.push(ENC_FOR),
        PhysicalType::F64 => out.push(ENC_FLOAT),
        PhysicalType::Bool => out.push(ENC_BOOL),
        PhysicalType::Text | PhysicalType::Json => {
            let mut distinct: Vec<&[u8]> = present.iter().map(|v| text_bytes(v)).collect();
            distinct.sort_unstable();
            distinct.dedup();
            if !present.is_empty() && 2 * distinct.len() <= present.len() {
                out.push(ENC_DICT);
                put_bitmap(slot.iter().map(|v| *v != Value::Null), out);
                out.extend_from_slice(&u32::try_from(distinct.len()).expect("fits").to_le_bytes());
                for d in &distinct {
                    out.extend_from_slice(&u32::try_from(d.len()).expect("fits").to_le_bytes());
                    out.extend_from_slice(d);
                }
                let codes: Vec<u64> = present
                    .iter()
                    .map(|v| distinct.binary_search(&text_bytes(v)).expect("present") as u64)
                    .collect();
                put_for(&codes, out);
                return;
            }
            out.push(ENC_PLAIN);
            put_bitmap(slot.iter().map(|v| *v != Value::Null), out);
            for v in present {
                let b = text_bytes(v);
                out.extend_from_slice(&u32::try_from(b.len()).expect("fits").to_le_bytes());
                out.extend_from_slice(b);
            }
            return;
        }
    }
    put_bitmap(slot.iter().map(|v| *v != Value::Null), out);
    match t.physical() {
        PhysicalType::I64 => {
            let vals: Vec<u64> = present
                .iter()
                .map(|v| match v.physical() {
                    Physical::I64(i) => i as u64 ^ (1 << 63), // order-preserving bias
                    _ => unreachable!(),
                })
                .collect();
            put_for(&vals, out);
        }
        PhysicalType::F64 => {
            for v in present {
                let Physical::F64(f) = v.physical() else {
                    unreachable!()
                };
                out.extend_from_slice(&f.get().to_bits().to_le_bytes());
            }
        }
        PhysicalType::Bool => put_bitmap(
            present.iter().map(|v| v.physical() == Physical::Bool(true)),
            out,
        ),
        PhysicalType::Text | PhysicalType::Json => unreachable!("handled above"),
    }
}

// ---------------------------------------------------------------------------------------------
// Raw block, keys and checks

/// A column block's bytes with its CRC, counts and directory checked (rules C2 and C3,
/// block-local part).
#[derive(Clone, Debug)]
pub struct RawColumnBlock {
    bytes: Arc<[u8]>,
    n: usize,
    p: usize,
    s: usize,
    dir: Vec<(usize, usize)>,
}

/// The sequence, ts and kind sections of a block (rules C4 local part, C5, C6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockKeys {
    /// Entry sequences.
    pub sequences: Vec<u64>,
    /// Entry timestamps.
    pub ts: Vec<Timestamp>,
    /// `true` for a put.
    pub puts: Vec<bool>,
}

impl RawColumnBlock {
    /// The block's length on disk, trailer included.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// Parses a block (trailer included).
    ///
    /// # Errors
    ///
    /// The first violated rule, named.
    pub fn parse(bytes: Arc<[u8]>) -> Result<Self, String> {
        if bytes.len() < COUNTS_LEN + 4 {
            return Err("C2: block truncated".to_owned());
        }
        let body = bytes.len() - 4;
        let crc = u32::from_le_bytes(bytes[body..].try_into().expect("4"));
        if crc32c::crc32c(&bytes[..body]) != crc {
            return Err("C2: block CRC".to_owned());
        }
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4"));
        let n = u32_at(0) as usize;
        let p = u32_at(4) as usize;
        let s = usize::from(u16::from_le_bytes(bytes[8..10].try_into().expect("2")));
        if bytes[10..12] != [0, 0] {
            return Err("C2: reserved counts bytes".to_owned());
        }
        if n == 0 || n > MAX_ENTRIES || p > n {
            return Err(format!("C2: counts n {n}, p {p}"));
        }
        let dir_len = (3 + s) * DIR_ENTRY_LEN;
        if COUNTS_LEN + dir_len > body {
            return Err("C3: directory truncated".to_owned());
        }
        let mut dir = Vec::with_capacity(3 + s);
        let mut expect = COUNTS_LEN + dir_len;
        for k in 0..3 + s {
            let at = COUNTS_LEN + k * DIR_ENTRY_LEN;
            let (off, len) = (u32_at(at) as usize, u32_at(at + 4) as usize);
            if off != expect {
                return Err(format!("C3: section {k} at {off}, expected {expect}"));
            }
            expect = off
                .checked_add(len)
                .filter(|e| *e <= body)
                .ok_or_else(|| format!("C3: section {k} beyond the block"))?;
            dir.push((off, len));
        }
        if expect != body {
            return Err(format!(
                "C3: {} bytes after the last section",
                body - expect
            ));
        }
        Ok(Self {
            bytes,
            n,
            p,
            s,
            dir,
        })
    }

    /// Entries.
    pub fn entries(&self) -> usize {
        self.n
    }

    /// Puts.
    pub fn puts(&self) -> usize {
        self.p
    }

    /// Column slots.
    pub fn slots(&self) -> usize {
        self.s
    }

    /// The block's bytes (trailer included).
    pub fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    fn section(&self, k: usize) -> &[u8] {
        let (off, len) = self.dir[k];
        &self.bytes[off..off + len]
    }

    /// Decodes the sequence, ts and kind sections (C4 order, C5, C6, C10 for them).
    ///
    /// # Errors
    ///
    /// The first violated rule.
    pub fn decode_keys(&self) -> Result<BlockKeys, String> {
        let n = self.n;
        let (seq, used) = parse_for(self.section(0), n, "sequences")?;
        if used != self.section(0).len() {
            return Err("C10: sequences section not consumed".to_owned());
        }
        let (ts, used) = parse_for(self.section(1), n, "timestamps")?;
        if used != self.section(1).len() {
            return Err("C10: timestamps section not consumed".to_owned());
        }
        let kinds = self.section(2);
        if kinds.len() != packed_len(n, 1) || !padding_zero(kinds, n) {
            return Err("C6: kind bitmap".to_owned());
        }
        let sequences: Vec<u64> = (0..n).map(|i| seq.get(i)).collect();
        let tss: Vec<u64> = (0..n).map(|i| ts.get(i)).collect();
        let puts: Vec<bool> = (0..n).map(|i| bit(kinds, i)).collect();
        if puts.iter().filter(|p| **p).count() != self.p {
            return Err("C6: kind bitmap ones differ from p".to_owned());
        }
        for i in 1..n {
            let ok = sequences[i] > sequences[i - 1]
                || (sequences[i] == sequences[i - 1] && tss[i] < tss[i - 1]);
            if !ok {
                return Err(format!("C4: entry {i} out of order"));
            }
        }
        Ok(BlockKeys {
            sequences,
            ts: tss.into_iter().map(Timestamp::new).collect(),
            puts,
        })
    }

    /// Checks slot `c` completely (C7–C10, C11 against `zone` if given) and builds its index.
    ///
    /// # Errors
    ///
    /// The first violated rule.
    pub fn check_slot(
        &self,
        c: usize,
        spec: ColumnSpec,
        zone: Option<&Zone>,
    ) -> Result<SlotIndex, String> {
        self.check_slot_values(c, spec, zone, false, None)
            .map(|(index, _)| index)
    }

    /// [`RawColumnBlock::check_slot`], also returning the slot's non-NULL values when `keep`
    /// (one decode serves the check and the column, code review of items 1a–1b). Values are
    /// built only when kept or needed for the zone check; otherwise plain Text is validated
    /// without allocating.
    ///
    /// With `ints` (an `I64` slot, Phase 22 measurement), a frame-of-reference slot's integers
    /// go there instead of being built as values, and the zone is checked from them.
    fn check_slot_values(
        &self,
        c: usize,
        spec: ColumnSpec,
        zone: Option<&Zone>,
        keep: bool,
        mut ints: Option<&mut Vec<i64>>,
    ) -> Result<(SlotIndex, Vec<Value>), String> {
        let collect = keep || zone.is_some();
        let p = self.p;
        let bytes = self.section(3 + c);
        let what = |m: String| format!("slot {c}: {m}");
        let Some((&enc, rest)) = bytes.split_first() else {
            return Err(what("C7: encoding byte missing".into()));
        };
        let valid_ok = match spec.data_type.physical() {
            PhysicalType::I64 => enc == ENC_FOR,
            PhysicalType::F64 => enc == ENC_FLOAT,
            PhysicalType::Bool => enc == ENC_BOOL,
            PhysicalType::Text | PhysicalType::Json => enc == ENC_DICT || enc == ENC_PLAIN,
        };
        if !valid_ok {
            return Err(what(format!("C7: encoding {enc} for {:?}", spec.data_type)));
        }
        let vlen = packed_len(p, 1);
        let validity = rest
            .get(..vlen)
            .ok_or_else(|| what("C8: validity truncated".into()))?;
        if !padding_zero(validity, p) {
            return Err(what("C8: validity padding".into()));
        }
        let mut ranks = Vec::with_capacity(p);
        let mut q = 0u16;
        for j in 0..p {
            if bit(validity, j) {
                ranks.push(q);
                q += 1;
            } else {
                ranks.push(u16::MAX);
            }
        }
        let q = usize::from(q);
        if !spec.nullable && q != p {
            return Err(what("C8: NULL in a NOT NULL column".into()));
        }
        let data = &rest[vlen..];
        let mut index = SlotIndex {
            ranks,
            offsets: Vec::new(),
            dict: Vec::new(),
            data_type: spec.data_type,
            encoding: enc,
            for_at: 0,
            q,
            data_at: 1 + vlen,
        };
        let mut values: Vec<Value> = Vec::with_capacity(if collect { q } else { 0 });
        let mut push = |v: Value| {
            if collect {
                values.push(v);
            }
        };
        let consumed = match enc {
            ENC_FOR => {
                let (f, used) = parse_for(data, q, "Int64")?;
                // C9: every integer is a value of the column's type (any `i64` is an `Int64`;
                // decimals, dates and timestamps are range-checked, so `value` is infallible).
                // Their ranges are intervals and the frame's base is its minimum (C5), so the
                // smallest and the largest integer decide (Phase 22 measurement: no value per
                // integer for the check).
                let t = spec.data_type;
                let int = |i: usize| (f.get(i) ^ (1 << 63)) as i64;
                if t != DataType::Int64 && q > 0 {
                    let (lo, hi) = (0..q).fold((i64::MAX, i64::MIN), |(lo, hi), i| {
                        let v = int(i);
                        (lo.min(v), hi.max(v))
                    });
                    for x in [lo, hi] {
                        let p = Physical::I64(x);
                        if Value::try_from_physical(t, p).is_none() {
                            return Err(what(format!("C9: {p:?} is not a {t:?}")));
                        }
                    }
                }
                if let Some(ints) = ints.as_deref_mut() {
                    ints.extend((0..q).map(int));
                } else if collect {
                    for i in 0..q {
                        push(Value::from_physical(t, Physical::I64(int(i))));
                    }
                }
                used
            }
            ENC_FLOAT => {
                if data.len() < 8 * q {
                    return Err(what("C9: floats truncated".into()));
                }
                for i in 0..q {
                    let bits = u64::from_le_bytes(data[8 * i..8 * i + 8].try_into().expect("8"));
                    let f = F64::new(f64::from_bits(bits));
                    if f.get().to_bits() != bits {
                        return Err(what("C9: non-canonical float".into()));
                    }
                    push(Value::Float64(f));
                }
                8 * q
            }
            ENC_BOOL => {
                let len = packed_len(q, 1);
                let b = data
                    .get(..len)
                    .ok_or_else(|| what("C8: bools truncated".into()))?;
                if !padding_zero(b, q) {
                    return Err(what("C8: bool padding".into()));
                }
                for i in 0..q {
                    push(Value::Bool(bit(b, i)));
                }
                len
            }
            ENC_PLAIN => {
                if q > 0 && 2 * distinct_after_plain(data, q)? <= q {
                    return Err(what("C7: plain where the dictionary is canonical".into()));
                }
                let mut at = 0;
                for _ in 0..q {
                    index.offsets.push(u32::try_from(at).expect("fits"));
                    if collect {
                        let (v, used) = text_value(&data[at..], spec.data_type).map_err(what)?;
                        push(v);
                        at += used;
                    } else {
                        at += text_check(&data[at..], spec.data_type).map_err(what)?;
                    }
                }
                at
            }
            ENC_DICT => {
                if q == 0 {
                    return Err(what("C7: dictionary of an empty slot".into()));
                }
                let k = data
                    .get(..4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                    .ok_or_else(|| what("C7: dictionary count truncated".into()))?;
                if k == 0 || k > q {
                    return Err(what(format!("C7: dictionary of {k} entries")));
                }
                if 2 * k > q {
                    return Err(what("C7: dictionary where plain is canonical".into()));
                }
                let mut at = 4;
                let mut prev: Option<Vec<u8>> = None;
                for _ in 0..k {
                    let (v, used) = text_value(&data[at..], spec.data_type).map_err(what)?;
                    let b = text_bytes(&v).to_vec();
                    if prev.as_ref().is_some_and(|p| *p >= b) {
                        return Err(what("C7: dictionary not sorted and unique".into()));
                    }
                    prev = Some(b);
                    index.dict.push(v);
                    at += used;
                }
                index.for_at = at;
                let (f, used) = parse_for(&data[at..], q, "codes")?;
                if q > 0 && f.base != 0 {
                    return Err(what("C5: codes base".into()));
                }
                let mut used_codes = vec![false; k];
                for i in 0..q {
                    let code = f.get(i);
                    let code = usize::try_from(code)
                        .ok()
                        .filter(|c| *c < k)
                        .ok_or_else(|| what(format!("C7: code {code} ≥ {k}")))?;
                    used_codes[code] = true;
                    if collect {
                        push(index.dict[code].clone());
                    }
                }
                if used_codes.iter().any(|u| !u) {
                    return Err(what("C7: unused dictionary entry".into()));
                }
                at + used
            }
            _ => unreachable!("checked"),
        };
        if consumed != data.len() {
            return Err(what("C10: section not consumed".into()));
        }
        if let (Some(zone), Some(ints)) = (zone, ints.as_deref())
            && enc == ENC_FOR
        {
            let nulls = u32::try_from(p - q).expect("fits");
            let lo = ints.iter().min().map(|v| ZoneValue::Int(*v));
            let hi = ints.iter().max().map(|v| ZoneValue::Int(*v));
            let expect = Zone {
                nulls,
                min: lo,
                max: hi,
                rounded: false,
            };
            if *zone != expect {
                return Err(what("C11: zone differs from the values".into()));
            }
        } else if let Some(zone) = zone {
            let refs: Vec<&Value> = values.iter().collect();
            let expect = Zone::of(&refs, u32::try_from(p - q).expect("fits"));
            if *zone != expect {
                return Err(what("C11: zone differs from the values".into()));
            }
        }
        Ok((index, values))
    }

    /// The byte length of plain Text or Json value `j` of a checked slot (a cached block's
    /// charge, without materializing the value).
    pub fn text_len(&self, c: usize, index: &SlotIndex, j: usize) -> usize {
        let r = index.ranks[j];
        if r == u16::MAX || index.encoding != ENC_PLAIN {
            return 0;
        }
        let data = &self.section(3 + c)[index.data_at..];
        let at = index.offsets[usize::from(r)] as usize;
        u32::from_le_bytes(data[at..at + 4].try_into().expect("checked")) as usize
    }

    /// The value of put `j` in slot `c`, through a checked slot's index.
    pub fn value(&self, c: usize, index: &SlotIndex, j: usize) -> Value {
        let r = index.ranks[j];
        if r == u16::MAX {
            return Value::Null;
        }
        let r = usize::from(r);
        let data = &self.section(3 + c)[index.data_at..];
        match index.encoding {
            ENC_FOR => {
                let base = u64::from_le_bytes(data[..8].try_into().expect("checked"));
                let width = data[8];
                let v = base.wrapping_add(unpack_one(&data[9..], width, r));
                Value::from_physical(index.data_type, Physical::I64((v ^ (1 << 63)) as i64))
            }
            ENC_FLOAT => Value::Float64(F64::new(f64::from_bits(u64::from_le_bytes(
                data[8 * r..8 * r + 8].try_into().expect("checked"),
            )))),
            ENC_BOOL => Value::Bool(bit(data, r)),
            ENC_PLAIN => {
                let at = index.offsets[r] as usize;
                text_value(&data[at..], index.data_type)
                    .expect("checked slot")
                    .0
            }
            ENC_DICT => {
                let f = &data[index.for_at..];
                let width = f[8];
                let code = unpack_one(&f[9..], width, r);
                index.dict[usize::try_from(code).expect("checked")].clone()
            }
            _ => unreachable!("checked"),
        }
    }

    /// The values of slot `c` for every put, as a column (C7–C11 checked for that slot).
    ///
    /// # Errors
    ///
    /// The first violated rule of the slot.
    pub fn decode_column(
        &self,
        c: usize,
        spec: ColumnSpec,
        zone: Option<&Zone>,
    ) -> Result<Column, String> {
        if spec.data_type.physical() == PhysicalType::I64 {
            // Phase 22 measurement: an integer slot decodes into the column's integers
            // directly (a NULL slot holds 0, as `Column::push` stores it).
            let mut ints = Vec::new();
            let (index, _) = self.check_slot_values(c, spec, zone, false, Some(&mut ints))?;
            if index.encoding == ENC_FOR {
                let mut data = Vec::with_capacity(self.p);
                let mut validity = Vec::with_capacity(self.p);
                for j in 0..self.p {
                    match index.ranks[j] {
                        u16::MAX => {
                            data.push(0);
                            validity.push(false);
                        }
                        r => {
                            data.push(ints[usize::from(r)]);
                            validity.push(true);
                        }
                    }
                }
                return Ok(Column::typed(
                    spec.data_type,
                    nexdb_core::ColumnVec::Int64(data),
                    validity,
                ));
            }
        }
        let (index, values) = self.check_slot_values(c, spec, zone, true, None)?;
        let mut col = Column::with_capacity(spec.data_type, self.p);
        for j in 0..self.p {
            match index.ranks[j] {
                u16::MAX => col.push(&Value::Null),
                r => col.push(&values[usize::from(r)]),
            }
        }
        Ok(col)
    }
}

/// What a checked slot needs for random access: per put its non-NULL rank (`u16::MAX` for
/// NULL), the plain Text/Json offsets, the decoded dictionary.
#[derive(Clone, Debug)]
pub struct SlotIndex {
    ranks: Vec<u16>,
    offsets: Vec<u32>,
    dict: Vec<Value>,
    data_type: DataType,
    encoding: u8,
    for_at: usize,
    q: usize,
    data_at: usize,
}

impl SlotIndex {
    /// Heap bytes of the index (part of a cached block's charge; dictionary strings are
    /// counted by the caller).
    pub fn heap_bytes(&self) -> usize {
        2 * self.ranks.capacity()
            + 4 * self.offsets.capacity()
            + std::mem::size_of::<Value>() * self.dict.capacity()
    }

    /// Whether put `j` is NULL in this slot.
    pub fn ranks_null(&self, j: usize) -> bool {
        self.ranks[j] == u16::MAX
    }

    /// Non-NULL values.
    pub fn non_null(&self) -> usize {
        self.q
    }

    /// The decoded dictionary (empty unless the slot is dictionary-encoded).
    pub fn dictionary(&self) -> &[Value] {
        &self.dict
    }
}

/// One `(len: u32, bytes)` Text or Json value from the front of `bytes` (C9).
fn text_value(bytes: &[u8], t: DataType) -> Result<(Value, usize), String> {
    let len = bytes
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
        .ok_or_else(|| "C9: length truncated".to_owned())?;
    let raw = bytes
        .get(4..4 + len)
        .ok_or_else(|| "C9: value truncated".to_owned())?;
    let s = std::str::from_utf8(raw).map_err(|_| "C9: invalid UTF-8".to_owned())?;
    let v = match t {
        DataType::Text => Value::Text(Arc::from(s)),
        DataType::Json => {
            let j = Json::parse(s).map_err(|e| format!("C9: invalid JSON: {e}"))?;
            if j.as_str() != s {
                return Err("C9: JSON not normalized".to_owned());
            }
            Value::Json(j)
        }
        _ => unreachable!("text value of a non-text type"),
    };
    Ok((v, 4 + len))
}

/// Checks one `(len: u32, bytes)` Text or Json value (C9) without building a `Value` for Text;
/// returns its encoded length.
fn text_check(bytes: &[u8], t: DataType) -> Result<usize, String> {
    if t == DataType::Json {
        return text_value(bytes, t).map(|(_, used)| used);
    }
    let len = bytes
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
        .ok_or_else(|| "C9: length truncated".to_owned())?;
    let raw = bytes
        .get(4..4 + len)
        .ok_or_else(|| "C9: value truncated".to_owned())?;
    std::str::from_utf8(raw).map_err(|_| "C9: invalid UTF-8".to_owned())?;
    Ok(4 + len)
}

/// Distinct values of a plain section of `q` values (for the canonical choice).
fn distinct_after_plain(data: &[u8], q: usize) -> Result<usize, String> {
    let mut at = 0;
    let mut seen: Vec<&[u8]> = Vec::with_capacity(q);
    for _ in 0..q {
        let len = data
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
            .ok_or_else(|| "C9: length truncated".to_owned())?;
        let raw = data
            .get(at + 4..at + 4 + len)
            .ok_or_else(|| "C9: value truncated".to_owned())?;
        seen.push(raw);
        at += 4 + len;
    }
    seen.sort_unstable();
    seen.dedup();
    Ok(seen.len())
}

/// A block checked completely (every slot, C2–C11 block-local) with its keys and slot
/// indexes: rows materialize from it infallibly.
#[derive(Clone, Debug)]
pub struct CheckedBlock {
    /// The raw block.
    pub raw: RawColumnBlock,
    /// Its keys.
    pub keys: BlockKeys,
    /// Per slot.
    pub slots: Vec<SlotIndex>,
    /// Put index of each entry (`u16::MAX` for a tombstone).
    pub put_of: Vec<u16>,
}

impl CheckedBlock {
    /// Parses and checks a block for a table of `specs`; `zones` are the block's zones (C11).
    ///
    /// # Errors
    ///
    /// The first violated rule.
    pub fn check(
        bytes: Arc<[u8]>,
        specs: &[ColumnSpec],
        zones: Option<&[Zone]>,
    ) -> Result<Self, String> {
        let raw = RawColumnBlock::parse(bytes)?;
        // Phase 16 (C2): a block holds at most the run's slots (`specs` is the run's prefix of
        // the format); fewer for rows stored before an `ADD COLUMN`.
        if raw.s > specs.len() {
            return Err(format!("C2: {} slots, the run has {}", raw.s, specs.len()));
        }
        let keys = raw.decode_keys()?;
        let mut z = zones.map(|z| z.iter());
        let mut slots = Vec::with_capacity(raw.s);
        for (c, spec) in specs[..raw.s].iter().enumerate() {
            let zone = if zoned(spec.data_type) {
                match &mut z {
                    Some(it) => Some(it.next().ok_or("C11: zone missing")?),
                    None => None,
                }
            } else {
                None
            };
            slots.push(raw.check_slot(c, *spec, zone)?);
        }
        if z.as_mut().is_some_and(|it| it.next().is_some()) {
            return Err(format!(
                "C11: zones for more than the block's {} slots",
                raw.s
            ));
        }
        let mut put_of = Vec::with_capacity(raw.n);
        let mut j = 0u16;
        for p in &keys.puts {
            if *p {
                put_of.push(j);
                j += 1;
            } else {
                put_of.push(u16::MAX);
            }
        }
        Ok(Self {
            raw,
            keys,
            slots,
            put_of,
        })
    }

    /// Whether entry `i` is a put (not a tombstone).
    pub fn is_put(&self, i: usize) -> bool {
        self.put_of[i] != u16::MAX
    }

    /// The row of entry `i` (`None` for a tombstone).
    pub fn row(&self, i: usize) -> Option<Row> {
        let j = self.put_of[i];
        if j == u16::MAX {
            return None;
        }
        let j = usize::from(j);
        Some(Row::new(
            self.slots
                .iter()
                .enumerate()
                .map(|(c, index)| self.raw.value(c, index, j))
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests;
