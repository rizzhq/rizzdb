//! Access-path selection and plans (Phase 6 spec, "Conjunct extraction", "Selection rules",
//! "Forced path", "Explain").

use std::fmt;
use std::fmt::Write as _;
use std::ops::Bound;

use crate::{AccessPath, BoundExpr, BoundQuery, CmpOp, Order, Query};
use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, KeyRange, Result, TableDef, TableId, TableStorage, Value,
    ValueRange,
};

use crate::cost::{BitmapCostInput, choose_bitmap_vs_scan};
use crate::logical::LogicalPlan;
use crate::reader::Reader;
use crate::rewrite::{combine_conjuncts, optimize};

/// How rows are read.
#[derive(Clone, Debug, PartialEq)]
pub enum Scan {
    /// Primary-key point lookup (a one-column key; ADR-0025: point reads of a composite key
    /// from equality on all its columns are a P3 planner concern).
    RowPoint {
        /// The key column's value.
        key: Value,
    },
    /// Point lookups of several values of a one-column primary key (an `IN` list or an `OR`
    /// of equalities on the key): the distinct keys, ascending, read as one projected batch.
    RowPoints {
        /// The key column's values: distinct, ascending; past [`MAX_POINT_KEYS`] only while
        /// reading them by key costs less than the scan.
        keys: Vec<Value>,
    },
    /// Primary-key range scan: the bounds on the leading key column, as a range of encoded
    /// keys (one-component prefixes), with an optional `ORDER BY … LIMIT` pushdown `keep`.
    RowRange {
        /// The encoded range; may be empty.
        range: KeyRange,
        /// The leading key column's intersected lower bound (for `explain`).
        lower: Bound<Value>,
        /// The leading key column's intersected upper bound (for `explain`).
        upper: Bound<Value>,
        /// Which entries the read keeps.
        keep: rizzdb_txn::IndexKeep,
    },
    /// Full row-store scan.
    RowFull,
    /// Phase 24 (ADR-0032 decision 4; replaces the one-value index lookup): the rows meeting
    /// every condition, each an equality or an `OR` of equalities on one column with a bitmap
    /// index; several indexes of the table are intersected (`Txn::bitmap_scan`).
    Bitmap {
        /// Per condition, its index position and values (OR).
        conds: Vec<BitmapCond>,
        /// The candidates' upper bound from the captured roots, when the planner asked for
        /// one (cost-based selection), for `explain`.
        estimate: Option<u64>,
    },
    /// Phase 23 (spec "Planner"): an ordered-index read of an equality prefix and at most one
    /// range on the next column, with the `ORDER BY … LIMIT` pushdown `keep`.
    OrderedIndex {
        /// The index.
        index: IndexDef,
        /// The encoded range of entries.
        range: KeyRange,
        /// The equality prefix's values (for `explain`).
        eq: Vec<Value>,
        /// The next column's lower bound (for `explain`).
        lower: Bound<Value>,
        /// The next column's upper bound (for `explain`).
        upper: Bound<Value>,
        /// Which entries the read keeps.
        keep: rizzdb_txn::IndexKeep,
    },
    /// Ordered-index read for a list of values on the leading column (`c0 IN (v1, ...)` or
    /// `OR` of equalities on `c0`), with an optional equality tail `eq_tail` on `c1..cm` and
    /// range bounds on `cm`: one index range seek per distinct leading value.
    OrderedIndexIn {
        /// The index.
        index: IndexDef,
        /// Distinct leading-column values in range-execution order.
        lead_values: Vec<Value>,
        /// Equality prefix values on `cols[1..m]` after the leading column.
        eq_tail: Vec<Value>,
        /// The next column's lower bound (for `explain`).
        lower: Bound<Value>,
        /// The next column's upper bound (for `explain`).
        upper: Bound<Value>,
        /// One encoded index-entry range per value in `lead_values`.
        ranges: Vec<KeyRange>,
        /// Per-range `ORDER BY … LIMIT` pushdown.
        keep: rizzdb_txn::IndexKeep,
        /// When `true`, `lead_values` follow the leading `ORDER BY` direction on `cols[0]` so
        /// execution stops once `keep`'s limit rows have been collected across ranges.
        stop_across_ranges: bool,
    },
    /// Phase 15: the table authority's columnar scan of the needed columns, with an optional
    /// pushdown: a conjunction of ranges, one per column, that the scan decides (the residual
    /// filter holds the rest).
    TableColumns {
        /// Pushed-down range.
        pushdown: Vec<ValueRange>,
        /// Pushed-down text predicates (`LIKE` / `NOT LIKE`).
        text_pushdown: Vec<rizzdb_core::TextFilter>,
    },
    /// Phase 31: a constant-folded empty scan (contradictory filter or `LIMIT 0`) that reads
    /// no rows from storage.
    Empty,
    /// Ungrouped `MIN`/`MAX` aggregates answered directly from the ends of the primary key or
    /// readable ordered indexes, without scanning or fetching rows.
    IndexExtremes {
        /// One source per aggregate in `query.aggs`, in output order.
        sources: Vec<ExtremeSource>,
    },
}

/// One `MIN` or `MAX` answered from the first or last live entry of the primary key or an
/// ordered index.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtremeSource {
    /// First (`!max`) or last (`max`) live primary-key entry in `range`; `slot` is the
    /// column's position in `def.primary_key`.
    Pk {
        /// Encoded primary-key range.
        range: KeyRange,
        /// `false` for `MIN`, `true` for `MAX`.
        max: bool,
        /// Position of the target column inside the decoded primary-key tuple.
        slot: usize,
    },
    /// First (`!reverse`) or last (`reverse`) live entry of ordered `index` in `range`;
    /// `slot` is the column's position in `index.ordered_columns()`.
    OrderedIndex {
        /// The ordered index.
        index: IndexDef,
        /// Encoded index-entry range (excluding NULLs on the target column).
        range: KeyRange,
        /// `false` reads from the lower end, `true` from the upper end.
        reverse: bool,
        /// Position of the target column inside the decoded index tuple.
        slot: usize,
    },
}

/// Phase 24b: one condition of a [`Scan::Bitmap`]: rows whose value at an unbanded position
/// of a bitmap index is any of `values`.
#[derive(Clone, Debug, PartialEq)]
pub struct BitmapCond {
    /// The index.
    pub index: IndexDef,
    /// Its position holding the column: unbanded, or banded for a range's bands (ADR-0044;
    /// `values` are then band numbers).
    pub position: u8,
    /// The values (OR).
    pub values: Vec<Value>,
}

impl BitmapCond {
    /// The condition's column.
    ///
    /// # Panics
    ///
    /// Panics if the index holds no bitmap position `position` (an ordered index, or a
    /// position out of range): a condition the planner builds always holds one.
    pub fn column(&self) -> ColumnId {
        self.index.bitmap_positions()[usize::from(self.position)].column
    }

    /// Whether the position is banded (`values` are band numbers, ADR-0044).
    pub fn banded(&self) -> bool {
        self.index.bitmap_positions()[usize::from(self.position)]
            .bands
            .is_some()
    }

    /// The engine's condition.
    pub fn select(&self) -> rizzdb_txn::FacetSelect {
        rizzdb_txn::FacetSelect::new(self.index.id, self.position, self.values.clone())
    }
}

