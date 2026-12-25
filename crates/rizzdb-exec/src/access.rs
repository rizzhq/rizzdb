//! The access paths of one table scan (ADR-0079): primary-key points and ranges, ordered-index
//! ranges and `IN` sets, bitmap and JSON-path bitmap candidates, and index extremes for
//! `ORDER BY key LIMIT n`. The plan keeps what the
//! filter says about each column; the paths and their prices are resolved at execution, from
//! the parameter values, the snapshot's indexes and its estimates, so a cached plan follows
//! both. A path narrows the rows read; the filter still runs on every row it hands out unless
//! the primary-key read answers each of its conjuncts.

use std::ops::{Bound, Range};
use std::sync::Arc;

use rizzdb_core::ast::{CmpOp, Order};
use rizzdb_core::{
    ColumnId, DataType, IndexColumn, IndexId, IndexKind, KeyRange, Result, RowId, TableDef,
    TableId, Value, ValueRange,
};
use rizzdb_sql::TypedExpr;
use rizzdb_txn::{
    Candidates, FacetRequest, IndexColumn as FacetIndexColumn, IndexKeep, JsonBitmapPred,
};

use crate::cost::{
    BitmapCostInput, OrderedCostInput, estimate_bitmap_vs_scan, estimate_ordered_vs_scan,
};
use crate::expr::{Env, eval_row};
use crate::storage::{BitmapScan, FacetSelect, Storage};

/// The rows a table without an estimate is assumed to hold.
const ASSUMED_ROWS: u64 = 1 << 20;

/// The fewest entries an ordered-range estimate must count to be told from a small range.
const RANGE_ESTIMATE_MIN_ENTRIES: u64 = 4096;

/// What the filter and the sort say about the table's columns.
#[derive(Clone, Debug, Default)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Facts {
    /// Conjuncts comparing a column with a constant or parameter: `(slot, op, value)`, the
    /// operator as seen from the column.
    cmps: Vec<(usize, CmpOp, TypedExpr)>,
    /// Conjuncts `column IN (...)`, or an `OR` of equalities of one column: `(slot, members)`.
    ins: Vec<(usize, Vec<Member>)>,
    /// Conjuncts testing a scalar at a JSON path of a column.
    json: Vec<JsonFact>,
    /// The other `OR` conjuncts (keyset bounds among them).
    ors: Vec<TypedExpr>,
    /// Conjuncts `column [NOT] LIKE 'pattern'`: `(slot, pattern, negated)`.
    likes: Vec<(usize, String, bool)>,
    /// How many conjuncts the filter has.
    pub(crate) conjuncts: usize,
    /// The sort keys as table slots, when every key is a plain column.
    order: Option<Vec<(usize, Order)>>,
    /// Whether a limit may stop the read at the first rows of a matching order (no
    /// `DISTINCT`, and the plan has a limit).
    limited: bool,
}

/// A conjunct testing the scalar at `path` of the JSON column at `slot`, read as `target`
/// (`JSON_TEXT(col, 'path') = v`, `JSON_INT(col, 'path') IN (...)`, ...).
#[derive(Clone, Debug)]
struct JsonFact {
    slot: usize,
    path: String,
    target: DataType,
    test: JsonTest,
}

#[derive(Clone, Debug)]
enum JsonTest {
    /// A comparison (not `<>`), the operator as seen from the path.
    Cmp(CmpOp, TypedExpr),
    In(Vec<Member>),
}

/// The JSON column slot, normalized path and scalar type of a scalar JSON-path read of a
/// literal path.
pub(crate) fn json_path(e: &TypedExpr) -> Option<(usize, String, DataType)> {
    let TypedExpr::Func { name, args, .. } = e else {
        return None;
    };
    let target = match name.as_str() {
        "JSON_TEXT" => DataType::Text,
        "JSON_INT" => DataType::Int64,
        "JSON_FLOAT" => DataType::Float64,
        "JSON_BOOL" => DataType::Bool,
        _ => return None,
    };
    let [TypedExpr::Column(b), TypedExpr::Literal(Value::Text(p), _)] = args.as_slice() else {
        return None;
    };
    let path = p.strip_prefix("$.").unwrap_or(p);
    (b.depth == 0 && b.data_type == DataType::Json && !path.is_empty())
        .then(|| (b.slot.0, path.to_owned(), target))
}

/// Whether `e` depends only on literals and/or parameters (e.g., `$1`, `CAST($1 AS BIGINT)`, `-42`).
pub(crate) fn is_const_or_param(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Literal(..) | TypedExpr::Param { .. } => true,
        TypedExpr::Cast { expr, .. } | TypedExpr::Neg { expr, .. } => is_const_or_param(expr),
        _ => false,
    }
}

/// Whether `e` contains at least one [`TypedExpr::Param`] node.
fn has_param(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Param { .. } => true,
        TypedExpr::Cast { expr, .. } | TypedExpr::Neg { expr, .. } => has_param(expr),
        _ => false,
    }
}

