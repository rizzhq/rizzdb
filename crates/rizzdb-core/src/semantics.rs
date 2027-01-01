//! Canonical SQL value semantics, binary type coercion, and scalar/array cast registry (`docs/internals/sql-and-types.md`).
//!
//! Higher crates (`rizzdb-sql`, `rizzdb-query`, `rizzdb-index`, `rizzdb-server`) consume this
//! module instead of maintaining local comparison wrappers, common-type tables, or ad-hoc casts.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::hash::{Hash, Hasher};

use crate::error::{Error, Result};
use crate::json::json_to_scalar;
use crate::schema::ColumnTypeBound;
use crate::types::DataType;
use crate::value::{F64, Json, Value};

/// Maximum output byte length permitted by [`CastRegistry`] when formatting array casts if a
/// caller does not supply a tighter limit (matches SQL scalar string ceiling: 1 MiB).
pub const DEFAULT_MAX_CAST_STRING_BYTES: usize = 1024 * 1024;

/// Canonical SQL set-equality and hashing wrapper around [`Value`] (`1 == 1.0 == 1.00`,
/// `-0.0 == 0.0`, `DATE '2024-01-01' == TIMESTAMP '2024-01-01 00:00:00'`, `NULL == NULL`, and
/// `NaN == NaN` in set semantics; `docs/internals/sql-and-types.md`).
///
/// Used by `GROUP BY`, `DISTINCT`, `UNION`, `IN (SELECT ...)`, and hash-based deduplication so
/// every SQL set operator shares one equivalence relation.
#[derive(Clone, Debug)]
pub struct SqlSetKey(pub Value);

impl SqlSetKey {
    /// Consumes the wrapper and returns the inner [`Value`].
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> Value {
        self.0
    }

    /// Scale- and numeric-representation-invariant equality over two SQL value slices (`DISTINCT`
    /// / `UNION` / `GROUP BY` keys).
    #[inline]
    #[must_use]
    pub fn eq_slice(a: &[Value], b: &[Value]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.sql_set_eq(y))
    }

    /// Hashes a SQL value slice consistently with [`Self::eq_slice`].
    #[inline]
    pub fn hash_slice<H: Hasher>(row: &[Value], state: &mut H) {
        row.len().hash(state);
        for v in row {
            v.sql_set_hash(state);
        }
    }
}

impl PartialEq for SqlSetKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.sql_set_eq(&other.0)
    }
}

impl Eq for SqlSetKey {}

impl Hash for SqlSetKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.sql_set_hash(state);
    }
}

/// Returns the exact inclusive `i64` range `[lo, hi]` that may round to `f` under IEEE-754
/// round-to-nearest-even (`iv as f64 == f`), or `None` if no `i64` rounds to `f` (NaN, infinity,
/// fractional float, or out of `[i64::MIN, 2^63]`).
///
/// Used by secondary indexes (such as `JsonBitmapIndex`) to probe integer keys matching a float
/// predicate without ad-hoc float bit math outside `rizzdb-core`.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
#[must_use]
pub fn f64_rounding_i64_range(f: F64) -> Option<(i64, i64)> {
    const TWO_53: f64 = (1u64 << 53) as f64;
    const TWO_63: f64 = (1u64 << 63) as f64;
    let fv = f.get();
    if !fv.is_finite() || crate::f64_math::fract(fv) != 0.0 || fv < (i64::MIN as f64) || fv > TWO_63
    {
        return None;
    }
    if fv.abs() < TWO_53 {
        let iv = fv as i64;
        return Some((iv, iv));
    }
    // Above 2^53, multiple distinct `i64` values round to the same `f64` (including
    // `[i64::MAX - 511, i64::MAX]` rounding to `2^63`). Bracket with `next_down`/`next_up`.
    let lo = if fv <= i64::MIN as f64 {
        i64::MIN
    } else if fv >= TWO_63 {
        i64::MAX - 2048
    } else {
        let prev = fv.next_down();
        if prev <= i64::MIN as f64 {
            i64::MIN
        } else {
            prev as i64
        }
    };
    let hi = if fv >= TWO_63 {
        i64::MAX
    } else {
        let next = fv.next_up();
        if next >= TWO_63 {
            i64::MAX
        } else {
            next as i64
        }
    };
    Some((lo, hi))
}

/// Returns `true` iff `iv` converts to `f` under canonical `Int64 -> Float64` rounding.
#[inline]
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn i64_rounds_to_f64(iv: i64, f: F64) -> bool {
    F64::new(iv as f64) == f
}

/// Canonical SQL binary type-coercion rules aligned with PostgreSQL.
pub struct BinaryTypeCoercer;

impl BinaryTypeCoercer {
    /// Common supertype of two branch/operand types (`CASE`, `COALESCE`, `GREATEST`, `LEAST`,
    /// `UNION`, `IN`, `ARRAY`, binary operators): exact match, numeric lattice
    /// `Int64 -> Decimal -> Float64` (with decimal scale widening), and `Date -> Timestamp`.
    #[inline]
    #[must_use]
    pub fn common_type(lhs: DataType, rhs: DataType) -> Option<DataType> {
        lhs.common_type(rhs)
    }

    /// Common comparison type for `lhs <op> rhs`, returning `None` if `lhs` and `rhs` are not
    /// comparable.
    #[inline]
    #[must_use]
    pub fn comparison_type(lhs: DataType, rhs: DataType) -> Option<DataType> {
        if lhs == rhs {
            return Some(lhs);
        }
        if DataType::is_mixed_comparable(lhs, rhs) || lhs.kind() == rhs.kind() {
            return lhs.common_type(rhs);
        }
        None
    }

    /// Output [`DataType`] of `NULLIF(first, second)`: PostgreSQL specifies that `NULLIF` always
    /// yields the type of its first operand (never widening it to `second`).
    #[inline]
    #[must_use]
    pub fn nullif_type(first: Option<DataType>, _second: Option<DataType>) -> Option<DataType> {
        first
    }
}

