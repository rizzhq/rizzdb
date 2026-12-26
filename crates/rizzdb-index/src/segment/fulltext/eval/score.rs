//! Single-token, multi-token Block-Max WAND, and general multi-layer BM25 scorers.

use super::*;

/// Scores the title (`2.0 * mult`) and body (`1.0 * mult`) `tf == 1` tiers for a candidate set
/// `docs`, metering every temporary `Candidates` intersection/difference against `res`.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_title_body_tiers64(
    docs: &Candidates,
    title_pl: Option<&Arc<PostingList64>>,
    title_same_as_all: bool,
    skip_extra: &[(u64, u16)],
    idf: f32,
    mult: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    gmin: u16,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    let can_compete = |top: &TopKState<'_>, tf_weight: f32| -> bool {
        let Some(floor) = top.floor() else {
            return true;
        };
        bm25_term(idf, tf_weight, gmin, avgdl) >= floor.score
    };
    if title_same_as_all {
        if can_compete(top, 2.0 * mult) {
            score_single_tier64(
                docs,
                skip_extra,
                idf,
                2.0 * mult,
                avgdl,
                base,
                gmin,
                top,
                res,
            )?;
        }
        return Ok(());
    }
    let Some(tp) = title_pl else {
        if can_compete(top, mult) {
            score_single_tier64(docs, skip_extra, idf, mult, avgdl, base, gmin, top, res)?;
        }
        return Ok(());
    };
    let mut title_guard = Reservation::new(res);
    let mut title_bm = None;
    if can_compete(top, 2.0 * mult) {
        let et = docs.and(tp.bm.as_ref());
        let bytes = usize::try_from(et.heap_bytes()).unwrap_or(usize::MAX);
        if bytes > 0 {
            title_guard.grow(bytes)?;
        }
        score_single_tier64(
            &et,
            skip_extra,
            idf,
            2.0 * mult,
            avgdl,
            base,
            gmin,
            top,
            res,
        )?;
        title_bm = Some(et);
    }
    if can_compete(top, mult) {
        let mut body_guard = Reservation::new(res);
        let body = match &title_bm {
            Some(et) => docs.and_not(et),
            None => docs.and_not(tp.bm.as_ref()),
        };
        drop(title_bm);
        drop(title_guard);
        let bytes = usize::try_from(body.heap_bytes()).unwrap_or(usize::MAX);
        if bytes > 0 {
            body_guard.grow(bytes)?;
        }
        score_single_tier64(&body, skip_extra, idf, mult, avgdl, base, gmin, top, res)?;
    }
    Ok(())
}

