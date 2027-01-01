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

mod bitmap;
mod choose;

pub(crate) use bitmap::*;
pub(crate) use choose::*;

/// The rows a table without an estimate is assumed to hold.
pub(super) const ASSUMED_ROWS: u64 = 1 << 20;

/// The fewest entries an ordered-range estimate must count to be told from a small range.
pub(super) const RANGE_ESTIMATE_MIN_ENTRIES: u64 = 4096;

/// What the filter and the sort say about the table's columns.
#[derive(Clone, Debug, Default)]
pub(crate) struct Facts {
    /// Conjuncts comparing a column with a constant or parameter: `(slot, op, value)`, the
    /// operator as seen from the column.
    pub(super) cmps: Vec<(usize, CmpOp, TypedExpr)>,
    /// Conjuncts comparing a non-column expression with a constant or parameter:
    /// `(expr, op, value)`, the operator as seen from `expr` (`docs/internals/indexes-and-segments.md`).
    pub(super) expr_cmps: Vec<(TypedExpr, CmpOp, TypedExpr)>,
    /// Conjuncts `column IN (...)`, or an `OR` of equalities of one column: `(slot, members)`.
    pub(super) ins: Vec<(usize, Vec<Member>)>,
    /// Conjuncts `expr IN (...)` for non-column expressions (`docs/internals/indexes-and-segments.md`).
    pub(super) expr_ins: Vec<(TypedExpr, Vec<Member>)>,
    /// Conjuncts testing a scalar at a JSON path of a column.
    pub(super) json: Vec<JsonFact>,
    /// Conjuncts eligible for native `JSONB` path-level selectivity estimation (`docs/internals/query-execution.md`).
    pub(super) jsonb_preds: Vec<TypedExpr>,
    /// The other `OR` conjuncts (keyset bounds among them).
    pub(super) ors: Vec<TypedExpr>,
    /// Conjuncts `column [NOT] LIKE 'pattern'`: `(slot, pattern, negated)`.
    pub(super) likes: Vec<(usize, String, bool)>,
    /// Every top-level filter conjunct, retained for partial-index predicate implication
    /// (`docs/internals/indexes-and-segments.md`).
    pub(super) raw_conjuncts: Vec<TypedExpr>,
    /// How many conjuncts the filter has.
    pub(crate) conjuncts: usize,
    /// The sort keys as table slots, when every key is a plain column.
    pub(super) order: Option<Vec<(usize, Order)>>,
    /// The sort keys as bound expressions (enables `ORDER BY expr LIMIT n` on expression indexes;
    /// `docs/internals/indexes-and-segments.md`).
    pub(super) order_exprs: Vec<(TypedExpr, Order)>,
    /// Whether a limit may stop the read at the first rows of a matching order (no
    /// `DISTINCT`, and the plan has a limit).
    pub(super) limited: bool,
}

/// A conjunct testing the scalar at `path` of the JSON column at `slot`, read as `target`
/// (`JSON_TEXT(col, 'path') = v`, `JSON_INT(col, 'path') IN (...)`, ...).
#[derive(Clone, Debug)]
pub(super) struct JsonFact {
    pub(super) slot: usize,
    pub(super) path: String,
    pub(super) target: DataType,
    pub(super) test: JsonTest,
}

#[derive(Clone, Debug)]
pub(super) enum JsonTest {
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
pub(super) fn has_param(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Param { .. } => true,
        TypedExpr::Cast { expr, .. } | TypedExpr::Neg { expr, .. } => has_param(expr),
        _ => false,
    }
}

/// Unwraps lossless, strictly order-preserving `CAST(col AS T)` layers around a depth-0 column
/// reference (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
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

/// Returns `true` if `e` involves a `TIMESTAMPTZ` cast or session-timezone-dependent function
/// that must not be folded at plan time under a dummy UTC context (`docs/internals/sql-and-types.md`).
fn is_tz_dependent_expr(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Cast { expr, target } => {
            let out = target.output_data_type();
            let src = expr.describe_data_type();
            matches!(
                out,
                DataType::Timestamptz | DataType::Array(rizzdb_core::ArrayElemType::Timestamptz)
            ) || matches!(
                src,
                Some(
                    DataType::Timestamptz
                        | DataType::Array(rizzdb_core::ArrayElemType::Timestamptz)
                )
            ) || is_tz_dependent_expr(expr)
        }
        TypedExpr::Neg { expr, .. } | TypedExpr::Not(expr) | TypedExpr::IsNull(expr) => {
            is_tz_dependent_expr(expr)
        }
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::And(lhs, rhs)
        | TypedExpr::Or(lhs, rhs) => is_tz_dependent_expr(lhs) || is_tz_dependent_expr(rhs),
        TypedExpr::Func { name, args, .. } => {
            matches!(
                name.as_str(),
                "DATE_TRUNC"
                    | "EXTRACT"
                    | "DATE_PART"
                    | "CURRENT_DATE"
                    | "NOW"
                    | "CURRENT_TIMESTAMP"
            ) || args.iter().any(is_tz_dependent_expr)
        }
        _ => false,
    }
}

