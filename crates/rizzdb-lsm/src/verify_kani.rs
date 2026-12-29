//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-lsm`).
//!
//! Verifies:
//! 1. Column bit-packing (`width_of`, `packed_len`, `pack`, `unpack_one`) exact roundtrip and
//!    bounds across bit widths `0..=64` (including the 8-byte fast window `w <= 56` and wide
//!    `w = 57..=64` fallback).
//! 2. `Zone::may_match` zero-false-negatives across `Int64`, `F64`, and truncated/rounded `Text`
//!    zone maps (`ADR-0034`).
//! 3. `ForHdr::parse` / `ForHdr::get` panic-freedom, overflow-freedom, and `put_for_u64` roundtrip.
//! 4. Time-series codecs (`zigzag_encode`/`zigzag_decode` bijection across all `i64`/`u64`, plus
//!    total panic-free `decode_delta2_block` and `decode_float_xor_block` on arbitrary bytes).
//! 5. Safe-Rust LZ4 block decompression (`lz4::decompress_block`) panic-freedom and exact output
//!    length enforcement on arbitrary corrupted bytes (`ADR-0014`).

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use std::ops::Bound;

use rizzdb_core::F64;

use crate::colblock::{Zone, ZoneValue, pack_with, packed_len, unpack_one, width_of};
use crate::encoding::{
    ForHdr, decode_delta2_block_typed, decode_float_xor_block_typed, put_for_u64_with,
    zigzag_decode, zigzag_encode,
};
use crate::lz4::decompress_block_into;

/// Proves `width_of` minimal bit-width exactness over all 2^64 `u64` values, `packed_len`
/// exactness, and `pack`/`unpack_one` exact roundtrip across every structural width regime
/// (`0`, `1`, `7`, `8`, `56`, `57`, `64` — covering zero-width, byte-aligned, cross-byte,
/// fast 8-byte window boundary `w = 56`, and wide fallback `w = 57..=64`).
#[kani::proof]
#[kani::unwind(12)]
fn kani_colblock_bitpack_roundtrip_and_bounds() {
    // 1. Minimal bit-width property over all 2^64 `u64` values.
    let any_v: u64 = kani::any();
    let any_w = width_of(any_v);
    assert!(any_w <= 64);
    if any_w == 0 {
        assert_eq!(any_v, 0);
    } else {
        assert_eq!(any_v >> (any_w - 1), 1);
        if any_w < 64 {
            assert_eq!(any_v >> any_w, 0);
        }
    }

    // 2. Roundtrip `pack_with -> unpack_one` across every structural width regime.
    for width in [0u8, 1, 7, 8, 56, 57, 64] {
        let mask: u64 = if width == 0 {
            0
        } else if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };

        let v0: u64 = kani::any::<u64>() & mask;
        let v1: u64 = kani::any::<u64>() & mask;
        let vals = [v0, v1];

        let mut buf = [0u8; 16];
        let mut n = 0usize;
        pack_with(vals, width, |b| {
            buf[n] = b;
            n += 1;
        });
        assert_eq!(n, packed_len(vals.len(), width));

        assert_eq!(unpack_one(&buf[..n], width, 0), v0);
        assert_eq!(unpack_one(&buf[..n], width, 1), v1);
    }
}

/// Proves `Zone::may_match` has zero false negatives across all `Int64` values and bound kinds.
#[kani::proof]
fn kani_zone_map_i64_may_match_zero_false_negatives() {
    let lo_kind: u8 = kani::any();
    let hi_kind: u8 = kani::any();
    kani::assume(lo_kind < 3 && hi_kind < 3);

    let a: i64 = kani::any();
    let b: i64 = kani::any();
    let z = Zone {
        nulls: kani::any(),
        min: Some(ZoneValue::Int(a.min(b))),
        max: Some(ZoneValue::Int(a.max(b))),
        rounded: false,
    };
    let lo: i64 = kani::any();
    let hi: i64 = kani::any();
    let lower = match lo_kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(&lo),
        _ => Bound::Excluded(&lo),
    };
    let upper = match hi_kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(&hi),
        _ => Bound::Excluded(&hi),
    };
    let a_in = match lo_kind {
        0 => true,
        1 => a >= lo,
        _ => a > lo,
    } && match hi_kind {
        0 => true,
        1 => a <= hi,
        _ => a < hi,
    };
    if a_in {
        assert!(z.may_match_i64(lower, upper));
    }
}