/// Resolves the common [`DataType`] across a sequence of optional branch types (`None` represents
/// untyped `NULL` or unknown placeholder), returning `Ok(None)` when every input is `None`,
/// `Ok(Some(dt))` when all known inputs share a common supertype, or `Err(Error::InvalidQuery)` on
/// incompatible branch types.
///
/// # Errors
///
/// Returns [`Error::InvalidQuery`] if two non-NULL branch types have no common supertype.
pub fn select_common_type(
    types: impl IntoIterator<Item = Option<DataType>>,
    context: &str,
) -> Result<Option<DataType>> {
    let mut acc: Option<DataType> = None;
    for item in types {
        let Some(dt) = item else {
            continue;
        };
        acc = match acc {
            None => Some(dt),
            Some(prev) => Some(BinaryTypeCoercer::common_type(prev, dt).ok_or_else(|| {
                Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!(
                        "{context} cannot coerce incompatible types {prev:?} and {dt:?}"
                    ),
                }
            })?),
        };
    }
    Ok(acc)
}

/// Infallible variant of [`select_common_type`] returning `None` when either no known types exist
/// or two known types are incompatible (used by static type inference / `DESCRIBE`).
#[must_use]
pub fn select_common_type_opt(
    types: impl IntoIterator<Item = Option<DataType>>,
) -> Option<DataType> {
    let mut acc: Option<DataType> = None;
    for item in types {
        let Some(dt) = item else {
            continue;
        };
        acc = match acc {
            None => Some(dt),
            Some(prev) => Some(BinaryTypeCoercer::common_type(prev, dt)?),
        };
    }
    acc
}

/// Canonical SQL `CAST` target supporting fixed scalar types (with optional [`ColumnTypeBound`]),
/// bare PostgreSQL `NUMERIC`/`DECIMAL`, and recursive `ARRAY` types (`T[]`, `NUMERIC[]`, `T[][]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastTarget {
    /// Fixed scalar target with an optional persisted type bound (`SMALLINT`, `INT`, `VARCHAR(n)`,
    /// `CHAR(n)`).
    Scalar {
        /// Target scalar [`DataType`].
        data_type: DataType,
        /// Optional PostgreSQL type modifier enforced after casting.
        bound: Option<ColumnTypeBound>,
    },
    /// Bare PostgreSQL `NUMERIC` / `DECIMAL` (preserves input scale without fixed `(p, s)`
    /// truncation).
    UnboundedNumeric,
    /// Recursive PostgreSQL array cast (`element[]`).
    Array(Box<CastTarget>),
}

impl CastTarget {
    /// Constructs an unbounded scalar cast target.
    #[inline]
    #[must_use]
    pub const fn scalar(data_type: DataType) -> Self {
        Self::Scalar {
            data_type,
            bound: None,
        }
    }

    /// Constructs a scalar cast target with an optional [`ColumnTypeBound`].
    #[inline]
    #[must_use]
    pub const fn scalar_bounded(data_type: DataType, bound: Option<ColumnTypeBound>) -> Self {
        Self::Scalar { data_type, bound }
    }

    /// Constructs an array cast target wrapping `element`.
    #[inline]
    #[must_use]
    pub fn array(element: Self) -> Self {
        Self::Array(Box::new(element))
    }

    /// Wraps `self` in `dims` nested array dimensions (`dims == 0` returns `self`).
    #[must_use]
    pub fn with_array_dims(mut self, dims: usize) -> Self {
        for _ in 0..dims {
            self = Self::Array(Box::new(self));
        }
        self
    }

    /// Output [`DataType`] reported by static typing and `DESCRIBE`.
    #[must_use]
    pub fn output_data_type(&self) -> DataType {
        match self {
            Self::Scalar { data_type, .. } => *data_type,
            Self::UnboundedNumeric => {
                DataType::decimal(38, 0).expect("Decimal(38, 0) is always valid")
            }
            Self::Array(inner) => {
                let mut cur = inner.as_ref();
                while let Self::Array(next) = cur {
                    cur = next.as_ref();
                }
                let leaf = cur.output_data_type();
                DataType::array_of(leaf).unwrap_or(DataType::Text)
            }
        }
    }

    /// Returns `(data_type, bound)` when `self` is [`CastTarget::Scalar`].
    #[inline]
    #[must_use]
    pub const fn as_scalar(&self) -> Option<(DataType, Option<ColumnTypeBound>)> {
        match self {
            Self::Scalar { data_type, bound } => Some((*data_type, *bound)),
            Self::UnboundedNumeric | Self::Array(_) => None,
        }
    }

    /// Human-readable SQL representation of this cast target for `EXPLAIN` (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn display_sql(&self) -> String {
        match self {
            Self::Scalar { data_type, bound } => match bound {
                Some(ColumnTypeBound::Varchar(n)) => format!("VARCHAR({n})"),
                Some(ColumnTypeBound::Char(n)) => format!("CHAR({n})"),
                None => data_type.display_sql(),
            },
            Self::UnboundedNumeric => "NUMERIC".to_owned(),
            Self::Array(inner) => format!("{}[]", inner.display_sql()),
        }
    }
}

/// Execution guardrails passed to [`CastRegistry::cast`] for bounded array parsing/formatting
/// without coupling `rizzdb-core` to higher-crate memory pools.
pub struct CastContext<'a> {
    /// Maximum output string length for array casts.
    pub max_string_bytes: usize,
    /// Session time zone for `TIMESTAMPTZ` casts (`docs/internals/sql-and-types.md`).
    pub time_zone: &'a crate::TimeZone,
    /// Optional catalog lookup for user-defined `ENUM` types (`docs/internals/sql-and-types.md`).
    pub enum_lookup: Option<crate::ctx::EnumLookup<'a>>,
    check_cancel: Option<&'a mut dyn FnMut() -> Result<()>>,
    reserve_bytes: Option<&'a mut dyn FnMut(usize) -> Result<()>>,
}

