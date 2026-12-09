//! Exact Block-Max WAND top-K BM25 scoring over 128-document blocks (`ADR-0046`).
//!
//! Removes any fixed candidate truncation cap while skipping non-competitive 128-doc blocks and
//! lower `tf_weight` tiers using exact per-block minimum document lengths (`block_min_dl`).

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use rizzdb_base::sync::Arc;
use roaring::RoaringBitmap;

/// Shift for Block-Max WAND document-length blocks (`1 << 7 = 128` docs per block).
pub(super) const WAND_BLOCK_SHIFT: u32 = 7;

/// Number of contiguous `doc_id`s per Block-Max WAND block.
pub(super) const WAND_BLOCK_SIZE: u32 = 1 << WAND_BLOCK_SHIFT;

const BM25_K1: f32 = 1.2;
const BM25_B: f32 = 0.75;

/// Borrowed or owned roaring bitmap for a resolved query token (avoids cloning unexpanded exact
/// postings out of the disk segment cache).
pub(super) enum TokenBitmap {
    Shared(Arc<RoaringBitmap>),
    Owned(RoaringBitmap),
}

impl TokenBitmap {
    #[inline]
    pub(super) fn as_ref(&self) -> &RoaringBitmap {
        match self {
            Self::Shared(arc) => arc.as_ref(),
            Self::Owned(bm) => bm,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> u64 {
        self.as_ref().len()
    }

    pub(super) fn into_owned(self) -> RoaringBitmap {
        match self {
            Self::Shared(arc) => arc.as_ref().clone(),
            Self::Owned(bm) => bm,
        }
    }
}

/// Resolved posting bitmaps for one query token.
pub(super) struct ResolvedToken {
    pub(super) bitmap: TokenBitmap,
    pub(super) exact: Option<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>)>,
    pub(super) expanded: Vec<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>, f32)>,
}

#[derive(Clone, Copy)]
struct ScoredDoc {
    score: f32,
    doc_id: u32,
}

impl PartialEq for ScoredDoc {
    fn eq(&self, other: &Self) -> bool {
        self.doc_id == other.doc_id && self.score.to_bits() == other.score.to_bits()
    }
}

impl Eq for ScoredDoc {}

// Min-heap ordering: smallest score (and largest doc_id on tie) at the top so we can pop it
// when the heap exceeds `limit`.
impl Ord for ScoredDoc {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}

impl PartialOrd for ScoredDoc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Computes `block_min_dl` (minimum non-zero `doc_lengths[d]` per 128-doc block) and
/// `global_min_dl` in one linear pass over `doc_lengths`.
pub(super) fn rebuild_block_min_dl(doc_lengths: &[u16]) -> (Vec<u16>, u16) {
    let n_blocks = doc_lengths.len().div_ceil(WAND_BLOCK_SIZE as usize);
    let mut blocks = Vec::with_capacity(n_blocks);
    let mut global_min = 0u16;
    for chunk in doc_lengths.chunks(WAND_BLOCK_SIZE as usize) {
        let mut bmin = 0u16;
        for &dl in chunk {
            if dl > 0 && (bmin == 0 || dl < bmin) {
                bmin = dl;
            }
        }
        if bmin > 0 && (global_min == 0 || bmin < global_min) {
            global_min = bmin;
        }
        blocks.push(bmin);
    }
    (blocks, global_min)
}

/// Recomputes `block_min_dl[block]` from `doc_lengths` after the minimum-length doc in that block
/// was removed.
pub(super) fn recompute_single_block_min(doc_lengths: &[u16], block: usize) -> u16 {
    let start = block << WAND_BLOCK_SHIFT;
    if start >= doc_lengths.len() {
        return 0;
    }
    let end = (start + WAND_BLOCK_SIZE as usize).min(doc_lengths.len());
    let mut bmin = 0u16;
    for &dl in &doc_lengths[start..end] {
        if dl > 0 && (bmin == 0 || dl < bmin) {
            bmin = dl;
        }
    }
    bmin
}

/// Recomputes `global_min_dl` from `block_min_dl`.
pub(super) fn recompute_global_min(block_min_dl: &[u16]) -> u16 {
    let mut gmin = 0u16;
    for &bmin in block_min_dl {
        if bmin > 0 && (gmin == 0 || bmin < gmin) {
            gmin = bmin;
        }
    }
    gmin
}

