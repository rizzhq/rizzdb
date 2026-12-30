//! PostgreSQL `JSONB` operators (`#>`, `#>>`, `@>`, `<@`, `?`, `?|`, `?&`, `||`, `-`, `#-`),
//! scalar transformation functions (`jsonb_typeof`, `jsonb_array_length`, `jsonb_set`,
//! `jsonb_strip_nulls`, `to_jsonb`), and set-returning extractors (`jsonb_array_elements`,
//! `jsonb_object_keys`, `jsonb_each`) built directly over [`JsonTape`].

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::borrow::Cow;
use alloc::collections::BTreeMap;

use crate::error::{Error, QueryErrorKind, Result};
use crate::types::TimeZone;
use crate::value::{Json, Value};

use super::parser::write_json_str;
use super::tape::{JsonTape, TapeNode, TapeValue};

fn invalid_param(msg: impl Into<String>) -> Error {
    Error::InvalidParameterValue {
        message: msg.into(),
    }
}

fn null_not_allowed(msg: impl Into<String>) -> Error {
    Error::query_error(QueryErrorKind::NullValueNotAllowed, msg)
}

fn invalid_text_rep(msg: impl Into<String>) -> Error {
    Error::InvalidValue {
        message: msg.into(),
    }
}

/// Navigates `root` along `path` for `#>` / `#>>`:
/// - Empty path returns `Some(root)`.
/// - Any `None` element returns `None` (SQL `NULL`).
/// - On objects looks up exact key; on arrays parses signed 64-bit index (negative counts from
///   end; non-integer or out-of-bounds returns `None`); on scalars returns `None`.
fn walk_extract_path<'t, 'a>(
    root: TapeValue<'t, 'a>,
    path: &[Option<String>],
) -> Option<TapeValue<'t, 'a>> {
    let mut cur = root;
    for seg in path {
        let step = seg.as_deref()?;
        cur = match cur.node() {
            TapeNode::Object { .. } => cur.get_key(step)?,
            TapeNode::Array { .. } => {
                let idx = step.parse::<i64>().ok()?;
                cur.get_index(idx)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

/// JSONB `#>` operator: extracts JSON subtree at `path`, returning `Ok(None)` if missing or if
/// any path element is `NULL`.
pub fn json_extract_path_raw(json: &str, path: &[Option<String>]) -> Result<Option<Json>> {
    let tape = JsonTape::parse(json)?;
    Ok(walk_extract_path(tape.root(), path)
        .map(|v| Json::from_canonical_string(v.to_canonical_string())))
}

/// JSONB `#>>` operator: extracts value at `path` as text (JSON `null` -> `None`, JSON string ->
/// unescaped text, other JSON values -> canonical JSON text).
pub fn json_extract_path_text(json: &str, path: &[Option<String>]) -> Result<Option<String>> {
    let tape = JsonTape::parse(json)?;
    Ok(walk_extract_path(tape.root(), path).and_then(TapeValue::to_text_value))
}

/// JSONB `@>` containment operator.
pub fn json_contains(lhs: &str, rhs: &str) -> Result<bool> {
    let lt = JsonTape::parse(lhs)?;
    let rt = JsonTape::parse(rhs)?;
    Ok(lt.root().contains(rt.root()))
}

/// JSONB `?` key/element/string-scalar existence operator.
pub fn json_has_key(json: &str, key: &str) -> Result<bool> {
    let tape = JsonTape::parse(json)?;
    Ok(tape.root().has_key(key))
}

/// JSONB `?|` operator: `true` if any non-`NULL` key in `keys` exists at top level.
pub fn json_has_any_key(json: &str, keys: &[Option<String>]) -> Result<bool> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    Ok(keys
        .iter()
        .filter_map(Option::as_deref)
        .any(|k| root.has_key(k)))
}

/// JSONB `?&` operator: `true` if every non-`NULL` key in `keys` exists at top level.
pub fn json_has_all_keys(json: &str, keys: &[Option<String>]) -> Result<bool> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    Ok(keys
        .iter()
        .filter_map(Option::as_deref)
        .all(|k| root.has_key(k)))
}

/// JSONB `||` concatenation operator following PostgreSQL `jsonb_concat` semantics:
/// - `object || object` -> shallow merge (RHS overwrites LHS keys)
/// - `array || array` -> concatenated array
/// - `array || non-array` -> appends RHS as single element
/// - `non-array || array` -> prepends LHS as single element
/// - other pairs -> 2-element array `[lhs, rhs]`
pub fn json_concat(lhs: &str, rhs: &str) -> Result<Json> {
    let lt = JsonTape::parse(lhs)?;
    let rt = JsonTape::parse(rhs)?;
    let l = lt.root();
    let r = rt.root();
    let mut out = String::with_capacity(lhs.len().saturating_add(rhs.len()).min(1_048_576));
    match (l.node(), r.node()) {
        (TapeNode::Object { .. }, TapeNode::Object { .. }) => {
            let mut merged: BTreeMap<Cow<'_, str>, TapeValue<'_, '_>> = BTreeMap::new();
            for (rk, v) in l.object_iter() {
                merged.insert(rk.unescape()?, v);
            }
            for (rk, v) in r.object_iter() {
                merged.insert(rk.unescape()?, v);
            }
            out.push('{');
            for (i, (k, v)) in merged.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_str(&mut out, k.as_ref());
                out.push(':');
                v.write_canonical(&mut out);
            }
            out.push('}');
        }
        (TapeNode::Array { .. }, TapeNode::Array { .. }) => {
            out.push('[');
            let mut first = true;
            for elem in l.array_iter().chain(r.array_iter()) {
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical(&mut out);
            }
            out.push(']');
        }
        (TapeNode::Array { .. }, _) => {
            out.push('[');
            let mut first = true;
            for elem in l.array_iter() {
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical(&mut out);
            }
            if !first {
                out.push(',');
            }
            r.write_canonical(&mut out);
            out.push(']');
        }
        (_, TapeNode::Array { .. }) => {
            out.push('[');
            l.write_canonical(&mut out);
            for elem in r.array_iter() {
                out.push(',');
                elem.write_canonical(&mut out);
            }
            out.push(']');
        }
        _ => {
            out.push('[');
            l.write_canonical(&mut out);
            out.push(',');
            r.write_canonical(&mut out);
            out.push(']');
        }
    }
    Ok(Json::from_canonical_string(out))
}

/// JSONB `jsonb - text` operator: removes `key` from an object or all matching string elements
/// from an array; raises `22023` on a root scalar.
pub fn json_delete_key(json: &str, key: &str) -> Result<Json> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    let mut out = String::with_capacity(json.len().min(1_048_576));
    match root.node() {
        TapeNode::Object { .. } => {
            write_object_filtered(root, |k| k != key, &mut out)?;
        }
        TapeNode::Array { .. } => {
            out.push('[');
            let mut first = true;
            for elem in root.array_iter() {
                if elem.as_str().is_some_and(|s| s == key) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical(&mut out);
            }
            out.push(']');
        }
        _ => return Err(invalid_param("cannot delete from scalar")),
    }
    Ok(Json::from_canonical_string(out))
}

