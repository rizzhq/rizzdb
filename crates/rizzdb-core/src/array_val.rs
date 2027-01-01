//! Compact binary [`ArrayVal`] representation and order-preserving array key codec (`docs/internals/sql-and-types.md`).
//!
//! Binary layout (modeled on PostgreSQL `ArrayType`):
//! - Header (`4 + 8 * ndim` bytes):
//!   - `[0]`: `elem_tag: u8` (`1..=14`, matching [`ArrayElemType::tag`])
//!   - `[1]`: `ndim: u8` (`0..=MAX_ARRAY_DIMS`; `0` for empty `{}`)
//!   - `[2]`: `flags: u8` (`bit 0 = has_nulls`, remaining bits `0`)
//!   - `[3]`: `reserved: u8` (`0`)
//!   - `[4 .. 4 + 4*ndim]`: `dims[i]: u32` (little-endian; each `> 0`)
//!   - `[4 + 4*ndim .. 4 + 8*ndim]`: `lbounds[i]: i32` (little-endian)
//! - Optional null bitmap (present iff `flags & 1 != 0`): `ceil(nitems / 8)` bytes, LSB-first
//!   (`1` = non-null, `0` = null; unused high bits in the final byte are `0`).
//! - Non-null elements in row-major order:
//!   - Fixed-width scalars: `Bool` (1B), `Int16` (2B LE), `Int32`/`Float32`/`Date` (4B LE),
//!     `Int64`/`Float64`/`Timestamp`/`Timestamptz` (8B LE), `Uuid` (16B), `Decimal` (`scale: u8` +
//!     `units: i128` LE = 17B).
//!   - Variable-length scalars (`Text`, `Json`, `Bytes`): `len: u32` LE + `len` bytes.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;
use core::cmp::Ordering;
use core::hash::{Hash, Hasher};

use crate::array::{MAX_ARRAY_DIMS, PgArray, parse_pg_array, parse_pg_array_with_hooks};
use crate::error::{Error, Result};
use crate::ids::EnumTypeId;
use crate::semantics::format_pg_array_element;
use crate::types::{ArrayElemType, DataType, Date, Decimal, Interval, TimeMicros, TimestampMicros};
use crate::value::{EnumVal, F32, F64, Json, Value};

const FLAG_HAS_NULLS: u8 = 1;

#[inline]
const fn base_header_len(elem_tag: u8) -> usize {
    if elem_tag == ArrayElemType::TAG_ENUM {
        8
    } else {
        4
    }
}

/// Compact, self-describing binary PostgreSQL array value (`size_of::<ArrayVal>() == 16`,
/// keeping `size_of::<Value>() == 24`; `docs/internals/sql-and-types.md`).
#[derive(Clone, Debug)]
pub struct ArrayVal(Arc<[u8]>);

impl ArrayVal {
    /// Creates an empty (`{}`) array with element type `elem`.
    #[must_use]
    pub fn empty(elem: ArrayElemType) -> Self {
        match elem {
            ArrayElemType::Enum(id) => {
                let id_bytes = id.get().to_le_bytes();
                Self(Arc::from([
                    ArrayElemType::TAG_ENUM,
                    0,
                    0,
                    0,
                    id_bytes[0],
                    id_bytes[1],
                    id_bytes[2],
                    id_bytes[3],
                ]))
            }
            _ => Self(Arc::from([elem.tag(), 0, 0, 0])),
        }
    }

    /// Constructs a 1D array (with default lower bound `1`, or empty `{}` if `values` is empty).
    pub fn from_1d(elem: ArrayElemType, values: &[Value]) -> Result<Self> {
        if values.is_empty() {
            return Ok(Self::empty(elem));
        }
        Self::from_values(elem, &[values.len()], &[1], values)
    }

    /// Constructs an array from explicit `dims`, `lbounds`, and row-major `values`.
    pub fn from_values(
        elem: ArrayElemType,
        dims: &[usize],
        lbounds: &[i32],
        values: &[Value],
    ) -> Result<Self> {
        if dims.len() != lbounds.len() {
            return Err(Error::InvalidValue {
                message: "array dims and lower_bounds length mismatch".to_owned(),
            });
        }
        if dims.len() > MAX_ARRAY_DIMS {
            return Err(Error::InvalidValue {
                message: format!("array dimensions {} exceed MAX_ARRAY_DIMS", dims.len()),
            });
        }
        if dims.is_empty() {
            if !values.is_empty() {
                return Err(Error::InvalidValue {
                    message: "empty-dimension array cannot contain elements".to_owned(),
                });
            }
            return Ok(Self::empty(elem));
        }
        let mut total = 1usize;
        for (&d, &lb) in dims.iter().zip(lbounds) {
            if d == 0 {
                return Err(Error::InvalidValue {
                    message: "non-empty array cannot have a zero-length dimension".to_owned(),
                });
            }
            let d_i32 = i32::try_from(d).map_err(|_| Error::InvalidValue {
                message: "array dimension exceeds i32".to_owned(),
            })?;
            if !crate::array::check_dim_bound(d_i32, lb) {
                return Err(Error::InvalidValue {
                    message: format!("array lower bound {lb} overflows with dimension {d}"),
                });
            }
            total = total.checked_mul(d).ok_or_else(|| Error::InvalidValue {
                message: "array cardinality overflow".to_owned(),
            })?;
        }
        if total != values.len() {
            return Err(Error::InvalidValue {
                message: format!(
                    "array element count {} does not match dims product {total}",
                    values.len()
                ),
            });
        }

        let has_nulls = values.iter().any(|v| matches!(v, Value::Null));
        let flags = if has_nulls { FLAG_HAS_NULLS } else { 0 };
        let bitmap_len = if has_nulls { total.div_ceil(8) } else { 0 };
        let base = base_header_len(elem.tag());
        let header_len = base + 8 * dims.len();
        let mut buf = Vec::with_capacity(header_len + bitmap_len + total * 4);
        buf.push(elem.tag());
        buf.push(dims.len() as u8);
        buf.push(flags);
        buf.push(0);
        if let ArrayElemType::Enum(id) = elem {
            buf.extend_from_slice(&id.get().to_le_bytes());
        }
        for &d in dims {
            let d32 = u32::try_from(d).map_err(|_| Error::InvalidValue {
                message: "array dimension exceeds u32".to_owned(),
            })?;
            buf.extend_from_slice(&d32.to_le_bytes());
        }
        for &lb in lbounds {
            buf.extend_from_slice(&lb.to_le_bytes());
        }
        if has_nulls {
            let bm_start = buf.len();
            buf.resize(bm_start + bitmap_len, 0);
            for (i, v) in values.iter().enumerate() {
                if !matches!(v, Value::Null) {
                    buf[bm_start + (i >> 3)] |= 1u8 << (i & 7);
                }
            }
        }
        for v in values {
            if matches!(v, Value::Null) {
                continue;
            }
            encode_elem(&mut buf, elem, v)?;
        }
        Ok(Self(Arc::from(buf)))
    }

    /// Converts a parsed [`PgArray`] into a typed [`ArrayVal`] with enum catalog lookup,
    /// cooperative cancellation (every 256 elements), and memory reservation hooks covering the
    /// intermediate `Vec<Value>`, element heap payloads, and output [`ArrayVal`] buffer
    /// (`ADR-0105`, `ADR-0113`, `docs/internals/sql-and-types.md`).
    pub fn from_pg_array_with_hooks(
        elem: ArrayElemType,
        arr: &PgArray,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
        check_cancel: &mut dyn FnMut() -> Result<()>,
        reserve_bytes: &mut dyn FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let elem_dt = elem.to_data_type();
        let vec_bytes = arr
            .elems
            .len()
            .saturating_mul(core::mem::size_of::<Value>());
        if vec_bytes > 0 {
            reserve_bytes(vec_bytes)?;
        }
        let mut values = Vec::with_capacity(arr.elems.len());
        let mut has_nulls = false;
        let mut encoded_bytes = 0usize;
        for (idx, e) in arr.elems.iter().enumerate() {
            if (idx & 0xff) == 0 {
                check_cancel()?;
            }
            let v = match e {
                None => {
                    has_nulls = true;
                    Value::Null
                }
                Some(s) => match elem_dt {
                    DataType::Enum(id) => {
                        let def = enums(id).ok_or_else(|| Error::InvalidValue {
                            message: format!("unknown enum type id {}", id.get()),
                        })?;
                        def.parse_value(s)?
                    }
                    _ => elem_dt.parse_array_element_in_tz(s, tz)?,
                },
            };
            let hb = v.heap_bytes();
            if hb > 0 {
                reserve_bytes(hb)?;
            }
            encoded_bytes = encoded_bytes.saturating_add(encoded_elem_bytes(&v));
            values.push(v);
        }
        let bitmap_len = if has_nulls {
            arr.elems.len().div_ceil(8)
        } else {
            0
        };
        let out_est = base_header_len(elem.tag())
            .saturating_add(arr.dims.len().saturating_mul(8))
            .saturating_add(bitmap_len)
            .saturating_add(encoded_bytes);
        if out_est > 0 {
            reserve_bytes(out_est)?;
        }
        let out = Self::from_values(elem, &arr.dims, &arr.lower_bounds, &values)?;
        if out.byte_len() > out_est {
            reserve_bytes(out.byte_len() - out_est)?;
        }
        Ok(out)
    }