#[inline]
pub(super) fn bm25_term(idf: f32, tf_weight: f32, dl: u16, avgdl: f32) -> f32 {
    let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * f32::from(dl.max(1)) / avgdl);
    idf * (tf_weight * (BM25_K1 + 1.0)) / (tf_weight + norm)
}

#[inline]
fn doc_len_of(doc_lengths: &[u16], doc_id: u32) -> u16 {
    doc_lengths
        .get(doc_id as usize)
        .copied()
        .unwrap_or(1)
        .max(1)
}

#[inline]
fn block_min_dl_of(block_min_dl: &[u16], block: usize) -> u16 {
    block_min_dl
        .get(block)
        .copied()
        .filter(|&v| v > 0)
        .unwrap_or(1)
}

/// Bit-exact largest `dl` (`0..=u16::MAX`) such that `bm25_term(idf, tf_weight, dl, avgdl) >=
/// threshold`. Returns `0` when even `dl = 1` cannot reach `threshold`.
fn max_competitive_dl(idf: f32, tf_weight: f32, avgdl: f32, threshold: f32) -> u16 {
    if threshold <= 0.0 {
        return u16::MAX;
    }
    if bm25_term(idf, tf_weight, 1, avgdl) < threshold {
        return 0;
    }
    if bm25_term(idf, tf_weight, u16::MAX, avgdl) >= threshold {
        return u16::MAX;
    }
    let ratio = idf * (tf_weight * (BM25_K1 + 1.0)) / threshold - tf_weight;
    let est = ((ratio / BM25_K1 - (1.0 - BM25_B)) * avgdl / BM25_B).ceil();
    let mut dl_cap = if !est.is_finite() || est <= 1.0 {
        1u16
    } else if est >= f32::from(u16::MAX) {
        u16::MAX
    } else {
        est as u16
    };
    while dl_cap < u16::MAX && bm25_term(idf, tf_weight, dl_cap + 1, avgdl) >= threshold {
        dl_cap += 1;
    }
    while dl_cap > 0 && bm25_term(idf, tf_weight, dl_cap, avgdl) < threshold {
        dl_cap -= 1;
    }
    dl_cap
}

#[inline]
fn heap_push_top_k(heap: &mut BinaryHeap<ScoredDoc>, limit: usize, item: ScoredDoc) -> bool {
    if heap.len() < limit {
        heap.push(item);
        true
    } else if let Some(top) = heap.peek()
        && item < *top
    {
        // Min-heap: smaller `Ord` means HIGHER score (or smaller doc_id on exact tie).
        heap.pop();
        heap.push(item);
        true
    } else {
        false
    }
}

/// Scores a single constant-`tf_weight` candidate bitmap using exact 128-doc block skipping.
#[allow(clippy::too_many_arguments)]
fn score_single_tier(
    tier_bm: &RoaringBitmap,
    idf: f32,
    tf_weight: f32,
    avgdl: f32,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    global_min_dl: u16,
    limit: usize,
    heap: &mut BinaryHeap<ScoredDoc>,
) {
    if tier_bm.is_empty() {
        return;
    }
    let mut dl_cap: u16 = if heap.len() == limit {
        let worst = heap.peek().expect("non-empty heap").score;
        if bm25_term(idf, tf_weight, global_min_dl, avgdl) < worst {
            return;
        }
        let cap = max_competitive_dl(idf, tf_weight, avgdl, worst);
        if cap == 0 {
            return;
        }
        cap
    } else {
        u16::MAX
    };

    let mut iter = tier_bm.iter();
    let mut pending = iter.next();
    while let Some(first_doc) = pending {
        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);

        if heap.len() == limit {
            let bmin = block_min_dl_of(block_min_dl, block);
            if bmin > dl_cap {
                match block_end {
                    Some(next_start) => {
                        iter.advance_to(next_start);
                        pending = iter.next();
                        continue;
                    }
                    None => break,
                }
            }
            if bmin == dl_cap {
                let worst = *heap.peek().expect("non-empty heap");
                if bm25_term(idf, tf_weight, bmin, avgdl) == worst.score && first_doc > worst.doc_id
                {
                    match block_end {
                        Some(next_start) => {
                            iter.advance_to(next_start);
                            pending = iter.next();
                            continue;
                        }
                        None => break,
                    }
                }
            }
        }

        let mut cur = Some(first_doc);
        pending = None;
        while let Some(doc_id) = cur {
            if block_end.is_some_and(|end| doc_id >= end) {
                pending = Some(doc_id);
                break;
            }
            let dl = doc_len_of(doc_lengths, doc_id);
            if heap.len() < limit || dl <= dl_cap {
                let score = bm25_term(idf, tf_weight, dl, avgdl);
                if heap_push_top_k(heap, limit, ScoredDoc { score, doc_id }) && heap.len() == limit
                {
                    let worst = heap.peek().expect("non-empty heap").score;
                    dl_cap = max_competitive_dl(idf, tf_weight, avgdl, worst);
                    if dl_cap < global_min_dl {
                        return;
                    }
                }
            }
            cur = iter.next();
        }
    }
}

