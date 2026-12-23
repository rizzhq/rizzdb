//! Algebraic IR subquery decorrelation over `SlotId`-bound [`BoundSelect`] and [`TypedExpr`]
//! (`ADR-0062`).
//!
//! Replaces per-row AST cloning and synthetic `__corr_N` string rewrites for correlated `EXISTS`,
//! `NOT EXISTS`, `[NOT] IN (SELECT ...)`, and scalar aggregate subqueries with single-pass
//! `O(outer + inner)` hash semi/anti/in-map/grouped-agg plans indexed by integer [`crate::SlotId`]
//! coordinates.

use rizzdb_core::DataType;
use rizzdb_core::ast::{AggFunc, CmpOp};

use crate::ir::{BoundFrom, BoundSelect, ColumnBinding, TypedExpr};

/// One correlated equijoin key pair (`inner_expr = outer_expr`) extracted from a subquery's
/// `WHERE` clause.
///
/// `inner_expr` references only `depth == 0` slots of the subquery's input scope; `outer_expr`
/// has already been depth-shifted down by 1 so its `ColumnBinding`s address the outer query's
/// `depth == 0` input scope directly.
#[derive(Clone, Debug, PartialEq)]
pub struct CorrEquiKey {
    /// Expression evaluated on each inner row (`depth == 0` in subquery).
    pub inner_expr: TypedExpr,
    /// Expression evaluated on each outer row (`depth == 0` in outer query).
    pub outer_expr: TypedExpr,
}

/// An algebraically decorrelated correlated filter predicate (`WHERE` conjunct).
#[derive(Clone, Debug, PartialEq)]
pub enum DecorrelatedFilter {
    /// `EXISTS (SELECT ... FROM inner WHERE inner_k = outer_k AND residual)` or `NOT EXISTS`.
    HashSemiAnti {
        /// Inner bound query (scanned once with `residual_filter` only).
        inner: Box<BoundSelect>,
        /// Uncorrelated inner residual predicate (`depth == 0` only).
        residual_filter: Option<TypedExpr>,
        /// Non-empty equijoin key pairs connecting inner and outer scopes.
        keys: Vec<CorrEquiKey>,
        /// `true` for `NOT EXISTS`, `false` for `EXISTS`.
        negated: bool,
    },
    /// `lhs [NOT] IN (SELECT val FROM inner WHERE inner_k = outer_k AND residual)`.
    HashInSubquery {
        /// Left-hand expression evaluated on each outer row (`depth == 0`).
        lhs: TypedExpr,
        /// Inner bound query (scanned once with `residual_filter` only).
        inner: Box<BoundSelect>,
        /// Uncorrelated inner residual predicate (`depth == 0` only).
        residual_filter: Option<TypedExpr>,
        /// Single projected value expression from the inner query (`depth == 0`).
        inner_value: TypedExpr,
        /// Non-empty equijoin key pairs connecting inner and outer scopes.
        keys: Vec<CorrEquiKey>,
        /// `true` for `NOT IN`, `false` for `IN`.
        negated: bool,
    },
}

/// An algebraically decorrelated correlated scalar aggregate subquery:
/// `(SELECT AGG(arg) FROM inner WHERE inner_k = outer_k AND residual)`.
#[derive(Clone, Debug, PartialEq)]
pub struct DecorrelatedScalarAgg {
    /// Inner bound query (scanned once with `residual_filter` only).
    pub inner: Box<BoundSelect>,
    /// Uncorrelated inner residual predicate (`depth == 0` only).
    pub residual_filter: Option<TypedExpr>,
    /// Aggregate function (`Count`, `CountDistinct`, `Sum`, `SumDistinct`, `Avg`, `AvgDistinct`,
    /// `Min`, `Max`).
    pub func: AggFunc,
    /// Optional aggregate input expression (`None` for `COUNT(*)`, `depth == 0` only).
    pub arg: Option<TypedExpr>,
    /// Output [`DataType`] of the aggregate.
    pub output_type: DataType,
    /// Non-empty equijoin key pairs connecting inner and outer scopes.
    pub keys: Vec<CorrEquiKey>,
}

