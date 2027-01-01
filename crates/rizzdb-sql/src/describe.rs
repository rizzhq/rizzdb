//! Statement metadata description (`PreparedSql::describe`) for PostgreSQL Extended Query
//! (`Describe`) and client drivers (`tokio-postgres`, `sqlx`, `psycopg`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::{DataType, Result};

use crate::CatalogLookup;
use crate::bound::BoundStatement;
use crate::parser::{SelectItem, SelectStmt, SqlExpr, Statement};

/// Result of describing a prepared SQL statement against the current catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedDescription {
    /// Inferred data type for each positional parameter (`$1..=$N`; `None` if unconstrained).
    pub param_types: Vec<Option<DataType>>,
    /// Output column names and types (`None` for statements that return no rows, e.g. DML/DDL).
    pub columns: Option<Vec<(String, DataType)>>,
}

fn set_param(params: &mut [Option<DataType>], idx: usize, ty: DataType) {
    if idx > 0
        && let Some(slot) = params.get_mut(idx - 1)
        && slot.is_none()
    {
        *slot = Some(ty);
    }
}

/// Hints bare `$n` projections of an `INSERT INTO ... SELECT` AST from target column types before
/// strict binding so `describe` and `bind` infer identical parameter types.
// recursion-bounded: parsed SelectStmt union nesting is bounded by parser DepthBudget
pub(crate) fn hint_select_ast_params(
    sel: &SelectStmt,
    col_types: &[DataType],
    param_types: &mut [Option<DataType>],
) {
    for (item, &target_ty) in sel.items.iter().zip(col_types.iter()) {
        if let SelectItem::Expr {
            expr: SqlExpr::Param(idx),
            ..
        } = item
        {
            set_param(param_types, *idx, target_ty);
        }
    }
    for (_, _, arm) in &sel.unions {
        hint_select_ast_params(arm, col_types, param_types);
    }
}

/// Output [`DataType`] of an aggregate function `func` over an optional input column type.
pub fn agg_output_type(func: AggFunc, input: Option<DataType>) -> DataType {
    crate::ir::agg_output_type(func, input)
}

fn format_param_types(params: Vec<DataType>, param_count: usize) -> Vec<Option<DataType>> {
    params.into_iter().take(param_count).map(Some).collect()
}

/// Describes the parameter types and output columns of `parsed`, seeding unknown parameter
/// slots with `param_hints` (e.g. client-declared OIDs from a PostgreSQL Extended Query `Parse`
/// message).
///
/// Delegates queries and DML directly to [`crate::bound::bind`] (`docs/internals/sql-and-types.md`, `ADR-0079`) so
/// `describe` and `bind` share a single strict analysis pipeline and cannot diverge on accepted
/// queries, parameter types, or output column types.
///
/// # Errors
///
/// Any binding error.
pub fn describe(
    reader: &impl CatalogLookup,
    parsed: &crate::Parsed,
    param_hints: &[Option<DataType>],
) -> Result<PreparedDescription> {
    let param_count = parsed.param_count();
    if let Statement::Explain { query, .. } = parsed.stmt() {
        let bound = crate::bound::bind_select_query(query, param_count, reader, param_hints)?;
        return Ok(PreparedDescription {
            param_types: format_param_types(bound.params, param_count),
            columns: Some(vec![("QUERY PLAN".to_owned(), DataType::Text)]),
        });
    }
    if let Statement::Utility(crate::utility::Utility::CreateTableAs(ctas)) = parsed.stmt()
        && param_count > 0
    {
        let query = crate::parser::parse_select_only(&ctas.query_sql)?;
        let bound = crate::bound::bind_select_query(&query, param_count, reader, param_hints)?;
        return Ok(PreparedDescription {
            param_types: format_param_types(bound.params, param_count),
            columns: None,
        });
    }
    match crate::bound::bind(parsed, reader, param_hints)? {
        BoundStatement::Query(q) => Ok(PreparedDescription {
            param_types: format_param_types(q.params, param_count),
            columns: Some(q.columns),
        }),
        BoundStatement::Insert(ins) => Ok(PreparedDescription {
            param_types: format_param_types(ins.params, param_count),
            columns: ins.returning.map(|r| r.columns),
        }),
        BoundStatement::Update(upd) => Ok(PreparedDescription {
            param_types: format_param_types(upd.params, param_count),
            columns: upd.returning.map(|r| r.columns),
        }),
        BoundStatement::Delete(del) => Ok(PreparedDescription {
            param_types: format_param_types(del.params, param_count),
            columns: del.returning.map(|r| r.columns),
        }),
        BoundStatement::Other(_) => {
            let param_types = (0..param_count)
                .map(|i| {
                    Some(
                        param_hints
                            .get(i)
                            .copied()
                            .flatten()
                            .unwrap_or(DataType::Text),
                    )
                })
                .collect();
            Ok(PreparedDescription {
                param_types,
                columns: None,
            })
        }
    }
}
