//! Consolidated `diff` integration test binary.
mod bitmap_planner;
#[path = "../../../rizzdb-txn/tests/common/mod.rs"]
mod common;
mod differential;
mod facet_bands;
mod facet_paths;
mod query;
mod slt_corpus;
mod sql_oracle;
