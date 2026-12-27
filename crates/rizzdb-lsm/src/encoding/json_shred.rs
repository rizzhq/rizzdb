//! Shredded JSON subcolumn zone pruning, decoding, gathering, and selection (`ADR-0049`).

use std::ops::Range;

use rizzdb_core::{
    Column, DataType, Value, ValueRange, coerce_shredded_scalar, json_extract_normalized_typed,
};

use super::{Data, ValueChunk};

/// Whether any shredded subcolumn in the sorted slice `subcols` lies strictly under parent path
/// `norm` (`"{norm}.*"`, or any subcolumn when `norm` is empty for root `"$"`).
fn has_child_subcol(subcols: &[super::ShreddedSubcol], norm: &str) -> bool {
    if norm.is_empty() {
        return !subcols.is_empty();
    }
    let mut prefix = String::with_capacity(norm.len() + 1);
    prefix.push_str(norm);
    prefix.push('.');
    let pos = subcols.partition_point(|sc| sc.path.as_ref().as_bytes() < prefix.as_bytes());
    subcols
        .get(pos)
        .is_some_and(|sc| sc.path.as_ref().starts_with(prefix.as_str()))
}

impl ValueChunk {
    /// Whether an already-normalized JSON path predicate (`path`, `target`, `range`) may match at
    /// least one put in this JSON chunk using shredded subcolumn zone maps (ADR-0049).
    ///
    /// Returns `false` when `self` is [`super::Encoding::JsonShredded`] and either:
    /// - `path` is a shredded subcolumn whose [`super::Zone`] excludes `range` (or whose scalar type
    ///   cannot produce a non-NULL value of `target`), or
    /// - `path` is absent from `subcols`, has no shredded child subcolumns (or `target` cannot
    ///   extract an object), and `residual` is empty (guaranteed `NULL` in all rows).
    #[must_use]
    pub fn json_subcolumn_may_match(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
    ) -> bool {
        let Data::JsonShredded { subcols, residual } = &self.data else {
            return true;
        };
        let norm = path;
        match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
            Ok(idx) => {
                let sc = &subcols[idx];
                if sc.data_type == target {
                    sc.zone.may_match(range)
                } else if (sc.data_type == DataType::Int64 && target == DataType::Float64)
                    || matches!(target, DataType::Text | DataType::Json)
                {
                    sc.zone.min.is_some() || range.matches(&Value::Null)
                } else {
                    range.matches(&Value::Null)
                }
            }
            Err(_) => {
                if residual.is_some()
                    || (has_child_subcol(subcols, norm)
                        && matches!(target, DataType::Text | DataType::Json))
                {
                    true
                } else {
                    range.matches(&Value::Null)
                }
            }
        }
    }

    /// Appends the typed scalar extracted from already-normalized `path` for slots `r` into `out`
    /// (`out.data_type() == target`), reading only the matching shredded subcolumn when `self` is
    /// [`super::Encoding::JsonShredded`] (ADR-0049).
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn decode_json_subcolumn(
        &self,
        path: &str,
        target: DataType,
        r: Range<usize>,
        out: &mut Column,
    ) -> Result<(), rizzdb_core::DecodeError> {
        self.decode_json_subcolumn_with_blobs(path, target, r, out, None)
    }

    /// Like [`Self::decode_json_subcolumn`], resolving out-of-row blobs through `blobs` when
    /// provided (`ADR-0089`).
    pub fn decode_json_subcolumn_with_blobs(
        &self,
        path: &str,
        target: DataType,
        r: Range<usize>,
        out: &mut Column,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        assert_eq!(self.spec.data_type, DataType::Json);
        assert_eq!(out.data_type(), target);
        if r.is_empty() {
            return Ok(());
        }
        let norm = path;
        let mut sink =
            crate::decode_sink::BoundedDecodeSink::new("G12: json subcolumn extracted bytes");
        if let Data::JsonShredded { subcols, residual } = &self.data {
            let j_start = if r.start < self.puts {
                self.data_index(r.start)
            } else {
                self.q
            };
            let j_end = if r.end < self.puts {
                self.data_index(r.end)
            } else {
                self.q
            };
            match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
                Ok(idx) => {
                    let sc = &subcols[idx];
                    if self.validity.is_none() && sc.data_type == target {
                        return sc.chunk.decode_range_with_blobs(r, out, None, blobs);
                    }
                    let mut tmp = Column::with_capacity(sc.data_type, j_end - j_start);
                    sc.chunk
                        .decode_range_with_blobs(j_start..j_end, &mut tmp, None, blobs)?;
                    let mut memo: std::collections::HashMap<(usize, usize), Value> =
                        std::collections::HashMap::new();
                    let mut lj = 0usize;
                    for i in r {
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            if sc.data_type == target {
                                out.push(&v);
                            } else {
                                push_coerced_bounded(&v, target, &mut memo, &mut sink, out)?;
                            }
                        }
                    }
                    return Ok(());
                }
                Err(_) if !has_child_subcol(subcols, norm) => {
                    let Some(res_chunk) = residual else {
                        for _ in r {
                            out.push(&Value::Null);
                        }
                        return Ok(());
                    };
                    let mut tmp = Column::with_capacity(DataType::Json, j_end - j_start);
                    res_chunk.decode_range_with_blobs(j_start..j_end, &mut tmp, None, blobs)?;
                    let mut memo: std::collections::HashMap<(usize, usize), Value> =
                        std::collections::HashMap::new();
                    let mut lj = 0usize;
                    for i in r {
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            push_extracted_bounded(&v, norm, target, &mut memo, &mut sink, out)?;
                        }
                    }
                    return Ok(());
                }
                // `norm` is a parent of one or more shredded subcolumns: fall through to full
                // canonical JSON reconstruction so nested objects are extracted losslessly.
                Err(_) => {}
            }
        }
        let mut raw = Column::with_capacity(DataType::Json, r.len());
        self.decode_range_with_blobs(r, &mut raw, None, blobs)?;
        let mut memo: std::collections::HashMap<(usize, usize), Value> =
            std::collections::HashMap::new();
        for idx in 0..raw.len() {
            let v = raw.get(idx);
            push_extracted_bounded(&v, norm, target, &mut memo, &mut sink, out)?;
        }
        Ok(())
    }

    /// Appends the typed scalar extracted from already-normalized `path` for candidate slots `sel`
    /// into `out` (`out.data_type() == target`), reading only the matching shredded subcolumn when
    /// `self` is [`super::Encoding::JsonShredded`] (ADR-0049).
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn gather_json_subcolumn(
        &self,
        path: &str,
        target: DataType,
        sel: &[u32],
        out: &mut Column,
    ) -> Result<(), rizzdb_core::DecodeError> {
        self.gather_json_subcolumn_with_blobs(path, target, sel, out, None)
    }

    /// Like [`Self::gather_json_subcolumn`], resolving out-of-row blobs through `blobs` when
    /// provided (`ADR-0089`).
    pub fn gather_json_subcolumn_with_blobs(
        &self,
        path: &str,
        target: DataType,
        sel: &[u32],
        out: &mut Column,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        assert_eq!(self.spec.data_type, DataType::Json);
        assert_eq!(out.data_type(), target);
        if sel.is_empty() {
            return Ok(());
        }
        let norm = path;
        let mut sink =
            crate::decode_sink::BoundedDecodeSink::new("G12: json subcolumn extracted bytes");
        if let Data::JsonShredded { subcols, residual } = &self.data {
            match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
                Ok(idx) => {
                    let sc = &subcols[idx];
                    if self.validity.is_none() && sc.data_type == target {
                        return sc.chunk.gather_with_blobs(sel, out, blobs);
                    }
                    let mut data_sel = Vec::with_capacity(sel.len());
                    for &slot in sel {
                        let i = slot as usize;
                        if self.is_valid(i) {
                            data_sel.push(u32::try_from(self.data_index(i)).expect("fits u32"));
                        }
                    }
                    let mut tmp = Column::with_capacity(sc.data_type, data_sel.len());
                    sc.chunk.gather_with_blobs(&data_sel, &mut tmp, blobs)?;
                    let mut memo: std::collections::HashMap<(usize, usize), Value> =
                        std::collections::HashMap::new();
                    let mut lj = 0usize;
                    for &slot in sel {
                        if !self.is_valid(slot as usize) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            if sc.data_type == target {
                                out.push(&v);
                            } else {
                                push_coerced_bounded(&v, target, &mut memo, &mut sink, out)?;
                            }
                        }
                    }
                    return Ok(());
                }
                Err(_) if !has_child_subcol(subcols, norm) => {
                    let Some(res_chunk) = residual else {
                        for _ in sel {
                            out.push(&Value::Null);
                        }
                        return Ok(());
                    };
                    let mut data_sel = Vec::with_capacity(sel.len());
                    for &slot in sel {
                        let i = slot as usize;
                        if self.is_valid(i) {
                            data_sel.push(u32::try_from(self.data_index(i)).expect("fits u32"));
                        }
                    }
                    let mut tmp = Column::with_capacity(DataType::Json, data_sel.len());
                    res_chunk.gather_with_blobs(&data_sel, &mut tmp, blobs)?;
                    let mut memo: std::collections::HashMap<(usize, usize), Value> =
                        std::collections::HashMap::new();
                    let mut lj = 0usize;
                    for &slot in sel {
                        if !self.is_valid(slot as usize) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            push_extracted_bounded(&v, norm, target, &mut memo, &mut sink, out)?;
                        }
                    }
                    return Ok(());
                }
                // `norm` is a parent of one or more shredded subcolumns: fall through to full
                // canonical JSON reconstruction via `self.gather_with_blobs(...)`.
                Err(_) => {}
            }
        }
        let mut raw = Column::with_capacity(DataType::Json, sel.len());
        self.gather_with_blobs(sel, &mut raw, blobs)?;
        let mut memo: std::collections::HashMap<(usize, usize), Value> =
            std::collections::HashMap::new();
        for idx in 0..raw.len() {
            let v = raw.get(idx);
            push_extracted_bounded(&v, norm, target, &mut memo, &mut sink, out)?;
        }
        Ok(())
    }

    /// Evaluates an already-normalized typed JSON path range predicate over slots `r`, appending
    /// passing relative offsets (`i - r.start`) to `kept` and (when `out` is `Some`) appending the
    /// passing typed values to `out`. Returns the number of rows evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn select_json_subcolumn(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
        r: Range<usize>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_json_subcolumn_with_blobs(path, target, range, r, kept, out, None)
    }

    /// Like [`Self::select_json_subcolumn`], resolving out-of-row blobs through `blobs` when
    /// provided (`ADR-0089`).
    #[allow(clippy::too_many_arguments)]
    pub fn select_json_subcolumn_with_blobs(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
        r: Range<usize>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        if r.is_empty() {
            return Ok(0);
        }
        if !self.json_subcolumn_may_match(path, target, range) {
            return Ok(0);
        }
        let norm = path;
        if let Data::JsonShredded { subcols, .. } = &self.data
            && self.validity.is_none()
            && let Ok(idx) =
                subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes()))
        {
            let sc = &subcols[idx];
            if sc.data_type == target
                && let Some(lo_hi) = range.i64_bounds(target)
                && sc.chunk.selects_i64()
            {
                let mut sink = Column::empty(target);
                let out_col = out.unwrap_or(&mut sink);
                sc.chunk.select_i64(r.clone(), lo_hi, None, kept, out_col)?;
                return Ok(r.len() as u64);
            }
        }
        let mut col = Column::with_capacity(target, r.len());
        self.decode_json_subcolumn_with_blobs(norm, target, r.clone(), &mut col, blobs)?;
        let mut evaluated = 0u64;
        let mut out_opt = out;
        for idx in 0..col.len() {
            let v = col.get(idx);
            if v != Value::Null {
                evaluated += 1;
            }
            if range.matches(&v) {
                kept.push(idx);
                if let Some(o) = out_opt.as_deref_mut() {
                    o.push(&v);
                }
            }
        }
        Ok(evaluated)
    }

    /// Evaluates a typed JSON path range predicate on candidate slot positions `sel`, appending
    /// indices into `sel` (`0..sel.len()`) of passing candidates to `kept`.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn select_json_subcolumn_candidates(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
        sel: &[u32],
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_json_subcolumn_candidates_with_blobs(path, target, range, sel, kept, out, None)
    }

    /// Like [`Self::select_json_subcolumn_candidates`], resolving out-of-row blobs through `blobs`
    /// when provided (`ADR-0089`).
    #[allow(clippy::too_many_arguments)]
    pub fn select_json_subcolumn_candidates_with_blobs(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
        sel: &[u32],
        kept: &mut Vec<usize>,
        mut out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        if sel.is_empty() || !self.json_subcolumn_may_match(path, target, range) {
            return Ok(0);
        }
        let mut col = Column::with_capacity(target, sel.len());
        self.gather_json_subcolumn_with_blobs(path, target, sel, &mut col, blobs)?;
        let mut evaluated = 0u64;
        for idx in 0..col.len() {
            let v = col.get(idx);
            if v != Value::Null {
                evaluated += 1;
            }
            if range.matches(&v) {
                kept.push(idx);
                if let Some(o) = out.as_deref_mut() {
                    o.push(&v);
                }
            }
        }
        Ok(evaluated)
    }
}

