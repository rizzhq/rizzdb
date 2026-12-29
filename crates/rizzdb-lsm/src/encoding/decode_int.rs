//! Generic bulk integer decoding and gathering helpers (`i16`, `i32`, `i64`) on [`ValueChunk`].

use std::ops::Range;

use super::error::ColumnDecodeError;
use super::for_pack::{ForDecodeError, ForHdr, unbias};
use super::fused::{i64_ok, rle_run_of};
use super::{FusedCheck, ValueChunk};

/// Target integer vector element (`i16`, `i32`, `i64`) for bulk integer column decoders whose
/// inputs have already passed `G12` type-range validation (`DataType::i64_range`).
pub(super) trait IntOut: Copy + Default {
    fn from_checked_i64(x: i64) -> Self;
}

impl IntOut for i16 {
    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    fn from_checked_i64(x: i64) -> Self {
        debug_assert!(i16::try_from(x).is_ok(), "G12 range check guarantees i16");
        x as i16
    }
}

impl IntOut for i32 {
    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    fn from_checked_i64(x: i64) -> Self {
        debug_assert!(i32::try_from(x).is_ok(), "G12 range check guarantees i32");
        x as i32
    }
}

impl IntOut for i64 {
    #[inline(always)]
    fn from_checked_i64(x: i64) -> Self {
        x
    }
}

