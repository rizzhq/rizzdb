//! Binding, type-checking, and single-authority `IMMUTABLE` validation for partial and expression
//! ordered indexes and `ON CONFLICT` inference specifications (`docs/internals/indexes-and-segments.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{
    ColumnId, DataType, Error, IndexArithOp, IndexExpr, IndexKey, QueryErrorKind, Result,
    SchemaErrorKind, TableDef, Value, is_immutable_index_arith, is_immutable_index_cast,
    is_immutable_index_cmp, is_immutable_index_func,
};

use crate::CatalogLookup;
use crate::ir::TypedExpr;
use crate::parser::{SqlArithOp, SqlExpr};
use crate::row_bind::{BoundRowExpr, RowBinder, RowClause, RowScope};
use crate::utility::ParsedIndexKey;

fn invalid_obj(msg: impl Into<String>) -> Error {
    Error::InvalidSchema {
        kind: SchemaErrorKind::InvalidObjectDefinition,
        message: msg.into(),
    }
}

fn arith_to_index_op(op: SqlArithOp) -> IndexArithOp {
    match op {
        SqlArithOp::Add => IndexArithOp::Add,
        SqlArithOp::Sub => IndexArithOp::Sub,
        SqlArithOp::Mul => IndexArithOp::Mul,
        SqlArithOp::Div => IndexArithOp::Div,
        SqlArithOp::Mod => IndexArithOp::Mod,
    }
}

/// Rejects subqueries, aggregates, window functions, and parameters on raw `SqlExpr` with
/// `SchemaErrorKind::InvalidObjectDefinition` (`42P17`) before `RowBinder` runs (`docs/internals/indexes-and-segments.md`).
fn check_raw_index_expr_allowed(expr: &SqlExpr, place: &str) -> Result<()> {
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            SqlExpr::Param(_) => {
                return Err(invalid_obj(format!(
                    "cannot use query parameters in {place}"
                )));
            }
            SqlExpr::Agg { .. } => {
                return Err(invalid_obj(format!(
                    "aggregate functions are not allowed in {place}"
                )));
            }
            SqlExpr::Window { .. } => {
                return Err(invalid_obj(format!(
                    "window functions are not allowed in {place}"
                )));
            }
            SqlExpr::Exists { .. }
            | SqlExpr::InSubquery { .. }
            | SqlExpr::ScalarSubquery(_)
            | SqlExpr::ArraySubquery(_) => {
                return Err(invalid_obj(format!("cannot use subquery in {place}")));
            }
            SqlExpr::Column(_) | SqlExpr::Literal(_) => {}
            SqlExpr::Cast { expr, .. }
            | SqlExpr::Neg(expr)
            | SqlExpr::Not(expr)
            | SqlExpr::IsNull(expr)
            | SqlExpr::IsNotNull(expr) => stack.push(expr),
            SqlExpr::Row(elems) => {
                for el in elems.iter().rev() {
                    stack.push(el);
                }
            }
            SqlExpr::BinOp(_, lhs, rhs)
            | SqlExpr::Cmp(_, lhs, rhs)
            | SqlExpr::And(lhs, rhs)
            | SqlExpr::Or(lhs, rhs) => {
                stack.push(rhs);
                stack.push(lhs);
            }
            SqlExpr::Like { expr, pattern, .. } => {
                stack.push(pattern);
                stack.push(expr);
            }
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => {
                if let Some(el) = else_expr {
                    stack.push(el);
                }
                for (w, t) in branches.iter().rev() {
                    stack.push(t);
                    stack.push(w);
                }
                if let Some(op) = operand {
                    stack.push(op);
                }
            }
            SqlExpr::Func { name, args, .. } => {
                if matches!(
                    name.to_ascii_uppercase().as_str(),
                    "STRING_AGG"
                        | "STRING_AGG_DISTINCT"
                        | "JSONB_AGG"
                        | "JSON_AGG"
                        | "JSONB_OBJECT_AGG"
                        | "JSON_OBJECT_AGG"
                ) {
                    return Err(invalid_obj(format!(
                        "aggregate functions are not allowed in {place}"
                    )));
                }
                for a in args.iter().rev() {
                    stack.push(a);
                }
            }
        }
    }
    Ok(())
}

