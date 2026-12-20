//! JSON path extraction, typed scalar accessors, and flattening helpers (ADR-0049).

use crate::error::{Error, Result};
use crate::value::{Json, Value};

/// Maximum object nesting depth flattened by [`json_flatten_scalars`].
pub const MAX_JSON_FLATTEN_DEPTH: usize = 8;

/// Strips an optional leading `"$."` JSONPath root prefix and returns the dot-separated segments.
fn normalize_path(path: &str) -> Option<&str> {
    let p = path.strip_prefix("$.").unwrap_or(path);
    if p.is_empty() { None } else { Some(p) }
}

/// Walks an already-normalized dot-separated `path` (e.g. `"processor"`, `"gpu.vram"`, or
/// `"$.a"` when the root object literally contains a `"$"` key) inside a parsed
/// [`serde_json::Value`] object without stripping any `"$."` prefix.
///
/// Returns `None` if `path` is empty, if any intermediate value is not a JSON object, or if any
/// segment is empty or missing.
pub fn json_extract_normalized_path<'a>(
    doc: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    if path.is_empty() {
        return None;
    }
    let mut cur = doc;
    for seg in path.split('.') {
        if seg.is_empty() {
            return None;
        }
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

/// Walks a dot-separated `path` (e.g. `"processor"`, `"gpu.vram"`, or `"$.gpu.vram"`) inside a
/// parsed [`serde_json::Value`] object, stripping at most one leading `"$."` prefix.
///
/// Returns `None` if `path` is empty, if any intermediate value is not a JSON object, or if any
/// segment is missing.
pub fn json_extract_path<'a>(
    doc: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let p = normalize_path(path)?;
    json_extract_normalized_path(doc, p)
}

fn parse_doc(json: &Json) -> Result<serde_json::Value> {
    serde_json::from_str(json.as_str()).map_err(|e| Error::InvalidJson {
        message: e.to_string(),
    })
}

/// Extracts `path` from `json` as a raw `Value::Json` (including `Json("null")` for explicit JSON
/// `null`), or `Value::Null` if the path does not exist.
pub fn json_extract_raw(json: &Json, path: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_extract_path(&doc, path) {
        Some(v) => Value::Json(Json::from_value(v)),
        None => Value::Null,
    })
}

/// Extracts exact single object key `key` from `json` as a raw `Value::Json` without splitting on
/// `.` or stripping a `"$."` prefix (ADR-0049 `->` operator semantics).
pub fn json_field_raw(json: &Json, key: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match doc.as_object().and_then(|o| o.get(key)) {
        Some(v) => Value::Json(Json::from_value(v)),
        None => Value::Null,
    })
}

fn format_json_text_value(val: Option<&serde_json::Value>) -> Value {
    match val {
        None | Some(serde_json::Value::Null) => Value::Null,
        Some(serde_json::Value::String(s)) => Value::text(s),
        Some(serde_json::Value::Bool(b)) => Value::text(if *b { "true" } else { "false" }),
        Some(serde_json::Value::Number(n)) => Value::text(&n.to_string()),
        Some(other) => Value::text(&other.to_string()),
    }
}

/// Extracts `path` from `json` as `Value::Text`, or `Value::Null` if missing or JSON `null`.
///
/// JSON strings are unquoted; numbers, booleans, arrays, and objects are formatted as compact text.
pub fn json_extract_text(json: &Json, path: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(format_json_text_value(json_extract_path(&doc, path)))
}

/// Extracts exact single object key `key` from `json` as `Value::Text` without splitting on `.`
/// or stripping a `"$."` prefix (ADR-0049 `->>` operator semantics).
pub fn json_field_text(json: &Json, key: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(format_json_text_value(
        doc.as_object().and_then(|o| o.get(key)),
    ))
}

/// Extracts `path` from `json` as `Value::Int64`, or `Value::Null` if missing, JSON `null`, or not
/// an exact 64-bit signed integer.
pub fn json_extract_i64(json: &Json, path: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_extract_path(&doc, path) {
        Some(serde_json::Value::Number(n)) => n.as_i64().map_or(Value::Null, Value::Int64),
        _ => Value::Null,
    })
}

/// Extracts `path` from `json` as `Value::Float64`, or `Value::Null` if missing, JSON `null`, or
/// not a finite JSON number.
pub fn json_extract_f64(json: &Json, path: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_extract_path(&doc, path) {
        Some(serde_json::Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map_or(Value::Null, Value::float),
        _ => Value::Null,
    })
}

/// Extracts `path` from `json` as `Value::Bool`, or `Value::Null` if missing, JSON `null`, or not a
/// JSON boolean.
pub fn json_extract_bool(json: &Json, path: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_extract_path(&doc, path) {
        Some(serde_json::Value::Bool(b)) => Value::Bool(*b),
        _ => Value::Null,
    })
}

fn json_array_elem(doc: &serde_json::Value, idx: i64) -> Option<&serde_json::Value> {
    let arr = doc.as_array()?;
    let len = i64::try_from(arr.len()).ok()?;
    let pos = if idx < 0 { len.checked_add(idx)? } else { idx };
    if pos < 0 || pos >= len {
        return None;
    }
    arr.get(usize::try_from(pos).ok()?)
}

/// Extracts array element `idx` (0-based; negative counts from the end, matching PostgreSQL) as
/// raw `Value::Json` (preserving JSON `null` as `Json("null")`), or SQL `Value::Null` when
/// out-of-bounds or when `json` is not a JSON array.
pub fn json_extract_index_raw(json: &Json, idx: i64) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_array_elem(&doc, idx) {
        Some(v) => Value::Json(Json::from_value(v)),
        None => Value::Null,
    })
}

/// Extracts array element `idx` as `Value::Text`, or SQL `Value::Null` when out-of-bounds,
/// non-array, or JSON `null`.
pub fn json_extract_index_text(json: &Json, idx: i64) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_array_elem(&doc, idx) {
        None | Some(serde_json::Value::Null) => Value::Null,
        Some(serde_json::Value::String(s)) => Value::text(s),
        Some(serde_json::Value::Bool(b)) => Value::text(if *b { "true" } else { "false" }),
        Some(serde_json::Value::Number(n)) => Value::text(&n.to_string()),
        Some(other) => Value::text(&other.to_string()),
    })
}

/// Extracts array element `idx` as `Value::Int64`, or SQL `Value::Null` when out-of-bounds,
/// non-array, JSON `null`, or not an exact 64-bit integer.
pub fn json_extract_index_i64(json: &Json, idx: i64) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_array_elem(&doc, idx) {
        Some(serde_json::Value::Number(n)) => n.as_i64().map_or(Value::Null, Value::Int64),
        _ => Value::Null,
    })
}

/// Extracts array element `idx` as `Value::Float64`, or SQL `Value::Null` when out-of-bounds,
/// non-array, JSON `null`, or not a finite JSON number.
pub fn json_extract_index_f64(json: &Json, idx: i64) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_array_elem(&doc, idx) {
        Some(serde_json::Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map_or(Value::Null, Value::float),
        _ => Value::Null,
    })
}

/// Extracts array element `idx` as `Value::Bool`, or SQL `Value::Null` when out-of-bounds,
/// non-array, JSON `null`, or not a JSON boolean.
pub fn json_extract_index_bool(json: &Json, idx: i64) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_array_elem(&doc, idx) {
        Some(serde_json::Value::Bool(b)) => Value::Bool(*b),
        _ => Value::Null,
    })
}

/// Converts a canonical [`Json`] root value into a scalar [`Value`] (`Null`, `Bool`, `Int64`,
/// `Float64`, or `Text`). Returns `None` for JSON arrays, objects, or non-finite/out-of-range
/// numbers.
pub fn json_to_scalar(json: &Json) -> Result<Option<Value>> {
    let doc = parse_doc(json)?;
    Ok(match doc {
        serde_json::Value::Null => Some(Value::Null),
        serde_json::Value::Bool(b) => Some(Value::Bool(b)),
        serde_json::Value::String(s) => Some(Value::text(&s)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Value::Int64(i))
            } else {
                n.as_f64().filter(|f| f.is_finite()).map(Value::float)
            }
        }
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => None,
    })
}

