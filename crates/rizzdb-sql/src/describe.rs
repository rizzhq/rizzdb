//! Statement metadata description (`PreparedSql::describe`) for PostgreSQL Extended Query
//! (`Describe`) and client drivers (`tokio-postgres`, `sqlx`, `psycopg`).

use rizzdb_core::ast::AggFunc;
use rizzdb_core::{DataType, Error, Result, Value};

use crate::CatalogLookup;
use crate::parser::{
    ColRef, ConflictAction, InsertSource, InsertValue, JoinClause, OnConflictClause, OrderItem,
    OrderTarget, SelectItem, SelectStmt, SqlExpr, SqlUpdateExpr, Statement, TableRef,
};

/// Result of describing a prepared SQL statement against the current catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedDescription {
    /// Inferred data type for each positional parameter (`$1..=$N`; `None` if unconstrained).
    pub param_types: Vec<Option<DataType>>,
    /// Output column names and types (`None` for statements that return no rows, e.g. DML/DDL).
    pub columns: Option<Vec<(String, DataType)>>,
}

use crate::BindScope;

/// The namespace of table `name`'s live columns, qualified by `qualifier`.
fn table_scope(reader: &impl CatalogLookup, name: &str, qualifier: String) -> Result<BindScope> {
    let tid = reader.table_id(name)?;
    let def = reader.table_def(tid)?;
    let mut scope = BindScope::new(crate::ScopeId(0));
    scope.push_item(Some(qualifier), table_cols(&def))?;
    Ok(scope)
}

fn table_cols(def: &rizzdb_core::TableDef) -> Vec<(String, DataType)> {
    def.live_columns()
        .map(|(_, col)| (col.name.clone(), col.data_type))
        .collect()
}

fn set_param(params: &mut [Option<DataType>], idx: usize, ty: DataType) {
    if idx > 0
        && let Some(slot) = params.get_mut(idx - 1)
        && slot.is_none()
    {
        *slot = Some(ty);
    }
}

/// The output columns of `select` as its bound plan types them (`ADR-0068`): the one binder
/// and coercion pass execution uses, so a description cannot drift from what runs.
fn describe_select(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    let rewritten = rewrite_json_dot_paths(reader, select);
    let select = rewritten.as_ref().unwrap_or(select);
    let bound =
        crate::coercion::bind_and_coerce_select(reader, select, crate::BindMode::Strict, params)?;
    Ok(bound.output_schema)
}

/// Binds `expr` in `scope` (recording the parameter types it implies) and returns its type.
fn bind_expr_type<C: CatalogLookup>(
    reader: Option<&C>,
    expr: &SqlExpr,
    scope: &BindScope,
    params: &mut [Option<DataType>],
) -> Option<DataType> {
    let bound = crate::ir::bind_expr_in_scope_permissive(reader, expr, scope, params);
    crate::coercion::TypeCoercer::coerce_expr(bound).describe_data_type()
}

fn infer_update_expr_params(
    reader: &impl CatalogLookup,
    expr: &SqlUpdateExpr,
    scope: &BindScope,
    expected: DataType,
    params: &mut [Option<DataType>],
) {
    match expr {
        SqlUpdateExpr::Default | SqlUpdateExpr::DecimalLiteral(_) => {}
        SqlUpdateExpr::Expr(e) => {
            if let SqlExpr::Param(idx) = e {
                set_param(params, *idx, expected);
            } else {
                bind_expr_type(Some(reader), e, scope, params);
            }
        }
    }
}