fn is_immutable_case_expr(
    operand: Option<&TypedExpr>,
    branches: &[(TypedExpr, TypedExpr)],
) -> bool {
    let Some(op) = operand else {
        return true;
    };
    let op_ty = op.describe_data_type();
    branches
        .iter()
        .all(|(w, _)| is_immutable_index_cmp(op_ty, w.describe_data_type()))
}

fn is_immutable_inset_expr(subj: &TypedExpr, values: &[Value]) -> bool {
    let subj_ty = subj.describe_data_type();
    values
        .iter()
        .all(|v| is_immutable_index_cmp(subj_ty, DataType::of_literal(v)))
}

fn unwrap_array_elem_dt(dt: Option<DataType>) -> Option<DataType> {
    match dt {
        Some(DataType::Array(elem)) => Some(elem.to_data_type()),
        other => other,
    }
}

/// Single-authority immutability validation for scalar function/operator calls shared by both
/// DDL binding (`lower_typed_inner`) and planner query lowering (`try_lower_query_expr`;
/// `docs/internals/indexes-and-segments.md`).
fn is_immutable_func_call(name: &str, arg_types: &[Option<DataType>]) -> bool {
    if !is_immutable_index_func(name, arg_types) {
        return false;
    }
    match name {
        // Reject implicit non-immutable temporal/enum string formatting inside `||` (`CONCAT_OP`).
        "CONCAT_OP" => !arg_types
            .iter()
            .any(|t| t.is_some_and(DataType::is_non_immutable_text_format)),
        "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" | "NULLIF" => match arg_types {
            [a, b] => is_immutable_index_cmp(*a, *b),
            _ => true,
        },
        "LEAST" | "GREATEST" => {
            for (i, a) in arg_types.iter().enumerate() {
                for b in &arg_types[i + 1..] {
                    if !is_immutable_index_cmp(*a, *b) {
                        return false;
                    }
                }
            }
            true
        }
        "PG_IN_LIST" | "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC" => match arg_types.split_first() {
            Some((lhs, rest)) => rest.iter().all(|r| is_immutable_index_cmp(*lhs, *r)),
            None => true,
        },
        "PG_ANY_EQ" => match arg_types {
            [lhs, rhs] => is_immutable_index_cmp(*lhs, unwrap_array_elem_dt(*rhs)),
            _ => true,
        },
        "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY" => match arg_types {
            [_, lhs, rhs] => is_immutable_index_cmp(*lhs, unwrap_array_elem_dt(*rhs)),
            _ => true,
        },
        "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" => match arg_types {
            [_, lhs, rest @ ..] => rest.iter().all(|r| is_immutable_index_cmp(*lhs, *r)),
            _ => true,
        },
        "ARRAY_CONTAINS" | "ARRAY_CONTAINED" | "ARRAY_CAT" => match arg_types {
            [a, b] => is_immutable_index_cmp(*a, *b),
            _ => true,
        },
        "ARRAY_POSITION" | "ARRAY_APPEND" => match arg_types {
            [arr, needle, ..] => is_immutable_index_cmp(unwrap_array_elem_dt(*arr), *needle),
            _ => true,
        },
        "ARRAY_PREPEND" => match arg_types {
            [elem, arr] => is_immutable_index_cmp(*elem, unwrap_array_elem_dt(*arr)),
            _ => true,
        },
        _ => true,
    }
}

/// Lowers a bound, coerced [`BoundRowExpr`] to a `ColumnId`-bound [`IndexExpr`], enforcing the
/// single-authority PostgreSQL 19 `IMMUTABLE` contract (`42P17`; `docs/internals/indexes-and-segments.md`).
fn lower_bound_row_expr(
    bound: &BoundRowExpr,
    place: &str,
    tz: &rizzdb_core::TimeZone,
) -> Result<IndexExpr> {
    lower_typed_inner(&bound.expr, &bound.inputs, place, tz)
}

