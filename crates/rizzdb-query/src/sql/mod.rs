//! SQL frontend: lexer, recursive-descent parser, binder, and executor for
//! `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`,
//! `CREATE [UNIQUE] INDEX`, and `DROP INDEX`.

#[cfg(feature = "testing")]
mod agreement;
mod alter;
mod alter_index;
mod analyze;
mod comment;
mod constraints;
mod ddl;
mod enums;
mod expr_eval;
mod index_ddl;
mod prepare_eval;
mod routed;
mod write_template;

pub use constraints::{CatalogDefaultContext, CompiledTableConstraints, InsertFkValidator};
use ddl::{exec_stmt_in_txn, exec_stmt_on_engine};
pub use prepare_eval::{eval_execute_params, resolve_prepare_param_types};
mod catalog_funcs;
mod catalog_storage;
mod pg_catalog;
mod row_expr;

use rizzdb_core::FxMap;
use std::collections::BTreeMap;

use rizzdb_core::{
    CheckConstraint, ColumnId, DataType, Error, Result, TableDef, TableDefInput, Value,
};
pub(crate) use rizzdb_sql::describe;
use rizzdb_txn::{Engine, Txn};

use crate::ResultSet;
use crate::reader::{Reader, ReaderCatalog};

pub use rizzdb_exec::check_row_foreign_keys;
use rizzdb_sql::utility::Utility;
pub use rizzdb_sql::{Parsed, PreparedDescription, StatementKind, parse};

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
    /// Optional client-declared parameter types (from SQL `PREPARE` or Extended Query `Parse`),
    /// merged ahead of runtime value-inferred hints during binding and plan-cache keying.
    declared_param_types: Vec<Option<DataType>>,
    /// The plan of this statement, when a `SELECT`.
    routed: routed::Memo,
    routed_write: routed::WriteMemo,
}

/// Parses and validates a SQL statement for repeated parameterized execution.
pub fn prepare_sql(sql: &str) -> Result<PreparedSql> {
    prepare_sql_with(sql, &crate::Statement::new())
}

/// [`prepare_sql`] as `statement`: parsing charges its memory and polls its cancellation.
pub fn prepare_sql_with(sql: &str, statement: &crate::Statement) -> Result<PreparedSql> {
    use rizzdb_core::ctx::Resources;
    statement.check_cancel()?;
    let pool_max_tokens = statement
        .remaining_bytes()
        .map(|rem| (rem / 64).clamp(1_024, rizzdb_sql::Limit::Tokens.max()));
    let max_tokens = pool_max_tokens.unwrap_or(rizzdb_sql::Limit::Tokens.max());
    let stmt = match rizzdb_sql::parse_with_token_limit(sql, max_tokens) {
        Ok(s) => s,
        Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::TokenLimitExceeded,
            ref message,
        }) if pool_max_tokens.is_some_and(|cap| cap < rizzdb_sql::Limit::Tokens.max()) => {
            statement.reserve(max_tokens.saturating_mul(64).saturating_add(64))?;
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::TokenLimitExceeded,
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
        declared_param_types: Vec::new(),
        routed: routed::Memo::default(),
        routed_write: routed::WriteMemo::default(),
    };
    if statement.metered() {
        // Reserve AST + transient bind/plan working factor (`2x` AST estimate) against the pool.
        statement.reserve(prepared.estimated_ast_bytes().saturating_mul(2))?;
    }
    Ok(prepared)
}

impl PreparedSql {
    fn memos(&self) -> (&routed::Memo, &routed::WriteMemo) {
        (&self.routed, &self.routed_write)
    }

    /// Attaches declared parameter types (e.g. from SQL `PREPARE name (int, text) AS ...` or
    /// Extended Query `Parse` OIDs) so binding and plan caching preserve them even for `NULL` or
    /// untyped string arguments.
    #[must_use]
    pub fn with_declared_param_types(mut self, types: Vec<Option<DataType>>) -> Self {
        self.declared_param_types = types;
        self
    }

    /// Client-declared parameter types attached to this statement, if any.
    pub fn declared_param_types(&self) -> &[Option<DataType>] {
        &self.declared_param_types
    }