/// Exact tiered Block-Max WAND scorer for single-token queries on a clean base segment.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_single_token64(
    matched: &Candidates,
    rt: &ResolvedToken64,
    n_docs: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> Result<Vec<(u64, f32)>> {
    let df = rt.bitmap.len() as f32;
    let idf = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.0);
    let gmin = base.meta().global_min_dl.max(1);
    let mut top = TopKState::new(limit, include_ties, res);

    let can_tier_compete = |top: &TopKState<'_>, tf_weight: f32| -> bool {
        let Some(floor) = top.floor() else {
            return true;
        };
        bm25_term(idf, tf_weight, gmin, avgdl) >= floor.score
    };

    // 1. Exact matches: Stage A (`extra_tf`, tf >= 2) -> Stage B (title tf == 1, w=2.0) ->
    //    Stage C (body tf == 1, w=1.0). When Stage A/B fill top-K above the max possible w=1.0
    //    score, Stage C is skipped in O(1) without touching the broad posting list.
    if let Some((exact_all, exact_title)) = &rt.exact {
        let skip_extra = exact_all.extra_tf.as_slice();
        if !skip_extra.is_empty() {
            score_exact_high_tf64(
                matched,
                exact_all,
                exact_title.as_deref(),
                idf,
                1.0,
                avgdl,
                base,
                &mut top,
                res,
            )?;
        }
        let title_same_as_all = exact_title.as_ref().is_some_and(|t| {
            Arc::ptr_eq(&t.bm, &exact_all.bm) && Arc::ptr_eq(&t.extra_tf, &exact_all.extra_tf)
        });
        let matched_is_exact = rt.expanded.is_empty();
        if matched_is_exact {
            score_title_body_tiers64(
                matched,
                exact_title.as_ref(),
                title_same_as_all,
                skip_extra,
                idf,
                1.0,
                avgdl,
                base,
                gmin,
                &mut top,
                res,
            )?;
        } else if can_tier_compete(&top, if exact_title.is_some() { 2.0 } else { 1.0 }) {
            let mut exact_guard = Reservation::new(res);
            let exact_matched = matched.and(exact_all.bm.as_ref());
            let bytes = usize::try_from(exact_matched.heap_bytes()).unwrap_or(usize::MAX);
            if bytes > 0 {
                exact_guard.grow(bytes)?;
            }
            if !exact_matched.is_empty() {
                score_title_body_tiers64(
                    &exact_matched,
                    exact_title.as_ref(),
                    title_same_as_all,
                    skip_extra,
                    idf,
                    1.0,
                    avgdl,
                    base,
                    gmin,
                    &mut top,
                    res,
                )?;
            }
        }
    }

    // 2. Expanded matches (prefix `0.75` or typo `0.55`).
    if !rt.expanded.is_empty() {
        let max_exp_tf = rt
            .expanded
            .iter()
            .map(|(all_pl, title_pl, mult)| {
                let t_max = title_pl.as_deref().map_or(0, |t| t.max_tf);
                weighted_tf(all_pl.max_tf.max(1), t_max) * *mult
            })
            .fold(0.0f32, f32::max);

        if can_tier_compete(&top, max_exp_tf) {
            let mut non_exact_guard = Reservation::new(res);
            let non_exact_owned;
            let non_exact: &Candidates = if let Some((exact_all, _)) = &rt.exact {
                non_exact_owned = matched.and_not(exact_all.bm.as_ref());
                let bytes = usize::try_from(non_exact_owned.heap_bytes()).unwrap_or(usize::MAX);
                if bytes > 0 {
                    non_exact_guard.grow(bytes)?;
                }
                &non_exact_owned
            } else {
                matched
            };
            if !non_exact.is_empty() {
                if rt.expanded.len() == 1 {
                    let (exp_all, exp_title, mult) = &rt.expanded[0];
                    let skip_extra = exp_all.extra_tf.as_slice();
                    if !skip_extra.is_empty() {
                        score_exact_high_tf64(
                            non_exact,
                            exp_all,
                            exp_title.as_deref(),
                            idf,
                            *mult,
                            avgdl,
                            base,
                            &mut top,
                            res,
                        )?;
                    }
                    let title_same_as_all = exp_title.as_ref().is_some_and(|t| {
                        Arc::ptr_eq(&t.bm, &exp_all.bm)
                            && Arc::ptr_eq(&t.extra_tf, &exp_all.extra_tf)
                    });
                    score_title_body_tiers64(
                        non_exact,
                        exp_title.as_ref(),
                        title_same_as_all,
                        skip_extra,
                        idf,
                        *mult,
                        avgdl,
                        base,
                        gmin,
                        &mut top,
                        res,
                    )?;
                } else {
                    let all_tf_one = rt.expanded.iter().all(|(a, _, _)| a.max_tf <= 1);
                    let first_mult = rt.expanded[0].2;
                    let uniform_mult = rt
                        .expanded
                        .iter()
                        .all(|(_, _, m)| m.to_bits() == first_mult.to_bits());
                    let any_exp_title = rt.expanded.iter().any(|(_, tb, _)| tb.is_some());

                    if all_tf_one && uniform_mult {
                        let mut exp_title_guard = Reservation::new(res);
                        let mut exp_title_charged = 0usize;
                        let mut exp_title = Candidates::new();
                        if any_exp_title && can_tier_compete(&top, 2.0 * first_mult) {
                            for (step, (_, tb, _)) in rt.expanded.iter().enumerate() {
                                if (step & 0xff) == 0 {
                                    res.check_cancel()?;
                                }
                                if let Some(t) = tb {
                                    exp_title.or_assign(t.bm.as_ref());
                                    let now = usize::try_from(exp_title.heap_bytes())
                                        .unwrap_or(usize::MAX);
                                    if now > exp_title_charged {
                                        exp_title_guard.grow(now - exp_title_charged)?;
                                        exp_title_charged = now;
                                    }
                                }
                            }
                            exp_title = exp_title.and(non_exact);
                            let now = usize::try_from(exp_title.heap_bytes()).unwrap_or(usize::MAX);
                            if now > exp_title_charged {
                                exp_title_guard.grow(now - exp_title_charged)?;
                            } else if exp_title_charged > now {
                                exp_title_guard.shrink(exp_title_charged - now);
                            }
                            score_single_tier64(
                                &exp_title,
                                &[],
                                idf,
                                2.0 * first_mult,
                                avgdl,
                                base,
                                gmin,
                                &mut top,
                                res,
                            )?;
                        }
                        if can_tier_compete(&top, first_mult) {
                            if exp_title.is_empty() && !any_exp_title {
                                score_single_tier64(
                                    non_exact,
                                    &[],
                                    idf,
                                    first_mult,
                                    avgdl,
                                    base,
                                    gmin,
                                    &mut top,
                                    res,
                                )?;
                            } else {
                                let mut body_guard = Reservation::new(res);
                                let exp_body = non_exact.and_not(&exp_title);
                                drop(exp_title);
                                drop(exp_title_guard);
                                let bytes =
                                    usize::try_from(exp_body.heap_bytes()).unwrap_or(usize::MAX);
                                if bytes > 0 {
                                    body_guard.grow(bytes)?;
                                }
                                score_single_tier64(
                                    &exp_body,
                                    &[],
                                    idf,
                                    first_mult,
                                    avgdl,
                                    base,
                                    gmin,
                                    &mut top,
                                    res,
                                )?;
                            }
                        }
                    } else {
                        // General expanded path with `tf >= 2` entries: score via `TokenScorer64` with
                        // 4,096-doc and 128-doc block pruning and `advance_to`.
                        let scorer = TokenScorer64::new(rt, n_docs);
                        score_multi_on_base64(non_exact, &[scorer], avgdl, base, &mut top, res)?;
                    }
                }
            }
        }
    }

    Ok(top.finish())
}

