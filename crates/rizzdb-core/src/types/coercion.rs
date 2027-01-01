//! [`Value`] coercion, numeric arithmetic, rounding, temporal operations, and casting (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::value::Value;

use super::avg::{eval_decimal_op, eval_i32_op, round_int};
use super::decimal::MAX_UNITS_U128;
use super::temporal::MICROS_PER_DAY;
use super::{
    ArrayElemType, DataType, Date, Decimal, Interval, NumericOp, POW10, TimeMicros,
    TimestampMicros, invalid_value,
};

impl Value {
    /// Coerces `self` to `target` using `tz` for `TIMESTAMPTZ` conversions (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`).
    #[allow(clippy::cast_precision_loss)]
    pub fn coerce_to_type_in_tz(self, target: DataType, tz: &super::TimeZone) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
        }
        if !tz.is_utc() {
            match (&self, target) {
                (Value::Date(d), DataType::Timestamptz) => {
                    return tz
                        .local_to_utc(d.to_timestamp_micros())
                        .map(Value::Timestamptz);
                }
                (Value::Timestamp(t), DataType::Timestamptz) => {
                    return tz.local_to_utc(*t).map(Value::Timestamptz);
                }
                (Value::Timestamptz(t), DataType::Timestamp) => {
                    return tz.utc_to_local(*t).map(Value::Timestamp);
                }
                _ => {}
            }
        }
        self.coerce_to_type(target)
    }

    /// Coerces `self` to `target` along the numeric promotion lattice (`Int16 -> Int32 -> Int64
    /// -> Decimal -> Float32/Float64`, plus `Decimal` scale widening and `Date -> Timestamp`
    /// midnight promotion; docs/internals/sql-and-types.md). `Value::Null` and already-admitted values pass through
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
            (Value::Time(t), DataType::Interval) => Ok(Value::Interval(t.to_interval())),
            (other, target) => Err(invalid_value(format!(
                "cannot coerce {other:?} to {target:?}"
            ))),
        }
    }

    /// Coerces numeric values along integer widths, float widths, or to a target `Decimal` /
    /// `Float32` / `Float64` column type during SQL `INSERT`/`UPDATE`/`DEFAULT`, rounding excess
    /// decimal fractional digits half away from zero (`docs/internals/sql-and-types.md`). Lossy float/decimal-to-integer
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
    /// `ALTER TABLE ADD COLUMN` in `tz` with enum catalog lookup (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn coerce_for_assignment_with_enums(
        self,
        target: DataType,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        if self == Value::Null {
            return Ok(self);
        }
        if let (Value::Text(raw), DataType::Enum(id)) = (&self, target) {
            let def = enums(id)
                .ok_or_else(|| invalid_value(format!("unknown enum type id {}", id.get())))?;
            return def.parse_value(raw);
        }
        if let (Value::Enum(ev), DataType::Text) = (&self, target) {
            let def = enums(ev.type_id).ok_or_else(|| {
                invalid_value(format!("unknown enum type id {}", ev.type_id.get()))
            })?;
            let label = def.label_of(ev.sort_order).ok_or_else(|| {
                invalid_value(format!("unknown enum value for type \"{}\"", def.name))
            })?;
            return Ok(Value::text(label));
        }
        if let (Value::Text(raw), DataType::Array(elem)) = (&self, target) {
            return Ok(Value::Array(
                crate::array_val::ArrayVal::parse_pg_text_with_enums(elem, raw, tz, enums)?,
            ));
        }
        if let (Value::Array(arr), DataType::Array(elem)) = (&self, target) {
            let elem_dt = elem.to_data_type();
            if arr.matches_elem_type(elem) && !matches!(elem, ArrayElemType::Decimal { .. }) {
                return Ok(self);
            }
            let mut coerced = Vec::with_capacity(arr.cardinality());
            for v in arr.iter() {
                coerced.push(v.coerce_for_assignment_with_enums(elem_dt, tz, enums)?);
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
            (Value::Date(d), DataType::Timestamptz) => tz
                .local_to_utc(d.to_timestamp_micros())
                .map(Value::Timestamptz),
            (Value::Timestamp(t), DataType::Timestamptz) => {
                tz.local_to_utc(t).map(Value::Timestamptz)
            }
            (Value::Timestamptz(t), DataType::Timestamp) => {
                tz.utc_to_local(t).map(Value::Timestamp)
            }
            (Value::Timestamp(t), DataType::Time) => Ok(Value::Time(TimeMicros::from_timestamp(t))),
            (Value::Timestamptz(t), DataType::Time) => {
                let local = tz.utc_to_local(t)?;
                Ok(Value::Time(TimeMicros::from_timestamp(local)))
            }
            (Value::Time(t), DataType::Interval) => Ok(Value::Interval(t.to_interval())),
            (Value::Interval(iv), DataType::Time) => {
                Ok(Value::Time(TimeMicros::MIN.add_interval(iv)))
            }
            (other, _) => other.coerce_numeric_literal(target),
        }
    }

    /// Coerces an evaluated SQL `EXECUTE` parameter value to `target` without rounding
    /// `Decimal` or `Decimal[]` values to a synthetic scale (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn coerce_for_param_with_enums(
        self,
        target: DataType,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        let coerced = match (&self, target) {
            (
                Value::Decimal(_)
                | Value::Int16(_)
                | Value::Int32(_)
                | Value::Int64(_)
                | Value::Float32(_)
                | Value::Float64(_),
                DataType::Decimal { .. },
            ) => self.cast_unbounded_numeric()?,
            (Value::Array(arr), DataType::Array(elem @ ArrayElemType::Decimal { .. })) => {
                if arr.matches_elem_type(elem) {
                    self
                } else if arr.elem_type().to_data_type().is_numeric() {
                    let elem_dt = elem.to_data_type();
                    let mut vals = Vec::with_capacity(arr.cardinality());
                    for v in arr.iter() {
                        vals.push(v.coerce_for_param_with_enums(elem_dt, tz, enums)?);
                    }
                    Value::Array(crate::array_val::ArrayVal::from_values(
                        elem,
                        &arr.dims(),
                        &arr.lbounds(),
                        &vals,
                    )?)
                } else {
                    self
                }
            }
            _ => self.coerce_for_assignment_with_enums(target, tz, enums)?,
        };
        if !target.admits_param(&coerced) {
            return Err(Error::query_error(
                crate::QueryErrorKind::DatatypeMismatch,
                format!(
                    "parameter value cannot be converted to {}",
                    target.pg_type_name()
                ),
            ));
        }
        Ok(coerced)
    }

    /// Single assignment-coercion barrier for `INSERT`, `UPDATE`, `ON CONFLICT`, `DEFAULT`, and
    /// `ALTER TABLE ADD COLUMN` in `tz` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn coerce_for_assignment_in_tz(
        self,
        target: DataType,
        tz: &super::TimeZone,
    ) -> Result<Value> {
        self.coerce_for_assignment_with_enums(target, tz, &|_| None)
    }

    /// Single assignment-coercion barrier for `INSERT`, `UPDATE`, `ON CONFLICT`, `DEFAULT`, and
    /// `ALTER TABLE ADD COLUMN` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn coerce_for_assignment(self, target: DataType) -> Result<Value> {
        self.coerce_for_assignment_in_tz(target, &super::TimeZone::UTC)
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

    /// Evaluates binary arithmetic (`+`, `-`, `*`, `/`, `%`) in `tz` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith_in_tz(
        op: NumericOp,
        lhs: Value,
        rhs: Value,
        tz: &super::TimeZone,
    ) -> Result<Value> {
        Self::eval_numeric_arith_to_in_tz(op, lhs, rhs, None, tz)
    }

    /// Evaluates binary arithmetic (`+`, `-`, `*`, `/`, `%`) across `Int64`, `Float64`, and
    /// `Decimal` with SQL `NULL` propagation and implicit numeric promotion (`Int64 -> Decimal ->
    /// Float64`; docs/internals/sql-and-types.md).
    ///
    /// # Errors
    ///
    /// Returns [`Error::DivisionByZero`] on division by zero, [`Error::InvalidQuery`] on
    /// non-numeric operands, [`Error::NumericOverflow`] on overflow, or [`Error::InvalidValue`]
    /// for non-finite floats.
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith(op: NumericOp, lhs: Value, rhs: Value) -> Result<Value> {
        Self::eval_numeric_arith_to_in_tz(op, lhs, rhs, None, &super::TimeZone::UTC)
    }

    /// [`Self::eval_numeric_arith`] for an operation whose static type is `result`
    /// ([`DataType::arith_result`]): a decimal value has that type's scale (a quotient is
    /// divided to it, other results are rescaled exactly), as every value of one expression has
    /// one scale (docs/internals/sql-and-types.md).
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
        Self::eval_numeric_arith_to_in_tz(op, lhs, rhs, result, &super::TimeZone::UTC)
    }

    /// [`Self::eval_numeric_arith_to`] using `tz` for `TIMESTAMPTZ ± INTERVAL` calendar DST
    /// shifts and mixed `Date`/`Timestamp` vs `Timestamptz` subtraction (`docs/internals/sql-and-types.md`).
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith_to_in_tz(
        op: NumericOp,
        lhs: Value,
        rhs: Value,
        result: Option<DataType>,
        tz: &super::TimeZone,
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
            // Temporal & interval arithmetic (docs/internals/sql-and-types.md).
            (Value::Date(d), Value::Interval(iv)) => match op {
                NumericOp::Add => iv
                    .add_to_timestamp(d.to_timestamp_micros())
                    .map(Value::Timestamp),
                NumericOp::Sub => iv
                    .sub_from_timestamp(d.to_timestamp_micros())
                    .map(Value::Timestamp),
                _ => Err(inv(format!(
                    "unsupported operator {op:?} on date and interval"
                ))),
            },
            (Value::Interval(iv), Value::Date(d)) if op == NumericOp::Add => iv
                .add_to_timestamp(d.to_timestamp_micros())
                .map(Value::Timestamp),
            (Value::Date(d), Value::Time(t)) | (Value::Time(t), Value::Date(d))
                if op == NumericOp::Add =>
            {
                let us = d
                    .to_timestamp_micros()
                    .micros()
                    .checked_add(t.micros())
                    .ok_or_else(|| Error::DatetimeFieldOverflow {
                        message: "timestamp out of range".to_owned(),
                    })?;
                TimestampMicros::from_micros(us).map(Value::Timestamp)
            }
            (Value::Timestamp(ts), Value::Interval(iv)) => match op {
                NumericOp::Add => iv.add_to_timestamp(ts).map(Value::Timestamp),
                NumericOp::Sub => iv.sub_from_timestamp(ts).map(Value::Timestamp),
                _ => Err(inv(format!(
                    "unsupported operator {op:?} on timestamp and interval"
                ))),
            },
            (Value::Interval(iv), Value::Timestamp(ts)) if op == NumericOp::Add => {
                iv.add_to_timestamp(ts).map(Value::Timestamp)
            }
            (Value::Timestamptz(ts), Value::Interval(iv)) => match op {
                NumericOp::Add => {
                    super::timezone::add_interval_to_timestamptz(ts, iv, tz).map(Value::Timestamptz)
                }
                NumericOp::Sub => {
                    super::timezone::add_interval_to_timestamptz(ts, iv.checked_neg()?, tz)
                        .map(Value::Timestamptz)
                }
                _ => Err(inv(format!(
                    "unsupported operator {op:?} on timestamptz and interval"
                ))),
            },
            (Value::Interval(iv), Value::Timestamptz(ts)) if op == NumericOp::Add => {
                super::timezone::add_interval_to_timestamptz(ts, iv, tz).map(Value::Timestamptz)
            }
            (Value::Timestamp(a), Value::Timestamp(b))
            | (Value::Timestamptz(a), Value::Timestamptz(b))
                if op == NumericOp::Sub =>
            {
                Interval::between_timestamps(a, b).map(Value::Interval)
            }
            (Value::Timestamp(a), Value::Timestamptz(b)) if op == NumericOp::Sub => {
                let ua = tz.local_to_utc(a)?;
                Interval::between_timestamps(ua, b).map(Value::Interval)
            }
            (Value::Timestamptz(a), Value::Timestamp(b)) if op == NumericOp::Sub => {
                let ub = tz.local_to_utc(b)?;
                Interval::between_timestamps(a, ub).map(Value::Interval)
            }
            (Value::Date(d), Value::Timestamp(b)) if op == NumericOp::Sub => {
                Interval::between_timestamps(d.to_timestamp_micros(), b).map(Value::Interval)
            }
            (Value::Timestamp(a), Value::Date(d)) if op == NumericOp::Sub => {
                Interval::between_timestamps(a, d.to_timestamp_micros()).map(Value::Interval)
            }
            (Value::Date(d), Value::Timestamptz(b)) if op == NumericOp::Sub => {
                let ud = tz.local_to_utc(d.to_timestamp_micros())?;
                Interval::between_timestamps(ud, b).map(Value::Interval)
            }
            (Value::Timestamptz(a), Value::Date(d)) if op == NumericOp::Sub => {
                let ud = tz.local_to_utc(d.to_timestamp_micros())?;
                Interval::between_timestamps(a, ud).map(Value::Interval)
            }
            (Value::Time(t), Value::Interval(iv)) => match op {
                NumericOp::Add => Ok(Value::Time(t.add_interval(iv))),
                NumericOp::Sub => Ok(Value::Time(t.sub_interval(iv))),
                _ => Err(inv(format!(
                    "unsupported operator {op:?} on time and interval"
                ))),
            },
            (Value::Interval(iv), Value::Time(t)) if op == NumericOp::Add => {
                Ok(Value::Time(t.add_interval(iv)))
            }
            (Value::Time(a), Value::Time(b)) if op == NumericOp::Sub => {
                Ok(Value::Interval(a.sub_time(b)))
            }
            (Value::Interval(a), Value::Interval(b)) => match op {
                NumericOp::Add => a.checked_add(b).map(Value::Interval),
                NumericOp::Sub => a.checked_sub(b).map(Value::Interval),
                _ => Err(inv(format!(
                    "unsupported operator {op:?} on interval and interval"
                ))),
            },
            (Value::Interval(iv), r) if r.as_numeric_f64().is_some() => {
                let factor = r.as_numeric_f64().expect("numeric");
                match op {
                    NumericOp::Mul => iv.checked_mul_f64(factor).map(Value::Interval),
                    NumericOp::Div => iv.checked_div_f64(factor).map(Value::Interval),
                    _ => Err(inv(format!(
                        "unsupported operator {op:?} on interval and numeric"
                    ))),
                }
            }
            (l, Value::Interval(iv)) if op == NumericOp::Mul && l.as_numeric_f64().is_some() => {
                let factor = l.as_numeric_f64().expect("numeric");
                iv.checked_mul_f64(factor).map(Value::Interval)
            }
            (Value::Date(d), Value::Int16(n)) => {
                let delta = i32::from(n);
                let days = match op {
                    NumericOp::Add => d.days().checked_add(delta),
                    NumericOp::Sub => d.days().checked_sub(delta),
                    _ => return Err(inv(format!("unsupported operator {op:?} on date and int2"))),
                }
                .ok_or_else(|| Error::DatetimeFieldOverflow {
                    message: "date out of range".to_owned(),
                })?;
                Date::from_days(days).map(Value::Date)
            }
            (Value::Date(d), Value::Int32(n)) => {
                let days = match op {
                    NumericOp::Add => d.days().checked_add(n),
                    NumericOp::Sub => d.days().checked_sub(n),
                    _ => return Err(inv(format!("unsupported operator {op:?} on date and int4"))),
                }
                .ok_or_else(|| Error::DatetimeFieldOverflow {
                    message: "date out of range".to_owned(),
                })?;
                Date::from_days(days).map(Value::Date)
            }
            (Value::Int16(n), Value::Date(d)) if op == NumericOp::Add => {
                let days = d.days().checked_add(i32::from(n)).ok_or_else(|| {
                    Error::DatetimeFieldOverflow {
                        message: "date out of range".to_owned(),
                    }
                })?;
                Date::from_days(days).map(Value::Date)
            }
            (Value::Int32(n), Value::Date(d)) if op == NumericOp::Add => {
                let days = d
                    .days()
                    .checked_add(n)
                    .ok_or_else(|| Error::DatetimeFieldOverflow {
                        message: "date out of range".to_owned(),
                    })?;
                Date::from_days(days).map(Value::Date)
            }
            (Value::Date(a), Value::Date(b)) if op == NumericOp::Sub => {
                let diff = a
                    .days()
                    .checked_sub(b.days())
                    .ok_or(Error::NumericOverflow)?;
                Ok(Value::Int32(diff))
            }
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
    /// matching PostgreSQL `round(numeric)`) (`docs/internals/sql-and-types.md`).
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

    /// Evaluates SQL `FLOOR(self)` on integer, float, and `Decimal` (`docs/internals/sql-and-types.md`).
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
    /// (`docs/internals/sql-and-types.md`).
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

    /// Evaluates SQL `DATE_TRUNC(field, self)` in `tz` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn eval_date_trunc_in_tz(&self, field: &str, tz: &super::TimeZone) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Interval(iv) => iv.date_trunc(field).map(Value::Interval),
            Value::Timestamp(t) => t.date_trunc(field).map(Value::Timestamp),
            Value::Timestamptz(t) => t.date_trunc_in_tz(field, tz).map(Value::Timestamptz),
            Value::Date(d) => TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?
                .date_trunc(field)
                .map(Value::Timestamp),
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "DATE_TRUNC requires Date, Timestamp, or Interval argument, found {:?}",
                    DataType::of_literal(other)
                ),
            }),
        }
    }

    /// Evaluates SQL `DATE_TRUNC(field, self)` on `Timestamp`, `Timestamptz`, `Date`, and
    /// `Interval` values (`Value::Null` propagates; docs/internals/sql-and-types.md).
    pub fn eval_date_trunc(&self, field: &str) -> Result<Value> {
        self.eval_date_trunc_in_tz(field, &super::TimeZone::UTC)
    }

    /// Evaluates SQL `EXTRACT(field FROM self)` / `DATE_PART(field, self)` in `tz` (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn eval_extract_in_tz(&self, field: &str, tz: &super::TimeZone) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Interval(iv) => iv.extract_field(field).map(Value::float),
            Value::Time(t) => t.extract_field(field).map(Value::float),
            Value::Timestamptz(t) => t.extract_field_in_tz(field, tz).map(Value::float),
            Value::Timestamp(t) => t.extract_field(field).map(Value::float),
            Value::Date(d) => TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?
                .extract_field(field)
                .map(Value::float),
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "EXTRACT/DATE_PART requires Date, Timestamp, Time, or Interval argument, found {:?}",
                    DataType::of_literal(other)
                ),
            }),
        }
    }

    /// Evaluates SQL `EXTRACT(field FROM self)` / `DATE_PART(field, self)` on `Timestamp`,
    /// `Timestamptz`, `Date`, `Time`, and `Interval` values, returning `Float64` (`Value::Null`
    /// propagates; docs/internals/sql-and-types.md).
    pub fn eval_extract(&self, field: &str) -> Result<Value> {
        self.eval_extract_in_tz(field, &super::TimeZone::UTC)
    }

    /// Evaluates SQL `<expr> AT TIME ZONE <tz_spec>` (`docs/internals/sql-and-types.md`):
    /// - `TIMESTAMPTZ AT TIME ZONE z` → local wall-clock `TIMESTAMP` in `z`.
    /// - `TIMESTAMP AT TIME ZONE z` / `DATE AT TIME ZONE z` → UTC instant `TIMESTAMPTZ` treating
    ///   the input as local wall-clock time in `z`.
    pub fn eval_at_time_zone(val: &Value, tz_spec: &Value) -> Result<Value> {
        if *val == Value::Null || *tz_spec == Value::Null {
            return Ok(Value::Null);
        }
        let tz = match tz_spec {
            Value::Text(s) => super::TimeZone::parse(s)?,
            Value::Interval(iv) => {
                if iv.months() != 0 || iv.days() != 0 {
                    return Err(Error::InvalidParameterValue {
                        message: "interval time zone cannot include months or days".to_owned(),
                    });
                }
                let secs = i32::try_from(iv.micros() / 1_000_000).map_err(|_| {
                    Error::InvalidParameterValue {
                        message: "time zone displacement out of range".to_owned(),
                    }
                })?;
                super::TimeZone::from_iso_offset_secs(secs)?
            }
            other => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::DatatypeMismatch,
                    message: format!(
                        "AT TIME ZONE requires text or interval zone, found {:?}",
                        other.kind()
                    ),
                });
            }
        };
        match val {
            Value::Timestamptz(t) => tz.utc_to_local(*t).map(Value::Timestamp),
            Value::Timestamp(t) => tz.local_to_utc(*t).map(Value::Timestamptz),
            Value::Date(d) => tz
                .local_to_utc(d.to_timestamp_micros())
                .map(Value::Timestamptz),
            Value::Text(s) => {
                let ts = TimestampMicros::parse_pg(s)?;
                tz.local_to_utc(ts).map(Value::Timestamptz)
            }
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::DatatypeMismatch,
                message: format!(
                    "AT TIME ZONE requires timestamp or timestamptz, found {:?}",
                    other.kind()
                ),
            }),
        }
    }

    /// Builds a UTC `Timestamptz` value from microseconds since Unix epoch (`CURRENT_TIMESTAMP` /
    /// `NOW()`).
    pub fn from_utc_micros(micros: i64) -> Result<Value> {
        TimestampMicros::from_micros(micros).map(Value::Timestamptz)
    }

    /// Builds a `Date` value for `micros` (UTC epoch microseconds) in `tz` (`CURRENT_DATE`;
    /// `docs/internals/sql-and-types.md`).
    pub fn date_from_utc_micros_in_tz(micros: i64, tz: &super::TimeZone) -> Result<Value> {
        if tz.is_utc() {
            return Self::date_from_utc_micros(micros);
        }
        let local = tz.utc_to_local(TimestampMicros::from_micros(micros)?)?;
        let days = local.micros().div_euclid(MICROS_PER_DAY);
        let days = i32::try_from(days)
            .map_err(|_| invalid_value(format!("local date {days} days out of range")))?;
        Date::from_days(days).map(Value::Date)
    }

    /// Builds a UTC `Date` value from microseconds since Unix epoch (`CURRENT_DATE`).
    pub fn date_from_utc_micros(micros: i64) -> Result<Value> {
        let days = micros.div_euclid(MICROS_PER_DAY);
        let days = i32::try_from(days)
            .map_err(|_| invalid_value(format!("UTC date {days} days out of range")))?;
        Date::from_days(days).map(Value::Date)
    }

    /// Casts `self` to an unconstrained PostgreSQL `NUMERIC` (bare `::numeric` / `CAST(x AS NUMERIC)`
    /// without `(precision, scale)`), preserving the input's exact natural scale (`docs/internals/sql-and-types.md`).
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
                Some(other @ (Value::Int64(_) | Value::Float64(_) | Value::Text(_))) => {
                    other.cast_unbounded_numeric()
                }
                _ => Err(Error::InvalidParameterValue {
                    message: format!("cannot cast json value {} to numeric", j.as_str()),
                }),
            },
            other => Err(crate::semantics::cannot_cast_error(
                DataType::of_literal(other).unwrap_or(DataType::Text),
                &crate::semantics::CastTarget::UnboundedNumeric,
                None,
            )),
        }
    }

    /// Handles `CAST` conversions involving `Decimal`, `Date`, or `Timestamp` (docs/internals/sql-and-types.md type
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
                        "cannot cast non-finite float {} to {}",
                        f.get(),
                        target.display_sql()
                    ))));
                }
                let text = f.get().to_string();
                Some(Decimal::parse_rounded(&text, precision, scale).map(Value::Decimal))
            }
            (Value::Float64(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Some(Err(invalid_value(format!(
                        "cannot cast non-finite float {} to {}",
                        f.get(),
                        target.display_sql()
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
            (Value::Timestamp(t) | Value::Timestamptz(t), DataType::Time) => {
                Some(Ok(Value::Time(TimeMicros::from_timestamp(*t))))
            }
            (Value::Time(t), DataType::Interval) => Some(Ok(Value::Interval(t.to_interval()))),
            (Value::Interval(iv), DataType::Time) => {
                Some(Ok(Value::Time(TimeMicros::MIN.add_interval(*iv))))
            }
            _ => None,
        }
    }

    /// Timezone-aware [`Self::try_cast_special`] (`docs/internals/sql-and-types.md`): interprets `Date`/`Timestamp` ->
    /// `Timestamptz` and `Timestamptz` -> `Timestamp`/`Date`/`Time`/`Text` in `tz`.
    pub fn try_cast_special_in_tz(
        &self,
        target: DataType,
        tz: &super::TimeZone,
    ) -> Option<Result<Value>> {
        if !tz.is_utc() {
            match (self, target) {
                (Value::Date(d), DataType::Timestamptz) => {
                    return Some(
                        tz.local_to_utc(d.to_timestamp_micros())
                            .map(Value::Timestamptz),
                    );
                }
                (Value::Timestamp(t), DataType::Timestamptz) => {
                    return Some(tz.local_to_utc(*t).map(Value::Timestamptz));
                }
                (Value::Timestamptz(t), DataType::Timestamp) => {
                    return Some(tz.utc_to_local(*t).map(Value::Timestamp));
                }
                (Value::Timestamptz(t), DataType::Date) => {
                    return Some(tz.utc_to_local(*t).and_then(|local| {
                        let days = local.micros().div_euclid(MICROS_PER_DAY);
                        i32::try_from(days)
                            .map_err(|_| invalid_value("timestamp date out of range"))
                            .and_then(Date::from_days)
                            .map(Value::Date)
                    }));
                }
                (Value::Timestamptz(t), DataType::Time) => {
                    return Some(
                        tz.utc_to_local(*t)
                            .map(|local| Value::Time(TimeMicros::from_timestamp(local))),
                    );
                }
                _ => {}
            }
        }
        self.try_cast_special(target)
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

    /// Whether `self` is a calendar date/timestamp (`Date`, `Timestamp`, or `Timestamptz`; `docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn is_calendar_temporal(&self) -> bool {
        matches!(
            self,
            Value::Date(_) | Value::Timestamp(_) | Value::Timestamptz(_)
        )
    }

    /// Constructs a `Timestamp` or `Timestamptz` [`Value`] matching `dt` (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn from_timestamp_for(dt: DataType, ts: TimestampMicros) -> Self {
        match dt {
            DataType::Timestamptz => Value::Timestamptz(ts),
            _ => Value::Timestamp(ts),
        }
    }

    /// Advances a `Timestamp` or `Timestamptz` value by `iv` according to `dt` and `tz` (`docs/internals/sql-and-types.md`).
    pub fn step_temporal_for(
        dt: DataType,
        ts: TimestampMicros,
        iv: Interval,
        tz: &super::TimeZone,
    ) -> Result<TimestampMicros> {
        match dt {
            DataType::Timestamptz => super::timezone::add_interval_to_timestamptz(ts, iv, tz),
            _ => iv.add_to_timestamp(ts),
        }
    }

    /// Evaluates SQL `MAKE_DATE(year, month, day)` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn eval_make_date(year: i32, month: i32, day: i32) -> Result<Value> {
        super::make_date(year, month, day).map(Value::Date)
    }

    /// Evaluates SQL `DATE_BIN(stride, source, origin)` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn eval_date_bin(
        stride_val: &Value,
        source_val: &Value,
        origin_val: &Value,
    ) -> Result<Value> {
        if *stride_val == Value::Null || *source_val == Value::Null || *origin_val == Value::Null {
            return Ok(Value::Null);
        }
        let stride = match stride_val {
            Value::Interval(iv) => *iv,
            Value::Text(s) => Interval::parse(s)?,
            other => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::DatatypeMismatch,
                    message: format!("DATE_BIN stride must be Interval, found {:?}", other.kind()),
                });
            }
        };
        let to_ts = |v: &Value, label: &str| -> Result<(TimestampMicros, bool)> {
            match v {
                Value::Timestamp(t) => Ok((*t, false)),
                Value::Timestamptz(t) => Ok((*t, true)),
                Value::Date(d) => Ok((
                    TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?,
                    false,
                )),
                Value::Text(s) => {
                    if let Ok(Value::Timestamptz(t)) = DataType::Timestamptz.parse_value(s) {
                        Ok((t, true))
                    } else {
                        let Value::Timestamp(t) = DataType::Timestamp.parse_value(s)? else {
                            unreachable!()
                        };
                        Ok((t, false))
                    }
                }
                other => Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::DatatypeMismatch,
                    message: format!(
                        "DATE_BIN {label} must be Timestamp/Timestamptz, found {:?}",
                        other.kind()
                    ),
                }),
            }
        };
        let (source_ts, src_tz) = to_ts(source_val, "source")?;
        let (origin_ts, orig_tz) = to_ts(origin_val, "origin")?;
        let binned = Interval::date_bin(stride, source_ts, origin_ts)?;
        Ok(if src_tz || orig_tz {
            Value::Timestamptz(binned)
        } else {
            Value::Timestamp(binned)
        })
    }

    /// Compares calendar temporal `cand` against `cur ± iv` for window `RANGE` bounds (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`), honoring DST in `tz` for `Timestamptz`.
    pub fn cmp_temporal_range_bound_in_tz(
        cand: &Value,
        cur: &Value,
        iv: Interval,
        add: bool,
        tz: &super::TimeZone,
    ) -> Result<core::cmp::Ordering> {
        let is_tz = matches!(cur, Value::Timestamptz(_));
        let to_ts = |v: &Value| -> Result<TimestampMicros> {
            match *v {
                Value::Date(d) => {
                    TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)
                }
                Value::Timestamp(t) | Value::Timestamptz(t) => Ok(t),
                _ => Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::DatatypeMismatch,
                    message: "expected calendar temporal value for RANGE offset".into(),
                }),
            }
        };
        let c_ts = to_ts(cand)?;
        let k_ts = to_ts(cur)?;
        let bound = if is_tz && !tz.is_utc() {
            let eff = if add { iv } else { iv.checked_neg()? };
            super::timezone::add_interval_to_timestamptz(k_ts, eff, tz)
        } else if add {
            iv.add_to_timestamp(k_ts)
        } else {
            iv.sub_from_timestamp(k_ts)
        };
        Ok(match bound {
            Ok(b) => c_ts.cmp(&b),
            Err(_) => {
                let positive_shift = (iv.span_micros() >= 0) == add;
                if positive_shift {
                    core::cmp::Ordering::Less
                } else {
                    core::cmp::Ordering::Greater
                }
            }
        })
    }

    /// Compares calendar temporal `cand` against `cur ± iv` for window `RANGE` bounds (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`), saturating if `cur ± iv` overflows the timestamp range.
    pub fn cmp_temporal_range_bound(
        cand: &Value,
        cur: &Value,
        iv: Interval,
        add: bool,
    ) -> Result<core::cmp::Ordering> {
        Self::cmp_temporal_range_bound_in_tz(cand, cur, iv, add, &super::TimeZone::UTC)
    }

    /// Parses and validates `(start, stop, step)` arguments for temporal
    /// `generate_series(timestamp|timestamptz|date, stop, interval)` in `tz` (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn parse_temporal_series_args_in_tz(
        values: &[Value],
        col_type: DataType,
        tz: &super::TimeZone,
    ) -> Result<Option<(TimestampMicros, TimestampMicros, Interval)>> {
        if values.len() != 3 {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: "GENERATE_SERIES for timestamp requires 3 arguments (start, stop, step)"
                    .into(),
            });
        }
        if values[0] == Value::Null || values[1] == Value::Null || values[2] == Value::Null {
            return Ok(None);
        }
        let is_tz = col_type == DataType::Timestamptz;
        let to_ts = |v: &Value| -> Result<TimestampMicros> {
            match v {
                Value::Timestamptz(t) => Ok(*t),
                Value::Timestamp(t) => {
                    if is_tz {
                        tz.local_to_utc(*t)
                    } else {
                        Ok(*t)
                    }
                }
                Value::Date(d) => {
                    let mid = TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?;
                    if is_tz { tz.local_to_utc(mid) } else { Ok(mid) }
                }
                Value::Text(s) => match col_type.parse_value_in_tz(s, tz)? {
                    Value::Timestamp(t) | Value::Timestamptz(t) => Ok(t),
                    _ => unreachable!(),
                },
                other => Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::DatatypeMismatch,
                    message: format!("GENERATE_SERIES expected timestamp bound, found {other:?}"),
                }),
            }
        };
        let start = to_ts(&values[0])?;
        let stop = to_ts(&values[1])?;
        let step = match &values[2] {
            Value::Interval(iv) => *iv,
            Value::Text(s) => Interval::parse(s)?,
            other => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::DatatypeMismatch,
                    message: format!("GENERATE_SERIES step must be interval, found {other:?}"),
                });
            }
        };
        if step.span_micros() == 0 {
            return Err(Error::InvalidParameterValue {
                message: "step size cannot equal zero in generate_series".into(),
            });
        }
        Ok(Some((start, stop, step)))
    }

    /// Parses and validates `(start, stop, step)` arguments for temporal
    /// `generate_series(timestamp|timestamptz|date, stop, interval)` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    /// Returns `Ok(None)` when any argument is `NULL`.
    pub fn parse_temporal_series_args(
        values: &[Value],
        col_type: DataType,
    ) -> Result<Option<(TimestampMicros, TimestampMicros, Interval)>> {
        Self::parse_temporal_series_args_in_tz(values, col_type, &super::TimeZone::UTC)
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

    /// Accumulates a non-null numeric or interval value into a running `SUM` accumulator (`docs/internals/sql-and-types.md` type
    /// dispatch): integers widen to `Int64` (with temporary `Decimal` overflow tracking finished
    /// by [`Self::finish_int_sum`]), `Float32` sums in `Float32`, `Float64` in `Float64`,
    /// `Decimal` in `Decimal`, and `Interval` in `Interval` (`docs/internals/sql-and-types.md`).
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
            (None, Value::Interval(iv)) => Ok(Value::Interval(*iv)),
            (Some(Value::Interval(a)), Value::Interval(b)) => {
                a.checked_add(*b).map(Value::Interval)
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
    /// `types.rs` (docs/internals/sql-and-types.md).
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

    /// Negates a `Decimal` or `Interval` value if `self` is one, else returns `None`.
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
            Value::Interval(iv) => Some(iv.checked_neg().map(Value::Interval)),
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

    /// Creates a `TIMESTAMPTZ` value from UTC microseconds since epoch (`docs/internals/sql-and-types.md`).
    pub fn timestamptz_micros(us: i64) -> Result<Value> {
        TimestampMicros::from_micros(us).map(Value::Timestamptz)
    }
}
