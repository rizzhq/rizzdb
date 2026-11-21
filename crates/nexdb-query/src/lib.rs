//! Query core for NexDB (Phase 6 spec): rule-based access-path selection over the table's
//! store (row or column-primary) and its secondary indexes, batch operators and plan printing.
//!
//! ```ignore
//! let q = Query::table("items").filter(col("category").eq(lit("books")))
//!     .group_by(["category"]).agg(sum("value"));
//! let result = nexdb_query::execute(&txn, &q)?;
//! println!("{}", nexdb_query::explain(&txn, &q)?);
//! ```

mod exec;
mod facets;
mod kernels;
mod plan;
mod reader;

pub use exec::{Trace, execute, execute_traced, run};
pub use facets::{FacetBy, FacetPath, FacetQuery, explain_facets, facets};
#[doc(hidden)]
pub use kernels::{group_key_values, kernel_rows};
pub use plan::{BITMAP_MAX_FRACTION_COLUMN, BITMAP_MAX_FRACTION_ROW, BitmapCond, Plan, Scan, plan};
pub use reader::{Batches, Reader};

/// The plan a query would run with (the `EXPLAIN` form is its `Display`).
pub fn explain(reader: &impl Reader, query: &nexdb_core::query::Query) -> nexdb_core::Result<Plan> {
    plan(reader, query)
}