impl<'a> CastContext<'a> {
    /// Creates an unbounded context using [`DEFAULT_MAX_CAST_STRING_BYTES`] and UTC.
    #[must_use]
    pub fn unbounded() -> Self {
        Self {
            max_string_bytes: DEFAULT_MAX_CAST_STRING_BYTES,
            time_zone: &crate::TimeZone::UTC,
            enum_lookup: None,
            check_cancel: None,
            reserve_bytes: None,
        }
    }

    /// Creates a bounded context with explicit cancel and memory-reservation hooks.
    #[must_use]
    pub fn with_hooks(
        max_string_bytes: usize,
        check_cancel: &'a mut dyn FnMut() -> Result<()>,
        reserve_bytes: &'a mut dyn FnMut(usize) -> Result<()>,
    ) -> Self {
        Self {
            max_string_bytes,
            time_zone: &crate::TimeZone::UTC,
            enum_lookup: None,
            check_cancel: Some(check_cancel),
            reserve_bytes: Some(reserve_bytes),
        }
    }

    /// Attaches the session [`crate::TimeZone`] for `TIMESTAMPTZ` casts (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn with_time_zone(mut self, tz: &'a crate::TimeZone) -> Self {
        self.time_zone = tz;
        self
    }

    /// Attaches a catalog enum lookup for `ENUM` / `ENUM[]` casts (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn with_enum_lookup(mut self, lookup: crate::ctx::EnumLookup<'a>) -> Self {
        self.enum_lookup = Some(lookup);
        self
    }

    #[inline]
    fn check_cancel(&mut self) -> Result<()> {
        match self.check_cancel.as_mut() {
            Some(f) => f(),
            None => Ok(()),
        }
    }

    #[inline]
    fn reserve(&mut self, bytes: usize) -> Result<()> {
        if bytes > 0
            && let Some(f) = self.reserve_bytes.as_mut()
        {
            f(bytes)?;
        }
        Ok(())
    }

    fn with_hook_pair<T>(
        &mut self,
        f: impl FnOnce(&mut dyn FnMut() -> Result<()>, &mut dyn FnMut(usize) -> Result<()>) -> Result<T>,
    ) -> Result<T> {
        let mut noop_cancel = || Ok(());
        let mut noop_reserve = |_b: usize| Ok(());
        let cancel_hook: &mut dyn FnMut() -> Result<()> = match self.check_cancel.as_deref_mut() {
            Some(cb) => cb,
            None => &mut noop_cancel,
        };
        let reserve_hook: &mut dyn FnMut(usize) -> Result<()> =
            match self.reserve_bytes.as_deref_mut() {
                Some(rb) => rb,
                None => &mut noop_reserve,
            };
        f(cancel_hook, reserve_hook)
    }
}

/// Single canonical SQL cast registry handling scalar conversions, type bounds, unbounded
/// `NUMERIC`, and recursive `ARRAY` element casts.
pub struct CastRegistry;

