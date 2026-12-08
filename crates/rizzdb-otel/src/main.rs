//! Standalone `rizzdb-otel` CLI server: OTLP/HTTP JSON ingest + GCP Monitoring-style Web UI.

use std::path::PathBuf;
use std::sync::Arc;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_otel::http::default_assets_dir;
use rizzdb_otel::{OtelConfig, OtelHttpServer, OtelStore};

// Standalone CLI entry point sits outside deterministic simulation (ADR-0011).
#[allow(clippy::disallowed_methods)]
fn main() {
    let mut listen = String::from("127.0.0.1:4318");
    let mut data_dir = PathBuf::from("rizzdb-otel.db");
    let mut retention_secs = 24 * 3600_u64;
    let mut assets_dir = default_assets_dir();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => listen = args.next().expect("missing --listen value"),
            "--data" => data_dir = PathBuf::from(args.next().expect("missing --data value")),
            "--retention-secs" => {
                retention_secs = args
                    .next()
                    .expect("missing --retention-secs value")
                    .parse()
                    .expect("invalid --retention-secs");
            }
            "--assets-dir" => {
                assets_dir = PathBuf::from(args.next().expect("missing --assets-dir value"));
            }
            "-h" | "--help" => {
                println!(
                    "Usage: rizzdb-otel [--listen 127.0.0.1:4318] [--data DIR] [--retention-secs 86400] [--assets-dir DIR]"
                );
                return;
            }
            other => panic!("unknown argument {other:?}"),
        }
    }

    std::fs::create_dir_all(&data_dir).expect("create --data dir");
    let db = Arc::new(
        Database::open_or_create(&data_dir, DatabaseConfig::default())
            .expect("open_or_create OTel database"),
    );
    let store = Arc::new(
        OtelStore::new(
            db,
            OtelConfig {
                retention_secs,
                data_dir: Some(data_dir),
                ..OtelConfig::default()
            },
        )
        .expect("initialize OtelStore"),
    );
    let srv =
        OtelHttpServer::bind_with_assets(&listen, store, assets_dir).expect("bind OtelHttpServer");
    println!(
        "rizzdb-otel listening on http://{} (OTLP: /v1/traces, /v1/logs, /v1/metrics | UI: /)",
        srv.local_addr()
    );
    loop {
        std::thread::park();
    }
}
