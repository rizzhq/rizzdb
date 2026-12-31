//! Array scalar functions and PostgreSQL array construction/indexing helpers (`ADR-0062`).

use std::cmp::Ordering;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    ArrayElemType, DataType, Error, Result, SqlSetKey, TimeZone, TrackedHashSet, Value,
};

use super::helpers::{decode_array_values_metered, parse_pg_array_metered};
use super::{
    MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, safe_sql_cmp, value_data_type,
};

/// Whether `TrackedHashSet<SqlSetKey>` matches `safe_sql_cmp(..., tz)` for every non-NULL element
/// pair between arrays of element types `h` and `n`. Excludes `(Decimal, Float*)` (where
/// `sql_cmp_mixed` uses `canonical_dec_to_f64` while `SqlSetKey` uses exact `cmp_decimal_f64`),
/// cross-timezone `(Date | Timestamp, Timestamptz)` pairs when `!tz.is_utc()`, and incompatible
/// families (where `safe_sql_cmp` raises `UndefinedFunction`).
fn can_use_hash_contains(h: ArrayElemType, n: ArrayElemType, tz: &TimeZone) -> bool {
    use ArrayElemType::{
        Date, Decimal, Enum, Float32, Float64, Int16, Int32, Int64, Timestamp, Timestamptz,
    };
    match (h, n) {
        (Decimal { .. }, Decimal { .. }) => true,
        (Enum(a), Enum(b)) => a == b,
        (a, b) if a == b => true,
        (Int16 | Int32 | Int64 | Float32 | Float64, Int16 | Int32 | Int64 | Float32 | Float64) => {
            true
        }
        (Int16 | Int32 | Int64 | Decimal { .. }, Int16 | Int32 | Int64 | Decimal { .. }) => true,
        (Date | Timestamp, Date | Timestamp) => true,
        (Date | Timestamp | Timestamptz, Date | Timestamp | Timestamptz) => tz.is_utc(),
        _ => false,
    }
}

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    let mut matched = true;
    let res = (|| -> Result<Value> {
        let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
        match name {
            "ARRAY_CONTAINS" | "ARRAY_CONTAINED" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let (haystack, needle) = if name == "ARRAY_CONTAINS" {
                    (&args[0], &args[1])
                } else {
                    (&args[1], &args[0])
                };
                let (Value::Array(h), Value::Array(n)) = (haystack, needle) else {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::DatatypeMismatch,
                        format!(
                            "{name} requires array operands, found {:?} and {:?}",
                            value_data_type(haystack),
                            value_data_type(needle)
                        ),
                    ));
                };
                if n.cardinality() == 0 {
                    return Ok(Value::Bool(true));
                }
                if h.cardinality() == 0 {
                    return Ok(Value::Bool(false));
                }
                let (hvals, _hguard) = decode_array_values_metered(rc, h)?;
                let (nvals, _nguard) = decode_array_values_metered(rc, n)?;
                if can_use_hash_contains(h.elem_type(), n.elem_type(), rc.time_zone())
                    && hvals.len() >= 32
                    && nvals.len() >= 16
                {
                    for (idx, nv) in nvals.iter().enumerate() {
                        if (idx & 0xff) == 0 {
                            rc.check_cancel()?;
                        }
                        if *nv == Value::Null {
                            return Ok(Value::Bool(false));
                        }
                    }
                    let mut seen: TrackedHashSet<SqlSetKey> =
                        TrackedHashSet::new_query_with_seed(rc.tracked_resources(), rc.hash_seed());
                    for (idx, hv) in hvals.into_iter().enumerate() {
                        if (idx & 0xff) == 0 {
                            rc.check_cancel()?;
                        }
                        if hv == Value::Null {
                            continue;
                        }
                        seen.try_insert(SqlSetKey(hv))?;
                    }
                    for (idx, nv) in nvals.into_iter().enumerate() {
                        if (idx & 0xff) == 0 {
                            rc.check_cancel()?;
                        }
                        if !seen.contains(&SqlSetKey(nv)) {
                            return Ok(Value::Bool(false));
                        }
                    }
                    return Ok(Value::Bool(true));
                }
                let mut ok = true;
                let mut comparisons = 0u64;
                for nv in &nvals {
                    rc.check_cancel()?;
                    if *nv == Value::Null {
                        ok = false;
                        break;
                    }
                    let mut found = false;
                    for hv in &hvals {
                        if (comparisons & 0xff) == 0 {
                            rc.check_cancel()?;
                        }
                        comparisons = comparisons.wrapping_add(1);
                        if *hv != Value::Null
                            && safe_sql_cmp(hv, nv, rc.time_zone())? == Some(Ordering::Equal)
                        {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        ok = false;
                        break;
                    }
                }
                Ok(Value::Bool(ok))
            }
            "ARRAY_UPPER" | "ARRAY_LOWER" | "ARRAY_LENGTH" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                let arr = eval(&args[0])?;
                let dim = eval(&args[1])?;
                let Some(d) = dim.as_i64().and_then(|v| i32::try_from(v).ok()) else {
                    return Ok(Value::Null);
                };
                let out = match arr {
                    Value::Array(a) => match name {
                        "ARRAY_UPPER" => a.dim_upper(d),
                        "ARRAY_LOWER" => a.dim_lower(d),
                        "ARRAY_LENGTH" => a.dim_len(d).and_then(|n| i32::try_from(n).ok()),
                        _ => None,
                    },
                    Value::Text(raw) => {
                        let (parsed, _guard) = parse_pg_array_metered(rc, &raw)?;
                        match name {
                            "ARRAY_UPPER" => parsed.dim_upper(d),
                            "ARRAY_LOWER" => parsed.dim_lower(d),
                            "ARRAY_LENGTH" => parsed.dim_len(d).and_then(|n| i32::try_from(n).ok()),
                            _ => None,
                        }
                    }
                    _ => return Ok(Value::Null),
                };
                Ok(out.map_or(Value::Null, Value::Int32))
            }
            "ARRAY_NDIMS" => {
                if args.len() != 1 {
                    return Err(invalid("ARRAY_NDIMS requires 1 argument"));
                }
                let nd = match eval(&args[0])? {
                    Value::Array(a) => a.ndims(),
                    Value::Text(raw) => {
                        let (parsed, _guard) = parse_pg_array_metered(rc, &raw)?;
                        parsed.ndims()
                    }
                    _ => return Ok(Value::Null),
                };
                if nd == 0 {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Int32(nd as i32))
                }
            }
            "CARDINALITY" => {
                if args.len() != 1 {
                    return Err(invalid("CARDINALITY requires 1 argument"));
                }
                let card = match eval(&args[0])? {
                    Value::Array(a) => a.cardinality(),
                    Value::Text(raw) => {
                        let (parsed, _guard) = parse_pg_array_metered(rc, &raw)?;
                        parsed.cardinality()
                    }
                    _ => return Ok(Value::Null),
                };
                let len = i32::try_from(card).map_err(|_| Error::NumericOverflow)?;
                Ok(Value::Int32(len))
            }
            "STRING_TO_ARRAY" => {
                if !(2..=3).contains(&args.len()) {
                    return Err(invalid("STRING_TO_ARRAY requires 2 or 3 arguments"));
                }
                let input = eval(&args[0])?;
                let delim = eval(&args[1])?;
                let null_str = match args.get(2) {
                    Some(a) => match eval(a)? {
                        Value::Null => None,
                        Value::Text(s) => Some(s.to_string()),
                        other => {
                            return Err(invalid(format!(
                                "STRING_TO_ARRAY null_string must be Text, found {:?}",
                                value_data_type(&other)
                            )));
                        }
                    },
                    None => None,
                };
                let Value::Text(s) = input else {
                    return Ok(Value::Null);
                };
                if s.is_empty() {
                    return Ok(Value::Array(rizzdb_core::ArrayVal::empty(
                        rizzdb_core::ArrayElemType::Text,
                    )));
                }
                let mut elems: Vec<Value> = Vec::new();
                let mut split_guard = Reservation::new(rc);
                let mut split_bytes = 0usize;
                match delim {
                    Value::Null => {
                        for (idx, c) in s.chars().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            let add = std::mem::size_of::<Value>()
                                .saturating_add(c.len_utf8())
                                .saturating_add(16);
                            split_bytes = split_bytes.saturating_add(add);
                            if split_bytes > MAX_SCALAR_STRING_BYTES {
                                return Err(Error::MemoryBudgetExceeded {
                                    used: split_bytes,
                                    budget: MAX_SCALAR_STRING_BYTES,
                                });
                            }
                            split_guard.grow(add)?;
                            let mut buf = [0u8; 4];
                            let cs = c.encode_utf8(&mut buf);
                            if null_str.as_deref() == Some(cs) {
                                elems.push(Value::Null);
                            } else {
                                elems.push(Value::text(cs));
                            }
                        }
                    }
                    Value::Text(d) if d.is_empty() => {
                        let add = std::mem::size_of::<Value>().saturating_add(s.len());
                        split_guard.grow(add)?;
                        let v = if null_str.as_deref() == Some(s.as_ref()) {
                            Value::Null
                        } else {
                            Value::Text(s.clone())
                        };
                        elems.push(v);
                    }
                    Value::Text(d) => {
                        for (idx, part) in s.split(d.as_ref()).enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            let add = std::mem::size_of::<Value>()
                                .saturating_add(part.len())
                                .saturating_add(16);
                            split_bytes = split_bytes.saturating_add(add);
                            if split_bytes > MAX_SCALAR_STRING_BYTES {
                                return Err(Error::MemoryBudgetExceeded {
                                    used: split_bytes,
                                    budget: MAX_SCALAR_STRING_BYTES,
                                });
                            }
                            split_guard.grow(add)?;
                            if null_str.as_deref() == Some(part) {
                                elems.push(Value::Null);
                            } else {
                                elems.push(Value::text(part));
                            }
                        }
                    }
                    other => {
                        return Err(invalid(format!(
                            "STRING_TO_ARRAY delimiter must be Text, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                }
                drop(split_guard);
                build_pg_array_values(rc, rizzdb_core::ArrayElemType::Text, &elems)
            }
            "ARRAY_APPEND" => {
                if args.len() != 2 {
                    return Err(invalid("ARRAY_APPEND requires 2 arguments"));
                }
                let arr_val = eval(&args[0])?;
                let elem_val = eval(&args[1])?;
                match arr_val {
                    Value::Null => {
                        let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                        build_pg_array_values(rc, elem, &[elem_val])
                    }
                    Value::Array(a) => {
                        if a.ndims() > 1 {
                            return Err(invalid(
                                "ARRAY_APPEND is only supported on 1-dimensional arrays",
                            ));
                        }
                        let elem = a.elem_type();
                        let lb = a.dim_lower(1).unwrap_or(1);
                        let target_dt = elem.to_data_type();
                        let coerced = if elem_val == Value::Null || target_dt.admits(&elem_val) {
                            elem_val
                        } else {
                            rizzdb_core::CastRegistry::cast_scalar_with_enums(
                                elem_val,
                                target_dt,
                                rc.time_zone(),
                                Some(&|id| rc.enum_def(id)),
                            )?
                        };
                        let est = a
                            .byte_len()
                            .saturating_add(coerced.heap_bytes())
                            .saturating_add(
                                a.cardinality().saturating_mul(std::mem::size_of::<Value>()),
                            )
                            .saturating_add(64);
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        let mut vals = Vec::with_capacity((a.cardinality() + 1).min(1 << 16));
                        for (idx, v) in a.iter().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            vals.push(v);
                        }
                        vals.push(coerced);
                        let res =
                            rizzdb_core::ArrayVal::from_values(elem, &[vals.len()], &[lb], &vals)?;
                        if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: res.byte_len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        Ok(Value::Array(res))
                    }
                    Value::Text(raw) => {
                        let (mut parsed, _parse_guard) = parse_pg_array_metered(rc, &raw)?;
                        if parsed.dims.len() > 1 {
                            return Err(invalid(
                                "ARRAY_APPEND is only supported on 1-dimensional arrays",
                            ));
                        }
                        let elem_opt = match &elem_val {
                            Value::Null => None,
                            Value::Text(s) => Some(s.to_string()),
                            other => {
                                other.pg_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))
                            }
                        };
                        let est = raw
                            .len()
                            .saturating_add(elem_opt.as_ref().map_or(0, String::len))
                            .saturating_add(64);
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        if parsed.dims.is_empty() {
                            parsed.dims.push(1);
                            parsed.lower_bounds.push(1);
                        } else {
                            parsed.dims[0] += 1;
                        }
                        parsed.elems.push(elem_opt);
                        let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                        let res = rizzdb_core::ArrayVal::from_pg_array(elem, &parsed)?;
                        if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: res.byte_len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        Ok(Value::Array(res))
                    }
                    other => Err(invalid(format!(
                        "ARRAY_APPEND expects an array, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "ARRAY_PREPEND" => {
                if args.len() != 2 {
                    return Err(invalid("ARRAY_PREPEND requires 2 arguments"));
                }
                let elem_val = eval(&args[0])?;
                let arr_val = eval(&args[1])?;
                match arr_val {
                    Value::Null => {
                        let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                        build_pg_array_values(rc, elem, &[elem_val])
                    }
                    Value::Array(a) => {
                        if a.ndims() > 1 {
                            return Err(invalid(
                                "ARRAY_PREPEND is only supported on 1-dimensional arrays",
                            ));
                        }
                        let elem = a.elem_type();
                        let lb = a.dim_lower(1).unwrap_or(1);
                        let target_dt = elem.to_data_type();
                        let coerced = if elem_val == Value::Null || target_dt.admits(&elem_val) {
                            elem_val
                        } else {
                            rizzdb_core::CastRegistry::cast_scalar_with_enums(
                                elem_val,
                                target_dt,
                                rc.time_zone(),
                                Some(&|id| rc.enum_def(id)),
                            )?
                        };
                        let est = a
                            .byte_len()
                            .saturating_add(coerced.heap_bytes())
                            .saturating_add(
                                a.cardinality().saturating_mul(std::mem::size_of::<Value>()),
                            )
                            .saturating_add(64);
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        let mut vals = Vec::with_capacity((a.cardinality() + 1).min(1 << 16));
                        vals.push(coerced);
                        for (idx, v) in a.iter().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            vals.push(v);
                        }
                        let res =
                            rizzdb_core::ArrayVal::from_values(elem, &[vals.len()], &[lb], &vals)?;
                        if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: res.byte_len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        Ok(Value::Array(res))
                    }
                    Value::Text(raw) => {
                        let (mut parsed, _parse_guard) = parse_pg_array_metered(rc, &raw)?;
                        if parsed.dims.len() > 1 {
                            return Err(invalid(
                                "ARRAY_PREPEND is only supported on 1-dimensional arrays",
                            ));
                        }
                        let elem_opt = match &elem_val {
                            Value::Null => None,
                            Value::Text(s) => Some(s.to_string()),
                            other => {
                                other.pg_text_with_enums(rc.time_zone(), &|id| rc.enum_def(id))
                            }
                        };
                        let est = raw
                            .len()
                            .saturating_add(elem_opt.as_ref().map_or(0, String::len))
                            .saturating_add(64);
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        if parsed.dims.is_empty() {
                            parsed.dims.push(1);
                            parsed.lower_bounds.push(1);
                        } else {
                            parsed.dims[0] += 1;
                        }
                        parsed.elems.insert(0, elem_opt);
                        let elem = infer_array_elem_type(std::slice::from_ref(&elem_val));
                        let res = rizzdb_core::ArrayVal::from_pg_array_with_enums(
                            elem,
                            &parsed,
                            rc.time_zone(),
                            &|id| rc.enum_def(id),
                        )?;
                        if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: res.byte_len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        Ok(Value::Array(res))
                    }
                    other => Err(invalid(format!(
                        "ARRAY_PREPEND expects an array, found {:?}",
                        value_data_type(&other)
                    ))),
                }
            }
            "ARRAY_CAT" => {
                if args.len() != 2 {
                    return Err(invalid("ARRAY_CAT requires 2 arguments"));
                }
                let left = eval(&args[0])?;
                let right = eval(&args[1])?;
                match (left, right) {
                    (Value::Null, Value::Null) => Ok(Value::Null),
                    (Value::Null, v) | (v, Value::Null) => Ok(v),
                    (Value::Array(la), Value::Array(ra)) => {
                        if la.ndims() == 0 {
                            return Ok(Value::Array(ra));
                        }
                        if ra.ndims() == 0 {
                            return Ok(Value::Array(la));
                        }
                        let mut ldims = la.dims();
                        let rdims = ra.dims();
                        if ldims.len() != rdims.len() || ldims[1..] != rdims[1..] {
                            return Err(invalid("cannot concatenate incompatible arrays"));
                        }
                        let total_card = la.cardinality().saturating_add(ra.cardinality());
                        let est = la
                            .byte_len()
                            .saturating_add(ra.byte_len())
                            .saturating_add(total_card.saturating_mul(std::mem::size_of::<Value>()))
                            .saturating_add(64);
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        let elem = la.elem_type();
                        let target_dt = elem.to_data_type();
                        let lbounds = la.lbounds();
                        ldims[0] += rdims[0];
                        let mut vals = Vec::with_capacity(total_card.min(1 << 16));
                        for (idx, v) in la.iter().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            vals.push(v);
                        }
                        for (idx, v) in ra.iter().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            if v == Value::Null || target_dt.admits(&v) {
                                vals.push(v);
                            } else {
                                vals.push(rizzdb_core::CastRegistry::cast_scalar_with_enums(
                                    v,
                                    target_dt,
                                    rc.time_zone(),
                                    Some(&|id| rc.enum_def(id)),
                                )?);
                            }
                        }
                        let res =
                            rizzdb_core::ArrayVal::from_values(elem, &ldims, &lbounds, &vals)?;
                        if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: res.byte_len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        Ok(Value::Array(res))
                    }
                    (Value::Text(lraw), Value::Text(rraw)) => {
                        let est = lraw.len().saturating_add(rraw.len()).saturating_add(64);
                        let _guard = reserve_scalar_bytes(rc, est)?;
                        let (mut la, _lg) = parse_pg_array_metered(rc, &lraw)?;
                        let (ra, _rg) = parse_pg_array_metered(rc, &rraw)?;
                        if la.dims.is_empty() {
                            let res = rizzdb_core::ArrayVal::from_pg_array(
                                rizzdb_core::ArrayElemType::Text,
                                &ra,
                            )?;
                            return Ok(Value::Array(res));
                        }
                        if ra.dims.is_empty() {
                            let res = rizzdb_core::ArrayVal::from_pg_array(
                                rizzdb_core::ArrayElemType::Text,
                                &la,
                            )?;
                            return Ok(Value::Array(res));
                        }
                        if la.dims.len() != ra.dims.len() || la.dims[1..] != ra.dims[1..] {
                            return Err(invalid("cannot concatenate incompatible arrays"));
                        }
                        la.dims[0] += ra.dims[0];
                        la.elems.extend(ra.elems);
                        let res = rizzdb_core::ArrayVal::from_pg_array(
                            rizzdb_core::ArrayElemType::Text,
                            &la,
                        )?;
                        if res.byte_len() > MAX_SCALAR_STRING_BYTES {
                            return Err(Error::MemoryBudgetExceeded {
                                used: res.byte_len(),
                                budget: MAX_SCALAR_STRING_BYTES,
                            });
                        }
                        Ok(Value::Array(res))
                    }
                    _ => Err(invalid("ARRAY_CAT expects array arguments")),
                }
            }
            "ARRAY_POSITION" => eval_array_position(args, None, rc),
            "PG_ARRAY_INDEX" => {
                if args.len() != 2 {
                    return Err(invalid("array subscript requires 2 operands"));
                }
                let arr = eval(&args[0])?;
                let idx = eval(&args[1])?;
                let Some(idx) = idx.as_i64().and_then(|i| i32::try_from(i).ok()) else {
                    return Ok(Value::Null);
                };
                match arr {
                    Value::Array(a) => a.subscript(&[idx]),
                    Value::Text(raw) => eval_array_subscript_text(rc, &raw, DataType::Text, idx),
                    _ => Ok(Value::Null),
                }
            }
            _ => {
                matched = false;
                Ok(Value::Null)
            }
        }
    })();
    matched.then_some(res)
}

