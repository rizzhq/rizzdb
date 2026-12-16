//! Exact Block-Max WAND top-K Okapi BM25 scoring with true per-document term frequencies (`tf`)
//! over 128-document blocks (`ADR-0046`).
//!
//! Removes any fixed candidate truncation cap while skipping non-competitive 128-doc blocks and
//! lower `tf_weight` tiers using exact per-block minimum document lengths (`block_min_dl`) and
//! exact per-block maximum term frequencies (`extra_tf`), guaranteeing bit-identical results to
//! full-corpus brute-force Okapi BM25.

use rizzdb_core::ctx::Resources;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

use rizzdb_sync::sync::Arc;
use roaring::RoaringBitmap;

use super::disk::PostingList;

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

/// Resolved posting lists (roaring bitmaps + compact `extra_tf`) for one query token.
pub(super) struct ResolvedToken {
    pub(super) bitmap: TokenBitmap,
    pub(super) exact: Option<(PostingList, Option<PostingList>)>,
    pub(super) expanded: Vec<(PostingList, Option<PostingList>, f32)>,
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
fn bm25_norm(dl: u16, avgdl: f32) -> f32 {
    BM25_K1 * (1.0 - BM25_B + BM25_B * f32::from(dl.max(1)) / avgdl)
}

/// Exact Okapi BM25 term contribution written in `1 / (1 + norm / tf_weight)` form so IEEE-754
/// round-to-nearest-even guarantees strict monotonicity in both `tf_weight` (non-decreasing) and
/// `norm` (non-increasing) across all positive finite `f32` inputs, preserving exact Block-Max
/// WAND upper-bound soundness even at very high term frequencies.
#[inline]
fn bm25_term_with_norm(idf: f32, tf_weight: f32, norm: f32) -> f32 {
    (idf * (BM25_K1 + 1.0)) / (1.0 + norm / tf_weight)
}

#[inline]
pub(super) fn bm25_term(idf: f32, tf_weight: f32, dl: u16, avgdl: f32) -> f32 {
    bm25_term_with_norm(idf, tf_weight, bm25_norm(dl, avgdl))
}

/// BM25F weighted term frequency: `tf_body + 2 * tf_title = tf_all + tf_title`.
#[inline]
fn weighted_tf(tf_all: u16, tf_title: u16) -> f32 {
    (u32::from(tf_all) + u32::from(tf_title)) as f32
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

/// Min-heap top-K collector that optionally retains every document tied at the `limit`-th score.
struct TopKCollector<'r> {
    res: &'r dyn Resources,
    limit: usize,
    include_ties: bool,
    heap: BinaryHeap<ScoredDoc>,
    ties: Vec<u32>,
    cancelled: Option<rizzdb_core::Error>,
}

impl<'r> TopKCollector<'r> {
    fn new(limit: usize, include_ties: bool, res: &'r dyn Resources) -> Self {
        Self {
            res,
            limit,
            include_ties,
            heap: BinaryHeap::with_capacity(limit.min(4096).saturating_add(1)),
            ties: Vec::new(),
            cancelled: None,
        }
    }

    #[inline]
    fn check_cancel(&mut self) -> bool {
        if self.cancelled.is_some() {
            return false;
        }
        if let Err(e) = self.res.check_cancel() {
            self.cancelled = Some(e);
            return false;
        }
        true
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.heap.len() == self.limit
    }

    #[inline]
    fn worst(&self) -> ScoredDoc {
        *self.heap.peek().expect("non-empty heap")
    }

    #[inline]
    fn can_prune(&self, upper: f32, first_doc: u32) -> bool {
        if !self.is_full() {
            return false;
        }
        let worst = self.worst();
        upper < worst.score
            || (!self.include_ties && upper == worst.score && first_doc > worst.doc_id)
    }

