//! Access-path costing and selection (`choose`, `choose_with_base`, `Extreme`, `extremes`).

use super::*;

/// The cheapest read of the table for `facts`, at the snapshot of `storage` and the
/// parameter values of `env`. `keep` is the number of rows the limit and offset take, when
/// known. With it, whether the read answers every conjunct of the filter: each row it hands
/// out satisfies them all, so the filter need not run.
pub(crate) fn choose(
    facts: &Facts,
    t: &Target<'_>,
    keep: Option<usize>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<(Read, bool)> {
    choose_with_base(facts, t, keep, None, env, storage)
}

/// Like [`choose`], intersecting every candidate set with an exact `base_rows` set (e.g.,
/// full-text search matches) and restricting ordered reads to [`Read::Stop`] prefiltered by the
/// intersected candidates.
pub(crate) fn choose_with_base(
    facts: &Facts,
    t: &Target<'_>,
    keep: Option<usize>,
    base_rows: Option<&Candidates>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<(Read, bool)> {
    if let Some(base) = base_rows
        && base.is_empty()
    {
        return Ok((Read::Nothing, true));
    }
    let def = t.def;
    // Primary key: single-column points (`=` or `IN`) or full composite equality need no price.
    if base_rows.is_none()
        && let Some(key) = t.pk
    {
        let u = key_use(facts, &key.slots, &key.icols);
        let m = u.eq.len();
        if m == key.dts.len() {
            let exact = m == facts.conjuncts;
            match key_values(&u.eq, key.dts.iter().copied(), env)? {
                Ok(eq) if m == 1 => return Ok((Read::Points(eq), exact)),
                Ok(eq) => {
                    if let Some(pk_id) = def.primary_key_index {
                        let range = KeyRange::index_prefix(&key.icols, &eq)?;
                        let read = if range.is_empty() {
                            Read::Nothing
                        } else {
                            Read::Index(pk_id, vec![range], IndexKeep::All)
                        };
                        return Ok((read, exact));
                    }
                }
                Err(Some(read)) => return Ok((read, exact)),
                Err(None) => {}
            }
        } else if m == 0
            && key.dts.len() == 1
            && let Some(members) = u.lead_in
            && let Some(points) = member_values(members, key.dts[0], env)?
        {
            let exact = facts.conjuncts == 1;
            let read = if points.is_empty() {
                Read::Nothing
            } else {
                Read::Points(points)
            };
            return Ok((read, exact));
        }
    }
    // Without an estimate, a table is assumed large enough that a key read pays.
    let rows = storage.table_rows_estimate(def.id).unwrap_or(ASSUMED_ROWS);
    // A read of no columns whose index answers every conjunct counts the index's entries
    // without fetching a row (`COUNT(*)`).
    let price = |entries: u64, answered: usize| {
        let c = estimate_ordered_vs_scan(OrderedCostInput {
            storage: def.storage,
            rows,
            candidates: entries.min(rows),
            scan_cols: t.read_cols,
            fetch_cols: t.fetch_cols,
            filter_conjuncts: facts.conjuncts,
            residual_conjuncts: facts.conjuncts.saturating_sub(answered),
            count_only: t.read_cols == 0 && answered >= facts.conjuncts,
        });
        (c.bitmap, c.scan)
    };
    // Walking `entries` of an ordered index without fetching their rows.
    let walk = |entries: u64| {
        estimate_ordered_vs_scan(OrderedCostInput {
            storage: def.storage,
            rows,
            candidates: entries.min(rows),
            scan_cols: t.read_cols,
            fetch_cols: 0,
            filter_conjuncts: 0,
            residual_conjuncts: 0,
            count_only: true,
        })
        .bitmap
    };
    let (_, full) = price(0, 0);
    let mut best = (full, Read::Full, false);
    let mut best_non_stop: (f64, Read) = (full, Read::Full);

    let indexes = storage.indexes_of(def.id);
    let bitmap = match bitmap_conds(facts, t, &indexes, env, storage)? {
        Some(Err(read)) => return Ok((read, base_rows.is_some())),
        Some(Ok(b)) => Some(b),
        None => None,
    };
    if base_rows.is_none()
        && let Some(b) = bitmap.as_ref()
    {
        let bitmap_exact = b.answered() == facts.conjuncts;
        if t.read_cols == 0 && bitmap_exact {
            let cost = walk(1);
            best = (cost, Read::Bitmap(b.scan.clone()), true);
            if cost < best_non_stop.0 {
                best_non_stop = (cost, Read::Bitmap(b.scan.clone()));
            }
        } else if let Some((scan, cost)) = bitmap_price(facts, t, b)
            && cost < best.0
        {
            if cost < best_non_stop.0 {
                best_non_stop = (cost, Read::Bitmap(scan.clone()));
            }
            best = (cost, Read::Bitmap(scan), false);
        }
    }
    // The bitmap scan of the conditions on columns the key's ranges do not pin, that a read
    // which runs the filter reads only the rows of; whether its rows then satisfy the filter
    // (its conjuncts and the key's are all of them); how many conjuncts it answers; and the
    // share of the table's rows it keeps.
    let prefilter =
        |key: &[usize], fixed: usize, key_bound_end: usize, answered: usize, bounds_exact: bool| {
            let b = bitmap.as_ref()?;
            let mut conds = Vec::new();
            let mut extra_answered = 0usize;
            let mut kept_cands: Option<u64> = None;
            for (((c, &s), &ans), &cands) in b
                .scan
                .conds
                .iter()
                .zip(&b.slots)
                .zip(&b.cond_answered)
                .zip(&b.cond_candidates)
            {
                if key[..fixed].contains(&s) {
                    continue;
                }
                conds.push(c.clone());
                if !key[..key_bound_end].contains(&s) {
                    extra_answered += ans;
                }
                kept_cands = Some(kept_cands.map_or(cands, |prev| prev.min(cands)));
            }
            if conds.is_empty() {
                return None;
            }
            let exact = bounds_exact && extra_answered + answered == facts.conjuncts;
            #[allow(clippy::cast_precision_loss)]
            let kept = kept_cands.unwrap_or(b.candidates) as f64 / b.rows.max(1) as f64;
            let scan = BitmapScan {
                table: def.id,
                conds,
            };
            Some((Prefilter::Bitmap(scan, exact), extra_answered, kept))
        };
    // Native JSONB path-level selectivity for residual JSONB filter conjuncts (`docs/internals/query-execution.md`).
    let (jsonb_est_count, jsonb_est_sel): (usize, f64) = {
        let mut count = 0usize;
        let mut sel = 1.0_f64;
        for pred in &facts.jsonb_preds {
            if let Some(s) = crate::jsonb_selectivity::estimate_conjunct_selectivity(
                pred,
                def.id,
                &|slot| t.slots.get(slot).copied(),
                storage,
            ) {
                count += 1;
                sel *= s.clamp(0.0, 1.0);
            }
        }
        (count, sel)
    };
    // The cost of a read in order that runs the filter until `n` rows of each of `ranges`
    // ranges pass it, `entries` in them: walking the entries, and fetching the rows the
    // prefilter keeps of them.
    let stop_cost =
        |n: usize, ranges: usize, entries: u64, answered: usize, eqs: usize, pre: Option<f64>| {
            let residual = facts.conjuncts.saturating_sub(answered);
            let fetched = if pre.is_none() && jsonb_est_count > 0 && residual >= jsonb_est_count {
                let other_res = residual.saturating_sub(jsonb_est_count);
                let other_eqs = eqs.min(other_res);
                let other_sel = 0.1_f64.powi(other_eqs.min(4) as i32)
                    * 0.5_f64.powi((other_res - other_eqs).min(4) as i32);
                let combined_sel = (jsonb_est_sel * other_sel).clamp(0.0, 1.0);
                #[allow(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss
                )]
                let need = if combined_sel <= 0.0 {
                    entries
                } else {
                    ((n as f64) / combined_sel).ceil().min(entries as f64) as u64
                };
                need.saturating_mul(ranges as u64).min(entries)
            } else {
                stop_entries(n, residual, eqs, entries)
                    .saturating_mul(ranges as u64)
                    .min(entries)
            };
            match pre {
                None => price(fetched, answered).0,
                Some(kept) => {
                    #[allow(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss
                    )]
                    let walked = ((fetched as f64 / kept.max(1e-6)) as u64).min(entries);
                    walk(walked) + price(fetched, answered).0
                }
            }
        };
    // The rows of the JSON-path tests (and base_rows when given), how many conjuncts they answer,
    // which table slots their scalar bitmap conjuncts already cover, and whether they answer every
    // conjunct of `facts`.
    struct CandRows {
        set: Arc<Candidates>,
        used: Vec<IndexId>,
        answered: usize,
        exact: bool,
        slots: Vec<usize>,
    }
    let mut cand_rows: Option<CandRows> = None;
    match json_read(facts, t, &indexes, rows, bitmap.as_ref(), env, storage)? {
        Some(Err(read)) => return Ok((read, base_rows.is_some())),
        Some(Ok(j)) => {
            if base_rows.is_none() && j.cost < best.0 {
                let ids = RowIds::from_candidates(&j.set, env.rc)?;
                best = (j.cost, Read::Rows(ids, j.used.clone()), j.exact);
            }
            cand_rows = Some(CandRows {
                set: Arc::new(j.set),
                used: j.used,
                answered: j.answered,
                exact: j.exact,
                slots: j.slots,
            });
        }
        None => {}
    }
    if let Some(base) = base_rows {
        let (set, used, answered, slots) = match cand_rows.take() {
            Some(c) => (base.and(&c.set), c.used, c.answered, c.slots),
            None => {
                if let Some(b) = bitmap.as_ref()
                    && let Some(bm_rows) = storage.bitmap_rows(&b.scan)?
                {
                    let mut used = Vec::new();
                    for c in &b.scan.conds {
                        if !used.contains(&c.index) {
                            used.push(c.index);
                        }
                    }
                    (base.and(&bm_rows), used, b.answered(), b.slots.clone())
                } else {
                    (base.clone(), Vec::new(), 0, Vec::new())
                }
            }
        };
        if set.is_empty() {
            return Ok((Read::Nothing, true));
        }
        let exact_base = answered == facts.conjuncts;
        let base_cost = estimate_bitmap_vs_scan(BitmapCostInput {
            storage: t.def.storage,
            rows,
            candidates: set.len(),
            scan_cols: t.read_cols,
            fetch_cols: t.fetch_cols,
            filter_conjuncts: facts.conjuncts,
            residual_conjuncts: facts.conjuncts.saturating_sub(answered),
            is_facet_fetch: false,
        })
        .bitmap;
        let ids = RowIds::from_candidates(&set, env.rc)?;
        best = (base_cost, Read::Rows(ids, used.clone()), exact_base);
        cand_rows = Some(CandRows {
            set: Arc::new(set),
            used,
            answered,
            exact: exact_base,
            slots,
        });
    }
    // A read in order takes the pre-computed candidate rows over the bitmap scan's: they hold the
    // bitmap scan's conditions (and any `base_rows`) too. When the ordered index's fixed prefix
    // slots are already subsumed by `cand_rows`, conditional hit rate within the partition is
    // `|set| / max(entries, |set|)` rather than `|set| / rows`.
    let prefilter = |key: &[usize],
                     fixed: usize,
                     key_bound_end: usize,
                     answered: usize,
                     bounds_exact: bool,
                     entries: u64| match &cand_rows {
        Some(c) => {
            let prefix_subsumed =
                fixed > 0 && answered > 0 && key[..fixed].iter().all(|s| c.slots.contains(s));
            let denom = if prefix_subsumed && entries > 0 && entries < rows {
                entries.max(c.set.len())
            } else {
                rows.max(1)
            };
            #[allow(clippy::cast_precision_loss)]
            let kept = (c.set.len() as f64 / denom.max(1) as f64).min(1.0);
            Some((
                Prefilter::Rows(c.set.clone(), c.used.clone(), c.exact),
                c.answered,
                kept,
            ))
        }
        None => prefilter(key, fixed, key_bound_end, answered, bounds_exact),
    };

    // Ordered indexes (including the primary-key ordered unique index). Whether the best read is
    // one of ranges without an estimate, or one in order that stops before
    // `RANGE_ESTIMATE_MIN_ENTRIES` entries.
    let (mut unestimated_best, mut bounded_stop_best) = (false, false);
    for idx in indexes {
        let IndexKind::Ordered {
            keys, predicate, ..
        } = &idx.kind
        else {
            continue;
        };
        if !storage.index_readable(idx.id) {
            continue;
        }
        // Soundness gate (`docs/internals/indexes-and-segments.md`): a partial index may ONLY be considered when the query's
        // `WHERE` filter strongly implies the index's predicate under 3VL.
        if let Some(pred) = predicate
            && !rizzdb_sql::implication::typed_filter_implies(&facts.raw_conjuncts, pred, t.slots)
        {
            continue;
        }
        let icols = idx.ordered_index_columns(def);
        let Some((key, u)) = key_use_for_keys(facts, def, t.slots, keys, &icols) else {
            continue;
        };
        let is_partial = predicate.is_some();
        let has_exprs = idx.has_expressions();
        let Some((ranges, keep_rows, bounds_exact)) =
            index_ranges(&icols, &u, facts, keep, env, is_partial)?
        else {
            continue;
        };
        let Some(ranges) = ranges else {
            return Ok((Read::Nothing, base_rows.is_some()));
        };
        // The estimate counts whole blocks of entries: below `RANGE_ESTIMATE_MIN_ENTRIES` over
        // all the ranges it says nothing, and each range is taken as one entry — unless the read
        // spans the whole non-partial index (`u.answered == 0 && !is_partial`), whose size is
        // `rows`.
        let mut estimated = 0u64;
        for r in &ranges {
            let e = storage.index_range_estimate(idx.id, r).unwrap_or(0);
            estimated = estimated.saturating_add(e);
        }
        let effective_answered = if is_partial {
            u.answered.saturating_add(1).min(facts.conjuncts)
        } else {
            u.answered
        };
        let (mut unknown, mut entries) = if effective_answered == 0 {
            (false, rows)
        } else if estimated < RANGE_ESTIMATE_MIN_ENTRIES {
            (true, ranges.len() as u64)
        } else {
            (false, estimated)
        };
        let stop_rule = match keep_rows.clone() {
            Some((n, reverse, tie, has_residual))
                if has_residual || is_partial || base_rows.is_some() =>
            {
                Some((n, reverse, tie))
            }
            _ => None,
        };
        if let Some((n, reverse, tie)) = stop_rule {
            if !t.filters {
                // Without the filter the read keeps every row of its ranges: none when they
                // are the whole non-partial index.
                if effective_answered == 0 || base_rows.is_some() {
                    continue;
                }
            } else {
                let bounded_cols = u
                    .keyset
                    .as_ref()
                    .map_or(usize::from(u.lower.is_some() || u.upper.is_some()), |k| {
                        k.values.len()
                    });
                let fixed_plain = if has_exprs {
                    0
                } else {
                    tie.start.min(key.len())
                };
                let key_bound_end = if has_exprs {
                    0
                } else {
                    (u.fixed() + bounded_cols).min(key.len())
                };
                let pre = prefilter(
                    &key,
                    fixed_plain,
                    key_bound_end,
                    effective_answered,
                    bounds_exact,
                    entries,
                );
                let answered =
                    (effective_answered + pre.as_ref().map_or(0, |p| p.1)).min(facts.conjuncts);
                let eqs = facts.equalities_off(&key[..fixed_plain]);
                let cost = stop_cost(
                    n,
                    ranges.len(),
                    entries,
                    answered,
                    eqs,
                    pre.as_ref().map(|p| p.2),
                );
                // At an equal cost, the read in the sort's order that stops wins; and over a
                // read of ranges without an estimate (up to `RANGE_ESTIMATE_MIN_ENTRIES`
                // entries), one that stops before as many — except an un-prefiltered stop scan
                // with residual equality filters, whose true selectivity can be arbitrarily low
                // (e.g. a selective foreign-key lookup like `user_id = 1` over a 50k-row PK scan).
                let bound = stop_entries(n, facts.conjuncts - effective_answered, eqs, u64::MAX)
                    .saturating_mul(ranges.len() as u64);
                let has_unprefiltered_eq = pre.is_none() && eqs > 0;
                let bounded = !has_unprefiltered_eq && bound < RANGE_ESTIMATE_MIN_ENTRIES;
                if cost <= best.0 || (bounded && unestimated_best) {
                    bounded_stop_best = bounded;
                    unestimated_best = false;
                    let stop = Stop {
                        reverse,
                        n,
                        tie,
                        prefilter: pre.map(|p| p.0),
                        fallback: None,
                    };
                    best = (cost, Read::Stop(idx.id, ranges, stop), false);
                }
                continue;
            }
        }
        if base_rows.is_some() {
            continue;
        }
        let keep_rule = match keep_rows {
            Some((n, reverse, tie, false)) => {
                // Each range keeps `n`.
                entries = entries.min((n as u64).saturating_mul(ranges.len() as u64));
                if reverse {
                    IndexKeep::Last { n, tie }
                } else {
                    IndexKeep::First { n, tie }
                }
            }
            _ => {
                // For an unbounded range scan whose block estimate is below
                // `RANGE_ESTIMATE_MIN_ENTRIES`, refine a single-column equality prefix with an
                // unbanded bitmap's exact cardinality when available so wide partitions do not
                // under-price as 1 entry against shredded columnar scans.
                if unknown
                    && !has_exprs
                    && !is_partial
                    && u.fixed() == 1
                    && u.lower.is_none()
                    && u.upper.is_none()
                    && u.keyset.is_none()
                    && let Some(b) = bitmap.as_ref()
                    && let Some(pos) = b.slots.iter().position(|&s| s == key[0])
                    && b.cond_answered[pos] == 1
                {
                    entries = b.cond_candidates[pos].max(ranges.len() as u64);
                    unknown = false;
                }
                IndexKeep::All
            }
        };
        let (cost, _) = price(entries, effective_answered);
        let unestimated = unknown && matches!(keep_rule, IndexKeep::All);
        if cost < best_non_stop.0 {
            best_non_stop = (cost, Read::Index(idx.id, ranges.clone(), keep_rule.clone()));
        }
        if cost < best.0 && !(unestimated && bounded_stop_best) {
            unestimated_best = unestimated;
            bounded_stop_best = false;
            // The ranges hold keys of values the columns' types admit, so the entries in them
            // satisfy every comparison that bounds them (no `Float32`/`Float64` key: its equality
            // is not the encoding's); an index entry is never `NULL` where a comparison bound it.
            // Partial and expression indexes always retain the residual filter (`exact = false`)
            // so implication never elides tighter query predicates.
            let bounded = u
                .keyset
                .as_ref()
                .map_or(usize::from(u.lower.is_some() || u.upper.is_some()), |k| {
                    k.values.len()
                });
            let exact = !is_partial
                && !has_exprs
                && bounds_exact
                && u.answered == facts.conjuncts
                && icols.iter().take(u.fixed() + bounded).all(|c| {
                    c.data_type.is_key_type()
                        && !matches!(c.data_type, DataType::Float32 | DataType::Float64)
                });
            best = (cost, Read::Index(idx.id, ranges, keep_rule), exact);
        }
    }
    if let Read::Stop(_, _, ref mut stop) = best.1
        && !matches!(stop.prefilter, Some(Prefilter::Rows(..)))
        && !matches!(best_non_stop.1, Read::Full)
    {
        stop.fallback = Some(Box::new(best_non_stop.1));
    }
    Ok((best.1, best.2))
}

