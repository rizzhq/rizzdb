//! Bitmap-index equality extraction and cost-based bitmap vs. scan selection.

use rizzdb_core::{ColumnId, DataType, IndexDef, TableDef, TableId, Value};

use crate::cost::{BitmapCostInput, choose_bitmap_vs_scan};
use crate::reader::Reader;
use crate::{BoundExpr, BoundQuery, CmpOp};

use super::{BitmapCond, Scan, residual_for_bitmap};

/// The column and values of a top-level conjunct that is an equality, or an `OR` tree of
/// equalities on one column, each with a non-NULL literal its column's type admits; `None`
/// otherwise.
pub(crate) fn equality_condition(def: &TableDef, e: &BoundExpr) -> Option<(ColumnId, Vec<Value>)> {
    // A list is of non-NULL literals its column's type admits (`simplify_expr`); with a
    // NULL it is no condition here, as the `OR` with `x = NULL` is none.
    if let BoundExpr::InList(list) = e {
        return (!list.has_null() && !list.values().is_empty())
            .then(|| (list.column(), list.values().to_vec()));
    }
    fn leaves<'e>(e: &'e BoundExpr, out: &mut Vec<&'e BoundExpr>) {
        match e {
            BoundExpr::Or(a, b) => {
                leaves(a, out);
                leaves(b, out);
            }
            other => out.push(other),
        }
    }
    let mut parts = Vec::new();
    leaves(e, &mut parts);
    let mut column = None;
    let mut values = Vec::with_capacity(parts.len());
    for part in parts {
        let (c, op, v) = part.as_column_cmp()?;
        let admitted = def
            .columns
            .get(c.index())
            .is_some_and(|d| d.data_type.admits(v));
        if op != CmpOp::Eq || matches!(v, Value::Null) || !admitted || *column.get_or_insert(c) != c
        {
            return None;
        }
        values.push(v.clone());
    }
    Some((column?, values))
}

/// The bitmap index position the planner uses on `c`: the lowest `(index id, position)` that
/// holds `c` **unbanded** (a banded position never answers a predicate on the raw column);
/// never a `Float64` column: a bitmap index holds columns of an index type only
/// (`DataType::is_index_type`, the key types of ADR-0025 decision 3 and ADR-0026;
/// `IndexDef::validate` refuses a `Float64` column), so the check restates that rule.
pub(crate) fn bitmap_index_on<'i>(
    def: &TableDef,
    indexes: &'i [IndexDef],
    c: ColumnId,
) -> Option<(&'i IndexDef, u8)> {
    if def.columns[c.index()].data_type == DataType::Float64 {
        return None;
    }
    position_on(indexes, c, false)
}

/// The lowest `(index id, position)` that holds `c` banded (`banded`) or unbanded.
pub(crate) fn position_on(
    indexes: &[IndexDef],
    c: ColumnId,
    banded: bool,
) -> Option<(&IndexDef, u8)> {
    indexes
        .iter()
        .filter(|i| !i.bitmap_positions().is_empty())
        .filter_map(|i| {
            let p = i
                .bitmap_positions()
                .iter()
                .position(|b| b.column == c && b.bands.is_some() == banded)?;
            Some((i, u8::try_from(p).expect("at most 16 positions")))
        })
        .min_by_key(|(i, p)| (i.id, *p))
}

/// The bitmap conditions of `filter`'s top-level conjuncts, in conjunct order: each
/// equality or `OR` of equalities on a column with a bitmap index.
pub(super) fn bitmap_conditions(
    def: &TableDef,
    indexes: &[IndexDef],
    filter: Option<&BoundExpr>,
) -> Vec<BitmapCond> {
    let mut out = Vec::new();
    if let Some(filter) = filter {
        filter.for_each_conjunct(&mut |e| {
            if let Some((c, values)) = equality_condition(def, e)
                && let Some((index, position)) = bitmap_index_on(def, indexes, c)
            {
                out.push(BitmapCond {
                    index: index.clone(),
                    position,
                    values,
                });
            }
        });
    }
    out
}

