//! Ordered-index planning, selectivity estimation, and column-level pushdown extraction.

use std::ops::Bound;

use rizzdb_core::{
    ColumnId, DataType, IndexDef, KeyRange, Result, TableDef, TableId, Value, ValueRange,
};

use crate::reader::Reader;
use crate::{BoundExpr, BoundQuery, CmpOp, Order};

use super::bitmap::{
    BitmapChoice, bitmap_choice, bitmap_index_on, conjunct_count, equality_condition,
};
use super::pk_keyset::{extract_keyset_tuples, tighter};
use super::{BitmapCond, Scan, residual};

/// Distinct, ascending non-NULL values of the first top-level `IN` or `OR`-of-equalities
/// conjunct on `col` with at least two distinct values (single-value equalities are handled by
/// `usable_conjuncts`), for non-`Float64` key types.
pub(super) fn leading_in_values(
    def: &TableDef,
    filter: Option<&BoundExpr>,
    col: ColumnId,
) -> Option<Vec<Value>> {
    let dt = def.columns.get(col.index())?.data_type;
    if !dt.is_key_type() || dt == DataType::Float64 {
        return None;
    }
    let filter = filter?;
    let mut found = None;
    filter.for_each_conjunct(&mut |e| {
        if found.is_none()
            && let Some((c, mut values)) = equality_condition(def, e)
            && c == col
        {
            values.sort();
            values.dedup();
            if values.len() >= 2 {
                found = Some(values);
            }
        }
    });
    found
}

/// Maximum number of leading `IN` values treated as bounded work for per-range `LIMIT` or
/// unique-key seeks without competing against the full-scan cost model.
pub(super) const MAX_BOUNDED_IN_VALUES: usize = 64;

/// Maximum `LIMIT` (including `OFFSET`) eligible for chunked early-stopping filter+limit pushdown
/// on ordered-index or primary-key scans instead of falling back to full-set `BitmapScan`
/// materialization.
pub(super) const MAX_FILTER_LIMIT_PUSH: usize = 16_384;

