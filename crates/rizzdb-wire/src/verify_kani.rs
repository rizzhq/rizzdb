//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-wire`).
//!
//! Verifies:
//! 1. Family 1 (binary format & filter decoders): total panic-freedom and structural bounds for
//!    `.run` header/footer, `.seg` header/footer/block-trailer, WAL segment/frame headers,
//!    portable Roaring header validation, and `BloomView` panic-freedom + zero-false-negatives.
//! 2. Family 5 (MVCC visibility & retention): `should_keep_version` and
//!    `should_keep_compaction_version` preserve exact snapshot visibility across all `u64`
//!    timestamps.

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use crate::bloom::{BloomView, MAX_PROBES, probes_for};
use crate::mvcc::{is_version_visible, should_keep_compaction_version, should_keep_version};
use crate::roaring::validate_roaring_and_estimate_heap;
use crate::run::{
    MIN_RUN_BYTES, RUN_FOOTER_LEN, RUN_FOOTER_MAGIC, decode_run_footer_with_crc, decode_run_header,
    view_run_footer_checked,
};
use crate::seg::{
    MIN_SEG_BYTES, SEG_FOOTER_LEN, SEG_FOOTER_MAGIC, SEG_HEADER_LEN, decode_crc_block_with_crc,
    decode_seg_footer_with_crc, decode_seg_header, view_seg_footer_checked,
};
use crate::wal::{
    WalSegmentKind, classify_wal_header_with_crc, decode_wal_frame_header, decode_wal_frame_len,
};

#[kani::proof]
fn kani_run_header_and_footer_decode_panic_free() {
    let raw: [u8; 64] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    let _ = decode_run_header(slice);

    let sym_crc: u32 = kani::any();
    if let Ok((footer, crc)) = decode_run_footer_with_crc(slice, |_| sym_crc) {
        assert_eq!(len, RUN_FOOTER_LEN);
        assert_eq!(footer.magic, RUN_FOOTER_MAGIC);
        assert_eq!(crc, sym_crc);
    }

    let file_id: u64 = kani::any();
    let file_len: u64 = kani::any();
    if let Ok(footer) = view_run_footer_checked(slice, file_id, file_len) {
        assert!(len >= RUN_FOOTER_LEN);
        assert!(file_len >= MIN_RUN_BYTES);
        assert_eq!(footer.magic, RUN_FOOTER_MAGIC);
        assert_eq!(footer.file_id.get(), file_id);
        let footer_off = file_len - (RUN_FOOTER_LEN as u64);
        let ie = footer
            .index_offset
            .get()
            .checked_add(u64::from(footer.index_len.get()))
            .unwrap();
        let fe = footer
            .filter_offset
            .get()
            .checked_add(u64::from(footer.filter_len.get()))
            .unwrap();
        let pe = footer
            .props_offset
            .get()
            .checked_add(u64::from(footer.props_len.get()))
            .unwrap();
        assert!(ie <= footer_off && fe <= footer_off && pe <= footer_off);
    }
}

#[kani::proof]
fn kani_seg_header_footer_and_block_decode_panic_free() {
    let raw: [u8; 48] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    let expected_magic: [u8; 8] = kani::any();
    if let Ok(hdr) = decode_seg_header(slice, &expected_magic) {
        assert_eq!(len, SEG_HEADER_LEN);
        assert_eq!(hdr.magic, expected_magic);
    }

    let sym_crc: u32 = kani::any();
    if let Ok((footer, crc)) = decode_seg_footer_with_crc(slice, |_| sym_crc) {
        assert_eq!(len, SEG_FOOTER_LEN);
        assert_eq!(footer.magic, SEG_FOOTER_MAGIC);
        assert_eq!(crc, sym_crc);
    }

    let file_len: u64 = kani::any();
    if let Ok(footer) = view_seg_footer_checked(slice, file_len) {
        assert!(len >= SEG_FOOTER_LEN);
        assert!(file_len >= MIN_SEG_BYTES);
        assert_eq!(footer.magic, SEG_FOOTER_MAGIC);
        let meta_off = footer.meta_offset.get();
        let meta_end = meta_off
            .checked_add(u64::from(footer.meta_len.get()))
            .unwrap();
        assert!(meta_off >= SEG_HEADER_LEN as u64);
        assert!(meta_end <= file_len - (SEG_FOOTER_LEN as u64));
    }

    let payload_len: usize = kani::any();
    if let Ok(payload) = decode_crc_block_with_crc(slice, payload_len, |_| sym_crc) {
        assert_eq!(payload.len(), payload_len);
        assert_eq!(payload_len + 4, len);
    }
}

