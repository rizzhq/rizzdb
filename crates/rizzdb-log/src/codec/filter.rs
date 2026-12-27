//! Projected row-slot decoding and zero-allocation pushed-down row filtering.

use rizzdb_core::{
    BlobReader, Column, DataType, DecodeError, F64, Physical, TextFilter, Value, ValueRange,
};

use super::DecodeResult;
use super::primitives::{
    Reader, TAG_BLOB_ARRAY, TAG_BLOB_BYTES, TAG_BLOB_JSON, TAG_BLOB_TEXT, get_value_or_blob,
    pass_value,
};
#[cfg(doc)]
use super::primitives::{get_value, skip_row};

/// Decodes the values of `slots` of one encoded row that [`skip_row`] has walked (a lazy
/// block's entry, for projected decode): `out[i]` is slot `slots[i]`'s value, `None`
/// for a slot the stored row does not have (stored under an older definition). The slots
/// before the last one of `slots` are passed by their lengths and the ones after it are not
/// read, so the cost follows the position of the columns read, not the row's width.
/// Decoded values get [`get_value`]'s full checks.
///
/// # Errors
///
/// The rule that failed.
pub fn get_walked_row_slots(
    r: &mut Reader<'_>,
    slots: &[usize],
) -> DecodeResult<Vec<Option<Value>>> {
    get_walked_row_slots_with_blobs(r, slots, None).map_err(|e| e.to_string())
}

