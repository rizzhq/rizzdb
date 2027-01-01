//! Pure-Rust zero-DOM streaming JSON extractors, `TrackedVec`-backed flat token tape, and
//! subcolumn shredding/reconstruction (`docs/internals/indexes-and-segments.md`, `ADR-0113`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

mod ops;
mod parser;
pub mod stats;
mod tape;

use alloc::collections::BTreeMap;

use crate::hash::FxMap;
use core::fmt::Write as _;

use crate::error::{Error, Result};
use crate::value::{Json, Value};

pub use ops::*;
pub use parser::{MAX_JSON_NESTING_DEPTH, RawJsonStr, validate_json};
pub(crate) use parser::{check_json_depth, is_already_canonical_json};
pub use stats::{
    JsonbMcv, JsonbPathRecord, JsonbPathStats, JsonbPathStatsBuilder,
    MAX_SELECTIVITY_LITERAL_BYTES, MAX_STATS_HIST_BOUNDS, MAX_STATS_KEY_BYTES, MAX_STATS_MCVS,
    MAX_STATS_PATH_DEPTH, MAX_STATS_SAMPLE_ROWS, MAX_STATS_SAMPLES_PER_PATH,
    MAX_STATS_TRACKED_PATHS, MAX_STATS_VAL_BYTES, looks_like_index,
};
pub use tape::{
    JsonTape, TapeArrayIter, TapeNode, TapeObjectIter, TapeValue, normalize_json,
    normalize_json_tracked,
};

use parser::{
    JsonSlice, Scanner, format_json_f64, format_json_f64_string, invalid_json, number_as_f64,
    number_as_i64, number_as_lossless_f64, number_as_lossless_i64, number_to_lossless_scalar,
    stream_array_elem, stream_extract_normalized_path, stream_for_each_indexable,
    stream_object_field, write_json_str,
};

/// Maximum object nesting depth flattened by [`json_flatten_scalars`].
pub const MAX_JSON_FLATTEN_DEPTH: usize = 8;

/// Strips an optional leading `"$."` JSONPath root prefix and returns the dot-separated segments.
#[inline]
fn normalize_path(path: &str) -> Option<&str> {
    let p = path.strip_prefix("$.").unwrap_or(path);
    if p.is_empty() { None } else { Some(p) }
}

fn slice_to_raw_json(slice: JsonSlice<'_>) -> Json {
    match slice {
        JsonSlice::Null => Json::from_canonical_string("null".to_owned()),
        JsonSlice::Bool(true) => Json::from_canonical_string("true".to_owned()),
        JsonSlice::Bool(false) => Json::from_canonical_string("false".to_owned()),
        JsonSlice::Number(n) => Json::from_canonical_string(n.to_owned()),
        JsonSlice::Str(s) => {
            let mut out = String::with_capacity(s.raw.len() + 2);
            out.push('"');
            out.push_str(s.raw);
            out.push('"');
            Json::from_canonical_string(out)
        }
        JsonSlice::Array(raw) | JsonSlice::Object(raw) => {
            Json::from_canonical_string(raw.to_owned())
        }
    }
}

fn slice_to_text_value(slice: Option<JsonSlice<'_>>) -> Result<Value> {
    Ok(match slice {
        None | Some(JsonSlice::Null) => Value::Null,
        Some(JsonSlice::Str(s)) => Value::text(s.unescape()?.as_ref()),
        Some(JsonSlice::Bool(b)) => Value::text(if b { "true" } else { "false" }),
        Some(JsonSlice::Number(n)) => Value::text(n),
        Some(JsonSlice::Array(raw) | JsonSlice::Object(raw)) => Value::text(raw),
    })
}

fn slice_to_i64_value(slice: Option<JsonSlice<'_>>) -> Value {
    match slice {
        Some(JsonSlice::Number(n)) => number_as_i64(n).map_or(Value::Null, Value::Int64),
        _ => Value::Null,
    }
}

fn slice_to_f64_value(slice: Option<JsonSlice<'_>>) -> Value {
    match slice {
        Some(JsonSlice::Number(n)) => number_as_f64(n).map_or(Value::Null, Value::float),
        _ => Value::Null,
    }
}

fn slice_to_bool_value(slice: Option<JsonSlice<'_>>) -> Value {
    match slice {
        Some(JsonSlice::Bool(b)) => Value::Bool(b),
        _ => Value::Null,
    }
}

fn slice_to_scalar(slice: JsonSlice<'_>) -> Result<Option<Value>> {
    Ok(match slice {
        JsonSlice::Bool(b) => Some(Value::Bool(b)),
        JsonSlice::Str(s) => Some(Value::text(s.unescape()?.as_ref())),
        JsonSlice::Number(n) => {
            if let Some(i) = number_as_i64(n) {
                Some(Value::Int64(i))
            } else if let Some(f) = number_as_f64(n)
                && f.to_bits() != (-0.0_f64).to_bits()
            {
                Some(Value::float(f))
            } else {
                None
            }
        }
        JsonSlice::Null | JsonSlice::Array(_) | JsonSlice::Object(_) => None,
    })
}

/// Extracts `path` from `json` as a raw `Value::Json` (including `Json("null")` for explicit JSON
/// `null`), or `Value::Null` if the path does not exist.
pub fn json_extract_raw(json: &Json, path: &str) -> Result<Value> {
    let Some(norm) = normalize_path(path) else {
        return Ok(Value::Null);
    };
    Ok(match stream_extract_normalized_path(json.as_str(), norm)? {
        Some(v) => Value::Json(slice_to_raw_json(v)),
        None => Value::Null,
    })
}

/// Extracts exact single object key `key` from `json` as a raw `Value::Json` without splitting on
/// `.` or stripping a `"$."` prefix (docs/internals/indexes-and-segments.md `->` operator semantics).
pub fn json_field_raw(json: &Json, key: &str) -> Result<Value> {
    Ok(match stream_object_field(json.as_str(), key, 0)? {
        Some(v) => Value::Json(slice_to_raw_json(v)),
        None => Value::Null,
    })
}