/// Returns `true` if `expr` references any enclosing outer scope (`depth > 0`) directly or via a
/// nested bound subquery whose `outer_refs` cross into an enclosing scope.
#[must_use]
pub fn expr_has_outer_refs(expr: &TypedExpr) -> bool {
    expr_min_outer_depth(expr, 1)
}

fn expr_min_outer_depth(expr: &TypedExpr, min_depth: u16) -> bool {
    match expr {
        TypedExpr::Column(b) => b.depth >= min_depth,
        TypedExpr::UnresolvedColumn(_) | TypedExpr::Literal(..) | TypedExpr::Param { .. } => false,
        TypedExpr::Cast { expr: e, .. }
        | TypedExpr::Neg { expr: e, .. }
        | TypedExpr::Not(e)
        | TypedExpr::IsNull(e)
        | TypedExpr::InSet { expr: e, .. } => expr_min_outer_depth(e, min_depth),
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::And(lhs, rhs)
        | TypedExpr::Or(lhs, rhs) => {
            expr_min_outer_depth(lhs, min_depth) || expr_min_outer_depth(rhs, min_depth)
        }
        TypedExpr::Like { expr, pattern, .. } => {
            expr_min_outer_depth(expr, min_depth) || expr_min_outer_depth(pattern, min_depth)
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_min_outer_depth(e, min_depth))
                || branches.iter().any(|(w, t)| {
                    expr_min_outer_depth(w, min_depth) || expr_min_outer_depth(t, min_depth)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_min_outer_depth(e, min_depth))
        }
        TypedExpr::Func { args, .. } => args.iter().any(|a| expr_min_outer_depth(a, min_depth)),
        TypedExpr::Agg {
            arg,
            delim,
            filter,
            order_by,
            ..
        } => {
            arg.as_deref()
                .is_some_and(|a| expr_min_outer_depth(a, min_depth))
                || delim
                    .as_deref()
                    .is_some_and(|d| expr_min_outer_depth(d, min_depth))
                || filter
                    .as_deref()
                    .is_some_and(|f| expr_min_outer_depth(f, min_depth))
                || order_by
                    .as_deref()
                    .is_some_and(|obs| obs.iter().any(|o| expr_min_outer_depth(&o.expr, min_depth)))
        }
        TypedExpr::Window { .. } => {
            let mut hit = false;
            expr.for_each_child(|c| hit |= expr_min_outer_depth(c, min_depth));
            hit
        }
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            subquery.outer_refs.iter().any(|b| b.depth >= min_depth)
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            expr_min_outer_depth(expr, min_depth)
                || subquery.outer_refs.iter().any(|b| b.depth >= min_depth)
        }
    }
}

/// Returns `true` if `expr` references ONLY the immediate outer scope (`depth == 1`) and zero
/// inner (`depth == 0`) or grandparent (`depth > 1`) slots, and contains no subqueries or
/// aggregates.
fn is_pure_outer_depth_1(expr: &TypedExpr) -> bool {
    let mut saw_outer = false;
    fn check(expr: &TypedExpr, saw_outer: &mut bool) -> bool {
        match expr {
            TypedExpr::Column(b) => {
                if b.depth == 1 {
                    *saw_outer = true;
                    true
                } else {
                    false
                }
            }
            TypedExpr::Literal(..) => true,
            TypedExpr::UnresolvedColumn(_)
            | TypedExpr::Param { .. }
            | TypedExpr::Agg { .. }
            | TypedExpr::Window { .. }
            | TypedExpr::Exists { .. }
            | TypedExpr::InSubquery { .. }
            | TypedExpr::ScalarSubquery { .. }
            | TypedExpr::ArraySubquery { .. } => false,
            TypedExpr::Cast { expr: e, .. }
            | TypedExpr::Neg { expr: e, .. }
            | TypedExpr::Not(e)
            | TypedExpr::IsNull(e)
            | TypedExpr::InSet { expr: e, .. } => check(e, saw_outer),
            TypedExpr::BinOp { lhs, rhs, .. }
            | TypedExpr::Cmp { lhs, rhs, .. }
            | TypedExpr::And(lhs, rhs)
            | TypedExpr::Or(lhs, rhs) => check(lhs, saw_outer) && check(rhs, saw_outer),
            TypedExpr::Like { expr, pattern, .. } => {
                check(expr, saw_outer) && check(pattern, saw_outer)
            }
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.as_deref().is_none_or(|e| check(e, saw_outer))
                    && branches
                        .iter()
                        .all(|(w, t)| check(w, saw_outer) && check(t, saw_outer))
                    && else_expr.as_deref().is_none_or(|e| check(e, saw_outer))
            }
            TypedExpr::Func { args, .. } => args.iter().all(|a| check(a, saw_outer)),
        }
    }
    check(expr, &mut saw_outer) && saw_outer
}

