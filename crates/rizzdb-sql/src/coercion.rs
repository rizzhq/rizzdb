//! Single SQL `TypeCoercion` analyzer pass over [`BoundSelect`] and [`TypedExpr`] (`ADR-0062`).
//!
//! Consumes the canonical coercion lattice from `rizzdb_core` (`BinaryTypeCoercer`,
//! `select_common_type_opt`, `CastTarget`) so `DESCRIBE`, logical planning, vectorized evaluation,
//! and row evaluation all observe identically typed expressions.

use rizzdb_core::{CastTarget, DataType, Value};

use crate::CatalogLookup;
use crate::ir::{
    BindMode, BindScope, BoundFrom, BoundJoin, BoundOrderItem, BoundOrderTarget, BoundProjection,
    BoundSelect, BoundUnionBranch, ColumnBinding, ExprType, ScopeId, SqlBinder, TypedExpr,
    agg_output_type,
};
use crate::parser::{ColRef, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr};

/// Stateless `TypeCoercion` analyzer pass over bound SQL IR (`ADR-0062`).
///
/// Guarantees idempotence: `coerce_select(coerce_select(s)) == coerce_select(s)` and
/// `coerce_expr(coerce_expr(e)) == coerce_expr(e)`.
pub struct TypeCoercer;

impl TypeCoercer {
    /// Runs type coercion over an entire [`BoundSelect`] tree (CTEs, `FROM` subqueries, `JOIN ON`,
    /// `WHERE`, `GROUP BY`, `HAVING`, `SELECT` projections, `ORDER BY`, and `UNION` branches) and
    /// recomputes [`BoundSelect::output_schema`].
    #[must_use]
    pub fn coerce_select(mut select: BoundSelect) -> BoundSelect {
        select.ctes = select
            .ctes
            .into_iter()
            .map(|(name, cte)| (name, Self::coerce_select(cte)))
            .collect();
        select.from = select.from.map(Self::coerce_from);
        select.joins = select
            .joins
            .into_iter()
            .map(|j| BoundJoin {
                kind: j.kind,
                natural: j.natural,
                right: Self::coerce_from(j.right),
                on: j.on.map(Self::coerce_expr),
            })
            .collect();
        select.filter = select.filter.map(Self::coerce_expr);
        select.group_by = select.group_by.into_iter().map(Self::coerce_expr).collect();
        select.having = select.having.map(Self::coerce_expr);
        select.projections = select
            .projections
            .into_iter()
            .map(|p| {
                let expr = Self::coerce_expr(p.expr);
                let data_type = expr.describe_data_type().unwrap_or(p.data_type);
                BoundProjection {
                    name: p.name,
                    expr,
                    data_type,
                }
            })
            .collect();
        select.order_by = select
            .order_by
            .into_iter()
            .map(|item| BoundOrderItem {
                target: match item.target {
                    BoundOrderTarget::OutputSlot(s) => BoundOrderTarget::OutputSlot(s),
                    BoundOrderTarget::Expr(e) => BoundOrderTarget::Expr(Self::coerce_expr(e)),
                },
                order: item.order,
            })
            .collect();
        select.unions = select
            .unions
            .into_iter()
            .map(|ub| BoundUnionBranch {
                all: ub.all,
                select: Self::coerce_select(ub.select),
            })
            .collect();

        // Unify output schema across UNION branches and insert explicit Casts on mismatched arms.
        let mut output_schema: Vec<(String, DataType)> = select
            .projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        if !select.unions.is_empty() {
            let mut col_common: Vec<Option<DataType>> = Vec::with_capacity(output_schema.len());
            for (col_idx, (_, col_dt)) in output_schema.iter_mut().enumerate() {
                let first_dt = select
                    .projections
                    .get(col_idx)
                    .and_then(|p| p.expr.expr_type().as_data_type());
                let branch_dts = std::iter::once(first_dt).chain(
                    select
                        .unions
                        .iter()
                        .map(|ub| crate::ir::bound_select_col_type(&ub.select, col_idx)),
                );
                let common = rizzdb_core::select_common_type_opt(branch_dts);
                if let Some(c) = common {
                    *col_dt = c;
                }
                col_common.push(common);
            }
            apply_union_target_types(&mut select, &col_common);
        }
        select.output_schema = output_schema;
        select
    }

    fn coerce_from(from: BoundFrom) -> BoundFrom {
        match from {
            BoundFrom::Subquery { query, qualifier } => BoundFrom::Subquery {
                query: Box::new(Self::coerce_select(*query)),
                qualifier,
            },
            BoundFrom::TableFunc {
                name,
                args,
                qualifier,
                columns,
                with_ordinality,
            } => BoundFrom::TableFunc {
                name,
                args: args.into_iter().map(Self::coerce_expr).collect(),
                qualifier,
                columns,
                with_ordinality,
            },
            other => other,
        }
    }