/// `ORDER BY … LIMIT` pushdown for [`Scan::OrderedIndexIn`].
///
/// Returns `(keep, stop_across_ranges, reverse_lead)`:
/// - When `ORDER BY` starts with `cols[0]` (the `IN` column) and any trailing order keys match
///   `cols[m..]` in one index direction (skipping equality-pinned columns), `stop_across_ranges`
///   is `true` and `reverse_lead` indicates whether `lead_values` should be iterated descending.
/// - When `ORDER BY` matches `cols[m..]` after the equality tail, `keep` bounds each range
///   to the top `limit` (+ ties) rows and `SortOp` merges across ranges.
pub(super) fn keep_of_in(
    def: &TableDef,
    bound: &BoundQuery,
    index: &IndexDef,
    lead_values_asc: &[Value],
    eq_tail: &[Value],
    ranged: bool,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> (rizzdb_txn::IndexKeep, bool, bool) {
    use rizzdb_txn::IndexKeep;
    let cols = index.ordered_columns();
    let m = 1 + eq_tail.len();
    let Some(n) = bound.limit else {
        return (IndexKeep::All, false, false);
    };
    if bound.is_aggregate() || bound.order_by.is_empty() {
        return (IndexKeep::All, false, false);
    }
    // Every top-level conjunct must be answered exactly by `lead_values`, `eq_tail`, or `ranged`.
    let Some(filter) = bound.filter.as_ref() else {
        return (IndexKeep::All, false, false);
    };
    let mut all_consumed = true;
    filter.for_each_conjunct(&mut |e| {
        if !all_consumed {
            return;
        }
        if let Some((c, mut values)) = equality_condition(def, e)
            && c == cols[0]
        {
            values.sort();
            values.dedup();
            if values == lead_values_asc {
                return;
            }
        }
        let cmp_ok = e.as_column_cmp().is_some_and(|(c, op, v)| {
            let dt = def.columns[c.index()].data_type;
            if !dt.is_key_type() || dt == DataType::Float64 || !dt.admits(v) {
                return false;
            }
            match cols.iter().position(|x| *x == c) {
                Some(p) if p >= 1 && p < m => op == CmpOp::Eq && v == &eq_tail[p - 1],
                Some(p) if p == m && ranged => {
                    matches!(op, CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le)
                }
                _ => false,
            }
        });
        if !cmp_ok {
            all_consumed = false;
        }
    });
    if !all_consumed {
        return (IndexKeep::All, false, false);
    }
    let _ = conjuncts;
    let order: Vec<(ColumnId, Order)> = bound
        .order_by
        .iter()
        .map(|(p, o)| (bound.select[*p], *o))
        .collect();
    if order[0].0 == cols[0] {
        let reverse_lead = order[0].1.is_desc();
        if order.len() == 1 {
            return (IndexKeep::First { n, tie: 0..1 }, true, reverse_lead);
        }
        let tail_order = &order[1..];
        if let Some((reverse, tie)) = match_ordered_order_pinned(def, index, m, 0, tail_order) {
            let keep = if reverse {
                IndexKeep::Last { n, tie }
            } else {
                IndexKeep::First { n, tie }
            };
            return (keep, true, reverse_lead);
        }
        return (IndexKeep::All, false, false);
    }
    let Some((reverse, tie)) = match_ordered_order_pinned(def, index, m, 1, &order) else {
        return (IndexKeep::All, false, false);
    };
    let keep = if reverse {
        IndexKeep::Last { n, tie }
    } else {
        IndexKeep::First { n, tie }
    };
    (keep, false, false)
}

pub(super) fn ordered_scan(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    bound: &BoundQuery,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Result<Option<OrderedChoice>> {
    // (unique single-point read, equality prefix, ORDER BY LIMIT pushdown, ORDER BY LIMIT
    // tail match with residual filter, single-value over IN list, a range, lowest id): higher wins.
    type Score = (bool, usize, bool, bool, bool, bool, std::cmp::Reverse<u32>);
    let mut best: Option<((Score, bool), Scan)> = None;
    let eligible_filter_limit = !bound.is_aggregate()
        && bound
            .limit
            .is_some_and(|n| n > 0 && n <= MAX_FILTER_LIMIT_PUSH)
        && !bound.order_by.is_empty();
    let order: Vec<(ColumnId, Order)> = if eligible_filter_limit {
        bound
            .order_by
            .iter()
            .map(|(p, o)| (bound.select[*p], *o))
            .collect()
    } else {
        Vec::new()
    };
    for index in indexes
        .iter()
        .filter(|i| i.is_ordered() && reader.index_readable(i.id))
    {
        let cols = index.ordered_columns();
        let mut eq = Vec::new();
        for c in cols {
            match conjuncts
                .iter()
                .find(|(x, op, _)| x == c && *op == CmpOp::Eq)
            {
                Some((_, _, v)) => eq.push(v.clone()),
                None => break,
            }
        }
        let m = eq.len();
        let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
        let mut ranged = false;
        if let Some(next) = cols.get(m) {
            for (_, op, v) in conjuncts.iter().filter(|(c, _, _)| c == next) {
                let (l, u) = match op {
                    CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
                    CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
                    CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
                    CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
                    CmpOp::Eq | CmpOp::Ne => continue,
                };
                ranged = true;
                lower = tighter(lower, l, true);
                upper = tighter(upper, u, false);
            }
        }
        let keep = keep_of(def, bound, index, m, ranged, conjuncts);
        let has_keep = !matches!(keep, rizzdb_txn::IndexKeep::All);
        let matches_order_limit =
            eligible_filter_limit && match_ordered_order(def, index, m, &order).is_some();
        let index_cols = index.ordered_index_columns(def);
        let keyset_tuples = if m < cols.len() {
            extract_keyset_tuples(
                def,
                &cols[m..],
                &index.ordered_desc()[m..],
                bound.filter.as_ref(),
            )
        } else {
            Vec::new()
        };
        let has_keyset = !keyset_tuples.is_empty();
        if m > 0 || ranged || has_keyset || has_keep || matches_order_limit {
            // Review of 8, 7b, 9 (H2): an equality prefix alone is the prefix range, NULLs of the
            // next columns included (`KeyRange::index_prefix`; `KeyRange::index` starts an
            // unbounded lower side above a nullable column's NULLs, which only a range conjunct
            // may exclude). Unfiltered `ORDER BY ... LIMIT` scans the full index range.
            let mut range = if ranged {
                KeyRange::index(&index_cols, &eq, lower.as_ref(), upper.as_ref())?
            } else if m > 0 {
                KeyRange::index_prefix(&index_cols, &eq)?
            } else {
                KeyRange::all()
            };
            for (dir_above, inclusive, tail) in &keyset_tuples {
                let kr = KeyRange::index_tuple(&index_cols, &eq, tail, *dir_above, *inclusive)?;
                range = range.intersect(&kr);
            }
            let score = (
                index.is_unique() && m == cols.len(),
                m,
                has_keep,
                matches_order_limit,
                true,
                ranged || has_keyset,
                std::cmp::Reverse(index.id.get()),
            );
            if best.as_ref().is_none_or(|((b, _), _)| score > *b) {
                // A range alone does not bound work; with an estimate it competes on cost like an
                // equality prefix.
                let bounded = score.0 || has_keep || matches_order_limit;
                best = Some((
                    (score, bounded),
                    Scan::OrderedIndex {
                        index: index.clone(),
                        range,
                        eq,
                        lower,
                        upper,
                        keep,
                    },
                ));
            }
        }
        // Leading-column `IN` / `OR`-of-equalities list -> one index range seek per distinct value.
        if m == 0
            && let Some(&lead_col) = cols.first()
            && let Some(mut lead_values) = leading_in_values(def, bound.filter.as_ref(), lead_col)
        {
            let mut eq_tail = Vec::new();
            for c in &cols[1..] {
                match conjuncts
                    .iter()
                    .find(|(x, op, _)| x == c && *op == CmpOp::Eq)
                {
                    Some((_, _, v)) => eq_tail.push(v.clone()),
                    None => break,
                }
            }
            let m_in = 1 + eq_tail.len();
            let (mut in_lower, mut in_upper) = (Bound::Unbounded, Bound::Unbounded);
            let mut in_ranged = false;
            if let Some(next) = cols.get(m_in) {
                for (_, op, v) in conjuncts.iter().filter(|(c, _, _)| c == next) {
                    let (l, u) = match op {
                        CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
                        CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
                        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
                        CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
                        CmpOp::Eq | CmpOp::Ne => continue,
                    };
                    in_ranged = true;
                    in_lower = tighter(in_lower, l, true);
                    in_upper = tighter(in_upper, u, false);
                }
            }
            let in_keyset_tuples = if m_in < cols.len() {
                extract_keyset_tuples(
                    def,
                    &cols[m_in..],
                    &index.ordered_desc()[m_in..],
                    bound.filter.as_ref(),
                )
            } else {
                Vec::new()
            };
            let in_has_keyset = !in_keyset_tuples.is_empty();
            let (in_keep, stop_across_ranges, reverse_lead) = keep_of_in(
                def,
                bound,
                index,
                &lead_values,
                &eq_tail,
                in_ranged,
                conjuncts,
            );
            if reverse_lead {
                lead_values.reverse();
            }
            let in_has_keep = !matches!(in_keep, rizzdb_txn::IndexKeep::All);
            let in_matches_order_limit = eligible_filter_limit
                && match_ordered_order_pinned(def, index, m_in, 1, &order).is_some();
            let mut ranges = Vec::with_capacity(lead_values.len());
            let mut eq_buf = Vec::with_capacity(m_in);
            for v in &lead_values {
                eq_buf.clear();
                eq_buf.push(v.clone());
                eq_buf.extend_from_slice(&eq_tail);
                let mut r = if in_ranged {
                    KeyRange::index(&index_cols, &eq_buf, in_lower.as_ref(), in_upper.as_ref())?
                } else {
                    KeyRange::index_prefix(&index_cols, &eq_buf)?
                };
                for (dir_above, inclusive, tail) in &in_keyset_tuples {
                    let kr =
                        KeyRange::index_tuple(&index_cols, &eq_buf, tail, *dir_above, *inclusive)?;
                    r = r.intersect(&kr);
                }
                ranges.push(r);
            }
            let score = (
                false,
                m_in,
                in_has_keep,
                in_matches_order_limit,
                false,
                in_ranged || in_has_keyset,
                std::cmp::Reverse(index.id.get()),
            );
            if best.as_ref().is_none_or(|((b, _), _)| score > *b) {
                let bounded = stop_across_ranges
                    || (lead_values.len() <= MAX_BOUNDED_IN_VALUES
                        && ((index.is_unique() && m_in == cols.len())
                            || in_has_keep
                            || in_matches_order_limit));
                best = Some((
                    (score, bounded),
                    Scan::OrderedIndexIn {
                        index: index.clone(),
                        lead_values,
                        eq_tail,
                        lower: in_lower,
                        upper: in_upper,
                        ranges,
                        keep: in_keep,
                        stop_across_ranges,
                    },
                ));
            }
        }
    }
    Ok(best.map(|((_, bounded), scan)| OrderedChoice { scan, bounded }))
}

/// A range estimate below this many entries does not override the ordered
/// rule. The storage counts whole blocks (an index block holds a few hundred entries), so a
/// small read's estimate can be off by a block at each end; below this an ordered read is cheap
/// whatever the alternative.
const RANGE_ESTIMATE_MIN_ENTRIES: u64 = 4096;

/// Rows an unbounded ordered read visits, or `None`. An equality prefix alone
/// takes the smallest bitmap estimate of its equality columns, else the storage's
/// range estimate; a range takes the storage's estimate of the entries in its range first
/// (the prefix's bitmap would count the whole prefix). A range estimate counts only
/// from [`RANGE_ESTIMATE_MIN_ENTRIES`] entries, against the table's row estimate.
pub(super) fn ordered_estimate(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    scan: &Scan,
) -> Option<rizzdb_txn::Estimate> {
    match scan {
        Scan::OrderedIndex {
            index,
            eq,
            range,
            lower,
            upper,
            ..
        } => {
            let from_range = || {
                let entries = reader.ordered_range_estimate(index.id, range)?;
                let rows = reader.table_rows_estimate(table)?;
                (entries >= RANGE_ESTIMATE_MIN_ENTRIES && rows > 0).then(|| rizzdb_txn::Estimate {
                    candidates: entries.min(rows),
                    rows,
                })
            };
            let ranged = !matches!(lower, Bound::Unbounded)
                || !matches!(upper, Bound::Unbounded)
                || if eq.is_empty() {
                    !matches!(range.lower, Bound::Unbounded)
                        || !matches!(range.upper, Bound::Unbounded)
                } else {
                    KeyRange::index_prefix(&index.ordered_index_columns(def), eq)
                        .is_ok_and(|pref| *range != pref)
                };
            if ranged {
                return from_range();
            }
            prefix_bitmap_estimate(reader, table, def, indexes, index, eq).or_else(from_range)
        }
        Scan::OrderedIndexIn {
            index,
            lead_values,
            eq_tail,
            ranges,
            lower,
            upper,
            ..
        } => {
            let from_ranges = || {
                let mut total = 0u64;
                for r in ranges {
                    total = total.saturating_add(reader.ordered_range_estimate(index.id, r)?);
                }
                let rows = reader.table_rows_estimate(table)?;
                (total >= RANGE_ESTIMATE_MIN_ENTRIES && rows > 0).then(|| rizzdb_txn::Estimate {
                    candidates: total.min(rows),
                    rows,
                })
            };
            let index_cols = index.ordered_index_columns(def);
            let ranged = !matches!(lower, Bound::Unbounded)
                || !matches!(upper, Bound::Unbounded)
                || lead_values.iter().zip(ranges).any(|(v, r)| {
                    let mut eq_buf = Vec::with_capacity(1 + eq_tail.len());
                    eq_buf.push(v.clone());
                    eq_buf.extend_from_slice(eq_tail);
                    KeyRange::index_prefix(&index_cols, &eq_buf).is_ok_and(|pref| *r != pref)
                });
            if ranged {
                return from_ranges();
            }
            prefix_bitmap_estimate_in(reader, table, def, indexes, index, lead_values, eq_tail)
                .or_else(from_ranges)
        }
        _ => None,
    }
}

/// Bitmap estimate for an `OrderedIndexIn` prefix (`cols[0] IN lead_values` and `cols[1..] = eq_tail`).
pub(super) fn prefix_bitmap_estimate_in(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    index: &IndexDef,
    lead_values: &[Value],
    eq_tail: &[Value],
) -> Option<rizzdb_txn::Estimate> {
    let cols = index.ordered_columns();
    let mut best: Option<rizzdb_txn::Estimate> = None;
    let mut consider = |c: ColumnId, values: Vec<Value>| {
        let Some((bitmap, position)) = bitmap_index_on(def, indexes, c) else {
            return;
        };
        let cond = BitmapCond {
            index: bitmap.clone(),
            position,
            values,
        };
        let one = rizzdb_txn::BitmapScan {
            table,
            conds: vec![cond.select()],
        };
        if let Some(e) = reader.bitmap_estimate(&one) {
            best = Some(match best {
                None => e,
                Some(b) => rizzdb_txn::Estimate {
                    candidates: b.candidates.min(e.candidates),
                    rows: b.rows.min(e.rows),
                },
            });
        }
    };
    if let Some(&c0) = cols.first() {
        consider(c0, lead_values.to_vec());
    }
    for (&c, v) in cols[1..].iter().zip(eq_tail) {
        consider(c, vec![v.clone()]);
    }
    best
}

/// The smallest bitmap estimate of an ordered read's equality columns that
/// have a bitmap index.
pub(super) fn prefix_bitmap_estimate(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    index: &IndexDef,
    eq: &[Value],
) -> Option<rizzdb_txn::Estimate> {
    let mut best: Option<rizzdb_txn::Estimate> = None;
    for (c, v) in index.ordered_columns().iter().zip(eq) {
        let Some((bitmap, position)) = bitmap_index_on(def, indexes, *c) else {
            continue;
        };
        let cond = BitmapCond {
            index: bitmap.clone(),
            position,
            values: vec![v.clone()],
        };
        let one = rizzdb_txn::BitmapScan {
            table,
            conds: vec![cond.select()],
        };
        if let Some(e) = reader.bitmap_estimate(&one) {
            best = Some(match best {
                None => e,
                Some(b) => rizzdb_txn::Estimate {
                    candidates: b.candidates.min(e.candidates),
                    rows: b.rows.min(e.rows),
                },
            });
        }
    }
    best
}

/// An ordered read whose index bounds no work (an equality prefix or a range without an
/// `ORDER BY ... LIMIT` pushdown) visits `visited.candidates` entries and fetches their rows'
/// needed columns. The bitmap scan wins when the cost model prefers it to the full scan and it
/// fetches no more rows; otherwise the full scan wins when the cost model prefers it to fetching
/// the ordered read's rows; else the ordered read stays.
#[allow(clippy::too_many_arguments)]
pub(super) fn unbounded_ordered_or_cheaper(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    bound: &BoundQuery,
    ordered: Scan,
    visited: rizzdb_txn::Estimate,
    alternative: Scan,
) -> Scan {
    if let BitmapChoice::Bitmap(bitmap) = bitmap_choice(reader, table, def, indexes, bound)
        && let Scan::Bitmap {
            estimate: Some(candidates),
            ..
        } = bitmap.as_ref()
        && *candidates <= visited.candidates
    {
        return *bitmap;
    }
    let storage = def.storage;
    let res = residual(def, bound.filter.as_ref(), &ordered);
    let filter_conjuncts = conjunct_count(bound.filter.as_ref());
    let residual_conjuncts = conjunct_count(res.as_ref());
    let count_only = res.is_none()
        && bound.is_aggregate()
        && bound.group_by.is_empty()
        && !bound.aggs.is_empty()
        && bound
            .aggs
            .iter()
            .all(|a| matches!(a.func, crate::AggFunc::Count) && a.column.is_none());
    let ordered_cheaper = crate::cost::choose_ordered_vs_scan(crate::cost::OrderedCostInput {
        storage,
        rows: visited.rows,
        candidates: visited.candidates,
        scan_cols: bound.needed_columns().len(),
        fetch_cols: bound.needed_columns_with_filter(res.as_ref()).len(),
        filter_conjuncts,
        residual_conjuncts,
        count_only,
    });
    if ordered_cheaper {
        ordered
    } else {
        alternative
    }
}

/// The ordered-index read [`ordered_scan`] picked.
pub(super) struct OrderedChoice {
    pub(super) scan: Scan,
    /// The index bounds the work: a unique point read or an `ORDER BY ... LIMIT` pushdown (kept
    /// rows or a matching order with an early stop). `false` for an equality prefix or a range
    /// without one, which reads every entry in its range.
    pub(super) bounded: bool,
}

/// Checks whether `order` matches the columns of `index` starting at position `m`, either in
/// forward index order (`Some(false)`) or in exact reverse index order (`Some(true)`).
///
/// Each column `m + k` of `index` has its own stored direction (`ordered_desc()[m + k]`):
/// - Forward scan yields column `m + k` as `Desc` iff `idx_desc` is `true`.
/// - Reverse scan yields column `m + k` as `Desc` iff `idx_desc` is `false`.
///
/// For nullable index columns, `key.rs` encodes `NULL_MARK = 0x00` first in `ASC` (`!idx_desc`)
/// and bitwise-inverted `0xFF` last in `DESC` (`idx_desc`). A forward scan therefore yields
/// `NULLS FIRST` iff `!idx_desc`, and a reverse scan yields `NULLS FIRST` iff `idx_desc`.
/// `NOT NULL` columns have no `NULL`s and match either `NULLS FIRST` or `NULLS LAST` (`ADR-0029`).
pub(crate) fn match_ordered_direction(
    def: &TableDef,
    index: &IndexDef,
    m: usize,
    order: &[(ColumnId, Order)],
) -> Option<bool> {
    if order.is_empty() {
        return None;
    }
    let cols = index.ordered_columns();
    let descs = index.ordered_desc();
    let tail = cols.get(m..m + order.len())?;
    if !tail.iter().zip(order).all(|(c, (o, _))| c == o) {
        return None;
    }
    let idx_desc = |k: usize| descs.get(m + k).copied().unwrap_or(false);
    let col_nullable = |c: ColumnId| def.columns[c.index()].nullable;
    let forward = order.iter().enumerate().all(|(k, &(c, o))| {
        let d = idx_desc(k);
        o.is_desc() == d && (!col_nullable(c) || o.nulls_first() == !d)
    });
    if forward {
        return Some(false);
    }
    let reverse = order.iter().enumerate().all(|(k, &(c, o))| {
        let d = idx_desc(k);
        o.is_desc() != d && (!col_nullable(c) || o.nulls_first() == d)
    });
    if reverse {
        return Some(true);
    }
    None
}

/// Matches `order` against `index`'s columns after `m` equality-pinned prefix columns.
///
/// Any `ORDER BY` item whose column appears in the non-`Float64` equality prefix
/// `cols[pinned_start..m]` holds a constant value across all matching rows and does not affect
/// ordering, so it is skipped before matching the remaining non-empty suffix against `cols[m..]`.
/// Returns `(reverse, tie_range)` where `tie_range` is `m..m + matched` in `index`'s columns, or
/// `None` when no non-pinned ordering column remains (preserving deterministic `RowId`
/// tie-breaking) or any involved column is `Float64`.
pub(super) fn match_ordered_order_pinned(
    def: &TableDef,
    index: &IndexDef,
    m: usize,
    pinned_start: usize,
    order: &[(ColumnId, Order)],
) -> Option<(bool, std::ops::Range<usize>)> {
    if order.is_empty() {
        return None;
    }
    let cols = index.ordered_columns();
    let pinned = cols.get(pinned_start..m)?;
    let mut effective: Vec<(ColumnId, Order)> = Vec::with_capacity(order.len());
    for &(col, dir) in order {
        if pinned.contains(&col) {
            if def.columns[col.index()].data_type == DataType::Float64 {
                return None;
            }
            continue;
        }
        effective.push((col, dir));
    }
    if effective.is_empty() {
        return None;
    }
    let reverse = match_ordered_direction(def, index, m, &effective)?;
    let j = effective.len();
    if cols[m..m + j]
        .iter()
        .any(|c| def.columns[c.index()].data_type == DataType::Float64)
    {
        return None;
    }
    Some((reverse, m..m + j))
}

/// Matches `order` against `index`'s columns after `m` equality-pinned prefix columns
/// (`cols[0..m]`), returning `(reverse, tie_range)`.
pub(crate) fn match_ordered_order(
    def: &TableDef,
    index: &IndexDef,
    m: usize,
    order: &[(ColumnId, Order)],
) -> Option<(bool, std::ops::Range<usize>)> {
    match_ordered_order_pinned(def, index, m, 0, order)
}

/// The `ORDER BY … LIMIT` pushdown of an ordered read over `index` with `m` equal columns and
/// `ranged` (a range on column `m`): see [`ordered_scan`].
pub(super) fn keep_of(
    def: &TableDef,
    bound: &BoundQuery,
    index: &IndexDef,
    m: usize,
    ranged: bool,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> rizzdb_txn::IndexKeep {
    use rizzdb_txn::IndexKeep;
    let cols = index.ordered_columns();
    let Some(n) = bound.limit else {
        return IndexKeep::All;
    };
    if bound.is_aggregate() || bound.order_by.is_empty() {
        return IndexKeep::All;
    }
    // Every conjunct of the filter is usable and consumed by the range.
    let all = bound.filter.as_ref().map_or(0, |f| f.conjuncts().len());
    let consumed = conjuncts.iter().all(|(c, op, _)| {
        let at = cols.iter().position(|x| x == c);
        let float = def.columns[c.index()].data_type == DataType::Float64;
        !float
            && match at {
                Some(p) if p < m => *op == CmpOp::Eq,
                Some(p) if p == m && ranged => *op != CmpOp::Eq,
                _ => false,
            }
    });
    if all != conjuncts.len() || !consumed {
        return IndexKeep::All;
    }
    // A duplicate equality on one column would not be consumed by its first value.
    let eq_count = conjuncts
        .iter()
        .filter(|(_, op, _)| *op == CmpOp::Eq)
        .count();
    if eq_count != m {
        return IndexKeep::All;
    }
    let order: Vec<(ColumnId, Order)> = bound
        .order_by
        .iter()
        .map(|(p, o)| (bound.select[*p], *o))
        .collect();
    let Some((reverse, tie)) = match_ordered_order(def, index, m, &order) else {
        return IndexKeep::All;
    };
    if reverse {
        IndexKeep::Last { n, tie }
    } else {
        IndexKeep::First { n, tie }
    }
}

/// The range of the usable conjuncts on `column`, the tighter bound winning and `Excluded` at
/// equal values, and whether it is exact: `false` for contradictory conjuncts, which give the
/// first one's range alone (an empty range has no form; the residual filter answers them).
/// `None` without a conjunct on the column.
pub(super) fn column_range(
    conjuncts: &[(ColumnId, CmpOp, Value)],
    column: ColumnId,
) -> Option<(ValueRange, bool)> {
    let bounds = |op: CmpOp, v: &Value| match op {
        CmpOp::Eq => (Bound::Included(v.clone()), Bound::Included(v.clone())),
        CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
        CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
        CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
        CmpOp::Ne => unreachable!("filtered"),
    };
    let mut on_column = conjuncts.iter().filter(|(c, _, _)| *c == column);
    let (_, op, v) = on_column.clone().next()?;
    let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
    for (_, op, v) in &mut on_column {
        let (l, u) = bounds(*op, v);
        lower = tighter(lower, l, true);
        upper = tighter(upper, u, false);
    }
    let empty = match (&lower, &upper) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b
                || a == b
                    && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_)))
        }
        _ => false,
    };
    if empty {
        (lower, upper) = bounds(*op, v);
    }
    Some((
        ValueRange {
            column,
            lower,
            upper,
        },
        !empty,
    ))
}