/// Infers the output [`DataType`] of `expr` against a column schema + qualifier list via the
/// unified SQL binder and `TypeCoercion` pass (`ADR-0062`).
pub fn infer_expr_type_in_meta(
    expr: &SqlExpr,
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Option<DataType> {
    let bound = crate::ir::bind_expr_in_meta_permissive(expr, base_cols, quals, &mut []);
    let coerced = crate::coercion::TypeCoercer::coerce_expr(bound);
    coerced.describe_data_type()
}

/// Output [`DataType`] of an aggregate function `func` over an optional input column type.
pub fn agg_output_type(func: AggFunc, input: Option<DataType>) -> DataType {
    crate::ir::agg_output_type(func, input)
}

/// Resolves a live column name on `def` using exact post-folding PostgreSQL identity.
fn live_col_ci(def: &rizzdb_core::TableDef, name: &str) -> Option<rizzdb_core::ColumnId> {
    def.live_column_named(name)
}

/// Describes the output column names and types for a DML `RETURNING <items>` clause against `def`,
/// also inferring any positional parameter types referenced in `RETURNING` expressions.
pub fn describe_returning_items(
    def: &rizzdb_core::TableDef,
    items: &[SelectItem],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    let mut scope = BindScope::new(crate::ScopeId(0));
    scope.push_item(Some(def.name.clone()), table_cols(def))?;
    let mut out = Vec::new();
    // Each wildcard adds the whole table: check the width before expanding it.
    let check_width = |len: usize, add: usize| -> Result<()> {
        crate::Limit::Columns.check(len.saturating_add(add), || "RETURNING projection".into())?;
        Ok(())
    };
    for (i, item) in items.iter().enumerate() {
        let add = match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => scope.entries.len(),
            _ => 1,
        };
        check_width(out.len(), add)?;
        match item {
            SelectItem::Wildcard => {
                for e in &scope.entries {
                    out.push((e.name.clone(), e.binding.data_type));
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                if qual != &def.name {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "table qualifier {qual:?} does not match target table {:?} in RETURNING",
                            def.name
                        ),
                    });
                }
                for e in &scope.entries {
                    out.push((e.name.clone(), e.binding.data_type));
                }
            }
            SelectItem::Column { col, alias } => {
                let dt = scope
                    .resolve_local(col)?
                    .ok_or_else(|| Error::UnknownColumnName {
                        name: col.column.clone(),
                    })?
                    .data_type;
                let name = alias.clone().unwrap_or_else(|| col.column.clone());
                out.push((name, dt));
            }
            SelectItem::Agg { .. } => {
                return Err(Error::InvalidQuery {
                    message: "aggregate functions are not allowed in RETURNING".to_owned(),
                });
            }
            SelectItem::Expr { expr, alias } => {
                let dt = bind_expr_type(None::<&crate::ir::EmptyCatalog>, expr, &scope, params)
                    .unwrap_or(DataType::Int64);
                let name = alias.clone().unwrap_or_else(|| format!("expr_{i}"));
                out.push((name, dt));
            }
        }
    }
    Ok(out)
}

/// Describes parameter types and output column metadata for a parsed SQL [`Statement`].
pub fn describe_stmt(
    reader: &impl CatalogLookup,
    stmt: &Statement,
    param_count: usize,
) -> Result<PreparedDescription> {
    describe_stmt_with_hints(reader, stmt, param_count, &[])
}

/// Like [`describe_stmt`], but seeds unknown parameter slots with caller-supplied type hints
/// (e.g. client-declared OIDs from a PostgreSQL Extended Query `Parse` message).
pub fn describe_stmt_with_hints(
    reader: &impl CatalogLookup,
    stmt: &Statement,
    param_count: usize,
    param_hints: &[Option<DataType>],
) -> Result<PreparedDescription> {
    let mut param_types = vec![None; param_count];
    for (dst, &hint) in param_types.iter_mut().zip(param_hints) {
        if hint.is_some() {
            *dst = hint;
        }
    }
    let first = describe_typed(reader, stmt, param_types)?;
    if first.param_types.iter().all(Option::is_some) {
        return Ok(first);
    }
    // A `$n` whose type nothing implies is `text`, as in PostgreSQL: the server sends its value
    // as text, so the description is made again with that type to match what then runs.
    let text: Vec<Option<DataType>> = first
        .param_types
        .iter()
        .map(|t| Some(t.unwrap_or(DataType::Text)))
        .collect();
    describe_typed(reader, stmt, text)
}

