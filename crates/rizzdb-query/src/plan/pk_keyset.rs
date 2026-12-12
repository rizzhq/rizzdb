//! Primary-key range/point lookup, keyset pagination, and conjunct extraction.

use std::ops::Bound;

use rizzdb_core::{ColumnId, DataType, KeyRange, Result, TableDef, TableStorage, Value};

use super::Scan;
use super::bitmap::equality_condition;
use crate::{BoundExpr, BoundQuery, CmpOp, Order};

/// A usable conjunct: `column op literal` with `op` not `<>` and a non-NULL literal that the
/// column's type admits, from the top-level `AND` only. A literal the column's type does not
/// admit (a decimal beyond the column's precision, which binding accepts: precision does not
/// matter to comparison, ADR-0026) cannot be a key, a key bound, an index value or a pushed-down
/// value range, so its conjunct stays residual (review of items 4–5b, finding 1).
pub(super) fn usable_conjuncts(
    def: &TableDef,
    filter: Option<&BoundExpr>,
) -> Vec<(ColumnId, CmpOp, Value)> {
    let mut out = Vec::new();
    if let Some(filter) = filter {
        filter.for_each_conjunct(&mut |e| {
            if let Some((c, op, v)) = e.as_column_cmp()
                && op != CmpOp::Ne
                && def
                    .columns
                    .get(c.index())
                    .is_some_and(|d| d.data_type.admits(v))
            {
                out.push((c, op, v.clone()));
            }
        });
    }
    out
}

/// The tighter of two lower (`lower = true`) or upper bounds.
pub(crate) fn tighter(a: Bound<Value>, b: Bound<Value>, lower: bool) -> Bound<Value> {
    use Bound::{Excluded, Included, Unbounded};
    match (a, b) {
        (Unbounded, x) | (x, Unbounded) => x,
        (a, b) => {
            let (av, bv) = match (&a, &b) {
                (Included(x) | Excluded(x), Included(y) | Excluded(y)) => (x.clone(), y.clone()),
                _ => unreachable!("bounded"),
            };
            match av.cmp(&bv) {
                std::cmp::Ordering::Equal => {
                    if matches!(a, Excluded(_)) {
                        a
                    } else {
                        b
                    }
                }
                std::cmp::Ordering::Greater => {
                    if lower {
                        a
                    } else {
                        b
                    }
                }
                std::cmp::Ordering::Less => {
                    if lower {
                        b
                    } else {
                        a
                    }
                }
            }
        }
    }
}

/// Checks whether `order` can be satisfied by scanning `def`'s primary key in ascending
/// (`Some((false, tie))`) or descending (`Some((true, tie))`) order within a range whose leading
/// key column has bounds `(lower, upper)`.
///
/// Returns the reverse flag and the `tie` column slice in `def.primary_key` that ties at the
/// `LIMIT` cut must compare. Because the primary key is unique, once all columns of the remaining
/// key suffix are matched in one direction, trailing `ORDER BY` items cannot reorder rows.
pub(crate) fn match_pk_order(
    def: &TableDef,
    lower: &Bound<Value>,
    upper: &Bound<Value>,
    order: &[(ColumnId, Order)],
) -> Option<(bool, std::ops::Range<usize>)> {
    let pk = &def.primary_key;
    if pk.is_empty() || order.is_empty() {
        return None;
    }
    let check_tail =
        |start: usize, ord: &[(ColumnId, Order)]| -> Option<(bool, std::ops::Range<usize>)> {
            let tail = pk.get(start..)?;
            if tail.is_empty() || ord.is_empty() {
                return None;
            }
            let matched = ord.len().min(tail.len());
            if !tail[..matched].iter().zip(ord).all(|(c, (o, _))| c == o) {
                return None;
            }
            let first_desc = ord[0].1.is_desc();
            if !ord[..matched]
                .iter()
                .all(|(_, d)| d.is_desc() == first_desc)
            {
                return None;
            }
            if tail[..matched]
                .iter()
                .any(|c| def.columns[c.index()].data_type == DataType::Float64)
            {
                return None;
            }
            Some((first_desc, start..start + matched))
        };

    if let Some(m) = check_tail(0, order) {
        return Some(m);
    }
    // When the leading key column is fixed to a single non-Float64 value (e.g. `WHERE a = 5` on
    // composite PK `(a, b)`), every row in the range shares `pk[0]`, so ordering by `pk[1..]`
    // (after any leading `pk[0]` order items) matches the key tree's order.
    let lead_fixed = matches!((lower, upper), (Bound::Included(l), Bound::Included(u)) if l == u)
        && def.columns[pk[0].index()].data_type != DataType::Float64;
    if lead_fixed && pk.len() > 1 {
        let rest_start = order.iter().take_while(|(c, _)| *c == pk[0]).count();
        if let Some(rest) = order.get(rest_start..) {
            return check_tail(1, rest);
        }
    }
    None
}