    /// Runs type coercion bottom-up on a single [`TypedExpr`].
    #[must_use]
    pub fn coerce_expr(expr: TypedExpr) -> TypedExpr {
        match expr {
            TypedExpr::Column(_)
            | TypedExpr::UnresolvedColumn(_)
            | TypedExpr::Literal(..)
            | TypedExpr::Param { .. } => expr,
            TypedExpr::Cast { expr, target } => TypedExpr::Cast {
                expr: Box::new(Self::coerce_expr(*expr)),
                target,
            },
            TypedExpr::Neg { expr, .. } => {
                let inner = Self::coerce_expr(*expr);
                let ty = inner.expr_type();
                TypedExpr::Neg {
                    expr: Box::new(inner),
                    ty,
                }
            }
            TypedExpr::BinOp { op, lhs, rhs, .. } => {
                let lhs = Self::coerce_expr(*lhs);
                let rhs = Self::coerce_expr(*rhs);
                let ty = TypedExpr::infer_binop_type(op, lhs.expr_type(), rhs.expr_type());
                TypedExpr::BinOp {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    ty,
                }
            }
            TypedExpr::Cmp { op, lhs, rhs } => {
                let mut lhs = Self::coerce_expr(*lhs);
                let mut rhs = Self::coerce_expr(*rhs);
                // Coerce lossless comparison literals (e.g. `float_col > 0`, `dec_col = 10`,
                // `int_col > 1.0`, `ts_col = DATE '2024-01-01'`) without ever introducing lossy
                // `Int64 -> Float64` casts that would lose precision above 2^53.
                coerce_lossless_cmp_literals(&mut lhs, &mut rhs);
                TypedExpr::Cmp {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                }
            }
            TypedExpr::And(a, b) => TypedExpr::And(
                Box::new(Self::coerce_expr(*a)),
                Box::new(Self::coerce_expr(*b)),
            ),
            TypedExpr::Or(a, b) => TypedExpr::Or(
                Box::new(Self::coerce_expr(*a)),
                Box::new(Self::coerce_expr(*b)),
            ),
            TypedExpr::Not(a) => TypedExpr::Not(Box::new(Self::coerce_expr(*a))),
            TypedExpr::IsNull(a) => TypedExpr::IsNull(Box::new(Self::coerce_expr(*a))),
            TypedExpr::Like {
                expr,
                pattern,
                negated,
            } => TypedExpr::Like {
                expr: Box::new(Self::coerce_expr(*expr)),
                pattern: Box::new(Self::coerce_expr(*pattern)),
                negated,
            },
            TypedExpr::InSet {
                expr,
                values,
                negated,
            } => TypedExpr::InSet {
                expr: Box::new(Self::coerce_expr(*expr)),
                values,
                negated,
            },
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => Self::coerce_case(operand, branches, else_expr),
            TypedExpr::Func { name, args, .. } => Self::coerce_func(name, args),
            TypedExpr::Agg { func, arg, .. } => {
                let arg = arg.map(|a| Box::new(Self::coerce_expr(*a)));
                let ty =
                    agg_output_type(func, arg.as_deref().and_then(TypedExpr::describe_data_type));
                TypedExpr::Agg { func, arg, ty }
            }
            TypedExpr::Exists { subquery, negated } => Self::coerce_exists(subquery, negated),
            TypedExpr::InSubquery {
                expr,
                subquery,
                negated,
            } => Self::coerce_in_subquery(expr, subquery, negated),
            TypedExpr::ScalarSubquery { subquery, .. } => Self::coerce_scalar_subquery(subquery),
            TypedExpr::ArraySubquery { subquery } => Self::coerce_array_subquery(subquery),
        }
    }

    #[inline(never)]
    fn coerce_case(
        operand: Option<Box<TypedExpr>>,
        branches: Vec<(TypedExpr, TypedExpr)>,
        else_expr: Option<Box<TypedExpr>>,
    ) -> TypedExpr {
        let operand = operand.map(|e| Box::new(Self::coerce_expr(*e)));
        let mut branches: Vec<(TypedExpr, TypedExpr)> = branches
            .into_iter()
            .map(|(w, t)| (Self::coerce_expr(w), Self::coerce_expr(t)))
            .collect();
        let mut else_expr = else_expr.map(|e| Box::new(Self::coerce_expr(*e)));
        let common = ExprType::fold_common(
            branches
                .iter()
                .map(|(_, t)| t.expr_type())
                .chain(else_expr.as_deref().map(TypedExpr::expr_type)),
        );
        if let ExprType::Known(common_dt) = common {
            for (_, then_expr) in &mut branches {
                if needs_branch_cast(then_expr.expr_type(), common_dt) {
                    let inner = std::mem::replace(
                        then_expr,
                        TypedExpr::Literal(Value::Null, ExprType::Null),
                    );
                    *then_expr = wrap_with_cast(inner, common_dt);
                }
            }
            if let Some(el) = else_expr.as_deref_mut()
                && needs_branch_cast(el.expr_type(), common_dt)
            {
                let inner = std::mem::replace(el, TypedExpr::Literal(Value::Null, ExprType::Null));
                *el = wrap_with_cast(inner, common_dt);
            }
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ty: common,
        }
    }

