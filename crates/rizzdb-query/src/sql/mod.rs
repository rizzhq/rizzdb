//! SQL frontend: lexer, recursive-descent parser, binder, and executor for
//! `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`,
//! `CREATE [UNIQUE] INDEX`, and `DROP INDEX`.

mod expr_eval;
mod fk;
mod fts_pushdown;
mod json_pushdown;
mod pg_catalog;
mod regex;
mod subquery;
mod vec_expr;

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnId, DataType, Error, ForeignKeyConstraint, Key, KeyRange,
    Result, Row, TableConstraints, TableDef, TableDefInput, Value,
};
pub(crate) use rizzdb_sql::{binder, describe, parser};
use rizzdb_txn::{Engine, Txn};

use crate::join::execute_logical;
use crate::logical::LogicalPlan;
use crate::plan::plan_logical;
use crate::reader::{Reader, ReaderCatalog};
use crate::rewrite::optimize;
use crate::{CmpOp, ResultSet};

pub use fk::check_row_foreign_keys;
pub use rizzdb_sql::{
    AlterTableOp, ColRef, ConflictAction, CteDef, InsertSource, InsertValue, JoinClause,
    MAX_EXPR_DEPTH, OnConflictClause, OrderItem, OrderTarget, ParsedForeignKey,
    PreparedDescription, SelectItem, SelectStmt, SqlArg, SqlArithOp, SqlExpr, SqlUpdateExpr,
    Statement, TableRef, parse_sql, parse_sql_expr,
};

/// Runs `f` with a consistent statement-scoped UTC timestamp for SQL `CURRENT_TIMESTAMP` /
/// `NOW()` / `CURRENT_DATE` evaluation.
pub fn with_statement_clock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = expr_eval::StatementClockGuard::enter();
    f()
}

/// A pre-parsed SQL statement with optional positional parameters (`$1`, `$2`, ...).
///
/// Created once via [`prepare_sql`] and executed repeatedly with different parameter slices
/// without re-lexing or re-parsing. Single-table primary-key point lookups (`SELECT`, `UPDATE`,
/// `DELETE`) and primary-key range scans (`SELECT ... WHERE pk >= $1 AND pk < $2`) also take
/// direct storage fast paths.
#[derive(Clone, Debug)]
pub struct PreparedSql {
    stmt: Statement,
    param_count: usize,
    fast_path: Option<SelectFastPath>,
}

#[derive(Clone, Debug)]
enum SelectFastPath {
    Point(PkSelectFastPath),
    InList(PkInListFastPath),
    Range(PkRangeFastPath),
}

/// Pre-analyzed shape of `SELECT <cols> FROM <table> WHERE <col> = $N | <lit>` (single-table,
/// no joins/grouping/ordering) so repeated OLTP point reads skip binder, optimizer, and planner.
#[derive(Clone, Debug)]
struct PkSelectFastPath {
    table: String,
    key_col: String,
    key_arg: SqlArg,
    /// `None` for `*`, or `Some(vec![(col_name, output_name)])`.
    projection: Option<Vec<(String, String)>>,
    limit_zero: bool,
}

/// Pre-analyzed shape of `SELECT <cols> FROM <table> WHERE <col> IN (<lit|$N>, ...)` (or an
/// equivalent `OR` tree of equalities on one column, single-table, no joins/grouping/ordering)
/// so batched PK lookups skip AST substitution, binder, optimizer, and planner.
#[derive(Clone, Debug)]
struct PkInListFastPath {
    table: String,
    key_col: String,
    key_args: Vec<SqlArg>,
    /// `None` for `*`, or `Some(vec![(col_name, output_name)])`.
    projection: Option<Vec<(String, String)>>,
    limit_zero: bool,
}

#[derive(Clone, Debug)]
enum ArgBound {
    Unbounded,
    Included(SqlArg),
    Excluded(SqlArg),
}

/// Pre-analyzed shape of `SELECT <cols> FROM <table> WHERE <col> >= $1 AND <col> < $2 [ORDER BY
/// <col> ASC] [LIMIT N] [OFFSET M]` (single-table, no joins/grouping/distinct) so repeated OLTP
/// range scans skip binder, optimizer, and planner.
#[derive(Clone, Debug)]
struct PkRangeFastPath {
    table: String,
    key_col: String,
    lower: ArgBound,
    upper: ArgBound,
    /// `None` for `*`, or `Some(vec![(col_name, output_name)])`.
    projection: Option<Vec<(String, String)>>,
    limit: Option<usize>,
    offset: usize,
}

/// Parses and validates a SQL statement for repeated parameterized execution.
pub fn prepare_sql(sql: &str) -> Result<PreparedSql> {
    crate::budget::check_cancel()?;
    let pool_max_tokens = crate::budget::remaining_bytes().map(|rem| {
        // Each spanned token entry in the lexer + parser unzip costs ~64 bytes transiently.
        (rem / 64).clamp(1_024, rizzdb_sql::MAX_TOKENS)
    });
    let max_tokens = pool_max_tokens.unwrap_or(rizzdb_sql::MAX_TOKENS);
    let stmt = match rizzdb_sql::parse_sql_with_token_limit(sql, max_tokens) {
        Ok(s) => s,
        Err(Error::InvalidQuery { ref message })
            if pool_max_tokens.is_some_and(|cap| cap < rizzdb_sql::MAX_TOKENS)
                && message.contains("maximum token limit") =>
        {
            crate::budget::charge_checked(max_tokens.saturating_mul(64).saturating_add(64))?;
            return Err(Error::InvalidQuery {
                message: message.clone(),
            });
        }
        Err(e) => return Err(e),
    };
    let param_count = max_param_in_stmt(&stmt);
    let fast_path = match &stmt {
        Statement::Select(s)
            if s.unions.is_empty()
                && s.limit_expr.is_none()
                && s.offset_expr.is_none()
                && s.from.as_ref().is_none_or(|t| t.table_func.is_none())
                && !pg_catalog::select_references_catalog(s) =>
        {
            analyze_pk_select(s)
                .map(SelectFastPath::Point)
                .or_else(|| analyze_pk_in_list(s).map(SelectFastPath::InList))
                .or_else(|| analyze_pk_range(s).map(SelectFastPath::Range))
        }
        _ => None,
    };
    let prepared = PreparedSql {
        stmt,
        param_count,
        fast_path,
    };
    if crate::budget::metered() {
        crate::budget::charge_checked(prepared.estimated_ast_bytes())?;
    }
    Ok(prepared)
}

impl PreparedSql {
    /// Number of positional parameters (`$1..=$N`) referenced by this statement.
    pub fn param_count(&self) -> usize {
        self.param_count
    }

    /// Returns `true` if executing this statement yields a [`SqlResult::Query`] row set
    /// (`SELECT`, `EXPLAIN`, or DML with a `RETURNING` clause).
    pub fn returns_rows(&self) -> bool {
        match &self.stmt {
            Statement::Select(_) | Statement::Explain { .. } => true,
            Statement::Insert { returning, .. }
            | Statement::Update { returning, .. }
            | Statement::Delete { returning, .. } => returning.is_some(),
            _ => false,
        }
    }

    /// Conservative lower-bound estimate of heap bytes retained by this parsed statement's AST
    /// (used by pgwire to account prepared statements and bound portals accurately against
    /// per-connection and `QueryMemoryPool` ceilings).
    pub fn estimated_ast_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.param_count.saturating_mul(24))
            .saturating_add(estimate_stmt_bytes(&self.stmt))
    }

    /// Executes a prepared `SELECT` against `reader` with `params`.
    pub fn query(&self, reader: &impl Reader, params: &[Value]) -> Result<ResultSet> {
        self.check_params(params)?;
        if let Some(fp) = &self.fast_path
            && let Some(rs) = try_exec_fast_path(reader, fp, params)?
        {
            return Ok(rs);
        }
        let Statement::Select(select) = &self.stmt else {
            return Err(Error::InvalidQuery {
                message: "PreparedSql::query accepts SELECT statements only".to_owned(),
            });
        };
        let bound = subst_select(select, params)?;
        exec_select(reader, &bound)
    }

    /// Executes the prepared statement inside an existing transaction with `params`.
    pub fn execute_in_txn(&self, txn: &mut Txn<'_>, params: &[Value]) -> Result<SqlResult> {
        self.check_params(params)?;
        if let Some(fp) = &self.fast_path
            && let Some(rs) = try_exec_fast_path(txn, fp, params)?
        {
            return Ok(SqlResult::Query(rs));
        }
        exec_stmt_in_txn(txn, &self.stmt, params)
    }

    /// Executes the prepared statement against `engine` with `params` (autocommit for DML).
    pub fn execute(&self, engine: &Engine, params: &[Value]) -> Result<SqlResult> {
        self.check_params(params)?;
        if let Some(fp) = &self.fast_path {
            let ro = engine.begin_read_only();
            if let Some(rs) = try_exec_fast_path(&ro, fp, params)? {
                return Ok(SqlResult::Query(rs));
            }
        }
        exec_stmt_on_engine(engine, &self.stmt, params)
    }

    /// Describes this prepared statement's parameter types and output columns against `reader`
    /// without executing it (used by PostgreSQL Extended Query `Describe`).
    pub fn describe(&self, reader: &impl Reader) -> Result<PreparedDescription> {
        self.describe_with_param_hints(reader, &[])
    }

    /// Like [`Self::describe`], seeding parameter slots with client-declared type hints from
    /// PostgreSQL Extended Query `Parse` OIDs.
    pub fn describe_with_param_hints(
        &self,
        reader: &impl Reader,
        param_hints: &[Option<DataType>],
    ) -> Result<PreparedDescription> {
        let cat = pg_catalog::CatalogReader::new(reader);
        describe::describe_stmt_with_hints(
            &ReaderCatalog(&cat),
            &self.stmt,
            self.param_count,
            param_hints,
        )
    }

    /// Whether this prepared statement is a `SELECT` query.
    pub fn is_select(&self) -> bool {
        matches!(self.stmt, Statement::Select(_))
    }

    /// Executes a prepared `SELECT` against `reader` with `params`, delivering output column
    /// metadata via [`StreamItem::Columns`] followed by [`StreamItem::Batch`] chunks without
    /// materializing the full result set in memory when the plan streams.
    ///
    /// Returns the total number of rows emitted across all batches.
    pub fn stream_query(
        &self,
        reader: &impl Reader,
        params: &[Value],
        mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
    ) -> Result<usize> {
        self.check_params(params)?;
        if let Some(fp) = &self.fast_path {
            match fp {
                SelectFastPath::Range(range_fp) => {
                    if let Some(total) =
                        try_stream_pk_range(reader, range_fp, params, |item| match item {
                            StreamItem::Columns(cols) => sink(StreamItem::Columns(cols)),
                            StreamItem::Batch(rb) => {
                                crate::budget::check_cancel()?;
                                let mut guard = crate::budget::BudgetGuard::new();
                                if crate::budget::metered() {
                                    guard.reserve(crate::budget::columns_bytes(
                                        rb.columns(),
                                        rb.len(),
                                    ))?;
                                }
                                sink(StreamItem::Batch(rb))
                            }
                        })?
                    {
                        return Ok(total);
                    }
                }
                SelectFastPath::InList(in_fp) => {
                    if let Some(total) =
                        try_stream_pk_in_list(reader, in_fp, params, |item| match item {
                            StreamItem::Columns(cols) => sink(StreamItem::Columns(cols)),
                            StreamItem::Batch(rb) => {
                                crate::budget::check_cancel()?;
                                let mut guard = crate::budget::BudgetGuard::new();
                                if crate::budget::metered() {
                                    guard.reserve(crate::budget::columns_bytes(
                                        rb.columns(),
                                        rb.len(),
                                    ))?;
                                }
                                sink(StreamItem::Batch(rb))
                            }
                        })?
                    {
                        return Ok(total);
                    }
                }
                SelectFastPath::Point(_) => {
                    if let Some(rs) = try_exec_fast_path(reader, fp, params)? {
                        sink(StreamItem::Columns(rs.columns()))?;
                        let mut total = 0usize;
                        for rb in rs.into_batches() {
                            if !rb.is_empty() {
                                total += rb.len();
                                sink(StreamItem::Batch(rb))?;
                            }
                        }
                        return Ok(total);
                    }
                }
            }
        }
        let Statement::Select(select) = &self.stmt else {
            return Err(Error::InvalidQuery {
                message: "PreparedSql::stream_query accepts SELECT statements only".to_owned(),
            });
        };
        let bound = subst_select(select, params)?;
        exec_select_stream(reader, &bound, sink)
    }

    /// Whether this statement is an engine maintenance command (`CHECKPOINT` or `COMPACT`,
    /// ADR-0054).
    pub fn is_maintenance(&self) -> bool {
        matches!(
            self.stmt,
            Statement::Checkpoint | Statement::CompactTable { .. }
        )
    }

    /// Whether this statement is a transactional DML statement (`INSERT`, `UPDATE`, `DELETE`, or
    /// `TRUNCATE`) that executes inside an MVCC transaction.
    pub fn is_dml(&self) -> bool {
        matches!(
            self.stmt,
            Statement::Insert { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
                | Statement::Truncate { .. }
        )
    }

    /// Whether this statement is a non-transactional catalog DDL statement executed at the engine
    /// catalog level (`CREATE`/`DROP`/`ALTER`), excluding transactional `TRUNCATE`.
    pub fn is_catalog_ddl(&self) -> bool {
        matches!(
            self.stmt,
            Statement::CreateTable { .. }
                | Statement::CreateIndex { .. }
                | Statement::DropTable { .. }
                | Statement::DropIndex { .. }
                | Statement::AlterTable { .. }
        )
    }

    /// Whether this statement is a DDL statement executed at the engine catalog level.
    pub fn is_ddl(&self) -> bool {
        self.is_catalog_ddl() || matches!(self.stmt, Statement::Truncate { .. })
    }

    /// Formats the PostgreSQL `CommandComplete` tag for this statement and its execution result.
    pub fn command_tag(&self, affected: Option<usize>) -> String {
        match &self.stmt {
            Statement::Select(_) => format!("SELECT {}", affected.unwrap_or(0)),
            Statement::Explain { .. } => "EXPLAIN".to_owned(),
            Statement::Insert { .. } => format!("INSERT 0 {}", affected.unwrap_or(0)),
            Statement::Update { .. } => format!("UPDATE {}", affected.unwrap_or(0)),
            Statement::Delete { .. } => format!("DELETE {}", affected.unwrap_or(0)),
            Statement::CreateTable { .. } => "CREATE TABLE".to_owned(),
            Statement::CreateIndex { .. } => "CREATE INDEX".to_owned(),
            Statement::DropTable { .. } => "DROP TABLE".to_owned(),
            Statement::DropIndex { .. } => "DROP INDEX".to_owned(),
            Statement::AlterTable { .. } => "ALTER TABLE".to_owned(),
            Statement::Truncate { .. } => "TRUNCATE TABLE".to_owned(),
            Statement::Checkpoint => "CHECKPOINT".to_owned(),
            Statement::CompactTable { .. } => "COMPACT TABLE".to_owned(),
            Statement::Begin => "BEGIN".to_owned(),
            Statement::Commit => "COMMIT".to_owned(),
            Statement::Rollback | Statement::RollbackToSavepoint { .. } => "ROLLBACK".to_owned(),
            Statement::Savepoint { .. } => "SAVEPOINT".to_owned(),
            Statement::ReleaseSavepoint { .. } => "RELEASE".to_owned(),
        }
    }

    fn check_params(&self, params: &[Value]) -> Result<()> {
        if params.len() < self.param_count {
            return Err(Error::InvalidQuery {
                message: format!(
                    "statement expects at least {} parameter(s), got {}",
                    self.param_count,
                    params.len()
                ),
            });
        }
        Ok(())
    }
}

/// Streaming query output item delivered by [`PreparedSql::stream_query`].
pub enum StreamItem<'a> {
    /// Output column names and types (delivered once, before any [`Self::Batch`]).
    Columns(&'a [(String, rizzdb_core::DataType)]),
    /// Next non-empty columnar batch of result rows.
    Batch(rizzdb_core::ResultBatch),
}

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

/// Execution summary captured alongside a SQL `SELECT` query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SqlQueryStats {
    /// One-line physical scan summary (e.g. `OrderedIndex idx_name ...`), or `"logical"` when
    /// executed through the multi-table/expression logical executor.
    pub plan: String,
    /// Rows fetched from table storage by an index scan (0 for streaming table scans).
    pub rows_fetched: usize,
    /// Ordered-index entries requested from storage (populated by `Database::query_with_stats`).
    pub ordered_entries_asked: usize,
    /// Rows returned by the query.
    pub rows_out: usize,
}