impl CastRegistry {
    /// Casts `value` to `target` using canonical PostgreSQL-aligned rules.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`], [`Error::InvalidValue`], [`Error::NumericOverflow`],
    /// [`Error::MemoryBudgetExceeded`], or [`Error::QueryCancelled`].
    pub fn cast(value: Value, target: &CastTarget, ctx: &mut CastContext<'_>) -> Result<Value> {
        if value == Value::Null {
            return Ok(Value::Null);
        }
        match target {
            CastTarget::Scalar {
                data_type: DataType::Array(elem),
                ..
            } => Self::cast_array(value, &CastTarget::scalar(elem.to_data_type()), ctx),
            CastTarget::Scalar { data_type, bound } => {
                if matches!(value, Value::Uuid(_))
                    && *data_type == DataType::Text
                    && bound.is_some()
                {
                    return Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::DatatypeMismatch,
                        message: "cannot cast type uuid to character varying/character".to_owned(),
                    });
                }
                let casted = Self::cast_scalar_with_enums(
                    value,
                    *data_type,
                    ctx.time_zone,
                    ctx.enum_lookup,
                )?;
                if let Some(b) = bound {
                    b.enforce_cast(casted)
                } else {
                    Ok(casted)
                }
            }
            CastTarget::UnboundedNumeric => value.cast_unbounded_numeric(),
            CastTarget::Array(elem_target) => Self::cast_array(value, elem_target, ctx),
        }
    }

    /// Casts a non-NULL scalar `value` to `target` [`DataType`] in UTC.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`], [`Error::InvalidValue`], or [`Error::NumericOverflow`].
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn cast_scalar(v: Value, target: DataType) -> Result<Value> {
        Self::cast_scalar_with_enums(v, target, &crate::TimeZone::UTC, None)
    }

    /// Casts a non-NULL scalar `value` to `target` [`DataType`] using `tz` for `TIMESTAMPTZ`
    /// conversions (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`], [`Error::InvalidValue`], or [`Error::NumericOverflow`].
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn cast_scalar_in_tz(v: Value, target: DataType, tz: &crate::TimeZone) -> Result<Value> {
        Self::cast_scalar_with_enums(v, target, tz, None)
    }

    /// Casts a non-NULL scalar `value` to `target` [`DataType`] using `tz` and an optional catalog
    /// enum lookup (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`], [`Error::InvalidValue`], or [`Error::NumericOverflow`].
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn cast_scalar_with_enums(
        v: Value,
        target: DataType,
        tz: &crate::TimeZone,
        enums: Option<crate::ctx::EnumLookup<'_>>,
    ) -> Result<Value> {
        if v == Value::Null {
            return Ok(Value::Null);
        }
        if let Some(res) = v.try_cast_special_in_tz(target, tz) {
            return res;
        }
        match target {
            DataType::Text => match v {
                Value::Text(s) => Ok(Value::Text(s)),
                other => {
                    let formatted = match enums {
                        Some(lookup) => other.format_text_with_enums(tz, lookup),
                        None => other.format_text_in_tz(tz),
                    };
                    match formatted {
                        Some(s) => Ok(Value::text(&s)),
                        None => Err(invalid_cast(&other, "Text")),
                    }
                }
            },
            DataType::Int16 => match v {
                Value::Int16(n) => Ok(Value::Int16(n)),
                Value::Int32(n) => i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow),
                Value::Int64(n) => i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow),
                Value::Bool(b) => Ok(Value::Int16(i16::from(b))),
                Value::Float32(f) => round_f64_to_i16(f64::from(f.get())),
                Value::Float64(f) => round_f64_to_i16(f.get()),
                Value::Text(s) => DataType::parse_pg_int(&s).and_then(|n| {
                    i16::try_from(n)
                        .map(Value::Int16)
                        .map_err(|_| Error::NumericOverflow)
                }),
                Value::Json(j) => match json_to_scalar(&j)? {
                    Some(Value::Null) => Ok(Value::Null),
                    Some(Value::Int64(n)) => i16::try_from(n)
                        .map(Value::Int16)
                        .map_err(|_| Error::NumericOverflow),
                    Some(Value::Text(s)) => DataType::parse_pg_int(&s).and_then(|n| {
                        i16::try_from(n)
                            .map(Value::Int16)
                            .map_err(|_| Error::NumericOverflow)
                    }),
                    _ => Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("cannot CAST JSON {} to SMALLINT", j.as_str()),
                    }),
                },
                other => Err(invalid_cast(&other, "SMALLINT")),
            },
            DataType::Int32 => match v {
                Value::Int16(n) => Ok(Value::Int32(i32::from(n))),
                Value::Int32(n) => Ok(Value::Int32(n)),
                Value::Int64(n) => i32::try_from(n)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow),
                Value::Bool(b) => Ok(Value::Int32(i32::from(b))),
                Value::Float32(f) => round_f64_to_i32(f64::from(f.get())),
                Value::Float64(f) => round_f64_to_i32(f.get()),
                Value::Text(s) => DataType::parse_pg_int(&s).and_then(|n| {
                    i32::try_from(n)
                        .map(Value::Int32)
                        .map_err(|_| Error::NumericOverflow)
                }),
                Value::Json(j) => match json_to_scalar(&j)? {
                    Some(Value::Null) => Ok(Value::Null),
                    Some(Value::Int64(n)) => i32::try_from(n)
                        .map(Value::Int32)
                        .map_err(|_| Error::NumericOverflow),
                    Some(Value::Text(s)) => DataType::parse_pg_int(&s).and_then(|n| {
                        i32::try_from(n)
                            .map(Value::Int32)
                            .map_err(|_| Error::NumericOverflow)
                    }),
                    _ => Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("cannot CAST JSON {} to INT", j.as_str()),
                    }),
                },
                other => Err(invalid_cast(&other, "INT")),
            },
            DataType::Int64 => match v {
                Value::Int16(n) => Ok(Value::Int64(i64::from(n))),
                Value::Int32(n) => Ok(Value::Int64(i64::from(n))),
                Value::Int64(n) => Ok(Value::Int64(n)),
                Value::Bool(b) => Ok(Value::Int64(i64::from(b))),
                Value::Float32(f) => round_f64_to_i64(f64::from(f.get())),
                Value::Float64(f) => round_f64_to_i64(f.get()),
                Value::Text(s) => DataType::parse_pg_int(&s).map(Value::Int64),
                Value::Json(j) => match json_to_scalar(&j)? {
                    Some(Value::Null) => Ok(Value::Null),
                    Some(Value::Int64(n)) => Ok(Value::Int64(n)),
                    Some(Value::Text(s)) => DataType::parse_pg_int(&s).map(Value::Int64),
                    _ => Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("cannot CAST JSON {} to BIGINT", j.as_str()),
                    }),
                },
                other => Err(invalid_cast(&other, "BIGINT")),
            },
            DataType::Float32 => match v {
                Value::Float32(f) => Ok(Value::Float32(f)),
                Value::Float64(f) => {
                    let x = f.get();
                    let y = x as f32;
                    if x.is_finite() && !y.is_finite() {
                        return Err(Error::NumericOverflow);
                    }
                    Ok(Value::float32(y))
                }
                Value::Int16(n) => Ok(Value::float32(f32::from(n))),
                Value::Int32(n) => Ok(Value::float32(n as f32)),
                Value::Int64(n) => Ok(Value::float32(n as f32)),
                Value::Text(s) => DataType::parse_pg_float32(&s).map(Value::float32),
                Value::Json(j) => match json_to_scalar(&j)? {
                    Some(Value::Null) => Ok(Value::Null),
                    Some(Value::Int64(n)) => Ok(Value::float32(n as f32)),
                    Some(Value::Float64(f)) => {
                        let x = f.get();
                        let y = x as f32;
                        if x.is_finite() && !y.is_finite() {
                            return Err(Error::NumericOverflow);
                        }
                        Ok(Value::float32(y))
                    }
                    Some(Value::Text(s)) => DataType::parse_pg_float32(&s).map(Value::float32),
                    _ => Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("cannot CAST JSON {} to REAL", j.as_str()),
                    }),
                },
                other => Err(invalid_cast(&other, "REAL")),
            },
            DataType::Float64 => match v {
                Value::Float64(f) => Ok(Value::Float64(f)),
                Value::Float32(f) => Ok(Value::float(f64::from(f.get()))),
                Value::Int16(n) => Ok(Value::float(f64::from(n))),
                Value::Int32(n) => Ok(Value::float(f64::from(n))),
                Value::Int64(n) => Ok(Value::float(n as f64)),
                Value::Text(s) => DataType::parse_pg_float(&s).map(Value::float),
                Value::Json(j) => match json_to_scalar(&j)? {
                    Some(Value::Null) => Ok(Value::Null),
                    Some(Value::Int64(n)) => Ok(Value::float(n as f64)),
                    Some(Value::Float64(f)) => Ok(Value::Float64(f)),
                    Some(Value::Text(s)) => DataType::parse_pg_float(&s).map(Value::float),
                    _ => Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("cannot CAST JSON {} to FLOAT", j.as_str()),
                    }),
                },
                other => Err(invalid_cast(&other, "FLOAT")),
            },
            DataType::Bool => match v {
                Value::Bool(b) => Ok(Value::Bool(b)),
                Value::Int16(n) => Ok(Value::Bool(n != 0)),
                Value::Int32(n) => Ok(Value::Bool(n != 0)),
                Value::Int64(n) => Ok(Value::Bool(n != 0)),
                Value::Text(s) => DataType::parse_pg_bool(&s).map(Value::Bool),
                Value::Json(j) => match json_to_scalar(&j)? {
                    Some(Value::Null) => Ok(Value::Null),
                    Some(Value::Bool(b)) => Ok(Value::Bool(b)),
                    _ => Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("cannot CAST JSON {} to BOOL", j.as_str()),
                    }),
                },
                other => Err(invalid_cast(&other, "BOOL")),
            },
            DataType::Json => match v {
                Value::Json(j) => Ok(Value::Json(j)),
                Value::Text(s) => Ok(Value::Json(Json::parse(&s)?)),
                Value::Int16(n) => Ok(Value::Json(Json::parse(&n.to_string())?)),
                Value::Int32(n) => Ok(Value::Json(Json::parse(&n.to_string())?)),
                Value::Int64(n) => Ok(Value::Json(Json::parse(&n.to_string())?)),
                Value::Float32(f) => Ok(Value::Json(Json::parse(&f.get().to_string())?)),
                Value::Float64(f) => Ok(Value::Json(Json::parse(&f.get().to_string())?)),
                Value::Bool(b) => Ok(Value::Json(Json::parse(if b { "true" } else { "false" })?)),
                other => Err(invalid_cast(&other, "JSON")),
            },
            DataType::Bytes => match v {
                Value::Bytes(b) => Ok(Value::Bytes(b)),
                Value::Text(s) => DataType::parse_pg_bytea(&s),
                other => Err(invalid_cast(&other, "BLOB")),
            },
            DataType::Uuid => match v {
                Value::Uuid(b) => Ok(Value::Uuid(b)),
                Value::Text(s) => crate::types::parse_uuid_bytes(s.trim()).map(Value::Uuid),
                other => Err(invalid_cast(&other, "UUID")),
            },
            DataType::Enum(id) => match v {
                Value::Enum(ev) if ev.type_id == id => Ok(v),
                Value::Text(s) => {
                    let def =
                        enums
                            .and_then(|lookup| lookup(id))
                            .ok_or_else(|| Error::InvalidValue {
                                message: format!("unknown enum type id {}", id.get()),
                            })?;
                    def.parse_value(&s)
                }
                other => Err(invalid_cast(&other, "enum")),
            },
            DataType::Array(elem) => {
                let target = CastTarget::scalar(elem.to_data_type());
                let mut ctx = CastContext::unbounded().with_time_zone(tz);
                if let Some(lookup) = enums {
                    ctx = ctx.with_enum_lookup(lookup);
                }
                Self::cast_array(v, &target, &mut ctx)
            }
            other_ty => match v {
                Value::Text(s) => other_ty.parse_assignment_value_in_tz(s.trim(), tz),
                other if other_ty.admits(&other) => Ok(other),
                other => Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!(
                        "cannot CAST {:?} to {other_ty:?}",
                        DataType::of_literal(&other)
                    ),
                }),
            },
        }
    }

    fn cast_array(v: Value, elem_target: &CastTarget, ctx: &mut CastContext<'_>) -> Result<Value> {
        let mut leaf_target = elem_target;
        while let CastTarget::Array(inner) = leaf_target {
            leaf_target = inner.as_ref();
        }
        let elem_dt = leaf_target.output_data_type();
        let elem_type = crate::types::ArrayElemType::from_data_type(elem_dt).ok_or_else(|| {
            Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!("unsupported array element type {elem_dt:?}"),
            }
        })?;
        ctx.check_cancel()?;
        enum ArraySource {
            Values(Vec<Value>),
            Text(Vec<Option<String>>),
        }
        let (dims, lbounds, source) = match v {
            Value::Array(arr) => {
                let vals = ctx.with_hook_pair(|c, r| arr.decode_values_with_hooks(c, r))?;
                (arr.dims(), arr.lbounds(), ArraySource::Values(vals))
            }
            Value::Text(raw) => {
                let parsed =
                    ctx.with_hook_pair(|c, r| crate::array::parse_pg_array_with_hooks(&raw, c, r))?;
                (
                    parsed.dims,
                    parsed.lower_bounds,
                    ArraySource::Text(parsed.elems),
                )
            }
            other => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!("cannot CAST {:?} to array", DataType::of_literal(&other)),
                });
            }
        };
        let (casted_vals, out_payload_bytes) = match source {
            ArraySource::Values(vals) => {
                Self::cast_array_elems(vals.into_iter(), dims.len(), leaf_target, ctx)?
            }
            ArraySource::Text(elems) => Self::cast_array_elems(
                elems
                    .into_iter()
                    .map(|e| e.map_or(Value::Null, |s| Value::Text(s.into()))),
                dims.len(),
                leaf_target,
                ctx,
            )?,
        };
        let out_est = 8usize
            .saturating_add(8usize.saturating_mul(dims.len()))
            .saturating_add(casted_vals.len().div_ceil(8))
            .saturating_add(casted_vals.len().saturating_mul(4))
            .saturating_add(out_payload_bytes);
        ctx.reserve(out_est)?;
        let out =
            crate::array_val::ArrayVal::from_values(elem_type, &dims, &lbounds, &casted_vals)?;
        if out.byte_len() > out_est {
            ctx.reserve(out.byte_len() - out_est)?;
        }
        if out.byte_len() > ctx.max_string_bytes {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "ARRAY result exceeds maximum allowed string size ({} bytes)",
                    ctx.max_string_bytes
                ),
            });
        }
        Ok(Value::Array(out))
    }

    fn cast_array_elems(
        iter: impl ExactSizeIterator<Item = Value>,
        ndims: usize,
        leaf_target: &CastTarget,
        ctx: &mut CastContext<'_>,
    ) -> Result<(Vec<Value>, usize)> {
        let mut total_bytes = 4 + 8 * ndims;
        let mut payload_bytes = 0usize;
        let mut casted_vals = Vec::with_capacity(iter.len().min(4096));
        for (idx, item) in iter.enumerate() {
            if (idx & 0xff) == 0 {
                ctx.check_cancel()?;
            }
            let casted = if matches!(item, Value::Null) {
                Value::Null
            } else {
                Self::cast(item, leaf_target, ctx)?
            };
            let added = crate::query_memory::value_bytes(&casted);
            payload_bytes = payload_bytes.saturating_add(casted.heap_bytes());
            total_bytes = total_bytes.saturating_add(added);
            if total_bytes > ctx.max_string_bytes {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!(
                        "ARRAY result exceeds maximum allowed string size ({} bytes)",
                        ctx.max_string_bytes
                    ),
                });
            }
            ctx.reserve(added)?;
            casted_vals.push(casted);
        }
        Ok((casted_vals, payload_bytes))
    }
}