/// The `ORDER BY … LIMIT` pushdown of a primary-key range read over `def` with leading-column
/// bounds `(lower, upper)`.
pub(super) fn pk_keep_of(
    def: &TableDef,
    bound: &BoundQuery,
    conjuncts: &[(ColumnId, CmpOp, Value)],
    lower: &Bound<Value>,
    upper: &Bound<Value>,
) -> rizzdb_txn::IndexKeep {
    use rizzdb_txn::IndexKeep;
    let Some(n) = bound.limit else {
        return IndexKeep::All;
    };
    if bound.is_aggregate() || bound.order_by.is_empty() || def.primary_key.is_empty() {
        return IndexKeep::All;
    }
    let all = bound.filter.as_ref().map_or(0, |f| f.conjuncts().len());
    if all != conjuncts.len() {
        return IndexKeep::All;
    }
    if !conjuncts.is_empty() {
        let lead = def.primary_key[0];
        let dt = def.columns[lead.index()].data_type;
        if !dt.is_key_type()
            || dt == DataType::Float64
            || !conjuncts
                .iter()
                .all(|(c, op, v)| *c == lead && *op != CmpOp::Ne && dt.admits(v))
        {
            return IndexKeep::All;
        }
    }
    let order: Vec<(ColumnId, Order)> = bound
        .order_by
        .iter()
        .map(|(p, o)| (bound.select[*p], *o))
        .collect();
    let Some((reverse, tie)) = match_pk_order(def, lower, upper, &order) else {
        return IndexKeep::All;
    };
    if reverse {
        IndexKeep::Last { n, tie }
    } else {
        IndexKeep::First { n, tie }
    }
}

/// Flattens top-level `OR` branches of `expr`.
pub(super) fn push_disjuncts<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match expr {
        BoundExpr::Or(a, b) => {
            push_disjuncts(a, out);
            push_disjuncts(b, out);
        }
        other => out.push(other),
    }
}

/// Maps a strict/inclusive comparison on an index column with direction `desc` to
/// `(dir_above_in_encoded_key_order, inclusive)`.
pub(super) fn keyset_cmp_dir(op: CmpOp, desc: bool) -> Option<(bool, bool)> {
    match op {
        CmpOp::Gt => Some((!desc, false)),
        CmpOp::Ge => Some((!desc, true)),
        CmpOp::Lt => Some((desc, false)),
        CmpOp::Le => Some((desc, true)),
        CmpOp::Eq | CmpOp::Ne => None,
    }
}

/// Checks that `col` is a non-`Float64` key column whose type admits `val`.
pub(super) fn keyset_value_admitted(def: &TableDef, col: ColumnId, val: &Value) -> bool {
    def.columns.get(col.index()).is_some_and(|c| {
        c.data_type.is_key_type() && c.data_type != DataType::Float64 && c.data_type.admits(val)
    })
}

