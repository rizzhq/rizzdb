//! Column batches (ADR-0009), result batches (docs/internals/query-execution.md) and single-column filters.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::hash::FxMap;
use alloc::sync::Arc;
use core::ops::Bound;

use crate::error::{Error, Result};
use crate::ids::{ColumnId, RowId};
use crate::schema::DataType;
use crate::types::{Physical, PhysicalType};
use crate::value::{F32, F64, Json, Value};

/// Zero-allocation type mismatch returned by [`Column::try_push`] when decoding untrusted
/// on-disk row blocks (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnTypeMismatch {
    /// Expected logical column [`DataType`].
    pub expected: DataType,
    /// Actual non-null [`Value`] variant name.
    pub actual: &'static str,
}

impl core::fmt::Display for ColumnTypeMismatch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "row slot value {} does not match column type {:?}",
            self.actual, self.expected
        )
    }
}

impl core::error::Error for ColumnTypeMismatch {}

/// Typed column values. NULL slots hold a type default; [`Column::validity`] says which.
#[derive(Clone, Debug)]
pub enum ColumnVec {
    /// `Int16` values.
    Int16(Vec<i16>),
    /// `Int32` values.
    Int32(Vec<i32>),
    /// `Int64` values.
    Int64(Vec<i64>),
    /// `Int128` values (wide `Decimal` units; docs/internals/sql-and-types.md).
    Int128(Vec<i128>),
    /// 16-byte calendar + time `Interval` values (`docs/internals/sql-and-types.md`).
    Interval(Vec<crate::types::Interval>),
    /// `Float32` values.
    Float32(Vec<F32>),
    /// `Float64` values.
    Float64(Vec<F64>),
    /// `Bool` values.
    Bool(Vec<bool>),
    /// `Text` values.
    Text(Vec<Arc<str>>),
    /// `Json` values.
    Json(Vec<Json>),
    /// `Text` values as dictionary codes (ADR-0009).
    Dict(Dict),
    /// `Bytes` values.
    Bytes(Vec<Arc<[u8]>>),
    /// Compact binary PostgreSQL array values (`docs/internals/sql-and-types.md`).
    Array(Vec<crate::array_val::ArrayVal>),
}

impl ColumnVec {
    /// Appends `value`'s physical payload (a type default for NULL) and returns whether it is
    /// valid (not NULL): [`Column::push`] on the parts that [`Column::raw_parts_mut`] hands
    /// out, whose caller pushes the returned flag to the validity.
    ///
    /// # Panics
    ///
    /// Panics if the value has a different physical type.
    #[inline]
    pub fn push_value(&mut self, value: &Value) -> bool {
        let p = value.physical();
        match (&mut *self, p) {
            (ColumnVec::Int16(v), Physical::I16(x)) => v.push(x),
            (ColumnVec::Int16(v), Physical::Null) => v.push(0),
            (ColumnVec::Int32(v), Physical::I32(x)) => v.push(x),
            (ColumnVec::Int32(v), Physical::Null) => v.push(0),
            (ColumnVec::Int64(v), Physical::I64(x)) => v.push(x),
            (ColumnVec::Int64(v), Physical::Null) => v.push(0),
            (ColumnVec::Int128(v), Physical::I128(x)) => v.push(x),
            (ColumnVec::Int128(v), Physical::I64(x)) => v.push(i128::from(x)),
            (ColumnVec::Int128(v), Physical::Null) => v.push(0),
            (ColumnVec::Interval(v), Physical::Interval(x)) => v.push(x),
            (ColumnVec::Interval(v), Physical::Null) => v.push(crate::types::Interval::ZERO),
            (ColumnVec::Float32(v), Physical::F32(x)) => v.push(x),
            (ColumnVec::Float32(v), Physical::Null) => v.push(F32::new(0.0)),
            (ColumnVec::Float64(v), Physical::F64(x)) => v.push(x),
            (ColumnVec::Float64(v), Physical::Null) => v.push(F64::new(0.0)),
            (ColumnVec::Bool(v), Physical::Bool(x)) => v.push(x),
            (ColumnVec::Bool(v), Physical::Null) => v.push(false),
            // Text, JSON, Bytes, and Array share the value's `Arc` instead of copying `p`'s borrow.
            (ColumnVec::Text(v), Physical::Text(_)) => {
                let Value::Text(x) = value else {
                    unreachable!("physical text is a text value")
                };
                v.push(x.clone());
            }
            (ColumnVec::Text(v), Physical::Null) => v.push(Arc::from("")),
            (ColumnVec::Dict(d), Physical::Text(_)) => {
                let Value::Text(x) = value else {
                    unreachable!("physical text is a text value")
                };
                let code = d.code_of(x);
                d.codes.push(code);
            }
            (ColumnVec::Dict(d), Physical::Null) => d.codes.push(0),
            (ColumnVec::Json(v), Physical::Json(x)) => v.push(x.clone()),
            (ColumnVec::Json(v), Physical::Null) => {
                v.push(Json::parse("null").expect("valid JSON"));
            }
            (ColumnVec::Bytes(v), Physical::Bytes(_)) => {
                let Value::Bytes(x) = value else {
                    unreachable!("physical bytes is a bytes value")
                };
                v.push(x.clone());
            }
            (ColumnVec::Bytes(v), Physical::Null) => v.push(Arc::from(&[][..])),
            (ColumnVec::Array(v), Physical::Array(x)) => v.push(x.clone()),
            (ColumnVec::Array(v), Physical::Null) => {
                v.push(crate::array_val::ArrayVal::empty(
                    crate::types::ArrayElemType::Bool,
                ));
            }
            (data, _) => panic!("{value:?} does not fit column {data:?}"),
        }
        p != Physical::Null
    }
}

#[inline]
fn dict_hash(s: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 33;
    h as usize
}

/// Dictionary-encoded text: codes below `dict.len()` index `dict`, the others index `extra`.
///
/// Invariant: equal codes if and only if equal strings (`extra` holds no string of `dict` and
/// no duplicates). Codes into `dict` keep string order when `dict` is sorted.
#[derive(Clone, Debug)]
pub struct Dict {
    /// Shared dictionary (a segment's, sorted and distinct).
    pub dict: Arc<[Arc<str>]>,
    /// Strings not in `dict`, distinct, in first-use order (private, so it stays in step
    /// with `extra_codes`).
    extra: Vec<Arc<str>>,
    /// One code per slot; a NULL slot's code is unspecified (check validity first).
    pub codes: Vec<u32>,
    /// Code of each `extra` string.
    extra_codes: FxMap<Arc<str>, u32>,
    /// Optional shared open-addressing lookup table (`slot -> code in 0..dict.len()`, `u32::MAX`
    /// empty) for O(1) `code_of_str` on medium/large shared dictionaries.
    dict_lookup: Option<Arc<[u32]>>,
}

impl Dict {
    /// An empty column over a shared dictionary (sorted and distinct).
    pub fn new(dict: Arc<[Arc<str>]>) -> Self {
        debug_assert!(dict.windows(2).all(|w| w[0] < w[1]), "sorted, distinct");
        Self {
            dict,
            extra: Vec::new(),
            codes: Vec::new(),
            extra_codes: FxMap::new(),
            dict_lookup: None,
        }
    }

    /// Builds a shared open-addressing lookup table for `dict` (pass to [`Dict::with_lookup`]).
    pub fn build_lookup(dict: &[Arc<str>]) -> Arc<[u32]> {
        let cap = (dict.len().saturating_mul(2)).next_power_of_two().max(16);
        let mask = cap - 1;
        let mut table: Arc<[u32]> = core::iter::repeat_n(u32::MAX, cap).collect();
        let slice = Arc::get_mut(&mut table).expect("fresh Arc<[u32]> is unique");
        for (i, s) in dict.iter().enumerate() {
            let mut slot = dict_hash(s) & mask;
            while slice[slot] != u32::MAX {
                slot = (slot + 1) & mask;
            }
            slice[slot] = u32::try_from(i).expect("dictionary codes fit in u32");
        }
        table
    }

    /// An empty column over `dict` with a prebuilt lookup table ([`Dict::build_lookup`]) and
    /// preallocated code capacity.
    pub fn with_lookup(dict: Arc<[Arc<str>]>, lookup: Option<Arc<[u32]>>, capacity: usize) -> Self {
        debug_assert!(dict.windows(2).all(|w| w[0] < w[1]), "sorted, distinct");
        Self {
            dict,
            extra: Vec::new(),
            codes: Vec::with_capacity(capacity),
            extra_codes: FxMap::new(),
            dict_lookup: lookup,
        }
    }

    /// Strings added beyond `dict`; their codes start at `dict.len()`.
    pub fn extra(&self) -> &[Arc<str>] {
        &self.extra
    }

    /// Number of distinct codes (`dict` and `extra`).
    pub fn code_count(&self) -> usize {
        self.dict.len() + self.extra.len()
    }

    /// The string of a code.
    pub fn string(&self, code: u32) -> &Arc<str> {
        let code = code as usize;
        match code.checked_sub(self.dict.len()) {
            None => &self.dict[code],
            Some(e) => &self.extra[e],
        }
    }

    /// The code of a string, adding it to `extra` if it is new. `dict` must be sorted.
    ///
    /// # Panics
    ///
    /// Panics if the code space (`u32`) is exhausted.
    pub fn code_of(&mut self, s: &Arc<str>) -> u32 {
        if let Ok(c) = self.dict.binary_search(s) {
            return u32::try_from(c).expect("dictionary codes fit in u32");
        }
        if let Some(c) = self.extra_codes.get(s) {
            return *c;
        }
        let code =
            u32::try_from(self.dict.len() + self.extra.len()).expect("dictionary codes fit in u32");
        self.extra.push(s.clone());
        self.extra_codes.insert(s.clone(), code);
        code
    }

    /// Like [`Dict::code_of`], borrowing `s` so repeated strings hit `dict` or `extra_codes`
    /// without allocating an `Arc<str>`.
    ///
    /// # Panics
    ///
    /// Panics if the code space (`u32`) is exhausted.
    #[inline]
    pub fn code_of_str(&mut self, s: &str) -> u32 {
        if !self.dict.is_empty() {
            if let Some(table) = &self.dict_lookup {
                let mask = table.len() - 1;
                let mut slot = dict_hash(s) & mask;
                loop {
                    let c = table[slot];
                    if c == u32::MAX {
                        break;
                    }
                    if self.dict[c as usize].as_ref() == s {
                        return c;
                    }
                    slot = (slot + 1) & mask;
                }
            } else if let Ok(c) = self.dict.binary_search_by(|e| e.as_ref().cmp(s)) {
                return u32::try_from(c).expect("dictionary codes fit in u32");
            }
        }
        if let Some(&c) = self.extra_codes.get(s) {
            return c;
        }
        let code =
            u32::try_from(self.dict.len() + self.extra.len()).expect("dictionary codes fit in u32");
        let arc: Arc<str> = Arc::from(s);
        self.extra.push(Arc::clone(&arc));
        self.extra_codes.insert(arc, code);
        code
    }
}