thread_local! {
    static LAST_SQL_PLAN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static LAST_SQL_ROWS_FETCHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The plans of the plain selects an `EXPLAIN ANALYZE` on this thread has run
    /// (`None`: no `EXPLAIN ANALYZE` is running).
    static ANALYZE_PLANS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn record_analyze_plan(plan: String) {
    LAST_SQL_PLAN.with(|p| *p.borrow_mut() = plan.clone());
    ANALYZE_PLANS.with(|p| {
        if let Some(plans) = p.borrow_mut().as_mut() {
            plans.push(plan);
        }
    });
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

/// Executes a read-only SQL `SELECT` query and returns both the [`ResultSet`] and
/// [`SqlQueryStats`] (physical plan line and fetched-row counter).
pub fn execute_sql_query_with_stats(
    reader: &impl Reader,
    sql: &str,
) -> Result<(ResultSet, SqlQueryStats)> {
    LAST_SQL_PLAN.with(|p| p.borrow_mut().clear());
    LAST_SQL_ROWS_FETCHED.with(|f| f.set(0));
    let rs = execute_sql_query(reader, sql)?;
    let plan = LAST_SQL_PLAN.with(|p| {
        let s = p.borrow();
        if s.is_empty() {
            "logical".to_owned()
        } else {
            s.clone()
        }
    });
    let stats = SqlQueryStats {
        plan,
        rows_fetched: LAST_SQL_ROWS_FETCHED.with(std::cell::Cell::get),
        ordered_entries_asked: 0,
        rows_out: rs.row_count(),
    };
    Ok((rs, stats))
}

/// Executes a `SELECT`, `EXPLAIN`, `INSERT`, `UPDATE`, or `DELETE` inside an existing transaction.
pub fn execute_sql_in_txn(txn: &mut Txn<'_>, sql: &str) -> Result<SqlResult> {
    let stmt = parse_sql(sql)?;
    exec_stmt_in_txn(txn, &stmt, &[])
}

/// Executes any supported SQL statement (`SELECT`, `EXPLAIN`, DML, or DDL) against `engine`.
///
/// DML statements run in their own transaction and commit automatically.
pub fn execute_sql(engine: &Engine, sql: &str) -> Result<SqlResult> {
    let stmt = parse_sql(sql)?;
    exec_stmt_on_engine(engine, &stmt, &[])
}

fn with_stmt_savepoint<T>(
    txn: &mut Txn<'_>,
    f: impl FnOnce(&mut Txn<'_>) -> Result<T>,
) -> Result<T> {
    let sp = txn.savepoint();
    match f(txn) {
        Ok(res) => {
            txn.release_savepoint(sp);
            Ok(res)
        }
        Err(e) => {
            txn.rollback_to(sp);
            Err(e)
        }
    }
}

fn exec_stmt_in_txn(txn: &mut Txn<'_>, stmt: &Statement, params: &[Value]) -> Result<SqlResult> {
    match stmt {
        Statement::Select(select) => {
            let bound = subst_select(select, params)?;
            Ok(SqlResult::Query(exec_select(txn, &bound)?))
        }
        Statement::Explain {
            logical,
            analyze,
            query,
        } => {
            let bound = subst_select(query, params)?;
            Ok(SqlResult::Explain(exec_explain(
                txn, &bound, *logical, *analyze,
            )?))
        }
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => with_stmt_savepoint(txn, |txn| {
            exec_insert(
                txn,
                table,
                columns.as_deref(),
                source,
                on_conflict.as_ref(),
                returning.as_deref(),
                params,
            )
        }),
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            with_stmt_savepoint(txn, |txn| {
                exec_update(
                    txn,
                    table,
                    assignments,
                    bound_filter.as_ref(),
                    returning.as_deref(),
                    params,
                )
            })
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            with_stmt_savepoint(txn, |txn| {
                exec_delete(
                    txn,
                    table,
                    bound_filter.as_ref(),
                    returning.as_deref(),
                    params,
                )
            })
        }
        Statement::Truncate { table } => {
            let table_id = txn.table(table)?;
            fk::check_no_external_fk_dependents(txn, table_id)?;
            with_stmt_savepoint(txn, |txn| exec_delete(txn, table, None, None, &[]))
        }
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            storage,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
        } => with_stmt_savepoint(txn, |txn| {
            let (input, constraints, resolved_uniques) = prepare_create_table_ddl(
                txn,
                name,
                columns,
                primary_key,
                default_exprs,
                checks,
                unique_constraints,
                foreign_keys,
                type_bounds,
            )?;
            let _ = txn.create_table_with_unique_indexes(
                input,
                *storage,
                constraints,
                resolved_uniques,
                *if_not_exists,
            )?;
            Ok(SqlResult::Ddl)
        }),
        Statement::CreateIndex {
            name,
            if_not_exists,
            table,
            columns,
            desc,
            bands,
            unique,
            bitmap,
            fulltext,
        } => with_stmt_savepoint(txn, |txn| {
            let table_id = txn.table(table)?;
            let def = txn.table_def(table_id)?;
            let mut col_ids = Vec::with_capacity(columns.len());
            for col_name in columns {
                let id = live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                col_ids.push(id);
            }
            let kind = if *fulltext {
                rizzdb_core::IndexKind::Fulltext { columns: col_ids }
            } else if *bitmap {
                if col_ids.len() == 1 && bands[0].is_none() {
                    if def.columns[col_ids[0].index()].data_type == rizzdb_core::DataType::Json {
                        rizzdb_core::IndexKind::JsonBitmap { column: col_ids[0] }
                    } else {
                        rizzdb_core::IndexKind::Bitmap {
                            columns: vec![rizzdb_core::BitmapColumn {
                                column: col_ids[0],
                                bands: None,
                            }],
                        }
                    }
                } else {
                    let cols = col_ids
                        .into_iter()
                        .zip(bands)
                        .map(|(column, bounds)| {
                            let bands = bounds
                                .as_ref()
                                .map(|b| {
                                    let ty = def.columns[column.index()].data_type;
                                    rizzdb_core::Bands::new(ty, b.clone())
                                })
                                .transpose()?;
                            Ok(rizzdb_core::BitmapColumn { column, bands })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    rizzdb_core::IndexKind::Bitmap { columns: cols }
                }
            } else {
                rizzdb_core::IndexKind::Ordered {
                    columns: col_ids,
                    desc: desc.clone(),
                    unique: *unique,
                }
            };
            let _ = txn.create_index_def(name, table_id, kind, *if_not_exists)?;
            Ok(SqlResult::Ddl)
        }),
        Statement::DropIndex { name } => with_stmt_savepoint(txn, |txn| {
            let Some(idx_id) = txn.index(name) else {
                return Err(Error::InvalidQuery {
                    message: format!("unknown index {name:?}"),
                });
            };
            fk::check_drop_index_fks(txn, idx_id)?;
            txn.drop_index(idx_id)?;
            Ok(SqlResult::Ddl)
        }),
        Statement::DropTable { name, if_exists } => with_stmt_savepoint(txn, |txn| {
            let found = txn.table(name);
            match found {
                Ok(table_id) => {
                    fk::check_no_external_fk_dependents(txn, table_id)?;
                    txn.drop_table(table_id)?;
                    Ok(SqlResult::Ddl)
                }
                Err(Error::UnknownTableName { .. }) if *if_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }),
        Statement::AlterTable { table, op } => with_stmt_savepoint(txn, |txn| {
            let table_id = txn.table(table)?;
            let def = txn.table_def(table_id)?;
            match op {
                AlterTableOp::AddColumn {
                    column,
                    default,
                    type_bound,
                } => {
                    let coerced_default =
                        default.clone().coerce_numeric_literal(column.data_type)?;
                    let _ = txn.add_column_with_bound(
                        table_id,
                        column.clone(),
                        coerced_default,
                        *type_bound,
                    )?;
                }
                AlterTableOp::DropColumn { name } => {
                    let cid = live_col_ci(&def, name)
                        .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                    let col_name = &def.columns[cid.index()].name;
                    for chk in &def.constraints.checks {
                        if let Ok(expr) = parse_sql_expr(&chk.expr)
                            && expr_references_col(&expr, col_name)
                        {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                                ),
                            });
                        }
                    }
                    fk::check_drop_column_fks(txn, table_id, &def, cid)?;
                    txn.drop_column(table_id, cid)?;
                }
                AlterTableOp::RenameColumn { old_name, new_name } => {
                    let cid =
                        live_col_ci(&def, old_name).ok_or_else(|| Error::UnknownColumnName {
                            name: old_name.clone(),
                        })?;
                    let preview = def.evolve(
                        &rizzdb_core::SchemaChange::RenameColumn {
                            column: cid,
                            name: new_name.clone(),
                        },
                        rizzdb_core::Timestamp::new(1),
                        1,
                    )?;
                    validate_table_checks(&preview)?;
                    txn.rename_column(table_id, cid, new_name)?;
                }
            }
            Ok(SqlResult::Ddl)
        }),
        Statement::Checkpoint | Statement::CompactTable { .. } => Err(Error::InvalidQuery {
            message: "CHECKPOINT and COMPACT cannot run inside a transaction block".to_owned(),
        }),
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::RollbackToSavepoint { .. } => Err(Error::InvalidQuery {
            message: "transaction control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT) must be executed via Connection::execute or pgwire".to_owned(),
        }),
    }
}

type PreparedCreateTable = (
    TableDefInput,
    rizzdb_core::TableConstraints,
    Vec<(String, Vec<ColumnId>)>,
);

#[allow(clippy::too_many_arguments)]
fn prepare_create_table_ddl(
    ro: &Txn<'_>,
    name: &str,
    columns: &[rizzdb_core::ColumnDef],
    primary_key: &[String],
    default_exprs: &[(String, String)],
    checks: &[CheckConstraint],
    unique_constraints: &[(Option<String>, Vec<String>)],
    foreign_keys: &[rizzdb_sql::ParsedForeignKey],
    type_bounds: &[(String, rizzdb_core::ColumnTypeBound)],
) -> Result<PreparedCreateTable> {
    if columns.len() > rizzdb_sql::MAX_COLUMNS {
        return Err(Error::InvalidSchema {
            message: format!(
                "table {name:?} has {} columns (maximum is {})",
                columns.len(),
                rizzdb_sql::MAX_COLUMNS
            ),
        });
    }
    let col_index: HashMap<&str, ColumnId> = columns
        .iter()
        .enumerate()
        .map(|(pos, c)| {
            let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
                message: format!("table {name:?} has too many columns"),
            })?);
            Ok((c.name.as_str(), cid))
        })
        .collect::<Result<_>>()?;
    let mut pk_ids = Vec::with_capacity(primary_key.len());
    for pk_name in primary_key {
        let &cid = col_index
            .get(pk_name.as_str())
            .ok_or_else(|| Error::UnknownColumnName {
                name: pk_name.clone(),
            })?;
        pk_ids.push(cid);
    }
    // Validate UNIQUE constraints before creating the table so invalid column lists never
    // leave a partial table behind.
    let mut resolved_uniques: Vec<(String, Vec<ColumnId>)> =
        Vec::with_capacity(unique_constraints.len());
    let mut used_unique_names: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(unique_constraints.len());
    let mut base_counters: HashMap<String, usize> = HashMap::new();
    for (opt_name, cols) in unique_constraints {
        crate::budget::check_cancel()?;
        if cols.is_empty() {
            return Err(Error::InvalidQuery {
                message: "UNIQUE constraint must specify at least one column".to_owned(),
            });
        }
        let mut col_ids = Vec::with_capacity(cols.len());
        let mut canonical_names = Vec::with_capacity(cols.len());
        for col_name in cols {
            let &cid =
                col_index
                    .get(col_name.as_str())
                    .ok_or_else(|| Error::UnknownColumnName {
                        name: col_name.clone(),
                    })?;
            if col_ids.contains(&cid) {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "column {col_name:?} specified more than once in UNIQUE constraint"
                    ),
                });
            }
            col_ids.push(cid);
            canonical_names.push(columns[cid.index()].name.as_str());
        }
        let idx_name = if let Some(explicit) = opt_name {
            used_unique_names.insert(explicit.clone());
            explicit.clone()
        } else {
            let base_name = format!("{name}_{}_key", canonical_names.join("_"));
            if used_unique_names.insert(base_name.clone()) {
                base_name
            } else {
                let counter = base_counters.entry(base_name.clone()).or_insert(1);
                loop {
                    let candidate = format!("{base_name}_{}", *counter);
                    *counter += 1;
                    if used_unique_names.insert(candidate.clone()) {
                        break candidate;
                    }
                }
            }
        };
        resolved_uniques.push((idx_name, col_ids));
    }
    let resolved_fks =
        fk::resolve_create_table_fks(ro, name, columns, &pk_ids, &resolved_uniques, foreign_keys)?;
    let constraints = build_table_constraints(
        name,
        columns,
        default_exprs,
        checks,
        resolved_fks,
        type_bounds,
    )?;
    let input = TableDefInput {
        name: name.to_owned(),
        columns: columns.to_vec(),
        primary_key: pk_ids,
    };
    Ok((input, constraints, resolved_uniques))
}

fn exec_stmt_on_engine(engine: &Engine, stmt: &Statement, params: &[Value]) -> Result<SqlResult> {
    match stmt {
        Statement::Select(select) => {
            let ro = engine.begin_read_only();
            let bound = subst_select(select, params)?;
            Ok(SqlResult::Query(exec_select(&ro, &bound)?))
        }
        Statement::Explain {
            logical,
            analyze,
            query,
        } => {
            let ro = engine.begin_read_only();
            let bound = subst_select(query, params)?;
            Ok(SqlResult::Explain(exec_explain(
                &ro, &bound, *logical, *analyze,
            )?))
        }
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => {
            let mut tx = engine.begin();
            let res = exec_insert(
                &mut tx,
                table,
                columns.as_deref(),
                source,
                on_conflict.as_ref(),
                returning.as_deref(),
                params,
            )?;
            tx.commit()?;
            Ok(res)
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            let mut tx = engine.begin();
            let res = exec_update(
                &mut tx,
                table,
                assignments,
                bound_filter.as_ref(),
                returning.as_deref(),
                params,
            )?;
            tx.commit()?;
            Ok(res)
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            let mut tx = engine.begin();
            let res = exec_delete(
                &mut tx,
                table,
                bound_filter.as_ref(),
                returning.as_deref(),
                params,
            )?;
            tx.commit()?;
            Ok(res)
        }
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            storage,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
        } => {
            let ro = engine.begin_read_only();
            let (input, constraints, resolved_uniques) = prepare_create_table_ddl(
                &ro,
                name,
                columns,
                primary_key,
                default_exprs,
                checks,
                unique_constraints,
                foreign_keys,
                type_bounds,
            )?;
            drop(ro);
            let _ = engine.create_table_with_unique_indexes(
                input,
                *storage,
                constraints,
                resolved_uniques,
                *if_not_exists,
            )?;
            Ok(SqlResult::Ddl)
        }
        Statement::CreateIndex {
            name,
            if_not_exists,
            table,
            columns,
            desc,
            bands,
            unique,
            bitmap,
            fulltext,
        } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(table)?;
            let def = ro.table_def(table_id)?;
            drop(ro);
            let mut col_ids = Vec::with_capacity(columns.len());
            for col_name in columns {
                let id = live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                col_ids.push(id);
            }
            let res = if *fulltext {
                engine.create_fulltext_index(name, table_id, col_ids)
            } else if *bitmap {
                if col_ids.len() == 1 && bands[0].is_none() {
                    if def.columns[col_ids[0].index()].data_type == rizzdb_core::DataType::Json {
                        engine.create_json_bitmap_index(name, table_id, col_ids[0])
                    } else {
                        engine.create_index(name, table_id, col_ids[0])
                    }
                } else {
                    let cols = col_ids
                        .into_iter()
                        .zip(bands)
                        .map(|(column, bounds)| {
                            let bands = bounds
                                .as_ref()
                                .map(|b| {
                                    let ty = def.columns[column.index()].data_type;
                                    rizzdb_core::Bands::new(ty, b.clone())
                                })
                                .transpose()?;
                            Ok(rizzdb_core::BitmapColumn { column, bands })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    engine.create_bitmap_index(name, table_id, &cols)
                }
            } else {
                let created = engine.create_ordered_index_with_desc(
                    name,
                    table_id,
                    col_ids,
                    desc.clone(),
                    *unique,
                );
                match created {
                    Ok((idx_id, ts)) => {
                        // Wait synchronously for backfill, uniqueness validation, and `IndexReady`
                        // before returning success to SQL callers (PostgreSQL `CREATE [UNIQUE]
                        // INDEX` semantics; ADR-0030 online engine API remains available below SQL).
                        loop {
                            if let Err(cancel_err) = crate::budget::check_cancel_now() {
                                let _ = engine.drop_index(idx_id);
                                return Err(cancel_err);
                            }
                            match engine
                                .wait_index_ready(idx_id, std::time::Duration::from_millis(50))
                            {
                                Ok(_) => break Ok((idx_id, ts)),
                                Err(Error::NotCovered { .. }) => continue,
                                Err(e) => {
                                    // Clean up any non-dropped failed index (for `UniqueViolation`
                                    // the builder already dropped it, so `drop_index` is a no-op).
                                    let _ = engine.drop_index(idx_id);
                                    break Err(e);
                                }
                            }
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            match res {
                Ok(_) => Ok(SqlResult::Ddl),
                Err(Error::TableExists { .. }) if *if_not_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }
        Statement::DropIndex { name } => {
            let ro = engine.begin_read_only();
            let found = ro.index(name);
            if let Some(idx_id) = found {
                fk::check_drop_index_fks(&ro, idx_id)?;
            }
            drop(ro);
            let Some(idx_id) = found else {
                return Err(Error::InvalidQuery {
                    message: format!("unknown index {name:?}"),
                });
            };
            let _ = engine.drop_index(idx_id)?;
            Ok(SqlResult::Ddl)
        }
        Statement::DropTable { name, if_exists } => {
            let ro = engine.begin_read_only();
            let found = ro.table(name);
            if let Ok(table_id) = found {
                fk::check_no_external_fk_dependents(&ro, table_id)?;
            }
            drop(ro);
            match found {
                Ok(table_id) => {
                    let _ = engine.drop_table(table_id)?;
                    Ok(SqlResult::Ddl)
                }
                Err(Error::UnknownTableName { .. }) if *if_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }
        Statement::AlterTable { table, op } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(table)?;
            let def = ro.table_def(table_id)?;
            match op {
                AlterTableOp::AddColumn {
                    column,
                    default,
                    type_bound,
                } => {
                    drop(ro);
                    let coerced_default =
                        default.clone().coerce_numeric_literal(column.data_type)?;
                    let _ = engine.add_column_with_bound(
                        table_id,
                        column.clone(),
                        coerced_default,
                        *type_bound,
                    )?;
                }
                AlterTableOp::DropColumn { name } => {
                    let cid = live_col_ci(&def, name)
                        .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                    let col_name = &def.columns[cid.index()].name;
                    for chk in &def.constraints.checks {
                        if let Ok(expr) = parse_sql_expr(&chk.expr)
                            && expr_references_col(&expr, col_name)
                        {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                                ),
                            });
                        }
                    }
                    fk::check_drop_column_fks(&ro, table_id, &def, cid)?;
                    drop(ro);
                    let _ = engine.drop_column(table_id, cid)?;
                }
                AlterTableOp::RenameColumn { old_name, new_name } => {
                    drop(ro);
                    let cid =
                        live_col_ci(&def, old_name).ok_or_else(|| Error::UnknownColumnName {
                            name: old_name.clone(),
                        })?;
                    let preview = def.evolve(
                        &rizzdb_core::SchemaChange::RenameColumn {
                            column: cid,
                            name: new_name.clone(),
                        },
                        rizzdb_core::Timestamp::new(1),
                        1,
                    )?;
                    validate_table_checks(&preview)?;
                    let _ = engine.rename_column(table_id, cid, new_name)?;
                }
            }
            Ok(SqlResult::Ddl)
        }
        Statement::Truncate { table } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(table)?;
            fk::check_no_external_fk_dependents(&ro, table_id)?;
            drop(ro);
            let (_, removed, _) = engine.truncate_table(table_id)?;
            Ok(SqlResult::Affected(
                usize::try_from(removed).unwrap_or(usize::MAX),
            ))
        }
        Statement::Checkpoint => {
            engine.checkpoint_flushing()?;
            Ok(SqlResult::Ddl)
        }
        Statement::CompactTable { table } => {
            let table_id = engine.begin_read_only().table(table)?;
            engine.checkpoint_flushing()?;
            match engine.lsm_compact_all(table_id) {
                Ok(()) => Ok(SqlResult::Ddl),
                // The internal Reference test authority has no LSM runs; treating COMPACT as a
                // post-checkpoint no-op lets sqllogictest suites run unchanged across Reference,
                // Lsm, and Column (ADR-0054).
                Err(Error::Unsupported { message }) if message.ends_with("is not an LSM table") => {
                    Ok(SqlResult::Ddl)
                }
                Err(e) => Err(e),
            }
        }
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::RollbackToSavepoint { .. } => Err(Error::InvalidQuery {
            message: "transaction control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT) must be executed via Connection::execute or pgwire".to_owned(),
        }),
    }
}

/// Live column lookup shared across SQL DML/DDL and fast-path planners (exact post-folding
/// PostgreSQL identity; ADR-0058 amendment).
pub(super) fn live_col_ci(def: &rizzdb_core::TableDef, name: &str) -> Option<ColumnId> {
    def.live_column_named(name)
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

fn exec_select_with_reader(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    if subquery::select_has_subqueries(select) {
        return subquery::exec_select_with_subqueries(reader, select);
    }
    exec_select_core(reader, select)
}

pub(super) fn lower_limit_offset(select: &SelectStmt) -> Result<Option<SelectStmt>> {
    if select_has_limit_offset_expr(select) {
        Ok(Some(subst_select(select, &[])?))
    } else {
        Ok(None)
    }
}

fn exec_select(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    let lowered = lower_limit_offset(select)?;
    let select = lowered.as_ref().unwrap_or(select);
    let _cat_fn = pg_catalog::CatalogFnGuard::enter_if_needed(reader, select);
    if pg_catalog::select_references_catalog(select) {
        let coerced = pg_catalog::coerce_catalog_oid_literals(select);
        let cat = pg_catalog::CatalogReader::new(reader);
        exec_select_with_reader(&cat, &coerced)
    } else {
        exec_select_with_reader(reader, select)
    }
}

pub(super) fn exec_select_core(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    let rewritten = rewrite_json_dot_paths(reader, select);
    let select = rewritten.as_ref().unwrap_or(select);
    let unified = expr_eval::unify_float_branch_exprs(reader, select);
    let select = unified.as_ref().unwrap_or(select);
    if expr_eval::select_needs_expr_eval(select)
        || expr_eval::select_has_non_coercible_mixed_cmp(reader, select)
    {
        return expr_eval::exec_select_with_exprs(reader, select, &|plain| {
            exec_select_plain(reader, plain)
        });
    }
    exec_select_plain(reader, select)
}

fn exec_select_plain(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    use rizzdb_core::profile::{self, Phase};
    // Single-table queries without joins go through the fast physical planner when possible.
    let (opt, physical) = profile::timed(Phase::Plan, || {
        let opt = optimize(binder::bind_select(&ReaderCatalog(reader), select)?);
        crate::budget::check_cancel()?;
        let physical = if !contains_join(&opt) && !matches!(opt, LogicalPlan::Empty { .. }) {
            plan_logical(reader, &opt).ok()
        } else {
            None
        };
        Ok::<_, Error>((opt, physical))
    })?;
    ANALYZE_PLANS.with(|p| {
        if let Some(plans) = p.borrow_mut().as_mut() {
            plans.push(match &physical {
                Some(physical) => physical.to_string(),
                None => opt.to_string(),
            });
        }
    });
    let plain_res = if let Some(physical) = physical {
        let scan_line = format!("{physical}")
            .lines()
            .last()
            .unwrap_or("physical")
            .trim()
            .to_owned();
        LAST_SQL_PLAN.with(|p| *p.borrow_mut() = scan_line);
        let ctx = crate::ExecCtx::current();
        let res = crate::run_with_ctx(reader, &physical, &ctx);
        LAST_SQL_ROWS_FETCHED.with(|f| f.set(ctx.rows_fetched()));
        res
    } else {
        LAST_SQL_PLAN.with(|p| *p.borrow_mut() = "logical".to_owned());
        execute_logical(reader, &opt)
    };
    let rs = match plain_res {
        Ok(rs) => rs,
        Err(Error::NumericOverflow) if select_has_sum_agg(select) => {
            return expr_eval::exec_agg_widening(reader, select, &|s| exec_select_plain(reader, s));
        }
        Err(e) => return Err(e),
    };
    if !select.distinct && select.offset.unwrap_or(0) == 0 {
        return Ok(rs);
    }
    apply_distinct_and_offset(
        rs,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )
}

fn expr_has_sum_agg(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Agg { func, arg } => {
            matches!(func, crate::AggFunc::Sum | crate::AggFunc::SumDistinct)
                || arg.as_deref().is_some_and(expr_has_sum_agg)
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_sum_agg(a) || expr_has_sum_agg(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_sum_agg(a),
        SqlExpr::Like { expr, pattern, .. } => expr_has_sum_agg(expr) || expr_has_sum_agg(pattern),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_sum_agg)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_sum_agg(w) || expr_has_sum_agg(t))
                || else_expr.as_deref().is_some_and(expr_has_sum_agg)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_sum_agg),
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
    }
}

