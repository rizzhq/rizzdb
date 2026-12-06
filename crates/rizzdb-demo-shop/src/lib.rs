//! Interactive Demo E-shop powered by embedded [`rizzdb`] and [`rizzdb::events`].
//!
//! Dogfoods RizzDB across OLTP (faceted catalog, transactional checkout), OLAP (SQL revenue and
//! category analytics), and behavioral funnel/cohort analytics (`EventStore`).

pub mod admin;
pub mod facets;
pub mod http;
pub mod otel;
pub mod prefetch;
pub mod readahead;
pub mod seed;
pub mod shop;
