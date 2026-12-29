//! [`Value`] coercion, numeric arithmetic, rounding, temporal operations, and casting (`ADR-0026`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::value::Value;

use super::avg::{eval_decimal_op, eval_i32_op, round_int};
use super::decimal::MAX_UNITS_U128;
use super::temporal::MICROS_PER_DAY;
use super::{
    ArrayElemType, DataType, Date, Decimal, NumericOp, POW10, TimestampMicros, invalid_value,
};

impl Value {
    /// Coerces `self` to `target` along the numeric promotion lattice (`Int16 -> Int32 -> Int64
    /// -> Decimal -> Float32/Float64`, plus `Decimal` scale widening and `Date -> Timestamp`
    /// midnight promotion; ADR-0026). `Value::Null` and already-admitted values pass through
    /// unchanged.
    ///
    /// # Errors
    ///
    /// Returns `InvalidValue` if `self` cannot be represented as `target` without loss or
    /// overflow.
    #[allow(clippy::cast_precision_loss)]
    pub fn coerce_to_type(self, target: DataType) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
        }
        if let Some(n) = self.as_i64() {
            return match target {
                DataType::Int16 => i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int32 => i32::try_from(n)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int64 => Ok(Value::Int64(n)),
                DataType::Decimal { scale, .. } => {
                    let Some(&factor) = POW10.get(usize::from(scale)) else {
                        return Err(invalid_value(format!("integer {n} overflows {target:?}")));
                    };
                    let scaled = i128::from(n)
                        .checked_mul(factor)
                        .filter(|u| u.unsigned_abs() <= MAX_UNITS_U128)
                        .ok_or_else(|| {
                            invalid_value(format!("integer {n} overflows {target:?}"))
                        })?;
                    let v = Value::Decimal(Decimal::new(scaled, scale)?);
                    if target.admits(&v) {
                        Ok(v)
                    } else {
                        Err(invalid_value(format!("integer {n} overflows {target:?}")))
                    }
                }
                DataType::Float32 => Ok(Value::float32(n as f32)),
                DataType::Float64 => Ok(Value::float(n as f64)),
                other => Err(invalid_value(format!(
                    "cannot coerce {self:?} to {other:?}"
                ))),
            };
        }
        match (self, target) {
            (Value::Decimal(d), DataType::Decimal { scale, .. }) => {
                let rescaled = Value::Decimal(d.rescale(scale)?);
                if target.admits(&rescaled) {
                    Ok(rescaled)
                } else {
                    Err(invalid_value(format!("decimal {d} overflows {target:?}")))
                }
            }
            (Value::Float32(f), DataType::Float64) => Ok(Value::float(f64::from(f.get()))),
            (Value::Decimal(d), DataType::Float32) => {
                let f = d.to_f64() as f32;
                if !f.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(f))
                }
            }
            (Value::Decimal(d), DataType::Float64) => Ok(Value::float(d.to_f64())),
            (Value::Date(d), DataType::Timestamp) => Ok(Value::Timestamp(d.to_timestamp_micros())),
            (Value::Date(d), DataType::Timestamptz) => {
                Ok(Value::Timestamptz(d.to_timestamp_micros()))
            }
            (Value::Timestamp(t), DataType::Timestamptz) => Ok(Value::Timestamptz(t)),
            (Value::Timestamptz(t), DataType::Timestamp) => Ok(Value::Timestamp(t)),
            (other, target) => Err(invalid_value(format!(
                "cannot coerce {other:?} to {target:?}"
            ))),
        }
    }

    /// Coerces numeric values along integer widths, float widths, or to a target `Decimal` /
    /// `Float32` / `Float64` column type during SQL `INSERT`/`UPDATE`/`DEFAULT`, rounding excess
    /// decimal fractional digits half away from zero (`ADR-0026`). Lossy float/decimal-to-integer
    /// conversions and non-numeric values are returned unchanged so normal schema validation
    /// reports `TypeMismatch`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] (`22003`) if a numeric value overflows the target
    /// integer, `Float32`, or `Decimal` range, or [`Error::InvalidValue`] (`22P02`) for
    /// non-finite floats into `Decimal`.
    #[allow(clippy::cast_precision_loss)]
    pub fn coerce_numeric_literal(self, target: DataType) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
        }
        if let Some(n) = self.as_i64() {
            return match target {
                DataType::Int16 => i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int32 => i32::try_from(n)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int64 => Ok(Value::Int64(n)),
                DataType::Float32 => Ok(Value::float32(n as f32)),
                DataType::Float64 => Ok(Value::float(n as f64)),
                DataType::Decimal { precision, scale } => {
                    Decimal::parse_rounded(&n.to_string(), precision, scale).map(Value::Decimal)
                }
                _ => Ok(self),
            };
        }
        match (self, target) {
            (Value::Float32(f), DataType::Float64) => Ok(Value::float(f64::from(f.get()))),
            (Value::Float64(f), DataType::Float32) => {
                let x = f.get();
                let narrowed = x as f32;
                if x.is_finite() && !narrowed.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(narrowed))
                }
            }
            (Value::Float32(f), DataType::Decimal { precision, scale }) => {
                let x = f64::from(f.get());
                if !x.is_finite() {
                    return Err(invalid_value(format!(
                        "cannot coerce non-finite float {} to {target:?}",
                        f.get()
                    )));
                }
                let s = f.get().to_string();
                if s.contains(['e', 'E']) {
                    let fixed = format!("{:.*}", usize::from(scale), x);
                    Decimal::parse_rounded(&fixed, precision, scale).map(Value::Decimal)
                } else {
                    Decimal::parse_rounded(&s, precision, scale).map(Value::Decimal)
                }
            }
            (Value::Float64(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Err(invalid_value(format!(
                        "cannot coerce non-finite float {} to {target:?}",
                        f.get()
                    )));
                }
                let s = f.get().to_string();
                if s.contains(['e', 'E']) {
                    let fixed = format!("{:.*}", usize::from(scale), f.get());
                    Decimal::parse_rounded(&fixed, precision, scale).map(Value::Decimal)
                } else {
                    Decimal::parse_rounded(&s, precision, scale).map(Value::Decimal)
                }
            }
            (Value::Decimal(d), DataType::Decimal { scale, .. }) => {
                let rounded = Value::Decimal(d.round_to_scale(scale)?);
                if target.admits(&rounded) {
                    Ok(rounded)
                } else {
                    Err(Error::NumericOverflow)
                }
            }
            (Value::Decimal(d), DataType::Float32) => {
                let x = d.to_f64();
                let narrowed = x as f32;
                if x.is_finite() && !narrowed.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(narrowed))
                }
            }
            (Value::Decimal(d), DataType::Float64) => Ok(Value::float(d.to_f64())),
            (other, _) => Ok(other),
        }
    }

    /// Single assignment-coercion barrier for `INSERT`, `UPDATE`, `ON CONFLICT`, `DEFAULT`, and
    /// `ALTER TABLE ADD COLUMN` (`ADR-0026`, `ADR-0098`).
    ///
    /// Coerces compatible numeric widths/scales, widens `Date` to `Timestamp`/`Timestamptz`, and
    /// validates/canonicalizes array values (e.g., `ARRAY[1, 2]` assigned to `INT[]`). Never
    /// implicitly parses arbitrary `Text` into `Uuid`, `Date`, `Timestamp`, `Int*`, etc. (untyped
    /// string literals are parsed at bind time before evaluation).
    pub fn coerce_for_assignment(self, target: DataType) -> Result<Value> {
        if self == Value::Null {
            return Ok(self);
        }
        if let (Value::Text(raw), DataType::Array(elem)) = (&self, target) {
            return Ok(Value::Array(crate::array_val::ArrayVal::parse_pg_text(
                elem, raw,
            )?));
        }
        if let (Value::Array(arr), DataType::Array(elem)) = (&self, target) {
            let elem_dt = elem.to_data_type();
            if arr.matches_elem_type(elem) && !matches!(elem, ArrayElemType::Decimal { .. }) {
                return Ok(self);
            }
            let mut coerced = Vec::with_capacity(arr.cardinality());
            for v in arr.iter() {
                coerced.push(v.coerce_for_assignment(elem_dt)?);
            }
            return Ok(Value::Array(crate::array_val::ArrayVal::from_values(
                elem,
                &arr.dims(),
                &arr.lbounds(),
                &coerced,
            )?));
        }
        if target.admits(&self) {
            return Ok(self);
        }
        match (self, target) {
            (Value::Date(d), DataType::Timestamp) => Ok(Value::Timestamp(d.to_timestamp_micros())),
            (Value::Date(d), DataType::Timestamptz) => {
                Ok(Value::Timestamptz(d.to_timestamp_micros()))
            }
            (Value::Timestamp(t), DataType::Timestamptz) => Ok(Value::Timestamptz(t)),
            (Value::Timestamptz(t), DataType::Timestamp) => Ok(Value::Timestamp(t)),
            (other, _) => other.coerce_numeric_literal(target),
        }
    }

    /// Losslessly coerces a comparison literal `self` to a column's `col_dt` so index and
    /// zone-map pushdowns apply directly (`float_col > 0`, `dec_col > 10`, `int_col > 1.0`).
    /// Returns `None` if `self` cannot be represented losslessly as `col_dt` (e.g. `int_col > 1.5`
    /// or `float_col = 2^53 + 1`), signaling that row-level `sql_cmp_mixed` evaluation is needed.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn try_coerce_cmp_literal(&self, col_dt: DataType) -> Option<Value> {
        if *self == Value::Null || col_dt.admits(self) {
            return Some(self.clone());
        }
        if let Some(n) = self.as_i64() {
            return match col_dt {
                DataType::Int16 => i16::try_from(n).ok().map(Value::Int16),
                DataType::Int32 => i32::try_from(n).ok().map(Value::Int32),
                DataType::Int64 => Some(Value::Int64(n)),
                DataType::Float32 => {
                    let f = n as f32;
                    if f.is_finite() && (f as i64) == n && i64::from(f as i32) == n {
                        Some(Value::float32(f))
                    } else {
                        None
                    }
                }
                DataType::Float64 => {
                    let f = n as f64;
                    if (f as i64) == n && n != i64::MAX {
                        Some(Value::float(f))
                    } else {
                        None
                    }
                }
                DataType::Decimal { .. } => Value::Int64(n).coerce_to_type(col_dt).ok(),
                _ => None,
            };
        }
        match (self, col_dt) {
            (Value::Decimal(d), DataType::Decimal { .. }) => {
                Value::Decimal(*d).coerce_to_type(col_dt).ok()
            }
            (Value::Decimal(d), DataType::Int16) => d
                .rescale(0)
                .ok()
                .and_then(|r| i16::try_from(r.units()).ok())
                .map(Value::Int16),
            (Value::Decimal(d), DataType::Int32) => d
                .rescale(0)
                .ok()
                .and_then(|r| i32::try_from(r.units()).ok())
                .map(Value::Int32),
            (Value::Decimal(d), DataType::Int64) => d
                .rescale(0)
                .ok()
                .and_then(|r| i64::try_from(r.units()).ok())
                .map(Value::Int64),
            (Value::Decimal(d), DataType::Float64) => Some(Value::float(d.to_f64())),
            (Value::Date(d), DataType::Timestamp) => {
                Some(Value::Timestamp(d.to_timestamp_micros()))
            }
            (Value::Date(d), DataType::Timestamptz) => {
                Some(Value::Timestamptz(d.to_timestamp_micros()))
            }
            (Value::Timestamp(t), DataType::Timestamptz) => Some(Value::Timestamptz(*t)),
            (Value::Timestamptz(t), DataType::Timestamp) => Some(Value::Timestamp(*t)),
            (Value::Float32(f), DataType::Float64) => Some(Value::float(f64::from(f.get()))),
            (Value::Float64(f), DataType::Float32) => {
                let x = f.get();
                let n = x as f32;
                if (x.is_nan() && n.is_nan()) || (f64::from(n) == x) {
                    Some(Value::float32(n))
                } else {
                    None
                }
            }
            (val, DataType::Int16 | DataType::Int32 | DataType::Int64)
                if val.as_f64().is_some() =>
            {
                let x = val.as_f64().expect("float");
                const MIN_F: f64 = -9_223_372_036_854_775_808.0;
                const MAX_EXCL_F: f64 = 9_223_372_036_854_775_808.0;
                if x.is_finite()
                    && crate::f64_math::fract(x) == 0.0
                    && (MIN_F..MAX_EXCL_F).contains(&x)
                {
                    let i = x as i64;
                    if (i as f64) == x {
                        return match col_dt {
                            DataType::Int16 => i16::try_from(i).ok().map(Value::Int16),
                            DataType::Int32 => i32::try_from(i).ok().map(Value::Int32),
                            DataType::Int64 => Some(Value::Int64(i)),
                            _ => None,
                        };
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Evaluates binary arithmetic (`+`, `-`, `*`, `/`, `%`) across `Int64`, `Float64`, and
    /// `Decimal` with SQL `NULL` propagation and implicit numeric promotion (`Int64 -> Decimal ->
    /// Float64`; ADR-0026).
    ///
    /// # Errors
    ///
    /// Returns [`Error::DivisionByZero`] on division by zero, [`Error::InvalidQuery`] on
    /// non-numeric operands, [`Error::NumericOverflow`] on overflow, or [`Error::InvalidValue`]
    /// for non-finite floats.
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith(op: NumericOp, lhs: Value, rhs: Value) -> Result<Value> {
        Self::eval_numeric_arith_to(op, lhs, rhs, None)
    }

    /// [`Self::eval_numeric_arith`] for an operation whose static type is `result`
    /// ([`DataType::arith_result`]): a decimal value has that type's scale (a quotient is
    /// divided to it, other results are rescaled exactly), as every value of one expression has
    /// one scale (ADR-0026).
    ///
    /// # Errors
    ///
    /// As [`Self::eval_numeric_arith`].
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith_to(
        op: NumericOp,
        lhs: Value,
        rhs: Value,
        result: Option<DataType>,
    ) -> Result<Value> {
        let scale = match result {
            Some(DataType::Decimal { scale, .. }) => Some(scale),
            _ => None,
        };
        if lhs == Value::Null || rhs == Value::Null {
            return Ok(Value::Null);
        }
        let inv = |msg: String| Error::InvalidQuery {
            kind: crate::QueryErrorKind::Syntax,
            message: msg,
        };
        match (lhs, rhs) {
            (Value::Int16(a), Value::Int16(b)) => {
                let res = match op {
                    NumericOp::Add => a.checked_add(b),
                    NumericOp::Sub => a.checked_sub(b),
                    NumericOp::Mul => a.checked_mul(b),
                    NumericOp::Div => {
                        if b == 0 {
                            return Err(Error::DivisionByZero);
                        }
                        a.checked_div(b)
                    }
                    NumericOp::Rem => {
                        if b == 0 {
                            return Err(Error::DivisionByZero);
                        }
                        if a == i16::MIN && b == -1 {
                            Some(0)
                        } else {
                            a.checked_rem(b)
                        }
                    }
                }
                .ok_or(Error::NumericOverflow)?;
                Ok(Value::Int16(res))
            }
            (Value::Int32(a), Value::Int32(b)) => eval_i32_op(op, a, b),
            (Value::Int16(a), Value::Int32(b)) => eval_i32_op(op, i32::from(a), b),
            (Value::Int32(a), Value::Int16(b)) => eval_i32_op(op, a, i32::from(b)),
            (l, r) if l.as_i64().is_some() && r.as_i64().is_some() => {
                let a = l.as_i64().expect("int");
                let b = r.as_i64().expect("int");
                let res = match op {
                    NumericOp::Add => a.checked_add(b),
                    NumericOp::Sub => a.checked_sub(b),
                    NumericOp::Mul => a.checked_mul(b),
                    NumericOp::Div => {
                        if b == 0 {
                            return Err(Error::DivisionByZero);
                        }
                        a.checked_div(b)
                    }
                    NumericOp::Rem => {
                        if b == 0 {
                            return Err(Error::DivisionByZero);
                        }
                        if a == i64::MIN && b == -1 {
                            Some(0)
                        } else {
                            a.checked_rem(b)
                        }
                    }
                }
                .ok_or(Error::NumericOverflow)?;
                Ok(Value::Int64(res))
            }
            (Value::Float32(a), Value::Float32(b)) => {
                let (a, b) = (a.get(), b.get());
                let res = match op {
                    NumericOp::Add => a + b,
                    NumericOp::Sub => a - b,
                    NumericOp::Mul => a * b,
                    NumericOp::Div => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a / b
                    }
                    NumericOp::Rem => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a % b
                    }
                };
                if a.is_finite() && b.is_finite() && !res.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float32(res))
            }
            (Value::Decimal(a), Value::Decimal(b)) => eval_decimal_op(op, a, b, scale),
            (Value::Decimal(a), r) if r.as_i64().is_some() => {
                let b = r.as_i64().expect("int");
                let bd = Decimal::new(i128::from(b), 0).map_err(|_| Error::NumericOverflow)?;
                eval_decimal_op(op, a, bd, scale)
            }
            (l, Value::Decimal(b)) if l.as_i64().is_some() => {
                let a = l.as_i64().expect("int");
                let ad = Decimal::new(i128::from(a), 0).map_err(|_| Error::NumericOverflow)?;
                eval_decimal_op(op, ad, b, scale)
            }
            (l, r) if l.as_numeric_f64().is_some() && r.as_numeric_f64().is_some() => {
                let a = l.as_numeric_f64().expect("numeric");
                let b = r.as_numeric_f64().expect("numeric");
                let res = match op {
                    NumericOp::Add => a + b,
                    NumericOp::Sub => a - b,
                    NumericOp::Mul => a * b,
                    NumericOp::Div => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a / b
                    }
                    NumericOp::Rem => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a % b
                    }
                };
                if a.is_finite() && b.is_finite() && !res.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float(res))
            }
            (l, r) => Err(inv(format!(
                "arithmetic {op:?} requires numeric operands, found {:?} and {:?}",
                DataType::of_literal(&l),
                DataType::of_literal(&r)
            ))),
        }
    }

    /// Evaluates SQL `ROUND(self, digits)` on integer, float (IEEE-754 ties-to-even,
    /// matching PostgreSQL `round(double precision)`), and `Decimal` (half away from zero,
    /// matching PostgreSQL `round(numeric)`) (`ADR-0026`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for non-numeric inputs or [`Error::NumericOverflow`] on
    /// overflow.
    pub fn eval_round(self, digits: i64) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Int16(n) => {
                let r = round_int(i64::from(n), digits)?;
                i16::try_from(r)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow)
            }
            Value::Int32(n) => {
                let r = round_int(i64::from(n), digits)?;
                i32::try_from(r)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow)
            }
            Value::Int64(n) => round_int(n, digits).map(Value::Int64),
            Value::Float32(f) => Value::float(f64::from(f.get())).eval_round(digits),
            Value::Float64(f) => {
                let x = f.get();
                if !x.is_finite() {
                    return Ok(Value::float(x));
                }
                let res = if digits == 0 {
                    crate::f64_math::round_ties_even(x)
                } else if digits > 0 {
                    let pow = i32::try_from(digits.min(308)).unwrap_or(308);
                    let factor = crate::f64_math::pow10_i32(pow);
                    let scaled = x * factor;
                    if scaled.is_finite() {
                        crate::f64_math::round_ties_even(scaled) / factor
                    } else {
                        x
                    }
                } else {
                    let abs_digits = digits.unsigned_abs();
                    if abs_digits > 308 {
                        0.0
                    } else {
                        let factor = crate::f64_math::pow10_i32(abs_digits as i32);
                        if factor.is_finite() {
                            crate::f64_math::round_ties_even(x / factor) * factor
                        } else {
                            0.0
                        }
                    }
                };
                if !res.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float(res))
            }
            Value::Decimal(d) => d.round(digits).map(Value::Decimal),
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "ROUND requires numeric argument, found {:?}",
                    DataType::of_literal(&other)
                ),
            }),
        }
    }

    /// Evaluates SQL `FLOOR(self)` on integer, float, and `Decimal` (`ADR-0026`).
    pub fn eval_floor(self) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Int16(n) => Ok(Value::Int16(n)),
            Value::Int32(n) => Ok(Value::Int32(n)),
            Value::Int64(n) => Ok(Value::Int64(n)),
            Value::Float32(f) => Ok(Value::float(crate::f64_math::floor(f64::from(f.get())))),
            Value::Float64(f) => Ok(Value::float(crate::f64_math::floor(f.get()))),
            Value::Decimal(d) => d.floor().map(Value::Decimal),
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "FLOOR requires numeric argument, found {:?}",
                    DataType::of_literal(&other)
                ),
            }),
        }
    }

    /// Evaluates SQL `CEIL(self)` / `CEILING(self)` on integer, float, and `Decimal`
    /// (`ADR-0026`).
    pub fn eval_ceil(self) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Int16(n) => Ok(Value::Int16(n)),
            Value::Int32(n) => Ok(Value::Int32(n)),
            Value::Int64(n) => Ok(Value::Int64(n)),
            Value::Float32(f) => Ok(Value::float(crate::f64_math::ceil(f64::from(f.get())))),
            Value::Float64(f) => Ok(Value::float(crate::f64_math::ceil(f.get()))),
            Value::Decimal(d) => d.ceil().map(Value::Decimal),
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "CEIL requires numeric argument, found {:?}",
                    DataType::of_literal(&other)
                ),
            }),
        }
    }

    /// Evaluates SQL `DATE_TRUNC(field, self)` on `Timestamp` and `Date` values, returning
    /// `Timestamp` (`Value::Null` propagates; ADR-0026).
    pub fn eval_date_trunc(&self, field: &str) -> Result<Value> {
        let (ts, is_tz) = match self {
            Value::Null => return Ok(Value::Null),
            Value::Timestamp(t) => (*t, false),
            Value::Timestamptz(t) => (*t, true),
            Value::Date(d) => (
                TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?,
                false,
            ),
            other => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!(
                        "DATE_TRUNC requires Date or Timestamp argument, found {:?}",
                        DataType::of_literal(other)
                    ),
                });
            }
        };
        ts.date_trunc(field).map(|t| {
            if is_tz {
                Value::Timestamptz(t)
            } else {
                Value::Timestamp(t)
            }
        })
    }

    /// Evaluates SQL `EXTRACT(field FROM self)` / `DATE_PART(field, self)` on `Timestamp`,
    /// `Timestamptz`, and `Date` values, returning `Float64` (`Value::Null` propagates; ADR-0026).
    pub fn eval_extract(&self, field: &str) -> Result<Value> {
        let ts = match self {
            Value::Null => return Ok(Value::Null),
            Value::Timestamp(t) | Value::Timestamptz(t) => *t,
            Value::Date(d) => TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?,
            other => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!(
                        "EXTRACT/DATE_PART requires Date or Timestamp argument, found {:?}",
                        DataType::of_literal(other)
                    ),
                });
            }
        };
        ts.extract_field(field).map(Value::float)
    }

    /// Builds a UTC `Timestamptz` value from microseconds since Unix epoch (`CURRENT_TIMESTAMP` /
    /// `NOW()`).
    pub fn from_utc_micros(micros: i64) -> Result<Value> {
        TimestampMicros::from_micros(micros).map(Value::Timestamptz)
    }

    /// Builds a UTC `Date` value from microseconds since Unix epoch (`CURRENT_DATE`).
    pub fn date_from_utc_micros(micros: i64) -> Result<Value> {
        let days = micros.div_euclid(MICROS_PER_DAY);
        let days = i32::try_from(days)
            .map_err(|_| invalid_value(format!("UTC date {days} days out of range")))?;
        Date::from_days(days).map(Value::Date)
    }

    /// Casts `self` to an unconstrained PostgreSQL `NUMERIC` (bare `::numeric` / `CAST(x AS NUMERIC)`
    /// without `(precision, scale)`), preserving the input's exact natural scale (`ADR-0026`).
    pub fn cast_unbounded_numeric(&self) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Decimal(d) => Ok(Value::Decimal(*d)),
            Value::Int16(n) => Decimal::new(i128::from(*n), 0).map(Value::Decimal),
            Value::Int32(n) => Decimal::new(i128::from(*n), 0).map(Value::Decimal),
            Value::Int64(n) => Decimal::new(i128::from(*n), 0).map(Value::Decimal),
            Value::Float32(f) => {
                if !f.get().is_finite() {
                    return Err(invalid_value(format!(
                        "cannot cast non-finite float {} to NUMERIC",
                        f.get()
                    )));
                }
                Decimal::parse_untyped(&f.get().to_string()).map(Value::Decimal)
            }
            Value::Float64(f) => {
                if !f.get().is_finite() {
                    return Err(invalid_value(format!(
                        "cannot cast non-finite float {} to NUMERIC",
                        f.get()
                    )));
                }
                Decimal::parse_untyped(&f.get().to_string()).map(Value::Decimal)
            }
            Value::Text(s) => Decimal::parse_untyped(s.trim()).map(Value::Decimal),
            Value::Json(j) => match crate::json::json_to_scalar(j)? {
                Some(Value::Null) => Ok(Value::Null),
                Some(other) => other.cast_unbounded_numeric(),
                None => Err(invalid_value(format!(
                    "cannot cast JSON {} to NUMERIC",
                    j.as_str()
                ))),
            },
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::DatatypeMismatch,
                message: format!("cannot CAST {:?} to NUMERIC", DataType::of_literal(other)),
            }),
        }
    }

    /// Handles `CAST` conversions involving `Decimal`, `Date`, or `Timestamp` (ADR-0026 type
    /// dispatch). Returns `None` when neither source nor target is one of those types.
    pub fn try_cast_special(&self, target: DataType) -> Option<Result<Value>> {
        match (self, target) {
            (Value::Decimal(d), DataType::Int16) => Some(
                d.round(0)
                    .and_then(|r| i16::try_from(r.units()).map_err(|_| Error::NumericOverflow))
                    .map(Value::Int16),
            ),
            (Value::Decimal(d), DataType::Int32) => Some(
                d.round(0)
                    .and_then(|r| i32::try_from(r.units()).map_err(|_| Error::NumericOverflow))
                    .map(Value::Int32),
            ),
            (Value::Decimal(d), DataType::Int64) => Some(
                d.round(0)
                    .and_then(|r| i64::try_from(r.units()).map_err(|_| Error::NumericOverflow))
                    .map(Value::Int64),
            ),
            (Value::Decimal(d), DataType::Float32) => Some({
                let x = d.to_f64();
                let f = x as f32;
                if x.is_finite() && !f.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(f))
                }
            }),
            (Value::Decimal(d), DataType::Float64) => Some(Ok(Value::float(d.to_f64()))),
            (Value::Decimal(d), DataType::Decimal { .. }) => {
                let DataType::Decimal { scale, .. } = target else {
                    unreachable!()
                };
                let res = d.round(i64::from(scale)).and_then(|r| {
                    let r = if r.scale() < scale {
                        r.rescale(scale).map_err(|_| Error::NumericOverflow)?
                    } else {
                        r
                    };
                    let v = Value::Decimal(r);
                    if target.admits(&v) {
                        Ok(v)
                    } else {
                        Err(Error::NumericOverflow)
                    }
                });
                Some(res)
            }
            (val, DataType::Decimal { .. }) if val.as_i64().is_some() => Some(
                Value::Int64(val.as_i64().expect("int"))
                    .coerce_to_type(target)
                    .map_err(|_| Error::NumericOverflow),
            ),
            (Value::Float32(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Some(Err(invalid_value(format!(
                        "cannot cast non-finite float {} to {target:?}",
                        f.get()
                    ))));
                }
                let text = f.get().to_string();
                Some(Decimal::parse_rounded(&text, precision, scale).map(Value::Decimal))
            }
            (Value::Float64(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Some(Err(invalid_value(format!(
                        "cannot cast non-finite float {} to {target:?}",
                        f.get()
                    ))));
                }
                let text = f.get().to_string();
                Some(Decimal::parse_rounded(&text, precision, scale).map(Value::Decimal))
            }
            (Value::Date(d), DataType::Timestamp) => Some(
                TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)
                    .map(Value::Timestamp),
            ),
            (Value::Date(d), DataType::Timestamptz) => Some(
                TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)
                    .map(Value::Timestamptz),
            ),
            (Value::Timestamp(t), DataType::Timestamptz) => Some(Ok(Value::Timestamptz(*t))),
            (Value::Timestamptz(t), DataType::Timestamp) => Some(Ok(Value::Timestamp(*t))),
            (Value::Timestamp(t) | Value::Timestamptz(t), DataType::Date) => {
                let days = t.micros().div_euclid(MICROS_PER_DAY);
                Some(
                    i32::try_from(days)
                        .map_err(|_| invalid_value("timestamp date out of range"))
                        .and_then(Date::from_days)
                        .map(Value::Date),
                )
            }
            _ => None,
        }
    }

    /// Formats a non-null value as PostgreSQL text for the given [`DataType`], preserving
    /// timezone suffixes for `DataType::Timestamptz`.
    pub fn format_text_for(&self, dt: DataType) -> String {
        let mut buf = Vec::new();
        if dt.write_pg_text_value(self, &mut buf) {
            String::from_utf8(buf).unwrap_or_default()
        } else {
            String::new()
        }
    }

    /// The result of an integer `SUM` folded with [`Value::sum_accum`]: an accumulator that
    /// passed `i64` only on the way is back to `Int64`; one still past it is `NumericOverflow`.
    ///
    /// # Errors
    ///
    /// `NumericOverflow` when the total does not fit `i64`.
    pub fn finish_int_sum(self) -> Result<Value> {
        match self {
            Value::Decimal(d) => i64::try_from(d.units())
                .map(Value::Int64)
                .map_err(|_| Error::NumericOverflow),
            other => Ok(other),
        }
    }

    /// Accumulates a non-null numeric value into a running `SUM` accumulator (`ADR-0026` type
    /// dispatch): integers widen to `Int64` (with temporary `Decimal` overflow tracking finished
    /// by [`Self::finish_int_sum`]), `Float32` sums in `Float32`, `Float64` in `Float64`, and
    /// `Decimal` in `Decimal`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for non-numeric inputs or [`Error::NumericOverflow`] on
    /// overflow.
    #[allow(clippy::cast_precision_loss)]
    pub fn sum_accum(acc: Option<Value>, val: &Value) -> Result<Value> {
        let err = |msg: String| Error::InvalidQuery {
            kind: crate::QueryErrorKind::Syntax,
            message: msg,
        };
        match (acc, val) {
            (None, v) if v.as_i64().is_some() => Ok(Value::Int64(v.as_i64().expect("int"))),
            (Some(Value::Int64(a)), v) if v.as_i64().is_some() => {
                let x = v.as_i64().expect("int");
                match a.checked_add(x) {
                    Some(sum) => Ok(Value::Int64(sum)),
                    None => Decimal::new(i128::from(a) + i128::from(x), 0)
                        .map(Value::Decimal)
                        .map_err(|_| Error::NumericOverflow),
                }
            }
            (None, Value::Float32(f)) => Ok(Value::float32(f.get())),
            (Some(Value::Float32(a)), Value::Float32(f)) => Ok(Value::float32(a.get() + f.get())),
            (None, Value::Float64(f)) => Ok(Value::float(f.get())),
            (Some(Value::Float64(a)), Value::Float64(f)) => Ok(Value::float(a.get() + f.get())),
            (None, Value::Decimal(d)) => Ok(Value::Decimal(*d)),
            (Some(Value::Decimal(a)), Value::Decimal(b)) => {
                a.checked_add_mixed(*b).map(Value::Decimal)
            }
            (Some(Value::Decimal(a)), v) if v.as_i64().is_some() => {
                let b = v.as_i64().expect("int");
                Decimal::new(i128::from(b), 0)
                    .map_err(|_| Error::NumericOverflow)
                    .and_then(|bd| a.checked_add_mixed(bd))
                    .map(Value::Decimal)
            }
            (Some(Value::Int64(a)), Value::Decimal(b)) => Decimal::new(i128::from(a), 0)
                .map_err(|_| Error::NumericOverflow)
                .and_then(|ad| ad.checked_add_mixed(*b))
                .map(Value::Decimal),
            (Some(a), b) if a.as_numeric_f64().is_some() && b.as_numeric_f64().is_some() => {
                Ok(Value::float(
                    a.as_numeric_f64().expect("numeric") + b.as_numeric_f64().expect("numeric"),
                ))
            }
            (_, other) => Err(err(format!(
                "SUM requires numeric expression, found {other:?}"
            ))),
        }
    }

    /// Converts a numeric [`Value`] to `f64` for `AVG` and float arithmetic.
    #[allow(clippy::cast_precision_loss)]
    pub fn as_numeric_f64(&self) -> Option<f64> {
        match self {
            Value::Int16(x) => Some(f64::from(*x)),
            Value::Int32(x) => Some(f64::from(*x)),
            Value::Int64(x) => Some(*x as f64),
            Value::Float32(f) => Some(f64::from(f.get())),
            Value::Float64(f) => Some(f.get()),
            Value::Decimal(d) => Some(d.to_f64()),
            _ => None,
        }
    }

    /// Formats a numeric [`Value`] as a JSON number literal, keeping `Decimal` dispatch inside
    /// `types.rs` (ADR-0026).
    pub fn format_json_number(&self) -> Option<String> {
        match self {
            Value::Int16(n) => Some(n.to_string()),
            Value::Int32(n) => Some(n.to_string()),
            Value::Int64(n) => Some(n.to_string()),
            Value::Float32(f) if f.get().is_finite() => Some(f.get().to_string()),
            Value::Float64(f) if f.get().is_finite() => Some(f.get().to_string()),
            Value::Decimal(d) => Some(d.to_string()),
            _ => None,
        }
    }

    /// Negates a `Decimal` value if `self` is `Value::Decimal`, else returns `None`.
    pub fn try_neg_decimal(&self) -> Option<Result<Value>> {
        match self {
            Value::Decimal(d) => Some(
                d.units()
                    .checked_neg()
                    .and_then(|u| Decimal::new(u, d.scale()).ok())
                    .map(Value::Decimal)
                    .ok_or_else(|| Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: "decimal negation overflow".to_owned(),
                    }),
            ),
            _ => None,
        }
    }

    /// Absolute value of a `Decimal` value if `self` is `Value::Decimal`, else returns `None`.
    pub fn try_abs_decimal(&self) -> Option<Result<Value>> {
        match self {
            Value::Decimal(d) => Some(
                d.units()
                    .checked_abs()
                    .and_then(|u| Decimal::new(u, d.scale()).ok())
                    .map(Value::Decimal)
                    .ok_or_else(|| Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: "decimal ABS overflow".to_owned(),
                    }),
            ),
            _ => None,
        }
    }

    /// The date value `y-m-d`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for a date that does not exist or is out of range.
    pub fn date_ymd(y: i32, m: u32, d: u32) -> Result<Value> {
        Date::from_ymd(y, m, d).map(Value::Date)
    }

    /// The date value `days` after 1970-01-01.
    ///
    /// # Errors
    ///
    /// `InvalidValue` out of range.
    pub fn date_days(days: i32) -> Result<Value> {
        Date::from_days(days).map(Value::Date)
    }

    /// The timestamp value `us` microseconds after 1970-01-01T00:00:00.
    ///
    /// # Errors
    ///
    /// `InvalidValue` out of range.
    pub fn timestamp_micros(us: i64) -> Result<Value> {
        TimestampMicros::from_micros(us).map(Value::Timestamp)
    }

    /// Creates a `TIMESTAMPTZ` value from UTC microseconds since epoch (`ADR-0104`).
    pub fn timestamptz_micros(us: i64) -> Result<Value> {
        TimestampMicros::from_micros(us).map(Value::Timestamptz)
    }
}