/// JSONB `jsonb - text[]` operator: removes all non-`NULL` keys/string elements; raises `22023`
/// on a root scalar.
pub fn json_delete_keys(json: &str, keys: &[Option<String>]) -> Result<Json> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    let has_match = |target: &str| {
        keys.iter()
            .filter_map(Option::as_deref)
            .any(|k| k == target)
    };
    let mut out = String::with_capacity(json.len().min(1_048_576));
    match root.node() {
        TapeNode::Object { .. } => {
            write_object_filtered(root, |k| !has_match(k), &mut out)?;
        }
        TapeNode::Array { .. } => {
            out.push('[');
            let mut first = true;
            for elem in root.array_iter() {
                if elem.as_str().is_some_and(|s| has_match(s.as_ref())) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical(&mut out);
            }
            out.push(']');
        }
        _ => return Err(invalid_param("cannot delete from scalar")),
    }
    Ok(Json::from_canonical_string(out))
}

/// JSONB `jsonb - int` operator: deletes element at signed index `idx` from an array; raises
/// `22023` on a root scalar or object.
pub fn json_delete_index(json: &str, idx: i64) -> Result<Json> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    match root.node() {
        TapeNode::Object { .. } => Err(invalid_param(
            "cannot delete from object using integer index",
        )),
        TapeNode::Array { count, .. } => {
            let n = i64::from(count);
            let target = if idx < 0 {
                match n.checked_add(idx) {
                    Some(p) if p >= 0 => Some(p as usize),
                    _ => None,
                }
            } else if idx < n {
                Some(idx as usize)
            } else {
                None
            };
            let mut out = String::with_capacity(json.len().min(1_048_576));
            out.push('[');
            let mut first = true;
            for (i, elem) in root.array_iter().enumerate() {
                if Some(i) == target {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical(&mut out);
            }
            out.push(']');
            Ok(Json::from_canonical_string(out))
        }
        _ => Err(invalid_param("cannot delete from scalar")),
    }
}

