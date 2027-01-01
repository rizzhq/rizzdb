//! PostgreSQL `JSONB` operators (`#>`, `#>>`, `@>`, `<@`, `?`, `?|`, `?&`, `||`, `-`, `#-`),
//! scalar transformation functions (`jsonb_typeof`, `jsonb_array_length`, `jsonb_set`,
//! `jsonb_strip_nulls`, `to_jsonb`), and set-returning extractors (`jsonb_array_elements`,
//! `jsonb_object_keys`, `jsonb_each`) built directly over [`JsonTape`].

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::borrow::Cow;
use alloc::collections::BTreeMap;

use crate::ctx::{Reservation, Resources, Unmetered};
use crate::error::{Error, QueryErrorKind, Result};
use crate::types::TimeZone;
use crate::value::{Json, Value};

use super::parser::{MAX_JSON_NESTING_DEPTH, invalid_json, write_json_str};
use super::tape::{JsonTape, TapeNode, TapeValue, poll_cancel};

/// Conservative per-entry heap charge for `BTreeMap<Cow<'_, str>, TapeValue<'_, '_>>`
/// (entry payload plus B-tree node slack and pointers).
const JSON_BTREE_ENTRY_BYTES: usize = 72;

/// Exact byte length of `s` after RFC 8259 string escaping (excluding surrounding quotes),
/// matching `write_json_str` byte-for-byte.
pub fn json_escaped_len(s: &str) -> usize {
    s.bytes().fold(0usize, |acc, b| {
        let add = match b {
            b'"' | b'\\' | 0x08 | 0x0C | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1F => 6,
            _ => 1,
        };
        acc.saturating_add(add)
    })
}

fn reserve_object_entries<'t, 'a>(
    cur: TapeValue<'t, 'a>,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<(BTreeMap<Cow<'a, str>, TapeValue<'t, 'a>>, usize)> {
    let mut held = 0usize;
    if let TapeNode::Object { count, .. } = cur.node() {
        let base = (count as usize).saturating_mul(JSON_BTREE_ENTRY_BYTES);
        scratch.grow(base)?;
        held = base;
    }
    let mut map: BTreeMap<Cow<'a, str>, TapeValue<'t, 'a>> = BTreeMap::new();
    for (rk, v) in cur.object_iter() {
        poll_cancel(scratch.resources(), comparisons)?;
        let k = rk.unescape()?;
        if let Cow::Owned(ref s) = k {
            scratch.grow(s.len())?;
            held = held.saturating_add(s.len());
        }
        map.insert(k, v);
    }
    Ok((map, held))
}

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
    rc: &dyn Resources,
    comparisons: &mut u64,
) -> Result<Option<TapeValue<'t, 'a>>> {
    let mut cur = root;
    for seg in path {
        poll_cancel(rc, comparisons)?;
        let Some(step) = seg.as_deref() else {
            return Ok(None);
        };
        cur = match cur.node() {
            TapeNode::Object { .. } => {
                let Some(next) = cur.get_key_cancellable(step, rc, comparisons)? else {
                    return Ok(None);
                };
                next
            }
            TapeNode::Array { .. } => {
                let Ok(idx) = step.parse::<i64>() else {
                    return Ok(None);
                };
                let Some(next) = cur.get_index(idx) else {
                    return Ok(None);
                };
                next
            }
            _ => return Ok(None),
        };
    }
    Ok(Some(cur))
}

/// JSONB `#>` operator: extracts JSON subtree at `path`, returning `Ok(None)` if missing or if
/// any path element is `NULL`.
pub fn json_extract_path_raw(json: &str, path: &[Option<String>]) -> Result<Option<Json>> {
    json_extract_path_raw_with_resources(json, path, &Unmetered { micros: 0 })
}

/// JSONB `#>` operator using tracked tape/scratch allocations and cooperative cancellation.
pub fn json_extract_path_raw_with_resources(
    json: &str,
    path: &[Option<String>],
    rc: &dyn Resources,
) -> Result<Option<Json>> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let mut comparisons = 0u64;
    let Some(val) = walk_extract_path(tape.root(), path, rc, &mut comparisons)? else {
        return Ok(None);
    };
    let mut scratch = Reservation::new(rc);
    scratch.grow(json.len())?;
    let mut out = String::new();
    val.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
    Ok(Some(Json::from_canonical_string(out)))
}

/// JSONB `#>>` operator: extracts value at `path` as text (JSON `null` -> `None`, JSON string ->
/// unescaped text, other JSON values -> canonical JSON text).
pub fn json_extract_path_text(json: &str, path: &[Option<String>]) -> Result<Option<String>> {
    json_extract_path_text_with_resources(json, path, &Unmetered { micros: 0 })
}

/// JSONB `#>>` operator using tracked tape/scratch allocations and cooperative cancellation.
pub fn json_extract_path_text_with_resources(
    json: &str,
    path: &[Option<String>],
    rc: &dyn Resources,
) -> Result<Option<String>> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let mut comparisons = 0u64;
    let Some(val) = walk_extract_path(tape.root(), path, rc, &mut comparisons)? else {
        return Ok(None);
    };
    match val.node() {
        TapeNode::Null => Ok(None),
        TapeNode::Str { len, .. } => {
            let mut scratch = Reservation::new(rc);
            scratch.grow(len as usize)?;
            Ok(val.as_str().map(Cow::into_owned))
        }
        _ => {
            let mut scratch = Reservation::new(rc);
            scratch.grow(json.len())?;
            let mut out = String::new();
            val.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            Ok(Some(out))
        }
    }
}

/// JSONB `@>` containment operator.
pub fn json_contains(lhs: &str, rhs: &str) -> Result<bool> {
    json_contains_with_resources(lhs, rhs, &Unmetered { micros: 0 })
}

/// JSONB `@>` containment operator with tracked tape parsing and cooperative cancellation polling.
pub fn json_contains_with_resources(lhs: &str, rhs: &str, rc: &dyn Resources) -> Result<bool> {
    rc.check_cancel()?;
    let tracked = rc.tracked_resources();
    let lt = JsonTape::parse_tracked(lhs, tracked.clone())?;
    let rt = JsonTape::parse_tracked(rhs, tracked)?;
    lt.root().contains_cancellable(rt.root(), rc)
}

/// JSONB `?` key/element/string-scalar existence operator.
pub fn json_has_key(json: &str, key: &str) -> Result<bool> {
    json_has_key_with_resources(json, key, &Unmetered { micros: 0 })
}

/// JSONB `?` operator with tracked tape parsing and cooperative cancellation polling.
pub fn json_has_key_with_resources(json: &str, key: &str, rc: &dyn Resources) -> Result<bool> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    tape.root().has_key_cancellable(key, rc, &mut 0)
}

/// JSONB `?|` operator: `true` if any non-`NULL` key in `keys` exists at top level.
pub fn json_has_any_key(json: &str, keys: &[Option<String>]) -> Result<bool> {
    json_has_any_key_with_resources(json, keys, &Unmetered { micros: 0 })
}