/// Parses a slice of `OR` branches (each already flattened to its `AND` conjuncts) into a
/// lexicographic tuple bound `(dir_above, inclusive, tail_values)` on `(cols[pos..], descs[pos..])`.
///
/// Recognizes both flat multi-branch `OR`s (`c0 > v0 OR (c0 = v0 AND c1 > v1) OR ...`) and
/// right-nested `OR`s (`c0 > v0 OR (c0 = v0 AND (c1 > v1 OR ...))`), in any branch order, across
/// mixed `ASC`/`DESC` column directions that agree in encoded-key byte order.
///
/// If a branch has a strict inequality `c0 op v0` and every other branch pins `c0 = v0` with a
/// remainder that cannot be refined on `cols[pos + 1..]`, falls back to the sound inclusive
/// leading bound `(dir_above, true, [v0])`.
pub(super) fn parse_keyset_or_branches(
    def: &TableDef,
    cols: &[ColumnId],
    descs: &[bool],
    pos: usize,
    expected_dir: Option<bool>,
    branches: &[Vec<&BoundExpr>],
) -> Option<(bool, bool, Vec<Value>)> {
    if pos >= cols.len() || branches.is_empty() {
        return None;
    }
    let col = cols[pos];
    let desc = descs[pos];

    // Base case: single branch reached after peeling `cols[pos - 1] = v`.
    if branches.len() == 1 {
        let conjs = &branches[0];
        for &c in conjs {
            if matches!(c, BoundExpr::Or(_, _)) {
                let mut sub = Vec::new();
                push_disjuncts(c, &mut sub);
                let sub_branches: Vec<Vec<&BoundExpr>> =
                    sub.into_iter().map(BoundExpr::conjuncts).collect();
                if let Some(res) =
                    parse_keyset_or_branches(def, cols, descs, pos, expected_dir, &sub_branches)
                {
                    return Some(res);
                }
            }
        }
        for &c in conjs {
            if let Some((cc, op, v)) = c.as_column_cmp()
                && cc == col
                && keyset_value_admitted(def, col, v)
                && let Some((dir_above, inclusive)) = keyset_cmp_dir(op, desc)
                && expected_dir.is_none_or(|d| d == dir_above)
            {
                return Some((dir_above, inclusive, vec![v.clone()]));
            }
        }
        return None;
    }

    for (lead_idx, lead_conjs) in branches.iter().enumerate() {
        for &lead_e in lead_conjs {
            let Some((cc, op, v0)) = lead_e.as_column_cmp() else {
                continue;
            };
            if cc != col || !keyset_value_admitted(def, col, v0) {
                continue;
            }
            let Some((dir_above, lead_inc)) = keyset_cmp_dir(op, desc) else {
                continue;
            };
            if expected_dir.is_some_and(|d| d != dir_above) {
                continue;
            }
            let mut rest_branches = Vec::with_capacity(branches.len() - 1);
            let mut all_pinned = true;
            for (i, b_conjs) in branches.iter().enumerate() {
                if i == lead_idx {
                    continue;
                }
                let eq_pos = b_conjs.iter().position(|e| {
                    e.as_column_cmp()
                        .is_some_and(|(c2, op2, v2)| c2 == col && op2 == CmpOp::Eq && v2 == v0)
                });
                let Some(eq_pos) = eq_pos else {
                    all_pinned = false;
                    break;
                };
                let mut rem = Vec::with_capacity(b_conjs.len().saturating_sub(1));
                for (j, &e) in b_conjs.iter().enumerate() {
                    if j != eq_pos {
                        rem.push(e);
                    }
                }
                rest_branches.push(rem);
            }
            if !all_pinned {
                continue;
            }
            if lead_inc {
                return Some((dir_above, true, vec![v0.clone()]));
            }
            if pos + 1 < cols.len()
                && rest_branches.iter().all(|r| !r.is_empty())
                && let Some((_, tail_inc, mut tail_vals)) = parse_keyset_or_branches(
                    def,
                    cols,
                    descs,
                    pos + 1,
                    Some(dir_above),
                    &rest_branches,
                )
            {
                let mut out = Vec::with_capacity(1 + tail_vals.len());
                out.push(v0.clone());
                out.append(&mut tail_vals);
                return Some((dir_above, tail_inc, out));
            }
            return Some((dir_above, true, vec![v0.clone()]));
        }
    }
    None
}