/// Extracts `path` from `json` as `Value::Text`, or `Value::Null` if missing or JSON `null`.
///
/// JSON strings are unquoted; numbers, booleans, arrays, and objects are formatted as compact text.
pub fn json_extract_text(json: &Json, path: &str) -> Result<Value> {
    let Some(norm) = normalize_path(path) else {
        return Ok(Value::Null);
    };
    slice_to_text_value(stream_extract_normalized_path(json.as_str(), norm)?)
}

/// Extracts exact single object key `key` from `json` as `Value::Text` without splitting on `.`
/// or stripping a `"$."` prefix (docs/internals/indexes-and-segments.md `->>` operator semantics).
pub fn json_field_text(json: &Json, key: &str) -> Result<Value> {
    slice_to_text_value(stream_object_field(json.as_str(), key, 0)?)
}

/// Extracts `path` from `json` as `Value::Int64`, or `Value::Null` if missing, JSON `null`, or not
/// an exact 64-bit signed integer.
pub fn json_extract_i64(json: &Json, path: &str) -> Result<Value> {
    let Some(norm) = normalize_path(path) else {
        return Ok(Value::Null);
    };
    Ok(slice_to_i64_value(stream_extract_normalized_path(
        json.as_str(),
        norm,
    )?))
}

/// Extracts `path` from `json` as `Value::Float64`, or `Value::Null` if missing, JSON `null`, or
/// not a finite JSON number.
pub fn json_extract_f64(json: &Json, path: &str) -> Result<Value> {
    let Some(norm) = normalize_path(path) else {
        return Ok(Value::Null);
    };
    Ok(slice_to_f64_value(stream_extract_normalized_path(
        json.as_str(),
        norm,
    )?))
}

/// Extracts `path` from `json` as `Value::Bool`, or `Value::Null` if missing, JSON `null`, or not a
/// JSON boolean.
pub fn json_extract_bool(json: &Json, path: &str) -> Result<Value> {
    let Some(norm) = normalize_path(path) else {
        return Ok(Value::Null);
    };
    Ok(slice_to_bool_value(stream_extract_normalized_path(
        json.as_str(),
        norm,
    )?))
}

/// Extracts array element `idx` (0-based; negative counts from the end, matching PostgreSQL) as
/// raw `Value::Json` (preserving JSON `null` as `Json("null")`), or SQL `Value::Null` when
/// out-of-bounds or when `json` is not a JSON array.
pub fn json_extract_index_raw(json: &Json, idx: i64) -> Result<Value> {
    Ok(match stream_array_elem(json.as_str(), idx)? {
        Some(v) => Value::Json(slice_to_raw_json(v)),
        None => Value::Null,
    })
}

/// Extracts array element `idx` as `Value::Text`, or SQL `Value::Null` when out-of-bounds,
/// non-array, or JSON `null`.
pub fn json_extract_index_text(json: &Json, idx: i64) -> Result<Value> {
    slice_to_text_value(stream_array_elem(json.as_str(), idx)?)
}

/// Extracts array element `idx` as `Value::Int64`, or SQL `Value::Null` when out-of-bounds,
/// non-array, JSON `null`, or not an exact 64-bit integer.
pub fn json_extract_index_i64(json: &Json, idx: i64) -> Result<Value> {
    Ok(slice_to_i64_value(stream_array_elem(json.as_str(), idx)?))
}

/// Extracts array element `idx` as `Value::Float64`, or SQL `Value::Null` when out-of-bounds,
/// non-array, JSON `null`, or not a finite JSON number.
pub fn json_extract_index_f64(json: &Json, idx: i64) -> Result<Value> {
    Ok(slice_to_f64_value(stream_array_elem(json.as_str(), idx)?))
}

/// Extracts array element `idx` as `Value::Bool`, or SQL `Value::Null` when out-of-bounds,
/// non-array, JSON `null`, or not a JSON boolean.
pub fn json_extract_index_bool(json: &Json, idx: i64) -> Result<Value> {
    Ok(slice_to_bool_value(stream_array_elem(json.as_str(), idx)?))
}

/// Converts a canonical [`Json`] root value into a scalar [`Value`] (`Null`, `Bool`, `Int64`,
/// `Float64`, or `Text`). Returns `None` for JSON arrays, objects, or non-finite/out-of-range
/// numbers.
pub fn json_to_scalar(json: &Json) -> Result<Option<Value>> {
    let mut sc = Scanner::new(json.as_str());
    let val = sc.scan_value(0)?;
    Ok(match val {
        JsonSlice::Null => Some(Value::Null),
        JsonSlice::Bool(b) => Some(Value::Bool(b)),
        JsonSlice::Str(s) => Some(Value::text(s.unescape()?.as_ref())),
        JsonSlice::Number(n) => {
            if let Some(i) = number_as_i64(n) {
                Some(Value::Int64(i))
            } else {
                number_as_f64(n).map(Value::float)
            }
        }
        JsonSlice::Array(_) | JsonSlice::Object(_) => None,
    })
}

/// Extracts `path` from `json` directly into a typed scalar [`Value`] (`Bool`, `Int64`, `Float64`,
/// or `Text`), returning `Ok(None)` if missing, JSON `null`, array, object, or non-canonical `-0.0`.
pub fn json_extract_scalar(json: &Json, path: &str) -> Result<Option<Value>> {
    let Some(norm) = normalize_path(path) else {
        return Ok(None);
    };
    match stream_extract_normalized_path(json.as_str(), norm)? {
        Some(v) => slice_to_scalar(v),
        None => Ok(None),
    }
}

/// Borrowed typed JSON leaf scalar emitted by [`json_for_each_scalar`] without allocating owned
/// `String` or `Arc<str>` values per field (`docs/internals/indexes-and-segments.md`).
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