/// JSONB `#-` operator (`jsonb_delete_path`): deletes the element at `path`.
pub fn json_delete_path(json: &str, path: &[Option<String>]) -> Result<Json> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    if !root.is_object() && !root.is_array() {
        return Err(invalid_param("cannot delete path in scalar"));
    }
    if path.is_empty() {
        return Ok(Json::from_canonical_string(root.to_canonical_string()));
    }
    let mut out = String::with_capacity(json.len().min(1_048_576));
    rewrite_path(root, path, 0, PathOp::Delete, &mut out)?;
    Ok(Json::from_canonical_string(out))
}

/// PostgreSQL `jsonb_set(target, path, new_value [, create_if_missing])`.
pub fn json_set(
    target: &str,
    path: &[Option<String>],
    new_val: &str,
    create_if_missing: bool,
) -> Result<Json> {
    let tt = JsonTape::parse(target)?;
    let nt = JsonTape::parse(new_val)?;
    let root = tt.root();
    if !root.is_object() && !root.is_array() {
        return Err(invalid_param("cannot set path in scalar"));
    }
    if path.is_empty() {
        return Ok(Json::from_canonical_string(root.to_canonical_string()));
    }
    let mut out = String::with_capacity(target.len().saturating_add(new_val.len()).min(1_048_576));
    rewrite_path(
        root,
        path,
        0,
        PathOp::Set {
            new_val: nt.root(),
            create: create_if_missing,
        },
        &mut out,
    )?;
    Ok(Json::from_canonical_string(out))
}

#[derive(Clone, Copy)]
enum PathOp<'t, 'a> {
    Delete,
    Set {
        new_val: TapeValue<'t, 'a>,
        create: bool,
    },
}

