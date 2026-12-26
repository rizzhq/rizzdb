//! Exact bitmap filter, group-count, conditional-aggregate, and banded-bitmap pushdowns.

use super::*;

/// Resolves all filter conjuncts of `facts` (intersected with optional `extra_base`) to an exact
/// bitmap/JSON-path/banded-bitmap candidate set. Returns `Ok(None)` when at least one conjunct is
/// not answered by a covering bitmap index, `Ok(Some(Err(())))` when provably empty, or
/// `Ok(Some(Ok(set)))`.
pub(crate) fn exact_bitmap_filter_rows_with_base(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    extra_base: Option<&Candidates>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<Candidates, ()>>> {
    if facts.conjuncts == 0 {
        return Ok(None);
    }
    if let Some(eb) = extra_base
        && eb.is_empty()
    {
        return Ok(Some(Err(())));
    }
    let scalar = match bitmap_conds(facts, t, indexes, env, storage)? {
        Some(Err(_)) => return Ok(Some(Err(()))),
        Some(Ok(b)) => Some(b),
        None => None,
    };
    if !facts.json.is_empty() {
        let rows = storage
            .table_rows_estimate(t.def.id)
            .unwrap_or(ASSUMED_ROWS);
        match json_read(facts, t, indexes, rows, scalar.as_ref(), env, storage)? {
            Some(Err(_)) => return Ok(Some(Err(()))),
            Some(Ok(j)) if j.exact => {
                let set = match extra_base {
                    Some(eb) => j.set.and(eb),
                    None => j.set,
                };
                return Ok(Some(if set.is_empty() { Err(()) } else { Ok(set) }));
            }
            _ => {}
        }
    } else if let Some(b) = scalar
        && b.answered() == facts.conjuncts
    {
        if let Some(set) = storage.bitmap_rows(&b.scan)? {
            let set = match extra_base {
                Some(eb) => set.and(eb),
                None => set,
            };
            return Ok(Some(if set.is_empty() { Err(()) } else { Ok(set) }));
        }
        return Ok(None);
    }
    banded_bitmap_rows(facts, t, indexes, extra_base, env, storage)
}

/// Resolves all filter conjuncts of `facts` to an exact bitmap/JSON-path/banded-bitmap candidate
/// set without an external base set.
pub(crate) fn exact_bitmap_filter_rows(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<Candidates, ()>>> {
    exact_bitmap_filter_rows_with_base(facts, t, indexes, None, env, storage)
}

/// Zero-row-fetch check for `EXPLAIN`: whether `facts` is fully answered by unbanded, JSON-path,
/// or (when `allow_banded`) banded bitmap indexes.
pub(crate) fn can_exact_bitmap_filter(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    allow_banded: bool,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<bool> {
    if facts.conjuncts == 0 {
        return Ok(true);
    }
    let scalar = match bitmap_conds(facts, t, indexes, env, storage)? {
        Some(Err(_)) => return Ok(true),
        Some(Ok(b)) => Some(b),
        None => None,
    };
    if !facts.json.is_empty() {
        let rows = storage
            .table_rows_estimate(t.def.id)
            .unwrap_or(ASSUMED_ROWS);
        match json_read(facts, t, indexes, rows, scalar.as_ref(), env, storage)? {
            Some(Err(_)) => return Ok(true),
            Some(Ok(j)) if j.exact => return Ok(true),
            _ => {}
        }
    } else if let Some(b) = scalar
        && b.answered() == facts.conjuncts
    {
        return Ok(true);
    }
    if allow_banded {
        return Ok(plan_banded_bitmap_count(facts, t, indexes, env, storage)?.is_some());
    }
    Ok(false)
}

/// Grouping target for bitmap-backed `GROUP BY ... COUNT(*)`.
#[derive(Clone, Debug)]
pub(crate) enum BitmapGroupTarget {
    Scalar(ColumnId),
    Json {
        column: ColumnId,
        /// Normalized dot-separated JSON path (without leading `"$."`).
        path: String,
        target: DataType,
    },
}

/// Evaluates JSON-path predicates in `facts` targeting `col` into owned `(path, ty, range)` and
/// `(path, values)` vectors for `Storage::json_sql_group_counts`, along with the indices of
/// `facts.json` entries answered. Returns `Ok(Err(()))` when any predicate is unsatisfiable.
#[allow(clippy::type_complexity)]
pub(super) fn json_preds_for_col(
    facts: &Facts,
    t: &Target<'_>,
    col: ColumnId,
    env: &Env<'_>,
) -> Result<
    std::result::Result<
        (
            Vec<(String, DataType, ValueRange)>,
            Vec<(String, Vec<Value>)>,
            Vec<usize>,
        ),
        (),
    >,
> {
    use rizzdb_core::TargetCmp;
    let mut ranges = Vec::new();
    let mut sets = Vec::new();
    let mut asked = Vec::new();
    for (k, f) in facts.json.iter().enumerate() {
        if t.slots.get(f.slot) != Some(&col) {
            continue;
        }
        match &f.test {
            JsonTest::Cmp(op, e) => {
                let v = eval_row(e, &[], &[], env)?;
                if v == Value::Null {
                    return Ok(Err(()));
                }
                let range_bounds = match f.target.coerce_cmp_for_target(&v, *op) {
                    TargetCmp::Exact(ev) => bounds(*op, ev),
                    TargetCmp::Bound { op: bop, value } => bounds(bop, value),
                    TargetCmp::AlwaysFalse => return Ok(Err(())),
                    TargetCmp::AlwaysTrue | TargetCmp::Unusable => None,
                };
                if let Some((lower, upper)) = range_bounds {
                    ranges.push((
                        format!("$.{}", f.path),
                        f.target,
                        ValueRange {
                            column: col,
                            lower,
                            upper,
                        },
                    ));
                    asked.push(k);
                }
            }
            JsonTest::In(m) => match member_values(m, f.target, env)? {
                Some(v) if v.is_empty() => return Ok(Err(())),
                Some(v) => {
                    sets.push((format!("$.{}", f.path), v));
                    asked.push(k);
                }
                None => {}
            },
        }
    }
    Ok(Ok((ranges, sets, asked)))
}

/// Finds the lowest-id unbanded bitmap index covering scalar column `col`, excluding floats.
pub(super) fn scalar_bitmap_pos(
    def: &TableDef,
    indexes: &[rizzdb_core::IndexDef],
    col: ColumnId,
) -> Option<(IndexId, u8, String)> {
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
            Some((i.id, u8::try_from(p).ok()?, i.name.clone()))
        })
        .min_by_key(|(id, pos, _)| (*id, *pos))
}

/// Finds the lowest-id JSON-path bitmap index covering JSON column `col`.
pub(super) fn json_bitmap_idx(
    indexes: &[rizzdb_core::IndexDef],
    col: ColumnId,
) -> Option<(IndexId, String)> {
    indexes
        .iter()
        .filter(|i| i.json_bitmap_column() == Some(col))
        .min_by_key(|i| i.id)
        .map(|i| (i.id, i.name.clone()))
}

/// Returns the `EXPLAIN` operator name when `bitmap_group_counts` can answer `GROUP BY target`
/// using bitmap / JSON-path bitmap indexes; `None` otherwise.
pub(crate) fn bitmap_group_explain(
    facts: &Facts,
    t: &Target<'_>,
    group: &BitmapGroupTarget,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<String>> {
    let indexes = storage.indexes_of(t.def.id);
    match group {
        BitmapGroupTarget::Scalar(col) => {
            let Some((_, _, idx_name)) = scalar_bitmap_pos(t.def, &indexes, *col) else {
                return Ok(None);
            };
            if can_exact_bitmap_filter(facts, t, &indexes, true, env, storage)? {
                return Ok(Some(format!(
                    "BitmapFacetAggregate {} via {idx_name}",
                    t.def.name
                )));
            }
            Ok(None)
        }
        BitmapGroupTarget::Json {
            column,
            path,
            target,
        } => {
            if !matches!(target, DataType::Text | DataType::Int64 | DataType::Bool) {
                return Ok(None);
            }
            let Some((_, idx_name)) = json_bitmap_idx(&indexes, *column) else {
                return Ok(None);
            };
            if can_exact_bitmap_filter(facts, t, &indexes, true, env, storage)? {
                return Ok(Some(format!(
                    "JsonBitmapFacetAggregate {} via {idx_name} path=$.{path}",
                    t.def.name
                )));
            }
            Ok(None)
        }
    }
}

/// Computes exact `(group_value, count)` pairs for `GROUP BY group` using bitmap / JSON-path
/// bitmap indexes when every filter conjunct in `facts` is answered by covering bitmap indexes,
/// intersected with optional `extra_base` (e.g. full-text candidates).
///
/// Returns `Ok(None)` when the bitmap path cannot guarantee exact SQL semantics or does not cover
/// the snapshot, so the caller falls back to standard hash aggregation.
pub(crate) fn bitmap_group_counts(
    facts: &Facts,
    t: &Target<'_>,
    group: &BitmapGroupTarget,
    extra_base: Option<&Candidates>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Vec<(Value, usize)>>> {
    let indexes = storage.indexes_of(t.def.id);
    if let Some(eb) = extra_base
        && eb.is_empty()
    {
        return Ok(Some(Vec::new()));
    }
    match group {
        BitmapGroupTarget::Scalar(col) => {
            let Some((idx_id, pos, _)) = scalar_bitmap_pos(t.def, &indexes, *col) else {
                return Ok(None);
            };
            let (rows_base, filters) = if facts.conjuncts == 0 {
                (extra_base.cloned(), Vec::new())
            } else {
                let scalar = if facts.json.is_empty() {
                    match bitmap_conds(facts, t, &indexes, env, storage)? {
                        Some(Err(_)) => return Ok(Some(Vec::new())),
                        Some(Ok(b)) if b.answered() == facts.conjuncts => Some(b),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(b) = scalar {
                    (extra_base.cloned(), b.scan.conds)
                } else {
                    match exact_bitmap_filter_rows_with_base(
                        facts, t, &indexes, extra_base, env, storage,
                    )? {
                        Some(Err(())) => return Ok(Some(Vec::new())),
                        Some(Ok(base)) => (Some(base), Vec::new()),
                        None => return Ok(None),
                    }
                }
            };
            let req = FacetRequest {
                table: t.def.id,
                rows: rows_base,
                rows_not: None,
                filters,
                selections: Vec::new(),
                counts: vec![FacetIndexColumn {
                    index: idx_id,
                    position: pos,
                }],
            };
            let Some(fc) = storage.facet_counts(&req)? else {
                return Ok(None);
            };
            let counts = fc
                .columns
                .into_iter()
                .next()
                .map(|v| v.into_iter().filter(|(_, n)| *n > 0).collect())
                .unwrap_or_default();
            Ok(Some(counts))
        }
        BitmapGroupTarget::Json {
            column,
            path,
            target,
        } => {
            if !matches!(target, DataType::Text | DataType::Int64 | DataType::Bool) {
                return Ok(None);
            }
            let Some((idx_id, _)) = json_bitmap_idx(&indexes, *column) else {
                return Ok(None);
            };
            let scalar = match bitmap_conds(facts, t, &indexes, env, storage)? {
                Some(Err(_)) => return Ok(Some(Vec::new())),
                Some(Ok(b)) => Some(b),
                None => None,
            };
            let (ranges, selections, asked) = match json_preds_for_col(facts, t, *column, env)? {
                Err(()) => return Ok(Some(Vec::new())),
                Ok(v) => v,
            };
            // Check whether every JSON predicate is on `column` (so `json_sql_group_counts` can
            // evaluate them directly), else intersect all predicates via
            // `exact_bitmap_filter_rows_with_base`.
            let all_json_on_col = asked.len() == facts.json.len();
            let scalar_answered = scalar.as_ref().map_or(0, BitmapConds::answered);
            let (base, use_ranges, use_selections) =
                if all_json_on_col && scalar_answered + asked.len() == facts.conjuncts {
                    let scalar_base = match scalar {
                        Some(b) => {
                            let Some(rows) = storage.bitmap_rows(&b.scan)? else {
                                return Ok(None);
                            };
                            if rows.is_empty() {
                                return Ok(Some(Vec::new()));
                            }
                            Some(rows)
                        }
                        None => None,
                    };
                    let combined = match (scalar_base, extra_base) {
                        (Some(a), Some(b)) => {
                            let c = a.and(b);
                            if c.is_empty() {
                                return Ok(Some(Vec::new()));
                            }
                            Some(c)
                        }
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b.clone()),
                        (None, None) => None,
                    };
                    (combined, ranges, selections)
                } else if facts.conjuncts == 0 {
                    (extra_base.cloned(), Vec::new(), Vec::new())
                } else {
                    match exact_bitmap_filter_rows_with_base(
                        facts, t, &indexes, extra_base, env, storage,
                    )? {
                        Some(Err(())) => return Ok(Some(Vec::new())),
                        Some(Ok(combined)) => (Some(combined), Vec::new(), Vec::new()),
                        None => return Ok(None),
                    }
                };
            let rooted = format!("$.{path}");
            storage.json_sql_group_counts(
                idx_id,
                base.as_ref(),
                &use_ranges,
                &use_selections,
                &rooted,
                *target,
            )
        }
    }
}

/// One conditional-count aggregate item evaluated over a bitmap-indexed scalar column histogram.
pub(crate) enum BitmapCondAgg<'a> {
    /// Plain `COUNT(*)`: returns `fc.matched`.
    CountStar,
    /// `COUNT(*) FILTER (WHERE pred)` or `COUNT(CASE WHEN pred THEN <non-null> [ELSE NULL] END)`.
    CountCond {
        col: ColumnId,
        slot: usize,
        pred: &'a TypedExpr,
    },
    /// `SUM(CASE WHEN pred THEN 1 [ELSE 0 | ELSE NULL] END)` returning `Int64` (or `NULL`).
    SumCond {
        col: ColumnId,
        slot: usize,
        pred: &'a TypedExpr,
        else_zero: bool,
    },
}

/// Resolved bitmap histogram positions for a batch of [`BitmapCondAgg`] items.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(super) struct ResolvedCondAggs {
    pub(super) counts: Vec<FacetIndexColumn>,
    pub(super) item_col_idx: Vec<Option<usize>>,
    pub(super) names: Vec<String>,
}

/// Resolves the distinct unbanded bitmap index positions needed by `items`.
pub(super) fn resolve_cond_agg_columns(
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    items: &[BitmapCondAgg<'_>],
) -> Option<ResolvedCondAggs> {
    let mut counts: Vec<FacetIndexColumn> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut item_col_idx: Vec<Option<usize>> = Vec::with_capacity(items.len());
    for item in items {
        let col = match item {
            BitmapCondAgg::CountStar => {
                item_col_idx.push(None);
                continue;
            }
            BitmapCondAgg::CountCond { col, .. } | BitmapCondAgg::SumCond { col, .. } => *col,
        };
        let (idx_id, pos, idx_name) = scalar_bitmap_pos(t.def, indexes, col)?;
        let key = FacetIndexColumn {
            index: idx_id,
            position: pos,
        };
        let k = match counts.iter().position(|c| *c == key) {
            Some(k) => k,
            None => {
                counts.push(key);
                if !names.contains(&idx_name) {
                    names.push(idx_name);
                }
                counts.len() - 1
            }
        };
        item_col_idx.push(Some(k));
    }
    if counts.is_empty() {
        return None;
    }
    Some(ResolvedCondAggs {
        counts,
        item_col_idx,
        names,
    })
}

/// Returns the `EXPLAIN` operator name when `bitmap_conditional_counts` can answer `items`.
pub(crate) fn bitmap_conditional_explain(
    facts: &Facts,
    t: &Target<'_>,
    items: &[BitmapCondAgg<'_>],
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<String>> {
    let indexes = storage.indexes_of(t.def.id);
    let Some(resolved) = resolve_cond_agg_columns(t, &indexes, items) else {
        return Ok(None);
    };
    if !can_exact_bitmap_filter(facts, t, &indexes, true, env, storage)? {
        return Ok(None);
    }
    Ok(Some(format!(
        "BitmapConditionalAggregate {} via {}",
        t.def.name,
        resolved.names.join(", ")
    )))
}

/// Evaluates ungrouped conditional-count aggregates (`SUM(CASE WHEN ...)`, `COUNT(*) FILTER`,
/// `COUNT(*)`) in one `Storage::facet_counts` call over unbanded bitmap columns, preserving exact
/// SQL `NULL` semantics.
pub(crate) fn bitmap_conditional_counts(
    facts: &Facts,
    t: &Target<'_>,
    items: &[BitmapCondAgg<'_>],
    extra_base: Option<&Candidates>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Vec<Value>>> {
    let indexes = storage.indexes_of(t.def.id);
    let Some(ResolvedCondAggs {
        counts,
        item_col_idx,
        ..
    }) = resolve_cond_agg_columns(t, &indexes, items)
    else {
        return Ok(None);
    };
    let empty_row = || -> Vec<Value> {
        items
            .iter()
            .map(|item| match item {
                BitmapCondAgg::CountStar | BitmapCondAgg::CountCond { .. } => Value::Int64(0),
                BitmapCondAgg::SumCond { .. } => Value::Null,
            })
            .collect()
    };
    if let Some(eb) = extra_base
        && eb.is_empty()
    {
        return Ok(Some(empty_row()));
    }
    let (rows_base, filters) = if facts.conjuncts == 0 {
        (extra_base.cloned(), Vec::new())
    } else {
        let scalar = if facts.json.is_empty() {
            match bitmap_conds(facts, t, &indexes, env, storage)? {
                Some(Err(_)) => return Ok(Some(empty_row())),
                Some(Ok(b)) if b.answered() == facts.conjuncts => Some(b),
                _ => None,
            }
        } else {
            None
        };
        if let Some(b) = scalar {
            (extra_base.cloned(), b.scan.conds)
        } else {
            match exact_bitmap_filter_rows_with_base(facts, t, &indexes, extra_base, env, storage)?
            {
                Some(Err(())) => return Ok(Some(empty_row())),
                Some(Ok(base)) => (Some(base), Vec::new()),
                None => return Ok(None),
            }
        }
    };
    let req = FacetRequest {
        table: t.def.id,
        rows: rows_base,
        rows_not: None,
        filters,
        selections: Vec::new(),
        counts,
    };
    let Some(fc) = storage.facet_counts(&req)? else {
        return Ok(None);
    };
    let total_rows = fc.matched as u64;
    if total_rows == 0 {
        return Ok(Some(empty_row()));
    }
    let max_slot = items
        .iter()
        .filter_map(|it| match it {
            BitmapCondAgg::CountStar => None,
            BitmapCondAgg::CountCond { slot, .. } | BitmapCondAgg::SumCond { slot, .. } => {
                Some(*slot)
            }
        })
        .max()
        .unwrap_or(0);
    let mut row_buf = vec![Value::Null; max_slot + 1];
    let mut out = Vec::with_capacity(items.len());
    for (item, col_idx) in items.iter().zip(&item_col_idx) {
        match item {
            BitmapCondAgg::CountStar => {
                out.push(Value::Int64(i64::try_from(total_rows).unwrap_or(i64::MAX)));
            }
            BitmapCondAgg::CountCond { slot, pred, .. } => {
                let hist = &fc.columns[col_idx.expect("resolved bitmap column")];
                let mut matched = 0u64;
                for (val, cnt) in hist {
                    if *cnt == 0 {
                        continue;
                    }
                    row_buf[*slot] = val.clone();
                    if eval_row(pred, &row_buf, &[], env)? == Value::Bool(true) {
                        matched = matched.saturating_add(*cnt as u64);
                    }
                }
                row_buf[*slot] = Value::Null;
                out.push(Value::Int64(i64::try_from(matched).unwrap_or(i64::MAX)));
            }
            BitmapCondAgg::SumCond {
                slot,
                pred,
                else_zero,
                ..
            } => {
                let hist = &fc.columns[col_idx.expect("resolved bitmap column")];
                let mut matched = 0u64;
                for (val, cnt) in hist {
                    if *cnt == 0 {
                        continue;
                    }
                    row_buf[*slot] = val.clone();
                    if eval_row(pred, &row_buf, &[], env)? == Value::Bool(true) {
                        matched = matched.saturating_add(*cnt as u64);
                    }
                }
                row_buf[*slot] = Value::Null;
                if matched == 0 && !*else_zero {
                    out.push(Value::Null);
                } else {
                    out.push(Value::Int64(i64::try_from(matched).unwrap_or(i64::MAX)));
                }
            }
        }
    }
    Ok(Some(out))
}

/// Resolved banded-bitmap range plan for `COUNT(*)`.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(super) struct BandedCountPlan {
    pub(super) index_id: IndexId,
    pub(super) index_name: String,
    pub(super) pos: u8,
    pub(super) col: ColumnId,
    pub(super) lower: Bound<Value>,
    pub(super) upper: Bound<Value>,
    pub(super) interior_bands: Vec<Value>,
    pub(super) edge_bands: Vec<Value>,
    /// Remaining conjuncts (non-banded scalar bitmap conditions) to intersect with.
    pub(super) other_conds: Vec<FacetSelect>,
    /// Whether `facts` also has JSON predicates to intersect via `json_read`.
    pub(super) has_json: bool,
}

/// Plans a `BANDS(...)` bitmap count when `facts` has range/equality predicates on one banded
/// bitmap column and every other conjunct is answered by scalar/JSON bitmap indexes.
pub(super) fn plan_banded_bitmap_count(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<BandedCountPlan, u64>>> {
    use rizzdb_core::TargetCmp;
    if facts.conjuncts == 0 || facts.cmps.is_empty() {
        return Ok(None);
    }
    // Find a banded bitmap column referenced by at least one comparison in `facts.cmps`.
    let mut candidate: Option<(usize, ColumnId, IndexId, u8, String, &rizzdb_core::Bands)> = None;
    for &(slot, op, _) in &facts.cmps {
        if op == CmpOp::Ne {
            continue;
        }
        let Some(&col) = t.slots.get(slot) else {
            continue;
        };
        if let Some((idx, pos, bands)) = indexes.iter().find_map(|i| {
            let p = i
                .bitmap_positions()
                .iter()
                .position(|b| b.column == col && b.bands.is_some())?;
            let bands = i.bitmap_positions()[p].bands.as_ref()?;
            Some((i, u8::try_from(p).ok()?, bands))
        }) {
            candidate = Some((slot, col, idx.id, pos, idx.name.clone(), bands));
            break;
        }
    }
    let Some((band_slot, col, index_id, pos, index_name, bands)) = candidate else {
        return Ok(None);
    };
    let col_def = &t.def.columns[col.index()];
    let dt = col_def.data_type;

    // Collect all comparisons on `band_slot`.
    let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
    let mut band_conjuncts = 0usize;
    for (slot, op, e) in &facts.cmps {
        if *slot != band_slot {
            continue;
        }
        if *op == CmpOp::Ne {
            return Ok(None);
        }
        let v = eval_row(e, &[], &[], env)?;
        if v == Value::Null {
            return Ok(Some(Err(0)));
        }
        match dt.coerce_cmp_for_target(&v, *op) {
            TargetCmp::Exact(ev) => match op {
                CmpOp::Eq => {
                    lower = tighter(lower, Bound::Included(ev.clone()), true);
                    upper = tighter(upper, Bound::Included(ev), false);
                }
                CmpOp::Gt => lower = tighter(lower, Bound::Excluded(ev), true),
                CmpOp::Ge => lower = tighter(lower, Bound::Included(ev), true),
                CmpOp::Lt => upper = tighter(upper, Bound::Excluded(ev), false),
                CmpOp::Le => upper = tighter(upper, Bound::Included(ev), false),
                CmpOp::Ne => return Ok(None),
            },
            TargetCmp::Bound { value, op: bop } => match bop {
                CmpOp::Gt => lower = tighter(lower, Bound::Excluded(value), true),
                CmpOp::Ge => lower = tighter(lower, Bound::Included(value), true),
                CmpOp::Lt => upper = tighter(upper, Bound::Excluded(value), false),
                CmpOp::Le => upper = tighter(upper, Bound::Included(value), false),
                _ => return Ok(None),
            },
            TargetCmp::AlwaysFalse => return Ok(Some(Err(0))),
            TargetCmp::AlwaysTrue | TargetCmp::Unusable => return Ok(None),
        }
        band_conjuncts += 1;
    }
    if band_conjuncts == 0 {
        return Ok(None);
    }

    // Verify all remaining conjuncts are covered by unbanded scalar/JSON bitmaps.
    let scalar = match bitmap_conds(facts, t, indexes, env, storage)? {
        Some(Err(_)) => return Ok(Some(Err(0))),
        Some(Ok(b)) => Some(b),
        None => None,
    };
    let mut other_conds = Vec::new();
    let mut other_answered = 0usize;
    if let Some(b) = scalar {
        for ((slot, cond), ans) in b.slots.into_iter().zip(b.scan.conds).zip(b.cond_answered) {
            if slot != band_slot {
                other_conds.push(cond);
                other_answered += ans;
            }
        }
    }
    let has_json = !facts.json.is_empty();
    let total_answered =
        band_conjuncts + other_answered + if has_json { facts.json.len() } else { 0 };
    if total_answered != facts.conjuncts {
        return Ok(None);
    }

    // Partition bands `0..=k` into disjoint, exact interior, and edge bands.
    let bounds = bands.bounds();
    let k = bounds.len();
    let mut interior_bands = Vec::new();
    let mut edge_bands = Vec::new();
    for j in 0..=k {
        let below_lower = j < k
            && match &lower {
                Bound::Included(lo) | Bound::Excluded(lo) => &bounds[j] <= lo,
                Bound::Unbounded => false,
            };
        if below_lower {
            continue;
        }
        let above_upper = j > 0
            && match &upper {
                Bound::Included(hi) => &bounds[j - 1] > hi,
                Bound::Excluded(hi) => &bounds[j - 1] >= hi,
                Bound::Unbounded => false,
            };
        if above_upper {
            continue;
        }
        let lower_ok = if j == 0 {
            !col_def.nullable && matches!(lower, Bound::Unbounded)
        } else {
            match &lower {
                Bound::Unbounded => true,
                Bound::Included(lo) => &bounds[j - 1] >= lo,
                Bound::Excluded(lo) => &bounds[j - 1] > lo,
            }
        };
        let upper_ok = if j == k {
            matches!(upper, Bound::Unbounded)
        } else {
            match &upper {
                Bound::Unbounded => true,
                Bound::Included(hi) | Bound::Excluded(hi) => &bounds[j] <= hi,
            }
        };
        let code = Value::Int64(i64::try_from(j).unwrap_or(i64::MAX));
        if lower_ok && upper_ok {
            interior_bands.push(code);
        } else {
            edge_bands.push(code);
        }
    }
    if interior_bands.is_empty() && edge_bands.is_empty() {
        return Ok(Some(Err(0)));
    }
    Ok(Some(Ok(BandedCountPlan {
        index_id,
        index_name,
        pos,
        col,
        lower,
        upper,
        interior_bands,
        edge_bands,
        other_conds,
        has_json,
    })))
}

/// Returns the `EXPLAIN` line for a banded bitmap `COUNT(*)` plan, if applicable.
pub(crate) fn banded_bitmap_explain(
    facts: &Facts,
    t: &Target<'_>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<String>> {
    let indexes = storage.indexes_of(t.def.id);
    match plan_banded_bitmap_count(facts, t, &indexes, env, storage)? {
        None => Ok(None),
        Some(Err(0)) => Ok(Some("Empty".to_owned())),
        Some(Err(_)) => Ok(None),
        Some(Ok(plan)) => Ok(Some(format!(
            "BandedBitmapCount {} via {} (interior={}, edge={})",
            t.def.name,
            plan.index_name,
            plan.interior_bands.len(),
            plan.edge_bands.len()
        ))),
    }
}

/// Resolves exact matching `Candidates` over a `BANDS(...)` bitmap index: interior bands are
/// unioned from bitmaps with zero row fetches, and at most 2 edge bands are fetched and filtered
/// on the single banded column (with a vectorized `Int64` fast path).
pub(crate) fn banded_bitmap_rows(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    extra_base: Option<&Candidates>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<Candidates, ()>>> {
    let plan = match plan_banded_bitmap_count(facts, t, indexes, env, storage)? {
        None => return Ok(None),
        Some(Err(0)) => return Ok(Some(Err(()))),
        Some(Err(_)) => return Ok(None),
        Some(Ok(p)) => p,
    };
    let mut base: Option<Candidates> = extra_base.cloned();
    if plan.has_json {
        let rows = storage
            .table_rows_estimate(t.def.id)
            .unwrap_or(ASSUMED_ROWS);
        match json_read(facts, t, indexes, rows, None, env, storage)? {
            Some(Err(_)) => return Ok(Some(Err(()))),
            Some(Ok(j)) if j.answered == facts.json.len() => {
                base = Some(match base {
                    Some(prev) => prev.and(&j.set),
                    None => j.set,
                });
            }
            _ => return Ok(None),
        }
    }
    if !plan.other_conds.is_empty() {
        let scan = BitmapScan {
            table: t.def.id,
            conds: plan.other_conds,
        };
        let Some(rows) = storage.bitmap_rows(&scan)? else {
            return Ok(None);
        };
        base = Some(match base {
            Some(prev) => prev.and(&rows),
            None => rows,
        });
    }
    if let Some(ref b) = base
        && b.is_empty()
    {
        return Ok(Some(Err(())));
    }

    let mut out: Option<Candidates> = None;
    if !plan.interior_bands.is_empty() {
        let cond = if plan.interior_bands.len() >= 2 {
            let first = plan.interior_bands.first().expect("non-empty").clone();
            let last = plan.interior_bands.last().expect("non-empty").clone();
            FacetSelect::range(
                plan.index_id,
                plan.pos,
                Bound::Included(first),
                Bound::Included(last),
            )
        } else {
            FacetSelect::new(plan.index_id, plan.pos, plan.interior_bands)
        };
        let scan = BitmapScan {
            table: t.def.id,
            conds: vec![cond],
        };
        let Some(mut rows) = storage.bitmap_rows(&scan)? else {
            return Ok(None);
        };
        if let Some(ref b) = base {
            rows = rows.and(b);
        }
        if !rows.is_empty() {
            out = Some(rows);
        }
    }

    if !plan.edge_bands.is_empty() {
        let scan = BitmapScan {
            table: t.def.id,
            conds: vec![FacetSelect::new(plan.index_id, plan.pos, plan.edge_bands)],
        };
        let Some(mut edge_rows) = storage.bitmap_rows(&scan)? else {
            return Ok(None);
        };
        if let Some(ref b) = base {
            edge_rows = edge_rows.and(b);
        }
        let est_rows = storage
            .table_rows_estimate(t.def.id)
            .unwrap_or(ASSUMED_ROWS);
        if est_rows > 4096 && edge_rows.len().saturating_mul(2) > est_rows {
            return Ok(None);
        }
        const CHUNK: usize = 4096;
        let mut ids = Vec::with_capacity(CHUNK);
        let i64_bounds: Option<Option<(i64, i64)>> = {
            let lo = match &plan.lower {
                Bound::Unbounded => Some(Some(i64::MIN)),
                Bound::Included(Value::Int64(x)) => Some(Some(*x)),
                Bound::Excluded(Value::Int64(x)) => Some(x.checked_add(1)),
                _ => None,
            };
            let hi = match &plan.upper {
                Bound::Unbounded => Some(Some(i64::MAX)),
                Bound::Included(Value::Int64(x)) => Some(Some(*x)),
                Bound::Excluded(Value::Int64(x)) => Some(x.checked_sub(1)),
                _ => None,
            };
            match (lo, hi) {
                (Some(Some(l)), Some(Some(h))) if l <= h => Some(Some((l, h))),
                (Some(_), Some(_)) => Some(None),
                _ => None,
            }
        };
        let range = ValueRange {
            column: plan.col,
            lower: plan.lower,
            upper: plan.upper,
        };
        let mut matched_seqs: Vec<u64> = Vec::new();
        let flush = |ids: &mut Vec<RowId>, matched_seqs: &mut Vec<u64>| -> Result<()> {
            if ids.is_empty() {
                return Ok(());
            }
            let batch = storage.rows_by_id(t.def.id, ids, &[plan.col])?;
            ids.clear();
            if let Some(c) = batch.columns.first() {
                match (c.data(), i64_bounds) {
                    (rizzdb_core::ColumnVec::Int64(vals), Some(Some((lo, hi)))) => {
                        let valid = c.validity();
                        if valid.iter().all(|&v| v) {
                            for (i, &v) in vals.iter().enumerate() {
                                if v >= lo && v <= hi {
                                    matched_seqs.push(batch.row_ids[i].sequence);
                                }
                            }
                        } else {
                            for (i, &v) in vals.iter().enumerate() {
                                if valid[i] && v >= lo && v <= hi {
                                    matched_seqs.push(batch.row_ids[i].sequence);
                                }
                            }
                        }
                    }
                    (rizzdb_core::ColumnVec::Int64(_), Some(None)) => {}
                    _ => {
                        for (i, row_id) in batch.row_ids.iter().enumerate() {
                            let v = c.get(i);
                            if v != Value::Null && range.matches(&v) {
                                matched_seqs.push(row_id.sequence);
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        for seq in edge_rows.iter() {
            env.rc.check_cancel()?;
            ids.push(RowId::new(seq));
            if ids.len() >= CHUNK {
                flush(&mut ids, &mut matched_seqs)?;
            }
        }
        flush(&mut ids, &mut matched_seqs)?;
        if !matched_seqs.is_empty() {
            let edge_cands = Candidates::from_sorted(matched_seqs);
            out = Some(match out {
                Some(prev) => prev.or(&edge_cands),
                None => edge_cands,
            });
        }
    }

    Ok(Some(match out {
        Some(c) if !c.is_empty() => Ok(c),
        _ => Err(()),
    }))
}

/// Executes `COUNT(*)` over a `BANDS(...)` bitmap index: interior bands are counted from bitmaps
/// with zero row fetches, and at most 2 edge bands are fetched and filtered on the single column.
pub(crate) fn banded_bitmap_count(
    facts: &Facts,
    t: &Target<'_>,
    extra_base: Option<&Candidates>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<u64>> {
    let indexes = storage.indexes_of(t.def.id);
    match banded_bitmap_rows(facts, t, &indexes, extra_base, env, storage)? {
        None => Ok(None),
        Some(Err(())) => Ok(Some(0)),
        Some(Ok(c)) => Ok(Some(c.len())),
    }
}

/// The equality prefix of `cols[..slot]` and the bounds of `cols[slot]` that answer every
/// conjunct of `cmps`; `Some(None)` when they contradict each other, `None` when a conjunct is
/// on another column or not an equality before `slot`.
#[allow(clippy::type_complexity)]
pub(super) fn extreme_prefix(
    cols: &[ColumnId],
    slot: usize,
    cmps: &[KeyCmp],
) -> Option<Option<(Vec<Value>, Bound<Value>, Bound<Value>)>> {
    let target = cols[slot];
    let mut eq: Vec<Option<Value>> = vec![None; slot];
    let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
    for (c, op, v) in cmps {
        if *c == target {
            match op {
                CmpOp::Eq => {
                    lower = tighter(lower, Bound::Included(v.clone()), true);
                    upper = tighter(upper, Bound::Included(v.clone()), false);
                }
                CmpOp::Gt => lower = tighter(lower, Bound::Excluded(v.clone()), true),
                CmpOp::Ge => lower = tighter(lower, Bound::Included(v.clone()), true),
                CmpOp::Lt => upper = tighter(upper, Bound::Excluded(v.clone()), false),
                CmpOp::Le => upper = tighter(upper, Bound::Included(v.clone()), false),
                CmpOp::Ne => return None,
            }
            continue;
        }
        let pos = cols[..slot].iter().position(|x| x == c)?;
        if *op != CmpOp::Eq {
            return None;
        }
        match &eq[pos] {
            None => eq[pos] = Some(v.clone()),
            Some(prev) if prev == v => {}
            Some(_) => return Some(None),
        }
    }
    let eq: Vec<Value> = eq.into_iter().collect::<Option<_>>()?;
    Some(Some((eq, lower, upper)))
}

/// The tighter of two lower (`lower`) or upper bounds.
pub(super) fn tighter(a: Bound<Value>, b: Bound<Value>, lower: bool) -> Bound<Value> {
    match (a, b) {
        (Bound::Unbounded, x) | (x, Bound::Unbounded) => x,
        (a, b) => {
            let (Bound::Included(av) | Bound::Excluded(av)) = &a else {
                unreachable!("bounded")
            };
            let (Bound::Included(bv) | Bound::Excluded(bv)) = &b else {
                unreachable!("bounded")
            };
            match av.cmp(bv) {
                std::cmp::Ordering::Equal if matches!(a, Bound::Excluded(_)) => a,
                std::cmp::Ordering::Equal => b,
                std::cmp::Ordering::Greater if lower => a,
                std::cmp::Ordering::Greater => b,
                std::cmp::Ordering::Less if lower => b,
                std::cmp::Ordering::Less => a,
            }
        }
    }
}

/// The empty key range.
pub(super) fn no_keys() -> KeyRange {
    let k = rizzdb_core::Key::from_bytes(&[]);
    KeyRange {
        lower: Bound::Excluded(k.clone()),
        upper: Bound::Excluded(k),
    }
}

/// The end of the lowest-id readable ordered index (primary-key index first) that answers
/// `MIN`/`MAX` (`max`) of `col`.
pub(super) fn index_extreme(
    def: &TableDef,
    indexes: &[rizzdb_core::IndexDef],
    storage: &dyn Storage,
    col: ColumnId,
    max: bool,
    cmps: &[KeyCmp],
) -> Result<Option<Extreme>> {
    let mut best: Option<Extreme> = None;
    let mut ordered: Vec<&rizzdb_core::IndexDef> = indexes
        .iter()
        .filter(|i| i.is_ordered() && storage.index_readable(i.id))
        .collect();
    ordered.sort_by_key(|i| (!i.is_primary_key_of(def), i.id.get()));
    for index in ordered {
        let cols = index.ordered_columns();
        let Some(slot) = cols.iter().position(|&c| c == col) else {
            continue;
        };
        let Some(matched) = extreme_prefix(cols, slot, cmps) else {
            continue;
        };
        let icols = index.ordered_index_columns(def);
        let range = match matched {
            None => no_keys(),
            Some((eq, lower, upper)) => {
                KeyRange::index(&icols, &eq, lower.as_ref(), upper.as_ref())?
            }
        };
        best = Some(Extreme {
            id: index.id,
            range,
            reverse: max ^ icols[slot].desc,
            slot,
            prefilter: None,
        });
        break;
    }
    Ok(best)
}
