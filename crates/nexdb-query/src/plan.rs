//! Access-path selection and plans (Phase 6 spec, "Conjunct extraction", "Selection rules",
//! "Forced path", "Explain").

use std::fmt;
use std::ops::Bound;

use nexdb_core::query::{AccessPath, BoundExpr, BoundQuery, CmpOp, Order, Query};
use nexdb_core::{
    ColumnId, DataType, Error, IndexDef, KeyRange, ProjectionDef, Result, TableDef, TableId,
    TableStorage, Value, ValueRange,
};

use crate::reader::Reader;

/// How rows are read.
#[derive(Clone, Debug, PartialEq)]
pub enum Scan {
    /// Primary-key point lookup (a one-column key; ADR 0025: point reads of a composite key
    /// from equality on all its columns are a P3 planner concern).
    RowPoint {
        /// The key column's value.
        key: Value,
    },
    /// Primary-key range scan: the bounds on the leading key column, as a range of encoded
    /// keys (one-component prefixes).
    RowRange {
        /// The encoded range; may be empty.
        range: KeyRange,
        /// The leading key column's intersected lower bound (for `explain`).
        lower: Bound<Value>,
        /// The leading key column's intersected upper bound (for `explain`).
        upper: Bound<Value>,
    },
    /// Full row-store scan.
    RowFull,
    /// Projection scan with an optional one-column pushdown.
    Column {
        /// The projection.
        projection: ProjectionDef,
        /// Pushed-down range.
        pushdown: Option<ValueRange>,
    },
    /// Bitmap index lookup.
    Index {
        /// The index.
        index: IndexDef,
        /// The looked-up value.
        value: Value,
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
        keep: nexdb_txn::IndexKeep,
    },
    /// Phase 15: the table authority's columnar scan of the needed columns, with an optional
    /// one-column pushdown (the residual filter stays).
    TableColumns {
        /// Pushed-down range.
        pushdown: Option<ValueRange>,
    },
}

