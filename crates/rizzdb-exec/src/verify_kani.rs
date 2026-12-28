//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-exec`).
//!
//! Verifies Family 2 (boundary & overflow arithmetic):
//! - `WindowFrame` (`IntBound`, `clamp_nonneg_int_offset`, `clamp_frame_range`),
//! - `LAG` / `LEAD` offset & partition-index math up to `i64::MIN..=i64::MAX`,
//! - Sliding-rows ring-buffer window bounds,
//! - `PreAggJoin` star-schema cardinality product & `TopN` `offset + limit` retention arithmetic.

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use crate::pre_agg_join::{star_dim_product_and_cost, top_n_keep_bound};
use crate::window::frame::{
    clamp_frame_range, clamp_nonneg_int_offset, lag_lead_target_index, normalize_lag_lead_offset,
    sliding_rows_window,
};
use crate::window::spilled_frames::IntBound;

fn any_int_bound() -> IntBound {
    let tag: u8 = kani::any();
    kani::assume(tag < 5);
    match tag {
        0 => IntBound::UnboundedPreceding,
        1 => IntBound::Preceding(kani::any()),
        2 => IntBound::CurrentRow,
        3 => IntBound::Following(kani::any()),
        _ => IntBound::UnboundedFollowing,
    }
}

#[kani::proof]
fn kani_window_frame_bounds_overflow_free_and_in_range() {
    let raw_off: i64 = kani::any();
    let clamped = clamp_nonneg_int_offset(raw_off);
    assert_eq!(clamped.is_some(), raw_off >= 0);
    if let Some(off) = clamped {
        assert!(off >= 0);
    }

    let m: usize = kani::any();
    kani::assume(m <= (isize::MAX as usize));
    let i: usize = kani::any();
    if m > 0 {
        kani::assume(i < m);
    }
    let last = if m > 0 { (m - 1) as isize } else { 0 };
    let cur = i as isize;

    let start_b = any_int_bound();
    let end_b = any_int_bound();
    let fs = start_b.eval(cur, last);
    let fe = end_b.eval(cur, last);

    if let Some((lo, hi)) = clamp_frame_range(fs, fe, m) {
        assert!(m > 0);
        assert!(lo <= hi && hi < m);
    } else if m == 0 {
        // Empty partition always yields empty frame.
    } else {
        assert!(fs.max(0) > fe.min(last));
    }
}

#[kani::proof]
fn kani_window_lag_lead_and_sliding_ring_arithmetic() {
    let m: usize = kani::any();
    let i: usize = kani::any();
    kani::assume(m > 0 && i < m);
    let off: i64 = kani::any();
    let is_lead: bool = kani::any();

    // In-memory `LAG`/`LEAD` target index never wraps around `usize::MAX` or panics on `i64::MIN/MAX`.
    if let Some(idx) = lag_lead_target_index(i, off, is_lead, m) {
        assert!(idx < m);
        let expected = if is_lead {
            (i as i128) + i128::from(off)
        } else {
            (i as i128) - i128::from(off)
        };
        assert_eq!(idx as i128, expected);
    }

    // Spilled `LAG`/`LEAD` normalization handles `i64::MIN` without overflow and clamps `dist <= m`.
    let (eff_lead, dist) = normalize_lag_lead_offset(off, is_lead, m);
    assert!(dist <= m);
    if off == 0 {
        assert_eq!(dist, 0);
        assert_eq!(eff_lead, is_lead);
    }
    if off == i64::MIN {
        assert_eq!(eff_lead, !is_lead);
        assert_eq!(
            dist,
            usize::try_from(i64::MIN.unsigned_abs()).unwrap_or(m).min(m)
        );
    }

    // Sliding-rows ring-buffer window `[lo, hi)` is always non-empty, in-bounds, and bounded by
    // `min(m, n_pre + n_fol + 1)` without overflowing even at `usize::MAX`.
    let n_pre: usize = kani::any();
    let n_fol: usize = kani::any();
    let (lo, hi) = sliding_rows_window(i, m, n_pre, n_fol);
    assert!(lo <= i && i < hi && hi <= m);
    let width = hi - lo;
    let ring_cap = n_pre.saturating_add(n_fol).saturating_add(1).min(m);
    assert!(width >= 1 && width <= ring_cap);
}

#[kani::proof]
#[kani::unwind(5)]
fn kani_pre_agg_join_cardinality_and_top_n_limit_arithmetic() {
    let offset: Option<usize> = kani::any();
    let limit: usize = kani::any();
    let keep = top_n_keep_bound(offset, limit);
    assert!(keep >= limit);
    if let Some(off) = offset {
        assert!(keep >= off);
        if let Some(exact) = off.checked_add(limit) {
            assert_eq!(keep, exact);
        } else {
            assert_eq!(keep, usize::MAX);
        }
    } else {
        assert_eq!(keep, limit);
    }

    // Star-schema dimension cardinality product & fan-in cost check over arbitrary `u64` inputs.
    let n_dims: usize = kani::any();
    kani::assume((1..=3).contains(&n_dims));
    let dims: [u64; 3] = kani::any();
    let slice = &dims[..n_dims];
    let fact_rows: Option<u64> = kani::any();

    match star_dim_product_and_cost(slice, fact_rows) {
        None => {
            assert!(slice.contains(&0));
        }
        Some((prod, cost_ok)) => {
            assert!(prod >= 1);
            if n_dims == 1 {
                assert_eq!(prod, slice[0]);
                if fact_rows.is_none() {
                    // Single dimension with unknown fact estimate falls back to `fact = prod <= prod`.
                    assert!(cost_ok);
                }
            } else if cost_ok {
                assert!(prod <= 65_536);
            }
        }
    }
}