    /// Converts a parsed [`PgArray`] into a typed [`ArrayVal`] with enum catalog lookup (`docs/internals/sql-and-types.md`).
    pub fn from_pg_array_with_enums(
        elem: ArrayElemType,
        arr: &PgArray,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Self> {
        let mut noop_cancel = || Ok(());
        let mut noop_reserve = |_bytes: usize| Ok(());
        Self::from_pg_array_with_hooks(elem, arr, tz, enums, &mut noop_cancel, &mut noop_reserve)
    }

    /// Converts a parsed [`PgArray`] into a typed [`ArrayVal`], resolving `TIMESTAMPTZ` elements
    /// in `tz` (`docs/internals/sql-and-types.md`).
    pub fn from_pg_array_in_tz(
        elem: ArrayElemType,
        arr: &PgArray,
        tz: &crate::TimeZone,
    ) -> Result<Self> {
        Self::from_pg_array_with_enums(elem, arr, tz, &|_| None)
    }

    /// Converts a parsed [`PgArray`] into a typed [`ArrayVal`].
    pub fn from_pg_array(elem: ArrayElemType, arr: &PgArray) -> Result<Self> {
        Self::from_pg_array_in_tz(elem, arr, &crate::TimeZone::UTC)
    }

    /// Parses a canonical PostgreSQL `{...}` array literal into an [`ArrayVal`] in `tz` with
    /// enum catalog lookup, cooperative cancellation, and memory reservation hooks (`ADR-0105`,
    /// `ADR-0113`, `docs/internals/sql-and-types.md`).
    pub fn parse_pg_text_with_hooks(
        elem: ArrayElemType,
        raw: &str,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
        check_cancel: &mut dyn FnMut() -> Result<()>,
        reserve_bytes: &mut dyn FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let arr = parse_pg_array_with_hooks(raw, check_cancel, reserve_bytes)?;
        Self::from_pg_array_with_hooks(elem, &arr, tz, enums, check_cancel, reserve_bytes)
    }

    /// Parses a canonical PostgreSQL `{...}` array literal into an [`ArrayVal`] in `tz` with
    /// enum catalog lookup (`docs/internals/sql-and-types.md`).
    pub fn parse_pg_text_with_enums(
        elem: ArrayElemType,
        raw: &str,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Self> {
        // alloc-bounded: public constructor for bounded SQL literals/wire params; query data paths use parse_pg_text_with_hooks
        let arr = parse_pg_array(raw)?;
        Self::from_pg_array_with_enums(elem, &arr, tz, enums)
    }

    /// Parses a canonical PostgreSQL `{...}` array literal into an [`ArrayVal`] in `tz`
    /// (`docs/internals/sql-and-types.md`).
    pub fn parse_pg_text_in_tz(
        elem: ArrayElemType,
        raw: &str,
        tz: &crate::TimeZone,
    ) -> Result<Self> {
        Self::parse_pg_text_with_enums(elem, raw, tz, &|_| None)
    }

    /// Parses a canonical PostgreSQL `{...}` array literal into an [`ArrayVal`].
    pub fn parse_pg_text(elem: ArrayElemType, raw: &str) -> Result<Self> {
        Self::parse_pg_text_in_tz(elem, raw, &crate::TimeZone::UTC)
    }

    /// Validates raw binary bytes (from WAL, `.blb`, or fuzz input) without allocating.
    pub fn validate_bytes(bytes: &[u8]) -> Result<()> {
        validate_array_bytes(bytes)
    }

    /// Validates raw binary bytes (from WAL, `.blb`, or fuzz input) and wraps them zero-copy.
    pub fn from_bytes(bytes: Arc<[u8]>) -> Result<Self> {
        validate_array_bytes(&bytes)?;
        Ok(Self(bytes))
    }

    /// Raw binary bytes of this array (valid for direct `.blb` or WAL storage).
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Underlying `Arc<[u8]>` backing this array (zero-copy for memtable storage).
    #[inline]
    #[must_use]
    pub fn as_arc_bytes(&self) -> &Arc<[u8]> {
        &self.0
    }

    /// Encoded payload length in bytes.
    #[inline]
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.0.len()
    }

    /// Element type tag (`1..=17`, matching [`ArrayElemType::tag`]).
    #[inline]
    #[must_use]
    pub fn elem_tag(&self) -> u8 {
        self.0[0]
    }

    /// Returns the [`EnumTypeId`] carried in the extended header when `elem_tag == TAG_ENUM`
    /// (`docs/internals/sql-and-types.md`), or `None` for non-enum arrays.
    #[inline]
    #[must_use]
    pub fn enum_type_id(&self) -> Option<EnumTypeId> {
        if self.0[0] == ArrayElemType::TAG_ENUM {
            Some(EnumTypeId::new(u32::from_le_bytes(
                self.0[4..8].try_into().expect("4 bytes"),
            )))
        } else {
            None
        }
    }

    /// Canonical [`ArrayElemType`] (for `Decimal`, returns `precision = 38, scale = 0`; each
    /// element preserves its exact scale).
    #[inline]
    #[must_use]
    pub fn elem_type(&self) -> ArrayElemType {
        ArrayElemType::from_tag_with_enum(self.0[0], self.enum_type_id())
            .expect("validated ArrayVal elem_tag")
    }

    /// Whether this array's element tag (and `EnumTypeId`, if enum) matches `elem`.
    #[inline]
    #[must_use]
    pub fn matches_elem_type(&self, elem: ArrayElemType) -> bool {
        match elem {
            ArrayElemType::Enum(id) => {
                self.0[0] == ArrayElemType::TAG_ENUM && self.enum_type_id() == Some(id)
            }
            _ => self.0[0] == elem.tag(),
        }
    }

    /// Number of dimensions (`0` for `{}`).
    #[inline]
    #[must_use]
    pub fn ndims(&self) -> usize {
        self.0[1] as usize
    }

    /// Whether this array contains at least one `NULL` element.
    #[inline]
    #[must_use]
    pub fn has_nulls(&self) -> bool {
        (self.0[2] & FLAG_HAS_NULLS) != 0
    }

    /// Dimension lengths (`empty` for `{}`).
    #[must_use]
    pub fn dims(&self) -> Vec<usize> {
        let ndim = self.ndims();
        let base = base_header_len(self.0[0]);
        let mut out = Vec::with_capacity(ndim);
        for i in 0..ndim {
            let off = base + i * 4;
            let d = u32::from_le_bytes(self.0[off..off + 4].try_into().expect("4 bytes"));
            out.push(d as usize);
        }
        out
    }

    /// Dimension lower bounds (`empty` for `{}`).
    #[must_use]
    pub fn lbounds(&self) -> Vec<i32> {
        let ndim = self.ndims();
        let base = base_header_len(self.0[0]) + ndim * 4;
        let mut out = Vec::with_capacity(ndim);
        for i in 0..ndim {
            let off = base + i * 4;
            let lb = i32::from_le_bytes(self.0[off..off + 4].try_into().expect("4 bytes"));
            out.push(lb);
        }
        out
    }

    /// Total number of leaf elements (`cardinality`).
    #[must_use]
    pub fn cardinality(&self) -> usize {
        let ndim = self.ndims();
        if ndim == 0 {
            return 0;
        }
        let base = base_header_len(self.0[0]);
        let mut total = 1usize;
        for i in 0..ndim {
            let off = base + i * 4;
            let d = u32::from_le_bytes(self.0[off..off + 4].try_into().expect("4 bytes"));
            total *= d as usize;
        }
        total
    }

    /// Length of 1-based dimension `dim`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn dim_len(&self, dim: i32) -> Option<usize> {
        let idx = usize::try_from(dim.checked_sub(1)?).ok()?;
        if idx >= self.ndims() {
            return None;
        }
        let off = base_header_len(self.0[0]) + idx * 4;
        Some(u32::from_le_bytes(self.0[off..off + 4].try_into().expect("4 bytes")) as usize)
    }