#[kani::proof]
fn kani_wal_header_and_frame_decode_panic_free() {
    let raw: [u8; 32] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    let current_format: u8 = kani::any();
    kani::assume(current_format >= 2);
    let sym_crc: u32 = kani::any();

    let kind =
        classify_wal_header_with_crc(slice, b"RZWAL\0\0", b"NXWAL\0\0", current_format, |_| {
            sym_crc
        });
    if let WalSegmentKind::Current { format, .. } = kind {
        assert_eq!(format, current_format);
        assert!(len >= 28);
    }

    let _ = decode_wal_frame_len(slice);

    let max_record: usize = kani::any();
    if let Some((hdr, rest)) = decode_wal_frame_header(slice, max_record) {
        let frame_len = hdr.len.get() as usize;
        assert!(frame_len >= 1 && frame_len <= max_record);
        assert_eq!(rest.len() + 16, len);
    }
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_roaring_header_validation_panic_free() {
    // 16 bytes covers truncated headers, invalid cookies, empty 8B bitmaps, trailing-byte
    // rejections, valid array & run containers (15B), and 2-container ascending-key / offset
    // checks while keeping exact loop bounds `<= 2`.
    let raw: [u8; 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    if let Ok(est) = validate_roaring_and_estimate_heap(slice) {
        assert!(len >= 8);
        if len == 8 {
            assert_eq!(est, 0);
        } else {
            assert!(est > 0);
        }
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn kani_filter_view_panic_free_and_probes_bounded() {
    let bpk: u32 = kani::any();
    let k = probes_for(bpk);
    assert!((1..=MAX_PROBES).contains(&k));

    let raw: [u8; 25] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    // Cover invalid `k` (`0` and `> MAX_PROBES`) and valid probe loops (`1..=4`) without
    // unrolling 30 symbolic 64-bit remainder circuits in CBMC.
    kani::assume(raw[0] <= 4 || raw[0] > MAX_PROBES);
    let slice = &raw[..len];

    let hash: u64 = kani::any();
    let distinct_keys: u64 = kani::any();
    if let Ok(view) = BloomView::view(slice) {
        assert!((1..=MAX_PROBES).contains(&view.k()));
        assert!(view.bits() >= 64 && (view.bits() & 63) == 0);
        let _ = view.may_contain(hash);
    }
    if let Ok(view) = BloomView::view_for_keys(slice, distinct_keys) {
        assert!(view.bits() >= distinct_keys);
        let _ = view.may_contain(hash);
    }
}

#[kani::proof]
#[kani::unwind(9)]
fn kani_filter_zero_false_negatives() {
    let bpk: u32 = kani::any();
    // Covers `k in 1..=7` including RizzDB's production default (`bpk = 10`, `k = 7`).
    kani::assume((1..=10).contains(&bpk));
    let k = probes_for(bpk);
    assert!((1..=7).contains(&k));

    const BITS: u64 = 128;
    let mut words = [0u64; 2];

    let h_a: u64 = kani::any();
    let h_b: u64 = kani::any();
    for h in [h_a, h_b] {
        let mut pos = h & 0xFFFF_FFFF;
        let hi = (h >> 32) | 1;
        for _ in 0..k {
            let b = pos & (BITS - 1);
            words[(b >> 6) as usize] |= 1u64 << (b & 63);
            pos = pos.wrapping_add(hi);
        }
    }

    let mut encoded = [0u8; 25];
    encoded[0] = k;
    encoded[1..9].copy_from_slice(&BITS.to_le_bytes());
    encoded[9..17].copy_from_slice(&words[0].to_le_bytes());
    encoded[17..25].copy_from_slice(&words[1].to_le_bytes());

    let view = BloomView::view_for_keys(&encoded, 2).expect("valid encoded filter");
    assert!(view.may_contain(h_a));
    assert!(view.may_contain(h_b));
}

#[kani::proof]
fn kani_mvcc_flush_retention_preserves_every_active_snapshot() {
    let ts0: u64 = kani::any();
    let ts1: u64 = kani::any();
    let ts2: u64 = kani::any();
    kani::assume(ts0 > ts1 && ts1 > ts2);

    let version_horizon: u64 = kani::any();
    let freeze_ts: u64 = kani::any();
    let snap_ts: u64 = kani::any();
    kani::assume(snap_ts >= version_horizon);

    let horizon = version_horizon.min(freeze_ts);

    let (keep0, flag0) = should_keep_version(ts0, horizon, false);
    let (keep1, flag1) = should_keep_version(ts1, horizon, flag0);
    let (keep2, _flag2) = should_keep_version(ts2, horizon, flag1);

    let orig_visible = if is_version_visible(ts0, snap_ts) {
        Some(ts0)
    } else if is_version_visible(ts1, snap_ts) {
        Some(ts1)
    } else if is_version_visible(ts2, snap_ts) {
        Some(ts2)
    } else {
        None
    };

    let kept_visible = if keep0 && is_version_visible(ts0, snap_ts) {
        Some(ts0)
    } else if keep1 && is_version_visible(ts1, snap_ts) {
        Some(ts1)
    } else if keep2 && is_version_visible(ts2, snap_ts) {
        Some(ts2)
    } else {
        None
    };

    assert_eq!(kept_visible, orig_visible);
}

#[kani::proof]
fn kani_mvcc_compaction_retention_and_base_tombstone_soundness() {
    let ts0: u64 = kani::any();
    let ts1: u64 = kani::any();
    let ts2: u64 = kani::any();
    kani::assume(ts0 > ts1 && ts1 > ts2);

    let put0: bool = kani::any();
    let put1: bool = kani::any();
    let put2: bool = kani::any();
    let at_base: bool = kani::any();
    let lower_has_put: bool = kani::any();
    // When `at_base == true`, no lower LSM level holds the key.
    if at_base {
        kani::assume(!lower_has_put);
    }

    let horizon: u64 = kani::any();
    let snap_ts: u64 = kani::any();
    kani::assume(snap_ts >= horizon);

    let (keep0, f0, _) = should_keep_compaction_version(ts0, horizon, false, put0, at_base);
    let (keep1, f1, _) = should_keep_compaction_version(ts1, horizon, f0, put1, at_base);
    let (keep2, _, _) = should_keep_compaction_version(ts2, horizon, f1, put2, at_base);

    // Visible value (Some(ts) for a live Put, None for Tombstone or absent) before compaction.
    let orig_live = if is_version_visible(ts0, snap_ts) {
        if put0 { Some(ts0) } else { None }
    } else if is_version_visible(ts1, snap_ts) {
        if put1 { Some(ts1) } else { None }
    } else if is_version_visible(ts2, snap_ts) {
        if put2 { Some(ts2) } else { None }
    } else if lower_has_put {
        Some(0)
    } else {
        None
    };

    // Visible value after compaction.
    let kept_live = if keep0 && is_version_visible(ts0, snap_ts) {
        if put0 { Some(ts0) } else { None }
    } else if keep1 && is_version_visible(ts1, snap_ts) {
        if put1 { Some(ts1) } else { None }
    } else if keep2 && is_version_visible(ts2, snap_ts) {
        if put2 { Some(ts2) } else { None }
    } else if lower_has_put {
        Some(0)
    } else {
        None
    };

    assert_eq!(kept_live, orig_live);
}