/// Extracts all composite keyset `OR` tuple bounds `(dir_above, inclusive, tail)` on `(cols, descs)`
/// from top-level `AND` conjuncts of `filter`.
pub(super) fn extract_keyset_tuples(
    def: &TableDef,
    cols: &[ColumnId],
    descs: &[bool],
    filter: Option<&BoundExpr>,
) -> Vec<(bool, bool, Vec<Value>)> {
    let mut out = Vec::new();
    let Some(filter) = filter else {
        return out;
    };
    if cols.is_empty() {
        return out;
    }
    filter.for_each_conjunct(&mut |e| {
        if matches!(e, BoundExpr::Or(_, _)) {
            let mut disj = Vec::new();
            push_disjuncts(e, &mut disj);
            let branches: Vec<Vec<&BoundExpr>> =
                disj.into_iter().map(BoundExpr::conjuncts).collect();
            if let Some(bound) = parse_keyset_or_branches(def, cols, descs, 0, None, &branches) {
                out.push(bound);
            }
        }
    });
    out
}

/// Builds the intersected `KeyRange` of composite keyset `OR` bounds on a primary key after any
/// leading equality prefix `pk_eq`.
pub(super) fn pk_keyset_range(
    def: &TableDef,
    conjuncts: &[(ColumnId, CmpOp, Value)],
    filter: Option<&BoundExpr>,
) -> Result<Option<KeyRange>> {
    if def.primary_key.len() < 2 {
        return Ok(None);
    }
    let mut pk_eq = Vec::new();
    for c in &def.primary_key {
        match conjuncts
            .iter()
            .find(|(x, op, _)| x == c && *op == CmpOp::Eq)
        {
            Some((_, _, v)) if keyset_value_admitted(def, *c, v) => pk_eq.push(v.clone()),
            _ => break,
        }
    }
    let m = pk_eq.len();
    if m >= def.primary_key.len() {
        return Ok(None);
    }
    let descs = vec![false; def.primary_key.len() - m];
    let tuples = extract_keyset_tuples(def, &def.primary_key[m..], &descs, filter);
    if tuples.is_empty() {
        return Ok(None);
    }
    let mut combined = KeyRange::all();
    for (dir_above, inclusive, tail) in tuples {
        let mut full = Vec::with_capacity(m + tail.len());
        full.extend_from_slice(&pk_eq);
        full.extend_from_slice(&tail);
        let r = if dir_above {
            let lower = if inclusive {
                Bound::Included(full.as_slice())
            } else {
                Bound::Excluded(full.as_slice())
            };
            KeyRange::from_values(def, lower, Bound::Unbounded)?
        } else {
            let upper = if inclusive {
                Bound::Included(full.as_slice())
            } else {
                Bound::Excluded(full.as_slice())
            };
            KeyRange::from_values(def, Bound::Unbounded, upper)?
        };
        combined = combined.intersect(&r);
    }
    Ok(Some(combined))
}