/// One column of a batch. Equality is logical: same type, length, validity and values in
/// valid slots (a [`ColumnVec::Dict`] column equals a [`ColumnVec::Text`] column with the same
/// strings).
///
/// `data` is physical (docs/internals/sql-and-types.md): [`ColumnVec::Int64`] holds the integers of every
/// [`PhysicalType::I64`] type (`Int64`, decimal units, day numbers, microseconds); the logical
/// type is [`Column::data_type`].
///
/// Invariant: `data` and `validity` have one length, and `data`'s variant stores
/// [`Column::data_type`]. The fields are private, so every constructor checks it
/// ([`Column::typed`], [`Column::new`]); the only in-place access outside this module is
/// [`Column::raw_parts_mut`], confined by `cargo xtask check-disallowed` to the column
/// decoders, which call [`Column::debug_assert_parts`] before returning: debug builds check
/// each decoded column, release builds trust the decoders.
#[derive(Clone, Debug)]
pub struct Column {
    /// Values (physical).
    data: ColumnVec,
    /// `validity[i]` is false for NULL.
    validity: Vec<bool>,
    /// The logical type; its physical type is `data`'s.
    data_type: DataType,
}

/// The name of `data`'s variant (panic messages that must not format whole columns).
fn variant_name(data: &ColumnVec) -> &'static str {
    match data {
        ColumnVec::Int16(_) => "Int16",
        ColumnVec::Int32(_) => "Int32",
        ColumnVec::Int64(_) => "Int64",
        ColumnVec::Int128(_) => "Int128",
        ColumnVec::Interval(_) => "Interval",
        ColumnVec::Float32(_) => "Float32",
        ColumnVec::Float64(_) => "Float64",
        ColumnVec::Bool(_) => "Bool",
        ColumnVec::Text(_) => "Text",
        ColumnVec::Dict(_) => "Dict",
        ColumnVec::Json(_) => "Json",
        ColumnVec::Bytes(_) => "Bytes",
        ColumnVec::Array(_) => "Array",
    }
}

/// Whether `data` holds values of the physical type `p`.
fn holds(data: &ColumnVec, p: PhysicalType) -> bool {
    matches!(
        (data, p),
        (ColumnVec::Int16(_), PhysicalType::I16)
            | (ColumnVec::Int32(_), PhysicalType::I32)
            | (ColumnVec::Int64(_), PhysicalType::I64)
            | (ColumnVec::Int128(_), PhysicalType::I128)
            | (ColumnVec::Interval(_), PhysicalType::Interval)
            | (ColumnVec::Float32(_), PhysicalType::F32)
            | (ColumnVec::Float64(_), PhysicalType::F64)
            | (ColumnVec::Bool(_), PhysicalType::Bool)
            | (ColumnVec::Text(_) | ColumnVec::Dict(_), PhysicalType::Text)
            | (ColumnVec::Json(_), PhysicalType::Json)
            | (ColumnVec::Bytes(_), PhysicalType::Bytes)
            | (ColumnVec::Array(_), PhysicalType::Array)
    )
}

/// The number of values in `data` (a `Dict`'s codes).
fn data_len(data: &ColumnVec) -> usize {
    match data {
        ColumnVec::Int16(v) => v.len(),
        ColumnVec::Int32(v) => v.len(),
        ColumnVec::Int64(v) => v.len(),
        ColumnVec::Int128(v) => v.len(),
        ColumnVec::Interval(v) => v.len(),
        ColumnVec::Float32(v) => v.len(),
        ColumnVec::Float64(v) => v.len(),
        ColumnVec::Bool(v) => v.len(),
        ColumnVec::Text(v) => v.len(),
        ColumnVec::Json(v) => v.len(),
        ColumnVec::Dict(d) => d.codes.len(),
        ColumnVec::Bytes(v) => v.len(),
        ColumnVec::Array(v) => v.len(),
    }
}

/// Why `data` and `validity` are not a column of `t`, if they are not (the invariant of
/// [`Column`]).
fn mismatch(t: DataType, data: &ColumnVec, validity: &[bool]) -> Option<String> {
    if !holds(data, t.physical()) {
        return Some(format!("{t:?} is not stored as {}", variant_name(data)));
    }
    let n = data_len(data);
    (n != validity.len()).then(|| {
        format!(
            "{} values of {} but {} validity flags",
            n,
            variant_name(data),
            validity.len()
        )
    })
}

impl Column {
    /// A column of the P0 type of `data` ([`ColumnVec::Int64`] is `Int64`, [`ColumnVec::Dict`]
    /// is `Text`). Only for tests and for columns that are P0 by construction (counts, row
    /// ids, P0 aggregate results): it cannot know that integers are decimals, dates or
    /// timestamps. Code building a column of a schema type uses [`Column::typed`].
    ///
    /// # Panics
    ///
    /// Unless `data` and `validity` have one length, or for [`ColumnVec::Int128`] /
    /// [`ColumnVec::Array`] which have no single P0 type (an engine bug; checked in every build).
    pub fn new(data: ColumnVec, validity: Vec<bool>) -> Self {
        let data_type = match &data {
            ColumnVec::Int16(_) => DataType::Int16,
            ColumnVec::Int32(_) => DataType::Int32,
            ColumnVec::Int64(_) => DataType::Int64,
            ColumnVec::Int128(_) => {
                panic!("Int128 columns have no P0 type; use Column::typed")
            }
            ColumnVec::Interval(_) => DataType::Interval,
            ColumnVec::Float32(_) => DataType::Float32,
            ColumnVec::Float64(_) => DataType::Float64,
            ColumnVec::Bool(_) => DataType::Bool,
            ColumnVec::Text(_) | ColumnVec::Dict(_) => DataType::Text,
            ColumnVec::Json(_) => DataType::Json,
            ColumnVec::Bytes(_) => DataType::Bytes,
            ColumnVec::Array(_) => {
                panic!("Array columns have no single P0 type; use Column::typed")
            }
        };
        Self::typed(data_type, data, validity)
    }

    /// A column of type `t` over physical `data`.
    ///
    /// # Panics
    ///
    /// Unless `data` holds `t`'s physical type and has `validity`'s length (an engine bug;
    /// checked in every build).
    pub fn typed(t: DataType, data: ColumnVec, validity: Vec<bool>) -> Self {
        if let Some(why) = mismatch(t, &data, &validity) {
            panic!("invalid column: {why}");
        }
        Self {
            data,
            validity,
            data_type: t,
        }
    }

    /// The values (physical; a NULL slot holds a type default).
    #[inline]
    pub fn data(&self) -> &ColumnVec {
        &self.data
    }

    /// `validity()[i]` is false for NULL.
    #[inline]
    pub fn validity(&self) -> &[bool] {
        &self.validity
    }

    /// The values and the validity flags, by value (one length).
    #[inline]
    pub fn into_parts(self) -> (ColumnVec, Vec<bool>) {
        (self.data, self.validity)
    }

    /// The values and the validity flags for an in-place append by a column decoder: two plain
    /// references, no check. **Contract:** the caller leaves both parts one length and `data`
    /// of the column's physical type, and calls [`Column::debug_assert_parts`] (or
    /// [`Column::assert_parts`]) before it returns. In release builds the decoders are trusted;
    /// this accessor is confined to them by the lint (named only in `rizzdb-core/src/batch.rs`
    /// and `rizzdb-lsm/src/encoding.rs`, test code exempt, enforced by
    /// `cargo xtask check-disallowed`).
    #[doc(hidden)]
    #[inline]
    pub fn raw_parts_mut(&mut self) -> (&mut ColumnVec, &mut Vec<bool>) {
        (&mut self.data, &mut self.validity)
    }

    /// Checks the column's invariant: `data` holds the type's physical type and has
    /// `validity`'s length (O(1)).
    ///
    /// # Panics
    ///
    /// If it does not (an engine bug; checked in every build).
    #[inline]
    pub fn assert_parts(&self) {
        if let Some(why) = mismatch(self.data_type, &self.data, &self.validity) {
            panic!("invalid column after an append: {why}");
        }
    }

    /// [`Column::assert_parts`] in debug builds; nothing in release builds, keeping column
    /// decoding zero-overhead in release.
    #[inline]
    pub fn debug_assert_parts(&self) {
        #[cfg(debug_assertions)]
        self.assert_parts();
    }

    /// An empty column of a type.
    pub fn empty(data_type: DataType) -> Self {
        Self::with_capacity(data_type, 0)
    }

    /// An empty column of a type with room for `n` values.
    pub fn with_capacity(data_type: DataType, n: usize) -> Self {
        let data = match data_type.physical() {
            PhysicalType::I16 => ColumnVec::Int16(Vec::with_capacity(n)),
            PhysicalType::I32 => ColumnVec::Int32(Vec::with_capacity(n)),
            PhysicalType::I64 => ColumnVec::Int64(Vec::with_capacity(n)),
            PhysicalType::I128 => ColumnVec::Int128(Vec::with_capacity(n)),
            PhysicalType::Interval => ColumnVec::Interval(Vec::with_capacity(n)),
            PhysicalType::F32 => ColumnVec::Float32(Vec::with_capacity(n)),
            PhysicalType::F64 => ColumnVec::Float64(Vec::with_capacity(n)),
            PhysicalType::Bool => ColumnVec::Bool(Vec::with_capacity(n)),
            PhysicalType::Text => ColumnVec::Text(Vec::with_capacity(n)),
            PhysicalType::Json => ColumnVec::Json(Vec::with_capacity(n)),
            PhysicalType::Bytes => ColumnVec::Bytes(Vec::with_capacity(n)),
            PhysicalType::Array => ColumnVec::Array(Vec::with_capacity(n)),
        };
        Self {
            data,
            validity: Vec::with_capacity(n),
            data_type,
        }
    }

    /// Number of values.
    pub fn len(&self) -> usize {
        self.validity.len()
    }

    /// Whether the column is empty.
    pub fn is_empty(&self) -> bool {
        self.validity.is_empty()
    }

    /// Appends a value of the column's type, or NULL.
    ///
    /// # Panics
    ///
    /// Panics if the value has a different physical type; debug builds also panic for a
    /// value the column's type does not admit (another scale or kind of the same physical
    /// type).
    #[inline]
    pub fn push(&mut self, value: &Value) {
        // Also in release builds with the type and value agreement oracle (feature `type-oracle`).
        #[cfg(any(debug_assertions, feature = "type-oracle"))]
        assert!(
            *value == Value::Null || self.data_type.admits(value),
            "{value:?} is not a {:?}",
            self.data_type
        );
        let valid = self.data.push_value(value);
        self.validity.push(valid);
    }