/// Returns `true` if `expr` references ONLY the local scope (`depth == 0`) with no aggregates or
/// nested subqueries.
fn is_pure_local_scalar(expr: &TypedExpr) -> bool {
    match expr {
        TypedExpr::Column(b) => b.depth == 0,
        TypedExpr::Literal(..) => true,
        TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Param { .. }
        | TypedExpr::Agg { .. }
        | TypedExpr::Window { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => false,
        TypedExpr::Cast { expr: e, .. }
        | TypedExpr::Neg { expr: e, .. }
        | TypedExpr::Not(e)
        | TypedExpr::IsNull(e)
        | TypedExpr::InSet { expr: e, .. } => is_pure_local_scalar(e),
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::And(lhs, rhs)
        | TypedExpr::Or(lhs, rhs) => is_pure_local_scalar(lhs) && is_pure_local_scalar(rhs),
        TypedExpr::Like { expr, pattern, .. } => {
            is_pure_local_scalar(expr) && is_pure_local_scalar(pattern)
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.as_deref().is_none_or(is_pure_local_scalar)
                && branches
                    .iter()
                    .all(|(w, t)| is_pure_local_scalar(w) && is_pure_local_scalar(t))
                && else_expr.as_deref().is_none_or(is_pure_local_scalar)
        }
        TypedExpr::Func { name, args, .. } => {
            !is_agg_func_name(name) && args.iter().all(is_pure_local_scalar)
        }
    }
}

fn is_agg_func_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("STRING_AGG") || name.eq_ignore_ascii_case("STRING_AGG_DISTINCT")
}

