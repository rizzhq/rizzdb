//! Query core for RizzDB: rule-based access-path selection over the table's
//! store (row or column-primary) and its secondary indexes, batch operators and plan printing.
//!
//! An engine on the simulated file system (`SimVfs`, in memory): create a table, commit rows,
//! query, close (dropping the engine is the close), reopen and query again.
//!
//! ```
//! use std::sync::Arc;
//!
//! use rizzdb_query::{Query, col, lit, sum};
//! use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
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
//!     name: "items".to_owned(),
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
//! let q = Query::table("items")
//!     .filter(col("category").eq(lit("books")))
//!     .group_by(["category"])
//!     .agg(sum("value"));
//! let expected = vec![vec![Value::text("books"), Value::Int64(15)]];
//! assert_eq!(rizzdb_query::execute(&engine.begin_read_only(), &q)?.to_rows(), expected);
//! println!("{}", rizzdb_query::explain(&engine.begin_read_only(), &q)?);
//!
//! drop(engine);
//! let engine = Engine::open(vfs, EngineConfig::default())?;
//! assert_eq!(rizzdb_query::execute(&engine.begin_read_only(), &q)?.to_rows(), expected);
//! # Ok(())
//! # }
//! ```

use rizzdb_exec::aggregator as aggregate;
#[cfg(test)]
mod exec_kernel_tests;
use rizzdb_core::ast;
mod budget;
pub mod coop;
pub use rizzdb_exec::cost;
mod exec;
mod facets;
mod kernels;
mod logical_exec;
mod operators;
mod plan;
mod reader;
mod rewrite;
pub mod sql;

use rizzdb_sql::logical;

pub use budget::{
    CancelToken, ExecCtx, ExecCtxGuard, MemoryReservation, QueryMemoryPool,
    estimate_result_set_bytes, with_query_control, with_query_control_hook,
};
pub use coop::{EnsureCooperative, EvaluationType, PhysicalNode, PlanProperties, SchedulingType};
pub use exec::{
    Trace, execute, execute_traced, execute_with_ctx, run, run_falling_back, run_with_ctx,
};
pub use facets::{
    FacetBy, FacetPath, FacetQuery, FacetRows, JsonFacetRange, explain_facets, facet_rows,
    facet_rows_after, facets,
};
pub use logical_exec::execute_logical;
pub use plan::{
    BitmapCond, ExtremeSource, MAX_POINT_KEYS, Plan, Scan, plan, plan_logical, verify_plan,
};
pub use reader::{Batches, Reader};
pub use rewrite::{optimize, simplify_expr};
pub use rizzdb_core::ast::{
    AccessPath, Agg, AggFunc, BoundAgg, BoundExpr, BoundQuery, CmpOp, Expr, InList, Order, Query,
    ResultSet, RowView, Rows, avg, col, count, count_star, lit, max, min, sum,
};
#[doc(hidden)]
#[cfg(feature = "testing")]
pub use rizzdb_exec::kernels::{group_key_values, kernel_rows};
pub use rizzdb_sql::{JoinKind, LogicalPlan, Schema};
pub use sql::{
    CompiledTableConstraints, InsertFkValidator, Parsed, PreparedDescription, PreparedSql,
    SqlQueryStats, SqlResult, StatementKind, StreamItem, check_row_foreign_keys, execute_sql,
    execute_sql_in_txn, execute_sql_query, execute_sql_query_with_stats, parse, prepare_sql,
    with_statement_clock,
};

/// The plan a query would run with (the `EXPLAIN` form is its `Display`).
pub fn explain(reader: &impl Reader, query: &Query) -> rizzdb_core::Result<Plan> {
    plan(reader, query)
}

/// Lowers a builder [`Query`] into an unoptimized [`LogicalPlan`].
pub fn logical_plan(reader: &impl Reader, query: &Query) -> rizzdb_core::Result<LogicalPlan> {
    rizzdb_sql::logical_plan(&reader::ReaderCatalog(reader), query)
}

/// Optimized logical plan tree formatted as a multi-line `EXPLAIN (LOGICAL)` string.
pub fn explain_logical(reader: &impl Reader, query: &Query) -> rizzdb_core::Result<String> {
    let opt = rewrite::optimize(logical_plan(reader, query)?);
    crate::budget::check_cancel()?;
    Ok(opt.to_string())
}