/// Evaluates `raw[idx]` on a text-encoded PostgreSQL array using metered, cancellable parsing
/// (single parse via [`parse_pg_array_metered`]).
pub fn eval_array_subscript_text(
    rc: &dyn Resources,
    raw: &str,
    elem_dt: DataType,
    idx: i32,
) -> Result<Value> {
    let (parsed, _guard) = parse_pg_array_metered(rc, raw)?;
    parsed.subscript_1d(elem_dt, idx)
}

/// Evaluates `ARRAY_POSITION(arr, target [, start])` using typed SQL equality when `elem_dt` is
/// known (handling `TIMESTAMPTZ[]`, mixed-scale `NUMERIC[]`, and cross-numeric matches) and
/// checked start-bound arithmetic.
pub fn eval_array_position(
    args: &[Value],
    elem_dt: Option<DataType>,
    rc: &dyn Resources,
) -> Result<Value> {
    if !(2..=3).contains(&args.len()) {
        return Err(invalid("ARRAY_POSITION requires 2 or 3 arguments"));
    }
    let start = match args.get(2) {
        Some(a) => match a.as_i64() {
            Some(v) => Some(v),
            None => return Ok(Value::Null),
        },
        None => None,
    };
    if let Value::Array(a) = &args[0] {
        if a.ndims() == 0 {
            return Ok(Value::Null);
        }
        if a.ndims() != 1 {
            return Err(invalid(
                "searching for elements in multidimensional arrays is not supported",
            ));
        }
        let lb = i64::from(a.dim_lower(1).unwrap_or(1));
        let start_idx = match start {
            Some(s) if s > lb => match s.checked_sub(lb).and_then(|d| usize::try_from(d).ok()) {
                Some(idx) => idx,
                None => return Ok(Value::Null),
            },
            _ => 0,
        };
        let target = &args[1];
        if *target == Value::Null {
            for (i, elem) in a.iter().enumerate().skip(start_idx) {
                if (i & 0x3ff) == 0 {
                    rc.check_cancel()?;
                }
                if elem == Value::Null {
                    let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                    return Ok(Value::Int32(pos));
                }
            }
            return Ok(Value::Null);
        }
        let dt = elem_dt.unwrap_or_else(|| a.elem_type().to_data_type());
        let target_val = match target {
            Value::Text(s) if dt != DataType::Text => dt.parse_array_element(s)?,
            other => other.clone(),
        };
        for (i, elem) in a.iter().enumerate().skip(start_idx) {
            if (i & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if elem != Value::Null
                && safe_sql_cmp(&elem, &target_val, rc.time_zone())? == Some(Ordering::Equal)
            {
                let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                return Ok(Value::Int32(pos));
            }
        }
        return Ok(Value::Null);
    }
    let Value::Text(raw) = &args[0] else {
        return Ok(Value::Null);
    };
    let (parsed, _guard) = parse_pg_array_metered(rc, raw)?;
    if parsed.dims.is_empty() {
        return Ok(Value::Null);
    }
    if parsed.dims.len() != 1 {
        return Err(invalid(
            "searching for elements in multidimensional arrays is not supported",
        ));
    }
    let lb = i64::from(parsed.lower_bounds[0]);
    let start_idx = match start {
        Some(s) if s > lb => match s.checked_sub(lb).and_then(|d| usize::try_from(d).ok()) {
            Some(idx) => idx,
            None => return Ok(Value::Null),
        },
        _ => 0,
    };
    let target = &args[1];
    if *target == Value::Null {
        for (i, elem) in parsed.elems.iter().enumerate().skip(start_idx) {
            if (i & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if elem.is_none() {
                let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                return Ok(Value::Int32(pos));
            }
        }
        return Ok(Value::Null);
    }
    if let Some(dt) = elem_dt {
        let target_val = match target {
            Value::Text(s) if dt != DataType::Text => dt.parse_array_element(s)?,
            other => other.clone(),
        };
        for (i, elem) in parsed.elems.iter().enumerate().skip(start_idx) {
            if (i & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if let Some(s) = elem {
                let elem_val = dt.parse_array_element(s)?;
                if safe_sql_cmp(&elem_val, &target_val, rc.time_zone())? == Some(Ordering::Equal) {
                    let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
                    return Ok(Value::Int32(pos));
                }
            }
        }
        return Ok(Value::Null);
    }
    let target_opt = match target {
        Value::Null => None,
        Value::Text(s) => Some(s.to_string()),
        other => other.pg_text(),
    };
    for (i, elem) in parsed.elems.iter().enumerate().skip(start_idx) {
        if (i & 0x3ff) == 0 {
            rc.check_cancel()?;
        }
        if elem == &target_opt {
            let pos = i32::try_from(lb + i as i64).map_err(|_| Error::NumericOverflow)?;
            return Ok(Value::Int32(pos));
        }
    }
    Ok(Value::Null)
}

/// Infers an [`rizzdb_core::ArrayElemType`] from the first non-null value in `values`
/// (defaulting to [`rizzdb_core::ArrayElemType::Text`]).
pub fn infer_array_elem_type(values: &[Value]) -> rizzdb_core::ArrayElemType {
    values
        .iter()
        .find_map(|v| {
            if *v == Value::Null {
                None
            } else {
                DataType::of_literal(v).and_then(rizzdb_core::ArrayElemType::from_data_type)
            }
        })
        .unwrap_or(rizzdb_core::ArrayElemType::Text)
}

/// Builds a typed 1D [`Value::Array`] with cooperative cancellation and `QueryMemoryPool` +
/// `MAX_SCALAR_STRING_BYTES` enforcement.
pub fn build_pg_array_values(
    rc: &dyn Resources,
    elem: rizzdb_core::ArrayElemType,
    values: &[Value],
) -> Result<Value> {
    let target_dt = elem.to_data_type();
    let mut coerced = Vec::with_capacity(values.len());
    let mut est_bytes = 12usize;
    let mut guard = Reservation::new(rc);
    for (idx, val) in values.iter().enumerate() {
        if (idx & 255) == 0 {
            rc.check_cancel()?;
        }
        let v = if *val == Value::Null || target_dt.admits(val) {
            val.clone()
        } else {
            rizzdb_core::CastRegistry::cast_scalar_with_enums(
                val.clone(),
                target_dt,
                rc.time_zone(),
                Some(&|id| rc.enum_def(id)),
            )?
        };
        let added = rizzdb_core::query_memory::value_bytes(&v).max(8);
        est_bytes = est_bytes.saturating_add(added);
        if est_bytes > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
        guard.grow(added)?;
        coerced.push(v);
    }
    let arr = rizzdb_core::ArrayVal::from_1d(elem, &coerced)?;
    if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
        return Err(invalid(format!(
            "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
        )));
    }
    Ok(Value::Array(arr))
}

/// Builds a multidimensional [`Value::Array`] by stacking rectangular sub-arrays.
pub fn build_multidim_array(
    rc: &dyn Resources,
    elem: rizzdb_core::ArrayElemType,
    values: &[Value],
) -> Result<Value> {
    let target_dt = elem.to_data_type();
    let mut sub_dims: Option<Vec<usize>> = None;
    let mut sub_lbounds: Option<Vec<i32>> = None;
    let mut flat: Vec<Value> = Vec::new();
    let mut est_bytes = 12usize;
    let mut guard = Reservation::new(rc);
    for (idx, v) in values.iter().enumerate() {
        if (idx & 63) == 0 {
            rc.check_cancel()?;
        }
        let sub = match v {
            Value::Array(a) => a.clone(),
            Value::Text(s) => {
                let mut parse_guard = Reservation::new(rc);
                let mut check_cancel = || rc.check_cancel();
                let mut reserve_bytes = |bytes: usize| parse_guard.grow(bytes);
                rizzdb_core::ArrayVal::parse_pg_text_with_hooks(
                    elem,
                    s,
                    rc.time_zone(),
                    &|id| rc.enum_def(id),
                    &mut check_cancel,
                    &mut reserve_bytes,
                )?
            }
            Value::Null => {
                return Err(invalid(
                    "multidimensional arrays must have array expressions with matching dimensions",
                ));
            }
            other => {
                return Err(invalid(format!(
                    "cannot mix array and scalar {:?} in ARRAY constructor",
                    value_data_type(other)
                )));
            }
        };
        let d = sub.dims();
        if let Some(ref expected) = sub_dims {
            if *expected != d {
                return Err(invalid(
                    "multidimensional arrays must have array expressions with matching dimensions",
                ));
            }
        } else {
            sub_dims = Some(d);
            sub_lbounds = Some(sub.lbounds());
        }
        let added = sub.byte_len().saturating_add(
            sub.cardinality()
                .saturating_mul(std::mem::size_of::<Value>()),
        );
        est_bytes = est_bytes.saturating_add(added);
        if est_bytes > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
        guard.grow(added)?;
        for (item_idx, item) in sub.iter().enumerate() {
            if (item_idx & 0x3ff) == 0 {
                rc.check_cancel()?;
            }
            if item == Value::Null || target_dt.admits(&item) {
                flat.push(item);
            } else {
                flat.push(rizzdb_core::CastRegistry::cast_scalar_with_enums(
                    item,
                    target_dt,
                    rc.time_zone(),
                    Some(&|id| rc.enum_def(id)),
                )?);
            }
        }
    }
    let inner_dims = sub_dims.unwrap_or_default();
    let inner_lbounds = sub_lbounds.unwrap_or_default();
    if inner_dims.is_empty() {
        return Ok(Value::Array(rizzdb_core::ArrayVal::empty(elem)));
    }
    let inner_card: usize = inner_dims.iter().product();
    let outer_len = flat.len() / inner_card;
    let mut dims = Vec::with_capacity(1 + inner_dims.len());
    dims.push(outer_len);
    dims.extend_from_slice(&inner_dims);
    let mut lbounds = Vec::with_capacity(1 + inner_lbounds.len());
    lbounds.push(1);
    lbounds.extend_from_slice(&inner_lbounds);
    let arr = rizzdb_core::ArrayVal::from_values(elem, &dims, &lbounds, &flat)?;
    if arr.byte_len() > MAX_SCALAR_STRING_BYTES {
        return Err(invalid(format!(
            "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
        )));
    }
    Ok(Value::Array(arr))
}

/// Builds a 1D [`Value::Array`] from a sequence of SQL values with cooperative cancellation and
/// `QueryMemoryPool` + `MAX_SCALAR_STRING_BYTES` enforcement.
pub fn format_pg_array_values(rc: &dyn Resources, values: &[Value]) -> Result<Value> {
    let elem = infer_array_elem_type(values);
    build_pg_array_values(rc, elem, values)
}