// recursion-bounded: TypedExpr depth is capped at MAX_EXPR_DEPTH (64) at parse time.
fn lower_typed_inner(
    expr: &TypedExpr,
    inputs: &[(bool, ColumnId)],
    place: &str,
    tz: &rizzdb_core::TimeZone,
) -> Result<IndexExpr> {
    match expr {
        TypedExpr::Column(b) => {
            if b.depth != 0 {
                return Err(invalid_obj(format!(
                    "correlated column references are not allowed in {place}"
                )));
            }
            let Some(&(is_excluded, cid)) = inputs.get(b.slot.0) else {
                return Err(invalid_obj(format!("unbound column slot in {place}")));
            };
            if is_excluded {
                return Err(invalid_obj(format!(
                    "EXCLUDED references are not allowed in {place}"
                )));
            }
            Ok(IndexExpr::Column(cid))
        }
        TypedExpr::UnresolvedColumn(c) => Err(Error::UnknownColumnName {
            name: c.column.clone(),
        }),
        TypedExpr::Literal(v, _) => Ok(IndexExpr::Literal(v.clone())),
        TypedExpr::Param { .. } => Err(invalid_obj(format!(
            "cannot use query parameters in {place}"
        ))),
        TypedExpr::Agg { .. } => Err(invalid_obj(format!(
            "aggregate functions are not allowed in {place}"
        ))),
        TypedExpr::Window { .. } => Err(invalid_obj(format!(
            "window functions are not allowed in {place}"
        ))),
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::InitPlan { .. }
        | TypedExpr::InitIn { .. }
        | TypedExpr::InitRowIn { .. } => {
            Err(invalid_obj(format!("cannot use subquery in {place}")))
        }
        TypedExpr::RowCompare { .. } | TypedExpr::RowInList { .. } | TypedExpr::RowInSet { .. } => {
            Err(invalid_obj(format!(
                "row expressions are not supported in {place}"
            )))
        }
        TypedExpr::Cast {
            expr: inner,
            target,
        } => {
            // Constant-fold direct untyped string-literal temporal and array casts
            // (`TIMESTAMPTZ '...'`, `'...'::timestamptz`, `'...'::date`, `'{1,2}'::int[]`,
            // `'{abcd}'::varchar(2)[]`, etc.) via `CastRegistry::cast` in the active session
            // `TimeZone` so element length/padding/precision/scale bounds match runtime SQL,
            // while keeping column/expression casts (and chained `'...'::text::timestamptz` /
            // `'...'::text::int[]`) rejected with `42P17`.
            if let TypedExpr::Literal(Value::Text(s), _) = inner.as_ref() {
                let dt = target.output_data_type();
                let fold_scalar_text = matches!(
                    target,
                    rizzdb_core::CastTarget::Scalar {
                        data_type,
                        bound: None,
                    } if data_type.is_temporal_literal_cast_target()
                        || data_type.is_tz_invariant_text_literal_cast_target()
                );
                if fold_scalar_text
                    || matches!(
                        dt,
                        DataType::Array(elem)
                            if !matches!(elem, rizzdb_core::ArrayElemType::Enum(_))
                    )
                {
                    let mut ctx = rizzdb_core::CastContext::unbounded().with_time_zone(tz);
                    return rizzdb_core::CastRegistry::cast(
                        Value::Text(s.clone()),
                        target,
                        &mut ctx,
                    )
                    .map(IndexExpr::Literal);
                }
            }
            if let TypedExpr::Literal(val, _) = inner.as_ref()
                && val.is_decimal_or_float()
                && matches!(
                    target,
                    rizzdb_core::CastTarget::Scalar {
                        data_type: DataType::Float32 | DataType::Float64,
                        bound: None,
                    }
                )
            {
                let mut ctx = rizzdb_core::CastContext::unbounded();
                return rizzdb_core::CastRegistry::cast(val.clone(), target, &mut ctx)
                    .map(IndexExpr::Literal);
            }
            if !is_immutable_index_cast(inner.describe_data_type(), target) {
                return Err(invalid_obj(format!(
                    "functions in {place} must be marked IMMUTABLE (cast to {} is not immutable)",
                    target.display_sql()
                )));
            }
            Ok(IndexExpr::Cast {
                expr: Box::new(lower_typed_inner(inner, inputs, place, tz)?),
                target: target.clone(),
            })
        }
        TypedExpr::Neg { expr: inner, .. } => Ok(IndexExpr::Neg(Box::new(lower_typed_inner(
            inner, inputs, place, tz,
        )?))),
        TypedExpr::BinOp { op, lhs, rhs, ty } => {
            if !is_immutable_index_arith(lhs.describe_data_type(), rhs.describe_data_type()) {
                return Err(invalid_obj(format!(
                    "functions in {place} must be marked IMMUTABLE"
                )));
            }
            Ok(IndexExpr::BinOp {
                op: arith_to_index_op(*op),
                lhs: Box::new(lower_typed_inner(lhs, inputs, place, tz)?),
                rhs: Box::new(lower_typed_inner(rhs, inputs, place, tz)?),
                result_type: ty.as_data_type(),
            })
        }
        TypedExpr::Cmp { op, lhs, rhs } => {
            if !is_immutable_index_cmp(lhs.describe_data_type(), rhs.describe_data_type()) {
                return Err(invalid_obj(format!(
                    "functions in {place} must be marked IMMUTABLE"
                )));
            }
            Ok(IndexExpr::Cmp {
                op: *op,
                lhs: Box::new(lower_typed_inner(lhs, inputs, place, tz)?),
                rhs: Box::new(lower_typed_inner(rhs, inputs, place, tz)?),
            })
        }
        TypedExpr::And(a, b) => Ok(IndexExpr::And(
            Box::new(lower_typed_inner(a, inputs, place, tz)?),
            Box::new(lower_typed_inner(b, inputs, place, tz)?),
        )),
        TypedExpr::Or(a, b) => Ok(IndexExpr::Or(
            Box::new(lower_typed_inner(a, inputs, place, tz)?),
            Box::new(lower_typed_inner(b, inputs, place, tz)?),
        )),
        TypedExpr::Not(inner) => {
            let mut lowered = lower_typed_inner(inner, inputs, place, tz)?;
            if let IndexExpr::InList { negated, .. } = &mut lowered
                && !*negated
            {
                *negated = true;
                return Ok(lowered);
            }
            Ok(IndexExpr::Not(Box::new(lowered)))
        }
        TypedExpr::IsNull(inner) => Ok(IndexExpr::IsNull(Box::new(lower_typed_inner(
            inner, inputs, place, tz,
        )?))),
        TypedExpr::Like {
            expr: subj,
            pattern,
            negated,
        } => Ok(IndexExpr::Like {
            expr: Box::new(lower_typed_inner(subj, inputs, place, tz)?),
            pattern: Box::new(lower_typed_inner(pattern, inputs, place, tz)?),
            negated: *negated,
        }),
        TypedExpr::InSet {
            expr: subj,
            values,
            negated,
        } => {
            let raw = values.raw_values();
            if !is_immutable_inset_expr(subj, &raw) {
                return Err(invalid_obj(format!(
                    "functions in {place} must be marked IMMUTABLE"
                )));
            }
            Ok(IndexExpr::InList {
                expr: Box::new(lower_typed_inner(subj, inputs, place, tz)?),
                values: raw,
                negated: *negated,
            })
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            if !is_immutable_case_expr(operand.as_deref(), branches) {
                return Err(invalid_obj(format!(
                    "functions in {place} must be marked IMMUTABLE"
                )));
            }
            let op_lowered = match operand {
                Some(op) => Some(Box::new(lower_typed_inner(op, inputs, place, tz)?)),
                None => None,
            };
            let mut br_lowered = Vec::with_capacity(branches.len());
            for (w, t) in branches {
                br_lowered.push((
                    lower_typed_inner(w, inputs, place, tz)?,
                    lower_typed_inner(t, inputs, place, tz)?,
                ));
            }
            let el_lowered = match else_expr {
                Some(el) => Some(Box::new(lower_typed_inner(el, inputs, place, tz)?)),
                None => None,
            };
            Ok(IndexExpr::Case {
                operand: op_lowered,
                branches: br_lowered,
                else_expr: el_lowered,
            })
        }
        TypedExpr::Func { name, args, ty } => {
            let arg_types: Vec<Option<DataType>> =
                args.iter().map(TypedExpr::describe_data_type).collect();
            if !is_immutable_func_call(name, &arg_types) {
                return Err(invalid_obj(format!(
                    "functions in {place} must be marked IMMUTABLE (function {} is not immutable)",
                    name.to_ascii_lowercase()
                )));
            }
            let mut lowered_args = Vec::with_capacity(args.len());
            for a in args {
                lowered_args.push(lower_typed_inner(a, inputs, place, tz)?);
            }
            // Canonicalize constant-list `PG_IN_LIST(subj, lit1, lit2, ...)` into `IndexExpr::InList`.
            if name == "PG_IN_LIST" && lowered_args.len() >= 2 {
                let all_lits = lowered_args[1..]
                    .iter()
                    .all(|a| matches!(a, IndexExpr::Literal(_)));
                if all_lits {
                    let values: Vec<Value> = lowered_args[1..]
                        .iter()
                        .map(|a| match a {
                            IndexExpr::Literal(v) => v.clone(),
                            _ => unreachable!("checked all_lits"),
                        })
                        .collect();
                    let subj = lowered_args.swap_remove(0);
                    return Ok(IndexExpr::InList {
                        expr: Box::new(subj),
                        values,
                        negated: false,
                    });
                }
            }
            Ok(IndexExpr::Func {
                name: name.clone(),
                args: lowered_args,
                result_type: ty.as_data_type(),
            })
        }
    }
}

