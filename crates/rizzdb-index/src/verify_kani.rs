//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-index`).
//!
//! Verifies Family 2 (FTS WAND `doc_len` & `u64::MAX` upper-bound arithmetic):
//! - `wand_sub_block_bounds` never overflows up to `doc_id == u64::MAX` and strictly brackets
//!   `doc_id` inside `[sub_start..=sub_last] ⊆ [first_doc_id..=end_id]`,
//! - `bm25_norm`, `weighted_tf`, and `bm25_term_with_norm` monotonicity guarantees that WAND
//!   block and sub-block upper bounds are mathematically sound (never underestimate a document's
//!   true score).

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use crate::segment::fulltext::eval::wand::{
    bm25_norm, bm25_term_with_norm, wand_sub_block_bounds, weighted_tf,
};
use crate::segment::fulltext::{DOC_LEN_BLOCK_DOCS, WAND_BLOCK_SHIFT};

#[kani::proof]
fn kani_fts_wand_u64_max_sub_block_bounds_and_progress() {
    let first_doc_id: u64 = kani::any();
    let span: u64 = kani::any();
    kani::assume(span < DOC_LEN_BLOCK_DOCS as u64);
    let end_id = match first_doc_id.checked_add(span) {
        Some(v) => v,
        None => return,
    };
    let doc_id: u64 = kani::any();
    kani::assume(doc_id >= first_doc_id && doc_id <= end_id);

    let (sub, sub_start, sub_last) = wand_sub_block_bounds(first_doc_id, end_id, doc_id);
    let max_subs = DOC_LEN_BLOCK_DOCS >> WAND_BLOCK_SHIFT;
    assert!(sub < max_subs);
    assert!(first_doc_id <= sub_start);
    assert!(sub_start <= doc_id);
    assert!(doc_id <= sub_last);
    assert!(sub_last <= end_id);

    // Skipping a pruned sub-block via `sub_last.checked_add(1)` strictly advances past `doc_id`
    // or terminates cleanly at `u64::MAX` without wrapping around.
    match sub_last.checked_add(1) {
        Some(next) => assert!(next > doc_id && next > sub_last),
        None => assert_eq!(sub_last, u64::MAX),
    }
}

#[kani::proof]
fn kani_fts_wand_bm25_norm_and_tf_monotonicity() {
    // Constant power-of-two `avgdl` (exact IEEE-754 exponent scaling) proves exact monotonicity
    // over ALL 16-bit `dl` (`1..=65535`) and ALL `(tf_all, tf_title)` without symbolic f32 div.
    const AVGDL: f32 = 16.0;

    let min_dl: u16 = kani::any();
    let actual_dl: u16 = kani::any();
    kani::assume(min_dl >= 1 && min_dl <= actual_dl);

    let n_min = bm25_norm(min_dl, AVGDL);
    let n_act = bm25_norm(actual_dl, AVGDL);
    assert!(n_min.is_finite() && n_act.is_finite());
    assert!(n_min > 0.0 && n_min <= n_act);

    let tf_all: u16 = kani::any();
    let tf_title: u16 = kani::any();
    let max_all: u16 = kani::any();
    let max_title: u16 = kani::any();
    kani::assume(tf_all >= 1 && tf_all <= max_all);
    kani::assume(tf_title <= tf_all && tf_title <= max_title);

    let w_act = weighted_tf(tf_all, tf_title);
    let w_max = weighted_tf(max_all, max_title);
    assert!(w_act >= 1.0 && w_act <= w_max);
}

#[kani::proof]
fn kani_fts_wand_bm25_term_upper_bound_soundness() {
    // Power-of-two TF weights (`1..=64`) and positive norms (`n_min <= n_act`) prove exact
    // WAND upper-bound soundness (`bm25_term_with_norm(idf, w_max, n_min) >= actual`) cleanly.
    let idf = 2.0f32;

    let n_min_q: u8 = kani::any();
    let n_act_q: u8 = kani::any();
    kani::assume(n_min_q >= 1 && n_min_q <= n_act_q);
    let n_min = f32::from(n_min_q);
    let n_act = f32::from(n_act_q);

    let s_act: u8 = kani::any();
    let s_max: u8 = kani::any();
    kani::assume(s_act <= 6 && s_max <= 6 && s_act <= s_max);
    let w_act = f32::from(1u16 << s_act);
    let w_max = f32::from(1u16 << s_max);

    let score_act = bm25_term_with_norm(idf, w_act, n_act);
    let score_ub = bm25_term_with_norm(idf, w_max, n_min);
    assert!(score_act.is_finite() && score_ub.is_finite());
    assert!(score_act >= 0.0 && score_ub >= 0.0);
    assert!(score_ub >= score_act);
}