/// Extracts a single JSON key directly from a `serde_json::Value` into a typed scalar `Value`
/// (`Int64`, `Float64`, `Bool`, `Text`). Returns `None` for JSON `null`, arrays, objects, or
/// non-canonical negative zero (`-0.0`) so lossless subcolumn shredding keeps them in the residual.
pub fn json_scalar_value(v: &serde_json::Value) -> Option<Value> {
    match v {
        serde_json::Value::Bool(b) => Some(Value::Bool(*b)),
        serde_json::Value::String(s) => Some(Value::text(s)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Value::Int64(i))
            } else if let Some(f) = n.as_f64()
                && f.is_finite()
                && f.to_bits() != (-0.0_f64).to_bits()
            {
                Some(Value::float(f))
            } else {
                None
            }
        }
        serde_json::Value::Null | serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            None
        }
    }
}

/// Extracts `path` from `json` directly into a typed scalar [`Value`] (`Bool`, `Int64`, `Float64`,
/// or `Text`), returning `Ok(None)` if missing, JSON `null`, array, object, or non-canonical `-0.0`.
pub fn json_extract_scalar(json: &Json, path: &str) -> Result<Option<Value>> {
    let doc = parse_doc(json)?;
    Ok(json_extract_path(&doc, path).and_then(json_scalar_value))
}

/// Borrowed typed JSON leaf scalar emitted by [`json_for_each_scalar`] without allocating owned
/// `String` or `Arc<str>` values per field (`ADR-0049`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JsonScalarRef<'a> {
    /// JSON boolean (`true` or `false`).
    Bool(bool),
    /// Exact 64-bit signed integer.
    Int64(i64),
    /// Finite 64-bit float (excluding non-canonical `-0.0`).
    Float64(f64),
    /// Unescaped UTF-8 string value.
    Text(&'a str),
}

impl JsonScalarRef<'_> {
    /// Converts this borrowed scalar reference into an owned [`Value`].
    #[must_use]
    pub fn to_value(self) -> Value {
        match self {
            Self::Bool(b) => Value::Bool(b),
            Self::Int64(n) => Value::Int64(n),
            Self::Float64(f) => Value::float(f),
            Self::Text(s) => Value::text(s),
        }
    }

    /// Returns the matching [`crate::DataType`] of this scalar.
    #[must_use]
    pub const fn data_type(self) -> crate::DataType {
        match self {
            Self::Bool(_) => crate::DataType::Bool,
            Self::Int64(_) => crate::DataType::Int64,
            Self::Float64(_) => crate::DataType::Float64,
            Self::Text(_) => crate::DataType::Text,
        }
    }
}

/// Returns `true` if canonical JSON text `s` is a flat object with no nested objects or arrays
/// outside string literals.
#[inline]
fn is_flat_canonical_object(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != b'{' || b[b.len() - 1] != b'}' {
        return false;
    }
    let mut in_str = false;
    let mut esc = false;
    for &c in &b[1..b.len() - 1] {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b'{' || c == b'[' {
            return false;
        }
    }
    !in_str && !esc
}