    /// Fallible variant of [`Self::push`] for decoding untrusted on-disk row blocks: validates
    /// that `value` is `NULL` or admitted by this column's logical [`DataType`] (catching both
    /// cross-physical-type and same-width logical mismatches without panicking; `docs/internals/crates-and-errors.md`).
    #[inline]
    pub fn try_push(&mut self, value: &Value) -> core::result::Result<(), ColumnTypeMismatch> {
        if *value != Value::Null && !self.data_type.admits(value) {
            return Err(ColumnTypeMismatch {
                expected: self.data_type,
                actual: value.kind_name(),
            });
        }
        let valid = self.data.push_value(value);
        self.validity.push(valid);
        Ok(())
    }

    /// Appends SQL `NULL` directly without building a `Value`.
    #[inline]
    pub fn push_null(&mut self) {
        match &mut self.data {
            ColumnVec::Int16(v) => v.push(0),
            ColumnVec::Int32(v) => v.push(0),
            ColumnVec::Int64(v) => v.push(0),
            ColumnVec::Int128(v) => v.push(0),
            ColumnVec::Interval(v) => v.push(crate::types::Interval::ZERO),
            ColumnVec::Float32(v) => v.push(F32::new(0.0)),
            ColumnVec::Float64(v) => v.push(F64::new(0.0)),
            ColumnVec::Bool(v) => v.push(false),
            ColumnVec::Text(v) => v.push(Arc::from("")),
            ColumnVec::Dict(d) => d.codes.push(0),
            ColumnVec::Json(v) => v.push(Json::parse("null").expect("valid JSON")),
            ColumnVec::Bytes(v) => v.push(Arc::from(&[][..])),
            ColumnVec::Array(v) => v.push(crate::array_val::ArrayVal::empty(
                crate::types::ArrayElemType::Bool,
            )),
        }
        self.validity.push(false);
    }

    /// Appends a non-NULL `Bool` directly.
    #[inline]
    pub fn push_bool(&mut self, b: bool) {
        let ColumnVec::Bool(v) = &mut self.data else {
            panic!("Bool does not fit column {}", variant_name(&self.data));
        };
        v.push(b);
        self.validity.push(true);
    }

    /// Appends a non-NULL `Int16` directly.
    #[inline]
    pub fn push_i16(&mut self, x: i16) {
        let ColumnVec::Int16(v) = &mut self.data else {
            panic!("I16 does not fit column {}", variant_name(&self.data));
        };
        v.push(x);
        self.validity.push(true);
    }

    /// Appends a non-NULL `Int32` directly.
    #[inline]
    pub fn push_i32(&mut self, x: i32) {
        let ColumnVec::Int32(v) = &mut self.data else {
            panic!("I32 does not fit column {}", variant_name(&self.data));
        };
        v.push(x);
        self.validity.push(true);
    }

    /// Appends a non-NULL `I64` physical value (`Int64`, narrow `Decimal`, `Date`, `Timestamp`)
    /// directly.
    #[inline]
    pub fn push_i64(&mut self, x: i64) {
        let ColumnVec::Int64(v) = &mut self.data else {
            panic!("I64 does not fit column {}", variant_name(&self.data));
        };
        v.push(x);
        self.validity.push(true);
    }

    /// Appends a non-NULL `I128` physical value (wide `Decimal` units) directly.
    #[inline]
    pub fn push_i128(&mut self, x: i128) {
        let ColumnVec::Int128(v) = &mut self.data else {
            panic!("I128 does not fit column {}", variant_name(&self.data));
        };
        v.push(x);
        self.validity.push(true);
    }

    /// Appends a non-NULL `Float32` directly.
    #[inline]
    pub fn push_f32(&mut self, f: F32) {
        let ColumnVec::Float32(v) = &mut self.data else {
            panic!("Float32 does not fit column {}", variant_name(&self.data));
        };
        v.push(f);
        self.validity.push(true);
    }

    /// Appends a non-NULL `Float64` directly.
    #[inline]
    pub fn push_f64(&mut self, f: F64) {
        let ColumnVec::Float64(v) = &mut self.data else {
            panic!("Float64 does not fit column {}", variant_name(&self.data));
        };
        v.push(f);
        self.validity.push(true);
    }

    /// Appends a non-NULL borrowed text string directly; for `ColumnVec::Dict`, avoids
    /// allocating an `Arc<str>` when the string is already in the dictionary.
    #[inline]
    pub fn push_str(&mut self, s: &str) {
        match &mut self.data {
            ColumnVec::Text(v) => v.push(Arc::from(s)),
            ColumnVec::Dict(d) => {
                let code = d.code_of_str(s);
                d.codes.push(code);
            }
            other => panic!("Text does not fit column {}", variant_name(other)),
        }
        self.validity.push(true);
    }

    /// Appends a non-NULL owned `Arc<str>` directly into a `Text` or `Dict` column without
    /// reallocating the string bytes.
    #[inline]
    pub fn push_arc_str(&mut self, s: Arc<str>) {
        match &mut self.data {
            ColumnVec::Text(v) => v.push(s),
            ColumnVec::Dict(d) => {
                let code = d.code_of(&s);
                d.codes.push(code);
            }
            other => panic!("Text does not fit column {}", variant_name(other)),
        }
        self.validity.push(true);
    }

    /// If this column is `ColumnVec::Dict` with more than `max_codes` distinct entries,
    /// materializes it in place into `ColumnVec::Text` and returns `true`.
    pub fn materialize_dict_if_over(&mut self, max_codes: usize) -> bool {
        self.materialize_dict_if_over_limits(max_codes, usize::MAX)
    }

    /// Like [`Column::materialize_dict_if_over`], also materializing a dictionary whose
    /// strings hold more than `max_bytes`.
    pub fn materialize_dict_if_over_limits(&mut self, max_codes: usize, max_bytes: usize) -> bool {
        let ColumnVec::Dict(d) = &self.data else {
            return false;
        };
        if d.code_count() <= max_codes
            && (max_bytes == usize::MAX
                || d.dict
                    .iter()
                    .chain(d.extra().iter())
                    .map(|s| s.len())
                    .sum::<usize>()
                    <= max_bytes)
        {
            return false;
        }
        let mut out = Vec::with_capacity(d.codes.len());
        for (&code, &valid) in d.codes.iter().zip(&self.validity) {
            if valid {
                out.push(d.string(code).clone());
            } else {
                out.push(Arc::from(""));
            }
        }
        self.data = ColumnVec::Text(out);
        true
    }

    /// Drops the slots from `n` on (a row appended and then rejected). A column of
    /// dictionary codes keeps the strings it added.
    pub fn truncate(&mut self, n: usize) {
        match &mut self.data {
            ColumnVec::Int16(v) => v.truncate(n),
            ColumnVec::Int32(v) => v.truncate(n),
            ColumnVec::Int64(v) => v.truncate(n),
            ColumnVec::Int128(v) => v.truncate(n),
            ColumnVec::Interval(v) => v.truncate(n),
            ColumnVec::Float32(v) => v.truncate(n),
            ColumnVec::Float64(v) => v.truncate(n),
            ColumnVec::Bool(v) => v.truncate(n),
            ColumnVec::Text(v) => v.truncate(n),
            ColumnVec::Json(v) => v.truncate(n),
            ColumnVec::Dict(d) => d.codes.truncate(n),
            ColumnVec::Bytes(v) => v.truncate(n),
            ColumnVec::Array(v) => v.truncate(n),
        }
        self.validity.truncate(n);
    }

    /// The value at `i`, built from its physical value by [`Value::from_physical`] (text,
    /// JSON, and bytes share the column's `Arc`).
    #[inline]
    pub fn get(&self, i: usize) -> Value {
        if !self.validity[i] {
            return Value::Null;
        }
        let t = self.data_type;
        match &self.data {
            ColumnVec::Int16(v) => Value::from_physical(t, Physical::I16(v[i])),
            ColumnVec::Int32(v) => Value::from_physical(t, Physical::I32(v[i])),
            ColumnVec::Int64(v) => Value::from_physical(t, Physical::I64(v[i])),
            ColumnVec::Int128(v) => Value::from_physical(t, Physical::I128(v[i])),
            ColumnVec::Interval(v) => Value::from_physical(t, Physical::Interval(v[i])),
            ColumnVec::Float32(v) => Value::from_physical(t, Physical::F32(v[i])),
            ColumnVec::Float64(v) => Value::from_physical(t, Physical::F64(v[i])),
            ColumnVec::Bool(v) => Value::from_physical(t, Physical::Bool(v[i])),
            ColumnVec::Text(v) => Value::Text(v[i].clone()),
            ColumnVec::Json(v) => Value::Json(v[i].clone()),
            ColumnVec::Dict(d) => Value::Text(d.string(d.codes[i]).clone()),
            ColumnVec::Bytes(v) => Value::Bytes(v[i].clone()),
            ColumnVec::Array(v) => Value::Array(v[i].clone()),
        }
    }

    /// Appends slot `i` of `src` (same type), copying typed data without building a `Value`
    /// where the variants match (for `Dict`, when both share the same `dict`).
    ///
    /// # Panics
    ///
    /// Panics if the types differ.
    #[inline]
    pub fn push_from(&mut self, src: &Column, i: usize) {
        debug_assert_eq!(self.data_type, src.data_type, "same type");
        let ok = src.validity[i];
        match (&mut self.data, &src.data) {
            (ColumnVec::Int16(v), ColumnVec::Int16(s)) => v.push(s[i]),
            (ColumnVec::Int32(v), ColumnVec::Int32(s)) => v.push(s[i]),
            (ColumnVec::Int64(v), ColumnVec::Int64(s)) => v.push(s[i]),
            (ColumnVec::Int128(v), ColumnVec::Int128(s)) => v.push(s[i]),
            (ColumnVec::Interval(v), ColumnVec::Interval(s)) => v.push(s[i]),
            (ColumnVec::Float32(v), ColumnVec::Float32(s)) => v.push(s[i]),
            (ColumnVec::Float64(v), ColumnVec::Float64(s)) => v.push(s[i]),
            (ColumnVec::Bool(v), ColumnVec::Bool(s)) => v.push(s[i]),
            (ColumnVec::Text(v), ColumnVec::Text(s)) => v.push(s[i].clone()),
            (ColumnVec::Bytes(v), ColumnVec::Bytes(s)) => v.push(s[i].clone()),
            (ColumnVec::Array(v), ColumnVec::Array(s)) => v.push(s[i].clone()),
            (ColumnVec::Dict(d), ColumnVec::Dict(s))
                if Arc::ptr_eq(&d.dict, &s.dict) && s.codes[i] < d.dict.len() as u32 =>
            {
                d.codes.push(s.codes[i]);
            }
            _ => {
                self.push(&src.get(i));
                return;
            }
        }
        self.validity.push(ok);
    }
}