/// Unwraps lossless, strictly order-preserving `CAST(col AS T)` layers around a depth-0 column
/// reference (`ADR-0026`, `ADR-0098`).
pub(crate) fn unwrap_lossless_column(e: &TypedExpr) -> Option<usize> {
    match e {
        TypedExpr::Column(b) if b.depth == 0 => Some(b.slot.0),
        TypedExpr::Cast { expr, target } => {
            if matches!(
                target,
                rizzdb_core::CastTarget::Scalar { bound: Some(_), .. }
            ) {
                return None;
            }
            let from = expr.data_type()?;
            let to = target.output_data_type();
            if DataType::is_lossless_order_preserving_cast(from, to) {
                unwrap_lossless_column(expr)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Evaluates a parameter-free constant expression (`Literal`, `Cast`, `Neg`) at plan time.
fn eval_const_expr(e: &TypedExpr) -> Option<Value> {
    if has_param(e) || !is_const_or_param(e) {
        return None;
    }
    let ctx = crate::QueryCtx::new(usize::MAX, 0);
    let env = Env {
        params: &[],
        rc: &ctx,
        catalog_funcs: None,
        scans: &[],
        cte_tables: None,
    };
    eval_row(e, &[], &[], &env).ok()
}

/// The JSON-path test conjunct `c` is.
fn json_fact(c: &TypedExpr) -> Option<JsonFact> {
    let ((slot, path, target), test) = match c {
        TypedExpr::Cmp { op, lhs, rhs } if *op != CmpOp::Ne => {
            if is_const_or_param(rhs) {
                (json_path(lhs)?, JsonTest::Cmp(*op, (**rhs).clone()))
            } else if is_const_or_param(lhs) {
                (
                    json_path(rhs)?,
                    JsonTest::Cmp(op.flipped(), (**lhs).clone()),
                )
            } else {
                return None;
            }
        }
        TypedExpr::InSet {
            expr,
            values,
            negated: false,
        } if !values.is_empty() => {
            let members = values.values().iter().cloned().map(Member::Value);
            (json_path(expr)?, JsonTest::In(members.collect()))
        }
        TypedExpr::Func { name, args, .. } if name == "PG_IN_LIST" && args.len() > 1 => {
            let members = args[1..]
                .iter()
                .map(|v| is_const_or_param(v).then(|| Member::Expr(v.clone())))
                .collect::<Option<_>>()?;
            (json_path(&args[0])?, JsonTest::In(members))
        }
        // `p = a OR p = b OR ...` over one path.
        TypedExpr::Or(..) => {
            let mut at = None;
            let mut members = Vec::new();
            let mut stack = vec![c];
            while let Some(n) = stack.pop() {
                if let TypedExpr::Or(a, b) = n {
                    stack.push(b);
                    stack.push(a);
                    continue;
                }
                let f = json_fact(n)?;
                let JsonTest::Cmp(CmpOp::Eq, v) = f.test else {
                    return None;
                };
                let p = (f.slot, f.path, f.target);
                if *at.get_or_insert_with(|| p.clone()) != p {
                    return None;
                }
                members.push(Member::Expr(v));
            }
            (at?, JsonTest::In(members))
        }
        _ => return None,
    };
    Some(JsonFact {
        slot,
        path,
        target,
        test,
    })
}

/// A member of an `IN` set: a constant or parameter of the query, or a value of a set.
#[derive(Clone, Debug)]
enum Member {
    Expr(TypedExpr),
    Value(Value),
}

/// The keys of a point read that answers the whole filter: its only conjunct pins one
/// column (`col = v`, `col IN (...)`).
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Points(Vec<Member>);

impl Points {
    /// The keys for a key column of type `dt`, sorted and distinct, `NULL`s dropped; `None`
    /// when one is of another type (the filter decides).
    pub(crate) fn values(&self, dt: DataType, env: &Env<'_>) -> Result<Option<Vec<Value>>> {
        member_values(&self.0, dt, env)
    }
}

/// `col = a OR col = b OR ...` over one column: its slot and the values.
fn or_of_equalities(e: &TypedExpr) -> Option<(usize, Vec<Member>)> {
    let mut slot = None;
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        if let TypedExpr::Or(a, b) = n {
            stack.push(b);
            stack.push(a);
            continue;
        }
        let (s, op, v) = column_cmp(n)?;
        if op != CmpOp::Eq || *slot.get_or_insert(s) != s {
            return None;
        }
        out.push(Member::Expr(v.clone()));
    }
    Some((slot?, out))
}

/// A comparison of a table column (or lossless order-preserving cast thereof) with a constant or
/// parameter expression (`ADR-0098`).
pub(crate) fn column_cmp(e: &TypedExpr) -> Option<(usize, CmpOp, &TypedExpr)> {
    let TypedExpr::Cmp { op, lhs, rhs } = e else {
        return None;
    };
    if let Some(slot) = unwrap_lossless_column(lhs)
        && is_const_or_param(rhs)
    {
        return Some((slot, *op, rhs));
    }
    if let Some(slot) = unwrap_lossless_column(rhs)
        && is_const_or_param(lhs)
    {
        return Some((slot, op.flipped(), lhs));
    }
    None
}

/// The conjuncts of `filter`.
pub(crate) fn conjuncts(filter: &TypedExpr) -> Vec<&TypedExpr> {
    let mut out = Vec::new();
    let mut stack = vec![filter];
    while let Some(e) = stack.pop() {
        match e {
            TypedExpr::And(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            other => out.push(other),
        }
    }
    out
}

/// The bounds of the values `op v` admits, `None` for `<>`.
fn bounds(op: CmpOp, v: Value) -> Option<(Bound<Value>, Bound<Value>)> {
    Some(match op {
        CmpOp::Eq => (Bound::Included(v.clone()), Bound::Included(v)),
        CmpOp::Ge => (Bound::Included(v), Bound::Unbounded),
        CmpOp::Gt => (Bound::Excluded(v), Bound::Unbounded),
        CmpOp::Le => (Bound::Unbounded, Bound::Included(v)),
        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v)),
        CmpOp::Ne => return None,
    })
}

/// An empty [`ValueRange`] on `column` of type `dt` that matches no row and prunes every zone map.
fn empty_value_range(column: ColumnId, dt: DataType) -> ValueRange {
    let s = dt.sample_value();
    ValueRange {
        column,
        lower: Bound::Excluded(s.clone()),
        upper: Bound::Excluded(s),
    }
}

/// A comparison of a column with a parameterized expression (e.g. `$1`, `CAST($1 AS BIGINT)`),
/// the operator as seen from the column of type `dt`.
#[derive(Clone, Debug)]
pub(crate) struct ParamRange {
    column: ColumnId,
    op: CmpOp,
    expr: TypedExpr,
    dt: DataType,
}

/// Whether `env` gives every [`ParamRange`] an exact or tightened target-typed range (so that
/// [`with_param_ranges`] answers each comparison without a residual filter).
pub(crate) fn param_ranges_apply(params: &[ParamRange], env: &Env<'_>) -> bool {
    params.iter().all(|r| {
        let Ok(v) = eval_row(&r.expr, &[], &[], env) else {
            return false;
        };
        matches!(
            r.dt.coerce_cmp_for_target(&v, r.op),
            rizzdb_core::TargetCmp::Exact(_)
                | rizzdb_core::TargetCmp::Bound { .. }
                | rizzdb_core::TargetCmp::AlwaysFalse
        )
    })
}

/// `scan` with the ranges of `params` evaluated under `env` and folded into each column's type.
pub(crate) fn with_param_ranges(
    scan: &crate::storage::ScanFilters,
    params: &[ParamRange],
    env: &Env<'_>,
) -> crate::storage::ScanFilters {
    use rizzdb_core::TargetCmp;
    let mut out = scan.clone();
    for r in params {
        let Ok(v) = eval_row(&r.expr, &[], &[], env) else {
            continue;
        };
        match r.dt.coerce_cmp_for_target(&v, r.op) {
            TargetCmp::Exact(ev) => {
                if let Some((lower, upper)) = bounds(r.op, ev) {
                    out.ranges.push(ValueRange {
                        column: r.column,
                        lower,
                        upper,
                    });
                }
            }
            TargetCmp::Bound { value, op } => {
                if let Some((lower, upper)) = bounds(op, value) {
                    out.ranges.push(ValueRange {
                        column: r.column,
                        lower,
                        upper,
                    });
                }
            }
            TargetCmp::AlwaysFalse => {
                out.ranges.push(empty_value_range(r.column, r.dt));
            }
            TargetCmp::AlwaysTrue | TargetCmp::Unusable => {}
        }
    }
    out
}

impl Facts {
    /// The equalities and `IN` sets on columns other than `pinned`.
    fn equalities_off(&self, pinned: &[usize]) -> usize {
        let eqs = self
            .cmps
            .iter()
            .filter(|(s, op, _)| *op == CmpOp::Eq && !pinned.contains(s))
            .count();
        eqs + self.ins.iter().filter(|(s, _)| !pinned.contains(s)).count()
    }

    /// The conjuncts a table scan applies (value ranges of literal comparisons, `LIKE` tests
    /// of text columns), whether they and the comparisons with a parameter are all of the
    /// filter's, and those comparisons ([`with_param_ranges`]).
    pub(crate) fn scan_filters(
        &self,
        def: &TableDef,
        slots: &[ColumnId],
    ) -> (crate::storage::ScanFilters, bool, Vec<ParamRange>) {
        let (ranges, lit_exact) = self.literal_ranges(def, slots);
        let params = self.param_ranges(def, slots);
        // A column with one range answers its comparison.
        let columns: Vec<ColumnId> = ranges
            .iter()
            .map(|r| r.column)
            .chain(params.iter().map(|p| p.column))
            .collect();
        let answered = columns
            .iter()
            .filter(|c| columns.iter().filter(|o| o == c).count() == 1)
            .count();
        let text: Vec<rizzdb_core::TextFilter> = self
            .likes
            .iter()
            .filter_map(|(slot, pattern, negated)| {
                let column = *slots.get(*slot)?;
                (def.columns[column.index()].data_type == DataType::Text)
                    .then(|| rizzdb_core::TextFilter::like(column, pattern, *negated))
            })
            .collect();
        // Kept inexact: the filter still runs over the rows they keep.
        let json = self
            .json
            .iter()
            .filter_map(|f| {
                let JsonTest::Cmp(op, TypedExpr::Literal(v, _)) = &f.test else {
                    return None;
                };
                let column = *slots.get(f.slot)?;
                if *v == Value::Null || f.target == DataType::Json || !f.target.admits(v) {
                    return None;
                }
                let (lower, upper) = bounds(*op, v.clone())?;
                Some(rizzdb_core::JsonPathFilter {
                    column,
                    path: f.path.clone(),
                    target_type: f.target,
                    range: ValueRange {
                        column,
                        lower,
                        upper,
                    },
                })
            })
            .collect();
        let all = lit_exact && self.conjuncts > 0 && answered + text.len() == self.conjuncts;
        // An `IN` set keeps the rows between its least and greatest member; the filter still
        // tests the members.
        let mut ranges = ranges;
        ranges.extend(self.in_ranges(def, slots));
        let scan = crate::storage::ScanFilters {
            ranges,
            text,
            json,
            projs: Vec::new(),
        };
        (scan, all, params)
    }

    /// The comparisons with a parameter a table scan can keep rows inside of once the
    /// parameter's value is known ([`with_param_ranges`]).
    pub(crate) fn param_ranges(&self, def: &TableDef, slots: &[ColumnId]) -> Vec<ParamRange> {
        self.cmps
            .iter()
            .filter_map(|(slot, op, e)| {
                if !has_param(e) || !is_const_or_param(e) {
                    return None;
                }
                let column = *slots.get(*slot)?;
                let dt = def.columns[column.index()].data_type;
                if matches!(dt, DataType::Float32 | DataType::Float64 | DataType::Json)
                    || *op == CmpOp::Ne
                {
                    return None;
                }
                Some(ParamRange {
                    column,
                    op: *op,
                    expr: e.clone(),
                    dt,
                })
            })
            .collect()
    }

    pub(crate) fn literal_ranges(
        &self,
        def: &TableDef,
        slots: &[ColumnId],
    ) -> (Vec<ValueRange>, bool) {
        use rizzdb_core::TargetCmp;
        let mut out = Vec::new();
        let mut all_exact = true;
        for (slot, op, e) in &self.cmps {
            let Some(v) = eval_const_expr(e) else {
                continue;
            };
            let Some(&column) = slots.get(*slot) else {
                continue;
            };
            let dt = def.columns[column.index()].data_type;
            if v == Value::Null
                || matches!(dt, DataType::Float32 | DataType::Float64 | DataType::Json)
                || *op == CmpOp::Ne
            {
                continue;
            }
            match dt.coerce_cmp_for_target(&v, *op) {
                TargetCmp::Exact(ev) => {
                    if let Some((lower, upper)) = bounds(*op, ev) {
                        out.push(ValueRange {
                            column,
                            lower,
                            upper,
                        });
                    }
                }
                TargetCmp::Bound { value, op: bop } => {
                    if let Some((lower, upper)) = bounds(bop, value) {
                        out.push(ValueRange {
                            column,
                            lower,
                            upper,
                        });
                    }
                }
                TargetCmp::AlwaysFalse => {
                    out.push(empty_value_range(column, dt));
                }
                TargetCmp::AlwaysTrue => {
                    all_exact = false;
                }
                TargetCmp::Unusable => {}
            }
        }
        (out, all_exact)
    }

    /// The range from the least to the greatest member of each `IN` set of literals, its
    /// `NULL` members aside.
    fn in_ranges(&self, def: &TableDef, slots: &[ColumnId]) -> Vec<ValueRange> {
        use rizzdb_core::TargetCmp;
        self.ins
            .iter()
            .filter_map(|(slot, members)| {
                let column = *slots.get(*slot)?;
                let dt = def.columns[column.index()].data_type;
                if matches!(dt, DataType::Float32 | DataType::Float64 | DataType::Json) {
                    return None;
                }
                let (mut lo, mut hi): (Option<Value>, Option<Value>) = (None, None);
                let mut saw_any = false;
                for m in members {
                    let v = match m {
                        Member::Value(v) => v.clone(),
                        Member::Expr(e) => eval_const_expr(e)?,
                    };
                    if v == Value::Null {
                        continue;
                    }
                    saw_any = true;
                    let ev = match dt.coerce_cmp_for_target(&v, CmpOp::Eq) {
                        TargetCmp::Exact(ev) => ev,
                        TargetCmp::AlwaysFalse => continue,
                        _ => return None,
                    };
                    if lo
                        .as_ref()
                        .is_none_or(|l| ev.sql_cmp(l) == Some(std::cmp::Ordering::Less))
                    {
                        lo = Some(ev.clone());
                    }
                    if hi
                        .as_ref()
                        .is_none_or(|h| ev.sql_cmp(h) == Some(std::cmp::Ordering::Greater))
                    {
                        hi = Some(ev);
                    }
                }
                match (lo, hi) {
                    (Some(lo), Some(hi)) => Some(ValueRange {
                        column,
                        lower: Bound::Included(lo),
                        upper: Bound::Included(hi),
                    }),
                    _ if saw_any => Some(empty_value_range(column, dt)),
                    _ => None,
                }
            })
            .collect()
    }

    /// The points the filter pins `slot` to, when that is all it says.
    pub(crate) fn only_points(&self, slot: usize) -> Option<Points> {
        if self.conjuncts != 1 {
            return None;
        }
        if let [(s, CmpOp::Eq, v)] = self.cmps.as_slice()
            && *s == slot
        {
            return Some(Points(vec![Member::Expr(v.clone())]));
        }
        if let [(s, members)] = self.ins.as_slice()
            && *s == slot
        {
            return Some(Points(members.clone()));
        }
        None
    }

    /// These facts with one more conjunct, `slot IN (values)`.
    pub(crate) fn with_in(&self, slot: usize, values: Vec<Value>) -> Self {
        let mut facts = self.clone();
        facts.conjuncts += 1;
        facts
            .ins
            .push((slot, values.into_iter().map(Member::Value).collect()));
        facts
    }

    /// The facts of `filter` and the sort keys (`None` when one is not a plain column).
    pub(crate) fn new(
        filter: Option<&TypedExpr>,
        order: Option<Vec<(usize, Order)>>,
        limited: bool,
    ) -> Self {
        let mut facts = Self {
            order,
            limited,
            ..Self::default()
        };
        let Some(filter) = filter else {
            return facts;
        };
        for c in conjuncts(filter) {
            facts.conjuncts += 1;
            if let Some((slot, op, v)) = column_cmp(c) {
                facts.cmps.push((slot, op, v.clone()));
            } else if let TypedExpr::InSet {
                expr,
                values,
                negated: false,
            } = c
                && let Some(slot) = unwrap_lossless_column(expr)
                && !values.is_empty()
            {
                let members = values.values().iter().cloned().map(Member::Value);
                facts.ins.push((slot, members.collect()));
            } else if let TypedExpr::Func { name, args, .. } = c
                && name == "PG_IN_LIST"
                && args.len() > 1
                && let Some(slot) = unwrap_lossless_column(&args[0])
                && args[1..].iter().all(is_const_or_param)
            {
                let members = args[1..].iter().cloned().map(Member::Expr).collect();
                facts.ins.push((slot, members));
            } else if let TypedExpr::Or(..) = c {
                match or_of_equalities(c) {
                    Some(set) => facts.ins.push(set),
                    None => facts.ors.push(c.clone()),
                }
            } else if let Some(f) = json_fact(c) {
                facts.json.push(f);
            } else if let TypedExpr::Like {
                expr,
                pattern,
                negated,
            } = c
                && let TypedExpr::Column(b) = &**expr
                && b.depth == 0
                && let TypedExpr::Literal(Value::Text(p), _) = &**pattern
            {
                facts.likes.push((b.slot.0, p.to_string(), *negated));
            }
        }
        facts
    }
}

/// The read a path resolved to.
#[derive(Clone, Debug)]
pub(crate) enum Read {
    Full,
    Nothing,
    Points(Vec<Value>),
    Index(IndexId, Vec<KeyRange>, IndexKeep),
    Bitmap(BitmapScan),
    /// Rows by id, ascending, the candidates of the JSON-path indexes named.
    Rows(Vec<RowId>, Vec<IndexId>),
    /// The rows of each range of an ordered index (including a table's primary-key ordered unique
    /// index), read in its order and kept by the filter until the stop's count of them is reached.
    Stop(IndexId, Vec<KeyRange>, Stop),
}

/// Where an ordered read that runs the filter stops: after `n` kept rows of a range and the
/// entries tied with the last on the key positions `tie`, the order walked backwards when
/// `reverse`. Only the rows of `prefilter` are read.
#[derive(Clone, Debug)]
pub(crate) struct Stop {
    pub reverse: bool,
    pub n: usize,
    pub tie: Range<usize>,
    pub prefilter: Option<Prefilter>,
    /// Best non-stop access path to execute if the ordered walk hits `max_walk` (e.g., an empty
    /// or sparse range on another index).
    pub fallback: Option<Box<Read>>,
}

/// The rows an ordered read that runs the filter reads.
#[derive(Clone, Debug)]
pub(crate) enum Prefilter {
    /// The rows of a bitmap scan; with the `bool`, they satisfy the whole filter.
    Bitmap(BitmapScan, bool),
    /// Exact candidate rows (own writes included, dirty rows rechecked); with the `bool`, they
    /// satisfy the whole filter so clean rows need no predicate evaluation.
    Rows(Arc<Candidates>, Vec<IndexId>, bool),
}

/// One key over index columns `cols` (the primary key's or an ordered index's), as the
/// conjuncts bind it: equalities on a prefix, then an `IN` set or bounds on the next column
/// (after an `IN` set, bounds on the column after it).
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct KeyUse<'f> {
    eq: Vec<&'f TypedExpr>,
    lead_in: Option<&'f [Member]>,
    /// Equalities on the columns after an `IN` set's.
    tail: Vec<&'f TypedExpr>,
    /// A keyset bound on the columns after the equalities, when no `IN` set or bound is.
    keyset: Option<crate::keyset::Keyset<'f>>,
    lower: Option<(&'f TypedExpr, bool)>,
    upper: Option<(&'f TypedExpr, bool)>,
    /// How many conjuncts the key answers.
    answered: usize,
    /// Whether the read in key order gives the order of the sort's leading keys:
    /// `Some(reverse)`, with the number of key columns after the fixed ones (the equalities
    /// and an `IN` set, one value per range) those keys name.
    order: Option<(bool, usize)>,
}

/// The slots of key columns `cols`, or `None` when one is not a live column or the key holds
/// a column whose order or equality the key's encoding does not follow (`Float32`, `Float64`).
fn key_slots(def: &TableDef, slots: &[ColumnId], cols: &[ColumnId]) -> Option<Vec<usize>> {
    cols.iter()
        .map(|c| {
            let dt = def.columns.get(c.index())?.data_type;
            if matches!(dt, DataType::Float32 | DataType::Float64) {
                return None;
            }
            slots.iter().position(|s| s == c)
        })
        .collect()
}

fn key_use<'f>(facts: &'f Facts, key: &[usize], icols: &[IndexColumn]) -> KeyUse<'f> {
    let mut u = KeyUse {
        eq: Vec::new(),
        lead_in: None,
        tail: Vec::new(),
        keyset: None,
        lower: None,
        upper: None,
        answered: 0,
        order: None,
    };
    let mut next = None;
    for (pos, slot) in key.iter().enumerate() {
        if let Some((_, _, v)) = facts
            .cmps
            .iter()
            .find(|(s, op, _)| s == slot && *op == CmpOp::Eq)
        {
            u.eq.push(v);
            u.answered += 1;
            continue;
        }
        next = Some(pos);
        break;
    }
    if let Some(mut pos) = next {
        if let Some((_, values)) = facts.ins.iter().find(|(s, _)| *s == key[pos]) {
            u.lead_in = Some(values);
            u.answered += 1;
            pos += 1;
            while let Some(&slot) = key.get(pos) {
                let Some((_, _, v)) = facts
                    .cmps
                    .iter()
                    .find(|(s, op, _)| *s == slot && *op == CmpOp::Eq)
                else {
                    break;
                };
                u.tail.push(v);
                u.answered += 1;
                pos += 1;
            }
        }
        if let Some(&slot) = key.get(pos) {
            for (s, op, v) in &facts.cmps {
                if *s != slot {
                    continue;
                }
                let (side, incl) = match op {
                    CmpOp::Gt => (&mut u.lower, false),
                    CmpOp::Ge => (&mut u.lower, true),
                    CmpOp::Lt => (&mut u.upper, false),
                    CmpOp::Le => (&mut u.upper, true),
                    _ => continue,
                };
                if side.is_none() {
                    *side = Some((v, incl));
                    u.answered += 1;
                }
            }
        }
    }
    if let Some(pos) = next
        && u.lead_in.is_none()
        && u.lower.is_none()
        && u.upper.is_none()
    {
        let descs: Vec<bool> = icols[pos..].iter().map(|c| c.desc).collect();
        if let Some(k) = crate::keyset::of(&facts.ors, &key[pos..], &descs) {
            // The range holds the conjunct's rows only, NULLs of the columns aside.
            let cols = &icols[pos..pos + k.values.len()];
            if k.exact && cols.iter().all(|c| !c.nullable) {
                u.answered += 1;
            }
            u.keyset = Some(k);
        }
    }
    let bounded = u.lower.is_some() || u.upper.is_some() || u.keyset.is_some();
    u.order = key_order(facts, key, icols, u.fixed(), bounded);
    u
}

impl KeyUse<'_> {
    /// The key columns each range of the read pins: the equalities, and an `IN` set's.
    fn fixed(&self) -> usize {
        self.eq.len() + usize::from(self.lead_in.is_some()) + self.tail.len()
    }
}