/// One indexing event emitted by [`json_for_each_indexable`] (`docs/internals/indexes-and-segments.md`).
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
/// to `max_depth` nesting levels in `O(depth)` scratch memory without allocating a DOM tree
/// (`docs/internals/indexes-and-segments.md`, `ADR-0113`).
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
/// [`JsonIndexEvent`] in `O(depth)` streaming scratch memory so bitmap indexes uphold the
/// candidate-superset invariant (`docs/internals/indexes-and-segments.md`, `ADR-0113`).
pub fn json_for_each_indexable<F>(json: &Json, max_depth: usize, mut f: F) -> Result<()>
where
    F: FnMut(JsonIndexEvent<'_>),
{
    stream_for_each_indexable(json.as_str(), max_depth, &mut f)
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

/// Maximum number of shredded typed subcolumns stored in a single `JsonShredded` chunk (docs/internals/indexes-and-segments.md).
pub const MAX_SHREDDED_PATHS: usize = 128;

/// Maximum UTF-8 byte length of a single shredded JSON dot-path (docs/internals/indexes-and-segments.md).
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
    match stream_extract_normalized_path(json.as_str(), path)? {
        Some(v) => slice_to_scalar(v),
        None => Ok(None),
    }
}

/// Extracts an already-normalized dot-separated `path` (without stripping any `"$."` prefix) from
/// `json` typed as `target` (`Text`, `Int64`, `Float64`, `Bool`, or `Json`).
pub fn json_extract_normalized_typed(
    json: &Json,
    path: &str,
    target: crate::DataType,
) -> Result<Value> {
    let val = stream_extract_normalized_path(json.as_str(), path)?;
    match target {
        crate::DataType::Text => slice_to_text_value(val),
        crate::DataType::Int64 => Ok(slice_to_i64_value(val)),
        crate::DataType::Float64 => Ok(slice_to_f64_value(val)),
        crate::DataType::Bool => Ok(slice_to_bool_value(val)),
        crate::DataType::Json => Ok(match val {
            Some(v) => Value::Json(slice_to_raw_json(v)),
            None => Value::Null,
        }),
        _ => Ok(Value::Null),
    }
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
        (Value::Float64(f), crate::DataType::Text) => format_json_f64_string(f.get())
            .map_or_else(|| Value::text(&f.get().to_string()), |s| Value::text(&s)),
        (Value::Bool(b), crate::DataType::Text) => Value::text(if *b { "true" } else { "false" }),
        (Value::Text(s), crate::DataType::Json) => {
            let mut out = String::with_capacity(s.len() + 2);
            write_json_str(&mut out, s);
            Value::Json(Json::from_canonical_string(out))
        }
        (Value::Int64(n), crate::DataType::Json) => {
            Value::Json(Json::from_canonical_string(n.to_string()))
        }
        (Value::Float64(f), crate::DataType::Json) => format_json_f64_string(f.get())
            .map_or(Value::Null, |s| Value::Json(Json::from_canonical_string(s))),
        (Value::Bool(b), crate::DataType::Json) => Value::Json(Json::from_canonical_string(
            if *b { "true" } else { "false" }.to_owned(),
        )),
        _ => Value::Null,
    }
}

/// A typed JSON path predicate pushed down into column-primary storage scans (docs/internals/indexes-and-segments.md).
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

/// A typed JSON subcolumn projection pushed down into column-primary storage scans (docs/internals/indexes-and-segments.md).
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
/// optional minimal lossless residual `DataType::Json` column (docs/internals/indexes-and-segments.md).
#[derive(Clone, Debug)]
pub struct ShreddedJson {
    /// Typed subcolumns sorted strictly ascending by `path` bytes.
    pub subcolumns: Vec<ShreddedSubcolumn>,
    /// Residual `DataType::Json` column of length `q`, or `None` if every row was 100% shredded.
    pub residual: Option<crate::Column>,
}

#[derive(Clone, Copy)]
enum PathState {
    Uniform(crate::DataType, usize),
    Conflict,
}

fn tape_shreddable_scalar(val: TapeValue<'_, '_>) -> Option<(crate::DataType, Value)> {
    match val.node() {
        TapeNode::Bool(b) => Some((crate::DataType::Bool, Value::Bool(b))),
        TapeNode::Str { .. } => val
            .as_str()
            .map(|s| (crate::DataType::Text, Value::text(s.as_ref()))),
        TapeNode::Number { .. } => {
            let raw = val.as_number_str()?;
            if let Some(i) = number_as_lossless_i64(raw) {
                Some((crate::DataType::Int64, Value::Int64(i)))
            } else {
                number_as_lossless_f64(raw).map(|f| (crate::DataType::Float64, Value::float(f)))
            }
        }
        TapeNode::Null | TapeNode::Array { .. } | TapeNode::Object { .. } => None,
    }
}