/// Shifts every `ColumnBinding { depth: d, .. }` in `expr` down by 1 (`d - 1`) so an outer
/// expression extracted from a depth-1 subquery evaluates directly against the outer query's
/// `depth == 0` row.
fn shift_depth_down(expr: &TypedExpr) -> TypedExpr {
    match expr {
        TypedExpr::Column(b) => TypedExpr::Column(ColumnBinding {
            depth: b.depth.saturating_sub(1),
            ..*b
        }),
        TypedExpr::UnresolvedColumn(_) | TypedExpr::Literal(..) | TypedExpr::Param { .. } => {
            expr.clone()
        }
        TypedExpr::Cast { expr, target } => TypedExpr::Cast {
            expr: Box::new(shift_depth_down(expr)),
            target: target.clone(),
        },
        TypedExpr::Neg { expr, ty } => TypedExpr::Neg {
            expr: Box::new(shift_depth_down(expr)),
            ty: *ty,
        },
        TypedExpr::BinOp { op, lhs, rhs, ty } => TypedExpr::BinOp {
            op: *op,
            lhs: Box::new(shift_depth_down(lhs)),
            rhs: Box::new(shift_depth_down(rhs)),
            ty: *ty,
        },
        TypedExpr::Cmp { op, lhs, rhs } => TypedExpr::Cmp {
            op: *op,
            lhs: Box::new(shift_depth_down(lhs)),
            rhs: Box::new(shift_depth_down(rhs)),
        },
        TypedExpr::And(a, b) => {
            TypedExpr::And(Box::new(shift_depth_down(a)), Box::new(shift_depth_down(b)))
        }
        TypedExpr::Or(a, b) => {
            TypedExpr::Or(Box::new(shift_depth_down(a)), Box::new(shift_depth_down(b)))
        }
        TypedExpr::Not(a) => TypedExpr::Not(Box::new(shift_depth_down(a))),
        TypedExpr::IsNull(a) => TypedExpr::IsNull(Box::new(shift_depth_down(a))),
        TypedExpr::Like {
            expr,
            pattern,
            negated,
        } => TypedExpr::Like {
            expr: Box::new(shift_depth_down(expr)),
            pattern: Box::new(shift_depth_down(pattern)),
            negated: *negated,
        },
        TypedExpr::InSet {
            expr,
            values,
            negated,
        } => TypedExpr::InSet {
            expr: Box::new(shift_depth_down(expr)),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ty,
        } => TypedExpr::Case {
            operand: operand.as_deref().map(|e| Box::new(shift_depth_down(e))),
            branches: branches
                .iter()
                .map(|(w, t)| (shift_depth_down(w), shift_depth_down(t)))
                .collect(),
            else_expr: else_expr.as_deref().map(|e| Box::new(shift_depth_down(e))),
            ty: *ty,
        },
        TypedExpr::Func { name, args, ty } => TypedExpr::Func {
            name: name.clone(),
            args: args.iter().map(shift_depth_down).collect(),
            ty: *ty,
        },
        other => other.clone(),
    }
}

/// Checks whether two key types have exact 1:1 `SqlSetKey` equality parity with SQL `=`.
///
/// Defers `(Decimal, Float64)` to row-level `safe_sql_cmp` so PostgreSQL `numeric = float8`
/// rounding semantics remain 100% exact.
fn keys_hash_join_compatible(a: DataType, b: DataType) -> bool {
    if a == b {
        return true;
    }
    if (a.is_decimal() && matches!(b, DataType::Float32 | DataType::Float64))
        || (b.is_decimal() && matches!(a, DataType::Float32 | DataType::Float64))
    {
        return false;
    }
    DataType::comparable(a, b) || DataType::is_mixed_comparable(a, b)
}

fn split_typed_and<'a>(expr: &'a TypedExpr, out: &mut Vec<&'a TypedExpr>) {
    match expr {
        TypedExpr::And(a, b) => {
            split_typed_and(a, out);
            split_typed_and(b, out);
        }
        other => out.push(other),
    }
}

fn from_has_outer_refs(from: &BoundFrom) -> bool {
    match from {
        BoundFrom::Subquery { query, .. } => !query.outer_refs.is_empty(),
        BoundFrom::TableFunc { args, .. } => args.iter().any(expr_has_outer_refs),
        BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => false,
    }
}