// recursion-bounded: TapeValue comes from JsonTape::parse (<= MAX_JSON_NESTING_DEPTH)
fn rewrite_path(
    cur: TapeValue<'_, '_>,
    path: &[Option<String>],
    level: usize,
    op: PathOp<'_, '_>,
    out: &mut String,
) -> Result<()> {
    let Some(step) = path[level].as_deref() else {
        return Err(null_not_allowed(format!(
            "path element at position {} is null",
            level + 1
        )));
    };
    let is_last = level + 1 == path.len();
    match cur.node() {
        TapeNode::Object { .. } => {
            let mut entries: BTreeMap<Cow<'_, str>, TapeValue<'_, '_>> = BTreeMap::new();
            for (rk, v) in cur.object_iter() {
                entries.insert(rk.unescape()?, v);
            }
            let exists = entries.contains_key(step);
            let mut insert_new = false;
            if is_last
                && !exists
                && let PathOp::Set { create: true, .. } = op
            {
                insert_new = true;
            }
            out.push('{');
            let mut first = true;
            let mut emitted_new = false;
            for (k, v) in entries {
                if insert_new
                    && !emitted_new
                    && step < k.as_ref()
                    && let PathOp::Set { new_val, .. } = op
                {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_json_str(out, step);
                    out.push(':');
                    new_val.write_canonical(out);
                    emitted_new = true;
                }
                if k.as_ref() == step {
                    if is_last {
                        match op {
                            PathOp::Delete => continue,
                            PathOp::Set { new_val, .. } => {
                                if !first {
                                    out.push(',');
                                }
                                first = false;
                                write_json_str(out, k.as_ref());
                                out.push(':');
                                new_val.write_canonical(out);
                            }
                        }
                    } else {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        write_json_str(out, k.as_ref());
                        out.push(':');
                        rewrite_path(v, path, level + 1, op, out)?;
                    }
                } else {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_json_str(out, k.as_ref());
                    out.push(':');
                    v.write_canonical(out);
                }
            }
            if insert_new
                && !emitted_new
                && let PathOp::Set { new_val, .. } = op
            {
                if !first {
                    out.push(',');
                }
                write_json_str(out, step);
                out.push(':');
                new_val.write_canonical(out);
            }
            out.push('}');
            Ok(())
        }
        TapeNode::Array { count, .. } => {
            let raw_idx = step.parse::<i64>().map_err(|_| {
                invalid_text_rep(format!(
                    "path element at position {} is not an integer: {step:?}",
                    level + 1
                ))
            })?;
            let n = i64::from(count);
            let prepend = raw_idx < 0 && raw_idx.unsigned_abs() > u64::from(count);
            let resolved: Option<usize> = if prepend {
                None
            } else if raw_idx < 0 {
                Some((n + raw_idx) as usize)
            } else if raw_idx < n {
                Some(raw_idx as usize)
            } else {
                None
            };
            let append = !prepend && resolved.is_none();

            out.push('[');
            let mut first = true;
            if is_last
                && prepend
                && let PathOp::Set {
                    new_val,
                    create: true,
                } = op
            {
                new_val.write_canonical(out);
                first = false;
            }
            for (i, elem) in cur.array_iter().enumerate() {
                if Some(i) == resolved {
                    if is_last {
                        match op {
                            PathOp::Delete => continue,
                            PathOp::Set { new_val, .. } => {
                                if !first {
                                    out.push(',');
                                }
                                first = false;
                                new_val.write_canonical(out);
                            }
                        }
                    } else {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        rewrite_path(elem, path, level + 1, op, out)?;
                    }
                } else {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    elem.write_canonical(out);
                }
            }
            if is_last
                && append
                && let PathOp::Set {
                    new_val,
                    create: true,
                } = op
            {
                if !first {
                    out.push(',');
                }
                new_val.write_canonical(out);
            }
            out.push(']');
            Ok(())
        }
        _ => {
            cur.write_canonical(out);
            Ok(())
        }
    }
}

/// PostgreSQL `jsonb_typeof` / `json_typeof`.
pub fn json_typeof(json: &str) -> Result<&'static str> {
    let tape = JsonTape::parse(json)?;
    Ok(tape.root().type_name())
}

/// PostgreSQL `jsonb_array_length` / `json_array_length` (raises `22023` on non-array).
pub fn json_array_length(json: &str) -> Result<i32> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    match root.array_len() {
        Some(n) => i32::try_from(n).map_err(|_| invalid_param("JSON array length exceeds INT4")),
        None => Err(invalid_param(format!(
            "cannot get array length of a {}",
            if root.is_object() { "object" } else { "scalar" }
        ))),
    }
}

/// PostgreSQL `jsonb_strip_nulls(target [, strip_in_arrays])`.
pub fn json_strip_nulls(json: &str, strip_in_arrays: bool) -> Result<Json> {
    let tape = JsonTape::parse(json)?;
    let mut out = String::with_capacity(json.len().min(1_048_576));
    write_stripped_nulls(tape.root(), strip_in_arrays, &mut out)?;
    Ok(Json::from_canonical_string(out))
}