/// Evaluates a parameter-free constant expression (`Literal`, `Cast`, `Neg`) at plan time.
pub(super) fn eval_const_expr(e: &TypedExpr) -> Option<Value> {
    if has_param(e) || !is_const_or_param(e) || is_tz_dependent_expr(e) {
        return None;
    }
    let ctx = crate::QueryCtx::new(usize::MAX, 0);
    let env = Env {
        params: crate::expr::EnvRef::Borrowed(&[]),
        rc: &ctx,
        catalog_funcs: None,
        scans: crate::expr::EnvRef::Borrowed(&[]),
        cte_tables: None,
        init_plans: None,
    };
    eval_row(e, &[], &[], &env).ok()
}

/// The JSON-path test conjunct `c` is.
pub(super) fn json_fact(c: &TypedExpr) -> Option<JsonFact> {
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
pub(super) enum Member {
    Expr(TypedExpr),
    Value(Value),
}

/// The keys of a point read that answers the whole filter: its only conjunct pins one
/// column (`col = v`, `col IN (...)`).
#[derive(Clone, Debug)]
pub(crate) struct Points(Vec<Member>);

impl Points {
    /// The keys for a key column of type `dt`, sorted and distinct, `NULL`s dropped; `None`
    /// when one is of another type (the filter decides).
    pub(crate) fn values(&self, dt: DataType, env: &Env<'_>) -> Result<Option<Vec<Value>>> {
        member_values(&self.0, dt, env)
    }
}

/// `col = a OR col = b OR ...` over one column: its slot and the values.
pub(super) fn or_of_equalities(e: &TypedExpr) -> Option<(usize, Vec<Member>)> {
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
/// parameter expression (`docs/internals/sql-and-types.md`).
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
pub(super) fn bounds(op: CmpOp, v: Value) -> Option<(Bound<Value>, Bound<Value>)> {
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
pub(super) fn empty_value_range(column: ColumnId, dt: DataType) -> ValueRange {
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
    pub(super) column: ColumnId,
    pub(super) op: CmpOp,
    pub(super) expr: TypedExpr,
    pub(super) dt: DataType,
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
    pub(super) fn equalities_off(&self, pinned: &[usize]) -> usize {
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
    pub(super) fn in_ranges(&self, def: &TableDef, slots: &[ColumnId]) -> Vec<ValueRange> {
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

    /// The facts of `filter` and the sort keys (`order`: plain column slots; `order_exprs`: full
    /// sort expressions for expression-index pushdown).
    pub(crate) fn new(
        filter: Option<&TypedExpr>,
        order: Option<Vec<(usize, Order)>>,
        order_exprs: Vec<(TypedExpr, Order)>,
        limited: bool,
    ) -> Self {
        let mut facts = Self {
            order,
            order_exprs,
            limited,
            ..Self::default()
        };
        let Some(filter) = filter else {
            return facts;
        };
        for c in conjuncts(filter) {
            facts.conjuncts += 1;
            facts.raw_conjuncts.push(c.clone());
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
                facts.jsonb_preds.push(c.clone());
                if let TypedExpr::Cmp { op, lhs, rhs } = c
                    && *op != CmpOp::Ne
                {
                    if is_const_or_param(rhs) && !is_const_or_param(lhs) {
                        facts
                            .expr_cmps
                            .push(((**lhs).clone(), *op, (**rhs).clone()));
                    } else if is_const_or_param(lhs) && !is_const_or_param(rhs) {
                        facts
                            .expr_cmps
                            .push(((**rhs).clone(), op.flipped(), (**lhs).clone()));
                    }
                } else if let TypedExpr::Func { name, args, .. } = c
                    && name == "PG_IN_LIST"
                    && args.len() > 1
                    && args[1..].iter().all(is_const_or_param)
                {
                    let members = args[1..].iter().cloned().map(Member::Expr).collect();
                    facts.expr_ins.push((args[0].clone(), members));
                }
            } else if let TypedExpr::InSet {
                expr,
                values,
                negated: false,
            } = c
                && !values.is_empty()
            {
                let members = values.values().iter().cloned().map(Member::Value).collect();
                facts.expr_ins.push(((**expr).clone(), members));
            } else if let TypedExpr::Func { name, args, .. } = c
                && name == "PG_IN_LIST"
                && args.len() > 1
                && args[1..].iter().all(is_const_or_param)
            {
                let members = args[1..].iter().cloned().map(Member::Expr).collect();
                facts.expr_ins.push((args[0].clone(), members));
            } else if let TypedExpr::Cmp { op, lhs, rhs } = c
                && *op != CmpOp::Ne
            {
                if is_const_or_param(rhs) && !is_const_or_param(lhs) {
                    facts
                        .expr_cmps
                        .push(((**lhs).clone(), *op, (**rhs).clone()));
                } else if is_const_or_param(lhs) && !is_const_or_param(rhs) {
                    facts
                        .expr_cmps
                        .push(((**rhs).clone(), op.flipped(), (**lhs).clone()));
                }
                if is_jsonb_stats_candidate(c) {
                    facts.jsonb_preds.push(c.clone());
                }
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
            } else if is_jsonb_stats_candidate(c) {
                facts.jsonb_preds.push(c.clone());
            }
        }
        facts
    }
}

// recursion-bounded: expression depth is capped at parse time (`MAX_EXPR_DEPTH`).
fn is_jsonb_stats_candidate(c: &TypedExpr) -> bool {
    match c {
        TypedExpr::Cmp { lhs, rhs, .. } => {
            crate::jsonb_selectivity::resolve_jsonb_chain(lhs).is_some()
                || crate::jsonb_selectivity::resolve_jsonb_chain(rhs).is_some()
        }
        TypedExpr::IsNull(inner) => crate::jsonb_selectivity::resolve_jsonb_chain(inner).is_some(),
        TypedExpr::Not(inner) => is_jsonb_stats_candidate(inner),
        TypedExpr::InSet { expr, .. } => {
            crate::jsonb_selectivity::resolve_jsonb_chain(expr).is_some()
        }
        TypedExpr::Func { name, args, .. } => {
            matches!(
                name.as_str(),
                "JSONB_EXISTS"
                    | "JSONB_EXISTS_ANY"
                    | "JSONB_EXISTS_ALL"
                    | "JSONB_CONTAINS"
                    | "JSONB_CONTAINED"
            ) || (name == "PG_IN_LIST"
                && args
                    .first()
                    .is_some_and(|a| crate::jsonb_selectivity::resolve_jsonb_chain(a).is_some()))
        }
        _ => false,
    }
}

/// Metered candidate row-id list backed by [`rizzdb_core::TrackedVec`], cheaply cloneable across
/// access-path candidates and automatically releasing its query budget on final drop (`ADR-0080`).
#[derive(Clone, Debug)]
pub(crate) struct RowIds(Arc<rizzdb_core::TrackedVec<RowId>>);

impl RowIds {
    /// Materializes `set` into a query-metered [`RowIds`] buffer.
    pub(crate) fn from_candidates(
        set: &Candidates,
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<Self> {
        rc.check_cancel()?;
        let cap = usize::try_from(set.len()).unwrap_or(usize::MAX);
        let mut vec =
            rizzdb_core::TrackedVec::try_with_capacity_query(cap, rc.tracked_resources())?;
        for id in set.iter() {
            vec.try_push(RowId::new(id))?;
        }
        Ok(Self(Arc::new(vec)))
    }
}

impl std::ops::Deref for RowIds {
    type Target = [RowId];

    fn deref(&self) -> &[RowId] {
        &self.0
    }
}

impl AsRef<[RowId]> for RowIds {
    fn as_ref(&self) -> &[RowId] {
        &self.0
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
    Rows(RowIds, Vec<IndexId>),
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
pub(super) struct KeyUse<'f> {
    pub(super) eq: Vec<&'f TypedExpr>,
    pub(super) lead_in: Option<&'f [Member]>,
    /// Equalities on the columns after an `IN` set's.
    pub(super) tail: Vec<&'f TypedExpr>,
    /// A keyset bound on the columns after the equalities, when no `IN` set or bound is.
    pub(super) keyset: Option<crate::keyset::Keyset<'f>>,
    pub(super) lower: Option<(&'f TypedExpr, bool)>,
    pub(super) upper: Option<(&'f TypedExpr, bool)>,
    /// How many conjuncts the key answers.
    pub(super) answered: usize,
    /// Whether the read in key order gives the order of the sort's leading keys:
    /// `Some(reverse)`, with the number of key columns after the fixed ones (the equalities
    /// and an `IN` set, one value per range) those keys name.
    pub(super) order: Option<(bool, usize)>,
}

/// The slots of key columns `cols`, or `None` when one is not a live column or the key holds
/// a column whose order or equality the key's encoding does not follow (`Float32`, `Float64`).
pub(super) fn key_slots(
    def: &TableDef,
    slots: &[ColumnId],
    cols: &[ColumnId],
) -> Option<Vec<usize>> {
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

pub(super) fn key_use<'f>(facts: &'f Facts, key: &[usize], icols: &[IndexColumn]) -> KeyUse<'f> {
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
    pub(super) fn fixed(&self) -> usize {
        self.eq.len() + usize::from(self.lead_in.is_some()) + self.tail.len()
    }
}

/// Whether reading the key from position `m` on gives the order of the sort's leading keys
/// (at least one), and in which direction; sort keys on columns the equalities pin are
/// skipped. `bounded`: a range bounds the column at `m`.
pub(super) fn key_order(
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

/// Resolved ordered-index key slot (plain table column slot or compiled expression key; `docs/internals/indexes-and-segments.md`).
enum KeyElem<'k> {
    Col(usize),
    Expr(&'k rizzdb_core::IndexExpr, DataType),
}

/// Matches `facts` against an ordered index's `keys` (plain columns and/or expressions;
/// `docs/internals/indexes-and-segments.md`). Returns `(plain_slot_ids, KeyUse)` where `plain_slot_ids` holds all plain column
/// slots in the index (for bitmap prefilter coordination), or `None` if any key is unusable
/// (`Float32`/`Float64` or unmapped plain column).
pub(super) fn key_use_for_keys<'f>(
    facts: &'f Facts,
    def: &TableDef,
    slots: &[ColumnId],
    keys: &[rizzdb_core::IndexKey],
    icols: &[IndexColumn],
) -> Option<(Vec<usize>, KeyUse<'f>)> {
    let mut elems: Vec<KeyElem<'_>> = Vec::with_capacity(keys.len());
    let mut plain_slots: Vec<usize> = Vec::new();
    let mut all_plain = true;
    for (i, k) in keys.iter().enumerate() {
        let dt = icols.get(i)?.data_type;
        if matches!(dt, DataType::Float32 | DataType::Float64) {
            return None;
        }
        match k {
            rizzdb_core::IndexKey::Column(c) => {
                let _ = def.columns.get(c.index())?;
                let slot = slots.iter().position(|s| s == c)?;
                elems.push(KeyElem::Col(slot));
                plain_slots.push(slot);
            }
            rizzdb_core::IndexKey::Expr { expr, data_type } => {
                all_plain = false;
                elems.push(KeyElem::Expr(expr, *data_type));
            }
        }
    }
    if all_plain {
        let u = key_use(facts, &plain_slots, icols);
        return Some((plain_slots, u));
    }

    let find_eq = |elem: &KeyElem<'_>| -> Option<&'f TypedExpr> {
        match elem {
            KeyElem::Col(slot) => facts
                .cmps
                .iter()
                .find(|(s, op, _)| s == slot && *op == CmpOp::Eq)
                .map(|(_, _, v)| v),
            KeyElem::Expr(ix_expr, expected_dt) => facts
                .expr_cmps
                .iter()
                .find(|(e, op, _)| {
                    *op == CmpOp::Eq
                        && rizzdb_sql::implication::typed_expr_matches_index_expr(
                            e,
                            ix_expr,
                            *expected_dt,
                            slots,
                        )
                })
                .map(|(_, _, v)| v),
        }
    };
    let find_in = |elem: &KeyElem<'_>| -> Option<&'f [Member]> {
        match elem {
            KeyElem::Col(slot) => facts
                .ins
                .iter()
                .find(|(s, _)| s == slot)
                .map(|(_, m)| m.as_slice()),
            KeyElem::Expr(ix_expr, expected_dt) => facts
                .expr_ins
                .iter()
                .find(|(e, _)| {
                    rizzdb_sql::implication::typed_expr_matches_index_expr(
                        e,
                        ix_expr,
                        *expected_dt,
                        slots,
                    )
                })
                .map(|(_, m)| m.as_slice()),
        }
    };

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
    for (pos, elem) in elems.iter().enumerate() {
        if let Some(v) = find_eq(elem) {
            u.eq.push(v);
            u.answered += 1;
            continue;
        }
        next = Some(pos);
        break;
    }
    if let Some(mut pos) = next {
        if let Some(values) = find_in(&elems[pos]) {
            u.lead_in = Some(values);
            u.answered += 1;
            pos += 1;
            while let Some(elem) = elems.get(pos) {
                let Some(v) = find_eq(elem) else {
                    break;
                };
                u.tail.push(v);
                u.answered += 1;
                pos += 1;
            }
        }
        if let Some(elem) = elems.get(pos) {
            let mut apply_bound = |op: CmpOp, v: &'f TypedExpr| {
                let (side, incl) = match op {
                    CmpOp::Gt => (&mut u.lower, false),
                    CmpOp::Ge => (&mut u.lower, true),
                    CmpOp::Lt => (&mut u.upper, false),
                    CmpOp::Le => (&mut u.upper, true),
                    _ => return,
                };
                if side.is_none() {
                    *side = Some((v, incl));
                    u.answered += 1;
                }
            };
            match elem {
                KeyElem::Col(slot) => {
                    for (s, op, v) in &facts.cmps {
                        if s == slot {
                            apply_bound(*op, v);
                        }
                    }
                }
                KeyElem::Expr(ix_expr, expected_dt) => {
                    for (e, op, v) in &facts.expr_cmps {
                        if rizzdb_sql::implication::typed_expr_matches_index_expr(
                            e,
                            ix_expr,
                            *expected_dt,
                            slots,
                        ) {
                            apply_bound(*op, v);
                        }
                    }
                }
            }
        }
    }
    let bounded = u.lower.is_some() || u.upper.is_some();
    u.order = key_order_for_elems(facts, slots, &elems, icols, u.fixed(), bounded);
    Some((plain_slots, u))
}

fn elem_matches_order_expr(elem: &KeyElem<'_>, expr: &TypedExpr, slots: &[ColumnId]) -> bool {
    match elem {
        KeyElem::Col(slot) => unwrap_lossless_column(expr) == Some(*slot),
        KeyElem::Expr(ix_expr, expected_dt) => {
            rizzdb_sql::implication::typed_expr_matches_index_expr(
                expr,
                ix_expr,
                *expected_dt,
                slots,
            )
        }
    }
}

fn key_order_for_elems(
    facts: &Facts,
    slots: &[ColumnId],
    elems: &[KeyElem<'_>],
    icols: &[IndexColumn],
    m: usize,
    bounded: bool,
) -> Option<(bool, usize)> {
    if facts.order_exprs.is_empty() {
        return None;
    }
    let mut next = m;
    let mut reverse = None;
    for (ord_expr, o) in &facts.order_exprs {
        if elems[..m]
            .iter()
            .any(|el| elem_matches_order_expr(el, ord_expr, slots))
        {
            continue;
        }
        let Some(target_elem) = elems.get(next) else {
            break;
        };
        if !elem_matches_order_expr(target_elem, ord_expr, slots) {
            break;
        }
        let col = &icols[next];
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
pub(super) enum KeyValue {
    Value(Value),
    /// `NULL`: no key equals it.
    Null,
    /// A value the column's type does not hold: the comparison decides, so the path is not
    /// taken.
    Foreign,
}

pub(super) fn key_value(e: &TypedExpr, dt: DataType, env: &Env<'_>) -> Result<KeyValue> {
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
pub(super) type Resolved<T> = std::result::Result<T, Option<Read>>;

/// The values of `exprs` for columns of types `dts`; `Err(read)` when the path reads nothing
/// or is not taken.
pub(super) fn key_values(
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
pub(super) fn keyset_values(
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

pub(super) type ResolvedBound = (Option<(Value, bool)>, bool);

/// A bound of the key's next column: `Ok((bound, always_true))`, `Err(..)` as [`key_values`].
pub(super) fn bound_value(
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
pub(super) fn member_values(
    members: &[Member],
    dt: DataType,
    env: &Env<'_>,
) -> Result<Option<Vec<Value>>> {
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

pub(super) fn bound_of(b: Option<&(Value, bool)>) -> Bound<&Value> {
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
pub(crate) struct PkKey {
    pub(super) slots: Vec<usize>,
    pub(super) icols: Vec<IndexColumn>,
    pub(super) dts: Vec<DataType>,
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
