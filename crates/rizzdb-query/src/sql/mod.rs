//! SQL frontend: lexer, recursive-descent parser, binder, and executor for
//! `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`,
//! `CREATE [UNIQUE] INDEX`, and `DROP INDEX`.

mod agg_state;
#[cfg(feature = "testing")]
mod agreement;
mod ddl;
mod dml;
#[cfg(feature = "testing")]
pub mod engine_diff;
mod expr_eval;
pub(crate) use expr_eval::current_stmt_utc_micros as stmt_utc_micros;
mod pk_fast;
mod routed;
mod write_template;

use ddl::{exec_stmt_in_txn, exec_stmt_on_engine};
pub use dml::{CompiledTableConstraints, InsertFkValidator};
use pk_fast::{SelectFastPath, try_exec_fast_path, try_stream_pk_in_list, try_stream_pk_range};
use row_expr::eval_constant_expr;
mod catalog_funcs;
mod catalog_storage;
mod fk;
pub(crate) mod fts_pushdown;
mod join_tree;
pub(crate) mod json_pushdown;
mod pg_catalog;
mod pushdown;
mod row_expr;
mod select_exec;
mod subquery;
mod vec_agg;
mod vec_expr;

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnId, DataType, Error, ForeignKeyConstraint, Key, KeyRange,
    Result, Row, TableConstraints, TableDef, TableDefInput, Value,
};
pub(crate) use rizzdb_sql::{ast as parser, describe};
use rizzdb_txn::{Engine, Txn};

use crate::ResultSet;
use crate::logical::LogicalPlan;
use crate::logical_exec::execute_logical;
use crate::plan::plan_logical;
use crate::reader::{Reader, ReaderCatalog};
use crate::rewrite::optimize;

pub use fk::check_row_foreign_keys;
pub(crate) use rizzdb_sql::ast::{
    AlterTableOp, ColRef, ConflictAction, CteDef, InsertSource, InsertValue, JoinClause,
    OnConflictClause, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlArg, SqlExpr,
    SqlUpdateExpr, Statement, TableRef, parse_sql, parse_sql_expr,
};
pub use rizzdb_sql::{Parsed, PreparedDescription, StatementKind, parse};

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
    /// The statement's text, the new engine's plan-cache key.
    text: std::sync::Arc<str>,
    stmt: Statement,
    param_count: usize,
    fast_path: Option<SelectFastPath>,
    /// The new engine's plan of this statement, when routed to it.
    routed: routed::Memo,
    routed_write: routed::WriteMemo,
}