fn discover_paths_tape(
    obj: TapeValue<'_, '_>,
    budget: crate::DepthBudget,
    prefix: &mut String,
    stats: &mut BTreeMap<String, PathState>,
) {
    let Some(next_budget) = budget.try_enter() else {
        return;
    };
    let saved = prefix.len();
    for (raw_k, v) in obj.object_iter() {
        let Ok(k) = raw_k.unescape() else {
            continue;
        };
        if k.is_empty() || k.contains('.') || k.contains('\0') {
            continue;
        }
        if saved > 0 {
            prefix.push('.');
        }
        prefix.push_str(k.as_ref());
        if prefix.len() <= MAX_SHREDDED_PATH_LEN {
            match v.node() {
                TapeNode::Object { count, .. } => {
                    stats.insert(prefix.clone(), PathState::Conflict);
                    if count > 0 {
                        discover_paths_tape(v, next_budget, prefix, stats);
                    }
                }
                _ => match tape_shreddable_scalar(v) {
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

/// Splits one canonical JSON object tape node into shredded column values (`row_vals`) and an
/// optional compact canonical residual JSON object appended directly into `out`.
///
/// Returns `true` if any residual key was written to `out` (wrapping `{...}`), `false` if the
/// entire object was shredded into `row_vals` (leaving `out` unchanged).
fn split_object_tape(
    obj: TapeValue<'_, '_>,
    budget: crate::DepthBudget,
    prefix: &mut String,
    path_index: &FxMap<&str, usize>,
    row_vals: &mut [Option<Value>],
    out: &mut String,
) -> bool {
    let Some(next_budget) = budget.try_enter() else {
        obj.write_canonical(out);
        return true;
    };
    let start_len = out.len();
    out.push('{');
    let mut any_residual = false;
    let saved = prefix.len();

    for (raw_k, v) in obj.object_iter() {
        let Ok(k) = raw_k.unescape() else {
            continue;
        };
        if k.is_empty() || k.contains('.') || k.contains('\0') {
            if any_residual {
                out.push(',');
            }
            any_residual = true;
            write_json_str(out, k.as_ref());
            out.push(':');
            v.write_canonical(out);
            continue;
        }
        if saved > 0 {
            prefix.push('.');
        }
        prefix.push_str(k.as_ref());

        match v.node() {
            TapeNode::Object { count, .. } => {
                if count == 0 {
                    if any_residual {
                        out.push(',');
                    }
                    any_residual = true;
                    write_json_str(out, k.as_ref());
                    out.push_str(":{}");
                } else {
                    let before_entry = out.len();
                    if any_residual {
                        out.push(',');
                    }
                    write_json_str(out, k.as_ref());
                    out.push(':');
                    if split_object_tape(v, next_budget, prefix, path_index, row_vals, out) {
                        any_residual = true;
                    } else {
                        out.truncate(before_entry);
                    }
                }
            }
            _ => {
                if let Some(&idx) = path_index.get(prefix.as_str())
                    && let Some((_, val)) = tape_shreddable_scalar(v)
                {
                    row_vals[idx] = Some(val);
                } else {
                    if any_residual {
                        out.push(',');
                    }
                    any_residual = true;
                    write_json_str(out, k.as_ref());
                    out.push(':');
                    v.write_canonical(out);
                }
            }
        }
        prefix.truncate(saved);
    }

    if any_residual {
        out.push('}');
        true
    } else {
        out.truncate(start_len);
        false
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

#[derive(Clone, Copy, Debug)]
enum FlatVal<'a> {
    Scalar(JsonScalarRef<'a>),
    Null,
    Unshreddable,
}

fn scan_flat_canonical_object<'a, F>(s: &'a str, mut f: F) -> bool
where
    F: FnMut(&'a str, FlatVal<'_>),
{
    let mut sc = Scanner::new(s);
    if sc.peek() != Some(b'{') {
        return false;
    }
    sc.pos += 1;
    if sc.peek() == Some(b'}') {
        return sc.pos + 1 == sc.bytes.len();
    }
    let mut val_buf = String::new();
    loop {
        let Ok(raw_k) = sc.scan_string() else {
            return false;
        };
        if raw_k.escaped || sc.peek() != Some(b':') {
            return false;
        }
        sc.pos += 1;
        match sc.peek() {
            Some(b'"') => {
                let Ok(raw_v) = sc.scan_string() else {
                    return false;
                };
                if !raw_v.escaped {
                    f(raw_k.raw, FlatVal::Scalar(JsonScalarRef::Text(raw_v.raw)));
                } else {
                    val_buf.clear();
                    if raw_v.unescape_into(&mut val_buf).is_err() {
                        return false;
                    }
                    f(
                        raw_k.raw,
                        FlatVal::Scalar(JsonScalarRef::Text(val_buf.as_str())),
                    );
                }
            }
            Some(b't') => {
                if sc.bytes.get(sc.pos..sc.pos + 4) != Some(b"true") {
                    return false;
                }
                sc.pos += 4;
                f(raw_k.raw, FlatVal::Scalar(JsonScalarRef::Bool(true)));
            }
            Some(b'f') => {
                if sc.bytes.get(sc.pos..sc.pos + 5) != Some(b"false") {
                    return false;
                }
                sc.pos += 5;
                f(raw_k.raw, FlatVal::Scalar(JsonScalarRef::Bool(false)));
            }
            Some(b'n') => {
                if sc.bytes.get(sc.pos..sc.pos + 4) != Some(b"null") {
                    return false;
                }
                sc.pos += 4;
                f(raw_k.raw, FlatVal::Null);
            }
            Some(b'-' | b'0'..=b'9') => {
                let Ok(num) = sc.scan_number() else {
                    return false;
                };
                match number_to_lossless_scalar(num) {
                    Some(sv) => f(raw_k.raw, FlatVal::Scalar(sv)),
                    None => f(raw_k.raw, FlatVal::Unshreddable),
                }
            }
            _ => return false,
        }
        match sc.peek() {
            Some(b',') => sc.pos += 1,
            Some(b'}') => return sc.pos + 1 == sc.bytes.len(),
            _ => return false,
        }
    }
}

/// Fast path for [`shred_json_batch`] when every document in `docs` is a flat canonical JSON
/// object with uniform scalar paths (zero tape/DOM allocation).
fn try_shred_flat_json_batch(docs: &[&Json], max_paths: usize) -> Option<ShreddedJson> {
    if !docs.iter().all(|d| is_flat_canonical_object(d.as_str())) {
        return None;
    }
    let mut stats: BTreeMap<&str, PathState> = BTreeMap::new();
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

    let q = docs.len();
    let mut uniform: Vec<(&str, crate::DataType)> = Vec::with_capacity(stats.len());
    let mut columns: Vec<crate::Column> = Vec::with_capacity(stats.len());
    let mut path_index: FxMap<&str, usize> = FxMap::with_capacity(stats.len());
    for (idx, (path, state)) in stats.into_iter().enumerate() {
        let PathState::Uniform(dt, _) = state else {
            return None;
        };
        uniform.push((path, dt));
        columns.push(crate::Column::with_capacity(dt, q));
        path_index.insert(path, idx);
    }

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
/// a minimal lossless residual column (docs/internals/indexes-and-segments.md, ADR-0113).
///
/// Returns `Ok(None)` if `docs` is empty or no uniform scalar path can be shredded.
pub fn shred_json_batch(docs: &[&Json], max_paths: usize) -> Result<Option<ShreddedJson>> {
    shred_json_batch_tracked(docs, max_paths, crate::ctx::SharedResources::default())
}

/// [`shred_json_batch`] with [`JsonTape`] heap allocations charged against `res` (`ADR-0113`).
pub fn shred_json_batch_tracked(
    docs: &[&Json],
    max_paths: usize,
    res: crate::ctx::SharedResources,
) -> Result<Option<ShreddedJson>> {
    if docs.is_empty() || max_paths == 0 {
        return Ok(None);
    }
    if let Some(fast) = try_shred_flat_json_batch(docs, max_paths) {
        return Ok(Some(fast));
    }
    let mut tapes: Vec<JsonTape<'_>> = Vec::with_capacity(docs.len());
    let mut stats: BTreeMap<String, PathState> = BTreeMap::new();
    let mut prefix = String::new();
    for doc in docs {
        let tape = JsonTape::parse_tracked(doc.as_str(), res.clone())?;
        let root = tape.root();
        if root.is_object() {
            prefix.clear();
            discover_paths_tape(
                root,
                crate::DepthBudget::new(MAX_JSON_FLATTEN_DEPTH),
                &mut prefix,
                &mut stats,
            );
        }
        tapes.push(tape);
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
    let path_index: FxMap<&str, usize> = uniform
        .iter()
        .enumerate()
        .map(|(i, (path, _, _))| (path.as_str(), i))
        .collect();

    let mut residual_col = crate::Column::with_capacity(crate::DataType::Json, q);
    let mut any_residual = false;
    let mut row_vals: Vec<Option<Value>> = vec![None; columns.len()];
    let mut res_buf = String::new();
    for (doc_idx, tape) in tapes.iter().enumerate() {
        row_vals.fill(None);
        let root = tape.root();
        if root.is_object() {
            prefix.clear();
            res_buf.clear();
            if split_object_tape(
                root,
                crate::DepthBudget::new(MAX_JSON_FLATTEN_DEPTH),
                &mut prefix,
                &path_index,
                &mut row_vals,
                &mut res_buf,
            ) {
                any_residual = true;
                residual_col.push(&Value::Json(Json::from_canonical_string(res_buf.clone())));
            } else {
                residual_col.push(&Value::Null);
            }
        } else {
            any_residual = true;
            residual_col.push(&Value::Json(docs[doc_idx].clone()));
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

fn write_json_scalar_ref(out: &mut String, val: JsonScalarRef<'_>) -> Result<()> {
    match val {
        JsonScalarRef::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        JsonScalarRef::Int64(n) => {
            let _ = write!(out, "{n}");
        }
        JsonScalarRef::Float64(f) => format_json_f64(out, f)?,
        JsonScalarRef::Text(s) => write_json_str(out, s),
    }
    Ok(())
}

fn write_shredded_value(out: &mut String, val: &Value) -> Result<()> {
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
        Value::Float32(f) => format_json_f64(out, f64::from(f.get()))?,
        Value::Float64(f) => format_json_f64(out, f.get())?,
        Value::Text(s) => write_json_str(out, s),
        other => {
            return Err(Error::InvalidJson {
                message: format!("invalid scalar value in shredded JSON: {other:?}"),
            });
        }
    }
    Ok(())
}

/// Builds a canonical flat [`Json`] object directly from `(key, scalar)` pairs without allocating
/// any intermediate map or owned `String` keys/values.
///
/// Keys are emitted in canonical UTF-8 byte order. If duplicate keys are supplied, the last entry
/// wins.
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

fn try_reconstruct_flat_json_row(subcol_vals: &[(&str, Value)]) -> Result<Option<Json>> {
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
        write_shredded_value(&mut out, val)?;
    }
    out.push('}');
    Ok(Some(Json::from_canonical_string(out)))
}

enum MergeNode<'t, 'a> {
    Object(BTreeMap<String, MergeNode<'t, 'a>>),
    Tape(TapeValue<'t, 'a>),
    Scalar(String),
}

impl<'t, 'a> MergeNode<'t, 'a> {
    fn from_tape_object(
        obj: TapeValue<'t, 'a>,
        budget: crate::DepthBudget,
    ) -> Result<BTreeMap<String, Self>> {
        let Some(next) = budget.try_enter() else {
            return Err(invalid_json("maximum nesting depth exceeded"));
        };
        let mut map = BTreeMap::new();
        for (raw_k, v) in obj.object_iter() {
            let k = raw_k.unescape()?.into_owned();
            let node = if v.is_object() {
                Self::Object(Self::from_tape_object(v, next)?)
            } else {
                Self::Tape(v)
            };
            map.insert(k, node);
        }
        Ok(map)
    }

    fn insert_path(
        root: &mut BTreeMap<String, Self>,
        path: &str,
        encoded_scalar: String,
    ) -> Result<()> {
        if path.is_empty() {
            return Err(invalid_json("empty shredded path"));
        }
        let mut segs = path.split('.').peekable();
        let mut cur = root;
        while let Some(seg) = segs.next() {
            if segs.peek().is_none() {
                if cur
                    .insert(seg.to_owned(), Self::Scalar(encoded_scalar))
                    .is_some()
                {
                    return Err(invalid_json(format!(
                        "duplicate key {path:?} in shredded JSON"
                    )));
                }
                return Ok(());
            }
            let entry = cur
                .entry(seg.to_owned())
                .or_insert_with(|| Self::Object(BTreeMap::new()));
            let Self::Object(child) = entry else {
                return Err(invalid_json(format!(
                    "non-object parent along shredded path {path:?}"
                )));
            };
            cur = child;
        }
        Err(invalid_json("empty shredded path"))
    }

    // recursion-bounded: MergeNode depth is bounded by MAX_DEPTH via from_tape_object / shredded paths
    fn write_canonical(&self, out: &mut String) {
        match self {
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(out, k);
                    out.push(':');
                    v.write_canonical(out);
                }
                out.push('}');
            }
            Self::Tape(v) => v.write_canonical(out),
            Self::Scalar(s) => out.push_str(s),
        }
    }
}

/// Reconstructs one canonical [`Json`] document from its shredded subcolumn values and optional
/// residual [`Json`] value (docs/internals/indexes-and-segments.md, ADR-0113).
pub fn reconstruct_json_row(
    subcol_vals: &[(&str, Value)],
    residual: Option<&Json>,
) -> Result<Json> {
    reconstruct_json_row_tracked(
        subcol_vals,
        residual,
        crate::ctx::SharedResources::default(),
    )
}

/// [`reconstruct_json_row`] with residual [`JsonTape`] heap allocations charged against `res`
/// (`ADR-0113`).
pub fn reconstruct_json_row_tracked(
    subcol_vals: &[(&str, Value)],
    residual: Option<&Json>,
    res: crate::ctx::SharedResources,
) -> Result<Json> {
    if residual.is_none()
        && let Some(fast) = try_reconstruct_flat_json_row(subcol_vals)?
    {
        return Ok(fast);
    }
    let residual_tape = match residual {
        None => None,
        Some(r) => Some(JsonTape::parse_tracked(r.as_str(), res)?),
    };
    let mut root: BTreeMap<String, MergeNode<'_, '_>> = match &residual_tape {
        None => BTreeMap::new(),
        Some(tape) => {
            let r = tape.root();
            if r.is_object() {
                MergeNode::from_tape_object(
                    r,
                    crate::DepthBudget::new(parser::MAX_JSON_NESTING_DEPTH),
                )?
            } else {
                if subcol_vals.iter().any(|(_, v)| !matches!(v, Value::Null)) {
                    return Err(invalid_json(
                        "non-object residual cannot coexist with shredded subcolumns",
                    ));
                }
                return Ok(residual.expect("residual is Some").clone());
            }
        }
    };
    for (path, val) in subcol_vals {
        if matches!(val, Value::Null) {
            continue;
        }
        let mut encoded = String::new();
        write_shredded_value(&mut encoded, val)?;
        MergeNode::insert_path(&mut root, path, encoded)?;
    }
    let mut out = String::new();
    MergeNode::Object(root).write_canonical(&mut out);
    Ok(Json::from_canonical_string(out))
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use super::*;
    use crate::ctx::SharedResources;
    use crate::memory::{MemoryClass, MemoryManager};
    use proptest::prelude::*;

    fn json_from_serde_value(v: &serde_json::Value) -> Json {
        Json::parse(&v.to_string()).expect("serde_json::Value serializes to valid JSON")
    }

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
    fn shred_caps_at_max_paths_and_keeps_rest_in_residual() {
        let mut obj = serde_json::Map::new();
        for i in 0..200i64 {
            obj.insert(format!("k{i:03}"), serde_json::Value::Number(i.into()));
        }
        let doc = json_from_serde_value(&serde_json::Value::Object(obj));
        let shredded = shred_json_batch(&[&doc], MAX_SHREDDED_PATHS)
            .unwrap()
            .unwrap();
        assert_eq!(shredded.subcolumns.len(), MAX_SHREDDED_PATHS);
        let sub_vals: Vec<(&str, Value)> = shredded
            .subcolumns
            .iter()
            .map(|s| (s.path.as_str(), s.column.get(0)))
            .collect();
        let res_val = shredded.residual.as_ref().unwrap().get(0);
        let Value::Json(res) = res_val else {
            panic!("expected residual json");
        };
        assert_eq!(reconstruct_json_row(&sub_vals, Some(&res)).unwrap(), doc);
    }

    fn arb_json_val() -> BoxedStrategy<serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            (-1000i64..=1000i64).prop_map(|n| serde_json::Value::Number(n.into())),
            (-100.0f64..100.0f64)
                .prop_map(|f| serde_json::Value::Number(serde_json::Number::from_f64(f).unwrap())),
            "[a-z0-9._\"\\\\\n\t\x00\x1f]{0,8}".prop_map(serde_json::Value::String),
        ];
        leaf.prop_recursive(4, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
                prop::collection::vec(
                    (
                        prop_oneof![
                            "[a-z]{1,4}",
                            Just("a.b".to_owned()),
                            Just(String::new()),
                            Just("k\"q".to_owned()),
                            Just("k\\b".to_owned()),
                        ],
                        inner
                    ),
                    0..4
                )
                .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
            ]
        })
        .boxed()
    }

    fn ref_extract_path<'a>(
        doc: &'a serde_json::Value,
        path: &str,
    ) -> Option<&'a serde_json::Value> {
        let p = path.strip_prefix("$.").unwrap_or(path);
        if p.is_empty() {
            return None;
        }
        let mut cur = doc;
        for seg in p.split('.') {
            if seg.is_empty() {
                return None;
            }
            cur = cur.as_object()?.get(seg)?;
        }
        Some(cur)
    }

    fn ref_array_elem(doc: &serde_json::Value, idx: i64) -> Option<&serde_json::Value> {
        let arr = doc.as_array()?;
        let len = i64::try_from(arr.len()).ok()?;
        let pos = if idx < 0 { len.checked_add(idx)? } else { idx };
        if pos < 0 || pos >= len {
            return None;
        }
        arr.get(usize::try_from(pos).ok()?)
    }

    fn ref_text(v: Option<&serde_json::Value>) -> Value {
        match v {
            None | Some(serde_json::Value::Null) => Value::Null,
            Some(serde_json::Value::String(s)) => Value::text(s),
            Some(serde_json::Value::Bool(b)) => Value::text(if *b { "true" } else { "false" }),
            Some(serde_json::Value::Number(n)) => Value::text(&n.to_string()),
            Some(other) => Value::text(&other.to_string()),
        }
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn proptest_shred_reconstruct_roundtrip_is_exact(
            vals in prop::collection::vec(arb_json_val(), 1..10)
        ) {
            let docs: Vec<Json> = vals.iter().map(json_from_serde_value).collect();
            let refs: Vec<&Json> = docs.iter().collect();
            if let Some(shredded) = shred_json_batch(&refs, MAX_SHREDDED_PATHS).unwrap() {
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
                    prop_assert_eq!(&rebuilt, orig);
                }
            }
        }

        #[test]
        fn proptest_differential_parity_against_serde_json(
            val in arb_json_val(),
            idx in -6i64..=6i64,
        ) {
            let raw_serde = serde_json::to_string_pretty(&val).unwrap();
            let expected_compact = val.to_string();

            // 1. Canonical normalization matches serde_json byte-for-byte.
            let parsed = Json::parse(&raw_serde).unwrap();
            prop_assert_eq!(parsed.as_str(), expected_compact.as_str());
            // Re-parsing already-canonical JSON hits the zero-tape fast path and matches byte-for-byte.
            let reparsed = Json::parse(parsed.as_str()).unwrap();
            prop_assert_eq!(reparsed.as_str(), expected_compact.as_str());

            // 2. JsonTape canonical emission matches serde_json byte-for-byte.
            let tape = JsonTape::parse(&raw_serde).unwrap();
            prop_assert_eq!(tape.to_canonical_string(), expected_compact);

            // 3. Array index extraction matches serde_json.
            let ref_elem = ref_array_elem(&val, idx);
            prop_assert_eq!(json_extract_index_text(&parsed, idx).unwrap(), ref_text(ref_elem));
            prop_assert_eq!(
                json_extract_index_i64(&parsed, idx).unwrap(),
                match ref_elem {
                    Some(serde_json::Value::Number(n)) => n.as_i64().map_or(Value::Null, Value::Int64),
                    _ => Value::Null,
                }
            );
            prop_assert_eq!(
                json_extract_index_f64(&parsed, idx).unwrap(),
                match ref_elem {
                    Some(serde_json::Value::Number(n)) => n
                        .as_f64()
                        .filter(|f| f.is_finite())
                        .map_or(Value::Null, Value::float),
                    _ => Value::Null,
                }
            );
            prop_assert_eq!(
                json_extract_index_bool(&parsed, idx).unwrap(),
                match ref_elem {
                    Some(serde_json::Value::Bool(b)) => Value::Bool(*b),
                    _ => Value::Null,
                }
            );

            // 4. Object field & path extraction matches serde_json for all top-level keys.
            if let Some(obj) = val.as_object() {
                for (k, v) in obj {
                    prop_assert_eq!(json_field_text(&parsed, k).unwrap(), ref_text(Some(v)));
                    prop_assert_eq!(
                        json_field_raw(&parsed, k).unwrap(),
                        Value::Json(json_from_serde_value(v))
                    );
                    let ref_p = ref_extract_path(&val, k);
                    prop_assert_eq!(json_extract_text(&parsed, k).unwrap(), ref_text(ref_p));
                }
            }
        }

        #[test]
        fn proptest_f64_formatting_is_shortest_round_trip_rfc8259(bits in any::<u64>()) {
            let f = f64::from_bits(bits);
            let expected = serde_json::Number::from_f64(f).map(|n| n.to_string());
            let actual = format_json_f64_string(f);
            prop_assert_eq!(actual.is_some(), expected.is_some());
            if let (Some(a), Some(e)) = (actual, expected) {
                prop_assert!(validate_json(&a).is_ok(), "invalid JSON number {:?}", a);
                prop_assert!(
                    a.contains('.') || a.contains('e'),
                    "missing float marker in {:?}",
                    a
                );
                let roundtrip: f64 = a.parse().expect("f64 roundtrip");
                prop_assert_eq!(
                    roundtrip.to_bits(),
                    f.to_bits(),
                    "roundtrip mismatch {:?} vs {:?}",
                    a,
                    e
                );
                prop_assert!(a.len() <= e.len() + 1, "not shortest: {:?} vs {:?}", a, e);
            }
        }
    }

    #[test]
    fn rfc8259_edge_cases_and_hostile_inputs_match_serde_json() {
        let valid_cases = [
            "null",
            "true",
            "false",
            "0",
            "-0",
            "-0.0",
            "1e2",
            "1.00",
            "18446744073709551615",
            "-9223372036854775808",
            "9999999999999999999999999999999999999999",
            "1e500",
            r#""hello\/world""#,
            r#""\u0041\u0000\u0008\u000c\u000a\u000d\u0009\u001F""#,
            r#""\uD83D\uDE00""#, // UTF-16 surrogate pair -> 😀
            r#"{"b":1,"a":2,"b":3}"#,
            r#"{ "z" : [ 1 , true , null , { "\u0061" : "ok" , "a" : "override" } ] }"#,
            &format!("{}{}", "[".repeat(127), "]".repeat(127)),
        ];
        for s in valid_cases {
            let expected: serde_json::Value = serde_json::from_str(s)
                .unwrap_or_else(|e| panic!("serde_json rejected {s:?}: {e}"));
            let actual =
                Json::parse(s).unwrap_or_else(|e| panic!("Json::parse rejected {s:?}: {e}"));
            assert_eq!(actual.as_str(), expected.to_string(), "mismatch for {s:?}");
            validate_json(s).unwrap();
        }

        let invalid_cases = [
            "",
            "   ",
            "tru",
            "fals",
            "nul",
            "01",
            "-01",
            "+1",
            ".5",
            "1.",
            "1e",
            "1e+",
            "1e-",
            "-",
            "NaN",
            "Infinity",
            "[1,]",
            r#"{"a":1,}"#,
            r#"{"a" 1}"#,
            r#"{1:2}"#,
            "\"unterminated",
            "\"\x00\"",
            "\"\x1f\"",
            "\"\n\"",
            r#""\x41""#,
            r#""\u123""#,
            r#""\u123G""#,
            r#""\uD800""#,                                      // lone high surrogate
            r#""\uDC00""#,                                      // lone low surrogate
            r#""\uD800\u0041""#,                                // high surrogate followed by BMP
            r#""\uD800abc""#, // high surrogate followed by non-escape
            "\x0b1",          // vertical tab is not RFC 8259 whitespace
            "\x0c1",          // form feed is not RFC 8259 whitespace
            "1 2",            // trailing token
            &format!("{}{}", "[".repeat(128), "]".repeat(128)), // depth 128 exceeds 127
            &format!(
                "{}{}",
                "{\"a\":".repeat(128),
                "1".to_owned() + &"}".repeat(128)
            ),
        ];
        for s in invalid_cases {
            assert!(
                serde_json::from_str::<serde_json::Value>(s).is_err(),
                "expected serde_json to reject {s:?}"
            );
            assert!(
                Json::parse(s).is_err(),
                "expected Json::parse to reject {s:?}"
            );
            assert!(
                validate_json(s).is_err(),
                "expected validate_json to reject {s:?}"
            );
        }
    }

    #[test]
    fn json_tape_tracks_memory_and_supports_containment_and_has_key() {
        let doc =
            r#"{"user":{"name":"Alice","roles":["admin","editor"]},"score":42,"flags":[1,2,3]}"#;
        let mem = MemoryManager::new(16 << 20);
        let tape = JsonTape::parse_with_manager(doc, Arc::clone(&mem), MemoryClass::Query).unwrap();
        assert!(tape.node_count() >= 10);
        assert!(tape.allocated_bytes() > 0);
        assert_eq!(mem.used(MemoryClass::Query), tape.allocated_bytes() as u64);
        // Compact tape stays well below DOM amplification (< 3x input size on realistic objects).
        assert!(
            tape.allocated_bytes() <= doc.len() * 4,
            "tape allocated {} bytes for {}-byte JSON",
            tape.allocated_bytes(),
            doc.len()
        );

        let root = tape.root();
        assert!(root.has_key("user"));
        assert!(!root.has_key("missing"));
        assert_eq!(
            root.get_path("$.user.name").unwrap().as_str().unwrap(),
            "Alice"
        );
        assert_eq!(
            root.get_path("user.roles")
                .unwrap()
                .get_index(-1)
                .unwrap()
                .as_str()
                .unwrap(),
            "editor"
        );

        let needle_ok = JsonTape::parse(r#"{"user":{"roles":["editor"]},"score":42}"#).unwrap();
        let needle_no = JsonTape::parse(r#"{"user":{"roles":["owner"]}}"#).unwrap();
        assert!(root.contains(needle_ok.root()));
        assert!(!root.contains(needle_no.root()));

        drop(tape);
        assert_eq!(mem.used(MemoryClass::Query), 0);

        // Tight budget rejects oversized JSON tape cleanly.
        let big = format!(
            "[{}]",
            (0..2000)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let tight = MemoryManager::new(4096); // Query share = 512 B
        let err =
            JsonTape::parse_with_manager(&big, Arc::clone(&tight), MemoryClass::Query).unwrap_err();
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
        assert_eq!(tight.used(MemoryClass::Query), 0);

        // SharedResources::default() path also works cleanly.
        let tracked = JsonTape::parse_tracked(doc, SharedResources::default()).unwrap();
        assert_eq!(
            tracked.to_canonical_string(),
            Json::parse(doc).unwrap().as_str()
        );
    }

    #[test]
    fn reconstruct_json_row_flat_fast_path_matches_serde_json() {
        let sub_vals = vec![
            ("a", Value::Int64(42)),
            ("b", Value::Null),
            ("c", Value::float(1.5)),
            ("d", Value::Bool(true)),
            ("e", Value::text("hello \"world\"\n\t\\/\x00\x1f")),
            ("f", Value::Int16(-7)),
            ("g", Value::Int32(100_000)),
            ("h", Value::float32(2.25)),
        ];
        let fast = try_reconstruct_flat_json_row(&sub_vals).unwrap().unwrap();
        let full = reconstruct_json_row(&sub_vals, Some(&Json::parse("{}").unwrap())).unwrap();
        assert_eq!(fast, full);
        assert_eq!(
            fast.as_str(),
            r#"{"a":42,"c":1.5,"d":true,"e":"hello \"world\"\n\t\\/\u0000\u001f","f":-7,"g":100000,"h":2.25}"#
        );

        let nested = vec![("gpu.vram", Value::Int64(16))];
        assert!(try_reconstruct_flat_json_row(&nested).unwrap().is_none());
        assert_eq!(
            reconstruct_json_row(&nested, None).unwrap().as_str(),
            r#"{"gpu":{"vram":16}}"#
        );

        let unsorted = vec![("z", Value::Int64(1)), ("a", Value::Int64(2))];
        assert!(try_reconstruct_flat_json_row(&unsorted).unwrap().is_none());
        assert_eq!(
            reconstruct_json_row(&unsorted, None).unwrap().as_str(),
            r#"{"a":2,"z":1}"#
        );
    }

    #[test]
    fn json_for_each_scalar_matches_serde_json_across_edge_cases() {
        let cases = [
            r#"{}"#,
            r#"{"brand":"Apple","price":1999,"rating":4.75,"in_stock":true,"note":null}"#,
            r#"{"desc":"2.5\" SATA\\NVMe\nline2","neg":-42,"zero":0}"#,
            r#"{"neg_zero":-0.0,"big":18446744073709551615,"a.b":7,"nested":{"x":1}}"#,
            r#"{"k\"q":"escaped-key","plain":"ok"}"#,
            r#"[1,2,3]"#,
            r#"null"#,
        ];
        for raw in cases {
            let j = Json::parse(raw).unwrap();
            let mut got = Vec::new();
            json_for_each_scalar(&j, MAX_JSON_FLATTEN_DEPTH, |k, v| {
                got.push((k.to_owned(), v.to_value()));
            })
            .unwrap();
            let expected = json_flatten_scalars(&j, MAX_JSON_FLATTEN_DEPTH).unwrap();
            assert_eq!(got, expected, "mismatch for {raw}");
        }
    }

    #[test]
    fn json_from_flat_object_matches_serde_json() {
        let fields = [
            ("zeta", JsonScalarRef::Text("a\"b\\c\n\x01")),
            ("alpha", JsonScalarRef::Int64(-42)),
            ("flag", JsonScalarRef::Bool(true)),
            ("score", JsonScalarRef::Float64(4.75)),
            ("alpha", JsonScalarRef::Int64(99)),
        ];
        let got = json_from_flat_object(&fields).unwrap();
        let mut map = serde_json::Map::new();
        for (k, v) in fields {
            let sv = match v {
                JsonScalarRef::Bool(b) => serde_json::Value::Bool(b),
                JsonScalarRef::Int64(n) => serde_json::Value::from(n),
                JsonScalarRef::Float64(f) => serde_json::Value::from(f),
                JsonScalarRef::Text(s) => serde_json::Value::String(s.to_owned()),
            };
            map.insert(k.to_owned(), sv);
        }
        let expected = json_from_serde_value(&serde_json::Value::Object(map));
        assert_eq!(got, expected);

        let sorted = [
            ("a", JsonScalarRef::Int64(1)),
            ("b", JsonScalarRef::Bool(false)),
            ("c", JsonScalarRef::Text("plain")),
        ];
        assert_eq!(
            json_from_flat_object(&sorted).unwrap().as_str(),
            r#"{"a":1,"b":false,"c":"plain"}"#
        );
        assert_eq!(json_from_flat_object(&[]).unwrap().as_str(), "{}");
        assert!(json_from_flat_object(&[("x", JsonScalarRef::Float64(f64::NAN))]).is_err());
    }
}
