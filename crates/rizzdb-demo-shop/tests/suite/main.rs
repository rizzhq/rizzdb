//! Consolidated `suite` integration test binary.
use std::sync::Arc;

use rizzdb::{Database, DatabaseConfig, Durability};
use rizzdb_demo_shop::seed::QUERY_MEMORY_LIMIT;
use rizzdb_events::EventStore;

mod admin_lifecycle;
mod http_api;
mod otel_monitoring;

/// Ephemeral in-memory equivalent of `seed::open_or_create` for HTTP/admin functional suites that
/// do not inspect on-disk files (real `StdVfs` + `ReadAheadVfs` and disk stats stay covered by
/// `otel_monitoring` and `seed::tests::seed_small_and_reopen_idempotent`).
pub(crate) fn open_in_memory() -> (Database, Arc<EventStore>) {
    let mut cfg = DatabaseConfig::embedded();
    cfg.memory_budget = Some(128 * 1024 * 1024);
    cfg.row_cache_bytes = Some(8 * 1024 * 1024);
    cfg.query_memory_limit = Some(QUERY_MEMORY_LIMIT);
    let db = Database::in_memory_with(cfg).expect("in_memory_with");
    let events = Arc::new(
        EventStore::open(db.engine_arc(), "events")
            .expect("events")
            .with_durability(Durability::Async),
    );
    (db, events)
}