fn select_has_sum_agg(select: &SelectStmt) -> bool {
    select.items.iter().any(|it| match it {
        SelectItem::Agg {
            func: crate::AggFunc::Sum | crate::AggFunc::SumDistinct,
            ..
        } => true,
        SelectItem::Expr { expr, .. } => expr_has_sum_agg(expr),
        _ => false,
    }) || select.having.as_ref().is_some_and(expr_has_sum_agg)
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg {
                func: crate::AggFunc::Sum | crate::AggFunc::SumDistinct,
                ..
            } => true,
            OrderTarget::Expr(e) => expr_has_sum_agg(e),
            _ => false,
        })
}

fn exec_select_stream(
    reader: &impl Reader,
    select: &SelectStmt,
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<usize> {
    if !pg_catalog::select_references_catalog(select) && !subquery::select_has_subqueries(select) {
        let rewritten = rewrite_json_dot_paths(reader, select);
        let eff = rewritten.as_ref().unwrap_or(select);
        if !expr_eval::select_needs_expr_eval(eff)
            && !expr_eval::select_has_non_coercible_mixed_cmp(reader, eff)
        {
            let plain = PlainPlan::prepare(reader, eff)?;
            if plain.can_stream() {
                let cols = plain.schema();
                sink(StreamItem::Columns(&cols))?;
                let mut total = 0usize;
                plain.stream(reader, |rb| {
                    if !rb.is_empty() {
                        total += rb.len();
                        sink(StreamItem::Batch(rb))?;
                    }
                    Ok(())
                })?;
                return Ok(total);
            }
        } else if let Some(total) = expr_eval::try_stream_select_with_exprs(reader, eff, &mut sink)?
        {
            return Ok(total);
        }
    }
    let rs = exec_select(reader, select)?;
    sink(StreamItem::Columns(rs.columns()))?;
    let mut total = 0usize;
    for rb in rs.into_batches() {
        if !rb.is_empty() {
            total += rb.len();
            sink(StreamItem::Batch(rb))?;
        }
    }
    Ok(total)
}

/// Pre-planned base scan for vectorized expression evaluation (`vec_expr`), avoiding duplicate
/// binding/planning and enabling single-table batch streaming via [`crate::exec::run_each`].
pub(super) struct PlainPlan {
    opt: LogicalPlan,
    physical: Option<crate::plan::Plan>,
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
}

impl PlainPlan {
    pub(super) fn prepare(reader: &impl Reader, select: &SelectStmt) -> Result<Self> {
        use rizzdb_core::profile::{self, Phase};
        let (opt, physical) = profile::timed(Phase::Plan, || {
            let opt = optimize(binder::bind_select(&ReaderCatalog(reader), select)?);
            crate::budget::check_cancel()?;
            let physical = if !contains_join(&opt) && !matches!(opt, LogicalPlan::Empty { .. }) {
                plan_logical(reader, &opt).ok()
            } else {
                None
            };
            Ok::<_, Error>((opt, physical))
        })?;
        Ok(Self {
            opt,
            physical,
            distinct: select.distinct,
            offset: select.offset.unwrap_or(0),
            limit: select.limit,
        })
    }

    pub(super) fn schema(&self) -> Vec<(String, rizzdb_core::DataType)> {
        match &self.physical {
            Some(p) => p.query.output.clone(),
            None => self.opt.schema(),
        }
    }

    /// Returns `true` when this plan can stream output batches one at a time via
    /// [`crate::exec::run_each`] without full-result materialization.
    pub(super) fn can_stream(&self) -> bool {
        let Some(physical) = &self.physical else {
            return false;
        };
        !physical.query.is_aggregate() && physical.query.order_by.is_empty() && !self.distinct
    }

    /// Executes the planned base scan, streaming one [`rizzdb_core::ResultBatch`] at a time via
    /// [`crate::exec::run_each`] whenever the physical plan is an unaggregated, unordered scan.
    pub(super) fn stream(
        self,
        reader: &impl Reader,
        mut sink: impl FnMut(rizzdb_core::ResultBatch) -> Result<()>,
    ) -> Result<()> {
        ANALYZE_PLANS.with(|p| {
            if let Some(plans) = p.borrow_mut().as_mut() {
                plans.push(match &self.physical {
                    Some(physical) => physical.to_string(),
                    None => self.opt.to_string(),
                });
            }
        });
        if let Some(physical) = self.physical {
            let scan_line = format!("{physical}")
                .lines()
                .last()
                .unwrap_or("physical")
                .trim()
                .to_owned();
            LAST_SQL_PLAN.with(|p| *p.borrow_mut() = scan_line);
            if !physical.query.is_aggregate()
                && physical.query.order_by.is_empty()
                && !self.distinct
            {
                if self.limit == Some(0) {
                    return Ok(());
                }
                if self.offset == 0 && self.limit.is_none() {
                    return crate::exec::run_each(reader, &physical, sink);
                }
                let mut skip = self.offset;
                let mut rem = self.limit;
                return crate::exec::run_each(reader, &physical, |rb| {
                    if rem == Some(0) {
                        return Ok(());
                    }
                    let n = rb.len();
                    if skip >= n {
                        skip -= n;
                        return Ok(());
                    }
                    let start = skip;
                    skip = 0;
                    let avail = n - start;
                    let take = rem.map_or(avail, |r| r.min(avail));
                    if let Some(r) = &mut rem {
                        *r -= take;
                    }
                    if take == 0 {
                        return Ok(());
                    }
                    if start == 0 && take == n {
                        sink(rb)
                    } else {
                        let idx: Vec<usize> = (start..start + take).collect();
                        let cols = rb.columns().iter().map(|c| c.gather(&idx)).collect();
                        sink(rizzdb_core::ResultBatch::new(cols))
                    }
                });
            }
            let ctx = crate::ExecCtx::current();
            let mut rs = crate::run_with_ctx(reader, &physical, &ctx)?;
            LAST_SQL_ROWS_FETCHED.with(|f| f.set(ctx.rows_fetched()));
            if self.distinct || self.offset > 0 {
                rs = apply_distinct_and_offset(rs, self.distinct, self.offset, self.limit)?;
            }
            for rb in rs.into_batches() {
                if !rb.is_empty() {
                    sink(rb)?;
                }
            }
            return Ok(());
        }
        LAST_SQL_PLAN.with(|p| *p.borrow_mut() = "logical".to_owned());
        let mut rs = execute_logical(reader, &self.opt)?;
        if self.distinct || self.offset > 0 {
            rs = apply_distinct_and_offset(rs, self.distinct, self.offset, self.limit)?;
        }
        for rb in rs.into_batches() {
            if !rb.is_empty() {
                sink(rb)?;
            }
        }
        Ok(())
    }
}

/// Scale-invariant SQL row equality for `DISTINCT` / `UNION` deduplication.
pub(super) fn sql_row_eq(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.sql_set_eq(y))
}

/// Scale-invariant hash consistent with [`sql_row_eq`] for `DISTINCT` / `UNION` hash tables.
pub(super) fn sql_row_hash(row: &[Value]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = crate::kernels::FxHasher::default();
    row.len().hash(&mut h);
    for v in row {
        v.sql_set_hash(&mut h);
    }
    h.finish()
}

fn apply_distinct_and_offset(
    rs: ResultSet,
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<ResultSet> {
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::Materialize);
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
    }
    let meta = rs.columns().to_vec();
    let mut rows = rs.to_rows();
    if distinct {
        let mut table = crate::kernels::GroupTable::default();
        let mut unique: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        for (i, row) in rows.into_iter().enumerate() {
            if (i & 4095) == 0 {
                crate::budget::check_cancel()?;
            }
            let h = sql_row_hash(&row);
            if table.find(h, |j| sql_row_eq(&unique[j], &row)).is_none() {
                let idx = table.insert(h) as usize;
                debug_assert_eq!(idx, unique.len());
                unique.push(row);
            }
        }
        rows = unique;
    }
    if offset >= rows.len() {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    if offset > 0 {
        rows.drain(..offset);
    }
    if let Some(lim) = limit
        && rows.len() > lim
    {
        rows.truncate(lim);
    }
    Ok(ResultSet::from_rows(meta, rows))
}

fn exec_explain(
    reader: &impl Reader,
    select: &SelectStmt,
    logical_only: bool,
    analyze: bool,
) -> Result<String> {
    if analyze {
        // `EXPLAIN ANALYZE` runs the query and reports the plan of every plain select it ran
        // (one per CTE, subquery or expression layer, in execution order) and what the run did.
        ANALYZE_PLANS.with(|p| *p.borrow_mut() = Some(Vec::new()));
        let (rs, profile) = rizzdb_core::profile::capture(|| exec_select(reader, select));
        let plans = ANALYZE_PLANS
            .with(|p| p.borrow_mut().take())
            .unwrap_or_default();
        let rows = rs?.row_count();
        return Ok(format!("{}\nRows: {rows}\n{profile}", plans.join("\n")));
    }
    if let Some(plan) = fts_pushdown::explain_fts_select(reader, select)? {
        return Ok(plan);
    }
    let cat = pg_catalog::CatalogReader::new(reader);
    let logical = optimize(binder::bind_select(&ReaderCatalog(&cat), select)?);
    crate::budget::check_cancel()?;
    if logical_only || contains_join(&logical) {
        return Ok(logical.to_string());
    }
    match plan_logical(&cat, &logical) {
        Ok(p) => Ok(p.to_string()),
        Err(_) => Ok(logical.to_string()),
    }
}

fn parse_finite_float_text(text: &str) -> Result<Value> {
    let f: f64 = text.parse().map_err(|_| Error::InvalidValue {
        message: format!("invalid float literal {text:?}"),
    })?;
    if !f.is_finite() {
        return Err(Error::InvalidValue {
            message: format!("float literal {text:?} is not finite"),
        });
    }
    Ok(Value::float(f))
}

fn check_finite_float(v: Value) -> Result<Value> {
    Ok(v)
}

fn resolve_arg(arg: &SqlArg, params: &[Value]) -> Result<Value> {
    match arg {
        SqlArg::Literal(v) => check_finite_float(v.clone()),
        SqlArg::DecimalText(s) => parse_finite_float_text(s),
        SqlArg::Param(idx) => {
            let v = params
                .get(*idx - 1)
                .cloned()
                .ok_or_else(|| Error::InvalidQuery {
                    message: format!("missing parameter ${idx}"),
                })?;
            check_finite_float(v)
        }
    }
}

/// Pre-parsed `DEFAULT` and `CHECK` expressions for a table, reused across every row of an
/// `INSERT`, `UPDATE`, or `COPY FROM STDIN` (ADR-0056).
pub struct CompiledTableConstraints {
    defaults: HashMap<ColumnId, (String, SqlExpr)>,
    checks: Vec<(Option<String>, SqlExpr)>,
}

impl CompiledTableConstraints {
    /// Parses the catalog-stored `DEFAULT` and `CHECK` SQL expressions of `def`.
    pub fn compile(def: &TableDef) -> Result<Self> {
        let mut defaults = HashMap::with_capacity(def.constraints.default_exprs.len());
        for (&cid, expr_sql) in &def.constraints.default_exprs {
            if !def.is_dropped(cid) {
                defaults.insert(cid, (expr_sql.clone(), parse_sql_expr(expr_sql)?));
            }
        }
        let mut checks = Vec::with_capacity(def.constraints.checks.len());
        for chk in &def.constraints.checks {
            checks.push((chk.name.clone(), parse_sql_expr(&chk.expr)?));
        }
        Ok(Self { defaults, checks })
    }

    /// Whether the table defines any `DEFAULT` expressions beyond column storage defaults.
    pub fn has_defaults(&self) -> bool {
        !self.defaults.is_empty()
    }

    /// Whether the table defines any `CHECK` constraints.
    pub fn has_checks(&self) -> bool {
        !self.checks.is_empty()
    }

    /// Evaluates the default value for column `cid` (or `Value::Null` for dropped columns).
    pub fn eval_default(&self, def: &TableDef, cid: ColumnId) -> Result<Value> {
        if def.is_dropped(cid) {
            return Ok(Value::Null);
        }
        if let Some((raw_sql, expr)) = self.defaults.get(&cid) {
            let dt = def.columns[cid.index()].data_type;
            let raw_val = if let Ok(Some(v)) = dt.parse_decimal_literal(raw_sql.trim()) {
                v
            } else {
                let val = check_finite_float(eval_no_row_expr(expr)?)?;
                if let Value::Text(s) = &val
                    && dt != rizzdb_core::DataType::Text
                {
                    match dt.parse_assignment_value(s) {
                        Ok(parsed_val) => parsed_val,
                        Err(Error::NumericOverflow) => return Err(Error::NumericOverflow),
                        Err(_) => val.coerce_numeric_literal(dt)?,
                    }
                } else {
                    val.coerce_numeric_literal(dt)?
                }
            };
            if let Some(&bound) = def.constraints.type_bounds.get(&cid) {
                return bound.enforce_assignment(raw_val);
            }
            return Ok(raw_val);
        }
        let stored = def.default_of(cid).clone();
        if let Some(&bound) = def.constraints.type_bounds.get(&cid) {
            return bound.enforce_assignment(stored);
        }
        Ok(stored)
    }