/// The description of `stmt` with the parameter types known so far in `param_types`.
fn describe_typed(
    reader: &impl CatalogLookup,
    stmt: &Statement,
    mut param_types: Vec<Option<DataType>>,
) -> Result<PreparedDescription> {
    match stmt {
        Statement::Select(select) => {
            let cols = describe_select(reader, select, &mut param_types)?;
            Ok(PreparedDescription {
                param_types,
                columns: Some(cols),
            })
        }
        Statement::Explain { query, .. } => {
            let _ = describe_select(reader, query, &mut param_types)?;
            Ok(PreparedDescription {
                param_types,
                columns: Some(vec![("QUERY PLAN".to_owned(), DataType::Text)]),
            })
        }
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let target_types: Vec<DataType> = match columns {
                Some(names) => names
                    .iter()
                    .map(|n| {
                        let cid = live_col_ci(&def, n)
                            .ok_or_else(|| Error::UnknownColumnName { name: n.clone() })?;
                        Ok(def.columns[cid.index()].data_type)
                    })
                    .collect::<Result<_>>()?,
                None => def.live_columns().map(|(_, c)| c.data_type).collect(),
            };
            match source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for (val, &ty) in row.iter().zip(target_types.iter()) {
                            if let InsertValue::Expr(e) = val {
                                if let SqlExpr::Param(idx) = e {
                                    set_param(&mut param_types, *idx, ty);
                                } else {
                                    bind_expr_type(
                                        Some(reader),
                                        e,
                                        &BindScope::new(crate::ScopeId(0)),
                                        &mut param_types,
                                    );
                                }
                            }
                        }
                    }
                }
                InsertSource::Select(sel) => {
                    let _ = describe_select(reader, sel, &mut param_types)?;
                }
            }
            if let Some(OnConflictClause {
                action:
                    ConflictAction::DoUpdate {
                        assignments,
                        filter,
                    },
                ..
            }) = on_conflict
            {
                let mut scope = table_scope(reader, table, table.clone())?;
                scope.push_item(Some("excluded".to_owned()), table_cols(&def))?;
                for (col_name, expr) in assignments {
                    let cid =
                        live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                            name: col_name.clone(),
                        })?;
                    let ty = def.columns[cid.index()].data_type;
                    infer_update_expr_params(reader, expr, &scope, ty, &mut param_types);
                }
                if let Some(f) = filter {
                    bind_expr_type(Some(reader), f, &scope, &mut param_types);
                }
            }
            let out_cols = returning
                .as_deref()
                .map(|items| describe_returning_items(&def, items, &mut param_types))
                .transpose()?;
            Ok(PreparedDescription {
                param_types,
                columns: out_cols,
            })
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let scope = table_scope(reader, table, table.clone())?;
            for (col_name, expr) in assignments {
                let cid = live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                let ty = def.columns[cid.index()].data_type;
                infer_update_expr_params(reader, expr, &scope, ty, &mut param_types);
            }
            if let Some(f) = filter {
                bind_expr_type(Some(reader), f, &scope, &mut param_types);
            }
            let out_cols = returning
                .as_deref()
                .map(|items| describe_returning_items(&def, items, &mut param_types))
                .transpose()?;
            Ok(PreparedDescription {
                param_types,
                columns: out_cols,
            })
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let scope = table_scope(reader, table, table.clone())?;
            if let Some(f) = filter {
                bind_expr_type(Some(reader), f, &scope, &mut param_types);
            }
            let out_cols = returning
                .as_deref()
                .map(|items| describe_returning_items(&def, items, &mut param_types))
                .transpose()?;
            Ok(PreparedDescription {
                param_types,
                columns: out_cols,
            })
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropIndex { .. }
        | Statement::DropTable { .. }
        | Statement::AlterTable { .. }
        | Statement::Truncate { .. }
        | Statement::Checkpoint
        | Statement::CompactTable { .. }
        | Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::RollbackToSavepoint { .. } => Ok(PreparedDescription {
            param_types,
            columns: None,
        }),
    }
}

fn expr_has_matching_col(expr: &SqlExpr, pred: &dyn Fn(&ColRef) -> bool) -> bool {
    match expr {
        SqlExpr::Column(c) => pred(c),
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| expr_has_matching_col(a, pred)),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_has_matching_col(a, pred) || expr_has_matching_col(b, pred)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_matching_col(a, pred),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_matching_col(expr, pred) || expr_has_matching_col(pattern, pred)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_has_matching_col(e, pred))
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_matching_col(w, pred) || expr_has_matching_col(t, pred))
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_has_matching_col(e, pred))
        }
        SqlExpr::Func { args, .. } => args.iter().any(|a| expr_has_matching_col(a, pred)),
    }
}

