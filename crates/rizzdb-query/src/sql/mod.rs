//! SQL frontend (Phase 34): lexer, recursive-descent parser, binder, and executor for
//! `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`,
//! `CREATE [UNIQUE] INDEX`, and `DROP INDEX`.

mod binder;
mod lexer;
mod parser;

use rizzdb_core::{ColumnId, Error, Result, Row, TableDefInput, Value};
use rizzdb_txn::{Engine, Txn};

use crate::join::execute_logical;
use crate::logical::LogicalPlan;
use crate::plan::plan_logical;
use crate::reader::Reader;
use crate::rewrite::optimize;
use crate::{ResultSet, run};

pub use parser::{
    ColRef, JoinClause, MAX_EXPR_DEPTH, OrderItem, SelectItem, SelectStmt, SqlExpr, Statement,
    TableRef, parse_sql,
};

/// The result of executing a SQL statement.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlResult {
    /// Result rows of a `SELECT`.
    Query(ResultSet),
    /// Plan text of an `EXPLAIN` or `EXPLAIN LOGICAL`.
    Explain(String),
    /// Number of rows inserted, updated, or deleted.
    Affected(usize),
    /// A DDL statement (`CREATE TABLE`, `CREATE INDEX`, `DROP INDEX`) succeeded.
    Ddl,
}

/// Parses, binds, optimizes, and executes a read-only SQL `SELECT` against `reader`.
pub fn execute_sql_query(reader: &impl Reader, sql: &str) -> Result<ResultSet> {
    let Statement::Select(select) = parse_sql(sql)? else {
        return Err(Error::InvalidQuery {
            message: "execute_sql_query accepts SELECT statements only".to_owned(),
        });
    };
    exec_select(reader, &select)
}

/// Executes a `SELECT`, `EXPLAIN`, `INSERT`, `UPDATE`, or `DELETE` inside an existing transaction.
pub fn execute_sql_in_txn(txn: &mut Txn<'_>, sql: &str) -> Result<SqlResult> {
    match parse_sql(sql)? {
        Statement::Select(select) => Ok(SqlResult::Query(exec_select(txn, &select)?)),
        Statement::Explain { logical, query } => {
            Ok(SqlResult::Explain(exec_explain(txn, &query, logical)?))
        }
        Statement::Insert {
            table,
            columns,
            rows,
        } => exec_insert(txn, &table, columns.as_deref(), &rows),
        Statement::Update {
            table,
            assignments,
            filter,
        } => exec_update(txn, &table, &assignments, filter.as_ref()),
        Statement::Delete { table, filter } => exec_delete(txn, &table, filter.as_ref()),
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropIndex { .. } => Err(Error::InvalidQuery {
            message: "DDL statements must be executed via execute_sql(&engine, sql)".to_owned(),
        }),
    }
}

/// Executes any supported SQL statement (`SELECT`, `EXPLAIN`, DML, or DDL) against `engine`.
///
/// DML statements run in their own transaction and commit automatically.
pub fn execute_sql(engine: &Engine, sql: &str) -> Result<SqlResult> {
    match parse_sql(sql)? {
        Statement::Select(select) => {
            let ro = engine.begin_read_only();
            Ok(SqlResult::Query(exec_select(&ro, &select)?))
        }
        Statement::Explain { logical, query } => {
            let ro = engine.begin_read_only();
            Ok(SqlResult::Explain(exec_explain(&ro, &query, logical)?))
        }
        Statement::Insert {
            table,
            columns,
            rows,
        } => {
            let mut tx = engine.begin();
            let res = exec_insert(&mut tx, &table, columns.as_deref(), &rows)?;
            tx.commit()?;
            Ok(res)
        }
        Statement::Update {
            table,
            assignments,
            filter,
        } => {
            let mut tx = engine.begin();
            let res = exec_update(&mut tx, &table, &assignments, filter.as_ref())?;
            tx.commit()?;
            Ok(res)
        }
        Statement::Delete { table, filter } => {
            let mut tx = engine.begin();
            let res = exec_delete(&mut tx, &table, filter.as_ref())?;
            tx.commit()?;
            Ok(res)
        }
        Statement::CreateTable {
            name,
            columns,
            primary_key,
        } => {
            let mut pk_ids = Vec::with_capacity(primary_key.len());
            for pk_name in &primary_key {
                let pos = columns
                    .iter()
                    .position(|c| c.name == *pk_name)
                    .ok_or_else(|| Error::UnknownColumnName {
                        name: pk_name.clone(),
                    })?;
                pk_ids.push(ColumnId::new(
                    u16::try_from(pos).expect("columns fit in u16"),
                ));
            }
            let _ = engine.create_table(TableDefInput {
                name,
                columns,
                primary_key: pk_ids,
            })?;
            Ok(SqlResult::Ddl)
        }
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            bitmap,
        } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(&table)?;
            let def = ro.table_def(table_id)?;
            drop(ro);
            let mut col_ids = Vec::with_capacity(columns.len());
            for col_name in &columns {
                let id =
                    def.live_column_named(col_name)
                        .ok_or_else(|| Error::UnknownColumnName {
                            name: col_name.clone(),
                        })?;
                col_ids.push(id);
            }
            if bitmap {
                if col_ids.len() == 1 {
                    let _ = engine.create_index(&name, table_id, col_ids[0])?;
                } else {
                    let cols: Vec<rizzdb_core::BitmapColumn> = col_ids
                        .into_iter()
                        .map(|column| rizzdb_core::BitmapColumn {
                            column,
                            bands: None,
                        })
                        .collect();
                    let _ = engine.create_bitmap_index(&name, table_id, &cols)?;
                }
            } else {
                let _ = engine.create_ordered_index(&name, table_id, col_ids, unique)?;
            }
            Ok(SqlResult::Ddl)
        }
        Statement::DropIndex { name } => {
            let ro = engine.begin_read_only();
            let found = ro.index(&name);
            drop(ro);
            let Some(idx_id) = found else {
                return Err(Error::InvalidQuery {
                    message: format!("unknown index {name:?}"),
                });
            };
            let _ = engine.drop_index(idx_id)?;
            Ok(SqlResult::Ddl)
        }
    }
}

