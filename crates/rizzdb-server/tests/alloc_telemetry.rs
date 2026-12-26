//! End-to-end allocator telemetry, soft admission ceiling (including live cache eviction),
//! `COPY`/portal accounting, and `K = 16` concurrent client pressure verification over real TCP
//! `pgwire` and HTTP `/metrics` + `/metrics.json` (`ADR-0113`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_core::{CountingAlloc, MemoryClass};
use rizzdb_server::{Server, ServerConfig};

#[global_allocator]
static ALLOC: CountingAlloc<std::alloc::System> = CountingAlloc::new();

fn send_startup(stream: &mut TcpStream) {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608_i32.to_be_bytes());
    body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
    let len = i32::try_from(body.len() + 4).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();
}

fn read_frame(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    if stream.read_exact(&mut hdr).is_err() {
        return None;
    }
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    if stream.read_exact(&mut body).is_err() {
        return None;
    }
    Some((hdr[0], body))
}

fn extract_sqlstate(body: &[u8]) -> Option<String> {
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let code = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0).unwrap_or(0);
        let val = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        if code == b'C' {
            return Some(val);
        }
    }
    None
}

fn connect_pg(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect pgwire");
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    send_startup(&mut s);
    loop {
        let (tag, body) = read_frame(&mut s).expect("expected startup frame");
        match tag {
            b'Z' => return s,
            b'E' => panic!("unexpected startup error: {:?}", extract_sqlstate(&body)),
            _ => {}
        }
    }
}

fn send_simple_query(stream: &mut TcpStream, sql: &str) {
    let mut payload = sql.as_bytes().to_vec();
    payload.push(0);
    let len = i32::try_from(payload.len() + 4).unwrap();
    stream.write_all(b"Q").unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&payload).unwrap();
    stream.flush().unwrap();
}

/// Runs a simple query and returns `(text_rows, sqlstate_errors)`.
fn run_simple_query(stream: &mut TcpStream, sql: &str) -> (Vec<Vec<String>>, Vec<String>) {
    send_simple_query(stream, sql);
    let mut rows = Vec::new();
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(stream) {
        match tag {
            b'D' => {
                let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
                let mut pos = 2;
                let mut row = Vec::with_capacity(ncols);
                for _ in 0..ncols {
                    let flen = i32::from_be_bytes([
                        body[pos],
                        body[pos + 1],
                        body[pos + 2],
                        body[pos + 3],
                    ]);
                    pos += 4;
                    if flen < 0 {
                        row.push("NULL".to_owned());
                    } else {
                        let n = flen as usize;
                        row.push(String::from_utf8_lossy(&body[pos..pos + n]).into_owned());
                        pos += n;
                    }
                }
                rows.push(row);
            }
            b'E' => {
                if let Some(code) = extract_sqlstate(&body) {
                    errs.push(code);
                }
            }
            b'Z' => break,
            _ => {}
        }
    }
    (rows, errs)
}

fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect http");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map_or_else(String::new, |(_, b)| b.to_owned());
    (status, body)
}

fn parse_metric_field(line: &str, key: &str) -> Option<u64> {
    let needle = format!("{key}=");
    let rest = line.split_once(&needle)?.1;
    let tok = rest.split_whitespace().next()?;
    tok.parse::<u64>().ok()
}

fn parse_prom_gauge(prom: &str, name: &str) -> Option<u64> {
    let prefix = format!("{name} ");
    prom.lines()
        .find_map(|l| l.strip_prefix(&prefix)?.trim().parse::<u64>().ok())
}