fn select_has_matching_col(select: &SelectStmt, pred: &dyn Fn(&ColRef) -> bool) -> bool {
    select.items.iter().any(|it| match it {
        SelectItem::Column { col, .. } => pred(col),
        SelectItem::Agg { col: Some(c), .. } => pred(c),
        SelectItem::Expr { expr, .. } => expr_has_matching_col(expr, pred),
        SelectItem::Wildcard
        | SelectItem::QualifiedWildcard(_)
        | SelectItem::Agg { col: None, .. } => false,
    }) || select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_matching_col(f, pred))
        || select
            .group_by
            .iter()
            .any(|g| expr_has_matching_col(g, pred))
        || select
            .having
            .as_ref()
            .is_some_and(|h| expr_has_matching_col(h, pred))
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Col(c) => pred(c),
            OrderTarget::Expr(e) => expr_has_matching_col(e, pred),
            OrderTarget::Agg { .. } | OrderTarget::Ordinal(_) => false,
        })
        || select.joins.iter().any(|j| {
            j.on.as_ref()
                .is_some_and(|e| expr_has_matching_col(e, pred))
        })
}

/// Rewrites 2-part JSON dot-path references `json_col.key` to `JSON_TEXT(json_col, 'key')` when
/// `json_col` does not match any table or alias in scope and uniquely names a live `DataType::Json`
/// column (ADR-0049). Returns `None` if no rewrite is needed.
pub fn rewrite_json_dot_paths(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
) -> Option<SelectStmt> {
    let from = select.from.as_ref()?;
    if !select_has_matching_col(select, &|c| c.table.is_some()) {
        return None;
    }
    let mut qualifiers: Vec<String> = Vec::new();
    let mut json_cols: Vec<String> = Vec::new();
    let mut inspect_tref = |tr: &TableRef| {
        qualifiers.push(tr.qualifier());
        if tr.subquery.is_none()
            && let Ok(tid) = reader.table_id(&tr.name)
            && let Ok(def) = reader.table_def(tid)
        {
            for (_, col) in def.live_columns() {
                if col.data_type == DataType::Json {
                    json_cols.push(col.name.clone());
                }
            }
        }
    };
    inspect_tref(from);
    for j in &select.joins {
        inspect_tref(&j.table);
    }
    if json_cols.is_empty() {
        return None;
    }

    let is_json_dot = |c: &ColRef| -> bool {
        let Some(prefix) = &c.table else {
            return false;
        };
        if qualifiers.iter().any(|q| q == prefix) {
            return false;
        }
        json_cols.iter().filter(|jc| *jc == prefix).count() == 1
    };

    if !select_has_matching_col(select, &is_json_dot) {
        return None;
    }

    let mut changed = false;
    let rewrite_col = |c: &ColRef, changed: &mut bool| -> SqlExpr {
        if is_json_dot(c) {
            *changed = true;
            SqlExpr::Func {
                name: "JSON_TEXT".to_owned(),
                args: vec![
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: c.table.clone().expect("checked"),
                    }),
                    SqlExpr::Literal(Value::text(&c.column)),
                ],
            }
        } else {
            SqlExpr::Column(c.clone())
        }
    };

    fn rewrite_expr(
        expr: &SqlExpr,
        is_json_dot: &dyn Fn(&ColRef) -> bool,
        rc: &dyn Fn(&ColRef, &mut bool) -> SqlExpr,
        changed: &mut bool,
    ) -> SqlExpr {
        match expr {
            SqlExpr::Column(c) => rc(c, changed),
            SqlExpr::Agg { func, arg } => SqlExpr::Agg {
                func: *func,
                arg: arg
                    .as_deref()
                    .map(|a| Box::new(rewrite_expr(a, is_json_dot, rc, changed))),
            },
            SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
            SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
                *op,
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::And(a, b) => SqlExpr::And(
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::Or(a, b) => SqlExpr::Or(
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::Not(a) => SqlExpr::Not(Box::new(rewrite_expr(a, is_json_dot, rc, changed))),
            SqlExpr::IsNull(a) => {
                SqlExpr::IsNull(Box::new(rewrite_expr(a, is_json_dot, rc, changed)))
            }
            SqlExpr::Like {
                expr,
                pattern,
                negated,
            } => SqlExpr::Like {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                pattern: Box::new(rewrite_expr(pattern, is_json_dot, rc, changed)),
                negated: *negated,
            },
            SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
                *op,
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rewrite_expr(a, is_json_dot, rc, changed))),
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => SqlExpr::Case {
                operand: operand
                    .as_deref()
                    .map(|e| Box::new(rewrite_expr(e, is_json_dot, rc, changed))),
                branches: branches
                    .iter()
                    .map(|(w, t)| {
                        (
                            rewrite_expr(w, is_json_dot, rc, changed),
                            rewrite_expr(t, is_json_dot, rc, changed),
                        )
                    })
                    .collect(),
                else_expr: else_expr
                    .as_deref()
                    .map(|e| Box::new(rewrite_expr(e, is_json_dot, rc, changed))),
            },
            SqlExpr::Func { name, args } => {
                if name == "JSON_TEXT"
                    && args.len() == 2
                    && let SqlExpr::Column(c) = &args[0]
                    && let SqlExpr::Literal(Value::Text(rest)) = &args[1]
                    && is_json_dot(c)
                {
                    *changed = true;
                    return SqlExpr::Func {
                        name: name.clone(),
                        args: vec![
                            SqlExpr::Column(ColRef {
                                table: None,
                                column: c.table.clone().expect("checked"),
                            }),
                            SqlExpr::Literal(Value::text(&format!("{}.{}", c.column, rest))),
                        ],
                    };
                }
                SqlExpr::Func {
                    name: name.clone(),
                    args: args
                        .iter()
                        .map(|a| rewrite_expr(a, is_json_dot, rc, changed))
                        .collect(),
                }
            }
            SqlExpr::Cast { expr, target } => SqlExpr::Cast {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                target: target.clone(),
            },
            SqlExpr::InSet {
                expr,
                values,
                negated,
            } => SqlExpr::InSet {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                values: std::sync::Arc::clone(values),
                negated: *negated,
            },
            SqlExpr::InSubquery { .. }
            | SqlExpr::Exists { .. }
            | SqlExpr::ScalarSubquery(_)
            | SqlExpr::ArraySubquery(_) => expr.clone(),
        }
    }

    let items: Vec<SelectItem> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Column { col, alias } if is_json_dot(col) => {
                let expr = rewrite_col(col, &mut changed);
                SelectItem::Expr {
                    expr,
                    alias: alias.clone().or_else(|| Some(col.column.clone())),
                }
            }
            SelectItem::Agg {
                func,
                col: Some(c),
                alias,
            } if is_json_dot(c) => {
                let inner = rewrite_col(c, &mut changed);
                SelectItem::Expr {
                    expr: SqlExpr::Agg {
                        func: *func,
                        arg: Some(Box::new(inner)),
                    },
                    alias: alias.clone(),
                }
            }
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: rewrite_expr(expr, &is_json_dot, &rewrite_col, &mut changed),
                alias: alias.clone(),
            },
            other => other.clone(),
        })
        .collect();
    let filter = select
        .filter
        .as_ref()
        .map(|f| rewrite_expr(f, &is_json_dot, &rewrite_col, &mut changed));
    let group_by: Vec<SqlExpr> = select
        .group_by
        .iter()
        .map(|g| rewrite_expr(g, &is_json_dot, &rewrite_col, &mut changed))
        .collect();
    let having = select
        .having
        .as_ref()
        .map(|h| rewrite_expr(h, &is_json_dot, &rewrite_col, &mut changed));
    let order_by: Vec<OrderItem> = select
        .order_by
        .iter()
        .map(|o| {
            let target = match &o.target {
                OrderTarget::Col(c) if is_json_dot(c) => {
                    OrderTarget::Expr(rewrite_col(c, &mut changed))
                }
                OrderTarget::Expr(e) => {
                    OrderTarget::Expr(rewrite_expr(e, &is_json_dot, &rewrite_col, &mut changed))
                }
                other => other.clone(),
            };
            OrderItem {
                target,
                order: o.order,
            }
        })
        .collect();
    let joins: Vec<JoinClause> = select
        .joins
        .iter()
        .map(|j| JoinClause {
            kind: j.kind,
            natural: j.natural,
            table: j.table.clone(),
            on: j
                .on
                .as_ref()
                .map(|e| rewrite_expr(e, &is_json_dot, &rewrite_col, &mut changed)),
        })
        .collect();

    if !changed {
        return None;
    }
    Some(SelectStmt {
        ctes: select.ctes.clone(),
        distinct: select.distinct,
        items,
        from: select.from.clone(),
        joins,
        filter,
        group_by,
        having,
        order_by,
        limit: select.limit,
        offset: select.offset,
        limit_expr: select.limit_expr.clone(),
        offset_expr: select.offset_expr.clone(),
        unions: select.unions.clone(),
    })
}