/// Binds one parsed `CREATE INDEX` key element (plain column or SQL expression) against `table`
/// and `catalog`, returning a validated [`IndexKey`] (`docs/internals/indexes-and-segments.md`).
///
/// Parenthesized single column references `(col)` normalize to [`IndexKey::Column`].
///
/// # Errors
///
/// Returns `UnknownColumnName`, `InvalidSchema(InvalidObjectDefinition)` (`42P17`) for
/// non-`IMMUTABLE` expressions, or `InvalidSchema(InvalidDefinition)` for non-orderable key types.
pub fn bind_parsed_index_key<C: CatalogLookup>(
    catalog: &C,
    table: &TableDef,
    key: &ParsedIndexKey,
) -> Result<IndexKey> {
    match key {
        ParsedIndexKey::Column(name) => {
            let cid = table
                .live_column_named(name)
                .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
            Ok(IndexKey::Column(cid))
        }
        ParsedIndexKey::Expr(sql) => {
            let parsed = crate::parser::parse_sql_expr(sql)?;
            bind_sql_index_key(catalog, table, &parsed)
        }
    }
}

/// Binds an already-parsed [`SqlExpr`] as an ordered index key element (used by both
/// `CREATE INDEX` and `ON CONFLICT (expr)`) (`docs/internals/indexes-and-segments.md`).
pub(crate) fn bind_sql_index_key<C: CatalogLookup>(
    catalog: &C,
    table: &TableDef,
    expr: &SqlExpr,
) -> Result<IndexKey> {
    let place = "index expression";
    check_raw_index_expr_allowed(expr, place)?;
    let binder = RowBinder::new(RowScope::Table(table))?;
    let clause = RowClause {
        place: "in index expression",
        params: false,
        subqueries: false,
    };
    let bound = binder.bind_inferring_with_catalog(catalog, expr, clause, &mut [])?;
    let tz = catalog.time_zone();
    let lowered = lower_bound_row_expr(&bound, place, &tz)?;
    if let IndexExpr::Column(cid) = lowered {
        return Ok(IndexKey::Column(cid));
    }
    lowered.validate(table)?;
    let data_type = bound
        .expr
        .describe_data_type()
        .ok_or_else(|| Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: "index expression must have a concrete ordered-index data type".to_owned(),
        })?;
    if !data_type.is_ordered_index_type() {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: format!(
                "an ordered index expression must return a key type or Float64, found {data_type:?}"
            ),
        });
    }
    Ok(IndexKey::Expr {
        expr: lowered,
        data_type,
    })
}

