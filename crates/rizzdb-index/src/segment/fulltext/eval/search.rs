//! `FtsSnapshot` search, phrase matching, facet intersection, and overlay evaluation.

use super::*;

impl FtsSnapshot {
    /// Creates an empty snapshot for a newly created index covering `lower..=upper`.
    pub fn empty(
        index: IndexId,
        table: TableId,
        columns: Vec<ColumnId>,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self {
        Self {
            index,
            table,
            columns,
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower,
            upper,
        }
    }

    /// Whether this snapshot covers `read_ts` (`lower <= read_ts`).
    ///
    /// Commits touching indexed columns apply synchronously inside `CommitSection` before
    /// `visible_ts` advances, so any valid snapshot `read_ts <= visible_ts` with `lower <= read_ts`
    /// is covered even when unrelated tables advance `visible_ts` past `self.upper`.
    #[inline]
    pub fn covers(&self, read_ts: Timestamp) -> bool {
        self.lower <= read_ts
    }

    /// Exact live document count summed across base + deltas + frozen + active.
    pub fn doc_count(&self) -> u64 {
        let mut total: i64 = self.base.as_ref().map_or(0, |b| b.meta().doc_count_delta);
        for d in &self.deltas {
            total += d.meta().doc_count_delta;
        }
        for f in &self.frozen {
            total += f.doc_count_delta;
        }
        total += self.active.doc_count_delta;
        total.max(0) as u64
    }

    /// Exact total document length summed across base + deltas + frozen + active.
    pub fn total_doc_len(&self) -> u64 {
        let mut total: i64 = self
            .base
            .as_ref()
            .map_or(0, |b| b.meta().total_doc_len_delta);
        for d in &self.deltas {
            total += d.meta().total_doc_len_delta;
        }
        for f in &self.frozen {
            total += f.total_doc_len_delta;
        }
        total += self.active.total_doc_len_delta;
        total.max(0) as u64
    }

    /// Vocabulary size estimate (exact when only a single base segment or single active delta).
    pub fn vocab_size(&self) -> usize {
        if self.deltas.is_empty() && self.frozen.is_empty() && self.active.is_empty() {
            return self
                .base
                .as_ref()
                .map_or(0, |b| b.meta().vocab_size as usize);
        }
        if self.base.is_none() && self.deltas.is_empty() && self.frozen.is_empty() {
            return self.active.terms.len();
        }
        let mut v = self
            .base
            .as_ref()
            .map_or(0usize, |b| b.meta().vocab_size as usize);
        for d in &self.deltas {
            v = v.saturating_add(d.meta().vocab_size as usize);
        }
        for f in &self.frozen {
            v = v.saturating_add(f.terms.len());
        }
        v.saturating_add(self.active.terms.len())
    }

    /// Approximate resident memory of this snapshot (delta bytes + tiny segment metadata directories).
    pub fn memory_bytes(&self) -> u64 {
        let mut b = self.active.approx_bytes();
        for f in &self.frozen {
            b = b.saturating_add(f.approx_bytes());
        }
        if let Some(base) = &self.base {
            b = b.saturating_add(base.meta().memory_bytes());
        }
        for d in &self.deltas {
            b = b.saturating_add(d.meta().memory_bytes());
        }
        b
    }

    /// Exact 64-bit set of rows mutated strictly after `read_ts` (`ts > read_ts`).
    pub fn dirty_after(&self, read_ts: Timestamp) -> Candidates {
        let mut out = Candidates::new();
        if read_ts >= self.upper {
            return out;
        }
        if let Some(b) = &self.base {
            b.accumulate_dirty_after(read_ts, &mut out);
        }
        for d in &self.deltas {
            d.accumulate_dirty_after(read_ts, &mut out);
        }
        for f in &self.frozen {
            f.accumulate_dirty_after(read_ts, &mut out);
        }
        self.active.accumulate_dirty_after(read_ts, &mut out);
        out
    }

    /// Looks up the live document length of `doc_id` at `self.upper` (`None` if deleted/absent).
    pub fn doc_len_at_upper(&self, doc_id: u64) -> Result<Option<u16>> {
        Ok(self.doc_lens_at_upper_sorted(&[doc_id])?[0])
    }

    /// Batched lookup of live document lengths at `self.upper` for strictly ascending `doc_ids`.
    /// Walks layers newest-to-oldest without materializing `LayerPlan` masks and caches the active
    /// 4,096-doc `DocLenBlock` on `self.base` across sorted IDs so FTS updates/deletes avoid
    /// reading full text columns from LSM storage even across consecutive transactions.
    pub fn doc_lens_at_upper_sorted(&self, sorted_doc_ids: &[u64]) -> Result<Vec<Option<u16>>> {
        if sorted_doc_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(sorted_doc_ids.len());
        let base_dir = self.base.as_ref().map(|b| b.meta().doc_len_dir.as_slice());
        let mut base_block_idx = 0usize;
        let mut base_cached: Option<(usize, Arc<DocLenBlock>)> = None;

        'doc: for &doc_id in sorted_doc_ids {
            // 1. Active in-memory delta (newest).
            if !self.active.is_empty() {
                if let Some(&dl) = self.active.doc_lengths.get(&doc_id) {
                    out.push(Some(dl));
                    continue 'doc;
                }
                if self.active.deleted.contains(doc_id) {
                    out.push(None);
                    continue 'doc;
                }
            }
            // 2. Frozen in-memory deltas (newest -> oldest).
            for f in self.frozen.iter().rev() {
                if let Some(&dl) = f.doc_lengths.get(&doc_id) {
                    out.push(Some(dl));
                    continue 'doc;
                }
                if f.deleted.contains(doc_id) {
                    out.push(None);
                    continue 'doc;
                }
            }
            // 3. Flushed delta segments (newest -> oldest).
            for s in self.deltas.iter().rev() {
                if s.meta().written_docs.contains(doc_id) {
                    out.push(s.doc_len(doc_id)?);
                    continue 'doc;
                }
                if s.meta().deleted.contains(doc_id) {
                    out.push(None);
                    continue 'doc;
                }
            }
            // 4. Base segment (cached monotonic 4,096-doc DocLenBlock cursor).
            if let (Some(b), Some(dir)) = (self.base.as_ref(), base_dir) {
                while base_block_idx < dir.len() && dir[base_block_idx].last_doc_id < doc_id {
                    base_block_idx += 1;
                }
                if base_block_idx >= dir.len() || doc_id < dir[base_block_idx].first_doc_id {
                    out.push(None);
                } else {
                    let blk = match &base_cached {
                        Some((i, blk)) if *i == base_block_idx => Arc::clone(blk),
                        _ => {
                            let blk = b.read_doc_len_block(base_block_idx)?;
                            base_cached = Some((base_block_idx, Arc::clone(&blk)));
                            blk
                        }
                    };
                    out.push(blk.get(doc_id));
                }
            } else {
                out.push(None);
            }
        }
        Ok(out)
    }