/// JSONB `?|` operator with tracked tape parsing and cooperative cancellation polling.
pub fn json_has_any_key_with_resources(
    json: &str,
    keys: &[Option<String>],
    rc: &dyn Resources,
) -> Result<bool> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    let mut comparisons = 0u64;
    for opt in keys {
        let Some(k) = opt.as_deref() else {
            poll_cancel(rc, &mut comparisons)?;
            continue;
        };
        if root.has_key_cancellable(k, rc, &mut comparisons)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// JSONB `?&` operator: `true` if every non-`NULL` key in `keys` exists at top level.
pub fn json_has_all_keys(json: &str, keys: &[Option<String>]) -> Result<bool> {
    json_has_all_keys_with_resources(json, keys, &Unmetered { micros: 0 })
}

/// JSONB `?&` operator with tracked tape parsing and cooperative cancellation polling.
pub fn json_has_all_keys_with_resources(
    json: &str,
    keys: &[Option<String>],
    rc: &dyn Resources,
) -> Result<bool> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    let mut comparisons = 0u64;
    for opt in keys {
        let Some(k) = opt.as_deref() else {
            poll_cancel(rc, &mut comparisons)?;
            continue;
        };
        if !root.has_key_cancellable(k, rc, &mut comparisons)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// JSONB `||` concatenation operator following PostgreSQL `jsonb_concat` semantics:
/// - `object || object` -> shallow merge (RHS overwrites LHS keys)
/// - `array || array` -> concatenated array
/// - `array || non-array` -> appends RHS as single element
/// - `non-array || array` -> prepends LHS as single element
/// - other pairs -> 2-element array `[lhs, rhs]`
pub fn json_concat(lhs: &str, rhs: &str) -> Result<Json> {
    json_concat_with_resources(lhs, rhs, &Unmetered { micros: 0 })
}

/// JSONB `||` concatenation operator with tracked tape/scratch allocations and cancellation.
pub fn json_concat_with_resources(lhs: &str, rhs: &str, rc: &dyn Resources) -> Result<Json> {
    rc.check_cancel()?;
    let tracked = rc.tracked_resources();
    let lt = JsonTape::parse_tracked(lhs, tracked.clone())?;
    let rt = JsonTape::parse_tracked(rhs, tracked)?;
    let l = lt.root();
    let r = rt.root();
    // Pre-check arms that wrap an operand in a new outer array so depth > MAX_JSON_NESTING_DEPTH
    // fails before allocating the output buffer.
    match (l.node(), r.node()) {
        (TapeNode::Object { .. }, TapeNode::Object { .. })
        | (TapeNode::Array { .. }, TapeNode::Array { .. }) => {}
        (TapeNode::Array { .. }, _) => {
            if r.max_depth() >= MAX_JSON_NESTING_DEPTH {
                return Err(invalid_json("recursion limit exceeded"));
            }
        }
        (_, TapeNode::Array { .. }) => {
            if l.max_depth() >= MAX_JSON_NESTING_DEPTH {
                return Err(invalid_json("recursion limit exceeded"));
            }
        }
        _ => {
            if l.max_depth() >= MAX_JSON_NESTING_DEPTH || r.max_depth() >= MAX_JSON_NESTING_DEPTH {
                return Err(invalid_json("recursion limit exceeded"));
            }
        }
    }
    let out_est = lhs.len().saturating_add(rhs.len()).saturating_add(2);
    let mut scratch = Reservation::new(rc);
    scratch.grow(out_est)?;
    let mut comparisons = 0u64;
    let mut out = String::with_capacity(out_est.min(1_048_576));
    match (l.node(), r.node()) {
        (TapeNode::Object { count: lc, .. }, TapeNode::Object { count: rc_cnt, .. }) => {
            let map_base = (lc as usize)
                .saturating_add(rc_cnt as usize)
                .saturating_mul(JSON_BTREE_ENTRY_BYTES);
            scratch.grow(map_base)?;
            let mut map_held = map_base;
            let mut merged: BTreeMap<Cow<'_, str>, TapeValue<'_, '_>> = BTreeMap::new();
            for (rk, v) in l.object_iter() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                let k = rk.unescape()?;
                if let Cow::Owned(ref s) = k {
                    scratch.grow(s.len())?;
                    map_held = map_held.saturating_add(s.len());
                }
                merged.insert(k, v);
            }
            for (rk, v) in r.object_iter() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                let k = rk.unescape()?;
                if let Cow::Owned(ref s) = k {
                    scratch.grow(s.len())?;
                    map_held = map_held.saturating_add(s.len());
                }
                merged.insert(k, v);
            }
            out.push('{');
            for (i, (k, v)) in merged.into_iter().enumerate() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                if i > 0 {
                    out.push(',');
                }
                write_json_str(&mut out, k.as_ref());
                out.push(':');
                v.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            }
            scratch.shrink(map_held);
            out.push('}');
        }
        (TapeNode::Array { .. }, TapeNode::Array { .. }) => {
            out.push('[');
            let mut first = true;
            for elem in l.array_iter().chain(r.array_iter()) {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            }
            out.push(']');
        }
        (TapeNode::Array { .. }, _) => {
            out.push('[');
            let mut first = true;
            for elem in l.array_iter() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            }
            if !first {
                out.push(',');
            }
            r.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            out.push(']');
        }
        (_, TapeNode::Array { .. }) => {
            out.push('[');
            l.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            for elem in r.array_iter() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                out.push(',');
                elem.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            }
            out.push(']');
        }
        _ => {
            out.push('[');
            l.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            out.push(',');
            r.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            out.push(']');
        }
    }
    Json::try_from_canonical_string(out)
}

/// JSONB `jsonb - text` operator: removes `key` from an object or all matching string elements
/// from an array; raises `22023` on a root scalar.
pub fn json_delete_key(json: &str, key: &str) -> Result<Json> {
    json_delete_key_with_resources(json, key, &Unmetered { micros: 0 })
}

/// JSONB `jsonb - text` operator with tracked tape/scratch allocations and cancellation.
pub fn json_delete_key_with_resources(json: &str, key: &str, rc: &dyn Resources) -> Result<Json> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    let mut scratch = Reservation::new(rc);
    scratch.grow(json.len())?;
    let mut comparisons = 0u64;
    let mut out = String::with_capacity(json.len().min(1_048_576));
    match root.node() {
        TapeNode::Object { .. } => {
            write_object_filtered(
                root,
                |k, _| Ok(k != key),
                &mut out,
                &mut scratch,
                &mut comparisons,
            )?;
        }
        TapeNode::Array { .. } => {
            out.push('[');
            let mut first = true;
            for elem in root.array_iter() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                if elem.as_str().is_some_and(|s| s == key) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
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
    json_delete_keys_with_resources(json, keys, &Unmetered { micros: 0 })
}

/// JSONB `jsonb - text[]` operator with tracked tape/scratch allocations and cancellation polling.
pub fn json_delete_keys_with_resources(
    json: &str,
    keys: &[Option<String>],
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    fn key_matches(
        target: &str,
        keys: &[Option<String>],
        rc: &dyn Resources,
        comparisons: &mut u64,
    ) -> Result<bool> {
        poll_cancel(rc, comparisons)?;
        for opt in keys {
            let Some(k) = opt.as_deref() else {
                poll_cancel(rc, comparisons)?;
                continue;
            };
            poll_cancel(rc, comparisons)?;
            if k == target {
                return Ok(true);
            }
        }
        Ok(false)
    }
    let mut scratch = Reservation::new(rc);
    scratch.grow(json.len())?;
    let mut comparisons = 0u64;
    let mut out = String::with_capacity(json.len().min(1_048_576));
    match root.node() {
        TapeNode::Object { .. } => {
            write_object_filtered(
                root,
                |k, comps| Ok(!key_matches(k, keys, rc, comps)?),
                &mut out,
                &mut scratch,
                &mut comparisons,
            )?;
        }
        TapeNode::Array { .. } => {
            out.push('[');
            let mut first = true;
            for elem in root.array_iter() {
                if let Some(s) = elem.as_str() {
                    if key_matches(s.as_ref(), keys, rc, &mut comparisons)? {
                        continue;
                    }
                } else {
                    poll_cancel(rc, &mut comparisons)?;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            }
            out.push(']');
        }
        _ => return Err(invalid_param("cannot delete from scalar")),
    }
    Json::try_from_canonical_string(out)
}

/// JSONB `jsonb - int` operator: deletes element at signed index `idx` from an array; raises
/// `22023` on a root scalar or object.
pub fn json_delete_index(json: &str, idx: i64) -> Result<Json> {
    json_delete_index_with_resources(json, idx, &Unmetered { micros: 0 })
}

/// JSONB `jsonb - int` operator with tracked tape/scratch allocations and cancellation.
pub fn json_delete_index_with_resources(json: &str, idx: i64, rc: &dyn Resources) -> Result<Json> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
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
            let mut scratch = Reservation::new(rc);
            scratch.grow(json.len())?;
            let mut comparisons = 0u64;
            let mut out = String::with_capacity(json.len().min(1_048_576));
            out.push('[');
            let mut first = true;
            for (i, elem) in root.array_iter().enumerate() {
                poll_cancel(scratch.resources(), &mut comparisons)?;
                if Some(i) == target {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                elem.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
            }
            out.push(']');
            Ok(Json::from_canonical_string(out))
        }
        _ => Err(invalid_param("cannot delete from scalar")),
    }
}