/// Checks whether any object key in a flat canonical JSON object contains a backslash escape
/// (so `json_for_each_scalar` never partially emits callbacks before falling back).
#[inline]
fn has_escaped_key(s: &str) -> bool {
    let b = s.as_bytes();
    if !b.contains(&b'\\') {
        return false;
    }
    let end = b.len().saturating_sub(1);
    let mut i = 1usize;
    while i < end {
        if b[i] != b'"' {
            return true;
        }
        i += 1;
        while i < end && b[i] != b'"' {
            if b[i] == b'\\' {
                return true;
            }
            i += 1;
        }
        i += 2; // closing '"' and ':'
        if i >= end {
            return false;
        }
        if b[i] == b'"' {
            i += 1;
            while i < end {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            while i < end && b[i] != b',' {
                i += 1;
            }
        }
        if i < end && b[i] == b',' {
            i += 1;
        }
    }
    false
}

/// Classification of a field value encountered by [`scan_flat_canonical_object`].
#[derive(Clone, Copy, Debug)]
enum FlatVal<'a> {
    Scalar(JsonScalarRef<'a>),
    Null,
    Unshreddable,
}

/// Parses one flat canonical JSON object (satisfying [`is_flat_canonical_object`]) in a single
/// pass without allocating a DOM tree, invoking `f(key, val)` for every key-value pair.
///
/// Unescaped string values are borrowed zero-copy; escaped string values (e.g. `"2.5\" SATA"`)
/// are unescaped individually. Returns `false` if a key contains an escape or the input is
/// unexpectedly malformed, letting callers fall back to `serde_json`.
fn scan_flat_canonical_object<'a, F>(s: &'a str, mut f: F) -> bool
where
    F: FnMut(&'a str, FlatVal<'_>),
{
    let b = s.as_bytes();
    let end = b.len() - 1;
    let mut i = 1usize;
    if i == end {
        return true;
    }
    loop {
        if i >= end || b[i] != b'"' {
            return false;
        }
        i += 1;
        let k_start = i;
        while i < end && b[i] != b'"' {
            if b[i] == b'\\' {
                return false;
            }
            i += 1;
        }
        if i >= end {
            return false;
        }
        let key = &s[k_start..i];
        i += 1; // closing '"'
        if i >= end || b[i] != b':' {
            return false;
        }
        i += 1; // ':'
        if i >= end {
            return false;
        }
        match b[i] {
            b'"' => {
                let quote_start = i;
                i += 1;
                let v_start = i;
                let mut has_escape = false;
                while i < end {
                    if b[i] == b'\\' {
                        has_escape = true;
                        i += 2;
                        continue;
                    }
                    if b[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                if i >= end {
                    return false;
                }
                let quote_end = i;
                i += 1;
                if !has_escape {
                    f(
                        key,
                        FlatVal::Scalar(JsonScalarRef::Text(&s[v_start..quote_end])),
                    );
                } else {
                    let Ok(unesc) = serde_json::from_str::<String>(&s[quote_start..=quote_end])
                    else {
                        return false;
                    };
                    f(key, FlatVal::Scalar(JsonScalarRef::Text(&unesc)));
                }
            }
            b't' => {
                if i + 4 > end || &b[i..i + 4] != b"true" {
                    return false;
                }
                i += 4;
                f(key, FlatVal::Scalar(JsonScalarRef::Bool(true)));
            }
            b'f' => {
                if i + 5 > end || &b[i..i + 5] != b"false" {
                    return false;
                }
                i += 5;
                f(key, FlatVal::Scalar(JsonScalarRef::Bool(false)));
            }
            b'n' => {
                if i + 4 > end || &b[i..i + 4] != b"null" {
                    return false;
                }
                i += 4;
                f(key, FlatVal::Null);
            }
            b'-' | b'0'..=b'9' => {
                let n_start = i;
                while i < end && b[i] != b',' {
                    i += 1;
                }
                let num_str = &s[n_start..i];
                let has_dot_or_exp = num_str
                    .as_bytes()
                    .iter()
                    .any(|&c| matches!(c, b'.' | b'e' | b'E'));
                let val = if !has_dot_or_exp
                    && num_str != "-0"
                    && let Ok(n) = num_str.parse::<i64>()
                {
                    FlatVal::Scalar(JsonScalarRef::Int64(n))
                } else if has_dot_or_exp
                    && let Ok(v) = num_str.parse::<f64>()
                    && v.is_finite()
                    && v.to_bits() != (-0.0_f64).to_bits()
                    && serde_json::Number::from_f64(v).is_some_and(|n2| n2.to_string() == num_str)
                {
                    FlatVal::Scalar(JsonScalarRef::Float64(v))
                } else {
                    FlatVal::Unshreddable
                };
                f(key, val);
            }
            _ => return false,
        }
        if i == end {
            return true;
        }
        if b[i] != b',' {
            return false;
        }
        i += 1;
    }
}

/// One indexing event emitted by [`json_for_each_indexable`] (`ADR-0049`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JsonIndexEvent<'a> {
    /// A lossless indexable scalar at dot-path `path`.
    Scalar(&'a str, JsonScalarRef<'a>),
    /// An unindexed value at known dot-path `path` (nested object, array, `-0.0`,
    /// `u64 > i64::MAX`, or non-lossless float); callers mark `path`'s per-path overflow bitmap.
    OverflowPath(&'a str),
    /// Unindexed content whose path cannot be represented (depth `>= max_depth`, empty/dot/NUL
    /// key, or non-object non-null root); callers mark the document's global overflow bitmap.
    OverflowAny,
}

/// Visits every lossless indexable scalar leaf of a JSON object as `(dot_path, JsonScalarRef)` up
/// to `max_depth` nesting levels without allocating a DOM tree or owned per-field strings on flat
/// canonical objects (`ADR-0049`).
///
/// Object keys containing `.` or NUL are skipped so dot-paths remain unambiguous. Non-object
/// roots, arrays, explicit JSON `null` leaves, non-canonical `-0.0`, and non-lossless numbers
/// (such as `u64 > i64::MAX`) produce no callbacks.
pub fn json_for_each_scalar<F>(json: &Json, max_depth: usize, mut f: F) -> Result<()>
where
    F: FnMut(&str, JsonScalarRef<'_>),
{
    json_for_each_indexable(json, max_depth, |ev| {
        if let JsonIndexEvent::Scalar(path, sv) = ev {
            f(path, sv);
        }
    })
}

/// Visits every indexable scalar leaf of `json` AND reports every unindexed value via
/// [`JsonIndexEvent`] so bitmap indexes uphold the candidate-superset invariant (`ADR-0049`).
pub fn json_for_each_indexable<F>(json: &Json, max_depth: usize, mut f: F) -> Result<()>
where
    F: FnMut(JsonIndexEvent<'_>),
{
    if max_depth == 0 {
        if json.as_str() != "null" && json.as_str() != "{}" {
            f(JsonIndexEvent::OverflowAny);
        }
        return Ok(());
    }
    let s = json.as_str();
    if is_flat_canonical_object(s) && !has_escaped_key(s) {
        let ok = scan_flat_canonical_object(s, |k, val| {
            if k.is_empty() || k.as_bytes().contains(&b'.') || k.as_bytes().contains(&0) {
                f(JsonIndexEvent::OverflowAny);
                return;
            }
            match val {
                FlatVal::Scalar(sv) => f(JsonIndexEvent::Scalar(k, sv)),
                FlatVal::Unshreddable => f(JsonIndexEvent::OverflowPath(k)),
                FlatVal::Null => {}
            }
        });
        if ok {
            return Ok(());
        }
    }
    let doc = parse_doc(json)?;
    if !matches!(doc, serde_json::Value::Object(_) | serde_json::Value::Null) {
        f(JsonIndexEvent::OverflowAny);
        return Ok(());
    }
    let mut prefix = String::new();
    for_each_indexable_rec(&doc, max_depth, 0, &mut prefix, &mut f);
    Ok(())
}

fn for_each_indexable_rec<F>(
    val: &serde_json::Value,
    max_depth: usize,
    depth: usize,
    prefix: &mut String,
    f: &mut F,
) where
    F: FnMut(JsonIndexEvent<'_>),
{
    let Some(map) = val.as_object() else {
        return;
    };
    if depth >= max_depth {
        if !map.is_empty() {
            f(JsonIndexEvent::OverflowAny);
        }
        return;
    }
    let saved_len = prefix.len();
    for (k, v) in map {
        if k.is_empty() || k.contains('.') || k.contains('\0') {
            f(JsonIndexEvent::OverflowAny);
            continue;
        }
        if saved_len > 0 {
            prefix.push('.');
        }
        prefix.push_str(k);
        match v {
            serde_json::Value::Object(_) => {
                f(JsonIndexEvent::OverflowPath(prefix.as_str()));
                for_each_indexable_rec(v, max_depth, depth + 1, prefix, f);
            }
            serde_json::Value::Array(_) => f(JsonIndexEvent::OverflowPath(prefix.as_str())),
            serde_json::Value::Bool(b) => {
                f(JsonIndexEvent::Scalar(
                    prefix.as_str(),
                    JsonScalarRef::Bool(*b),
                ));
            }
            serde_json::Value::String(s) => {
                f(JsonIndexEvent::Scalar(
                    prefix.as_str(),
                    JsonScalarRef::Text(s.as_str()),
                ));
            }
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64()
                    && serde_json::Number::from(i).to_string() == n.to_string()
                {
                    f(JsonIndexEvent::Scalar(
                        prefix.as_str(),
                        JsonScalarRef::Int64(i),
                    ));
                } else if let Some(fv) = n.as_f64()
                    && fv.is_finite()
                    && fv.to_bits() != (-0.0_f64).to_bits()
                    && serde_json::Number::from_f64(fv)
                        .is_some_and(|n2| n2.to_string() == n.to_string())
                {
                    f(JsonIndexEvent::Scalar(
                        prefix.as_str(),
                        JsonScalarRef::Float64(fv),
                    ));
                } else {
                    f(JsonIndexEvent::OverflowPath(prefix.as_str()));
                }
            }
            serde_json::Value::Null => {}
        }
        prefix.truncate(saved_len);
    }
}

/// Flattens all scalar leaf values of a JSON object into `(dot_path, typed_scalar_value)` pairs,
/// up to `max_depth` nesting levels.
///
/// Object keys containing `.` or NUL are skipped so dot-paths remain unambiguous. Non-object roots,
/// arrays, and explicit JSON `null` leaves produce no entries.
pub fn json_flatten_scalars(json: &Json, max_depth: usize) -> Result<Vec<(String, Value)>> {
    let mut out = Vec::new();
    json_for_each_scalar(json, max_depth, |path, sv| {
        out.push((path.to_owned(), sv.to_value()));
    })?;
    Ok(out)
}

/// Maximum number of shredded typed subcolumns stored in a single `JsonShredded` chunk (ADR-0049).
pub const MAX_SHREDDED_PATHS: usize = 128;

/// Maximum UTF-8 byte length of a single shredded JSON dot-path (ADR-0049).
pub const MAX_SHREDDED_PATH_LEN: usize = 256;

/// Extracts `path` (stripping at most one leading `"$."` prefix) from `json` typed as `target`
/// (`Text`, `Int64`, `Float64`, `Bool`, or `Json`).
pub fn json_extract_typed(json: &Json, path: &str, target: crate::DataType) -> Result<Value> {
    match target {
        crate::DataType::Text => json_extract_text(json, path),
        crate::DataType::Int64 => json_extract_i64(json, path),
        crate::DataType::Float64 => json_extract_f64(json, path),
        crate::DataType::Bool => json_extract_bool(json, path),
        crate::DataType::Json => json_extract_raw(json, path),
        _ => Ok(Value::Null),
    }
}

/// Extracts an already-normalized dot-separated `path` (without stripping any `"$."` prefix) from
/// `json` directly into a typed scalar [`Value`] (`Bool`, `Int64`, `Float64`, or `Text`), returning
/// `Ok(None)` if missing, JSON `null`, array, object, or non-canonical `-0.0`.
pub fn json_extract_normalized_scalar(json: &Json, path: &str) -> Result<Option<Value>> {
    let doc = parse_doc(json)?;
    Ok(json_extract_normalized_path(&doc, path).and_then(json_scalar_value))
}

/// Extracts an already-normalized dot-separated `path` (without stripping any `"$."` prefix) from
/// `json` typed as `target` (`Text`, `Int64`, `Float64`, `Bool`, or `Json`).
pub fn json_extract_normalized_typed(
    json: &Json,
    path: &str,
    target: crate::DataType,
) -> Result<Value> {
    let doc = parse_doc(json)?;
    let val = json_extract_normalized_path(&doc, path);
    Ok(match target {
        crate::DataType::Text => format_json_text_value(val),
        crate::DataType::Int64 => match val {
            Some(serde_json::Value::Number(n)) => n.as_i64().map_or(Value::Null, Value::Int64),
            _ => Value::Null,
        },
        crate::DataType::Float64 => match val {
            Some(serde_json::Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map_or(Value::Null, Value::float),
            _ => Value::Null,
        },
        crate::DataType::Bool => match val {
            Some(serde_json::Value::Bool(b)) => Value::Bool(*b),
            _ => Value::Null,
        },
        crate::DataType::Json => match val {
            Some(v) => Value::Json(Json::from_value(v)),
            None => Value::Null,
        },
        _ => Value::Null,
    })
}

/// Converts a typed scalar stored in a shredded subcolumn into the SQL result type requested by a
/// JSON extractor (`JSON_TEXT`, `JSON_INT`, `JSON_FLOAT`, `JSON_BOOL`, `JSON_EXTRACT`).
pub fn coerce_shredded_scalar(val: &Value, target: crate::DataType) -> Value {
    if matches!(val, Value::Null) {
        return Value::Null;
    }
    match (val, target) {
        (Value::Text(_), crate::DataType::Text)
        | (Value::Int16(_), crate::DataType::Int16)
        | (Value::Int32(_), crate::DataType::Int32)
        | (Value::Int64(_), crate::DataType::Int64)
        | (Value::Float32(_), crate::DataType::Float32)
        | (Value::Float64(_), crate::DataType::Float64)
        | (Value::Bool(_), crate::DataType::Bool) => val.clone(),
        (Value::Int16(n), crate::DataType::Int32) => Value::Int32(i32::from(*n)),
        (Value::Int16(n), crate::DataType::Int64) => Value::Int64(i64::from(*n)),
        (Value::Int32(n), crate::DataType::Int64) => Value::Int64(i64::from(*n)),
        (Value::Int64(n), crate::DataType::Int32) => {
            i32::try_from(*n).map_or(Value::Null, Value::Int32)
        }
        (Value::Int64(n), crate::DataType::Int16) => {
            i16::try_from(*n).map_or(Value::Null, Value::Int16)
        }
        (Value::Int64(n), crate::DataType::Float64) => Value::float(*n as f64),
        (Value::Int64(n), crate::DataType::Float32) => Value::float32(*n as f32),
        (Value::Float64(f), crate::DataType::Float32) => Value::float32(f.get() as f32),
        (Value::Int64(n), crate::DataType::Text) => Value::text(&n.to_string()),
        (Value::Float64(f), crate::DataType::Text) => serde_json::Number::from_f64(f.get())
            .map_or_else(
                || Value::text(&f.get().to_string()),
                |n| Value::text(&n.to_string()),
            ),
        (Value::Bool(b), crate::DataType::Text) => Value::text(if *b { "true" } else { "false" }),
        (Value::Text(s), crate::DataType::Json) => {
            Value::Json(Json::from_value(&serde_json::Value::String(s.to_string())))
        }
        (Value::Int64(n), crate::DataType::Json) => {
            Value::Json(Json::from_value(&serde_json::Value::Number((*n).into())))
        }
        (Value::Float64(f), crate::DataType::Json) => serde_json::Number::from_f64(f.get())
            .map_or(Value::Null, |n| {
                Value::Json(Json::from_value(&serde_json::Value::Number(n)))
            }),
        (Value::Bool(b), crate::DataType::Json) => {
            Value::Json(Json::from_value(&serde_json::Value::Bool(*b)))
        }
        _ => Value::Null,
    }
}

/// A typed JSON path predicate pushed down into column-primary storage scans (ADR-0049).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonPathFilter {
    /// Table column slot holding the `DataType::Json` column.
    pub column: crate::ColumnId,
    /// Normalized dot-separated JSON path (no leading `"$."`).
    pub path: String,
    /// Target scalar type of the extractor (`Text`, `Int64`, `Float64`, or `Bool`).
    pub target_type: crate::DataType,
    /// Range predicate over values of `target_type`.
    pub range: crate::ValueRange,
}

impl JsonPathFilter {
    /// Evaluates this JSON path filter against a `Value::Json` (or `Value::Null`).
    pub fn matches(&self, val: &Value) -> bool {
        let extracted = match val {
            Value::Json(j) => json_extract_normalized_typed(j, &self.path, self.target_type)
                .unwrap_or(Value::Null),
            _ => Value::Null,
        };
        self.range.matches(&extracted)
    }
}

/// A typed JSON subcolumn projection pushed down into column-primary storage scans (ADR-0049).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonPathProj {
    /// Table column slot holding the `DataType::Json` column.
    pub column: crate::ColumnId,
    /// Normalized dot-separated JSON path (no leading `"$."`).
    pub path: String,
    /// Target output type (`Text`, `Int64`, `Float64`, `Bool`, or `Json`).
    pub target_type: crate::DataType,
}

impl JsonPathProj {
    /// Evaluates this projection on a `Value::Json` (or `Value::Null`).
    pub fn eval(&self, val: &Value) -> Result<Value> {
        match val {
            Value::Json(j) => json_extract_normalized_typed(j, &self.path, self.target_type),
            Value::Null => Ok(Value::Null),
            _ => Ok(Value::Null),
        }
    }
}

/// One typed shredded subcolumn produced by [`shred_json_batch`].
#[derive(Clone, Debug)]
pub struct ShreddedSubcolumn {
    /// Dot-separated path (strictly sorted across a [`ShreddedJson`]).
    pub path: String,
    /// Scalar type (`Int64`, `Float64`, `Bool`, or `Text`).
    pub data_type: crate::DataType,
    /// Column of length `q` (`nullable` slots; `Null` means path absent in that row).
    pub column: crate::Column,
}

/// Result of shredding `q` non-NULL canonical JSON documents into typed subcolumns plus an
/// optional minimal lossless residual `DataType::Json` column (ADR-0049).
#[derive(Clone, Debug)]
pub struct ShreddedJson {
    /// Typed subcolumns sorted strictly ascending by `path` bytes.
    pub subcolumns: Vec<ShreddedSubcolumn>,
    /// Residual `DataType::Json` column of length `q`, or `None` if every row was 100% shredded.
    pub residual: Option<crate::Column>,
}

fn json_shreddable_scalar(v: &serde_json::Value) -> Option<(crate::DataType, Value)> {
    match v {
        serde_json::Value::Bool(b) => Some((crate::DataType::Bool, Value::Bool(*b))),
        serde_json::Value::String(s) => Some((crate::DataType::Text, Value::text(s))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if serde_json::Number::from(i).to_string() == n.to_string() {
                    Some((crate::DataType::Int64, Value::Int64(i)))
                } else {
                    None
                }
            } else if let Some(f) = n.as_f64()
                && f.is_finite()
                && f.to_bits() != (-0.0_f64).to_bits()
                && serde_json::Number::from_f64(f).is_some_and(|n2| n2.to_string() == n.to_string())
            {
                Some((crate::DataType::Float64, Value::float(f)))
            } else {
                None
            }
        }
        serde_json::Value::Null | serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            None
        }
    }
}

#[derive(Clone, Copy)]
enum PathState {
    Uniform(crate::DataType, usize),
    Conflict,
}

fn discover_paths_rec(
    map: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
    prefix: &mut String,
    stats: &mut std::collections::BTreeMap<String, PathState>,
) {
    if depth >= MAX_JSON_FLATTEN_DEPTH {
        return;
    }
    let saved = prefix.len();
    for (k, v) in map {
        if k.is_empty() || k.contains('.') || k.contains('\0') {
            continue;
        }
        if saved > 0 {
            prefix.push('.');
        }
        prefix.push_str(k);
        if prefix.len() <= MAX_SHREDDED_PATH_LEN {
            match v {
                serde_json::Value::Object(child) => {
                    stats.insert(prefix.clone(), PathState::Conflict);
                    if !child.is_empty() {
                        discover_paths_rec(child, depth + 1, prefix, stats);
                    }
                }
                _ => match json_shreddable_scalar(v) {
                    Some((dt, _)) => match stats.get_mut(prefix.as_str()) {
                        Some(PathState::Uniform(prev_dt, cnt)) if *prev_dt == dt => {
                            *cnt += 1;
                        }
                        Some(state) => {
                            *state = PathState::Conflict;
                        }
                        None => {
                            stats.insert(prefix.clone(), PathState::Uniform(dt, 1));
                        }
                    },
                    None => {
                        stats.insert(prefix.clone(), PathState::Conflict);
                    }
                },
            }
        }
        prefix.truncate(saved);
    }
}

fn split_object_rec(
    map: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
    prefix: &mut String,
    path_index: &std::collections::HashMap<&str, usize>,
    row_vals: &mut [Option<Value>],
) -> Option<serde_json::Map<String, serde_json::Value>> {
    if depth >= MAX_JSON_FLATTEN_DEPTH {
        return Some(map.clone());
    }
    let mut residual = serde_json::Map::new();
    let saved = prefix.len();
    for (k, v) in map {
        if k.is_empty() || k.contains('.') || k.contains('\0') {
            residual.insert(k.clone(), v.clone());
            continue;
        }
        if saved > 0 {
            prefix.push('.');
        }
        prefix.push_str(k);
        match v {
            serde_json::Value::Object(child) => {
                if child.is_empty() {
                    residual.insert(k.clone(), v.clone());
                } else if let Some(child_res) =
                    split_object_rec(child, depth + 1, prefix, path_index, row_vals)
                {
                    residual.insert(k.clone(), serde_json::Value::Object(child_res));
                }
            }
            _ => {
                if let Some(&idx) = path_index.get(prefix.as_str())
                    && let Some((_, val)) = json_shreddable_scalar(v)
                {
                    row_vals[idx] = Some(val);
                } else {
                    residual.insert(k.clone(), v.clone());
                }
            }
        }
        prefix.truncate(saved);
    }
    if residual.is_empty() {
        None
    } else {
        Some(residual)
    }
}

/// Fast path for [`shred_json_batch`] when every document in `docs` is a flat canonical JSON
/// object with uniform scalar paths (no escapes, nested objects, arrays, nulls, conflicts, or
/// paths beyond `max_paths`). Scans borrowed slices directly into typed columns without
/// allocating `serde_json::Value` DOM trees.
fn try_shred_flat_json_batch(docs: &[&Json], max_paths: usize) -> Option<ShreddedJson> {
    if !docs.iter().all(|d| is_flat_canonical_object(d.as_str())) {
        return None;
    }
    let mut stats: std::collections::BTreeMap<&str, PathState> = std::collections::BTreeMap::new();
    let mut clean = true;
    for doc in docs {
        let ok = scan_flat_canonical_object(doc.as_str(), |k, val| {
            if !clean {
                return;
            }
            if k.is_empty()
                || k.len() > MAX_SHREDDED_PATH_LEN
                || k.as_bytes().contains(&b'.')
                || k.as_bytes().contains(&0)
            {
                clean = false;
                return;
            }
            let FlatVal::Scalar(sv) = val else {
                clean = false;
                return;
            };
            let dt = sv.data_type();
            match stats.get_mut(k) {
                Some(PathState::Uniform(prev_dt, cnt)) if *prev_dt == dt => {
                    *cnt += 1;
                }
                Some(_) => {
                    clean = false;
                }
                None => {
                    stats.insert(k, PathState::Uniform(dt, 1));
                    if stats.len() > max_paths {
                        clean = false;
                    }
                }
            }
        });
        if !ok || !clean {
            return None;
        }
    }
    if stats.is_empty() {
        return None;
    }

    // `BTreeMap<&str, _>` is already in strictly ascending UTF-8 byte order.
    let q = docs.len();
    let mut uniform: Vec<(&str, crate::DataType)> = Vec::with_capacity(stats.len());
    let mut columns: Vec<crate::Column> = Vec::with_capacity(stats.len());
    let mut path_index: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(stats.len());
    for (idx, (path, state)) in stats.into_iter().enumerate() {
        let PathState::Uniform(dt, _) = state else {
            return None;
        };
        uniform.push((path, dt));
        columns.push(crate::Column::with_capacity(dt, q));
        path_index.insert(path, idx);
    }

    // Push per-row values directly into typed columns, tracking which columns were populated in
    // each row so sparse rows only touch present paths plus O(num_cols) null fills.
    let num_cols = columns.len();
    let mut seen_gen: Vec<u32> = vec![0; num_cols];
    for (row_idx, doc) in docs.iter().enumerate() {
        let cur_gen = u32::try_from(row_idx + 1).expect("chunk rows fit in u32");
        let ok = scan_flat_canonical_object(doc.as_str(), |k, val| {
            if let Some(&col_idx) = path_index.get(k)
                && let FlatVal::Scalar(sv) = val
            {
                columns[col_idx].push(&sv.to_value());
                seen_gen[col_idx] = cur_gen;
            }
        });
        if !ok {
            return None;
        }
        for (col_idx, col) in columns.iter_mut().enumerate() {
            if seen_gen[col_idx] != cur_gen {
                col.push(&Value::Null);
            }
        }
    }

    let subcols: Vec<ShreddedSubcolumn> = uniform
        .into_iter()
        .zip(columns)
        .map(|((path, data_type), column)| ShreddedSubcolumn {
            path: path.to_owned(),
            data_type,
            column,
        })
        .collect();

    Some(ShreddedJson {
        subcolumns: subcols,
        residual: None,
    })
}

/// Analyzes `docs` and shreds up to `max_paths` uniform scalar JSON paths into typed columns plus
/// a minimal lossless residual column (ADR-0049).
///
/// Returns `Ok(None)` if `docs` is empty or no uniform scalar path can be shredded.
pub fn shred_json_batch(docs: &[&Json], max_paths: usize) -> Result<Option<ShreddedJson>> {
    if docs.is_empty() || max_paths == 0 {
        return Ok(None);
    }
    if let Some(fast) = try_shred_flat_json_batch(docs, max_paths) {
        return Ok(Some(fast));
    }
    let mut parsed = Vec::with_capacity(docs.len());
    let mut stats: std::collections::BTreeMap<String, PathState> =
        std::collections::BTreeMap::new();
    let mut prefix = String::new();
    for doc in docs {
        let v = parse_doc(doc)?;
        if let Some(map) = v.as_object() {
            prefix.clear();
            discover_paths_rec(map, 0, &mut prefix, &mut stats);
        }
        parsed.push(v);
    }

    let mut uniform: Vec<(String, crate::DataType, usize)> = stats
        .into_iter()
        .filter_map(|(path, state)| match state {
            PathState::Uniform(dt, cnt) if cnt > 0 => Some((path, dt, cnt)),
            _ => None,
        })
        .collect();
    if uniform.is_empty() {
        return Ok(None);
    }
    if uniform.len() > max_paths {
        uniform.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| a.0.as_bytes().cmp(b.0.as_bytes()))
        });
        uniform.truncate(max_paths);
    }
    uniform.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let q = docs.len();
    let mut columns: Vec<crate::Column> = uniform
        .iter()
        .map(|(_, dt, _)| crate::Column::with_capacity(*dt, q))
        .collect();
    let path_index: std::collections::HashMap<&str, usize> = uniform
        .iter()
        .enumerate()
        .map(|(i, (path, _, _))| (path.as_str(), i))
        .collect();

    let mut residual_col = crate::Column::with_capacity(crate::DataType::Json, q);
    let mut any_residual = false;
    let mut row_vals: Vec<Option<Value>> = vec![None; columns.len()];
    for (doc_idx, val) in parsed.iter().enumerate() {
        row_vals.fill(None);
        match val {
            serde_json::Value::Object(map) => {
                prefix.clear();
                if let Some(res_map) =
                    split_object_rec(map, 0, &mut prefix, &path_index, &mut row_vals)
                {
                    any_residual = true;
                    residual_col.push(&Value::Json(Json::from_value(&serde_json::Value::Object(
                        res_map,
                    ))));
                } else {
                    residual_col.push(&Value::Null);
                }
            }
            _ => {
                any_residual = true;
                residual_col.push(&Value::Json(docs[doc_idx].clone()));
            }
        }
        for (col, rv) in columns.iter_mut().zip(row_vals.iter_mut()) {
            match rv.take() {
                Some(v) => col.push(&v),
                None => col.push(&Value::Null),
            }
        }
    }
    drop(path_index);
    let subcols: Vec<ShreddedSubcolumn> = uniform
        .into_iter()
        .zip(columns)
        .map(|((path, data_type, _), column)| ShreddedSubcolumn {
            path,
            data_type,
            column,
        })
        .collect();

    Ok(Some(ShreddedJson {
        subcolumns: subcols,
        residual: any_residual.then_some(residual_col),
    }))
}