    /// Computes exact `(eff_doc_count, eff_total_doc_len)` for `(self \ affected) ∪ overlay`.
    pub(super) fn overlay_corpus_stats(
        &self,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<(u64, u64)> {
        let mut eff_docs = self.doc_count();
        let mut eff_total_len = self.total_doc_len();
        if !affected.is_empty() {
            let mut stats_held = Reservation::new(res);
            let plan = LayerPlan::build(self, None, res, &mut stats_held)?;
            for (idx, doc_id) in affected.iter().enumerate() {
                if (idx & 0xff) == 0 {
                    res.check_cancel()?;
                }
                if let Some(old_dl) = plan.doc_len(doc_id)?
                    && old_dl > 0
                {
                    eff_docs = eff_docs.saturating_sub(1);
                    eff_total_len = eff_total_len.saturating_sub(u64::from(old_dl));
                }
            }
        }
        eff_docs = eff_docs.saturating_add(overlay.doc_lengths.len() as u64);
        let ov_len: u64 = overlay
            .doc_lengths
            .iter()
            .map(|(_, &dl)| u64::from(dl))
            .sum();
        eff_total_len = eff_total_len.saturating_add(ov_len);
        Ok((eff_docs, eff_total_len))
    }

    /// Executes an exact 64-bit FTS search returning full `matched: Candidates` + top-K BM25 rows.
    pub fn search(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult64> {
        self.search_inner(query, filter, limit, None, true, false, res)
    }

    /// Executes an exact 64-bit FTS search with MVCC / own-write overlay.
    pub fn search_with_overlay(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult64> {
        self.search_inner(
            query,
            filter,
            limit,
            Some((affected, overlay)),
            true,
            false,
            res,
        )
    }

    /// Executes top-K 64-bit BM25 search without materializing full `matched` bitmap on clean
    /// single-token queries.
    pub fn search_top_k(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(query, filter, limit, None, false, false, res)?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    /// Like [`Self::search_top_k`], retaining all documents tying the `limit`-th score.
    pub fn search_top_k_with_ties(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(query, filter, limit, None, false, true, res)?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    /// Top-K 64-bit BM25 search with MVCC / own-write overlay.
    pub fn search_top_k_with_overlay(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(
            query,
            filter,
            limit,
            Some((affected, overlay)),
            false,
            false,
            res,
        )?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    /// Top-K-with-ties 64-bit BM25 search with MVCC / own-write overlay.
    pub fn search_top_k_with_ties_overlay(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(
            query,
            filter,
            limit,
            Some((affected, overlay)),
            false,
            true,
            res,
        )?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn search_inner(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        overlay: Option<(&Candidates, &FtsDelta)>,
        need_matched: bool,
        include_ties: bool,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult64> {
        let empty = || FtsSearchResult64 {
            total_hits: 0,
            matched: Candidates::new(),
            top_docs: Vec::new(),
            used_typo_fallback: false,
        };
        if filter.is_some_and(Candidates::is_empty) {
            return Ok(empty());
        }
        let parsed = parse_query(query);
        if parsed.is_empty() {
            return Ok(empty());
        }
        let (doc_count, total_doc_len) = match overlay {
            Some((aff, ov)) => self.overlay_corpus_stats(aff, ov, res)?,
            None => (self.doc_count(), self.total_doc_len()),
        };
        if doc_count == 0 {
            return Ok(empty());
        }

        let mut held = Reservation::new(res);
        let plan = LayerPlan::build(self, overlay, res, &mut held)?;
        let need_title = limit > 0;
        let mut resolved: Vec<ResolvedToken64> =
            Vec::with_capacity(parsed.free_tokens.len() + parsed.phrases.len() * 2);
        let mut used_typo_fallback = false;

        for (tok, explicit_prefix, exact_only) in &parsed.free_tokens {
            res.check_cancel()?;
            let exact = plan.resolve_exact(tok.as_str(), need_title, &mut held)?;
            let mut expanded = Vec::new();
            if !*exact_only {
                let should_prefix = *explicit_prefix || exact.is_none();
                if should_prefix {
                    let prefix_hits = plan.resolve_prefix(
                        tok.as_str(),
                        exact.is_some(),
                        need_title,
                        res,
                        &mut held,
                    )?;
                    for (_, (post, title_post)) in prefix_hits {
                        expanded.push((post, title_post, PREFIX_BOOST));
                    }
                }
                if exact.is_none() && expanded.is_empty() && tok.len() >= 4 {
                    let typos = plan.collect_typos(tok.as_str(), need_title, res, &mut held)?;
                    if !typos.is_empty() {
                        used_typo_fallback = true;
                        for (_, (post, title_post)) in typos {
                            expanded.push((post, title_post, TYPO_BOOST));
                        }
                    }
                }
            }
            let Some(rt) = build_resolved_token64(exact, expanded, &mut held)? else {
                return Ok(empty());
            };
            resolved.push(rt);
        }

        for phrase in &parsed.phrases {
            for term in phrase {
                res.check_cancel()?;
                let Some(exact) = plan.resolve_exact(term.as_str(), need_title, &mut held)? else {
                    return Ok(empty());
                };
                let Some(rt) = build_resolved_token64(Some(exact), Vec::new(), &mut held)? else {
                    return Ok(empty());
                };
                resolved.push(rt);
            }
        }

        resolved.sort_by_key(ResolvedToken64::bitmap_len);

        enum MatchedSet<'a> {
            Borrowed(&'a Candidates),
            Owned(Candidates),
        }
        impl MatchedSet<'_> {
            fn as_ref(&self) -> &Candidates {
                match self {
                    Self::Borrowed(c) => c,
                    Self::Owned(c) => c,
                }
            }
            fn into_owned(self) -> Candidates {
                match self {
                    Self::Borrowed(c) => c.clone(),
                    Self::Owned(c) => c,
                }
            }
        }

        // Compute candidate intersection (avoiding cloning single-token bitmap when `!need_matched`).
        let mut matched_set = if let Some(f) = filter {
            MatchedSet::Owned(intersect_with_filter64(&resolved, f, res, &mut held)?)
        } else if resolved.len() == 1 && parsed.phrases.is_empty() && !need_matched {
            MatchedSet::Borrowed(resolved[0].bitmap.as_ref())
        } else if resolved.len() == 1 {
            let mb =
                usize::try_from(resolved[0].bitmap.as_ref().heap_bytes()).unwrap_or(usize::MAX);
            if mb > 0 {
                held.grow(mb)?;
            }
            MatchedSet::Owned(resolved[0].bitmap.as_ref().clone())
        } else {
            MatchedSet::Owned(intersect_resolved64(&resolved, res, &mut held)?)
        };

        if !parsed.phrases.is_empty() && !matched_set.as_ref().is_empty() {
            let filtered = filter_phrases64(
                &plan,
                matched_set.into_owned(),
                &parsed.phrases,
                res,
                &mut held,
            )?;
            matched_set = MatchedSet::Owned(filtered);
        }

        let total_hits = matched_set.as_ref().len();
        if total_hits == 0 || limit == 0 {
            return Ok(FtsSearchResult64 {
                total_hits,
                matched: if need_matched {
                    matched_set.into_owned()
                } else {
                    Candidates::new()
                },
                top_docs: Vec::new(),
                used_typo_fallback,
            });
        }

        let top_docs = score_top_k64(
            matched_set.as_ref(),
            &resolved,
            doc_count,
            total_doc_len,
            &plan,
            limit,
            include_ties,
            res,
        )?;

        Ok(FtsSearchResult64 {
            total_hits,
            matched: if need_matched {
                matched_set.into_owned()
            } else {
                Candidates::new()
            },
            top_docs,
            used_typo_fallback,
        })
    }
}

pub(super) fn build_resolved_token64(
    exact: Option<PostingPair64>,
    expanded: Vec<(Arc<PostingList64>, Option<Arc<PostingList64>>, f32)>,
    held: &mut Reservation<'_>,
) -> Result<Option<ResolvedToken64>> {
    if expanded.is_empty() {
        let Some((all, title)) = exact else {
            return Ok(None);
        };
        if all.bm.is_empty() {
            return Ok(None);
        }
        let bitmap = Arc::clone(&all.bm);
        return Ok(Some(ResolvedToken64 {
            bitmap,
            exact: Some((all, title)),
            expanded,
        }));
    }
    let mut charged = 0usize;
    let mut union_bm = match &exact {
        Some((all, _)) => {
            let b = usize::try_from(all.bm.as_ref().heap_bytes()).unwrap_or(usize::MAX);
            if b > 0 {
                held.grow(b)?;
                charged = b;
            }
            all.bm.as_ref().clone()
        }
        None => Candidates::new(),
    };
    for (p, _, _) in &expanded {
        let add_est = usize::try_from(p.bm.as_ref().heap_bytes()).unwrap_or(usize::MAX);
        if add_est > 0 {
            held.grow(add_est)?;
            charged = charged.saturating_add(add_est);
        }
        union_bm.or_assign(p.bm.as_ref());
        let actual = usize::try_from(union_bm.heap_bytes()).unwrap_or(usize::MAX);
        if actual < charged {
            held.shrink(charged - actual);
            charged = actual;
        } else if actual > charged {
            held.grow(actual - charged)?;
            charged = actual;
        }
    }
    if union_bm.is_empty() {
        if charged > 0 {
            held.shrink(charged);
        }
        return Ok(None);
    }
    Ok(Some(ResolvedToken64 {
        bitmap: Arc::new(union_bm),
        exact,
        expanded,
    }))
}

pub(super) fn intersect_resolved64(
    resolved: &[ResolvedToken64],
    res: &dyn Resources,
    held: &mut Reservation<'_>,
) -> Result<Candidates> {
    debug_assert!(!resolved.is_empty());
    let mut charged =
        usize::try_from(resolved[0].bitmap.as_ref().heap_bytes()).unwrap_or(usize::MAX);
    if charged > 0 {
        held.grow(charged)?;
    }
    let mut acc = resolved[0].bitmap.as_ref().clone();
    for rt in resolved.iter().skip(1) {
        res.check_cancel()?;
        if acc.is_empty() {
            break;
        }
        let next = acc.and(rt.bitmap.as_ref());
        let next_b = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
        if next_b > charged {
            held.grow(next_b - charged)?;
        } else if next_b < charged {
            held.shrink(charged - next_b);
        }
        charged = next_b;
        acc = next;
    }
    Ok(acc)
}

pub(super) fn intersect_with_filter64(
    resolved: &[ResolvedToken64],
    filter: &Candidates,
    res: &dyn Resources,
    held: &mut Reservation<'_>,
) -> Result<Candidates> {
    let mut charged;
    let mut a = if filter.len() <= resolved[0].bitmap_len() {
        charged = usize::try_from(filter.heap_bytes()).unwrap_or(usize::MAX);
        if charged > 0 {
            held.grow(charged)?;
        }
        filter.clone()
    } else {
        let est = usize::try_from(
            resolved[0]
                .bitmap
                .as_ref()
                .heap_bytes()
                .min(filter.heap_bytes()),
        )
        .unwrap_or(usize::MAX);
        if est > 0 {
            held.grow(est)?;
        }
        let out = resolved[0].bitmap.as_ref().and(filter);
        let actual = usize::try_from(out.heap_bytes()).unwrap_or(usize::MAX);
        if actual > est {
            held.grow(actual - est)?;
        } else if actual < est {
            held.shrink(est - actual);
        }
        charged = actual;
        out
    };
    let skip = usize::from(filter.len() > resolved[0].bitmap_len());
    for rt in resolved.iter().skip(skip) {
        res.check_cancel()?;
        if a.is_empty() {
            break;
        }
        let next = a.and(rt.bitmap.as_ref());
        let next_b = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
        if next_b > charged {
            held.grow(next_b - charged)?;
        } else if next_b < charged {
            held.shrink(charged - next_b);
        }
        charged = next_b;
        a = next;
    }
    Ok(a)
}

pub(super) fn filter_phrases64(
    plan: &LayerPlan<'_>,
    mut matched: Candidates,
    phrases: &[Vec<String>],
    res: &dyn Resources,
    held: &mut Reservation<'_>,
) -> Result<Candidates> {
    let mut pos_cache: HashMap<&str, Arc<PositionList64>> = HashMap::new();
    let mut matched_bytes = usize::try_from(matched.heap_bytes()).unwrap_or(usize::MAX);
    for phrase in phrases {
        if matched.is_empty() {
            break;
        }
        for term in phrase {
            if !pos_cache.contains_key(term.as_str()) {
                let Some(pl) = plan.resolve_positions(term.as_str(), held)? else {
                    if matched_bytes > 0 {
                        held.shrink(matched_bytes);
                    }
                    return Ok(Candidates::new());
                };
                pos_cache.insert(term.as_str(), pl);
            }
        }
        let lists: Vec<&PositionList64> = phrase
            .iter()
            .map(|t| pos_cache[t.as_str()].as_ref())
            .collect();
        let mut next = Candidates::new();
        let mut next_bytes = 0usize;
        for (idx, doc_id) in matched.iter().enumerate() {
            if (idx & 0x3f) == 0 {
                res.check_cancel()?;
                let cur = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
                if cur > next_bytes {
                    held.grow(cur - next_bytes)?;
                    next_bytes = cur;
                }
            }
            if doc_matches_phrase64(doc_id, &lists) {
                next.insert(doc_id);
            }
        }
        let final_next = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
        if final_next > next_bytes {
            held.grow(final_next - next_bytes)?;
            next_bytes = final_next;
        }
        drop(matched);
        if matched_bytes > 0 {
            held.shrink(matched_bytes);
        }
        matched = next;
        matched_bytes = next_bytes;
    }
    Ok(matched)
}

pub(super) fn doc_matches_phrase64(doc_id: u64, lists: &[&PositionList64]) -> bool {
    if lists.len() < 2 {
        return true;
    }
    let first_positions = lists[0].positions_of(doc_id);
    if first_positions.is_empty() {
        return false;
    }
    let mut rest: Vec<&[u32]> = Vec::with_capacity(lists.len() - 1);
    for l in &lists[1..] {
        let p = l.positions_of(doc_id);
        if p.is_empty() {
            return false;
        }
        rest.push(p);
    }
    'outer: for &start_pos in first_positions {
        for (step, positions) in rest.iter().enumerate() {
            let Some(target) = start_pos.checked_add((step + 1) as u32) else {
                continue 'outer;
            };
            if positions.binary_search(&target).is_err() {
                continue 'outer;
            }
        }
        return true;
    }
    false
}