/// JSONB `#-` operator (`jsonb_delete_path`): deletes the element at `path`.
pub fn json_delete_path(json: &str, path: &[Option<String>]) -> Result<Json> {
    json_delete_path_with_resources(json, path, &Unmetered { micros: 0 })
}

/// JSONB `#-` operator with tracked tape/scratch allocations and cancellation.
pub fn json_delete_path_with_resources(
    json: &str,
    path: &[Option<String>],
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    if !root.is_object() && !root.is_array() {
        return Err(invalid_param("cannot delete path in scalar"));
    }
    let mut scratch = Reservation::new(rc);
    scratch.grow(json.len())?;
    let mut comparisons = 0u64;
    let mut out = String::with_capacity(json.len().min(1_048_576));
    if path.is_empty() {
        root.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
        return Ok(Json::from_canonical_string(out));
    }
    rewrite_path(
        root,
        path,
        0,
        PathOp::Delete,
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Ok(Json::from_canonical_string(out))
}

/// PostgreSQL `jsonb_set(target, path, new_value [, create_if_missing])`.
pub fn json_set(
    target: &str,
    path: &[Option<String>],
    new_val: &str,
    create_if_missing: bool,
) -> Result<Json> {
    json_set_with_resources(
        target,
        path,
        new_val,
        create_if_missing,
        &Unmetered { micros: 0 },
    )
}

/// PostgreSQL `jsonb_set` with tracked tape/scratch allocations and cancellation.
pub fn json_set_with_resources(
    target: &str,
    path: &[Option<String>],
    new_val: &str,
    create_if_missing: bool,
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let tracked = rc.tracked_resources();
    let tt = JsonTape::parse_tracked(target, tracked.clone())?;
    let nt = JsonTape::parse_tracked(new_val, tracked)?;
    let root = tt.root();
    if !root.is_object() && !root.is_array() {
        return Err(invalid_param("cannot set path in scalar"));
    }
    let path_bytes = path
        .iter()
        .filter_map(Option::as_deref)
        .map(|s| json_escaped_len(s).saturating_add(4))
        .fold(0usize, usize::saturating_add);
    let out_est = target
        .len()
        .saturating_add(new_val.len())
        .saturating_add(path_bytes)
        .saturating_add(2);
    let mut scratch = Reservation::new(rc);
    scratch.grow(out_est)?;
    let mut comparisons = 0u64;
    let mut out = String::with_capacity(out_est.min(1_048_576));
    if path.is_empty() {
        root.write_canonical_metered(&mut out, &mut scratch, &mut comparisons)?;
        return Json::try_from_canonical_string(out);
    }
    rewrite_path(
        root,
        path,
        0,
        PathOp::Set {
            new_val: nt.root(),
            create: create_if_missing,
        },
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Json::try_from_canonical_string(out)
}

#[derive(Clone, Copy)]
enum PathOp<'t, 'a> {
    Delete,
    Set {
        new_val: TapeValue<'t, 'a>,
        create: bool,
    },
}

fn write_set_value(
    level: usize,
    new_val: TapeValue<'_, '_>,
    out: &mut String,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<()> {
    let inserted_depth = level.saturating_add(1).saturating_add(new_val.max_depth());
    if inserted_depth > MAX_JSON_NESTING_DEPTH {
        return Err(invalid_json("recursion limit exceeded"));
    }
    new_val.write_canonical_metered(out, scratch, comparisons)
}

// recursion-bounded: TapeValue comes from JsonTape::parse (<= MAX_JSON_NESTING_DEPTH)
fn rewrite_path(
    cur: TapeValue<'_, '_>,
    path: &[Option<String>],
    level: usize,
    op: PathOp<'_, '_>,
    out: &mut String,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<()> {
    poll_cancel(scratch.resources(), comparisons)?;
    let Some(step) = path[level].as_deref() else {
        return Err(null_not_allowed(format!(
            "path element at position {} is null",
            level + 1
        )));
    };
    let is_last = level + 1 == path.len();
    match cur.node() {
        TapeNode::Object { .. } => {
            let (entries, map_held) = reserve_object_entries(cur, scratch, comparisons)?;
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
                poll_cancel(scratch.resources(), comparisons)?;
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
                    write_set_value(level, new_val, out, scratch, comparisons)?;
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
                                write_set_value(level, new_val, out, scratch, comparisons)?;
                            }
                        }
                    } else {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        write_json_str(out, k.as_ref());
                        out.push(':');
                        rewrite_path(v, path, level + 1, op, out, scratch, comparisons)?;
                    }
                } else {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    write_json_str(out, k.as_ref());
                    out.push(':');
                    v.write_canonical_metered(out, scratch, comparisons)?;
                }
            }
            scratch.shrink(map_held);
            if insert_new
                && !emitted_new
                && let PathOp::Set { new_val, .. } = op
            {
                if !first {
                    out.push(',');
                }
                write_json_str(out, step);
                out.push(':');
                write_set_value(level, new_val, out, scratch, comparisons)?;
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
                write_set_value(level, new_val, out, scratch, comparisons)?;
                first = false;
            }
            for (i, elem) in cur.array_iter().enumerate() {
                poll_cancel(scratch.resources(), comparisons)?;
                if Some(i) == resolved {
                    if is_last {
                        match op {
                            PathOp::Delete => continue,
                            PathOp::Set { new_val, .. } => {
                                if !first {
                                    out.push(',');
                                }
                                first = false;
                                write_set_value(level, new_val, out, scratch, comparisons)?;
                            }
                        }
                    } else {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        rewrite_path(elem, path, level + 1, op, out, scratch, comparisons)?;
                    }
                } else {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    elem.write_canonical_metered(out, scratch, comparisons)?;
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
                write_set_value(level, new_val, out, scratch, comparisons)?;
            }
            out.push(']');
            Ok(())
        }
        _ => cur.write_canonical_metered(out, scratch, comparisons),
    }
}

/// PostgreSQL `jsonb_typeof` / `json_typeof`.
pub fn json_typeof(json: &str) -> Result<&'static str> {
    json_typeof_with_resources(json, &Unmetered { micros: 0 })
}

/// PostgreSQL `jsonb_typeof` / `json_typeof` with tracked tape parsing and cancellation.
pub fn json_typeof_with_resources(json: &str, rc: &dyn Resources) -> Result<&'static str> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    Ok(tape.root().type_name())
}

/// PostgreSQL `jsonb_array_length` / `json_array_length` (raises `22023` on non-array).
pub fn json_array_length(json: &str) -> Result<i32> {
    json_array_length_with_resources(json, &Unmetered { micros: 0 })
}