/// Exact tiered Block-Max WAND scorer for single-token queries.
#[allow(clippy::too_many_arguments)]
fn score_single_token(
    matched: &RoaringBitmap,
    rt: &ResolvedToken,
    idf: f32,
    avgdl: f32,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    global_min_dl: u16,
    limit: usize,
) -> Vec<(u32, f32)> {
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let gmin = global_min_dl.max(1);

    let can_tier_compete = |heap: &BinaryHeap<ScoredDoc>, tf_weight: f32| -> bool {
        if heap.len() < limit {
            return true;
        }
        let worst = heap.peek().expect("non-empty heap").score;
        bm25_term(idf, tf_weight, gmin, avgdl) >= worst
    };

    // 1. Exact matches (`tf_weight = 2.4` in title, `1.2` in body).
    if let Some((exact_bm, title_bm)) = &rt.exact {
        if rt.expanded.is_empty() {
            // Every doc in `matched` is already an exact match: zero `exact_bm` intersection!
            if let Some(tb) = title_bm {
                let exact_title = matched & tb.as_ref();
                score_single_tier(
                    &exact_title,
                    idf,
                    2.4,
                    avgdl,
                    doc_lengths,
                    block_min_dl,
                    gmin,
                    limit,
                    &mut heap,
                );
                if can_tier_compete(&heap, 1.2) {
                    let exact_body = matched - &exact_title;
                    score_single_tier(
                        &exact_body,
                        idf,
                        1.2,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        limit,
                        &mut heap,
                    );
                }
            } else {
                score_single_tier(
                    matched,
                    idf,
                    1.2,
                    avgdl,
                    doc_lengths,
                    block_min_dl,
                    gmin,
                    limit,
                    &mut heap,
                );
            }
        } else {
            let exact_matched = matched & exact_bm.as_ref();
            if !exact_matched.is_empty() {
                if let Some(tb) = title_bm {
                    let exact_title = &exact_matched & tb.as_ref();
                    score_single_tier(
                        &exact_title,
                        idf,
                        2.4,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        limit,
                        &mut heap,
                    );
                    if can_tier_compete(&heap, 1.2) {
                        let exact_body = &exact_matched - &exact_title;
                        score_single_tier(
                            &exact_body,
                            idf,
                            1.2,
                            avgdl,
                            doc_lengths,
                            block_min_dl,
                            gmin,
                            limit,
                            &mut heap,
                        );
                    }
                } else if can_tier_compete(&heap, 1.2) {
                    score_single_tier(
                        &exact_matched,
                        idf,
                        1.2,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        limit,
                        &mut heap,
                    );
                }
            }
        }
    }

    // 2. Expanded matches (prefix `0.75` or typo `0.55`), only if any expanded tier can beat heap.
    if !rt.expanded.is_empty() {
        let max_mult = rt
            .expanded
            .iter()
            .map(|(_, _, m)| *m)
            .fold(0.0_f32, f32::max);
        let any_exp_title = rt.expanded.iter().any(|(_, tb, _)| tb.is_some());
        let max_exp_tf = if any_exp_title {
            max_mult * 1.8
        } else {
            max_mult
        };

        if can_tier_compete(&heap, max_exp_tf) {
            let non_exact_owned;
            let non_exact: &RoaringBitmap = if let Some((exact_bm, _)) = &rt.exact {
                non_exact_owned = matched - exact_bm.as_ref();
                &non_exact_owned
            } else {
                matched
            };
            if !non_exact.is_empty() {
                // Fast common case: all expanded entries share one multiplier (all prefix or all
                // typo), so we union their title bitmaps once and score two pure tiers.
                let uniform_mult = rt
                    .expanded
                    .iter()
                    .all(|(_, _, m)| m.to_bits() == max_mult.to_bits());
                if uniform_mult {
                    let mut exp_title = RoaringBitmap::new();
                    if any_exp_title && can_tier_compete(&heap, max_mult * 1.8) {
                        for (_, tb, _) in &rt.expanded {
                            if let Some(t) = tb {
                                exp_title |= t.as_ref();
                            }
                        }
                        exp_title &= non_exact;
                        score_single_tier(
                            &exp_title,
                            idf,
                            max_mult * 1.8,
                            avgdl,
                            doc_lengths,
                            block_min_dl,
                            gmin,
                            limit,
                            &mut heap,
                        );
                    }
                    if can_tier_compete(&heap, max_mult) {
                        if exp_title.is_empty() && !any_exp_title {
                            score_single_tier(
                                non_exact,
                                idf,
                                max_mult,
                                avgdl,
                                doc_lengths,
                                block_min_dl,
                                gmin,
                                limit,
                                &mut heap,
                            );
                        } else {
                            let exp_body = non_exact - &exp_title;
                            score_single_tier(
                                &exp_body,
                                idf,
                                max_mult,
                                avgdl,
                                doc_lengths,
                                block_min_dl,
                                gmin,
                                limit,
                                &mut heap,
                            );
                        }
                    }
                } else {
                    // Mixed multipliers fallback: still block-max pruned per 128-doc block.
                    let mut iter = non_exact.iter();
                    let mut pending = iter.next();
                    while let Some(first_doc) = pending {
                        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
                        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
                        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);
                        if heap.len() == limit {
                            let bmin = block_min_dl_of(block_min_dl, block);
                            let worst = heap.peek().expect("non-empty heap").score;
                            if bm25_term(idf, max_exp_tf, bmin, avgdl) < worst {
                                match block_end {
                                    Some(next_start) => {
                                        iter.advance_to(next_start);
                                        pending = iter.next();
                                        continue;
                                    }
                                    None => break,
                                }
                            }
                        }
                        let mut cur = Some(first_doc);
                        pending = None;
                        while let Some(doc_id) = cur {
                            if block_end.is_some_and(|end| doc_id >= end) {
                                pending = Some(doc_id);
                                break;
                            }
                            let dl = doc_len_of(doc_lengths, doc_id);
                            let mut tf_weight = 0.0_f32;
                            for (exp_bm, title_bm, mult) in &rt.expanded {
                                if exp_bm.contains(doc_id) {
                                    let in_title =
                                        title_bm.as_ref().is_some_and(|tb| tb.contains(doc_id));
                                    let w = if in_title { *mult * 1.8 } else { *mult };
                                    if w > tf_weight {
                                        tf_weight = w;
                                    }
                                }
                            }
                            if tf_weight > 0.0 {
                                let score = bm25_term(idf, tf_weight, dl, avgdl);
                                heap_push_top_k(&mut heap, limit, ScoredDoc { score, doc_id });
                            }
                            cur = iter.next();
                        }
                    }
                }
            }
        }
    }

    finish_heap(heap, limit)
}