/// The pushdown of a columnar scan over `columns`: one range per column that has a usable
/// conjunct and is not Json, in the order of the columns' first conjuncts, each folded from
/// every usable conjunct on its column ([`column_range`]).
pub(super) fn pushdown_of(
    def: &TableDef,
    columns: &[ColumnId],
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Vec<ValueRange> {
    let mut out: Vec<ValueRange> = Vec::new();
    for (c, _, _) in conjuncts {
        if columns.contains(c)
            && def.columns[c.index()].data_type != DataType::Json
            && !out.iter().any(|r| r.column == *c)
            && let Some((range, _)) = column_range(conjuncts, *c)
        {
            out.push(range);
        }
    }
    out
}

pub(super) fn as_text_like(def: &TableDef, e: &BoundExpr) -> Option<rizzdb_core::TextFilter> {
    let BoundExpr::Like {
        expr,
        pattern,
        negated,
    } = e
    else {
        return None;
    };
    let BoundExpr::Column(c, _) = expr.as_ref() else {
        return None;
    };
    let BoundExpr::Literal(Value::Text(pat)) = pattern.as_ref() else {
        return None;
    };
    if def.columns.get(c.index())?.data_type != DataType::Text {
        return None;
    }
    Some(rizzdb_core::TextFilter::like(*c, pat, *negated))
}

pub(super) fn text_pushdown_of(
    def: &TableDef,
    filter: Option<&BoundExpr>,
) -> Vec<rizzdb_core::TextFilter> {
    let mut out = Vec::new();
    if let Some(filter) = filter {
        filter.for_each_conjunct(&mut |e| {
            if let Some(tf) = as_text_like(def, e)
                && !out.contains(&tf)
            {
                out.push(tf);
            }
        });
    }
    out
}