    #[inline(never)]
    fn coerce_func(name: String, args: Vec<TypedExpr>) -> TypedExpr {
        let mut args: Vec<TypedExpr> = args.into_iter().map(Self::coerce_expr).collect();
        if matches!(name.as_str(), "COALESCE" | "GREATEST" | "LEAST") {
            let common = ExprType::fold_common(args.iter().map(TypedExpr::expr_type));
            if let ExprType::Known(common_dt) = common {
                for arg in &mut args {
                    if needs_branch_cast(arg.expr_type(), common_dt) {
                        let inner =
                            std::mem::replace(arg, TypedExpr::Literal(Value::Null, ExprType::Null));
                        *arg = wrap_with_cast(inner, common_dt);
                    }
                }
            }
            return TypedExpr::Func {
                name,
                args,
                ty: common,
            };
        }
        let ty = TypedExpr::infer_func_type(&name, &args);
        TypedExpr::Func { name, args, ty }
    }

    #[inline(never)]
    fn coerce_exists(subquery: Box<BoundSelect>, negated: bool) -> TypedExpr {
        TypedExpr::Exists {
            subquery: Box::new(Self::coerce_select(*subquery)),
            negated,
        }
    }

    #[inline(never)]
    #[allow(clippy::boxed_local)]
    fn coerce_in_subquery(
        expr: Box<TypedExpr>,
        subquery: Box<BoundSelect>,
        negated: bool,
    ) -> TypedExpr {
        TypedExpr::InSubquery {
            expr: Box::new(Self::coerce_expr(*expr)),
            subquery: Box::new(Self::coerce_select(*subquery)),
            negated,
        }
    }

    #[inline(never)]
    fn coerce_scalar_subquery(subquery: Box<BoundSelect>) -> TypedExpr {
        let sub = Box::new(Self::coerce_select(*subquery));
        let ty = sub
            .output_schema
            .first()
            .map_or(ExprType::Unknown, |(_, dt)| ExprType::Known(*dt));
        TypedExpr::ScalarSubquery { subquery: sub, ty }
    }

    #[inline(never)]
    fn coerce_array_subquery(subquery: Box<BoundSelect>) -> TypedExpr {
        TypedExpr::ArraySubquery {
            subquery: Box::new(Self::coerce_select(*subquery)),
        }
    }
}

/// Returns `true` when a branch of type `branch_ty` must be wrapped in an explicit cast to reach
/// `common_dt`.
///
/// Mirrors PostgreSQL / `ADR-0026` decimal preservation: two decimals of different scales are not
/// needlessly re-cast when `common_dt` is already `Decimal`, whereas non-decimal branches (`Int64`)
/// alongside `Decimal` are cast to `Decimal` (or `UnboundedNumeric` when wide).
fn needs_branch_cast(branch_ty: ExprType, common_dt: DataType) -> bool {
    let ExprType::Known(t) = branch_ty else {
        return false;
    };
    if common_dt.is_decimal() {
        !t.is_decimal()
    } else {
        t != common_dt
    }
}

fn wrap_with_cast(expr: TypedExpr, common_dt: DataType) -> TypedExpr {
    let target = if common_dt.is_decimal()
        && !DataType::decimal(38, 19).is_ok_and(|cap| cap.decimal_scale_ge(common_dt))
    {
        CastTarget::UnboundedNumeric
    } else {
        CastTarget::scalar(common_dt)
    };
    TypedExpr::Cast {
        expr: Box::new(expr),
        target,
    }
}

fn apply_union_target_types(select: &mut BoundSelect, col_common: &[Option<DataType>]) {
    for (proj, common) in select.projections.iter_mut().zip(col_common) {
        if let Some(target_dt) = *common {
            if needs_branch_cast(proj.expr.expr_type(), target_dt) {
                let wrapped = wrap_with_cast(proj.expr.clone(), target_dt);
                proj.expr = wrapped;
            }
            proj.data_type = target_dt;
        }
    }
    for (dst, common) in select.output_schema.iter_mut().zip(col_common) {
        if let Some(target_dt) = *common {
            dst.1 = target_dt;
        }
    }
    for ub in &mut select.unions {
        apply_union_target_types(&mut ub.select, col_common);
    }
}