    /// Whether this statement is allowed as the body of SQL `PREPARE name AS <stmt>`
    /// (`SELECT`, `VALUES`, `INSERT`, `UPDATE`, `DELETE`, excluding utility/DDL and txn control).
    pub fn is_preparable_sql(&self) -> bool {
        self.stmt.utility().is_none()
            && matches!(
                self.stmt.kind(),
                StatementKind::Query
                    | StatementKind::Insert
                    | StatementKind::Update
                    | StatementKind::Delete
            )
    }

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
        let declared = agreement::described(reader, &self.stmt, params, &self.declared_param_types);
        self.check_params(params)?;
        if self.stmt.kind() != StatementKind::Query {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "PreparedSql::query accepts SELECT statements only".to_owned(),
            });
        }
        let rs = routed::select(
            reader,
            Some(&self.routed),
            &self.text,
            &self.stmt,
            params,
            &self.declared_param_types,
        )?;
        #[cfg(feature = "testing")]
        agreement::check(&declared, &self.stmt, None, &rs);
        Ok(rs)
    }

    /// Executes the prepared statement inside an existing transaction with `params`.
    pub fn execute_in_txn(&self, txn: &mut Txn<'_>, params: &[Value]) -> Result<SqlResult> {
        #[cfg(feature = "testing")]
        let declared =
            agreement::described_if_rows(&*txn, &self.stmt, params, &self.declared_param_types);
        self.check_params(params)?;
        let _entered = crate::budget::ensure(txn);
        let res = exec_stmt_in_txn(
            txn,
            &self.stmt,
            &self.text,
            Some(self.memos()),
            params,
            &self.declared_param_types,
        )?;
        #[cfg(feature = "testing")]
        if let SqlResult::Query(rs) = &res {
            agreement::check(&declared, &self.stmt, None, rs);
        }
        Ok(res)
    }

    /// Executes the prepared statement against `engine` with `params` (autocommit for DML).
    pub fn execute(&self, engine: &Engine, params: &[Value]) -> Result<SqlResult> {
        let statement = crate::QueryMemoryPool::from_manager(engine.memory_manager()).statement();
        self.execute_with(engine, params, &statement)
    }

    /// [`Self::execute`] as `statement` (ADR-0080): its memory account, cancellation and time.
    pub fn execute_with(
        &self,
        engine: &Engine,
        params: &[Value],
        statement: &std::sync::Arc<crate::Statement>,
    ) -> Result<SqlResult> {
        #[cfg(feature = "testing")]
        let declared = {
            let ro = engine.begin_read_only();
            let _g = statement.enter_in_txn(&ro);
            agreement::described_if_rows(&ro, &self.stmt, params, &self.declared_param_types)
        };
        self.check_params(params)?;
        statement.check_now()?;
        let res = exec_stmt_on_engine(
            engine,
            &self.stmt,
            &self.text,
            Some(self.memos()),
            params,
            &self.declared_param_types,
            statement,
        )?;
        statement.finish()?;
        #[cfg(feature = "testing")]
        if let SqlResult::Query(rs) = &res {
            agreement::check(&declared, &self.stmt, None, rs);
        }
        Ok(res)
    }

    /// Describes this prepared statement's parameter types and output columns against `reader`
    /// without executing it (used by PostgreSQL Extended Query `Describe`).
    pub fn describe(&self, reader: &impl Reader) -> Result<PreparedDescription> {
        self.describe_with_param_hints(reader, &self.declared_param_types)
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

    /// Whether this prepared statement is a `SELECT ... FOR UPDATE | FOR SHARE` query.
    pub fn is_locking_select(&self) -> bool {
        self.stmt.is_locking_select()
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "PreparedSql::stream_query accepts SELECT statements only".to_owned(),
            });
        }
        if self.is_locking_select()
            && (reader.statement().get().is_read_only()
                || reader.as_txn().is_some_and(|tx| {
                    tx.kind() == rizzdb_txn::TxnKind::ReadOnly || tx.is_sequence_read_only()
                }))
        {
            return Err(Error::ReadOnlyTransaction);
        }
        #[cfg(feature = "testing")]
        {
            let declared =
                agreement::described(reader, &self.stmt, params, &self.declared_param_types);
            let mut stream = agreement::Stream::new(&declared, &self.stmt);
            let mut sink = sink;
            routed::stream(
                reader,
                Some(&self.routed),
                &self.text,
                &self.stmt,
                params,
                &self.declared_param_types,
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
            &self.declared_param_types,
            sink,
        )
    }

    /// Whether this statement is an engine maintenance command (`CHECKPOINT` or `COMPACT`,
    /// docs/internals/storage-and-wal.md).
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
                    | Utility::CreateTableAs(_)
                    | Utility::CreateIndex(_)
                    | Utility::DropTable { .. }
                    | Utility::DropIndex { .. }
                    | Utility::AlterTable { .. }
                    | Utility::CreateView(_)
                    | Utility::DropView { .. }
                    | Utility::CreateSchema { .. }
                    | Utility::DropSchema { .. }
                    | Utility::CreateSequence(_)
                    | Utility::AlterSequence(_)
                    | Utility::DropSequence { .. }
                    | Utility::CreateTypeEnum { .. }
                    | Utility::AlterType { .. }
                    | Utility::DropType { .. }
                    | Utility::CommentOn { .. }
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
            if let Utility::CreateTableAs(_) = u {
                return match affected {
                    Some(n) => format!("SELECT {n}"),
                    None => "CREATE TABLE AS".to_owned(),
                };
            }
            return match u {
                Utility::CreateTable(_) => "CREATE TABLE",
                Utility::CreateTableAs(_) => unreachable!("handled above"),
                Utility::CreateIndex(_) => "CREATE INDEX",
                Utility::DropTable { .. } => "DROP TABLE",
                Utility::DropIndex { .. } => "DROP INDEX",
                Utility::AlterTable { .. } => "ALTER TABLE",
                Utility::CreateView(_) => "CREATE VIEW",
                Utility::DropView { .. } => "DROP VIEW",
                Utility::CreateSchema { .. } => "CREATE SCHEMA",
                Utility::DropSchema { .. } => "DROP SCHEMA",
                Utility::CreateSequence(_) => "CREATE SEQUENCE",
                Utility::AlterSequence(_) => "ALTER SEQUENCE",
                Utility::DropSequence { .. } => "DROP SEQUENCE",
                Utility::CreateTypeEnum { .. } => "CREATE TYPE",
                Utility::AlterType { .. } => "ALTER TYPE",
                Utility::DropType { .. } => "DROP TYPE",
                Utility::Truncate { .. } => "TRUNCATE TABLE",
                Utility::CommentOn { .. } => "COMMENT",
                Utility::Checkpoint => "CHECKPOINT",
                Utility::CompactTable { .. } => "COMPACT TABLE",
                Utility::Analyze { .. } => "ANALYZE",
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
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

/// `f` with the statement entered on `reader`'s transaction collecting the plans it runs
/// (a new unmetered one entered for the call when there is none), and what it collected.
fn capturing_plans<T>(
    reader: &impl Reader,
    f: impl FnOnce() -> T,
) -> Result<(T, crate::budget::PlanCapture)> {
    let txn = routed::txn_of(reader)?;
    let _entered = crate::budget::ensure(txn);
    let res = txn.statement();
    let Some(statement) = crate::Statement::of(&res) else {
        // Another layer's resources report no plans.
        return Ok((f(), crate::budget::PlanCapture::default()));
    };
    statement.start_capture();
    let out = f();
    Ok((out, statement.take_capture()))
}

/// Parses, binds, plans and executes a read-only SQL `SELECT` against `reader`.
pub fn execute_sql_query(reader: &impl Reader, sql: &str) -> Result<ResultSet> {
    let stmt = parse(sql)?;
    if stmt.kind() != StatementKind::Query {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "execute_sql_query accepts SELECT statements only".to_owned(),
        });
    }
    #[cfg(feature = "testing")]
    let declared = agreement::described(reader, &stmt, &[], &[]);
    let rs = routed::select(reader, None, &std::sync::Arc::from(sql), &stmt, &[], &[])?;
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
    let (rs, capture) = capturing_plans(reader, || execute_sql_query(reader, sql))?;
    let rs = rs?;
    let plan = if capture.line.is_empty() {
        "logical".to_owned()
    } else {
        capture.line
    };
    let stats = SqlQueryStats {
        plan,
        rows_fetched: usize::try_from(capture.rows_fetched).unwrap_or(usize::MAX),
        ordered_entries_asked: 0,
        rows_out: rs.row_count(),
    };
    Ok((rs, stats))
}