impl Column {
    /// Overwrites slot `i` with slot `j` of `src` (same logical type), data and validity, by a
    /// typed copy: no `Value` is built (the scan fills the output positions it reserved for merge
    /// winners). A `Dict` source writes its string into a `Text` target. A NULL source slot
    /// writes NULL without reading its payload (a `Dict` NULL slot's code is unspecified,
    /// possibly out of range).
    ///
    /// The logical types are compared in debug builds only; release builds check the
    /// physical variants.
    ///
    /// # Panics
    ///
    /// If `i` or `j` is out of range, or the target is of another physical type.
    pub fn set_from(&mut self, i: usize, src: &Column, j: usize) {
        debug_assert_eq!(self.data_type, src.data_type, "same type");
        let valid = src.validity[j];
        assert!(i < self.validity.len(), "set_from at {i} of {}", self.len());
        match (&mut self.data, &src.data) {
            (ColumnVec::Int16(v), ColumnVec::Int16(s)) => v[i] = s[j],
            (ColumnVec::Int32(v), ColumnVec::Int32(s)) => v[i] = s[j],
            (ColumnVec::Int64(v), ColumnVec::Int64(s)) => v[i] = s[j],
            (ColumnVec::Int128(v), ColumnVec::Int128(s)) => v[i] = s[j],
            (ColumnVec::Interval(v), ColumnVec::Interval(s)) => v[i] = s[j],
            (ColumnVec::Float32(v), ColumnVec::Float32(s)) => v[i] = s[j],
            (ColumnVec::Float64(v), ColumnVec::Float64(s)) => v[i] = s[j],
            (ColumnVec::Bool(v), ColumnVec::Bool(s)) => v[i] = s[j],
            (ColumnVec::Text(v), ColumnVec::Text(s)) => v[i] = s[j].clone(),
            (ColumnVec::Text(v), ColumnVec::Dict(d)) => {
                v[i] = if valid {
                    d.string(d.codes[j]).clone()
                } else {
                    Arc::from("")
                };
            }
            (ColumnVec::Json(v), ColumnVec::Json(s)) => v[i] = s[j].clone(),
            (ColumnVec::Bytes(v), ColumnVec::Bytes(s)) => v[i] = s[j].clone(),
            (ColumnVec::Array(v), ColumnVec::Array(s)) => v[i] = s[j].clone(),
            // A `Dict` target takes the string's code (a new string becomes an extra).
            (ColumnVec::Dict(d), ColumnVec::Text(s)) => {
                d.codes[i] = if valid { d.code_of(&s[j]) } else { 0 };
            }
            (ColumnVec::Dict(d), ColumnVec::Dict(s)) => {
                d.codes[i] = if valid {
                    let string = s.string(s.codes[j]).clone();
                    d.code_of(&string)
                } else {
                    0
                };
            }
            (t, s) => panic!(
                "set_from of a {} column into a {} one",
                variant_name(s),
                variant_name(t)
            ),
        }
        self.validity[i] = valid;
    }

