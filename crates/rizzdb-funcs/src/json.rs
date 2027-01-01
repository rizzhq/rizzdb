//! PostgreSQL `JSONB` / `JSON` operator and scalar function evaluation (`ADR-0062`, `ADR-0080`).

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::json::{
    MAX_JSON_NESTING_DEPTH, json_array_length_with_resources, json_concat_with_resources,
    json_contains_with_resources, json_delete_index_with_resources, json_delete_key_with_resources,
    json_delete_keys_with_resources, json_delete_path_with_resources, json_escaped_len,
    json_extract_path_raw_with_resources, json_extract_path_text_with_resources,
    json_has_all_keys_with_resources, json_has_any_key_with_resources, json_has_key_with_resources,
    json_set_with_resources, json_strip_nulls_with_resources, json_typeof_with_resources,
    value_to_json_string_with_enums_max_depth_capped_with_resources,
    value_to_json_with_enums_capped_with_resources,
};
use rizzdb_core::{Error, Json, QueryErrorKind, Result, Value};

use super::helpers::{
    decode_array_values_metered, push_json_quoted_checked, push_scalar_str_checked,
};
use super::{MAX_SCALAR_STRING_BYTES, invalid, value_data_type};

/// Enforces the per-value scalar byte cap without double-charging `QueryMemoryPool` when the
/// underlying `json::ops` `*_with_resources` helper reserves output and scratch memory directly.
#[inline]
fn check_scalar_len(bytes: usize) -> Result<()> {
    if bytes > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: bytes,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    Ok(())
}

/// Extracts a 1-D `text[]` array argument into `Vec<Option<String>>` (preserving element `NULL`s),
/// metering decoded and copied array memory against `rc` and rejecting multi-dimensional arrays
/// with `2202E` (`InvalidParameterValue` / array subscript).
fn extract_text_array<'a>(
    rc: &'a dyn Resources,
    val: &Value,
    func: &str,
) -> Result<(Vec<Option<String>>, Reservation<'a>)> {
    match val {
        Value::Array(arr) => {
            if arr.ndims() > 1 {
                return Err(Error::InvalidParameterValue {
                    message: format!("{func}: wrong number of array subscripts"),
                });
            }
            let (vals, mut guard) = decode_array_values_metered(rc, arr)?;
            if rc.metered() {
                guard.grow(
                    vals.len()
                        .saturating_mul(std::mem::size_of::<Option<String>>()),
                )?;
            }
            let mut out = Vec::with_capacity(vals.len().min(4096));
            for (idx, elem) in vals.into_iter().enumerate() {
                if (idx & 0xff) == 0 {
                    rc.check_cancel()?;
                }
                match elem {
                    Value::Null => out.push(None),
                    Value::Text(s) => out.push(Some(s.to_string())),
                    other => {
                        return Err(Error::query_error(
                            QueryErrorKind::DatatypeMismatch,
                            format!(
                                "{func} expects text[] elements, found {:?}",
                                value_data_type(&other)
                            ),
                        ));
                    }
                }
            }
            Ok((out, guard))
        }
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "{func} expects text[] argument, found {:?}",
                value_data_type(other)
            ),
        )),
    }
}

fn require_json_str<'a>(val: &'a Value, func: &str) -> Result<&'a str> {
    match val {
        Value::Json(j) => Ok(j.as_str()),
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "{func} expects jsonb argument, found {:?}",
                value_data_type(other)
            ),
        )),
    }
}