impl Scan {
    /// The access path.
    pub fn path(&self) -> AccessPath {
        match self {
            Self::RowPoint { .. } | Self::RowRange { .. } | Self::RowFull => AccessPath::Row,
            Self::Column { .. } => AccessPath::Column,
            Self::Index { .. } | Self::OrderedIndex { .. } => AccessPath::Index,
            Self::TableColumns { .. } => AccessPath::TableColumns,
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
/// matter to comparison, ADR 0026) cannot be a key, a key bound, an index value or a pushed-down
/// value range, so its conjunct stays residual (review of items 4–5b, finding 1).
fn usable_conjuncts(def: &TableDef, filter: Option<&BoundExpr>) -> Vec<(ColumnId, CmpOp, Value)> {
    filter
        .map(BoundExpr::conjuncts)
        .unwrap_or_default()
        .into_iter()
        .filter_map(BoundExpr::as_column_cmp)
        .filter(|(_, op, _)| *op != CmpOp::Ne)
        .filter(|(c, _, v)| {
            def.columns
                .get(c.index())
                .is_some_and(|d| d.data_type.admits(v))
        })
        .map(|(c, op, v)| (c, op, v.clone()))
        .collect()
}

/// The tighter of two lower (`lower = true`) or upper bounds.
fn tighter(a: Bound<Value>, b: Bound<Value>, lower: bool) -> Bound<Value> {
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

/// The row-range scan of the conjuncts on the leading key column, if there are any: their
/// intersected value bounds and, from them, a range of encoded keys (each bound a
/// one-component prefix, ADR 0025 decision 4; Phase 22 decision 12).
///
/// # Errors
///
/// As [`KeyRange::from_values`]; unreachable in practice (binding and [`usable_conjuncts`]
/// keep only literals the column's type admits), so propagated, not unwrapped.
fn pk_range(def: &TableDef, conjuncts: &[(ColumnId, CmpOp, Value)]) -> Result<Option<Scan>> {
    let leading = def.primary_key[0];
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
    if !any {
        return Ok(None);
    }
    let range = KeyRange::from_values(
        def,
        lower_bound.as_ref().map(std::slice::from_ref),
        upper_bound.as_ref().map(std::slice::from_ref),
    )?;
    Ok(Some(Scan::RowRange {
        range,
        lower: lower_bound,
        upper: upper_bound,
    }))
}

/// The row-store scan: a point read for equality on a one-column key, else the leading key
/// column's range, else the full scan.
///
/// # Errors
///
/// As [`pk_range`].
fn row_scan(def: &TableDef, conjuncts: &[(ColumnId, CmpOp, Value)]) -> Result<Scan> {
    if let [key_column] = def.primary_key[..]
        && let Some((_, _, key)) = conjuncts
            .iter()
            .find(|(c, op, _)| *c == key_column && *op == CmpOp::Eq)
    {
        return Ok(Scan::RowPoint { key: key.clone() });
    }
    Ok(pk_range(def, conjuncts)?.unwrap_or(Scan::RowFull))
}

fn index_scan(indexes: &[IndexDef], conjuncts: &[(ColumnId, CmpOp, Value)]) -> Option<Scan> {
    // Bitmap indexes only (Phase 23: ordered indexes have their own rule, item 9).
    indexes
        .iter()
        .filter(|i| !i.is_ordered())
        .find_map(|index| {
            conjuncts
                .iter()
                .find(|(c, op, _)| *c == index.bitmap_column() && *op == CmpOp::Eq)
                .map(|(_, _, v)| Scan::Index {
                    index: index.clone(),
                    value: v.clone(),
                })
        })
}

/// Phase 23 (spec "Planner" 1–3): the ordered index read, if a readable ordered index has an
/// equality prefix `c1..cm` (`m ≥ 1`) or a range on `c1`. Choice: a unique index with every
/// column equal first, then the longest prefix, then a range, then the lowest id. The
/// `ORDER BY … LIMIT n` pushdown (`keep`) applies only if every conjunct of the filter is
/// consumed by the range (none on a `Float64` column, whose SQL equality differs from the
/// index's order), the query does not aggregate, and the `ORDER BY` columns are a non-empty
/// prefix `c(m+1)…` of the remaining columns in one direction.
///
/// # Errors
///
/// As [`KeyRange::index`]; unreachable in practice (literals are admitted by their columns).
fn ordered_scan(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    bound: &BoundQuery,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Result<Option<Scan>> {
    // (unique point read, equality prefix, a range, the lowest id): higher wins.
    type Score = (bool, usize, bool, std::cmp::Reverse<u32>);
    let mut best: Option<(Score, Scan)> = None;
    for index in indexes
        .iter()
        .filter(|i| i.is_ordered() && reader.index_readable(i.id))
    {
        let cols = index.columns();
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
        if m == 0 && !ranged {
            continue;
        }
        let index_cols: Vec<nexdb_core::IndexColumn> = cols
            .iter()
            .map(|c| nexdb_core::IndexColumn::of(def, *c))
            .collect();
        // Review of 8, 7b, 9 (H2): an equality prefix alone is the plain prefix range, NULLs
        // of the next columns included (`KeyRange::index` starts an unbounded lower side above
        // a nullable column's NULLs, which only a range conjunct may exclude).
        let range = if ranged {
            KeyRange::index(&index_cols, &eq, lower.as_ref(), upper.as_ref())?
        } else {
            let prefix = nexdb_core::Key::encode_index_prefix(&index_cols[..m], &eq)?;
            KeyRange {
                upper: prefix.succ().map_or(Bound::Unbounded, Bound::Excluded),
                lower: Bound::Included(prefix),
            }
        };
        let keep = keep_of(def, bound, cols, m, ranged, conjuncts);
        let score = (
            index.is_unique() && m == cols.len(),
            m,
            ranged,
            std::cmp::Reverse(index.id.get()),
        );
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((
                score,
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
    Ok(best.map(|(_, scan)| scan))
}

/// The `ORDER BY … LIMIT` pushdown of an ordered read over `cols` with `m` equal columns and
/// `ranged` (a range on column `m`): see [`ordered_scan`].
fn keep_of(
    def: &TableDef,
    bound: &BoundQuery,
    cols: &[ColumnId],
    m: usize,
    ranged: bool,
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> nexdb_txn::IndexKeep {
    use nexdb_txn::IndexKeep;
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
    let first = order[0].1;
    let j = order.len();
    let prefix = cols
        .get(m..m + j)
        .is_some_and(|tail| tail.iter().zip(&order).all(|(c, (o, _))| c == o));
    if !prefix || order.iter().any(|(_, o)| *o != first) {
        return IndexKeep::All;
    }
    if first == Order::Asc {
        IndexKeep::First { n, tie: m..m + j }
    } else {
        IndexKeep::Last { n, tie: m..m + j }
    }
}

fn column_scan(
    def: &TableDef,
    projections: &[ProjectionDef],
    needed: &[ColumnId],
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Option<Scan> {
    let projection = projections
        .iter()
        .find(|p| needed.iter().all(|c| p.columns.contains(c)))?;
    let pushdown = pushdown_of(def, &projection.columns, conjuncts);
    Some(Scan::Column {
        projection: projection.clone(),
        pushdown,
    })
}

/// The pushdown of a columnar scan over `columns`: the first usable conjunct on one of them
/// that is not Json (Phase 7b's rule).
fn pushdown_of(
    def: &TableDef,
    columns: &[ColumnId],
    conjuncts: &[(ColumnId, CmpOp, Value)],
) -> Option<ValueRange> {
    conjuncts
        .iter()
        .find(|(c, _, _)| columns.contains(c) && def.columns[c.index()].data_type != DataType::Json)
        .map(|(c, op, v)| {
            let (lower, upper) = match op {
                CmpOp::Eq => (Bound::Included(v.clone()), Bound::Included(v.clone())),
                CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
                CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
                CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
                CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
                CmpOp::Ne => unreachable!("filtered"),
            };
            ValueRange {
                column: *c,
                lower,
                upper,
            }
        })
}

/// Phase 15: the table-columns scan with its pushdown on any table column.
fn table_columns_scan(def: &TableDef, conjuncts: &[(ColumnId, CmpOp, Value)]) -> Scan {
    // Phase 16: live slots only (a dropped slot is never bound).
    let all: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    Scan::TableColumns {
        pushdown: pushdown_of(def, &all, conjuncts),
    }
}

/// Phase 15: the full scan of `def` when nothing narrower answers: the table-columns scan of a
/// column-primary table, the row store's full scan otherwise (one place for the rule).
fn full_scan(def: &TableDef, conjuncts: &[(ColumnId, CmpOp, Value)]) -> Option<Scan> {
    (def.storage == TableStorage::Column).then(|| table_columns_scan(def, conjuncts))
}

/// Plans a query by the rules, or by its forced path.
pub fn plan(reader: &impl Reader, query: &Query) -> Result<Plan> {
    let table = reader.table_id(&query.table)?;
    let def = reader.table_def(table)?;
    let bound = query.bind(&def)?;
    let needed = bound.needed_columns();
    let conjuncts = usable_conjuncts(&def, bound.filter.as_ref());
    let projections = reader.projections_of(table);
    let indexes = reader.indexes_of(table);
    let unavailable = |path| Error::AccessPathUnavailable { path };
    let scan = match query.force {
        Some(AccessPath::Row) => row_scan(&def, &conjuncts)?,
        Some(AccessPath::Index) => match index_scan(&indexes, &conjuncts) {
            Some(scan) => scan,
            None => ordered_scan(reader, &def, &indexes, &bound, &conjuncts)?
                .ok_or_else(|| unavailable(AccessPath::Index))?,
        },
        Some(AccessPath::Column) => column_scan(&def, &projections, &needed, &conjuncts)
            // Phase 15: a column-primary table answers without a projection.
            .or_else(|| full_scan(&def, &conjuncts))
            .ok_or_else(|| unavailable(AccessPath::Column))?,
        Some(AccessPath::TableColumns) => table_columns_scan(&def, &conjuncts),
        None => match row_scan(&def, &conjuncts)? {
            point @ Scan::RowPoint { .. } => point,
            // Phase 15 planner rules for column-primary tables: a key range stays a key-tree
            // seek; then the index, a covering projection, the table-columns scan.
            range @ Scan::RowRange { .. } if def.storage == TableStorage::Column => range,
            row => ordered_scan(reader, &def, &indexes, &bound, &conjuncts)?
                .or_else(|| index_scan(&indexes, &conjuncts))
                .or_else(|| column_scan(&def, &projections, &needed, &conjuncts))
                .or_else(|| full_scan(&def, &conjuncts))
                .unwrap_or(row),
        },
    };
    let residual = residual(&def, bound.filter.as_ref(), &scan);
    let needed = needed_with(&bound, residual.as_ref());
    Ok(Plan {
        table,
        def,
        query: bound,
        needed,
        residual,
        scan,
        forced: query.force.is_some(),
    })
}

/// The filter left after `scan`: an index scan returns exactly the rows whose column equals
/// the value (Phase 7c), so its conjunct is dropped where `Value` equality is SQL equality
/// (`Int64`, `Text`, `Bool`; not `Float64`, where NaN and -0.0 differ).
fn residual(def: &TableDef, filter: Option<&BoundExpr>, scan: &Scan) -> Option<BoundExpr> {
    let filter = filter?;
    let Scan::Index { index, value } = scan else {
        return Some(filter.clone());
    };
    if !matches!(
        def.columns[index.bitmap_column().index()].data_type,
        DataType::Int64 | DataType::Text | DataType::Bool
    ) {
        return Some(filter.clone());
    }
    let mut dropped = false;
    filter
        .conjuncts()
        .into_iter()
        .filter(|e| {
            let answered = !dropped
                && e.as_column_cmp().is_some_and(|(c, op, v)| {
                    c == index.bitmap_column() && op == CmpOp::Eq && v == value
                });
            dropped |= answered;
            !answered
        })
        .cloned()
        .reduce(|a, b| BoundExpr::And(Box::new(a), Box::new(b)))
}

/// The columns the operators read with this residual filter.
fn needed_with(bound: &BoundQuery, residual: Option<&BoundExpr>) -> Vec<ColumnId> {
    let mut q = bound.clone();
    q.filter = residual.cloned();
    q.needed_columns()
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
        let scan = match row_scan(&self.def, &conjuncts)? {
            Scan::RowFull => full_scan(&self.def, &conjuncts).unwrap_or(Scan::RowFull),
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
        match e {
            BoundExpr::Column(c, _) => self.column_name(*c).to_owned(),
            BoundExpr::Literal(v) => literal(v),
            BoundExpr::Cmp(op, a, b) => {
                format!("({} {} {})", self.expr(a), op.symbol(), self.expr(b))
            }
            BoundExpr::And(a, b) => format!("({} AND {})", self.expr(a), self.expr(b)),
            BoundExpr::Or(a, b) => format!("({} OR {})", self.expr(a), self.expr(b)),
            BoundExpr::Not(a) => format!("(NOT {})", self.expr(a)),
            BoundExpr::IsNull(a) => format!("({} IS NULL)", self.expr(a)),
        }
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

fn literal(v: &Value) -> String {
    v.literal_text()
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
            Scan::RowRange { lower, upper, .. } => format!(
                "RowRangeScan {table} range={}, {}",
                Self::bound(lower, true),
                Self::bound(upper, false)
            ),
            Scan::RowFull => format!("RowScan {table}"),
            Scan::Column {
                projection,
                pushdown,
            } => match pushdown {
                None => format!("ColumnScan {}", projection.name),
                Some(r) => format!(
                    "ColumnScan {} pushdown={} in {}, {}",
                    projection.name,
                    self.column_name(r.column),
                    Self::bound(&r.lower, true),
                    Self::bound(&r.upper, false)
                ),
            },
            Scan::Index { index, value } => {
                format!("IndexLookup {} value={}", index.name, literal(value))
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
                    nexdb_txn::IndexKeep::All => "all".to_owned(),
                    nexdb_txn::IndexKeep::First { n, .. } => format!("first({n})"),
                    nexdb_txn::IndexKeep::Last { n, .. } => format!("last({n})"),
                };
                format!(
                    "OrderedIndex {} eq=({}) range={}, {} keep={keep}",
                    index.name,
                    eq.join(", "),
                    Self::bound(lower, true),
                    Self::bound(upper, false)
                )
            }
            Scan::TableColumns { pushdown } => match pushdown {
                None => format!("TableColumnsScan {table}"),
                Some(r) => format!(
                    "TableColumnsScan {table} pushdown={} in {}, {}",
                    self.column_name(r.column),
                    Self::bound(&r.lower, true),
                    Self::bound(&r.upper, false)
                ),
            },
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
