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
use rizzdb_sql::utility::Utility;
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
    stmt: Parsed,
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
    let stmt = match rizzdb_sql::parse_with_token_limit(sql, max_tokens) {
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
    let param_count = stmt.param_count();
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
        self.stmt.returns_rows()
    }

    /// Conservative lower-bound estimate of heap bytes retained by this parsed statement's AST
    /// (used by pgwire to account prepared statements and bound portals accurately against
    /// per-connection and `QueryMemoryPool` ceilings).
    pub fn estimated_ast_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.param_count.saturating_mul(24))
            .saturating_add(self.stmt.estimated_bytes())
    }

    /// Executes a prepared `SELECT` against `reader` with `params`.
    pub fn query(&self, reader: &impl Reader, params: &[Value]) -> Result<ResultSet> {
        #[cfg(feature = "testing")]
        let declared = agreement::described(reader, &self.stmt, params);
        self.check_params(params)?;
        if self.stmt.kind() != StatementKind::Query {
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
        describe::describe(&ReaderCatalog(&cat), &self.stmt, param_hints)
    }

    /// Whether this prepared statement is a `SELECT` query.
    pub fn is_select(&self) -> bool {
        self.stmt.kind() == StatementKind::Query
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
        if self.stmt.kind() != StatementKind::Query {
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
            self.stmt.utility(),
            Some(Utility::Checkpoint | Utility::CompactTable { .. })
        )
    }

    /// Whether this statement is a transactional DML statement (`INSERT`, `UPDATE`, `DELETE`, or
    /// `TRUNCATE`) that executes inside an MVCC transaction.
    pub fn is_dml(&self) -> bool {
        matches!(
            self.stmt.kind(),
            StatementKind::Insert | StatementKind::Update | StatementKind::Delete
        ) || matches!(self.stmt.utility(), Some(Utility::Truncate { .. }))
    }

    /// Whether this statement is a non-transactional catalog DDL statement executed at the engine
    /// catalog level (`CREATE`/`DROP`/`ALTER`), excluding transactional `TRUNCATE`.
    pub fn is_catalog_ddl(&self) -> bool {
        matches!(
            self.stmt.utility(),
            Some(
                Utility::CreateTable(_)
                    | Utility::CreateIndex(_)
                    | Utility::DropTable { .. }
                    | Utility::DropIndex { .. }
                    | Utility::AlterTable { .. }
            )
        )
    }

    /// Whether this statement is a DDL statement executed at the engine catalog level.
    pub fn is_ddl(&self) -> bool {
        self.is_catalog_ddl() || matches!(self.stmt.utility(), Some(Utility::Truncate { .. }))
    }

    /// Formats the PostgreSQL `CommandComplete` tag for this statement and its execution result.
    pub fn command_tag(&self, affected: Option<usize>) -> String {
        if let Some(u) = self.stmt.utility() {
            return match u {
                Utility::CreateTable(_) => "CREATE TABLE",
                Utility::CreateIndex(_) => "CREATE INDEX",
                Utility::DropTable { .. } => "DROP TABLE",
                Utility::DropIndex { .. } => "DROP INDEX",
                Utility::AlterTable { .. } => "ALTER TABLE",
                Utility::Truncate { .. } => "TRUNCATE TABLE",
                Utility::Checkpoint => "CHECKPOINT",
                Utility::CompactTable { .. } => "COMPACT TABLE",
            }
            .to_owned();
        }
        let n = affected.unwrap_or(0);
        match self.stmt.kind() {
            StatementKind::Query => format!("SELECT {n}"),
            StatementKind::Explain => "EXPLAIN".to_owned(),
            StatementKind::Insert => format!("INSERT 0 {n}"),
            StatementKind::Update => format!("UPDATE {n}"),
            StatementKind::Delete => format!("DELETE {n}"),
            StatementKind::Begin => "BEGIN".to_owned(),
            StatementKind::Commit => "COMMIT".to_owned(),
            StatementKind::Rollback | StatementKind::RollbackToSavepoint(_) => {
                "ROLLBACK".to_owned()
            }
            StatementKind::Savepoint(_) => "SAVEPOINT".to_owned(),
            StatementKind::ReleaseSavepoint(_) => "RELEASE".to_owned(),
            StatementKind::Utility => unreachable!("a utility statement has a Utility"),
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

/// Parses, binds, plans and executes a read-only SQL `SELECT` against `reader`.
pub fn execute_sql_query(reader: &impl Reader, sql: &str) -> Result<ResultSet> {
    let stmt = parse(sql)?;
    if stmt.kind() != StatementKind::Query {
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
    let stmt = parse(sql)?;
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
    let stmt = parse(sql)?;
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
    stmt: &Parsed,
    params: &[Value],
    analyze: bool,
) -> Result<String> {
    if !analyze {
        return routed::explain(reader, stmt, params);
    }
    // `EXPLAIN ANALYZE` runs the query and reports the plan of every select it ran (one per
    // subquery run once, in execution order) and what the run did.
    ANALYZE_PLANS.with(|p| *p.borrow_mut() = Some(Vec::new()));
    let (rs, profile) = rizzdb_core::profile::capture(|| {
        let text: std::sync::Arc<str> = std::sync::Arc::from(format!("EXPLAIN ANALYZE {stmt:?}"));
        routed::select(reader, None, &text, stmt, params)
    });
    let plans = ANALYZE_PLANS
        .with(|p| p.borrow_mut().take())
        .unwrap_or_default();
    let rows = rs?.row_count();
    Ok(format!("{}\nRows: {rows}\n{profile}", plans.join("\n")))
}

pub(crate) fn catalog_oid_column(table: rizzdb_core::TableId, column: &str) -> bool {
    pg_catalog::CatalogView::is_view(table) && pg_catalog::is_catalog_oid_col(column)
}