fn contains_join(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Join { .. } => true,
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. } => contains_join(input),
        LogicalPlan::TableScan { .. } | LogicalPlan::Empty { .. } => false,
    }
}

fn exec_select(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    let logical = binder::bind_select(reader, select)?;
    let opt = optimize(logical);
    // Single-table queries without joins go through the fast physical planner when possible.
    if !contains_join(&opt)
        && !matches!(opt, LogicalPlan::Empty { .. })
        && let Ok(physical) = plan_logical(reader, &opt)
    {
        return run(reader, &physical);
    }
    execute_logical(reader, &opt)
}

fn exec_explain(reader: &impl Reader, select: &SelectStmt, logical_only: bool) -> Result<String> {
    let logical = optimize(binder::bind_select(reader, select)?);
    if logical_only || contains_join(&logical) {
        return Ok(logical.to_string());
    }
    match plan_logical(reader, &logical) {
        Ok(p) => Ok(p.to_string()),
        Err(_) => Ok(logical.to_string()),
    }
}

fn exec_insert(
    txn: &mut Txn<'_>,
    table: &str,
    columns: Option<&[String]>,
    rows: &[Vec<Value>],
) -> Result<SqlResult> {
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let live: Vec<(ColumnId, usize)> = def
        .live_columns()
        .enumerate()
        .map(|(i, (id, _))| (id, i))
        .collect();
    let target_slots: Vec<ColumnId> = match columns {
        None => live.iter().map(|(id, _)| *id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                ids.push(id);
            }
            ids
        }
    };

    for row_vals in rows {
        if row_vals.len() != target_slots.len() {
            return Err(Error::InvalidQuery {
                message: format!(
                    "INSERT expected {} values, got {}",
                    target_slots.len(),
                    row_vals.len()
                ),
            });
        }
        let mut full = vec![Value::Null; def.columns.len()];
        for (&slot, val) in target_slots.iter().zip(row_vals) {
            full[slot.index()] = val.clone();
        }
        txn.insert(table_id, Row::new(full))?;
    }
    Ok(SqlResult::Affected(rows.len()))
}

fn exec_update(
    txn: &mut Txn<'_>,
    table: &str,
    assignments: &[(String, Value)],
    filter: Option<&SqlExpr>,
) -> Result<SqlResult> {
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let bound_filter = filter
        .map(|f| binder::bind_table_filter(&def, f))
        .transpose()?;
    let mut updates: Vec<(ColumnId, Value)> = Vec::with_capacity(assignments.len());
    for (name, val) in assignments {
        let id = def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        updates.push((id, val.clone()));
    }
    let rows = txn.scan(table_id)?;
    let mut affected = 0;
    for (row_id, row) in rows {
        if let Some(f) = &bound_filter
            && binder::eval_table_row_expr(f, &def, &row) != Value::Bool(true)
        {
            continue;
        }
        let mut values: Vec<Value> = (0..def.columns.len())
            .map(|i| {
                row.slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                    .clone()
            })
            .collect();
        for (id, val) in &updates {
            values[id.index()] = val.clone();
        }
        txn.update(table_id, row_id, Row::new(values))?;
        affected += 1;
    }
    Ok(SqlResult::Affected(affected))
}

fn exec_delete(txn: &mut Txn<'_>, table: &str, filter: Option<&SqlExpr>) -> Result<SqlResult> {
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let bound_filter = filter
        .map(|f| binder::bind_table_filter(&def, f))
        .transpose()?;
    let rows = txn.scan(table_id)?;
    let mut affected = 0;
    for (row_id, row) in rows {
        if let Some(f) = &bound_filter
            && binder::eval_table_row_expr(f, &def, &row) != Value::Bool(true)
        {
            continue;
        }
        txn.delete(table_id, row_id)?;
        affected += 1;
    }
    Ok(SqlResult::Affected(affected))
}