/// Like [`get_walked_row_slots`], resolving out-of-row blob references via `blobs` only for
/// requested slots.
pub fn get_walked_row_slots_with_blobs(
    r: &mut Reader<'_>,
    slots: &[usize],
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<Vec<Option<Value>>, DecodeError> {
    let mut out = Vec::with_capacity(slots.len());
    get_walked_row_slots_into_with_blobs(r, slots, &mut out, blobs)?;
    Ok(out)
}

/// Like [`get_walked_row_slots`], writing into `out` to avoid a per-row vector allocation.
///
/// # Errors
///
/// The rule that failed.
pub fn get_walked_row_slots_into(
    r: &mut Reader<'_>,
    slots: &[usize],
    out: &mut Vec<Option<Value>>,
) -> DecodeResult<()> {
    get_walked_row_slots_into_with_blobs(r, slots, out, None).map_err(|e| e.to_string())
}

/// Like [`get_walked_row_slots_into`], resolving out-of-row blob references via `blobs` only for
/// requested slots.
pub fn get_walked_row_slots_into_with_blobs(
    r: &mut Reader<'_>,
    slots: &[usize],
    out: &mut Vec<Option<Value>>,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<(), DecodeError> {
    let n = r.count(1)?;
    out.clear();
    out.resize(slots.len(), None);
    let Some(last) = slots.iter().max() else {
        return Ok(());
    };
    for slot in 0..n.min(last + 1) {
        if slots.contains(&slot) {
            let v = get_value_or_blob(r, blobs)?;
            for (o, s) in out.iter_mut().zip(slots) {
                if *s == slot {
                    *o = Some(v.clone());
                }
            }
        } else {
            pass_value(r)?;
        }
    }
    Ok(())
}

/// Decodes one value from a walked row directly into `cols[first]` (and any duplicate target
/// columns in `dups`) without constructing a boxed [`Value`] for common types.
#[inline]
fn push_walked_value(
    r: &mut Reader<'_>,
    cols: &mut [Column],
    first: usize,
    dups: &[(usize, usize)],
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<usize, DecodeError> {
    let data = r.data;
    let p = r.pos;
    let rest = data.len() - p;
    let expected_type = cols[first].data_type();
    match data.get(p) {
        Some(0) => {
            r.pos = p + 1;
            cols[first].push_null();
            for &(_, c) in dups {
                cols[c].push_null();
            }
            return Ok(0);
        }
        Some(1) if rest >= 2 && data[p + 1] <= 1 => {
            if expected_type != DataType::Bool {
                return Err(DecodeError::Corrupt(format!(
                    "row slot Bool does not match column type {expected_type:?}"
                )));
            }
            let b = data[p + 1] != 0;
            r.pos = p + 2;
            cols[first].push_bool(b);
            for &(_, c) in dups {
                cols[c].push_bool(b);
            }
            return Ok(0);
        }
        Some(2) if rest >= 9 => {
            if expected_type != DataType::Int64 {
                return Err(DecodeError::Corrupt(format!(
                    "row slot Int64 does not match column type {expected_type:?}"
                )));
            }
            let x = i64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
            r.pos = p + 9;
            cols[first].push_i64(x);
            for &(_, c) in dups {
                cols[c].push_i64(x);
            }
            return Ok(0);
        }
        Some(3) if rest >= 9 => {
            if expected_type != DataType::Float64 {
                return Err(DecodeError::Corrupt(format!(
                    "row slot Float64 does not match column type {expected_type:?}"
                )));
            }
            let bits = u64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
            let f = F64::new(f64::from_bits(bits));
            if f.get().to_bits() != bits {
                return Err(DecodeError::Corrupt("non-canonical float".to_owned()));
            }
            r.pos = p + 9;
            cols[first].push_f64(f);
            for &(_, c) in dups {
                cols[c].push_f64(f);
            }
            return Ok(0);
        }
        Some(4) if rest >= 5 && expected_type == DataType::Text => {
            let len = u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
            if len <= rest - 5 {
                let s = std::str::from_utf8(&data[p + 5..p + 5 + len])
                    .map_err(|_| DecodeError::Corrupt("invalid UTF-8".to_owned()))?;
                r.pos = p + 5 + len;
                cols[first].push_str(s);
                for &(_, c) in dups {
                    cols[c].push_str(s);
                }
                return Ok(0);
            }
        }
        _ => {}
    }
    let is_blob = matches!(
        data.get(p),
        Some(&(TAG_BLOB_TEXT | TAG_BLOB_JSON | TAG_BLOB_BYTES | TAG_BLOB_ARRAY))
    );
    let v = get_value_or_blob(r, blobs)?;
    let extra = if is_blob {
        let len = match &v {
            Value::Text(s) => s.len(),
            Value::Json(j) => j.as_str().len(),
            Value::Bytes(b) => b.len(),
            Value::Array(a) => a.byte_len(),
            _ => 0,
        };
        len.saturating_mul(1 + dups.len())
    } else {
        0
    };
    cols[first].try_push(&v)?;
    for &(_, c) in dups {
        cols[c].try_push(&v)?;
    }
    Ok(extra)
}

/// One predicate evaluated in place by [`eval_walked_row_filters`].
pub enum RowSlotFilter<'a> {
    /// Range predicate on a column of logical type `DataType`.
    Range(&'a ValueRange, DataType),
    /// Text predicate (`LIKE` / `NOT LIKE`).
    Text(&'a TextFilter),
}

impl RowSlotFilter<'_> {
    #[inline]
    fn expected_type(&self) -> DataType {
        match self {
            RowSlotFilter::Range(_, dt) => *dt,
            RowSlotFilter::Text(_) => DataType::Text,
        }
    }

    #[inline]
    fn matches_value(&self, v: &Value) -> bool {
        match self {
            RowSlotFilter::Range(range, _) => range.matches(v),
            RowSlotFilter::Text(tf) => tf.matches(v),
        }
    }

    #[inline]
    fn matches_physical(&self, p: Physical<'_>) -> bool {
        match self {
            RowSlotFilter::Range(range, dt) => range.matches_physical(*dt, p),
            RowSlotFilter::Text(tf) => match p {
                Physical::Text(s) => tf.matches_str(s),
                _ => false,
            },
        }
    }
}

/// Evaluates `filters` (sorted ascending by `stored_slot`) directly against a walked encoded
/// row without allocating `Arc<str>` or boxing common values. Each entry is
/// `(stored_slot, filter, dropped, default_value)`. Returns `Ok(true)` if every filter matches
/// and adds the number of evaluated predicates to `evals`.
///
/// # Errors
///
/// The rule that failed while decoding a filtered slot (e.g. invalid UTF-8 or type mismatch).
pub fn eval_walked_row_filters(
    r: &mut Reader<'_>,
    filters: &[(usize, RowSlotFilter<'_>, bool, &Value)],
    evals: &mut u64,
) -> DecodeResult<bool> {
    eval_walked_row_filters_with_blobs(r, filters, evals, None).map_err(|e| e.to_string())
}

/// Like [`eval_walked_row_filters`], resolving out-of-row blob references via `blobs` only for
/// filtered slots.
pub fn eval_walked_row_filters_with_blobs(
    r: &mut Reader<'_>,
    filters: &[(usize, RowSlotFilter<'_>, bool, &Value)],
    evals: &mut u64,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<bool, DecodeError> {
    let n = r.count(1)?;
    let mut slot = 0usize;
    let mut f = 0usize;
    while f < filters.len() {
        let (want, _, dropped, default_val) = filters[f];
        let mut end = f + 1;
        while end < filters.len() && filters[end].0 == want {
            end += 1;
        }
        if dropped || want >= n {
            let val = if dropped { &Value::Null } else { default_val };
            for item in &filters[f..end] {
                *evals += 1;
                if !item.1.matches_value(val) {
                    return Ok(false);
                }
            }
            f = end;
            continue;
        }
        while slot < want {
            pass_value(r)?;
            slot += 1;
        }
        let data = r.data;
        let p = r.pos;
        let rest = data.len() - p;
        let matched = match data.get(p) {
            Some(0) => {
                r.pos = p + 1;
                *evals += 1;
                false
            }
            Some(1) if rest >= 2 && data[p + 1] <= 1 => {
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if expected != DataType::Bool {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot Bool does not match column type {expected:?}"
                        )));
                    }
                }
                let b = data[p + 1] != 0;
                r.pos = p + 2;
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_physical(Physical::Bool(b)) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
            Some(2) if rest >= 9 => {
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if expected != DataType::Int64 {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot Int64 does not match column type {expected:?}"
                        )));
                    }
                }
                let x = i64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
                r.pos = p + 9;
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_physical(Physical::I64(x)) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
            Some(3) if rest >= 9 => {
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if expected != DataType::Float64 {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot Float64 does not match column type {expected:?}"
                        )));
                    }
                }
                let bits = u64::from_le_bytes(data[p + 1..p + 9].try_into().expect("8 bytes"));
                let fl = F64::new(f64::from_bits(bits));
                if fl.get().to_bits() != bits {
                    return Err(DecodeError::Corrupt("non-canonical float".to_owned()));
                }
                r.pos = p + 9;
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_physical(Physical::F64(fl)) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
            Some(4)
                if rest >= 5
                    && filters[f..end]
                        .iter()
                        .all(|item| item.1.expected_type() == DataType::Text) =>
            {
                let len =
                    u32::from_le_bytes(data[p + 1..p + 5].try_into().expect("4 bytes")) as usize;
                if len <= rest - 5 {
                    let s = std::str::from_utf8(&data[p + 5..p + 5 + len])
                        .map_err(|_| DecodeError::Corrupt("invalid UTF-8".to_owned()))?;
                    r.pos = p + 5 + len;
                    let mut ok = true;
                    for item in &filters[f..end] {
                        *evals += 1;
                        if !item.1.matches_physical(Physical::Text(s)) {
                            ok = false;
                            break;
                        }
                    }
                    ok
                } else {
                    let v = get_value_or_blob(r, blobs)?;
                    for item in &filters[f..end] {
                        let expected = item.1.expected_type();
                        if v != Value::Null && !expected.admits(&v) {
                            return Err(DecodeError::Corrupt(format!(
                                "row slot value {v:?} does not match column type {expected:?}"
                            )));
                        }
                    }
                    let mut ok = true;
                    for item in &filters[f..end] {
                        *evals += 1;
                        if !item.1.matches_value(&v) {
                            ok = false;
                            break;
                        }
                    }
                    ok
                }
            }
            _ => {
                let v = get_value_or_blob(r, blobs)?;
                for item in &filters[f..end] {
                    let expected = item.1.expected_type();
                    if v != Value::Null && !expected.admits(&v) {
                        return Err(DecodeError::Corrupt(format!(
                            "row slot value {v:?} does not match column type {expected:?}"
                        )));
                    }
                }
                let mut ok = true;
                for item in &filters[f..end] {
                    *evals += 1;
                    if !item.1.matches_value(&v) {
                        ok = false;
                        break;
                    }
                }
                ok
            }
        };
        if !matched {
            return Ok(false);
        }
        slot += 1;
        f = end;
    }
    Ok(true)
}