/// Whether reading the key from position `m` on gives the order of the sort's leading keys
/// (at least one), and in which direction; sort keys on columns the equalities pin are
/// skipped. `bounded`: a range bounds the column at `m`.
fn key_order(
    facts: &Facts,
    key: &[usize],
    icols: &[IndexColumn],
    m: usize,
    bounded: bool,
) -> Option<(bool, usize)> {
    let order = facts.order.as_ref()?;
    let mut next = m;
    let mut reverse = None;
    for (slot, o) in order {
        if key[..m].contains(slot) {
            continue;
        }
        if key.get(next) != Some(slot) {
            // The keys after are left to the sort, which reads ties on these.
            break;
        }
        let col = &icols[next];
        // Read forward, an ascending column gives `ASC NULLS FIRST` and a descending one
        // `DESC NULLS LAST`; read backward, the reverse of each.
        // A bound on the column leaves its NULLs out, wherever the sort places them.
        let exact = matches!(o, Order::Asc | Order::Desc) || (bounded && next == m);
        if !exact && col.nullable {
            break;
        }
        let r = o.is_desc() != col.desc;
        if *reverse.get_or_insert(r) != r {
            break;
        }
        next += 1;
    }
    (next > m).then(|| (reverse.unwrap_or(false), next - m))
}