    /// Validates all table `CHECK` constraints against `row` using SQL three-valued logic
    /// (`TRUE` and `UNKNOWN`/`NULL` pass; `FALSE` fails with [`Error::CheckViolation`]).
    pub fn check_row(&self, def: &TableDef, row: &Row) -> Result<()> {
        if self.checks.is_empty() {
            return Ok(());
        }
        for (name, expr) in &self.checks {
            let val = eval_table_row_sql_expr(expr, def, row)?;
            match val {
                Value::Bool(true) | Value::Null => {}
                Value::Bool(false) => {
                    return Err(Error::CheckViolation {
                        table: def.name.clone(),
                        constraint: name
                            .clone()
                            .unwrap_or_else(|| format!("{}_check", def.name)),
                    });
                }
                other => {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "CHECK constraint must evaluate to boolean, found {:?}",
                            expr_eval::value_data_type(&other)
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Enforces column type bounds (`SMALLINT`/`INT`/`VARCHAR`/`CHAR`), `NOT NULL` and column-type
    /// invariants (`TableDef::check_row`), and table `CHECK` constraints in one shared step used
    /// by both SQL `INSERT` and `COPY FROM STDIN`.
    pub fn finalize_insert_row(&self, def: &TableDef, mut values: Vec<Value>) -> Result<Row> {
        def.apply_type_bounds(&mut values)?;
        let row = Row::new(values);
        def.check_row(&row)?;
        self.check_row(def, &row)?;
        Ok(row)
    }
}

/// Shared foreign-key validator for multi-row `INSERT` and `COPY FROM STDIN` statements.
///
/// Enforces foreign-key constraints without cloning full rows: external foreign keys are checked
/// immediately when no self-reference exists, while self-referential (or statement-deferred) rows
/// record only their 8-byte [`rizzdb_core::RowId`] under optional [`crate::QueryMemoryPool`]
/// metering and verify every written row once the statement finishes.
pub struct InsertFkValidator {
    has_fks: bool,
    has_self_ref_fk: bool,
    deferred_row_ids: Vec<rizzdb_core::RowId>,
    pending_bytes: usize,
    reservations: Vec<crate::MemoryReservation>,
}

impl InsertFkValidator {
    /// Creates an [`InsertFkValidator`] configured from `def`'s foreign-key metadata.
    #[must_use]
    pub fn new(def: &TableDef) -> Self {
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let has_self_ref_fk = def
            .constraints
            .foreign_keys
            .iter()
            .any(|fk| fk.parent_table == def.id);
        Self {
            has_fks,
            has_self_ref_fk,
            deferred_row_ids: Vec::new(),
            pending_bytes: 0,
            reservations: Vec::new(),
        }
    }

    /// Whether the target table defines any outgoing foreign-key constraints.
    #[inline]
    #[must_use]
    pub fn has_fks(&self) -> bool {
        self.has_fks
    }

    /// Records `row_id` for end-of-statement foreign-key verification, metering buffered IDs
    /// against `pool` (when supplied explicitly) or the active query budget otherwise.
    pub fn defer_row_id(
        &mut self,
        row_id: rizzdb_core::RowId,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
    ) -> Result<()> {
        if !self.has_fks {
            return Ok(());
        }
        let step = std::mem::size_of::<rizzdb_core::RowId>();
        if let Some(pool) = pool {
            self.pending_bytes = self.pending_bytes.saturating_add(step);
            if self.pending_bytes >= 64 * 1024 {
                self.reservations.push(pool.reserve(self.pending_bytes)?);
                self.pending_bytes = 0;
            }
        } else {
            crate::budget::charge_checked(step)?;
        }
        self.deferred_row_ids.push(row_id);
        Ok(())
    }

    /// Inserts a validated `row` into `table_id`, checking external foreign keys immediately when
    /// no self-reference exists or deferring `RowId` verification for self-referential tables.
    pub fn insert_and_check(
        &mut self,
        txn: &mut Txn<'_>,
        table_id: rizzdb_core::TableId,
        def: &TableDef,
        row: Row,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
    ) -> Result<rizzdb_core::RowId> {
        if self.has_fks && !self.has_self_ref_fk {
            fk::check_row_foreign_keys(txn, def, &row)?;
        }
        let rid = txn.insert(table_id, row)?;
        if self.has_self_ref_fk {
            self.defer_row_id(rid, pool)?;
        }
        Ok(rid)
    }

    /// Completes all deferred foreign-key checks for `table_id` and releases buffered ID memory.
    pub fn finish(
        mut self,
        txn: &mut Txn<'_>,
        table_id: rizzdb_core::TableId,
        def: &TableDef,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
    ) -> Result<()> {
        if let Some(pool) = pool
            && self.pending_bytes > 0
        {
            self.reservations.push(pool.reserve(self.pending_bytes)?);
            self.pending_bytes = 0;
        }
        for rid in self.deferred_row_ids {
            crate::budget::check_cancel()?;
            if let Some(row) = txn.get(table_id, rid)? {
                fk::check_row_foreign_keys(txn, def, &row)?;
            }
        }
        Ok(())
    }
}

fn validate_expr_restrictions(
    expr: &SqlExpr,
    ctx: &str,
    allow_cols: Option<(&str, &[ColumnDef])>,
    allow_params: bool,
) -> Result<()> {
    match expr {
        SqlExpr::Column(c) => match allow_cols {
            None => {
                return Err(Error::InvalidQuery {
                    message: format!("column reference {:?} is not allowed in {ctx}", c.column),
                });
            }
            Some((table_name, cols)) => {
                if let Some(t) = &c.table
                    && t != table_name
                {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "table qualifier {t:?} does not match target table {table_name:?} in {ctx}"
                        ),
                    });
                }
                if !cols.iter().any(|col| col.name == c.column) {
                    return Err(Error::UnknownColumnName {
                        name: c.column.clone(),
                    });
                }
            }
        },
        SqlExpr::Param(_) if !allow_params => {
            return Err(Error::InvalidQuery {
                message: format!("parameters are not allowed in {ctx}"),
            });
        }
        SqlExpr::Agg { .. } => {
            return Err(Error::InvalidQuery {
                message: format!("aggregate functions are not allowed in {ctx}"),
            });
        }
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            return Err(Error::InvalidQuery {
                message: format!("subqueries are not allowed in {ctx}"),
            });
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            validate_expr_restrictions(a, ctx, allow_cols, allow_params)?;
            validate_expr_restrictions(b, ctx, allow_cols, allow_params)?;
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_expr_restrictions(a, ctx, allow_cols, allow_params)?;
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_expr_restrictions(expr, ctx, allow_cols, allow_params)?;
            validate_expr_restrictions(pattern, ctx, allow_cols, allow_params)?;
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_expr_restrictions(op, ctx, allow_cols, allow_params)?;
            }
            for (w, t) in branches {
                validate_expr_restrictions(w, ctx, allow_cols, allow_params)?;
                validate_expr_restrictions(t, ctx, allow_cols, allow_params)?;
            }
            if let Some(el) = else_expr {
                validate_expr_restrictions(el, ctx, allow_cols, allow_params)?;
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                validate_expr_restrictions(a, ctx, allow_cols, allow_params)?;
            }
        }
    }
    Ok(())
}

fn validate_live_row_expr(expr: &SqlExpr, def: &TableDef, ctx: &str) -> Result<()> {
    match expr {
        SqlExpr::Column(c) => {
            if let Some(t) = &c.table
                && t != &def.name
            {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "table qualifier {t:?} does not match target table {:?} in {ctx}",
                        def.name
                    ),
                });
            }
            if live_col_ci(def, &c.column).is_none() {
                return Err(Error::UnknownColumnName {
                    name: c.column.clone(),
                });
            }
        }
        SqlExpr::Agg { .. } => {
            return Err(Error::InvalidQuery {
                message: format!("aggregate functions are not allowed in {ctx}"),
            });
        }
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            return Err(Error::InvalidQuery {
                message: format!("subqueries are not allowed in {ctx}"),
            });
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            validate_live_row_expr(a, def, ctx)?;
            validate_live_row_expr(b, def, ctx)?;
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_live_row_expr(a, def, ctx)?;
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_live_row_expr(expr, def, ctx)?;
            validate_live_row_expr(pattern, def, ctx)?;
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_live_row_expr(op, def, ctx)?;
            }
            for (w, t) in branches {
                validate_live_row_expr(w, def, ctx)?;
                validate_live_row_expr(t, def, ctx)?;
            }
            if let Some(el) = else_expr {
                validate_live_row_expr(el, def, ctx)?;
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                validate_live_row_expr(a, def, ctx)?;
            }
        }
    }
    Ok(())
}

fn expr_references_col(expr: &SqlExpr, col_name: &str) -> bool {
    match expr {
        SqlExpr::Column(c) => c.column == col_name,
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Agg { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_references_col(a, col_name) || expr_references_col(b, col_name)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_references_col(a, col_name),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_references_col(expr, col_name) || expr_references_col(pattern, col_name)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_references_col(e, col_name))
                || branches.iter().any(|(w, t)| {
                    expr_references_col(w, col_name) || expr_references_col(t, col_name)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_references_col(e, col_name))
        }
        SqlExpr::Func { args, .. } => args.iter().any(|a| expr_references_col(a, col_name)),
    }
}

fn eval_no_row_expr(expr: &SqlExpr) -> Result<Value> {
    expr_eval::eval_sql_expr(
        expr,
        &|c| {
            Err(Error::InvalidQuery {
                message: format!("column reference {:?} is not allowed here", c.column),
            })
        },
        &|_, _| {
            Err(Error::InvalidQuery {
                message: "aggregate functions are not allowed here".to_owned(),
            })
        },
    )
}

fn eval_table_row_sql_expr(expr: &SqlExpr, def: &TableDef, row: &Row) -> Result<Value> {
    expr_eval::eval_sql_expr(
        expr,
        &|c| {
            if let Some(t) = &c.table
                && t != &def.name
            {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "table qualifier {t:?} does not match target table {:?}",
                        def.name
                    ),
                });
            }
            let cid = live_col_ci(def, &c.column).ok_or_else(|| Error::UnknownColumnName {
                name: c.column.clone(),
            })?;
            Ok(row.slot(def, cid).clone())
        },
        &|_, _| {
            Err(Error::InvalidQuery {
                message: "aggregate functions are not allowed here".to_owned(),
            })
        },
    )
}

fn build_table_constraints(
    table_name: &str,
    columns: &[ColumnDef],
    default_exprs: &[(String, String)],
    checks: &[CheckConstraint],
    foreign_keys: Vec<ForeignKeyConstraint>,
    type_bounds: &[(String, rizzdb_core::ColumnTypeBound)],
) -> Result<TableConstraints> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let mut bounds_map = BTreeMap::new();
    for (col_name, bound) in type_bounds {
        let pos = columns
            .iter()
            .position(|c| c.name == *col_name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: col_name.clone(),
            })?;
        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
            message: format!("table {table_name:?} has too many columns"),
        })?);
        bounds_map.insert(cid, *bound);
    }
    let mut map = BTreeMap::new();
    for (col_name, expr_sql) in default_exprs {
        let pos = columns
            .iter()
            .position(|c| c.name == *col_name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: col_name.clone(),
            })?;
        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
            message: format!("table {table_name:?} has too many columns"),
        })?);
        let col = &columns[pos];
        let parsed = parse_sql_expr(expr_sql)?;
        validate_expr_restrictions(&parsed, "DEFAULT expression", None, false)?;
        let sample = if let Ok(Some(v)) = col.data_type.parse_decimal_literal(expr_sql.trim()) {
            v
        } else {
            let v = check_finite_float(eval_no_row_expr(&parsed)?)?;
            if let Value::Text(s) = &v
                && col.data_type != rizzdb_core::DataType::Text
            {
                match col.data_type.parse_assignment_value(s) {
                    Ok(parsed_val) => parsed_val,
                    Err(Error::NumericOverflow) => return Err(Error::NumericOverflow),
                    Err(_) => v.coerce_numeric_literal(col.data_type)?,
                }
            } else {
                v.coerce_numeric_literal(col.data_type)?
            }
        };
        if sample != Value::Null && !col.data_type.admits(&sample) {
            return Err(Error::InvalidValue {
                message: format!(
                    "DEFAULT expression for column {:?} produced value incompatible with {:?}",
                    col.name, col.data_type
                ),
            });
        }
        if let Some(&bound) = bounds_map.get(&cid) {
            let _ = bound.enforce_assignment(sample)?;
        }
        map.insert(cid, expr_sql.clone());
    }
    let mut validated_checks = Vec::with_capacity(checks.len());
    for chk in checks {
        let parsed = parse_sql_expr(&chk.expr)?;
        validate_expr_restrictions(
            &parsed,
            "CHECK constraint",
            Some((table_name, columns)),
            false,
        )?;
        validated_checks.push(chk.clone());
    }
    Ok(TableConstraints {
        default_exprs: map,
        checks: validated_checks,
        foreign_keys,
        type_bounds: bounds_map,
    })
}

fn validate_table_checks(def: &TableDef) -> Result<()> {
    if def.constraints.checks.is_empty() {
        return Ok(());
    }
    let live_cols: Vec<rizzdb_core::ColumnDef> =
        def.live_columns().map(|(_, c)| c.clone()).collect();
    for chk in &def.constraints.checks {
        let parsed = parse_sql_expr(&chk.expr)?;
        validate_expr_restrictions(
            &parsed,
            "CHECK constraint",
            Some((&def.name, &live_cols)),
            false,
        )?;
    }
    Ok(())
}

fn resolve_insert_value(
    val: &InsertValue,
    target: DataType,
    def: &TableDef,
    compiled: &CompiledTableConstraints,
    slot: ColumnId,
    params: &[Value],
) -> Result<Value> {
    match val {
        InsertValue::Default => compiled.eval_default(def, slot),
        InsertValue::DecimalText(s) => {
            if let Some(v) = target.parse_decimal_literal(s)? {
                return Ok(v);
            }
            parse_finite_float_text(s)?.coerce_numeric_literal(target)
        }
        InsertValue::Expr(expr) => {
            validate_expr_restrictions(expr, "VALUES expression", None, true)?;
            if let SqlExpr::Literal(Value::Text(s)) = expr
                && target != DataType::Text
            {
                return target.parse_assignment_value(s);
            }
            let bound = subst_expr(expr, params)?;
            let evaluated = check_finite_float(eval_no_row_expr(&bound)?)?;
            evaluated.coerce_numeric_literal(target)
        }
    }
}

fn init_insert_row(
    def: &TableDef,
    compiled: &CompiledTableConstraints,
    specified: &[bool],
) -> Result<Vec<Value>> {
    let mut full = Vec::with_capacity(def.columns.len());
    for (i, &is_spec) in specified.iter().enumerate() {
        let cid = ColumnId::new(u16::try_from(i).expect("columns fit in u16"));
        if def.is_dropped(cid) || is_spec {
            full.push(Value::Null);
        } else {
            full.push(compiled.eval_default(def, cid)?);
        }
    }
    Ok(full)
}

fn validate_conflict_row_expr(expr: &SqlExpr, def: &TableDef, ctx: &str) -> Result<()> {
    match expr {
        SqlExpr::Column(c) => {
            if let Some(t) = &c.table
                && t != &def.name
                && t != "excluded"
            {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "table qualifier {t:?} does not match target table {:?} or EXCLUDED in {ctx}",
                        def.name
                    ),
                });
            }
            if live_col_ci(def, &c.column).is_none() {
                return Err(Error::UnknownColumnName {
                    name: c.column.clone(),
                });
            }
        }
        SqlExpr::Agg { .. } => {
            return Err(Error::InvalidQuery {
                message: format!("aggregate functions are not allowed in {ctx}"),
            });
        }
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            return Err(Error::InvalidQuery {
                message: format!("subqueries are not allowed in {ctx}"),
            });
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            validate_conflict_row_expr(a, def, ctx)?;
            validate_conflict_row_expr(b, def, ctx)?;
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_conflict_row_expr(a, def, ctx)?;
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_conflict_row_expr(expr, def, ctx)?;
            validate_conflict_row_expr(pattern, def, ctx)?;
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_conflict_row_expr(op, def, ctx)?;
            }
            for (w, t) in branches {
                validate_conflict_row_expr(w, def, ctx)?;
                validate_conflict_row_expr(t, def, ctx)?;
            }
            if let Some(el) = else_expr {
                validate_conflict_row_expr(el, def, ctx)?;
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                validate_conflict_row_expr(a, def, ctx)?;
            }
        }
    }
    Ok(())
}

fn eval_conflict_row_sql_expr(
    expr: &SqlExpr,
    def: &TableDef,
    existing: &Row,
    excluded: &Row,
) -> Result<Value> {
    expr_eval::eval_sql_expr(
        expr,
        &|c| {
            let cid = live_col_ci(def, &c.column).ok_or_else(|| Error::UnknownColumnName {
                name: c.column.clone(),
            })?;
            match c.table.as_deref() {
                Some("excluded") => Ok(excluded.slot(def, cid).clone()),
                Some(t) if t != def.name => Err(Error::InvalidQuery {
                    message: format!(
                        "table qualifier {t:?} does not match target table {:?} or EXCLUDED",
                        def.name
                    ),
                }),
                _ => Ok(existing.slot(def, cid).clone()),
            }
        },
        &|_, _| {
            Err(Error::InvalidQuery {
                message: "aggregate functions are not allowed in ON CONFLICT".to_owned(),
            })
        },
    )
}

enum ConflictArbiter {
    PrimaryKey,
    UniqueIndex(rizzdb_core::IndexId),
    Any(Vec<rizzdb_core::IndexId>),
}

enum BoundConflictAction {
    DoNothing,
    DoUpdate {
        assignments: Vec<(ColumnId, BoundUpdateExpr)>,
        filter: Option<SqlExpr>,
    },
}

struct CompiledOnConflict {
    arbiter: ConflictArbiter,
    action: BoundConflictAction,
}

fn bind_conflict_update_expr(
    expr: &SqlUpdateExpr,
    def: &TableDef,
    target_type: DataType,
    params: &[Value],
) -> Result<BoundUpdateExpr> {
    match expr {
        SqlUpdateExpr::Default => Ok(BoundUpdateExpr::Default),
        SqlUpdateExpr::DecimalLiteral(s) => {
            if let Some(val) = target_type.parse_decimal_literal(s)? {
                return Ok(BoundUpdateExpr::Literal(val));
            }
            Ok(BoundUpdateExpr::Literal(parse_finite_float_text(s)?))
        }
        SqlUpdateExpr::Expr(e) => {
            if let SqlExpr::Literal(Value::Text(s)) = e
                && target_type != DataType::Text
            {
                return Ok(BoundUpdateExpr::Literal(
                    target_type.parse_assignment_value(s)?,
                ));
            }
            let bound = subst_expr(e, params)?;
            validate_conflict_row_expr(&bound, def, "ON CONFLICT DO UPDATE SET")?;
            if let SqlExpr::Literal(v) = &bound {
                return Ok(BoundUpdateExpr::Literal(check_finite_float(v.clone())?));
            }
            Ok(BoundUpdateExpr::Expr(bound))
        }
    }
}

fn compile_on_conflict(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    def: &TableDef,
    clause: &OnConflictClause,
    params: &[Value],
) -> Result<CompiledOnConflict> {
    let unique_ixs: Vec<rizzdb_core::IndexDef> = txn.active_unique_indexes_of(table_id);
    let arbiter = match &clause.target_columns {
        None => ConflictArbiter::Any(unique_ixs.iter().map(|ix| ix.id).collect()),
        Some(cols) => {
            if cols.is_empty() {
                return Err(Error::InvalidQuery {
                    message: "ON CONFLICT column list cannot be empty".to_owned(),
                });
            }
            let mut target_ids = Vec::with_capacity(cols.len());
            for name in cols {
                let cid = live_col_ci(def, name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if target_ids.contains(&cid) {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "column {name:?} specified more than once in ON CONFLICT target"
                        ),
                    });
                }
                target_ids.push(cid);
            }
            target_ids.sort();
            let mut pk_sorted = def.primary_key.clone();
            pk_sorted.sort();
            if !pk_sorted.is_empty() && target_ids == pk_sorted {
                ConflictArbiter::PrimaryKey
            } else if let Some(ix) = unique_ixs.iter().find(|ix| {
                let mut ix_cols = ix.columns().to_vec();
                ix_cols.sort();
                ix_cols == target_ids
            }) {
                ConflictArbiter::UniqueIndex(ix.id)
            } else {
                return Err(Error::InvalidQuery {
                    message:
                        "there is no unique or exclusion constraint matching the ON CONFLICT specification"
                            .to_owned(),
                });
            }
        }
    };

    let action = match &clause.action {
        ConflictAction::DoNothing => BoundConflictAction::DoNothing,
        ConflictAction::DoUpdate {
            assignments,
            filter,
        } => {
            let mut bound_assignments = Vec::with_capacity(assignments.len());
            for (col_name, expr) in assignments {
                let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                if bound_assignments.iter().any(|(prev, _)| *prev == cid) {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "column {col_name:?} assigned more than once in ON CONFLICT DO UPDATE"
                        ),
                    });
                }
                let ty = def.columns[cid.index()].data_type;
                bound_assignments.push((cid, bind_conflict_update_expr(expr, def, ty, params)?));
            }
            let bound_filter = filter
                .as_ref()
                .map(|f| -> Result<SqlExpr> {
                    let b = subst_expr(f, params)?;
                    validate_conflict_row_expr(&b, def, "ON CONFLICT WHERE")?;
                    Ok(b)
                })
                .transpose()?;
            BoundConflictAction::DoUpdate {
                assignments: bound_assignments,
                filter: bound_filter,
            }
        }
    };

    Ok(CompiledOnConflict { arbiter, action })
}

fn probe_conflict_row(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    def: &TableDef,
    arbiter: &ConflictArbiter,
    proposed: &Row,
) -> Result<Option<rizzdb_core::RowId>> {
    let probe_pk = || -> Result<Option<rizzdb_core::RowId>> {
        if !def.has_primary_key() {
            return Ok(None);
        }
        let mut pk_vals = Vec::with_capacity(def.primary_key.len());
        for &cid in &def.primary_key {
            let v = proposed.slot(def, cid);
            if matches!(v, Value::Null) {
                return Ok(None);
            }
            pk_vals.push(v.clone());
        }
        txn.row_id_by_pk(table_id, &pk_vals)
    };
    match arbiter {
        ConflictArbiter::PrimaryKey => probe_pk(),
        ConflictArbiter::UniqueIndex(ix_id) => {
            txn.row_id_by_unique_index(table_id, *ix_id, proposed)
        }
        ConflictArbiter::Any(ix_ids) => {
            if let Some(rid) = probe_pk()? {
                return Ok(Some(rid));
            }
            for &ix_id in ix_ids {
                if let Some(rid) = txn.row_id_by_unique_index(table_id, ix_id, proposed)? {
                    return Ok(Some(rid));
                }
            }
            Ok(None)
        }
    }
}