/// # Errors
///
/// As [`KeyRange::from_values`]; unreachable in practice (binding and [`usable_conjuncts`]
/// keep only literals the column's type admits), so propagated, not unwrapped.
pub(super) fn pk_range(
    def: &TableDef,
    bound: &BoundQuery,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Result<Option<Scan>> {
    let Some(&leading) = def.primary_key.first() else {
        return Ok(None);
    };
    let (mut lower_bound, mut upper_bound) = (Bound::Unbounded, Bound::Unbounded);
    let mut any = false;
    for (_, op, v) in conjuncts.iter().filter(|(c, _, _)| *c == leading) {
        any = true;
        let (lower, upper) = match op {
            CmpOp::Eq => (Bound::Included(v.clone()), Bound::Included(v.clone())),
            CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
            CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
            CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
            CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
            CmpOp::Ne => unreachable!("filtered"),
        };
        lower_bound = tighter(lower_bound, lower, true);
        upper_bound = tighter(upper_bound, upper, false);
    }
    let keyset = pk_keyset_range(def, conjuncts, bound.filter.as_ref())?;
    let keep = pk_keep_of(def, bound, conjuncts, &lower_bound, &upper_bound);
    if !any && keyset.is_none() && matches!(keep, rizzdb_txn::IndexKeep::All) {
        return Ok(None);
    }
    let base = if any {
        KeyRange::from_values(
            def,
            lower_bound.as_ref().map(std::slice::from_ref),
            upper_bound.as_ref().map(std::slice::from_ref),
        )?
    } else {
        KeyRange::all()
    };
    let range = match keyset {
        Some(kr) => base.intersect(&kr),
        None => base,
    };
    Ok(Some(Scan::RowRange {
        range,
        lower: lower_bound,
        upper: upper_bound,
        keep,
    }))
}

/// The row-store scan: a point read for equality on a one-column key, else the leading key
/// column's range (or unfiltered key-order top-N), else the full scan.
///
/// # Errors
///
/// As [`pk_range`].
pub(super) fn row_scan(
    def: &TableDef,
    bound: &BoundQuery,
    conjuncts: &[(ColumnId, CmpOp, Value)],
    rows: &dyn Fn() -> Option<u64>,
) -> Result<Scan> {
    if let [key_column] = def.primary_key[..] {
        if let Some((_, _, key)) = conjuncts
            .iter()
            .find(|(c, op, _)| *c == key_column && *op == CmpOp::Eq)
        {
            return Ok(Scan::RowPoint { key: key.clone() });
        }
        if let Some(keys) = key_list(def, key_column, bound.filter.as_ref())
            && (keys.len() <= MAX_POINT_KEYS || point_reads_pay(def.storage, keys.len(), rows()))
        {
            return Ok(Scan::RowPoints { keys });
        }
    }
    Ok(pk_range(def, bound, conjuncts)?.unwrap_or(Scan::RowFull))
}

/// The most keys a [`Scan::RowPoints`] reads whatever the table's size: some microseconds
/// each, so some milliseconds in all. A longer list is read by key while that costs less
/// than the scan with the list as its filter (by the table's estimated rows).
pub const MAX_POINT_KEYS: usize = 4096;

/// The most keys a [`Scan::RowPoints`] reads at all (its keys and rows are held in memory).
const POINT_KEYS_CAP: usize = 1 << 18;

/// Whether reading `keys` rows by key costs less than scanning a table of `rows` rows with
/// the list as the filter: a point read costs about as much as the scan of 128 rows of a
/// column-primary table's column and of 32 stored rows of a row-primary table (measured
/// 2026-12-05 at 1M rows: 2.6 µs a key against 24 ns a row; 4 to 9 µs a key, more for a
/// longer list, against 370 ns a row; the factors are rounded up, towards the scan).
/// `false` without an estimate of the rows.
pub(super) fn point_reads_pay(storage: TableStorage, keys: usize, rows: Option<u64>) -> bool {
    let rows_per_key: u64 = match storage {
        TableStorage::Column => 128,
        _ => 32,
    };
    rows.is_some_and(|rows| (keys as u64).saturating_mul(rows_per_key) <= rows)
}

/// The distinct values, ascending, of the first top-level conjunct that is an `OR` of
/// equalities on `key_column` ([`equality_condition`]: `IN` lists are parsed into one);
/// `None` without one or past [`POINT_KEYS_CAP`].
pub(super) fn key_list(
    def: &TableDef,
    key_column: ColumnId,
    filter: Option<&BoundExpr>,
) -> Option<Vec<Value>> {
    let mut found = None;
    filter?.for_each_conjunct(&mut |e| {
        if found.is_none()
            && let Some((c, values)) = equality_condition(def, e)
            && c == key_column
        {
            found = Some(values);
        }
    });
    let mut keys = found?;
    keys.sort();
    keys.dedup();
    (keys.len() <= POINT_KEYS_CAP).then_some(keys)
}