    /// Appends `src[r]` to `self`, data and validity, by `extend_from_slice`, where both
    /// columns have one logical type (used by `BatchStream`'s bulk append). For `Dict`, the
    /// codes are extended directly only when both share one `dict` (`Arc::ptr_eq`) and every
    /// code of a **valid** slot of `src[r]` is below `dict.len()` (no extras; a NULL slot's code
    /// is unspecified and copied as is); otherwise per value, as `push(&src.get(j))`, which reads
    /// a NULL slot's validity before its code. A `Text` target from a `Dict` source, and the
    /// reverse, append per value. An empty `r` is a no-op.
    ///
    /// The logical types are compared in debug builds only.
    ///
    /// # Panics
    ///
    /// If `r` is not within `0..src.len()`, or the physical types differ.
    pub fn append(&mut self, src: &Column, r: core::ops::Range<usize>) {
        debug_assert_eq!(self.data_type, src.data_type, "same type");
        assert!(
            r.start <= r.end && r.end <= src.len(),
            "append of {r:?} from a column of {}",
            src.len()
        );
        if r.is_empty() {
            return;
        }
        let extended = match (&mut self.data, &src.data) {
            (ColumnVec::Int16(v), ColumnVec::Int16(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Int32(v), ColumnVec::Int32(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Int64(v), ColumnVec::Int64(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Int128(v), ColumnVec::Int128(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Interval(v), ColumnVec::Interval(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Float32(v), ColumnVec::Float32(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Float64(v), ColumnVec::Float64(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Bool(v), ColumnVec::Bool(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Text(v), ColumnVec::Text(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Json(v), ColumnVec::Json(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Bytes(v), ColumnVec::Bytes(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Array(v), ColumnVec::Array(s)) => {
                v.extend_from_slice(&s[r.clone()]);
                true
            }
            (ColumnVec::Dict(d), ColumnVec::Dict(s))
                if Arc::ptr_eq(&d.dict, &s.dict)
                    && r.clone()
                        .all(|j| !src.validity[j] || (s.codes[j] as usize) < s.dict.len()) =>
            {
                d.codes.extend_from_slice(&s.codes[r.clone()]);
                true
            }
            _ => false,
        };
        if extended {
            self.validity.extend_from_slice(&src.validity[r]);
        } else {
            for j in r {
                self.push(&src.get(j));
            }
        }
    }

    /// The column's logical type ([`ColumnVec::Dict`] holds [`DataType::Text`]).
    pub fn data_type(&self) -> DataType {
        self.data_type
    }

    /// A `Text` column as a [`ColumnVec::Dict`] of its distinct strings (sorted), the same
    /// values and validity; `None` for any other representation. For a column gathered many
    /// times (a hash join's build side): a gather then copies a code, not an `Arc`, and a
    /// grouping by it takes the dictionary's codes.
    pub fn to_dict(&self) -> Option<Column> {
        let ColumnVec::Text(v) = &self.data else {
            return None;
        };
        let mut distinct: Vec<&Arc<str>> = v
            .iter()
            .zip(&self.validity)
            .filter_map(|(s, ok)| ok.then_some(s))
            .collect();
        distinct.sort_unstable();
        distinct.dedup();
        let code_of: FxMap<&str, u32> = distinct
            .iter()
            .enumerate()
            .map(|(i, s)| (&***s, u32::try_from(i).expect("codes fit in u32")))
            .collect();
        let dict: Arc<[Arc<str>]> = distinct.into_iter().cloned().collect();
        let mut d = Dict::new(dict);
        // A NULL slot's code is unspecified: 0.
        d.codes = v
            .iter()
            .zip(&self.validity)
            .map(|(s, ok)| if *ok { code_of[&**s] } else { 0 })
            .collect();
        Some(Column::typed(
            self.data_type,
            ColumnVec::Dict(d),
            self.validity.clone(),
        ))
    }

    /// A new column with the values at `rows`, in that order (repeats allowed). Typed copy:
    /// `Int16`/`Int32`/`Int64`/`Int128`/`Interval`/`Float32`/`Float64`/`Bool` copy values, `Text`/`Json`/
    /// `Bytes` clone `Arc`s, `Dict` gathers codes and shares `dict` (the `Arc`), with `extra`/
    /// `extra_codes` cloned. Logically equal to pushing `self.get(r)` for each `r`. Known cost:
    /// O(distinct extras) per gather of a `Dict` column (the extras are cloned whole, also when
    /// `rows` uses none of them); extras are rare (text outside the segment dictionary: delta and
    /// own-write rows).
    ///
    /// # Panics
    ///
    /// Panics if an index is out of bounds.
    pub fn gather(&self, rows: &[usize]) -> Column {
        fn pick<T: Clone>(v: &[T], rows: &[usize]) -> Vec<T> {
            rows.iter().map(|&r| v[r].clone()).collect()
        }
        let data = match &self.data {
            ColumnVec::Int16(v) => ColumnVec::Int16(pick(v, rows)),
            ColumnVec::Int32(v) => ColumnVec::Int32(pick(v, rows)),
            ColumnVec::Int64(v) => ColumnVec::Int64(pick(v, rows)),
            ColumnVec::Int128(v) => ColumnVec::Int128(pick(v, rows)),
            ColumnVec::Interval(v) => ColumnVec::Interval(pick(v, rows)),
            ColumnVec::Float32(v) => ColumnVec::Float32(pick(v, rows)),
            ColumnVec::Float64(v) => ColumnVec::Float64(pick(v, rows)),
            ColumnVec::Bool(v) => ColumnVec::Bool(pick(v, rows)),
            ColumnVec::Text(v) => ColumnVec::Text(pick(v, rows)),
            ColumnVec::Json(v) => ColumnVec::Json(pick(v, rows)),
            ColumnVec::Bytes(v) => ColumnVec::Bytes(pick(v, rows)),
            ColumnVec::Array(v) => ColumnVec::Array(pick(v, rows)),
            // A NULL slot's code is copied as is (unspecified either way).
            ColumnVec::Dict(d) => ColumnVec::Dict(Dict {
                dict: d.dict.clone(),
                extra: d.extra.clone(),
                codes: pick(&d.codes, rows),
                extra_codes: d.extra_codes.clone(),
                dict_lookup: d.dict_lookup.clone(),
            }),
        };
        Column {
            data,
            validity: pick(&self.validity, rows),
            data_type: self.data_type,
        }
    }
}

impl PartialEq for Column {
    fn eq(&self, other: &Self) -> bool {
        // NULL slots may hold any value; compare the valid ones.
        fn valid_eq<T: PartialEq>(a: &[T], b: &[T], valid: &[bool]) -> bool {
            valid.iter().enumerate().all(|(i, ok)| !ok || a[i] == b[i])
        }
        if self.data_type != other.data_type || self.validity != other.validity {
            return false;
        }
        let v = &self.validity;
        match (&self.data, &other.data) {
            (ColumnVec::Int16(a), ColumnVec::Int16(b)) => valid_eq(a, b, v),
            (ColumnVec::Int32(a), ColumnVec::Int32(b)) => valid_eq(a, b, v),
            (ColumnVec::Int64(a), ColumnVec::Int64(b)) => valid_eq(a, b, v),
            (ColumnVec::Int128(a), ColumnVec::Int128(b)) => valid_eq(a, b, v),
            (ColumnVec::Interval(a), ColumnVec::Interval(b)) => valid_eq(a, b, v),
            (ColumnVec::Float32(a), ColumnVec::Float32(b)) => valid_eq(a, b, v),
            (ColumnVec::Float64(a), ColumnVec::Float64(b)) => valid_eq(a, b, v),
            (ColumnVec::Bool(a), ColumnVec::Bool(b)) => valid_eq(a, b, v),
            (ColumnVec::Text(a), ColumnVec::Text(b)) => valid_eq(a, b, v),
            (ColumnVec::Json(a), ColumnVec::Json(b)) => valid_eq(a, b, v),
            (ColumnVec::Bytes(a), ColumnVec::Bytes(b)) => valid_eq(a, b, v),
            (ColumnVec::Array(a), ColumnVec::Array(b)) => valid_eq(a, b, v),
            (ColumnVec::Dict(_) | ColumnVec::Text(_), ColumnVec::Dict(_) | ColumnVec::Text(_)) => {
                (0..self.len()).all(|i| self.get(i) == other.get(i))
            }
            _ => false,
        }
    }
}

impl Eq for Column {}

/// Rows in `RowId` order, stored by column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// Row identities, one per row.
    pub row_ids: Vec<RowId>,
    /// Columns, each with one value per row.
    pub columns: Vec<Column>,
}

impl Batch {
    /// Builds a batch from rows (values in column order).
    pub fn from_rows(types: &[DataType], rows: Vec<(RowId, Vec<Value>)>) -> Self {
        let mut columns: Vec<Column> = types.iter().map(|t| Column::empty(*t)).collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, values) in rows {
            row_ids.push(id);
            for (c, v) in columns.iter_mut().zip(&values) {
                c.push(v);
            }
        }
        Self { row_ids, columns }
    }

    /// The rows (values in column order).
    pub fn rows(&self) -> Vec<(RowId, Vec<Value>)> {
        (0..self.row_ids.len())
            .map(|i| {
                (
                    self.row_ids[i],
                    self.columns.iter().map(|c| c.get(i)).collect(),
                )
            })
            .collect()
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.row_ids.len()
    }

    /// Whether the batch has no rows.
    pub fn is_empty(&self) -> bool {
        self.row_ids.is_empty()
    }
}

/// Rows of a query result, stored by column (docs/internals/query-execution.md). Unlike [`Batch`], it has no `row_ids`:
/// projections and aggregates have no row identity.
///
/// Invariant (checked by [`ResultBatch::new`]): at least one column; all columns have the same
/// length.
#[derive(Clone, Debug)]
pub struct ResultBatch {
    columns: Vec<Column>,
}

impl ResultBatch {
    /// A batch of equally long columns.
    ///
    /// # Panics
    ///
    /// Panics if `columns` is empty or the lengths differ.
    pub fn new(columns: Vec<Column>) -> Self {
        assert!(
            !columns.is_empty(),
            "a result batch has at least one column"
        );
        let n = columns[0].len();
        assert!(
            columns.iter().all(|c| c.len() == n),
            "result batch columns differ in length"
        );
        Self { columns }
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.columns[0].len()
    }

    /// Whether the batch has no rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The columns, in output order.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// Column `i`.
    ///
    /// # Panics
    ///
    /// Panics if `i` is out of bounds.
    pub fn column(&self, i: usize) -> &Column {
        &self.columns[i]
    }

    /// The columns, by value.
    pub fn into_columns(self) -> Vec<Column> {
        self.columns
    }
}

/// A filter on one column: non-NULL values of the column's type inside the bounds (SQL
/// three-valued logic: NULL never matches).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueRange {
    /// Filtered column (of the table).
    pub column: ColumnId,
    /// Lower bound.
    pub lower: Bound<Value>,
    /// Upper bound.
    pub upper: Bound<Value>,
}

impl ValueRange {
    /// The range over a column of integer-backed physical type `t` (`I16`, `I32`, `I64`) as
    /// inclusive raw bounds `(lo, hi)` (empty when `lo > hi`), so that for every value `v` of `t`,
    /// `matches(v)` is `lo ≤ v.raw_i64() ≤ hi`: no `Value` is built per value. A bound of `t`'s
    /// own type and scale converts to its integer (`Excluded` one step inwards); any other bound
    /// (another type, another decimal scale, NULL, a value outside `t`'s range) compares to every
    /// value of `t` the same way in the total `Value` order, so it is decided once. `None` for
    /// other types and for an invalid `Decimal` type, which has no value to compare with.
    pub fn i64_bounds(&self, t: DataType) -> Option<(i64, i64)> {
        t.i64_range()?;
        let sample = match t.physical() {
            PhysicalType::I16 => Value::from_physical(t, Physical::I16(0)),
            PhysicalType::I32 => Value::from_physical(t, Physical::I32(0)),
            PhysicalType::I64 => Value::from_physical(t, Physical::I64(0)),
            _ => return None,
        };
        // A bound that is a value of `t` (its type and, for a decimal, its scale): its raw
        // integer. Any other bound (another type or scale, NULL, or out of `t`'s range) lies
        // on one side of every value of `t` in the derived order, so the sample decides it.
        let raw = |b: &Value| match (t.physical(), b.physical()) {
            (PhysicalType::I16, Physical::I16(v)) => Value::try_from_physical(t, Physical::I16(v))
                .filter(|x| x == b)
                .map(|_| i64::from(v)),
            (PhysicalType::I32, Physical::I32(v)) => Value::try_from_physical(t, Physical::I32(v))
                .filter(|x| x == b)
                .map(|_| i64::from(v)),
            (PhysicalType::I64, Physical::I64(v)) => Value::try_from_physical(t, Physical::I64(v))
                .filter(|x| x == b)
                .map(|_| v),
            _ => None,
        };
        // `None`: the bound excludes every value of `t`.
        let lower = match &self.lower {
            Bound::Unbounded => Some(i64::MIN),
            Bound::Included(b) => match raw(b) {
                Some(v) => Some(v),
                None => (sample > *b).then_some(i64::MIN),
            },
            Bound::Excluded(b) => match raw(b) {
                Some(v) => v.checked_add(1),
                None => (sample > *b).then_some(i64::MIN),
            },
        };
        let upper = match &self.upper {
            Bound::Unbounded => Some(i64::MAX),
            Bound::Included(b) => match raw(b) {
                Some(v) => Some(v),
                None => (sample < *b).then_some(i64::MAX),
            },
            Bound::Excluded(b) => match raw(b) {
                Some(v) => v.checked_sub(1),
                None => (sample < *b).then_some(i64::MAX),
            },
        };
        Some(match (lower, upper) {
            (Some(lo), Some(hi)) => (lo, hi),
            _ => (1, 0),
        })
    }

    /// Like [`ValueRange::i64_bounds`], for an `I128` physical type (wide `Decimal(p > 18, s)`).
    pub fn i128_bounds(&self, t: DataType) -> Option<(i128, i128)> {
        if t.physical() != PhysicalType::I128 || t.i128_range().is_none() {
            return None;
        }
        let sample = Value::from_physical(t, Physical::I128(0));
        let raw = |b: &Value| match b.physical_for(t) {
            Physical::I128(v) => Value::try_from_physical(t, Physical::I128(v))
                .filter(|x| x == b)
                .map(|_| v),
            _ => None,
        };
        let lower = match &self.lower {
            Bound::Unbounded => Some(i128::MIN),
            Bound::Included(b) => match raw(b) {
                Some(v) => Some(v),
                None => (sample > *b).then_some(i128::MIN),
            },
            Bound::Excluded(b) => match raw(b) {
                Some(v) => v.checked_add(1),
                None => (sample > *b).then_some(i128::MIN),
            },
        };
        let upper = match &self.upper {
            Bound::Unbounded => Some(i128::MAX),
            Bound::Included(b) => match raw(b) {
                Some(v) => Some(v),
                None => (sample < *b).then_some(i128::MAX),
            },
            Bound::Excluded(b) => match raw(b) {
                Some(v) => v.checked_sub(1),
                None => (sample < *b).then_some(i128::MAX),
            },
        };
        Some(match (lower, upper) {
            (Some(lo), Some(hi)) => (lo, hi),
            _ => (1, 0),
        })
    }

    /// Checks that each bounded side has the column's type.
    pub fn validate(&self, data_type: DataType) -> Result<()> {
        for bound in [&self.lower, &self.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = bound
                && !data_type.admits(v)
            {
                return Err(Error::TypeMismatch {
                    column: self.column,
                });
            }
        }
        Ok(())
    }

    /// Whether a value matches.
    pub fn matches(&self, value: &Value) -> bool {
        if *value == Value::Null {
            return false;
        }
        let above = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => value >= l,
            Bound::Excluded(l) => value > l,
        };
        let below = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => value <= u,
            Bound::Excluded(u) => value < u,
        };
        above && below
    }

    /// Like [`ValueRange::matches`], checking a borrowed [`Physical`] value of column type `t`
    /// without allocating an `Arc<str>` or boxing a `Value` in the common cases.
    #[inline]
    pub fn matches_physical(&self, t: DataType, p: Physical<'_>) -> bool {
        match (t, p) {
            (_, Physical::Null) => false,
            (DataType::Text, Physical::Text(s)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Text(l)) => s >= l.as_ref(),
                    Bound::Excluded(Value::Text(l)) => s > l.as_ref(),
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Text(u)) => s <= u.as_ref(),
                    Bound::Excluded(Value::Text(u)) => s < u.as_ref(),
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            (DataType::Int16, Physical::I16(x)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Int16(l)) => x >= *l,
                    Bound::Excluded(Value::Int16(l)) => x > *l,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Int16(u)) => x <= *u,
                    Bound::Excluded(Value::Int16(u)) => x < *u,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            (DataType::Int32, Physical::I32(x)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Int32(l)) => x >= *l,
                    Bound::Excluded(Value::Int32(l)) => x > *l,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Int32(u)) => x <= *u,
                    Bound::Excluded(Value::Int32(u)) => x < *u,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            (DataType::Int64, Physical::I64(x)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Int64(l)) => x >= *l,
                    Bound::Excluded(Value::Int64(l)) => x > *l,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Int64(u)) => x <= *u,
                    Bound::Excluded(Value::Int64(u)) => x < *u,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            (DataType::Bool, Physical::Bool(b)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Bool(l)) => b.cmp(l).is_ge(),
                    Bound::Excluded(Value::Bool(l)) => b.cmp(l).is_gt(),
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Bool(u)) => b.cmp(u).is_le(),
                    Bound::Excluded(Value::Bool(u)) => b.cmp(u).is_lt(),
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            (DataType::Float32, Physical::F32(f)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Float32(l)) => f >= *l,
                    Bound::Excluded(Value::Float32(l)) => f > *l,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Float32(u)) => f <= *u,
                    Bound::Excluded(Value::Float32(u)) => f < *u,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            (DataType::Float64, Physical::F64(f)) => {
                let above = match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Float64(l)) => f >= *l,
                    Bound::Excluded(Value::Float64(l)) => f > *l,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                let below = match &self.upper {
                    Bound::Unbounded => true,
                    Bound::Included(Value::Float64(u)) => f <= *u,
                    Bound::Excluded(Value::Float64(u)) => f < *u,
                    _ => return self.matches(&Value::from_physical(t, p)),
                };
                above && below
            }
            _ => self.matches(&Value::from_physical(t, p)),
        }
    }

    /// Whether some non-NULL value in `[min, max]` could match (zone-map test; false positives
    /// allowed, false negatives never).
    pub fn may_match(&self, min: &Value, max: &Value) -> bool {
        let above = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => min <= u,
            Bound::Excluded(u) => min < u,
        };
        let below = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => max >= l,
            Bound::Excluded(l) => max > l,
        };
        above && below
    }
}

