//! Query core for NexDB (Phase 6 spec): rule-based access-path selection over the table's
//! store (row or column-primary) and its secondary indexes, batch operators and plan printing.
//!
//! An engine on the simulated file system (`SimVfs`, in memory): create a table, commit rows,
//! query, close (dropping the engine is the close), reopen and query again.
//!
//! ```
//! use std::sync::Arc;
//!
//! use nexdb_core::query::{Query, col, lit, sum};
//! use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
//! use nexdb_log::SimVfs;
//! use nexdb_txn::{Engine, EngineConfig};
//!
//! # fn main() -> nexdb_core::Result<()> {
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
//! assert_eq!(nexdb_query::execute(&engine.begin_read_only(), &q)?.to_rows(), expected);
//! println!("{}", nexdb_query::explain(&engine.begin_read_only(), &q)?);
//!
//! drop(engine);
//! let engine = Engine::open(vfs, EngineConfig::default())?;
//! assert_eq!(nexdb_query::execute(&engine.begin_read_only(), &q)?.to_rows(), expected);
//! # Ok(())
//! # }
//! ```

use nexdb_core::query::Query;

mod exec;
mod facets;
mod kernels;
mod plan;
mod reader;

pub use exec::{Trace, execute, execute_traced, run};
pub use facets::{FacetBy, FacetPath, FacetQuery, explain_facets, facets};
#[doc(hidden)]
#[cfg(feature = "testing")]
pub use kernels::{group_key_values, kernel_rows};
pub use plan::{BITMAP_MAX_FRACTION_COLUMN, BITMAP_MAX_FRACTION_ROW, BitmapCond, Plan, Scan, plan};
pub use reader::{Batches, Reader};

/// The plan a query would run with (the `EXPLAIN` form is its `Display`).
pub fn explain(reader: &impl Reader, query: &Query) -> nexdb_core::Result<Plan> {
    plan(reader, query)
}