/// Parses and validates a SQL statement for repeated parameterized execution.
pub fn prepare_sql(sql: &str) -> Result<PreparedSql> {
    crate::budget::check_cancel()?;
    let pool_max_tokens = crate::budget::remaining_bytes().map(|rem| {
        // Each spanned token entry in the lexer + parser unzip costs ~64 bytes transiently.
        (rem / 64).clamp(1_024, rizzdb_sql::Limit::Tokens.max())
    });
    let max_tokens = pool_max_tokens.unwrap_or(rizzdb_sql::Limit::Tokens.max());
    let stmt = match rizzdb_sql::ast::parse_sql_with_token_limit(sql, max_tokens) {
        Ok(s) => s,
        Err(Error::InvalidQuery { ref message })
            if pool_max_tokens.is_some_and(|cap| cap < rizzdb_sql::Limit::Tokens.max())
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
            SelectFastPath::analyze(s)
        }
        _ => None,
    };
    let prepared = PreparedSql {
        text: std::sync::Arc::from(sql),
        stmt,
        param_count,
        fast_path,
        routed: routed::Memo::default(),
        routed_write: routed::WriteMemo::default(),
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
        returns_rows(&self.stmt)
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
        #[cfg(feature = "testing")]
        let declared = agreement::described(reader, &self.stmt, params);
        let res = self.query_unchecked(reader, params);
        // The new engine runs after the measured run (a `SELECT` writes nothing), so it does
        // not warm the caches that run reads.
        #[cfg(feature = "testing")]
        if let Some(shadow) = &engine_diff::shadow(reader, &self.stmt, params) {
            shadow.compare(&self.stmt, None, res.as_ref());
        }
        let rs = res?;
        #[cfg(feature = "testing")]
        agreement::check(&declared, &self.stmt, None, &rs);
        Ok(rs)
    }

    fn query_unchecked(&self, reader: &impl Reader, params: &[Value]) -> Result<ResultSet> {
        self.check_params(params)?;
        if let Some(res) = routed::query(reader, Some(&self.routed), &self.text, &self.stmt, params)
        {
            return res;
        }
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
        #[cfg(feature = "testing")]
        let declared = agreement::described_if_rows(&*txn, &self.stmt, params);
        #[cfg(feature = "testing")]
        let shadow = engine_diff::shadow(&*txn, &self.stmt, params);
        let res = self.execute_in_txn_unchecked(txn, params);
        #[cfg(feature = "testing")]
        if let Some(shadow) = &shadow {
            shadow.compare(&self.stmt, None, query_result(&res));
        }
        let res = res?;
        #[cfg(feature = "testing")]
        if let SqlResult::Query(rs) = &res {
            agreement::check(&declared, &self.stmt, None, rs);
        }
        Ok(res)
    }

    fn execute_in_txn_unchecked(&self, txn: &mut Txn<'_>, params: &[Value]) -> Result<SqlResult> {
        self.check_params(params)?;
        if let Some(fp) = &self.fast_path
            && let Some(rs) = try_exec_fast_path(txn, fp, params)?
        {
            return Ok(SqlResult::Query(rs));
        }
        self.routed_write
            .enter(|| exec_stmt_in_txn(txn, &self.stmt, params))
    }

    /// Executes the prepared statement against `engine` with `params` (autocommit for DML).
    pub fn execute(&self, engine: &Engine, params: &[Value]) -> Result<SqlResult> {
        #[cfg(feature = "testing")]
        let declared = agreement::described_if_rows(&engine.begin_read_only(), &self.stmt, params);
        #[cfg(feature = "testing")]
        let ts = engine.visible_ts();
        let res = self.execute_unchecked(engine, params);
        // Each run reads its own snapshot: they compare only when no commit came between. The
        // new engine runs second, so it does not warm the caches the measured run reads.
        #[cfg(feature = "testing")]
        if engine.visible_ts() == ts
            && let Some(shadow) =
                &engine_diff::shadow(&engine.begin_read_only(), &self.stmt, params)
        {
            shadow.compare(&self.stmt, None, query_result(&res));
        }
        let res = res?;
        #[cfg(feature = "testing")]
        if let SqlResult::Query(rs) = &res {
            agreement::check(&declared, &self.stmt, None, rs);
        }
        Ok(res)
    }

    fn execute_unchecked(&self, engine: &Engine, params: &[Value]) -> Result<SqlResult> {
        self.check_params(params)?;
        if let Some(fp) = &self.fast_path {
            let ro = engine.begin_read_only();
            if let Some(rs) = try_exec_fast_path(&ro, fp, params)? {
                return Ok(SqlResult::Query(rs));
            }
        }
        self.routed_write
            .enter(|| exec_stmt_on_engine(engine, &self.stmt, params))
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
        sink: impl FnMut(StreamItem<'_>) -> Result<()>,
    ) -> Result<usize> {
        #[cfg(feature = "testing")]
        {
            let declared = agreement::described(reader, &self.stmt, params);
            let mut stream = agreement::Stream::new(&declared, &self.stmt);
            let mut collected = engine_diff::Collector::new();
            let mut sink = sink;
            let res = self.stream_query_unchecked(reader, params, |item| {
                stream.item(&item);
                collected.item(&item);
                sink(item)
            });
            if let Some(shadow) = &engine_diff::shadow(reader, &self.stmt, params) {
                match (&res, collected.finish()) {
                    (Ok(_), Some(rs)) => shadow.compare(&self.stmt, None, Ok(&rs)),
                    (Err(e), _) => shadow.compare(&self.stmt, None, Err(e)),
                    (Ok(_), None) => {}
                }
            }
            res
        }
        #[cfg(not(feature = "testing"))]
        self.stream_query_unchecked(reader, params, sink)
    }

    fn stream_query_unchecked(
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
    static CAPTURE_SQL_PLAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LAST_SQL_PLAN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static LAST_SQL_ROWS_FETCHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The plans of the plain selects an `EXPLAIN ANALYZE` on this thread has run
    /// (`None`: no `EXPLAIN ANALYZE` is running).
    static ANALYZE_PLANS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

struct CaptureSqlPlanGuard {
    prev: bool,
}

impl CaptureSqlPlanGuard {
    fn enter() -> Self {
        let prev = CAPTURE_SQL_PLAN.with(|c| c.replace(true));
        Self { prev }
    }
}

impl Drop for CaptureSqlPlanGuard {
    fn drop(&mut self) {
        CAPTURE_SQL_PLAN.with(|c| c.set(self.prev));
    }
}

/// Sets the plan line `CAPTURE_SQL_PLAN` reports.
pub(super) fn record_last_plan(plan: String) {
    if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
        LAST_SQL_PLAN.with(|p| *p.borrow_mut() = plan);
    }
}

pub(super) fn record_analyze_plan(plan: String) {
    if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
        LAST_SQL_PLAN.with(|p| *p.borrow_mut() = plan.clone());
    }
    ANALYZE_PLANS.with(|p| {
        if let Some(plans) = p.borrow_mut().as_mut() {
            plans.push(plan);
        }
    });
}