/// Proves `Zone::may_match` has zero false negatives across all IEEE-754 `F64` bit patterns
/// (including `-0.0`, `NaN`, and `±Inf`).
#[kani::proof]
fn kani_zone_map_f64_may_match_zero_false_negatives() {
    let lo_kind: u8 = kani::any();
    let hi_kind: u8 = kani::any();
    kani::assume(lo_kind < 3 && hi_kind < 3);

    let fa = F64::new(f64::from_bits(kani::any()));
    let fb = F64::new(f64::from_bits(kani::any()));
    let z = Zone {
        nulls: 0,
        min: Some(ZoneValue::Float(fa.min(fb))),
        max: Some(ZoneValue::Float(fa.max(fb))),
        rounded: false,
    };
    let lo = F64::new(f64::from_bits(kani::any()));
    let hi = F64::new(f64::from_bits(kani::any()));
    let lower = match lo_kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(&lo),
        _ => Bound::Excluded(&lo),
    };
    let upper = match hi_kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(&hi),
        _ => Bound::Excluded(&hi),
    };
    let fa_in = match lo_kind {
        0 => true,
        1 => fa >= lo,
        _ => fa > lo,
    } && match hi_kind {
        0 => true,
        1 => fa <= hi,
        _ => fa < hi,
    };
    if fa_in {
        assert!(z.may_match_f64(lower, upper));
    }
}

/// Proves `Zone::of_text_bytes` truncation & `round_up` at `ZONE_TEXT_LEN = 16` preserves
/// zero-false-negatives in `Zone::may_match` (including all-`0xFF` unbounded carry overflow).
#[kani::proof]
#[kani::unwind(20)]
fn kani_zone_map_text_may_match_zero_false_negatives() {
    let lo_kind: u8 = kani::any();
    let hi_kind: u8 = kani::any();
    kani::assume(lo_kind < 3 && hi_kind < 3);

    // Exercise both normal ASCII prefixes and all-0xFF carry-overflow prefixes across lengths
    // straddling `ZONE_TEXT_LEN = 16` (15, 16, 17).
    let fill: u8 = if kani::any() { 0xFF } else { b'a' };
    let mut t_raw = [fill; 17];
    let mut q_raw = [fill; 17];
    t_raw[15] = kani::any();
    t_raw[16] = kani::any();
    q_raw[15] = kani::any();
    q_raw[16] = kani::any();
    let t_len: usize = kani::any();
    let q_len: usize = kani::any();
    kani::assume((15..=17).contains(&t_len) && (15..=17).contains(&q_len));
    let t_bytes = &t_raw[..t_len];
    let q_bytes = &q_raw[..q_len];

    let z_text = Zone::of_text_bytes(Some(t_bytes), Some(t_bytes), 0);
    let lower = match lo_kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(q_bytes),
        _ => Bound::Excluded(q_bytes),
    };
    let upper = match hi_kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(q_bytes),
        _ => Bound::Excluded(q_bytes),
    };
    let t_in = match lo_kind {
        0 => true,
        1 => t_bytes >= q_bytes,
        _ => t_bytes > q_bytes,
    } && match hi_kind {
        0 => true,
        1 => t_bytes <= q_bytes,
        _ => t_bytes < q_bytes,
    };
    if t_in {
        assert!(z_text.may_match_text_bytes(lower, upper));
    }
}

/// Proves `ForHdr::parse_typed` / `ForHdr::get_typed` panic-freedom & overflow-freedom on
/// arbitrary corrupted bytes (including invalid widths `> 64` and `base + delta` `u64` overflow).
#[kani::proof]
#[kani::unwind(4)]
fn kani_for_hdr_parse_and_get_panic_free() {
    let raw: [u8; 11] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    // Cover invalid width (> 64), width 0, and widths 1..=8 without unrolling wide shifters.
    kani::assume(raw[8] <= 8 || raw[8] > 64);
    let n: usize = kani::any();
    kani::assume(n <= 2);
    let mut at = 0usize;
    if let Ok(hdr) = ForHdr::parse_typed(&raw[..len], &mut at, n) {
        assert!(hdr.width <= 64);
        assert!(at <= len);
        if n > 0 {
            let idx: usize = kani::any();
            kani::assume(idx < n);
            let _ = hdr.get_typed(&raw[..len], idx);
        }
    }
}