enum BoundReturningItem {
    Wildcard,
    Column(ColumnId),
    Expr(SqlExpr),
}

fn project_returning_rows(
    def: &TableDef,
    items: &[SelectItem],
    rows: &[Row],
    params: &[Value],
) -> Result<ResultSet> {
    let mut param_types: Vec<Option<DataType>> =
        params.iter().map(expr_eval::value_data_type).collect();
    let mut meta = describe::describe_returning_items(def, items, &mut param_types)?;
    if meta.len() > rizzdb_sql::MAX_COLUMNS {
        return Err(Error::InvalidQuery {
            message: format!(
                "RETURNING projection exceeds maximum column limit ({})",
                rizzdb_sql::MAX_COLUMNS
            ),
        });
    }
    let mut bound_items = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard => bound_items.push(BoundReturningItem::Wildcard),
            SelectItem::QualifiedWildcard(qual) => {
                if qual != &def.name {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "table qualifier {qual:?} does not match target table {:?} in RETURNING",
                            def.name
                        ),
                    });
                }
                bound_items.push(BoundReturningItem::Wildcard);
            }
            SelectItem::Column { col, .. } => {
                if let Some(t) = &col.table
                    && t != &def.name
                {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "table qualifier {t:?} does not match target table {:?} in RETURNING",
                            def.name
                        ),
                    });
                }
                let cid =
                    live_col_ci(def, &col.column).ok_or_else(|| Error::UnknownColumnName {
                        name: col.column.clone(),
                    })?;
                bound_items.push(BoundReturningItem::Column(cid));
            }
            SelectItem::Agg { .. } => {
                return Err(Error::InvalidQuery {
                    message: "aggregate functions are not allowed in RETURNING".to_owned(),
                });
            }
            SelectItem::Expr { expr, .. } => {
                let bound = subst_expr(expr, params)?;
                validate_live_row_expr(&bound, def, "RETURNING")?;
                bound_items.push(BoundReturningItem::Expr(bound));
            }
        }
    }
    if rows.is_empty() {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    let live_ids: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    for row in rows {
        crate::budget::check_cancel()?;
        let mut vals = Vec::with_capacity(meta.len());
        for item in &bound_items {
            match item {
                BoundReturningItem::Wildcard => {
                    for &cid in &live_ids {
                        vals.push(row.slot(def, cid).clone());
                    }
                }
                BoundReturningItem::Column(cid) => vals.push(row.slot(def, *cid).clone()),
                BoundReturningItem::Expr(expr) => {
                    let v = check_finite_float(eval_table_row_sql_expr(expr, def, row)?)?;
                    vals.push(v);
                }
            }
        }
        crate::budget::charge_checked(crate::budget::row_values_bytes(&vals))?;
        out_rows.push(vals);
    }
    expr_eval::reconcile_result_columns(&mut meta, &mut out_rows)?;
    Ok(ResultSet::from_rows(meta, out_rows))
}

#[allow(clippy::too_many_arguments)]
fn exec_insert(
    txn: &mut Txn<'_>,
    table: &str,
    columns: Option<&[String]>,
    source: &InsertSource,
    on_conflict: Option<&OnConflictClause>,
    returning: Option<&[SelectItem]>,
    params: &[Value],
) -> Result<SqlResult> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let compiled = CompiledTableConstraints::compile(&def)?;
    let compiled_conflict = on_conflict
        .map(|oc| compile_on_conflict(txn, table_id, &def, oc, params))
        .transpose()?;
    let target_slots: Vec<ColumnId> = match columns {
        None => def.live_columns().map(|(id, _)| id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = live_col_ci(&def, name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        message: format!("column {name:?} specified more than once in INSERT"),
                    });
                }
                ids.push(id);
            }
            ids
        }
    };
    let mut specified = vec![false; def.columns.len()];
    for &slot in &target_slots {
        specified[slot.index()] = true;
    }

    let mut affected = 0usize;
    let mut returned_rows: Vec<Row> = Vec::new();
    let collect_returning = returning.is_some();
    let mut fk_validator = InsertFkValidator::new(&def);
    let has_parent_refs = compiled_conflict.is_some() && fk::has_referencing_fks(txn, table_id);
    let mut parent_updates: Vec<(Row, Row)> = Vec::new();
    let track_cardinality = matches!(
        compiled_conflict.as_ref().map(|oc| &oc.action),
        Some(BoundConflictAction::DoUpdate { .. })
    );
    let mut affected_targets: std::collections::HashSet<rizzdb_core::RowId> =
        std::collections::HashSet::new();

    let mut insert_one = |txn: &mut Txn<'_>, proposed: Row| -> Result<()> {
        crate::budget::check_cancel()?;
        // PostgreSQL validates NOT NULL (23502) and CHECK (23514) on every proposed row before
        // probing conflict arbiters (enforced by `finalize_insert_row`), even for `DO NOTHING` or
        // when `DO UPDATE SET` would rewrite the offending column. Foreign-key checks remain
        // deferred to rows actually written.
        if let Some(oc) = &compiled_conflict
            && let Some(existing_rid) =
                probe_conflict_row(txn, table_id, &def, &oc.arbiter, &proposed)?
        {
            match &oc.action {
                BoundConflictAction::DoNothing => return Ok(()),
                BoundConflictAction::DoUpdate {
                    assignments,
                    filter,
                } => {
                    if affected_targets.contains(&existing_rid) {
                        return Err(Error::CardinalityViolation {
                            message:
                                "ON CONFLICT DO UPDATE command cannot affect row a second time"
                                    .to_owned(),
                        });
                    }
                    let Some(existing) = txn.get(table_id, existing_rid)? else {
                        return Err(Error::InvalidQuery {
                            message: "conflicting row disappeared during ON CONFLICT DO UPDATE"
                                .to_owned(),
                        });
                    };
                    if let Some(cond) = filter {
                        let v = eval_conflict_row_sql_expr(cond, &def, &existing, &proposed)?;
                        if !expr_eval::expect_bool_condition(v, "ON CONFLICT WHERE")? {
                            return Ok(());
                        }
                    }
                    let mut values: Vec<Value> = (0..def.columns.len())
                        .map(|i| {
                            existing
                                .slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                                .clone()
                        })
                        .collect();
                    for (cid, expr) in assignments {
                        let v = match expr {
                            BoundUpdateExpr::Default => compiled.eval_default(&def, *cid)?,
                            BoundUpdateExpr::Literal(lit) => lit.clone(),
                            BoundUpdateExpr::Expr(e) => check_finite_float(
                                eval_conflict_row_sql_expr(e, &def, &existing, &proposed)?,
                            )?,
                        };
                        values[cid.index()] =
                            v.coerce_numeric_literal(def.columns[cid.index()].data_type)?;
                    }
                    let updated = compiled.finalize_insert_row(&def, values)?;
                    if collect_returning {
                        crate::budget::charge_checked(crate::budget::row_values_bytes(
                            updated.values(),
                        ))?;
                        returned_rows.push(updated.clone());
                    }
                    fk_validator.defer_row_id(existing_rid, None)?;
                    if has_parent_refs {
                        crate::budget::charge_checked(
                            crate::budget::row_values_bytes(existing.values())
                                .saturating_add(crate::budget::row_values_bytes(updated.values())),
                        )?;
                        parent_updates.push((existing, updated.clone()));
                    }
                    txn.update(table_id, existing_rid, updated)?;
                    crate::budget::charge_checked(
                        std::mem::size_of::<rizzdb_core::RowId>().saturating_mul(2),
                    )?;
                    affected_targets.insert(existing_rid);
                    affected += 1;
                    return Ok(());
                }
            }
        }
        if collect_returning {
            crate::budget::charge_checked(crate::budget::row_values_bytes(proposed.values()))?;
            returned_rows.push(proposed.clone());
        }
        let inserted_rid = txn.insert(table_id, proposed)?;
        fk_validator.defer_row_id(inserted_rid, None)?;
        if track_cardinality {
            crate::budget::charge_checked(
                std::mem::size_of::<rizzdb_core::RowId>().saturating_mul(2),
            )?;
            affected_targets.insert(inserted_rid);
        }
        affected += 1;
        Ok(())
    };

    match source {
        InsertSource::Values(rows) => {
            for row_vals in rows {
                crate::budget::check_cancel()?;
                if row_vals.len() > target_slots.len()
                    || (columns.is_some() && row_vals.len() != target_slots.len())
                {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "INSERT expected {} values, got {}",
                            target_slots.len(),
                            row_vals.len()
                        ),
                    });
                }
                let mut full = if row_vals.len() < target_slots.len() {
                    let mut row_specified = vec![false; def.columns.len()];
                    for &slot in &target_slots[..row_vals.len()] {
                        row_specified[slot.index()] = true;
                    }
                    init_insert_row(&def, &compiled, &row_specified)?
                } else {
                    init_insert_row(&def, &compiled, &specified)?
                };
                for (&slot, item) in target_slots.iter().zip(row_vals) {
                    full[slot.index()] = resolve_insert_value(
                        item,
                        def.columns[slot.index()].data_type,
                        &def,
                        &compiled,
                        slot,
                        params,
                    )?;
                }
                let row = compiled.finalize_insert_row(&def, full)?;
                insert_one(txn, row)?;
            }
        }
        InsertSource::Select(sel) => {
            let bound_sel = subst_select(sel, params)?;
            let rs = exec_select(txn, &bound_sel)?;
            if rs.columns().len() != target_slots.len() {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "INSERT ... SELECT expected {} columns, got {}",
                        target_slots.len(),
                        rs.columns().len()
                    ),
                });
            }
            // Materialize the source query before mutating the target table so self-insert
            // (`INSERT INTO t SELECT ... FROM t`) reads a stable snapshot.
            crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
            let src_rows = rs.to_rows();
            for src_row in src_rows {
                crate::budget::check_cancel()?;
                let mut full = init_insert_row(&def, &compiled, &specified)?;
                for (&slot, val) in target_slots.iter().zip(src_row) {
                    let v = check_finite_float(val)?;
                    full[slot.index()] =
                        v.coerce_numeric_literal(def.columns[slot.index()].data_type)?;
                }
                let row = compiled.finalize_insert_row(&def, full)?;
                insert_one(txn, row)?;
            }
        }
    }
    if !parent_updates.is_empty() {
        fk::enforce_parent_update(txn, table_id, &def, &parent_updates, 0)?;
    }
    fk_validator.finish(txn, table_id, &def, None)?;
    if let Some(ret_items) = returning {
        Ok(SqlResult::Query(project_returning_rows(
            &def,
            ret_items,
            &returned_rows,
            params,
        )?))
    } else {
        Ok(SqlResult::Affected(affected))
    }
}

/// If `filter` is `pk_col = <non-null literal>` for a single-column primary key, returns the
/// literal value so `UPDATE`/`DELETE` can use O(1) `get_by_pk` instead of a full table scan.
fn single_pk_eq_literal(def: &TableDef, filter: Option<&SqlExpr>) -> Option<Value> {
    if def.primary_key.len() != 1 {
        return None;
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    let SqlExpr::Cmp(crate::CmpOp::Eq, lhs, rhs) = filter? else {
        return None;
    };
    let (col_ref, lit) = match (lhs.as_ref(), rhs.as_ref()) {
        (SqlExpr::Column(c), SqlExpr::Literal(v)) | (SqlExpr::Literal(v), SqlExpr::Column(c)) => {
            (c, v)
        }
        _ => return None,
    };
    if col_ref.table.is_none()
        && col_ref.column == pk_col.name
        && !matches!(lit, Value::Null)
        && pk_col.data_type.admits(lit)
    {
        Some(lit.clone())
    } else {
        None
    }
}

enum BoundUpdateExpr {
    Default,
    Literal(Value),
    Expr(SqlExpr),
}

fn bind_update_expr(
    expr: &SqlUpdateExpr,
    def: &TableDef,
    target_type: DataType,
    params: &[Value],
) -> Result<BoundUpdateExpr> {
    match expr {
        SqlUpdateExpr::Default => Ok(BoundUpdateExpr::Default),
        SqlUpdateExpr::DecimalLiteral(s) => {
            if let Some(val) = target_type.parse_decimal_literal(s)? {
                return Ok(BoundUpdateExpr::Literal(val));
            }
            Ok(BoundUpdateExpr::Literal(parse_finite_float_text(s)?))
        }
        SqlUpdateExpr::Expr(e) => {
            if let SqlExpr::Literal(Value::Text(s)) = e
                && target_type != DataType::Text
            {
                return Ok(BoundUpdateExpr::Literal(
                    target_type.parse_assignment_value(s)?,
                ));
            }
            let bound = subst_expr(e, params)?;
            validate_live_row_expr(&bound, def, "UPDATE SET expression")?;
            if let SqlExpr::Literal(v) = &bound {
                return Ok(BoundUpdateExpr::Literal(check_finite_float(v.clone())?));
            }
            Ok(BoundUpdateExpr::Expr(bound))
        }
    }
}

fn eval_bound_update_expr(
    expr: &BoundUpdateExpr,
    def: &TableDef,
    compiled: &CompiledTableConstraints,
    col_id: ColumnId,
    row: &Row,
) -> Result<Value> {
    match expr {
        BoundUpdateExpr::Default => compiled.eval_default(def, col_id),
        BoundUpdateExpr::Literal(v) => Ok(v.clone()),
        BoundUpdateExpr::Expr(e) => check_finite_float(eval_table_row_sql_expr(e, def, row)?),
    }
}

/// Picks a column already referenced by `expr` (if any) so the DML scan projects no extra column
/// beyond what the predicate itself needs.
fn first_filter_column<'a>(expr: &'a SqlExpr, def: &rizzdb_core::TableDef) -> Option<&'a str> {
    match expr {
        SqlExpr::Column(c) => live_col_ci(def, &c.column).map(|_| c.column.as_str()),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            first_filter_column(a, def).or_else(|| first_filter_column(b, def))
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) => first_filter_column(a, def),
        SqlExpr::Like { expr, .. } => first_filter_column(expr, def),
        _ => None,
    }
}