/// Random columns of every variant for the result tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::types::{Date, TimestampMicros};
    use proptest::prelude::*;

    /// Column kinds: the five P0 types, `Text` stored as `Dict` (kind 5), `Decimal(12, 2)`,
    /// `Date`, `Timestamp` (kinds 6–8, docs/internals/sql-and-types.md), and narrow numerics `Int16`, `Int32`, `Float32`
    /// (kinds 9–11).
    pub const KINDS: usize = 12;

    /// The logical type of a kind.
    pub fn data_type(kind: usize) -> DataType {
        [
            DataType::Int64,
            DataType::Float64,
            DataType::Bool,
            DataType::Text,
            DataType::Json,
            DataType::Text,
            DataType::decimal(12, 2).expect("valid decimal type"),
            DataType::Date,
            DataType::Timestamp,
            DataType::Int16,
            DataType::Int32,
            DataType::Float32,
        ][kind]
    }

    /// The value of a kind for a small seed, so values repeat (extremes, NaN, ±0.0, ±inf).
    pub fn value(kind: usize, k: u8) -> Value {
        match kind {
            0 => match k {
                0 => Value::Int64(i64::MIN),
                255 => Value::Int64(i64::MAX),
                _ => Value::Int64(i64::from(k % 16) - 8),
            },
            1 => Value::float(
                [
                    f64::NAN,
                    -0.0,
                    0.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    1.5,
                    -2.25,
                    1e300,
                ][usize::from(k % 8)],
            ),
            2 => Value::Bool(k % 2 == 1),
            3 | 5 => Value::text(&format!("s{}", k % 10)),
            // The type's limits at the extreme seeds, small repeating values otherwise.
            6 => match k {
                0 => Value::decimal(-999_999_999_999, 2),
                255 => Value::decimal(999_999_999_999, 2),
                _ => Value::decimal(i128::from(k % 16) * 125 - 1000, 2),
            }
            .expect("valid decimal"),
            7 => match k {
                0 => Ok(Value::Date(Date::MIN)),
                255 => Ok(Value::Date(Date::MAX)),
                _ => Value::date_days(i32::from(k % 16) - 8),
            }
            .expect("valid date"),
            8 => match k {
                0 => Ok(Value::Timestamp(TimestampMicros::MIN)),
                255 => Ok(Value::Timestamp(TimestampMicros::MAX)),
                _ => Value::timestamp_micros(i64::from(k % 16) * 1_000_001 - 8),
            }
            .expect("valid timestamp"),
            9 => match k {
                0 => Value::Int16(i16::MIN),
                255 => Value::Int16(i16::MAX),
                _ => Value::Int16(i16::from(k % 16) - 8),
            },
            10 => match k {
                0 => Value::Int32(i32::MIN),
                255 => Value::Int32(i32::MAX),
                _ => Value::Int32(i32::from(k % 16) - 8),
            },
            11 => Value::float32(
                [
                    f32::NAN,
                    -0.0,
                    0.0,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    1.5,
                    -2.25,
                    1e30,
                ][usize::from(k % 8)],
            ),
            _ => Value::Json(Json::parse(&format!("[{}]", k % 5)).expect("valid JSON")),
        }
    }

    /// The sorted dictionary of `Dict` columns: `s0, s2, s4, s6` (other strings are extras).
    pub fn dict() -> Arc<[Arc<str>]> {
        ["s0", "s2", "s4", "s6"]
            .into_iter()
            .map(Arc::from)
            .collect()
    }

    /// A column of a kind: `None` is NULL, `Some(k)` is `value(kind, k)`. NULL slots hold the
    /// payload `junk` (a code near `u32::MAX` for `Dict`, out of range), which every reader
    /// must ignore.
    pub fn column(kind: usize, seeds: &[Option<u8>], junk: u8) -> Column {
        let mut col = if kind == 5 {
            Column::new(ColumnVec::Dict(Dict::new(dict())), Vec::new())
        } else {
            Column::empty(data_type(kind))
        };
        for s in seeds {
            col.push(&s.map_or(Value::Null, |k| value(kind, k)));
        }
        for (i, _) in seeds.iter().enumerate().filter(|(_, s)| s.is_none()) {
            match &mut col.data {
                ColumnVec::Int16(v) => v[i] = i16::from(junk),
                ColumnVec::Int32(v) => v[i] = i32::from(junk),
                ColumnVec::Int64(v) => v[i] = i64::from(junk),
                ColumnVec::Int128(v) => v[i] = i128::from(junk),
                ColumnVec::Interval(v) => {
                    v[i] = crate::types::Interval::new(
                        i32::from(junk),
                        i32::from(junk),
                        i64::from(junk),
                    );
                }
                ColumnVec::Float32(v) => v[i] = F32::new(f32::from(junk)),
                ColumnVec::Float64(v) => v[i] = F64::new(f64::from(junk)),
                ColumnVec::Bool(v) => v[i] = junk % 2 == 1,
                ColumnVec::Text(v) => v[i] = Arc::from(format!("junk{junk}")),
                ColumnVec::Json(v) => v[i] = Json::parse(&junk.to_string()).expect("valid"),
                ColumnVec::Bytes(v) => v[i] = Arc::from([junk].as_slice()),
                ColumnVec::Array(v) => {
                    v[i] = crate::array_val::ArrayVal::empty(crate::types::ArrayElemType::Int32);
                }
                ColumnVec::Dict(d) => d.codes[i] = u32::MAX - u32::from(junk),
            }
        }
        col
    }

    /// Seeds for up to 24 slots, about one in five NULL.
    pub fn seeds() -> impl Strategy<Value = Vec<Option<u8>>> {
        prop::collection::vec(prop::option::weighted(0.8, any::<u8>()), 0..24)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{KINDS, column, data_type, dict, seeds};
    use super::*;
    use proptest::prelude::*;

    /// `to_dict` keeps a `Text` column's values and validity (repeats, NULLs, the empty
    /// string), its codes order its strings, and a gather of it equals the column's gather;
    /// any other representation is `None`.
    #[test]
    fn to_dict_keeps_values_and_orders_codes() {
        let strings = [
            Some("b"),
            None,
            Some("a"),
            Some("b"),
            Some(""),
            None,
            Some("a"),
        ];
        let mut col = Column::empty(DataType::Text);
        for s in strings {
            col.push(&s.map_or(Value::Null, |s| Value::Text(Arc::from(s))));
        }
        let d = col.to_dict().expect("a text column");
        let ColumnVec::Dict(dict) = d.data() else {
            panic!("a dictionary");
        };
        assert_eq!(dict.code_count(), 3);
        assert!(dict.extra().is_empty());
        for i in 0..strings.len() {
            assert_eq!(d.get(i), col.get(i), "row {i}");
        }
        assert_eq!(d.validity(), col.validity());
        // Sorted: "" < "a" < "b".
        for (i, want) in [(0, 2), (2, 1), (3, 2), (4, 0), (6, 1)] {
            assert_eq!(dict.codes[i], want, "row {i}");
        }
        let rows = [6, 0, 0, 3, 1];
        let (a, b) = (d.gather(&rows), col.gather(&rows));
        for i in 0..rows.len() {
            assert_eq!(a.get(i), b.get(i), "gathered row {i}");
        }
        assert!(Column::empty(DataType::Int64).to_dict().is_none());
        assert!(d.to_dict().is_none());
    }

    /// `set_from` copies every type's slot, value and validity, from a NULL source slot too,
    /// without reading its payload (the `Dict` junk code near `u32::MAX`).
    #[test]
    fn set_from_copies_every_type_and_null_slots() {
        for kind in 0..KINDS {
            let seeds = [Some(3u8), None, Some(250)];
            let src = column(kind, &seeds, 7);
            let mut target = Column::empty(data_type(kind));
            for _ in 0..4 {
                target.push(&Value::Null);
            }
            for (i, j) in [(3, 0), (0, 1), (1, 2), (2, 0)] {
                target.set_from(i, &src, j);
            }
            let got: Vec<Value> = (0..4).map(|i| target.get(i)).collect();
            assert_eq!(
                got,
                [src.get(1), src.get(2), src.get(0), src.get(0)],
                "kind {kind}"
            );
            assert_eq!(target.validity, [false, true, true, true], "kind {kind}");
        }
    }

    /// `set_from` panics on a target slot out of range and a source slot out of range. A
    /// `Dict` target takes the code of the source's string, from a `Dict` or a `Text` source
    /// (a string outside its dictionary becomes an extra), and NULL from a NULL slot.
    #[test]
    fn set_from_panics_out_of_range_and_writes_into_dict() {
        let src = column(0, &[Some(1)], 0);
        let mut target = Column::empty(data_type(0));
        target.push(&Value::Null);
        for (i, j) in [(1, 0), (0, 1)] {
            let mut t = target.clone();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                t.set_from(i, &src, j);
            }));
            assert!(r.is_err(), "({i}, {j})");
        }
        for src_kind in [3, 5] {
            let src = column(src_kind, &[Some(2), None, Some(7), Some(1)], 0);
            let mut dict_target = column(5, &[Some(4), Some(4), None, Some(4)], 0);
            assert!(matches!(dict_target.data, ColumnVec::Dict(_)));
            for (i, j) in [(0, 2), (1, 1), (2, 0), (3, 3)] {
                dict_target.set_from(i, &src, j);
            }
            assert!(matches!(dict_target.data, ColumnVec::Dict(_)));
            let got: Vec<Value> = (0..4).map(|i| dict_target.get(i)).collect();
            let want = vec![src.get(2), src.get(1), src.get(0), src.get(3)];
            assert_eq!(got, want, "from kind {src_kind}");
        }
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// U1: a gather equals pushing the values (repeats and empty selections included);
        /// a `Dict` gather shares the dictionary.
        #[test]
        fn gather_equals_pushing_values(
            kind in 0..KINDS,
            seeds in seeds(),
            junk in any::<u8>(),
            picks in prop::collection::vec(any::<prop::sample::Index>(), 0..40),
        ) {
            let col = column(kind, &seeds, junk);
            let rows: Vec<usize> = if seeds.is_empty() {
                Vec::new()
            } else {
                picks.iter().map(|i| i.index(seeds.len())).collect()
            };
            let gathered = col.gather(&rows);
            let mut expected = Column::empty(data_type(kind));
            for &r in &rows {
                expected.push(&col.get(r));
            }
            prop_assert_eq!(gathered.len(), rows.len());
            prop_assert_eq!(gathered.data_type(), data_type(kind));
            prop_assert_eq!(&gathered, &expected);
            match (&gathered.data, &col.data) {
                (ColumnVec::Dict(g), ColumnVec::Dict(c)) => {
                    prop_assert!(Arc::ptr_eq(&g.dict, &c.dict));
                    prop_assert_eq!(g.extra(), c.extra());
                    // `extra_codes` came along: a known extra keeps its code.
                    let mut g = g.clone();
                    for s in c.extra() {
                        let code = c.extra_codes[s];
                        prop_assert_eq!(g.code_of(s), code);
                    }
                }
                (ColumnVec::Dict(_), _) | (_, ColumnVec::Dict(_)) => prop_assert!(false, "variant"),
                _ => {}
            }
        }
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// `append` of any range equals pushing its values, onto an empty or a non-empty target,
        /// NULL slots (with their junk payloads) included.
        #[test]
        fn append_equals_pushing_values(
            kind in 0..KINDS,
            seeds in seeds(),
            prefix in seeds(),
            junk in any::<u8>(),
            a in any::<prop::sample::Index>(),
            b in any::<prop::sample::Index>(),
        ) {
            let src = column(kind, &seeds, junk);
            let (lo, hi) = if seeds.is_empty() {
                (0, 0)
            } else {
                let (x, y) = (a.index(seeds.len() + 1), b.index(seeds.len() + 1));
                (x.min(y), x.max(y))
            };
            // A `Dict` target shares the source's dictionary (`Arc`), so the direct code copy
            // runs whenever no valid code of the range is an extra.
            let mut target = match &src.data {
                ColumnVec::Dict(d) => {
                    let mut t = Column::new(ColumnVec::Dict(Dict::new(d.dict.clone())), Vec::new());
                    for v in prefix.iter().map(|k| k.map_or(Value::Null, |k| super::testing::value(kind, k))) {
                        t.push(&v);
                    }
                    t
                }
                _ => column(kind, &prefix, junk),
            };
            let mut expected = target.clone();
            target.append(&src, lo..hi);
            if let (ColumnVec::Dict(t), ColumnVec::Dict(d)) = (&target.data, &src.data) {
                prop_assert!(Arc::ptr_eq(&t.dict, &d.dict));
            }
            for j in lo..hi {
                expected.push(&src.get(j));
            }
            prop_assert_eq!(target.len(), prefix.len() + hi - lo);
            prop_assert_eq!(&target, &expected);
        }
    }

    /// `append` extends `Dict` codes directly only over one shared dictionary with every valid
    /// code inside it (NULL junk codes do not matter); extras, another dictionary and
    /// `Text` ↔ `Dict` go per value; an empty range is a no-op.
    #[test]
    fn append_copies_dict_codes_only_within_the_shared_dictionary() {
        let codes = |c: &Column| match &c.data {
            ColumnVec::Dict(d) => (d.codes.clone(), d.extra().len()),
            _ => unreachable!("a Dict column"),
        };
        // Shared dictionary, a NULL slot with a junk code near `u32::MAX`: codes copied.
        let src = column(5, &[Some(2), None, Some(4)], 9);
        let ColumnVec::Dict(shared) = &src.data else {
            unreachable!("a Dict column")
        };
        let mut target = Column::new(ColumnVec::Dict(Dict::new(shared.dict.clone())), Vec::new());
        target.push(&Value::text("s0"));
        target.append(&src, 0..3);
        let (c, extras) = codes(&target);
        assert_eq!(extras, 0);
        assert_eq!((c[0], c[1], c[3]), (0, 1, 2), "s0, s2, s4 by code");
        assert_eq!(c[2], u32::MAX - 9, "the NULL slot's code copied as is");
        assert_eq!(target.validity, [true, true, false, true]);
        assert_eq!(target.get(2), Value::Null);
        // A valid extra code (s1 is not in the dictionary): per value, through `code_of`.
        let src = column(5, &[Some(1), None, Some(2)], 9);
        let ColumnVec::Dict(shared) = &src.data else {
            unreachable!("a Dict column")
        };
        let mut target = Column::new(ColumnVec::Dict(Dict::new(shared.dict.clone())), Vec::new());
        target.append(&src, 0..3);
        let (c, extras) = codes(&target);
        assert_eq!(extras, 1, "s1 added once");
        assert_eq!(c[2], 1, "s2 by its dictionary code");
        let want: Vec<Value> = (0..3).map(|j| src.get(j)).collect();
        assert_eq!((0..3).map(|j| target.get(j)).collect::<Vec<_>>(), want);
        // Another dictionary: per value.
        let other: Arc<[Arc<str>]> = vec![Arc::from("s2"), Arc::from("s9")].into();
        let mut target = Column::new(ColumnVec::Dict(Dict::new(other.clone())), Vec::new());
        let src = column(5, &[Some(2), None, Some(4)], 9);
        target.append(&src, 0..3);
        let (c, extras) = codes(&target);
        assert_eq!(
            (c[0], extras),
            (0, 1),
            "s2 by the target's code, s4 an extra"
        );
        assert_eq!(
            (0..3).map(|j| target.get(j)).collect::<Vec<_>>(),
            [Value::text("s2"), Value::Null, Value::text("s4")]
        );
        // Text from Dict and Dict from Text.
        let mut text = Column::empty(DataType::Text);
        text.append(&src, 1..3);
        assert!(matches!(text.data, ColumnVec::Text(_)));
        assert_eq!((text.get(0), text.get(1)), (Value::Null, Value::text("s4")));
        let mut dict = Column::new(ColumnVec::Dict(Dict::new(other)), Vec::new());
        dict.append(&text, 0..2);
        assert_eq!((dict.get(0), dict.get(1)), (Value::Null, Value::text("s4")));
        // An empty range, also at the end: nothing changes.
        let before = dict.clone();
        dict.append(&src, 3..3);
        dict.append(&src, 0..0);
        assert_eq!(dict, before);
        assert_eq!(dict.len(), 2);
    }

    /// `append` panics on a range beyond the source.
    #[test]
    #[should_panic(expected = "append of 1..4")]
    fn append_panics_beyond_the_source() {
        let src = column(0, &[Some(1), Some(2)], 0);
        Column::empty(data_type(0)).append(&src, 1..4);
    }

    /// The `I64` types for the property tests: `Int64`, decimals at precision and scale edges,
    /// `Date`, `Timestamp`.
    fn i64_types() -> impl Strategy<Value = DataType> {
        prop_oneof![
            Just(DataType::Int64),
            Just(DataType::Date),
            Just(DataType::Timestamp),
            (1u8..=18)
                .prop_flat_map(|p| (Just(p), 0..=p))
                .prop_map(|(p, s)| DataType::decimal(p, s).expect("valid")),
        ]
    }

    /// A raw integer near the type's edges, near `i64`'s, or anywhere.
    fn raw_near(t: DataType) -> impl Strategy<Value = i64> {
        let (lo, hi) = t.i64_range().expect("an I64 type");
        prop_oneof![
            (-3i64..=3).prop_map(move |d| lo.saturating_add(d)),
            (-3i64..=3).prop_map(move |d| hi.saturating_add(d)),
            (-3i64..=3).prop_map(|d| i64::MIN.saturating_add(d.abs())),
            (-3i64..=3).prop_map(|d| i64::MAX.saturating_sub(d.abs())),
            -1_000i64..1_000,
            any::<i64>(),
        ]
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// `DataType::i64_range` is exactly where `Value::try_from_physical` makes a value (the
        /// fused check's G12 without a `Value`).
        #[test]
        fn i64_range_equals_try_from_physical(
            (t, v) in i64_types().prop_flat_map(|t| (Just(t), raw_near(t)))
        ) {
            let (lo, hi) = t.i64_range().unwrap();
            prop_assert_eq!(
                (lo..=hi).contains(&v),
                Value::try_from_physical(t, Physical::I64(v)).is_some(),
                "{:?} {}", t, v
            );
        }

        /// A range's raw `i64` bounds (`ValueRange::i64_bounds`) match exactly the values
        /// `ValueRange::matches` admits, for every `I64` type, with `<`, `≤`, `=`, `>`, `≥` and
        /// `BETWEEN` at the edges of the type and of `i64`, and bounds of another scale, another
        /// type or NULL.
        #[test]
        fn typed_fused_check_equals_value_check(
            (t, vs, a, b, op, other) in i64_types().prop_flat_map(|t| (
                Just(t),
                proptest::collection::vec(raw_near(t), 1..16),
                raw_near(t),
                raw_near(t),
                0u8..6,
                0u8..5,
            ))
        ) {
            let (lo_t, hi_t) = t.i64_range().unwrap();
            let clamp = |x: i64| x.clamp(lo_t, hi_t);
            let bound_value = |x: i64| match other {
                // Another scale, another type, NULL: compared as values, decided once.
                1 => match t {
                    DataType::Decimal { precision, scale } if scale < precision => {
                        Value::decimal(i128::from(x.clamp(-999, 999)), scale + 1).unwrap()
                    }
                    _ => Value::Int64(x),
                },
                2 => Value::date_days(i32::try_from(x.clamp(-1_000, 1_000)).unwrap()).unwrap(),
                3 => Value::Null,
                _ => Value::from_physical(t, Physical::I64(clamp(x))),
            };
            let (x, y) = (bound_value(a), bound_value(b));
            let (lower, upper) = match op {
                0 => (Bound::Unbounded, Bound::Excluded(x)),
                1 => (Bound::Unbounded, Bound::Included(x)),
                2 => (Bound::Included(x.clone()), Bound::Included(x)),
                3 => (Bound::Excluded(x), Bound::Unbounded),
                4 => (Bound::Included(x), Bound::Unbounded),
                _ => (Bound::Included(x), Bound::Included(y)),
            };
            let r = ValueRange { column: ColumnId::ZERO, lower, upper };
            let (lo, hi) = r.i64_bounds(t).unwrap();
            for v in vs.into_iter().map(clamp) {
                let value = Value::from_physical(t, Physical::I64(v));
                prop_assert_eq!(
                    (lo..=hi).contains(&v),
                    r.matches(&value),
                    "{:?} {:?} {}", t, r, v
                );
            }
        }
    }

    /// Non-`I64` columns have no raw bounds.
    #[test]
    fn i64_bounds_are_for_i64_types_only() {
        let r = ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        };
        assert_eq!(r.i64_bounds(DataType::Int64), Some((i64::MIN, i64::MAX)));
        assert_eq!(r.i64_bounds(DataType::Text), None);
        assert_eq!(r.i64_bounds(DataType::Float64), None);
        // A strict bound at the end of `i64` excludes everything (no wrap, no saturation).
        let edge = |lower, upper| ValueRange {
            column: ColumnId::ZERO,
            lower,
            upper,
        };
        let empty = |r: ValueRange| {
            let (lo, hi) = r.i64_bounds(DataType::Int64).expect("an i64 type");
            assert!(lo > hi, "{r:?}: ({lo}, {hi})");
        };
        empty(edge(
            Bound::Excluded(Value::Int64(i64::MAX)),
            Bound::Unbounded,
        ));
        empty(edge(
            Bound::Unbounded,
            Bound::Excluded(Value::Int64(i64::MIN)),
        ));
        empty(edge(
            Bound::Excluded(Value::Int64(i64::MAX)),
            Bound::Included(Value::Int64(i64::MAX)),
        ));
        assert_eq!(
            edge(Bound::Included(Value::Int64(i64::MAX)), Bound::Unbounded)
                .i64_bounds(DataType::Int64),
            Some((i64::MAX, i64::MAX))
        );
    }

    /// U2: the logical type of every variant.
    #[test]
    fn column_data_types() {
        for kind in 0..KINDS {
            assert_eq!(
                column(kind, &[Some(1), None], 3).data_type(),
                data_type(kind)
            );
        }
        assert_eq!(
            column(5, &[], 0).data_type(),
            DataType::Text,
            "Dict is Text"
        );
    }

    /// Every type pushes, reads back and gathers through its physical value, NULL included
    /// (docs/internals/sql-and-types.md); `empty` and `with_capacity` keep the logical type; the stored
    /// integers of the `I64` types are their physical values.
    #[test]
    fn every_type_round_trips_through_its_physical_value() {
        for kind in 0..KINDS {
            let t = data_type(kind);
            let values: Vec<Value> = [0, 1, 7, 200, 255]
                .iter()
                .map(|k| super::testing::value(kind, *k))
                .chain([Value::Null])
                .collect();
            for mut col in [Column::empty(t), Column::with_capacity(t, 3)] {
                assert_eq!(col.data_type(), t);
                assert!(col.is_empty());
                for v in &values {
                    col.push(v);
                }
                assert_eq!(col.data_type(), t, "kind {kind}");
                let back: Vec<Value> = (0..col.len()).map(|i| col.get(i)).collect();
                assert_eq!(back, values, "kind {kind}");
                if let ColumnVec::Int64(ints) = &col.data {
                    for (i, v) in values
                        .iter()
                        .enumerate()
                        .filter(|(_, v)| **v != Value::Null)
                    {
                        assert_eq!(Physical::I64(ints[i]), v.physical(), "kind {kind}");
                    }
                }
                let g = col.gather(&[5, 0, 3]);
                assert_eq!(g.data_type(), t);
                assert_eq!(g.get(0), Value::Null);
                assert_eq!(g.get(1), values[0]);
                let mut copy = Column::empty(t);
                copy.push_from(&col, 2);
                assert_eq!(copy.get(0), values[2]);
            }
        }
    }

    /// Equal integers of different logical types are different columns; `Column::new` gives the
    /// P0 type of the data, `Column::typed` the given one.
    #[test]
    fn columns_of_one_physical_type_keep_their_logical_types() {
        let date = Column::typed(DataType::Date, ColumnVec::Int64(vec![3]), vec![true]);
        let int = Column::new(ColumnVec::Int64(vec![3]), vec![true]);
        assert_eq!(int.data_type(), DataType::Int64);
        assert_eq!(date.data_type(), DataType::Date);
        assert_eq!(date.get(0), Value::date_days(3).unwrap());
        assert_eq!(int.get(0), Value::Int64(3));
        assert_ne!(date, int);
        let d2 = DataType::decimal(12, 2).unwrap();
        let d3 = DataType::decimal(12, 3).unwrap();
        let a = Column::typed(d2, ColumnVec::Int64(vec![1250]), vec![true]);
        let b = Column::typed(d3, ColumnVec::Int64(vec![1250]), vec![true]);
        assert_eq!(a.get(0), Value::decimal(1250, 2).unwrap());
        assert_ne!(a, b, "scales differ");
        let mut pushed = Column::empty(d2);
        pushed.push(&Value::decimal(1250, 2).unwrap());
        assert_eq!(a, pushed, "same values at the same type");
        for (data, t) in [
            (ColumnVec::Float64(Vec::new()), DataType::Float64),
            (ColumnVec::Bool(Vec::new()), DataType::Bool),
            (ColumnVec::Text(Vec::new()), DataType::Text),
            (ColumnVec::Dict(Dict::new(dict())), DataType::Text),
            (ColumnVec::Json(Vec::new()), DataType::Json),
        ] {
            assert_eq!(Column::new(data, Vec::new()).data_type(), t);
        }
    }

    /// A value of another physical type does not fit (in debug builds the type check reports it
    /// first; both messages name the value).
    #[test]
    #[should_panic(expected = "Text(\"x\")")]
    fn push_refuses_another_physical_type() {
        Column::empty(DataType::Date).push(&Value::text("x"));
    }

    /// Debug builds refuse a value of another type of the same physical type.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "is not a")]
    fn push_refuses_another_scale_in_debug_builds() {
        Column::empty(DataType::decimal(12, 2).unwrap()).push(&Value::decimal(5, 3).unwrap());
    }

    /// `Column::typed` refuses data of another physical type in every build.
    #[test]
    #[should_panic(expected = "is not stored as")]
    fn typed_refuses_data_of_another_physical_type() {
        let _ = Column::typed(DataType::Date, ColumnVec::Bool(Vec::new()), Vec::new());
    }

    /// `typed` and `new` refuse parts of different lengths, in every build.
    #[test]
    #[should_panic(expected = "2 values of Int64 but 1 validity flags")]
    fn typed_refuses_parts_of_different_lengths() {
        let _ = Column::typed(DataType::Date, ColumnVec::Int64(vec![1, 2]), vec![true]);
    }

    #[test]
    #[should_panic(expected = "0 values of Dict but 1 validity flags")]
    fn new_refuses_parts_of_different_lengths() {
        let _ = Column::new(ColumnVec::Dict(Dict::new(Vec::new().into())), vec![false]);
    }

    /// The checked constructors accept consistent parts; the accessors and `into_parts` give the
    /// parts back.
    #[test]
    fn constructors_check_lengths_and_variants() {
        let date = DataType::Date;
        let c = Column::typed(date, ColumnVec::Int64(vec![3, 0]), vec![true, false]);
        assert_eq!(c.data_type(), date);
        assert!(matches!(c.data(), ColumnVec::Int64(v) if *v == [3, 0]));
        assert_eq!(c.validity(), [true, false]);
        assert_eq!(c.get(0), Value::date_days(3).unwrap());
        let n = Column::new(ColumnVec::Bool(vec![true]), vec![true]);
        assert_eq!(n.data_type(), DataType::Bool);
        let (data, validity) = c.clone().into_parts();
        assert_eq!(Column::typed(date, data, validity), c);
        let text = ColumnVec::Dict(Dict::new(Vec::new().into()));
        assert_eq!(Column::typed(DataType::Text, text, Vec::new()).len(), 0);
    }

    /// `raw_parts_mut` lends both parts; a consistent append passes `assert_parts`.
    #[test]
    fn raw_parts_mut_appends_to_both_parts() {
        let mut c = Column::empty(DataType::Text);
        let (data, validity) = c.raw_parts_mut();
        for v in [Value::text("a"), Value::Null, Value::text("b")] {
            validity.push(data.push_value(&v));
        }
        c.assert_parts();
        assert_eq!(
            (0..3).map(|i| c.get(i)).collect::<Vec<_>>(),
            [Value::text("a"), Value::Null, Value::text("b")]
        );
    }

    #[test]
    #[should_panic(expected = "after an append: 2 values of Int64 but 1 validity flags")]
    fn assert_parts_catches_a_length_mismatch() {
        let mut c = Column::empty(DataType::Int64);
        let (data, validity) = c.raw_parts_mut();
        let ColumnVec::Int64(v) = data else {
            unreachable!()
        };
        v.extend([1, 2]);
        validity.push(true);
        c.assert_parts();
    }

    #[test]
    #[should_panic(expected = "after an append: Int64 is not stored as Bool")]
    fn assert_parts_catches_another_variant() {
        let mut c = Column::empty(DataType::Int64);
        *c.raw_parts_mut().0 = ColumnVec::Bool(Vec::new());
        c.assert_parts();
    }

    #[test]
    #[should_panic(expected = "at least one column")]
    fn result_batch_needs_a_column() {
        let _ = ResultBatch::new(Vec::new());
    }

    #[test]
    #[should_panic(expected = "differ in length")]
    fn result_batch_columns_have_equal_lengths() {
        let _ = ResultBatch::new(vec![column(0, &[Some(1)], 0), column(3, &[], 0)]);
    }

    #[test]
    fn batch_round_trips_rows_with_nulls() {
        let rows = vec![
            (RowId::new(1), vec![Value::text("a"), Value::float(1.5)]),
            (RowId::new(4), vec![Value::Null, Value::Null]),
        ];
        let b = Batch::from_rows(&[DataType::Text, DataType::Float64], rows.clone());
        assert_eq!(b.len(), 2);
        assert_eq!(b.rows(), rows);
    }

    #[test]
    fn dictionary_columns_push_get_and_compare_logically() {
        let dict: Arc<[Arc<str>]> = vec![Arc::from("a"), Arc::from("c")].into();
        let values = ["c", "", "b", "a", "b", "z"];
        let mut d = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
        let mut t = Column::empty(DataType::Text);
        for v in values {
            let v = if v.is_empty() {
                Value::Null
            } else {
                Value::text(v)
            };
            d.push(&v);
            t.push(&v);
        }
        let ColumnVec::Dict(inner) = &d.data else {
            unreachable!()
        };
        assert_eq!(inner.codes[0], 1);
        assert_eq!(inner.codes[3], 0);
        assert_eq!(inner.codes[2], inner.codes[4], "equal strings, equal codes");
        assert_eq!(inner.extra().len(), 2, "b and z once each");
        assert_eq!(d, t, "logical equality across representations");
        // Copies: codes into the shared dictionary stay codes; extras go through values.
        let mut copy = Column::new(ColumnVec::Dict(Dict::new(dict)), Vec::new());
        for i in [5, 0, 1, 2] {
            copy.push_from(&d, i);
        }
        let expected: Vec<Value> = [5, 0, 1, 2].iter().map(|i| t.get(*i)).collect();
        assert_eq!((0..4).map(|i| copy.get(i)).collect::<Vec<_>>(), expected);
        let mut other = Column::empty(DataType::Text);
        other.push_from(&d, 2);
        assert_eq!(other.get(0), Value::text("b"));
        // NULL slots may hold anything.
        let mut a = Column::empty(DataType::Int64);
        a.push(&Value::Null);
        let b = Column::new(ColumnVec::Int64(vec![7]), vec![false]);
        assert_eq!(a, b);
        assert_ne!(
            Column::empty(DataType::Int64),
            Column::empty(DataType::Text),
            "types differ"
        );
    }

    #[test]
    fn value_range_semantics() {
        let r = ValueRange {
            column: ColumnId::new(2),
            lower: Bound::Excluded(Value::float(1.0)),
            upper: Bound::Unbounded,
        };
        assert!(!r.matches(&Value::Null));
        assert!(!r.matches(&Value::float(1.0)));
        assert!(r.matches(&Value::float(f64::NAN)), "NaN sorts above +inf");
        assert!(r.may_match(&Value::float(0.0), &Value::float(2.0)));
        assert!(!r.may_match(&Value::float(-5.0), &Value::float(1.0)));
        assert_eq!(
            r.validate(DataType::Int64),
            Err(Error::TypeMismatch {
                column: ColumnId::new(2)
            })
        );
    }
}