/// Forward-advancing cursor over a `RoaringBitmap` for O(1)-amortized block intersection checks.
struct BlockCursor<'a> {
    iter: roaring::bitmap::Iter<'a>,
    cur: Option<u32>,
}

impl<'a> BlockCursor<'a> {
    fn new(bm: &'a RoaringBitmap) -> Self {
        let mut iter = bm.iter();
        let cur = iter.next();
        Self { iter, cur }
    }

    /// Returns `true` if the underlying bitmap contains any doc in `[block_start, block_end)`.
    #[inline]
    fn has_in_block(&mut self, block_start: u32, block_end: Option<u32>) -> bool {
        if let Some(d) = self.cur
            && d < block_start
        {
            self.iter.advance_to(block_start);
            self.cur = self.iter.next();
        }
        match (self.cur, block_end) {
            (Some(d), Some(end)) => d < end,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// Exact Block-Max WAND scorer for multi-token queries (`resolved.len() >= 2`).
#[allow(clippy::too_many_arguments)]
fn score_multi_token(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    idfs: &[f32],
    avgdl: f32,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    limit: usize,
) -> Vec<(u32, f32)> {
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let m = resolved.len();

    let mut exact_all_cursors: Vec<Option<BlockCursor<'_>>> = resolved
        .iter()
        .map(|rt| {
            if rt.expanded.is_empty() {
                None
            } else {
                rt.exact.as_ref().map(|(all, _)| BlockCursor::new(all))
            }
        })
        .collect();
    let mut exact_title_cursors: Vec<Option<BlockCursor<'_>>> = resolved
        .iter()
        .map(|rt| {
            rt.exact
                .as_ref()
                .and_then(|(_, tb)| tb.as_ref().map(|t| BlockCursor::new(t)))
        })
        .collect();
    let expanded_max_tf: Vec<f32> = resolved
        .iter()
        .map(|rt| {
            rt.expanded
                .iter()
                .map(|(_, tb, mult)| if tb.is_some() { *mult * 1.8 } else { *mult })
                .fold(0.0_f32, f32::max)
        })
        .collect();

    let mut block_has_exact_all = vec![false; m];
    let mut block_has_exact_title = vec![false; m];
    let mut block_max_tf = vec![0.0_f32; m];

    let mut iter = matched.iter();
    let mut pending = iter.next();
    while let Some(first_doc) = pending {
        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);

        let bmin = block_min_dl_of(block_min_dl, block);
        let mut block_upper = 0.0_f32;
        for t in 0..m {
            let has_title = exact_title_cursors[t]
                .as_mut()
                .is_some_and(|c| c.has_in_block(block_start, block_end));
            let has_all = if resolved[t].expanded.is_empty() {
                resolved[t].exact.is_some()
            } else {
                exact_all_cursors[t]
                    .as_mut()
                    .is_some_and(|c| c.has_in_block(block_start, block_end))
            };
            block_has_exact_title[t] = has_title;
            block_has_exact_all[t] = has_all;
            let tf_upper = if has_title {
                2.4
            } else if has_all {
                1.2_f32.max(expanded_max_tf[t])
            } else {
                expanded_max_tf[t]
            };
            block_max_tf[t] = tf_upper;
            if tf_upper > 0.0 {
                block_upper += bm25_term(idfs[t], tf_upper, bmin, avgdl);
            }
        }

        if heap.len() == limit {
            let worst = *heap.peek().expect("non-empty heap");
            if block_upper < worst.score || (block_upper == worst.score && first_doc > worst.doc_id)
            {
                match block_end {
                    Some(next_start) => {
                        iter.advance_to(next_start);
                        pending = iter.next();
                        continue;
                    }
                    None => break,
                }
            }
        }

        let mut cur = Some(first_doc);
        pending = None;
        while let Some(doc_id) = cur {
            if block_end.is_some_and(|end| doc_id >= end) {
                pending = Some(doc_id);
                break;
            }
            let dl = doc_len_of(doc_lengths, doc_id);
            let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * f32::from(dl) / avgdl);

            // Fast doc-length upper bound check before any bitmap membership probes.
            if heap.len() == limit {
                let mut doc_upper = 0.0_f32;
                for t in 0..m {
                    let tf_u = block_max_tf[t];
                    if tf_u > 0.0 {
                        doc_upper += idfs[t] * (tf_u * (BM25_K1 + 1.0)) / (tf_u + norm);
                    }
                }
                let worst = *heap.peek().expect("non-empty heap");
                if doc_upper < worst.score || (doc_upper == worst.score && doc_id > worst.doc_id) {
                    cur = iter.next();
                    continue;
                }
            }

            let mut score = 0.0_f32;
            for t in 0..m {
                let rt = &resolved[t];
                let mut tf_weight = 0.0_f32;
                let exact_hit = if rt.expanded.is_empty() {
                    rt.exact.is_some()
                } else {
                    block_has_exact_all[t]
                        && rt
                            .exact
                            .as_ref()
                            .is_some_and(|(all, _)| all.contains(doc_id))
                };
                if exact_hit {
                    let in_title = block_has_exact_title[t]
                        && rt
                            .exact
                            .as_ref()
                            .and_then(|(_, tb)| tb.as_ref())
                            .is_some_and(|tb| tb.contains(doc_id));
                    tf_weight = if in_title { 2.4 } else { 1.2 };
                } else {
                    for (exp_bm, title_bm, mult) in &rt.expanded {
                        if exp_bm.contains(doc_id) {
                            let in_title = title_bm.as_ref().is_some_and(|tb| tb.contains(doc_id));
                            let w = if in_title { *mult * 1.8 } else { *mult };
                            if w > tf_weight {
                                tf_weight = w;
                            }
                        }
                    }
                }
                if tf_weight > 0.0 {
                    score += idfs[t] * (tf_weight * (BM25_K1 + 1.0)) / (tf_weight + norm);
                }
            }
            heap_push_top_k(&mut heap, limit, ScoredDoc { score, doc_id });
            cur = iter.next();
        }
    }

    finish_heap(heap, limit)
}

fn finish_heap(heap: BinaryHeap<ScoredDoc>, limit: usize) -> Vec<(u32, f32)> {
    let mut top_docs: Vec<(u32, f32)> = heap
        .into_sorted_vec()
        .into_iter()
        .map(|d| (d.doc_id, d.score))
        .collect();
    // `into_sorted_vec` sorts ascending by `Ord`, which is descending by `score`, ascending by `doc_id`.
    top_docs.truncate(limit);
    top_docs
}

/// Scores `matched` documents with exact Block-Max WAND BM25 and returns up to `limit`
/// `(doc_id, score)` pairs in descending score order (tie-breaking by ascending `doc_id`).
#[allow(clippy::too_many_arguments)]
pub(super) fn score_top_k(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    global_min_dl: u16,
    limit: usize,
) -> Vec<(u32, f32)> {
    if limit == 0 || matched.is_empty() || resolved.is_empty() {
        return Vec::new();
    }
    let n_docs = doc_count as f32;
    let avgdl = (total_doc_len as f32 / n_docs).max(1.0);
    let idfs: Vec<f32> = resolved
        .iter()
        .map(|rt| {
            let df = rt.bitmap.len() as f32;
            ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1)
        })
        .collect();