    /// Inserts `item` if competitive; returns `true` when `heap.len()` or the worst score in `heap`
    /// may have changed (so callers caching `dl_cap` know to recompute it).
    #[inline]
    fn push(&mut self, item: ScoredDoc) -> bool {
        if self.heap.len() < self.limit {
            self.heap.push(item);
            return true;
        }
        if !self.include_ties {
            if let Some(top) = self.heap.peek()
                && item < *top
            {
                // Min-heap: smaller `Ord` means HIGHER score (or smaller doc_id on exact tie).
                self.heap.pop();
                self.heap.push(item);
                return true;
            }
            return false;
        }
        let worst_score = self.heap.peek().expect("non-empty heap").score;
        match item.score.total_cmp(&worst_score) {
            Ordering::Greater => {
                let evicted = self.heap.pop().expect("non-empty heap");
                self.heap.push(item);
                let new_worst = self.heap.peek().expect("non-empty heap").score;
                if new_worst.total_cmp(&worst_score) == Ordering::Greater {
                    self.ties.clear();
                } else {
                    self.ties.push(evicted.doc_id);
                }
                true
            }
            Ordering::Equal => {
                self.ties.push(item.doc_id);
                false
            }
            Ordering::Less => false,
        }
    }

    fn finish(self) -> rizzdb_core::Result<Vec<(u32, f32)>> {
        if let Some(e) = self.cancelled {
            return Err(e);
        }
        let mut top_docs: Vec<(u32, f32)> = self
            .heap
            .into_sorted_vec()
            .into_iter()
            .map(|d| (d.doc_id, d.score))
            .collect();
        // `into_sorted_vec` sorts ascending by `Ord`, which is descending by `score`, ascending by `doc_id`.
        if !self.include_ties {
            top_docs.truncate(self.limit);
            return Ok(top_docs);
        }
        if !self.ties.is_empty()
            && let Some(&(_, cutoff)) = top_docs.last()
        {
            let cutoff_bits = cutoff.to_bits();
            let tie_start = top_docs
                .iter()
                .position(|&(_, s)| s.to_bits() == cutoff_bits)
                .unwrap_or(top_docs.len());
            top_docs.extend(self.ties.into_iter().map(|doc_id| (doc_id, cutoff)));
            top_docs[tie_start..].sort_unstable_by_key(|&(doc_id, _)| doc_id);
        }
        Ok(top_docs)
    }
}

/// Forward-advancing cursor over a sorted `extra_tf: &[(u32, u16)]` slice for O(1)-amortized
/// per-block slicing and skip checks.
struct ExtraTfCursor<'a> {
    slice: &'a [(u32, u16)],
    idx: usize,
}

impl<'a> ExtraTfCursor<'a> {
    #[inline]
    fn new(slice: &'a [(u32, u16)]) -> Self {
        Self { slice, idx: 0 }
    }

    /// Advances `self.idx` to the first entry with `doc_id >= target` using galloping search.
    #[inline]
    fn advance_to(&mut self, target: u32) {
        let len = self.slice.len();
        if self.idx >= len || self.slice[self.idx].0 >= target {
            return;
        }
        let mut step = 1usize;
        let mut hi = self.idx + step;
        while hi < len && self.slice[hi].0 < target {
            self.idx = hi;
            step <<= 1;
            hi = self.idx.saturating_add(step);
        }
        let end = hi.min(len);
        let rel = self.slice[self.idx..end].partition_point(|&(d, _)| d < target);
        self.idx += rel;
    }

    /// Returns `true` if `target` is present in `self.slice` (requires non-decreasing `target`).
    #[inline]
    fn contains_sorted(&mut self, target: u32) -> bool {
        self.advance_to(target);
        self.idx < self.slice.len() && self.slice[self.idx].0 == target
    }

