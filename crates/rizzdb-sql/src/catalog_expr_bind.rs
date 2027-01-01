//! Binding and lowering for persisted `CHECK` constraints and column `DEFAULT` expressions
//! into OID- and `ColumnId`-bound [`CatalogExpr`] IR.
//!
//! Unlike `index_bind`, `CHECK` and `DEFAULT` expressions permit volatile and catalog functions
//! (e.g. `nextval(...)`, `CURRENT_TIMESTAMP`, `gen_random_uuid()`), row-value comparisons, and
//! row-value `IN` lists, while binding every column reference to its immutable [`ColumnId`],
//! every enum literal/cast to its [`rizzdb_core::EnumVal`] (`EnumTypeId` + `sort_order`), and
//! every sequence reference to its [`SequenceId`].

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{
    ArrayElemType, BuiltinScalarOp, CastContext, CastRegistry, CatalogExpr, ColumnDef, ColumnId,
    DataType, Error, ExprContext, IndexArithOp, MAX_CONSTRAINT_EXPR_BYTES, ParsedObjectName,
    QueryErrorKind, Result, SchemaErrorKind, SequenceId, Value,
};

use crate::CatalogLookup;
use crate::ir::TypedExpr;
use crate::parser::SqlArithOp;
use crate::row_bind::{BoundRowExpr, RowBinder, RowClause, RowScope};

const CHECK_CLAUSE: RowClause<'static> = RowClause {
    place: "in CHECK constraint",
    params: false,
    subqueries: false,
};

const DEFAULT_CLAUSE: RowClause<'static> = RowClause {
    place: "in DEFAULT expression",
    params: false,
    subqueries: false,
};

fn arith_to_index_op(op: SqlArithOp) -> IndexArithOp {
    match op {
        SqlArithOp::Add => IndexArithOp::Add,
        SqlArithOp::Sub => IndexArithOp::Sub,
        SqlArithOp::Mul => IndexArithOp::Mul,
        SqlArithOp::Div => IndexArithOp::Div,
        SqlArithOp::Mod => IndexArithOp::Mod,
    }
}

