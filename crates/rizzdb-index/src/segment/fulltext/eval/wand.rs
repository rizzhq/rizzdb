//! 64-bit BM25 scoring primitives, `TokenScorer64`, `ExtraTfCursor64`, and `TopKState`.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct ScoredDoc64 {
    pub(super) score: f32,
    pub(super) doc_id: u64,
}

impl PartialEq for ScoredDoc64 {
    fn eq(&self, other: &Self) -> bool {
        self.doc_id == other.doc_id && self.score.to_bits() == other.score.to_bits()
    }
}

impl Eq for ScoredDoc64 {}

// Min-heap: smallest score (and largest doc_id on tie) at top so popping trims worst entry.
impl Ord for ScoredDoc64 {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}

impl PartialOrd for ScoredDoc64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
pub(super) fn bm25_norm(dl: u16, avgdl: f32) -> f32 {
    BM25_K1 * (1.0 - BM25_B + BM25_B * f32::from(dl.max(1)) / avgdl)
}

#[inline]
pub(super) fn bm25_term_with_norm(idf: f32, tf_weight: f32, norm: f32) -> f32 {
    (idf * (BM25_K1 + 1.0)) / (1.0 + norm / tf_weight)
}

#[inline]
pub(super) fn bm25_term(idf: f32, tf_weight: f32, dl: u16, avgdl: f32) -> f32 {
    bm25_term_with_norm(idf, tf_weight, bm25_norm(dl, avgdl))
}

#[inline]
pub(super) fn weighted_tf(tf_all: u16, tf_title: u16) -> f32 {
    (u32::from(tf_all) + u32::from(tf_title)) as f32
}

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(super) struct TokenScorer64<'a> {
    pub(super) idf: f32,
    pub(super) exact: Option<(&'a PostingList64, Option<&'a PostingList64>)>,
    pub(super) expanded: Vec<(&'a PostingList64, Option<&'a PostingList64>, f32)>,
    pub(super) max_tf_weight: f32,
}

impl<'a> TokenScorer64<'a> {
    pub(super) fn new(rt: &'a ResolvedToken64, n_docs: f32) -> Self {
        let df = rt.bitmap.len() as f32;
        let idf = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.0);
        let exact = rt.exact.as_ref().map(|(a, t)| (a.as_ref(), t.as_deref()));
        let mut max_tf_weight = exact.map_or(0.0f32, |(a, t)| {
            weighted_tf(a.max_tf.max(1), t.map_or(0, |tp| tp.max_tf))
        });
        let expanded: Vec<_> = rt
            .expanded
            .iter()
            .map(|(a, t, b)| {
                let w = weighted_tf(a.max_tf.max(1), t.as_deref().map_or(0, |tp| tp.max_tf)) * *b;
                if w > max_tf_weight {
                    max_tf_weight = w;
                }
                (a.as_ref(), t.as_deref(), *b)
            })
            .collect();
        Self {
            idf,
            exact,
            expanded,
            max_tf_weight,
        }
    }

    #[inline]
    pub(super) fn score_doc(&self, doc_id: u64, norm: f32) -> f32 {
        let mut tf_weight = 0.0f32;
        if let Some((all, title)) = self.exact {
            let tf_all = all.tf_of(doc_id);
            if tf_all > 0 {
                let tf_title = title.map_or(0, |tp| tp.tf_of(doc_id));
                tf_weight = weighted_tf(tf_all, tf_title);
            }
        }
        if tf_weight == 0.0 {
            for &(exp_all, exp_title, mult) in &self.expanded {
                let tf_all = exp_all.tf_of(doc_id);
                if tf_all > 0 {
                    let tf_title = exp_title.map_or(0, |tp| tp.tf_of(doc_id));
                    let w = weighted_tf(tf_all, tf_title) * mult;
                    if w > tf_weight {
                        tf_weight = w;
                    }
                }
            }
        }
        if tf_weight > 0.0 {
            bm25_term_with_norm(self.idf, tf_weight, norm)
        } else {
            0.0
        }
    }

    #[inline]
    pub(super) fn upper_bound(&self, min_dl: u16, avgdl: f32) -> f32 {
        if self.max_tf_weight > 0.0 {
            bm25_term(self.idf, self.max_tf_weight, min_dl, avgdl)
        } else {
            0.0
        }
    }
}