    /// Returns the subslice of entries within `[block_start, block_end)` and the maximum `tf`
    /// among them (`0` if empty).
    #[inline]
    fn block_slice(&mut self, block_start: u32, block_end: Option<u32>) -> (&'a [(u32, u16)], u16) {
        self.advance_to(block_start);
        let start = self.idx;
        let mut end = start;
        let mut max_tf = 0u16;
        while end < self.slice.len() {
            let (d, tf) = self.slice[end];
            if block_end.is_some_and(|be| d >= be) {
                break;
            }
            if tf > max_tf {
                max_tf = tf;
            }
            end += 1;
        }
        (&self.slice[start..end], max_tf)
    }
}

#[inline]
fn lookup_tf_in_block(block_slice: &[(u32, u16)], doc_id: u32) -> u16 {
    if block_slice.is_empty() {
        return 1;
    }
    match block_slice.binary_search_by_key(&doc_id, |&(d, _)| d) {
        Ok(i) => block_slice[i].1,
        Err(_) => 1,
    }
}

/// Scores a single constant-`tf_weight` candidate bitmap using exact 128-doc block skipping,
/// optionally skipping any `doc_id` present in `skip_extra` (which was already scored with
/// `tf >= 2` in an earlier pass).
#[allow(clippy::too_many_arguments)]
fn score_single_tier(
    tier_bm: &RoaringBitmap,
    skip_extra: &[(u32, u16)],
    idf: f32,
    tf_weight: f32,
    avgdl: f32,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    global_min_dl: u16,
    collector: &mut TopKCollector<'_>,
) {
    if tier_bm.is_empty() {
        return;
    }
    let mut dl_cap: u16 = if collector.is_full() {
        let worst = collector.worst().score;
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

    let mut skip_cur = ExtraTfCursor::new(skip_extra);
    let has_skip = !skip_extra.is_empty();
    let mut iter = tier_bm.iter();
    let mut pending = iter.next();
    while let Some(first_doc) = pending {
        if !collector.check_cancel() {
            return;
        }
        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);

        if collector.is_full() {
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
            if !collector.include_ties && bmin == dl_cap {
                let worst = collector.worst();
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
            if has_skip && skip_cur.contains_sorted(doc_id) {
                cur = iter.next();
                continue;
            }
            let dl = doc_len_of(doc_lengths, doc_id);
            if !collector.is_full() || dl <= dl_cap {
                let score = bm25_term(idf, tf_weight, dl, avgdl);
                if collector.push(ScoredDoc { score, doc_id }) && collector.is_full() {
                    let worst = collector.worst().score;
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

/// Scores exact-match docs with `tf_all >= 2` (from `all.extra_tf`) using 128-doc block pruning.
#[allow(clippy::too_many_arguments)]
fn score_exact_high_tf(
    matched: &RoaringBitmap,
    all_pl: &PostingList,
    title_pl: Option<&PostingList>,
    idf: f32,
    avgdl: f32,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    collector: &mut TopKCollector<'_>,
) {
    let extra = all_pl.extra_tf.as_slice();
    if extra.is_empty() {
        return;
    }
    let title_same_as_all = title_pl.is_some_and(|t| {
        Arc::ptr_eq(&t.bm, &all_pl.bm) && Arc::ptr_eq(&t.extra_tf, &all_pl.extra_tf)
    });
    let mut idx = 0usize;
    while idx < extra.len() {
        if !collector.check_cancel() {
            return;
        }
        let first_doc = extra[idx].0;
        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);

        let mut end = idx;
        let mut block_max_all = 0u16;
        while end < extra.len() {
            let (d, tf) = extra[end];
            if block_end.is_some_and(|be| d >= be) {
                break;
            }
            if tf > block_max_all {
                block_max_all = tf;
            }
            end += 1;
        }

        if collector.is_full() {
            let bmin = block_min_dl_of(block_min_dl, block);
            let max_title = if title_pl.is_some() { block_max_all } else { 0 };
            let upper = bm25_term(idf, weighted_tf(block_max_all, max_title), bmin, avgdl);
            if collector.can_prune(upper, first_doc) {
                idx = end;
                continue;
            }
        }

        for &(doc_id, tf_all) in &extra[idx..end] {
            if !matched.contains(doc_id) {
                continue;
            }
            let tf_title = if title_same_as_all {
                tf_all
            } else {
                title_pl.map_or(0, |tp| tp.tf_of(doc_id))
            };
            let dl = doc_len_of(doc_lengths, doc_id);
            let score = bm25_term(idf, weighted_tf(tf_all, tf_title), dl, avgdl);
            collector.push(ScoredDoc { score, doc_id });
        }
        idx = end;
    }
}

/// Exact tiered Block-Max WAND scorer for single-token queries with true per-document TF.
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
    include_ties: bool,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    let mut collector = TopKCollector::new(limit, include_ties, res);
    let gmin = global_min_dl.max(1);

    let can_tier_compete = |collector: &TopKCollector<'_>, tf_weight: f32| -> bool {
        if !collector.is_full() {
            return true;
        }
        let worst = collector.worst().score;
        bm25_term(idf, tf_weight, gmin, avgdl) >= worst
    };

    // 1. Exact matches:
    //    Stage A: high-TF docs (`tf_all >= 2`, from `extra_tf`), populating the heap with top TF hits.
    //    Stage B: `tf_all == 1` docs (`tf_weight = 2.0` in title, `1.0` in body), skipped in O(1)
    //             whenever `tf >= 2` winners already beat the maximum possible `tf == 1` score.
    if let Some((exact_all, exact_title)) = &rt.exact {
        let skip_extra = exact_all.extra_tf.as_slice();
        if !skip_extra.is_empty() {
            score_exact_high_tf(
                matched,
                exact_all,
                exact_title.as_ref(),
                idf,
                avgdl,
                doc_lengths,
                block_min_dl,
                &mut collector,
            );
        }

        let title_same_as_all = exact_title.as_ref().is_some_and(|t| {
            Arc::ptr_eq(&t.bm, &exact_all.bm) && Arc::ptr_eq(&t.extra_tf, &exact_all.extra_tf)
        });

        if rt.expanded.is_empty() {
            // Every doc in `matched` is already an exact match: zero `exact_all` intersection!
            if title_same_as_all {
                if can_tier_compete(&collector, 2.0) {
                    score_single_tier(
                        matched,
                        skip_extra,
                        idf,
                        2.0,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        &mut collector,
                    );
                }
            } else if let Some(tp) = exact_title {
                let mut exact_title_bm = None;
                if can_tier_compete(&collector, 2.0) {
                    let et = matched & tp.bm.as_ref();
                    score_single_tier(
                        &et,
                        skip_extra,
                        idf,
                        2.0,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        &mut collector,
                    );
                    exact_title_bm = Some(et);
                }
                if can_tier_compete(&collector, 1.0) {
                    let exact_body = match exact_title_bm {
                        Some(et) => matched - &et,
                        None => matched - tp.bm.as_ref(),
                    };
                    score_single_tier(
                        &exact_body,
                        skip_extra,
                        idf,
                        1.0,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        &mut collector,
                    );
                }
            } else if can_tier_compete(&collector, 1.0) {
                score_single_tier(
                    matched,
                    skip_extra,
                    idf,
                    1.0,
                    avgdl,
                    doc_lengths,
                    block_min_dl,
                    gmin,
                    &mut collector,
                );
            }
        } else if can_tier_compete(&collector, if exact_title.is_some() { 2.0 } else { 1.0 }) {
            let exact_matched = matched & exact_all.bm.as_ref();
            if !exact_matched.is_empty() {
                if title_same_as_all {
                    if can_tier_compete(&collector, 2.0) {
                        score_single_tier(
                            &exact_matched,
                            skip_extra,
                            idf,
                            2.0,
                            avgdl,
                            doc_lengths,
                            block_min_dl,
                            gmin,
                            &mut collector,
                        );
                    }
                } else if let Some(tp) = exact_title {
                    let exact_title_bm = &exact_matched & tp.bm.as_ref();
                    if can_tier_compete(&collector, 2.0) {
                        score_single_tier(
                            &exact_title_bm,
                            skip_extra,
                            idf,
                            2.0,
                            avgdl,
                            doc_lengths,
                            block_min_dl,
                            gmin,
                            &mut collector,
                        );
                    }
                    if can_tier_compete(&collector, 1.0) {
                        let exact_body = &exact_matched - &exact_title_bm;
                        score_single_tier(
                            &exact_body,
                            skip_extra,
                            idf,
                            1.0,
                            avgdl,
                            doc_lengths,
                            block_min_dl,
                            gmin,
                            &mut collector,
                        );
                    }
                } else if can_tier_compete(&collector, 1.0) {
                    score_single_tier(
                        &exact_matched,
                        skip_extra,
                        idf,
                        1.0,
                        avgdl,
                        doc_lengths,
                        block_min_dl,
                        gmin,
                        &mut collector,
                    );
                }
            }
        }
    }

    // 2. Expanded matches (prefix `0.75` or typo `0.55`), only if any expanded entry can beat heap.
    if !rt.expanded.is_empty() {
        let max_exp_tf = rt
            .expanded
            .iter()
            .map(|(all_pl, title_pl, mult)| {
                let t_max = title_pl.as_ref().map_or(0, |t| t.max_tf);
                weighted_tf(all_pl.max_tf, t_max) * *mult
            })
            .fold(0.0_f32, f32::max);

        if can_tier_compete(&collector, max_exp_tf) {
            let non_exact_owned;
            let non_exact: &RoaringBitmap = if let Some((exact_all, _)) = &rt.exact {
                non_exact_owned = matched - exact_all.bm.as_ref();
                &non_exact_owned
            } else {
                matched
            };
            if !non_exact.is_empty() {
                let all_tf_one = rt.expanded.iter().all(|(a, _, _)| a.max_tf <= 1);
                let first_mult = rt.expanded[0].2;
                let uniform_mult = rt
                    .expanded
                    .iter()
                    .all(|(_, _, m)| m.to_bits() == first_mult.to_bits());
                let any_exp_title = rt.expanded.iter().any(|(_, tb, _)| tb.is_some());

                if all_tf_one && uniform_mult {
                    let mut exp_title = RoaringBitmap::new();
                    if any_exp_title && can_tier_compete(&collector, 2.0 * first_mult) {
                        for (_, tb, _) in &rt.expanded {
                            if let Some(t) = tb {
                                exp_title |= t.bm.as_ref();
                            }
                        }
                        exp_title &= non_exact;
                        score_single_tier(
                            &exp_title,
                            &[],
                            idf,
                            2.0 * first_mult,
                            avgdl,
                            doc_lengths,
                            block_min_dl,
                            gmin,
                            &mut collector,
                        );
                    }
                    if can_tier_compete(&collector, first_mult) {
                        if exp_title.is_empty() && !any_exp_title {
                            score_single_tier(
                                non_exact,
                                &[],
                                idf,
                                first_mult,
                                avgdl,
                                doc_lengths,
                                block_min_dl,
                                gmin,
                                &mut collector,
                            );
                        } else {
                            let exp_body = non_exact - &exp_title;
                            score_single_tier(
                                &exp_body,
                                &[],
                                idf,
                                first_mult,
                                avgdl,
                                doc_lengths,
                                block_min_dl,
                                gmin,
                                &mut collector,
                            );
                        }
                    }
                } else {
                    // General expanded path with true per-doc TF and 128-doc block pruning.
                    let mut iter = non_exact.iter();
                    let mut pending = iter.next();
                    while let Some(first_doc) = pending {
                        if !collector.check_cancel() {
                            break;
                        }
                        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
                        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
                        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);
                        if collector.is_full() {
                            let bmin = block_min_dl_of(block_min_dl, block);
                            let upper = bm25_term(idf, max_exp_tf, bmin, avgdl);
                            if collector.can_prune(upper, first_doc) {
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
                            for (exp_all, exp_title, mult) in &rt.expanded {
                                let tf_all = exp_all.tf_of(doc_id);
                                if tf_all > 0 {
                                    let tf_title =
                                        exp_title.as_ref().map_or(0, |tp| tp.tf_of(doc_id));
                                    let w = weighted_tf(tf_all, tf_title) * *mult;
                                    if w > tf_weight {
                                        tf_weight = w;
                                    }
                                }
                            }
                            if tf_weight > 0.0 {
                                let score = bm25_term(idf, tf_weight, dl, avgdl);
                                collector.push(ScoredDoc { score, doc_id });
                            }
                            cur = iter.next();
                        }
                    }
                }
            }
        }
    }

    collector.finish()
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

/// Exact Block-Max WAND scorer for multi-token queries (`resolved.len() >= 2`) with true per-doc TF.
#[allow(clippy::too_many_arguments)]
fn score_multi_token(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    idfs: &[f32],
    avgdl: f32,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    let mut collector = TopKCollector::new(limit, include_ties, res);
    let m = resolved.len();

    let mut exact_all_cursors: Vec<Option<BlockCursor<'_>>> = resolved
        .iter()
        .map(|rt| {
            if rt.expanded.is_empty() {
                None
            } else {
                rt.exact.as_ref().map(|(all, _)| BlockCursor::new(&all.bm))
            }
        })
        .collect();
    let mut exact_title_cursors: Vec<Option<BlockCursor<'_>>> = resolved
        .iter()
        .map(|rt| {
            rt.exact
                .as_ref()
                .and_then(|(_, tb)| tb.as_ref().map(|t| BlockCursor::new(&t.bm)))
        })
        .collect();
    let mut exact_all_tf_cursors: Vec<Option<ExtraTfCursor<'_>>> = resolved
        .iter()
        .map(|rt| {
            rt.exact
                .as_ref()
                .filter(|(all, _)| !all.extra_tf.is_empty())
                .map(|(all, _)| ExtraTfCursor::new(&all.extra_tf))
        })
        .collect();
    let mut exact_title_tf_cursors: Vec<Option<ExtraTfCursor<'_>>> = resolved
        .iter()
        .map(|rt| {
            rt.exact
                .as_ref()
                .and_then(|(_, tb)| tb.as_ref())
                .filter(|t| !t.extra_tf.is_empty())
                .map(|t| ExtraTfCursor::new(&t.extra_tf))
        })
        .collect();
    let expanded_max_tf: Vec<f32> = resolved
        .iter()
        .map(|rt| {
            rt.expanded
                .iter()
                .map(|(all_pl, title_pl, mult)| {
                    let t_max = title_pl.as_ref().map_or(0, |t| t.max_tf);
                    weighted_tf(all_pl.max_tf, t_max) * *mult
                })
                .fold(0.0_f32, f32::max)
        })
        .collect();

    let mut block_has_exact_all = vec![false; m];
    let mut block_has_exact_title = vec![false; m];
    let mut block_all_tf_slices: Vec<&[(u32, u16)]> = vec![&[]; m];
    let mut block_title_tf_slices: Vec<&[(u32, u16)]> = vec![&[]; m];
    let mut block_max_tf = vec![0.0_f32; m];

    let mut iter = matched.iter();
    let mut pending = iter.next();
    while let Some(first_doc) = pending {
        if !collector.check_cancel() {
            break;
        }
        let block = (first_doc >> WAND_BLOCK_SHIFT) as usize;
        let block_start = (block as u32) << WAND_BLOCK_SHIFT;
        let block_end = block_start.checked_add(WAND_BLOCK_SIZE);

        let bmin = block_min_dl_of(block_min_dl, block);
        let bmin_norm = bm25_norm(bmin, avgdl);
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

            let exact_upper = if has_all {
                let (all_sl, all_max) = match exact_all_tf_cursors[t].as_mut() {
                    Some(c) => c.block_slice(block_start, block_end),
                    None => (&[][..], 0),
                };
                block_all_tf_slices[t] = all_sl;
                let max_all = all_max.max(1);
                let max_title = if has_title {
                    let (t_sl, t_max) = match exact_title_tf_cursors[t].as_mut() {
                        Some(c) => c.block_slice(block_start, block_end),
                        None => (&[][..], 0),
                    };
                    block_title_tf_slices[t] = t_sl;
                    t_max.max(1)
                } else {
                    block_title_tf_slices[t] = &[];
                    0
                };
                weighted_tf(max_all, max_title)
            } else {
                block_all_tf_slices[t] = &[];
                block_title_tf_slices[t] = &[];
                0.0
            };

            let tf_upper = exact_upper.max(expanded_max_tf[t]);
            block_max_tf[t] = tf_upper;
            if tf_upper > 0.0 {
                block_upper += bm25_term_with_norm(idfs[t], tf_upper, bmin_norm);
            }
        }

        if collector.can_prune(block_upper, first_doc) {
            match block_end {
                Some(next_start) => {
                    iter.advance_to(next_start);
                    pending = iter.next();
                    continue;
                }
                None => break,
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
            let norm = bm25_norm(dl, avgdl);

            if collector.is_full() {
                let mut doc_upper = 0.0_f32;
                for t in 0..m {
                    let tf_u = block_max_tf[t];
                    if tf_u > 0.0 {
                        doc_upper += bm25_term_with_norm(idfs[t], tf_u, norm);
                    }
                }
                if collector.can_prune(doc_upper, doc_id) {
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
                            .is_some_and(|(all, _)| all.bm.contains(doc_id))
                };
                if exact_hit {
                    let tf_all = lookup_tf_in_block(block_all_tf_slices[t], doc_id);
                    let in_title = block_has_exact_title[t]
                        && rt
                            .exact
                            .as_ref()
                            .and_then(|(_, tb)| tb.as_ref())
                            .is_some_and(|tb| tb.bm.contains(doc_id));
                    let tf_title = if in_title {
                        lookup_tf_in_block(block_title_tf_slices[t], doc_id)
                    } else {
                        0
                    };
                    tf_weight = weighted_tf(tf_all, tf_title);
                } else {
                    for (exp_all, exp_title, mult) in &rt.expanded {
                        let tf_all = exp_all.tf_of(doc_id);
                        if tf_all > 0 {
                            let tf_title = exp_title.as_ref().map_or(0, |tp| tp.tf_of(doc_id));
                            let w = weighted_tf(tf_all, tf_title) * *mult;
                            if w > tf_weight {
                                tf_weight = w;
                            }
                        }
                    }
                }
                if tf_weight > 0.0 {
                    score += bm25_term_with_norm(idfs[t], tf_weight, norm);
                }
            }
            collector.push(ScoredDoc { score, doc_id });
            cur = iter.next();
        }
    }

    collector.finish()
}

/// Scores `matched` documents with exact Block-Max WAND Okapi BM25 and returns up to `limit`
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
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    score_top_k_inner(
        matched,
        resolved,
        doc_count,
        total_doc_len,
        doc_lengths,
        block_min_dl,
        global_min_dl,
        limit,
        false,
        res,
    )
}

/// Scores `matched` documents with exact Block-Max WAND Okapi BM25 and returns every document with
/// `score >= cutoff` (where `cutoff` is the `limit`-th highest score), ordered by `(score DESC,
/// doc_id ASC)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_top_k_with_ties(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    global_min_dl: u16,
    limit: usize,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    score_top_k_inner(
        matched,
        resolved,
        doc_count,
        total_doc_len,
        doc_lengths,
        block_min_dl,
        global_min_dl,
        limit,
        true,
        res,
    )
}

#[allow(clippy::too_many_arguments)]
fn score_top_k_inner(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_lengths: &[u16],
    block_min_dl: &[u16],
    global_min_dl: u16,
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    if limit == 0 || matched.is_empty() || resolved.is_empty() || doc_count == 0 {
        return Ok(Vec::new());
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
            include_ties,
            res,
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
            include_ties,
            res,
        )
    }
}

/// Scores `matched` documents with exact Okapi BM25 using a custom document-length lookup (used for
/// MVCC / uncommitted-write overlays and sparse `doc_id >= MAX_DENSE_DOC_LENGTHS` indexes).
#[allow(clippy::too_many_arguments)]
pub(super) fn score_top_k_with_dl_fn(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_len: impl Fn(u32) -> u16,
    limit: usize,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    score_top_k_with_dl_fn_inner(
        matched,
        resolved,
        doc_count,
        total_doc_len,
        doc_len,
        limit,
        false,
        res,
    )
}

/// Like [`score_top_k_with_dl_fn`], retaining every document tied at the `limit`-th highest score.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_top_k_with_ties_dl_fn(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_len: impl Fn(u32) -> u16,
    limit: usize,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    score_top_k_with_dl_fn_inner(
        matched,
        resolved,
        doc_count,
        total_doc_len,
        doc_len,
        limit,
        true,
        res,
    )
}