/// [`get_walked_row_slots`] into columns: appends to `cols[c]` the value of stored slot `s`
/// for every `(s, c)` of `wanted` (ascending by `s`), without a list of values per row.
/// The columns of slots the stored row does not have are appended to `missing` and get no
/// value here.
///
/// # Errors
///
/// The rule that failed; the columns may then hold a part of the row.
pub fn append_walked_row_slots(
    r: &mut Reader<'_>,
    wanted: &[(usize, usize)],
    cols: &mut [Column],
    missing: &mut Vec<usize>,
) -> DecodeResult<()> {
    append_walked_row_slots_with_blobs(r, wanted, cols, missing, None)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Like [`append_walked_row_slots`], resolving out-of-row blob references via `blobs` only for
/// requested slots. Returns total payload bytes materialized from out-of-row blobs (`0` when all
/// requested slots are inline).
pub fn append_walked_row_slots_with_blobs(
    r: &mut Reader<'_>,
    wanted: &[(usize, usize)],
    cols: &mut [Column],
    missing: &mut Vec<usize>,
    blobs: Option<&dyn BlobReader>,
) -> std::result::Result<usize, DecodeError> {
    let n = r.count(1)?;
    let mut slot = 0;
    let mut w = 0;
    let mut blob_bytes = 0usize;
    while w < wanted.len() && wanted[w].0 < n {
        let (want, first) = wanted[w];
        while slot < want {
            pass_value(r)?;
            slot += 1;
        }
        let mut end = w + 1;
        while end < wanted.len() && wanted[end].0 == want {
            end += 1;
        }
        blob_bytes = blob_bytes.saturating_add(push_walked_value(
            r,
            cols,
            first,
            &wanted[w + 1..end],
            blobs,
        )?);
        slot += 1;
        w = end;
    }
    missing.extend(wanted[w..].iter().map(|(_, c)| *c));
    Ok(blob_bytes)
}