    /// Lower bound of 1-based dimension `dim`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn dim_lower(&self, dim: i32) -> Option<i32> {
        let idx = usize::try_from(dim.checked_sub(1)?).ok()?;
        let ndim = self.ndims();
        if idx >= ndim {
            return None;
        }
        let off = base_header_len(self.0[0]) + ndim * 4 + idx * 4;
        Some(i32::from_le_bytes(
            self.0[off..off + 4].try_into().expect("4 bytes"),
        ))
    }

    /// Upper bound of 1-based dimension `dim`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn dim_upper(&self, dim: i32) -> Option<i32> {
        let len = self.dim_len(dim)?;
        let lb = self.dim_lower(dim)?;
        let span = i32::try_from(len).ok()?;
        lb.checked_add(span)?.checked_sub(1)
    }

    /// Iterates decoded leaf elements in row-major order (`Value::Null` for nulls).
    #[must_use]
    pub fn iter(&self) -> ArrayIter<'_> {
        let ndim = self.ndims();
        let nitems = self.cardinality();
        let header_end = base_header_len(self.0[0]) + 8 * ndim;
        let has_nulls = self.has_nulls();
        let bitmap_len = if has_nulls { nitems.div_ceil(8) } else { 0 };
        ArrayIter {
            bytes: &self.0,
            elem_tag: self.0[0],
            enum_type_id: self.enum_type_id(),
            nitems,
            index: 0,
            bitmap: if has_nulls {
                Some(&self.0[header_end..header_end + bitmap_len])
            } else {
                None
            },
            cursor: header_end + bitmap_len,
        }
    }

    /// Decodes all leaf elements in row-major order.
    #[must_use]
    pub fn decode_values(&self) -> Vec<Value> {
        self.iter().collect()
    }

    /// Decodes all leaf elements while reserving estimated element and variable-length heap
    /// memory via `reserve_bytes` and polling `check_cancel` every 256 items.
    ///
    /// # Errors
    ///
    /// Returns any refusal from `check_cancel` or `reserve_bytes`.
    pub fn decode_values_with_hooks(
        &self,
        check_cancel: &mut dyn FnMut() -> Result<()>,
        reserve_bytes: &mut dyn FnMut(usize) -> Result<()>,
    ) -> Result<Vec<Value>> {
        check_cancel()?;
        let card = self.cardinality();
        let fixed = card.saturating_mul(core::mem::size_of::<Value>());
        let is_var_arc = matches!(
            self.elem_type(),
            ArrayElemType::Text | ArrayElemType::Json | ArrayElemType::Bytes
        );
        let heap = if is_var_arc {
            self.byte_len()
                .saturating_add(card.saturating_mul(crate::query_memory::VALUE_OVERHEAD))
        } else {
            0
        };
        let total = fixed.saturating_add(heap);
        if total > 0 {
            reserve_bytes(total)?;
        }
        let mut out = Vec::with_capacity(card.min(4096));
        for (idx, val) in self.iter().enumerate() {
            if (idx & 0xff) == 0 {
                check_cancel()?;
            }
            out.push(val);
        }
        Ok(out)
    }

    /// Decodes all leaf elements of this array while reserving estimated element and heap
    /// payload bytes against `rc` and polling cooperative cancellation every 256 items.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] or cancellation errors from `rc`.
    pub fn decode_values_metered<'a>(
        &self,
        rc: &'a dyn crate::ctx::Resources,
    ) -> Result<(Vec<Value>, crate::ctx::Reservation<'a>)> {
        let mut guard = crate::ctx::Reservation::new(rc);
        let metered = rc.metered();
        let mut cancel = || rc.check_cancel();
        let mut reserve = |bytes: usize| {
            if metered {
                guard.grow(bytes)?;
            }
            Ok(())
        };
        let vals = self.decode_values_with_hooks(&mut cancel, &mut reserve)?;
        Ok((vals, guard))
    }

    /// Converts back to a [`PgArray`] (canonical text element strings).
    #[must_use]
    pub fn to_pg_array(&self) -> PgArray {
        let elems = self.iter().map(|v| v.pg_text()).collect();
        PgArray {
            dims: self.dims(),
            lower_bounds: self.lbounds(),
            elems,
        }
    }

    /// Formats this array as canonical PostgreSQL array text in `tz`, resolving enum labels via
    /// `enums` (`docs/internals/sql-and-types.md`), failing closed with [`Error::InvalidValue`] if
    /// an enum label cannot be resolved.
    pub fn try_format_pg_text_with_enums(
        &self,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<String> {
        let ndim = self.ndims();
        if ndim == 0 {
            return Ok("{}".to_owned());
        }
        let dims = self.dims();
        let lbounds = self.lbounds();
        let mut out = String::new();
        if lbounds.iter().any(|&lb| lb != 1) {
            for (&d, &lb) in dims.iter().zip(&lbounds) {
                let ub = i64::from(lb) + (d as i64) - 1;
                out.push_str(&format!("[{lb}:{ub}]"));
            }
            out.push('=');
        }
        let mut it = self.iter();
        try_format_dim_iter(&dims, 0, &mut it, tz, enums, &mut out)?;
        Ok(out)
    }

    /// Formats this array as canonical PostgreSQL array text in `tz`, resolving enum labels via
    /// `enums` (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn format_pg_text_with_enums(
        &self,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> String {
        let ndim = self.ndims();
        if ndim == 0 {
            return "{}".to_owned();
        }
        let dims = self.dims();
        let lbounds = self.lbounds();
        let mut out = String::new();
        if lbounds.iter().any(|&lb| lb != 1) {
            for (&d, &lb) in dims.iter().zip(&lbounds) {
                let ub = i64::from(lb) + (d as i64) - 1;
                out.push_str(&format!("[{lb}:{ub}]"));
            }
            out.push('=');
        }
        let mut it = self.iter();
        format_dim_iter(&dims, 0, &mut it, tz, enums, &mut out);
        out
    }

    /// Formats this array as canonical PostgreSQL array text in `tz` (`{...}` or `[lb:ub]={...}`;
    /// `docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn format_pg_text_in_tz(&self, tz: &crate::TimeZone) -> String {
        self.format_pg_text_with_enums(tz, &|_| None)
    }

    /// Formats this array as canonical PostgreSQL array text (`{...}` or `[lb:ub]={...}`).
    #[must_use]
    pub fn format_pg_text(&self) -> String {
        self.format_pg_text_in_tz(&crate::TimeZone::UTC)
    }

    /// Subscripts this array with one or more 1-based (or custom lower-bound) indices.
    /// Returns `Value::Null` if out of bounds, a scalar element if all dimensions are indexed, or
    /// a sub-`ArrayVal` if fewer indices than dimensions are provided (PostgreSQL semantics).
    pub fn subscript(&self, indices: &[i32]) -> Result<Value> {
        let ndim = self.ndims();
        if indices.is_empty() || ndim == 0 || indices.len() > ndim {
            return Ok(Value::Null);
        }
        let dims = self.dims();
        let lbounds = self.lbounds();
        let mut flat_offset = 0usize;
        let mut stride = self.cardinality();
        for (k, &idx) in indices.iter().enumerate() {
            let d = dims[k];
            let lb = lbounds[k];
            let rel = i64::from(idx) - i64::from(lb);
            if rel < 0 || rel >= (d as i64) {
                return Ok(Value::Null);
            }
            stride /= d;
            flat_offset += (rel as usize) * stride;
        }
        if indices.len() == ndim {
            return Ok(self.iter().nth(flat_offset).unwrap_or(Value::Null));
        }
        let sub_dims = &dims[indices.len()..];
        let sub_lbounds = vec![1i32; sub_dims.len()];
        let sub_vals: Vec<Value> = self.iter().skip(flat_offset).take(stride).collect();
        Ok(Value::Array(Self::from_values(
            self.elem_type(),
            sub_dims,
            &sub_lbounds,
            &sub_vals,
        )?))
    }

    /// Encodes this array into PostgreSQL v3 binary wire format, resolving enum labels via `enums`
    /// (`docs/internals/sql-and-types.md`).
    pub fn encode_pg_binary_with_enums(
        &self,
        elem_dt: DataType,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let ndim = i32::try_from(self.ndims()).map_err(|_| Error::InvalidValue {
            message: "array dimension count exceeds i32".to_owned(),
        })?;
        let has_null: i32 = i32::from(self.has_nulls());
        let elem_oid = elem_dt.pg_oid();

        out.extend_from_slice(&ndim.to_be_bytes());
        out.extend_from_slice(&has_null.to_be_bytes());
        out.extend_from_slice(&elem_oid.to_be_bytes());
        for (&d, &lb) in self.dims().iter().zip(&self.lbounds()) {
            let d_i32 = i32::try_from(d).map_err(|_| Error::InvalidValue {
                message: "array dimension length exceeds i32".to_owned(),
            })?;
            out.extend_from_slice(&d_i32.to_be_bytes());
            out.extend_from_slice(&lb.to_be_bytes());
        }
        let mut cell_buf = Vec::new();
        for val in self.iter() {
            if matches!(val, Value::Null) {
                out.extend_from_slice(&(-1_i32).to_be_bytes());
            } else {
                cell_buf.clear();
                if elem_dt.write_pg_binary_value_with_enums(&val, enums, &mut cell_buf)? {
                    let len = i32::try_from(cell_buf.len()).map_err(|_| Error::InvalidValue {
                        message: "binary array element exceeds i32".to_owned(),
                    })?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(&cell_buf);
                } else {
                    out.extend_from_slice(&(-1_i32).to_be_bytes());
                }
            }
        }
        Ok(())
    }

    /// Encodes this array into PostgreSQL v3 binary wire format.
    pub fn encode_pg_binary(&self, elem_dt: DataType, out: &mut Vec<u8>) -> Result<()> {
        self.encode_pg_binary_with_enums(elem_dt, &|_| None, out)
    }
}

fn try_format_dim_iter(
    dims: &[usize],
    depth: usize,
    it: &mut ArrayIter<'_>,
    tz: &crate::TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) -> Result<()> {
    out.push('{');
    let len = dims[depth];
    for i in 0..len {
        if i > 0 {
            out.push(',');
        }
        if depth + 1 == dims.len() {
            match it.next() {
                None => out.push_str("NULL"),
                Some(v) => match v.try_pg_text_with_enums(tz, enums)? {
                    None => out.push_str("NULL"),
                    Some(s) => out.push_str(&format_pg_array_element(Some(&s))),
                },
            }
        } else {
            try_format_dim_iter(dims, depth + 1, it, tz, enums, out)?;
        }
    }
    out.push('}');
    Ok(())
}

fn format_dim_iter(
    dims: &[usize],
    depth: usize,
    it: &mut ArrayIter<'_>,
    tz: &crate::TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) {
    out.push('{');
    let len = dims[depth];
    for i in 0..len {
        if i > 0 {
            out.push(',');
        }
        if depth + 1 == dims.len() {
            match it.next().and_then(|v| v.pg_text_with_enums(tz, enums)) {
                None => out.push_str("NULL"),
                Some(s) => out.push_str(&format_pg_array_element(Some(&s))),
            }
        } else {
            format_dim_iter(dims, depth + 1, it, tz, enums, out);
        }
    }
    out.push('}');
}