// recursion-bounded: TapeValue comes from JsonTape::parse (<= MAX_JSON_NESTING_DEPTH)
fn write_stripped_nulls(
    val: TapeValue<'_, '_>,
    strip_in_arrays: bool,
    out: &mut String,
) -> Result<()> {
    match val.node() {
        TapeNode::Object { .. } => {
            let mut entries: BTreeMap<Cow<'_, str>, TapeValue<'_, '_>> = BTreeMap::new();
            for (rk, v) in val.object_iter() {
                entries.insert(rk.unescape()?, v);
            }
            out.push('{');
            let mut first = true;
            for (k, v) in entries {
                if v.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                write_json_str(out, k.as_ref());
                out.push(':');
                write_stripped_nulls(v, strip_in_arrays, out)?;
            }
            out.push('}');
        }
        TapeNode::Array { .. } => {
            out.push('[');
            let mut first = true;
            for elem in val.array_iter() {
                if strip_in_arrays && elem.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                write_stripped_nulls(elem, strip_in_arrays, out)?;
            }
            out.push(']');
        }
        _ => val.write_canonical(out),
    }
    Ok(())
}

/// PostgreSQL `jsonb_array_elements` / `jsonb_array_elements_text` (raises `22023` on non-array).
pub fn json_array_elements(json: &str, as_text: bool) -> Result<Vec<Value>> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    if !root.is_array() {
        return Err(invalid_param(format!(
            "cannot extract elements from a {}",
            if root.is_object() { "object" } else { "scalar" }
        )));
    }
    let mut out = Vec::new();
    for elem in root.array_iter() {
        if as_text {
            out.push(match elem.to_text_value() {
                Some(s) => Value::text(&s),
                None => Value::Null,
            });
        } else {
            out.push(Value::Json(Json::from_canonical_string(
                elem.to_canonical_string(),
            )));
        }
    }
    Ok(out)
}

/// PostgreSQL `jsonb_object_keys` (raises `22023` on non-object; deduplicates keys in canonical
/// sorted order matching `jsonb`).
pub fn json_object_keys(json: &str) -> Result<Vec<String>> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    if !root.is_object() {
        return Err(invalid_param(format!(
            "cannot call jsonb_object_keys on a {}",
            if root.is_array() { "array" } else { "scalar" }
        )));
    }
    let mut keys: BTreeMap<Cow<'_, str>, ()> = BTreeMap::new();
    for (rk, _) in root.object_iter() {
        keys.insert(rk.unescape()?, ());
    }
    Ok(keys.into_keys().map(Cow::into_owned).collect())
}

/// PostgreSQL `jsonb_each` / `jsonb_each_text` (raises `22023` on non-object).
pub fn json_each(json: &str, as_text: bool) -> Result<Vec<(String, Value)>> {
    let tape = JsonTape::parse(json)?;
    let root = tape.root();
    if !root.is_object() {
        return Err(invalid_param(format!(
            "cannot deconstruct a {}",
            if root.is_array() { "array" } else { "scalar" }
        )));
    }
    let mut entries: BTreeMap<Cow<'_, str>, TapeValue<'_, '_>> = BTreeMap::new();
    for (rk, v) in root.object_iter() {
        entries.insert(rk.unescape()?, v);
    }
    let mut out = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        let val = if as_text {
            match v.to_text_value() {
                Some(s) => Value::text(&s),
                None => Value::Null,
            }
        } else {
            Value::Json(Json::from_canonical_string(v.to_canonical_string()))
        };
        out.push((k.into_owned(), val));
    }
    Ok(out)
}

fn write_object_filtered(
    obj: TapeValue<'_, '_>,
    mut keep: impl FnMut(&str) -> bool,
    out: &mut String,
) -> Result<()> {
    let mut entries: BTreeMap<Cow<'_, str>, TapeValue<'_, '_>> = BTreeMap::new();
    for (rk, v) in obj.object_iter() {
        entries.insert(rk.unescape()?, v);
    }
    out.push('{');
    let mut first = true;
    for (k, v) in entries {
        if !keep(k.as_ref()) {
            continue;
        }
        if !first {
            out.push(',');
        }
        first = false;
        write_json_str(out, k.as_ref());
        out.push(':');
        v.write_canonical(out);
    }
    out.push('}');
    Ok(())
}

