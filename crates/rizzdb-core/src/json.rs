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

/// Walks a dot-separated `path` (e.g. `"processor"`, `"gpu.vram"`, or `"$.gpu.vram"`) inside a
/// parsed [`serde_json::Value`] object.
///
/// Returns `None` if `path` is empty, if any intermediate value is not a JSON object, or if any
/// segment is missing.
pub fn json_extract_path<'a>(
    doc: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let p = normalize_path(path)?;
    let mut cur = doc;
    for seg in p.split('.') {
        if seg.is_empty() {
            return None;
        }
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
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

/// Extracts `path` from `json` as `Value::Text`, or `Value::Null` if missing or JSON `null`.
///
/// JSON strings are unquoted; numbers, booleans, arrays, and objects are formatted as compact text.
pub fn json_extract_text(json: &Json, path: &str) -> Result<Value> {
    let doc = parse_doc(json)?;
    Ok(match json_extract_path(&doc, path) {
        None | Some(serde_json::Value::Null) => Value::Null,
        Some(serde_json::Value::String(s)) => Value::text(s),
        Some(serde_json::Value::Bool(b)) => Value::text(if *b { "true" } else { "false" }),
        Some(serde_json::Value::Number(n)) => Value::text(&n.to_string()),
        Some(other) => Value::text(&other.to_string()),
    })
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

/// Flattens all scalar leaf values of a JSON object into `(dot_path, typed_scalar_value)` pairs,
/// up to `max_depth` nesting levels.
///
/// Object keys containing `.` or NUL are skipped so dot-paths remain unambiguous. Non-object roots,
/// arrays, and explicit JSON `null` leaves produce no entries.
pub fn json_flatten_scalars(json: &Json, max_depth: usize) -> Result<Vec<(String, Value)>> {
    let doc = parse_doc(json)?;
    let mut out = Vec::new();
    let mut prefix = String::new();
    flatten_rec(&doc, max_depth, 0, &mut prefix, &mut out);
    Ok(out)
}

fn flatten_rec(
    val: &serde_json::Value,
    max_depth: usize,
    depth: usize,
    prefix: &mut String,
    out: &mut Vec<(String, Value)>,
) {
    let Some(map) = val.as_object() else {
        return;
    };
    if depth >= max_depth {
        return;
    }
    let saved_len = prefix.len();
    for (k, v) in map {
        if k.is_empty() || k.contains('.') || k.contains('\0') {
            continue;
        }
        if saved_len > 0 {
            prefix.push('.');
        }
        prefix.push_str(k);
        match v {
            serde_json::Value::Object(_) => {
                flatten_rec(v, max_depth, depth + 1, prefix, out);
            }
            _ => {
                if let Some(sv) = json_scalar_value(v) {
                    out.push((prefix.clone(), sv));
                }
            }
        }
        prefix.truncate(saved_len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