/// Row-major iterator over the decoded [`Value`] elements of an [`ArrayVal`].
pub struct ArrayIter<'a> {
    bytes: &'a [u8],
    elem_tag: u8,
    enum_type_id: Option<EnumTypeId>,
    nitems: usize,
    index: usize,
    bitmap: Option<&'a [u8]>,
    cursor: usize,
}

impl Iterator for ArrayIter<'_> {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        if self.index >= self.nitems {
            return None;
        }
        let i = self.index;
        self.index += 1;
        if let Some(bm) = self.bitmap
            && (bm[i >> 3] & (1u8 << (i & 7))) == 0
        {
            return Some(Value::Null);
        }
        let v = decode_elem_unchecked(
            self.bytes,
            &mut self.cursor,
            self.elem_tag,
            self.enum_type_id,
        );
        Some(v)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.nitems.saturating_sub(self.index);
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for ArrayIter<'_> {}

impl ArrayVal {
    /// Whether `self` and `other` have SQL-compatible element families (same tag, both numeric,
    /// or both temporal; for enums, the same `EnumTypeId`; `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub fn same_sql_family(&self, other: &Self) -> bool {
        if self.0[0] == ArrayElemType::TAG_ENUM || other.0[0] == ArrayElemType::TAG_ENUM {
            return self.0[0] == ArrayElemType::TAG_ENUM
                && other.0[0] == ArrayElemType::TAG_ENUM
                && self.enum_type_id() == other.enum_type_id();
        }
        sql_set_family(self.0[0]) == sql_set_family(other.0[0])
    }

    /// Cross-type SQL array comparison (`ARRAY[1::int]` vs `ARRAY[1::bigint]`, mixed numeric or
    /// `Date`/`Timestamp` element types; `docs/internals/sql-and-types.md`).
    ///
    /// Matches PostgreSQL `array_cmp`: row-major element comparison with inner `NULL` sorting
    /// LAST (`NULL > non-NULL`), then `nitems`, `ndim`, `dims[i]`, `lbounds[i]`. Returns
    /// [`Error::InvalidQuery`] (`42883`) when element types belong to incompatible SQL families.
    pub fn cmp_mixed(&self, other: &Self) -> Result<Ordering> {
        self.cmp_mixed_in_tz(other, &crate::TimeZone::UTC)
    }

    /// Timezone-aware cross-type SQL array comparison (`docs/internals/sql-and-types.md`).
    pub fn cmp_mixed_in_tz(&self, other: &Self, tz: &crate::TimeZone) -> Result<Ordering> {
        if !self.same_sql_family(other) {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::UndefinedFunction,
                message: format!(
                    "operator does not exist: {} = {}",
                    DataType::Array(self.elem_type()).pg_type_name(),
                    DataType::Array(other.elem_type()).pg_type_name(),
                ),
            });
        }
        if self.0 == other.0 {
            return Ok(Ordering::Equal);
        }
        if self.elem_tag() == other.elem_tag() {
            return Ok(self.cmp(other));
        }
        let mut it1 = self.iter();
        let mut it2 = other.iter();
        loop {
            match (it1.next(), it2.next()) {
                (Some(a), Some(b)) => {
                    let ord = match (&a, &b) {
                        (Value::Null, Value::Null) => Ordering::Equal,
                        (Value::Null, _) => Ordering::Greater,
                        (_, Value::Null) => Ordering::Less,
                        _ => a.sql_cmp_mixed_in_tz(&b, tz)?.unwrap_or(Ordering::Equal),
                    };
                    if ord != Ordering::Equal {
                        return Ok(ord);
                    }
                }
                (None, Some(_)) => return Ok(Ordering::Less),
                (Some(_), None) => return Ok(Ordering::Greater),
                (None, None) => break,
            }
        }
        let ndim_ord = self.ndims().cmp(&other.ndims());
        if ndim_ord != Ordering::Equal {
            return Ok(ndim_ord);
        }
        let dims_ord = self.dims().cmp(&other.dims());
        if dims_ord != Ordering::Equal {
            return Ok(dims_ord);
        }
        Ok(self.lbounds().cmp(&other.lbounds()))
    }

    /// Cross-type total ordering for `ORDER BY` over arrays (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn order_cmp(&self, other: &Self) -> Ordering {
        if self.0 == other.0 {
            return Ordering::Equal;
        }
        let fam_ord = sql_set_family(self.elem_tag()).cmp(&sql_set_family(other.elem_tag()));
        if fam_ord != Ordering::Equal {
            return fam_ord;
        }
        if self.elem_tag() == other.elem_tag() {
            return self.cmp(other);
        }
        let mut it1 = self.iter();
        let mut it2 = other.iter();
        loop {
            match (it1.next(), it2.next()) {
                (Some(a), Some(b)) => {
                    let ord = match (&a, &b) {
                        (Value::Null, Value::Null) => Ordering::Equal,
                        (Value::Null, _) => Ordering::Greater,
                        (_, Value::Null) => Ordering::Less,
                        _ => a.sql_order_cmp(&b),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (None, None) => break,
            }
        }
        let ndim_ord = self.ndims().cmp(&other.ndims());
        if ndim_ord != Ordering::Equal {
            return ndim_ord;
        }
        let dims_ord = self.dims().cmp(&other.dims());
        if dims_ord != Ordering::Equal {
            return dims_ord;
        }
        self.lbounds().cmp(&other.lbounds())
    }

    /// Cross-type SQL set equality (`DISTINCT`, `GROUP BY`, `UNION`, hash join) consistent with
    /// [`Self::sql_set_hash`] (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn sql_set_eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        if !self.same_sql_family(other) {
            return false;
        }
        if self.ndims() != other.ndims()
            || self.cardinality() != other.cardinality()
            || self.dims() != other.dims()
            || self.lbounds() != other.lbounds()
        {
            return false;
        }
        self.iter()
            .zip(other.iter())
            .all(|(a, b)| a.sql_set_eq_scalar(&b))
    }

    /// Cross-type SQL set hash consistent with [`Self::sql_set_eq`] (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn sql_set_hash<H: Hasher>(&self, state: &mut H) {
        0xE0_u8.hash(state);
        sql_set_family(self.elem_tag()).hash(state);
        if let Some(id) = self.enum_type_id() {
            id.hash(state);
        }
        self.cardinality().hash(state);
        for v in self.iter() {
            match v {
                Value::Null => 0u8.hash(state),
                other => {
                    1u8.hash(state);
                    other.sql_set_hash_scalar(state);
                }
            }
        }
        self.ndims().hash(state);
        self.dims().hash(state);
        self.lbounds().hash(state);
    }
}

#[inline]
pub(crate) const fn sql_set_family(tag: u8) -> u8 {
    match tag {
        ArrayElemType::TAG_INT16
        | ArrayElemType::TAG_INT32
        | ArrayElemType::TAG_INT64
        | ArrayElemType::TAG_FLOAT32
        | ArrayElemType::TAG_FLOAT64
        | ArrayElemType::TAG_DECIMAL => 0xE1,
        ArrayElemType::TAG_DATE | ArrayElemType::TAG_TIMESTAMP => 0xE2,
        other => other,
    }
}

impl PartialEq for ArrayVal {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        if self.elem_tag() != other.elem_tag() || self.enum_type_id() != other.enum_type_id() {
            return false;
        }
        // Decimal (`1.0` vs `1.00`) and Float (`-0.0` vs `+0.0`, NaN payloads) have multiple
        // canonical byte representations for equal values.
        if matches!(
            self.elem_tag(),
            ArrayElemType::TAG_DECIMAL
                | ArrayElemType::TAG_FLOAT32
                | ArrayElemType::TAG_FLOAT64
                | ArrayElemType::TAG_INTERVAL
        ) {
            self.cmp(other) == Ordering::Equal
        } else {
            false
        }
    }
}

impl Eq for ArrayVal {}

impl PartialOrd for ArrayVal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ArrayVal {
    /// Exact PostgreSQL `array_cmp` semantics:
    /// row-major element comparison with inner `NULL` sorting LAST (`NULL > non-NULL`), mixed-scale
    /// `Decimal::cmp_mixed`, then `nitems`, `ndim`, `dims[i]`, `lbounds[i]`.
    fn cmp(&self, other: &Self) -> Ordering {
        if self.0 == other.0 {
            return Ordering::Equal;
        }
        let tag_ord = self.elem_tag().cmp(&other.elem_tag());
        if tag_ord != Ordering::Equal {
            return tag_ord;
        }
        let enum_ord = self.enum_type_id().cmp(&other.enum_type_id());
        if enum_ord != Ordering::Equal {
            return enum_ord;
        }
        let mut it1 = self.iter();
        let mut it2 = other.iter();
        loop {
            match (it1.next(), it2.next()) {
                (Some(a), Some(b)) => {
                    let ord = cmp_array_elem(&a, &b);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (None, None) => break,
            }
        }
        let ndim_ord = self.ndims().cmp(&other.ndims());
        if ndim_ord != Ordering::Equal {
            return ndim_ord;
        }
        let dims_ord = self.dims().cmp(&other.dims());
        if dims_ord != Ordering::Equal {
            return dims_ord;
        }
        self.lbounds().cmp(&other.lbounds())
    }
}

impl Hash for ArrayVal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.elem_tag().hash(state);
        if let Some(id) = self.enum_type_id() {
            id.hash(state);
        }
        self.cardinality().hash(state);
        for v in self.iter() {
            match v {
                Value::Null => 0u8.hash(state),
                Value::Bool(b) => {
                    1u8.hash(state);
                    b.hash(state);
                }
                Value::Int16(n) => {
                    1u8.hash(state);
                    n.hash(state);
                }
                Value::Int32(n) => {
                    1u8.hash(state);
                    n.hash(state);
                }
                Value::Int64(n) => {
                    1u8.hash(state);
                    n.hash(state);
                }
                Value::Float32(f) => {
                    1u8.hash(state);
                    f.hash(state);
                }
                Value::Float64(f) => {
                    1u8.hash(state);
                    f.hash(state);
                }
                Value::Text(s) => {
                    1u8.hash(state);
                    s.hash(state);
                }
                Value::Json(j) => {
                    1u8.hash(state);
                    j.hash(state);
                }
                Value::Decimal(d) => {
                    1u8.hash(state);
                    d.canonical_key().hash(state);
                }
                Value::Date(d) => {
                    1u8.hash(state);
                    d.hash(state);
                }
                Value::Timestamp(t) | Value::Timestamptz(t) => {
                    1u8.hash(state);
                    t.hash(state);
                }
                Value::Interval(iv) => {
                    1u8.hash(state);
                    iv.hash(state);
                }
                Value::Time(t) => {
                    1u8.hash(state);
                    t.hash(state);
                }
                Value::Bytes(b) => {
                    1u8.hash(state);
                    b.hash(state);
                }
                Value::Uuid(u) => {
                    1u8.hash(state);
                    u.hash(state);
                }
                Value::Enum(ev) => {
                    1u8.hash(state);
                    ev.hash(state);
                }
                Value::Array(_) => unreachable!("ArrayVal elements are scalar"),
            }
        }
        self.ndims().hash(state);
        self.dims().hash(state);
        self.lbounds().hash(state);
    }
}