fn coerce_lossless_cmp_literals(lhs: &mut TypedExpr, rhs: &mut TypedExpr) {
    if let (TypedExpr::Literal(v, ty), Some(other_dt)) = (&mut *lhs, rhs.data_type())
        && *v != Value::Null
        && ty.as_data_type() != Some(other_dt)
        && let Some(coerced) = v.try_coerce_cmp_literal(other_dt)
    {
        *v = coerced;
        *ty = ExprType::Known(other_dt);
        return;
    }
    if let (Some(other_dt), TypedExpr::Literal(v, ty)) = (lhs.data_type(), &mut *rhs)
        && *v != Value::Null
        && ty.as_data_type() != Some(other_dt)
        && let Some(coerced) = v.try_coerce_cmp_literal(other_dt)
    {
        *v = coerced;
        *ty = ExprType::Known(other_dt);
    }
}

/// Convenience frontend entry point: binds `select` against `catalog` and runs
/// [`TypeCoercer::coerce_select`], returning the coerced [`BoundSelect`].
pub fn bind_and_coerce_select(
    catalog: &impl CatalogLookup,
    select: &SelectStmt,
    mode: BindMode,
    params: &mut [Option<DataType>],
) -> rizzdb_core::Result<BoundSelect> {
    let mut binder = SqlBinder::new(catalog, mode);
    let bound = binder.bind_select(select, params)?;
    Ok(TypeCoercer::coerce_select(bound))
}

/// Applies the single [`TypeCoercer`] branch-unification pass to a parsed [`SelectStmt`] using
/// [`SqlBinder`] against `catalog` and a flat `(name, DataType)` + qualifier schema, returning
/// `Some(rewritten)` only when at least one explicit `Cast` node was inserted.
///
/// Replaces ad-hoc AST branch unification in `rizzdb-query` so execution consumes the exact same
/// `TypeCoercer` rules as `DESCRIBE` and bound IR execution.
#[must_use]
pub fn coerce_select_branches_in_meta(
    catalog: &impl CatalogLookup,
    select: &SelectStmt,
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Option<SelectStmt> {
    if !select_has_coercion_candidate(select) {
        return None;
    }
    let scope = BindScope::from_meta(ScopeId(0), base_cols, quals);
    let mut changed = false;
    let coerce_with_scope =
        |expr: &SqlExpr, active_scope: &BindScope, changed: &mut bool| -> SqlExpr {
            if !expr_has_coercion_candidate(expr) {
                return expr.clone();
            }
            let Some(bound) = bind_expr_preserving_colrefs(catalog, expr, active_scope) else {
                return expr.clone();
            };
            let coerced = TypeCoercer::coerce_expr(bound);
            let lowered = lower_coerced_preserving_colrefs(&coerced, expr, active_scope);
            if lowered != *expr {
                *changed = true;
            }
            lowered
        };
    let coerce_one = |expr: &SqlExpr, changed: &mut bool| -> SqlExpr {
        coerce_with_scope(expr, &scope, changed)
    };

    let items: Vec<SelectItem> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: coerce_one(expr, &mut changed),
                alias: alias.clone(),
            },
            other => other.clone(),
        })
        .collect();
    let joins = {
        let any_join_on_candidate = select
            .joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(expr_has_coercion_candidate));
        let mut binder = SqlBinder::new(catalog, BindMode::Permissive);
        let mut inc_scope = if any_join_on_candidate {
            if let Some(from) = &select.from {
                binder.table_ref_schema(from).map(|(cols, qual)| {
                    let mut s = BindScope::new(ScopeId(0));
                    for (slot, (name, dt)) in cols.into_iter().enumerate() {
                        s.entries.push(crate::ir::ScopeEntry {
                            qualifier: Some(qual.clone()),
                            name,
                            binding: crate::ir::ColumnBinding {
                                scope: ScopeId(0),
                                slot: crate::ir::SlotId(slot),
                                depth: 0,
                                data_type: dt,
                            },
                            natural_shadow: false,
                        });
                    }
                    s
                })
            } else {
                Some(BindScope::new(ScopeId(0)))
            }
        } else {
            None
        };
        select
            .joins
            .iter()
            .map(|j| {
                let mut nj = j.clone();
                if let Some(ref mut cur_scope) = inc_scope {
                    let prev_len = cur_scope.entries.len();
                    if let Some((cols, qual)) = binder.table_ref_schema(&j.table) {
                        let left_names: std::collections::HashSet<String> = if j.natural {
                            cur_scope
                                .entries
                                .iter()
                                .filter(|e| !e.natural_shadow)
                                .map(|e| e.name.clone())
                                .collect()
                        } else {
                            std::collections::HashSet::new()
                        };
                        for (name, dt) in cols {
                            let slot = crate::ir::SlotId(cur_scope.entries.len());
                            let natural_shadow = j.natural && left_names.contains(&name);
                            cur_scope.entries.push(crate::ir::ScopeEntry {
                                qualifier: Some(qual.clone()),
                                name,
                                binding: crate::ir::ColumnBinding {
                                    scope: ScopeId(0),
                                    slot,
                                    depth: 0,
                                    data_type: dt,
                                },
                                natural_shadow,
                            });
                        }
                        nj.on =
                            j.on.as_ref()
                                .map(|on| coerce_with_scope(on, cur_scope, &mut changed));
                        if matches!(j.kind, crate::JoinKind::Semi | crate::JoinKind::Anti) {
                            cur_scope.entries.truncate(prev_len);
                        }
                        return nj;
                    }
                    // Fall back to flat scope if a relation could not be resolved incrementally.
                    inc_scope = None;
                }
                nj.on = j.on.as_ref().map(|on| coerce_one(on, &mut changed));
                nj
            })
            .collect()
    };
    let filter = select.filter.as_ref().map(|f| coerce_one(f, &mut changed));
    let group_by: Vec<SqlExpr> = select
        .group_by
        .iter()
        .map(|g| coerce_one(g, &mut changed))
        .collect();
    let having = select.having.as_ref().map(|h| coerce_one(h, &mut changed));
    let order_by: Vec<OrderItem> = select
        .order_by
        .iter()
        .map(|o| OrderItem {
            target: match &o.target {
                OrderTarget::Expr(e) => OrderTarget::Expr(coerce_one(e, &mut changed)),
                other => other.clone(),
            },
            order: o.order,
        })
        .collect();

    if !changed {
        return None;
    }
    let mut out = select.clone();
    out.items = items;
    out.joins = joins;
    out.filter = filter;
    out.group_by = group_by;
    out.having = having;
    out.order_by = order_by;
    Some(out)
}