#[test]
fn explain_analyze_and_metrics_expose_live_allocator_telemetry_over_pgwire() {
    let db = Database::in_memory_with(DatabaseConfig {
        memory_budget: Some(32 * 1024 * 1024),
        ..Default::default()
    })
    .unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            process_allocated_bytes: Some(Arc::new(|| ALLOC.live() as u64)),
            soft_memory_limit_bytes: Some(512 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();

    let mut conn = connect_pg(handle.local_addr());
    let (_, errs) = run_simple_query(
        &mut conn,
        "CREATE TABLE items (id INT PRIMARY KEY, grp INT, payload TEXT)",
    );
    assert!(errs.is_empty(), "create failed: {errs:?}");

    // Insert 400 rows × ~1.5 KiB (~600 KiB total > 256 KiB FREE_BYTES) so both real allocator
    // stats and tracked_peak_bytes are strictly positive in EXPLAIN ANALYZE.
    let pad = "x".repeat(1500);
    for batch in 0..8 {
        let mut inserts = String::from("INSERT INTO items VALUES ");
        for i in 0..50 {
            if i > 0 {
                inserts.push(',');
            }
            let id = batch * 50 + i;
            use std::fmt::Write as _;
            let _ = write!(inserts, "({id}, {}, '{pad}-{id:04}')", id % 37);
        }
        let (_, errs) = run_simple_query(&mut conn, &inserts);
        assert!(errs.is_empty(), "insert batch {batch} failed: {errs:?}");
    }

    let (rows, errs) = run_simple_query(
        &mut conn,
        "EXPLAIN ANALYZE SELECT id, payload FROM items ORDER BY payload DESC",
    );
    assert!(errs.is_empty(), "explain analyze failed: {errs:?}");
    let plan_text: String = rows
        .iter()
        .filter_map(|r| r.first())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let alloc_line = plan_text
        .lines()
        .find(|l| l.starts_with("Allocator:"))
        .unwrap_or_else(|| panic!("expected Allocator: line in EXPLAIN ANALYZE:\n{plan_text}"));

    let alloc_bytes = parse_metric_field(alloc_line, "alloc_bytes").expect("alloc_bytes");
    let alloc_count = parse_metric_field(alloc_line, "alloc_count").expect("alloc_count");
    let peak_live = parse_metric_field(alloc_line, "peak_live_bytes").expect("peak_live_bytes");
    let tracked_peak =
        parse_metric_field(alloc_line, "tracked_peak_bytes").expect("tracked_peak_bytes");
    assert!(alloc_bytes > 0, "expected alloc_bytes > 0 in {alloc_line}");
    assert!(alloc_count > 0, "expected alloc_count > 0 in {alloc_line}");
    assert!(
        peak_live > 0,
        "expected peak_live_bytes > 0 in {alloc_line}"
    );
    assert!(
        tracked_peak > 0,
        "expected tracked_peak_bytes > 0 in {alloc_line}"
    );

    // Verify Prometheus /metrics and JSON /metrics.json expose unified drift telemetry with
    // positive live process_allocated_bytes.
    let metrics_addr = handle.metrics_addr().unwrap();
    let (status, prom) = http_get(metrics_addr, "/metrics");
    assert_eq!(status, 200);
    assert!(
        parse_prom_gauge(&prom, "rizzdb_memory_untracked_bytes").is_some(),
        "missing rizzdb_memory_untracked_bytes in /metrics:\n{prom}"
    );
    let proc_alloc = parse_prom_gauge(&prom, "rizzdb_memory_process_allocated_bytes")
        .expect("missing rizzdb_memory_process_allocated_bytes");
    assert!(proc_alloc > 0, "expected process_allocated_bytes > 0");
    assert_eq!(
        parse_prom_gauge(&prom, "rizzdb_memory_soft_limit_bytes"),
        Some(512 * 1024 * 1024)
    );

    let (status, json) = http_get(metrics_addr, "/metrics.json");
    assert_eq!(status, 200);
    assert!(
        rizzdb_core::validate_json(&json).is_ok(),
        "invalid /metrics.json: {json}"
    );
    assert!(
        json.contains("\"untracked_bytes\":")
            && json.contains("\"process_allocated_bytes\":")
            && json.contains("\"soft_limit_bytes\":536870912"),
        "missing memory drift fields in /metrics.json: {json}"
    );

    drop(conn);
    handle.shutdown().unwrap();
}

#[test]
fn soft_memory_limit_evicts_block_cache_and_rejects_oversized_query_with_53200() {
    let dir = tempfile::tempdir().unwrap();
    // Create, populate, and checkpoint on disk so reopening loads real evictable BlockCache data.
    {
        let setup = Database::create_with(
            dir.path(),
            DatabaseConfig {
                workers: 0,
                ..Default::default()
            },
        )
        .unwrap();
        setup
            .execute("CREATE TABLE big (id INT PRIMARY KEY, body TEXT)")
            .unwrap();
        let rows = (0..400).map(|i| {
            let ch = (b'a' + (i % 26) as u8) as char;
            vec![
                rizzdb_core::Value::Int32(i),
                rizzdb_core::Value::Text(format!("{}-{i:04}", ch.to_string().repeat(2048)).into()),
            ]
        });
        setup.insert_rows("big", rows).unwrap();
        setup.checkpoint().unwrap();
        setup.close().unwrap();
    }

    let db = Database::open_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            memory_budget: Some(32 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let engine = db.engine_arc();
    let mem_mgr = engine.memory_manager();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            process_allocated_bytes: Some(Arc::new(|| ALLOC.live() as u64)),
            ..Default::default()
        },
    )
    .unwrap();

    let mut conn = connect_pg(handle.local_addr());
    // Warm BlockCache via full scan over pgwire.
    let (rows, errs) = run_simple_query(&mut conn, "SELECT COUNT(*) FROM big");
    assert!(errs.is_empty(), "warmup failed: {errs:?}");
    assert_eq!(rows, vec![vec!["400".to_owned()]]);
    let cache_before = mem_mgr.used(MemoryClass::Cache);
    let reclaims_before = mem_mgr.snapshot().reclaims;
    assert!(
        cache_before > 0,
        "expected warmed BlockCache > 0 B before soft-limit test"
    );

    // Arm a tight soft ceiling right at the current live allocated bytes so an oversized sort
    // triggers real cache eviction (reclaim_for_soft_limit -> cache_target shrink) and then
    // rejects cleanly with SQLSTATE 53200 without aborting.
    let baseline_live = ALLOC.live() as u64;
    mem_mgr.set_soft_process_limit(baseline_live.saturating_add(16 * 1024));

    let (_, errs) = run_simple_query(&mut conn, "SELECT id, body FROM big ORDER BY body DESC");
    assert!(
        errs.iter().any(|c| c == "53200"),
        "expected SQLSTATE 53200 under soft memory ceiling, got {errs:?}"
    );
    assert!(
        mem_mgr.snapshot().reclaims > reclaims_before,
        "expected soft memory limit to trigger cache reclaim pass"
    );
    assert!(
        mem_mgr.used(MemoryClass::Cache) < cache_before,
        "expected soft-limit reclaim to actually evict cached blocks (before={cache_before}, after={})",
        mem_mgr.used(MemoryClass::Cache)
    );

    // Lift ceiling and verify connection + server remain completely healthy.
    mem_mgr.set_soft_process_limit(0);
    let (rows, errs) = run_simple_query(&mut conn, "SELECT COUNT(*) FROM big");
    assert!(errs.is_empty(), "post-reject query failed: {errs:?}");
    assert_eq!(rows, vec![vec!["400".to_owned()]]);

    drop(conn);
    handle.shutdown().unwrap();
}