/// Whether a caller collects the plans of the statements run on this thread (query stats or
/// `EXPLAIN ANALYZE`).
pub(super) fn capturing_plans() -> bool {
    CAPTURE_SQL_PLAN.with(std::cell::Cell::get) || ANALYZE_PLANS.with(|p| p.borrow().is_some())
}

/// Records the plan of a statement the new engine ran: its read `line` for the query stats,
/// its whole `text` for `EXPLAIN ANALYZE`.
pub(super) fn record_routed_plan(line: String, text: String) {
    record_last_plan(line);
    ANALYZE_PLANS.with(|p| {
        if let Some(plans) = p.borrow_mut().as_mut() {
            plans.push(text);
        }
    });
}

/// Records the rows a statement read for the query stats.
pub(super) fn record_rows_fetched(n: u64) {
    if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
        LAST_SQL_ROWS_FETCHED.with(|f| f.set(usize::try_from(n).unwrap_or(usize::MAX)));
    }
}

/// The rows of a statement's result, for the old-versus-new differential (a shadowed
/// statement is a `SELECT`, whose success is [`SqlResult::Query`]).
#[cfg(feature = "testing")]
fn query_result(res: &Result<SqlResult>) -> Result<&ResultSet, &Error> {
    match res {
        Ok(SqlResult::Query(rs)) => Ok(rs),
        Ok(other) => panic!("a SELECT returned {other:?}"),
        Err(e) => Err(e),
    }
}

/// Whether `stmt` returns rows (`SELECT`, `EXPLAIN`, DML with `RETURNING`).
fn returns_rows(stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(_) | Statement::Explain { .. } => true,
        Statement::Insert { returning, .. }
        | Statement::Update { returning, .. }
        | Statement::Delete { returning, .. } => returning.is_some(),
        _ => false,
    }
}

