//! SQL frontend: lexer, recursive-descent parser, binder, and executor for
//! `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`,
//! `CREATE [UNIQUE] INDEX`, and `DROP INDEX`.

#[cfg(feature = "testing")]
mod agreement;
mod ddl;
mod dml;
mod expr_eval;
pub(crate) use expr_eval::current_stmt_utc_micros as stmt_utc_micros;
mod routed;
mod write_template;

use ddl::{exec_stmt_in_txn, exec_stmt_on_engine};
pub use dml::{CompiledTableConstraints, InsertFkValidator};
mod catalog_funcs;
mod catalog_storage;
mod fk;
mod pg_catalog;
mod row_expr;

use std::collections::{BTreeMap, HashMap};

use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnId, DataType, Error, ForeignKeyConstraint, Result, Row,
    TableConstraints, TableDef, TableDefInput, Value,
};
pub(crate) use rizzdb_sql::describe;
use rizzdb_txn::{Engine, Txn};

use crate::ResultSet;
use crate::reader::{Reader, ReaderCatalog};

pub use fk::check_row_foreign_keys;
pub(crate) use rizzdb_sql::ast::{
    AlterTableOp, ConflictAction, InsertSource, InsertValue, OnConflictClause, OrderItem,
    OrderTarget, SelectItem, SelectStmt, SqlExpr, SqlUpdateExpr, Statement, TableRef, parse_sql,
    parse_sql_expr,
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
/// without re-lexing or re-parsing; it keeps its last plan.
#[derive(Clone, Debug)]
pub struct PreparedSql {
    /// The statement's text, the plan cache's key.
    text: std::sync::Arc<str>,
    stmt: Statement,
    param_count: usize,
    /// The plan of this statement, when a `SELECT`.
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
    let prepared = PreparedSql {
        text: std::sync::Arc::from(sql),
        stmt,
        param_count,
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
        self.check_params(params)?;
        if !matches!(self.stmt, Statement::Select(_)) {
            return Err(Error::InvalidQuery {
                message: "PreparedSql::query accepts SELECT statements only".to_owned(),
            });
        }
        let rs = routed::select(reader, Some(&self.routed), &self.text, &self.stmt, params)?;
        #[cfg(feature = "testing")]
        agreement::check(&declared, &self.stmt, None, &rs);
        Ok(rs)
    }

    /// Executes the prepared statement inside an existing transaction with `params`.
    pub fn execute_in_txn(&self, txn: &mut Txn<'_>, params: &[Value]) -> Result<SqlResult> {
        #[cfg(feature = "testing")]
        let declared = agreement::described_if_rows(&*txn, &self.stmt, params);
        self.check_params(params)?;
        let res = self
            .routed_write
            .enter(|| exec_stmt_in_txn(txn, &self.stmt, &self.text, Some(&self.routed), params))?;
        #[cfg(feature = "testing")]
        if let SqlResult::Query(rs) = &res {
            agreement::check(&declared, &self.stmt, None, rs);
        }
        Ok(res)
    }

    /// Executes the prepared statement against `engine` with `params` (autocommit for DML).
    pub fn execute(&self, engine: &Engine, params: &[Value]) -> Result<SqlResult> {
        #[cfg(feature = "testing")]
        let declared = agreement::described_if_rows(&engine.begin_read_only(), &self.stmt, params);
        self.check_params(params)?;
        let res = self.routed_write.enter(|| {
            exec_stmt_on_engine(engine, &self.stmt, &self.text, Some(&self.routed), params)
        })?;
        #[cfg(feature = "testing")]
        if let SqlResult::Query(rs) = &res {
            agreement::check(&declared, &self.stmt, None, rs);
        }
        Ok(res)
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
    /// metadata via [`StreamItem::Columns`] followed by [`StreamItem::Batch`] chunks as the
    /// plan produces them.
    ///
    /// Returns the total number of rows emitted across all batches.
    pub fn stream_query(
        &self,
        reader: &impl Reader,
        params: &[Value],
        sink: impl FnMut(StreamItem<'_>) -> Result<()>,
    ) -> Result<usize> {
        self.check_params(params)?;
        if !matches!(self.stmt, Statement::Select(_)) {
            return Err(Error::InvalidQuery {
                message: "PreparedSql::stream_query accepts SELECT statements only".to_owned(),
            });
        }
        #[cfg(feature = "testing")]
        {
            let declared = agreement::described(reader, &self.stmt, params);
            let mut stream = agreement::Stream::new(&declared, &self.stmt);
            let mut sink = sink;
            routed::stream(
                reader,
                Some(&self.routed),
                &self.text,
                &self.stmt,
                params,
                |item| {
                    stream.item(&item);
                    sink(item)
                },
            )
        }
        #[cfg(not(feature = "testing"))]
        routed::stream(
            reader,
            Some(&self.routed),
            &self.text,
            &self.stmt,
            params,
            sink,
        )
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

/// Parses, binds, plans and executes a read-only SQL `SELECT` against `reader`.
pub fn execute_sql_query(reader: &impl Reader, sql: &str) -> Result<ResultSet> {
    let stmt = parse_sql(sql)?;
    if !matches!(stmt, Statement::Select(_)) {
        return Err(Error::InvalidQuery {
            message: "execute_sql_query accepts SELECT statements only".to_owned(),
        });
    }
    #[cfg(feature = "testing")]
    let declared = agreement::described(reader, &stmt, &[]);
    let rs = routed::select(reader, None, &std::sync::Arc::from(sql), &stmt, &[])?;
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
    let res = exec_stmt_in_txn(txn, &stmt, &std::sync::Arc::from(sql), None, &[])?;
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
    let res = exec_stmt_on_engine(engine, &stmt, &std::sync::Arc::from(sql), None, &[])?;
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

fn exec_explain(
    reader: &impl Reader,
    select: &SelectStmt,
    params: &[Value],
    analyze: bool,
) -> Result<String> {
    let stmt = Statement::Select(select.clone());
    if !analyze {
        return routed::explain(reader, &stmt, params);
    }
    // `EXPLAIN ANALYZE` runs the query and reports the plan of every select it ran (one per
    // subquery run once, in execution order) and what the run did.
    ANALYZE_PLANS.with(|p| *p.borrow_mut() = Some(Vec::new()));
    let (rs, profile) = rizzdb_core::profile::capture(|| {
        let text: std::sync::Arc<str> = std::sync::Arc::from(format!("EXPLAIN ANALYZE {stmt:?}"));
        routed::select(reader, None, &text, &stmt, params)
    });
    let plans = ANALYZE_PLANS
        .with(|p| p.borrow_mut().take())
        .unwrap_or_default();
    let rows = rs?.row_count();
    Ok(format!("{}\nRows: {rows}\n{profile}", plans.join("\n")))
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

/// Whether column `column` of table `table` is an object-identifier column of a system catalog
/// view.
pub(crate) fn catalog_oid_column(table: rizzdb_core::TableId, column: &str) -> bool {
    pg_catalog::CatalogView::is_view(table) && pg_catalog::is_catalog_oid_col(column)
}