impl ValueChunk {
    pub(super) fn decode_for_int<T: IntOut>(
        &self,
        h: &ForHdr,
        r: Range<usize>,
        v: &mut Vec<T>,
        validity: &mut Vec<bool>,
        folding: bool,
        mut fused: Option<&mut FusedCheck>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        let end = r.end;
        let before = v.len();
        v.reserve(r.len());
        let base = h.base;
        let f = if folding { fused.as_deref_mut() } else { None };
        let result = self.unpack_for(h, r, f, |_, deltas| {
            v.extend(
                deltas
                    .iter()
                    .map(|d| T::from_checked_i64(unbias(base.wrapping_add(*d)))),
            );
        });
        validity.extend(std::iter::repeat_n(true, v.len() - before));
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        result.map_err(rizzdb_core::DecodeError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn decode_delta2_int<T: IntOut>(
        &self,
        offsets: &ForHdr,
        bytes: &Range<usize>,
        r: Range<usize>,
        v: &mut Vec<T>,
        validity: &mut Vec<bool>,
        folding: bool,
        fused: Option<&mut FusedCheck>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        let b = self.body();
        let end = r.end;
        let before = v.len();
        v.reserve(r.len());
        let t = self.spec.data_type;
        let (t_lo, t_hi) = t.i64_range().expect("Delta2 slot is integer");
        let mut result: Result<(), ColumnDecodeError> = Ok(());
        let (mut bmin, mut bmax) = (u64::MAX, 0u64);
        let mut any = false;
        let mut blk_buf = [0i64; super::ts_codecs::DELTA2_BLOCK];
        if r.start < r.end {
            let first_blk = r.start / super::ts_codecs::DELTA2_BLOCK;
            let last_blk = (r.end - 1) / super::ts_codecs::DELTA2_BLOCK;
            'blks: for blk in first_blk..=last_blk {
                let blk_start = blk * super::ts_codecs::DELTA2_BLOCK;
                let blk_len = super::ts_codecs::DELTA2_BLOCK.min(self.q - blk_start);
                let slice = match super::ts_codecs::block_slice(b, offsets, bytes, blk, "Delta2") {
                    Ok(s) => s,
                    Err(e) => {
                        result = Err(e.into());
                        break;
                    }
                };
                if let Err(e) = super::ts_codecs::decode_delta2_block(slice, blk_len, &mut blk_buf)
                {
                    result = Err(e.into());
                    break;
                }
                let sub_lo = r.start.saturating_sub(blk_start);
                let sub_hi = (r.end - blk_start).min(blk_len);
                for &x in &blk_buf[sub_lo..sub_hi] {
                    if x < t_lo || x > t_hi {
                        result = Err(ColumnDecodeError::IntOutOfRange {
                            value: x,
                            data_type: t,
                        });
                        break 'blks;
                    }
                    let bx = super::for_pack::bias(x);
                    bmin = bmin.min(bx);
                    bmax = bmax.max(bx);
                    any = true;
                    v.push(T::from_checked_i64(x));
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
        result.map_err(rizzdb_core::DecodeError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn decode_rle_int<T: IntOut>(
        &self,
        runs: usize,
        ends: &ForHdr,
        values: &ForHdr,
        r: Range<usize>,
        v: &mut Vec<T>,
        validity: &mut Vec<bool>,
        folding: bool,
        fused: Option<&mut FusedCheck>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        let b = self.body();
        let end = r.end;
        let before = v.len();
        v.reserve(r.len());
        let t = self.spec.data_type;
        let mut result: Result<(), ColumnDecodeError> = Ok(());
        let mut pos = r.start;
        if pos < r.end {
            match rle_run_of(b, ends, runs, pos) {
                Ok(mut run) => {
                    while pos < r.end {
                        if run >= runs {
                            result = Err(ColumnDecodeError::Rule("G7: RLE run out of bounds"));
                            break;
                        }
                        let run_end = match ends.get(b, run, "RLE ends") {
                            Ok(e) => e as usize,
                            Err(e) => {
                                result = Err(e.into());
                                break;
                            }
                        };
                        if run_end <= pos || run_end > self.q {
                            result = Err(ColumnDecodeError::Rule(
                                "G7: RLE ends not strictly ascending",
                            ));
                            break;
                        }
                        let raw = match values.get(b, run, "RLE values") {
                            Ok(w) => w,
                            Err(e) => {
                                result = Err(e.into());
                                break;
                            }
                        };
                        let x = unbias(raw);
                        if !i64_ok(t, x) {
                            result = Err(ColumnDecodeError::IntOutOfRange {
                                value: x,
                                data_type: t,
                            });
                            break;
                        }
                        let take = run_end.min(r.end) - pos;
                        v.extend(std::iter::repeat_n(T::from_checked_i64(x), take));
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
        result.map_err(rizzdb_core::DecodeError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn decode_dict_int<T: IntOut>(
        &self,
        k: usize,
        entries: &ForHdr,
        width: u8,
        codes: usize,
        r: Range<usize>,
        mut j: usize,
        v: &mut Vec<T>,
        validity: &mut Vec<bool>,
        folding: bool,
        mut fused: Option<&mut FusedCheck>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        let b = self.body();
        let end = r.end;
        let t = self.spec.data_type;
        // alloc-bounded: resident dictionary entry count k <= self.body().len()
        let mut memo: Vec<Option<T>> = vec![None; k];
        v.reserve(r.len());
        validity.reserve(r.len());
        let mut result: Result<(), ColumnDecodeError> = Ok(());
        for i in r {
            if !self.is_valid(i) {
                if folding && let Some(f) = fused.as_deref_mut() {
                    f.nulls += 1;
                }
                v.push(T::default()); // a NULL slot's placeholder, as `ColumnVec::push_value`
                validity.push(false);
                continue;
            }
            let x = self.code(b, codes, width, j, k).and_then(|code| {
                if folding && let Some(f) = fused.as_deref_mut() {
                    f.fold_code(code);
                }
                match memo[code] {
                    Some(x) => Ok(x),
                    None => {
                        let x = unbias(entries.get(b, code, "DICT entries")?);
                        if !i64_ok(t, x) {
                            return Err(ColumnDecodeError::IntOutOfRange {
                                value: x,
                                data_type: t,
                            });
                        }
                        let typed = T::from_checked_i64(x);
                        memo[code] = Some(typed);
                        Ok(typed)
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
        result.map_err(rizzdb_core::DecodeError::from)
    }

    pub(super) fn gather_for_int<T: IntOut>(
        &self,
        h: &ForHdr,
        sel: &[u32],
        v: &mut Vec<T>,
        validity: &mut Vec<bool>,
    ) -> Result<(), ColumnDecodeError> {
        let b = self.body();
        let t = self.spec.data_type;
        let (lo, hi) = t.i64_range().expect("a FOR slot is of an integer type");
        let packed = h.packed(b);
        let w = usize::from(h.width);
        let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        let wide = if w == 0 || w > 56 || packed.len() < 8 {
            0
        } else {
            (packed.len().saturating_sub(8) * 8 / w + 1).min(self.puts)
        };
        v.reserve(sel.len());
        let before = v.len();
        let mut result: Result<(), ColumnDecodeError> = Ok(());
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
                result = Err(ForDecodeError::BaseDeltaOverflow("FOR").into());
                break;
            };
            let x = unbias(raw);
            if x < lo || x > hi {
                result = Err(ColumnDecodeError::IntOutOfRange {
                    value: x,
                    data_type: t,
                });
                break;
            }
            v.push(T::from_checked_i64(x));
        }
        validity.extend(std::iter::repeat_n(true, v.len() - before));
        result
    }
}