fn invalid_expr(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

/// Builds a bound `nextval(<seq_id>)` [`CatalogExpr`] directly for `SERIAL` / `IDENTITY` columns
/// without round-tripping through SQL text.
#[must_use]
pub fn nextval_sequence_expr(seq_id: SequenceId) -> CatalogExpr {
    CatalogExpr::Func {
        op: BuiltinScalarOp::Nextval,
        args: vec![CatalogExpr::SequenceRef(seq_id)],
        result_type: Some(DataType::Int64),
    }
}

/// Constant-folds direct numeric or negated-numeric literal casts to `REAL` / `DOUBLE PRECISION`
/// (e.g. `(1)::real`, `(-1)::real`, `(0)::double precision`) so PostgreSQL-style deparsed float
/// literals round-trip back to identical `CatalogExpr::Literal` nodes.
pub(crate) fn try_fold_float_literal_cast(
    inner: &TypedExpr,
    target: &rizzdb_core::CastTarget,
) -> Option<Result<Value>> {
    if !matches!(
        target,
        rizzdb_core::CastTarget::Scalar {
            data_type: DataType::Float32 | DataType::Float64,
            bound: None,
        }
    ) {
        return None;
    }
    let val = match inner {
        TypedExpr::Literal(val, _)
            if val.is_decimal_or_float()
                || matches!(val, Value::Int16(_) | Value::Int32(_) | Value::Int64(_)) =>
        {
            val.clone()
        }
        TypedExpr::Neg {
            expr: neg_inner, ..
        } => match neg_inner.as_ref() {
            TypedExpr::Literal(Value::Int64(n), _) => Value::Int64(n.checked_neg()?),
            TypedExpr::Literal(Value::Int32(n), _) => Value::Int64(i64::from(*n).checked_neg()?),
            TypedExpr::Literal(Value::Int16(n), _) => Value::Int64(i64::from(*n).checked_neg()?),
            TypedExpr::Literal(v, _) if v.is_decimal_or_float() => match v {
                Value::Float64(f) => Value::Float64(rizzdb_core::F64::new(-f.get())),
                Value::Float32(f) => Value::Float32(rizzdb_core::F32::new(-f.get())),
                other => other.try_neg_decimal()?.ok()?,
            },
            _ => return None,
        },
        _ => return None,
    };
    let mut ctx = CastContext::unbounded();
    Some(CastRegistry::cast(val, target, &mut ctx))
}

/// Lowers a bound, coerced [`BoundRowExpr`] into a [`CatalogExpr`], binding `ColumnId`s,
/// constant-folding enum literal casts to immutable [`rizzdb_core::EnumVal`]s, and binding
/// sequence name arguments of `nextval`/`currval`/`setval`/`regclass` to [`SequenceId`].
fn lower_bound_catalog_expr<C: CatalogLookup>(
    catalog: &C,
    bound: &BoundRowExpr,
    place: &str,
) -> Result<CatalogExpr> {
    lower_typed_catalog_inner(catalog, &bound.expr, &bound.inputs, place)
}

// recursion-bounded: TypedExpr depth is capped at MAX_EXPR_DEPTH (64) at parse time.
fn lower_typed_catalog_inner<C: CatalogLookup>(
    catalog: &C,
    expr: &TypedExpr,
    inputs: &[(bool, ColumnId)],
    place: &str,
) -> Result<CatalogExpr> {
    match expr {
        TypedExpr::Column(b) => {
            if b.depth != 0 {
                return Err(invalid_expr(format!(
                    "correlated column references are not allowed {place}"
                )));
            }
            let Some(&(is_excluded, cid)) = inputs.get(b.slot.0) else {
                return Err(invalid_expr(format!("unbound column slot {place}")));
            };
            if is_excluded {
                return Err(invalid_expr(format!(
                    "EXCLUDED references are not allowed {place}"
                )));
            }
            Ok(CatalogExpr::Column(cid))
        }
        TypedExpr::UnresolvedColumn(c) => Err(Error::UnknownColumnName {
            name: c.column.clone(),
        }),
        TypedExpr::Literal(v, _) => Ok(CatalogExpr::Literal(v.clone())),
        TypedExpr::Param { .. } => Err(invalid_expr(format!("parameters are not allowed {place}"))),
        TypedExpr::Agg { .. } => Err(invalid_expr(format!(
            "aggregate functions are not allowed {place}"
        ))),
        TypedExpr::Window { .. } => Err(invalid_expr(format!(
            "window functions are not allowed {place}"
        ))),
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::InitPlan { .. }
        | TypedExpr::InitIn { .. }
        | TypedExpr::InitRowIn { .. } => {
            Err(invalid_expr(format!("subqueries are not allowed {place}")))
        }
        TypedExpr::Cast {
            expr: inner,
            target,
        } => {
            // Constant-fold direct untyped string-literal enum and enum-array casts (`'happy'::mood`,
            // `'{happy,sad}'::mood[]`) into immutable `(EnumTypeId, sort_order)` values so subsequent
            // `ALTER TYPE ... RENAME VALUE` / `RENAME TO` keeps constraints and defaults valid.
            if let TypedExpr::Literal(Value::Text(s), _) = inner.as_ref() {
                let dt = target.output_data_type();
                if matches!(
                    dt,
                    DataType::Enum(_) | DataType::Array(ArrayElemType::Enum(_))
                ) {
                    let enum_lookup = |id| catalog.enum_def(id);
                    let tz = catalog.time_zone();
                    let mut ctx = CastContext::unbounded()
                        .with_time_zone(&tz)
                        .with_enum_lookup(&enum_lookup);
                    return CastRegistry::cast(Value::Text(s.clone()), target, &mut ctx)
                        .map(CatalogExpr::Literal);
                }
            }
            if let Some(folded) = try_fold_float_literal_cast(inner, target) {
                return folded.map(CatalogExpr::Literal);
            }
            Ok(CatalogExpr::Cast {
                expr: Box::new(lower_typed_catalog_inner(catalog, inner, inputs, place)?),
                target: target.clone(),
            })
        }
        TypedExpr::Neg { expr: inner, .. } => Ok(CatalogExpr::Neg(Box::new(
            lower_typed_catalog_inner(catalog, inner, inputs, place)?,
        ))),
        TypedExpr::BinOp { op, lhs, rhs, ty } => Ok(CatalogExpr::BinOp {
            op: arith_to_index_op(*op),
            lhs: Box::new(lower_typed_catalog_inner(catalog, lhs, inputs, place)?),
            rhs: Box::new(lower_typed_catalog_inner(catalog, rhs, inputs, place)?),
            result_type: ty.as_data_type(),
        }),
        TypedExpr::Cmp { op, lhs, rhs } => Ok(CatalogExpr::Cmp {
            op: *op,
            lhs: Box::new(lower_typed_catalog_inner(catalog, lhs, inputs, place)?),
            rhs: Box::new(lower_typed_catalog_inner(catalog, rhs, inputs, place)?),
        }),
        TypedExpr::And(a, b) => Ok(CatalogExpr::And(
            Box::new(lower_typed_catalog_inner(catalog, a, inputs, place)?),
            Box::new(lower_typed_catalog_inner(catalog, b, inputs, place)?),
        )),
        TypedExpr::Or(a, b) => Ok(CatalogExpr::Or(
            Box::new(lower_typed_catalog_inner(catalog, a, inputs, place)?),
            Box::new(lower_typed_catalog_inner(catalog, b, inputs, place)?),
        )),
        TypedExpr::Not(inner) => {
            let mut lowered = lower_typed_catalog_inner(catalog, inner, inputs, place)?;
            if let CatalogExpr::InList { negated, .. } = &mut lowered
                && !*negated
            {
                *negated = true;
                return Ok(lowered);
            }
            Ok(CatalogExpr::Not(Box::new(lowered)))
        }
        TypedExpr::IsNull(inner) => Ok(CatalogExpr::IsNull(Box::new(lower_typed_catalog_inner(
            catalog, inner, inputs, place,
        )?))),
        TypedExpr::Like {
            expr: subj,
            pattern,
            negated,
        } => Ok(CatalogExpr::Like {
            expr: Box::new(lower_typed_catalog_inner(catalog, subj, inputs, place)?),
            pattern: Box::new(lower_typed_catalog_inner(catalog, pattern, inputs, place)?),
            negated: *negated,
        }),
        TypedExpr::InSet {
            expr: subj,
            values,
            negated,
        } => Ok(CatalogExpr::InList {
            expr: Box::new(lower_typed_catalog_inner(catalog, subj, inputs, place)?),
            values: values.raw_values(),
            negated: *negated,
        }),
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            let op_lowered = match operand {
                Some(op) => Some(Box::new(lower_typed_catalog_inner(
                    catalog, op, inputs, place,
                )?)),
                None => None,
            };
            let mut br_lowered = Vec::with_capacity(branches.len());
            for (w, t) in branches {
                br_lowered.push((
                    lower_typed_catalog_inner(catalog, w, inputs, place)?,
                    lower_typed_catalog_inner(catalog, t, inputs, place)?,
                ));
            }
            let el_lowered = match else_expr {
                Some(el) => Some(Box::new(lower_typed_catalog_inner(
                    catalog, el, inputs, place,
                )?)),
                None => None,
            };
            Ok(CatalogExpr::Case {
                operand: op_lowered,
                branches: br_lowered,
                else_expr: el_lowered,
            })
        }
        TypedExpr::RowCompare { op, lhs, rhs } => {
            let mut lhs_out = Vec::with_capacity(lhs.len());
            for e in lhs {
                lhs_out.push(lower_typed_catalog_inner(catalog, e, inputs, place)?);
            }
            let mut rhs_out = Vec::with_capacity(rhs.len());
            for e in rhs {
                rhs_out.push(lower_typed_catalog_inner(catalog, e, inputs, place)?);
            }
            Ok(CatalogExpr::RowCompare {
                op: *op,
                lhs: lhs_out,
                rhs: rhs_out,
            })
        }
        TypedExpr::RowInList { lhs, rows, negated } => {
            let mut lhs_out = Vec::with_capacity(lhs.len());
            for e in lhs {
                lhs_out.push(lower_typed_catalog_inner(catalog, e, inputs, place)?);
            }
            let mut rows_out = Vec::with_capacity(rows.len());
            for r in rows {
                let mut row_out = Vec::with_capacity(r.len());
                for e in r {
                    row_out.push(lower_typed_catalog_inner(catalog, e, inputs, place)?);
                }
                rows_out.push(row_out);
            }
            Ok(CatalogExpr::RowInList {
                lhs: lhs_out,
                rows: rows_out,
                negated: *negated,
            })
        }
        TypedExpr::RowInSet {
            exprs,
            values,
            negated,
        } => {
            let mut lhs_out = Vec::with_capacity(exprs.len());
            for e in exprs {
                lhs_out.push(lower_typed_catalog_inner(catalog, e, inputs, place)?);
            }
            let rows_out = values
                .raw_rows()
                .into_iter()
                .map(|r| r.into_iter().map(CatalogExpr::Literal).collect())
                .collect();
            Ok(CatalogExpr::RowInList {
                lhs: lhs_out,
                rows: rows_out,
                negated: *negated,
            })
        }
        TypedExpr::Func { name, args, ty } => {
            // Bind `'seq'::regclass` to `CatalogExpr::SequenceRef(seq_id)` when it names a live sequence.
            if name == "PG_REGCLASS"
                && args.len() == 1
                && let TypedExpr::Literal(Value::Text(s), _) = &args[0]
            {
                let parsed = ParsedObjectName::parse_sql_ident(s);
                if let Some(seq) = catalog.resolve_sequence(&parsed) {
                    return Ok(CatalogExpr::SequenceRef(seq.id));
                }
            }
            let Some(op) = BuiltinScalarOp::from_name(name) else {
                return Err(invalid_expr(format!(
                    "function {} is not supported {place}",
                    name.to_ascii_lowercase()
                )));
            };
            let mut lowered_args = Vec::with_capacity(args.len());
            // Bind first argument of `nextval`/`currval`/`setval` to `CatalogExpr::SequenceRef(id)`
            // when it resolves to a live sequence in `catalog`.
            let bound_seq_arg0 = if matches!(
                op,
                BuiltinScalarOp::Nextval | BuiltinScalarOp::Currval | BuiltinScalarOp::Setval
            ) && let Some(seq_name) =
                crate::ir::extract_sequence_arg_name(args.first())
            {
                let parsed = ParsedObjectName::parse_sql_ident(&seq_name);
                catalog
                    .resolve_sequence(&parsed)
                    .map(|seq| CatalogExpr::SequenceRef(seq.id))
            } else {
                None
            };
            for (idx, a) in args.iter().enumerate() {
                if idx == 0
                    && let Some(ref seq_ref) = bound_seq_arg0
                {
                    lowered_args.push(seq_ref.clone());
                } else {
                    lowered_args.push(lower_typed_catalog_inner(catalog, a, inputs, place)?);
                }
            }
            // Canonicalize constant-list `PG_IN_LIST(subj, lit1, lit2, ...)` into `CatalogExpr::InList`.
            if op == BuiltinScalarOp::PgInList && lowered_args.len() >= 2 {
                let all_lits = lowered_args[1..]
                    .iter()
                    .all(|a| matches!(a, CatalogExpr::Literal(_)));
                if all_lits {
                    let values: Vec<Value> = lowered_args[1..]
                        .iter()
                        .map(|a| match a {
                            CatalogExpr::Literal(v) => v.clone(),
                            _ => unreachable!("checked all_lits"),
                        })
                        .collect();
                    let subj = lowered_args.swap_remove(0);
                    return Ok(CatalogExpr::InList {
                        expr: Box::new(subj),
                        values,
                        negated: false,
                    });
                }
            }
            Ok(CatalogExpr::Func {
                op,
                args: lowered_args,
                result_type: ty.as_data_type(),
            })
        }
    }
}