fn scalar_to_serde_json(val: &Value) -> Result<serde_json::Value> {
    match val {
        Value::Bool(b) => Ok(serde_json::Value::Bool(*b)),
        Value::Int16(n) => Ok(serde_json::Value::Number((*n).into())),
        Value::Int32(n) => Ok(serde_json::Value::Number((*n).into())),
        Value::Int64(n) => Ok(serde_json::Value::Number((*n).into())),
        Value::Float32(f) => serde_json::Number::from_f64(f64::from(f.get()))
            .map(serde_json::Value::Number)
            .ok_or_else(|| Error::InvalidJson {
                message: format!("non-finite float in shredded JSON: {}", f.get()),
            }),
        Value::Float64(f) => serde_json::Number::from_f64(f.get())
            .map(serde_json::Value::Number)
            .ok_or_else(|| Error::InvalidJson {
                message: format!("non-finite float in shredded JSON: {}", f.get()),
            }),
        Value::Text(s) => Ok(serde_json::Value::String(s.to_string())),
        other => Err(Error::InvalidJson {
            message: format!("invalid scalar value in shredded JSON: {other:?}"),
        }),
    }
}

fn insert_shredded_path(
    root: &mut serde_json::Map<String, serde_json::Value>,
    path: &str,
    val: serde_json::Value,
) -> Result<()> {
    let mut segs = path.split('.').peekable();
    let mut cur = root;
    while let Some(seg) = segs.next() {
        if segs.peek().is_none() {
            if cur.insert(seg.to_owned(), val).is_some() {
                return Err(Error::InvalidJson {
                    message: format!("duplicate key {path:?} in shredded JSON"),
                });
            }
            return Ok(());
        }
        let entry = cur
            .entry(seg.to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        cur = entry.as_object_mut().ok_or_else(|| Error::InvalidJson {
            message: format!("non-object parent along shredded path {path:?}"),
        })?;
    }
    Err(Error::InvalidJson {
        message: "empty shredded path".to_owned(),
    })
}

/// Writes a JSON string literal matching `serde_json`'s canonical escaping into `out`.
fn write_json_str(out: &mut String, s: &str) {
    if !s.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20) {
        out.push('"');
        out.push_str(s);
        out.push('"');
    } else {
        out.push_str(&serde_json::to_string(s).expect("string serializes to JSON"));
    }
}