/// Proves exact `put_for_u64_with -> ForHdr::parse_typed -> ForHdr::get_typed` roundtrip across
/// arbitrary 64-bit bases (including near `u64::MAX`) and bounded deltas (`0..=15`, widths `0..=4`).
#[kani::proof]
#[kani::unwind(4)]
fn kani_for_hdr_put_roundtrip() {
    let base: u64 = kani::any();
    let d1: u8 = kani::any();
    kani::assume(d1 <= 15);
    let Some(v1) = base.checked_add(u64::from(d1)) else {
        return;
    };
    let vals = [base, v1];
    let mut encoded = [0u8; 11];
    let mut enc_len = 0usize;
    put_for_u64_with(&vals, |b| {
        encoded[enc_len] = b;
        enc_len += 1;
    });

    let mut pos = 0usize;
    let hdr = ForHdr::parse_typed(&encoded[..enc_len], &mut pos, vals.len()).unwrap();
    assert_eq!(pos, enc_len);
    assert!(hdr.width <= 4);
    assert_eq!(hdr.get_typed(&encoded[..enc_len], 0).unwrap(), base);
    assert_eq!(hdr.get_typed(&encoded[..enc_len], 1).unwrap(), v1);
}

/// Proves `zigzag_encode`/`zigzag_decode` is an exact bijection across all 2^64 `i64`/`u64`.
#[kani::proof]
fn kani_ts_codecs_zigzag_bijection() {
    let x: i64 = kani::any();
    assert_eq!(zigzag_decode(zigzag_encode(x)), x);
    let u: u64 = kani::any();
    assert_eq!(zigzag_encode(zigzag_decode(u)), u);
}

/// Proves `decode_delta2_block_typed` never panics on arbitrary corrupted bytes (`m in 1..=3`).
#[kani::proof]
#[kani::unwind(6)]
fn kani_ts_codecs_delta2_decode_panic_free() {
    let raw: [u8; 20] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    // Cover invalid width (> 64), width 0, and widths 1..=16 without unrolling a 65-way shifter.
    kani::assume(raw[16] <= 16 || raw[16] > 64);
    let m: usize = kani::any();
    kani::assume((1..=3).contains(&m));
    let mut out = [0i64; 3];
    let _ = decode_delta2_block_typed(&raw[..len], m, &mut out);
}

/// Proves `decode_float_xor_block_typed` never panics on arbitrary bytes (`m = 1` and `m = 2`)
/// and enforces canonical IEEE-754 output floats across all bitstream branches (`0`, `10`, `11`).
#[kani::proof]
#[kani::unwind(4)]
fn kani_ts_codecs_float_xor_decode_panic_free() {
    let raw: [u8; 10] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let mut out = [F64::new(0.0); 2];

    if decode_float_xor_block_typed(&raw[..len], 1, &mut out).is_ok() {
        let bits = out[0].get().to_bits();
        assert_eq!(F64::new(f64::from_bits(bits)).get().to_bits(), bits);
    }
    if decode_float_xor_block_typed(&raw[..len], 2, &mut out).is_ok() {
        let b0 = out[0].get().to_bits();
        let b1 = out[1].get().to_bits();
        assert_eq!(F64::new(f64::from_bits(b0)).get().to_bits(), b0);
        assert_eq!(F64::new(f64::from_bits(b1)).get().to_bits(), b1);
    }
}

/// Proves safe-Rust `lz4::decompress_one_sequence` (inductive step of `decompress_block_into`)
/// never panics on arbitrary corrupted bytes, strictly advances `pos`, and maintains
/// `pos <= len && dst <= uncompressed_len` across literals, `read_extra_len`, non-overlapping
/// matches, and overlapping RLE matches, plus `decompress_block_into` empty-output & length checks
/// (`ADR-0014`).
#[kani::proof]
#[kani::unwind(6)]
fn kani_lz4_decompress_panic_free_and_bounded() {
    use crate::lz4::decompress_one_sequence;

    // 1. Inductive step over arbitrary prior output state `dst` and 1..=5 input bytes.
    let raw: [u8; 5] = kani::any();
    let len: usize = kani::any();
    kani::assume((1..=raw.len()).contains(&len));
    let uncompressed_len: usize = kani::any();
    kani::assume((1..=8).contains(&uncompressed_len));
    let mut dst: usize = kani::any();
    kani::assume(dst <= uncompressed_len);
    let mut pos = 0usize;
    let mut out: [u8; 8] = kani::any();

    if let Ok(cont) = decompress_one_sequence(
        &raw[..len],
        &mut pos,
        &mut out[..uncompressed_len],
        &mut dst,
    ) {
        assert!(pos >= 1 && pos <= len);
        assert!(dst <= uncompressed_len);
        if !cont {
            assert_eq!(pos, len);
        }
    }

    // 2. Empty-output boundary of `decompress_block_into`.
    let empty_raw: [u8; 2] = kani::any();
    let elen: usize = kani::any();
    kani::assume(elen <= empty_raw.len());
    let mut empty_out = [];
    let res = decompress_block_into(&empty_raw[..elen], &mut empty_out);
    assert_eq!(res.is_ok(), elen == 0);
}
