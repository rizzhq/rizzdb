//! Interactive Demo E-shop communicating with `rizzdb-server` over the PostgreSQL wire protocol
//! (`pgwire`), plus deterministic dataset seeding (`seed`).
//!
//! Dogfoods RizzDB across OLTP (transactional checkout, order lifecycle, inventory), faceted
//! catalog search + BM25 full-text search, SQL analytics, and observability.

pub mod facets;
pub mod http_server;
pub mod otel_pg;
pub mod pg_pool;
pub mod pg_shop;
pub mod seed;