#[test]
fn concurrent_16_pgwire_clients_under_tight_memory_budget_zero_drift() {
    // Tight 1 MiB shared engine budget (128 KiB Query share, 64 KiB TxnSpill share) forces
    // genuine multi-client contention and clean SQLSTATE 53200 rejections under K = 16 clients.
    let db = Database::in_memory_with(DatabaseConfig {
        memory_budget: Some(1024 * 1024),
        ..Default::default()
    })
    .unwrap();
    let engine = db.engine_arc();
    let mem_mgr = engine.memory_manager();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(32),
            query_memory_limit: None,
            process_allocated_bytes: Some(Arc::new(|| ALLOC.live() as u64)),
            ..Default::default()
        },
    )
    .unwrap();

    // Seed wide rows before spawning K = 16 clients.
    {
        let mut setup = connect_pg(handle.local_addr());
        let (_, errs) = run_simple_query(
            &mut setup,
            "CREATE TABLE kv (id INT PRIMARY KEY, grp INT, body TEXT)",
        );
        assert!(errs.is_empty(), "create failed: {errs:?}");
        let pad = "p".repeat(1024);
        for batch in 0..6 {
            let mut sql = String::from("INSERT INTO kv VALUES ");
            for i in 0..50 {
                if i > 0 {
                    sql.push(',');
                }
                let id = batch * 50 + i;
                use std::fmt::Write as _;
                let _ = write!(sql, "({id}, {}, '{pad}-{id:04}')", id % 31);
            }
            let (_, errs) = run_simple_query(&mut setup, &sql);
            assert!(errs.is_empty(), "seed batch {batch} failed: {errs:?}");
        }
    }

    const CLIENTS: usize = 16;
    let addr = handle.local_addr();
    let rejections = Arc::new(AtomicUsize::new(0));
    let mut joins = Vec::with_capacity(CLIENTS);
    for cid in 0..CLIENTS {
        let rej = Arc::clone(&rejections);
        joins.push(thread::spawn(move || {
            let mut conn = connect_pg(addr);
            for round in 0..5 {
                let id = 10_000 + cid * 100 + round;
                let (_, errs) = run_simple_query(
                    &mut conn,
                    &format!(
                        "BEGIN; INSERT INTO kv VALUES ({id}, {}, 'c{cid}-r{round}-{}'); COMMIT",
                        id % 31,
                        "w".repeat(512)
                    ),
                );
                for code in &errs {
                    if code == "53200" {
                        rej.fetch_add(1, Ordering::Relaxed);
                    } else {
                        assert_eq!(
                            code, "40001",
                            "client {cid} round {round} unexpected write sqlstate: {code}"
                        );
                    }
                }
                if !errs.is_empty() {
                    let _ = run_simple_query(&mut conn, "ROLLBACK");
                }

                // Wide full sort pushes past the 128 KiB Query share under 16 clients.
                let (_, errs) =
                    run_simple_query(&mut conn, "SELECT id, body FROM kv ORDER BY body DESC");
                for code in &errs {
                    assert_eq!(
                        code, "53200",
                        "client {cid} round {round} unexpected read sqlstate: {code}"
                    );
                    rej.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    for (cid, j) in joins.into_iter().enumerate() {
        j.join()
            .unwrap_or_else(|_| panic!("client thread {cid} panicked"));
    }

    // Once contention subsides, verify the server remains completely healthy.
    {
        let mut health = connect_pg(addr);
        let (rows, errs) = run_simple_query(&mut health, "SELECT 1");
        assert!(
            errs.is_empty(),
            "post-pressure health query failed: {errs:?}"
        );
        assert_eq!(rows, vec![vec!["1".to_owned()]]);
    }

    handle.shutdown().unwrap();

    assert!(
        mem_mgr.snapshot().peak_total > 0,
        "expected non-zero peak_total under 16 concurrent pgwire clients"
    );
    assert!(
        rejections.load(Ordering::Relaxed) > 0,
        "expected tight 1 MiB budget to trigger clean SQLSTATE 53200 rejections under 16 clients"
    );
    assert_eq!(
        mem_mgr.used(MemoryClass::Query),
        0,
        "Query class leaked bytes after 16 concurrent clients"
    );
    assert_eq!(
        mem_mgr.used(MemoryClass::TxnSpill),
        0,
        "TxnSpill class leaked bytes after 16 concurrent clients"
    );
}

fn send_msg(stream: &mut TcpStream, tag: u8, body: &[u8]) {
    let len = i32::try_from(body.len() + 4).unwrap();
    stream.write_all(&[tag]).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(body).unwrap();
}

fn send_parse_bind_execute_flush(stream: &mut TcpStream, sql: &str, max_rows: i32) {
    let mut parse = Vec::with_capacity(sql.len() + 4);
    parse.push(0); // unnamed statement
    parse.extend_from_slice(sql.as_bytes());
    parse.push(0);
    parse.extend_from_slice(&0i16.to_be_bytes());
    send_msg(stream, b'P', &parse);

    let mut bind = Vec::with_capacity(12);
    bind.push(0); // unnamed portal
    bind.push(0); // unnamed statement
    bind.extend_from_slice(&0i16.to_be_bytes()); // param format count
    bind.extend_from_slice(&0i16.to_be_bytes()); // param value count
    bind.extend_from_slice(&0i16.to_be_bytes()); // result format count
    send_msg(stream, b'B', &bind);

    let mut exec = Vec::with_capacity(5);
    exec.push(0); // unnamed portal
    exec.extend_from_slice(&max_rows.to_be_bytes());
    send_msg(stream, b'E', &exec);

    send_msg(stream, b'H', &[]); // Flush
    stream.flush().unwrap();
}

#[test]
fn copy_stdin_and_pgwire_portal_n_vs_4n_drift_oracle() {
    const MIN_RATIO: f64 = 0.75;

    // 1. COPY FROM STDIN N-vs-4N drift check (wire frame TrackedBuf + CopyDecoder TrackedBuf +
    //    WriteBuffer ingestion). Pre-allocate payloads before resetting ALLOC peak so only server
    //    allocations are measured.
    let make_copy_payload = |nrows: usize| -> Vec<u8> {
        let mut out = Vec::with_capacity(nrows * 1100);
        let pad = "c".repeat(1024);
        for i in 0..nrows {
            use std::io::Write as _;
            let _ = writeln!(out, "{i}\t{pad}-{i:05}");
        }
        out
    };
    let payload_n = make_copy_payload(400);
    let payload_4n = make_copy_payload(1_600);

    let measure_copy = |payload: &[u8]| -> (u64, u64) {
        let db = Database::in_memory_with(DatabaseConfig {
            workers: 0,
            memory_budget: Some(64 * 1024 * 1024),
            ..Default::default()
        })
        .unwrap();
        let mgr = db.engine_arc().memory_manager();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut conn = connect_pg(handle.local_addr());
        let (_, errs) =
            run_simple_query(&mut conn, "CREATE TABLE cp (id INT PRIMARY KEY, body TEXT)");
        assert!(errs.is_empty(), "create cp failed: {errs:?}");

        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        send_simple_query(&mut conn, "COPY cp FROM STDIN");
        loop {
            let (tag, body) = read_frame(&mut conn).expect("expected CopyInResponse");
            match tag {
                b'G' => break,
                b'E' => panic!("COPY failed before CopyIn: {:?}", extract_sqlstate(&body)),
                _ => {}
            }
        }
        send_msg(&mut conn, b'd', payload);
        send_msg(&mut conn, b'c', &[]);
        conn.flush().unwrap();
        loop {
            let (tag, body) = read_frame(&mut conn).expect("expected ReadyForQuery after COPY");
            match tag {
                b'Z' => break,
                b'E' => panic!("COPY failed: {:?}", extract_sqlstate(&body)),
                _ => {}
            }
        }
        let peak_actual = ALLOC.peak().saturating_sub(base_live) as u64;
        let peak_tracked = mgr.snapshot().peak_total;
        drop(conn);
        handle.shutdown().unwrap();
        assert_eq!(mgr.used(MemoryClass::Query), 0, "COPY leaked Query bytes");
        (peak_actual, peak_tracked)
    };

    let _ = measure_copy(&payload_n);
    let (copy_a_n, copy_t_n) = measure_copy(&payload_n);
    let (copy_a_4n, copy_t_4n) = measure_copy(&payload_4n);
    let copy_da = copy_a_4n.saturating_sub(copy_a_n);
    let copy_dt = copy_t_4n.saturating_sub(copy_t_n);
    let copy_ratio = copy_dt as f64 / copy_da.max(1) as f64;
    eprintln!(
        "[drift-oracle] pgwire_copy_stdin: actual({copy_a_n} -> {copy_a_4n}, delta={copy_da} B), tracked({copy_t_n} -> {copy_t_4n}, delta={copy_dt} B), ratio={copy_ratio:.3}x"
    );
    assert!(
        copy_da > 0 && copy_ratio >= MIN_RATIO,
        "COPY FROM STDIN drift blind spot: ratio={copy_ratio:.3}x < {MIN_RATIO:.2}x (delta_tracked={copy_dt}, delta_actual={copy_da})"
    );

    // 2. pgwire extended-query portal (`Parse`/`Bind`/`Execute(max_rows=5)` suspended portal)
    //    N-vs-4N drift check + extended-query `EXPLAIN ANALYZE` QueryAllocScope verification.
    let dir = tempfile::tempdir().unwrap();
    {
        let setup = Database::create_with(
            dir.path(),
            DatabaseConfig {
                workers: 0,
                ..Default::default()
            },
        )
        .unwrap();
        setup
            .execute("CREATE TABLE portal_t (id INT PRIMARY KEY, body TEXT)")
            .unwrap();
        let pad = "p".repeat(1024);
        let rows = (0..1_600i32).map(|i| {
            vec![
                rizzdb_core::Value::Int32(i),
                rizzdb_core::Value::Text(format!("{pad}-{i:05}").into()),
            ]
        });
        setup.insert_rows("portal_t", rows).unwrap();
        setup.checkpoint().unwrap();
        setup.close().unwrap();
    }

    let measure_portal = |limit_id: usize| -> (u64, u64) {
        let db = Database::open_with(
            dir.path(),
            DatabaseConfig {
                workers: 0,
                memory_budget: Some(64 * 1024 * 1024),
                row_cache_bytes: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let mgr = db.engine_arc().memory_manager();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut conn = connect_pg(handle.local_addr());
        for lo in (0..1_600usize).step_by(100) {
            let hi = lo + 100;
            let (_, errs) = run_simple_query(
                &mut conn,
                &format!(
                    "SELECT COUNT(id), SUM(LENGTH(body)) FROM portal_t WHERE id >= {lo} AND id < {hi}"
                ),
            );
            assert!(errs.is_empty());
        }
        assert!(
            mgr.snapshot().peak(MemoryClass::Query) < 64 * 1024,
            "warmup unexpectedly spiked Query peak: {}",
            mgr.snapshot().peak(MemoryClass::Query)
        );
        let cache_before = mgr.used(MemoryClass::Cache);

        let sql = format!("SELECT id, body FROM portal_t WHERE id < {limit_id} ORDER BY body DESC");
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        send_parse_bind_execute_flush(&mut conn, &sql, 5);
        let mut seen_rows = 0usize;
        let mut saw_suspended = false;
        loop {
            let (tag, body) = read_frame(&mut conn).expect("expected portal frame");
            match tag {
                b'D' => seen_rows += 1,
                b's' => {
                    saw_suspended = true;
                    break;
                }
                b'C' => break,
                b'E' => panic!("portal execute failed: {:?}", extract_sqlstate(&body)),
                _ => {}
            }
        }
        assert!(saw_suspended, "expected PortalSuspended on max_rows=5");
        assert_eq!(seen_rows, 5);
        let peak_actual = ALLOC.peak().saturating_sub(base_live) as u64;
        let cache_delta = mgr.used(MemoryClass::Cache).saturating_sub(cache_before);
        let peak_tracked = mgr
            .snapshot()
            .peak(MemoryClass::Query)
            .saturating_add(cache_delta);

        // Close portal and sync; verify all Query memory is released.
        send_msg(&mut conn, b'C', &[b'P', 0]);
        send_msg(&mut conn, b'S', &[]);
        conn.flush().unwrap();
        loop {
            let (tag, _) =
                read_frame(&mut conn).expect("expected ReadyForQuery after portal close");
            if tag == b'Z' {
                break;
            }
        }
        assert!(
            mgr.used(MemoryClass::Query) < 8 * 1024,
            "pgwire portal retained bulk Query bytes after Close: {}",
            mgr.used(MemoryClass::Query)
        );
        drop(conn);
        handle.shutdown().unwrap();
        assert_eq!(
            mgr.used(MemoryClass::Query),
            0,
            "pgwire portal leaked Query bytes after disconnect"
        );
        (peak_actual, peak_tracked)
    };

    let _ = measure_portal(400);
    let (p_a_n, p_t_n) = measure_portal(400);
    let (p_a_4n, p_t_4n) = measure_portal(1_600);
    let p_da = p_a_4n.saturating_sub(p_a_n);
    let p_dt = p_t_4n.saturating_sub(p_t_n);
    let p_ratio = p_dt as f64 / p_da.max(1) as f64;
    eprintln!(
        "[drift-oracle] pgwire_portal_suspended: actual({p_a_n} -> {p_a_4n}, delta={p_da} B), tracked({p_t_n} -> {p_t_4n}, delta={p_dt} B), ratio={p_ratio:.3}x"
    );
    assert!(
        p_da > 0 && p_ratio >= MIN_RATIO,
        "pgwire portal drift blind spot: ratio={p_ratio:.3}x < {MIN_RATIO:.2}x (delta_tracked={p_dt}, delta_actual={p_da})"
    );
}

#[test]
fn copy_to_stdout_n_vs_4n_stays_bounded_and_metered() {
    let measure_copy_out = |row_count: usize| -> (u64, u64, usize) {
        let db = Database::in_memory_with(DatabaseConfig {
            workers: 0,
            query_memory_limit: Some(8 * 1024 * 1024),
            ..Default::default()
        })
        .unwrap();
        let mgr = db.engine_arc().memory_manager();
        db.execute("CREATE TABLE export_t (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        let payload = "x".repeat(2_048);
        let mut conn_load = db.connect();
        conn_load.begin().unwrap();
        for i in 0..row_count as i64 {
            conn_load
                .execute(&format!(
                    "INSERT INTO export_t VALUES ({i}, '{payload}-{i}')"
                ))
                .unwrap();
        }
        conn_load.commit().unwrap();
        drop(conn_load);

        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                query_memory_limit: Some(8 * 1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap();
        let mut conn = connect_pg(handle.local_addr());

        ALLOC.reset_peak();
        let base_live = ALLOC.live();
        send_simple_query(
            &mut conn,
            "COPY export_t TO STDOUT (FORMAT csv, HEADER true)",
        );
        let mut total_bytes = 0usize;
        let mut saw_copy_out = false;
        let mut saw_copy_done = false;
        while let Some((tag, body)) = read_frame(&mut conn) {
            match tag {
                b'H' => saw_copy_out = true,
                b'd' => total_bytes += body.len(),
                b'c' => saw_copy_done = true,
                b'E' => panic!(
                    "unexpected COPY TO STDOUT error: {:?}",
                    extract_sqlstate(&body)
                ),
                b'Z' => break,
                _ => {}
            }
        }
        assert!(saw_copy_out && saw_copy_done);
        let peak_actual = ALLOC.peak().saturating_sub(base_live) as u64;
        let peak_tracked = mgr.snapshot().peak(MemoryClass::Query);

        drop(conn);
        handle.shutdown().unwrap();
        assert_eq!(
            mgr.used(MemoryClass::Query),
            0,
            "COPY TO STDOUT leaked Query bytes after disconnect"
        );
        (peak_actual, peak_tracked, total_bytes)
    };

    let _ = measure_copy_out(250);
    let (a_n, t_n, bytes_n) = measure_copy_out(250);
    let (a_4n, t_4n, bytes_4n) = measure_copy_out(1_000);
    assert!(bytes_4n >= bytes_n * 3, "expected 4x streamed bytes");
    eprintln!(
        "[drift-oracle] copy_to_stdout: N=250 ({bytes_n} B) actual={a_n} tracked={t_n}, 4N=1000 ({bytes_4n} B) actual={a_4n} tracked={t_4n}"
    );
    // Streaming COPY TO STDOUT must stay O(1) bounded in memory across N -> 4N (well below total
    // streamed payload size `bytes_4n` ~2 MiB and bounded growth from N to 4N).
    assert!(
        a_4n < bytes_4n as u64,
        "COPY TO STDOUT peak live heap ({a_4n} B) grew to full output size ({bytes_4n} B)"
    );
    assert!(
        a_4n <= a_n.saturating_mul(2).saturating_add(512 * 1024),
        "COPY TO STDOUT peak heap drifted linearly across N->4N: N={a_n} B, 4N={a_4n} B"
    );

    // Tight query_memory_limit rejects an oversized COPY TO STDOUT row cleanly with 53200 and 0 leak.
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        query_memory_limit: Some(128 * 1024),
        ..Default::default()
    })
    .unwrap();
    let mgr = db.engine_arc().memory_manager();
    db.execute("CREATE TABLE wide_out (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
        .unwrap();
    let big = "z".repeat(200 * 1024);
    db.insert_rows(
        "wide_out",
        vec![vec![rizzdb::Value::Int64(1), rizzdb::Value::text(&big)]],
    )
    .unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(128 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut conn = connect_pg(handle.local_addr());
    send_simple_query(&mut conn, "COPY wide_out TO STDOUT");
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(&mut conn) {
        if tag == b'E'
            && let Some(code) = extract_sqlstate(&body)
        {
            errs.push(code);
        }
        if tag == b'Z' {
            break;
        }
    }
    assert!(
        errs.iter().any(|c| c == "53200"),
        "expected 53200 out_of_memory for oversized COPY TO STDOUT under tight pool, got {errs:?}"
    );
    drop(conn);
    handle.shutdown().unwrap();
    assert_eq!(
        mgr.used(MemoryClass::Query),
        0,
        "rejected COPY TO STDOUT leaked Query bytes"
    );
}
