//! Column-primary RizzDB schema and secondary indexes for OpenTelemetry spans, logs, and metrics.

use rizzdb::{Database, Result};

/// Creates the column-primary `otel_spans`, `otel_logs`, and `otel_metrics` tables and their
/// secondary indexes idempotently using `CREATE TABLE/INDEX IF NOT EXISTS`.
///
/// # Errors
///
/// Returns any underlying DDL error from RizzDB.
pub fn ensure_schema(db: &Database) -> Result<()> {
    let statements = [
        "CREATE TABLE IF NOT EXISTS otel_spans (
            id INT PRIMARY KEY,
            trace_id TEXT NOT NULL,
            span_id TEXT NOT NULL,
            parent_span_id TEXT NOT NULL,
            service TEXT NOT NULL,
            name TEXT NOT NULL,
            kind INT NOT NULL,
            start_ns INT NOT NULL,
            end_ns INT NOT NULL,
            duration_us INT NOT NULL,
            status_code INT NOT NULL,
            http_method TEXT NOT NULL,
            http_route TEXT NOT NULL,
            http_status INT NOT NULL,
            db_statement TEXT NOT NULL,
            db_plan TEXT NOT NULL,
            attributes_json TEXT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS otel_logs (
            id INT PRIMARY KEY,
            timestamp_ns INT NOT NULL,
            service TEXT NOT NULL,
            severity_num INT NOT NULL,
            severity_text TEXT NOT NULL,
            trace_id TEXT NOT NULL,
            span_id TEXT NOT NULL,
            body TEXT NOT NULL,
            attributes_json TEXT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE TABLE IF NOT EXISTS otel_metrics (
            id INT PRIMARY KEY,
            timestamp_ns INT NOT NULL,
            service TEXT NOT NULL,
            name TEXT NOT NULL,
            metric_type TEXT NOT NULL,
            unit TEXT NOT NULL,
            value_f64 FLOAT NOT NULL,
            count INT NOT NULL,
            attributes_json TEXT NOT NULL
        ) WITH (storage = 'column')",
        "CREATE INDEX IF NOT EXISTS idx_otel_spans_time ON otel_spans USING ORDERED (start_ns, id)",
        "CREATE INDEX IF NOT EXISTS idx_otel_spans_trace ON otel_spans USING ORDERED (trace_id, start_ns, id)",
        "CREATE INDEX IF NOT EXISTS idx_otel_spans_svc ON otel_spans USING BITMAP (service, status_code, http_status)",
        "CREATE INDEX IF NOT EXISTS idx_otel_logs_time ON otel_logs USING ORDERED (timestamp_ns, id)",
        "CREATE INDEX IF NOT EXISTS idx_otel_logs_trace ON otel_logs USING ORDERED (trace_id, timestamp_ns, id)",
        "CREATE INDEX IF NOT EXISTS idx_otel_logs_svc_sev ON otel_logs USING BITMAP (service, severity_text)",
        "CREATE FULLTEXT INDEX IF NOT EXISTS idx_otel_logs_fts ON otel_logs (body, service, attributes_json)",
        "CREATE INDEX IF NOT EXISTS idx_otel_metrics_name_time ON otel_metrics USING ORDERED (name, timestamp_ns, id)",
        "CREATE INDEX IF NOT EXISTS idx_otel_metrics_time ON otel_metrics USING ORDERED (timestamp_ns, id)",
        "CREATE INDEX IF NOT EXISTS idx_otel_metrics_svc_name ON otel_metrics USING BITMAP (service, name)",
    ];
    for ddl in statements {
        db.execute(ddl)?;
    }
    Ok(())
}
