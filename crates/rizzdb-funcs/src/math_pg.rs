//! Math, temporal, pattern-matching, JSON-builder, and PostgreSQL compatibility scalar functions (`ADR-0062`).

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{DataType, Error, Result, Value};

use super::array::{build_pg_array_values, infer_array_elem_type};
use super::helpers::{
    LikeToken, eval_math_f64, eval_pg_array_cmp, like_match_escape, parse_pg_array_metered,
    push_json_quoted_checked, push_scalar_str_checked,
};
use super::{MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, value_data_type};

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    let mut matched = true;
    let res = (|| -> Result<Value> {
        let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
        match name {
            "MOD" => {
                if args.len() != 2 {
                    return Err(invalid("MOD requires exactly 2 arguments"));
                }
                let a = eval(&args[0])?;
                let b = eval(&args[1])?;
                Value::eval_numeric_arith(rizzdb_core::NumericOp::Rem, a, b)
            }
            "ROUND" => {
                if args.len() != 1 && args.len() != 2 {
                    return Err(invalid("ROUND requires 1 or 2 arguments"));
                }
                let v = eval(&args[0])?;
                let digits = if args.len() == 2 {
                    match eval(&args[1])? {
                        Value::Null => return Ok(Value::Null),
                        d if d.as_i64().is_some() => d.as_i64().expect("checked integer"),
                        other => {
                            return Err(invalid(format!(
                                "ROUND second argument must be integer, found {:?}",
                                value_data_type(&other)
                            )));
                        }
                    }
                } else {
                    0
                };
                v.eval_round(digits)
            }
            "FLOOR" => {
                if args.len() != 1 {
                    return Err(invalid("FLOOR requires exactly 1 argument"));
                }
                eval(&args[0])?.eval_floor()
            }
            "CEIL" | "CEILING" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires exactly 1 argument")));
                }
                eval(&args[0])?.eval_ceil()
            }
            "SQRT" => {
                if args.len() != 1 {
                    return Err(invalid("SQRT requires exactly 1 argument"));
                }
                let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                    return Ok(Value::Null);
                };
                if x < 0.0 {
                    return Err(Error::InvalidArgumentForPower {
                        kind: rizzdb_core::PowerErrorKind::NegativeSqrt,
                    });
                }
                Ok(Value::float(x.sqrt()))
            }
            "POWER" | "POW" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires exactly 2 arguments")));
                }
                let Some(base) = eval_math_f64(eval(&args[0])?)? else {
                    return Ok(Value::Null);
                };
                let Some(exp) = eval_math_f64(eval(&args[1])?)? else {
                    return Ok(Value::Null);
                };
                if base == 0.0 && exp < 0.0 {
                    return Err(Error::InvalidArgumentForPower {
                        kind: rizzdb_core::PowerErrorKind::ZeroToNegativePower,
                    });
                }
                if base < 0.0 && exp.is_finite() && exp.fract() != 0.0 {
                    return Err(Error::InvalidArgumentForPower {
                        kind: rizzdb_core::PowerErrorKind::NegativeToNonIntegerPower,
                    });
                }
                let out = base.powf(exp);
                if base.is_finite() && exp.is_finite() && !out.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float(out))
            }
            "EXP" => {
                if args.len() != 1 {
                    return Err(invalid("EXP requires exactly 1 argument"));
                }
                let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                    return Ok(Value::Null);
                };
                let out = x.exp();
                if x.is_finite() && !out.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float(out))
            }
            "LN" => {
                if args.len() != 1 {
                    return Err(invalid("LN requires exactly 1 argument"));
                }
                let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                    return Ok(Value::Null);
                };
                if x <= 0.0 {
                    return Err(Error::InvalidArgumentForLogarithm);
                }
                Ok(Value::float(x.ln()))
            }
            "CURRENT_TIMESTAMP" => {
                if args.len() > 1 {
                    return Err(invalid("CURRENT_TIMESTAMP accepts at most 1 argument"));
                }
                let mut micros = rc.statement_micros();
                if let Some(arg) = args.first() {
                    let prec = match eval(arg)? {
                        v if v.as_i64().is_some_and(|p| (0..=6).contains(&p)) => {
                            v.as_i64().expect("checked integer") as u32
                        }
                        other => {
                            return Err(invalid(format!(
                                "CURRENT_TIMESTAMP precision must be integer 0..=6, found {other:?}"
                            )));
                        }
                    };
                    if prec < 6 {
                        let step = 10_i64.pow(6 - prec);
                        micros = micros.div_euclid(step) * step;
                    }
                }
                Value::from_utc_micros(micros)
            }
            "NOW" => {
                if !args.is_empty() {
                    return Err(invalid("NOW takes no arguments"));
                }
                Value::from_utc_micros(rc.statement_micros())
            }
            "GEN_RANDOM_UUID" => {
                if !args.is_empty() {
                    return Err(invalid("GEN_RANDOM_UUID takes no arguments"));
                }
                let hi = rc.random_u64().to_be_bytes();
                let lo = rc.random_u64().to_be_bytes();
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&hi);
                bytes[8..].copy_from_slice(&lo);
                bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
                bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122/9562 variant
                Ok(Value::Uuid(bytes))
            }
            "CURRENT_DATE" => {
                if !args.is_empty() {
                    return Err(invalid("CURRENT_DATE takes no arguments"));
                }
                Value::date_from_utc_micros_in_tz(rc.statement_micros(), rc.time_zone())
            }
            "PG_AT_TIME_ZONE" => {
                if args.len() != 2 {
                    return Err(invalid("AT TIME ZONE requires exactly 2 arguments"));
                }
                let val = eval(&args[0])?;
                let tz_spec = eval(&args[1])?;
                Value::eval_at_time_zone(&val, &tz_spec)
            }
            "DATE_TRUNC" => {
                if !matches!(args.len(), 2 | 3) {
                    return Err(invalid("DATE_TRUNC requires 2 or 3 arguments"));
                }
                let field = eval(&args[0])?;
                let source = eval(&args[1])?;
                if args.len() == 3 {
                    let tz_val = eval(&args[2])?;
                    if field == Value::Null || source == Value::Null || tz_val == Value::Null {
                        return Ok(Value::Null);
                    }
                    let Value::Text(field_str) = field else {
                        return Err(invalid(format!(
                            "DATE_TRUNC field must be Text, found {:?}",
                            value_data_type(&field)
                        )));
                    };
                    let Value::Text(tz_str) = tz_val else {
                        return Err(invalid(format!(
                            "DATE_TRUNC time zone must be Text, found {:?}",
                            value_data_type(&tz_val)
                        )));
                    };
                    let tz = rizzdb_core::TimeZone::parse(&tz_str)?;
                    let coerced =
                        source.coerce_to_type_in_tz(DataType::Timestamptz, rc.time_zone())?;
                    return coerced.eval_date_trunc_in_tz(&field_str, &tz);
                }
                if field == Value::Null || source == Value::Null {
                    return Ok(Value::Null);
                }
                let Value::Text(field_str) = field else {
                    return Err(invalid(format!(
                        "DATE_TRUNC field must be Text, found {:?}",
                        value_data_type(&field)
                    )));
                };
                source.eval_date_trunc_in_tz(&field_str, rc.time_zone())
            }
            "EXTRACT" | "DATE_PART" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires exactly 2 arguments")));
                }
                let field = eval(&args[0])?;
                let source = eval(&args[1])?;
                if field == Value::Null || source == Value::Null {
                    return Ok(Value::Null);
                }
                let Value::Text(field_str) = field else {
                    return Err(invalid(format!(
                        "{name} field must be Text, found {:?}",
                        value_data_type(&field)
                    )));
                };
                source.eval_extract_in_tz(&field_str, rc.time_zone())
            }
            "DATE_BIN" => {
                if args.len() != 3 {
                    return Err(invalid("DATE_BIN requires exactly 3 arguments"));
                }
                let stride_val = eval(&args[0])?;
                let source_val = eval(&args[1])?;
                let origin_val = eval(&args[2])?;
                Value::eval_date_bin(&stride_val, &source_val, &origin_val)
            }
            "MAKE_DATE" => {
                if args.len() != 3 {
                    return Err(invalid("MAKE_DATE requires exactly 3 arguments"));
                }
                let (yv, mv, dv) = (eval(&args[0])?, eval(&args[1])?, eval(&args[2])?);
                if yv == Value::Null || mv == Value::Null || dv == Value::Null {
                    return Ok(Value::Null);
                }
                let as_i32 = |v: &Value, label: &str| -> Result<i32> {
                    let n = v.as_i64().ok_or_else(|| {
                        invalid(format!(
                            "MAKE_DATE {label} must be integer, found {:?}",
                            value_data_type(v)
                        ))
                    })?;
                    i32::try_from(n).map_err(|_| Error::InvalidParameterValue {
                        message: format!("MAKE_DATE {label} out of range: {n}"),
                    })
                };
                Value::eval_make_date(
                    as_i32(&yv, "year")?,
                    as_i32(&mv, "month")?,
                    as_i32(&dv, "day")?,
                )
            }
            "MAKE_TIME" => {
                if args.len() != 3 {
                    return Err(invalid("MAKE_TIME requires exactly 3 arguments"));
                }
                let (hv, mv, sv) = (eval(&args[0])?, eval(&args[1])?, eval(&args[2])?);
                if hv == Value::Null || mv == Value::Null || sv == Value::Null {
                    return Ok(Value::Null);
                }
                let as_i32 = |v: &Value, label: &str| -> Result<i32> {
                    let n = v.as_i64().ok_or_else(|| {
                        invalid(format!(
                            "MAKE_TIME {label} must be integer, found {:?}",
                            value_data_type(v)
                        ))
                    })?;
                    i32::try_from(n).map_err(|_| Error::InvalidParameterValue {
                        message: format!("MAKE_TIME {label} out of range: {n}"),
                    })
                };
                let sec = eval_math_f64(sv)?.expect("non-null checked");
                let t = rizzdb_core::TimeMicros::from_hms_f64(
                    as_i32(&hv, "hour")?,
                    as_i32(&mv, "min")?,
                    sec,
                )?;
                Ok(Value::Time(t))
            }
            "MAKE_INTERVAL" => {
                if args.len() > 7 {
                    return Err(invalid("MAKE_INTERVAL accepts at most 7 arguments"));
                }
                let mut ints = [0i32; 6];
                for (idx, a) in args.iter().take(6).enumerate() {
                    let v = eval(a)?;
                    if v == Value::Null {
                        return Ok(Value::Null);
                    }
                    let n = v.as_i64().ok_or_else(|| {
                        invalid(format!(
                            "MAKE_INTERVAL argument {} must be integer, found {:?}",
                            idx + 1,
                            value_data_type(&v)
                        ))
                    })?;
                    ints[idx] = i32::try_from(n).map_err(|_| Error::InvalidParameterValue {
                        message: format!("MAKE_INTERVAL argument out of range: {n}"),
                    })?;
                }
                let secs = if let Some(a) = args.get(6) {
                    let Some(f) = eval_math_f64(eval(a)?)? else {
                        return Ok(Value::Null);
                    };
                    f
                } else {
                    0.0
                };
                let iv = rizzdb_core::Interval::make(
                    ints[0], ints[1], ints[2], ints[3], ints[4], ints[5], secs,
                )?;
                Ok(Value::Interval(iv))
            }
            "JUSTIFY_DAYS" | "JUSTIFY_HOURS" | "JUSTIFY_INTERVAL" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires exactly 1 argument")));
                }
                let v = eval(&args[0])?;
                if v == Value::Null {
                    return Ok(Value::Null);
                }
                let iv = match v {
                    Value::Interval(iv) => iv,
                    Value::Text(s) => rizzdb_core::Interval::parse(&s)?,
                    other => {
                        return Err(invalid(format!(
                            "{name} requires Interval argument, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                };
                let out = match name {
                    "JUSTIFY_DAYS" => iv.justify_days()?,
                    "JUSTIFY_HOURS" => iv.justify_hours()?,
                    _ => iv.justify_interval()?,
                };
                Ok(Value::Interval(out))
            }
            "VERSION" => {
                if !args.is_empty() {
                    return Err(invalid("VERSION takes no arguments"));
                }
                Ok(Value::text("PostgreSQL 19.0 (RizzDB)"))
            }
            "CURRENT_DATABASE" => {
                if !args.is_empty() {
                    return Err(invalid("CURRENT_DATABASE takes no arguments"));
                }
                Ok(Value::text("rizzdb"))
            }
            "CURRENT_SCHEMA" => {
                if !args.is_empty() {
                    return Err(invalid("CURRENT_SCHEMA takes no arguments"));
                }
                Ok(Value::text("public"))
            }
            "CURRENT_SCHEMAS" => {
                if args.len() != 1 {
                    return Err(invalid("CURRENT_SCHEMAS requires 1 boolean argument"));
                }
                let include_implicit = match eval(&args[0])? {
                    Value::Bool(b) => b,
                    Value::Null => return Ok(Value::Null),
                    other => {
                        return Err(invalid(format!(
                            "CURRENT_SCHEMAS expects Bool, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                };
                let vals: Vec<Value> = if include_implicit {
                    vec![Value::text("pg_catalog"), Value::text("public")]
                } else {
                    vec![Value::text("public")]
                };
                Ok(Value::Array(rizzdb_core::ArrayVal::from_1d(
                    rizzdb_core::ArrayElemType::Text,
                    &vals,
                )?))
            }
            "CURRENT_USER" | "SESSION_USER" => {
                if !args.is_empty() {
                    return Err(invalid(format!("{name} takes no arguments")));
                }
                Ok(Value::text("rizzdb"))
            }
            "PG_BACKEND_PID" => {
                if !args.is_empty() {
                    return Err(invalid("PG_BACKEND_PID takes no arguments"));
                }
                Ok(Value::Int64(i64::from(std::process::id())))
            }
            "PG_TABLE_IS_VISIBLE" | "PG_TYPE_IS_VISIBLE" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires 1 argument")));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    _ => Ok(Value::Bool(true)),
                }
            }
            "PG_GET_USERBYID" => {
                if args.len() != 1 {
                    return Err(invalid("PG_GET_USERBYID requires 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    _ => Ok(Value::text("rizzdb")),
                }
            }
            "FORMAT_TYPE" => {
                if args.len() != 2 {
                    return Err(invalid("FORMAT_TYPE requires 2 arguments"));
                }
                let oid = match eval(&args[0])? {
                    Value::Null => return Ok(Value::Null),
                    v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                    Value::Text(s) => s
                        .parse::<i64>()
                        .map_err(|_| invalid(format!("invalid type oid {s:?}")))?,
                    other => {
                        return Err(invalid(format!(
                            "FORMAT_TYPE expects integer oid, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                };
                let typmod = match eval(&args[1])? {
                    Value::Null => -1,
                    v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                    Value::Text(s) => s.parse::<i64>().unwrap_or(-1),
                    other => {
                        return Err(invalid(format!(
                            "FORMAT_TYPE expects integer typmod, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                };
                Ok(Value::text(&DataType::format_pg_type_oid(oid, typmod)))
            }
            "PG_TYPEOF" => {
                if args.len() != 2 {
                    return Err(invalid("pg_typeof requires exactly 1 argument"));
                }
                // Evaluate the operand so runtime errors such as 1/0 are still raised,
                // matching PostgreSQL's strict evaluation of pg_typeof(expr).
                let _ = eval(&args[0])?;
                eval(&args[1])
            }
            "PG_GET_EXPR" => {
                if !(2..=3).contains(&args.len()) {
                    return Err(invalid("PG_GET_EXPR requires 2 or 3 arguments"));
                }
                let expr_val = eval(&args[0])?;
                let _ = eval(&args[1])?;
                if let Some(a2) = args.get(2) {
                    let _ = eval(a2)?;
                }
                match expr_val {
                    Value::Null => Ok(Value::Null),
                    Value::Text(s) => Ok(Value::Text(s)),
                    other => Ok(Value::text(&other.format_text().unwrap_or_default())),
                }
            }
            "OBJ_DESCRIPTION" | "COL_DESCRIPTION" | "PG_GET_SERIAL_SEQUENCE" => {
                for a in args {
                    let _ = eval(a)?;
                }
                Ok(Value::Null)
            }
            "PG_ENCODING_TO_CHAR" => {
                if args.len() != 1 {
                    return Err(invalid("PG_ENCODING_TO_CHAR requires 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    _ => Ok(Value::text("UTF8")),
                }
            }
            "QUOTE_IDENT" => {
                if args.len() != 1 {
                    return Err(invalid("QUOTE_IDENT requires 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Null),
                    Value::Text(s) => {
                        let simple = !s.is_empty()
                            && s.bytes().enumerate().all(|(i, b)| {
                                b.is_ascii_lowercase() || b == b'_' || (i > 0 && b.is_ascii_digit())
                            });
                        if simple {
                            Ok(Value::Text(s))
                        } else {
                            let quotes = s.bytes().filter(|&b| b == b'"').count();
                            let out_len = s.len().saturating_add(quotes).saturating_add(2);
                            let _guard = reserve_scalar_bytes(rc, out_len)?;
                            // alloc-bounded: pre-reserved via reserve_scalar_bytes
                            let mut out = String::with_capacity(out_len);
                            out.push('"');
                            for ch in s.chars() {
                                if ch == '"' {
                                    out.push_str("\"\"");
                                } else {
                                    out.push(ch);
                                }
                            }
                            out.push('"');
                            Ok(Value::text(&out))
                        }
                    }
                    other => Ok(Value::text(&other.format_text().unwrap_or_default())),
                }
            }
            "CURRENT_SETTING" => {
                if !(1..=2).contains(&args.len()) {
                    return Err(invalid("CURRENT_SETTING requires 1 or 2 arguments"));
                }
                let key = match eval(&args[0])? {
                    Value::Null => return Ok(Value::Null),
                    Value::Text(s) => s.to_ascii_lowercase(),
                    other => {
                        return Err(invalid(format!(
                            "CURRENT_SETTING expects Text, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                };
                let missing_ok = match args.get(1) {
                    Some(a) => matches!(eval(a)?, Value::Bool(true)),
                    None => false,
                };
                let val = match key.as_str() {
                    "server_version" => Some("19.0 (RizzDB)"),
                    "server_version_num" => Some("190000"),
                    "server_encoding" | "client_encoding" => Some("UTF8"),
                    "standard_conforming_strings" => Some("on"),
                    "timezone" => Some(rc.time_zone().name()),
                    "datestyle" => Some("ISO, MDY"),
                    "intervalstyle" => Some("postgres"),
                    "search_path" => Some("\"$user\", public"),
                    "transaction_isolation" | "default_transaction_isolation" => {
                        Some("repeatable read")
                    }
                    "transaction_read_only" => Some(if rc.is_read_only() { "on" } else { "off" }),
                    "default_transaction_read_only" => Some("off"),
                    _ => None,
                };
                match val {
                    Some(v) => Ok(Value::text(v)),
                    None if missing_ok => Ok(Value::Null),
                    None => Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::UndefinedObject,
                        format!("unrecognized configuration parameter {key:?}"),
                    )),
                }
            }
            "PG_ARRAY" => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    rc.check_cancel()?;
                    vals.push(eval(a)?);
                }
                let elem = infer_array_elem_type(&vals);
                build_pg_array_values(rc, elem, &vals)
            }
            "PG_ARRAY_SUBQUERY" => {
                if args.len() != 1 {
                    return Err(invalid("ARRAY(subquery) requires 1 argument"));
                }
                match eval(&args[0])? {
                    Value::Null => Ok(Value::Array(rizzdb_core::ArrayVal::empty(
                        rizzdb_core::ArrayElemType::Text,
                    ))),
                    other => {
                        let elem = infer_array_elem_type(std::slice::from_ref(&other));
                        build_pg_array_values(rc, elem, &[other])
                    }
                }
            }
            "ARRAY_TO_STRING" => {
                if !(2..=3).contains(&args.len()) {
                    return Err(invalid("ARRAY_TO_STRING requires 2 or 3 arguments"));
                }
                let arr = eval(&args[0])?;
                let delim = eval(&args[1])?;
                let null_str_val = match args.get(2) {
                    Some(a2) => eval(a2)?,
                    None => Value::Null,
                };
                if arr == Value::Null || delim == Value::Null {
                    return Ok(Value::Null);
                }
                let delim_str = match &delim {
                    Value::Text(s) => s.as_ref(),
                    other => {
                        return Err(invalid(format!(
                            "ARRAY_TO_STRING delimiter must be Text, found {:?}",
                            value_data_type(other)
                        )));
                    }
                };
                let null_replacement: Option<&str> = match &null_str_val {
                    Value::Null => None,
                    Value::Text(s) => Some(s.as_ref()),
                    other => {
                        return Err(invalid(format!(
                            "ARRAY_TO_STRING null_string must be Text, found {:?}",
                            value_data_type(other)
                        )));
                    }
                };
                let mut out = String::new();
                let mut guard = Reservation::new(rc);
                let mut first = true;
                let mut push_piece = |piece: &str| -> Result<()> {
                    let extra = piece
                        .len()
                        .saturating_add(if first { 0 } else { delim_str.len() });
                    let next_len = out.len().saturating_add(extra);
                    if next_len > MAX_SCALAR_STRING_BYTES {
                        return Err(Error::MemoryBudgetExceeded {
                            used: next_len,
                            budget: MAX_SCALAR_STRING_BYTES,
                        });
                    }
                    guard.grow(extra)?;
                    if !first {
                        out.push_str(delim_str);
                    }
                    out.push_str(piece);
                    first = false;
                    Ok(())
                };
                match &arr {
                    Value::Array(a) => {
                        for (idx, val) in a.iter().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            match val {
                                Value::Null => {
                                    if let Some(repl) = null_replacement {
                                        push_piece(repl)?;
                                    }
                                }
                                other => {
                                    if let Some(s) = other.pg_text() {
                                        push_piece(&s)?;
                                    }
                                }
                            }
                        }
                    }
                    Value::Text(raw) => {
                        let (parsed, _parse_guard) = parse_pg_array_metered(rc, raw)?;
                        for (idx, elem) in parsed.elems.into_iter().enumerate() {
                            if (idx & 0x3ff) == 0 {
                                rc.check_cancel()?;
                            }
                            match elem {
                                Some(s) => push_piece(&s)?,
                                None => {
                                    if let Some(repl) = null_replacement {
                                        push_piece(repl)?;
                                    }
                                }
                            }
                        }
                    }
                    other => {
                        return Ok(Value::text(&other.format_text().unwrap_or_default()));
                    }
                }
                Ok(Value::text(&out))
            }
            "PG_ANY_EQ" => {
                if args.len() != 2 {
                    return Err(invalid("ANY() requires 2 operands"));
                }
                let lhs = eval(&args[0])?;
                let rhs = eval(&args[1])?;
                eval_pg_array_cmp(rc, CmpOp::Eq, false, lhs, rhs)
            }
            "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY" => {
                if args.len() != 3 {
                    return Err(invalid(format!("{name} requires 3 operands")));
                }
                let op_val = eval(&args[0])?;
                let Value::Text(tag) = op_val else {
                    return Err(invalid(format!("{name} expects operator tag")));
                };
                let op = match tag.as_ref() {
                    "=" => CmpOp::Eq,
                    "<>" => CmpOp::Ne,
                    "<" => CmpOp::Lt,
                    "<=" => CmpOp::Le,
                    ">" => CmpOp::Gt,
                    ">=" => CmpOp::Ge,
                    other => return Err(invalid(format!("unknown comparison operator {other:?}"))),
                };
                let lhs = eval(&args[1])?;
                let rhs = eval(&args[2])?;
                eval_pg_array_cmp(rc, op, name == "PG_CMP_ALL_ARRAY", lhs, rhs)
            }
            "PG_REGEX_MATCH" | "PG_REGEX_IMATCH" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                let lhs = eval(&args[0])?;
                let rhs = eval(&args[1])?;
                if lhs == Value::Null || rhs == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(text), Value::Text(pat)) = (lhs, rhs) else {
                    return Err(invalid("regex match requires Text operands"));
                };
                let case_insensitive = name == "PG_REGEX_IMATCH";
                Ok(Value::Bool(crate::regex::pg_regex_match(
                    rc,
                    &text,
                    &pat,
                    case_insensitive,
                )?))
            }
            "PG_LIKE_ESCAPE" | "PG_ILIKE_ESCAPE" => {
                if args.len() != 3 {
                    return Err(invalid(format!("{name} requires 3 arguments")));
                }
                let lhs = eval(&args[0])?;
                let rhs = eval(&args[1])?;
                let esc = eval(&args[2])?;
                if lhs == Value::Null || rhs == Value::Null || esc == Value::Null {
                    return Ok(Value::Null);
                }
                let (Value::Text(text), Value::Text(pat), Value::Text(esc_s)) = (lhs, rhs, esc)
                else {
                    return Err(invalid("LIKE ESCAPE requires Text operands"));
                };
                let mut esc_chars = esc_s.chars();
                let raw_esc = esc_chars.next();
                if esc_chars.next().is_some() {
                    return Err(invalid(
                        "invalid escape string: Escape string must be empty or one character",
                    ));
                }
                let ci = name == "PG_ILIKE_ESCAPE";
                let mut work_guard = Reservation::new(rc);
                let est_bytes = text
                    .len()
                    .saturating_add(pat.len())
                    .saturating_mul(std::mem::size_of::<char>() + usize::from(ci) * 2)
                    .saturating_add(pat.len().saturating_mul(std::mem::size_of::<LikeToken>()));
                work_guard.grow(est_bytes)?;
                let (t, p, esc_ch): (Vec<char>, Vec<char>, Option<char>) = if ci {
                    let folded_esc = raw_esc.and_then(|c| c.to_lowercase().next());
                    (
                        text.to_lowercase().chars().collect(),
                        pat.to_lowercase().chars().collect(),
                        folded_esc,
                    )
                } else {
                    (text.chars().collect(), pat.chars().collect(), raw_esc)
                };
                let matched = like_match_escape(rc, &t, &p, esc_ch)?;
                drop(work_guard);
                Ok(Value::Bool(matched))
            }
            "TO_REGTYPE" => {
                if args.len() != 1 {
                    return Err(invalid("TO_REGTYPE requires 1 argument"));
                }
                let Value::Text(s) = eval(&args[0])? else {
                    return Ok(Value::Null);
                };
                let bare = s
                    .trim()
                    .trim_matches('"')
                    .strip_prefix("pg_catalog.")
                    .unwrap_or(s.trim().trim_matches('"'));
                let oid = match bare.to_ascii_lowercase().as_str() {
                    "bool" | "boolean" => Some(16),
                    "bytea" => Some(17),
                    "name" => Some(19),
                    "int8" | "bigint" => Some(20),
                    "int2" | "smallint" => Some(21),
                    "int4" | "int" | "integer" => Some(23),
                    "text" => Some(25),
                    "oid" => Some(26),
                    "json" => Some(114),
                    "float4" | "real" => Some(700),
                    "float8" | "double precision" => Some(701),
                    "bpchar" | "char" | "character" => Some(1042),
                    "varchar" | "character varying" => Some(1043),
                    "date" => Some(1082),
                    "timestamp" | "timestamp without time zone" => Some(1114),
                    "timestamptz" | "timestamp with time zone" => Some(1184),
                    "numeric" | "decimal" => Some(1700),
                    "regclass" => Some(2205),
                    "regtype" => Some(2206),
                    "uuid" => Some(2950),
                    "jsonb" => Some(3802),
                    _ => None,
                };
                Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
            }
            "PG_GET_TRIGGERDEF" => {
                if !(1..=2).contains(&args.len()) {
                    return Err(invalid("PG_GET_TRIGGERDEF requires 1 or 2 arguments"));
                }
                for a in args {
                    let _ = eval(a)?;
                }
                Ok(Value::Null)
            }
            "PG_COLLATION_IS_VISIBLE" => {
                if args.len() != 1 {
                    return Err(invalid("PG_COLLATION_IS_VISIBLE requires 1 argument"));
                }
                let _ = eval(&args[0])?;
                Ok(Value::Bool(true))
            }
            "JSON_BUILD_OBJECT" | "JSONB_BUILD_OBJECT" => {
                let (pairs, rem) = args.as_chunks::<2>();
                if !rem.is_empty() {
                    return Err(invalid(
                        "JSON_BUILD_OBJECT requires an even number of arguments",
                    ));
                }
                let mut guard = Reservation::new(rc);
                let mut out = String::from("{");
                for pair in pairs {
                    if out.len() > 1 {
                        out.push(',');
                    }
                    let k = eval(&pair[0])?;
                    let v = eval(&pair[1])?;
                    let k_owned;
                    let k_str: &str = match &k {
                        Value::Text(s) => s.as_ref(),
                        Value::Null => {
                            return Err(invalid("JSON_BUILD_OBJECT key must not be NULL"));
                        }
                        other => {
                            k_owned = other.format_text().unwrap_or_default();
                            &k_owned
                        }
                    };
                    push_json_quoted_checked(rc, &mut out, k_str, &mut guard)?;
                    out.push(':');
                    match v {
                        Value::Null => push_scalar_str_checked(&mut out, "null", &mut guard)?,
                        Value::Bool(b) => push_scalar_str_checked(
                            &mut out,
                            if b { "true" } else { "false" },
                            &mut guard,
                        )?,
                        Value::Json(j) => {
                            push_scalar_str_checked(&mut out, j.as_str(), &mut guard)?
                        }
                        Value::Text(s) => push_json_quoted_checked(rc, &mut out, &s, &mut guard)?,
                        other => {
                            if let Some(num) = other.format_json_number() {
                                push_scalar_str_checked(&mut out, &num, &mut guard)?;
                            } else {
                                let s = other.format_text().unwrap_or_default();
                                push_json_quoted_checked(rc, &mut out, &s, &mut guard)?;
                            }
                        }
                    }
                }
                out.push('}');
                let parsed =
                    rizzdb_core::Json::parse_tracked(&out, rc.tracked_resources()).map(Value::Json);
                drop(guard);
                parsed
            }
            "PG_PARTITION_ROOT" => {
                if args.len() != 1 {
                    return Err(invalid("PG_PARTITION_ROOT requires 1 argument"));
                }
                // No table is partitioned, and the root of a relation that is neither a partition
                // nor partitioned is NULL.
                let _ = eval(&args[0])?;
                Ok(Value::Null)
            }
            "PG_RELATION_IS_PUBLISHABLE" => {
                if args.len() != 1 {
                    return Err(invalid("PG_RELATION_IS_PUBLISHABLE requires 1 argument"));
                }
                let _ = eval(&args[0])?;
                Ok(Value::Bool(false))
            }
            "PG_GET_STATISTICSOBJDEF_COLUMNS" => {
                if args.len() != 1 {
                    return Err(invalid(
                        "PG_GET_STATISTICSOBJDEF_COLUMNS requires 1 argument",
                    ));
                }
                let _ = eval(&args[0])?;
                Ok(Value::Null)
            }
            _ => {
                matched = false;
                Ok(Value::Null)
            }
        }
    })();
    matched.then_some(res)
}