/// Executes a `SELECT`, `EXPLAIN`, `INSERT`, `UPDATE`, or `DELETE` inside an existing transaction.
pub fn execute_sql_in_txn(txn: &mut Txn<'_>, sql: &str) -> Result<SqlResult> {
    let stmt = parse(sql)?;
    #[cfg(feature = "testing")]
    let declared = agreement::described_if_rows(&*txn, &stmt, &[], &[]);
    let res = exec_stmt_in_txn(txn, &stmt, &std::sync::Arc::from(sql), None, &[], &[])?;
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
    let statement = crate::QueryMemoryPool::from_manager(engine.memory_manager()).statement();
    execute_sql_with(engine, sql, &statement)
}

/// [`execute_sql`] as `statement` (ADR-0080): its memory account, cancellation and time.
pub fn execute_sql_with(
    engine: &Engine,
    sql: &str,
    statement: &std::sync::Arc<crate::Statement>,
) -> Result<SqlResult> {
    let prepared = prepare_sql_with(sql, statement)?;
    let stmt = &prepared.stmt;
    #[cfg(feature = "testing")]
    let declared = {
        let ro = engine.begin_read_only();
        let _g = statement.enter_in_txn(&ro);
        agreement::described_if_rows(&ro, stmt, &[], &[])
    };
    statement.check_now()?;
    let res = exec_stmt_on_engine(engine, stmt, &prepared.text, None, &[], &[], statement)?;
    statement.finish()?;
    #[cfg(feature = "testing")]
    if let SqlResult::Query(rs) = &res {
        agreement::check(&declared, stmt, Some(sql), rs);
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
    declared: &[Option<DataType>],
    analyze: bool,
) -> Result<String> {
    if !analyze {
        return routed::explain(reader, stmt, params, declared);
    }
    // `EXPLAIN ANALYZE` runs the query and reports the plan of every select it ran (one per
    // subquery run once, in execution order) and what the run did.
    let text: std::sync::Arc<str> = std::sync::Arc::from(format!("EXPLAIN ANALYZE {stmt:?}"));
    let alloc_stats = rizzdb_core::QueryAllocStats::new();
    let ((rs, profile, tracked_peak), capture) = capturing_plans(reader, || {
        let (rs, profile) = {
            let _alloc_scope =
                rizzdb_core::QueryAllocScope::enter(std::sync::Arc::clone(&alloc_stats));
            rizzdb_core::profile::capture(|| {
                routed::select(reader, None, &text, stmt, params, declared)
            })
        };
        let tracked_peak = routed::txn_of(reader)
            .ok()
            .and_then(|txn| {
                let res = txn.statement();
                crate::Statement::of(&res).map(crate::Statement::peak_charged)
            })
            .unwrap_or(0);
        (rs, profile, tracked_peak)
    })?;
    let plans = capture.plans;
    let rows = rs?.row_count();
    let alloc = alloc_stats.snapshot();
    let mut out = format!("{}\nRows: {rows}\n{profile}", plans.join("\n"));
    if alloc.alloc_count > 0 {
        use std::fmt::Write as _;
        let _ = write!(
            out,
            "\nAllocator: alloc_bytes={} alloc_count={} peak_live_bytes={} tracked_peak_bytes={}",
            alloc.alloc_bytes, alloc.alloc_count, alloc.peak_live_bytes, tracked_peak
        );
    }
    Ok(out)
}
