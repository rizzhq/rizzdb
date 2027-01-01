//! Single SQL `TypeCoercion` analyzer pass over [`BoundSelect`] and [`TypedExpr`] (`ADR-0062`).
//!
//! Consumes the canonical coercion lattice from `rizzdb_core` (`BinaryTypeCoercer`,
//! `select_common_type_opt`, `CastTarget`) so `DESCRIBE`, logical planning, vectorized evaluation,
//! and row evaluation all observe identically typed expressions.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{CastTarget, DataType, Value};

use crate::CatalogLookup;
use crate::ir::{
    BindMode, BoundFrom, BoundOrderTarget, BoundSelect, ExprType, SqlBinder, TypedExpr,
    agg_output_type,
};
use crate::parser::SelectStmt;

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
    pub fn coerce_select(select: BoundSelect) -> BoundSelect {
        Self::coerce_select_impl::<true>(select)
    }

    /// Runs type coercion on `select`'s own expressions and union/recursive-CTE alignments,
    /// assuming child [`BoundSelect`] nodes were already coerced by [`SqlBinder::bind_select`].
    #[must_use]
    pub(crate) fn coerce_select_local(select: BoundSelect) -> BoundSelect {
        Self::coerce_select_impl::<false>(select)
    }

    fn coerce_select_impl<const RECURSE: bool>(mut select: BoundSelect) -> BoundSelect {
        Self::coerce_select_in_place::<RECURSE>(&mut select);
        select
    }

    // recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
    fn coerce_select_in_place<const RECURSE: bool>(select: &mut BoundSelect) {
        for cte in &mut select.ctes {
            if RECURSE {
                Self::coerce_select_in_place::<true>(&mut cte.query);
                if let Some(rec) = &mut cte.recursive_term {
                    Self::coerce_select_in_place::<true>(rec);
                }
            }
            if cte.recursive
                && let Some(rec) = &mut cte.recursive_term
            {
                let col_common: Vec<Option<DataType>> = cte
                    .query
                    .output_schema
                    .iter()
                    .enumerate()
                    .map(|(i, (_, dt))| {
                        let a = crate::ir::bound_select_col_type(&cte.query, i).or(Some(*dt));
                        let r = crate::ir::bound_select_col_type(rec, i);
                        rizzdb_core::select_common_type_opt([a, r])
                    })
                    .collect();
                apply_union_target_types(&mut cte.query, &col_common);
                apply_union_target_types(rec, &col_common);
            }
        }
        if let Some(from) = &mut select.from {
            Self::coerce_from_in_place::<RECURSE>(from);
        }
        for j in &mut select.joins {
            Self::coerce_from_in_place::<RECURSE>(&mut j.right);
            if let Some(on) = &mut j.on {
                Self::coerce_in_place::<RECURSE>(on);
            }
        }
        if let Some(f) = &mut select.filter {
            Self::coerce_in_place::<RECURSE>(f);
        }
        for g in &mut select.group_by {
            Self::coerce_in_place::<RECURSE>(g);
        }
        if let Some(h) = &mut select.having {
            Self::coerce_in_place::<RECURSE>(h);
        }
        for p in &mut select.projections {
            Self::coerce_in_place::<RECURSE>(&mut p.expr);
            if let Some(dt) = p.expr.describe_data_type() {
                p.data_type = dt;
            }
        }
        for target in &mut select.distinct_on {
            if let BoundOrderTarget::Expr(e) = target {
                Self::coerce_in_place::<RECURSE>(e);
            }
        }
        for item in &mut select.order_by {
            if let BoundOrderTarget::Expr(e) = &mut item.target {
                Self::coerce_in_place::<RECURSE>(e);
            }
        }
        if let Some(le) = &mut select.limit_expr {
            Self::coerce_in_place::<RECURSE>(le);
        }
        if let Some(oe) = &mut select.offset_expr {
            Self::coerce_in_place::<RECURSE>(oe);
        }
        if RECURSE {
            for ub in &mut select.unions {
                Self::coerce_select_in_place::<true>(&mut ub.select);
            }
        }

        // Unify output schema across UNION branches and insert explicit Casts on mismatched arms.
        let mut output_schema = core::mem::take(&mut select.output_schema);
        if output_schema.len() == select.projections.len() {
            for ((name, dt), p) in output_schema.iter_mut().zip(&select.projections) {
                name.clone_from(&p.name);
                *dt = p.data_type;
            }
        } else {
            output_schema = select
                .projections
                .iter()
                .map(|p| (p.name.clone(), p.data_type))
                .collect();
        }
        if !select.unions.is_empty() {
            let mut col_common: Vec<Option<DataType>> = Vec::with_capacity(output_schema.len());
            for (col_idx, (_, col_dt)) in output_schema.iter_mut().enumerate() {
                let first_dt = select
                    .projections
                    .get(col_idx)
                    .and_then(|p| p.expr.expr_type().as_data_type());
                let branch_dts = core::iter::once(first_dt).chain(
                    select
                        .unions
                        .iter()
                        .map(|ub| crate::ir::bound_select_col_type(&ub.select, col_idx)),
                );
                let common = rizzdb_core::select_common_type_opt(branch_dts);
                *col_dt = common.unwrap_or(DataType::Text);
                col_common.push(common);
            }
            apply_union_target_types(select, &col_common);
        }
        select.output_schema = output_schema;
    }

    // recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
    fn coerce_from_in_place<const RECURSE: bool>(from: &mut BoundFrom) {
        match from {
            BoundFrom::Subquery { query, columns, .. } => {
                if RECURSE {
                    Self::coerce_select_in_place::<true>(query);
                }
                for (dst, src) in columns.iter_mut().zip(&query.output_schema) {
                    dst.1 = src.1;
                }
            }
            BoundFrom::TableFunc { args, .. } => {
                for a in args {
                    Self::coerce_in_place::<RECURSE>(a);
                }
            }
            _ => {}
        }
    }

    /// [`TypeCoercer::coerce_expr`] on `expr` where it stands.
    // recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
    fn coerce_in_place<const RECURSE: bool>(expr: &mut TypedExpr) {
        match expr {
            TypedExpr::Column(_)
            | TypedExpr::UnresolvedColumn(_)
            | TypedExpr::Literal(..)
            | TypedExpr::Param { .. } => {}
            // Children are coerced where they stand: the nodes keep their allocations.
            TypedExpr::Cast { expr, target } => {
                Self::coerce_in_place::<RECURSE>(expr);
                if matches!(target, CastTarget::UnboundedNumeric) {
                    *target = unbounded_numeric_target(expr.expr_type());
                }
            }
            TypedExpr::Neg { expr, ty } => {
                Self::coerce_in_place::<RECURSE>(expr);
                *ty = expr.expr_type();
            }
            TypedExpr::BinOp { op, lhs, rhs, ty } => {
                Self::coerce_in_place::<RECURSE>(lhs);
                Self::coerce_in_place::<RECURSE>(rhs);
                *ty = TypedExpr::infer_binop_type(*op, lhs.expr_type(), rhs.expr_type());
            }
            TypedExpr::Cmp { lhs, rhs, .. } => {
                Self::coerce_in_place::<RECURSE>(lhs);
                Self::coerce_in_place::<RECURSE>(rhs);
                // Coerce lossless comparison literals (e.g. `float_col > 0`, `dec_col = 10`,
                // `int_col > 1.0`, `ts_col = DATE '2024-01-01'`) without ever introducing lossy
                // `Int64 -> Float64` casts that would lose precision above 2^53.
                coerce_lossless_cmp_literals(lhs, rhs);
            }
            TypedExpr::RowCompare { lhs, rhs, .. } => {
                for (l, r) in lhs.iter_mut().zip(rhs.iter_mut()) {
                    Self::coerce_in_place::<RECURSE>(l);
                    Self::coerce_in_place::<RECURSE>(r);
                    coerce_lossless_cmp_literals(l, r);
                }
            }
            TypedExpr::RowInList { lhs, rows, .. } => {
                for l in lhs.iter_mut() {
                    Self::coerce_in_place::<RECURSE>(l);
                }
                for row in rows.iter_mut() {
                    for (l, r) in lhs.iter_mut().zip(row.iter_mut()) {
                        Self::coerce_in_place::<RECURSE>(r);
                        coerce_lossless_cmp_literals(l, r);
                    }
                }
            }
            TypedExpr::RowInSet { exprs, .. } | TypedExpr::InitRowIn { exprs, .. } => {
                for ex in exprs.iter_mut() {
                    Self::coerce_in_place::<RECURSE>(ex);
                }
            }
            TypedExpr::InitPlan { .. } => {}
            TypedExpr::InitIn { expr, .. } => {
                Self::coerce_in_place::<RECURSE>(expr);
            }
            TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
                Self::coerce_in_place::<RECURSE>(a);
                Self::coerce_in_place::<RECURSE>(b);
            }
            TypedExpr::Not(a) | TypedExpr::IsNull(a) => {
                Self::coerce_in_place::<RECURSE>(a);
            }
            TypedExpr::Like { expr, pattern, .. } => {
                Self::coerce_in_place::<RECURSE>(expr);
                Self::coerce_in_place::<RECURSE>(pattern);
            }
            TypedExpr::InSet { expr, values, .. } => {
                Self::coerce_in_place::<RECURSE>(expr);
                if let Some(lhs_dt) = expr.data_type()
                    && let Some(coerced) = values.try_coerce_lossless(lhs_dt)
                {
                    *values = alloc::sync::Arc::new(coerced);
                }
            }
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                let op = operand.take();
                let br = core::mem::take(branches);
                let el = else_expr.take();
                *expr = Self::coerce_case::<RECURSE>(op, br, el);
            }
            TypedExpr::Func { name, args, .. } => {
                let n = core::mem::take(name);
                let a = core::mem::take(args);
                *expr = Self::coerce_func::<RECURSE>(n, a);
            }
            TypedExpr::Agg {
                func,
                arg,
                delim,
                filter,
                order_by,
                ty,
            } => {
                if let Some(a) = arg {
                    Self::coerce_in_place::<RECURSE>(a);
                }
                if let Some(d) = delim {
                    Self::coerce_in_place::<RECURSE>(d);
                }
                if let Some(f) = filter {
                    Self::coerce_in_place::<RECURSE>(f);
                }
                if let Some(obs) = order_by {
                    for o in obs.iter_mut() {
                        Self::coerce_in_place::<RECURSE>(&mut o.expr);
                    }
                }
                *ty = crate::ir::agg_expr_output_type(
                    *func,
                    arg.as_deref().and_then(TypedExpr::describe_data_type),
                    delim.as_deref().and_then(TypedExpr::describe_data_type),
                );
            }
            TypedExpr::Window {
                func,
                args,
                filter,
                over,
                ty,
            } => {
                for a in args.iter_mut() {
                    Self::coerce_in_place::<RECURSE>(a);
                }
                if let Some(f) = filter {
                    Self::coerce_in_place::<RECURSE>(f);
                }
                for p in &mut over.partition_by {
                    Self::coerce_in_place::<RECURSE>(p);
                }
                for o in &mut over.order_by {
                    Self::coerce_in_place::<RECURSE>(&mut o.expr);
                }
                if let Some(frame) = &mut over.frame {
                    for b in [&mut frame.start, &mut frame.end] {
                        match b {
                            crate::ir::WindowFrameBound::Preceding(e)
                            | crate::ir::WindowFrameBound::Following(e) => {
                                Self::coerce_in_place::<RECURSE>(e);
                            }
                            _ => {}
                        }
                    }
                }
                // Unify value & default argument types for LAG/LEAD.
                if matches!(
                    func,
                    crate::ir::WindowFunc::Lag | crate::ir::WindowFunc::Lead
                ) && args.len() == 3
                {
                    let common = branches_common_type([&args[0], &args[2]].into_iter());
                    if let ExprType::Known(common_dt) = common {
                        for idx in [0usize, 2usize] {
                            if branch_needs_cast(&args[idx], common_dt) {
                                let inner = core::mem::replace(
                                    &mut args[idx],
                                    TypedExpr::Literal(Value::Null, ExprType::Null),
                                );
                                args[idx] = wrap_with_cast(inner, common_dt);
                            }
                        }
                    }
                }
                *ty = match *func {
                    crate::ir::WindowFunc::RowNumber
                    | crate::ir::WindowFunc::Rank
                    | crate::ir::WindowFunc::DenseRank
                    | crate::ir::WindowFunc::Ntile => ExprType::Known(DataType::Int64),
                    crate::ir::WindowFunc::PercentRank | crate::ir::WindowFunc::CumeDist => {
                        ExprType::Known(DataType::Float64)
                    }
                    crate::ir::WindowFunc::FirstValue
                    | crate::ir::WindowFunc::LastValue
                    | crate::ir::WindowFunc::NthValue => args[0].expr_type(),
                    crate::ir::WindowFunc::Lag | crate::ir::WindowFunc::Lead => {
                        if let Some(def) = args.get(2) {
                            branches_common_type([&args[0], def].into_iter())
                        } else {
                            args[0].expr_type()
                        }
                    }
                    crate::ir::WindowFunc::Agg(f) => ExprType::Known(agg_output_type(
                        f,
                        args.first().and_then(TypedExpr::describe_data_type),
                    )),
                };
            }
            TypedExpr::Exists { subquery, .. } => {
                Self::coerce_subquery_in_place::<RECURSE>(subquery);
            }
            TypedExpr::InSubquery { expr, subquery, .. } => {
                Self::coerce_subquery_in_place::<RECURSE>(subquery);
                Self::coerce_in_place::<RECURSE>(expr);
            }
            TypedExpr::RowInSubquery {
                exprs, subquery, ..
            } => {
                Self::coerce_subquery_in_place::<RECURSE>(subquery);
                for ex in exprs.iter_mut() {
                    Self::coerce_in_place::<RECURSE>(ex);
                }
            }
            TypedExpr::ScalarSubquery { subquery, ty } => {
                Self::coerce_subquery_in_place::<RECURSE>(subquery);
                *ty = subquery
                    .output_schema
                    .first()
                    .map_or(ExprType::Unknown, |(_, dt)| ExprType::Known(*dt));
            }
            TypedExpr::ArraySubquery { subquery, ty } => {
                Self::coerce_subquery_in_place::<RECURSE>(subquery);
                *ty = subquery
                    .output_schema
                    .first()
                    .and_then(|(_, dt)| DataType::array_of(*dt))
                    .unwrap_or(DataType::Array(rizzdb_core::ArrayElemType::Text));
            }
        }
    }

    #[inline(never)]
    // recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
    fn coerce_subquery_in_place<const RECURSE: bool>(subquery: &mut BoundSelect) {
        if RECURSE {
            Self::coerce_select_in_place::<true>(subquery);
        }
    }

    /// Runs type coercion bottom-up on a single [`TypedExpr`].
    #[must_use]
    pub fn coerce_expr(expr: TypedExpr) -> TypedExpr {
        Self::coerce_expr_impl::<true>(expr)
    }

    // recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
    fn coerce_expr_impl<const RECURSE: bool>(mut expr: TypedExpr) -> TypedExpr {
        Self::coerce_in_place::<RECURSE>(&mut expr);
        expr
    }

    #[inline(never)]
    // recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
    fn coerce_case<const RECURSE: bool>(
        operand: Option<Box<TypedExpr>>,
        branches: Vec<(TypedExpr, TypedExpr)>,
        else_expr: Option<Box<TypedExpr>>,
    ) -> TypedExpr {
        let operand = operand.map(|e| Box::new(Self::coerce_expr_impl::<RECURSE>(*e)));
        let mut branches: Vec<(TypedExpr, TypedExpr)> = branches
            .into_iter()
            .map(|(w, t)| {
                (
                    Self::coerce_expr_impl::<RECURSE>(w),
                    Self::coerce_expr_impl::<RECURSE>(t),
                )
            })
            .collect();
        let mut else_expr = else_expr.map(|e| Box::new(Self::coerce_expr_impl::<RECURSE>(*e)));
        let common =
            branches_common_type(branches.iter().map(|(_, t)| t).chain(else_expr.as_deref()));
        if let ExprType::Known(common_dt) = common {
            for (_, then_expr) in &mut branches {
                if branch_needs_cast(then_expr, common_dt) {
                    let inner = core::mem::replace(
                        then_expr,
                        TypedExpr::Literal(Value::Null, ExprType::Null),
                    );
                    *then_expr = wrap_with_cast(inner, common_dt);
                }
            }
            if let Some(el) = else_expr.as_deref_mut()
                && branch_needs_cast(el, common_dt)
            {
                let inner = core::mem::replace(el, TypedExpr::Literal(Value::Null, ExprType::Null));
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
    // recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
    fn coerce_func<const RECURSE: bool>(name: String, args: Vec<TypedExpr>) -> TypedExpr {
        let mut args: Vec<TypedExpr> = args
            .into_iter()
            .map(Self::coerce_expr_impl::<RECURSE>)
            .collect();
        if matches!(name.as_str(), "COALESCE" | "GREATEST" | "LEAST") {
            let common = branches_common_type(args.iter());
            if let ExprType::Known(common_dt) = common {
                for arg in &mut args {
                    if branch_needs_cast(arg, common_dt) {
                        let inner = core::mem::replace(
                            arg,
                            TypedExpr::Literal(Value::Null, ExprType::Null),
                        );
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
        // An untyped string literal compared by `NULLIF` takes the other operand's type (ADR-0062).
        if name == "NULLIF" && args.len() == 2 {
            for (lit, other) in [(0, 1), (1, 0)] {
                if is_untyped_literal(&args[lit])
                    && let Some(dt) = args[other].data_type()
                    && dt != DataType::Text
                {
                    let inner = core::mem::replace(
                        &mut args[lit],
                        TypedExpr::Literal(Value::Null, ExprType::Null),
                    );
                    args[lit] = wrap_with_cast(inner, dt);
                }
            }
        }
        // `quote_ident(text)`: wrap non-Text typed arguments in an explicit `CAST(... AS TEXT)` so
        // expression-index immutability (`is_immutable_index_cast`) and runtime formatting treat
        // `quote_ident(enum_col)` / `quote_ident(tz_col)` identically to an explicit text cast.
        if name == "QUOTE_IDENT"
            && args.len() == 1
            && let Some(dt) = args[0].describe_data_type()
            && dt != DataType::Text
        {
            let inner = core::mem::replace(
                &mut args[0],
                TypedExpr::Literal(Value::Null, ExprType::Null),
            );
            args[0] = wrap_with_cast(inner, DataType::Text);
        }
        // `pg_typeof(expr)`: resolve static PostgreSQL type name from the coerced expression while
        // keeping `expr` in `args[0]` so runtime evaluation still triggers side effects like `1/0`.
        // For user-defined enums, pass the stable wire OID (`Int64`) so runtime resolves the live
        // catalog name (tracking `ALTER TYPE ... RENAME TO`).
        if name == "PG_TYPEOF" && args.len() == 1 {
            let static_tag = match args[0].expr_type() {
                ExprType::Known(dt) if dt.enum_type_id().is_some() => TypedExpr::Literal(
                    Value::Int64(i64::from(dt.pg_oid())),
                    ExprType::Known(DataType::Int64),
                ),
                _ => TypedExpr::Literal(
                    Value::text(&pg_typeof_name(&args[0])),
                    ExprType::Known(DataType::Text),
                ),
            };
            args.push(static_tag);
            return TypedExpr::Func {
                name,
                args,
                ty: ExprType::Known(DataType::Text),
            };
        }
        let ty = TypedExpr::infer_func_type(&name, &args);
        TypedExpr::Func { name, args, ty }
    }
}

/// PostgreSQL `pg_typeof(expr)` display name (`format_type` spelling) for a coerced expression.
fn pg_typeof_name(expr: &TypedExpr) -> String {
    match expr {
        TypedExpr::Literal(Value::Null, ExprType::Null) => "unknown".to_owned(),
        TypedExpr::Literal(Value::Text(_), _) => "unknown".to_owned(),
        TypedExpr::Cast { target, .. } => pg_typeof_cast_target(target),
        _ => match expr.expr_type() {
            ExprType::Known(dt) if dt.is_array() => {
                DataType::format_pg_type_oid(i64::from(dt.pg_oid()), -1)
            }
            ExprType::Known(dt) => dt.pg_info_schema_type().to_owned(),
            ExprType::Null | ExprType::Unknown => "unknown".to_owned(),
        },
    }
}

// recursion-bounded: CastTarget::Array nesting is bounded by parser Limit::ExprDepth
fn pg_typeof_cast_target(target: &CastTarget) -> String {
    match target {
        CastTarget::Scalar { data_type, bound } => match bound {
            Some(rizzdb_core::ColumnTypeBound::Varchar(_)) => "character varying".to_owned(),
            Some(rizzdb_core::ColumnTypeBound::Char(_)) => "character".to_owned(),
            None if data_type.is_array() => {
                DataType::format_pg_type_oid(i64::from(data_type.pg_oid()), -1)
            }
            None => data_type.pg_info_schema_type().to_owned(),
        },
        CastTarget::UnboundedNumeric => "numeric".to_owned(),
        CastTarget::Array(elem) => format!("{}[]", pg_typeof_cast_target(elem)),
    }
}

/// Whether `e` is a string literal, which has no type of its own until its context gives one
/// (PostgreSQL's `unknown`): a `CASE` / `COALESCE` / `GREATEST` / `LEAST` branch beside typed
/// branches takes their type, and a literal that does not parse as it fails like a cast.
fn is_untyped_literal(e: &TypedExpr) -> bool {
    matches!(e, TypedExpr::Literal(Value::Text(_), _))
}

/// The common type of result branches: of the typed branches when there are any, else text when
/// a branch is a string literal (PostgreSQL resolves all-`unknown` branches to text).
fn branches_common_type<'a>(branches: impl Iterator<Item = &'a TypedExpr> + Clone) -> ExprType {
    let typed = ExprType::fold_common(
        branches
            .clone()
            .filter(|e| !is_untyped_literal(e))
            .map(TypedExpr::expr_type),
    );
    match typed {
        ExprType::Null if branches.into_iter().any(is_untyped_literal) => {
            ExprType::Known(DataType::Text)
        }
        t => t,
    }
}

/// Whether branch `e` needs a cast to reach `common_dt`.
fn branch_needs_cast(e: &TypedExpr, common_dt: DataType) -> bool {
    if is_untyped_literal(e) {
        return common_dt != DataType::Text;
    }
    needs_branch_cast(e.expr_type(), common_dt)
}

/// Returns `true` when a branch of type `branch_ty` must be wrapped in an explicit cast to reach
/// `common_dt`.
///
/// Mirrors PostgreSQL / `docs/internals/sql-and-types.md` decimal preservation: two decimals of different scales are not
/// needlessly re-cast when `common_dt` is already `Decimal`, whereas non-decimal branches (`Int64`)
/// alongside `Decimal` are cast to `Decimal` (or `UnboundedNumeric` when wide).
fn needs_branch_cast(branch_ty: ExprType, common_dt: DataType) -> bool {
    let ExprType::Known(t) = branch_ty else {
        return false;
    };
    if common_dt.is_decimal() {
        // A decimal of another scale too: every value carries the common type's scale.
        !(t.decimal_scale_ge(common_dt) && common_dt.decimal_scale_ge(t))
    } else {
        t != common_dt
    }
}

fn wrap_with_cast(expr: TypedExpr, common_dt: DataType) -> TypedExpr {
    TypedExpr::Cast {
        expr: Box::new(expr),
        target: CastTarget::scalar(common_dt),
    }
}

/// The scale of a bare `::numeric` over a value whose type states none (text, float, JSON, a
/// parameter): the minimum scale of a decimal quotient (docs/internals/sql-and-types.md).
const UNBOUNDED_NUMERIC_SCALE: u8 = 16;

/// The cast a bare `::numeric` of an `input` expression stands for: every value of an expression
/// has the scale of its static type (docs/internals/sql-and-types.md), so a decimal keeps its type, an integer becomes
/// `Decimal(38, 0)`, and anything else `Decimal(38, 16)`.
fn unbounded_numeric_target(input: ExprType) -> CastTarget {
    let dt = match input {
        ExprType::Known(dt) if dt.is_decimal() => Ok(dt),
        ExprType::Known(dt) if dt.is_integer() => DataType::decimal(38, 0),
        _ => DataType::decimal(38, UNBOUNDED_NUMERIC_SCALE),
    };
    // Both are valid decimal types.
    dt.map_or(CastTarget::UnboundedNumeric, CastTarget::scalar)
}

// recursion-bounded: union branch nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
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
pub(crate) fn bind_and_coerce_select(
    catalog: &impl CatalogLookup,
    select: &SelectStmt,
    mode: BindMode,
    params: &mut [Option<DataType>],
) -> rizzdb_core::Result<BoundSelect> {
    let mut binder = SqlBinder::new(catalog, mode);
    binder.bind_select(select, params)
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
                    name: rizzdb_core::ObjectName::in_public(name),
                    columns,
                    primary_key: vec![ColumnId::ZERO],
                    primary_key_index: None,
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
        fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> rizzdb_core::Result<TableId> {
            self.tables
                .iter()
                .find(|(_, d)| {
                    name.schema.as_deref().is_none_or(|s| s == d.name.schema())
                        && d.name.name() == name.name
                })
                .map(|(id, _)| *id)
                .ok_or_else(|| rizzdb_core::Error::UnknownTableName {
                    name: name.display_sql(),
                })
        }

        fn table_def(&self, table: TableId) -> rizzdb_core::Result<alloc::sync::Arc<TableDef>> {
            self.tables
                .iter()
                .find(|(id, _)| *id == table)
                .map(|(_, d)| alloc::sync::Arc::new(d.clone()))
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
        // Typed branches with no common type fail when bound, as in PostgreSQL.
        let sel =
            parse_select("SELECT CASE WHEN id = 1 THEN weight ELSE UPPER(tag) END FROM orders");
        let err = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut []).unwrap_err();
        assert!(err.to_string().contains("cannot be matched"), "{err:?}");
        let sel = parse_select("SELECT CASE WHEN id = 1 THEN weight ELSE $1 END FROM orders");
        let mut params = [None];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        let TypedExpr::Case {
            branches: b1,
            else_expr: e1,
            ty: ty1,
            ..
        } = &bound.projections[0].expr
        else {
            panic!("expected Case");
        };
        // A `$n` beside a typed branch takes its type (as in PostgreSQL), so nothing is cast.
        assert_eq!(*ty1, ExprType::Known(DataType::Float64));
        assert_eq!(params, [Some(DataType::Float64)]);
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

    #[test]
    fn all_null_and_nullif_output_types_match_postgresql() {
        let cat = MemCatalog::new();
        for sql in [
            "SELECT COALESCE(NULL, NULL)",
            "SELECT GREATEST(NULL, NULL)",
            "SELECT LEAST(NULL, NULL)",
            "SELECT NULL AS v UNION SELECT NULL",
            "SELECT NULL AS v UNION ALL SELECT NULL",
        ] {
            let sel = parse_select(sql);
            let mut params = [];
            let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
            assert_eq!(bound.output_schema[0].1, DataType::Text, "sql={sql}");
        }
        let sel = parse_select("SELECT NULLIF(1, 1), NULLIF(NULL, 1), NULLIF(1, NULL)");
        let mut params = [];
        let bound = bind_and_coerce_select(&cat, &sel, BindMode::Strict, &mut params).unwrap();
        assert_eq!(bound.output_schema[0].1, DataType::Int32);
        assert_eq!(bound.output_schema[1].1, DataType::Int32);
        assert_eq!(bound.output_schema[2].1, DataType::Int32);
    }
}
