//! Query core for RizzDB: rule-based access-path selection over the table's
//! store (row or column-primary) and its secondary indexes, batch operators and plan printing.
//!
//! An engine on the simulated file system (`SimVfs`, in memory): create a table, commit rows,
//! query, close (dropping the engine is the close), reopen and query again.
//!
//! ```
//! use std::sync::Arc;
//!
//! use rizzdb_core::{ColumnDef, ColumnId, DataType, ObjectName, Row, TableDefInput, Value};
//! use rizzdb_log::SimVfs;
//! use rizzdb_txn::{Engine, EngineConfig};
//!
//! # fn main() -> rizzdb_core::Result<()> {
//! let vfs = Arc::new(SimVfs::new(1));
//! let column = |name: &str, data_type| ColumnDef {
//!     name: name.to_owned(),
//!     data_type,
//!     nullable: false,
//! };
//! let engine = Engine::create(vfs.clone(), EngineConfig::default())?;
//! let (items, _) = engine.create_table(TableDefInput {
//!     name: ObjectName::in_public("items"),
//!     columns: vec![
//!         column("id", DataType::Int64),
//!         column("category", DataType::Text),
//!         column("value", DataType::Int64),
//!     ],
//!     primary_key: vec![ColumnId::ZERO],
//! })?;
//! let mut txn = engine.begin();
//! for (id, category, value) in [(1, "books", 10), (2, "books", 5), (3, "music", 7)] {
//!     txn.insert(
//!         items,
//!         Row::new(vec![Value::Int64(id), Value::text(category), Value::Int64(value)]),
//!     )?;
//! }
//! txn.commit()?;
//!
//! let q = "SELECT category, sum(value) FROM items WHERE category = 'books' GROUP BY category";
//! let expected = vec![vec![Value::text("books"), Value::Int64(15)]];
//! let rows = |engine: &Engine| rizzdb_query::execute_sql_query(&engine.begin_read_only(), q);
//! assert_eq!(rows(&engine)?.to_rows(), expected);
//!
//! drop(engine);
//! let engine = Engine::open(vfs, EngineConfig::default())?;
//! assert_eq!(rows(&engine)?.to_rows(), expected);
//! # Ok(())
//! # }
//! ```

use rizzdb_core::ast;
mod budget;
pub use rizzdb_exec::cache::BindEnvKey;
pub use rizzdb_exec::cost;
mod guc_sql;
mod reader;
mod session;
pub mod sql;
#[cfg(kani)]
mod verify_kani;

pub use budget::{
    DisconnectCheck, MemoryReservation, QueryMemoryPool, SessionSeqState, Statement,
    estimate_result_set_bytes, parse_search_path,
};
pub use guc_sql::{
    DiscardKind, GucSqlCommand, check_maintenance_allowed, parse_guc_sql_command,
    validate_transaction_modes,
};
pub use reader::{Batches, Reader};
pub use rizzdb_core::ast::{
    AccessPath, Agg, AggFunc, BoundAgg, BoundExpr, BoundQuery, CmpOp, Expr, InList, Order, Query,
    ResultSet, RowView, Rows, avg, col, count, count_star, lit, max, min, sum,
};
#[doc(hidden)]
#[cfg(feature = "testing")]
pub use rizzdb_exec::kernels::{group_key_values, kernel_rows};
pub use rizzdb_sql::scanner::{
    peek_leading_sql_keyword, scan_parenthesized_sql, split_single_sql_statement,
    split_sql_statements, strip_leading_sql_comments, strip_sql_comments,
};
pub use rizzdb_sql::{
    ExecuteArg, ParsedExecute, ParsedPrepare, SqlTypeName, parse_execute_command,
    parse_prepare_command, quote_qualified_ident, quote_qualified_ident_if_needed, quote_sql_ident,
    quote_sql_ident_if_needed,
};
pub use session::{
    BeginOutcome, CommitOutcome, GucAction, GucValues, MAX_GUC_VALUE_BYTES, MAX_LOCK_WAIT_RETRIES,
    MAX_SAVEPOINT_NAME_BYTES, MAX_SAVEPOINTS_PER_TXN, SessionGucs, SqlSession, TxnBlockState,
};
pub use sql::{
    CatalogDefaultContext, CompiledTableConstraints, InsertFkValidator, Parsed,
    PreparedDescription, PreparedSql, SqlQueryStats, SqlResult, StatementKind, StreamItem,
    check_row_foreign_keys, eval_execute_params, execute_sql, execute_sql_in_txn,
    execute_sql_query, execute_sql_query_with_stats, execute_sql_with, parse, prepare_sql,
    prepare_sql_with, resolve_prepare_param_types,
};