/// Parses, binds, lowers, and validates a `CHECK` constraint SQL expression against `scope` and
/// `catalog` into a `ColumnId`- and OID-bound [`CatalogExpr`].
///
/// # Errors
///
/// Returns parse errors, unknown column errors, type mismatch errors, or expression size/depth
/// limit errors.
pub fn bind_check_expr<C: CatalogLookup>(
    catalog: &C,
    scope: RowScope<'_>,
    expr_sql: &str,
) -> Result<CatalogExpr> {
    let table_def = match scope {
        RowScope::Table(def) | RowScope::TableWithAlias(def, _) | RowScope::Conflict(def) => {
            Some(def)
        }
        RowScope::Constant | RowScope::Columns { .. } => None,
    };
    let bound = RowBinder::new(scope)?.bind_sql_with_catalog(catalog, expr_sql, CHECK_CLAUSE)?;
    let lowered = lower_bound_catalog_expr(catalog, &bound, CHECK_CLAUSE.place)?;
    lowered.validate_in_context(ExprContext::Check, table_def)?;
    if lowered.estimated_bytes() > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: format!(
                "CHECK expression exceeds maximum encoded size of {MAX_CONSTRAINT_EXPR_BYTES} bytes"
            ),
        });
    }
    Ok(lowered)
}