/// What a key expression gives for a key column of type `dt`.
enum KeyValue {
    Value(Value),
    /// `NULL`: no key equals it.
    Null,
    /// A value the column's type does not hold: the comparison decides, so the path is not
    /// taken.
    Foreign,
}

fn key_value(e: &TypedExpr, dt: DataType, env: &Env<'_>) -> Result<KeyValue> {
    use rizzdb_core::TargetCmp;
    let v = eval_row(e, &[], &[], env)?;
    if v == Value::Null {
        return Ok(KeyValue::Null);
    }
    Ok(match dt.coerce_cmp_for_target(&v, CmpOp::Eq) {
        TargetCmp::Exact(ev) => KeyValue::Value(ev),
        TargetCmp::AlwaysFalse => KeyValue::Null,
        TargetCmp::Bound { .. } | TargetCmp::AlwaysTrue | TargetCmp::Unusable => KeyValue::Foreign,
    })
}

/// A resolved key part, or `Err(read)`: `Some(Nothing)` when no row matches, `None` when the
/// path is not taken.
type Resolved<T> = std::result::Result<T, Option<Read>>;

/// The values of `exprs` for columns of types `dts`; `Err(read)` when the path reads nothing
/// or is not taken.
fn key_values(
    exprs: &[&TypedExpr],
    dts: impl Iterator<Item = DataType>,
    env: &Env<'_>,
) -> Result<Resolved<Vec<Value>>> {
    let mut out = Vec::with_capacity(exprs.len());
    for (e, dt) in exprs.iter().zip(dts) {
        match key_value(e, dt, env)? {
            KeyValue::Value(v) => out.push(v),
            KeyValue::Null => return Ok(Err(Some(Read::Nothing))),
            KeyValue::Foreign => return Ok(Err(None)),
        }
    }
    Ok(Ok(out))
}