/// Parses, binds, and validates a partial-index `WHERE` predicate SQL string against `table`
/// (`docs/internals/indexes-and-segments.md`).
///
/// # Errors
///
/// Returns parse errors, `DatatypeMismatch` (`42804`) if the predicate is not boolean, or
/// `InvalidSchema(InvalidObjectDefinition)` (`42P17`) if non-`IMMUTABLE`.
pub fn bind_index_predicate_sql<C: CatalogLookup>(
    catalog: &C,
    table: &TableDef,
    sql: &str,
) -> Result<IndexExpr> {
    let parsed = crate::parser::parse_sql_expr(sql)?;
    bind_sql_index_predicate(catalog, table, &parsed)
}

/// Binds an already-parsed [`SqlExpr`] as a partial-index or `ON CONFLICT ... WHERE` predicate
/// (`docs/internals/indexes-and-segments.md`).
pub(crate) fn bind_sql_index_predicate<C: CatalogLookup>(
    catalog: &C,
    table: &TableDef,
    expr: &SqlExpr,
) -> Result<IndexExpr> {
    let place = "index predicate";
    check_raw_index_expr_allowed(expr, place)?;
    let binder = RowBinder::new(RowScope::Table(table))?;
    let clause = RowClause {
        place: "in index predicate",
        params: false,
        subqueries: false,
    };
    let bound = binder.bind_inferring_with_catalog(catalog, expr, clause, &mut [])?;
    if let Some(dt) = bound.expr.describe_data_type()
        && dt != DataType::Bool
    {
        return Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!("argument of WHERE must be type boolean, not type {dt:?}"),
        ));
    }
    let tz = catalog.time_zone();
    let lowered = lower_bound_row_expr(&bound, place, &tz)?;
    lowered.validate(table)?;
    Ok(lowered)
}

