//! Typed range decoding, row gathering, dictionary-code decoding, and generic predicate selection
//! on [`ValueChunk`].

use std::ops::Range;
use std::sync::Arc;

use rizzdb_core::{Column, ColumnVec, DataType, F64, Value, ValueRange, reconstruct_json_row};

use crate::colblock::packed_len;

use super::for_pack::{ForHdr, unbias, unpack_block};
use super::fused::{FOR_BLOCK, i64_ok, rle_run_of, slice_at, text_value};
use super::{
    Checked, ChunkDict, Data, DictEntries, FusedCheck, ValueChunk, shredded_leaf_key_min_bytes,
};

/// Per-call memo table for `Data::DictText` decoding and predicate evaluation.
/// Uses an inline zero-allocation slot when `expected_slots <= 1`, a flat `Vec` when
/// `k <= 4 * expected_slots`, and a sparse `HashMap` otherwise so every dictionary code
/// referenced in a batch is decoded at most once without allocating an oversized dense table.
pub(super) enum DictMemo<T> {
    Single(Option<(usize, T)>),
    Dense(Vec<Option<T>>),
    Sparse(std::collections::HashMap<usize, T>),
}

impl<T> DictMemo<T> {
    pub(super) fn new(k: usize, expected_slots: usize) -> Self {
        if expected_slots <= 1 {
            Self::Single(None)
        } else if k <= expected_slots.saturating_mul(4) {
            Self::Dense(std::iter::repeat_with(|| None).take(k).collect())
        } else {
            Self::Sparse(std::collections::HashMap::with_capacity(
                expected_slots.min(k),
            ))
        }
    }

    pub(super) fn get_or_try_insert(
        &mut self,
        code: usize,
        decode: impl FnOnce() -> Result<T, String>,
    ) -> Result<&T, String> {
        match self {
            Self::Single(slot) => {
                if !matches!(slot, Some((c, _)) if *c == code) {
                    *slot = Some((code, decode()?));
                }
                Ok(&slot.as_ref().expect("populated").1)
            }
            Self::Dense(vec) => {
                if vec[code].is_none() {
                    vec[code] = Some(decode()?);
                }
                Ok(vec[code].as_ref().expect("populated"))
            }
            Self::Sparse(map) => match map.entry(code) {
                std::collections::hash_map::Entry::Occupied(e) => Ok(e.into_mut()),
                std::collections::hash_map::Entry::Vacant(e) => Ok(e.insert(decode()?)),
            },
        }
    }
}