/// Evaluates composite keyset tuple values (`(a, b) > (x, y)`): every component must coerce
/// losslessly to an exact value in its column type; otherwise falls back to residual filtering
/// rather than folding to `Read::Nothing`.
fn keyset_values(
    exprs: &[&TypedExpr],
    dts: impl Iterator<Item = DataType>,
    env: &Env<'_>,
) -> Result<Option<Vec<Value>>> {
    use rizzdb_core::TargetCmp;
    let mut out = Vec::with_capacity(exprs.len());
    for (e, dt) in exprs.iter().zip(dts) {
        let v = eval_row(e, &[], &[], env)?;
        if v == Value::Null {
            return Ok(None);
        }
        match dt.coerce_cmp_for_target(&v, CmpOp::Eq) {
            TargetCmp::Exact(ev) => out.push(ev),
            TargetCmp::Bound { .. }
            | TargetCmp::AlwaysTrue
            | TargetCmp::AlwaysFalse
            | TargetCmp::Unusable => return Ok(None),
        }
    }
    Ok(Some(out))
}

type ResolvedBound = (Option<(Value, bool)>, bool);

/// A bound of the key's next column: `Ok((bound, always_true))`, `Err(..)` as [`key_values`].
fn bound_value(
    b: Option<(&TypedExpr, bool)>,
    is_lower: bool,
    dt: DataType,
    env: &Env<'_>,
) -> Result<Resolved<ResolvedBound>> {
    use rizzdb_core::TargetCmp;
    let Some((e, incl)) = b else {
        return Ok(Ok((None, false)));
    };
    let v = eval_row(e, &[], &[], env)?;
    if v == Value::Null {
        return Ok(Err(Some(Read::Nothing)));
    }
    let op = match (is_lower, incl) {
        (true, true) => CmpOp::Ge,
        (true, false) => CmpOp::Gt,
        (false, true) => CmpOp::Le,
        (false, false) => CmpOp::Lt,
    };
    Ok(match dt.coerce_cmp_for_target(&v, op) {
        TargetCmp::Exact(ev) => Ok((Some((ev, incl)), false)),
        TargetCmp::Bound { value, op: bop } => {
            Ok((Some((value, matches!(bop, CmpOp::Le | CmpOp::Ge))), false))
        }
        TargetCmp::AlwaysFalse => Err(Some(Read::Nothing)),
        TargetCmp::AlwaysTrue => Ok((None, true)),
        TargetCmp::Unusable => Err(None),
    })
}