/// Phase 24b: how `explain` names position `p` of `index`: the index's name for a one-column
/// unbanded index (the form before Phase 24b, so its goldens are unchanged), else
/// `name[p] column` with ` bands(n)` (its band count) at a banded position.
pub(crate) fn position_name(def: &TableDef, index: &IndexDef, p: u8) -> String {
    if index.is_plain_bitmap() {
        return index.name.clone();
    }
    let Some(position) = index.bitmap_positions().get(usize::from(p)) else {
        // A condition built by hand over a position the index does not hold (an ordered
        // index): the engine refuses it when the plan runs (Phase 30a item 8).
        return format!("{}[{p}]", index.name);
    };
    let mut out = format!(
        "{}[{p}] {}",
        index.name,
        def.columns[position.column.index()].name
    );
    if let Some(b) = &position.bands {
        let _ = write!(out, " bands({})", b.len() + 1);
    }
    out
}

impl Scan {
    /// Phase 24: a bitmap scan's request for the engine (`None` for every other scan).
    pub fn bitmap_scan(&self, table: TableId) -> Option<rizzdb_txn::BitmapScan> {
        let Self::Bitmap { conds, .. } = self else {
            return None;
        };
        Some(rizzdb_txn::BitmapScan {
            table,
            conds: conds.iter().map(BitmapCond::select).collect(),
        })
    }

    /// The access path.
    pub fn path(&self) -> AccessPath {
        match self {
            Self::RowPoint { .. }
            | Self::RowPoints { .. }
            | Self::RowRange { .. }
            | Self::RowFull
            | Self::Empty => AccessPath::Row,
            Self::Bitmap { .. } | Self::OrderedIndex { .. } | Self::OrderedIndexIn { .. } => {
                AccessPath::Index
            }
            Self::TableColumns { .. } => AccessPath::TableColumns,
            Self::IndexExtremes { sources } => {
                if sources
                    .iter()
                    .any(|s| matches!(s, ExtremeSource::OrderedIndex { .. }))
                {
                    AccessPath::Index
                } else {
                    AccessPath::Row
                }
            }
        }
    }
}

/// A planned query.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// The table.
    pub table: TableId,
    /// Its definition at the snapshot.
    pub def: TableDef,
    /// The bound query.
    pub query: BoundQuery,
    /// Columns the operators read, in batch order.
    pub needed: Vec<ColumnId>,
    /// The filter evaluated after the scan: the query's filter, without a conjunct an exact
    /// index scan already answered (Phase 7c spec, "Index scan returning a batch").
    pub residual: Option<BoundExpr>,
    /// The scan.
    pub scan: Scan,
    /// Whether the path was forced (no fallback).
    pub forced: bool,
}

