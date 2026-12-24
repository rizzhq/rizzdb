//! Reference MVCC model for RizzDB.
//!
//! The model is the oracle that later phases compare the engine against. It is single-threaded
//! and naive on purpose: it keeps every version forever, and the row version chains are its only
//! source of truth. Its semantics are normative; see `docs/records/archive/phases/phase-0-foundations.md`.

// Test infrastructure: a panic here is an assertion failure, not an engine bug.
#![allow(clippy::unwrap_used)]

pub mod history;
mod model;
pub mod query;

pub use rizzdb_seed as seed;

pub use model::{Model, ModelTxn};
pub use rizzdb_core::TableDefInput;
pub use rizzdb_core::ast::{
    Agg, AggFunc, BoundAgg, BoundExpr, BoundQuery, CmpOp, Expr, Order, Query, avg, col, count,
    count_star, lit, max, min, sum,
};