/// The values of an `IN` set for a key column of type `dt`, sorted and distinct, `NULL`s and
/// out-of-range/impossible values dropped; `None` when one is unusable (the filter decides).
fn member_values(members: &[Member], dt: DataType, env: &Env<'_>) -> Result<Option<Vec<Value>>> {
    use rizzdb_core::TargetCmp;
    let mut out = Vec::with_capacity(members.len());
    for m in members {
        let v = match m {
            // A bare parameter is its value: nothing to evaluate.
            Member::Expr(e @ TypedExpr::Param { index, .. }) => {
                match env.params.get(index.wrapping_sub(1)) {
                    Some(v) => v.clone(),
                    None => eval_row(e, &[], &[], env)?,
                }
            }
            Member::Expr(e) => eval_row(e, &[], &[], env)?,
            Member::Value(v) => v.clone(),
        };
        if v == Value::Null {
            continue;
        }
        match dt.coerce_cmp_for_target(&v, CmpOp::Eq) {
            TargetCmp::Exact(ev) => out.push(ev),
            TargetCmp::AlwaysFalse => continue,
            TargetCmp::Bound { .. } | TargetCmp::AlwaysTrue | TargetCmp::Unusable => {
                return Ok(None);
            }
        }
    }
    if out.len() > 1 {
        out.sort();
        out.dedup();
    }
    Ok(Some(out))
}