/// The primary keys of the rows of `table` that pass `filter` (all rows without one), found
/// as a `SELECT` of the key with this filter finds them: by the planner's access path (an
/// index, a key range, a columnar scan with pushed predicates), in batches, with the
/// transaction's own writes. Used as fallback when a filter needs subqueries or expression
/// evaluation outside the physical planner.
fn keys_matching(
    txn: &Txn<'_>,
    table: &str,
    def: &rizzdb_core::TableDef,
    filter: Option<&SqlExpr>,
) -> Result<Vec<Vec<Value>>> {
    let items = def
        .primary_key
        .iter()
        .map(|id| SelectItem::Column {
            col: ColRef {
                table: None,
                column: def.columns[id.index()].name.clone(),
            },
            alias: None,
        })
        .collect();
    let select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items,
        from: Some(TableRef {
            name: table.to_owned(),
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let rs = exec_select(txn, &select)?;
    crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
    Ok(rs.to_rows())
}

fn row_ids_matching_keyless(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    table: &str,
    def: &rizzdb_core::TableDef,
    filter: Option<&SqlExpr>,
) -> Result<Vec<rizzdb_core::RowId>> {
    crate::budget::check_cancel()?;
    if filter.is_none() {
        let mut ids = Vec::new();
        txn.scan_chunks(table_id, |chunk| {
            crate::budget::check_cancel()?;
            if !chunk.is_empty() {
                crate::budget::charge_checked(
                    chunk
                        .len()
                        .saturating_mul(std::mem::size_of::<rizzdb_core::RowId>()),
                )?;
                ids.extend(chunk.into_iter().map(|(id, _)| id));
            }
            Ok(true)
        })?;
        return Ok(ids);
    }
    let live: Vec<(ColumnId, String, rizzdb_core::DataType)> = def
        .live_columns()
        .map(|(cid, col)| (cid, col.name.clone(), col.data_type))
        .collect();
    let mut rid_col = "__rizzdb_rowid".to_owned();
    let mut suffix = 0usize;
    while live
        .iter()
        .any(|(_, name, _)| name.eq_ignore_ascii_case(&rid_col))
    {
        suffix += 1;
        rid_col = format!("__rizzdb_rowid_{suffix}");
    }
    let mut meta: Vec<(String, rizzdb_core::DataType)> = Vec::with_capacity(live.len() + 1);
    meta.push((rid_col.clone(), rizzdb_core::DataType::Int64));
    for (_, name, dt) in &live {
        meta.push((name.clone(), *dt));
    }
    let mut rows = Vec::new();
    txn.scan_chunks(table_id, |chunk| {
        for (id, row) in chunk {
            crate::budget::check_cancel()?;
            let mut vals = Vec::with_capacity(live.len() + 1);
            vals.push(Value::Int64(id.sequence.cast_signed()));
            for (cid, _, _) in &live {
                vals.push(row.slot(def, *cid).clone());
            }
            crate::budget::charge_checked(crate::budget::row_values_bytes(&vals))?;
            rows.push(vals);
        }
        Ok(true)
    })?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let vtable_name = format!("__rizzdb_dml_src_{}", table_id.get());
    let select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Column {
            col: ColRef {
                table: None,
                column: rid_col,
            },
            alias: None,
        }],
        from: Some(TableRef {
            name: vtable_name.clone(),
            alias: Some(table.to_owned()),
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let rs = subquery::exec_select_with_virtual_table(
        txn,
        &vtable_name,
        ResultSet::from_rows(meta, rows),
        &select,
    )?;
    let mut ids = Vec::new();
    for r in rs.to_rows() {
        crate::budget::check_cancel()?;
        if let Some(Value::Int64(seq)) = r.first() {
            ids.push(rizzdb_core::RowId::new(seq.cast_unsigned()));
        }
    }
    Ok(ids)
}

enum DmlTarget {
    Empty,
    RowIds(Vec<rizzdb_core::RowId>),
    RowScan {
        pushdown: Vec<rizzdb_core::ValueRange>,
        filter: Option<crate::BoundExpr>,
    },
}

/// Plans how an `UPDATE` or `DELETE` locates its target rows:
/// - Single-PK equality uses `row_id_by_pk` without decoding the row.
/// - Full-table scans on row-primary tables return `DmlTarget::RowScan` so the write executes
///   in one pass without re-reading evicted blocks.
/// - Column-primary scans and selective index/range scans return matching `RowId`s directly.
/// - Subqueries and expression filters outside the physical planner fall back to `keys_matching`
///   (or `row_ids_matching_keyless` when the table has no primary key).
fn plan_dml_target(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    table: &str,
    def: &rizzdb_core::TableDef,
    filter: Option<&SqlExpr>,
    allow_row_scan: bool,
) -> Result<DmlTarget> {
    if let Some(pk_val) = single_pk_eq_literal(def, filter) {
        return Ok(match txn.row_id_by_pk(table_id, &[pk_val])? {
            Some(row_id) => DmlTarget::RowIds(vec![row_id]),
            None => DmlTarget::Empty,
        });
    }
    let probe_col = filter
        .and_then(|f| first_filter_column(f, def))
        .or_else(|| {
            def.primary_key
                .first()
                .map(|c| def.columns[c.index()].name.as_str())
        })
        .or_else(|| def.live_columns().next().map(|(_, c)| c.name.as_str()))
        .ok_or_else(|| Error::InvalidSchema {
            message: format!("table {:?} has no live columns", def.name),
        })?;
    let select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Column {
            col: ColRef {
                table: None,
                column: probe_col.to_owned(),
            },
            alias: None,
        }],
        from: Some(TableRef {
            name: table.to_owned(),
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    if !subquery::select_has_subqueries(&select)
        && !expr_eval::select_needs_expr_eval(&select)
        && !expr_eval::select_has_non_coercible_mixed_cmp(txn, &select)
    {
        let opt = optimize(binder::bind_select(&ReaderCatalog(txn), &select)?);
        crate::budget::check_cancel()?;
        if matches!(opt, LogicalPlan::Empty { .. }) {
            return Ok(DmlTarget::Empty);
        }
        if !contains_join(&opt)
            && let Ok(mut physical) = plan_logical(txn, &opt)
        {
            if allow_row_scan && def.storage != rizzdb_core::TableStorage::Column {
                match &physical.scan {
                    crate::plan::Scan::TableColumns { pushdown, .. } => {
                        return Ok(DmlTarget::RowScan {
                            pushdown: pushdown.clone(),
                            filter: physical.query.filter.clone(),
                        });
                    }
                    crate::plan::Scan::RowFull => {
                        return Ok(DmlTarget::RowScan {
                            pushdown: Vec::new(),
                            filter: physical.query.filter.clone(),
                        });
                    }
                    _ => {}
                }
            }
            if physical.residual.is_none()
                && matches!(physical.scan, crate::plan::Scan::OrderedIndex { .. })
            {
                physical.needed.clear();
            }
            let ids = crate::exec::matching_row_ids(txn, &physical)?;
            return Ok(if ids.is_empty() {
                DmlTarget::Empty
            } else {
                DmlTarget::RowIds(ids)
            });
        }
    }
    if !def.has_primary_key() {
        let ids = row_ids_matching_keyless(txn, table_id, table, def, filter)?;
        return Ok(if ids.is_empty() {
            DmlTarget::Empty
        } else {
            DmlTarget::RowIds(ids)
        });
    }
    let keys = keys_matching(txn, table, def, filter)?;
    let mut ids = Vec::with_capacity(keys.len());
    for key in keys {
        crate::budget::check_cancel()?;
        if let Some(id) = txn.row_id_by_pk(table_id, &key)? {
            ids.push(id);
        }
    }
    Ok(if ids.is_empty() {
        DmlTarget::Empty
    } else {
        DmlTarget::RowIds(ids)
    })
}

fn eval_row_filter(
    filter: Option<&crate::BoundExpr>,
    def: &rizzdb_core::TableDef,
    row: &Row,
) -> Result<bool> {
    crate::budget::check_cancel()?;
    Ok(match filter {
        None => true,
        Some(expr) => matches!(
            binder::eval_table_row_expr(expr, def, row),
            Value::Bool(true)
        ),
    })
}

fn exec_update(
    txn: &mut Txn<'_>,
    table: &str,
    assignments: &[(String, SqlUpdateExpr)],
    filter: Option<&SqlExpr>,
    returning: Option<&[SelectItem]>,
    params: &[Value],
) -> Result<SqlResult> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let compiled = CompiledTableConstraints::compile(&def)?;
    let mut updates: Vec<(ColumnId, BoundUpdateExpr)> = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let id = live_col_ci(&def, name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        if updates.iter().any(|(prev, _)| *prev == id) {
            return Err(Error::InvalidQuery {
                message: format!("column {name:?} assigned more than once in UPDATE"),
            });
        }
        let target_ty = def.columns[id.index()].data_type;
        updates.push((id, bind_update_expr(expr, &def, target_ty, params)?));
    }
    let updated_cols: Vec<ColumnId> = updates.iter().map(|(id, _)| *id).collect();
    let any_pk = updated_cols.iter().any(|id| def.is_key_column(*id));
    let has_child_fks = def
        .constraints
        .foreign_keys
        .iter()
        .any(|fk| fk.columns.iter().any(|c| updated_cols.contains(c)));
    let has_parent_refs = fk::has_referencing_fks_on_cols(txn, table_id, &updated_cols);
    let needs_row_level = any_pk || has_child_fks || has_parent_refs;
    let target = plan_dml_target(txn, table_id, table, &def, filter, !needs_row_level)?;
    if matches!(target, DmlTarget::Empty) {
        return if let Some(ret_items) = returning {
            Ok(SqlResult::Query(project_returning_rows(
                &def,
                ret_items,
                &[],
                params,
            )?))
        } else {
            Ok(SqlResult::Affected(0))
        };
    }
    if !needs_row_level {
        let mut changed_cols: Vec<ColumnId> = Vec::with_capacity(updates.len());
        let mut slot_pos: Vec<usize> = Vec::with_capacity(updates.len());
        for (id, _) in &updates {
            let pos = match changed_cols.iter().position(|c| c == id) {
                Some(p) => p,
                None => {
                    let p = changed_cols.len();
                    changed_cols.push(*id);
                    p
                }
            };
            slot_pos.push(pos);
        }
        let collect_returning = returning.is_some();
        let returned_rows: std::cell::RefCell<Vec<Row>> = std::cell::RefCell::new(Vec::new());
        let eval_and_check = |row: &Row, out: &mut [Value]| -> Result<()> {
            crate::budget::check_cancel()?;
            for ((id, expr), &pos) in updates.iter().zip(&slot_pos) {
                let v = eval_bound_update_expr(expr, &def, &compiled, *id, row)?;
                let coerced = v.coerce_numeric_literal(def.columns[id.index()].data_type)?;
                out[pos] = if let Some(&bound) = def.constraints.type_bounds.get(id) {
                    bound.enforce_assignment(coerced)?
                } else {
                    coerced
                };
            }
            if compiled.has_checks() || collect_returning {
                let mut candidate: Vec<Value> = (0..def.columns.len())
                    .map(|i| {
                        row.slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                            .clone()
                    })
                    .collect();
                for ((id, _), &pos) in updates.iter().zip(&slot_pos) {
                    candidate[id.index()] = out[pos].clone();
                }
                let candidate_row = Row::new(candidate);
                if compiled.has_checks() {
                    compiled.check_row(&def, &candidate_row)?;
                }
                if collect_returning {
                    crate::budget::charge_checked(crate::budget::row_values_bytes(
                        candidate_row.values(),
                    ))?;
                    returned_rows.borrow_mut().push(candidate_row);
                }
            }
            Ok(())
        };
        let affected = match target {
            DmlTarget::Empty => 0,
            DmlTarget::RowIds(ids) => {
                txn.update_batch_with(table_id, &ids, &changed_cols, eval_and_check)?
            }
            DmlTarget::RowScan {
                pushdown,
                filter: bound_filter,
            } => txn.update_rows_where(
                table_id,
                &changed_cols,
                &pushdown,
                |row| eval_row_filter(bound_filter.as_ref(), &def, row),
                eval_and_check,
            )?,
        };
        return if let Some(ret_items) = returning {
            Ok(SqlResult::Query(project_returning_rows(
                &def,
                ret_items,
                &returned_rows.into_inner(),
                params,
            )?))
        } else {
            Ok(SqlResult::Affected(affected))
        };
    }
    let DmlTarget::RowIds(ids) = target else {
        unreachable!("allow_row_scan is false when needs_row_level is true");
    };
    let mut affected = 0;
    let mut returned_rows = Vec::new();
    let mut fk_row_ids_to_check = Vec::new();
    let mut changed_pairs = Vec::new();
    for id_chunk in ids.chunks(1_024) {
        crate::budget::check_cancel()?;
        let fetched = txn.get_many(table_id, id_chunk)?;
        let mut chunk_guard = crate::budget::BudgetGuard::new();
        if crate::budget::metered() {
            let fetched_bytes: usize = fetched
                .iter()
                .map(|(_, r)| crate::budget::row_values_bytes(r.values()))
                .sum();
            chunk_guard.reserve(fetched_bytes)?;
        }
        for (row_id, row) in fetched {
            crate::budget::check_cancel()?;
            let mut values: Vec<Value> = (0..def.columns.len())
                .map(|i| {
                    row.slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                        .clone()
                })
                .collect();
            for (id, expr) in &updates {
                let v = eval_bound_update_expr(expr, &def, &compiled, *id, &row)?;
                values[id.index()] = v.coerce_numeric_literal(def.columns[id.index()].data_type)?;
            }
            def.apply_type_bounds(&mut values)?;
            let new_row = Row::new(values);
            compiled.check_row(&def, &new_row)?;
            if returning.is_some() {
                crate::budget::charge_checked(crate::budget::row_values_bytes(new_row.values()))?;
                returned_rows.push(new_row.clone());
            }
            if has_child_fks {
                crate::budget::charge_checked(std::mem::size_of::<rizzdb_core::RowId>())?;
                fk_row_ids_to_check.push(row_id);
            }
            if has_parent_refs {
                crate::budget::charge_checked(
                    crate::budget::row_values_bytes(row.values())
                        .saturating_add(crate::budget::row_values_bytes(new_row.values())),
                )?;
                changed_pairs.push((row, new_row.clone()));
            }
            txn.update(table_id, row_id, new_row)?;
            affected += 1;
        }
    }
    if !changed_pairs.is_empty() {
        fk::enforce_parent_update(txn, table_id, &def, &changed_pairs, 0)?;
    }
    for rid in fk_row_ids_to_check {
        crate::budget::check_cancel()?;
        if let Some(cur) = txn.get(table_id, rid)? {
            fk::check_row_foreign_keys(txn, &def, &cur)?;
        }
    }
    if let Some(ret_items) = returning {
        Ok(SqlResult::Query(project_returning_rows(
            &def,
            ret_items,
            &returned_rows,
            params,
        )?))
    } else {
        Ok(SqlResult::Affected(affected))
    }
}

fn exec_delete(
    txn: &mut Txn<'_>,
    table: &str,
    filter: Option<&SqlExpr>,
    returning: Option<&[SelectItem]>,
    params: &[Value],
) -> Result<SqlResult> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let has_parent_refs = fk::has_referencing_fks(txn, table_id);
    let target = plan_dml_target(
        txn,
        table_id,
        table,
        &def,
        filter,
        returning.is_none() && !has_parent_refs,
    )?;
    if returning.is_some() || has_parent_refs {
        let rows = match target {
            DmlTarget::Empty => Vec::new(),
            DmlTarget::RowIds(ids) => {
                let mut deleted_rows = Vec::new();
                for id_chunk in ids.chunks(1_024) {
                    crate::budget::check_cancel()?;
                    let fetched = txn.get_many(table_id, id_chunk)?;
                    if crate::budget::metered() {
                        let fetched_bytes: usize = fetched
                            .iter()
                            .map(|(_, r)| crate::budget::row_values_bytes(r.values()))
                            .sum();
                        crate::budget::charge_checked(fetched_bytes)?;
                    }
                    let del_ids: Vec<rizzdb_core::RowId> =
                        fetched.iter().map(|(id, _)| *id).collect();
                    if del_ids.len() == 1 {
                        txn.delete(table_id, del_ids[0])?;
                    } else if !del_ids.is_empty() {
                        txn.delete_batch(table_id, &del_ids)?;
                    }
                    deleted_rows.extend(fetched.into_iter().map(|(_, r)| r));
                }
                deleted_rows
            }
            DmlTarget::RowScan { .. } => {
                unreachable!("allow_row_scan is false when returning or referencing FKs exist")
            }
        };
        if has_parent_refs && !rows.is_empty() {
            fk::enforce_parent_delete(txn, table_id, &def, &rows, 0)?;
        }
        return if let Some(ret_items) = returning {
            Ok(SqlResult::Query(project_returning_rows(
                &def, ret_items, &rows, params,
            )?))
        } else {
            Ok(SqlResult::Affected(rows.len()))
        };
    }
    let affected = match target {
        DmlTarget::Empty => 0,
        DmlTarget::RowIds(ids) if ids.len() == 1 => {
            txn.delete(table_id, ids[0])?;
            1
        }
        DmlTarget::RowIds(ids) => txn.delete_batch(table_id, &ids)?,
        DmlTarget::RowScan {
            pushdown,
            filter: bound_filter,
        } => txn.delete_rows_where(table_id, &pushdown, |row| {
            eval_row_filter(bound_filter.as_ref(), &def, row)
        })?,
    };
    Ok(SqlResult::Affected(affected))
}

fn analyze_pk_select(select: &SelectStmt) -> Option<PkSelectFastPath> {
    if select.distinct
        || select.offset.is_some()
        || select.having.is_some()
        || !select.joins.is_empty()
        || !select.group_by.is_empty()
        || !select.order_by.is_empty()
        || subquery::select_has_subqueries(select)
        || expr_eval::select_needs_expr_eval(select)
    {
        return None;
    }
    let from = select.from.as_ref()?;
    let SqlExpr::Cmp(crate::CmpOp::Eq, lhs, rhs) = select.filter.as_ref()? else {
        return None;
    };
    let (col_ref, key_arg) =
        match (lhs.as_ref(), rhs.as_ref()) {
            (SqlExpr::Column(c), SqlExpr::Param(idx))
            | (SqlExpr::Param(idx), SqlExpr::Column(c)) => (c, SqlArg::Param(*idx)),
            (SqlExpr::Column(c), SqlExpr::Literal(v))
            | (SqlExpr::Literal(v), SqlExpr::Column(c)) => (c, SqlArg::Literal(v.clone())),
            _ => return None,
        };
    if let Some(t) = &col_ref.table {
        let alias = from.alias.as_deref().unwrap_or(&from.name);
        if t != alias {
            return None;
        }
    }
    let projection = if select.items.len() == 1 && matches!(select.items[0], SelectItem::Wildcard) {
        None
    } else {
        let mut cols = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Column { col, alias } => {
                    if let Some(t) = &col.table {
                        let table_alias = from.alias.as_deref().unwrap_or(&from.name);
                        if t != table_alias {
                            return None;
                        }
                    }
                    let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                    cols.push((col.column.clone(), out_name));
                }
                _ => return None,
            }
        }
        Some(cols)
    };
    Some(PkSelectFastPath {
        table: from.name.clone(),
        key_col: col_ref.column.clone(),
        key_arg,
        projection,
        limit_zero: select.limit == Some(0),
    })
}

fn try_exec_pk_select(
    reader: &impl Reader,
    fp: &PkSelectFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let table_id = reader.table_id(&fp.table)?;
    let def = reader.table_def(table_id)?;
    if def.primary_key.len() != 1 {
        return Ok(None);
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    if pk_col.name != fp.key_col {
        return Ok(None);
    }
    let key_val = resolve_arg(&fp.key_arg, params)?;
    if matches!(key_val, Value::Null) {
        // SQL `pk = NULL` evaluates to UNKNOWN -> 0 rows.
        let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
        let meta = out_cols
            .into_iter()
            .map(|(_, name, dt)| (name, dt))
            .collect();
        return Ok(Some(ResultSet::from_rows(meta, Vec::new())));
    }
    if !pk_col.data_type.admits(&key_val) {
        // Fall back to full binder for type-mismatch diagnostics.
        return Ok(None);
    }
    let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
    let meta: Vec<(String, rizzdb_core::DataType)> = out_cols
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect();
    if fp.limit_zero {
        return Ok(Some(ResultSet::from_rows(meta, Vec::new())));
    }
    crate::budget::check_cancel()?;
    let col_ids: Vec<ColumnId> = out_cols.iter().map(|(id, _, _)| *id).collect();
    let Some((_, vals)) = reader.get_by_pk_projected(table_id, &[key_val], &col_ids)? else {
        return Ok(Some(ResultSet::new(meta, Vec::new())));
    };
    let mut cols: Vec<rizzdb_core::Column> = Vec::with_capacity(vals.len());
    for ((_, _, dt), v) in out_cols.iter().zip(&vals) {
        let mut col = rizzdb_core::Column::with_capacity(*dt, 1);
        col.push(v);
        cols.push(col);
    }
    let batch = rizzdb_core::ResultBatch::new(cols);
    crate::budget::charge_result(&batch);
    crate::budget::check()?;
    Ok(Some(ResultSet::new(meta, vec![batch])))
}

fn collect_eq_or_args(
    expr: &SqlExpr,
    from: &TableRef,
    key_col: &mut Option<String>,
    out: &mut Vec<SqlArg>,
) -> bool {
    match expr {
        SqlExpr::Or(lhs, rhs) => {
            collect_eq_or_args(lhs, from, key_col, out)
                && collect_eq_or_args(rhs, from, key_col, out)
        }
        SqlExpr::Cmp(crate::CmpOp::Eq, lhs, rhs) => {
            let (col_ref, arg) = match (lhs.as_ref(), rhs.as_ref()) {
                (SqlExpr::Column(c), SqlExpr::Param(idx))
                | (SqlExpr::Param(idx), SqlExpr::Column(c)) => (c, SqlArg::Param(*idx)),
                (SqlExpr::Column(c), SqlExpr::Literal(v))
                | (SqlExpr::Literal(v), SqlExpr::Column(c)) => (c, SqlArg::Literal(v.clone())),
                _ => return false,
            };
            if !col_matches_table(col_ref, from) {
                return false;
            }
            match key_col {
                None => *key_col = Some(col_ref.column.clone()),
                Some(existing) if existing == &col_ref.column => {}
                Some(_) => return false,
            }
            out.push(arg);
            true
        }
        _ => false,
    }
}

fn analyze_pk_in_list(select: &SelectStmt) -> Option<PkInListFastPath> {
    if select.distinct
        || select.offset.is_some()
        || select.having.is_some()
        || !select.joins.is_empty()
        || !select.group_by.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some_and(|n| n > 0)
        || subquery::select_has_subqueries(select)
        || expr_eval::select_needs_expr_eval(select)
    {
        return None;
    }
    let from = select.from.as_ref()?;
    let filter = select.filter.as_ref()?;
    if !matches!(filter, SqlExpr::Or(_, _)) {
        return None;
    }
    let mut key_col = None;
    let mut key_args = Vec::new();
    if !collect_eq_or_args(filter, from, &mut key_col, &mut key_args) {
        return None;
    }
    let key_col = key_col?;
    if key_args.len() < 2 {
        return None;
    }
    let projection = if select.items.len() == 1 && matches!(select.items[0], SelectItem::Wildcard) {
        None
    } else {
        let mut cols = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Column { col, alias } => {
                    if !col_matches_table(col, from) {
                        return None;
                    }
                    let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                    cols.push((col.column.clone(), out_name));
                }
                _ => return None,
            }
        }
        Some(cols)
    };
    Some(PkInListFastPath {
        table: from.name.clone(),
        key_col,
        key_args,
        projection,
        limit_zero: select.limit == Some(0),
    })
}