#[inline]
fn cmp_array_elem(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater, // PG: inner NULL sorts LAST
        (_, Value::Null) => Ordering::Less,
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Int16(x), Value::Int16(y)) => x.cmp(y),
        (Value::Int32(x), Value::Int32(y)) => x.cmp(y),
        (Value::Int64(x), Value::Int64(y)) => x.cmp(y),
        (Value::Float32(x), Value::Float32(y)) => x.cmp(y),
        (Value::Float64(x), Value::Float64(y)) => x.cmp(y),
        (Value::Text(x), Value::Text(y)) => x.cmp(y),
        (Value::Json(x), Value::Json(y)) => x.cmp(y),
        (Value::Decimal(x), Value::Decimal(y)) => x.cmp_mixed(*y),
        (Value::Date(x), Value::Date(y)) => x.cmp(y),
        (Value::Timestamp(x), Value::Timestamp(y)) => x.cmp(y),
        (Value::Timestamptz(x), Value::Timestamptz(y)) => x.cmp(y),
        (Value::Interval(x), Value::Interval(y)) => x.cmp(y),
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        (Value::Uuid(x), Value::Uuid(y)) => x.cmp(y),
        (Value::Enum(x), Value::Enum(y)) => x.cmp(y),
        _ => unreachable!("ArrayVal::cmp compares arrays of identical elem_tag"),
    }
}

fn encoded_elem_bytes(v: &Value) -> usize {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int16(_) => 2,
        Value::Int32(_) | Value::Float32(_) | Value::Date(_) => 4,
        Value::Int64(_)
        | Value::Float64(_)
        | Value::Timestamp(_)
        | Value::Timestamptz(_)
        | Value::Time(_)
        | Value::Enum(_) => 8,
        Value::Uuid(_) | Value::Interval(_) => 16,
        Value::Decimal(_) => 17,
        Value::Text(s) => 4usize.saturating_add(s.len()),
        Value::Json(j) => 4usize.saturating_add(j.as_str().len()),
        Value::Bytes(b) => 4usize.saturating_add(b.len()),
        Value::Array(a) => a.byte_len(),
    }
}