/// Returns `true` if `select` contains any branch expression (`CASE`, `COALESCE`, `GREATEST`,
/// `LEAST`) that may require [`TypeCoercer`] branch unification.
#[must_use]
pub fn select_has_coercion_candidate(select: &SelectStmt) -> bool {
    select.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_has_coercion_candidate(expr),
        _ => false,
    }) || select
        .joins
        .iter()
        .any(|j| j.on.as_ref().is_some_and(expr_has_coercion_candidate))
        || select
            .filter
            .as_ref()
            .is_some_and(expr_has_coercion_candidate)
        || select.group_by.iter().any(expr_has_coercion_candidate)
        || select
            .having
            .as_ref()
            .is_some_and(expr_has_coercion_candidate)
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_has_coercion_candidate(e),
            _ => false,
        })
}

fn expr_has_coercion_candidate(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Case { .. } => true,
        SqlExpr::Func { name, args } => {
            matches!(name.as_str(), "COALESCE" | "GREATEST" | "LEAST")
                || args.iter().any(expr_has_coercion_candidate)
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_has_coercion_candidate(a) || expr_has_coercion_candidate(b)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_coercion_candidate(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_coercion_candidate(expr) || expr_has_coercion_candidate(pattern)
        }
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_has_coercion_candidate),
        SqlExpr::InSubquery { expr, .. } => expr_has_coercion_candidate(expr),
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
    }
}

fn bind_expr_preserving_colrefs(
    catalog: &impl CatalogLookup,
    expr: &SqlExpr,
    scope: &BindScope,
) -> Option<TypedExpr> {
    let mut params = [];
    let mut binder = SqlBinder::new(catalog, BindMode::Permissive);
    binder.bind_expr(expr, scope, &mut params).ok()
}