fn try_stream_pk_in_list(
    reader: &impl Reader,
    fp: &PkInListFastPath,
    params: &[Value],
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let table_id = reader.table_id(&fp.table)?;
    let def = reader.table_def(table_id)?;
    if def.primary_key.len() != 1 {
        return Ok(None);
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    if pk_col.name != fp.key_col {
        return Ok(None);
    }
    crate::budget::check_cancel()?;
    let mut seen = std::collections::HashSet::with_capacity(fp.key_args.len());
    let mut keys = Vec::with_capacity(fp.key_args.len());
    for (i, arg) in fp.key_args.iter().enumerate() {
        if i & 0x3ff == 0 {
            crate::budget::check_cancel()?;
        }
        let val = resolve_arg(arg, params)?;
        if matches!(val, Value::Null) {
            continue;
        }
        if matches!(val, Value::Float64(x) if x.get().is_nan()) || !pk_col.data_type.admits(&val) {
            return Ok(None);
        }
        let encoded = Key::encode(&def, std::slice::from_ref(&val))?;
        if seen.insert(encoded) {
            keys.push(val);
        }
    }
    // For very large lists, defer to the cost-based planner so it can prefer a full scan when
    // scanning the table is cheaper than per-key point reads.
    if keys.len() > crate::plan::MAX_POINT_KEYS {
        return Ok(None);
    }
    let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
    let meta: Vec<(String, rizzdb_core::DataType)> = out_cols
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect();
    sink(StreamItem::Columns(&meta))?;
    if fp.limit_zero || keys.is_empty() {
        return Ok(Some(0));
    }
    let col_ids: Vec<ColumnId> = out_cols.iter().map(|(id, _, _)| *id).collect();
    let mut total_emitted = 0usize;
    for key_chunk in keys.chunks(256) {
        crate::budget::check_cancel()?;
        let batch = reader.get_many_by_pk_batch(table_id, key_chunk, &col_ids)?;
        if batch.is_empty() {
            continue;
        }
        let rb = rizzdb_core::ResultBatch::new(batch.columns);
        total_emitted += rb.len();
        sink(StreamItem::Batch(rb))?;
    }
    Ok(Some(total_emitted))
}

fn try_exec_pk_in_list(
    reader: &impl Reader,
    fp: &PkInListFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let mut meta_out = Vec::new();
    let mut batches = Vec::new();
    let Some(_) = try_stream_pk_in_list(reader, fp, params, |item| match item {
        StreamItem::Columns(meta) => {
            meta_out = meta.to_vec();
            Ok(())
        }
        StreamItem::Batch(batch) => {
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            batches.push(batch);
            Ok(())
        }
    })?
    else {
        return Ok(None);
    };
    Ok(Some(ResultSet::new(meta_out, batches)))
}

fn try_exec_fast_path(
    reader: &impl Reader,
    fp: &SelectFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    crate::ExecCtx::current().check_cancel()?;
    match fp {
        SelectFastPath::Point(p) => try_exec_pk_select(reader, p, params),
        SelectFastPath::InList(l) => try_exec_pk_in_list(reader, l, params),
        SelectFastPath::Range(r) => try_exec_pk_range(reader, r, params),
    }
}

fn col_matches_table(col: &ColRef, from: &TableRef) -> bool {
    match &col.table {
        None => true,
        Some(t) => {
            let alias = from.alias.as_deref().unwrap_or(&from.name);
            t == alias
        }
    }
}

/// Extracts `(col_name, is_lower, inclusive, arg)` from a single range comparison.
fn extract_range_cmp(expr: &SqlExpr, from: &TableRef) -> Option<(String, bool, bool, SqlArg)> {
    let SqlExpr::Cmp(op, lhs, rhs) = expr else {
        return None;
    };
    let (col_ref, arg, flipped) = match (lhs.as_ref(), rhs.as_ref()) {
        (SqlExpr::Column(c), SqlExpr::Param(idx)) => (c, SqlArg::Param(*idx), false),
        (SqlExpr::Column(c), SqlExpr::Literal(v)) => (c, SqlArg::Literal(v.clone()), false),
        (SqlExpr::Param(idx), SqlExpr::Column(c)) => (c, SqlArg::Param(*idx), true),
        (SqlExpr::Literal(v), SqlExpr::Column(c)) => (c, SqlArg::Literal(v.clone()), true),
        _ => return None,
    };
    if !col_matches_table(col_ref, from) {
        return None;
    }
    let effective = if flipped {
        match op {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
            CmpOp::Eq | CmpOp::Ne => return None,
        }
    } else {
        *op
    };
    let (is_lower, inclusive) = match effective {
        CmpOp::Ge => (true, true),
        CmpOp::Gt => (true, false),
        CmpOp::Le => (false, true),
        CmpOp::Lt => (false, false),
        CmpOp::Eq | CmpOp::Ne => return None,
    };
    Some((col_ref.column.clone(), is_lower, inclusive, arg))
}

fn analyze_pk_range(select: &SelectStmt) -> Option<PkRangeFastPath> {
    if select.distinct
        || select.having.is_some()
        || !select.joins.is_empty()
        || !select.group_by.is_empty()
        || subquery::select_has_subqueries(select)
        || expr_eval::select_needs_expr_eval(select)
    {
        return None;
    }
    let from = select.from.as_ref()?;
    let filter = select.filter.as_ref()?;
    let (key_col, lower, upper) = match filter {
        SqlExpr::And(lhs, rhs) => {
            let (c1, lo1, inc1, arg1) = extract_range_cmp(lhs, from)?;
            let (c2, lo2, inc2, arg2) = extract_range_cmp(rhs, from)?;
            if c1 != c2 || lo1 == lo2 {
                return None;
            }
            let make_bound = |inc: bool, arg: SqlArg| {
                if inc {
                    ArgBound::Included(arg)
                } else {
                    ArgBound::Excluded(arg)
                }
            };
            if lo1 {
                (c1, make_bound(inc1, arg1), make_bound(inc2, arg2))
            } else {
                (c1, make_bound(inc2, arg2), make_bound(inc1, arg1))
            }
        }
        other => {
            let (col, is_lower, inc, arg) = extract_range_cmp(other, from)?;
            let b = if inc {
                ArgBound::Included(arg)
            } else {
                ArgBound::Excluded(arg)
            };
            if is_lower {
                (col, b, ArgBound::Unbounded)
            } else {
                (col, ArgBound::Unbounded, b)
            }
        }
    };
    if !select.order_by.is_empty() {
        if select.order_by.len() != 1 {
            return None;
        }
        let o = &select.order_by[0];
        let OrderTarget::Col(ref col) = o.target else {
            return None;
        };
        if o.order.is_desc() || !col_matches_table(col, from) || col.column != key_col {
            return None;
        }
        // PostgreSQL resolves unqualified `ORDER BY <name>` against SELECT output aliases before
        // base-table columns (`SELECT v AS id FROM t WHERE id >= 1 ORDER BY id`). Decline the
        // PK-order fast path whenever an output alias matches `col.column` unless it uniquely
        // names the PK column itself.
        if col.table.is_none() {
            let mut alias_matches = 0usize;
            for item in &select.items {
                match item {
                    SelectItem::Column {
                        col: src,
                        alias: Some(a),
                    } if *a == col.column => {
                        alias_matches += 1;
                        if !col_matches_table(src, from) || src.column != key_col {
                            return None;
                        }
                    }
                    SelectItem::Expr { alias: Some(a), .. }
                    | SelectItem::Agg { alias: Some(a), .. }
                        if *a == col.column =>
                    {
                        return None;
                    }
                    _ => {}
                }
            }
            if alias_matches > 1 {
                return None;
            }
        }
    }
    let projection = if select.items.len() == 1 && matches!(select.items[0], SelectItem::Wildcard) {
        None
    } else {
        let mut cols = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Column { col, alias } => {
                    if !col_matches_table(col, from) {
                        return None;
                    }
                    let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                    cols.push((col.column.clone(), out_name));
                }
                _ => return None,
            }
        }
        Some(cols)
    };
    Some(PkRangeFastPath {
        table: from.name.clone(),
        key_col,
        lower,
        upper,
        projection,
        limit: select.limit,
        offset: select.offset.unwrap_or(0),
    })
}

fn try_stream_pk_range(
    reader: &impl Reader,
    fp: &PkRangeFastPath,
    params: &[Value],
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let table_id = reader.table_id(&fp.table)?;
    let def = reader.table_def(table_id)?;
    if def.primary_key.len() != 1 {
        return Ok(None);
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    if pk_col.name != fp.key_col {
        return Ok(None);
    }
    let encode_bound = |b: &ArgBound| -> Result<Option<Option<Bound<Key>>>> {
        // Outer Option: None => fallback to full planner (type mismatch / NaN).
        // Inner Option: None => SQL NULL comparison => 0 rows.
        let (arg, included) = match b {
            ArgBound::Unbounded => return Ok(Some(Some(Bound::Unbounded))),
            ArgBound::Included(a) => (a, true),
            ArgBound::Excluded(a) => (a, false),
        };
        let val = resolve_arg(arg, params)?;
        if matches!(val, Value::Null) {
            return Ok(Some(None));
        }
        if matches!(val, Value::Float64(x) if x.get().is_nan()) || !pk_col.data_type.admits(&val) {
            return Ok(None);
        }
        let key = Key::encode(&def, &[val])?;
        Ok(Some(Some(if included {
            Bound::Included(key)
        } else {
            Bound::Excluded(key)
        })))
    };
    let Some(lower_opt) = encode_bound(&fp.lower)? else {
        return Ok(None);
    };
    let Some(upper_opt) = encode_bound(&fp.upper)? else {
        return Ok(None);
    };
    let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
    let meta: Vec<(String, rizzdb_core::DataType)> = out_cols
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect();
    sink(StreamItem::Columns(&meta))?;
    let (Some(lower), Some(upper)) = (lower_opt, upper_opt) else {
        return Ok(Some(0));
    };
    if fp.limit == Some(0) {
        return Ok(Some(0));
    }
    let range = KeyRange { lower, upper };
    if range.is_empty() {
        return Ok(Some(0));
    }
    crate::budget::check_cancel()?;
    let limit_hint = fp.limit.map(|lim| fp.offset.saturating_add(lim));
    let mut remaining_offset = fp.offset;
    let mut remaining_limit = fp.limit;
    let mut total_emitted = 0usize;
    reader.scan_range_chunks(table_id, &range, limit_hint, &mut |chunk| {
        crate::budget::check_cancel()?;
        if chunk.is_empty() {
            return Ok(true);
        }
        let mut chunk_guard = crate::budget::BudgetGuard::new();
        if crate::budget::metered() {
            let mut chunk_bytes = chunk
                .len()
                .saturating_mul(std::mem::size_of::<rizzdb_core::RowId>() + 32);
            for (i, (_, row)) in chunk.iter().enumerate() {
                if i & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                for v in row.values() {
                    chunk_bytes = chunk_bytes.saturating_add(crate::budget::value_bytes(v));
                }
            }
            chunk_guard.reserve(chunk_bytes)?;
        }
        let skip = remaining_offset.min(chunk.len());
        remaining_offset -= skip;
        let avail = chunk.len() - skip;
        if avail == 0 {
            return Ok(true);
        }
        let take = match remaining_limit {
            Some(rem) => rem.min(avail),
            None => avail,
        };
        if take == 0 {
            return Ok(false);
        }
        // Push directly into columnar `Column`s (zero intermediate `Vec<Vec<Value>>`
        // allocations and zero `Value::clone` on the range-scan SQL fast path).
        let mut cols: Vec<rizzdb_core::Column> = out_cols
            .iter()
            .map(|(_, _, dt)| rizzdb_core::Column::with_capacity(*dt, take))
            .collect();
        for (i, (_, row)) in chunk.into_iter().skip(skip).take(take).enumerate() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            for (col, (id, _, _)) in cols.iter_mut().zip(&out_cols) {
                col.push(row.slot(&def, *id));
            }
        }
        let batch = rizzdb_core::ResultBatch::new(cols);
        drop(chunk_guard);
        total_emitted += take;
        if let Some(rem) = &mut remaining_limit {
            *rem -= take;
        }
        sink(StreamItem::Batch(batch))?;
        Ok(remaining_limit != Some(0))
    })?;
    Ok(Some(total_emitted))
}

fn try_exec_pk_range(
    reader: &impl Reader,
    fp: &PkRangeFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let mut meta_out = Vec::new();
    let mut batches = Vec::new();
    let Some(_) = try_stream_pk_range(reader, fp, params, |item| match item {
        StreamItem::Columns(meta) => {
            meta_out = meta.to_vec();
            Ok(())
        }
        StreamItem::Batch(batch) => {
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            batches.push(batch);
            Ok(())
        }
    })?
    else {
        return Ok(None);
    };
    Ok(Some(ResultSet::new(meta_out, batches)))
}

fn resolve_fast_path_columns(
    def: &rizzdb_core::TableDef,
    projection: Option<&[(String, String)]>,
) -> Result<Vec<(ColumnId, String, rizzdb_core::DataType)>> {
    match projection {
        None => Ok(def
            .live_columns()
            .map(|(id, c)| (id, c.name.clone(), c.data_type))
            .collect()),
        Some(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (col_name, out_name) in items {
                let id = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                let display = if out_name.eq_ignore_ascii_case(&def.columns[id.index()].name)
                    && out_name == col_name
                {
                    def.columns[id.index()].name.clone()
                } else {
                    out_name.clone()
                };
                out.push((id, display, def.columns[id.index()].data_type));
            }
            Ok(out)
        }
    }
}

fn estimate_str_bytes(s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        s.len().saturating_add(16)
    }
}

