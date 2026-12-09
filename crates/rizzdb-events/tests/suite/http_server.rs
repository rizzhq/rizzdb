//! End-to-end HTTP/1.1 keep-alive integration tests for `rizzdb-events`.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use rizzdb_events::EventStore;
use rizzdb_events::http::EventHttpServer;
use rizzdb_log::StdVfs;
use rizzdb_txn::{Engine, EngineConfig, Maintenance, RowStorage};
use serde_json::{Value, json};

fn http_req(
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let body_str = body.map(Value::to_string).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body_str}",
        body_str.len()
    );
    writer.write_all(req.as_bytes()).unwrap();
    writer.flush().unwrap();

    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut content_len = 0usize;
    loop {
        let mut hdr = String::new();
        reader.read_line(&mut hdr).unwrap();
        let trimmed = hdr.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap();
        }
    }
    let mut resp_body = vec![0u8; content_len];
    reader.read_exact(&mut resp_body).unwrap();
    let parsed: Value = serde_json::from_slice(&resp_body).unwrap();
    (status, parsed)
}

#[test]
fn http_keep_alive_event_store_and_cohort_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(dir.path()).unwrap());
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Arc::new(Engine::create(vfs, cfg).unwrap());
    let store = Arc::new(EventStore::open(Arc::clone(&engine), "events").unwrap());
    let srv = EventHttpServer::bind("127.0.0.1:0", Arc::clone(&store)).unwrap();
    let addr = srv.local_addr();

    let stream = TcpStream::connect(addr).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // Health check.
    let (st, v) = http_req(&mut reader, &mut writer, "GET", "/health", None);
    assert_eq!(st, 200);
    assert_eq!(v["ok"], true);

    // Single mark + idempotent repeat.
    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/mark",
        Some(&json!({"event": "signup", "bucket": 0, "user_id": 1})),
    );
    assert_eq!(st, 200);
    assert_eq!(v["added"], true);

    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/mark",
        Some(&json!({"event": "signup", "bucket": 0, "user_id": 1})),
    );
    assert_eq!(st, 200);
    assert_eq!(v["added"], false);

    // Batch mark.
    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/mark_batch",
        Some(&json!({
            "marks": [
                ["signup", 0, 2],
                ["signup", 0, 3],
                ["active", 0, 1],
                ["active", 0, 2],
                ["active", 1, 1],
                ["paid", 1, 2]
            ]
        })),
    );
    assert_eq!(st, 200);
    assert_eq!(v["added"], 6);

    // Set algebra COUNT + CONTAINS over keep-alive connection.
    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/count",
        Some(&json!({
            "expr": {
                "and": [
                    {"event": "signup", "bucket": 0},
                    {"event": "active", "bucket": 1}
                ]
            }
        })),
    );
    assert_eq!(st, 200);
    assert_eq!(v["count"], 1);

    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/count",
        Some(&json!({
            "expr": {
                "and_not": [
                    {"event": "signup", "bucket": 0},
                    {"event": "paid", "bucket": 1}
                ]
            }
        })),
    );
    assert_eq!(st, 200);
    assert_eq!(v["count"], 2);

    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/contains",
        Some(&json!({"expr": {"event": "signup", "bucket": 0}, "user_id": 2})),
    );
    assert_eq!(st, 200);
    assert_eq!(v["contains"], true);

    // Full cohort matrix in a single HTTP request.
    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/cohort",
        Some(&json!({
            "base_event": "signup",
            "target_event": "active",
            "start_bucket": 0,
            "num_cohorts": 1,
            "window": 2
        })),
    );
    assert_eq!(st, 200);
    assert_eq!(v["rows"][0]["base_count"], 3);
    assert_eq!(v["rows"][0]["retained"], json!([2, 1]));

    // Unmark + flush + 404 route check.
    let (st, v) = http_req(
        &mut reader,
        &mut writer,
        "POST",
        "/unmark",
        Some(&json!({"event": "signup", "bucket": 0, "user_id": 3})),
    );
    assert_eq!(st, 200);
    assert_eq!(v["removed"], true);

    let (st, _) = http_req(&mut reader, &mut writer, "POST", "/flush", None);
    assert_eq!(st, 200);

    let (st, _) = http_req(&mut reader, &mut writer, "GET", "/nope", None);
    assert_eq!(st, 404);

    drop(reader);
    drop(writer);
    srv.shutdown();
    drop(store);
    Arc::try_unwrap(engine).ok().unwrap().close().unwrap();
}