    if resolved.len() == 1 {
        score_single_token(
            matched,
            &resolved[0],
            idfs[0],
            avgdl,
            doc_lengths,
            block_min_dl,
            global_min_dl,
            limit,
        )
    } else {
        score_multi_token(
            matched,
            resolved,
            &idfs,
            avgdl,
            doc_lengths,
            block_min_dl,
            limit,
        )
    }
}

/// Scores `matched` documents with exact BM25 using a custom document-length lookup (used for
/// MVCC / uncommitted-write overlays and sparse `doc_id >= MAX_DENSE_DOC_LENGTHS` indexes).
#[allow(clippy::too_many_arguments)]
pub(super) fn score_top_k_with_dl_fn(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_len: impl Fn(u32) -> u16,
    limit: usize,
) -> Vec<(u32, f32)> {
    if limit == 0 || matched.is_empty() || resolved.is_empty() || doc_count == 0 {
        return Vec::new();
    }
    let n_docs = doc_count as f32;
    let avgdl = (total_doc_len as f32 / n_docs).max(1.0);
    let idfs: Vec<f32> = resolved
        .iter()
        .map(|rt| {
            let df = rt.bitmap.len() as f32;
            ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1)
        })
        .collect();
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    for doc_id in matched.iter() {
        let dl = doc_len(doc_id).max(1);
        let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * f32::from(dl) / avgdl);
        let mut score = 0.0_f32;
        for (rt, &idf) in resolved.iter().zip(&idfs) {
            let mut tf_weight = 0.0_f32;
            if let Some((exact_bm, title_bm)) = &rt.exact
                && exact_bm.contains(doc_id)
            {
                let in_title = title_bm.as_ref().is_some_and(|tb| tb.contains(doc_id));
                tf_weight = if in_title { 2.4 } else { 1.2 };
            } else {
                for (exp_bm, title_bm, mult) in &rt.expanded {
                    if exp_bm.contains(doc_id) {
                        let in_title = title_bm.as_ref().is_some_and(|tb| tb.contains(doc_id));
                        let w = if in_title { *mult * 1.8 } else { *mult };
                        if w > tf_weight {
                            tf_weight = w;
                        }
                    }
                }
            }
            if tf_weight > 0.0 {
                score += idf * (tf_weight * (BM25_K1 + 1.0)) / (tf_weight + norm);
            }
        }
        heap_push_top_k(&mut heap, limit, ScoredDoc { score, doc_id });
    }
    finish_heap(heap, limit)
}

/// Brute-force full-corpus BM25 reference scorer used by differential unit tests to prove
/// [`score_top_k`] is bit-exact without any candidate cap.
#[cfg(test)]
pub(super) fn score_top_k_brute_force(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_lengths: &[u16],
    limit: usize,
) -> Vec<(u32, f32)> {
    score_top_k_with_dl_fn(
        matched,
        resolved,
        doc_count,
        total_doc_len,
        |doc_id| doc_len_of(doc_lengths, doc_id),
        limit,
    )
}
