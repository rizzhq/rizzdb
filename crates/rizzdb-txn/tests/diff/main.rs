//! Consolidated `diff` integration test binary.
mod column_tables;
mod columnar;
#[path = "../common/mod.rs"]
mod common;
mod conflicts;
mod differential;
mod engine;
mod facet_cross_check;
mod facet_positions;
mod facets;
mod index_differential;
mod lsm_campaign;
mod ordered_indexes;
mod schema_evolution;
mod stress;