const MAX_JSON_SUBCOL_MEMO_ENTRIES: usize = 1024;

#[inline]
fn value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::Text(s) => s.len(),
        Value::Json(j) => j.as_str().len(),
        Value::Bytes(b) => b.len(),
        Value::Array(a) => a.byte_len(),
        _ => 0,
    }
}

fn push_coerced_bounded(
    v: &Value,
    target: DataType,
    memo: &mut std::collections::HashMap<(usize, usize), Value>,
    sink: &mut crate::decode_sink::BoundedDecodeSink,
    out: &mut Column,
) -> Result<(), String> {
    let key = match v {
        Value::Text(s) => Some((s.as_ptr() as usize, s.len())),
        Value::Json(j) => Some((j.as_str().as_ptr() as usize, j.as_str().len())),
        Value::Bytes(b) => Some((b.as_ptr() as usize, b.len())),
        Value::Array(a) => Some((a.as_bytes().as_ptr() as usize, a.byte_len())),
        _ => None,
    };
    if let Some(k) = key
        && let Some(cached) = memo.get(&k)
    {
        out.push(cached);
        return Ok(());
    }
    let coerced = coerce_shredded_scalar(v, target);
    let bytes = value_heap_bytes(&coerced);
    if bytes > 0 {
        sink.charge(bytes)?;
    }
    if let Some(k) = key
        && memo.len() < MAX_JSON_SUBCOL_MEMO_ENTRIES
    {
        memo.insert(k, coerced.clone());
    }
    out.push(&coerced);
    Ok(())
}

fn push_extracted_bounded(
    v: &Value,
    norm: &str,
    target: DataType,
    memo: &mut std::collections::HashMap<(usize, usize), Value>,
    sink: &mut crate::decode_sink::BoundedDecodeSink,
    out: &mut Column,
) -> Result<(), String> {
    let Value::Json(j) = v else {
        out.push(&Value::Null);
        return Ok(());
    };
    let key = (j.as_str().as_ptr() as usize, j.as_str().len());
    if let Some(cached) = memo.get(&key) {
        out.push(cached);
        return Ok(());
    }
    let ext = json_extract_normalized_typed(j, norm, target).map_err(|e| format!("G12: {e}"))?;
    let bytes = value_heap_bytes(&ext);
    if bytes > 0 {
        sink.charge(bytes)?;
    }
    if memo.len() < MAX_JSON_SUBCOL_MEMO_ENTRIES {
        memo.insert(key, ext.clone());
    }
    out.push(&ext);
    Ok(())
}