/// Lowers `coerced` back to [`SqlExpr`], preserving the original `ColRef` spellings (so
/// `GROUP BY` / alias matching in legacy AST callers sees identical qualifiers) while keeping
/// every `Cast` node inserted by [`TypeCoercer`].
fn lower_coerced_preserving_colrefs(
    coerced: &TypedExpr,
    orig: &SqlExpr,
    scope: &BindScope,
) -> SqlExpr {
    match (coerced, orig) {
        (TypedExpr::Cast { expr, target }, other) if !matches!(other, SqlExpr::Cast { .. }) => {
            SqlExpr::Cast {
                expr: Box::new(lower_coerced_preserving_colrefs(expr, other, scope)),
                target: target.clone(),
            }
        }
        (TypedExpr::Column(_), SqlExpr::Column(c)) => SqlExpr::Column(c.clone()),
        (TypedExpr::UnresolvedColumn(c), _) => SqlExpr::Column(c.clone()),
        (TypedExpr::Literal(_, _), SqlExpr::Literal(v)) => SqlExpr::Literal(v.clone()),
        (TypedExpr::Param { index, .. }, _) => SqlExpr::Param(*index),
        (TypedExpr::Cast { expr, target }, SqlExpr::Cast { expr: oe, .. }) => SqlExpr::Cast {
            expr: Box::new(lower_coerced_preserving_colrefs(expr, oe, scope)),
            target: target.clone(),
        },
        (TypedExpr::Neg { expr, .. }, SqlExpr::Neg(oe)) => {
            SqlExpr::Neg(Box::new(lower_coerced_preserving_colrefs(expr, oe, scope)))
        }
        (TypedExpr::BinOp { op, lhs, rhs, .. }, SqlExpr::BinOp(_, oa, ob)) => SqlExpr::BinOp(
            *op,
            Box::new(lower_coerced_preserving_colrefs(lhs, oa, scope)),
            Box::new(lower_coerced_preserving_colrefs(rhs, ob, scope)),
        ),
        (TypedExpr::Cmp { op, lhs, rhs }, SqlExpr::Cmp(_, oa, ob)) => SqlExpr::Cmp(
            *op,
            Box::new(lower_coerced_preserving_colrefs(lhs, oa, scope)),
            Box::new(lower_coerced_preserving_colrefs(rhs, ob, scope)),
        ),
        (TypedExpr::And(a, b), SqlExpr::And(oa, ob)) => SqlExpr::And(
            Box::new(lower_coerced_preserving_colrefs(a, oa, scope)),
            Box::new(lower_coerced_preserving_colrefs(b, ob, scope)),
        ),
        (TypedExpr::Or(a, b), SqlExpr::Or(oa, ob)) => SqlExpr::Or(
            Box::new(lower_coerced_preserving_colrefs(a, oa, scope)),
            Box::new(lower_coerced_preserving_colrefs(b, ob, scope)),
        ),
        (TypedExpr::Not(a), SqlExpr::Not(oa)) => {
            SqlExpr::Not(Box::new(lower_coerced_preserving_colrefs(a, oa, scope)))
        }
        (TypedExpr::IsNull(a), SqlExpr::IsNull(oa)) => {
            SqlExpr::IsNull(Box::new(lower_coerced_preserving_colrefs(a, oa, scope)))
        }
        (
            TypedExpr::Like {
                expr,
                pattern,
                negated,
            },
            SqlExpr::Like {
                expr: oe,
                pattern: op,
                ..
            },
        ) => SqlExpr::Like {
            expr: Box::new(lower_coerced_preserving_colrefs(expr, oe, scope)),
            pattern: Box::new(lower_coerced_preserving_colrefs(pattern, op, scope)),
            negated: *negated,
        },
        (
            TypedExpr::InSet {
                expr,
                values,
                negated,
            },
            SqlExpr::InSet { expr: oe, .. },
        ) => SqlExpr::InSet {
            expr: Box::new(lower_coerced_preserving_colrefs(expr, oe, scope)),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        (
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            },
            SqlExpr::Case {
                operand: oop,
                branches: obr,
                else_expr: oel,
            },
        ) => SqlExpr::Case {
            operand: operand
                .as_deref()
                .zip(oop.as_deref())
                .map(|(e, oe)| Box::new(lower_coerced_preserving_colrefs(e, oe, scope))),
            branches: branches
                .iter()
                .zip(obr.iter())
                .map(|((w, t), (ow, ot))| {
                    (
                        lower_coerced_preserving_colrefs(w, ow, scope),
                        lower_coerced_preserving_colrefs(t, ot, scope),
                    )
                })
                .collect(),
            else_expr: else_expr
                .as_deref()
                .zip(oel.as_deref())
                .map(|(e, oe)| Box::new(lower_coerced_preserving_colrefs(e, oe, scope))),
        },
        (TypedExpr::Func { name, args, .. }, SqlExpr::Func { args: oargs, .. }) => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .zip(oargs.iter())
                .map(|(a, oa)| lower_coerced_preserving_colrefs(a, oa, scope))
                .collect(),
        },
        (TypedExpr::Agg { func, arg, .. }, SqlExpr::Agg { arg: oarg, .. }) => SqlExpr::Agg {
            func: *func,
            arg: arg
                .as_deref()
                .zip(oarg.as_deref())
                .map(|(a, oa)| Box::new(lower_coerced_preserving_colrefs(a, oa, scope))),
        },
        (
            TypedExpr::InSubquery {
                expr,
                subquery,
                negated,
            },
            SqlExpr::InSubquery { expr: oe, .. },
        ) => SqlExpr::InSubquery {
            expr: Box::new(lower_coerced_preserving_colrefs(expr, oe, scope)),
            subquery: Box::new(subquery.original.clone()),
            negated: *negated,
        },
        (c, _) => c.to_sql_expr(&|b: ColumnBinding| {
            scope.col_ref_for_slot(b.slot).unwrap_or(ColRef {
                table: None,
                column: format!("col_{}", b.slot.0),
            })
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::SlotId;
    use crate::parser::{Statement, parse_sql};
    use rizzdb_core::{ColumnDef, ColumnId, TableDef, TableId, TableStorage};

    struct MemCatalog {
        tables: Vec<(TableId, TableDef)>,
    }

    impl MemCatalog {
        fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
            ColumnDef {
                name: name.to_owned(),
                data_type,
                nullable,
            }
        }

        fn table(id: u32, name: &str, columns: Vec<ColumnDef>) -> (TableId, TableDef) {
            let tid = TableId::new(id);
            (
                tid,
                TableDef {
                    id: tid,
                    name: name.to_owned(),
                    columns,
                    primary_key: vec![ColumnId::ZERO],
                    storage: TableStorage::Lsm,
                    evolution: Default::default(),
                    constraints: Default::default(),
                },
            )
        }

        fn new() -> Self {
            Self {
                tables: vec![
                    Self::table(
                        1,
                        "orders",
                        vec![
                            Self::col("id", DataType::Int64, false),
                            Self::col("price", DataType::decimal(10, 2).unwrap(), true),
                            Self::col("weight", DataType::Float64, true),
                            Self::col("tag", DataType::Text, true),
                        ],
                    ),
                    Self::table(
                        2,
                        "items",
                        vec![
                            Self::col("id", DataType::Int64, false),
                            Self::col("order_id", DataType::Int64, false),
                            Self::col("qty", DataType::Int64, false),
                        ],
                    ),
                ],
            }
        }
    }

    impl CatalogLookup for MemCatalog {
        fn table_id(&self, name: &str) -> rizzdb_core::Result<TableId> {
            self.tables
                .iter()
                .find(|(_, d)| d.name == name)
                .map(|(id, _)| *id)
                .ok_or_else(|| rizzdb_core::Error::UnknownTableName {
                    name: name.to_owned(),
                })
        }

        fn table_def(&self, table: TableId) -> rizzdb_core::Result<TableDef> {
            self.tables
                .iter()
                .find(|(id, _)| *id == table)
                .map(|(_, d)| d.clone())
                .ok_or(rizzdb_core::Error::UnknownTable { table })
        }
    }

    fn parse_select(sql: &str) -> SelectStmt {
        let Statement::Select(sel) = parse_sql(sql).unwrap() else {
            panic!("expected SELECT");
        };
        sel
    }

    #[test]
    fn binder_resolves_slot_ids_and_correlated_outer_refs() {
        let cat = MemCatalog::new();
        let sel = parse_select(
            "SELECT o.id, (SELECT MAX(i.qty) FROM items i WHERE i.order_id = o.id) AS max_qty \
             FROM orders o WHERE EXISTS (SELECT 1 FROM items i2 WHERE i2.order_id = o.id)",
        );
        let mut params = [];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        assert_eq!(bound.output_schema.len(), 2);
        assert_eq!(bound.output_schema[0], ("id".to_owned(), DataType::Int64));
        assert_eq!(
            bound.output_schema[1],
            ("max_qty".to_owned(), DataType::Int64)
        );
        assert!(bound.outer_refs.is_empty());

        let TypedExpr::Exists { subquery, .. } = bound.filter.as_ref().unwrap() else {
            panic!("expected EXISTS");
        };
        assert_eq!(subquery.outer_refs.len(), 1);
        assert_eq!(subquery.outer_refs[0].depth, 1);
        assert_eq!(subquery.outer_refs[0].slot, SlotId(0));
        assert_eq!(subquery.outer_refs[0].scope, bound.input_scope.scope_id);
    }

    #[test]
    fn type_coercer_unifies_mixed_branches_and_is_idempotent() {
        let cat = MemCatalog::new();
        let sel = parse_select(
            "SELECT CASE WHEN id > 0 THEN id ELSE weight END AS mix, \
             COALESCE(id, price) AS dec_mix \
             FROM orders",
        );
        let mut params = [];
        let once = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        let twice = TypeCoercer::coerce_select(once.clone());
        assert_eq!(once, twice, "TypeCoercer must be strictly idempotent");

        assert_eq!(once.output_schema[0], ("mix".to_owned(), DataType::Float64));
        assert_eq!(
            once.output_schema[1],
            ("dec_mix".to_owned(), DataType::decimal(38, 2).unwrap())
        );

        let TypedExpr::Case {
            branches,
            else_expr,
            ty,
            ..
        } = &once.projections[0].expr
        else {
            panic!("expected Case");
        };
        assert_eq!(*ty, ExprType::Known(DataType::Float64));
        assert!(matches!(
            &branches[0].1,
            TypedExpr::Cast {
                target: CastTarget::Scalar {
                    data_type: DataType::Float64,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(else_expr.as_deref(), Some(TypedExpr::Column(_))));
    }

    #[test]
    fn type_coercer_never_casts_unknown_or_incompatible_branches() {
        let cat = MemCatalog::new();
        let sel = parse_select(
            "SELECT CASE WHEN id = 1 THEN weight ELSE UPPER(tag) END, \
             CASE WHEN id = 1 THEN weight ELSE $1 END FROM orders",
        );
        let mut params = [None];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        let TypedExpr::Case {
            branches: b0,
            else_expr: e0,
            ty: ty0,
            ..
        } = &bound.projections[0].expr
        else {
            panic!("expected Case");
        };
        assert_eq!(*ty0, ExprType::Unknown);
        assert!(matches!(b0[0].1, TypedExpr::Column(_)));
        assert!(matches!(e0.as_deref(), Some(TypedExpr::Func { .. })));

        let TypedExpr::Case {
            branches: b1,
            else_expr: e1,
            ty: ty1,
            ..
        } = &bound.projections[1].expr
        else {
            panic!("expected Case");
        };
        assert_eq!(*ty1, ExprType::Unknown);
        assert!(matches!(b1[0].1, TypedExpr::Column(_)));
        assert!(matches!(e1.as_deref(), Some(TypedExpr::Param { .. })));
    }

    #[test]
    fn type_coercer_unifies_union_arms_and_preserves_exact_int_float_cmp() {
        let cat = MemCatalog::new();
        let sel = parse_select(
            "SELECT id FROM orders WHERE weight > 0 AND id = 9007199254740993 \
             UNION ALL SELECT weight FROM orders",
        );
        let mut params = [];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        assert_eq!(
            bound.output_schema,
            vec![("id".to_owned(), DataType::Float64)]
        );
        assert!(matches!(
            bound.projections[0].expr,
            TypedExpr::Cast {
                target: CastTarget::Scalar {
                    data_type: DataType::Float64,
                    ..
                },
                ..
            }
        ));
        // `weight > 0` coerced lossless literal 0 -> 0.0; `id = 9007199254740993` kept Int64 exact.
        let TypedExpr::And(lhs, rhs) = bound.filter.as_ref().unwrap() else {
            panic!("expected And");
        };
        assert!(matches!(
            lhs.as_ref(),
            TypedExpr::Cmp {
                rhs: box_rhs,
                ..
            } if matches!(box_rhs.as_ref(), TypedExpr::Literal(Value::Float64(_), ExprType::Known(DataType::Float64)))
        ));
        assert!(matches!(
            rhs.as_ref(),
            TypedExpr::Cmp {
                rhs: box_rhs,
                ..
            } if matches!(box_rhs.as_ref(), TypedExpr::Literal(Value::Int64(9_007_199_254_740_993), _))
        ));
    }

    #[test]
    fn binder_handles_natural_join_shadowing_and_ctes() {
        let cat = MemCatalog::new();
        let sel = parse_select(
            "WITH big AS (SELECT id, price FROM orders) \
             SELECT * FROM big NATURAL JOIN items",
        );
        let mut params = [];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        // `items.id` is shadowed by NATURAL JOIN so `*` emits (id, price, order_id, qty).
        let names: Vec<&str> = bound
            .output_schema
            .iter()
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(names, vec!["id", "price", "order_id", "qty"]);
    }

    #[test]
    fn binder_and_coercer_handle_deep_chains_in_small_debug_stack() {
        let cat = MemCatalog::new();
        let chain = format!("SELECT id + {} FROM orders", vec!["1"; 200].join(" + "));
        let sel = parse_select(&chain);
        let mut params = [];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        assert_eq!(bound.output_schema[0].1, DataType::Int64);

        let mut nested = String::from("id");
        for _ in 0..30 {
            nested = format!("CASE WHEN id < 0 THEN NULL ELSE {nested} END");
        }
        let sel_case = parse_select(&format!("SELECT {nested} FROM orders"));
        let bound_case =
            bind_and_coerce_select(&cat, &sel_case, BindMode::Strict, &mut params).unwrap();
        assert_eq!(bound_case.output_schema[0].1, DataType::Int64);
    }
}