fn expr_contains_agg(expr: &TypedExpr) -> bool {
    match expr {
        TypedExpr::Agg { .. } | TypedExpr::Window { .. } => true,
        TypedExpr::Column(_)
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Literal(..)
        | TypedExpr::Param { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => false,
        TypedExpr::Cast { expr: e, .. }
        | TypedExpr::Neg { expr: e, .. }
        | TypedExpr::Not(e)
        | TypedExpr::IsNull(e)
        | TypedExpr::InSet { expr: e, .. } => expr_contains_agg(e),
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::And(lhs, rhs)
        | TypedExpr::Or(lhs, rhs) => expr_contains_agg(lhs) || expr_contains_agg(rhs),
        TypedExpr::Like { expr, pattern, .. } => {
            expr_contains_agg(expr) || expr_contains_agg(pattern)
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.as_deref().is_some_and(expr_contains_agg)
                || branches
                    .iter()
                    .any(|(w, t)| expr_contains_agg(w) || expr_contains_agg(t))
                || else_expr.as_deref().is_some_and(expr_contains_agg)
        }
        TypedExpr::Func { name, args, .. } => {
            is_agg_func_name(name) || args.iter().any(expr_contains_agg)
        }
    }
}

fn order_by_has_agg_or_outer(order_by: &[crate::ir::BoundOrderItem]) -> bool {
    order_by.iter().any(|o| match &o.target {
        crate::ir::BoundOrderTarget::Expr(e) => expr_contains_agg(e) || expr_has_outer_refs(e),
        _ => false,
    })
}

/// Validates structural preconditions shared by all decorrelated subqueries and extracts
/// `(equijoin_keys, uncorrelated_residual_filter)` from `sub.filter`.
fn extract_decorrelatable_filter(
    sub: &BoundSelect,
) -> Option<(Vec<CorrEquiKey>, Option<TypedExpr>)> {
    if sub.from.is_none()
        || !sub.ctes.is_empty()
        || !sub.unions.is_empty()
        || !sub.group_by.is_empty()
        || sub.having.is_some()
        || sub.limit.is_some()
        || sub.offset.is_some()
        || sub.limit_expr.is_some()
        || sub.offset_expr.is_some()
    {
        return None;
    }
    if sub.outer_refs.is_empty() || sub.outer_refs.iter().any(|b| b.depth != 1) {
        return None;
    }
    if sub.from.as_ref().is_some_and(from_has_outer_refs) {
        return None;
    }
    for j in &sub.joins {
        // scope: a decorrelation bail-out, not a scoping rule.
        if j.natural
            || from_has_outer_refs(&j.right)
            || j.on.as_ref().is_some_and(expr_has_outer_refs)
        {
            return None;
        }
    }
    let filter = sub.filter.as_ref()?;
    let mut parts = Vec::new();
    split_typed_and(filter, &mut parts);
    let mut keys = Vec::new();
    let mut residuals = Vec::new();
    for part in parts {
        if !expr_has_outer_refs(part) {
            if !is_pure_local_scalar(part) {
                return None;
            }
            residuals.push(part.clone());
            continue;
        }
        let TypedExpr::Cmp {
            op: CmpOp::Eq,
            lhs,
            rhs,
        } = part
        else {
            return None;
        };
        let (inner_expr, outer_expr) = if is_pure_local_scalar(lhs) && is_pure_outer_depth_1(rhs) {
            (lhs.as_ref().clone(), shift_depth_down(rhs))
        } else if is_pure_local_scalar(rhs) && is_pure_outer_depth_1(lhs) {
            (rhs.as_ref().clone(), shift_depth_down(lhs))
        } else {
            return None;
        };
        let (Some(idt), Some(odt)) = (inner_expr.data_type(), outer_expr.data_type()) else {
            return None;
        };
        if !keys_hash_join_compatible(idt, odt) {
            return None;
        }
        keys.push(CorrEquiKey {
            inner_expr,
            outer_expr,
        });
    }
    if keys.is_empty() {
        return None;
    }
    Some((keys, crate::combine_typed_conjuncts(residuals)))
}

/// Attempts to algebraically decorrelate one correlated `WHERE` conjunct (`EXISTS`, `NOT EXISTS`,
/// `lhs IN (SELECT ...)`, `lhs NOT IN (SELECT ...)`) into a single-pass `SlotId`-indexed hash
/// plan (`DecorrelatedFilter`).
#[must_use]
pub fn try_decorrelate_filter(expr: &TypedExpr) -> Option<DecorrelatedFilter> {
    match expr {
        TypedExpr::Exists { subquery, negated } => {
            if subquery.projections.iter().any(|p| {
                expr_contains_agg(&p.expr)
                    || expr_has_outer_refs(&p.expr)
                    || crate::contains_srf(&p.expr)
            }) || order_by_has_agg_or_outer(&subquery.order_by)
            {
                return None;
            }
            let (keys, residual_filter) = extract_decorrelatable_filter(subquery)?;
            Some(DecorrelatedFilter::HashSemiAnti {
                inner: subquery.clone(),
                residual_filter,
                keys,
                negated: *negated,
            })
        }
        TypedExpr::InSubquery {
            expr: lhs,
            subquery,
            negated,
        } => {
            if !is_pure_local_scalar(lhs)
                || subquery.projections.len() != 1
                || order_by_has_agg_or_outer(&subquery.order_by)
            {
                return None;
            }
            let inner_val = &subquery.projections[0].expr;
            if expr_contains_agg(inner_val)
                || crate::contains_srf(inner_val)
                || !is_pure_local_scalar(inner_val)
            {
                return None;
            }
            let (keys, residual_filter) = extract_decorrelatable_filter(subquery)?;
            Some(DecorrelatedFilter::HashInSubquery {
                lhs: lhs.as_ref().clone(),
                inner: subquery.clone(),
                residual_filter,
                inner_value: inner_val.clone(),
                keys,
                negated: *negated,
            })
        }
        _ => None,
    }
}

/// Attempts to algebraically decorrelate a correlated scalar aggregate subquery
/// `(SELECT AGG(arg) FROM inner WHERE inner.k = outer.k AND ...)` into a single-pass
/// `SlotId`-indexed grouped hash aggregation (`DecorrelatedScalarAgg`).
#[must_use]
pub fn try_decorrelate_scalar_agg(expr: &TypedExpr) -> Option<DecorrelatedScalarAgg> {
    let TypedExpr::ScalarSubquery { subquery, .. } = expr else {
        return None;
    };
    if subquery.projections.len() != 1 {
        return None;
    }
    let TypedExpr::Agg {
        func,
        arg,
        delim: None,
        filter: None,
        order_by: None,
        ty,
    } = &subquery.projections[0].expr
    else {
        return None;
    };
    if matches!(
        func,
        AggFunc::BoolAnd
            | AggFunc::BoolOr
            | AggFunc::ArrayAgg
            | AggFunc::ArrayAggDistinct
            | AggFunc::StringAgg
            | AggFunc::StringAggDistinct
    ) {
        return None;
    }
    if let Some(a) = arg.as_deref()
        && !is_pure_local_scalar(a)
    {
        return None;
    }
    let (keys, residual_filter) = extract_decorrelatable_filter(subquery)?;
    Some(DecorrelatedScalarAgg {
        inner: subquery.clone(),
        residual_filter,
        func: *func,
        arg: arg.as_deref().cloned(),
        output_type: *ty,
        keys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CatalogLookup;
    use crate::coercion::bind_and_coerce_select;
    use crate::ir::{BindMode, SlotId};
    use crate::parser::{Statement, parse_sql};
    use rizzdb_core::{ColumnDef, ColumnId, TableDef, TableId, TableStorage};

    struct TestCatalog {
        tables: Vec<(TableId, TableDef)>,
    }

    impl TestCatalog {
        fn new() -> Self {
            let col = |name: &str, data_type: DataType, nullable: bool| ColumnDef {
                name: name.to_owned(),
                data_type,
                nullable,
            };
            let tbl = |id: u32, name: &str, columns: Vec<ColumnDef>| {
                let tid = TableId::new(id);
                (
                    tid,
                    TableDef {
                        id: tid,
                        name: name.to_owned(),
                        columns,
                        primary_key: vec![ColumnId::ZERO],
                        primary_key_index: None,
                        storage: TableStorage::Lsm,
                        evolution: Default::default(),
                        constraints: Default::default(),
                    },
                )
            };
            Self {
                tables: vec![
                    tbl(
                        1,
                        "orders",
                        vec![
                            col("id", DataType::Int64, false),
                            col("cust_id", DataType::Int64, false),
                            col("total", DataType::decimal(10, 2).unwrap(), true),
                        ],
                    ),
                    tbl(
                        2,
                        "items",
                        vec![
                            col("id", DataType::Int64, false),
                            col("order_id", DataType::Int64, false),
                            col("qty", DataType::Int64, false),
                            col("price", DataType::Float64, true),
                        ],
                    ),
                ],
            }
        }
    }

    impl CatalogLookup for TestCatalog {
        fn table_id(&self, name: &str) -> rizzdb_core::Result<TableId> {
            self.tables
                .iter()
                .find(|(_, d)| d.name == name)
                .map(|(id, _)| *id)
                .ok_or_else(|| rizzdb_core::Error::UnknownTableName {
                    name: name.to_owned(),
                })
        }

        fn table_def(&self, table: TableId) -> rizzdb_core::Result<std::sync::Arc<TableDef>> {
            self.tables
                .iter()
                .find(|(id, _)| *id == table)
                .map(|(_, d)| std::sync::Arc::new(d.clone()))
                .ok_or(rizzdb_core::Error::UnknownTable { table })
        }
    }

    fn bind(sql: &str) -> BoundSelect {
        let Statement::Select(sel) = parse_sql(sql).unwrap() else {
            panic!("expected SELECT");
        };
        let cat = TestCatalog::new();
        let mut params = [];
        bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap()
    }

    #[test]
    fn decorrelates_exists_not_exists_and_in_subqueries() {
        let b = bind(
            "SELECT o.id FROM orders o \
             WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id = o.id AND i.qty > 2)",
        );
        let plan = try_decorrelate_filter(b.filter.as_ref().unwrap()).unwrap();
        let DecorrelatedFilter::HashSemiAnti {
            keys,
            residual_filter,
            negated,
            ..
        } = plan
        else {
            panic!("expected HashSemiAnti");
        };
        assert!(!negated);
        assert_eq!(keys.len(), 1);
        assert!(
            matches!(keys[0].inner_expr, TypedExpr::Column(cb) if cb.slot == SlotId(1) && cb.depth == 0)
        );
        assert!(
            matches!(keys[0].outer_expr, TypedExpr::Column(cb) if cb.slot == SlotId(0) && cb.depth == 0)
        );
        assert!(residual_filter.is_some());

        let b_in = bind(
            "SELECT o.id FROM orders o \
             WHERE o.cust_id NOT IN (SELECT i.qty FROM items i WHERE i.order_id = o.id)",
        );
        let plan_in = try_decorrelate_filter(b_in.filter.as_ref().unwrap()).unwrap();
        assert!(matches!(
            plan_in,
            DecorrelatedFilter::HashInSubquery { negated: true, .. }
        ));
    }

    #[test]
    fn decorrelates_scalar_aggregate_and_rejects_non_equi_or_agg_exists() {
        let b = bind(
            "SELECT o.id, (SELECT SUM(i.qty) FROM items i WHERE i.order_id = o.id AND i.qty > 0) \
             FROM orders o",
        );
        let agg = try_decorrelate_scalar_agg(&b.projections[1].expr).unwrap();
        assert_eq!(agg.func, AggFunc::Sum);
        assert_eq!(agg.keys.len(), 1);
        assert!(agg.residual_filter.is_some());

        // Non-equi predicate must fall back cleanly (`None`).
        let non_equi = bind(
            "SELECT o.id FROM orders o \
             WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id < o.id)",
        );
        assert!(try_decorrelate_filter(non_equi.filter.as_ref().unwrap()).is_none());

        // `EXISTS (SELECT COUNT(*) ...)` always yields 1 row; must NOT decorrelate to semi-join.
        let agg_exists = bind(
            "SELECT o.id FROM orders o \
             WHERE EXISTS (SELECT COUNT(*) FROM items i WHERE i.order_id = o.id)",
        );
        assert!(try_decorrelate_filter(agg_exists.filter.as_ref().unwrap()).is_none());

        // `(Decimal, Float64)` cross-type key defers to exact row-level `safe_sql_cmp`.
        let dec_float = bind(
            "SELECT o.id FROM orders o \
             WHERE EXISTS (SELECT 1 FROM items i WHERE i.price = o.total)",
        );
        assert!(try_decorrelate_filter(dec_float.filter.as_ref().unwrap()).is_none());
    }
}