/// A usable conjunct: `column op literal` with `op` not `<>` and a non-NULL literal that the
/// column's type admits, from the top-level `AND` only. A literal the column's type does not
/// admit (a decimal beyond the column's precision, which binding accepts: precision does not
/// matter to comparison, ADR-0026) cannot be a key, a key bound, an index value or a pushed-down
/// value range, so its conjunct stays residual (review of items 4–5b, finding 1).
fn usable_conjuncts(def: &TableDef, filter: Option<&BoundExpr>) -> Vec<(ColumnId, CmpOp, Value)> {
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
            let first_dir = ord[0].1;
            if !ord[..matched].iter().all(|(_, d)| *d == first_dir) {
                return None;
            }
            if tail[..matched]
                .iter()
                .any(|c| def.columns[c.index()].data_type == DataType::Float64)
            {
                return None;
            }
            Some((first_dir == Order::Desc, start..start + matched))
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
fn pk_keep_of(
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
fn push_disjuncts<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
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
fn keyset_cmp_dir(op: CmpOp, desc: bool) -> Option<(bool, bool)> {
    match op {
        CmpOp::Gt => Some((!desc, false)),
        CmpOp::Ge => Some((!desc, true)),
        CmpOp::Lt => Some((desc, false)),
        CmpOp::Le => Some((desc, true)),
        CmpOp::Eq | CmpOp::Ne => None,
    }
}

/// Checks that `col` is a non-`Float64` key column whose type admits `val`.
fn keyset_value_admitted(def: &TableDef, col: ColumnId, val: &Value) -> bool {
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
fn parse_keyset_or_branches(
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
fn extract_keyset_tuples(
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
fn pk_keyset_range(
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
fn pk_range(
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
fn row_scan(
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
fn point_reads_pay(storage: TableStorage, keys: usize, rows: Option<u64>) -> bool {
    let rows_per_key: u64 = match storage {
        TableStorage::Column => 128,
        _ => 32,
    };
    rows.is_some_and(|rows| (keys as u64).saturating_mul(rows_per_key) <= rows)
}

/// The distinct values, ascending, of the first top-level conjunct that is an `OR` of
/// equalities on `key_column` ([`equality_condition`]: `IN` lists are parsed into one);
/// `None` without one or past [`POINT_KEYS_CAP`].
fn key_list(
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

/// Phase 24 (spec "Bitmap scan", conditions): the column and values of a top-level conjunct
/// that is an equality, or an `OR` tree of equalities on one column, each with a non-NULL
/// literal its column's type admits; `None` otherwise.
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
/// holds `c` **unbanded** (spec "Query layer"; Phase 24b: a banded position never answers a
/// predicate on the raw column); never a `Float64` column: a bitmap index holds columns of
/// an index type only (`DataType::is_index_type`, the key types of ADR-0025 decision 3 and
/// ADR-0026; `IndexDef::validate` refuses a `Float64` column), so the check restates that rule.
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

/// Phase 24b: the lowest `(index id, position)` that holds `c` banded (`banded`) or unbanded.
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

/// Phase 24: the bitmap conditions of `filter`'s top-level conjuncts, in conjunct order: each
/// equality or `OR` of equalities on a column with a bitmap index.
fn bitmap_conditions(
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
fn conjunct_count(filter: Option<&BoundExpr>) -> usize {
    let mut n = 0;
    if let Some(f) = filter {
        f.for_each_conjunct(&mut |_| n += 1);
    }
    n
}

/// Phase 31 (amending ADR-0032): the automatic bitmap scan, chosen by the cost model
/// (`cost::choose_bitmap_vs_scan`) against the alternative scan (`RowScan` or
/// `TableColumnsScan`). Each condition is estimated on its own (`Reader::bitmap_estimate`, no
/// wait); a condition whose index does not cover the snapshot now is left out of the scan, so
/// its conjunct stays in the residual.
fn select_bitmap(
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
enum BitmapChoice {
    /// The bitmap scan of the covered conditions is at least as cheap.
    Bitmap(Box<Scan>),
    /// The full scan is cheaper.
    ScanCheaper,
    /// No condition has a bitmap estimate now: the cost model cannot compare.
    NoEstimate,
}

fn bitmap_choice(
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

/// Phase 24: the bitmap scan of every bitmap condition (their intersection), if there is one.
fn bitmap_scan(def: &TableDef, indexes: &[IndexDef], filter: Option<&BoundExpr>) -> Option<Scan> {
    let conds = bitmap_conditions(def, indexes, filter);
    (!conds.is_empty()).then_some(Scan::Bitmap {
        conds,
        estimate: None,
    })
}

/// Phase 23 (spec "Planner" 1–3): the ordered index read, if a readable ordered index has an
/// equality prefix `c1..cm` (`m ≥ 1`) or a range on `c1`. Choice: a unique index with every
/// column equal first, then the longest prefix, then a range, then the lowest id. The
/// `ORDER BY … LIMIT n` pushdown (`keep`) applies only if every conjunct of the filter is
/// consumed by the range (none on a `Float64` column: a conservative rule kept from Phase 23,
/// not a semantic one, since canonical `F64` equality is the index's order, ADR-0010 and ADR
/// 0029 decision 2, Phase 30a item 16), the query does not aggregate, and the `ORDER BY`
/// columns are a non-empty prefix `c(m+1)…` of the remaining columns in one direction.
///
/// # Errors
///
/// As [`KeyRange::index`]; unreachable in practice (literals are admitted by their columns).
/// Distinct, ascending non-NULL values of the first top-level `IN` or `OR`-of-equalities
/// conjunct on `col` with at least two distinct values (single-value equalities are handled by
/// `usable_conjuncts`), for non-`Float64` key types.
fn leading_in_values(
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
const MAX_BOUNDED_IN_VALUES: usize = 64;

/// Maximum `LIMIT` (including `OFFSET`) eligible for chunked early-stopping filter+limit pushdown
/// on ordered-index or primary-key scans instead of falling back to full-set `BitmapScan`
/// materialization.
const MAX_FILTER_LIMIT_PUSH: usize = 16_384;

/// `ORDER BY … LIMIT` pushdown for [`Scan::OrderedIndexIn`].
///
/// Returns `(keep, stop_across_ranges, reverse_lead)`:
/// - When `ORDER BY` starts with `cols[0]` (the `IN` column) and any trailing order keys match
///   `cols[m..]` in one index direction (skipping equality-pinned columns), `stop_across_ranges`
///   is `true` and `reverse_lead` indicates whether `lead_values` should be iterated descending.
/// - When `ORDER BY` matches `cols[m..]` after the equality tail, `keep` bounds each range
///   to the top `limit` (+ ties) rows and `SortOp` merges across ranges.
fn keep_of_in(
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
        let reverse_lead = order[0].1 == Order::Desc;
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

fn ordered_scan(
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

/// Phase 61 (ISS-0036): a range estimate below this many entries does not override the ordered
/// rule. The storage counts whole blocks (an index block holds a few hundred entries), so a
/// small read's estimate can be off by a block at each end; below this an ordered read is cheap
/// whatever the alternative.
const RANGE_ESTIMATE_MIN_ENTRIES: u64 = 4096;

/// Rows an unbounded ordered read visits, or `None` (today's rule). An equality prefix alone
/// takes the smallest bitmap estimate of its equality columns (Phase 59), else the storage's
/// range estimate; a range takes the storage's estimate of the entries in its range first
/// (Phase 61: the prefix's bitmap would count the whole prefix). A range estimate counts only
/// from [`RANGE_ESTIMATE_MIN_ENTRIES`] entries, against the table's row estimate.
fn ordered_estimate(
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
fn prefix_bitmap_estimate_in(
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

/// Phase 59 (ISS-0032): the smallest bitmap estimate of an ordered read's equality columns that
/// have a bitmap index.
fn prefix_bitmap_estimate(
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

/// Phase 59 (ISS-0032), Phase 61 (ISS-0036): an ordered read whose index bounds no work (an
/// equality prefix or a range without an `ORDER BY ... LIMIT` pushdown) visits
/// `visited.candidates` entries and fetches their rows' needed columns. The bitmap scan wins when the cost model prefers it to the full scan and it fetches no
/// more rows; otherwise the full scan wins when the cost model prefers it to fetching the
/// ordered read's rows; else the ordered read stays.
#[allow(clippy::too_many_arguments)]
fn unbounded_ordered_or_cheaper(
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
struct OrderedChoice {
    scan: Scan,
    /// The index bounds the work: a unique point read or an `ORDER BY ... LIMIT` pushdown (kept
    /// rows or a matching order with an early stop). `false` for an equality prefix or a range
    /// without one, which reads every entry in its range (Phase 61: ranges too).
    bounded: bool,
}

/// Checks whether `order` matches the columns of `index` starting at position `m`, either in
/// forward index order (`Some(false)`) or in exact reverse index order (`Some(true)`).
///
/// Each column `m + k` of `index` has its own stored direction (`ordered_desc()[m + k]`):
/// - Forward scan yields column `m + k` as `Desc` iff `idx_desc` is `true`.
/// - Reverse scan yields column `m + k` as `Desc` iff `idx_desc` is `false`.
pub(crate) fn match_ordered_direction(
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
    let forward = order
        .iter()
        .enumerate()
        .all(|(k, (_, o))| (*o == Order::Desc) == idx_desc(k));
    if forward {
        return Some(false);
    }
    let reverse = order
        .iter()
        .enumerate()
        .all(|(k, (_, o))| (*o == Order::Desc) != idx_desc(k));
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
fn match_ordered_order_pinned(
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
    let reverse = match_ordered_direction(index, m, &effective)?;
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
fn keep_of(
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
/// equal values (Phase 30a item 20), and whether it is exact: `false` for contradictory
/// conjuncts, which give the first one's range alone (an empty range has no form; the
/// residual filter answers them). `None` without a conjunct on the column.
fn column_range(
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
/// conjunct and is not Json (Phase 7b's rule), in the order of the columns' first conjuncts,
/// each folded from every usable conjunct on its column ([`column_range`]).
fn pushdown_of(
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

fn as_text_like(def: &TableDef, e: &BoundExpr) -> Option<rizzdb_core::TextFilter> {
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

fn text_pushdown_of(def: &TableDef, filter: Option<&BoundExpr>) -> Vec<rizzdb_core::TextFilter> {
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

/// Phase 15: the table-columns scan with its pushdown on any table column.
fn table_columns_scan(def: &TableDef, filter: Option<&BoundExpr>) -> Scan {
    // Phase 16: live slots only (a dropped slot is never bound).
    let all: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    Scan::TableColumns {
        pushdown: pushdown_of(def, &all, &scan_conjuncts(def, filter)),
        text_pushdown: text_pushdown_of(def, filter),
    }
}

/// The conjuncts a table-columns scan's ranges fold: the usable ones and, for each top-level
/// list of values, the bounds from its least to its greatest value (the scan skips what
/// lies outside; the list itself stays in the residual filter).
fn scan_conjuncts(def: &TableDef, filter: Option<&BoundExpr>) -> Vec<(ColumnId, CmpOp, Value)> {
    let mut out = usable_conjuncts(def, filter);
    if let Some(filter) = filter {
        filter.for_each_conjunct(&mut |e| {
            if let BoundExpr::InList(list) = e
                && let (Some(least), Some(greatest)) = (list.values().first(), list.values().last())
            {
                out.push((list.column(), CmpOp::Ge, least.clone()));
                out.push((list.column(), CmpOp::Le, greatest.clone()));
            }
        });
    }
    out
}

/// Phase 15: the full scan of `def` when nothing narrower answers: the table-columns scan of a
/// table whose storage has a columnar cursor (column-primary, and row-primary LSM, whose
/// cursor decodes the read columns of each stored row), the row scan otherwise (one place
/// for the rule).
fn full_scan(def: &TableDef, filter: Option<&BoundExpr>) -> Option<Scan> {
    (def.storage != TableStorage::Reference).then(|| table_columns_scan(def, filter))
}

/// Fast-path check for a single-conjunct primary-key point lookup (`pk = literal`, non-NULL,
/// admitted by the column type). Avoids `LogicalPlan` construction, rewrites and `indexes_of`.
fn fast_pk_point(def: &TableDef, filter: Option<&BoundExpr>) -> Option<Value> {
    let [pk] = def.primary_key[..] else {
        return None;
    };
    let (col, op, val) = filter?.as_column_cmp()?;
    if col == pk && op == CmpOp::Eq && def.columns[pk.index()].data_type.admits(val) {
        Some(val.clone())
    } else {
        None
    }
}

/// Plans a query via the logical plan and rewrite pipeline (with a fast path for simple
/// primary-key point lookups), then cost-based physical access-path selection.
pub fn plan(reader: &impl Reader, query: &Query) -> Result<Plan> {
    let table = reader.table_id(&query.table)?;
    let def = reader.table_def(table)?;
    let bound = query.bind(&def)?;
    if query.force.is_none()
        && bound.limit != Some(0)
        && let Some(key) = fast_pk_point(&def, bound.filter.as_ref())
    {
        let needed = bound.needed_columns_with_filter(None);
        return Ok(Plan {
            table,
            def,
            query: bound,
            needed,
            residual: None,
            scan: Scan::RowPoint { key },
            forced: false,
        });
    }
    let logical = optimize(LogicalPlan::from_bound(
        table,
        def.clone(),
        &bound,
        query.force,
    ));
    plan_from_optimized(reader, table, def, bound, &logical, query.force)
}

/// Plans an already-built [`LogicalPlan`] into a physical [`Plan`].
///
/// # Errors
///
/// Returns [`Error::Unsupported`] for [`LogicalPlan::Join`] (until hash join execution lands)
/// or a standalone [`LogicalPlan::Empty`] with no base table.
pub fn plan_logical(reader: &impl Reader, logical: &LogicalPlan) -> Result<Plan> {
    let optimized = optimize(logical.clone());
    let mut node = &optimized;
    let mut limit = None;
    let mut order_by = Vec::new();
    let mut select = Vec::new();
    let mut group_by = Vec::new();
    let mut aggs = Vec::new();
    let mut output = optimized.schema();
    let mut filters = Vec::new();

    loop {
        match node {
            LogicalPlan::Limit { count, input } => {
                limit = Some(*count);
                node = input;
            }
            LogicalPlan::Sort { keys, input } => {
                order_by.clone_from(keys);
                node = input;
            }
            LogicalPlan::Aggregate {
                group_by: gb,
                aggs: ag,
                schema,
                input,
            } => {
                if !filters.is_empty() {
                    return Err(Error::Unsupported {
                        message: "post-aggregate filter (HAVING) requires execute_logical"
                            .to_owned(),
                    });
                }
                if !select.is_empty() {
                    return Err(Error::Unsupported {
                        message: "post-aggregate projection requires execute_logical".to_owned(),
                    });
                }
                group_by.clone_from(gb);
                aggs.clone_from(ag);
                output.clone_from(schema);
                node = input;
            }
            LogicalPlan::Project {
                columns,
                schema,
                input,
            } => {
                select.clone_from(columns);
                output.clone_from(schema);
                node = input;
            }
            LogicalPlan::Filter { predicate, input } => {
                filters.push(predicate.clone());
                node = input;
            }
            LogicalPlan::TableScan {
                table,
                def,
                filters: scan_filters,
                force,
                ..
            } => {
                let mut all_filters = scan_filters.clone();
                all_filters.extend(filters);
                let bound = BoundQuery {
                    filter: combine_conjuncts(all_filters),
                    select: if select.is_empty() && group_by.is_empty() && aggs.is_empty() {
                        def.live_columns().map(|(c, _)| c).collect()
                    } else {
                        select
                    },
                    group_by,
                    aggs,
                    order_by,
                    limit,
                    output,
                };
                return plan_bound(reader, *table, def.clone(), bound, *force);
            }
            LogicalPlan::Join { .. } => {
                return Err(Error::Unsupported {
                    message: "join execution is not implemented yet".to_owned(),
                });
            }
            LogicalPlan::Empty { .. } => {
                return Err(Error::Unsupported {
                    message: "cannot execute standalone Empty logical plan without a base table"
                        .to_owned(),
                });
            }
        }
    }
}

/// Lowers an optimized single-table [`LogicalPlan`] (derived from `bound`) into a physical
/// [`Plan`], handling constant-folded `Empty` subtrees without touching storage.
fn plan_from_optimized(
    reader: &impl Reader,
    table: TableId,
    def: TableDef,
    mut bound: BoundQuery,
    logical: &LogicalPlan,
    force: Option<AccessPath>,
) -> Result<Plan> {
    if is_empty_logical(logical) {
        bound.filter = None;
        let needed = bound.needed_columns_with_filter(None);
        return Ok(Plan {
            table,
            def,
            query: bound,
            needed,
            residual: None,
            scan: Scan::Empty,
            forced: force.is_some(),
        });
    }
    let mut filters = Vec::new();
    collect_logical_filters(logical, &mut filters);
    bound.filter = combine_conjuncts(filters);
    plan_bound(reader, table, def, bound, force)
}

fn is_empty_logical(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Empty { .. } => true,
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. } => is_empty_logical(input),
        LogicalPlan::TableScan { .. } | LogicalPlan::Join { .. } => false,
    }
}

fn collect_logical_filters(plan: &LogicalPlan, out: &mut Vec<BoundExpr>) {
    match plan {
        LogicalPlan::TableScan { filters, .. } => out.extend(filters.iter().cloned()),
        LogicalPlan::Filter { predicate, input } => {
            collect_logical_filters(input, out);
            out.push(predicate.clone());
        }
        LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. } => collect_logical_filters(input, out),
        LogicalPlan::Join { .. } | LogicalPlan::Empty { .. } => {}
    }
}

/// Result of matching every filter conjunct against an ordered column sequence `cols[..=slot]`.
enum PrefixMatch {
    /// Every conjunct matched; `eq` holds the equality values for `cols[..slot]` and
    /// `(lower, upper)` hold the intersected bounds on `cols[slot]`.
    Matched {
        eq: Vec<Value>,
        lower: Bound<Value>,
        upper: Bound<Value>,
    },
    /// Two equality conjuncts on the same prefix column disagree: the filter is contradictory.
    Contradictory,
}

/// Checks whether every conjunct in `conjuncts` is answered exactly by an equality prefix on
/// `cols[..slot]` and optional bounds on `cols[slot]`.
fn match_extreme_prefix(
    cols: &[ColumnId],
    slot: usize,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Option<PrefixMatch> {
    let target = cols[slot];
    let mut eq_slots: Vec<Option<Value>> = vec![None; slot];
    let mut lower = Bound::Unbounded;
    let mut upper = Bound::Unbounded;
    for (c, op, v) in conjuncts {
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
        } else {
            let pos = cols[..slot].iter().position(|x| x == c)?;
            if *op != CmpOp::Eq {
                return None;
            }
            match &eq_slots[pos] {
                None => eq_slots[pos] = Some(v.clone()),
                Some(prev) if prev == v => {}
                Some(_) => return Some(PrefixMatch::Contradictory),
            }
        }
    }
    let eq: Option<Vec<Value>> = eq_slots.into_iter().collect();
    Some(PrefixMatch::Matched {
        eq: eq?,
        lower,
        upper,
    })
}

fn empty_key_range() -> KeyRange {
    let k = rizzdb_core::Key::from_bytes(&[]);
    KeyRange {
        lower: Bound::Excluded(k.clone()),
        upper: Bound::Excluded(k),
    }
}

/// Builds a primary-key [`ExtremeSource`] for `col` if the primary key orders `col` after an
/// equality prefix that absorbs every filter conjunct.
fn pk_extreme_source(
    def: &TableDef,
    col: ColumnId,
    is_max: bool,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Result<Option<ExtremeSource>> {
    let Some(slot) = def.primary_key.iter().position(|&c| c == col) else {
        return Ok(None);
    };
    let Some(matched) = match_extreme_prefix(&def.primary_key, slot, conjuncts) else {
        return Ok(None);
    };
    let range = match matched {
        PrefixMatch::Contradictory => empty_key_range(),
        PrefixMatch::Matched { eq, lower, upper } => {
            if slot == 0 && matches!(lower, Bound::Unbounded) && matches!(upper, Bound::Unbounded) {
                KeyRange::all()
            } else {
                let mut lo_buf = Vec::new();
                let lo = match &lower {
                    Bound::Unbounded if slot == 0 => Bound::Unbounded,
                    Bound::Unbounded => Bound::Included(eq.as_slice()),
                    Bound::Included(v) => {
                        lo_buf.extend_from_slice(&eq);
                        lo_buf.push(v.clone());
                        Bound::Included(lo_buf.as_slice())
                    }
                    Bound::Excluded(v) => {
                        lo_buf.extend_from_slice(&eq);
                        lo_buf.push(v.clone());
                        Bound::Excluded(lo_buf.as_slice())
                    }
                };
                let mut hi_buf = Vec::new();
                let hi = match &upper {
                    Bound::Unbounded if slot == 0 => Bound::Unbounded,
                    Bound::Unbounded => Bound::Included(eq.as_slice()),
                    Bound::Included(v) => {
                        hi_buf.extend_from_slice(&eq);
                        hi_buf.push(v.clone());
                        Bound::Included(hi_buf.as_slice())
                    }
                    Bound::Excluded(v) => {
                        hi_buf.extend_from_slice(&eq);
                        hi_buf.push(v.clone());
                        Bound::Excluded(hi_buf.as_slice())
                    }
                };
                KeyRange::from_values(def, lo, hi)?
            }
        }
    };
    Ok(Some(ExtremeSource::Pk {
        range,
        max: is_max,
        slot,
    }))
}

/// Builds an ordered-index [`ExtremeSource`] for `col` from the lowest-id readable ordered
/// index that orders `col` after an equality prefix absorbing every filter conjunct.
fn ordered_extreme_source(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    col: ColumnId,
    is_max: bool,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Result<Option<ExtremeSource>> {
    let mut best: Option<(u32, ExtremeSource)> = None;
    for index in indexes
        .iter()
        .filter(|i| i.is_ordered() && reader.index_readable(i.id))
    {
        let cols = index.ordered_columns();
        let Some(slot) = cols.iter().position(|&c| c == col) else {
            continue;
        };
        let Some(matched) = match_extreme_prefix(cols, slot, conjuncts) else {
            continue;
        };
        let index_cols = index.ordered_index_columns(def);
        let range = match matched {
            PrefixMatch::Contradictory => empty_key_range(),
            PrefixMatch::Matched { eq, lower, upper } => {
                KeyRange::index(&index_cols, &eq, lower.as_ref(), upper.as_ref())?
            }
        };
        let reverse = is_max ^ index_cols[slot].desc;
        let id = index.id.get();
        if best.as_ref().is_none_or(|(b, _)| id < *b) {
            best = Some((
                id,
                ExtremeSource::OrderedIndex {
                    index: index.clone(),
                    range,
                    reverse,
                    slot,
                },
            ));
        }
    }
    Ok(best.map(|(_, src)| src))
}

/// Matches ungrouped `MIN`/`MAX` queries whose every aggregate can be answered from the first
/// or last live entry of the primary key or a readable ordered index, with zero residual filter.
fn index_extremes_scan(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    bound: &BoundQuery,
) -> Result<Option<Scan>> {
    if !reader.supports_index_extremes(table)
        || !bound.group_by.is_empty()
        || bound.aggs.is_empty()
        || bound.limit == Some(0)
    {
        return Ok(None);
    }
    let mut raw_conjuncts: Vec<(ColumnId, CmpOp, Value)> = Vec::new();
    let mut all_exact = true;
    if let Some(filter) = bound.filter.as_ref() {
        filter.for_each_conjunct(&mut |e| {
            if let Some((c, op, v)) = e.as_column_cmp()
                && op != CmpOp::Ne
                && let Some(cd) = def.columns.get(c.index())
                && cd.data_type.is_key_type()
                && cd.data_type != DataType::Float64
                && cd.data_type.admits(v)
            {
                raw_conjuncts.push((c, op, v.clone()));
            } else {
                all_exact = false;
            }
        });
    }
    if !all_exact {
        return Ok(None);
    }
    let mut indexes: Option<Vec<IndexDef>> = None;
    let mut sources = Vec::with_capacity(bound.aggs.len());
    for agg in &bound.aggs {
        let is_max = match agg.func {
            crate::AggFunc::Min => false,
            crate::AggFunc::Max => true,
            _ => return Ok(None),
        };
        let Some(col) = agg.column else {
            return Ok(None);
        };
        let dt = def.columns[col.index()].data_type;
        if !dt.is_key_type() || dt == DataType::Float64 {
            return Ok(None);
        }
        if let Some(src) = pk_extreme_source(def, col, is_max, &raw_conjuncts)? {
            sources.push(src);
            continue;
        }
        let idxs = indexes.get_or_insert_with(|| reader.indexes_of(table));
        if let Some(src) = ordered_extreme_source(reader, def, idxs, col, is_max, &raw_conjuncts)? {
            sources.push(src);
            continue;
        }
        return Ok(None);
    }
    Ok(Some(Scan::IndexExtremes { sources }))
}

/// Returns a primary-key `RowRange` scan for chunked early-stopping filter+limit pushdown
/// (`scan_range_filter_limit`) when `bound` is a non-aggregate `ORDER BY <pk> ... LIMIT` query
/// whose bitmap-indexed filter is dense enough that walking the key tree with a bitmap prefilter
/// beats materializing the full bitmap candidate set or scanning the whole table.
fn pk_filter_limit_scan(
    reader: &impl Reader,
    table: TableId,
    def: &TableDef,
    indexes: &[IndexDef],
    bound: &BoundQuery,
    existing_row: &Scan,
) -> Option<Scan> {
    if bound.is_aggregate() || bound.order_by.is_empty() {
        return None;
    }
    let n = bound.limit?;
    if n == 0 || n > MAX_FILTER_LIMIT_PUSH {
        return None;
    }
    let (range, lower, upper) = match existing_row {
        Scan::RowRange {
            range,
            lower,
            upper,
            ..
        } => (range.clone(), lower.clone(), upper.clone()),
        _ => (KeyRange::all(), Bound::Unbounded, Bound::Unbounded),
    };
    let order: Vec<(ColumnId, Order)> = bound
        .order_by
        .iter()
        .map(|(p, o)| (bound.select[*p], *o))
        .collect();
    match_pk_order(def, &lower, &upper, &order)?;

    // Estimate filtered candidate count from covered bitmap conditions so we only walk the key
    // tree when the filter is dense enough to stop early (sparse filters stay on `BitmapScan`).
    let conds = bitmap_conditions(def, indexes, bound.filter.as_ref());
    if conds.is_empty() {
        return None;
    }
    let mut covered = Vec::new();
    let mut min_est: Option<rizzdb_txn::Estimate> = None;
    for cond in conds {
        let one = rizzdb_txn::BitmapScan {
            table,
            conds: vec![cond.select()],
        };
        if let Some(e) = reader.bitmap_estimate(&one) {
            min_est = Some(match min_est {
                None => e,
                Some(b) => rizzdb_txn::Estimate {
                    candidates: b.candidates.min(e.candidates),
                    rows: b.rows.min(e.rows),
                },
            });
            covered.push(cond);
        }
    }
    let est = if covered.len() > 1 {
        let combined = rizzdb_txn::BitmapScan {
            table,
            conds: covered.iter().map(BitmapCond::select).collect(),
        };
        reader.bitmap_estimate(&combined).or(min_est)?
    } else {
        min_est?
    };
    let n64 = n as u64;
    if est.candidates == 0 || n64 >= est.candidates {
        return None;
    }
    // Expected key-tree entries visited before collecting `n` matches:
    // `expected_walk = n * rows / candidates`. Prefer key-tree early-stop over full bitmap
    // materialization when `expected_walk <= candidates * 8`, i.e. `n * rows <= 8 * candidates^2`.
    let lhs = u128::from(n64).saturating_mul(u128::from(est.rows));
    let c = u128::from(est.candidates);
    let rhs = c.saturating_mul(c).saturating_mul(8);
    if lhs > rhs {
        return None;
    }
    Some(Scan::RowRange {
        range,
        lower,
        upper,
        keep: rizzdb_txn::IndexKeep::All,
    })
}

/// Physical access-path selection over a bound single-table query. Fetches `Reader::indexes_of`
/// lazily only when primary-key rules do not already decide the scan.
pub(crate) fn plan_bound(
    reader: &impl Reader,
    table: TableId,
    def: TableDef,
    bound: BoundQuery,
    force: Option<AccessPath>,
) -> Result<Plan> {
    let conjuncts = usable_conjuncts(&def, bound.filter.as_ref());
    let unavailable = |path| Error::AccessPathUnavailable { path };
    let rows = || reader.table_rows_estimate(table);
    let scan = match force {
        Some(AccessPath::Row) => row_scan(&def, &bound, &conjuncts, &rows)?,
        Some(AccessPath::Index) => {
            let indexes = reader.indexes_of(table);
            match bitmap_scan(&def, &indexes, bound.filter.as_ref()) {
                Some(scan) => scan,
                None => ordered_scan(reader, &def, &indexes, &bound, &conjuncts)?
                    .map(|o| o.scan)
                    .ok_or_else(|| unavailable(AccessPath::Index))?,
            }
        }
        Some(AccessPath::TableColumns) => table_columns_scan(&def, bound.filter.as_ref()),
        None => {
            if let Some(extremes) = index_extremes_scan(reader, table, &def, &bound)? {
                extremes
            } else {
                match row_scan(&def, &bound, &conjuncts, &rows)? {
                    point @ (Scan::RowPoint { .. } | Scan::RowPoints { .. }) => point,
                    // A bounded primary-key ORDER BY … LIMIT pushdown (`keep != All`) wins on
                    // both row-primary and column-primary tables; on column-primary tables, any
                    // key range also stays a key-tree seek.
                    Scan::RowRange {
                        range,
                        lower,
                        upper,
                        keep,
                    } if !matches!(keep, rizzdb_txn::IndexKeep::All)
                        || def.storage == TableStorage::Column =>
                    {
                        Scan::RowRange {
                            range,
                            lower,
                            upper,
                            keep,
                        }
                    }
                    // Ordered-index rule keeps priority when the index bounds the work, and captures no
                    // bitmap root; then the bitmap scan if the cost model prefers it to the full-scan
                    // alternative. An equality prefix alone (no range, no ORDER BY ... LIMIT pushdown)
                    // reads every matching row one index entry at a time: when the cost model can
                    // estimate the conditions, it competes like any other path (2026-12-02:
                    // `COUNT(*) WHERE category_id = 1` over 190k of 1M rows took 3.7 s through the
                    // ordered index, 4 ms through the bitmap).
                    row => {
                        let indexes = reader.indexes_of(table);
                        // A key range (of a row-primary table here) reads less than the full scan.
                        let alternative = || match &row {
                            Scan::RowRange { .. } => row.clone(),
                            _ => full_scan(&def, bound.filter.as_ref()).unwrap_or(row.clone()),
                        };
                        let pk_filter_limit =
                            || pk_filter_limit_scan(reader, table, &def, &indexes, &bound, &row);
                        match ordered_scan(reader, &def, &indexes, &bound, &conjuncts)? {
                            Some(ordered) if ordered.bounded => {
                                if let Scan::OrderedIndex {
                                    index,
                                    eq,
                                    keep: rizzdb_txn::IndexKeep::All,
                                    ..
                                } = &ordered.scan
                                    && !(index.is_unique()
                                        && eq.len() == index.ordered_columns().len())
                                    && let Some(n) = bound.limit
                                    && let BitmapChoice::Bitmap(bitmap) =
                                        bitmap_choice(reader, table, &def, &indexes, &bound)
                                    && let Scan::Bitmap {
                                        estimate: Some(cands),
                                        ..
                                    } = bitmap.as_ref()
                                    && *cands <= n as u64
                                {
                                    *bitmap
                                } else {
                                    ordered.scan
                                }
                            }
                            Some(ordered) => {
                                if let Some(pk_scan) = pk_filter_limit() {
                                    pk_scan
                                } else {
                                    match ordered_estimate(
                                        reader,
                                        table,
                                        &def,
                                        &indexes,
                                        &ordered.scan,
                                    ) {
                                        // The index's own rows cannot be estimated: today's rule.
                                        None => ordered.scan,
                                        Some(visited) => {
                                            let alternative = alternative();
                                            unbounded_ordered_or_cheaper(
                                                reader,
                                                table,
                                                &def,
                                                &indexes,
                                                &bound,
                                                ordered.scan,
                                                visited,
                                                alternative,
                                            )
                                        }
                                    }
                                }
                            }
                            None => {
                                if let Some(pk_scan) = pk_filter_limit() {
                                    pk_scan
                                } else {
                                    let alternative = alternative();
                                    select_bitmap(reader, table, &def, &indexes, &bound)
                                        .unwrap_or(alternative)
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    let residual = residual(&def, bound.filter.as_ref(), &scan);
    let needed = bound.needed_columns_with_filter(residual.as_ref());
    Ok(Plan {
        table,
        def,
        query: bound,
        needed,
        residual,
        scan,
        forced: force.is_some(),
    })
}

/// The filter left after a bitmap scan with `conds`: drops conjuncts answered exactly by
/// `conds` (ADR-0025 key types only).
fn residual_for_bitmap(
    def: &TableDef,
    filter: Option<&BoundExpr>,
    conds: &[BitmapCond],
) -> Option<BoundExpr> {
    let filter = filter?;
    // The key types (ADR-0025 decision 3), the only types a bitmap index holds
    // (`is_index_type`): no condition is on a `Float64` or `Json` column.
    let exact = |c: ColumnId| def.columns[c.index()].data_type.is_key_type();
    let mut kept = Vec::new();
    filter.for_each_conjunct(&mut |e| {
        let answered = equality_condition(def, e).is_some_and(|(c, values)| {
            exact(c)
                && conds
                    .iter()
                    .any(|cond| cond.column() == c && cond.values == values)
        });
        if !answered {
            kept.push(e.clone());
        }
    });
    combine_conjuncts(kept)
}

/// The filter left after `scan`:
/// - `Scan::Bitmap`: drops conjuncts answered exactly by the bitmap conditions (Phase 7c, ADR-0032).
/// - `Scan::RowPoint`: drops `pk = key` (Phase 32).
/// - `Scan::RowPoints`: drops the conjuncts that are exactly the list of keys.
/// - `Scan::OrderedIndex`: drops exact equality-prefix conjuncts and exact range conjuncts on
///   the next column for non-`Float64` key types (Phase 32).
/// - `Scan::TableColumns`: drops the usable conjuncts on a column whose pushed range is the
///   fold of them all (the scan keeps exactly the rows inside every range, in the order of
///   values the comparison uses; contradictory conjuncts stay).
fn residual(def: &TableDef, filter: Option<&BoundExpr>, scan: &Scan) -> Option<BoundExpr> {
    let filter = filter?;
    match scan {
        Scan::IndexExtremes { .. } => None,
        Scan::Bitmap { conds, .. } => residual_for_bitmap(def, Some(filter), conds),
        Scan::RowPoint { key } => {
            let [pk] = def.primary_key[..] else {
                return Some(filter.clone());
            };
            let mut kept = Vec::new();
            filter.for_each_conjunct(&mut |e| {
                let answered = matches!(
                    e.as_column_cmp(),
                    Some((c, CmpOp::Eq, v)) if c == pk && v == key
                );
                if !answered {
                    kept.push(e.clone());
                }
            });
            combine_conjuncts(kept)
        }
        Scan::RowPoints { keys } => {
            let [pk] = def.primary_key[..] else {
                return Some(filter.clone());
            };
            let mut kept = Vec::new();
            filter.for_each_conjunct(&mut |e| {
                let answered = equality_condition(def, e).is_some_and(|(c, mut values)| {
                    values.sort();
                    values.dedup();
                    c == pk && values == *keys
                });
                if !answered {
                    kept.push(e.clone());
                }
            });
            combine_conjuncts(kept)
        }
        Scan::RowRange { .. } => {
            let Some(&pk) = def.primary_key.first() else {
                return Some(filter.clone());
            };
            let dt = def.columns[pk.index()].data_type;
            if !dt.is_key_type() || dt == DataType::Float64 {
                return Some(filter.clone());
            }
            let mut kept = Vec::new();
            filter.for_each_conjunct(&mut |e| {
                let answered = e
                    .as_column_cmp()
                    .is_some_and(|(c, op, v)| c == pk && op != CmpOp::Ne && dt.admits(v));
                if !answered {
                    kept.push(e.clone());
                }
            });
            combine_conjuncts(kept)
        }
        Scan::OrderedIndex {
            index,
            eq,
            lower,
            upper,
            ..
        } => {
            let cols = index.ordered_columns();
            let m = eq.len();
            let ranged = !matches!(lower, Bound::Unbounded) || !matches!(upper, Bound::Unbounded);
            let exact = |c: ColumnId| {
                let dt = def.columns[c.index()].data_type;
                dt.is_key_type() && dt != DataType::Float64
            };
            let mut kept = Vec::new();
            filter.for_each_conjunct(&mut |e| {
                let answered = e.as_column_cmp().is_some_and(|(c, op, v)| {
                    if !exact(c) || !def.columns[c.index()].data_type.admits(v) {
                        return false;
                    }
                    match cols.iter().position(|x| *x == c) {
                        Some(p) if p < m => op == CmpOp::Eq && v == &eq[p],
                        Some(p) if p == m && ranged => {
                            matches!(op, CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le)
                        }
                        _ => false,
                    }
                });
                if !answered {
                    kept.push(e.clone());
                }
            });
            combine_conjuncts(kept)
        }
        Scan::OrderedIndexIn {
            index,
            lead_values,
            eq_tail,
            lower,
            upper,
            ..
        } => {
            let cols = index.ordered_columns();
            let m = 1 + eq_tail.len();
            let ranged = !matches!(lower, Bound::Unbounded) || !matches!(upper, Bound::Unbounded);
            let mut sorted_lead = lead_values.clone();
            sorted_lead.sort();
            let exact = |c: ColumnId| {
                let dt = def.columns[c.index()].data_type;
                dt.is_key_type() && dt != DataType::Float64
            };
            let mut kept = Vec::new();
            filter.for_each_conjunct(&mut |e| {
                let lead_answered = equality_condition(def, e).is_some_and(|(c, mut values)| {
                    if !exact(c) || c != cols[0] {
                        return false;
                    }
                    values.sort();
                    values.dedup();
                    values == sorted_lead
                });
                let tail_answered = !lead_answered
                    && e.as_column_cmp().is_some_and(|(c, op, v)| {
                        if !exact(c) || !def.columns[c.index()].data_type.admits(v) {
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
                if !lead_answered && !tail_answered {
                    kept.push(e.clone());
                }
            });
            combine_conjuncts(kept)
        }
        Scan::TableColumns {
            pushdown,
            text_pushdown,
        } => {
            let conjuncts = scan_conjuncts(def, Some(filter));
            let decided = |c: ColumnId| {
                pushdown.iter().any(|r| {
                    r.column == c
                        && column_range(&conjuncts, c)
                            .is_some_and(|(range, exact)| exact && range == *r)
                })
            };
            let mut kept = Vec::new();
            filter.for_each_conjunct(&mut |e| {
                let answered = e.as_column_cmp().is_some_and(|(c, op, v)| {
                    op != CmpOp::Ne
                        && def
                            .columns
                            .get(c.index())
                            .is_some_and(|d| d.data_type.admits(v))
                        && decided(c)
                }) || as_text_like(def, e)
                    .is_some_and(|tf| text_pushdown.contains(&tf));
                if !answered {
                    kept.push(e.clone());
                }
            });
            combine_conjuncts(kept)
        }
        _ => Some(filter.clone()),
    }
}

impl Plan {
    /// The same plan on the row store (the automatic fallback).
    ///
    /// # Errors
    ///
    /// As the planner's key range (unreachable in practice: the plan's literals were admitted
    /// by their columns when it was built).
    pub fn on_rows(&self) -> Result<Self> {
        let conjuncts = usable_conjuncts(&self.def, self.query.filter.as_ref());
        // Phase 15: a column-primary table falls back to its table-columns scan unless the key
        // answers (a point or a range).
        let scan = match row_scan(&self.def, &self.query, &conjuncts, &|| None)? {
            Scan::RowFull => {
                full_scan(&self.def, self.query.filter.as_ref()).unwrap_or(Scan::RowFull)
            }
            scan => scan,
        };
        Ok(Self {
            scan,
            needed: self.query.needed_columns(),
            residual: self.query.filter.clone(),
            ..self.clone()
        })
    }

    fn column_name(&self, c: ColumnId) -> &str {
        &self.def.columns[c.index()].name
    }

    fn expr(&self, e: &BoundExpr) -> String {
        expr_text(&self.def, e)
    }

    fn bound(b: &Bound<Value>, lower: bool) -> String {
        match (b, lower) {
            (Bound::Unbounded, true) => "(-∞".to_owned(),
            (Bound::Unbounded, false) => "+∞)".to_owned(),
            (Bound::Included(v), true) => format!("[{}", literal(v)),
            (Bound::Excluded(v), true) => format!("({}", literal(v)),
            (Bound::Included(v), false) => format!("{}]", literal(v)),
            (Bound::Excluded(v), false) => format!("{})", literal(v)),
        }
    }
}

pub(crate) fn literal(v: &Value) -> String {
    v.literal_text()
}

/// A bound expression as `explain` prints it, with `def`'s column names.
pub(crate) fn expr_text(def: &TableDef, e: &BoundExpr) -> String {
    let x = |e: &BoundExpr| expr_text(def, e);
    match e {
        BoundExpr::Column(c, _) => def.columns[c.index()].name.clone(),
        BoundExpr::Literal(v) => literal(v),
        BoundExpr::Cmp(op, a, b) => format!("({} {} {})", x(a), op.symbol(), x(b)),
        BoundExpr::And(a, b) => format!("({} AND {})", x(a), x(b)),
        BoundExpr::Or(a, b) => format!("({} OR {})", x(a), x(b)),
        BoundExpr::Not(a) => format!("(NOT {})", x(a)),
        BoundExpr::IsNull(a) => format!("({} IS NULL)", x(a)),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let op = if *negated { "NOT LIKE" } else { "LIKE" };
            format!("({} {op} {})", x(expr), x(pattern))
        }
        BoundExpr::InList(list) => {
            let shown = crate::ast::InList::SHOWN;
            let mut items: Vec<String> = list.values().iter().take(shown).map(literal).collect();
            if list.has_null() {
                items.push("NULL".to_owned());
            }
            if list.values().len() > shown {
                items.push(format!("... {} values", list.values().len()));
            }
            format!(
                "({} IN ({}))",
                def.columns[list.column().index()].name,
                items.join(", ")
            )
        }
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines = Vec::new();
        let q = &self.query;
        if let Some(n) = q.limit {
            lines.push(format!("Limit {n}"));
        }
        if !q.order_by.is_empty() {
            let keys: Vec<String> = q
                .order_by
                .iter()
                .map(|(i, o)| {
                    let dir = if *o == Order::Desc { "desc" } else { "asc" };
                    format!("{} {dir}", q.output[*i].0)
                })
                .collect();
            lines.push(format!("Sort [{}]", keys.join(", ")));
        }
        if q.is_aggregate() {
            let groups: Vec<&str> = q.group_by.iter().map(|c| self.column_name(*c)).collect();
            let aggs: Vec<&str> = q.output[q.group_by.len()..]
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            lines.push(format!(
                "HashAggregate group=[{}] aggs=[{}]",
                groups.join(", "),
                aggs.join(", ")
            ));
        } else {
            let cols: Vec<&str> = q.output.iter().map(|(n, _)| n.as_str()).collect();
            lines.push(format!("Project [{}]", cols.join(", ")));
        }
        // The filter that runs after the scan (an exact index scan answers its conjunct).
        if let Some(filter) = &self.residual {
            lines.push(format!("Filter {}", self.expr(filter)));
        }
        let table = &self.def.name;
        lines.push(match &self.scan {
            Scan::RowPoint { key } => format!("RowPointLookup {table} key={}", literal(key)),
            Scan::RowPoints { keys } => {
                let shown: Vec<String> = keys.iter().take(8).map(literal).collect();
                let more = match keys.len().saturating_sub(8) {
                    0 => String::new(),
                    n => format!(", ... {n} more"),
                };
                format!("RowPointLookup {table} keys=[{}{more}]", shown.join(", "))
            }
            Scan::RowRange {
                lower, upper, keep, ..
            } => {
                let keep_part = match keep {
                    rizzdb_txn::IndexKeep::All => String::new(),
                    rizzdb_txn::IndexKeep::First { n, .. } => format!(", keep=first({n})"),
                    rizzdb_txn::IndexKeep::Last { n, .. } => format!(", keep=last({n})"),
                };
                format!(
                    "RowRangeScan {table} range={}, {}{keep_part}",
                    Self::bound(lower, true),
                    Self::bound(upper, false),
                )
            }
            Scan::RowFull => format!("RowScan {table}"),
            Scan::Bitmap { conds, estimate } => {
                let conds: Vec<String> = conds
                    .iter()
                    .map(|cond| {
                        let values: Vec<String> = cond.values.iter().map(literal).collect();
                        format!(
                            "{} in ({})",
                            position_name(&self.def, &cond.index, cond.position),
                            values.join(", ")
                        )
                    })
                    .collect();
                let estimate = estimate.map_or(String::new(), |n| format!(" est={n}"));
                format!("BitmapScan {}{estimate}", conds.join(" ∧ "))
            }
            Scan::OrderedIndex {
                index,
                eq,
                lower,
                upper,
                keep,
                ..
            } => {
                let eq: Vec<String> = eq.iter().map(literal).collect();
                let keep = match keep {
                    rizzdb_txn::IndexKeep::All => "all".to_owned(),
                    rizzdb_txn::IndexKeep::First { n, .. } => format!("first({n})"),
                    rizzdb_txn::IndexKeep::Last { n, .. } => format!("last({n})"),
                };
                format!(
                    "OrderedIndex {} eq=({}) range={}, {} keep={keep}",
                    index.name,
                    eq.join(", "),
                    Self::bound(lower, true),
                    Self::bound(upper, false)
                )
            }
            Scan::OrderedIndexIn {
                index,
                lead_values,
                eq_tail,
                lower,
                upper,
                keep,
                ..
            } => {
                let shown: Vec<String> = lead_values.iter().take(8).map(literal).collect();
                let more = match lead_values.len().saturating_sub(8) {
                    0 => String::new(),
                    n => format!(", ... {n} more"),
                };
                let eq_tail: Vec<String> = eq_tail.iter().map(literal).collect();
                let keep = match keep {
                    rizzdb_txn::IndexKeep::All => "all".to_owned(),
                    rizzdb_txn::IndexKeep::First { n, .. } => format!("first({n})"),
                    rizzdb_txn::IndexKeep::Last { n, .. } => format!("last({n})"),
                };
                format!(
                    "OrderedIndexIn {} lead=({}{more}) eq=({}) range={}, {} keep={keep}",
                    index.name,
                    shown.join(", "),
                    eq_tail.join(", "),
                    Self::bound(lower, true),
                    Self::bound(upper, false)
                )
            }
            Scan::TableColumns {
                pushdown,
                text_pushdown,
            } if pushdown.is_empty() && text_pushdown.is_empty() => {
                format!("TableColumnsScan {table}")
            }
            Scan::TableColumns {
                pushdown,
                text_pushdown,
            } => {
                let mut preds: Vec<String> = pushdown
                    .iter()
                    .map(|r| {
                        format!(
                            "{} in {}, {}",
                            self.column_name(r.column),
                            Self::bound(&r.lower, true),
                            Self::bound(&r.upper, false)
                        )
                    })
                    .collect();
                for tf in text_pushdown {
                    let op = if tf.negated { "NOT LIKE" } else { "LIKE" };
                    preds.push(format!(
                        "{} {op} '{}'",
                        self.column_name(tf.column),
                        tf.pattern_text
                    ));
                }
                format!("TableColumnsScan {table} pushdown={}", preds.join(" AND "))
            }
            Scan::Empty => format!("Empty {table}"),
            Scan::IndexExtremes { sources } => {
                let items: Vec<String> = sources
                    .iter()
                    .zip(&q.aggs)
                    .map(|(src, agg)| {
                        let fn_name = if agg.func == crate::AggFunc::Max {
                            "max"
                        } else {
                            "min"
                        };
                        let col_name = agg.column.map_or("*", |c| self.column_name(c));
                        match src {
                            ExtremeSource::Pk { .. } => format!("{fn_name}({col_name}) <- pk"),
                            ExtremeSource::OrderedIndex { index, .. } => {
                                format!("{fn_name}({col_name}) <- {}", index.name)
                            }
                        }
                    })
                    .collect();
                format!("IndexExtremes {table} [{}]", items.join(", "))
            }
        });
        if self.forced {
            let last = lines.len() - 1;
            lines[last].push_str(" (forced)");
        }
        for (depth, line) in lines.iter().enumerate() {
            writeln!(f, "{}{line}", "  ".repeat(depth))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list past the fixed bound is read by key only while the table is large enough
    /// for the scan to cost more, by its storage; never without an estimate of its rows.
    #[test]
    fn longer_key_lists_are_read_by_key_only_in_larger_tables() {
        let keys = 5000;
        for (storage, rows_per_key) in [(TableStorage::Column, 128), (TableStorage::Lsm, 32)] {
            let enough = keys as u64 * rows_per_key;
            assert!(point_reads_pay(storage, keys, Some(enough)));
            assert!(point_reads_pay(storage, keys, Some(u64::MAX)));
            assert!(!point_reads_pay(storage, keys, Some(enough - 1)));
            assert!(!point_reads_pay(storage, keys, Some(0)));
            assert!(!point_reads_pay(storage, keys, None));
            assert!(!point_reads_pay(storage, usize::MAX, Some(u64::MAX - 1)));
        }
    }
}
