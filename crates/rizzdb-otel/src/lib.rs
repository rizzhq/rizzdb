//! Self-contained OpenTelemetry observability backend and Monitoring UI powered by RizzDB.
//!
//! Ingests standard OTLP/HTTP JSON (`POST /v1/traces`, `POST /v1/logs`, `POST /v1/metrics`) into
//! column-primary RizzDB tables with time-ordered, trace-id, bitmap, and full-text indexes,
//! supports TTL retention cleanup, and serves an interactive Cloud Monitoring / Cloud Trace-style
//! web UI and JSON query API.

pub mod http;
pub mod schema;
pub mod store;
pub mod system;

pub use http::{OtelHttpServer, dispatch_otel_request};
pub use store::{
    IngestReport, LogFilter, OtelConfig, OtelStore, RetentionReport, TraceFilter, now_unix_ns,
};
pub use system::{SystemCollector, SystemHistoryPoint, SystemSnapshot};