fn encode_elem(out: &mut Vec<u8>, elem: ArrayElemType, v: &Value) -> Result<()> {
    match (elem, v) {
        (ArrayElemType::Bool, Value::Bool(b)) => out.push(u8::from(*b)),
        (ArrayElemType::Int16, Value::Int16(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (ArrayElemType::Int32, Value::Int32(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (ArrayElemType::Int64, Value::Int64(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (ArrayElemType::Float32, Value::Float32(f)) => {
            out.extend_from_slice(&f.get().to_bits().to_le_bytes());
        }
        (ArrayElemType::Float64, Value::Float64(f)) => {
            out.extend_from_slice(&f.get().to_bits().to_le_bytes());
        }
        (ArrayElemType::Text, Value::Text(s)) => {
            let b = s.as_bytes();
            let len = u32::try_from(b.len()).map_err(|_| Error::InvalidValue {
                message: "array text element exceeds u32".to_owned(),
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(b);
        }
        (ArrayElemType::Json, Value::Json(j)) => {
            let b = j.as_str().as_bytes();
            let len = u32::try_from(b.len()).map_err(|_| Error::InvalidValue {
                message: "array json element exceeds u32".to_owned(),
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(b);
        }
        (ArrayElemType::Decimal { .. }, Value::Decimal(d)) => {
            out.push(d.scale());
            out.extend_from_slice(&d.units().to_le_bytes());
        }
        (ArrayElemType::Date, Value::Date(d)) => out.extend_from_slice(&d.days().to_le_bytes()),
        (ArrayElemType::Timestamp, Value::Timestamp(t)) => {
            out.extend_from_slice(&t.micros().to_le_bytes());
        }
        (ArrayElemType::Timestamptz, Value::Timestamptz(t)) => {
            out.extend_from_slice(&t.micros().to_le_bytes());
        }
        (ArrayElemType::Interval, Value::Interval(iv)) => {
            out.extend_from_slice(&iv.to_le_bytes());
        }
        (ArrayElemType::Time, Value::Time(t)) => {
            out.extend_from_slice(&t.micros().to_le_bytes());
        }
        (ArrayElemType::Bytes, Value::Bytes(b)) => {
            let len = u32::try_from(b.len()).map_err(|_| Error::InvalidValue {
                message: "array bytes element exceeds u32".to_owned(),
            })?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(b);
        }
        (ArrayElemType::Uuid, Value::Uuid(u)) => out.extend_from_slice(u),
        (ArrayElemType::Enum(id), Value::Enum(ev)) if ev.type_id == id => {
            out.extend_from_slice(&ev.sort_order.to_le_bytes());
        }
        _ => {
            return Err(Error::InvalidValue {
                message: format!("array element value {v:?} does not match element type {elem:?}"),
            });
        }
    }
    Ok(())
}

fn decode_elem_unchecked(
    bytes: &[u8],
    cursor: &mut usize,
    elem_tag: u8,
    enum_type_id: Option<EnumTypeId>,
) -> Value {
    let take = |cur: &mut usize, n: usize| -> &[u8] {
        let start = *cur;
        *cur += n;
        &bytes[start..*cur]
    };
    match elem_tag {
        ArrayElemType::TAG_BOOL => Value::Bool(take(cursor, 1)[0] != 0),
        ArrayElemType::TAG_INT16 => {
            Value::Int16(i16::from_le_bytes(take(cursor, 2).try_into().expect("2B")))
        }
        ArrayElemType::TAG_INT32 => {
            Value::Int32(i32::from_le_bytes(take(cursor, 4).try_into().expect("4B")))
        }
        ArrayElemType::TAG_INT64 => {
            Value::Int64(i64::from_le_bytes(take(cursor, 8).try_into().expect("8B")))
        }
        ArrayElemType::TAG_FLOAT32 => {
            let bits = u32::from_le_bytes(take(cursor, 4).try_into().expect("4B"));
            Value::Float32(F32::new(f32::from_bits(bits)))
        }
        ArrayElemType::TAG_FLOAT64 => {
            let bits = u64::from_le_bytes(take(cursor, 8).try_into().expect("8B"));
            Value::Float64(F64::new(f64::from_bits(bits)))
        }
        ArrayElemType::TAG_TEXT => {
            let len = u32::from_le_bytes(take(cursor, 4).try_into().expect("4B")) as usize;
            let s = core::str::from_utf8(take(cursor, len)).expect("validated UTF-8");
            Value::Text(Arc::from(s))
        }
        ArrayElemType::TAG_JSON => {
            let len = u32::from_le_bytes(take(cursor, 4).try_into().expect("4B")) as usize;
            let s = core::str::from_utf8(take(cursor, len)).expect("validated UTF-8");
            Value::Json(Json::from_canonical_str(s))
        }
        ArrayElemType::TAG_DECIMAL => {
            let scale = take(cursor, 1)[0];
            let units = i128::from_le_bytes(take(cursor, 16).try_into().expect("16B"));
            Value::Decimal(Decimal::from_raw(scale, units))
        }
        ArrayElemType::TAG_DATE => {
            let days = i32::from_le_bytes(take(cursor, 4).try_into().expect("4B"));
            Value::Date(Date::from_days_raw(days))
        }
        ArrayElemType::TAG_TIMESTAMP => {
            let micros = i64::from_le_bytes(take(cursor, 8).try_into().expect("8B"));
            Value::Timestamp(TimestampMicros::from_micros_raw(micros))
        }
        ArrayElemType::TAG_TIMESTAMPTZ => {
            let micros = i64::from_le_bytes(take(cursor, 8).try_into().expect("8B"));
            Value::Timestamptz(TimestampMicros::from_micros_raw(micros))
        }
        ArrayElemType::TAG_INTERVAL => {
            let raw: [u8; 16] = take(cursor, 16).try_into().expect("16B");
            Value::Interval(Interval::from_le_bytes(raw))
        }
        ArrayElemType::TAG_TIME => {
            let micros = i64::from_le_bytes(take(cursor, 8).try_into().expect("8B"));
            Value::Time(TimeMicros::from_micros_raw(micros))
        }
        ArrayElemType::TAG_BYTES => {
            let len = u32::from_le_bytes(take(cursor, 4).try_into().expect("4B")) as usize;
            Value::Bytes(Arc::from(take(cursor, len)))
        }
        ArrayElemType::TAG_UUID => {
            let raw: [u8; 16] = take(cursor, 16).try_into().expect("16B");
            Value::Uuid(raw)
        }
        ArrayElemType::TAG_ENUM => {
            let sort_order = i64::from_le_bytes(take(cursor, 8).try_into().expect("8B"));
            Value::Enum(EnumVal::new(
                enum_type_id.expect("validated TAG_ENUM header carries EnumTypeId"),
                sort_order,
            ))
        }
        _ => unreachable!("validated elem_tag"),
    }
}

fn validate_array_bytes(bytes: &[u8]) -> Result<()> {
    let bad = |msg: &str| Error::InvalidValue {
        message: format!("corrupt binary ArrayVal: {msg}"),
    };
    if bytes.len() < 4 {
        return Err(bad("header shorter than 4 bytes"));
    }
    let elem_tag = bytes[0];
    if elem_tag != ArrayElemType::TAG_ENUM && ArrayElemType::from_tag(elem_tag).is_none() {
        return Err(bad("unknown element tag"));
    }
    let base = base_header_len(elem_tag);
    if bytes.len() < base {
        return Err(bad("truncated enum array type_id header"));
    }
    if elem_tag == ArrayElemType::TAG_ENUM {
        let raw_id = u32::from_le_bytes(bytes[4..8].try_into().expect("4B"));
        if EnumTypeId::try_new(raw_id).is_none() {
            return Err(bad("enum type id out of range"));
        }
    }
    let ndim = bytes[1] as usize;
    if ndim > MAX_ARRAY_DIMS {
        return Err(bad("ndim exceeds MAX_ARRAY_DIMS"));
    }
    let flags = bytes[2];
    if (flags & !FLAG_HAS_NULLS) != 0 || bytes[3] != 0 {
        return Err(bad("non-zero reserved flags"));
    }
    let header_end = base + 8 * ndim;
    if bytes.len() < header_end {
        return Err(bad("truncated dims/lbounds"));
    }
    let has_nulls = (flags & FLAG_HAS_NULLS) != 0;
    let nitems = if ndim == 0 {
        if has_nulls {
            return Err(bad("empty array cannot set has_nulls"));
        }
        0usize
    } else {
        let mut total = 1usize;
        for i in 0..ndim {
            let off = base + i * 4;
            let d_u32 = u32::from_le_bytes(bytes[off..off + 4].try_into().expect("4B"));
            let lb_off = base + ndim * 4 + i * 4;
            let lb = i32::from_le_bytes(bytes[lb_off..lb_off + 4].try_into().expect("4B"));
            let d_i32 = i32::try_from(d_u32).map_err(|_| bad("dimension exceeds i32"))?;
            if d_i32 == 0 {
                return Err(bad("zero dimension length"));
            }
            if !crate::array::check_dim_bound(d_i32, lb) {
                return Err(bad("dimension lower bound overflow"));
            }
            let d = d_u32 as usize;
            total = total.checked_mul(d).ok_or_else(|| bad("dims overflow"))?;
            // Each element requires at least 1 bit in the bitmap or 1 byte in the payload.
            if total > bytes.len().saturating_mul(8) {
                return Err(bad("dims product exceeds buffer capacity"));
            }
        }
        total
    };

    let bitmap_len = if has_nulls { nitems.div_ceil(8) } else { 0 };
    let mut cursor = header_end
        .checked_add(bitmap_len)
        .ok_or_else(|| bad("bitmap length overflow"))?;
    if cursor > bytes.len() {
        return Err(bad("truncated null bitmap"));
    }
    let bitmap = if has_nulls {
        let bm = &bytes[header_end..cursor];
        let rem_bits = nitems & 7;
        if rem_bits != 0 {
            let mask = !((1u8 << rem_bits) - 1);
            if (bm[bitmap_len - 1] & mask) != 0 {
                return Err(bad("non-zero trailing null bitmap bits"));
            }
        }
        Some(bm)
    } else {
        None
    };

    let mut saw_null = false;
    for i in 0..nitems {
        if let Some(bm) = bitmap
            && (bm[i >> 3] & (1u8 << (i & 7))) == 0
        {
            saw_null = true;
            continue;
        }
        validate_one_elem(bytes, &mut cursor, elem_tag)?;
    }
    if has_nulls && !saw_null {
        return Err(bad("has_nulls flag set with no null elements"));
    }
    if cursor != bytes.len() {
        return Err(bad("trailing bytes after array payload"));
    }
    Ok(())
}

fn validate_one_elem(bytes: &[u8], cursor: &mut usize, elem_tag: u8) -> Result<()> {
    let bad = |msg: &str| Error::InvalidValue {
        message: format!("corrupt binary ArrayVal element: {msg}"),
    };
    let take = |cur: &mut usize, n: usize| -> Result<&[u8]> {
        let end = cur.checked_add(n).ok_or_else(|| bad("offset overflow"))?;
        if end > bytes.len() {
            return Err(bad("truncated element payload"));
        }
        let s = &bytes[*cur..end];
        *cur = end;
        Ok(s)
    };
    match elem_tag {
        ArrayElemType::TAG_BOOL => {
            if take(cursor, 1)?[0] > 1 {
                return Err(bad("invalid bool byte"));
            }
        }
        ArrayElemType::TAG_INT16 => {
            let _ = take(cursor, 2)?;
        }
        ArrayElemType::TAG_INT32 => {
            let _ = take(cursor, 4)?;
        }
        ArrayElemType::TAG_INT64 | ArrayElemType::TAG_ENUM => {
            let _ = take(cursor, 8)?;
        }
        ArrayElemType::TAG_FLOAT32 => {
            let bits = u32::from_le_bytes(take(cursor, 4)?.try_into().expect("4B"));
            if F32::new(f32::from_bits(bits)).get().to_bits() != bits {
                return Err(bad("non-canonical float32"));
            }
        }
        ArrayElemType::TAG_FLOAT64 => {
            let bits = u64::from_le_bytes(take(cursor, 8)?.try_into().expect("8B"));
            if F64::new(f64::from_bits(bits)).get().to_bits() != bits {
                return Err(bad("non-canonical float64"));
            }
        }
        ArrayElemType::TAG_TEXT => {
            let len = u32::from_le_bytes(take(cursor, 4)?.try_into().expect("4B")) as usize;
            let raw = take(cursor, len)?;
            if core::str::from_utf8(raw).is_err() {
                return Err(bad("invalid UTF-8 text element"));
            }
        }
        ArrayElemType::TAG_JSON => {
            let len = u32::from_le_bytes(take(cursor, 4)?.try_into().expect("4B")) as usize;
            let raw = take(cursor, len)?;
            let s = core::str::from_utf8(raw).map_err(|_| bad("invalid UTF-8 json element"))?;
            let j = Json::parse(s).map_err(|_| bad("invalid json element"))?;
            if j.as_str() != s {
                return Err(bad("non-normalized json element"));
            }
        }
        ArrayElemType::TAG_DECIMAL => {
            let scale = take(cursor, 1)?[0];
            let units = i128::from_le_bytes(take(cursor, 16)?.try_into().expect("16B"));
            Decimal::new(units, scale).map_err(|_| bad("invalid decimal element"))?;
        }
        ArrayElemType::TAG_DATE => {
            let days = i32::from_le_bytes(take(cursor, 4)?.try_into().expect("4B"));
            Date::from_days(days).map_err(|_| bad("out-of-range date element"))?;
        }
        ArrayElemType::TAG_TIMESTAMP | ArrayElemType::TAG_TIMESTAMPTZ => {
            let micros = i64::from_le_bytes(take(cursor, 8)?.try_into().expect("8B"));
            TimestampMicros::from_micros(micros)
                .map_err(|_| bad("out-of-range timestamp element"))?;
        }
        ArrayElemType::TAG_INTERVAL => {
            let _ = take(cursor, 16)?;
        }
        ArrayElemType::TAG_TIME => {
            let micros = i64::from_le_bytes(take(cursor, 8)?.try_into().expect("8B"));
            TimeMicros::from_micros(micros).map_err(|_| bad("out-of-range time element"))?;
        }
        ArrayElemType::TAG_BYTES => {
            let len = u32::from_le_bytes(take(cursor, 4)?.try_into().expect("4B")) as usize;
            let _ = take(cursor, len)?;
        }
        ArrayElemType::TAG_UUID => {
            let _ = take(cursor, 16)?;
        }
        _ => return Err(bad("unknown elem tag")),
    }
    Ok(())
}

pub(crate) use crate::types::array_key::{
    IntervalArraySortParts, array_interval_trailer_len, decode_array_key_xor,
    decode_interval_array_sort_xor, encode_array_key, push_array_interval_trailer,
};

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;

    use super::*;
    use crate::array::{parse_pg_array, parse_pg_int2vector, parse_pg_oidvector};

    fn hash_of<T: Hash>(v: &T) -> u64 {
        let mut h = DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    }

    #[test]
    fn value_size_stays_24_bytes() {
        assert_eq!(core::mem::size_of::<ArrayVal>(), 16);
        assert_eq!(core::mem::size_of::<Value>(), 24);
    }

    #[test]
    fn array_val_ordering_matches_pg_inner_nulls_last_and_dims_tiebreak() {
        let cases = [
            "{}",
            "{1}",
            "{1,2}",
            "{1,NULL}",
            "{1,NULL,0}",
            "{2}",
            "{NULL}",
            "[2:2]={1}",
            "{{1,2}}",
        ];
        let mut arrs: Vec<ArrayVal> = cases
            .iter()
            .map(|s| ArrayVal::parse_pg_text(ArrayElemType::Int32, s).unwrap())
            .collect();
        arrs.sort();

        // Key-encoded bytes (ASC) and bitwise-inverted bytes (DESC) must preserve exact Ord.
        let asc_keys: Vec<Vec<u8>> = arrs
            .iter()
            .map(|a| {
                let mut buf = Vec::new();
                encode_array_key(&mut buf, a);
                buf
            })
            .collect();
        for i in 0..arrs.len() {
            for j in 0..arrs.len() {
                assert_eq!(
                    arrs[i].cmp(&arrs[j]),
                    asc_keys[i].cmp(&asc_keys[j]),
                    "ASC key order mismatch for {} vs {}",
                    arrs[i].format_pg_text(),
                    arrs[j].format_pg_text()
                );
                let desc_i: Vec<u8> = asc_keys[i].iter().map(|&b| !b).collect();
                let desc_j: Vec<u8> = asc_keys[j].iter().map(|&b| !b).collect();
                assert_eq!(
                    arrs[j].cmp(&arrs[i]),
                    desc_i.cmp(&desc_j),
                    "DESC key order mismatch for {} vs {}",
                    arrs[i].format_pg_text(),
                    arrs[j].format_pg_text()
                );
            }
            // Round-trip decode for both ASC (flip=0) and DESC (flip=0xFF).
            let (dec_asc, rest_asc) =
                decode_array_key_xor(&asc_keys[i], ArrayElemType::Int32, 0).unwrap();
            assert!(rest_asc.is_empty());
            assert_eq!(dec_asc, arrs[i]);
            let desc: Vec<u8> = asc_keys[i].iter().map(|&b| !b).collect();
            let (dec_desc, rest_desc) =
                decode_array_key_xor(&desc, ArrayElemType::Int32, 0xFF).unwrap();
            assert!(rest_desc.is_empty());
            assert_eq!(dec_desc, arrs[i]);
        }

        // Verify PG inner NULL > non-NULL (`{1,2} < {1,NULL}`).
        let a = ArrayVal::parse_pg_text(ArrayElemType::Int32, "{1,2}").unwrap();
        let b = ArrayVal::parse_pg_text(ArrayElemType::Int32, "{1,NULL}").unwrap();
        assert_eq!(a.cmp(&b), Ordering::Less);
    }

    #[test]
    fn array_val_mixed_scale_decimal_equality_hash_and_key_order() {
        let a = ArrayVal::parse_pg_text(
            ArrayElemType::Decimal {
                precision: 18,
                scale: 4,
            },
            "{1.0,2.50}",
        )
        .unwrap();
        let b = ArrayVal::parse_pg_text(
            ArrayElemType::Decimal {
                precision: 18,
                scale: 4,
            },
            "{1.00,2.5}",
        )
        .unwrap();
        let c = ArrayVal::parse_pg_text(
            ArrayElemType::Decimal {
                precision: 18,
                scale: 4,
            },
            "{1.00,2.51}",
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(a.cmp(&b), Ordering::Equal);
        assert_eq!(hash_of(&a), hash_of(&b));
        assert_eq!(b.cmp(&c), Ordering::Less);

        let mut ka = Vec::new();
        let mut kb = Vec::new();
        let mut kc = Vec::new();
        encode_array_key(&mut ka, &a);
        encode_array_key(&mut kb, &b);
        encode_array_key(&mut kc, &c);
        assert_eq!(ka, kb);
        assert!(kb < kc);
    }

    #[test]
    fn array_json_not_orderable_and_int2vector_isolated() {
        assert!(!DataType::Array(ArrayElemType::Json).is_orderable());
        assert!(!DataType::Array(ArrayElemType::Json).is_ordered_index_type());
        assert!(DataType::Array(ArrayElemType::Int32).is_orderable());
        assert!(DataType::Array(ArrayElemType::Int32).is_ordered_index_type());

        // Plain whitespace strings are rejected by parse_pg_array, accepted only by vector parsers.
        assert!(parse_pg_array("1 2 3").is_err());
        let iv = parse_pg_int2vector("1 2 3").unwrap();
        assert_eq!(iv.lbounds(), vec![0]);
        assert_eq!(iv.dims(), vec![3]);
        assert_eq!(iv.format_pg_text(), "[0:2]={1,2,3}");

        let ov = parse_pg_oidvector("100 200").unwrap();
        assert_eq!(ov.lbounds(), vec![0]);
        assert_eq!(ov.format_pg_text(), "[0:1]={100,200}");
    }

    #[test]
    fn timestamptz_distinct_formatting_and_cross_temporal_set_hash() {
        let ts_raw = TimestampMicros::parse("2026-06-15 00:00:00").unwrap();
        let ts = Value::Timestamp(ts_raw);
        let tz = Value::Timestamptz(ts_raw);
        let dt = Value::Date(Date::parse("2026-06-15").unwrap());

        assert_eq!(ts.pg_text().as_deref(), Some("2026-06-15 00:00:00"));
        assert_eq!(tz.pg_text().as_deref(), Some("2026-06-15 00:00:00+00"));
        assert!(ts.sql_set_eq(&tz));
        assert!(tz.sql_set_eq(&dt));

        let mut h_ts = DefaultHasher::new();
        let mut h_tz = DefaultHasher::new();
        let mut h_dt = DefaultHasher::new();
        ts.sql_set_hash(&mut h_ts);
        tz.sql_set_hash(&mut h_tz);
        dt.sql_set_hash(&mut h_dt);
        assert_eq!(h_ts.finish(), h_tz.finish());
        assert_eq!(h_tz.finish(), h_dt.finish());
    }

    #[test]
    fn enum_array_roundtrip_isolation_and_key_ordering() {
        use crate::ENUM_SORT_STEP;
        let e1 = EnumTypeId::new(11);
        let e2 = EnumTypeId::new(12);
        let elem1 = ArrayElemType::Enum(e1);
        let elem2 = ArrayElemType::Enum(e2);

        // Empty array preserves enum_type_id in extended header.
        let empty = ArrayVal::empty(elem1);
        assert_eq!(empty.elem_type(), elem1);
        assert_eq!(empty.enum_type_id(), Some(e1));
        assert!(empty.matches_elem_type(elem1));
        assert!(!empty.matches_elem_type(elem2));
        assert_eq!(empty.cardinality(), 0);

        // 1D with negative sort_order, positive sort_order, and NULL.
        let v_neg = Value::enum_val(e1, -ENUM_SORT_STEP);
        let v_pos = Value::enum_val(e1, 2 * ENUM_SORT_STEP);
        let a1 = ArrayVal::from_values(
            elem1,
            &[3],
            &[1],
            &[v_neg.clone(), Value::Null, v_pos.clone()],
        )
        .unwrap();
        assert_eq!(a1.elem_type(), elem1);
        assert_eq!(a1.dims(), vec![3]);
        assert_eq!(
            a1.iter().collect::<Vec<_>>(),
            vec![v_neg.clone(), Value::Null, v_pos.clone()]
        );

        // 2D enum array roundtrip.
        let v_mid = Value::enum_val(e1, ENUM_SORT_STEP);
        let a2d = ArrayVal::from_values(
            elem1,
            &[2, 2],
            &[1, 1],
            &[v_neg.clone(), v_mid.clone(), Value::Null, v_pos.clone()],
        )
        .unwrap();
        assert_eq!(a2d.dims(), vec![2, 2]);
        assert_eq!(a2d.iter().nth(3), Some(v_pos.clone()));

        // Cross-enum rejection in construction and comparison.
        let other_val = Value::enum_val(e2, ENUM_SORT_STEP);
        assert!(
            ArrayVal::from_values(elem1, &[1], &[1], core::slice::from_ref(&other_val)).is_err()
        );
        let a_other = ArrayVal::from_values(elem2, &[1], &[1], &[other_val]).unwrap();
        assert!(!a1.same_sql_family(&a_other));
        assert!(a1.cmp_mixed(&a_other).is_err());

        // Key encoding preserves definition-order sort_order (including negative vs positive)
        // and round-trips through decode_array_key_xor for both ASC (0x00) and DESC (0xFF).
        let k_low = ArrayVal::from_values(elem1, &[1], &[1], &[v_neg]).unwrap();
        let k_mid = ArrayVal::from_values(elem1, &[1], &[1], &[v_mid]).unwrap();
        let k_hi = ArrayVal::from_values(elem1, &[1], &[1], &[v_pos]).unwrap();
        let mut b_low = Vec::new();
        let mut b_mid = Vec::new();
        let mut b_hi = Vec::new();
        encode_array_key(&mut b_low, &k_low);
        encode_array_key(&mut b_mid, &k_mid);
        encode_array_key(&mut b_hi, &k_hi);
        assert!(b_low < b_mid);
        assert!(b_mid < b_hi);

        let (dec_asc, rem) = decode_array_key_xor(&b_low, elem1, 0x00).unwrap();
        assert!(rem.is_empty());
        assert_eq!(dec_asc, k_low);

        let b_low_desc: Vec<u8> = b_low.iter().map(|b| !b).collect();
        let (dec_desc, rem_desc) = decode_array_key_xor(&b_low_desc, elem1, 0xFF).unwrap();
        assert!(rem_desc.is_empty());
        assert_eq!(dec_desc, k_low);
    }

    #[test]
    fn parse_pg_text_with_hooks_meters_stage2_and_polls_cancel() {
        // 600 text elements: stage 1 parses into PgArray, stage 2 builds Vec<Value> + ArrayVal.
        let mut raw = String::from("{");
        for i in 0..600 {
            if i > 0 {
                raw.push(',');
            }
            raw.push_str("abcd");
        }
        raw.push('}');

        // Measure stage-1-only bytes first so we can place the budget strictly between stage 1
        // and stage 1 + stage 2.
        let mut stage1_bytes = 0usize;
        let arr = crate::array::parse_pg_array_with_hooks(&raw, &mut || Ok(()), &mut |b| {
            stage1_bytes += b;
            Ok(())
        })
        .unwrap();
        assert_eq!(arr.elems.len(), 600);

        let mut total_bytes = 0usize;
        let mut total_polls = 0usize;
        let parsed = ArrayVal::parse_pg_text_with_hooks(
            ArrayElemType::Text,
            &raw,
            &crate::TimeZone::UTC,
            &|_| None,
            &mut || {
                total_polls += 1;
                Ok(())
            },
            &mut |b| {
                total_bytes += b;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(parsed.cardinality(), 600);
        // Stage 2 must reserve Vec<Value> + element heap payloads + output ArrayVal bytes.
        assert!(
            total_bytes >= stage1_bytes + 600 * core::mem::size_of::<Value>() + parsed.byte_len(),
            "stage 2 under-reserved: total={total_bytes}, stage1={stage1_bytes}, out={}",
            parsed.byte_len()
        );
        // Stage 1 polls on entry + every 256 elems (3 polls); stage 2 polls at idx 0, 256, 512 (+3).
        assert!(
            total_polls >= 6,
            "expected stage-2 cancel polls, got {total_polls}"
        );

        // Tight budget just above stage 1 must fail in stage 2 with MemoryBudgetExceeded.
        let budget = stage1_bytes + 64;
        let mut used = 0usize;
        let err = ArrayVal::parse_pg_text_with_hooks(
            ArrayElemType::Text,
            &raw,
            &crate::TimeZone::UTC,
            &|_| None,
            &mut || Ok(()),
            &mut |b| {
                used = used.saturating_add(b);
                if used > budget {
                    Err(Error::MemoryBudgetExceeded { used, budget })
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");

        // Cancelling on the 5th poll aborts inside stage 2 with QueryCancelled.
        let mut polls = 0usize;
        let cancel_err = ArrayVal::parse_pg_text_with_hooks(
            ArrayElemType::Text,
            &raw,
            &crate::TimeZone::UTC,
            &|_| None,
            &mut || {
                polls += 1;
                if polls >= 5 {
                    Err(Error::cancelled(crate::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(
            matches!(cancel_err, Error::QueryCancelled { .. }),
            "{cancel_err:?}"
        );
    }

    #[test]
    fn enum_type_id_bounds_reject_oid_overflow_across_constructors_and_array_bytes() {
        assert!(EnumTypeId::try_new(0).is_some());
        assert!(EnumTypeId::try_new(EnumTypeId::MAX_RAW).is_some());
        assert_eq!(
            EnumTypeId::new(EnumTypeId::MAX_RAW).checked_pg_oid(),
            Some(i32::MAX - 1)
        );
        assert_eq!(
            EnumTypeId::new(EnumTypeId::MAX_RAW).checked_pg_array_oid(),
            Some(i32::MAX)
        );
        assert_eq!(
            DataType::from_pg_oid(i32::MAX - 1),
            Some(DataType::Enum(EnumTypeId::new(EnumTypeId::MAX_RAW)))
        );
        assert_eq!(
            DataType::from_pg_oid(i32::MAX),
            Some(DataType::Array(ArrayElemType::Enum(EnumTypeId::new(
                EnumTypeId::MAX_RAW
            ))))
        );
        for bad in [EnumTypeId::MAX_RAW + 1, 0x4000_0000, 0xFFFE_7968, u32::MAX] {
            assert_eq!(EnumTypeId::try_new(bad), None);
            let mut raw = [ArrayElemType::TAG_ENUM, 0, 0, 0, 0, 0, 0, 0];
            raw[4..8].copy_from_slice(&bad.to_le_bytes());
            assert!(
                ArrayVal::from_bytes(Arc::from(raw.as_slice())).is_err(),
                "ArrayVal::from_bytes must reject out-of-range EnumTypeId {bad:#x}"
            );
        }
    }

    #[test]
    fn array_val_unifies_dim_bounds_enum_width_tz_cmp_and_whitespace_cancel() {
        use crate::semantics::BinaryTypeCoercer;
        use crate::types::{Date, TimestampMicros};

        // 1. Unified dim bound: lb = i32::MAX, dim = 1 overflows lb + dim (`dim_upper` invariant).
        assert!(
            ArrayVal::from_values(ArrayElemType::Int32, &[1], &[i32::MAX], &[Value::Int32(1)])
                .is_err()
        );
        assert!(crate::array::parse_pg_array("[2147483647:2147483647]={1}").is_err());

        // Craft binary PG wire payload with ndim=1, has_null=0, elem_oid=23, dim=1, lb=i32::MAX, elem=1.
        let mut pg_bin = Vec::new();
        pg_bin.extend_from_slice(&1i32.to_be_bytes());
        pg_bin.extend_from_slice(&0i32.to_be_bytes());
        pg_bin.extend_from_slice(&23i32.to_be_bytes());
        pg_bin.extend_from_slice(&1i32.to_be_bytes());
        pg_bin.extend_from_slice(&i32::MAX.to_be_bytes());
        pg_bin.extend_from_slice(&4i32.to_be_bytes());
        pg_bin.extend_from_slice(&1i32.to_be_bytes());
        assert!(
            crate::array::decode_pg_binary_array_val_with_enums(&pg_bin, None, &|_| None).is_err()
        );

        // Craft raw ArrayVal bytes with dim=1, lb=i32::MAX, elem=1i32.
        let mut raw_bytes = vec![ArrayElemType::TAG_INT32, 1, 0, 0];
        raw_bytes.extend_from_slice(&1u32.to_le_bytes());
        raw_bytes.extend_from_slice(&i32::MAX.to_le_bytes());
        raw_bytes.extend_from_slice(&1i32.to_le_bytes());
        assert!(ArrayVal::from_bytes(Arc::from(raw_bytes)).is_err());

        // 2. encoded_elem_bytes(Value::Enum) matches 8-byte i64 sort_order wire width.
        assert_eq!(
            encoded_elem_bytes(&Value::enum_val(EnumTypeId::new(1), 1000)),
            8
        );

        // 3. Array(Timestamptz) vs Array(Date | Timestamp) rejected with 42883; Date vs Timestamp stays valid.
        let d_arr = ArrayVal::from_1d(
            ArrayElemType::Date,
            &[Value::Date(Date::from_ymd(2025, 1, 1).unwrap())],
        )
        .unwrap();
        let ts_arr = ArrayVal::from_1d(
            ArrayElemType::Timestamp,
            &[Value::Timestamp(
                Date::from_ymd(2025, 1, 1).unwrap().to_timestamp_micros(),
            )],
        )
        .unwrap();
        let tz_arr = ArrayVal::from_1d(
            ArrayElemType::Timestamptz,
            &[Value::Timestamptz(
                TimestampMicros::from_micros(
                    Date::from_ymd(2025, 1, 1)
                        .unwrap()
                        .to_timestamp_micros()
                        .micros(),
                )
                .unwrap(),
            )],
        )
        .unwrap();
        assert_eq!(
            d_arr
                .cmp_mixed_in_tz(&ts_arr, &crate::TimeZone::UTC)
                .unwrap(),
            Ordering::Equal
        );
        let err = d_arr
            .cmp_mixed_in_tz(&tz_arr, &crate::TimeZone::UTC)
            .unwrap_err();
        assert_eq!(err.sqlstate(), "42883");
        assert!(
            !err.to_string().contains("Array("),
            "error should format SQL type names, got: {err}"
        );
        assert_eq!(
            BinaryTypeCoercer::comparison_type(
                DataType::Array(ArrayElemType::Date),
                DataType::Array(ArrayElemType::Timestamptz)
            ),
            None
        );
        assert_eq!(
            BinaryTypeCoercer::comparison_type(
                DataType::Array(ArrayElemType::Timestamp),
                DataType::Array(ArrayElemType::Timestamptz)
            ),
            None
        );
        assert_eq!(
            BinaryTypeCoercer::comparison_type(
                DataType::Array(ArrayElemType::Date),
                DataType::Array(ArrayElemType::Timestamp)
            ),
            Some(DataType::Array(ArrayElemType::Timestamp))
        );

        // 4. Cooperative cancel polling during large leading whitespace in parse_pg_array_with_hooks.
        let mut padded = " ".repeat(crate::array::CANCEL_SCAN_STRIDE * 3);
        padded.push_str("{1,2}");
        let mut polls = 0usize;
        let err = crate::array::parse_pg_array_with_hooks(
            &padded,
            &mut || {
                polls += 1;
                if polls >= 2 {
                    Err(Error::cancelled(crate::CancelKind::UserRequest))
                } else {
                    Ok(())
                }
            },
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, Error::QueryCancelled { .. }), "{err:?}");
        assert_eq!(polls, 2);
    }
}