/// Writes one [`JsonScalarRef`] in canonical `serde_json` format into `out`.
fn write_json_scalar_ref(out: &mut String, val: JsonScalarRef<'_>) -> Result<()> {
    use std::fmt::Write as _;
    match val {
        JsonScalarRef::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        JsonScalarRef::Int64(n) => {
            let _ = write!(out, "{n}");
        }
        JsonScalarRef::Float64(f) => {
            let num = serde_json::Number::from_f64(f).ok_or_else(|| Error::InvalidJson {
                message: format!("non-finite float in JSON object: {f}"),
            })?;
            let _ = write!(out, "{num}");
        }
        JsonScalarRef::Text(s) => write_json_str(out, s),
    }
    Ok(())
}

/// Builds a canonical flat [`Json`] object directly from `(key, scalar)` pairs without
/// constructing a `serde_json::Map` or owned `String` keys/values.
///
/// Keys are emitted in canonical UTF-8 byte order (identical to `Json::from_value` over a
/// `serde_json::Map`). If duplicate keys are supplied, the last entry wins.
///
/// # Errors
///
/// Returns `Error::InvalidJson` if any `Float64` field is `NaN` or infinite.
pub fn json_from_flat_object(fields: &[(&str, JsonScalarRef<'_>)]) -> Result<Json> {
    if fields.is_empty() {
        return Ok(Json::from_canonical_string("{}".to_owned()));
    }
    let already_sorted_unique = fields.windows(2).all(|w| w[0].0 < w[1].0);
    let est_len = 2 + fields.iter().map(|(k, _)| k.len() + 14).sum::<usize>();
    let mut out = String::with_capacity(est_len);
    out.push('{');
    if already_sorted_unique {
        for (idx, &(k, v)) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            write_json_str(&mut out, k);
            out.push(':');
            write_json_scalar_ref(&mut out, v)?;
        }
    } else {
        // Sort indices by `(key, position)` so duplicate keys keep the last value (matching
        // `serde_json::Map::insert`), using a stack buffer for typical small objects.
        let mut stack_idx = [0usize; 32];
        let mut heap_idx;
        let order: &mut [usize] = if fields.len() <= stack_idx.len() {
            for (i, slot) in stack_idx[..fields.len()].iter_mut().enumerate() {
                *slot = i;
            }
            &mut stack_idx[..fields.len()]
        } else {
            heap_idx = (0..fields.len()).collect::<Vec<_>>();
            &mut heap_idx
        };
        order.sort_unstable_by(|&a, &b| fields[a].0.cmp(fields[b].0).then_with(|| a.cmp(&b)));
        let mut first = true;
        for pos in 0..order.len() {
            let idx = order[pos];
            // Skip earlier entries of a duplicate key so last-wins matches `serde_json::Map`.
            if pos + 1 < order.len() && fields[idx].0 == fields[order[pos + 1]].0 {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            let (k, v) = fields[idx];
            write_json_str(&mut out, k);
            out.push(':');
            write_json_scalar_ref(&mut out, v)?;
        }
    }
    out.push('}');
    Ok(Json::from_canonical_string(out))
}

/// Fast path for [`reconstruct_json_row`] when `residual` is `None` and every non-null subcolumn
/// path is a single flat key already in strictly ascending UTF-8 byte order (the standard layout
/// emitted by [`shred_json_batch`]). Avoids allocating a `serde_json::Map` (`BTreeMap`) and owned
/// `String` keys/values per row while emitting byte-identical canonical JSON.
///
/// Returns `Ok(None)` if any non-null path is nested (`'.'`), empty, or out of order, letting the
/// caller fall back to the general `serde_json::Map` path (which also handles error reporting for
/// duplicate/empty paths).
fn try_reconstruct_flat_json_row(subcol_vals: &[(&str, Value)]) -> Result<Option<Json>> {
    use std::fmt::Write as _;

    let mut prev: Option<&str> = None;
    let mut est_len = 2usize;
    for (path, val) in subcol_vals {
        if matches!(val, Value::Null) {
            continue;
        }
        if path.is_empty() || path.as_bytes().contains(&b'.') {
            return Ok(None);
        }
        if let Some(p) = prev
            && *path <= p
        {
            return Ok(None);
        }
        prev = Some(path);
        est_len += path.len() + 12;
    }

    let mut out = String::with_capacity(est_len);
    out.push('{');
    let mut first = true;
    for (path, val) in subcol_vals {
        if matches!(val, Value::Null) {
            continue;
        }
        if !first {
            out.push(',');
        }
        first = false;
        write_json_str(&mut out, path);
        out.push(':');
        match val {
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Int16(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Int32(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Int64(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Float32(f) => {
                let num = serde_json::Number::from_f64(f64::from(f.get())).ok_or_else(|| {
                    Error::InvalidJson {
                        message: format!("non-finite float in shredded JSON: {}", f.get()),
                    }
                })?;
                let _ = write!(out, "{num}");
            }
            Value::Float64(f) => {
                let num =
                    serde_json::Number::from_f64(f.get()).ok_or_else(|| Error::InvalidJson {
                        message: format!("non-finite float in shredded JSON: {}", f.get()),
                    })?;
                let _ = write!(out, "{num}");
            }
            Value::Text(s) => write_json_str(&mut out, s),
            other => {
                return Err(Error::InvalidJson {
                    message: format!("invalid scalar value in shredded JSON: {other:?}"),
                });
            }
        }
    }
    out.push('}');
    Ok(Some(Json::from_canonical_string(out)))
}

/// Reconstructs one canonical [`Json`] document from its shredded subcolumn values and optional
/// residual [`Json`] value (ADR-0049).
pub fn reconstruct_json_row(
    subcol_vals: &[(&str, Value)],
    residual: Option<&Json>,
) -> Result<Json> {
    if residual.is_none()
        && let Some(fast) = try_reconstruct_flat_json_row(subcol_vals)?
    {
        return Ok(fast);
    }
    let mut root = match residual {
        None => serde_json::Map::new(),
        Some(r) => match parse_doc(r)? {
            serde_json::Value::Object(map) => map,
            _ => {
                if subcol_vals.iter().any(|(_, v)| !matches!(v, Value::Null)) {
                    return Err(Error::InvalidJson {
                        message: "non-object residual cannot coexist with shredded subcolumns"
                            .to_owned(),
                    });
                }
                return Ok(r.clone());
            }
        },
    };
    for (path, val) in subcol_vals {
        if matches!(val, Value::Null) {
            continue;
        }
        insert_shredded_path(&mut root, path, scalar_to_serde_json(val)?)?;
    }
    Ok(Json::from_value(&serde_json::Value::Object(root)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn extract_flat_and_nested_paths() {
        let j = Json::parse(
            r#"{"processor":"M4 Pro","screen_size":16,"weight":1.55,"touchscreen":true,"empty":null,"gpu":{"vram":32,"vendor":"Apple"},"tags":["pro","oled"]}"#,
        )
        .unwrap();

        assert_eq!(
            json_extract_text(&j, "processor").unwrap(),
            Value::text("M4 Pro")
        );
        assert_eq!(
            json_extract_text(&j, "$.processor").unwrap(),
            Value::text("M4 Pro")
        );
        assert_eq!(
            json_extract_text(&j, "screen_size").unwrap(),
            Value::text("16")
        );
        assert_eq!(
            json_extract_text(&j, "touchscreen").unwrap(),
            Value::text("true")
        );
        assert_eq!(json_extract_text(&j, "empty").unwrap(), Value::Null);
        assert_eq!(json_extract_text(&j, "missing").unwrap(), Value::Null);
        assert_eq!(json_extract_text(&j, "").unwrap(), Value::Null);

        assert_eq!(
            json_extract_raw(&j, "empty").unwrap(),
            Value::Json(Json::parse("null").unwrap())
        );
        assert_eq!(json_extract_raw(&j, "missing").unwrap(), Value::Null);
        assert_eq!(
            json_extract_raw(&j, "gpu").unwrap(),
            Value::Json(Json::parse(r#"{"vendor":"Apple","vram":32}"#).unwrap())
        );

        assert_eq!(
            json_extract_i64(&j, "screen_size").unwrap(),
            Value::Int64(16)
        );
        assert_eq!(json_extract_i64(&j, "gpu.vram").unwrap(), Value::Int64(32));
        assert_eq!(json_extract_i64(&j, "weight").unwrap(), Value::Null);
        assert_eq!(json_extract_i64(&j, "processor").unwrap(), Value::Null);
        assert_eq!(json_extract_i64(&j, "empty").unwrap(), Value::Null);

        assert_eq!(json_extract_f64(&j, "weight").unwrap(), Value::float(1.55));
        assert_eq!(
            json_extract_f64(&j, "screen_size").unwrap(),
            Value::float(16.0)
        );
        assert_eq!(json_extract_f64(&j, "processor").unwrap(), Value::Null);

        assert_eq!(
            json_extract_bool(&j, "touchscreen").unwrap(),
            Value::Bool(true)
        );
        assert_eq!(json_extract_bool(&j, "screen_size").unwrap(), Value::Null);
        assert_eq!(json_extract_bool(&j, "missing").unwrap(), Value::Null);
    }

    #[test]
    fn flatten_scalars_skips_arrays_nulls_and_dotted_keys() {
        let j = Json::parse(
            r#"{"a":1,"b":"hi","c":true,"d":2.5,"e":null,"f":[1,2],"g.h":9,"nested":{"x":"ok"}}"#,
        )
        .unwrap();
        let flat = json_flatten_scalars(&j, MAX_JSON_FLATTEN_DEPTH).unwrap();
        assert_eq!(
            flat,
            vec![
                ("a".to_owned(), Value::Int64(1)),
                ("b".to_owned(), Value::text("hi")),
                ("c".to_owned(), Value::Bool(true)),
                ("d".to_owned(), Value::float(2.5)),
                ("nested.x".to_owned(), Value::text("ok")),
            ]
        );
    }

    #[test]
    fn shred_and_reconstruct_edge_cases_are_lossless() {
        let raw_docs = [
            r#"{"cpu":"M3","ram":16,"wt":1.24,"touch":false,"gpu":{"name":"M3","vram":16}}"#,
            r#"{"cpu":"M4","ram":32,"wt":1.55,"touch":true,"gpu":{"name":"M4","vram":24},"note":null}"#,
            r#"{"cpu":"i7","mixed":1,"empty_obj":{},"tags":["a","b"],"a.b":7,"negz":-0.0,"big":18446744073709551615}"#,
            r#"{"cpu":"Ryzen","mixed":"str","nested_empty":{"inner":{}}}"#,
            r#"{}"#,
            r#"[1,2,3]"#,
            r#"null"#,
            r#"42"#,
            r#""scalar-string""#,
        ];
        let docs: Vec<Json> = raw_docs.iter().map(|s| Json::parse(s).unwrap()).collect();
        let refs: Vec<&Json> = docs.iter().collect();
        let shredded = shred_json_batch(&refs, MAX_SHREDDED_PATHS)
            .unwrap()
            .expect("should shred uniform paths");

        // Uniform paths: cpu, gpu.name, gpu.vram, ram, touch, wt.
        let paths: Vec<&str> = shredded
            .subcolumns
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec!["cpu", "gpu.name", "gpu.vram", "ram", "touch", "wt"]
        );
        assert!(shredded.residual.is_some());

        for (j, orig) in docs.iter().enumerate() {
            let sub_vals: Vec<(&str, Value)> = shredded
                .subcolumns
                .iter()
                .map(|s| (s.path.as_str(), s.column.get(j)))
                .collect();
            let res_val = shredded.residual.as_ref().map(|r| r.get(j));
            let res_ref = match &res_val {
                Some(Value::Json(rj)) => Some(rj),
                _ => None,
            };
            let rebuilt = reconstruct_json_row(&sub_vals, res_ref).unwrap();
            assert_eq!(&rebuilt, orig, "row {j}");
        }

        // Pure uniform objects produce residual == None (zero residual overhead).
        let clean = [
            Json::parse(r#"{"cpu":"M3","ram":16,"touch":false}"#).unwrap(),
            Json::parse(r#"{"cpu":"M4","ram":32,"touch":true}"#).unwrap(),
            Json::parse(r#"{}"#).unwrap(),
        ];
        let clean_refs: Vec<&Json> = clean.iter().collect();
        let clean_shred = shred_json_batch(&clean_refs, MAX_SHREDDED_PATHS)
            .unwrap()
            .unwrap();
        assert!(clean_shred.residual.is_none());
        for (j, orig) in clean.iter().enumerate() {
            let sub_vals: Vec<(&str, Value)> = clean_shred
                .subcolumns
                .iter()
                .map(|s| (s.path.as_str(), s.column.get(j)))
                .collect();
            assert_eq!(&reconstruct_json_row(&sub_vals, None).unwrap(), orig);
        }
    }

    #[test]
    fn shred_respects_max_paths_cap() {
        let mut obj = serde_json::Map::new();
        for i in 0..150 {
            obj.insert(format!("k{i:03}"), serde_json::Value::Number(i.into()));
        }
        let doc = Json::from_value(&serde_json::Value::Object(obj));
        let shredded = shred_json_batch(&[&doc], MAX_SHREDDED_PATHS)
            .unwrap()
            .unwrap();
        assert_eq!(shredded.subcolumns.len(), MAX_SHREDDED_PATHS);
        assert!(shredded.residual.is_some());
        let sub_vals: Vec<(&str, Value)> = shredded
            .subcolumns
            .iter()
            .map(|s| (s.path.as_str(), s.column.get(0)))
            .collect();
        let res_val = shredded.residual.as_ref().unwrap().get(0);
        let Value::Json(rj) = res_val else {
            panic!("expected residual json");
        };
        assert_eq!(reconstruct_json_row(&sub_vals, Some(&rj)).unwrap(), doc);
    }

    fn arb_json_val() -> BoxedStrategy<serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            (-1000i64..=1000i64).prop_map(|n| serde_json::Value::Number(n.into())),
            prop_oneof![Just(0.0f64), Just(-0.0f64), Just(1.5f64), Just(-2.25f64)]
                .prop_map(|f| serde_json::Value::Number(serde_json::Number::from_f64(f).unwrap())),
            "[a-z0-9._]{0,8}".prop_map(serde_json::Value::String),
        ];
        leaf.prop_recursive(3, 16, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..3).prop_map(serde_json::Value::Array),
                prop::collection::btree_map(
                    prop_oneof!["a", "b", "c", "d", "a.b", "nested"],
                    inner,
                    0..4
                )
                .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
            ]
        })
        .boxed()
    }

    proptest! {
        #[test]
        fn proptest_shred_reconstruct_is_byte_exact(
            vals in prop::collection::vec(arb_json_val(), 1..12)
        ) {
            let docs: Vec<Json> = vals.iter().map(Json::from_value).collect();
            let refs: Vec<&Json> = docs.iter().collect();
            if let Some(shredded) = shred_json_batch(&refs, 4).unwrap() {
                for (j, orig) in docs.iter().enumerate() {
                    let sub_vals: Vec<(&str, Value)> = shredded
                        .subcolumns
                        .iter()
                        .map(|s| (s.path.as_str(), s.column.get(j)))
                        .collect();
                    let res_val = shredded.residual.as_ref().map(|r| r.get(j));
                    let res_ref = match &res_val {
                        Some(Value::Json(rj)) => Some(rj),
                        _ => None,
                    };
                    let rebuilt = reconstruct_json_row(&sub_vals, res_ref).unwrap();
                    prop_assert_eq!(rebuilt.as_str(), orig.as_str());
                }
            }
        }
    }

    #[test]
    fn reconstruct_json_row_flat_fast_path_matches_serde_json() {
        let cases: &[(&[(&str, Value)], &str)] = &[
            (&[], "{}"),
            (&[("a", Value::Null), ("b", Value::Null)], "{}"),
            (
                &[
                    ("a_bool", Value::Bool(true)),
                    ("b_esc", Value::text("quote\"slash\\nl\nctrl\x07utf8-čř")),
                    ("c_float", Value::float(1.0)),
                    ("d_int", Value::Int64(-42)),
                    ("e_null", Value::Null),
                    ("f_plain", Value::text("M4 Pro")),
                    ("g_zero", Value::float(0.0)),
                ],
                r#"{"a_bool":true,"b_esc":"quote\"slash\\nl\nctrl\u0007utf8-čř","c_float":1.0,"d_int":-42,"f_plain":"M4 Pro","g_zero":0.0}"#,
            ),
        ];
        for &(pairs, expected) in cases {
            let fast = try_reconstruct_flat_json_row(pairs)
                .unwrap()
                .expect("should hit flat fast path");
            assert_eq!(fast.as_str(), expected);
            assert_eq!(
                reconstruct_json_row(pairs, None).unwrap().as_str(),
                Json::parse(expected).unwrap().as_str()
            );
        }
        // Fallback cases: nested path, unsorted keys, duplicate keys (error), empty key (error).
        assert!(
            try_reconstruct_flat_json_row(&[("a.b", Value::Int64(1))])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reconstruct_json_row(&[("b", Value::Int64(2)), ("a", Value::Int64(1))], None)
                .unwrap()
                .as_str(),
            r#"{"a":1,"b":2}"#
        );
        assert!(
            reconstruct_json_row(&[("a", Value::Int64(1)), ("a", Value::Int64(2))], None).is_err()
        );
        assert_eq!(
            reconstruct_json_row(&[("", Value::Int64(1))], None)
                .unwrap()
                .as_str(),
            r#"{"":1}"#
        );
    }

    #[test]
    fn json_for_each_scalar_matches_serde_json_across_edge_cases() {
        let docs = [
            r#"{}"#,
            r#"{"a":1,"b":-42,"c":1.5,"d":true,"e":false,"f":"M4 Pro","g":null,"h":-0.0,"i":"2.5-inch, v2:ok","big":10000000000000000001}"#,
            r#"{"a.b":1,"":2,"ok":"yes","nested":{"x":3},"arr":[1,2],"esc":"quote\"here"}"#,
            r#"[1,2,3]"#,
            r#"42"#,
        ];
        for raw in docs {
            let j = Json::parse(raw).unwrap();
            let got = json_flatten_scalars(&j, MAX_JSON_FLATTEN_DEPTH).unwrap();
            let parsed = parse_doc(&j).unwrap();
            let mut want = Vec::new();
            let mut prefix = String::new();
            for_each_indexable_rec(&parsed, MAX_JSON_FLATTEN_DEPTH, 0, &mut prefix, &mut |ev| {
                if let JsonIndexEvent::Scalar(p, sv) = ev {
                    want.push((p.to_owned(), sv.to_value()));
                }
            });
            assert_eq!(got, want, "mismatch on {raw}");
        }
        // Flat shredder fast path must accept escaped string values (e.g. `2.5" SATA`).
        let d1 =
            Json::parse(r#"{"form_factor":"2.5\" SATA","capacity_tb":2,"dram":true}"#).unwrap();
        let d2 = Json::parse(r#"{"form_factor":"M.2 2280","capacity_tb":4,"dram":false}"#).unwrap();
        let shredded = try_shred_flat_json_batch(&[&d1, &d2], 8)
            .expect("flat shredder should handle escaped string values");
        assert!(shredded.residual.is_none());
        assert_eq!(shredded.subcolumns.len(), 3);
        for (j, orig) in [&d1, &d2].iter().enumerate() {
            let sub_vals: Vec<(&str, Value)> = shredded
                .subcolumns
                .iter()
                .map(|s| (s.path.as_str(), s.column.get(j)))
                .collect();
            assert_eq!(reconstruct_json_row(&sub_vals, None).unwrap(), **orig);
        }
    }

    #[test]
    fn json_from_flat_object_matches_serde_json() {
        assert_eq!(Json::from_flat_object(&[]).unwrap().as_str(), "{}");
        // Unsorted keys with escapes, numbers, bools, and duplicate key (last wins).
        let fields = [
            ("form_factor", JsonScalarRef::Text("2.5\" SATA")),
            ("capacity_tb", JsonScalarRef::Int64(4)),
            ("dram", JsonScalarRef::Bool(true)),
            ("ratio", JsonScalarRef::Float64(1.5)),
            ("note", JsonScalarRef::Text("a\\b\nc")),
            ("dram", JsonScalarRef::Bool(false)),
        ];
        let mut map = serde_json::Map::new();
        for &(k, v) in &fields {
            let sv = match v {
                JsonScalarRef::Bool(b) => serde_json::Value::Bool(b),
                JsonScalarRef::Int64(n) => serde_json::Value::from(n),
                JsonScalarRef::Float64(f) => serde_json::Value::from(f),
                JsonScalarRef::Text(s) => serde_json::Value::String(s.to_owned()),
            };
            map.insert(k.to_owned(), sv);
        }
        let expected = Json::from_value(&serde_json::Value::Object(map));
        let got = Json::from_flat_object(&fields).unwrap();
        assert_eq!(got, expected);

        // Already-sorted keys fast path.
        let sorted = [
            ("a", JsonScalarRef::Int64(-7)),
            ("b", JsonScalarRef::Bool(true)),
            ("c", JsonScalarRef::Text("hello")),
        ];
        let got_sorted = Json::from_flat_object(&sorted).unwrap();
        assert_eq!(got_sorted.as_str(), r#"{"a":-7,"b":true,"c":"hello"}"#);

        // Non-finite floats are rejected.
        assert!(Json::from_flat_object(&[("x", JsonScalarRef::Float64(f64::NAN))]).is_err());
        assert!(Json::from_flat_object(&[("x", JsonScalarRef::Float64(f64::INFINITY))]).is_err());
    }

    #[test]
    fn json_extract_index_semantics() {
        let arr = Json::parse(r#"[10, "hi", true, null, {"k": 7}]"#).unwrap();
        assert_eq!(
            json_extract_index_raw(&arr, 0).unwrap(),
            Value::Json(Json::parse("10").unwrap())
        );
        assert_eq!(json_extract_index_text(&arr, 0).unwrap(), Value::text("10"));
        assert_eq!(json_extract_index_i64(&arr, 0).unwrap(), Value::Int64(10));
        assert_eq!(json_extract_index_text(&arr, 1).unwrap(), Value::text("hi"));
        assert_eq!(json_extract_index_bool(&arr, 2).unwrap(), Value::Bool(true));
        // JSON `null` element: raw preserves Json("null"), text yields SQL NULL.
        assert_eq!(
            json_extract_index_raw(&arr, 3).unwrap(),
            Value::Json(Json::parse("null").unwrap())
        );
        assert_eq!(json_extract_index_text(&arr, 3).unwrap(), Value::Null);
        // Negative indexing from end.
        assert_eq!(
            json_extract_index_raw(&arr, -1).unwrap(),
            Value::Json(Json::parse(r#"{"k":7}"#).unwrap())
        );
        assert_eq!(
            json_extract_index_text(&arr, -5).unwrap(),
            Value::text("10")
        );
        // Out of bounds and non-arrays yield SQL NULL.
        assert_eq!(json_extract_index_raw(&arr, 5).unwrap(), Value::Null);
        assert_eq!(json_extract_index_raw(&arr, -6).unwrap(), Value::Null);
        assert_eq!(json_extract_index_raw(&arr, i64::MIN).unwrap(), Value::Null);
        let obj = Json::parse(r#"{"0": "not-an-array"}"#).unwrap();
        assert_eq!(json_extract_index_text(&obj, 0).unwrap(), Value::Null);
    }
}