/// Bit-exact largest `dl` (`0..=u16::MAX`) such that `bm25_term(idf, tf_weight, dl, avgdl) >=
/// threshold`. Returns `0` when even `dl = 1` cannot reach `threshold`.
pub(super) fn max_competitive_dl(idf: f32, tf_weight: f32, avgdl: f32, threshold: f32) -> u16 {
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

/// Forward-advancing cursor over a sorted `extra_tf: &[(u64, u16)]` slice for O(1)-amortized
/// block slicing and sorted containment checks.
pub(super) struct ExtraTfCursor64<'a> {
    pub(super) slice: &'a [(u64, u16)],
    pub(super) idx: usize,
}

impl<'a> ExtraTfCursor64<'a> {
    #[inline]
    pub(super) fn new(slice: &'a [(u64, u16)]) -> Self {
        Self { slice, idx: 0 }
    }

    #[inline]
    pub(super) fn advance_to(&mut self, target: u64) {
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

    #[inline]
    pub(super) fn contains_sorted(&mut self, target: u64) -> bool {
        self.advance_to(target);
        self.idx < self.slice.len() && self.slice[self.idx].0 == target
    }

    #[inline]
    pub(super) fn block_slice(&mut self, start_id: u64, end_incl: u64) -> (&'a [(u64, u16)], u16) {
        self.advance_to(start_id);
        let start = self.idx;
        let mut end = start;
        let mut max_tf = 0u16;
        while end < self.slice.len() {
            let (d, tf) = self.slice[end];
            if d > end_incl {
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
pub(super) fn lookup_tf_in_slice64(slice: &[(u64, u16)], doc_id: u64) -> u16 {
    if slice.is_empty() {
        return 1;
    }
    match slice.binary_search_by_key(&doc_id, |&(d, _)| d) {
        Ok(i) => slice[i].1,
        Err(_) => 1,
    }
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(super) struct TopKState<'a> {
    pub(super) heap: BinaryHeap<ScoredDoc64>,
    pub(super) ties: Vec<ScoredDoc64>,
    pub(super) ties_bytes: usize,
    pub(super) tie_score_bits: u32,
    pub(super) limit: usize,
    pub(super) include_ties: bool,
    pub(super) held: Reservation<'a>,
}

impl<'a> TopKState<'a> {
    pub(super) fn new(limit: usize, include_ties: bool, res: &'a dyn Resources) -> Self {
        Self {
            heap: BinaryHeap::with_capacity(limit.min(1024).saturating_add(1)),
            ties: Vec::new(),
            ties_bytes: 0,
            tie_score_bits: 0,
            limit,
            include_ties,
            held: Reservation::new(res),
        }
    }

    #[inline]
    pub(super) fn clear_ties(&mut self) {
        if !self.ties.is_empty() {
            self.ties.clear();
            self.held.shrink(self.ties_bytes);
            self.ties_bytes = 0;
        }
    }

    #[inline]
    pub(super) fn push_tie(&mut self, item: ScoredDoc64) -> Result<()> {
        let delta = std::mem::size_of::<ScoredDoc64>();
        self.held.grow(delta)?;
        self.ties_bytes = self.ties_bytes.saturating_add(delta);
        self.ties.push(item);
        Ok(())
    }

    #[inline]
    pub(super) fn is_full(&self) -> bool {
        self.heap.len() == self.limit
    }

    #[inline]
    pub(super) fn floor(&self) -> Option<ScoredDoc64> {
        if self.heap.len() == self.limit {
            self.heap.peek().copied()
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn can_prune(&self, upper: f32, first_doc: u64) -> bool {
        let Some(floor) = self.floor() else {
            return false;
        };
        if self.include_ties {
            upper < floor.score
        } else {
            upper < floor.score
                || (upper.to_bits() == floor.score.to_bits() && first_doc >= floor.doc_id)
        }
    }

    /// Inserts `(doc_id, score)` if competitive; returns `true` if heap size or floor score may
    /// have changed (so cached `dl_cap` should be recomputed).
    #[inline]
    pub(super) fn push(&mut self, doc_id: u64, score: f32) -> Result<bool> {
        if self.heap.len() < self.limit {
            self.held.grow(std::mem::size_of::<ScoredDoc64>())?;
            self.heap.push(ScoredDoc64 { score, doc_id });
            if self.include_ties && self.heap.len() == self.limit {
                self.tie_score_bits = self.heap.peek().expect("non-empty").score.to_bits();
                self.clear_ties();
            }
            return Ok(true);
        }
        let worst = *self.heap.peek().expect("heap full");
        let cmp = score
            .total_cmp(&worst.score)
            .then_with(|| worst.doc_id.cmp(&doc_id));
        if cmp == Ordering::Greater {
            let popped = self.heap.pop().expect("heap full");
            self.heap.push(ScoredDoc64 { score, doc_id });
            if self.include_ties {
                let new_floor = self.heap.peek().expect("heap full").score.to_bits();
                if new_floor == popped.score.to_bits() {
                    if self.tie_score_bits != new_floor {
                        self.clear_ties();
                        self.tie_score_bits = new_floor;
                    }
                    self.push_tie(popped)?;
                } else {
                    self.clear_ties();
                    self.tie_score_bits = new_floor;
                }
            }
            Ok(true)
        } else {
            if self.include_ties && score.to_bits() == worst.score.to_bits() {
                if self.tie_score_bits != worst.score.to_bits() {
                    self.clear_ties();
                    self.tie_score_bits = worst.score.to_bits();
                }
                self.push_tie(ScoredDoc64 { score, doc_id })?;
            }
            Ok(false)
        }
    }

    pub(super) fn finish(self) -> Vec<(u64, f32)> {
        finalize_scored_heap(self.heap, self.ties, self.include_ties)
    }
}

/// Advances `iter` inside roaring chunk `hi` so the next yielded value has full 64-bit `doc_id >=
/// target_doc` (returns `None` if `target_doc` lies past this 16-bit chunk).
#[inline]
pub(super) fn advance_chunk_iter(
    iter: &mut roaring::bitmap::Iter<'_>,
    hi: u64,
    target_doc: u64,
) -> Option<u32> {
    if (target_doc >> 16) > hi {
        return None;
    }
    iter.advance_to((target_doc & 0xffff) as u32);
    iter.next()
}

/// Scores a single constant-`tf_weight` candidate bitmap on a clean base segment using exact
/// 4,096-doc and 128-doc block skipping via `max_competitive_dl` and `roaring::Iter::advance_to`.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_single_tier64(
    tier_bm: &Candidates,
    skip_extra: &[(u64, u16)],
    idf: f32,
    tf_weight: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    global_min_dl: u16,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    if tier_bm.is_empty() {
        return Ok(());
    }
    let dir = &base.meta().doc_len_dir;
    if dir.is_empty() {
        return Ok(());
    }
    let mut dl_cap: u16 = if let Some(floor) = top.floor() {
        if bm25_term(idf, tf_weight, global_min_dl, avgdl) < floor.score {
            return Ok(());
        }
        let cap = max_competitive_dl(idf, tf_weight, avgdl, floor.score);
        if cap < global_min_dl {
            return Ok(());
        }
        cap
    } else {
        u16::MAX
    };

    let mut skip_cur = ExtraTfCursor64::new(skip_extra);
    let has_skip = !skip_extra.is_empty();
    let mut block_idx = 0usize;
    let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
    let mut checked = 0usize;

    for (hi, rb) in tier_bm.chunks() {
        let chunk_base = hi << 16;
        let mut iter = rb.iter();
        let mut pending = iter.next();
        while let Some(lo) = pending {
            checked += 1;
            if (checked & 0xff) == 0 {
                res.check_cancel()?;
            }
            let doc_id = chunk_base | u64::from(lo);
            while block_idx < dir.len() && dir[block_idx].last_doc_id < doc_id {
                block_idx += 1;
            }
            if block_idx >= dir.len() {
                return Ok(());
            }
            let dref = &dir[block_idx];
            if doc_id < dref.first_doc_id {
                pending = advance_chunk_iter(&mut iter, hi, dref.first_doc_id);
                continue;
            }
            let end_id = dref.last_doc_id;
            // 4,096-doc block prune BEFORE touching `BlockCache`.
            if let Some(floor) = top.floor() {
                let bmin = dref.min_dl.max(1);
                let skip = bmin > dl_cap
                    || (!top.include_ties
                        && bmin == dl_cap
                        && bm25_term(idf, tf_weight, bmin, avgdl).to_bits()
                            == floor.score.to_bits()
                        && doc_id >= floor.doc_id);
                if skip {
                    block_idx += 1;
                    let next_target = end_id.saturating_add(1);
                    pending = advance_chunk_iter(&mut iter, hi, next_target);
                    continue;
                }
            }

            let blk = match &cached_blk {
                Some((idx, b)) if *idx == block_idx => Arc::clone(b),
                _ => {
                    let b = base.read_doc_len_block(block_idx)?;
                    cached_blk = Some((block_idx, Arc::clone(&b)));
                    b
                }
            };

            match blk.as_ref() {
                DocLenBlock::Dense {
                    first_doc_id,
                    lengths,
                    sub_min_dl,
                } => {
                    let mut cur_lo = Some(lo);
                    pending = None;
                    while let Some(nlo) = cur_lo {
                        let d = chunk_base | u64::from(nlo);
                        if d > end_id {
                            pending = Some(nlo);
                            break;
                        }
                        let rel = (d - *first_doc_id) as usize;
                        let sub = rel >> WAND_BLOCK_SHIFT;
                        let sub_last = first_doc_id
                            .saturating_add((((sub + 1) << WAND_BLOCK_SHIFT) - 1) as u64)
                            .min(end_id);
                        // 128-doc sub-block prune.
                        let mut eff_cap = dl_cap;
                        if let Some(floor) = top.floor() {
                            if !top.include_ties
                                && dl_cap > 0
                                && d >= floor.doc_id
                                && bm25_term(idf, tf_weight, dl_cap, avgdl).to_bits()
                                    == floor.score.to_bits()
                            {
                                eff_cap = dl_cap - 1;
                            }
                            let sm = sub_min_dl.get(sub).copied().unwrap_or(1).max(1);
                            if sm > eff_cap {
                                cur_lo = sub_last
                                    .checked_add(1)
                                    .and_then(|next| advance_chunk_iter(&mut iter, hi, next));
                                continue;
                            }
                        }

                        // Score docs inside this 128-doc sub-block.
                        let mut sub_lo = Some(nlo);
                        cur_lo = None;
                        while let Some(slo) = sub_lo {
                            let sd = chunk_base | u64::from(slo);
                            if sd > sub_last {
                                cur_lo = Some(slo);
                                break;
                            }
                            checked += 1;
                            if (checked & 0x3ff) == 0 {
                                res.check_cancel()?;
                            }
                            if has_skip && skip_cur.contains_sorted(sd) {
                                sub_lo = iter.next();
                                continue;
                            }
                            let srel = (sd - *first_doc_id) as usize;
                            let dl = lengths[srel].max(1);
                            if !top.is_full() || dl <= eff_cap {
                                let score = bm25_term(idf, tf_weight, dl, avgdl);
                                if top.push(sd, score)?
                                    && let Some(floor) = top.floor()
                                {
                                    dl_cap = max_competitive_dl(idf, tf_weight, avgdl, floor.score);
                                    if dl_cap < global_min_dl {
                                        return Ok(());
                                    }
                                    eff_cap = if !top.include_ties
                                        && dl_cap > 0
                                        && sd >= floor.doc_id
                                        && bm25_term(idf, tf_weight, dl_cap, avgdl).to_bits()
                                            == floor.score.to_bits()
                                    {
                                        dl_cap - 1
                                    } else {
                                        dl_cap
                                    };
                                }
                            }
                            sub_lo = iter.next();
                        }
                    }
                }
                DocLenBlock::Sparse { .. } => {
                    let mut cur_lo = Some(lo);
                    pending = None;
                    while let Some(nlo) = cur_lo {
                        let d = chunk_base | u64::from(nlo);
                        if d > end_id {
                            pending = Some(nlo);
                            break;
                        }
                        checked += 1;
                        if (checked & 0x3ff) == 0 {
                            res.check_cancel()?;
                        }
                        if has_skip && skip_cur.contains_sorted(d) {
                            cur_lo = iter.next();
                            continue;
                        }
                        let dl = blk.get(d).unwrap_or(1).max(1);
                        if !top.is_full() || dl <= dl_cap {
                            let score = bm25_term(idf, tf_weight, dl, avgdl);
                            if top.push(d, score)?
                                && let Some(floor) = top.floor()
                            {
                                dl_cap = max_competitive_dl(idf, tf_weight, avgdl, floor.score);
                                if dl_cap < global_min_dl {
                                    return Ok(());
                                }
                            }
                        }
                        cur_lo = iter.next();
                    }
                }
            }
        }
    }
    Ok(())
}

/// Scores docs with `tf_all >= 2` (from `all_pl.extra_tf`) on a clean base segment, scaled by
/// `mult` (`1.0` for exact, `PREFIX_BOOST` / `TYPO_BOOST` for single-term expansions).
#[allow(clippy::too_many_arguments)]
pub(super) fn score_exact_high_tf64(
    matched: &Candidates,
    all_pl: &PostingList64,
    title_pl: Option<&PostingList64>,
    idf: f32,
    mult: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    let extra = all_pl.extra_tf.as_slice();
    if extra.is_empty() {
        return Ok(());
    }
    let dir = &base.meta().doc_len_dir;
    if dir.is_empty() {
        return Ok(());
    }
    let title_same_as_all = title_pl.is_some_and(|t| {
        Arc::ptr_eq(&t.bm, &all_pl.bm) && Arc::ptr_eq(&t.extra_tf, &all_pl.extra_tf)
    });
    let mut block_idx = 0usize;
    let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
    let mut idx = 0usize;
    while idx < extra.len() {
        res.check_cancel()?;
        let first_doc = extra[idx].0;
        while block_idx < dir.len() && dir[block_idx].last_doc_id < first_doc {
            block_idx += 1;
        }
        if block_idx >= dir.len() {
            break;
        }
        let dref = &dir[block_idx];
        let end_id = dref.last_doc_id;
        let mut end = idx;
        let mut block_max_all = 0u16;
        while end < extra.len() && extra[end].0 <= end_id {
            if extra[end].1 > block_max_all {
                block_max_all = extra[end].1;
            }
            end += 1;
        }
        if end == idx {
            idx += 1;
            continue;
        }
        if top.is_full() {
            let max_title = if title_pl.is_some() { block_max_all } else { 0 };
            let ub = bm25_term(
                idf,
                weighted_tf(block_max_all, max_title) * mult,
                dref.min_dl.max(1),
                avgdl,
            );
            if top.can_prune(ub, first_doc) {
                idx = end;
                continue;
            }
        }
        let blk = match &cached_blk {
            Some((i, b)) if *i == block_idx => Arc::clone(b),
            _ => {
                let b = base.read_doc_len_block(block_idx)?;
                cached_blk = Some((block_idx, Arc::clone(&b)));
                b
            }
        };
        for (step, &(doc_id, tf_all)) in extra[idx..end].iter().enumerate() {
            if (step & 0x3ff) == 0 {
                res.check_cancel()?;
            }
            if !matched.contains(doc_id) {
                continue;
            }
            let tf_title = if title_same_as_all {
                tf_all
            } else {
                title_pl.map_or(0, |tp| tp.tf_of(doc_id))
            };
            let dl = blk.get(doc_id).unwrap_or(1).max(1);
            let score = bm25_term(idf, weighted_tf(tf_all, tf_title) * mult, dl, avgdl);
            top.push(doc_id, score)?;
        }
        idx = end;
    }
    Ok(())
}