/// Parses, binds, optimizes, and executes a read-only SQL `SELECT` against `reader`.
pub fn execute_sql_query(reader: &impl Reader, sql: &str) -> Result<ResultSet> {
    let stmt = parse_sql(sql)?;
    let Statement::Select(select) = &stmt else {
        return Err(Error::InvalidQuery {
            message: "execute_sql_query accepts SELECT statements only".to_owned(),
        });
    };
    #[cfg(feature = "testing")]
    let declared = agreement::described(reader, &stmt, &[]);
    let res = match routed::query(reader, None, &std::sync::Arc::from(sql), &stmt, &[]) {
        Some(res) => res,
        None => exec_select(reader, select),
    };
    // The new engine runs after the measured run (a `SELECT` writes nothing), so it does not
    // warm the caches that run reads.
    #[cfg(feature = "testing")]
    if let Some(shadow) = &engine_diff::shadow(reader, &stmt, &[]) {
        shadow.compare(&stmt, Some(sql), res.as_ref());
    }
    let rs = res?;
    #[cfg(feature = "testing")]
    agreement::check(&declared, &stmt, Some(sql), &rs);
    Ok(rs)
}

/// Executes a read-only SQL `SELECT` query and returns both the [`ResultSet`] and
/// [`SqlQueryStats`] (physical plan line and fetched-row counter).
pub fn execute_sql_query_with_stats(
    reader: &impl Reader,
    sql: &str,
) -> Result<(ResultSet, SqlQueryStats)> {
    let _capture = CaptureSqlPlanGuard::enter();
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
    #[cfg(feature = "testing")]
    let declared = agreement::described_if_rows(&*txn, &stmt, &[]);
    #[cfg(feature = "testing")]
    let shadow = engine_diff::shadow(&*txn, &stmt, &[]);
    let res = exec_stmt_in_txn(txn, &stmt, &[]);
    #[cfg(feature = "testing")]
    if let Some(shadow) = &shadow {
        shadow.compare(&stmt, Some(sql), query_result(&res));
    }
    let res = res?;
    #[cfg(feature = "testing")]
    if let SqlResult::Query(rs) = &res {
        agreement::check(&declared, &stmt, Some(sql), rs);
    }
    Ok(res)
}

/// Executes any supported SQL statement (`SELECT`, `EXPLAIN`, DML, or DDL) against `engine`.
///
/// DML statements run in their own transaction and commit automatically.
pub fn execute_sql(engine: &Engine, sql: &str) -> Result<SqlResult> {
    let stmt = parse_sql(sql)?;
    #[cfg(feature = "testing")]
    let declared = agreement::described_if_rows(&engine.begin_read_only(), &stmt, &[]);
    #[cfg(feature = "testing")]
    let ts = engine.visible_ts();
    let res = exec_stmt_on_engine(engine, &stmt, &[]);
    // Each run reads its own snapshot: they compare only when no commit came between. The new
    // engine runs second, so it does not warm the caches the measured run reads.
    #[cfg(feature = "testing")]
    if engine.visible_ts() == ts
        && let Some(shadow) = &engine_diff::shadow(&engine.begin_read_only(), &stmt, &[])
    {
        shadow.compare(&stmt, Some(sql), query_result(&res));
    }
    let res = res?;
    #[cfg(feature = "testing")]
    if let SqlResult::Query(rs) = &res {
        agreement::check(&declared, &stmt, Some(sql), rs);
    }
    Ok(res)
}

/// Live column lookup shared across SQL DML/DDL and fast-path planners (exact post-folding
/// PostgreSQL identity; ADR-0058 amendment).
pub(super) fn live_col_ci(def: &rizzdb_core::TableDef, name: &str) -> Option<ColumnId> {
    def.live_column_named(name)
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
    exec_select_typed(reader, select)
}