/// Multi-token (or general expanded) exact Block-Max WAND scorer over a clean base segment using
/// per-sub-block `ExtraTfCursor64` upper bounds and `roaring::Iter::advance_to`.
pub(super) fn score_multi_on_base64(
    matched: &Candidates,
    scorers: &[TokenScorer64<'_>],
    avgdl: f32,
    base: &FtsSegmentReader,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    let dir = &base.meta().doc_len_dir;
    if dir.is_empty() {
        return Ok(());
    }
    // Fast path: every scorer is exact, has no `extra_tf` (`tf_all == 1`), and has a constant
    // per-doc weight (`title_same_as_all` => `w = 2.0`, or `title_opt.is_none()` => `w = 1.0`).
    // Total score is strictly monotonically decreasing in `dl` alone, so a single `dl_cap` /
    // `eff_cap` prunes 4,096-doc blocks, 128-doc sub-blocks, and individual docs with one `u16`
    // comparison and zero bitmap containment checks.
    let mut const_terms: Vec<(f32, f32)> = Vec::with_capacity(scorers.len());
    let mut all_const = !scorers.is_empty();
    for s in scorers {
        if !s.expanded.is_empty() {
            all_const = false;
            break;
        }
        let Some((all_pl, title_opt)) = s.exact else {
            all_const = false;
            break;
        };
        if !all_pl.extra_tf.is_empty() {
            all_const = false;
            break;
        }
        match title_opt {
            None => const_terms.push((s.idf, 1.0)),
            Some(tp)
                if Arc::ptr_eq(&tp.bm, &all_pl.bm)
                    && Arc::ptr_eq(&tp.extra_tf, &all_pl.extra_tf) =>
            {
                const_terms.push((s.idf, 2.0));
            }
            Some(_) => {
                all_const = false;
                break;
            }
        }
    }
    if all_const {
        let eval_dl = |dl: u16| -> f32 {
            let norm = bm25_norm(dl, avgdl);
            let mut sum = 0.0f32;
            for &(idf, w) in &const_terms {
                sum += bm25_term_with_norm(idf, w, norm);
            }
            sum
        };
        let compute_dl_cap = |threshold: f32| -> u16 {
            if threshold <= 0.0 {
                return u16::MAX;
            }
            if eval_dl(1) < threshold {
                return 0;
            }
            if eval_dl(u16::MAX) >= threshold {
                return u16::MAX;
            }
            let (mut lo, mut hi) = (1u32, u32::from(u16::MAX));
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                if eval_dl(mid as u16) >= threshold {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo as u16
        };
        let gmin = base.meta().global_min_dl.max(1);
        let mut dl_cap = if let Some(floor) = top.floor() {
            let cap = compute_dl_cap(floor.score);
            if cap < gmin {
                return Ok(());
            }
            cap
        } else {
            u16::MAX
        };
        let mut block_idx = 0usize;
        let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
        let mut checked = 0usize;
        for (hi, rb) in matched.chunks() {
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
                if let Some(floor) = top.floor() {
                    let bmin = dref.min_dl.max(1);
                    let skip = bmin > dl_cap
                        || (!top.include_ties
                            && bmin == dl_cap
                            && eval_dl(bmin).to_bits() == floor.score.to_bits()
                            && doc_id >= floor.doc_id);
                    if skip {
                        block_idx += 1;
                        pending = advance_chunk_iter(&mut iter, hi, end_id.saturating_add(1));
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
                            let mut eff_cap = dl_cap;
                            if let Some(floor) = top.floor() {
                                if !top.include_ties
                                    && dl_cap > 0
                                    && d >= floor.doc_id
                                    && eval_dl(dl_cap).to_bits() == floor.score.to_bits()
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
                                let srel = (sd - *first_doc_id) as usize;
                                let dl = lengths[srel].max(1);
                                if !top.is_full() || dl <= eff_cap {
                                    let score = eval_dl(dl);
                                    if top.push(sd, score)?
                                        && let Some(floor) = top.floor()
                                    {
                                        dl_cap = compute_dl_cap(floor.score);
                                        if dl_cap < gmin {
                                            return Ok(());
                                        }
                                        eff_cap = if !top.include_ties
                                            && dl_cap > 0
                                            && sd >= floor.doc_id
                                            && eval_dl(dl_cap).to_bits() == floor.score.to_bits()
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
                            let dl = blk.get(d).unwrap_or(1).max(1);
                            if !top.is_full() || dl <= dl_cap {
                                let score = eval_dl(dl);
                                if top.push(d, score)?
                                    && let Some(floor) = top.floor()
                                {
                                    dl_cap = compute_dl_cap(floor.score);
                                    if dl_cap < gmin {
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
        return Ok(());
    }

    // Prepare per-scorer exact `extra_tf` cursors when a scorer has no expansions (common AND path).
    let mut exact_all_cur: Vec<Option<ExtraTfCursor64<'_>>> = scorers
        .iter()
        .map(|s| {
            if s.expanded.is_empty() {
                s.exact.map(|(a, _)| ExtraTfCursor64::new(&a.extra_tf))
            } else {
                None
            }
        })
        .collect();
    let mut exact_title_cur: Vec<Option<ExtraTfCursor64<'_>>> = scorers
        .iter()
        .map(|s| {
            if s.expanded.is_empty() {
                s.exact
                    .and_then(|(_, t)| t.map(|tp| ExtraTfCursor64::new(&tp.extra_tf)))
            } else {
                None
            }
        })
        .collect();
    let exact_title_same: Vec<bool> = scorers
        .iter()
        .map(|s| {
            s.expanded.is_empty()
                && s.exact.is_some_and(|(a, t)| {
                    t.is_some_and(|tp| {
                        Arc::ptr_eq(&tp.bm, &a.bm) && Arc::ptr_eq(&tp.extra_tf, &a.extra_tf)
                    })
                })
        })
        .collect();

    let mut block_idx = 0usize;
    let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
    let mut checked = 0usize;
    let mut sub_all_slices: Vec<&[(u64, u16)]> = vec![&[]; scorers.len()];
    let mut sub_title_slices: Vec<&[(u64, u16)]> = vec![&[]; scorers.len()];

    for (hi, rb) in matched.chunks() {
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
            if top.is_full() {
                let block_ub: f32 = scorers
                    .iter()
                    .map(|s| s.upper_bound(dref.min_dl.max(1), avgdl))
                    .sum();
                if top.can_prune(block_ub, doc_id) {
                    block_idx += 1;
                    pending = advance_chunk_iter(&mut iter, hi, end_id.saturating_add(1));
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
                        let sub_start =
                            first_doc_id.saturating_add((sub << WAND_BLOCK_SHIFT) as u64);
                        let sub_last = first_doc_id
                            .saturating_add((((sub + 1) << WAND_BLOCK_SHIFT) - 1) as u64)
                            .min(end_id);

                        // Compute per-sub-block `extra_tf` slices (and upper bound when top-K is full).
                        let need_ub = top.is_full();
                        let sm = sub_min_dl.get(sub).copied().unwrap_or(1).max(1);
                        let mut sub_ub = 0.0f32;
                        for (si, s) in scorers.iter().enumerate() {
                            if let Some(cur) = exact_all_cur[si].as_mut() {
                                let (all_sl, max_all_extra) = cur.block_slice(sub_start, sub_last);
                                sub_all_slices[si] = all_sl;
                                let max_title = if exact_title_same[si] {
                                    sub_title_slices[si] = all_sl;
                                    max_all_extra.max(1)
                                } else if let Some(tcur) = exact_title_cur[si].as_mut() {
                                    let (tsl, max_t_extra) = tcur.block_slice(sub_start, sub_last);
                                    sub_title_slices[si] = tsl;
                                    max_t_extra.max(1)
                                } else {
                                    sub_title_slices[si] = &[];
                                    0
                                };
                                if need_ub {
                                    let max_all = max_all_extra.max(1);
                                    sub_ub += bm25_term(
                                        s.idf,
                                        weighted_tf(max_all, max_title),
                                        sm,
                                        avgdl,
                                    );
                                }
                            } else if need_ub {
                                sub_ub += s.upper_bound(sm, avgdl);
                            }
                        }
                        if need_ub && top.can_prune(sub_ub, d) {
                            cur_lo = sub_last
                                .checked_add(1)
                                .and_then(|next| advance_chunk_iter(&mut iter, hi, next));
                            continue;
                        }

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
                            let srel = (sd - *first_doc_id) as usize;
                            let dl = lengths[srel].max(1);
                            let norm = bm25_norm(dl, avgdl);
                            let mut score = 0.0f32;
                            for (si, s) in scorers.iter().enumerate() {
                                if exact_all_cur[si].is_some() {
                                    let (_, title_opt) = s.exact.expect("exact scorer");
                                    let tf_all = lookup_tf_in_slice64(sub_all_slices[si], sd);
                                    let tf_title = if exact_title_same[si] {
                                        tf_all
                                    } else {
                                        match title_opt {
                                            Some(tp) if tp.bm.contains(sd) => {
                                                lookup_tf_in_slice64(sub_title_slices[si], sd)
                                            }
                                            _ => 0,
                                        }
                                    };
                                    score += bm25_term_with_norm(
                                        s.idf,
                                        weighted_tf(tf_all, tf_title),
                                        norm,
                                    );
                                } else {
                                    score += s.score_doc(sd, norm);
                                }
                            }
                            top.push(sd, score)?;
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
                        let dl = blk.get(d).unwrap_or(1).max(1);
                        let norm = bm25_norm(dl, avgdl);
                        let mut score = 0.0f32;
                        for s in scorers {
                            score += s.score_doc(d, norm);
                        }
                        top.push(d, score)?;
                        cur_lo = iter.next();
                    }
                }
            }
        }
    }
    Ok(())
}

/// Exact 64-bit Okapi BM25 top-K scorer with tiered Block-Max WAND pruning over 4,096-doc and
/// 128-doc blocks on clean base segments, falling back cleanly across arbitrary 64-bit chunks and
/// multi-segment layers.
#[allow(clippy::too_many_arguments)]
pub(super) fn score_top_k64(
    matched: &Candidates,
    resolved: &[ResolvedToken64],
    doc_count: u64,
    total_doc_len: u64,
    plan: &LayerPlan<'_>,
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> Result<Vec<(u64, f32)>> {
    let n_docs = doc_count.max(1) as f32;
    let avgdl = (total_doc_len.max(1) as f32 / n_docs).max(1.0);

    if let Some(base) = plan.single_clean_base
        && !base.meta().doc_len_dir.is_empty()
    {
        if resolved.len() == 1 {
            return score_single_token64(
                matched,
                &resolved[0],
                n_docs,
                avgdl,
                base,
                limit,
                include_ties,
                res,
            );
        }
        let scorers: Vec<TokenScorer64<'_>> = resolved
            .iter()
            .map(|rt| TokenScorer64::new(rt, n_docs))
            .collect();
        let mut top = TopKState::new(limit, include_ties, res);
        score_multi_on_base64(matched, &scorers, avgdl, base, &mut top, res)?;
        return Ok(top.finish());
    }

    let scorers: Vec<TokenScorer64<'_>> = resolved
        .iter()
        .map(|rt| TokenScorer64::new(rt, n_docs))
        .collect();
    let mut top = TopKState::new(limit, include_ties, res);

    // General multi-layer / overlay path with global-min upper-bound short-circuiting.
    let global_min = plan.global_min_dl();
    let global_ub: f32 = scorers
        .iter()
        .map(|s| s.upper_bound(global_min, avgdl))
        .sum();
    for (idx, doc_id) in matched.iter().enumerate() {
        if (idx & 0x3ff) == 0 {
            res.check_cancel()?;
        }
        if !include_ties
            && let Some(floor) = top.floor()
            && (global_ub < floor.score
                || (global_ub.to_bits() == floor.score.to_bits() && doc_id >= floor.doc_id))
        {
            break;
        }
        let dl = plan.doc_len(doc_id)?.unwrap_or(1).max(1);
        let norm = bm25_norm(dl, avgdl);
        let mut score = 0.0f32;
        for s in &scorers {
            score += s.score_doc(doc_id, norm);
        }
        top.push(doc_id, score)?;
    }

    Ok(top.finish())
}

pub(super) fn finalize_scored_heap(
    heap: BinaryHeap<ScoredDoc64>,
    ties: Vec<ScoredDoc64>,
    include_ties: bool,
) -> Vec<(u64, f32)> {
    let mut out: Vec<ScoredDoc64> = heap.into_vec();
    if include_ties && !ties.is_empty() {
        let floor_bits = out
            .iter()
            .map(|d| d.score)
            .min_by(f32::total_cmp)
            .map(f32::to_bits);
        if let Some(fb) = floor_bits {
            for t in ties {
                if t.score.to_bits() == fb {
                    out.push(t);
                }
            }
        }
    }
    out.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    out.into_iter().map(|d| (d.doc_id, d.score)).collect()
}