#[allow(clippy::cast_possible_truncation)]
fn round_f64_to_i16(x: f64) -> Result<Value> {
    let r = crate::f64_math::round_ties_even(x);
    if !r.is_finite() || r < f64::from(i16::MIN) || r > f64::from(i16::MAX) {
        return Err(Error::NumericOverflow);
    }
    Ok(Value::Int16(r as i16))
}

#[allow(clippy::cast_possible_truncation)]
fn round_f64_to_i32(x: f64) -> Result<Value> {
    let r = crate::f64_math::round_ties_even(x);
    if !r.is_finite() || r < f64::from(i32::MIN) || r > f64::from(i32::MAX) {
        return Err(Error::NumericOverflow);
    }
    Ok(Value::Int32(r as i32))
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn round_f64_to_i64(x: f64) -> Result<Value> {
    let r = crate::f64_math::round_ties_even(x);
    if !r.is_finite() || r < (i64::MIN as f64) || r >= 9_223_372_036_854_775_808.0 {
        return Err(Error::NumericOverflow);
    }
    Ok(Value::Int64(r as i64))
}

fn invalid_cast(v: &Value, target: &str) -> Error {
    Error::InvalidQuery {
        kind: crate::QueryErrorKind::Syntax,
        message: format!("cannot CAST {:?} to {target}", DataType::of_literal(v)),
    }
}

/// Formats one element of a PostgreSQL array text literal (`NULL`, bare token, or double-quoted
/// escaped string).
#[must_use]
pub fn format_pg_array_element(val: Option<&str>) -> String {
    let Some(s) = val else {
        return "NULL".to_owned();
    };
    let needs_quote = s.is_empty()
        || s.eq_ignore_ascii_case("null")
        || s.chars()
            .any(|c| matches!(c, ',' | '{' | '}' | '"' | '\\') || c.is_whitespace());
    if !needs_quote {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Parses a PostgreSQL array literal (`{...}`), preserving commas, escaped quotes/backslashes,
/// distinguishing unquoted `NULL` (`None`) from quoted `"NULL"` (`Some("NULL")`), and supporting
/// nested brace-delimited sub-arrays when `allow_nested` is `true`.
///
/// Non-brace strings fall back to whitespace splitting for `int2vector` (`pg_index.indkey`) when
/// `!allow_nested`.
///
/// # Errors
///
/// Returns [`Error::InvalidValue`] on malformed array syntax, or propagates cancellation / memory
/// budget errors from `ctx`.
pub fn parse_pg_array_elements(
    raw: &str,
    allow_nested: bool,
    ctx: &mut CastContext<'_>,
) -> Result<Vec<Option<String>>> {
    const ELEM_BASE_BYTES: usize = core::mem::size_of::<Option<String>>() + 32;
    let malformed = || {
        let preview: String = raw.chars().take(64).collect();
        Error::InvalidValue {
            message: format!("malformed array literal: {preview:?}"),
        }
    };
    ctx.check_cancel()?;
    let mut pending_bytes = 0usize;
    let mut charge_elem = |extra: usize, ctx: &mut CastContext<'_>| -> Result<()> {
        pending_bytes = pending_bytes.saturating_add(ELEM_BASE_BYTES.saturating_add(extra));
        if pending_bytes >= 4096 {
            ctx.reserve(pending_bytes)?;
            pending_bytes = 0;
        }
        Ok(())
    };
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        if allow_nested {
            return Err(malformed());
        }
        let mut elems = Vec::new();
        for (idx, s) in trimmed.split_whitespace().enumerate() {
            if (idx & 0xff) == 0 {
                ctx.check_cancel()?;
            }
            charge_elem(s.len(), ctx)?;
            elems.push(Some(s.to_owned()));
        }
        if pending_bytes > 0 {
            ctx.reserve(pending_bytes)?;
        }
        return Ok(elems);
    }
    if !trimmed.ends_with('}') {
        return Err(malformed());
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut elems = Vec::new();
    let mut chars = inner.chars().peekable();
    let mut elem_idx = 0usize;
    loop {
        if (elem_idx & 0xff) == 0 {
            ctx.check_cancel()?;
        }
        elem_idx = elem_idx.wrapping_add(1);
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        match chars.peek() {
            Some('{') if allow_nested => {
                let mut buf = String::new();
                let mut depth = 0usize;
                let mut in_quotes = false;
                let mut steps = 0usize;
                while let Some(c) = chars.next() {
                    steps = steps.wrapping_add(1);
                    if (steps & 0x3ff) == 0 {
                        ctx.check_cancel()?;
                    }
                    buf.push(c);
                    if in_quotes {
                        if c == '\\' {
                            let Some(esc) = chars.next() else {
                                return Err(malformed());
                            };
                            buf.push(esc);
                        } else if c == '"' {
                            in_quotes = false;
                        }
                    } else if c == '"' {
                        in_quotes = true;
                    } else if c == '{' {
                        depth += 1;
                    } else if c == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                if depth != 0 || in_quotes {
                    return Err(malformed());
                }
                charge_elem(buf.len(), ctx)?;
                elems.push(Some(buf));
                while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
                    chars.next();
                }
                match chars.next() {
                    Some(',') => continue,
                    None => break,
                    Some(_) => return Err(malformed()),
                }
            }
            Some('"') => {
                chars.next();
                let mut buf = String::new();
                let mut closed = false;
                let mut steps = 0usize;
                while let Some(c) = chars.next() {
                    steps = steps.wrapping_add(1);
                    if (steps & 0x3ff) == 0 {
                        ctx.check_cancel()?;
                    }
                    if c == '\\' {
                        let Some(esc) = chars.next() else {
                            return Err(malformed());
                        };
                        buf.push(esc);
                    } else if c == '"' {
                        closed = true;
                        break;
                    } else {
                        buf.push(c);
                    }
                }
                if !closed {
                    return Err(malformed());
                }
                charge_elem(buf.len(), ctx)?;
                elems.push(Some(buf));
                while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
                    chars.next();
                }
                match chars.next() {
                    Some(',') => continue,
                    None => break,
                    Some(_) => return Err(malformed()),
                }
            }
            Some(',') | None => return Err(malformed()),
            Some(_) => {
                let mut buf = String::new();
                let mut saw_comma = false;
                let mut steps = 0usize;
                while let Some(c) = chars.next() {
                    steps = steps.wrapping_add(1);
                    if (steps & 0x3ff) == 0 {
                        ctx.check_cancel()?;
                    }
                    if c == ',' {
                        saw_comma = true;
                        break;
                    }
                    if c == '\\' {
                        let Some(esc) = chars.next() else {
                            return Err(malformed());
                        };
                        buf.push(esc);
                    } else if c == '{' || c == '}' || c == '"' {
                        return Err(malformed());
                    } else {
                        buf.push(c);
                    }
                }
                let tok = buf.trim();
                if tok.is_empty() {
                    return Err(malformed());
                }
                if tok.eq_ignore_ascii_case("null") {
                    charge_elem(0, ctx)?;
                    elems.push(None);
                } else {
                    charge_elem(tok.len(), ctx)?;
                    elems.push(Some(tok.to_owned()));
                }
                if saw_comma {
                    continue;
                }
                break;
            }
        }
    }
    if pending_bytes > 0 {
        ctx.reserve(pending_bytes)?;
    }
    Ok(elems)
}

#[cfg(test)]
mod tests {
    use crate::hash::FxSet;

    use super::*;
    use crate::types::{Date, Decimal};

    #[test]
    fn sql_set_key_unifies_numeric_neg_zero_nan_and_date_timestamp() {
        let mut set: FxSet<SqlSetKey> = FxSet::new();
        assert!(set.insert(SqlSetKey(Value::Int64(1))));
        assert!(!set.insert(SqlSetKey(Value::float(1.0))));
        assert!(!set.insert(SqlSetKey(Value::Decimal(Decimal::new(100, 2).unwrap()))));
        assert!(set.insert(SqlSetKey(Value::float(-0.0))));
        assert!(!set.insert(SqlSetKey(Value::float(0.0))));
        assert!(!set.insert(SqlSetKey(Value::Int64(0))));
        assert!(set.insert(SqlSetKey(Value::float(f64::NAN))));
        assert!(!set.insert(SqlSetKey(Value::float(f64::NAN))));
        let d = Date::from_ymd(2024, 1, 1).unwrap();
        assert!(set.insert(SqlSetKey(Value::Date(d))));
        assert!(!set.insert(SqlSetKey(Value::Timestamp(d.to_timestamp_micros()))));
        assert!(set.insert(SqlSetKey(Value::Null)));
        assert!(!set.insert(SqlSetKey(Value::Null)));
    }

    #[test]
    fn sql_cmp_mixed_nan_follows_pg_total_order_across_numeric_types() {
        use core::cmp::Ordering;
        let nan = Value::float(f64::NAN);
        let dec = Value::Decimal(Decimal::new(123, 2).unwrap());
        assert_eq!(dec.sql_cmp_mixed(&nan).unwrap(), Some(Ordering::Less));
        assert_eq!(nan.sql_cmp_mixed(&dec).unwrap(), Some(Ordering::Greater));
        assert_eq!(
            Value::Int64(1).sql_cmp_mixed(&nan).unwrap(),
            Some(Ordering::Less)
        );
        assert_eq!(
            nan.sql_cmp_mixed(&Value::Int64(1)).unwrap(),
            Some(Ordering::Greater)
        );
        assert_eq!(nan.sql_cmp_mixed(&nan).unwrap(), Some(Ordering::Equal));
        assert_eq!(Value::Null.sql_cmp_mixed(&nan).unwrap(), None);
    }

    #[test]
    fn f64_rounding_i64_range_brackets_exact_and_large_integers() {
        assert_eq!(f64_rounding_i64_range(F64::new(42.0)), Some((42, 42)));
        assert_eq!(f64_rounding_i64_range(F64::new(-0.0)), Some((0, 0)));
        assert_eq!(f64_rounding_i64_range(F64::new(1.5)), None);
        assert_eq!(f64_rounding_i64_range(F64::new(f64::NAN)), None);
        assert_eq!(f64_rounding_i64_range(F64::new(f64::INFINITY)), None);

        let big = F64::new(i64::MAX as f64);
        let (lo, hi) = f64_rounding_i64_range(big).unwrap();
        assert!(lo < hi && hi == i64::MAX);
        assert!(i64_rounds_to_f64(i64::MAX, big));

        let min_f = F64::new(i64::MIN as f64);
        let (lo_min, hi_min) = f64_rounding_i64_range(min_f).unwrap();
        assert_eq!(lo_min, i64::MIN);
        assert!(hi_min > lo_min);
        assert!(i64_rounds_to_f64(i64::MIN, min_f));
    }

    #[test]
    fn binary_type_coercer_and_select_common_type_follow_pg_lattice() {
        let dec2 = DataType::decimal(10, 2).unwrap();
        let dec5 = DataType::decimal(12, 5).unwrap();
        assert_eq!(
            select_common_type([None, Some(DataType::Int64), Some(dec2)], "CASE").unwrap(),
            Some(DataType::decimal(38, 2).unwrap())
        );
        assert_eq!(
            select_common_type([Some(dec2), Some(dec5)], "UNION").unwrap(),
            Some(DataType::decimal(18, 5).unwrap())
        );
        assert_eq!(
            select_common_type([Some(DataType::Int64), Some(DataType::Float64)], "COALESCE")
                .unwrap(),
            Some(DataType::Float64)
        );
        assert_eq!(
            select_common_type([Some(DataType::Date), Some(DataType::Timestamp)], "CASE").unwrap(),
            Some(DataType::Timestamp)
        );
        assert!(select_common_type([Some(DataType::Int64), Some(DataType::Text)], "CASE").is_err());
        assert_eq!(
            BinaryTypeCoercer::nullif_type(Some(DataType::Int64), Some(DataType::Float64)),
            Some(DataType::Int64)
        );
    }

    #[test]
    fn cast_registry_handles_scalars_bounds_numeric_and_recursive_arrays() {
        let mut ctx = CastContext::unbounded();
        // Scalar + bound
        let target_v2 =
            CastTarget::scalar_bounded(DataType::Text, Some(ColumnTypeBound::Varchar(2)));
        assert_eq!(
            CastRegistry::cast(Value::text("hello"), &target_v2, &mut ctx).unwrap(),
            Value::text("he")
        );
        // Bare NUMERIC
        assert_eq!(
            CastRegistry::cast(
                Value::text("12.340"),
                &CastTarget::UnboundedNumeric,
                &mut ctx
            )
            .unwrap(),
            Value::Decimal(Decimal::new(12340, 3).unwrap())
        );
        // 1D INT[] with NULL
        let int_arr = CastTarget::array(CastTarget::scalar(DataType::Int64));
        assert_eq!(
            CastRegistry::cast(Value::text("{1, NULL, \"42\"}"), &int_arr, &mut ctx)
                .unwrap()
                .pg_text()
                .as_deref(),
            Some("{1,NULL,42}")
        );
        // 1D NUMERIC[]
        let num_arr = CastTarget::array(CastTarget::UnboundedNumeric);
        assert_eq!(
            CastRegistry::cast(Value::text("{1.5, 2.25, NULL}"), &num_arr, &mut ctx)
                .unwrap()
                .pg_text()
                .as_deref(),
            Some("{1.5,2.25,NULL}")
        );
        // 2D INT[][] recursive cast
        let int_2d = CastTarget::scalar(DataType::Int64).with_array_dims(2);
        assert_eq!(
            CastRegistry::cast(Value::text("{{1, 2}, {3, NULL}}"), &int_2d, &mut ctx)
                .unwrap()
                .pg_text()
                .as_deref(),
            Some("{{1,2},{3,NULL}}")
        );
        // Output string-size cap enforced
        let mut cancel = || Ok(());
        let mut reserve = |_: usize| Ok(());
        let mut tight = CastContext::with_hooks(6, &mut cancel, &mut reserve);
        assert!(CastRegistry::cast(Value::text("{100,200,300}"), &int_arr, &mut tight).is_err());

        // Decoding an existing ArrayVal charges bytes via CastContext::reserve_bytes before casting.
        let src_arr = Value::Array(
            crate::array_val::ArrayVal::from_values(
                crate::types::ArrayElemType::Int64,
                &[10],
                &[1],
                &vec![Value::Int64(42); 10],
            )
            .unwrap(),
        );
        let mut charged = 0usize;
        let mut cancel_ok = || Ok(());
        let mut reject_small = |bytes: usize| {
            charged += bytes;
            if charged > 64 {
                Err(Error::MemoryBudgetExceeded {
                    used: charged,
                    budget: 64,
                })
            } else {
                Ok(())
            }
        };
        let mut budget_ctx = CastContext::with_hooks(1024, &mut cancel_ok, &mut reject_small);
        assert!(matches!(
            CastRegistry::cast(src_arr, &int_arr, &mut budget_ctx),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(charged > 64);
    }

    #[test]
    fn cast_text_to_text_array_meters_parse_and_polls_cancel() {
        let mut raw = String::from("{");
        for i in 0..600usize {
            if i > 0 {
                raw.push(',');
            }
            raw.push_str("item-payload-abcdefghij");
        }
        raw.push('}');
        let text_arr = CastTarget::array(CastTarget::scalar(DataType::Text));

        // 1. Tight memory budget rejects during parse_pg_array_with_hooks before materializing.
        let mut charged = 0usize;
        let mut cancel_ok = || Ok(());
        let mut tight_budget = |bytes: usize| {
            charged += bytes;
            if charged > 2_048 {
                Err(Error::MemoryBudgetExceeded {
                    used: charged,
                    budget: 2_048,
                })
            } else {
                Ok(())
            }
        };
        let mut ctx = CastContext::with_hooks(1 << 20, &mut cancel_ok, &mut tight_budget);
        assert!(matches!(
            CastRegistry::cast(Value::text(&raw), &text_arr, &mut ctx),
            Err(Error::MemoryBudgetExceeded { budget: 2_048, .. })
        ));
        assert!(
            charged > 2_048 && charged < raw.len(),
            "parse must fail early once budget exceeded, charged={charged}, raw={}",
            raw.len()
        );

        // 2. Cooperative cancellation fires mid-parse on the 256-element cadence.
        let mut polls = 0usize;
        let mut cancel_after_three = || {
            polls += 1;
            if polls >= 3 {
                Err(Error::cancelled(crate::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        };
        let mut allow_all = |_bytes: usize| Ok(());
        let mut cancel_ctx =
            CastContext::with_hooks(1 << 20, &mut cancel_after_three, &mut allow_all);
        assert!(matches!(
            CastRegistry::cast(Value::text(&raw), &text_arr, &mut cancel_ctx),
            Err(Error::QueryCancelled { .. })
        ));
        assert_eq!(polls, 3);
    }
}