/// The bitmap scan of every equality, `IN` set, and range on a column a bitmap index
/// holds unbanded (their intersection) and its cost on the full scan's scale; `Err(Nothing)` when
/// one of them matches nothing, `None` when there is none or no index of them covers the snapshot.
pub(super) fn bitmap_conds(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<BitmapConds, Read>>> {
    use rizzdb_core::TargetCmp;
    let def = t.def;
    let position = |slot: usize| {
        let col = *t.slots.get(slot)?;
        if matches!(
            def.columns[col.index()].data_type,
            DataType::Float32 | DataType::Float64
        ) {
            return None;
        }
        indexes
            .iter()
            .filter_map(|i| {
                let p = i
                    .bitmap_positions()
                    .iter()
                    .position(|b| b.column == col && b.bands.is_none())?;
                Some((i.id, u8::try_from(p).ok()?))
            })
            .min()
    };
    let mut conds = Vec::new();
    let mut slots = Vec::new();
    let mut cond_answered = Vec::new();
    let mut cond_candidates = Vec::new();
    let mut estimate: Option<(u64, u64)> = None;
    let eqs = facts
        .cmps
        .iter()
        .filter(|(_, op, _)| *op == CmpOp::Eq)
        .map(|(slot, _, v)| (*slot, Members::One(v)));
    let sets = facts.ins.iter().map(|(slot, m)| (*slot, Members::Set(m)));
    for (slot, members) in eqs.chain(sets) {
        let Some((index, pos)) = position(slot) else {
            continue;
        };
        let dt = def.columns[t.slots[slot].index()].data_type;
        let values = match members {
            Members::One(e) => match key_value(e, dt, env)? {
                KeyValue::Value(v) => vec![v],
                KeyValue::Null => return Ok(Some(Err(Read::Nothing))),
                KeyValue::Foreign => continue,
            },
            Members::Set(m) => match member_values(m, dt, env)? {
                Some(v) if v.is_empty() => return Ok(Some(Err(Read::Nothing))),
                Some(v) => v,
                None => continue,
            },
        };
        let cond = FacetSelect::new(index, pos, values);
        let one = BitmapScan {
            table: def.id,
            conds: vec![cond.clone()],
        };
        if let Some(e) = storage.bitmap_estimate(&one) {
            estimate = Some(match estimate {
                None => (e.candidates, e.rows),
                Some((c, r)) => (c.min(e.candidates), r.min(e.rows)),
            });
            conds.push(cond);
            slots.push(slot);
            cond_answered.push(1);
            cond_candidates.push(e.candidates);
        }
    }

    // Coalesce range predicates (`>`, `>=`, `<`, `<=`) per unbanded bitmap slot into a
    // `FacetSelect::range` answered in O(log N) via hierarchical level-trees (`ADR-0083`).
    let mut range_slots: Vec<usize> = Vec::new();
    for (slot, op, _) in &facts.cmps {
        if matches!(op, CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le)
            && position(*slot).is_some()
            && !range_slots.contains(slot)
        {
            range_slots.push(*slot);
        }
    }
    for slot in range_slots {
        let Some((index, pos)) = position(slot) else {
            continue;
        };
        let col = t.slots[slot];
        let dt = def.columns[col.index()].data_type;
        if !dt.is_orderable() {
            continue;
        }
        let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
        let mut range_conjuncts = 0usize;
        for (s, op, e) in &facts.cmps {
            if *s != slot || !matches!(op, CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le) {
                continue;
            }
            let v = eval_row(e, &[], &[], env)?;
            if v == Value::Null {
                return Ok(Some(Err(Read::Nothing)));
            }
            match dt.coerce_cmp_for_target(&v, *op) {
                TargetCmp::Exact(ev) => match op {
                    CmpOp::Gt => lower = tighter(lower, Bound::Excluded(ev), true),
                    CmpOp::Ge => lower = tighter(lower, Bound::Included(ev), true),
                    CmpOp::Lt => upper = tighter(upper, Bound::Excluded(ev), false),
                    CmpOp::Le => upper = tighter(upper, Bound::Included(ev), false),
                    _ => continue,
                },
                TargetCmp::Bound { value, op: bop } => match bop {
                    CmpOp::Gt => lower = tighter(lower, Bound::Excluded(value), true),
                    CmpOp::Ge => lower = tighter(lower, Bound::Included(value), true),
                    CmpOp::Lt => upper = tighter(upper, Bound::Excluded(value), false),
                    CmpOp::Le => upper = tighter(upper, Bound::Included(value), false),
                    _ => continue,
                },
                TargetCmp::AlwaysFalse => return Ok(Some(Err(Read::Nothing))),
                TargetCmp::AlwaysTrue | TargetCmp::Unusable => continue,
            }
            range_conjuncts += 1;
        }
        if range_conjuncts == 0 {
            continue;
        }
        let empty = match (&lower, &upper) {
            (Bound::Included(lo), Bound::Included(hi)) => lo > hi,
            (Bound::Included(lo) | Bound::Excluded(lo), Bound::Excluded(hi))
            | (Bound::Excluded(lo), Bound::Included(hi)) => lo >= hi,
            _ => false,
        };
        if empty {
            return Ok(Some(Err(Read::Nothing)));
        }
        let cond = FacetSelect::range(index, pos, lower, upper);
        let Some(e) = storage.bitmap_estimate(&BitmapScan {
            table: def.id,
            conds: vec![cond.clone()],
        }) else {
            continue;
        };
        if e.candidates == 0 {
            return Ok(Some(Err(Read::Nothing)));
        }
        estimate = Some(match estimate {
            None => (e.candidates, e.rows),
            Some((c, r)) => (c.min(e.candidates), r.min(e.rows)),
        });
        conds.push(cond);
        slots.push(slot);
        cond_answered.push(range_conjuncts);
        cond_candidates.push(e.candidates);
    }

    let Some((candidates, rows)) = estimate else {
        return Ok(None);
    };
    Ok(Some(Ok(BitmapConds {
        scan: BitmapScan {
            table: def.id,
            conds,
        },
        slots,
        cond_answered,
        cond_candidates,
        candidates,
        rows,
    })))
}

/// The bitmap conditions of a table's filter: their scan, the slot and conjunct count of each,
/// and the estimated candidates and table rows.
pub(super) struct BitmapConds {
    pub(super) scan: BitmapScan,
    pub(super) slots: Vec<usize>,
    pub(super) cond_answered: Vec<usize>,
    pub(super) cond_candidates: Vec<u64>,
    pub(super) candidates: u64,
    pub(super) rows: u64,
}

impl BitmapConds {
    pub(super) fn answered(&self) -> usize {
        self.cond_answered.iter().sum()
    }
}

/// The bitmap scan of `b` and its cost on the full scan's scale, `None` when the scan is
/// cheaper.
pub(super) fn bitmap_price(
    facts: &Facts,
    t: &Target<'_>,
    b: &BitmapConds,
) -> Option<(BitmapScan, f64)> {
    let c = estimate_bitmap_vs_scan(BitmapCostInput {
        storage: t.def.storage,
        rows: b.rows,
        candidates: b.candidates,
        scan_cols: t.read_cols,
        fetch_cols: t.fetch_cols,
        filter_conjuncts: facts.conjuncts,
        residual_conjuncts: facts.conjuncts.saturating_sub(b.answered()),
        is_facet_fetch: false,
    });
    (c.bitmap <= c.scan).then(|| (b.scan.clone(), c.bitmap))
}

/// The entries a read that runs the filter is taken to walk before `n` rows pass it, with
/// `residual` conjuncts left to the filter, `eqs` of them equalities or `IN` sets, and
/// `entries` in its range: an equality is taken to keep a tenth of the rows, another conjunct
/// half.
pub(super) fn stop_entries(n: usize, residual: usize, eqs: usize, entries: u64) -> u64 {
    let eqs = eqs.min(residual);
    let pass = 10u64
        .pow(u32::try_from(eqs.min(4)).unwrap_or(4))
        .saturating_mul(1u64 << (residual - eqs).min(4));
    (n as u64).saturating_mul(pass).min(entries)
}

/// The rows the JSON-path bitmap indexes keep, the indexes, how many conjuncts they answer,
/// whether that is all of them, and the cost of reading the rows by id.
pub(super) struct JsonRows {
    pub(super) set: Candidates,
    pub(super) used: Vec<IndexId>,
    pub(super) slots: Vec<usize>,
    pub(super) answered: usize,
    pub(super) exact: bool,
    pub(super) cost: f64,
}

/// The rows the JSON-path bitmap indexes give for the JSON-path tests (the intersection over
/// the indexes) and their cost on the full scan's scale; `Err(Nothing)` when a test matches
/// nothing, `None` when no index answers a test or the scan is cheaper. A test whose value is
/// of another type than the path's is left to the filter.
pub(super) fn json_read(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    rows: u64,
    scalar: Option<&BitmapConds>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<JsonRows, Read>>> {
    if facts.json.is_empty() {
        return Ok(None);
    }
    let mut set: Option<Candidates> = None;
    // The tests an index answered (two indexes may answer the same one).
    let mut answered = vec![false; facts.json.len()];
    let mut used = Vec::new();
    for idx in indexes {
        let Some(col) = idx.json_bitmap_column() else {
            continue;
        };
        // The index strips one `$.` root itself, so the normalized path is handed back rooted:
        // a path whose first key is `$` keeps it.
        let mut ranges: Vec<(String, DataType, ValueRange)> = Vec::new();
        let mut sets: Vec<(String, Vec<Value>)> = Vec::new();
        let mut asked = Vec::new();
        for (k, f) in facts.json.iter().enumerate() {
            if t.slots.get(f.slot) != Some(&col) {
                continue;
            }
            match &f.test {
                JsonTest::Cmp(op, e) => {
                    use rizzdb_core::TargetCmp;
                    let v = eval_row(e, &[], &[], env)?;
                    if v == Value::Null {
                        return Ok(Some(Err(Read::Nothing)));
                    }
                    let range_bounds = match f.target.coerce_cmp_for_target(&v, *op) {
                        TargetCmp::Exact(ev) => bounds(*op, ev),
                        TargetCmp::Bound { op: bop, value } => bounds(bop, value),
                        TargetCmp::AlwaysFalse => return Ok(Some(Err(Read::Nothing))),
                        TargetCmp::AlwaysTrue | TargetCmp::Unusable => None,
                    };
                    if let Some((lower, upper)) = range_bounds {
                        let range = ValueRange {
                            column: col,
                            lower,
                            upper,
                        };
                        ranges.push((format!("$.{}", f.path), f.target, range));
                        asked.push(k);
                    }
                }
                JsonTest::In(m) => match member_values(m, f.target, env)? {
                    Some(v) if v.is_empty() => return Ok(Some(Err(Read::Nothing))),
                    Some(v) => {
                        sets.push((format!("$.{}", f.path), v));
                        asked.push(k);
                    }
                    None => {}
                },
            }
        }
        let preds: Vec<JsonBitmapPred<'_>> = ranges
            .iter()
            .map(|(path, target_type, range)| JsonBitmapPred::Range {
                path,
                target_type: *target_type,
                range,
            })
            .chain(
                sets.iter()
                    .map(|(path, values)| JsonBitmapPred::Values { path, values }),
            )
            .collect();
        if preds.is_empty() {
            continue;
        }
        // An index that does not answer (not covering the snapshot) leaves the tests to
        // another path.
        if let Ok(s) = storage.json_bitmap(idx.id, &preds) {
            used.push(idx.id);
            for k in &asked {
                answered[*k] = true;
            }
            set = Some(match set {
                Some(prev) => prev.and(&s),
                None => s,
            });
        }
    }
    let mut answered = answered.iter().filter(|a| **a).count();
    let Some(mut set) = set else {
        return Ok(None);
    };
    // The rows the bitmap indexes of the other equalities keep narrow the set: those
    // indexes hold exactly the rows that pass their tests.
    let mut slots = Vec::new();
    if !set.is_empty()
        && let Some(b) = scalar
        && let Some(rows) = storage.bitmap_rows(&b.scan)?
    {
        set = set.and(&rows);
        answered += b.answered();
        slots.extend_from_slice(&b.slots);
        for c in &b.scan.conds {
            if !used.contains(&c.index) {
                used.push(c.index);
            }
        }
    }
    if set.is_empty() {
        return Ok(Some(Err(Read::Nothing)));
    }
    let c = estimate_bitmap_vs_scan(BitmapCostInput {
        storage: t.def.storage,
        rows,
        candidates: set.len(),
        scan_cols: t.read_cols,
        fetch_cols: t.fetch_cols,
        filter_conjuncts: facts.conjuncts,
        residual_conjuncts: facts.conjuncts.saturating_sub(answered),
        is_facet_fetch: false,
    });
    // Dearer than the scan: the rows are only a read in order's to take.
    let cost = if c.bitmap > c.scan {
        f64::INFINITY
    } else {
        c.bitmap
    };
    // An index that answers a test holds exactly the rows that pass it.
    let exact = answered == facts.conjuncts;
    Ok(Some(Ok(JsonRows {
        set,
        used,
        slots,
        answered,
        exact,
        cost,
    })))
}

/// The values of one bitmap condition, before they are resolved.
pub(super) enum Members<'f> {
    One(&'f TypedExpr),
    Set(&'f [Member]),
}

/// The `(n, reverse, tie columns)` of an ordered read that keeps `n` rows: its order is the
/// sort's and a limit is known (conjuncts it does not answer are left to the filter).
pub(super) fn stop_of(
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
) -> Option<(usize, bool, Range<usize>)> {
    let (reverse, k) = u.order?;
    let n = keep?;
    (facts.limited && k > 0).then(|| (n, reverse, u.fixed()..u.fixed() + k))
}

/// [`stop_of`] of an index read, with whether conjuncts (or inexact `AlwaysTrue` bounds that still
/// must reject `NULL`s) are left to the filter.
pub(super) fn index_stop(
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
    bounds_exact: bool,
) -> Option<(usize, bool, Range<usize>, bool)> {
    stop_of(u, facts, keep)
        .map(|(n, r, tie)| (n, r, tie, u.answered < facts.conjuncts || !bounds_exact))
}

pub(super) type IndexRead = (
    Option<Vec<KeyRange>>,
    Option<(usize, bool, Range<usize>, bool)>,
    bool,
);

/// The ranges of ordered index `idx` for `u` (`Some((None, _, _))`: nothing matches), its keep
/// rule, and whether all range bounds are exact; `None` when the index is not usable.
pub(super) fn index_ranges(
    icols: &[IndexColumn],
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
    env: &Env<'_>,
    allow_full_partial: bool,
) -> Result<Option<IndexRead>> {
    let dts: Vec<DataType> = icols.iter().map(|c| c.data_type).collect();
    let m = u.eq.len();
    let eq = match key_values(&u.eq, dts.iter().copied(), env)? {
        Ok(v) => v,
        Err(Some(_)) => return Ok(Some((None, None, true))),
        Err(None) => return Ok(None),
    };
    if let Some(members) = u.lead_in {
        let Some(values) = member_values(members, dts[m], env)? else {
            return Ok(None);
        };
        if values.is_empty() {
            return Ok(Some((None, None, true)));
        }
        let tail = match key_values(&u.tail, dts[m + 1..].iter().copied(), env)? {
            Ok(v) => v,
            Err(Some(_)) => return Ok(Some((None, None, true))),
            Err(None) => return Ok(None),
        };
        // Bounds on the column after the set's and its equalities', and a cut of each range.
        let mut bounds_exact = true;
        let (lower, upper) = match dts.get(m + 1 + tail.len()) {
            Some(dt) => {
                let (lower, lt_true) = match bound_value(u.lower, true, *dt, env)? {
                    Ok(b) => b,
                    Err(Some(_)) => return Ok(Some((None, None, true))),
                    Err(None) => return Ok(None),
                };
                let (upper, ut_true) = match bound_value(u.upper, false, *dt, env)? {
                    Ok(b) => b,
                    Err(Some(_)) => return Ok(Some((None, None, true))),
                    Err(None) => return Ok(None),
                };
                if lt_true || ut_true {
                    bounds_exact = false;
                }
                (lower, upper)
            }
            None => (None, None),
        };
        let mut ranges = Vec::with_capacity(values.len());
        for v in values {
            let mut p = eq.clone();
            p.push(v);
            p.extend(tail.iter().cloned());
            let range = if lower.is_some() || upper.is_some() {
                KeyRange::index(
                    icols,
                    &p,
                    bound_of(lower.as_ref()),
                    bound_of(upper.as_ref()),
                )?
            } else {
                KeyRange::index_prefix(icols, &p)?
            };
            if !range.is_empty() {
                ranges.push(range);
            }
        }
        if ranges.is_empty() {
            return Ok(Some((None, None, true)));
        }
        return Ok(Some((
            Some(ranges),
            index_stop(u, facts, keep, bounds_exact),
            bounds_exact,
        )));
    }
    let has_stop = stop_of(u, facts, keep).is_some();
    let bounded = m < dts.len() && (u.lower.is_some() || u.upper.is_some());
    if m == 0 && !bounded && u.keyset.is_none() && !has_stop && !allow_full_partial {
        return Ok(None);
    }
    let mut bounds_exact = true;
    let range = if let Some(k) = &u.keyset {
        let Some(tail) = keyset_values(&k.values, dts[m..].iter().copied(), env)? else {
            return Ok(None);
        };
        KeyRange::index_tuple(icols, &eq, &tail, k.above, k.inclusive)?
    } else if bounded {
        let (lower, lt_true) = match bound_value(u.lower, true, dts[m], env)? {
            Ok(b) => b,
            Err(Some(_)) => return Ok(Some((None, None, true))),
            Err(None) => return Ok(None),
        };
        let (upper, ut_true) = match bound_value(u.upper, false, dts[m], env)? {
            Ok(b) => b,
            Err(Some(_)) => return Ok(Some((None, None, true))),
            Err(None) => return Ok(None),
        };
        if lt_true || ut_true {
            bounds_exact = false;
        }
        if m == 0 && lower.is_none() && upper.is_none() && !has_stop && !allow_full_partial {
            return Ok(None);
        }
        KeyRange::index(
            icols,
            &eq,
            bound_of(lower.as_ref()),
            bound_of(upper.as_ref()),
        )?
    } else {
        KeyRange::index_prefix(icols, &eq)?
    };
    if range.is_empty() {
        return Ok(Some((None, None, true)));
    }
    let keep_rule = index_stop(u, facts, keep, bounds_exact);
    Ok(Some((Some(vec![range]), keep_rule, bounds_exact)))
}

/// Optional bitmap prefilter for an [`Extreme`] read when the filter is answered by bitmap /
/// JSON-path bitmap indexes rather than the ordered index's own prefix.
#[derive(Clone, Debug)]
pub(super) struct ExtremePrefilter {
    pub(super) table: TableId,
    pub(super) col: ColumnId,
    pub(super) max: bool,
    pub(super) rows: Arc<Candidates>,
}

/// Where `MIN` or `MAX` of a column is read: the first or last visible tuple of an ordered
/// index (including a table's primary-key ordered unique index) in a range, at `slot` of the
/// tuple, optionally prefiltered by an exact bitmap candidate set.
#[derive(Clone, Debug)]
pub(crate) struct Extreme {
    pub(super) id: IndexId,
    pub(super) range: KeyRange,
    pub(super) reverse: bool,
    pub(super) slot: usize,
    pub(super) prefilter: Option<ExtremePrefilter>,
}

impl Extreme {
    /// What `EXPLAIN` names its source: `pk` for the table's primary-key index, else the
    /// index's name.
    pub(crate) fn source(&self, def: &TableDef, indexes: &[rizzdb_core::IndexDef]) -> String {
        if def.primary_key_index == Some(self.id) {
            return "pk".to_owned();
        }
        indexes
            .iter()
            .find(|i| i.id == self.id)
            .map_or_else(|| format!("#{:?}", self.id), |i| i.name.clone())
    }

    /// The value: the tuple's at `slot`, `NULL` when the range holds none.
    pub(crate) fn read(&self, storage: &dyn Storage) -> Result<Value> {
        if let Some(pf) = &self.prefilter {
            if pf.rows.is_empty() {
                return Ok(Value::Null);
            }
            // Very sparse candidate sets are cheaper to fetch directly than walking the ordered
            // index; dense sets find the extreme in a few index entries with zero row reads.
            if pf.rows.len() > 256 {
                let max_walk = usize::try_from(pf.rows.len())
                    .unwrap_or(65_536)
                    .clamp(4096, 65_536);
                if let Some(found) = storage.index_extreme_within(
                    self.id,
                    &self.range,
                    self.reverse,
                    &pf.rows,
                    max_walk,
                )? {
                    return Ok(found.map_or(Value::Null, |mut v| v.swap_remove(self.slot)));
                }
            }
            return read_extreme_from_rows(storage, pf.table, pf.col, pf.max, &pf.rows);
        }
        let tuple = storage.index_extreme(self.id, &self.range, self.reverse)?;
        Ok(tuple.map_or(Value::Null, |mut v| v.swap_remove(self.slot)))
    }
}

/// Computes `MIN` (`!max`) or `MAX` (`max`) of `col` over the exact visible rows `rows`, skipping
/// `Value::Null`.
pub(super) fn read_extreme_from_rows(
    storage: &dyn Storage,
    table: TableId,
    col: ColumnId,
    max: bool,
    rows: &Candidates,
) -> Result<Value> {
    const CHUNK: usize = 4096;
    let mut best: Option<Value> = None;
    let mut ids: Vec<RowId> = Vec::with_capacity(CHUNK);
    let flush = |ids: &mut Vec<RowId>, best: &mut Option<Value>| -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let batch = storage.rows_by_id(table, ids, &[col])?;
        ids.clear();
        if let Some(c) = batch.columns.first() {
            for i in 0..batch.row_ids.len() {
                let v = c.get(i);
                if v == Value::Null {
                    continue;
                }
                let replace = match best {
                    None => true,
                    Some(cur) if max => v > *cur,
                    Some(cur) => v < *cur,
                };
                if replace {
                    *best = Some(v);
                }
            }
        }
        Ok(())
    };
    for seq in rows.iter() {
        ids.push(RowId::new(seq));
        if ids.len() >= CHUNK {
            flush(&mut ids, &mut best)?;
        }
    }
    flush(&mut ids, &mut best)?;
    Ok(best.unwrap_or(Value::Null))
}

/// A conjunct the ends answer: a key column compared with a value.
pub(super) type KeyCmp = (ColumnId, CmpOp, Value);

/// The ends that answer `MIN` (`false`) or `MAX` (`true`) of each column of `wanted`, when either:
/// 1. Every conjunct compares a key column with a value and a readable ordered index orders each
///    target column after an equality prefix answering all conjuncts; or
/// 2. Every conjunct is answered exactly by bitmap / JSON-path bitmap indexes and a readable
///    ordered index has each target column in slot `0`.
///
/// `None` otherwise.
pub(crate) fn extremes(
    facts: &Facts,
    t: &Target<'_>,
    wanted: &[(ColumnId, bool)],
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Vec<Extreme>>> {
    use rizzdb_core::TargetCmp;
    let def = t.def;
    let key_type = |c: ColumnId| {
        let dt = def.columns[c.index()].data_type;
        dt.is_key_type() && !matches!(dt, DataType::Float32 | DataType::Float64)
    };
    if !storage.reads_extremes(def.id) || !wanted.iter().all(|(c, _)| key_type(*c)) {
        return Ok(None);
    }
    let indexes = storage.indexes_of(def.id);
    if facts.ins.is_empty() && facts.json.is_empty() && facts.cmps.len() == facts.conjuncts {
        let mut cmps: Option<Vec<KeyCmp>> = Some(Vec::with_capacity(facts.cmps.len()));
        for (slot, op, e) in &facts.cmps {
            let Some(&col) = t.slots.get(*slot) else {
                cmps = None;
                break;
            };
            if *op == CmpOp::Ne || !key_type(col) {
                cmps = None;
                break;
            }
            let dt = def.columns[col.index()].data_type;
            let v = eval_row(e, &[], &[], env)?;
            if v == Value::Null {
                cmps = None;
                break;
            }
            match dt.coerce_cmp_for_target(&v, *op) {
                TargetCmp::Exact(ev) => cmps.as_mut().expect("some").push((col, *op, ev)),
                TargetCmp::Bound { value, op: bop } => {
                    cmps.as_mut().expect("some").push((col, bop, value));
                }
                TargetCmp::AlwaysFalse | TargetCmp::AlwaysTrue | TargetCmp::Unusable => {
                    cmps = None;
                    break;
                }
            }
        }
        if let Some(cmps) = cmps {
            let mut out = Vec::with_capacity(wanted.len());
            let mut ok = true;
            for &(col, max) in wanted {
                let Some(e) = index_extreme(def, &indexes, storage, col, max, &cmps)? else {
                    ok = false;
                    break;
                };
                out.push(e);
            }
            if ok {
                return Ok(Some(out));
            }
        }
    }
    // Filtered ordered-index extremes: when all WHERE conjuncts are answered exactly by bitmap /
    // JSON-path bitmap indexes, walk each target column's leading ordered index filtered by the
    // exact candidate set (NULLs on slot 0 are excluded by `KeyRange::index`).
    if facts.conjuncts > 0
        && let Some(filtered) = exact_bitmap_filter_rows(facts, t, &indexes, env, storage)?
    {
        let rows = match filtered {
            Ok(c) => Arc::new(c),
            Err(()) => Arc::new(Candidates::new()),
        };
        let mut out = Vec::with_capacity(wanted.len());
        for &(col, max) in wanted {
            let Some(mut e) = index_extreme(def, &indexes, storage, col, max, &[])? else {
                return Ok(None);
            };
            e.prefilter = Some(ExtremePrefilter {
                table: def.id,
                col,
                max,
                rows: Arc::clone(&rows),
            });
            out.push(e);
        }
        return Ok(Some(out));
    }
    Ok(None)
}
