//! Shredded JSON subcolumn zone pruning, decoding, gathering, and selection (`ADR-0049`).

use std::ops::Range;

use rizzdb_core::{
    Column, DataType, Value, ValueRange, coerce_shredded_scalar, json_extract_typed,
};

use super::{Data, ValueChunk};

impl ValueChunk {
    /// Whether a JSON path predicate (`path`, `target`, `range`) may match at least one put in
    /// this JSON chunk using shredded subcolumn zone maps (ADR-0049).
    ///
    /// Returns `false` when `self` is [`super::Encoding::JsonShredded`] and either:
    /// - `path` is a shredded subcolumn whose [`super::Zone`] excludes `range` (or whose scalar type
    ///   cannot produce a non-NULL value of `target`), or
    /// - `path` is absent from `subcols` and `residual` is empty (guaranteed `NULL` in all rows).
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
        let norm = path.strip_prefix("$.").unwrap_or(path);
        match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
            Ok(idx) => {
                let sc = &subcols[idx];
                if sc.data_type == target {
                    sc.zone.may_match(range)
                } else if (sc.data_type == DataType::Int64 && target == DataType::Float64)
                    || target == DataType::Text
                {
                    sc.zone.min.is_some() || range.matches(&Value::Null)
                } else {
                    range.matches(&Value::Null)
                }
            }
            Err(_) => {
                if residual.is_none() {
                    range.matches(&Value::Null)
                } else {
                    true
                }
            }
        }
    }

    /// Appends the typed scalar extracted from `path` for slots `r` into `out` (`out.data_type()
    /// == target`), reading only the matching shredded subcolumn when `self` is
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
    ) -> Result<(), String> {
        assert_eq!(self.spec.data_type, DataType::Json);
        assert_eq!(out.data_type(), target);
        if r.is_empty() {
            return Ok(());
        }
        let norm = path.strip_prefix("$.").unwrap_or(path);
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
                        return sc.chunk.decode_range(r, out, None);
                    }
                    let mut tmp = Column::with_capacity(sc.data_type, j_end - j_start);
                    sc.chunk.decode_range(j_start..j_end, &mut tmp, None)?;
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
                                out.push(&coerce_shredded_scalar(&v, target));
                            }
                        }
                    }
                    return Ok(());
                }
                Err(_) => {
                    let Some(res_chunk) = residual else {
                        for _ in r {
                            out.push(&Value::Null);
                        }
                        return Ok(());
                    };
                    let mut tmp = Column::with_capacity(DataType::Json, j_end - j_start);
                    res_chunk.decode_range(j_start..j_end, &mut tmp, None)?;
                    let mut lj = 0usize;
                    for i in r {
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            match v {
                                Value::Json(j) => {
                                    let ext = json_extract_typed(&j, norm, target)
                                        .map_err(|e| format!("G12: {e}"))?;
                                    out.push(&ext);
                                }
                                _ => out.push(&Value::Null),
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
        let mut raw = Column::with_capacity(DataType::Json, r.len());
        self.decode_range(r, &mut raw, None)?;
        for idx in 0..raw.len() {
            match raw.get(idx) {
                Value::Json(j) => {
                    let ext =
                        json_extract_typed(&j, norm, target).map_err(|e| format!("G12: {e}"))?;
                    out.push(&ext);
                }
                _ => out.push(&Value::Null),
            }
        }
        Ok(())
    }

    /// Appends the typed scalar extracted from `path` for candidate slots `sel` into `out`
    /// (`out.data_type() == target`), reading only the matching shredded subcolumn when `self` is
    /// [`super::Encoding::JsonShredded`] (ADR-0049).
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
    ) -> Result<(), String> {
        assert_eq!(self.spec.data_type, DataType::Json);
        assert_eq!(out.data_type(), target);
        if sel.is_empty() {
            return Ok(());
        }
        let norm = path.strip_prefix("$.").unwrap_or(path);
        if let Data::JsonShredded { subcols, residual } = &self.data {
            match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
                Ok(idx) => {
                    let sc = &subcols[idx];
                    if self.validity.is_none() && sc.data_type == target {
                        return sc.chunk.gather(sel, out);
                    }
                    for &slot in sel {
                        let i = slot as usize;
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = sc.chunk.get(self.data_index(i))?;
                            if sc.data_type == target {
                                out.push(&v);
                            } else {
                                out.push(&coerce_shredded_scalar(&v, target));
                            }
                        }
                    }
                    return Ok(());
                }
                Err(_) => {
                    let Some(res_chunk) = residual else {
                        for _ in sel {
                            out.push(&Value::Null);
                        }
                        return Ok(());
                    };
                    for &slot in sel {
                        let i = slot as usize;
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            match res_chunk.get(self.data_index(i))? {
                                Value::Json(j) => {
                                    let ext = json_extract_typed(&j, norm, target)
                                        .map_err(|e| format!("G12: {e}"))?;
                                    out.push(&ext);
                                }
                                _ => out.push(&Value::Null),
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
        for &slot in sel {
            match self.get(slot as usize)? {
                Value::Json(j) => {
                    let ext =
                        json_extract_typed(&j, norm, target).map_err(|e| format!("G12: {e}"))?;
                    out.push(&ext);
                }
                _ => out.push(&Value::Null),
            }
        }
        Ok(())
    }

    /// Evaluates a typed JSON path range predicate over slots `r`, appending passing relative
    /// offsets (`i - r.start`) to `kept` and (when `out` is `Some`) appending the passing typed
    /// values to `out`. Returns the number of rows evaluated.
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
    ) -> Result<u64, String> {
        if r.is_empty() {
            return Ok(0);
        }
        if !self.json_subcolumn_may_match(path, target, range) {
            return Ok(0);
        }
        let norm = path.strip_prefix("$.").unwrap_or(path);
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
        self.decode_json_subcolumn(norm, target, r.clone(), &mut col)?;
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
        mut out: Option<&mut Column>,
    ) -> Result<u64, String> {
        if sel.is_empty() || !self.json_subcolumn_may_match(path, target, range) {
            return Ok(0);
        }
        let mut col = Column::with_capacity(target, sel.len());
        self.gather_json_subcolumn(path, target, sel, &mut col)?;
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
