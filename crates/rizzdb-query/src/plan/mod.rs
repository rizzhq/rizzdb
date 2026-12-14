//! Access-path selection and plans: conjunct extraction, selection rules, forced paths, and
//! plan explanation.

use std::fmt::Write as _;
use std::ops::Bound;

use crate::{AccessPath, BoundExpr, BoundQuery, CmpOp, Order, Query};
use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, KeyRange, Result, TableDef, TableId, TableStorage, Value,
    ValueRange,
};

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
    /// Bitmap index scan (ADR-0032 decision 4): the rows meeting every condition, each an
    /// equality or an `OR` of equalities on one column with a bitmap index; several indexes of
    /// the table are intersected (`Txn::bitmap_scan`).
    Bitmap {
        /// Per condition, its index position and values (OR).
        conds: Vec<BitmapCond>,
        /// The candidates' upper bound from the captured roots, when the planner asked for
        /// one (cost-based selection), for `explain`.
        estimate: Option<u64>,
    },
    /// Ordered-index read of an equality prefix and at most one range on the next column, with
    /// the `ORDER BY … LIMIT` pushdown `keep`.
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
    /// The table authority's columnar scan of the needed columns, with an optional
    /// pushdown: a conjunction of ranges, one per column, that the scan decides (the residual
    /// filter holds the rest).
    TableColumns {
        /// Pushed-down range.
        pushdown: Vec<ValueRange>,
        /// Pushed-down text predicates (`LIKE` / `NOT LIKE`).
        text_pushdown: Vec<rizzdb_core::TextFilter>,
    },
    /// Constant-folded empty scan (contradictory filter or `LIMIT 0`) that reads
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

/// One condition of a [`Scan::Bitmap`]: rows whose value at an unbanded position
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

/// How `explain` names position `p` of `index`: the index's name for a one-column
/// unbanded index, else `name[p] column` with ` bands(n)` (its band count) at a banded position.
pub(crate) fn position_name(def: &TableDef, index: &IndexDef, p: u8) -> String {
    if index.is_plain_bitmap() {
        return index.name.clone();
    }
    let Some(position) = index.bitmap_positions().get(usize::from(p)) else {
        // A condition built by hand over a position the index does not hold (an ordered
        // index): the engine refuses it when the plan runs.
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
    /// A bitmap scan's request for the engine (`None` for every other scan).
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
    /// index scan already answered.
    pub residual: Option<BoundExpr>,
    /// The scan.
    pub scan: Scan,
    /// Whether the path was forced (no fallback).
    pub forced: bool,
}

mod bitmap;
mod display;
pub(crate) mod optimizer;
mod ordered;
mod pk_keyset;
pub mod sanity_checker;

pub use sanity_checker::verify_plan;

pub(crate) use bitmap::{bitmap_index_on, bitmap_prefilter_scan, equality_condition, position_on};
pub(crate) use display::{expr_text, literal};
pub(crate) use ordered::{match_ordered_direction, match_ordered_order};
pub use pk_keyset::MAX_POINT_KEYS;
pub(crate) use pk_keyset::{match_pk_order, tighter};

use bitmap::{BitmapChoice, bitmap_choice, bitmap_conditions, bitmap_scan, select_bitmap};
use ordered::{
    MAX_FILTER_LIMIT_PUSH, as_text_like, column_range, ordered_estimate, ordered_scan, pushdown_of,
    text_pushdown_of, unbounded_ordered_or_cheaper,
};
use pk_keyset::{row_scan, usable_conjuncts};

/// The table-columns scan with its pushdown on any table column.
fn table_columns_scan(def: &TableDef, filter: Option<&BoundExpr>) -> Scan {
    // Live slots only (a dropped slot is never bound).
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

/// The full scan of `def` when nothing narrower answers: the table-columns scan of a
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
        let plan = Plan {
            table,
            def,
            query: bound,
            needed,
            residual: None,
            scan: Scan::RowPoint { key },
            forced: false,
        };
        #[cfg(debug_assertions)]
        sanity_checker::verify_plan(&plan)?;
        return Ok(plan);
    }
    let logical = optimize(LogicalPlan::from_bound(
        table,
        def.clone(),
        &bound,
        query.force,
    ));
    crate::budget::check_cancel()?;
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
    crate::budget::check_cancel()?;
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
                if !select.is_empty() {
                    return Err(Error::Unsupported {
                        message: "post-sort projection requires execute_logical".to_owned(),
                    });
                }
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
        let plan = Plan {
            table,
            def,
            query: bound,
            needed,
            residual: None,
            scan: Scan::Empty,
            forced: force.is_some(),
        };
        #[cfg(debug_assertions)]
        sanity_checker::verify_plan(&plan)?;
        return Ok(plan);
    }
    let mut filters = Vec::new();
    collect_logical_filters(logical, &mut filters);
    bound.filter = combine_conjuncts(filters);
    let plan = plan_bound(reader, table, def, bound, force)?;
    #[cfg(debug_assertions)]
    sanity_checker::verify_plan(&plan)?;
    Ok(plan)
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
    let plan = Plan {
        table,
        def,
        query: bound,
        needed,
        residual,
        scan,
        forced: force.is_some(),
    };
    #[cfg(debug_assertions)]
    sanity_checker::verify_plan(&plan)?;
    Ok(plan)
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
/// - `Scan::Bitmap`: drops conjuncts answered exactly by the bitmap conditions (ADR-0032).
/// - `Scan::RowPoint`: drops `pk = key`.
/// - `Scan::RowPoints`: drops the conjuncts that are exactly the list of keys.
/// - `Scan::OrderedIndex`: drops exact equality-prefix conjuncts and exact range conjuncts on
///   the next column for non-`Float64` key types.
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

#[cfg(test)]
mod tests {
    use super::pk_keyset::point_reads_pay;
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