/// Binds a single-table `select` (ADR-0062).
pub(crate) fn bind_select(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<rizzdb_sql::BoundSelect> {
    rizzdb_core::profile::timed(rizzdb_core::profile::Phase::Plan, || {
        rizzdb_sql::bind_and_coerce_select(
            &ReaderCatalog(reader),
            select,
            rizzdb_sql::BindMode::Strict,
            &mut [],
        )
    })
}

/// Runs a single-table `select` (no FTS / JSON pushdown) from its one bound statement: on the
/// plain plan when the statement lowers to it, else on the typed operators, which evaluate any
/// bound statement.
fn exec_select_typed(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    let bound = bind_select(reader, select)?;
    exec_bound_select(reader, &bound)
}

/// Runs the bound statement `bound` of a single table or a join: through its FTS pushdown when
/// it calls a full-text function; a join on the join tree; one table on the plain plan when the
/// statement lowers to it, else on the typed operators, which evaluate any bound statement.
pub(super) fn exec_bound_select(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<ResultSet> {
    if let Some(rs) = pushdown::exec_bound(reader, bound)? {
        return Ok(rs);
    }
    exec_bound_unpushed(reader, bound)
}

/// [`exec_bound_select`] without the pushdowns: the entry for a reader that a pushdown or the
/// row executor already wrapped in a `VirtualReader`, which must not wrap it again (each wrap is a
/// new reader type, so a cycle of wraps never stops monomorphizing).
pub(super) fn exec_bound_unpushed(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<ResultSet> {
    if !bound.joins.is_empty() {
        return join_tree::exec_bound(reader, bound);
    }
    match rizzdb_sql::lower_select(bound) {
        Ok(logical) => exec_logical_select(reader, bound, logical),
        Err(_) => select_exec::exec_select_with_exprs(reader, bound),
    }
}

/// Runs `bound`'s lowered `logical` plan, then its `DISTINCT` and `OFFSET`.
fn exec_logical_select(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
    logical: LogicalPlan,
) -> Result<ResultSet> {
    let rs = run_logical(reader, logical)?;
    let offset = bound.offset.unwrap_or(0);
    if !bound.distinct && offset == 0 {
        return Ok(rs);
    }
    apply_distinct_and_offset(rs, bound.distinct, offset, bound.limit)
}

/// Optimizes and runs an unoptimized single-table [`LogicalPlan`], on the physical planner
/// when it plans the statement and on the logical executor otherwise.
pub(super) fn run_logical(reader: &impl Reader, logical: LogicalPlan) -> Result<ResultSet> {
    use rizzdb_core::profile::{self, Phase};
    let (opt, physical) = profile::timed(Phase::Plan, || {
        let opt = optimize(logical);
        crate::budget::check_cancel()?;
        let physical = if !matches!(opt, LogicalPlan::Empty { .. }) {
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
    if let Some(physical) = physical {
        if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
            let scan_line = format!("{physical}")
                .lines()
                .last()
                .unwrap_or("physical")
                .trim()
                .to_owned();
            LAST_SQL_PLAN.with(|p| *p.borrow_mut() = scan_line);
        }
        let ctx = crate::ExecCtx::current();
        let res = crate::exec::run_falling_back(reader, &physical, &ctx);
        if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
            LAST_SQL_ROWS_FETCHED.with(|f| f.set(ctx.rows_fetched()));
        }
        res
    } else {
        if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
            LAST_SQL_PLAN.with(|p| *p.borrow_mut() = "logical".to_owned());
        }
        execute_logical(reader, &opt)
    }
}

fn exec_select_stream(
    reader: &impl Reader,
    select: &SelectStmt,
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<usize> {
    // A join never streams here: its rows come from the join tree, which `exec_select` runs.
    if select.joins.is_empty()
        && !pg_catalog::select_references_catalog(select)
        && !subquery::select_has_subqueries(select)
    {
        let eff = select;
        let bound = bind_select(reader, eff)?;
        if let Ok(logical) = rizzdb_sql::lower_select(&bound) {
            let plain = PlainPlan::from_logical(
                reader,
                logical,
                eff.distinct,
                eff.offset.unwrap_or(0),
                eff.limit,
            )?;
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
        } else if let Some(total) =
            select_exec::try_stream_select_with_exprs(reader, &bound, &mut sink)?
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
    joined: Option<Box<join_tree::JoinTree>>,
    opt: LogicalPlan,
    physical: Option<crate::plan::Plan>,
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
}

impl PlainPlan {
    /// A plan whose rows are `tree`'s outputs.
    fn from_tree(tree: join_tree::JoinTree) -> Self {
        Self {
            opt: LogicalPlan::Empty {
                schema: tree.schema(),
            },
            joined: Some(Box::new(tree)),
            physical: None,
            distinct: false,
            offset: 0,
            limit: None,
        }
    }

    /// Plans an unoptimized single-table `logical` plan whose rows `DISTINCT`, `OFFSET` and
    /// `LIMIT` then shape (its own `Limit` fetches the `OFFSET` rows too).
    pub(super) fn from_logical(
        reader: &impl Reader,
        logical: LogicalPlan,
        distinct: bool,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<Self> {
        use rizzdb_core::profile::{self, Phase};
        let (opt, physical) = profile::timed(Phase::Plan, || {
            let opt = optimize(logical);
            crate::budget::check_cancel()?;
            let physical = if !matches!(opt, LogicalPlan::Empty { .. }) {
                plan_logical(reader, &opt).ok()
            } else {
                None
            };
            Ok::<_, Error>((opt, physical))
        })?;
        Ok(Self {
            joined: None,
            opt,
            physical,
            distinct,
            offset,
            limit,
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
        // A join tree recorded its plan when it was planned.
        if self.joined.is_none() {
            ANALYZE_PLANS.with(|p| {
                if let Some(plans) = p.borrow_mut().as_mut() {
                    plans.push(match &self.physical {
                        Some(physical) => physical.to_string(),
                        None => self.opt.to_string(),
                    });
                }
            });
        }
        if let Some(physical) = self.physical {
            if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
                let scan_line = format!("{physical}")
                    .lines()
                    .last()
                    .unwrap_or("physical")
                    .trim()
                    .to_owned();
                LAST_SQL_PLAN.with(|p| *p.borrow_mut() = scan_line);
            }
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
            let mut rs = crate::exec::run_falling_back(reader, &physical, &ctx)?;
            if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
                LAST_SQL_ROWS_FETCHED.with(|f| f.set(ctx.rows_fetched()));
            }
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
        if let Some(tree) = self.joined {
            if !self.distinct && self.offset == 0 && self.limit.is_none() {
                return tree.stream(reader, &mut sink);
            }
            let schema = tree.schema();
            let mut batches = Vec::new();
            tree.stream(reader, &mut |b| {
                batches.push(b);
                Ok(())
            })?;
            let rs = apply_distinct_and_offset(
                ResultSet::new(schema, batches),
                self.distinct,
                self.offset,
                self.limit,
            )?;
            for rb in rs.into_batches() {
                if !rb.is_empty() {
                    sink(rb)?;
                }
            }
            return Ok(());
        }
        if CAPTURE_SQL_PLAN.with(std::cell::Cell::get) {
            LAST_SQL_PLAN.with(|p| *p.borrow_mut() = "logical".to_owned());
        }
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
    rizzdb_core::SqlSetKey::eq_slice(a, b)
}

/// Scale-invariant hash consistent with [`sql_row_eq`] for `DISTINCT` / `UNION` hash tables.
pub(super) fn sql_row_hash(row: &[Value]) -> u64 {
    use std::hash::Hasher;
    let mut h = crate::kernels::FxHasher::default();
    rizzdb_core::SqlSetKey::hash_slice(row, &mut h);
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
        let stmt = Statement::Select(select.clone());
        let (rs, profile) = rizzdb_core::profile::capture(|| {
            let text: std::sync::Arc<str> =
                std::sync::Arc::from(format!("EXPLAIN ANALYZE {stmt:?}"));
            routed::query(reader, None, &text, &stmt, &[])
                .unwrap_or_else(|| exec_select(reader, select))
        });
        let plans = ANALYZE_PLANS
            .with(|p| p.borrow_mut().take())
            .unwrap_or_default();
        let rows = rs?.row_count();
        return Ok(format!("{}\nRows: {rows}\n{profile}", plans.join("\n")));
    }
    if !logical_only && let Some(text) = routed::explain(reader, &Statement::Select(select.clone()))
    {
        return text;
    }
    if fts_pushdown::select_has_fts_expr(select)
        && let Some(plan) = fts_pushdown::explain_fts_select(reader, &bind_select(reader, select)?)?
    {
        return Ok(plan);
    }
    let cat = pg_catalog::CatalogReader::new(reader);
    if !select.joins.is_empty()
        && let Some(text) = join_tree::explain_select(&cat, select)?
    {
        return Ok(text);
    }
    let logical = optimize(rizzdb_sql::plan_select(&ReaderCatalog(&cat), select)?);
    crate::budget::check_cancel()?;
    if logical_only {
        return Ok(logical.to_string());
    }
    match plan_logical(&cat, &logical) {
        Ok(p) => Ok(p.to_string()),
        Err(_) => Ok(logical.to_string()),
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
        // ast: a byte estimate of the statement, not a name lookup.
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
        // ast: a byte estimate of the statement, not a name lookup.
        SelectItem::QualifiedWildcard(t) => estimate_str_bytes(t),
        // ast: a byte estimate of the statement, not a name lookup.
        SelectItem::Column { col, alias } => col
            .table
            .as_deref()
            .map_or(0, estimate_str_bytes)
            .saturating_add(estimate_str_bytes(&col.column))
            .saturating_add(alias.as_deref().map_or(0, estimate_str_bytes)),
        // ast: a byte estimate of the statement, not a name lookup.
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
    // ast: a byte estimate of the statement, not a name lookup.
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
            .saturating_add(std::mem::size_of::<rizzdb_sql::ast::CteDef>())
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
            .saturating_add(std::mem::size_of::<rizzdb_sql::ast::JoinClause>())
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
            // ast: a byte estimate of the statement, not a name lookup.
            OrderTarget::Col(c) => {
                b = b
                    .saturating_add(c.table.as_deref().map_or(0, estimate_str_bytes))
                    .saturating_add(estimate_str_bytes(&c.column));
            }
            // ast: a byte estimate of the statement, not a name lookup.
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
                rizzdb_sql::ast::InsertSource::Values(rows) => {
                    bytes = bytes.saturating_add(
                        rows.len().saturating_mul(std::mem::size_of::<
                            Vec<rizzdb_sql::ast::InsertValue>,
                        >()),
                    );
                    for row in rows {
                        bytes =
                            bytes.saturating_add(
                                row.len().saturating_mul(std::mem::size_of::<
                                    rizzdb_sql::ast::InsertValue,
                                >()),
                            );
                        for v in row {
                            match v {
                                rizzdb_sql::ast::InsertValue::DecimalText(s) => {
                                    bytes = bytes.saturating_add(estimate_str_bytes(s));
                                }
                                rizzdb_sql::ast::InsertValue::Expr(e) => {
                                    bytes = bytes.saturating_add(estimate_expr_bytes(e));
                                }
                                rizzdb_sql::ast::InsertValue::Default => {}
                            }
                        }
                    }
                }
                rizzdb_sql::ast::InsertSource::Select(s) => {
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
                if let rizzdb_sql::ast::ConflictAction::DoUpdate {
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
        // ast: parameter substitution copies the reference unread.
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
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(subst_expr(expr, params)?),
            target: target.clone(),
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
        // ast: parameter substitution copies the alias list unread.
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
    let val = eval_constant_expr(&bound)?;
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

pub(super) fn subst_select(select: &SelectStmt, params: &[Value]) -> Result<SelectStmt> {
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

/// Whether column `column` of table `table` is an object-identifier column of a system catalog
/// view.
pub(crate) fn catalog_oid_column(table: rizzdb_core::TableId, column: &str) -> bool {
    pg_catalog::CatalogView::is_view(table) && pg_catalog::is_catalog_oid_col(column)
}