/// PostgreSQL `jsonb_array_length` / `json_array_length` with tracked tape parsing and cancel.
pub fn json_array_length_with_resources(json: &str, rc: &dyn Resources) -> Result<i32> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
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
    json_strip_nulls_with_resources(json, strip_in_arrays, &Unmetered { micros: 0 })
}

/// PostgreSQL `jsonb_strip_nulls` with tracked tape/scratch allocations and cancellation.
pub fn json_strip_nulls_with_resources(
    json: &str,
    strip_in_arrays: bool,
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let mut scratch = Reservation::new(rc);
    scratch.grow(json.len())?;
    let mut comparisons = 0u64;
    let mut out = String::with_capacity(json.len().min(1_048_576));
    write_stripped_nulls(
        tape.root(),
        strip_in_arrays,
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Ok(Json::from_canonical_string(out))
}

// recursion-bounded: TapeValue comes from JsonTape::parse (<= MAX_JSON_NESTING_DEPTH)
fn write_stripped_nulls(
    val: TapeValue<'_, '_>,
    strip_in_arrays: bool,
    out: &mut String,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<()> {
    poll_cancel(scratch.resources(), comparisons)?;
    match val.node() {
        TapeNode::Object { .. } => {
            let (entries, map_held) = reserve_object_entries(val, scratch, comparisons)?;
            out.push('{');
            let mut first = true;
            for (k, v) in entries {
                poll_cancel(scratch.resources(), comparisons)?;
                if v.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                write_json_str(out, k.as_ref());
                out.push(':');
                write_stripped_nulls(v, strip_in_arrays, out, scratch, comparisons)?;
            }
            scratch.shrink(map_held);
            out.push('}');
        }
        TapeNode::Array { .. } => {
            out.push('[');
            let mut first = true;
            for elem in val.array_iter() {
                poll_cancel(scratch.resources(), comparisons)?;
                if strip_in_arrays && elem.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                write_stripped_nulls(elem, strip_in_arrays, out, scratch, comparisons)?;
            }
            out.push(']');
        }
        _ => val.write_canonical_metered(out, scratch, comparisons)?,
    }
    Ok(())
}

/// PostgreSQL `jsonb_array_elements` / `jsonb_array_elements_text` (raises `22023` on non-array).
pub fn json_array_elements(json: &str, as_text: bool, rc: &dyn Resources) -> Result<Vec<Value>> {
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    if !root.is_array() {
        return Err(invalid_param(format!(
            "cannot extract elements from a {}",
            if root.is_object() { "object" } else { "scalar" }
        )));
    }
    let mut scratch = Reservation::new(rc);
    let mut steps = 0u64;
    let mut out = Vec::new();
    let metered = rc.metered();
    if metered {
        scratch.grow(json.len())?;
    }
    for elem in root.array_iter() {
        poll_cancel(rc, &mut steps)?;
        if as_text {
            let val = match elem.to_text_value_metered(&mut scratch, &mut steps)? {
                Some(s) => {
                    if metered {
                        scratch.grow(
                            s.len()
                                .saturating_add(crate::query_memory::VALUE_OVERHEAD)
                                .saturating_add(core::mem::size_of::<Value>()),
                        )?;
                    }
                    Value::text(&s)
                }
                None => {
                    if metered {
                        scratch.grow(core::mem::size_of::<Value>())?;
                    }
                    Value::Null
                }
            };
            out.push(val);
        } else {
            let mut buf = String::new();
            elem.write_canonical_metered(&mut buf, &mut scratch, &mut steps)?;
            let j = Json::try_from_canonical_string(buf)?;
            if metered {
                scratch.grow(
                    crate::query_memory::VALUE_OVERHEAD
                        .saturating_add(core::mem::size_of::<Value>()),
                )?;
            }
            out.push(Value::Json(j));
        }
    }
    Ok(out)
}

/// PostgreSQL `jsonb_object_keys` (raises `22023` on non-object; deduplicates keys in canonical
/// sorted order matching `jsonb`).
pub fn json_object_keys(json: &str, rc: &dyn Resources) -> Result<Vec<String>> {
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    if !root.is_object() {
        return Err(invalid_param(format!(
            "cannot call jsonb_object_keys on a {}",
            if root.is_array() { "array" } else { "scalar" }
        )));
    }
    let mut scratch = Reservation::new(rc);
    let mut steps = 0u64;
    let (keys, _held) = reserve_object_entries(root, &mut scratch, &mut steps)?;
    let metered = rc.metered();
    let mut out = Vec::with_capacity(keys.len().min(4096));
    for k in keys.into_keys() {
        poll_cancel(rc, &mut steps)?;
        let owned = k.into_owned();
        if metered {
            scratch.grow(owned.len().saturating_add(core::mem::size_of::<String>()))?;
        }
        out.push(owned);
    }
    Ok(out)
}

/// PostgreSQL `jsonb_each` / `jsonb_each_text` (raises `22023` on non-object).
pub fn json_each(json: &str, as_text: bool, rc: &dyn Resources) -> Result<Vec<(String, Value)>> {
    let tape = JsonTape::parse_tracked(json, rc.tracked_resources())?;
    let root = tape.root();
    if !root.is_object() {
        return Err(invalid_param(format!(
            "cannot deconstruct a {}",
            if root.is_array() { "array" } else { "scalar" }
        )));
    }
    let mut scratch = Reservation::new(rc);
    let mut steps = 0u64;
    let (entries, _held) = reserve_object_entries(root, &mut scratch, &mut steps)?;
    let metered = rc.metered();
    if metered {
        scratch.grow(json.len())?;
    }
    let mut out = Vec::with_capacity(entries.len().min(4096));
    for (k, v) in entries {
        poll_cancel(rc, &mut steps)?;
        let val = if as_text {
            match v.to_text_value_metered(&mut scratch, &mut steps)? {
                Some(s) => {
                    if metered {
                        scratch
                            .grow(s.len().saturating_add(crate::query_memory::VALUE_OVERHEAD))?;
                    }
                    Value::text(&s)
                }
                None => Value::Null,
            }
        } else {
            let mut buf = String::new();
            v.write_canonical_metered(&mut buf, &mut scratch, &mut steps)?;
            let j = Json::try_from_canonical_string(buf)?;
            if metered {
                scratch.grow(crate::query_memory::VALUE_OVERHEAD)?;
            }
            Value::Json(j)
        };
        let key_owned = k.into_owned();
        if metered {
            scratch.grow(
                key_owned
                    .len()
                    .saturating_add(core::mem::size_of::<(String, Value)>()),
            )?;
        }
        out.push((key_owned, val));
    }
    Ok(out)
}

fn write_object_filtered(
    obj: TapeValue<'_, '_>,
    mut keep: impl FnMut(&str, &mut u64) -> Result<bool>,
    out: &mut String,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<()> {
    let (entries, map_held) = reserve_object_entries(obj, scratch, comparisons)?;
    out.push('{');
    let mut first = true;
    for (k, v) in entries {
        poll_cancel(scratch.resources(), comparisons)?;
        if !keep(k.as_ref(), comparisons)? {
            continue;
        }
        if !first {
            out.push(',');
        }
        first = false;
        write_json_str(out, k.as_ref());
        out.push(':');
        v.write_canonical_metered(out, scratch, comparisons)?;
    }
    scratch.shrink(map_held);
    out.push('}');
    Ok(())
}

/// Converts any SQL [`Value`] to its PostgreSQL `to_jsonb` / `jsonb_build_*` canonical JSON
/// representation (`Value::Null` encodes as JSON `null`).
pub fn value_to_json_string(val: &Value, tz: &TimeZone) -> Result<String> {
    value_to_json_string_max_depth(val, tz, MAX_JSON_NESTING_DEPTH)
}

/// Converts any SQL [`Value`] to its canonical JSON representation, rejecting outputs nested
/// deeper than `max_depth`.
pub fn value_to_json_string_max_depth(
    val: &Value,
    tz: &TimeZone,
    max_depth: usize,
) -> Result<String> {
    let mut out = String::new();
    write_value_as_json_max_depth(val, tz, max_depth, &mut out)?;
    Ok(out)
}

/// Converts any SQL [`Value`] to a canonical JSON string using `enums` to resolve `Value::Enum`
/// labels (`docs/internals/sql-and-types.md`).
pub fn value_to_json_string_with_enums(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
) -> Result<String> {
    value_to_json_string_with_enums_max_depth(val, tz, enums, MAX_JSON_NESTING_DEPTH)
}

/// Converts any SQL [`Value`] to a canonical JSON string using `enums` to resolve `Value::Enum`
/// labels (`docs/internals/sql-and-types.md`), rejecting outputs nested deeper than `max_depth`.
pub fn value_to_json_string_with_enums_max_depth(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    max_depth: usize,
) -> Result<String> {
    value_to_json_string_with_enums_max_depth_with_resources(
        val,
        tz,
        enums,
        max_depth,
        &Unmetered { micros: 0 },
    )
}

/// Converts any SQL [`Value`] to a canonical JSON string using `enums`, tracking tape, output,
/// and scratch allocations against `rc` and polling cooperative cancellation.
pub fn value_to_json_string_with_enums_max_depth_with_resources(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    max_depth: usize,
    rc: &dyn Resources,
) -> Result<String> {
    rc.check_cancel()?;
    let mut scratch = Reservation::new(rc);
    let mut comparisons = 0u64;
    let mut out = String::new();
    write_value_as_json_opt_enums(
        val,
        tz,
        Some(enums),
        max_depth,
        None,
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Ok(out)
}

/// Converts any SQL [`Value`] to a canonical JSON string using `enums`, enforcing
/// `max_out_bytes` before allocating escaped JSON output buffers, tracking tape, output, and
/// scratch allocations against `rc`, and polling cooperative cancellation.
pub fn value_to_json_string_with_enums_max_depth_capped_with_resources(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    max_depth: usize,
    max_out_bytes: usize,
    rc: &dyn Resources,
) -> Result<String> {
    rc.check_cancel()?;
    let mut scratch = Reservation::new(rc);
    let mut comparisons = 0u64;
    let mut out = String::new();
    write_value_as_json_opt_enums(
        val,
        tz,
        Some(enums),
        max_depth,
        Some(max_out_bytes),
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Ok(out)
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value (`Value::Null` encodes as JSON `null`).
pub fn value_to_json(val: &Value, tz: &TimeZone) -> Result<Json> {
    Json::try_from_canonical_string(value_to_json_string(val, tz)?)
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value using `enums` to resolve `Value::Enum`
/// labels (`docs/internals/sql-and-types.md`).
pub fn value_to_json_with_enums(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
) -> Result<Json> {
    value_to_json_with_enums_with_resources(val, tz, enums, &Unmetered { micros: 0 })
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value with tracked allocations and
/// cooperative cancellation polling.
pub fn value_to_json_with_resources(
    val: &Value,
    tz: &TimeZone,
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let mut scratch = Reservation::new(rc);
    let mut comparisons = 0u64;
    let mut out = String::new();
    write_value_as_json_opt_enums(
        val,
        tz,
        None,
        MAX_JSON_NESTING_DEPTH,
        None,
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Json::try_from_canonical_string(out)
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value using `enums` with tracked
/// allocations and cooperative cancellation polling (`docs/internals/sql-and-types.md`).
pub fn value_to_json_with_enums_with_resources(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let mut scratch = Reservation::new(rc);
    let mut comparisons = 0u64;
    let mut out = String::new();
    write_value_as_json_opt_enums(
        val,
        tz,
        Some(enums),
        MAX_JSON_NESTING_DEPTH,
        None,
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Json::try_from_canonical_string(out)
}

/// Converts any SQL [`Value`] to a canonical [`Json`] value using `enums`, enforcing
/// `max_out_bytes` before allocating escaped JSON output buffers (`docs/internals/sql-and-types.md`).
pub fn value_to_json_with_enums_capped_with_resources(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    max_out_bytes: usize,
    rc: &dyn Resources,
) -> Result<Json> {
    rc.check_cancel()?;
    let mut scratch = Reservation::new(rc);
    let mut comparisons = 0u64;
    let mut out = String::new();
    write_value_as_json_opt_enums(
        val,
        tz,
        Some(enums),
        MAX_JSON_NESTING_DEPTH,
        Some(max_out_bytes),
        &mut out,
        &mut scratch,
        &mut comparisons,
    )?;
    Json::try_from_canonical_string(out)
}

/// Appends the PostgreSQL `to_jsonb` canonical JSON encoding of `val` into `out`.
pub fn write_value_as_json(val: &Value, tz: &TimeZone, out: &mut String) -> Result<()> {
    write_value_as_json_max_depth(val, tz, MAX_JSON_NESTING_DEPTH, out)
}

/// Appends the PostgreSQL `to_jsonb` canonical JSON encoding of `val` into `out`, rejecting
/// outputs nested deeper than `max_depth`.
pub fn write_value_as_json_max_depth(
    val: &Value,
    tz: &TimeZone,
    max_depth: usize,
    out: &mut String,
) -> Result<()> {
    let rc = Unmetered { micros: 0 };
    let mut scratch = Reservation::new(&rc);
    let mut comparisons = 0u64;
    write_value_as_json_opt_enums(
        val,
        tz,
        None,
        max_depth,
        None,
        out,
        &mut scratch,
        &mut comparisons,
    )
}

/// Appends the PostgreSQL `to_jsonb` canonical JSON encoding of `val` into `out`, resolving
/// `Value::Enum` labels via `enums` (`docs/internals/sql-and-types.md`).
pub fn write_value_as_json_with_enums(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    out: &mut String,
) -> Result<()> {
    write_value_as_json_with_enums_max_depth(val, tz, enums, MAX_JSON_NESTING_DEPTH, out)
}

/// Appends the PostgreSQL `to_jsonb` canonical JSON encoding of `val` into `out`, resolving
/// `Value::Enum` labels via `enums` (`docs/internals/sql-and-types.md`) and rejecting outputs nested deeper than
/// `max_depth`.
pub fn write_value_as_json_with_enums_max_depth(
    val: &Value,
    tz: &TimeZone,
    enums: crate::ctx::EnumLookup<'_>,
    max_depth: usize,
    out: &mut String,
) -> Result<()> {
    let rc = Unmetered { micros: 0 };
    let mut scratch = Reservation::new(&rc);
    let mut comparisons = 0u64;
    write_value_as_json_opt_enums(
        val,
        tz,
        Some(enums),
        max_depth,
        None,
        out,
        &mut scratch,
        &mut comparisons,
    )
}

fn json_scalar_reserve_estimate(val: &Value) -> usize {
    match val {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Text(s) => json_escaped_len(s).saturating_add(2),
        Value::Bytes(b) => b.len().saturating_mul(2).saturating_add(5),
        // Rust `f64::to_string()` prints fixed-point decimals up to 327 B (e.g. `-5e-324`).
        Value::Float64(_) => 340,
        // Covers Interval (~69 B), Float32 (~49 B), Decimal (<=41 B), Timestamptz (<=40 B), and Uuid (38 B).
        _ => 80,
    }
}

#[inline]
fn reserve_json_out(
    out_len: usize,
    add: usize,
    scratch: &mut Reservation<'_>,
    max_out: Option<usize>,
) -> Result<()> {
    let next = out_len.saturating_add(add);
    if let Some(cap) = max_out
        && next > cap
    {
        return Err(Error::MemoryBudgetExceeded {
            used: next,
            budget: cap,
        });
    }
    scratch.grow(add)
}

#[allow(clippy::too_many_arguments)]
// recursion-bounded: RizzDB arrays only hold scalar elements (no nested Value::Array), so recursion depth is at most 1.
fn write_value_as_json_opt_enums(
    val: &Value,
    tz: &TimeZone,
    enums: Option<crate::ctx::EnumLookup<'_>>,
    max_depth: usize,
    max_out: Option<usize>,
    out: &mut String,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<()> {
    poll_cancel(scratch.resources(), comparisons)?;
    if let Value::Enum(ev) = val {
        let label = enums
            .and_then(|lookup| lookup(ev.type_id))
            .and_then(|def| def.label_of(ev.sort_order).map(str::to_owned));
        match label {
            Some(s) => {
                let est = json_escaped_len(&s).saturating_add(2);
                reserve_json_out(out.len(), est, scratch, max_out)?;
                write_json_str(out, &s);
            }
            None => return Err(crate::value::missing_enum_error(*ev)),
        }
        return Ok(());
    }
    if !matches!(val, Value::Json(_) | Value::Array(_)) {
        let est = json_scalar_reserve_estimate(val);
        reserve_json_out(out.len(), est, scratch, max_out)?;
        if val.write_json_scalar_in_tz(tz, out, write_json_str) {
            return Ok(());
        }
    }
    match val {
        Value::Json(j) => {
            let tape =
                JsonTape::parse_tracked(j.as_str(), scratch.resources().tracked_resources())?;
            if tape.root().max_depth() > max_depth {
                return Err(invalid_json("recursion limit exceeded"));
            }
            reserve_json_out(out.len(), j.as_str().len(), scratch, max_out)?;
            tape.root()
                .write_canonical_metered(out, scratch, comparisons)?;
        }
        Value::Array(arr) => {
            let dims = arr.dims();
            let nesting = dims.len().max(1);
            let remaining = max_depth
                .checked_sub(nesting)
                .ok_or_else(|| invalid_json("recursion limit exceeded"))?;
            let mut it = arr.iter();
            if dims.len() <= 1 {
                reserve_json_out(out.len(), 1, scratch, max_out)?;
                out.push('[');
                for (i, v) in it.enumerate() {
                    if i > 0 {
                        reserve_json_out(out.len(), 1, scratch, max_out)?;
                        out.push(',');
                    }
                    write_value_as_json_opt_enums(
                        &v,
                        tz,
                        enums,
                        remaining,
                        max_out,
                        out,
                        scratch,
                        comparisons,
                    )?;
                }
                reserve_json_out(out.len(), 1, scratch, max_out)?;
                out.push(']');
            } else {
                write_nd_array_as_json(
                    &mut it,
                    &dims,
                    tz,
                    enums,
                    remaining,
                    max_out,
                    out,
                    scratch,
                    comparisons,
                )?;
            }
        }
        _ => unreachable!("scalar values are handled by write_json_scalar_in_tz"),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
// recursion-bounded: SQL array dimensionality is bounded (<= 6 dims in ArrayVal)
fn write_nd_array_as_json(
    it: &mut crate::array_val::ArrayIter<'_>,
    dims: &[usize],
    tz: &TimeZone,
    enums: Option<crate::ctx::EnumLookup<'_>>,
    max_depth: usize,
    max_out: Option<usize>,
    out: &mut String,
    scratch: &mut Reservation<'_>,
    comparisons: &mut u64,
) -> Result<()> {
    poll_cancel(scratch.resources(), comparisons)?;
    reserve_json_out(out.len(), 1, scratch, max_out)?;
    out.push('[');
    if dims.len() == 1 {
        for i in 0..dims[0] {
            if i > 0 {
                reserve_json_out(out.len(), 1, scratch, max_out)?;
                out.push(',');
            }
            if let Some(v) = it.next() {
                write_value_as_json_opt_enums(
                    &v,
                    tz,
                    enums,
                    max_depth,
                    max_out,
                    out,
                    scratch,
                    comparisons,
                )?;
            } else {
                reserve_json_out(out.len(), 4, scratch, max_out)?;
                out.push_str("null");
            }
        }
    } else {
        for i in 0..dims[0] {
            if i > 0 {
                reserve_json_out(out.len(), 1, scratch, max_out)?;
                out.push(',');
            }
            write_nd_array_as_json(
                it,
                &dims[1..],
                tz,
                enums,
                max_depth,
                max_out,
                out,
                scratch,
                comparisons,
            )?;
        }
    }
    reserve_json_out(out.len(), 1, scratch, max_out)?;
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

    fn nested_obj(depth: usize) -> String {
        let mut s = String::with_capacity(depth * 6 + 1);
        for _ in 0..depth {
            s.push_str(r#"{"a":"#);
        }
        s.push('1');
        for _ in 0..depth {
            s.push('}');
        }
        s
    }

    fn path_a(len: usize) -> Vec<Option<String>> {
        (0..len).map(|_| Some("a".to_owned())).collect()
    }

    struct CancelAfter {
        limit: u64,
        polls: core::sync::atomic::AtomicU64,
    }

    impl CancelAfter {
        fn new(limit: u64) -> Self {
            Self {
                limit,
                polls: core::sync::atomic::AtomicU64::new(0),
            }
        }

        fn polls(&self) -> u64 {
            self.polls.load(core::sync::atomic::Ordering::Relaxed)
        }
    }

    impl Resources for CancelAfter {
        fn check_cancel(&self) -> Result<()> {
            let n = self
                .polls
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
                + 1;
            if n > self.limit {
                Err(Error::cancelled(crate::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        }
        fn reserve(&self, _bytes: usize) -> Result<()> {
            Ok(())
        }
        fn release(&self, _bytes: usize) {}
        fn metered(&self) -> bool {
            false
        }
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &crate::TimeZone {
            &crate::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            crate::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[test]
    fn check_json_depth_ignores_brackets_in_strings() {
        use super::super::parser::check_json_depth;

        let tricky = r#"{"k":"[[[{{{]}\\\"\\\\[[["}"#;
        assert!(check_json_depth(tricky, 1).is_ok());

        let d127 = nested_obj(MAX_JSON_NESTING_DEPTH);
        let d128 = nested_obj(MAX_JSON_NESTING_DEPTH + 1);
        assert!(check_json_depth(&d127, MAX_JSON_NESTING_DEPTH).is_ok());
        assert!(matches!(
            check_json_depth(&d128, MAX_JSON_NESTING_DEPTH),
            Err(Error::InvalidJson { .. })
        ));

        let tape = JsonTape::parse(&d127).unwrap();
        assert_eq!(tape.root().max_depth(), MAX_JSON_NESTING_DEPTH);
        assert_eq!(JsonTape::parse("42").unwrap().root().max_depth(), 0);
        assert_eq!(JsonTape::parse("[]").unwrap().root().max_depth(), 1);
        assert_eq!(
            JsonTape::parse(r#"[{"a":[]}]"#).unwrap().root().max_depth(),
            3
        );
    }

    #[test]
    fn depth_limit_127_accepted_and_128_rejected() {
        use crate::array_val::ArrayVal;
        use crate::types::ArrayElemType;

        let d125 = nested_obj(MAX_JSON_NESTING_DEPTH - 2);
        let d126 = nested_obj(MAX_JSON_NESTING_DEPTH - 1);
        let d127 = nested_obj(MAX_JSON_NESTING_DEPTH);

        // json_set: object replace, object insert (before and after existing key).
        assert!(json_set(r#"{"b":1}"#, &[Some("b".into())], &d126, true).is_ok());
        assert!(matches!(
            json_set(r#"{"b":1}"#, &[Some("b".into())], &d127, true),
            Err(Error::InvalidJson { .. })
        ));
        assert!(json_set(r#"{"b":1}"#, &[Some("a".into())], &d126, true).is_ok());
        assert!(matches!(
            json_set(r#"{"b":1}"#, &[Some("a".into())], &d127, true),
            Err(Error::InvalidJson { .. })
        ));
        assert!(json_set(r#"{"b":1}"#, &[Some("z".into())], &d126, true).is_ok());
        assert!(matches!(
            json_set(r#"{"b":1}"#, &[Some("z".into())], &d127, true),
            Err(Error::InvalidJson { .. })
        ));

        // json_set: deep path at level 126 allows scalar (127), rejects container (128).
        let deep_path = path_a(MAX_JSON_NESTING_DEPTH);
        assert!(json_set(&d127, &deep_path, "2", true).is_ok());
        assert!(matches!(
            json_set(&d127, &deep_path, "{}", true),
            Err(Error::InvalidJson { .. })
        ));

        // json_set: lazy depth check does not reject when create_if_missing is false or path hits scalar.
        assert!(json_set(r#"{"b":1}"#, &[Some("missing".into())], &d127, false).is_ok());
        assert!(
            json_set(
                r#"{"b":1}"#,
                &[Some("b".into()), Some("c".into())],
                &d127,
                true
            )
            .is_ok()
        );

        // json_set: array prepend, replace, append.
        assert!(json_set("[1]", &[Some("-10".into())], &d126, true).is_ok());
        assert!(matches!(
            json_set("[1]", &[Some("-10".into())], &d127, true),
            Err(Error::InvalidJson { .. })
        ));
        assert!(json_set("[1]", &[Some("0".into())], &d126, true).is_ok());
        assert!(matches!(
            json_set("[1]", &[Some("0".into())], &d127, true),
            Err(Error::InvalidJson { .. })
        ));
        assert!(json_set("[1]", &[Some("10".into())], &d126, true).is_ok());
        assert!(matches!(
            json_set("[1]", &[Some("10".into())], &d127, true),
            Err(Error::InvalidJson { .. })
        ));

        // json_concat: all 5 arms.
        assert!(json_concat(&d127, r#"{"b":2}"#).is_ok());
        assert!(json_concat("[1]", "[2]").is_ok());
        let arr127 = format!("{}1{}", "[".repeat(127), "]".repeat(127));
        assert!(json_concat(&arr127, "[2]").is_ok());
        assert!(json_concat("[]", &d126).is_ok());
        assert!(matches!(
            json_concat("[]", &d127),
            Err(Error::InvalidJson { .. })
        ));
        assert!(json_concat(&d126, "[]").is_ok());
        assert!(matches!(
            json_concat(&d127, "[]"),
            Err(Error::InvalidJson { .. })
        ));
        assert!(json_concat(&d126, "1").is_ok());
        assert!(matches!(
            json_concat(&d127, "1"),
            Err(Error::InvalidJson { .. })
        ));
        assert!(matches!(
            json_concat("1", &d127),
            Err(Error::InvalidJson { .. })
        ));

        // value_to_json: 1D and 2D jsonb arrays.
        let tz = TimeZone::Utc;
        let ok_1d = ArrayVal::from_1d(
            ArrayElemType::Json,
            &[Value::Json(Json::parse(&d126).unwrap())],
        )
        .unwrap();
        let err_1d = ArrayVal::from_1d(
            ArrayElemType::Json,
            &[Value::Json(Json::parse(&d127).unwrap())],
        )
        .unwrap();
        assert!(value_to_json(&Value::Array(ok_1d), &tz).is_ok());
        assert!(matches!(
            value_to_json(&Value::Array(err_1d), &tz),
            Err(Error::InvalidJson { .. })
        ));

        let ok_2d = ArrayVal::from_values(
            ArrayElemType::Json,
            &[1, 1],
            &[1, 1],
            &[Value::Json(Json::parse(&d125).unwrap())],
        )
        .unwrap();
        let err_2d = ArrayVal::from_values(
            ArrayElemType::Json,
            &[1, 1],
            &[1, 1],
            &[Value::Json(Json::parse(&d126).unwrap())],
        )
        .unwrap();
        assert!(value_to_json(&Value::Array(ok_2d), &tz).is_ok());
        assert!(matches!(
            value_to_json(&Value::Array(err_2d), &tz),
            Err(Error::InvalidJson { .. })
        ));
    }

    #[test]
    fn contains_cancellable_and_key_ops_poll_cancel() {
        // Pre-cancelled Resources aborts immediately even on mismatched scalar/object operands.
        let pre = CancelAfter::new(0);
        assert!(matches!(
            json_contains_with_resources("1", "{}", &pre),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            json_has_any_key_with_resources(
                r#"{"a":1}"#,
                &[Some("a".into())],
                &CancelAfter::new(0)
            ),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            json_has_all_keys_with_resources(
                r#"{"a":1}"#,
                &[Some("a".into())],
                &CancelAfter::new(0)
            ),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            json_delete_keys_with_resources(
                r#"{"a":1}"#,
                &[Some("a".into())],
                &CancelAfter::new(0)
            ),
            Err(Error::QueryCancelled { .. })
        ));

        // Nested arrays: poll cadence is every 256 comparisons.
        let mut h_inner = String::from("[");
        let mut n_inner = String::from("[");
        for i in 0..24 {
            if i > 0 {
                h_inner.push(',');
                n_inner.push(',');
            }
            h_inner.push('2');
            n_inner.push('1');
        }
        let h_bad = format!("{h_inner},1,3]");
        let h_ok = format!("{h_inner},1,9]");
        let n_sub = format!("{n_inner},9]");
        let mut h = String::from("[");
        let mut n = String::from("[");
        for i in 0..20 {
            if i > 0 {
                h.push(',');
                n.push(',');
            }
            h.push_str(if i == 19 { &h_ok } else { &h_bad });
            n.push_str(&n_sub);
        }
        h.push(']');
        n.push(']');

        let rc = CancelAfter::new(4);
        assert!(matches!(
            json_contains_with_resources(&h, &n, &rc),
            Err(Error::QueryCancelled { .. })
        ));
        assert_eq!(rc.polls(), 5);

        // Wide object key lookup and delete polling.
        let mut obj = String::from("{");
        for i in 0..600 {
            if i > 0 {
                obj.push(',');
            }
            obj.push_str(&format!(r#""k{i}":1"#));
        }
        obj.push('}');
        let missing_keys: Vec<Option<String>> = (0..600).map(|i| Some(format!("m{i}"))).collect();
        let rc_any = CancelAfter::new(3);
        assert!(matches!(
            json_has_any_key_with_resources(&obj, &missing_keys, &rc_any),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(rc_any.polls() > 3);

        let present_keys: Vec<Option<String>> = (0..600).map(|i| Some(format!("k{i}"))).collect();
        let rc_all = CancelAfter::new(3);
        assert!(matches!(
            json_has_all_keys_with_resources(&obj, &present_keys, &rc_all),
            Err(Error::QueryCancelled { .. })
        ));

        let rc_del_obj = CancelAfter::new(3);
        assert!(matches!(
            json_delete_keys_with_resources(&obj, &missing_keys, &rc_del_obj),
            Err(Error::QueryCancelled { .. })
        ));

        let mut arr = String::from("[");
        for i in 0..600 {
            if i > 0 {
                arr.push(',');
            }
            arr.push_str(&format!(r#""s{i}""#));
        }
        arr.push(']');
        let rc_del_arr = CancelAfter::new(3);
        assert!(matches!(
            json_delete_keys_with_resources(&arr, &missing_keys, &rc_del_arr),
            Err(Error::QueryCancelled { .. })
        ));

        // All-None keys slice also polls cancellation.
        let nulls = vec![None; 600];
        let rc_nulls = CancelAfter::new(2);
        assert!(matches!(
            json_has_any_key_with_resources("{}", &nulls, &rc_nulls),
            Err(Error::QueryCancelled { .. })
        ));
    }

    struct TrackedResInner {
        budget: usize,
        used: core::sync::atomic::AtomicUsize,
    }

    impl Resources for TrackedResInner {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let prev = self
                .used
                .fetch_add(bytes, core::sync::atomic::Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used
                    .fetch_sub(bytes, core::sync::atomic::Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
                    budget: self.budget,
                });
            }
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used
                .fetch_sub(bytes, core::sync::atomic::Ordering::Relaxed);
        }
        fn metered(&self) -> bool {
            true
        }
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &crate::TimeZone {
            &crate::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            crate::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    struct TrackedRes(alloc::sync::Arc<TrackedResInner>);

    impl TrackedRes {
        fn new(budget: usize) -> Self {
            Self(alloc::sync::Arc::new(TrackedResInner {
                budget,
                used: core::sync::atomic::AtomicUsize::new(0),
            }))
        }

        fn used(&self) -> usize {
            self.0.used.load(core::sync::atomic::Ordering::Relaxed)
        }
    }

    impl Resources for TrackedRes {
        fn check_cancel(&self) -> Result<()> {
            self.0.check_cancel()
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            self.0.reserve(bytes)
        }
        fn release(&self, bytes: usize) {
            self.0.release(bytes)
        }
        fn metered(&self) -> bool {
            true
        }
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &crate::TimeZone {
            self.0.time_zone()
        }
        fn is_read_only(&self) -> bool {
            self.0.is_read_only()
        }
        fn enum_def(&self, id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
            self.0.enum_def(id)
        }
        fn random_u64(&self) -> u64 {
            self.0.random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            self.0.hash_seed()
        }
        fn statement(&self) -> crate::ctx::SharedResources {
            let arc: alloc::sync::Arc<TrackedResInner> = alloc::sync::Arc::clone(&self.0);
            crate::ctx::SharedResources::new(arc)
        }
    }

    #[test]
    fn json_ops_with_resources_enforce_budget_and_leak_zero_bytes() {
        use crate::array_val::ArrayVal;
        use crate::types::ArrayElemType;

        let mut obj = String::from("{");
        for i in 0..80 {
            if i > 0 {
                obj.push(',');
            }
            obj.push_str(&format!(r#""k{i}":{i}"#));
        }
        obj.push_str(r#","n":null}"#);

        let tight = TrackedRes::new(512);
        let path_k0 = [Some("k0".to_owned())];
        let keys_m = [Some("m0".to_owned())];
        let tz = TimeZone::Utc;
        let big_arr = Value::Array(
            ArrayVal::from_1d(
                ArrayElemType::Text,
                &(0..40)
                    .map(|i| Value::text(&format!("element_{i:04}")))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        );

        assert!(matches!(
            json_strip_nulls_with_resources(&obj, false, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_concat_with_resources(&obj, r#"{"z":1}"#, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_set_with_resources(&obj, &path_k0, "99", true, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_delete_key_with_resources(&obj, "k0", &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_delete_keys_with_resources(&obj, &keys_m, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        let arr_json = format!(
            "[{}]",
            (0..100)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(matches!(
            json_delete_index_with_resources(&arr_json, 0, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_delete_path_with_resources(&obj, &path_k0, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_contains_with_resources(&obj, r#"{"k0":0}"#, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_has_key_with_resources(&obj, "k0", &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_has_any_key_with_resources(&obj, &keys_m, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_has_all_keys_with_resources(&obj, &path_k0, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_extract_path_raw_with_resources(&obj, &path_k0, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_extract_path_text_with_resources(&obj, &path_k0, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_typeof_with_resources(&obj, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            json_array_length_with_resources(&arr_json, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(matches!(
            value_to_json_with_resources(&big_arr, &tz, &tight),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight.used(), 0);

        // Generous budget succeeds and releases 100% of tracked bytes on return.
        let roomy = TrackedRes::new(1024 * 1024);
        assert!(json_strip_nulls_with_resources(&obj, false, &roomy).is_ok());
        assert!(json_concat_with_resources(&obj, r#"{"z":1}"#, &roomy).is_ok());
        assert!(json_set_with_resources(&obj, &path_k0, "99", true, &roomy).is_ok());
        assert!(json_delete_key_with_resources(&obj, "k0", &roomy).is_ok());
        assert!(value_to_json_with_resources(&big_arr, &tz, &roomy).is_ok());
        assert_eq!(roomy.used(), 0);

        // 2D array serialization via direct ArrayIter preserves exact layout.
        let arr2d = Value::Array(
            ArrayVal::from_values(
                ArrayElemType::Int32,
                &[2, 2],
                &[1, 1],
                &[
                    Value::Int32(1),
                    Value::Int32(2),
                    Value::Int32(3),
                    Value::Int32(4),
                ],
            )
            .unwrap(),
        );
        assert_eq!(
            value_to_json(&arr2d, &tz).unwrap().as_str(),
            "[[1,2],[3,4]]"
        );

        // write_object_filtered polls cancellation while building the BTreeMap (json_delete_key).
        let mut wide = String::from("{");
        for i in 0..600 {
            if i > 0 {
                wide.push(',');
            }
            wide.push_str(&format!(r#""k{i}":1"#));
        }
        wide.push('}');
        let rc_del = CancelAfter::new(2);
        assert!(matches!(
            json_delete_key_with_resources(&wide, "missing", &rc_del),
            Err(Error::QueryCancelled { .. })
        ));
    }

    #[test]
    fn metered_json_srfs_and_parse_token_cancel() {
        // 1. Tight budget clears `JsonTape::parse_tracked` but refuses `json_array_elements`,
        // `json_object_keys`, and `json_each` inside their output/entry metering with zero leak.
        let arr = format!(
            "[{}]",
            (0..64)
                .map(|i| format!(r#""item_{i}""#))
                .collect::<Vec<_>>()
                .join(",")
        );
        let arr_tape_bytes = JsonTape::parse(&arr).unwrap().allocated_bytes();
        let tight_arr = TrackedRes::new(arr_tape_bytes + 64);
        assert!(matches!(
            json_array_elements(&arr, true, &tight_arr),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight_arr.used(), 0);

        let obj = format!(
            "{{{}}}",
            (0..64)
                .map(|i| format!(r#""k_{i}":"v_{i}""#))
                .collect::<Vec<_>>()
                .join(",")
        );
        let obj_tape_bytes = JsonTape::parse(&obj).unwrap().allocated_bytes();
        let tight_keys = TrackedRes::new(obj_tape_bytes + 64);
        assert!(matches!(
            json_object_keys(&obj, &tight_keys),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight_keys.used(), 0);

        let tight_each = TrackedRes::new(obj_tape_bytes + 64);
        assert!(matches!(
            json_each(&obj, false, &tight_each),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tight_each.used(), 0);

        // 2. Per-token cancel fires inside JsonTape::parse_tracked even without reallocation:
        // 40-byte string elements ensure `input_len / 8 > token_count`, so `TrackedVec` never grows.
        let pad = "x".repeat(40);
        let no_realloc_arr = format!(
            "[{}]",
            (0..400)
                .map(|_| format!(r#""{pad}""#))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(no_realloc_arr.len() / 8 > 401);
        let cancel_res = CancelAfter::new(2);
        let sr = crate::ctx::SharedResources::new(alloc::sync::Arc::new(cancel_res));
        assert!(matches!(
            JsonTape::parse_tracked(&no_realloc_arr, sr),
            Err(Error::QueryCancelled { .. })
        ));
    }
}