/// Builds a `(BitmapScan, exact)` from all bitmap-indexed equality/IN conjuncts in `filter`,
/// or `None` if no conjunct is covered by a bitmap index. `exact` is `true` iff every top-level
/// conjunct of `filter` is covered by the bitmap scan (so clean bitmap hits need no row-store
/// predicate recheck).
pub(crate) fn bitmap_prefilter_scan(
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    filter: &BoundExpr,
) -> Option<(rizzdb_txn::BitmapScan, bool)> {
    let conds: Vec<_> = bitmap_conditions(def, indexes, Some(filter))
        .into_iter()
        .map(|c| c.select())
        .collect();
    if conds.is_empty() {
        None
    } else {
        let exact = conds.len() == conjunct_count(Some(filter));
        Some((rizzdb_txn::BitmapScan { table, conds }, exact))
    }
}

/// Counts top-level conjuncts in `filter` without allocating.
pub(super) fn conjunct_count(filter: Option<&BoundExpr>) -> usize {
    let mut n = 0;
    if let Some(f) = filter {
        f.for_each_conjunct(&mut |_| n += 1);
    }
    n
}

/// Automatic bitmap scan (amending ADR-0032), chosen by the cost model
/// (`cost::choose_bitmap_vs_scan`) against the alternative scan (`RowScan` or
/// `TableColumnsScan`). Each condition is estimated on its own (`Reader::bitmap_estimate`, no
/// wait); a condition whose index does not cover the snapshot now is left out of the scan, so
/// its conjunct stays in the residual.
pub(super) fn select_bitmap(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    bound: &BoundQuery,
) -> Option<Scan> {
    match bitmap_choice(reader, table, def, indexes, bound) {
        BitmapChoice::Bitmap(scan) => Some(*scan),
        BitmapChoice::ScanCheaper | BitmapChoice::NoEstimate => None,
    }
}

/// The cost model's verdict between a bitmap scan and the full-scan alternative.
pub(super) enum BitmapChoice {
    /// The bitmap scan of the covered conditions is at least as cheap.
    Bitmap(Box<Scan>),
    /// The full scan is cheaper.
    ScanCheaper,
    /// No condition has a bitmap estimate now: the cost model cannot compare.
    NoEstimate,
}

pub(super) fn bitmap_choice(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    bound: &BoundQuery,
) -> BitmapChoice {
    let mut covered = Vec::new();
    let mut best: Option<rizzdb_txn::Estimate> = None;
    for cond in bitmap_conditions(def, indexes, bound.filter.as_ref()) {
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
            covered.push(cond);
        }
    }
    let Some(estimate) = best else {
        return BitmapChoice::NoEstimate;
    };
    // The table's storage, not the alternative's scan: a row-primary table's full scan
    // reads stored rows whichever scan walks them.
    let storage = def.storage;
    let bitmap_res = residual_for_bitmap(def, bound.filter.as_ref(), &covered);
    let scan_cols = bound.needed_columns().len();
    let fetch_cols = bound.needed_columns_with_filter(bitmap_res.as_ref()).len();
    let filter_conjuncts = conjunct_count(bound.filter.as_ref());
    let residual_conjuncts = conjunct_count(bitmap_res.as_ref());
    let prefer = choose_bitmap_vs_scan(BitmapCostInput {
        storage,
        rows: estimate.rows,
        candidates: estimate.candidates,
        scan_cols,
        fetch_cols,
        filter_conjuncts,
        residual_conjuncts,
        is_facet_fetch: false,
    });
    if prefer {
        BitmapChoice::Bitmap(Box::new(Scan::Bitmap {
            conds: covered,
            estimate: Some(estimate.candidates),
        }))
    } else {
        BitmapChoice::ScanCheaper
    }
}

/// The bitmap scan of every bitmap condition (their intersection), if there is one.
pub(super) fn bitmap_scan(
    def: &TableDef,
    indexes: &[IndexDef],
    filter: Option<&BoundExpr>,
) -> Option<Scan> {
    let conds = bitmap_conditions(def, indexes, filter);
    (!conds.is_empty()).then_some(Scan::Bitmap {
        conds,
        estimate: None,
    })
}