fn require_text_str<'a>(val: &'a Value, func: &str) -> Result<&'a str> {
    match val {
        Value::Text(s) => Ok(s.as_ref()),
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "{func} expects text argument, found {:?}",
                value_data_type(other)
            ),
        )),
    }
}

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    let mut matched = true;
    let res = (|| -> Result<Value> {
        rc.check_cancel()?;
        match name {
            "JSONB_PATH_EXTRACT" | "JSONB_PATH_EXTRACT_TEXT" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let (path, _pg) = extract_text_array(rc, &args[1], name)?;
                check_scalar_len(j.len())?;
                if name == "JSONB_PATH_EXTRACT" {
                    Ok(json_extract_path_raw_with_resources(j, &path, rc)?
                        .map_or(Value::Null, Value::Json))
                } else {
                    Ok(json_extract_path_text_with_resources(j, &path, rc)?
                        .map_or(Value::Null, |s| Value::text(&s)))
                }
            }
            "JSONB_EXTRACT_PATH"
            | "JSON_EXTRACT_PATH"
            | "JSONB_EXTRACT_PATH_TEXT"
            | "JSON_EXTRACT_PATH_TEXT" => {
                if args.len() < 2 {
                    return Err(invalid(format!("{name} requires at least 2 arguments")));
                }
                if args[0] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let mut path = Vec::with_capacity(args.len().saturating_sub(1));
                for a in &args[1..] {
                    match a {
                        Value::Null => return Ok(Value::Null),
                        Value::Text(s) => path.push(Some(s.to_string())),
                        other => {
                            return Err(Error::query_error(
                                QueryErrorKind::DatatypeMismatch,
                                format!(
                                    "{name} path elements must be text, found {:?}",
                                    value_data_type(other)
                                ),
                            ));
                        }
                    }
                }
                check_scalar_len(j.len())?;
                if matches!(name, "JSONB_EXTRACT_PATH" | "JSON_EXTRACT_PATH") {
                    Ok(json_extract_path_raw_with_resources(j, &path, rc)?
                        .map_or(Value::Null, Value::Json))
                } else {
                    Ok(json_extract_path_text_with_resources(j, &path, rc)?
                        .map_or(Value::Null, |s| Value::text(&s)))
                }
            }
            "JSONB_CONTAINS" | "JSONB_CONTAINED" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let a = require_json_str(&args[0], name)?;
                let b = require_json_str(&args[1], name)?;
                check_scalar_len(a.len().saturating_add(b.len()))?;
                let ok = if name == "JSONB_CONTAINS" {
                    json_contains_with_resources(a, b, rc)?
                } else {
                    json_contains_with_resources(b, a, rc)?
                };
                Ok(Value::Bool(ok))
            }
            "JSONB_EXISTS" => {
                if args.len() != 2 {
                    return Err(invalid("JSONB_EXISTS requires 2 arguments"));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let key = require_text_str(&args[1], name)?;
                Ok(Value::Bool(json_has_key_with_resources(j, key, rc)?))
            }
            "JSONB_EXISTS_ANY" | "JSONB_EXISTS_ALL" => {
                if args.len() != 2 {
                    return Err(invalid(format!("{name} requires 2 arguments")));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let (keys, _kg) = extract_text_array(rc, &args[1], name)?;
                let ok = if name == "JSONB_EXISTS_ANY" {
                    json_has_any_key_with_resources(j, &keys, rc)?
                } else {
                    json_has_all_keys_with_resources(j, &keys, rc)?
                };
                Ok(Value::Bool(ok))
            }
            "JSONB_CONCAT" => {
                if args.len() != 2 {
                    return Err(invalid("JSONB_CONCAT requires 2 arguments"));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let a = require_json_str(&args[0], name)?;
                let b = require_json_str(&args[1], name)?;
                check_scalar_len(a.len().saturating_add(b.len()))?;
                Ok(Value::Json(json_concat_with_resources(a, b, rc)?))
            }
            "JSONB_DELETE" => {
                if args.len() != 2 {
                    return Err(invalid("JSONB_DELETE requires 2 arguments"));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let key = require_text_str(&args[1], name)?;
                check_scalar_len(j.len())?;
                Ok(Value::Json(json_delete_key_with_resources(j, key, rc)?))
            }
            "JSONB_DELETE_ARRAY" => {
                if args.len() != 2 {
                    return Err(invalid("JSONB_DELETE_ARRAY requires 2 arguments"));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let (keys, _kg) = extract_text_array(rc, &args[1], name)?;
                check_scalar_len(j.len())?;
                Ok(Value::Json(json_delete_keys_with_resources(j, &keys, rc)?))
            }
            "JSONB_DELETE_IDX" => {
                if args.len() != 2 {
                    return Err(invalid("JSONB_DELETE_IDX requires 2 arguments"));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let Some(idx) = args[1].as_i64() else {
                    return Err(Error::query_error(
                        QueryErrorKind::DatatypeMismatch,
                        format!(
                            "JSONB_DELETE_IDX index must be integer, found {:?}",
                            value_data_type(&args[1])
                        ),
                    ));
                };
                check_scalar_len(j.len())?;
                Ok(Value::Json(json_delete_index_with_resources(j, idx, rc)?))
            }
            "JSONB_DELETE_PATH" => {
                if args.len() != 2 {
                    return Err(invalid("JSONB_DELETE_PATH requires 2 arguments"));
                }
                if args[0] == Value::Null || args[1] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let (path, _pg) = extract_text_array(rc, &args[1], name)?;
                check_scalar_len(j.len())?;
                Ok(Value::Json(json_delete_path_with_resources(j, &path, rc)?))
            }
            "JSONB_TYPEOF" | "JSON_TYPEOF" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires 1 argument")));
                }
                if args[0] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                Ok(Value::text(json_typeof_with_resources(j, rc)?))
            }
            "JSONB_ARRAY_LENGTH" | "JSON_ARRAY_LENGTH" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires 1 argument")));
                }
                if args[0] == Value::Null {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                Ok(Value::Int32(json_array_length_with_resources(j, rc)?))
            }
            "JSONB_SET" => {
                if !(3..=4).contains(&args.len()) {
                    return Err(invalid("JSONB_SET requires 3 or 4 arguments"));
                }
                if args.contains(&Value::Null) {
                    return Ok(Value::Null);
                }
                let target = require_json_str(&args[0], name)?;
                let (path, _pg) = extract_text_array(rc, &args[1], name)?;
                let new_val = require_json_str(&args[2], name)?;
                let create = match args.get(3) {
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return Err(Error::query_error(
                            QueryErrorKind::DatatypeMismatch,
                            format!(
                                "JSONB_SET create_if_missing must be boolean, found {:?}",
                                value_data_type(other)
                            ),
                        ));
                    }
                    None => true,
                };
                let path_bytes = path
                    .iter()
                    .filter_map(Option::as_deref)
                    .map(|s| json_escaped_len(s).saturating_add(4))
                    .fold(0usize, usize::saturating_add);
                check_scalar_len(
                    target
                        .len()
                        .saturating_add(new_val.len())
                        .saturating_add(path_bytes),
                )?;
                Ok(Value::Json(json_set_with_resources(
                    target, &path, new_val, create, rc,
                )?))
            }
            "JSONB_STRIP_NULLS" | "JSON_STRIP_NULLS" => {
                if !(1..=2).contains(&args.len()) {
                    return Err(invalid(format!("{name} requires 1 or 2 arguments")));
                }
                if args.contains(&Value::Null) {
                    return Ok(Value::Null);
                }
                let j = require_json_str(&args[0], name)?;
                let strip_in_arrays = match args.get(1) {
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return Err(Error::query_error(
                            QueryErrorKind::DatatypeMismatch,
                            format!(
                                "{name} strip_in_arrays must be boolean, found {:?}",
                                value_data_type(other)
                            ),
                        ));
                    }
                    None => false,
                };
                check_scalar_len(j.len())?;
                Ok(Value::Json(json_strip_nulls_with_resources(
                    j,
                    strip_in_arrays,
                    rc,
                )?))
            }
            "JSON_BUILD_OBJECT" | "JSONB_BUILD_OBJECT" => {
                let (pairs, rem) = args.as_chunks::<2>();
                if !rem.is_empty() {
                    return Err(Error::InvalidParameterValue {
                        message: "argument list must have even number of elements".into(),
                    });
                }
                let tz = rc.time_zone();
                let mut guard = Reservation::new(rc);
                let mut out = String::new();
                push_scalar_str_checked(&mut out, "{", &mut guard)?;
                for pair in pairs {
                    rc.check_cancel()?;
                    if out.len() > 1 {
                        push_scalar_str_checked(&mut out, ",", &mut guard)?;
                    }
                    let k = &pair[0];
                    let v = &pair[1];
                    let k_owned;
                    let k_str: &str = match k {
                        Value::Text(s) => s.as_ref(),
                        Value::Null => {
                            return Err(Error::InvalidParameterValue {
                                message: "key value must not be null".into(),
                            });
                        }
                        Value::Array(_) | Value::Json(_) => {
                            return Err(Error::InvalidParameterValue {
                                message: "key value must be scalar, not array, composite, or json"
                                    .into(),
                            });
                        }
                        other => {
                            k_owned = other
                                .try_format_text_with_enums(tz, &|id| rc.enum_def(id))?
                                .unwrap_or_default();
                            &k_owned
                        }
                    };
                    push_json_quoted_checked(rc, &mut out, k_str, &mut guard)?;
                    push_scalar_str_checked(&mut out, ":", &mut guard)?;
                    let encoded = value_to_json_string_with_enums_max_depth_capped_with_resources(
                        v,
                        tz,
                        &|id| rc.enum_def(id),
                        MAX_JSON_NESTING_DEPTH - 1,
                        MAX_SCALAR_STRING_BYTES.saturating_sub(out.len()),
                        rc,
                    )?;
                    push_scalar_str_checked(&mut out, &encoded, &mut guard)?;
                }
                push_scalar_str_checked(&mut out, "}", &mut guard)?;
                let parsed = Json::parse_tracked(&out, rc.tracked_resources()).map(Value::Json);
                drop(guard);
                parsed
            }
            "JSON_BUILD_ARRAY" | "JSONB_BUILD_ARRAY" => {
                let tz = rc.time_zone();
                let mut guard = Reservation::new(rc);
                let mut out = String::new();
                push_scalar_str_checked(&mut out, "[", &mut guard)?;
                for (i, v) in args.iter().enumerate() {
                    rc.check_cancel()?;
                    if i > 0 {
                        push_scalar_str_checked(&mut out, ",", &mut guard)?;
                    }
                    let encoded = value_to_json_string_with_enums_max_depth_capped_with_resources(
                        v,
                        tz,
                        &|id| rc.enum_def(id),
                        MAX_JSON_NESTING_DEPTH - 1,
                        MAX_SCALAR_STRING_BYTES.saturating_sub(out.len()),
                        rc,
                    )?;
                    push_scalar_str_checked(&mut out, &encoded, &mut guard)?;
                }
                push_scalar_str_checked(&mut out, "]", &mut guard)?;
                let parsed = Json::parse_tracked(&out, rc.tracked_resources()).map(Value::Json);
                drop(guard);
                parsed
            }
            "TO_JSONB" | "TO_JSON" => {
                if args.len() != 1 {
                    return Err(invalid(format!("{name} requires 1 argument")));
                }
                if args[0] == Value::Null {
                    return Ok(Value::Null);
                }
                let tz = rc.time_zone();
                let j = value_to_json_with_enums_capped_with_resources(
                    &args[0],
                    tz,
                    &|id| rc.enum_def(id),
                    MAX_SCALAR_STRING_BYTES,
                    rc,
                )?;
                Ok(Value::Json(j))
            }
            "ROW_TO_JSON" => {
                if !(1..=2).contains(&args.len()) {
                    return Err(invalid("ROW_TO_JSON requires 1 or 2 arguments"));
                }
                if args[0] == Value::Null {
                    return Ok(Value::Null);
                }
                match &args[0] {
                    Value::Json(j) => Ok(Value::Json(j.clone())),
                    other => Err(Error::query_error(
                        QueryErrorKind::DatatypeMismatch,
                        format!(
                            "ROW_TO_JSON expects a row/table reference, found {:?}",
                            value_data_type(other)
                        ),
                    )),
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