fn bound_of(b: Option<&(Value, bool)>) -> Bound<&Value> {
    match b {
        None => Bound::Unbounded,
        Some((v, true)) => Bound::Included(v),
        Some((v, false)) => Bound::Excluded(v),
    }
}

/// The table the scan reads, as the path chooser sees it.
pub(crate) struct Target<'a> {
    pub def: &'a TableDef,
    pub slots: &'a [ColumnId],
    /// Columns the columnar scan reads (including shredded JSON sub-columns).
    pub read_cols: usize,
    /// Effective per-row fetch column weight for non-scan point/bitmap/index reads (includes
    /// full JSON document reconstruction when shredded projections fall back to `&t.fetch`).
    pub fetch_cols: usize,
    /// Its primary key, as [`PkKey::of`] gives it.
    pub pk: Option<&'a PkKey>,
    /// Whether the read may run the filter on the rows it reads ([`Read::Stop`]).
    pub filters: bool,
}

/// A table's primary key as the key read uses it: the key columns' slots, index columns and
/// types.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct PkKey {
    slots: Vec<usize>,
    icols: Vec<IndexColumn>,
    dts: Vec<DataType>,
}

impl PkKey {
    /// The key of `def` read through `slots`, or `None` when it has none a key read uses.
    pub(crate) fn of(def: &TableDef, slots: &[ColumnId]) -> Option<Self> {
        if def.primary_key.is_empty() {
            return None;
        }
        let key = key_slots(def, slots, &def.primary_key)?;
        let icols: Vec<IndexColumn> = def
            .primary_key
            .iter()
            .map(|c| IndexColumn::of(def, *c))
            .collect();
        let dts = icols.iter().map(|c| c.data_type).collect();
        Some(Self {
            slots: key,
            icols,
            dts,
        })
    }
}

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
    // The cost of a read in order that runs the filter until `n` rows of each of `ranges`
    // ranges pass it, `entries` in them: walking the entries, and fetching the rows the
    // prefilter keeps of them.
    let stop_cost =
        |n: usize, ranges: usize, entries: u64, answered: usize, eqs: usize, pre: Option<f64>| {
            let residual = facts.conjuncts.saturating_sub(answered);
            let fetched = stop_entries(n, residual, eqs, entries)
                .saturating_mul(ranges as u64)
                .min(entries);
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
    // mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
                let ids = j.set.iter().map(RowId::new).collect();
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
        let ids = set.iter().map(RowId::new).collect();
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
        let IndexKind::Ordered { columns, .. } = &idx.kind else {
            continue;
        };
        if !storage.index_readable(idx.id) {
            continue;
        }
        let Some(key) = key_slots(def, t.slots, columns) else {
            continue;
        };
        let icols = idx.ordered_index_columns(def);
        let u = key_use(facts, &key, &icols);
        let Some((ranges, keep_rows, bounds_exact)) = index_ranges(&icols, &u, facts, keep, env)?
        else {
            continue;
        };
        let Some(ranges) = ranges else {
            return Ok((Read::Nothing, base_rows.is_some()));
        };
        // The estimate counts whole blocks of entries: below `RANGE_ESTIMATE_MIN_ENTRIES` over
        // all the ranges it says nothing, and each range is taken as one entry — unless the read
        // spans the whole index (`u.answered == 0`), whose size is `rows`.
        let mut estimated = 0u64;
        for r in &ranges {
            let e = storage.index_range_estimate(idx.id, r).unwrap_or(0);
            estimated = estimated.saturating_add(e);
        }
        let (mut unknown, mut entries) = if u.answered == 0 {
            (false, rows)
        } else if estimated < RANGE_ESTIMATE_MIN_ENTRIES {
            (true, ranges.len() as u64)
        } else {
            (false, estimated)
        };
        let stop_rule = match keep_rows.clone() {
            Some((n, reverse, tie, has_residual)) if has_residual || base_rows.is_some() => {
                Some((n, reverse, tie))
            }
            _ => None,
        };
        if let Some((n, reverse, tie)) = stop_rule {
            if !t.filters {
                // Without the filter the read keeps every row of its ranges: none when they
                // are the whole index.
                if u.answered == 0 || base_rows.is_some() {
                    continue;
                }
            } else {
                let bounded_cols = u
                    .keyset
                    .as_ref()
                    .map_or(usize::from(u.lower.is_some() || u.upper.is_some()), |k| {
                        k.values.len()
                    });
                let key_bound_end = (u.fixed() + bounded_cols).min(key.len());
                let pre = prefilter(
                    &key,
                    tie.start,
                    key_bound_end,
                    u.answered,
                    bounds_exact,
                    entries,
                );
                let answered = (u.answered + pre.as_ref().map_or(0, |p| p.1)).min(facts.conjuncts);
                let eqs = facts.equalities_off(&key[..tie.start]);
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
                let bound = stop_entries(n, facts.conjuncts - u.answered, eqs, u64::MAX)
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
        let (cost, _) = price(entries, u.answered);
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
            let bounded = u
                .keyset
                .as_ref()
                .map_or(usize::from(u.lower.is_some() || u.upper.is_some()), |k| {
                    k.values.len()
                });
            let exact = bounds_exact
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
fn bitmap_conds(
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
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct BitmapConds {
    scan: BitmapScan,
    slots: Vec<usize>,
    cond_answered: Vec<usize>,
    cond_candidates: Vec<u64>,
    candidates: u64,
    rows: u64,
}

impl BitmapConds {
    fn answered(&self) -> usize {
        self.cond_answered.iter().sum()
    }
}

/// The bitmap scan of `b` and its cost on the full scan's scale, `None` when the scan is
/// cheaper.
fn bitmap_price(facts: &Facts, t: &Target<'_>, b: &BitmapConds) -> Option<(BitmapScan, f64)> {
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
fn stop_entries(n: usize, residual: usize, eqs: usize, entries: u64) -> u64 {
    let eqs = eqs.min(residual);
    let pass = 10u64
        .pow(u32::try_from(eqs.min(4)).unwrap_or(4))
        .saturating_mul(1u64 << (residual - eqs).min(4));
    (n as u64).saturating_mul(pass).min(entries)
}

/// The rows the JSON-path bitmap indexes keep, the indexes, how many conjuncts they answer,
/// whether that is all of them, and the cost of reading the rows by id.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct JsonRows {
    set: Candidates,
    used: Vec<IndexId>,
    slots: Vec<usize>,
    answered: usize,
    exact: bool,
    cost: f64,
}

/// The rows the JSON-path bitmap indexes give for the JSON-path tests (the intersection over
/// the indexes) and their cost on the full scan's scale; `Err(Nothing)` when a test matches
/// nothing, `None` when no index answers a test or the scan is cheaper. A test whose value is
/// of another type than the path's is left to the filter.
fn json_read(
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
enum Members<'f> {
    One(&'f TypedExpr),
    Set(&'f [Member]),
}

/// The `(n, reverse, tie columns)` of an ordered read that keeps `n` rows: its order is the
/// sort's and a limit is known (conjuncts it does not answer are left to the filter).
fn stop_of(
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
fn index_stop(
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
    bounds_exact: bool,
) -> Option<(usize, bool, Range<usize>, bool)> {
    stop_of(u, facts, keep)
        .map(|(n, r, tie)| (n, r, tie, u.answered < facts.conjuncts || !bounds_exact))
}

type IndexRead = (
    Option<Vec<KeyRange>>,
    Option<(usize, bool, Range<usize>, bool)>,
    bool,
);

/// The ranges of ordered index `idx` for `u` (`Some((None, _, _))`: nothing matches), its keep
/// rule, and whether all range bounds are exact; `None` when the index is not usable.
fn index_ranges(
    icols: &[IndexColumn],
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
    env: &Env<'_>,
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
    if m == 0 && !bounded && u.keyset.is_none() && !has_stop {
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
        if m == 0 && lower.is_none() && upper.is_none() && !has_stop {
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
struct ExtremePrefilter {
    table: TableId,
    col: ColumnId,
    max: bool,
    rows: Arc<Candidates>,
}

/// Where `MIN` or `MAX` of a column is read: the first or last visible tuple of an ordered
/// index (including a table's primary-key ordered unique index) in a range, at `slot` of the
/// tuple, optionally prefiltered by an exact bitmap candidate set.
#[derive(Clone, Debug)]
pub(crate) struct Extreme {
    id: IndexId,
    range: KeyRange,
    reverse: bool,
    slot: usize,
    prefilter: Option<ExtremePrefilter>,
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
fn read_extreme_from_rows(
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
type KeyCmp = (ColumnId, CmpOp, Value);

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
fn json_preds_for_col(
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
fn scalar_bitmap_pos(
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
fn json_bitmap_idx(indexes: &[rizzdb_core::IndexDef], col: ColumnId) -> Option<(IndexId, String)> {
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
struct ResolvedCondAggs {
    counts: Vec<FacetIndexColumn>,
    item_col_idx: Vec<Option<usize>>,
    names: Vec<String>,
}

/// Resolves the distinct unbanded bitmap index positions needed by `items`.
fn resolve_cond_agg_columns(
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
struct BandedCountPlan {
    index_id: IndexId,
    index_name: String,
    pos: u8,
    col: ColumnId,
    lower: Bound<Value>,
    upper: Bound<Value>,
    interior_bands: Vec<Value>,
    edge_bands: Vec<Value>,
    /// Remaining conjuncts (non-banded scalar bitmap conditions) to intersect with.
    other_conds: Vec<FacetSelect>,
    /// Whether `facts` also has JSON predicates to intersect via `json_read`.
    has_json: bool,
}

/// Plans a `BANDS(...)` bitmap count when `facts` has range/equality predicates on one banded
/// bitmap column and every other conjunct is answered by scalar/JSON bitmap indexes.
fn plan_banded_bitmap_count(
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
fn extreme_prefix(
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
fn tighter(a: Bound<Value>, b: Bound<Value>, lower: bool) -> Bound<Value> {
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
fn no_keys() -> KeyRange {
    let k = rizzdb_core::Key::from_bytes(&[]);
    KeyRange {
        lower: Bound::Excluded(k.clone()),
        upper: Bound::Excluded(k),
    }
}

/// The end of the lowest-id readable ordered index (primary-key index first) that answers
/// `MIN`/`MAX` (`max`) of `col`.
fn index_extreme(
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