/// Best-effort read-only lowering of a query [`TypedExpr`] (whose depth-0 slots map through
/// `slot_to_col` into table [`ColumnId`]s) into an [`IndexExpr`] for planner expression-index
/// matching and partial-index implication (`docs/internals/indexes-and-segments.md`).
///
/// Returns `None` for any expression containing parameters, correlated outer references,
/// subqueries, aggregates, window functions, or non-`IMMUTABLE` operators/functions.
#[must_use]
// recursion-bounded: TypedExpr depth is capped at MAX_EXPR_DEPTH (64) at parse time.
pub fn try_lower_query_expr(expr: &TypedExpr, slot_to_col: &[ColumnId]) -> Option<IndexExpr> {
    match expr {
        TypedExpr::Column(b) => {
            if b.depth != 0 {
                return None;
            }
            slot_to_col.get(b.slot.0).copied().map(IndexExpr::Column)
        }
        TypedExpr::Literal(v, _) => Some(IndexExpr::Literal(v.clone())),
        TypedExpr::Cast {
            expr: inner,
            target,
        } => {
            if let TypedExpr::Literal(Value::Text(s), _) = inner.as_ref() {
                let dt = target.output_data_type();
                let fold_scalar_text = matches!(
                    target,
                    rizzdb_core::CastTarget::Scalar {
                        data_type,
                        bound: None,
                    } if data_type.is_tz_invariant_text_literal_cast_target()
                );
                if fold_scalar_text
                    || matches!(
                        dt,
                        DataType::Array(elem)
                            if !matches!(
                                elem,
                                rizzdb_core::ArrayElemType::Enum(_)
                                    | rizzdb_core::ArrayElemType::Timestamptz
                            )
                    )
                {
                    let mut ctx = rizzdb_core::CastContext::unbounded();
                    return rizzdb_core::CastRegistry::cast(
                        Value::Text(s.clone()),
                        target,
                        &mut ctx,
                    )
                    .ok()
                    .map(IndexExpr::Literal);
                }
                if dt == DataType::Timestamptz {
                    return rizzdb_core::TimestampMicros::parse_pg_tz_explicit_offset(s)
                        .and_then(Result::ok)
                        .map(|ts| IndexExpr::Literal(Value::Timestamptz(ts)));
                }
            }
            if let TypedExpr::Literal(val, _) = inner.as_ref()
                && val.is_decimal_or_float()
                && matches!(
                    target,
                    rizzdb_core::CastTarget::Scalar {
                        data_type: DataType::Float32 | DataType::Float64,
                        bound: None,
                    }
                )
            {
                let mut ctx = rizzdb_core::CastContext::unbounded();
                return rizzdb_core::CastRegistry::cast(val.clone(), target, &mut ctx)
                    .ok()
                    .map(IndexExpr::Literal);
            }
            if !is_immutable_index_cast(inner.describe_data_type(), target) {
                return None;
            }
            Some(IndexExpr::Cast {
                expr: Box::new(try_lower_query_expr(inner, slot_to_col)?),
                target: target.clone(),
            })
        }
        TypedExpr::Neg { expr: inner, .. } => Some(IndexExpr::Neg(Box::new(try_lower_query_expr(
            inner,
            slot_to_col,
        )?))),
        TypedExpr::BinOp { op, lhs, rhs, ty } => {
            if !is_immutable_index_arith(lhs.describe_data_type(), rhs.describe_data_type()) {
                return None;
            }
            Some(IndexExpr::BinOp {
                op: arith_to_index_op(*op),
                lhs: Box::new(try_lower_query_expr(lhs, slot_to_col)?),
                rhs: Box::new(try_lower_query_expr(rhs, slot_to_col)?),
                result_type: ty.as_data_type(),
            })
        }
        TypedExpr::Cmp { op, lhs, rhs } => {
            if !is_immutable_index_cmp(lhs.describe_data_type(), rhs.describe_data_type()) {
                return None;
            }
            Some(IndexExpr::Cmp {
                op: *op,
                lhs: Box::new(try_lower_query_expr(lhs, slot_to_col)?),
                rhs: Box::new(try_lower_query_expr(rhs, slot_to_col)?),
            })
        }
        TypedExpr::And(a, b) => Some(IndexExpr::And(
            Box::new(try_lower_query_expr(a, slot_to_col)?),
            Box::new(try_lower_query_expr(b, slot_to_col)?),
        )),
        TypedExpr::Or(a, b) => Some(IndexExpr::Or(
            Box::new(try_lower_query_expr(a, slot_to_col)?),
            Box::new(try_lower_query_expr(b, slot_to_col)?),
        )),
        TypedExpr::Not(inner) => {
            let mut lowered = try_lower_query_expr(inner, slot_to_col)?;
            if let IndexExpr::InList { negated, .. } = &mut lowered
                && !*negated
            {
                *negated = true;
                return Some(lowered);
            }
            Some(IndexExpr::Not(Box::new(lowered)))
        }
        TypedExpr::IsNull(inner) => Some(IndexExpr::IsNull(Box::new(try_lower_query_expr(
            inner,
            slot_to_col,
        )?))),
        TypedExpr::Like {
            expr: subj,
            pattern,
            negated,
        } => Some(IndexExpr::Like {
            expr: Box::new(try_lower_query_expr(subj, slot_to_col)?),
            pattern: Box::new(try_lower_query_expr(pattern, slot_to_col)?),
            negated: *negated,
        }),
        TypedExpr::InSet {
            expr: subj,
            values,
            negated,
        } => {
            let raw = values.raw_values();
            if !is_immutable_inset_expr(subj, &raw) {
                return None;
            }
            Some(IndexExpr::InList {
                expr: Box::new(try_lower_query_expr(subj, slot_to_col)?),
                values: raw,
                negated: *negated,
            })
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            if !is_immutable_case_expr(operand.as_deref(), branches) {
                return None;
            }
            let op_lowered = match operand {
                Some(op) => Some(Box::new(try_lower_query_expr(op, slot_to_col)?)),
                None => None,
            };
            let mut br_lowered = Vec::with_capacity(branches.len());
            for (w, t) in branches {
                br_lowered.push((
                    try_lower_query_expr(w, slot_to_col)?,
                    try_lower_query_expr(t, slot_to_col)?,
                ));
            }
            let el_lowered = match else_expr {
                Some(el) => Some(Box::new(try_lower_query_expr(el, slot_to_col)?)),
                None => None,
            };
            Some(IndexExpr::Case {
                operand: op_lowered,
                branches: br_lowered,
                else_expr: el_lowered,
            })
        }
        TypedExpr::Func { name, args, ty } => {
            let arg_types: Vec<Option<DataType>> =
                args.iter().map(TypedExpr::describe_data_type).collect();
            if !is_immutable_func_call(name, &arg_types) {
                return None;
            }
            let mut lowered_args = Vec::with_capacity(args.len());
            for a in args {
                lowered_args.push(try_lower_query_expr(a, slot_to_col)?);
            }
            if name == "PG_IN_LIST" && lowered_args.len() >= 2 {
                let all_lits = lowered_args[1..]
                    .iter()
                    .all(|a| matches!(a, IndexExpr::Literal(_)));
                if all_lits {
                    let values: Vec<Value> = lowered_args[1..]
                        .iter()
                        .map(|a| match a {
                            IndexExpr::Literal(v) => v.clone(),
                            _ => unreachable!("checked all_lits"),
                        })
                        .collect();
                    let subj = lowered_args.swap_remove(0);
                    return Some(IndexExpr::InList {
                        expr: Box::new(subj),
                        values,
                        negated: false,
                    });
                }
            }
            Some(IndexExpr::Func {
                name: name.clone(),
                args: lowered_args,
                result_type: ty.as_data_type(),
            })
        }
        TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Param { .. }
        | TypedExpr::Agg { .. }
        | TypedExpr::Window { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::RowCompare { .. }
        | TypedExpr::RowInList { .. }
        | TypedExpr::RowInSet { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::InitPlan { .. }
        | TypedExpr::InitIn { .. }
        | TypedExpr::InitRowIn { .. } => None,
    }
}