impl ValueChunk {
    /// Appends slots `r` to `out`, typed, with validity. Every value is checked as it is
    /// decoded (V rules, a checked `base + delta`). With `fused`, the slice is folded into it in
    /// the same loop. A slice that does not start at the check's next expected slot abandons it.
    ///
    /// # Errors
    ///
    /// A V rule; a fold's F violation is reported by [`FusedCheck::finish`].
    ///
    /// # Panics
    ///
    /// If `r` is not within `0..len()`.
    pub fn decode_range(
        &self,
        r: Range<usize>,
        out: &mut Column,
        mut fused: Option<&mut FusedCheck>,
    ) -> Result<(), String> {
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        let folding = match fused.as_deref_mut() {
            Some(f) => f.begin(&r),
            None => false,
        };
        let end = r.end;
        // Mutate the column parts in place; debug builds verify the column before each return.
        let (data, validity) = out.raw_parts_mut();
        // A FOR slot without NULLs unpacks word-wise, one unaligned 8-byte load per value
        // instead of a loop over its bytes.
        if self.validity.is_none()
            && let (Data::For(h), ColumnVec::Int64(v)) = (&self.data, &mut *data)
        {
            let before = v.len();
            v.reserve(r.len());
            let base = h.base;
            let f = if folding { fused.as_deref_mut() } else { None };
            let result = self.unpack_for(h, r, f, |_, deltas| {
                v.extend(deltas.iter().map(|d| unbias(base.wrapping_add(*d))));
            });
            validity.extend(std::iter::repeat_n(true, v.len() - before));
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        // A BOOL or FLOAT slot without NULLs: its bits or bytes read in one loop, as the
        // values one by one (G12 a float, the fold of the extremes or of the two values).
        if self.validity.is_none() {
            let b = self.body();
            match (&self.data, &mut *data) {
                (Data::Bool(at), ColumnVec::Bool(v)) => {
                    let bits = &b[*at..];
                    let (mut any_true, mut any_false) = (false, false);
                    v.extend(r.clone().map(|i| {
                        let x = bits[i / 8] >> (i % 8) & 1 == 1;
                        any_true |= x;
                        any_false |= !x;
                        x
                    }));
                    validity.extend(std::iter::repeat_n(true, r.len()));
                    if folding && let Some(f) = fused {
                        f.any_true |= any_true;
                        f.any_false |= any_false;
                        f.folded(end, true);
                    }
                    out.debug_assert_parts();
                    return Ok(());
                }
                (Data::Int128(at), ColumnVec::Int128(v)) => {
                    let t = self.spec.data_type;
                    let (t_lo, t_hi) = t
                        .i128_range()
                        .ok_or_else(|| format!("G12: INT128 slot has non-I128 type {t:?}"))?;
                    let before = v.len();
                    let bytes = &b[at + 16 * r.start..at + 16 * r.end];
                    let mut extremes: Option<(i128, i128)> = None;
                    let mut result = Ok(());
                    v.reserve(r.len());
                    for word in bytes.as_chunks::<16>().0 {
                        let x = i128::from_le_bytes(*word);
                        if x < t_lo || x > t_hi {
                            result = Err(format!("G12: {x} is not a value of {t:?}"));
                            break;
                        }
                        extremes = Some(extremes.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))));
                        v.push(x);
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        if let Some((lo, hi)) = extremes {
                            f.i128_min = Some(f.i128_min.map_or(lo, |m| m.min(lo)));
                            f.i128_max = Some(f.i128_max.map_or(hi, |m| m.max(hi)));
                        }
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::Float(at), ColumnVec::Float64(v)) => {
                    let before = v.len();
                    let bytes = &b[at + 8 * r.start..at + 8 * r.end];
                    let mut extremes: Option<(F64, F64)> = None;
                    let mut result = Ok(());
                    v.reserve(r.len());
                    for word in bytes.as_chunks::<8>().0 {
                        let bits = u64::from_le_bytes(*word);
                        let x = F64::new(f64::from_bits(bits));
                        if x.get().to_bits() != bits {
                            result = Err("G12: float not canonical".to_owned());
                            break;
                        }
                        extremes = Some(extremes.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))));
                        v.push(x);
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        if let Some((lo, hi)) = extremes {
                            f.fmin = Some(f.fmin.map_or(lo, |m| m.min(lo)));
                            f.fmax = Some(f.fmax.map_or(hi, |m| m.max(hi)));
                        }
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::Delta2 { offsets, bytes }, ColumnVec::Int64(v)) => {
                    let before = v.len();
                    v.reserve(r.len());
                    let t = self.spec.data_type;
                    let (t_lo, t_hi) = t.i64_range().expect("Delta2 slot is I64");
                    let mut result = Ok(());
                    let (mut bmin, mut bmax) = (u64::MAX, 0u64);
                    let mut any = false;
                    let mut blk_buf = [0i64; super::ts_codecs::DELTA2_BLOCK];
                    if r.start < r.end {
                        let first_blk = r.start / super::ts_codecs::DELTA2_BLOCK;
                        let last_blk = (r.end - 1) / super::ts_codecs::DELTA2_BLOCK;
                        'blks: for blk in first_blk..=last_blk {
                            let blk_start = blk * super::ts_codecs::DELTA2_BLOCK;
                            let blk_len = super::ts_codecs::DELTA2_BLOCK.min(self.q - blk_start);
                            let slice = match super::ts_codecs::block_slice(
                                b, offsets, bytes, blk, "Delta2",
                            ) {
                                Ok(s) => s,
                                Err(e) => {
                                    result = Err(e);
                                    break;
                                }
                            };
                            if let Err(e) =
                                super::ts_codecs::decode_delta2_block(slice, blk_len, &mut blk_buf)
                            {
                                result = Err(e);
                                break;
                            }
                            let sub_lo = r.start.saturating_sub(blk_start);
                            let sub_hi = (r.end - blk_start).min(blk_len);
                            for &x in &blk_buf[sub_lo..sub_hi] {
                                if x < t_lo || x > t_hi {
                                    result = Err(format!("G12: {x} is not a value of {t:?}"));
                                    break 'blks;
                                }
                                let bx = super::for_pack::bias(x);
                                bmin = bmin.min(bx);
                                bmax = bmax.max(bx);
                                any = true;
                                v.push(x);
                            }
                        }
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        if any {
                            f.fold_raw(bmin);
                            f.fold_raw(bmax);
                        }
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::FloatXor { offsets, bytes }, ColumnVec::Float64(v)) => {
                    let before = v.len();
                    v.reserve(r.len());
                    let mut extremes: Option<(F64, F64)> = None;
                    let mut result = Ok(());
                    let mut blk_buf = [F64::new(0.0); super::ts_codecs::FLOAT_XOR_BLOCK];
                    if r.start < r.end {
                        let first_blk = r.start / super::ts_codecs::FLOAT_XOR_BLOCK;
                        let last_blk = (r.end - 1) / super::ts_codecs::FLOAT_XOR_BLOCK;
                        for blk in first_blk..=last_blk {
                            let blk_start = blk * super::ts_codecs::FLOAT_XOR_BLOCK;
                            let blk_len = super::ts_codecs::FLOAT_XOR_BLOCK.min(self.q - blk_start);
                            let slice = match super::ts_codecs::block_slice(
                                b, offsets, bytes, blk, "FloatXor",
                            ) {
                                Ok(s) => s,
                                Err(e) => {
                                    result = Err(e);
                                    break;
                                }
                            };
                            if let Err(e) = super::ts_codecs::decode_float_xor_block(
                                slice,
                                blk_len,
                                &mut blk_buf,
                            ) {
                                result = Err(e);
                                break;
                            }
                            let sub_lo = r.start.saturating_sub(blk_start);
                            let sub_hi = (r.end - blk_start).min(blk_len);
                            for &x in &blk_buf[sub_lo..sub_hi] {
                                extremes = Some(
                                    extremes.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))),
                                );
                                v.push(x);
                            }
                        }
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        if let Some((lo, hi)) = extremes {
                            f.fmin = Some(f.fmin.map_or(lo, |m| m.min(lo)));
                            f.fmax = Some(f.fmax.map_or(hi, |m| m.max(hi)));
                        }
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::RleI64 { runs, ends, values }, ColumnVec::Int64(v)) => {
                    let before = v.len();
                    v.reserve(r.len());
                    let t = self.spec.data_type;
                    let mut result = Ok(());
                    let mut pos = r.start;
                    if pos < r.end {
                        match rle_run_of(b, ends, *runs, pos) {
                            Ok(mut run) => {
                                while pos < r.end {
                                    if run >= *runs {
                                        result = Err("G7: RLE run out of bounds".to_owned());
                                        break;
                                    }
                                    let run_end = match ends.get(b, run, "RLE ends") {
                                        Ok(e) => e as usize,
                                        Err(e) => {
                                            result = Err(e);
                                            break;
                                        }
                                    };
                                    if run_end <= pos || run_end > self.q {
                                        result =
                                            Err("G7: RLE ends not strictly ascending".to_owned());
                                        break;
                                    }
                                    let raw = match values.get(b, run, "RLE values") {
                                        Ok(w) => w,
                                        Err(e) => {
                                            result = Err(e);
                                            break;
                                        }
                                    };
                                    let x = unbias(raw);
                                    if !i64_ok(t, x) {
                                        result = Err(format!("G12: {x} is not a value of {t:?}"));
                                        break;
                                    }
                                    let take = run_end.min(r.end) - pos;
                                    v.extend(std::iter::repeat_n(x, take));
                                    pos += take;
                                    run += 1;
                                }
                            }
                            Err(e) => result = Err(e),
                        }
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::RleBool { runs, ends, first }, ColumnVec::Bool(v)) => {
                    let before = v.len();
                    v.reserve(r.len());
                    let mut result = Ok(());
                    let mut pos = r.start;
                    if pos < r.end {
                        match rle_run_of(b, ends, *runs, pos) {
                            Ok(mut run) => {
                                while pos < r.end {
                                    if run >= *runs {
                                        result = Err("G7: RLE run out of bounds".to_owned());
                                        break;
                                    }
                                    let run_end = match ends.get(b, run, "RLE ends") {
                                        Ok(e) => e as usize,
                                        Err(e) => {
                                            result = Err(e);
                                            break;
                                        }
                                    };
                                    if run_end <= pos || run_end > self.q {
                                        result =
                                            Err("G7: RLE ends not strictly ascending".to_owned());
                                        break;
                                    }
                                    let val = *first ^ (run & 1 == 1);
                                    let take = run_end.min(r.end) - pos;
                                    v.extend(std::iter::repeat_n(val, take));
                                    pos += take;
                                    run += 1;
                                }
                            }
                            Err(e) => result = Err(e),
                        }
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                _ => {}
            }
        }
        if let Data::Fsst {
            table,
            offsets,
            bytes,
        } = &self.data
        {
            let b = self.body();
            let t = self.spec.data_type;
            let mut j = if r.start < self.puts {
                self.data_index(r.start)
            } else {
                self.q
            };
            let mut scratch = Vec::new();
            let mut decompressed_bytes: usize = 0;
            let mut result = Ok(());
            for i in r {
                if !self.is_valid(i) {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.nulls += 1;
                    }
                    validity.push(data.push_value(&Value::Null));
                    continue;
                }
                let step = slice_at(b, offsets, bytes, j, "FSST offsets").and_then(|raw| {
                    let dec = table.decompress_slice(raw, &mut scratch)?;
                    decompressed_bytes = decompressed_bytes.saturating_add(dec.len());
                    if decompressed_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                        return Err(format!(
                            "G9: FSST decompressed bytes {decompressed_bytes} exceed MAX_DECOMPRESSED_BYTES {}",
                            crate::lz4::MAX_DECOMPRESSED_BYTES
                        ));
                    }
                    text_value(t, dec)
                });
                match step {
                    Ok(val) => {
                        validity.push(data.push_value(&val));
                        j += 1;
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        if let Data::JsonShredded { subcols, residual } = &self.data {
            const TILE: usize = 1_024;
            let all_j_start = if r.start < self.puts {
                self.data_index(r.start)
            } else {
                self.q
            };
            let all_j_end = if r.end < self.puts {
                self.data_index(r.end)
            } else {
                self.q
            };
            let mut lower = (all_j_end - all_j_start).saturating_mul(2);
            for sc in subcols.iter() {
                let sc_non_nulls =
                    sc.chunk.data_index(all_j_end) - sc.chunk.data_index(all_j_start);
                let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                lower = lower.saturating_add(sc_non_nulls.saturating_mul(key_min));
            }
            if lower > crate::lz4::MAX_DECOMPRESSED_BYTES {
                return Err(format!(
                    "G12: JsonShredded reconstructed bytes exceed MAX_DECOMPRESSED_BYTES {}",
                    crate::lz4::MAX_DECOMPRESSED_BYTES
                ));
            }
            let mut sub_vals: Vec<(&str, Value)> = Vec::with_capacity(subcols.len());
            let mut min_total: usize = 0;
            let mut reconstructed_bytes: usize = 0;
            let mut result = Ok(());
            let mut tile_r_start = r.start;
            while tile_r_start < r.end && result.is_ok() {
                let tile_r_end = (tile_r_start + TILE).min(r.end);
                let j_start = if tile_r_start < self.puts {
                    self.data_index(tile_r_start)
                } else {
                    self.q
                };
                let j_end = if tile_r_end < self.puts {
                    self.data_index(tile_r_end)
                } else {
                    self.q
                };
                let dense_len = j_end - j_start;
                let mut decoded_subs: Vec<Column> = Vec::with_capacity(subcols.len());
                if dense_len > 0 {
                    for sc in subcols.iter() {
                        let mut c = Column::with_capacity(sc.data_type, dense_len);
                        if let Err(e) = sc.chunk.decode_range(j_start..j_end, &mut c, None) {
                            result = Err(e);
                            break;
                        }
                        decoded_subs.push(c);
                    }
                }
                let decoded_res = if result.is_ok() && dense_len > 0 {
                    match residual {
                        Some(res_chunk) => {
                            let mut c = Column::with_capacity(DataType::Json, dense_len);
                            match res_chunk.decode_range(j_start..j_end, &mut c, None) {
                                Ok(()) => Some(c),
                                Err(e) => {
                                    result = Err(e);
                                    None
                                }
                            }
                        }
                        None => None,
                    }
                } else {
                    None
                };
                if result.is_ok() && dense_len > 0 {
                    // O(tile * subs) lower-bound pre-check before reconstructing JSON strings in
                    // this tile: accounts for leaf key names, punctuation, and empty `{}` rows so
                    // amplification bombs fail fast with bounded intermediate memory.
                    min_total = min_total.saturating_add(dense_len.saturating_mul(2));
                    for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                        let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                        let val_bytes: usize = match col.data() {
                            ColumnVec::Text(v) => v
                                .iter()
                                .zip(col.validity().iter())
                                .filter(|&(_, valid)| *valid)
                                .map(|(s, _)| key_min + s.len())
                                .sum(),
                            _ => col
                                .validity()
                                .iter()
                                .filter(|&&valid| valid)
                                .count()
                                .saturating_mul(key_min),
                        };
                        min_total = min_total.saturating_add(val_bytes);
                    }
                    if let Some(rc) = &decoded_res
                        && let ColumnVec::Json(v) = rc.data()
                    {
                        let res_bytes: usize = v
                            .iter()
                            .zip(rc.validity().iter())
                            .filter(|&(_, valid)| *valid)
                            .map(|(j, _)| j.as_str().len().saturating_sub(2))
                            .sum();
                        min_total = min_total.saturating_add(res_bytes);
                    }
                    if min_total > crate::lz4::MAX_DECOMPRESSED_BYTES {
                        result = Err(format!(
                            "G12: JsonShredded reconstructed bytes exceed MAX_DECOMPRESSED_BYTES {}",
                            crate::lz4::MAX_DECOMPRESSED_BYTES
                        ));
                    }
                }
                if result.is_ok() {
                    let mut local_j = 0usize;
                    for i in tile_r_start..tile_r_end {
                        if !self.is_valid(i) {
                            if folding && let Some(f) = fused.as_deref_mut() {
                                f.nulls += 1;
                            }
                            validity.push(data.push_value(&Value::Null));
                            continue;
                        }
                        sub_vals.clear();
                        for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                            if col.validity()[local_j] {
                                sub_vals.push((sc.path.as_ref(), col.get(local_j)));
                            }
                        }
                        let res_v = decoded_res
                            .as_ref()
                            .filter(|c| c.validity()[local_j])
                            .map(|c| c.get(local_j));
                        let res_ref = match &res_v {
                            Some(Value::Json(rj)) => Some(rj),
                            _ => None,
                        };
                        match reconstruct_json_row(&sub_vals, res_ref)
                            .map_err(|e| format!("G12: JsonShredded: {e}"))
                        {
                            Ok(json) => {
                                reconstructed_bytes =
                                    reconstructed_bytes.saturating_add(json.as_str().len().max(1));
                                if reconstructed_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                                    result = Err(format!(
                                        "G12: JsonShredded reconstructed bytes exceed MAX_DECOMPRESSED_BYTES {}",
                                        crate::lz4::MAX_DECOMPRESSED_BYTES
                                    ));
                                    break;
                                }
                                validity.push(data.push_value(&Value::Json(json)));
                                local_j += 1;
                            }
                            Err(e) => {
                                result = Err(e);
                                break;
                            }
                        }
                    }
                }
                tile_r_start = tile_r_end;
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        let mut j = if r.start < self.puts {
            self.data_index(r.start)
        } else {
            self.q
        };
        // A DICT Text/Json/Bytes slot (plain or FSST): ALWAYS memoize decoded `Arc` values across
        // repeated codes (dense Vec when `k <= 4 * r.len()`, sparse HashMap otherwise) so a large
        // dictionary entry referenced by many rows can never amplify memory beyond the dictionary
        // itself, and bound cumulative decompressed dictionary bytes by `MAX_DECOMPRESSED_BYTES`.
        if let Data::DictText {
            k,
            fsst,
            offsets,
            bytes,
            width,
            codes,
            ..
        } = &self.data
        {
            let b = self.body();
            let t = self.spec.data_type;
            let mut memo = DictMemo::new(*k, r.len());
            let mut scratch = Vec::new();
            let mut decoded_bytes: usize = 0;
            validity.reserve(r.len());
            let mut result = Ok(());
            for i in r {
                if !self.is_valid(i) {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.nulls += 1;
                    }
                    validity.push(data.push_value(&Value::Null));
                    continue;
                }
                let code = match self.code(b, *codes, *width, j, *k) {
                    Ok(c) => c,
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                };
                if folding && let Some(f) = fused.as_deref_mut() {
                    f.fold_code(code);
                }
                let entry = memo.get_or_try_insert(code, || {
                    let raw = slice_at(b, offsets, bytes, code, "DICT offsets")?;
                    let slice = if let Some(table) = fsst {
                        table.decompress_slice(raw, &mut scratch)?
                    } else {
                        raw
                    };
                    decoded_bytes = decoded_bytes.saturating_add(slice.len());
                    if decoded_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                        return Err(format!(
                            "G9: DICT decompressed bytes {decoded_bytes} exceed MAX_DECOMPRESSED_BYTES {}",
                            crate::lz4::MAX_DECOMPRESSED_BYTES
                        ));
                    }
                    text_value(t, slice)
                });
                match entry {
                    Ok(val) => validity.push(data.push_value(val)),
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
                j += 1;
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        // A DICT Int64 slot over at least as many slots as entries: each entry used is decoded
        // and checked (G12) once, its value shared by the slots holding it.
        if let (
            Data::DictI64 {
                k,
                entries,
                width,
                codes,
            },
            ColumnVec::Int64(v),
        ) = (&self.data, &mut *data)
            && *k <= r.len()
        {
            let b = self.body();
            let t = self.spec.data_type;
            let mut memo: Vec<Option<i64>> = vec![None; *k];
            v.reserve(r.len());
            validity.reserve(r.len());
            let mut result = Ok(());
            for i in r {
                if !self.is_valid(i) {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.nulls += 1;
                    }
                    v.push(0); // a NULL slot's placeholder, as `ColumnVec::push_value`
                    validity.push(false);
                    continue;
                }
                let x = self.code(b, *codes, *width, j, *k).and_then(|code| {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.fold_code(code);
                    }
                    match memo[code] {
                        Some(x) => Ok(x),
                        None => {
                            let x = unbias(entries.get(b, code, "DICT entries")?);
                            if !i64_ok(t, x) {
                                return Err(format!("G12: {x} is not a value of {t:?}"));
                            }
                            memo[code] = Some(x);
                            Ok(x)
                        }
                    }
                });
                match x {
                    Ok(x) => {
                        v.push(x);
                        validity.push(true);
                        j += 1;
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        let mut result = Ok(());
        for i in r {
            let valid = self.is_valid(i);
            let f = if folding { fused.as_deref_mut() } else { None };
            if valid {
                if let Err(e) = self.push_value(j, data, validity, f) {
                    result = Err(e);
                    break;
                }
                j += 1;
            } else {
                if let Some(f) = f {
                    f.nulls += 1;
                }
                validity.push(data.push_value(&Value::Null));
            }
        }
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        out.debug_assert_parts();
        result
    }

    /// Unpacks the deltas of slots `r` of a FOR slot without NULLs, checks them (G7: no
    /// overflow; G12: the type's range), folds them into `fused` and hands them to `each` in
    /// runs: the first slot of the run and its deltas, every `base + delta` a value of the type.
    ///
    /// The deltas are unpacked 64 at a time by a routine of their width where their 8-byte
    /// windows lie inside the packed bytes, and a run is checked by its extreme deltas: the
    /// bias keeps the order of `i64`, so the extremes decide G7 and G12 for all of it, and they
    /// are what the fused check folds. A run that fails is read again value by value, so the
    /// violation is reported at its value, after the values before it.
    pub(super) fn unpack_for(
        &self,
        h: &ForHdr,
        r: Range<usize>,
        mut fused: Option<&mut FusedCheck>,
        mut each: impl FnMut(usize, &[u64]),
    ) -> Result<(), String> {
        let b = self.body();
        let t = self.spec.data_type;
        let (lo, hi) = t.i64_range().expect("a FOR slot is of an I64 type");
        let packed = h.packed(b);
        let w = usize::from(h.width);
        let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        // Values whose 8-byte window lies inside the packed bytes (the rest byte-wise).
        let wide = if w == 0 {
            self.puts
        } else if w > 56 || packed.len() < 8 {
            0
        } else {
            (packed.len().saturating_sub(8) * 8 / w + 1).min(self.puts)
        };
        let trusted = self.checked == Checked::Full && fused.is_none();
        let mut deltas = [0u64; FOR_BLOCK];
        let mut i = r.start;
        while i < r.end {
            // To a multiple of 8 slots (a whole byte of any width), then whole blocks.
            let n = if !i.is_multiple_of(8) {
                (8 - i % 8).min(r.end - i)
            } else {
                (r.end - i).min(FOR_BLOCK)
            };
            if i + n <= wide {
                if w == 0 {
                    deltas[..n].fill(0);
                } else if n == FOR_BLOCK {
                    unpack_block(&packed[i * w / 8..], w, &mut deltas);
                } else {
                    for (k, d) in deltas[..n].iter_mut().enumerate() {
                        let bit = (i + k) * w;
                        let o = bit / 8;
                        let word =
                            u64::from_le_bytes(packed[o..o + 8].try_into().expect("8 bytes"));
                        *d = (word >> (bit % 8)) & mask;
                    }
                }
                // A fully checked chunk's values are of the type and its sums do not
                // overflow (G7, G12 at its check): nothing to test or fold again.
                if trusted {
                    each(i, &deltas[..n]);
                    i += n;
                    continue;
                }
                let (mut min, mut max) = (u64::MAX, 0u64);
                for d in &deltas[..n] {
                    min = min.min(*d);
                    max = max.max(*d);
                }
                if let Some(top) = h.base.checked_add(max)
                    && unbias(h.base + min) >= lo
                    && unbias(top) <= hi
                {
                    if let Some(f) = fused.as_deref_mut() {
                        f.fold_raw(min);
                        f.fold_raw(max);
                    }
                    each(i, &deltas[..n]);
                    i += n;
                    continue;
                }
            }
            for i in i..i + n {
                let d = h.delta(b, i);
                let Some(raw) = h.base.checked_add(d) else {
                    return Err("G7: FOR: base + delta overflows".to_owned());
                };
                let x = unbias(raw);
                if x < lo || x > hi {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                if let Some(f) = fused.as_deref_mut() {
                    f.fold_raw(d);
                }
                each(i, &[d]);
            }
            i += n;
        }
        Ok(())
    }

    /// Appends the slots `sel` (strictly ascending) to `out`; each gathered value is checked.
    ///
    /// # Errors
    ///
    /// A V rule.
    ///
    /// # Panics
    ///
    /// If a slot is out of range.
    pub fn gather(&self, sel: &[u32], out: &mut Column) -> Result<(), String> {
        if let Data::DictText { k, .. } = &self.data {
            return self.gather_dict_text(sel, *k, out);
        }
        if self.validity.is_none()
            && let (Data::For(h), ColumnVec::Int64(_)) = (&self.data, out.data())
        {
            return self.gather_for(h, sel, out);
        }
        if let Data::JsonShredded { subcols, residual } = &self.data {
            const TILE: usize = 1_024;
            let dense_key_sum: usize = subcols
                .iter()
                .filter(|sc| sc.chunk.validity.is_none())
                .map(|sc| shredded_leaf_key_min_bytes(sc.path.as_ref()))
                .fold(2usize, usize::saturating_add);
            if sel.len().saturating_mul(dense_key_sum) > crate::lz4::MAX_DECOMPRESSED_BYTES {
                let non_null_sel = if self.validity.is_none() {
                    sel.len()
                } else {
                    sel.iter()
                        .filter(|&&slot| self.is_valid(slot as usize))
                        .count()
                };
                if non_null_sel.saturating_mul(dense_key_sum) > crate::lz4::MAX_DECOMPRESSED_BYTES {
                    return Err(format!(
                        "G12: JsonShredded gathered bytes exceed MAX_DECOMPRESSED_BYTES {}",
                        crate::lz4::MAX_DECOMPRESSED_BYTES
                    ));
                }
            }
            let (data, validity) = out.raw_parts_mut();
            let mut data_sel = Vec::with_capacity(sel.len().min(TILE));
            let mut sub_vals: Vec<(&str, Value)> = Vec::with_capacity(subcols.len());
            let mut min_total: usize = 0;
            let mut reconstructed_bytes: usize = 0;
            let mut result = Ok(());
            for sel_tile in sel.chunks(TILE) {
                data_sel.clear();
                for &slot in sel_tile {
                    let i = slot as usize;
                    if self.is_valid(i) {
                        data_sel.push(u32::try_from(self.data_index(i)).expect("fits u32"));
                    }
                }
                let mut decoded_subs: Vec<Column> = Vec::with_capacity(subcols.len());
                if !data_sel.is_empty() {
                    for sc in subcols.iter() {
                        let mut c = Column::with_capacity(sc.data_type, data_sel.len());
                        if let Err(e) = sc.chunk.gather(&data_sel, &mut c) {
                            result = Err(e);
                            break;
                        }
                        decoded_subs.push(c);
                    }
                }
                if result.is_err() {
                    break;
                }
                let decoded_res = if !data_sel.is_empty() {
                    match residual {
                        Some(res_chunk) => {
                            let mut c = Column::with_capacity(DataType::Json, data_sel.len());
                            match res_chunk.gather(&data_sel, &mut c) {
                                Ok(()) => Some(c),
                                Err(e) => {
                                    result = Err(e);
                                    None
                                }
                            }
                        }
                        None => None,
                    }
                } else {
                    None
                };
                if result.is_err() {
                    break;
                }
                if !data_sel.is_empty() {
                    min_total = min_total.saturating_add(data_sel.len().saturating_mul(2));
                    for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                        let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                        let val_bytes: usize = match col.data() {
                            ColumnVec::Text(v) => v
                                .iter()
                                .zip(col.validity().iter())
                                .filter(|&(_, valid)| *valid)
                                .map(|(s, _)| key_min + s.len())
                                .sum(),
                            _ => col
                                .validity()
                                .iter()
                                .filter(|&&valid| valid)
                                .count()
                                .saturating_mul(key_min),
                        };
                        min_total = min_total.saturating_add(val_bytes);
                    }
                    if let Some(rc) = &decoded_res
                        && let ColumnVec::Json(v) = rc.data()
                    {
                        let res_bytes: usize = v
                            .iter()
                            .zip(rc.validity().iter())
                            .filter(|&(_, valid)| *valid)
                            .map(|(j, _)| j.as_str().len().saturating_sub(2))
                            .sum();
                        min_total = min_total.saturating_add(res_bytes);
                    }
                    if min_total > crate::lz4::MAX_DECOMPRESSED_BYTES {
                        result = Err(format!(
                            "G12: JsonShredded gathered bytes exceed MAX_DECOMPRESSED_BYTES {}",
                            crate::lz4::MAX_DECOMPRESSED_BYTES
                        ));
                        break;
                    }
                }
                let mut local_j = 0usize;
                for &slot in sel_tile {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        validity.push(data.push_value(&Value::Null));
                        continue;
                    }
                    sub_vals.clear();
                    for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                        if col.validity()[local_j] {
                            sub_vals.push((sc.path.as_ref(), col.get(local_j)));
                        }
                    }
                    let res_v = decoded_res
                        .as_ref()
                        .filter(|c| c.validity()[local_j])
                        .map(|c| c.get(local_j));
                    let res_ref = match &res_v {
                        Some(Value::Json(rj)) => Some(rj),
                        _ => None,
                    };
                    match reconstruct_json_row(&sub_vals, res_ref)
                        .map_err(|e| format!("G12: JsonShredded: {e}"))
                    {
                        Ok(json) => {
                            reconstructed_bytes =
                                reconstructed_bytes.saturating_add(json.as_str().len().max(1));
                            if reconstructed_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                                result = Err(format!(
                                    "G12: JsonShredded gathered bytes exceed MAX_DECOMPRESSED_BYTES {}",
                                    crate::lz4::MAX_DECOMPRESSED_BYTES
                                ));
                                break;
                            }
                            validity.push(data.push_value(&Value::Json(json)));
                            local_j += 1;
                        }
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                if result.is_err() {
                    break;
                }
            }
            out.debug_assert_parts();
            return result;
        }
        let check_expansion = matches!(&self.data, Data::Fsst { .. } | Data::Plain { .. });
        // Mutate the column parts in place; debug builds verify the column before the return.
        let (data, validity) = out.raw_parts_mut();
        let mut expanded_bytes: usize = 0;
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            if self.is_valid(i) {
                if check_expansion {
                    match self.get(i) {
                        Ok(val) => {
                            let bytes = match &val {
                                Value::Json(j) => j.as_str().len().max(1),
                                Value::Text(s) => s.len().max(1),
                                Value::Bytes(b) => b.len().max(1),
                                _ => 8,
                            };
                            expanded_bytes = expanded_bytes.saturating_add(bytes);
                            if expanded_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                                result = Err(format!(
                                    "G12: gathered expanded bytes exceed MAX_DECOMPRESSED_BYTES {}",
                                    crate::lz4::MAX_DECOMPRESSED_BYTES
                                ));
                                break;
                            }
                            validity.push(data.push_value(&val));
                        }
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                } else if let Err(e) = self.push_value(self.data_index(i), data, validity, None) {
                    result = Err(e);
                    break;
                }
            } else {
                validity.push(data.push_value(&Value::Null));
            }
        }
        out.debug_assert_parts();
        result
    }

    /// [`ValueChunk::gather`] of a FOR chunk without NULLs: each slot's delta read word-wise
    /// (item A10's unpack) and checked as [`ValueChunk::decode_range`] checks it (G7, G12).
    fn gather_for(&self, h: &ForHdr, sel: &[u32], out: &mut Column) -> Result<(), String> {
        let b = self.body();
        let t = self.spec.data_type;
        let (lo, hi) = t.i64_range().expect("a FOR slot is of an I64 type");
        let packed = h.packed(b);
        let w = usize::from(h.width);
        let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        let wide = if w == 0 || w > 56 || packed.len() < 8 {
            0
        } else {
            (packed.len().saturating_sub(8) * 8 / w + 1).min(self.puts)
        };
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Int64(v) = data else {
            unreachable!("an Int64 column")
        };
        v.reserve(sel.len());
        let before = v.len();
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            assert!(i < self.puts, "slot {i} of {}", self.puts);
            let d = if i < wide {
                let bit = i * w;
                let o = bit / 8;
                let word = u64::from_le_bytes(packed[o..o + 8].try_into().expect("8 bytes"));
                (word >> (bit % 8)) & mask
            } else {
                h.delta(b, i)
            };
            let Some(raw) = h.base.checked_add(d) else {
                result = Err("G7: FOR: base + delta overflows".to_owned());
                break;
            };
            let x = unbias(raw);
            if x < lo || x > hi {
                result = Err(format!("G12: {x} is not a value of {t:?}"));
                break;
            }
            v.push(x);
        }
        validity.extend(std::iter::repeat_n(true, v.len() - before));
        out.debug_assert_parts();
        result
    }

    /// The entries of the dictionary [`ValueChunk::text_dict`] would read: `None` for a chunk
    /// that is not a DICT chunk of a `Text` slot.
    #[must_use]
    pub fn text_dict_entries(&self) -> Option<usize> {
        match &self.data {
            Data::DictText { k, .. } if self.spec.data_type == DataType::Text => Some(*k),
            _ => None,
        }
    }

    /// The chunk's dictionary for batches of codes: `Some` for a DICT chunk of a `Text` slot
    /// whose entries are valid text (G9, G12) in strictly ascending order (G8). Any other
    /// chunk, and one whose entries break the order (the per-value paths and the full check
    /// report it), gives `None`.
    ///
    /// # Errors
    ///
    /// G9 or G12 of an entry.
    pub fn text_dict(&self) -> Result<Option<ChunkDict>, String> {
        self.text_dict_after(None)
    }

    /// [`ValueChunk::text_dict`], taking the entries of `last` when this chunk's dictionary
    /// bytes equal the bytes those were read from (the same offsets and the same text, so
    /// the same entries under the same rules): batches of both chunks then hold one
    /// dictionary, and nothing is built.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::text_dict`].
    pub fn text_dict_after(&self, last: Option<&DictEntries>) -> Result<Option<ChunkDict>, String> {
        let Data::DictText {
            k,
            fsst,
            dict_region_start,
            offsets,
            bytes,
            ..
        } = &self.data
        else {
            return Ok(None);
        };
        if self.spec.data_type != DataType::Text {
            return Ok(None);
        }
        let b = self.body();
        // The dictionary bytes (optional FSST table, offsets FOR header + packed values, and payload).
        let region = &b[*dict_region_start..bytes.end];
        if let Some(last) = last
            && last.entries.len() == *k
            && *last.region == *region
        {
            return Ok(Some(ChunkDict {
                chunk: self.bytes.clone(),
                entries: last.entries.clone(),
                region: last.region.clone(),
            }));
        }
        let mut entries: Vec<Arc<str>> = Vec::with_capacity(*k);
        let mut scratch = Vec::new();
        let mut decoded_bytes: usize = 0;
        for c in 0..*k {
            let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
            let s = if let Some(table) = fsst {
                let dec = table.decompress_slice(raw, &mut scratch)?;
                std::str::from_utf8(dec).map_err(|_| "G12: invalid UTF-8".to_owned())?
            } else {
                std::str::from_utf8(raw).map_err(|_| "G12: invalid UTF-8".to_owned())?
            };
            decoded_bytes = decoded_bytes.saturating_add(s.len());
            if decoded_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                return Err(format!(
                    "G9: DICT decompressed bytes {decoded_bytes} exceed MAX_DECOMPRESSED_BYTES {}",
                    crate::lz4::MAX_DECOMPRESSED_BYTES
                ));
            }
            if entries.last().is_some_and(|last| last.as_ref() >= s) {
                return Ok(None);
            }
            entries.push(Arc::from(s));
        }
        Ok(Some(ChunkDict {
            chunk: self.bytes.clone(),
            entries: entries.into(),
            region: region.into(),
        }))
    }

    /// Whether `out` holds exactly `dict` and `dict` is this chunk's: the condition of the
    /// code paths.
    pub(super) fn codes_into(&self, dict: &ChunkDict, out: &Column) -> bool {
        Arc::ptr_eq(&dict.chunk, &self.bytes)
            && matches!(out.data(), ColumnVec::Dict(d)
                if Arc::ptr_eq(&d.dict, &dict.entries) && d.extra().is_empty())
    }

    /// [`ValueChunk::decode_range`] into a column of `dict`'s codes: when `out` holds `dict`
    /// (this chunk's, [`ValueChunk::text_dict`]), the slots' codes are copied and no value is
    /// built; the fused check folds the codes as the per-value decode does. Otherwise it is
    /// `decode_range`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::decode_range`].
    ///
    /// # Panics
    ///
    /// As [`ValueChunk::decode_range`].
    pub fn decode_codes(
        &self,
        r: Range<usize>,
        dict: &ChunkDict,
        out: &mut Column,
        mut fused: Option<&mut FusedCheck>,
    ) -> Result<(), String> {
        if !self.codes_into(dict, out) {
            return self.decode_range(r, out, fused);
        }
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let folding = match fused.as_deref_mut() {
            Some(f) => f.begin(&r),
            None => false,
        };
        let end = r.end;
        let b = self.body();
        let mut j = if r.start < self.puts {
            self.data_index(r.start)
        } else {
            self.q
        };
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        d.codes.reserve(r.len());
        validity.reserve(r.len());
        let mut result = Ok(());
        // A chunk without NULLs (slot = code index): whole blocks of codes at once, each
        // checked by its greatest code; a block that fails goes slot by slot for the error.
        let w = usize::from(*width);
        let packed = &b[*codes..*codes + packed_len(self.q, *width)];
        let blocks = self.q == self.puts && (1..=32).contains(&w);
        let mut block = [0u64; FOR_BLOCK];
        let mut i = r.start;
        while i < end {
            if blocks
                && i.is_multiple_of(8)
                && end - i >= FOR_BLOCK
                && (i * w + (FOR_BLOCK - 1) * w) / 8 + 8 <= packed.len()
            {
                unpack_block(&packed[i * w / 8..], w, &mut block);
                let (mut min, mut max) = (u64::MAX, 0u64);
                for c in &block {
                    min = min.min(*c);
                    max = max.max(*c);
                }
                if max < *k as u64 {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        for c in &block {
                            f.used[(*c / 64) as usize] |= 1 << (*c % 64);
                        }
                        f.fold_raw(min);
                        f.fold_raw(max);
                    }
                    d.codes.extend(block.iter().map(|c| *c as u32));
                    validity.resize(validity.len() + FOR_BLOCK, true);
                    i += FOR_BLOCK;
                    j += FOR_BLOCK;
                    continue;
                }
            }
            let slot = i;
            i += 1;
            if !self.is_valid(slot) {
                if folding && let Some(f) = fused.as_deref_mut() {
                    f.nulls += 1;
                }
                d.codes.push(0); // a NULL slot's placeholder, as `ColumnVec::push_value`
                validity.push(false);
                continue;
            }
            match self.code(b, *codes, *width, j, *k) {
                Ok(code) => {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.fold_code(code);
                    }
                    d.codes
                        .push(u32::try_from(code).expect("dictionary codes fit in u32"));
                    validity.push(true);
                    j += 1;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        out.debug_assert_parts();
        result
    }

    /// [`ValueChunk::gather`] into a column of `dict`'s codes, under the condition of
    /// [`ValueChunk::decode_codes`]; otherwise it is `gather`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::gather`].
    ///
    /// # Panics
    ///
    /// As [`ValueChunk::gather`].
    pub fn gather_codes(
        &self,
        sel: &[u32],
        dict: &ChunkDict,
        out: &mut Column,
    ) -> Result<(), String> {
        if !self.codes_into(dict, out) {
            return self.gather(sel, out);
        }
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let b = self.body();
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            if !self.is_valid(i) {
                d.codes.push(0);
                validity.push(false);
                continue;
            }
            match self.code(b, *codes, *width, self.data_index(i), *k) {
                Ok(code) => {
                    d.codes
                        .push(u32::try_from(code).expect("dictionary codes fit in u32"));
                    validity.push(true);
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        out.debug_assert_parts();
        result
    }

    /// [`ValueChunk::gather`] of a DICT Text chunk: always memoizes decoded `Arc` values across
    /// repeated codes (dense Vec when `k <= 4 * sel.len()`, sparse HashMap otherwise) so each
    /// entry used is decoded and checked (G9 and G12) at most once and shared across all rows.
    fn gather_dict_text(&self, sel: &[u32], k: usize, out: &mut Column) -> Result<(), String> {
        let Data::DictText {
            fsst,
            offsets,
            bytes,
            width,
            codes,
            ..
        } = &self.data
        else {
            unreachable!("a DICT Text chunk");
        };
        let b = self.body();
        let t = self.spec.data_type;
        let mut memo = DictMemo::new(k, sel.len());
        let mut scratch = Vec::new();
        let mut decoded_bytes: usize = 0;
        let (data, validity) = out.raw_parts_mut();
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            if !self.is_valid(i) {
                validity.push(data.push_value(&Value::Null));
                continue;
            }
            let code = match self.code(b, *codes, *width, self.data_index(i), k) {
                Ok(c) => c,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            let entry = memo.get_or_try_insert(code, || {
                let raw = slice_at(b, offsets, bytes, code, "DICT offsets")?;
                let slice = if let Some(table) = fsst {
                    table.decompress_slice(raw, &mut scratch)?
                } else {
                    raw
                };
                decoded_bytes = decoded_bytes.saturating_add(slice.len());
                if decoded_bytes > crate::lz4::MAX_DECOMPRESSED_BYTES {
                    return Err(format!(
                        "G9: DICT decompressed bytes {decoded_bytes} exceed MAX_DECOMPRESSED_BYTES {}",
                        crate::lz4::MAX_DECOMPRESSED_BYTES
                    ));
                }
                text_value(t, slice)
            });
            match entry {
                Ok(v) => validity.push(data.push_value(v)),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        out.debug_assert_parts();
        result
    }

    /// Appends to `sel` the slots of `within` whose value `range` matches (NULL never matches).
    /// Item A3 evaluates per decoded value (per-entry DICT and per-run RLE: items A7 and A8);
    /// returns the number of `ValueRange::matches` evaluations. Values are checked as in
    /// `decode_range`; with `fused`, the slice is folded into it (R3-M1).
    ///
    /// # Errors
    ///
    /// A V rule.
    ///
    /// # Panics
    ///
    /// If `within` is not within `0..len()`.
    pub fn select(
        &self,
        range: &ValueRange,
        within: Range<usize>,
        sel: &mut Vec<u32>,
        fused: Option<&mut FusedCheck>,
    ) -> Result<u64, String> {
        let mut col = Column::with_capacity(self.spec.data_type, within.len());
        let start = within.start;
        self.decode_range(within, &mut col, fused)?;
        let mut evaluations = 0;
        for i in 0..col.len() {
            if !col.validity()[i] {
                continue;
            }
            evaluations += 1;
            if range.matches(&col.get(i)) {
                sel.push(u32::try_from(start + i).expect("slot fits u32"));
            }
        }
        Ok(evaluations)
    }
}
