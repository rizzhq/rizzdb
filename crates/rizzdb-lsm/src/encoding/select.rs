//! Typed `I64` and `Text` predicate pushdown on [`ValueChunk`].

use std::ops::Range;
use std::sync::Arc;

use rizzdb_core::{Column, ColumnVec, DataType, Physical, TextFilter, Value, ValueRange};

use crate::colblock::{packed_len, unpack_one};

use super::decode::DictMemo;
use super::error::ColumnDecodeError;
use super::for_pack::{bias, unbias, unpack_block};
use super::fused::{FOR_BLOCK, for_each_offset, for_each_offset_range, slice_at};
use super::{Checked, ChunkDict, Data, FusedCheck, ValueChunk};

/// Borrowed text predicate evaluated directly over stored column bytes without allocating
/// `Arc<str>` for non-matching rows.
#[derive(Clone, Copy)]
enum TextPred<'a> {
    Like(&'a TextFilter),
    Range(&'a ValueRange),
}

impl<'a> TextPred<'a> {
    #[inline]
    fn matches_str(self, s: &str) -> bool {
        match self {
            Self::Like(f) => f.matches_str(s),
            Self::Range(r) => r.matches_physical(DataType::Text, Physical::Text(s)),
        }
    }

    #[inline]
    fn single_substring(self) -> Option<(&'a [u8], bool)> {
        match self {
            Self::Like(f) => f.single_substring(),
            Self::Range(_) => None,
        }
    }

    #[inline]
    fn is_exact_empty(self) -> bool {
        match self {
            Self::Range(r) => matches!(
                (&r.lower, &r.upper),
                (
                    std::ops::Bound::Included(Value::Text(lo)),
                    std::ops::Bound::Included(Value::Text(hi)),
                ) if lo.is_empty() && hi.is_empty()
            ),
            Self::Like(_) => false,
        }
    }
}

impl ValueChunk {
    /// Whether [`ValueChunk::select_i64`] reads this chunk: a FOR or Delta2 integer slot
    /// (`I16`, `I32`, or `I64`) without NULLs.
    pub fn selects_i64(&self) -> bool {
        matches!(
            self.spec.data_type.physical(),
            rizzdb_core::PhysicalType::I16
                | rizzdb_core::PhysicalType::I32
                | rizzdb_core::PhysicalType::I64
        ) && self.validity.is_none()
            && matches!(self.data, Data::For(_) | Data::Delta2 { .. })
    }

    /// Whether this chunk is a non-dictionary `Text` slot (`Plain` or `Fsst`) where evaluating
    /// a `ValueRange` directly over stored bytes avoids allocating `Arc<str>` for non-matching rows.
    pub fn is_raw_text(&self) -> bool {
        self.spec.data_type == DataType::Text
            && matches!(self.data, Data::Plain { .. } | Data::Fsst { .. })
    }

    #[allow(clippy::too_many_arguments)]
    fn select_int<T: super::decode_int::IntOut>(
        &self,
        chunk_data: &Data,
        r: Range<usize>,
        (lo, hi): (i64, i64),
        mut fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        v: &mut Vec<T>,
        validity: &mut Vec<bool>,
    ) -> Result<(), ColumnDecodeError> {
        let folding = match fused.as_deref_mut() {
            Some(f) => f.begin(&r),
            None => false,
        };
        let (start, end) = (r.start, r.end);
        let before = v.len();
        let f = if folding { fused.as_deref_mut() } else { None };
        let result = match chunk_data {
            Data::For(h) => {
                // The bounds in the code domain: `blo ≤ base + d ≤ bhi` on the biased values.
                let (blo, bhi) = (bias(lo), bias(hi));
                let dlo = blo.saturating_sub(h.base);
                match bhi.checked_sub(h.base) {
                    // `dlo ≤ dhi` iff `lo ≤ hi` (the bias preserves order).
                    Some(dhi) if dlo <= dhi => {
                        let span = dhi - dlo;
                        // Without a branch per value: each value is written past the kept ones,
                        // and the count grows by whether it passed.
                        let base = h.base;
                        let (k0, v0) = (kept.len(), v.len());
                        kept.resize(kept.len() + r.len(), 0);
                        v.resize(v.len() + r.len(), T::default());
                        let mut m = 0;
                        let result = self.unpack_for(h, r, f, |i, deltas| {
                            for (k, d) in deltas.iter().enumerate() {
                                kept[k0 + m] = i + k - start;
                                v[v0 + m] = T::from_checked_i64(unbias(base.wrapping_add(*d)));
                                m += usize::from(d.wrapping_sub(dlo) <= span);
                            }
                        });
                        kept.truncate(k0 + m);
                        v.truncate(v0 + m);
                        result
                    }
                    // No value of the chunk passes: still checked and folded.
                    _ => self.unpack_for(h, r, f, |_, _| {}),
                }
            }
            Data::Delta2 { offsets, bytes } => {
                let b = self.body();
                let t = self.spec.data_type;
                let (t_lo, t_hi) = t.i64_range().expect("Delta2 slot is integer");
                let (k0, v0) = (kept.len(), v.len());
                kept.resize(kept.len() + r.len(), 0);
                v.resize(v.len() + r.len(), T::default());
                let mut m = 0usize;
                let mut f = f;
                let mut blk_buf = [0i64; super::ts_codecs::DELTA2_BLOCK];
                let mut res: Result<(), ColumnDecodeError> = Ok(());
                if start < end {
                    let first_blk = start / super::ts_codecs::DELTA2_BLOCK;
                    let last_blk = (end - 1) / super::ts_codecs::DELTA2_BLOCK;
                    'blks: for blk in first_blk..=last_blk {
                        let blk_start = blk * super::ts_codecs::DELTA2_BLOCK;
                        let blk_len = super::ts_codecs::DELTA2_BLOCK.min(self.q - blk_start);
                        let slice =
                            match super::ts_codecs::block_slice(b, offsets, bytes, blk, "Delta2") {
                                Ok(s) => s,
                                Err(e) => {
                                    res = Err(e.into());
                                    break;
                                }
                            };
                        if let Err(e) =
                            super::ts_codecs::decode_delta2_block(slice, blk_len, &mut blk_buf)
                        {
                            res = Err(e.into());
                            break;
                        }
                        let sub_lo = start.saturating_sub(blk_start);
                        let sub_hi = (end - blk_start).min(blk_len);
                        let (mut bmin, mut bmax) = (u64::MAX, 0u64);
                        for (idx, &x) in blk_buf[sub_lo..sub_hi].iter().enumerate() {
                            if x < t_lo || x > t_hi {
                                res = Err(ColumnDecodeError::IntOutOfRange {
                                    value: x,
                                    data_type: t,
                                });
                                break 'blks;
                            }
                            let bx = bias(x);
                            bmin = bmin.min(bx);
                            bmax = bmax.max(bx);
                            kept[k0 + m] = (blk_start + sub_lo + idx) - start;
                            v[v0 + m] = T::from_checked_i64(x);
                            m += usize::from(x >= lo && x <= hi);
                        }
                        if let Some(fc) = f.as_deref_mut() {
                            fc.fold_raw(bmin);
                            fc.fold_raw(bmax);
                        }
                    }
                }
                kept.truncate(k0 + m);
                v.truncate(v0 + m);
                res
            }
            _ => unreachable!("checked by selects_i64"),
        };
        validity.extend(std::iter::repeat_n(true, v.len() - before));
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        result
    }

    /// Code-domain / block-wise filter: over slots `r` of a FOR or Delta2 integer slot without
    /// NULLs ([`ValueChunk::selects_i64`]), appends to `kept` the offset `i − r.start` of every
    /// slot whose value lies in `lo..=hi`, and the value to `out`, in one pass with no
    /// intermediate decoded column. Every value is checked and folded into `fused`
    /// exactly as by [`ValueChunk::decode_range`].
    ///
    /// # Errors
    ///
    /// A V rule; a fold's F violation is reported by [`FusedCheck::finish`].
    ///
    /// # Panics
    ///
    /// If the chunk is not a FOR or Delta2 integer slot without NULLs, `out` is not an integer
    /// column, or `r` is not within `0..len()`.
    pub fn select_i64(
        &self,
        r: Range<usize>,
        (lo, hi): (i64, i64),
        fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: &mut Column,
    ) -> Result<(), ColumnDecodeError> {
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        // Mutate the column parts in place; debug builds verify the column before the return.
        let (data, validity) = out.raw_parts_mut();
        let Some(chunk_data) = self.selects_i64().then_some(&self.data) else {
            panic!("select_i64 of a FOR/Delta2 integer slot without NULLs")
        };
        let result = match data {
            ColumnVec::Int16(v) => {
                self.select_int(chunk_data, r, (lo, hi), fused, kept, v, validity)
            }
            ColumnVec::Int32(v) => {
                self.select_int(chunk_data, r, (lo, hi), fused, kept, v, validity)
            }
            ColumnVec::Int64(v) => {
                self.select_int(chunk_data, r, (lo, hi), fused, kept, v, validity)
            }
            _ => panic!("select_i64 of a FOR/Delta2 slot without NULLs into an integer column"),
        };
        out.debug_assert_parts();
        result
    }

    /// For a `DictText` chunk, evaluates `filter` once per dictionary entry and returns the
    /// per-entry pass mask (cached across slices of the same group). Returns `Ok(None)` for
    /// non-dictionary text chunks.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G9, G12).
    pub fn dict_text_matches(
        &self,
        filter: &TextFilter,
    ) -> Result<Option<Arc<[bool]>>, ColumnDecodeError> {
        self.dict_text_matches_pred(TextPred::Like(filter))
    }

    fn dict_text_matches_pred(
        &self,
        filter: TextPred<'_>,
    ) -> Result<Option<Arc<[bool]>>, ColumnDecodeError> {
        let Data::DictText {
            k,
            fsst,
            offsets,
            bytes,
            ..
        } = &self.data
        else {
            return Ok(None);
        };
        let b = self.body();
        let data_bytes = &b[bytes.clone()];
        let total = data_bytes.len() as u64;
        let mut entry_pass = Vec::with_capacity((*k).min(1 << 16));
        let mut lo = 0usize;
        if let Some(table) = fsst {
            let mut scratch = Vec::new();
            let mut sink =
                crate::decode_sink::BoundedDecodeSink::new("G9: DICT decompressed bytes");
            for_each_offset(b, offsets, |hi_u64| {
                if hi_u64 < lo as u64 || hi_u64 > total {
                    return Err(ColumnDecodeError::PlainOffsetRange {
                        what: "DICT offsets",
                        lo: lo as u64,
                        hi: hi_u64,
                        len: data_bytes.len(),
                    });
                }
                let hi = hi_u64 as usize;
                let dec = sink.decompress_fsst(table, &data_bytes[lo..hi], &mut scratch)?;
                let s = std::str::from_utf8(dec).map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                entry_pass.push(filter.matches_str(s));
                lo = hi;
                Ok(())
            })?;
        } else {
            let dict_str =
                std::str::from_utf8(data_bytes).map_err(|_| ColumnDecodeError::InvalidUtf8)?;
            for_each_offset(b, offsets, |hi_u64| {
                if hi_u64 < lo as u64 || hi_u64 > total {
                    return Err(ColumnDecodeError::PlainOffsetRange {
                        what: "DICT offsets",
                        lo: lo as u64,
                        hi: hi_u64,
                        len: data_bytes.len(),
                    });
                }
                let hi = hi_u64 as usize;
                if !dict_str.is_char_boundary(hi) {
                    return Err(ColumnDecodeError::InvalidUtf8);
                }
                entry_pass.push(filter.matches_str(&dict_str[lo..hi]));
                lo = hi;
                Ok(())
            })?;
        }
        Ok(Some(entry_pass.into()))
    }

    /// Evaluates a `TextFilter` (`LIKE` / `NOT LIKE`) directly over the stored bytes of slots `r`
    /// without building strings for non-matching rows. Appends relative indices `0..r.len()` of
    /// matching rows to `kept`; when `out` is `Some`, appends only the matching rows' values.
    /// When `dict_pass` is `Some` (from [`ValueChunk::dict_text_matches`]), reuses the precomputed
    /// per-entry mask without rescanning the dictionary.
    /// Returns the number of non-NULL values evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G8, G9, G12).
    ///
    /// # Panics
    ///
    /// If the chunk is not a `Text` slot or `r` is not within `0..len()`.
    pub fn select_text(
        &self,
        r: Range<usize>,
        filter: &TextFilter,
        dict_pass: Option<&[bool]>,
        fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred(r, TextPred::Like(filter), dict_pass, fused, kept, out, None)
    }

    /// Like [`Self::select_text`], resolving out-of-row blobs through `blobs` when provided.
    #[allow(clippy::too_many_arguments)]
    pub fn select_text_with_blobs(
        &self,
        r: Range<usize>,
        filter: &TextFilter,
        dict_pass: Option<&[bool]>,
        fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred(
            r,
            TextPred::Like(filter),
            dict_pass,
            fused,
            kept,
            out,
            blobs,
        )
    }

    /// Evaluates a `ValueRange` directly over the stored bytes of a `Text` slot `r` without
    /// allocating `Arc<str>` for non-matching rows. Appends relative indices `0..r.len()` of
    /// matching rows to `kept`; when `out` is `Some`, appends only the matching rows' values.
    /// Returns the number of non-NULL values evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G8, G9, G12).
    ///
    /// # Panics
    ///
    /// If the chunk is not a `Text` slot or `r` is not within `0..len()`.
    pub fn select_text_range(
        &self,
        r: Range<usize>,
        range: &ValueRange,
        fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred(r, TextPred::Range(range), None, fused, kept, out, None)
    }

    /// Like [`Self::select_text_range`], resolving out-of-row blobs through `blobs` when provided.
    #[allow(clippy::too_many_arguments)]
    pub fn select_text_range_with_blobs(
        &self,
        r: Range<usize>,
        range: &ValueRange,
        fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred(r, TextPred::Range(range), None, fused, kept, out, blobs)
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn select_text_pred(
        &self,
        r: Range<usize>,
        filter: TextPred<'_>,
        dict_pass: Option<&[bool]>,
        mut fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        mut out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        assert_eq!(self.spec.data_type, DataType::Text);
        let folding = fused.as_deref_mut().is_some_and(|f| f.begin(&r));
        if r.is_empty() {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }
        let b = self.body();
        let (p_start, p_end) = match self.validity {
            None => (r.start, r.end),
            Some(_) => (self.data_index(r.start), self.data_index(r.end)),
        };
        let nulls_in_r = u32::try_from(r.len() - (p_end - p_start)).expect("fits u32");
        if folding && let Some(f) = fused.as_deref_mut() {
            f.nulls += nulls_in_r;
        }
        let evaluated = (p_end - p_start) as u64;
        if p_start == p_end {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }

        let res: Result<(), rizzdb_core::DecodeError> = match &self.data {
            Data::DictText {
                k,
                fsst,
                offsets,
                bytes,
                width,
                codes,
                ..
            } => (|| -> Result<(), ColumnDecodeError> {
                let owned_pass;
                let entry_pass: &[bool] = match dict_pass {
                    Some(p) => p,
                    None => {
                        owned_pass = self
                            .dict_text_matches_pred(filter)?
                            .expect("DictText produces a mask");
                        &owned_pass
                    }
                };

                let any_pass = entry_pass.iter().any(|&p| p);
                if !any_pass && self.checked == Checked::Full && !folding {
                    return Ok(());
                }

                let need_out = out.is_some();
                let mut entry_arcs: DictMemo<Arc<str>> = DictMemo::new(
                    *k,
                    if need_out && any_pass {
                        p_end - p_start
                    } else {
                        0
                    },
                );
                let mut scratch = Vec::new();
                let mut sink =
                    crate::decode_sink::BoundedDecodeSink::new("G9: DICT decompressed bytes");
                let f = if folding { fused.as_deref_mut() } else { None };
                if self.validity.is_none() {
                    let w = usize::from(*width);
                    let packed = &b[*codes..*codes + packed_len(self.q, *width)];
                    let mut j = p_start;
                    let mut handle_code = |slot: usize,
                                           c: usize,
                                           f: &mut Option<&mut FusedCheck>|
                     -> Result<(), ColumnDecodeError> {
                        if c >= *k {
                            return Err(ColumnDecodeError::DictCodeOutOfRange { code: c, k: *k });
                        }
                        if let Some(f) = f.as_deref_mut() {
                            f.fold_code(c);
                        }
                        if entry_pass[c] {
                            kept.push(slot - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                let s = entry_arcs.get_or_try_insert(c, || {
                                    let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
                                    let slice = if let Some(table) = fsst {
                                        sink.decompress_fsst(table, raw, &mut scratch)?
                                    } else {
                                        sink.charge_at_least_one(raw.len())?;
                                        raw
                                    };
                                    let st = std::str::from_utf8(slice)
                                        .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                                    Ok(Arc::from(st))
                                })?;
                                col.push(&Value::Text(Arc::clone(s)));
                            }
                        }
                        Ok(())
                    };
                    let mut f = f;
                    if (1..=32).contains(&w) && packed.len() >= 8 {
                        let wide = (packed.len() - 8) * 8 / w + 1;
                        let first_aligned = ((j + 7) & !7).min(p_end);
                        while j < first_aligned {
                            let c = unpack_one(packed, *width, j) as usize;
                            handle_code(j, c, &mut f)?;
                            j += 1;
                        }
                        let mut block = [0u64; FOR_BLOCK];
                        while j + FOR_BLOCK <= p_end && j + FOR_BLOCK <= wide {
                            unpack_block(&packed[j * w / 8..], w, &mut block);
                            for (o, &raw) in block.iter().enumerate() {
                                handle_code(j + o, raw as usize, &mut f)?;
                            }
                            j += FOR_BLOCK;
                        }
                    }
                    while j < p_end {
                        let c = self.code(b, *codes, *width, j, *k)?;
                        handle_code(j, c, &mut f)?;
                        j += 1;
                    }
                } else {
                    let mut p = p_start;
                    let mut f = f;
                    for i in r.clone() {
                        if !self.is_valid(i) {
                            continue;
                        }
                        let c = self.code(b, *codes, *width, p, *k)?;
                        p += 1;
                        if let Some(f) = f.as_deref_mut() {
                            f.fold_code(c);
                        }
                        if entry_pass[c] {
                            kept.push(i - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                let s = entry_arcs.get_or_try_insert(c, || {
                                    let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
                                    let slice = if let Some(table) = fsst {
                                        sink.decompress_fsst(table, raw, &mut scratch)?
                                    } else {
                                        sink.charge_at_least_one(raw.len())?;
                                        raw
                                    };
                                    let st = std::str::from_utf8(slice)
                                        .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                                    Ok(Arc::from(st))
                                })?;
                                col.push(&Value::Text(Arc::clone(s)));
                            }
                        }
                    }
                }
                Ok(())
            })()
            .map_err(rizzdb_core::DecodeError::from),
            Data::Plain { offsets, bytes } => (|| -> Result<(), ColumnDecodeError> {
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let start_byte = offsets.get(b, p_start, "PLAIN offsets")?;
                let end_byte = offsets.get(b, p_end, "PLAIN offsets")?;
                if start_byte > end_byte || end_byte > total {
                    return Err(ColumnDecodeError::PlainOffsetRange {
                        what: "PLAIN offsets",
                        lo: start_byte,
                        hi: end_byte,
                        len: data_bytes.len(),
                    });
                }
                let base_byte = start_byte as usize;
                let sub_bytes = &data_bytes[base_byte..end_byte as usize];
                let sub_str =
                    std::str::from_utf8(sub_bytes).map_err(|_| ColumnDecodeError::InvalidUtf8)?;

                if let Some((needle, negated)) = filter.single_substring() {
                    // Structural chunks still verify offset monotonicity and UTF-8 boundaries.
                    if self.checked == Checked::Structural {
                        let mut prev_off = start_byte;
                        for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                            if hi_u64 < prev_off || hi_u64 > end_byte {
                                return Err(ColumnDecodeError::PlainOffsetRange {
                                    what: "PLAIN offsets",
                                    lo: prev_off,
                                    hi: hi_u64,
                                    len: data_bytes.len(),
                                });
                            }
                            if !sub_str.is_char_boundary(hi_u64 as usize - base_byte) {
                                return Err(ColumnDecodeError::InvalidUtf8);
                            }
                            prev_off = hi_u64;
                            Ok(())
                        })?;
                    }
                    let packed = offsets.packed(b);
                    let w = offsets.width;
                    let off_at = |idx: usize| -> u64 {
                        if w == 0 {
                            0
                        } else {
                            unpack_one(packed, w, idx)
                        }
                    };
                    let mut matched_present: Vec<usize> = Vec::new();
                    let mut pos = 0usize;
                    let mut cur_p = p_start;
                    while pos + needle.len() <= sub_bytes.len() {
                        let Some(rel) = rizzdb_core::like::find_bytes(&sub_bytes[pos..], needle)
                        else {
                            break;
                        };
                        let hit = pos + rel;
                        let abs_hit = (base_byte + hit) as u64;
                        // Exponential gallop + binary search for `j` with `off[j] <= abs_hit < off[j+1]`.
                        let mut lo_idx = cur_p;
                        let mut step = 1usize;
                        while lo_idx + step < p_end && off_at(lo_idx + step) <= abs_hit {
                            lo_idx += step;
                            step <<= 1;
                        }
                        let mut hi_idx = (lo_idx + step).min(p_end);
                        while lo_idx + 1 < hi_idx {
                            let mid = lo_idx + (hi_idx - lo_idx) / 2;
                            if off_at(mid) <= abs_hit {
                                lo_idx = mid;
                            } else {
                                hi_idx = mid;
                            }
                        }
                        let row_end = off_at(lo_idx + 1) as usize - base_byte;
                        if hit + needle.len() <= row_end {
                            matched_present.push(lo_idx);
                        }
                        // Even when a match straddled `row_end`, no start in `hit..row_end` can fit
                        // before `row_end`, so jumping directly to `row_end` is exact.
                        cur_p = lo_idx + 1;
                        pos = row_end;
                    }
                    if self.validity.is_none() {
                        if !negated {
                            for &p in &matched_present {
                                kept.push(p - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    let rlo = off_at(p) as usize - base_byte;
                                    let rhi = off_at(p + 1) as usize - base_byte;
                                    col.push(&Value::text(&sub_str[rlo..rhi]));
                                }
                            }
                        } else {
                            let mut mi = 0usize;
                            for p in p_start..p_end {
                                if mi < matched_present.len() && matched_present[mi] == p {
                                    mi += 1;
                                    continue;
                                }
                                kept.push(p - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    let rlo = off_at(p) as usize - base_byte;
                                    let rhi = off_at(p + 1) as usize - base_byte;
                                    col.push(&Value::text(&sub_str[rlo..rhi]));
                                }
                            }
                        }
                    } else {
                        let mut p = p_start;
                        let mut mi = 0usize;
                        for i in r.clone() {
                            if !self.is_valid(i) {
                                continue;
                            }
                            let is_hit = mi < matched_present.len() && matched_present[mi] == p;
                            if is_hit {
                                mi += 1;
                            }
                            if is_hit ^ negated {
                                kept.push(i - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    let rlo = off_at(p) as usize - base_byte;
                                    let rhi = off_at(p + 1) as usize - base_byte;
                                    col.push(&Value::text(&sub_str[rlo..rhi]));
                                }
                            }
                            p += 1;
                        }
                    }
                    return Ok(());
                }

                // General LIKE / NOT LIKE on PLAIN: evaluate directly on `&sub_str[lo..hi]` without
                // allocating strings for non-matching rows.
                let mut prev_off = start_byte;
                if self.validity.is_none() {
                    let mut p = p_start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "PLAIN offsets",
                                lo: prev_off,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let rlo = prev_off as usize - base_byte;
                        let rhi = hi_u64 as usize - base_byte;
                        if !sub_str.is_char_boundary(rhi) {
                            return Err(ColumnDecodeError::InvalidUtf8);
                        }
                        let s = &sub_str[rlo..rhi];
                        if filter.matches_str(s) {
                            kept.push(p - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(s));
                            }
                        }
                        prev_off = hi_u64;
                        p += 1;
                        Ok(())
                    })?;
                } else {
                    let mut slot = r.start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        while !self.is_valid(slot) {
                            slot += 1;
                        }
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "PLAIN offsets",
                                lo: prev_off,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let rlo = prev_off as usize - base_byte;
                        let rhi = hi_u64 as usize - base_byte;
                        if !sub_str.is_char_boundary(rhi) {
                            return Err(ColumnDecodeError::InvalidUtf8);
                        }
                        let s = &sub_str[rlo..rhi];
                        if filter.matches_str(s) {
                            kept.push(slot - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(s));
                            }
                        }
                        prev_off = hi_u64;
                        slot += 1;
                        Ok(())
                    })?;
                }
                Ok(())
            })()
            .map_err(rizzdb_core::DecodeError::from),
            Data::Fsst {
                table,
                offsets,
                bytes,
            } => (|| -> Result<(), ColumnDecodeError> {
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let mut prev_off = offsets.get(b, p_start, "FSST offsets")?;
                let end_byte = offsets.get(b, p_end, "FSST offsets")?;
                if prev_off > end_byte || end_byte > total {
                    return Err(ColumnDecodeError::PlainOffsetRange {
                        what: "FSST offsets",
                        lo: prev_off,
                        hi: end_byte,
                        len: data_bytes.len(),
                    });
                }
                let mut scratch = Vec::new();
                let mut sink =
                    crate::decode_sink::BoundedDecodeSink::new("G9: FSST decompressed bytes");
                let skip_nonempty = self.checked == Checked::Full && filter.is_exact_empty();
                if self.validity.is_none() {
                    let mut p = p_start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "FSST offsets",
                                lo: prev_off,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let raw = &data_bytes[prev_off as usize..hi_u64 as usize];
                        if raw.is_empty() {
                            if filter.matches_str("") {
                                kept.push(p - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    col.push(&Value::text(""));
                                }
                            }
                        } else if !skip_nonempty {
                            let dec = sink.decompress_fsst(table, raw, &mut scratch)?;
                            let s = std::str::from_utf8(dec)
                                .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                            if filter.matches_str(s) {
                                kept.push(p - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    col.push(&Value::text(s));
                                }
                            }
                        }
                        prev_off = hi_u64;
                        p += 1;
                        Ok(())
                    })?;
                } else {
                    let mut slot = r.start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        while !self.is_valid(slot) {
                            slot += 1;
                        }
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "FSST offsets",
                                lo: prev_off,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let raw = &data_bytes[prev_off as usize..hi_u64 as usize];
                        if raw.is_empty() {
                            if filter.matches_str("") {
                                kept.push(slot - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    col.push(&Value::text(""));
                                }
                            }
                        } else if !skip_nonempty {
                            let dec = sink.decompress_fsst(table, raw, &mut scratch)?;
                            let s = std::str::from_utf8(dec)
                                .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                            if filter.matches_str(s) {
                                kept.push(slot - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    col.push(&Value::text(s));
                                }
                            }
                        }
                        prev_off = hi_u64;
                        slot += 1;
                        Ok(())
                    })?;
                }
                Ok(())
            })()
            .map_err(rizzdb_core::DecodeError::from),
            Data::BlobMixed { .. } => (|| {
                let mut slot = r.start;
                for _ in p_start..p_end {
                    while !self.is_valid(slot) {
                        slot += 1;
                    }
                    let v = self.get_with_blobs(slot, blobs)?;
                    let Value::Text(s) = &v else {
                        return Err(ColumnDecodeError::Rule(
                            "G12: expected Text in BlobMixed select_text",
                        )
                        .into());
                    };
                    if filter.matches_str(s) {
                        kept.push(slot - r.start);
                        if let Some(col) = out.as_deref_mut() {
                            col.push(&v);
                        }
                    }
                    slot += 1;
                }
                Ok(())
            })(),
            _ => unreachable!("Text slot has DictText, Plain, Fsst, or BlobMixed encoding"),
        };

        if folding && let Some(f) = fused {
            f.folded(r.end, res.is_ok());
        }
        res?;
        Ok(evaluated)
    }

    /// Evaluates a `TextFilter` directly on the candidate slot positions `sel` without building
    /// strings for non-matching rows. Appends indices into `sel` (`0..sel.len()`) of passing
    /// candidates to `kept`, and when `out` is `Some` appends only the matching rows' values.
    /// Returns the number of non-NULL values evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G8, G9, G12).
    pub fn select_text_candidates(
        &self,
        sel: &[u32],
        filter: &TextFilter,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred_candidates(sel, TextPred::Like(filter), kept, out, None)
    }

    /// Like [`Self::select_text_candidates`], resolving out-of-row blobs through `blobs` when
    /// provided (`ADR-0089`).
    pub fn select_text_candidates_with_blobs(
        &self,
        sel: &[u32],
        filter: &TextFilter,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred_candidates(sel, TextPred::Like(filter), kept, out, blobs)
    }

    /// Evaluates a `ValueRange` directly on the candidate slot positions `sel` of a `Text` slot
    /// without allocating `Arc<str>` for non-matching rows. Appends indices into `sel`
    /// (`0..sel.len()`) of passing candidates to `kept`, and when `out` is `Some` appends only the
    /// matching rows' values. Returns the number of non-NULL values evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G8, G9, G12).
    pub fn select_text_range_candidates(
        &self,
        sel: &[u32],
        range: &ValueRange,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred_candidates(sel, TextPred::Range(range), kept, out, None)
    }

    /// Like [`Self::select_text_range_candidates`], resolving out-of-row blobs through `blobs`
    /// when provided (`ADR-0089`).
    pub fn select_text_range_candidates_with_blobs(
        &self,
        sel: &[u32],
        range: &ValueRange,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        self.select_text_pred_candidates(sel, TextPred::Range(range), kept, out, blobs)
    }

    fn select_text_pred_candidates(
        &self,
        sel: &[u32],
        filter: TextPred<'_>,
        kept: &mut Vec<usize>,
        mut out: Option<&mut Column>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        assert_eq!(self.spec.data_type, DataType::Text);
        if sel.is_empty() {
            return Ok(0);
        }
        let b = self.body();
        let mut evaluated = 0u64;
        let skip_nonempty = self.checked == Checked::Full && filter.is_exact_empty();
        match &self.data {
            Data::DictText {
                k,
                fsst,
                offsets,
                bytes,
                width,
                codes,
                ..
            } => {
                // Adaptive per-entry cache: inline single-slot for `sel.len() <= 1`, dense Vec
                // when `k <= 4 * sel.len()`, sparse HashMap otherwise.
                let mut cache: DictMemo<(bool, Option<Arc<str>>)> = DictMemo::new(*k, sel.len());
                let mut scratch = Vec::new();
                let mut sink =
                    crate::decode_sink::BoundedDecodeSink::new("G9: DICT decompressed bytes");
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let p = self.data_index(i);
                    let c = self.code(b, *codes, *width, p, *k)?;
                    let entry = cache.get_or_try_insert(c, || {
                        let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
                        let slice = if let Some(table) = fsst {
                            sink.decompress_fsst(table, raw, &mut scratch)?
                        } else {
                            sink.charge_at_least_one(raw.len())?;
                            raw
                        };
                        let s = std::str::from_utf8(slice)
                            .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                        let pass = filter.matches_str(s);
                        let arc = (pass && out.is_some()).then(|| Arc::from(s));
                        Ok((pass, arc))
                    })?;
                    if entry.0 {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut()
                            && let Some(s) = &entry.1
                        {
                            col.push(&Value::Text(Arc::clone(s)));
                        }
                    }
                }
            }
            Data::Plain { offsets, bytes } => {
                let mut sink =
                    crate::decode_sink::BoundedDecodeSink::new("G12: PLAIN scanned bytes");
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let p = self.data_index(i);
                    let raw = slice_at(b, offsets, bytes, p, "PLAIN offsets")?;
                    if skip_nonempty && !raw.is_empty() {
                        continue;
                    }
                    sink.charge_at_least_one(raw.len())?;
                    let s = std::str::from_utf8(raw).map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                    if filter.matches_str(s) {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut() {
                            col.push(&Value::text(s));
                        }
                    }
                }
            }
            Data::Fsst {
                table,
                offsets,
                bytes,
            } => {
                let mut scratch = Vec::new();
                let mut sink =
                    crate::decode_sink::BoundedDecodeSink::new("G9: FSST decompressed bytes");
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let p = self.data_index(i);
                    let raw = slice_at(b, offsets, bytes, p, "FSST offsets")?;
                    if raw.is_empty() {
                        if filter.matches_str("") {
                            kept.push(x);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(""));
                            }
                        }
                        continue;
                    }
                    if skip_nonempty {
                        continue;
                    }
                    let dec = sink.decompress_fsst(table, raw, &mut scratch)?;
                    let s = std::str::from_utf8(dec).map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                    if filter.matches_str(s) {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut() {
                            col.push(&Value::text(s));
                        }
                    }
                }
            }
            Data::BlobMixed { .. } => {
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let v = self.get_with_blobs(i, blobs)?;
                    let Value::Text(s) = &v else {
                        return Err(ColumnDecodeError::Rule(
                            "G12: expected Text in BlobMixed select_text_candidates",
                        )
                        .into());
                    };
                    if filter.matches_str(s) {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut() {
                            col.push(&v);
                        }
                    }
                }
            }
            _ => unreachable!("Text slot has DictText, Plain, Fsst, or BlobMixed encoding"),
        }
        Ok(evaluated)
    }

    /// [`ValueChunk::select_text`] into a dictionary-coded column holding `dict`: passing rows
    /// emit their dictionary codes directly without cloning or allocating `Arc<str>` values.
    /// Falls back to [`ValueChunk::select_text`] if `out` does not hold `dict`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::select_text`].
    ///
    /// # Panics
    ///
    /// As [`ValueChunk::select_text`].
    #[allow(clippy::too_many_arguments)]
    pub fn select_text_codes(
        &self,
        r: Range<usize>,
        filter: &TextFilter,
        dict: &ChunkDict,
        dict_pass: Option<&[bool]>,
        mut fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: &mut Column,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        if !self.codes_into(dict, out) {
            return self.select_text(r, filter, dict_pass, fused, kept, Some(out));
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
        let folding = fused.as_deref_mut().is_some_and(|f| f.begin(&r));
        if r.is_empty() {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }
        let b = self.body();
        let (p_start, p_end) = match self.validity {
            None => (r.start, r.end),
            Some(_) => (self.data_index(r.start), self.data_index(r.end)),
        };
        let nulls_in_r = u32::try_from(r.len() - (p_end - p_start)).expect("fits u32");
        if folding && let Some(f) = fused.as_deref_mut() {
            f.nulls += nulls_in_r;
        }
        let evaluated = (p_end - p_start) as u64;
        if p_start == p_end {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }
        let owned_pass: Vec<bool>;
        let entry_pass: &[bool] = match dict_pass {
            Some(p) => p,
            None => {
                owned_pass = dict
                    .entries()
                    .iter()
                    .map(|s| filter.matches_str(s))
                    .collect();
                &owned_pass
            }
        };
        let any_pass = entry_pass.iter().any(|&p| p);
        if !any_pass && self.checked == Checked::Full && !folding {
            return Ok(evaluated);
        }
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        let mut f = if folding { fused.as_deref_mut() } else { None };
        let res: Result<(), ColumnDecodeError> = (|| {
            if self.validity.is_none() {
                let w = usize::from(*width);
                let packed = &b[*codes..*codes + packed_len(self.q, *width)];
                let mut j = p_start;
                let mut handle_code = |slot: usize,
                                       c: usize,
                                       f: &mut Option<&mut FusedCheck>|
                 -> Result<(), ColumnDecodeError> {
                    if c >= *k {
                        return Err(ColumnDecodeError::DictCodeOutOfRange { code: c, k: *k });
                    }
                    if let Some(f) = f.as_deref_mut() {
                        f.fold_code(c);
                    }
                    if entry_pass[c] {
                        kept.push(slot - r.start);
                        d.codes
                            .push(u32::try_from(c).expect("dictionary codes fit in u32"));
                        validity.push(true);
                    }
                    Ok(())
                };
                if (1..=32).contains(&w) && packed.len() >= 8 {
                    let wide = (packed.len() - 8) * 8 / w + 1;
                    let first_aligned = ((j + 7) & !7).min(p_end);
                    while j < first_aligned {
                        let c = unpack_one(packed, *width, j) as usize;
                        handle_code(j, c, &mut f)?;
                        j += 1;
                    }
                    let mut block = [0u64; FOR_BLOCK];
                    while j + FOR_BLOCK <= p_end && j + FOR_BLOCK <= wide {
                        unpack_block(&packed[j * w / 8..], w, &mut block);
                        for (o, &raw) in block.iter().enumerate() {
                            handle_code(j + o, raw as usize, &mut f)?;
                        }
                        j += FOR_BLOCK;
                    }
                }
                while j < p_end {
                    let c = self.code(b, *codes, *width, j, *k)?;
                    handle_code(j, c, &mut f)?;
                    j += 1;
                }
            } else {
                let mut p = p_start;
                for i in r.clone() {
                    if !self.is_valid(i) {
                        continue;
                    }
                    let c = self.code(b, *codes, *width, p, *k)?;
                    p += 1;
                    if let Some(f) = f.as_deref_mut() {
                        f.fold_code(c);
                    }
                    if entry_pass[c] {
                        kept.push(i - r.start);
                        d.codes
                            .push(u32::try_from(c).expect("dictionary codes fit in u32"));
                        validity.push(true);
                    }
                }
            }
            Ok(())
        })();
        out.debug_assert_parts();
        if folding && let Some(f) = fused {
            f.folded(r.end, res.is_ok());
        }
        res?;
        Ok(evaluated)
    }

    /// [`ValueChunk::select_text_candidates`] into a dictionary-coded column holding `dict`:
    /// passing candidates emit their dictionary codes directly without cloning `Arc<str>` values.
    /// Falls back to [`ValueChunk::select_text_candidates`] if `out` does not hold `dict`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::select_text_candidates`].
    pub fn select_text_candidates_codes(
        &self,
        sel: &[u32],
        filter: &TextFilter,
        dict: &ChunkDict,
        dict_pass: Option<&[bool]>,
        kept: &mut Vec<usize>,
        out: &mut Column,
    ) -> Result<u64, rizzdb_core::DecodeError> {
        if !self.codes_into(dict, out) {
            return self.select_text_candidates(sel, filter, kept, Some(out));
        }
        if sel.is_empty() {
            return Ok(0);
        }
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let owned_pass: Vec<bool>;
        let entry_pass: &[bool] = match dict_pass {
            Some(p) => p,
            None => {
                owned_pass = dict
                    .entries()
                    .iter()
                    .map(|s| filter.matches_str(s))
                    .collect();
                &owned_pass
            }
        };
        let b = self.body();
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        let mut evaluated = 0u64;
        let mut result: Result<(), ColumnDecodeError> = Ok(());
        for (x, &slot) in sel.iter().enumerate() {
            let i = slot as usize;
            if !self.is_valid(i) {
                continue;
            }
            evaluated += 1;
            let p = self.data_index(i);
            match self.code(b, *codes, *width, p, *k) {
                Ok(c) => {
                    if entry_pass[c] {
                        kept.push(x);
                        d.codes
                            .push(u32::try_from(c).expect("dictionary codes fit in u32"));
                        validity.push(true);
                    }
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        out.debug_assert_parts();
        result?;
        Ok(evaluated)
    }
}
