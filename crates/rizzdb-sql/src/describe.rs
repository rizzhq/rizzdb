//! Statement metadata description (`PreparedSql::describe`) for PostgreSQL Extended Query
//! (`Describe`) and client drivers (`tokio-postgres`, `sqlx`, `psycopg`).

use rizzdb_core::ast::AggFunc;
use rizzdb_core::{DataType, Error, Result};

use crate::CatalogLookup;
use crate::parser::{
    ConflictAction, InsertSource, InsertValue, OnConflictClause, SelectItem, SelectStmt, SqlExpr,
    SqlUpdateExpr, Statement,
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
    Ok(crate::row_bind::bind_returning(def, items, params)?.columns)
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