/// Parses, binds, lowers, and validates a column `DEFAULT` SQL expression against `col` and
/// `catalog` into an OID-bound [`CatalogExpr`].
///
/// Untyped decimal literals and string literals (`'happy'`, `'{a,b}'`, `'2026-01-01'`, etc.) are
/// parsed directly into typed [`CatalogExpr::Literal`] values in the catalog's active timezone so
/// runtime evaluation never needs to re-parse SQL text.
///
/// # Errors
///
/// Returns parse errors, disallowed column/subquery/parameter errors, literal parse errors, or
/// expression size/depth limit errors.
pub fn bind_default_expr<C: CatalogLookup>(
    catalog: &C,
    col: &ColumnDef,
    expr_sql: &str,
) -> Result<(CatalogExpr, Option<DataType>)> {
    let bound = RowBinder::new(RowScope::Constant)?.bind_sql_with_catalog(
        catalog,
        expr_sql,
        DEFAULT_CLAUSE,
    )?;
    let inferred = bound.expr.data_type();
    let tz = catalog.time_zone();
    let lowered = if let Ok(Some(v)) = col.data_type.parse_decimal_literal(expr_sql.trim()) {
        CatalogExpr::Literal(v)
    } else if let TypedExpr::Literal(Value::Text(s), _) = &bound.expr
        && col.data_type != DataType::Text
    {
        let parsed = match col.data_type {
            DataType::Enum(_) | DataType::Array(ArrayElemType::Enum(_)) => col
                .data_type
                .parse_pg_text_param_with_enums(s, &tz, &|id| catalog.enum_def(id))?,
            _ => col.data_type.parse_assignment_value_in_tz(s, &tz)?,
        };
        CatalogExpr::Literal(parsed)
    } else {
        lower_bound_catalog_expr(catalog, &bound, DEFAULT_CLAUSE.place)?
    };
    lowered.validate_in_context(ExprContext::Default, None)?;
    if lowered.estimated_bytes() > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: format!(
                "DEFAULT expression for column {:?} exceeds maximum encoded size of {MAX_CONSTRAINT_EXPR_BYTES} bytes",
                col.name
            ),
        });
    }
    Ok((lowered, inferred))
}