fn estimate_expr_bytes(expr: &SqlExpr) -> usize {
    let base = std::mem::size_of::<SqlExpr>();
    let extra = match expr {
        SqlExpr::Column(c) => c
            .table
            .as_deref()
            .map_or(0, estimate_str_bytes)
            .saturating_add(estimate_str_bytes(&c.column)),
        SqlExpr::Literal(v) => crate::budget::value_bytes(v),
        SqlExpr::Param(_) => 0,
        SqlExpr::Agg { arg, .. } => arg.as_deref().map_or(0, estimate_expr_bytes),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => estimate_expr_bytes(a).saturating_add(estimate_expr_bytes(b)),
        SqlExpr::Like { expr, pattern, .. } => {
            estimate_expr_bytes(expr).saturating_add(estimate_expr_bytes(pattern))
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::Cast { expr: a, .. } => {
            estimate_expr_bytes(a)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut b = operand.as_deref().map_or(0, estimate_expr_bytes);
            for (w, t) in branches {
                b = b
                    .saturating_add(estimate_expr_bytes(w))
                    .saturating_add(estimate_expr_bytes(t));
            }
            b.saturating_add(else_expr.as_deref().map_or(0, estimate_expr_bytes))
        }
        SqlExpr::Func { name, args } => estimate_str_bytes(name).saturating_add(
            args.iter()
                .map(estimate_expr_bytes)
                .fold(0usize, usize::saturating_add),
        ),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            estimate_expr_bytes(expr).saturating_add(estimate_select_bytes(subquery))
        }
        SqlExpr::InSet { expr, values, .. } => {
            let set_bytes = values
                .values()
                .iter()
                .map(crate::budget::value_bytes)
                .fold(0usize, usize::saturating_add)
                .saturating_add(values.values().len().saturating_mul(24));
            estimate_expr_bytes(expr).saturating_add(set_bytes)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => estimate_select_bytes(subquery),
    };
    base.saturating_add(extra)
}

fn estimate_select_item_bytes(item: &SelectItem) -> usize {
    let base = std::mem::size_of::<SelectItem>();
    let extra = match item {
        SelectItem::Wildcard => 0,
        SelectItem::QualifiedWildcard(t) => estimate_str_bytes(t),
        SelectItem::Column { col, alias } => col
            .table
            .as_deref()
            .map_or(0, estimate_str_bytes)
            .saturating_add(estimate_str_bytes(&col.column))
            .saturating_add(alias.as_deref().map_or(0, estimate_str_bytes)),
        SelectItem::Agg { col, alias, .. } => col
            .as_ref()
            .map_or(0, |c| {
                c.table
                    .as_deref()
                    .map_or(0, estimate_str_bytes)
                    .saturating_add(estimate_str_bytes(&c.column))
            })
            .saturating_add(alias.as_deref().map_or(0, estimate_str_bytes)),
        SelectItem::Expr { expr, alias } => {
            estimate_expr_bytes(expr).saturating_add(alias.as_deref().map_or(0, estimate_str_bytes))
        }
    };
    base.saturating_add(extra)
}

fn estimate_table_ref_bytes(tr: &TableRef) -> usize {
    let mut b = std::mem::size_of::<TableRef>()
        .saturating_add(estimate_str_bytes(&tr.name))
        .saturating_add(tr.alias.as_deref().map_or(0, estimate_str_bytes));
    if let Some(sub) = &tr.subquery {
        b = b.saturating_add(estimate_select_bytes(sub));
    }
    if let Some((fname, args)) = &tr.table_func {
        b = b.saturating_add(estimate_str_bytes(fname));
        for a in args {
            b = b.saturating_add(estimate_expr_bytes(a));
        }
    }
    for col_alias in &tr.column_aliases {
        b = b
            .saturating_add(std::mem::size_of::<String>())
            .saturating_add(estimate_str_bytes(col_alias));
    }
    b
}

fn estimate_select_bytes(select: &SelectStmt) -> usize {
    let mut b = std::mem::size_of::<SelectStmt>();
    for cte in &select.ctes {
        b = b
            .saturating_add(std::mem::size_of::<rizzdb_sql::CteDef>())
            .saturating_add(estimate_str_bytes(&cte.name))
            .saturating_add(estimate_select_bytes(&cte.query));
        if let Some(cols) = &cte.columns {
            for c in cols {
                b = b
                    .saturating_add(std::mem::size_of::<String>())
                    .saturating_add(estimate_str_bytes(c));
            }
        }
    }
    for item in &select.items {
        b = b.saturating_add(estimate_select_item_bytes(item));
    }
    if let Some(from) = &select.from {
        b = b.saturating_add(estimate_table_ref_bytes(from));
    }
    for jc in &select.joins {
        b = b
            .saturating_add(std::mem::size_of::<rizzdb_sql::JoinClause>())
            .saturating_add(estimate_table_ref_bytes(&jc.table))
            .saturating_add(jc.on.as_ref().map_or(0, estimate_expr_bytes));
    }
    if let Some(f) = &select.filter {
        b = b.saturating_add(estimate_expr_bytes(f));
    }
    for g in &select.group_by {
        b = b.saturating_add(estimate_expr_bytes(g));
    }
    if let Some(h) = &select.having {
        b = b.saturating_add(estimate_expr_bytes(h));
    }
    for o in &select.order_by {
        b = b.saturating_add(std::mem::size_of::<OrderItem>());
        match &o.target {
            OrderTarget::Col(c) => {
                b = b
                    .saturating_add(c.table.as_deref().map_or(0, estimate_str_bytes))
                    .saturating_add(estimate_str_bytes(&c.column));
            }
            OrderTarget::Agg { col, .. } => {
                if let Some(c) = col {
                    b = b
                        .saturating_add(c.table.as_deref().map_or(0, estimate_str_bytes))
                        .saturating_add(estimate_str_bytes(&c.column));
                }
            }
            OrderTarget::Ordinal(_) => {}
            OrderTarget::Expr(e) => {
                b = b.saturating_add(estimate_expr_bytes(e));
            }
        }
    }
    if let Some(le) = &select.limit_expr {
        b = b.saturating_add(estimate_expr_bytes(le));
    }
    if let Some(oe) = &select.offset_expr {
        b = b.saturating_add(estimate_expr_bytes(oe));
    }
    for (_, branch) in &select.unions {
        b = b.saturating_add(estimate_select_bytes(branch));
    }
    b
}

fn estimate_update_expr_bytes(expr: &SqlUpdateExpr) -> usize {
    match expr {
        SqlUpdateExpr::Default => std::mem::size_of::<SqlUpdateExpr>(),
        SqlUpdateExpr::DecimalLiteral(s) => {
            std::mem::size_of::<SqlUpdateExpr>().saturating_add(estimate_str_bytes(s))
        }
        SqlUpdateExpr::Expr(e) => {
            std::mem::size_of::<SqlUpdateExpr>().saturating_add(estimate_expr_bytes(e))
        }
    }
}

fn estimate_stmt_bytes(stmt: &Statement) -> usize {
    match stmt {
        Statement::Select(s) | Statement::Explain { query: s, .. } => estimate_select_bytes(s),
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => {
            let mut bytes = estimate_str_bytes(table);
            if let Some(cols) = columns {
                for c in cols {
                    bytes = bytes
                        .saturating_add(std::mem::size_of::<String>())
                        .saturating_add(estimate_str_bytes(c));
                }
            }
            match source {
                rizzdb_sql::InsertSource::Values(rows) => {
                    bytes = bytes.saturating_add(
                        rows.len()
                            .saturating_mul(std::mem::size_of::<Vec<rizzdb_sql::InsertValue>>()),
                    );
                    for row in rows {
                        bytes = bytes.saturating_add(
                            row.len()
                                .saturating_mul(std::mem::size_of::<rizzdb_sql::InsertValue>()),
                        );
                        for v in row {
                            match v {
                                rizzdb_sql::InsertValue::DecimalText(s) => {
                                    bytes = bytes.saturating_add(estimate_str_bytes(s));
                                }
                                rizzdb_sql::InsertValue::Expr(e) => {
                                    bytes = bytes.saturating_add(estimate_expr_bytes(e));
                                }
                                rizzdb_sql::InsertValue::Default => {}
                            }
                        }
                    }
                }
                rizzdb_sql::InsertSource::Select(s) => {
                    bytes = bytes.saturating_add(estimate_select_bytes(s));
                }
            }
            if let Some(oc) = on_conflict {
                if let Some(target_cols) = &oc.target_columns {
                    bytes = bytes.saturating_add(
                        target_cols
                            .iter()
                            .map(|c| {
                                std::mem::size_of::<String>().saturating_add(estimate_str_bytes(c))
                            })
                            .fold(0usize, usize::saturating_add),
                    );
                }
                if let rizzdb_sql::ConflictAction::DoUpdate {
                    assignments,
                    filter,
                } = &oc.action
                {
                    for (col, expr) in assignments {
                        bytes = bytes
                            .saturating_add(estimate_str_bytes(col))
                            .saturating_add(estimate_update_expr_bytes(expr));
                    }
                    if let Some(f) = filter {
                        bytes = bytes.saturating_add(estimate_expr_bytes(f));
                    }
                }
            }
            if let Some(ret) = returning {
                for item in ret {
                    bytes = bytes.saturating_add(estimate_select_item_bytes(item));
                }
            }
            bytes
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let mut bytes = estimate_str_bytes(table);
            for (col, expr) in assignments {
                bytes = bytes
                    .saturating_add(estimate_str_bytes(col))
                    .saturating_add(estimate_update_expr_bytes(expr));
            }
            if let Some(f) = filter {
                bytes = bytes.saturating_add(estimate_expr_bytes(f));
            }
            if let Some(ret) = returning {
                for item in ret {
                    bytes = bytes.saturating_add(estimate_select_item_bytes(item));
                }
            }
            bytes
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let mut bytes = estimate_str_bytes(table);
            if let Some(f) = filter {
                bytes = bytes.saturating_add(estimate_expr_bytes(f));
            }
            if let Some(ret) = returning {
                for item in ret {
                    bytes = bytes.saturating_add(estimate_select_item_bytes(item));
                }
            }
            bytes
        }
        Statement::CreateTable {
            name,
            columns,
            primary_key,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
            ..
        } => estimate_str_bytes(name)
            .saturating_add(
                columns
                    .len()
                    .saturating_mul(std::mem::size_of::<rizzdb_core::ColumnDef>() + 32),
            )
            .saturating_add(primary_key.len().saturating_mul(40))
            .saturating_add(
                default_exprs
                    .iter()
                    .map(|(c, e)| estimate_str_bytes(c).saturating_add(estimate_str_bytes(e)))
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(
                checks
                    .iter()
                    .map(|c| {
                        c.name
                            .as_deref()
                            .map_or(0, estimate_str_bytes)
                            .saturating_add(estimate_str_bytes(&c.expr))
                            .saturating_add(64)
                    })
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(unique_constraints.len().saturating_mul(96))
            .saturating_add(foreign_keys.len().saturating_mul(128))
            .saturating_add(type_bounds.len().saturating_mul(64)),
        Statement::CreateIndex {
            name,
            table,
            columns,
            bands,
            ..
        } => estimate_str_bytes(name)
            .saturating_add(estimate_str_bytes(table))
            .saturating_add(columns.len().saturating_mul(40))
            .saturating_add(
                bands
                    .iter()
                    .flatten()
                    .flat_map(|v| v.iter())
                    .map(crate::budget::value_bytes)
                    .fold(0usize, usize::saturating_add),
            ),
        Statement::DropIndex { name }
        | Statement::DropTable { name, .. }
        | Statement::Savepoint { name }
        | Statement::ReleaseSavepoint { name }
        | Statement::RollbackToSavepoint { name } => estimate_str_bytes(name),
        Statement::AlterTable { table, .. }
        | Statement::Truncate { table }
        | Statement::CompactTable { table } => estimate_str_bytes(table).saturating_add(128),
        Statement::Checkpoint | Statement::Begin | Statement::Commit | Statement::Rollback => 0,
    }
}

fn max_param_in_insert_value(val: &InsertValue) -> usize {
    match val {
        InsertValue::Default | InsertValue::DecimalText(_) => 0,
        InsertValue::Expr(e) => max_param_in_expr(e),
    }
}

fn max_param_in_update_expr(expr: &SqlUpdateExpr) -> usize {
    match expr {
        SqlUpdateExpr::Default | SqlUpdateExpr::DecimalLiteral(_) => 0,
        SqlUpdateExpr::Expr(e) => max_param_in_expr(e),
    }
}

fn max_param_in_expr(expr: &SqlExpr) -> usize {
    match expr {
        SqlExpr::Column(_) | SqlExpr::Literal(_) => 0,
        SqlExpr::Agg { arg, .. } => arg.as_deref().map_or(0, max_param_in_expr),
        SqlExpr::Param(i) => *i,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => max_param_in_expr(a).max(max_param_in_expr(b)),
        SqlExpr::Like { expr, pattern, .. } => {
            max_param_in_expr(expr).max(max_param_in_expr(pattern))
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::Cast { expr: a, .. } => {
            max_param_in_expr(a)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut m = operand.as_deref().map_or(0, max_param_in_expr);
            for (w, t) in branches {
                m = m.max(max_param_in_expr(w)).max(max_param_in_expr(t));
            }
            m.max(else_expr.as_deref().map_or(0, max_param_in_expr))
        }
        SqlExpr::Func { args, .. } => args.iter().map(max_param_in_expr).max().unwrap_or(0),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            max_param_in_expr(expr).max(max_param_in_select(subquery))
        }
        SqlExpr::InSet { expr, .. } => max_param_in_expr(expr),
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => max_param_in_select(subquery),
    }
}

fn max_param_in_select(select: &SelectStmt) -> usize {
    let mut m = select
        .filter
        .as_ref()
        .map_or(0, max_param_in_expr)
        .max(select.having.as_ref().map_or(0, max_param_in_expr));
    for cte in &select.ctes {
        m = m.max(max_param_in_select(&cte.query));
    }
    for (_, branch) in &select.unions {
        m = m.max(max_param_in_select(branch));
    }
    if let Some(from) = &select.from {
        if let Some(sub) = &from.subquery {
            m = m.max(max_param_in_select(sub));
        }
        if let Some((_, args)) = &from.table_func {
            for a in args {
                m = m.max(max_param_in_expr(a));
            }
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            m = m.max(max_param_in_expr(expr));
        }
    }
    for g in &select.group_by {
        m = m.max(max_param_in_expr(g));
    }
    for o in &select.order_by {
        if let OrderTarget::Expr(expr) = &o.target {
            m = m.max(max_param_in_expr(expr));
        }
    }
    if let Some(le) = &select.limit_expr {
        m = m.max(max_param_in_expr(le));
    }
    if let Some(oe) = &select.offset_expr {
        m = m.max(max_param_in_expr(oe));
    }
    for j in &select.joins {
        if let Some(sub) = &j.table.subquery {
            m = m.max(max_param_in_select(sub));
        }
        if let Some((_, args)) = &j.table.table_func {
            for a in args {
                m = m.max(max_param_in_expr(a));
            }
        }
        if let Some(on) = &j.on {
            m = m.max(max_param_in_expr(on));
        }
    }
    m
}

fn max_param_in_returning(returning: Option<&[SelectItem]>) -> usize {
    returning
        .into_iter()
        .flatten()
        .filter_map(|it| match it {
            SelectItem::Expr { expr, .. } => Some(max_param_in_expr(expr)),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn max_param_in_stmt(stmt: &Statement) -> usize {
    match stmt {
        Statement::Select(s) | Statement::Explain { query: s, .. } => max_param_in_select(s),
        Statement::Insert {
            source,
            on_conflict,
            returning,
            ..
        } => {
            let mut m = match source {
                InsertSource::Values(rows) => rows
                    .iter()
                    .flat_map(|r| r.iter())
                    .map(max_param_in_insert_value)
                    .max()
                    .unwrap_or(0),
                InsertSource::Select(s) => max_param_in_select(s),
            };
            if let Some(OnConflictClause {
                action:
                    ConflictAction::DoUpdate {
                        assignments,
                        filter,
                    },
                ..
            }) = on_conflict
            {
                m = m
                    .max(
                        assignments
                            .iter()
                            .map(|(_, a)| max_param_in_update_expr(a))
                            .max()
                            .unwrap_or(0),
                    )
                    .max(filter.as_ref().map_or(0, max_param_in_expr));
            }
            m.max(max_param_in_returning(returning.as_deref()))
        }
        Statement::Update {
            assignments,
            filter,
            returning,
            ..
        } => assignments
            .iter()
            .map(|(_, a)| max_param_in_update_expr(a))
            .max()
            .unwrap_or(0)
            .max(filter.as_ref().map_or(0, max_param_in_expr))
            .max(max_param_in_returning(returning.as_deref())),
        Statement::Delete {
            filter, returning, ..
        } => filter
            .as_ref()
            .map_or(0, max_param_in_expr)
            .max(max_param_in_returning(returning.as_deref())),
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
        | Statement::RollbackToSavepoint { .. } => 0,
    }
}

fn subst_expr(expr: &SqlExpr, params: &[Value]) -> Result<SqlExpr> {
    Ok(match expr {
        SqlExpr::Column(c) => SqlExpr::Column(c.clone()),
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg
                .as_deref()
                .map(|a| subst_expr(a, params).map(Box::new))
                .transpose()?,
        },
        SqlExpr::Literal(v) => SqlExpr::Literal(v.clone()),
        SqlExpr::Param(idx) => {
            let v = params
                .get(*idx - 1)
                .cloned()
                .ok_or_else(|| Error::InvalidQuery {
                    message: format!("missing parameter ${idx}"),
                })?;
            SqlExpr::Literal(v)
        }
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(subst_expr(a, params)?),
            Box::new(subst_expr(b, params)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(subst_expr(a, params)?),
            Box::new(subst_expr(b, params)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(subst_expr(a, params)?),
            Box::new(subst_expr(b, params)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(subst_expr(a, params)?)),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(subst_expr(a, params)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(subst_expr(expr, params)?),
            pattern: Box::new(subst_expr(pattern, params)?),
            negated: *negated,
        },
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(subst_expr(a, params)?),
            Box::new(subst_expr(b, params)?),
        ),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(subst_expr(a, params)?)),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand
                .as_deref()
                .map(|e| subst_expr(e, params).map(Box::new))
                .transpose()?,
            branches: branches
                .iter()
                .map(|(w, t)| Ok((subst_expr(w, params)?, subst_expr(t, params)?)))
                .collect::<Result<Vec<_>>>()?,
            else_expr: else_expr
                .as_deref()
                .map(|e| subst_expr(e, params).map(Box::new))
                .transpose()?,
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| subst_expr(a, params))
                .collect::<Result<Vec<_>>>()?,
        },
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(subst_expr(expr, params)?),
            data_type: *data_type,
            bound: *bound,
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => SqlExpr::InSubquery {
            expr: Box::new(subst_expr(expr, params)?),
            subquery: Box::new(subst_select(subquery, params)?),
            negated: *negated,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(subst_expr(expr, params)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::Exists { subquery, negated } => SqlExpr::Exists {
            subquery: Box::new(subst_select(subquery, params)?),
            negated: *negated,
        },
        SqlExpr::ScalarSubquery(subquery) => {
            SqlExpr::ScalarSubquery(Box::new(subst_select(subquery, params)?))
        }
        SqlExpr::ArraySubquery(subquery) => {
            SqlExpr::ArraySubquery(Box::new(subst_select(subquery, params)?))
        }
    })
}

fn subst_table_ref(tr: &TableRef, params: &[Value]) -> Result<TableRef> {
    Ok(TableRef {
        name: tr.name.clone(),
        alias: tr.alias.clone(),
        subquery: tr
            .subquery
            .as_deref()
            .map(|s| subst_select(s, params).map(Box::new))
            .transpose()?,
        table_func: tr
            .table_func
            .as_ref()
            .map(|(f, args)| {
                let bound_args = args
                    .iter()
                    .map(|a| subst_expr(a, params))
                    .collect::<Result<Vec<_>>>()?;
                Ok::<_, Error>((f.clone(), bound_args))
            })
            .transpose()?,
        with_ordinality: tr.with_ordinality,
        column_aliases: tr.column_aliases.clone(),
    })
}

fn expr_has_limit_offset_expr(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_has_limit_offset_expr),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_limit_offset_expr(a) || expr_has_limit_offset_expr(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_limit_offset_expr(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_limit_offset_expr(expr) || expr_has_limit_offset_expr(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_limit_offset_expr)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_limit_offset_expr(w) || expr_has_limit_offset_expr(t))
                || else_expr.as_deref().is_some_and(expr_has_limit_offset_expr)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_limit_offset_expr),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_has_limit_offset_expr(expr) || select_has_limit_offset_expr(subquery)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_has_limit_offset_expr(subquery),
    }
}

fn select_has_limit_offset_expr(select: &SelectStmt) -> bool {
    select.limit_expr.is_some()
        || select.offset_expr.is_some()
        || select
            .ctes
            .iter()
            .any(|c| select_has_limit_offset_expr(&c.query))
        || select
            .unions
            .iter()
            .any(|(_, b)| select_has_limit_offset_expr(b))
        || select.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => expr_has_limit_offset_expr(expr),
            _ => false,
        })
        || select
            .filter
            .as_ref()
            .is_some_and(expr_has_limit_offset_expr)
        || select
            .having
            .as_ref()
            .is_some_and(expr_has_limit_offset_expr)
        || select.group_by.iter().any(expr_has_limit_offset_expr)
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_has_limit_offset_expr(e),
            _ => false,
        })
        || select.from.as_ref().is_some_and(|t| {
            t.subquery
                .as_deref()
                .is_some_and(select_has_limit_offset_expr)
                || t.table_func
                    .as_ref()
                    .is_some_and(|(_, args)| args.iter().any(expr_has_limit_offset_expr))
        })
        || select.joins.iter().any(|j| {
            j.table
                .subquery
                .as_deref()
                .is_some_and(select_has_limit_offset_expr)
                || j.table
                    .table_func
                    .as_ref()
                    .is_some_and(|(_, args)| args.iter().any(expr_has_limit_offset_expr))
                || j.on.as_ref().is_some_and(expr_has_limit_offset_expr)
        })
}

pub(super) fn eval_limit_offset_expr(
    expr: &SqlExpr,
    params: &[Value],
    clause: &str,
) -> Result<Option<usize>> {
    let bound = subst_expr(expr, params)?;
    let val = eval_no_row_expr(&bound)?;
    match val {
        Value::Null => Ok(None),
        Value::Int64(n) => usize::try_from(n)
            .map(Some)
            .map_err(|_| Error::InvalidQuery {
                message: format!("{clause} must not be negative (got {n})"),
            }),
        other => Err(Error::InvalidQuery {
            message: format!("{clause} expression must evaluate to Int64, got {other:?}"),
        }),
    }
}

/// Returns `true` when `expr` contains no column references or subqueries and can be folded at
/// statement-substitution time; correlated or subquery expressions remain deferred for
/// `subquery.rs`.
fn expr_is_limit_foldable(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Literal(_) | SqlExpr::Param(_) => true,
        SqlExpr::Column(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_none_or(expr_is_limit_foldable),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_is_limit_foldable(a) && expr_is_limit_foldable(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_is_limit_foldable(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_is_limit_foldable(expr) && expr_is_limit_foldable(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_none_or(expr_is_limit_foldable)
                && branches
                    .iter()
                    .all(|(w, t)| expr_is_limit_foldable(w) && expr_is_limit_foldable(t))
                && else_expr.as_deref().is_none_or(expr_is_limit_foldable)
        }
        SqlExpr::Func { args, .. } => args.iter().all(expr_is_limit_foldable),
    }
}

fn subst_select(select: &SelectStmt, params: &[Value]) -> Result<SelectStmt> {
    if params.is_empty()
        && max_param_in_select(select) == 0
        && !select_has_limit_offset_expr(select)
    {
        return Ok(select.clone());
    }
    let mut ctes = Vec::with_capacity(select.ctes.len());
    for cte in &select.ctes {
        ctes.push(CteDef {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            query: subst_select(&cte.query, params)?,
        });
    }
    let mut items = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Expr { expr, alias } => items.push(SelectItem::Expr {
                expr: subst_expr(expr, params)?,
                alias: alias.clone(),
            }),
            other => items.push(other.clone()),
        }
    }
    let from = select
        .from
        .as_ref()
        .map(|tr| subst_table_ref(tr, params))
        .transpose()?;
    let mut joins = Vec::with_capacity(select.joins.len());
    for j in &select.joins {
        joins.push(JoinClause {
            kind: j.kind,
            natural: j.natural,
            table: subst_table_ref(&j.table, params)?,
            on: j.on.as_ref().map(|e| subst_expr(e, params)).transpose()?,
        });
    }
    let mut group_by = Vec::with_capacity(select.group_by.len());
    for g in &select.group_by {
        group_by.push(subst_expr(g, params)?);
    }
    let mut order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        let target = match &o.target {
            OrderTarget::Expr(e) => OrderTarget::Expr(subst_expr(e, params)?),
            other => other.clone(),
        };
        order_by.push(OrderItem {
            target,
            order: o.order,
        });
    }
    let mut unions = Vec::with_capacity(select.unions.len());
    for (all, branch) in &select.unions {
        unions.push((*all, subst_select(branch, params)?));
    }
    let (limit, limit_expr) = if let Some(le) = &select.limit_expr {
        let se = subst_expr(le, params)?;
        if expr_is_limit_foldable(&se) {
            (eval_limit_offset_expr(&se, &[], "LIMIT")?, None)
        } else {
            (select.limit, Some(Box::new(se)))
        }
    } else {
        (select.limit, None)
    };
    let (offset, offset_expr) = if let Some(oe) = &select.offset_expr {
        let se = subst_expr(oe, params)?;
        if expr_is_limit_foldable(&se) {
            (eval_limit_offset_expr(&se, &[], "OFFSET")?, None)
        } else {
            (select.offset, Some(Box::new(se)))
        }
    } else {
        (select.offset, None)
    };
    Ok(SelectStmt {
        ctes,
        distinct: select.distinct,
        items,
        from,
        joins,
        filter: select
            .filter
            .as_ref()
            .map(|e| subst_expr(e, params))
            .transpose()?,
        group_by,
        having: select
            .having
            .as_ref()
            .map(|e| subst_expr(e, params))
            .transpose()?,
        order_by,
        limit,
        offset,
        limit_expr,
        offset_expr,
        unions,
    })
}

/// Rewrites 2-part JSON dot-path references `json_col.key` to `JSON_TEXT(json_col, 'key')` via
/// `rizzdb-sql` (ADR-0049). Returns `None` if no rewrite is needed.
pub(super) fn rewrite_json_dot_paths(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Option<SelectStmt> {
    rizzdb_sql::rewrite_json_dot_paths(&ReaderCatalog(reader), select)
}