#[allow(clippy::too_many_arguments)]
fn score_top_k_with_dl_fn_inner(
    matched: &RoaringBitmap,
    resolved: &[ResolvedToken],
    doc_count: u64,
    total_doc_len: u64,
    doc_len: impl Fn(u32) -> u16,
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> rizzdb_core::Result<Vec<(u32, f32)>> {
    if limit == 0 || matched.is_empty() || resolved.is_empty() || doc_count == 0 {
        return Ok(Vec::new());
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
    let mut collector = TopKCollector::new(limit, include_ties, res);
    for (idx, doc_id) in matched.iter().enumerate() {
        if (idx & 0xff) == 0 && !collector.check_cancel() {
            break;
        }
        let dl = doc_len(doc_id).max(1);
        let norm = bm25_norm(dl, avgdl);
        let mut score = 0.0_f32;
        for (rt, &idf) in resolved.iter().zip(&idfs) {
            let mut tf_weight = 0.0_f32;
            if let Some((exact_all, exact_title)) = &rt.exact {
                let tf_all = exact_all.tf_of(doc_id);
                if tf_all > 0 {
                    let tf_title = exact_title.as_ref().map_or(0, |tp| tp.tf_of(doc_id));
                    tf_weight = weighted_tf(tf_all, tf_title);
                }
            }
            if tf_weight == 0.0 {
                for (exp_all, exp_title, mult) in &rt.expanded {
                    let tf_all = exp_all.tf_of(doc_id);
                    if tf_all > 0 {
                        let tf_title = exp_title.as_ref().map_or(0, |tp| tp.tf_of(doc_id));
                        let w = weighted_tf(tf_all, tf_title) * *mult;
                        if w > tf_weight {
                            tf_weight = w;
                        }
                    }
                }
            }
            if tf_weight > 0.0 {
                score += bm25_term_with_norm(idf, tf_weight, norm);
            }
        }
        collector.push(ScoredDoc { score, doc_id });
    }
    collector.finish()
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
    res: &dyn Resources,
) -> Vec<(u32, f32)> {
    score_top_k_with_dl_fn(
        matched,
        resolved,
        doc_count,
        total_doc_len,
        |doc_id| doc_len_of(doc_lengths, doc_id),
        limit,
        res,
    )
    .expect("brute-force test scorer")
}