/// Converts any SQL [`Value`] to its PostgreSQL `to_jsonb` / `jsonb_build_*` canonical JSON
/// representation (`Value::Null` encodes as JSON `null`).
pub fn value_to_json_string(val: &Value, tz: &TimeZone) -> Result<String> {
    let mut out = String::new();
    write_value_as_json(val, tz, &mut out)?;
    Ok(out)
}

/// Converts any SQL [`Value`] to a canonical JSON string using `enums` to resolve `Value::Enum`
/// labels (`ADR-0130`).
pub fn value_to_json_string_with_enums(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
) -> Result<String> {
    let mut out = String::new();
    write_value_as_json_with_enums(val, tz, enums, &mut out)?;
    Ok(out)
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value (`Value::Null` encodes as JSON `null`).
pub fn value_to_json(val: &Value, tz: &TimeZone) -> Result<Json> {
    Ok(Json::from_canonical_string(value_to_json_string(val, tz)?))
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value using `enums` to resolve `Value::Enum`
/// labels (`ADR-0130`).
pub fn value_to_json_with_enums(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
) -> Result<Json> {
    Ok(Json::from_canonical_string(
        value_to_json_string_with_enums(val, tz, enums)?,
    ))
}

/// Appends the PostgreSQL `to_jsonb` canonical JSON encoding of `val` into `out`.
// recursion-bounded: RizzDB arrays only hold scalar elements (no nested Value::Array), so recursion depth is at most 1.
pub fn write_value_as_json(val: &Value, tz: &TimeZone, out: &mut String) -> Result<()> {
    write_value_as_json_opt_enums(val, tz, None, out)
}

/// Appends the PostgreSQL `to_jsonb` canonical JSON encoding of `val` into `out`, resolving
/// `Value::Enum` labels via `enums` (`ADR-0130`).
pub fn write_value_as_json_with_enums(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) -> Result<()> {
    write_value_as_json_opt_enums(val, tz, Some(enums), out)
}

// recursion-bounded: RizzDB arrays only hold scalar elements (no nested Value::Array), so recursion depth is at most 1.
fn write_value_as_json_opt_enums(
    val: &Value,
    tz: &TimeZone,
    enums: Option<crate::ctx::EnumLookup<'_>>,
    out: &mut String,
) -> Result<()> {
    if let Value::Enum(ev) = val {
        let label = enums
            .and_then(|lookup| lookup(ev.type_id))
            .and_then(|def| def.label_of(ev.sort_order).map(str::to_owned));
        match label {
            Some(s) => write_json_str(out, &s),
            None => write_json_str(
                out,
                &format!("enum({}:{})", ev.type_id.get(), ev.sort_order),
            ),
        }
        return Ok(());
    }
    if val.write_json_scalar_in_tz(tz, out, write_json_str) {
        return Ok(());
    }
    match val {
        Value::Json(j) => {
            let tape = JsonTape::parse(j.as_str())?;
            tape.root().write_canonical(out);
        }
        Value::Array(arr) => {
            let vals = arr.decode_values();
            let dims = arr.dims();
            if dims.len() <= 1 {
                out.push('[');
                for (i, v) in vals.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_value_as_json_opt_enums(v, tz, enums, out)?;
                }
                out.push(']');
            } else {
                let mut cursor = 0usize;
                write_nd_array_as_json(&vals, &dims, &mut cursor, tz, enums, out)?;
            }
        }
        _ => unreachable!("scalar values are handled by write_json_scalar_in_tz"),
    }
    Ok(())
}

// recursion-bounded: SQL array dimensionality is bounded (<= 6 dims in ArrayVal)
fn write_nd_array_as_json(
    vals: &[Value],
    dims: &[usize],
    cursor: &mut usize,
    tz: &TimeZone,
    enums: Option<crate::ctx::EnumLookup<'_>>,
    out: &mut String,
) -> Result<()> {
    out.push('[');
    if dims.len() == 1 {
        for i in 0..dims[0] {
            if i > 0 {
                out.push(',');
            }
            if let Some(v) = vals.get(*cursor) {
                write_value_as_json_opt_enums(v, tz, enums, out)?;
            } else {
                out.push_str("null");
            }
            *cursor += 1;
        }
    } else {
        for i in 0..dims[0] {
            if i > 0 {
                out.push(',');
            }
            write_nd_array_as_json(vals, &dims[1..], cursor, tz, enums, out)?;
        }
    }
    out.push(']');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_exact_decimals_and_pg_container_rules() {
        assert!(json_contains("1", "1.0").unwrap());
        assert!(json_contains("1.00", "1e0").unwrap());
        assert!(json_contains("0", "-0.0").unwrap());
        assert!(!json_contains("9007199254740992", "9007199254740993").unwrap());
        assert!(json_contains("9007199254740993", "9007199254740993.0").unwrap());

        // Top-level array contains top-level scalar, NOT object; nested array never contains scalar.
        assert!(json_contains("[1,2,3]", "2").unwrap());
        assert!(json_contains("[1,2,3]", "[2]").unwrap());
        assert!(!json_contains("2", "[2]").unwrap());
        assert!(!json_contains(r#"[{"a":1}]"#, r#"{"a":1}"#).unwrap());
        assert!(json_contains(r#"[{"a":1}]"#, r#"[{"a":1}]"#).unwrap());
        assert!(!json_contains(r#"{"a":[1,2]}"#, r#"{"a":1}"#).unwrap());
        assert!(json_contains(r#"{"a":[1,2]}"#, r#"{"a":[1]}"#).unwrap());
    }

    #[test]
    fn has_key_handles_string_scalar_and_null_array_elements() {
        assert!(json_has_key(r#""a""#, "a").unwrap());
        assert!(!json_has_key(r#""a""#, "b").unwrap());
        assert!(!json_has_key("1", "1").unwrap());
        assert!(json_has_any_key(r#"{"a":1}"#, &[None, Some("a".into())]).unwrap());
        assert!(!json_has_any_key(r#"{"a":1}"#, &[None]).unwrap());
        assert!(json_has_all_keys(r#"{"a":1}"#, &[None, Some("a".into())]).unwrap());
        assert!(json_has_all_keys(r#"{"a":1}"#, &[]).unwrap());
    }

    #[test]
    fn concat_delete_set_and_strip_nulls() {
        assert_eq!(
            json_concat(r#"{"a":1,"b":2}"#, r#"{"b":3,"c":4}"#)
                .unwrap()
                .as_str(),
            r#"{"a":1,"b":3,"c":4}"#
        );
        assert_eq!(json_concat("[1,2]", "3").unwrap().as_str(), "[1,2,3]");
        assert_eq!(json_concat("1", "[2,3]").unwrap().as_str(), "[1,2,3]");
        assert_eq!(json_concat("1", "2").unwrap().as_str(), "[1,2]");

        assert_eq!(
            json_delete_key(r#"{"a":1,"b":2}"#, "a").unwrap().as_str(),
            r#"{"b":2}"#
        );
        assert_eq!(
            json_delete_key(r#"["a","b","a",1]"#, "a").unwrap().as_str(),
            r#"["b",1]"#
        );
        assert!(json_delete_key("42", "a").is_err());
        assert_eq!(
            json_delete_index("[10,20,30]", -1).unwrap().as_str(),
            "[10,20]"
        );
        assert!(json_delete_index(r#"{"a":1}"#, 0).is_err());

        assert_eq!(
            json_set(
                r#"{"a":{"b":1}}"#,
                &[Some("a".into()), Some("c".into())],
                "2",
                true
            )
            .unwrap()
            .as_str(),
            r#"{"a":{"b":1,"c":2}}"#
        );
        assert_eq!(
            json_set("[1,2]", &[Some("-10".into())], "0", true)
                .unwrap()
                .as_str(),
            "[0,1,2]"
        );
        assert_eq!(
            json_strip_nulls(r#"{"a":null,"b":[1,null,{"c":null,"d":2}]}"#, false)
                .unwrap()
                .as_str(),
            r#"{"b":[1,null,{"d":2}]}"#
        );
    }
}
