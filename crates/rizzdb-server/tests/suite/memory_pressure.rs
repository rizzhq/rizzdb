//! End-to-end `pgwire` tests for the server memory-pressure watchdog: High-tier admission
//! control with `ROLLBACK`/`DEALLOCATE` bypass, Critical-tier heaviest-query `53200` cancellation
//! while a lighter concurrent query survives, and Prometheus `/metrics` + `/metrics.json` exports
//! across both `StorageKind::Row` and `StorageKind::Column` (`docs/internals/memory-and-io.md`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::MemoryClass;
use rizzdb_server::{
    MemoryPressureConfig, MemoryPressureSample, PressureLevel, Server, ServerConfig,
};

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

fn extract_err(body: &[u8]) -> (String, String) {
    let mut code = String::new();
    let mut msg = String::new();
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let field = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0).unwrap_or(0);
        let val = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        if field == b'C' {
            code = val;
        } else if field == b'M' {
            msg = val;
        }
    }
    (code, msg)
}

fn connect_pg_with_key(addr: SocketAddr) -> (TcpStream, i32, i32) {
    let mut s = TcpStream::connect(addr).expect("connect pgwire");
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(15))).unwrap();
    send_startup(&mut s);
    let mut pid = 0i32;
    let mut secret = 0i32;
    loop {
        let (tag, body) = read_frame(&mut s).expect("startup frame");
        match tag {
            b'K' if body.len() >= 8 => {
                pid = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                secret = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            }
            b'Z' => return (s, pid, secret),
            b'E' => panic!("unexpected startup error: {:?}", extract_err(&body)),
            _ => {}
        }
    }
}

fn connect_pg(addr: SocketAddr) -> TcpStream {
    connect_pg_with_key(addr).0
}

fn send_cancel_request(addr: SocketAddr, pid: i32, secret: i32) {
    let mut s = TcpStream::connect(addr).expect("connect cancel");
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&16_i32.to_be_bytes());
    buf.extend_from_slice(&80_877_102_i32.to_be_bytes());
    buf.extend_from_slice(&pid.to_be_bytes());
    buf.extend_from_slice(&secret.to_be_bytes());
    s.write_all(&buf).unwrap();
    s.flush().unwrap();
}

fn write_msg(stream: &mut TcpStream, tag: u8, body: &[u8]) {
    let len = i32::try_from(body.len() + 4).unwrap();
    stream.write_all(&[tag]).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(body).unwrap();
}

fn send_parse(stream: &mut TcpStream, name: &str, sql: &str) {
    let mut body = Vec::new();
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    body.extend_from_slice(&0_i16.to_be_bytes());
    write_msg(stream, b'P', &body);
}

fn send_bind(stream: &mut TcpStream, portal: &str, stmt: &str) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(stmt.as_bytes());
    body.push(0);
    body.extend_from_slice(&0_i16.to_be_bytes()); // param formats
    body.extend_from_slice(&0_i16.to_be_bytes()); // param count
    body.extend_from_slice(&0_i16.to_be_bytes()); // result formats
    write_msg(stream, b'B', &body);
}

fn send_execute(stream: &mut TcpStream, portal: &str, max_rows: i32) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(&max_rows.to_be_bytes());
    write_msg(stream, b'E', &body);
}

fn send_sync(stream: &mut TcpStream) {
    write_msg(stream, b'S', &[]);
    stream.flush().unwrap();
}

fn read_until_ready(stream: &mut TcpStream) -> (usize, bool, Vec<(String, String)>) {
    let mut rows = 0usize;
    let mut suspended = false;
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(stream) {
        match tag {
            b'D' => rows += 1,
            b's' => suspended = true,
            b'E' => errs.push(extract_err(&body)),
            b'Z' => break,
            _ => {}
        }
    }
    (rows, suspended, errs)
}

fn run_query(stream: &mut TcpStream, sql: &str) -> (usize, Vec<(String, String)>) {
    let mut payload = sql.as_bytes().to_vec();
    payload.push(0);
    let len = i32::try_from(payload.len() + 4).unwrap();
    stream.write_all(b"Q").unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&payload).unwrap();
    stream.flush().unwrap();

    let (rows, _, errs) = read_until_ready(stream);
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

fn assert_balanced_json_object(body: &str) {
    let trimmed = body.trim();
    assert!(
        trimmed.starts_with('{') && trimmed.ends_with('}'),
        "expected JSON object, got: {trimmed}"
    );
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    for ch in trimmed.chars() {
        if in_str {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                assert!(depth >= 0, "unbalanced JSON closing delimiter: {trimmed}");
            }
            _ => {}
        }
    }
    assert!(
        !in_str && depth == 0,
        "unterminated string or unbalanced braces in JSON: {trimmed}"
    );
}

fn wait_for_level(srv: &rizzdb_server::ServerHandle, want: PressureLevel) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if srv.memory_pressure_snapshot().level == want {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for pressure level {want:?}, current={:?}",
        srv.memory_pressure_snapshot()
    );
}

fn wait_for_active_queries(srv: &rizzdb_server::ServerHandle, want_at_least: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if srv.memory_pressure_snapshot().active_queries >= want_at_least {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for active_queries >= {want_at_least}, current={:?}",
        srv.memory_pressure_snapshot()
    );
}

fn run_high_pressure_admission_and_rollback_bypass(storage: StorageKind) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            storage,
            workers: 0,
            memory_budget: Some(16 << 20),
            query_memory_limit: Some(4 << 20),
            ..Default::default()
        },
    )
    .unwrap();

    let soft_limit = 100u64 << 20;
    let injected_ws = Arc::new(AtomicU64::new(0));
    let ws_clone = Arc::clone(&injected_ws);
    let mut pcfg = MemoryPressureConfig::from_soft_limit(soft_limit);
    pcfg.poll_interval = Duration::from_millis(10);
    pcfg.evict_cooldown = Duration::from_millis(10);
    pcfg.sample_provider = Some(Arc::new(move || MemoryPressureSample {
        live_allocated_bytes: 0,
        os_working_set_bytes: ws_clone.load(Ordering::Acquire),
    }));

    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            memory_pressure: Some(pcfg),
            ..Default::default()
        },
    )
    .unwrap();

    let mut conn = connect_pg(srv.local_addr());
    let (_, errs) = run_query(&mut conn, "CREATE TABLE ptest (id INT PRIMARY KEY)");
    assert!(errs.is_empty(), "[{storage:?}] create failed: {errs:?}");
    let (_, errs) = run_query(&mut conn, "BEGIN");
    assert!(errs.is_empty());
    let (_, errs) = run_query(&mut conn, "INSERT INTO ptest VALUES (1)");
    assert!(errs.is_empty());

    // Push injected working-set to 92% -> High pressure.
    injected_ws.store(92 << 20, Ordering::Release);
    wait_for_level(&srv, PressureLevel::High);

    // New SQL queries must be rejected cleanly with SQLSTATE 53200.
    let (_, errs) = run_query(&mut conn, "SELECT * FROM ptest");
    assert!(
        errs.iter().any(|(c, _)| c == "53200"),
        "[{storage:?}] expected 53200 under High pressure, got {errs:?}"
    );

    // Session cleanup control commands (`ROLLBACK`, `DISCARD ALL`) MUST still succeed so clients
    // can unwind transactions and release locks/memory under High pressure.
    let (_, errs) = run_query(&mut conn, "ROLLBACK");
    assert!(
        errs.is_empty(),
        "[{storage:?}] ROLLBACK must bypass High pressure rejection, got {errs:?}"
    );
    let (_, errs) = run_query(&mut conn, "DISCARD ALL");
    assert!(
        errs.is_empty(),
        "[{storage:?}] DISCARD ALL must bypass High pressure rejection, got {errs:?}"
    );

    // Verify Prometheus /metrics and /metrics.json expose all 5 watchdog metrics in valid JSON.
    let maddr = srv.metrics_addr().unwrap();
    let (status, prom) = http_get(maddr, "/metrics");
    assert_eq!(status, 200);
    for metric in [
        "rizzdb_memory_working_set_bytes ",
        "rizzdb_memory_pressure_level 2",
        "rizzdb_memory_pressure_evictions_total ",
        "rizzdb_memory_pressure_rejections_total ",
        "rizzdb_memory_pressure_cancellations_total ",
    ] {
        assert!(
            prom.contains(metric),
            "[{storage:?}] missing {metric:?} in /metrics"
        );
    }
    let (jstatus, json) = http_get(maddr, "/metrics.json");
    assert_eq!(jstatus, 200);
    assert_balanced_json_object(&json);
    assert!(
        json.contains("\"memory_pressure\":{")
            && json.contains("\"level\":\"high\"")
            && json.contains("\"active_queries\":0"),
        "[{storage:?}] missing memory_pressure object in /metrics.json: {json}"
    );

    // Drop working-set back below 75% exit band -> Normal, queries succeed again and row 1 was rolled back.
    injected_ws.store(10 << 20, Ordering::Release);
    wait_for_level(&srv, PressureLevel::Normal);
    let (rows, errs) = run_query(&mut conn, "SELECT * FROM ptest");
    assert!(
        errs.is_empty(),
        "[{storage:?}] post-recovery query failed: {errs:?}"
    );
    assert_eq!(rows, 0, "[{storage:?}] rolled-back row must not be visible");

    drop(conn);
    srv.shutdown().expect("shutdown server");
}

fn run_critical_cancels_heaviest_while_lighter_survives(storage: StorageKind) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            storage,
            workers: 0,
            memory_budget: Some(32 << 20),
            query_memory_limit: Some(12 << 20),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();

    let soft_limit = 100u64 << 20;
    let injected_ws = Arc::new(AtomicU64::new(0));
    let ws_clone = Arc::clone(&injected_ws);
    let mut pcfg = MemoryPressureConfig::from_soft_limit(soft_limit);
    pcfg.min_cancel_bytes = 128 * 1024;
    pcfg.cancel_cooldown = Duration::from_secs(5);
    pcfg.poll_interval = Duration::from_millis(10);
    pcfg.sample_provider = Some(Arc::new(move || MemoryPressureSample {
        live_allocated_bytes: 0,
        os_working_set_bytes: ws_clone.load(Ordering::Acquire),
    }));

    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(12 << 20),
            memory_pressure: Some(pcfg),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = srv.local_addr();

    let mut setup = connect_pg(addr);
    let (_, errs) = run_query(
        &mut setup,
        "CREATE TABLE heavy_t (id BIGINT PRIMARY KEY, pad TEXT NOT NULL)",
    );
    assert!(errs.is_empty());
    let (_, errs) = run_query(
        &mut setup,
        "INSERT INTO heavy_t SELECT i, repeat('x', 200) FROM generate_series(1, 2000) AS i",
    );
    assert!(errs.is_empty());
    drop(setup);

    // Spawn heavy query first and wait until it alone holds >= 256 KiB Query memory (well above
    // `min_cancel_bytes = 128 KiB`), so it is guaranteed to be the heaviest victim and the light
    // query cannot race ahead and finish before Critical fires.
    let heavy_handle = thread::spawn(move || {
        let mut conn = connect_pg(addr);
        run_query(
            &mut conn,
            "SELECT COUNT(DISTINCT a.pad || ':' || CAST(a.id AS TEXT) || ':' || CAST(b.id AS TEXT)) \
             FROM heavy_t a, heavy_t b WHERE b.id <= 150",
        )
    });
    let heavy_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < heavy_deadline {
        if srv.memory_pressure_snapshot().active_queries >= 1
            && mgr.used(MemoryClass::Query) >= 256 * 1024
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        srv.memory_pressure_snapshot().active_queries >= 1
            && mgr.used(MemoryClass::Query) >= 256 * 1024,
        "[{storage:?}] expected heavy query >= 256 KiB Query memory; snap={:?} query_used={}",
        srv.memory_pressure_snapshot(),
        mgr.used(MemoryClass::Query)
    );

    let light_handle = thread::spawn(move || {
        let mut conn = connect_pg(addr);
        run_query(
            &mut conn,
            "SELECT COUNT(*) FROM heavy_t a, heavy_t b WHERE b.id <= 120",
        )
    });
    let both_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < both_deadline {
        if srv.memory_pressure_snapshot().active_queries >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        srv.memory_pressure_snapshot().active_queries >= 2,
        "[{storage:?}] expected 2 active queries before Critical; snap={:?} query_used={}",
        srv.memory_pressure_snapshot(),
        mgr.used(MemoryClass::Query)
    );

    injected_ws.store(105 << 20, Ordering::Release);

    let (_, heavy_errs) = heavy_handle.join().expect("heavy thread panicked");
    // Once the single heaviest victim unwinds, pressure subsides so the surviving lighter query
    // finishes cleanly even under heavy parallel CPU load.
    injected_ws.store(0, Ordering::Release);
    let (light_rows, light_errs) = light_handle.join().expect("light thread panicked");

    assert!(
        heavy_errs
            .iter()
            .any(|(c, m)| c == "53200" && m.contains("memory pressure")),
        "[{storage:?}] expected heaviest query cancelled with 53200 memory pressure, got {heavy_errs:?}"
    );
    assert!(
        light_errs.is_empty() && light_rows == 1,
        "[{storage:?}] lighter concurrent query must survive single-victim Critical cancel, got rows={light_rows} errs={light_errs:?}"
    );
    assert_eq!(
        srv.memory_pressure_snapshot().cancellations_total,
        1,
        "[{storage:?}] expected exactly 1 memory-pressure cancellation"
    );
    wait_for_level(&srv, PressureLevel::Normal);
    assert_eq!(mgr.used(MemoryClass::Query), 0);

    let mut verify = connect_pg(addr);
    let (rows, errs) = run_query(&mut verify, "SELECT COUNT(*) FROM heavy_t");
    assert!(errs.is_empty() && rows == 1);
    drop(verify);

    srv.shutdown().expect("shutdown server");
}

fn run_extended_portal_and_cancel_discrimination(storage: StorageKind) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            storage,
            workers: 0,
            memory_budget: Some(32 << 20),
            query_memory_limit: Some(12 << 20),
            ..Default::default()
        },
    )
    .unwrap();

    let soft_limit = 100u64 << 20;
    let injected_ws = Arc::new(AtomicU64::new(0));
    let ws_clone = Arc::clone(&injected_ws);
    let mut pcfg = MemoryPressureConfig::from_soft_limit(soft_limit);
    pcfg.min_cancel_bytes = 1; // let the suspended StreamingPortal be eligible regardless of batch size
    pcfg.cancel_cooldown = Duration::from_secs(5);
    pcfg.poll_interval = Duration::from_millis(10);
    pcfg.sample_provider = Some(Arc::new(move || MemoryPressureSample {
        live_allocated_bytes: 0,
        os_working_set_bytes: ws_clone.load(Ordering::Acquire),
    }));

    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(12 << 20),
            memory_pressure: Some(pcfg),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = srv.local_addr();

    let mut conn = connect_pg(addr);
    let (_, errs) = run_query(
        &mut conn,
        "CREATE TABLE sp_t (id BIGINT PRIMARY KEY, pad TEXT NOT NULL)",
    );
    assert!(errs.is_empty());
    let (_, errs) = run_query(
        &mut conn,
        "INSERT INTO sp_t SELECT i, repeat('z', 300) FROM generate_series(1, 1500) AS i",
    );
    assert!(errs.is_empty());

    // Prepare a statement before High pressure, open an explicit transaction, and suspend a
    // StreamingPortal (`Execute(max_rows = 1)` -> `PortalSuspended`) holding live batch memory.
    send_parse(&mut conn, "s_pre", "SELECT id, pad FROM sp_t ORDER BY id");
    send_sync(&mut conn);
    let (_, _, errs) = read_until_ready(&mut conn);
    assert!(
        errs.is_empty(),
        "[{storage:?}] Parse s_pre failed: {errs:?}"
    );

    let (_, errs) = run_query(&mut conn, "BEGIN");
    assert!(errs.is_empty());

    send_bind(&mut conn, "p_stream", "s_pre");
    send_execute(&mut conn, "p_stream", 1);
    send_sync(&mut conn);
    let (rows, suspended, errs) = read_until_ready(&mut conn);
    assert!(
        errs.is_empty() && rows == 1 && suspended,
        "[{storage:?}] expected suspended streaming portal, got rows={rows} suspended={suspended} errs={errs:?}"
    );
    wait_for_active_queries(&srv, 1);

    // 1. Under High pressure, Binding a pre-prepared SQL statement must be rejected with 53200.
    injected_ws.store(92 << 20, Ordering::Release);
    wait_for_level(&srv, PressureLevel::High);

    send_bind(&mut conn, "p_rejected", "s_pre");
    send_sync(&mut conn);
    let (_, _, errs) = read_until_ready(&mut conn);
    assert!(
        errs.iter().any(|(c, _)| c == "53200"),
        "[{storage:?}] Bind under High pressure must fail with 53200, got {errs:?}"
    );
    // Extended Query error aborts the explicit transaction; unwind with Extended Query ROLLBACK
    // (must bypass High pressure and SessionMemoryPool).
    send_parse(&mut conn, "", "ROLLBACK");
    send_bind(&mut conn, "", "");
    send_execute(&mut conn, "", 0);
    send_sync(&mut conn);
    let (_, _, errs) = read_until_ready(&mut conn);
    assert!(
        errs.is_empty(),
        "[{storage:?}] Extended Query ROLLBACK must bypass High pressure, got {errs:?}"
    );

    // 2. Re-open suspended StreamingPortal under Normal pressure, then flip Critical:
    //    the watchdog must immediately wake & unwind the suspended portal worker (active_queries -> 0)
    //    and the next Execute on that portal must report 53200 even across Sync/reset boundaries.
    injected_ws.store(0, Ordering::Release);
    wait_for_level(&srv, PressureLevel::Normal);

    let (_, errs) = run_query(&mut conn, "BEGIN");
    assert!(errs.is_empty());
    send_bind(&mut conn, "p_susp", "s_pre");
    send_execute(&mut conn, "p_susp", 1);
    send_sync(&mut conn);
    let (rows, suspended, errs) = read_until_ready(&mut conn);
    assert!(errs.is_empty() && rows == 1 && suspended);
    wait_for_active_queries(&srv, 1);

    injected_ws.store(105 << 20, Ordering::Release);
    wait_for_level(&srv, PressureLevel::Critical);
    let unwind_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < unwind_deadline {
        let snap = srv.memory_pressure_snapshot();
        if snap.cancellations_total >= 1 && snap.active_queries == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let snap = srv.memory_pressure_snapshot();
    assert!(
        snap.cancellations_total >= 1 && snap.active_queries == 0,
        "[{storage:?}] suspended StreamingPortal must unwind immediately on Critical cancel; snap={snap:?}"
    );

    send_execute(&mut conn, "p_susp", 1);
    send_sync(&mut conn);
    let (_, _, errs) = read_until_ready(&mut conn);
    assert!(
        errs.iter()
            .any(|(c, m)| c == "53200" && m.contains("memory pressure")),
        "[{storage:?}] resumed cancelled StreamingPortal must surface 53200, got {errs:?}"
    );

    // Unwind via Extended Query ROLLBACK while still at Critical pressure.
    send_parse(&mut conn, "", "ROLLBACK");
    send_bind(&mut conn, "", "");
    send_execute(&mut conn, "", 0);
    send_sync(&mut conn);
    let (_, _, errs) = read_until_ready(&mut conn);
    assert!(
        errs.is_empty(),
        "[{storage:?}] Extended Query ROLLBACK must bypass Critical pressure, got {errs:?}"
    );

    // 3. Verify CancelRequest still produces SQLSTATE 57014 (user request), distinct from 53200.
    injected_ws.store(0, Ordering::Release);
    wait_for_level(&srv, PressureLevel::Normal);

    let (mut cancel_conn, pid, secret) = connect_pg_with_key(addr);
    let cancel_thread = thread::spawn(move || {
        run_query(
            &mut cancel_conn,
            "SELECT COUNT(DISTINCT a.pad || ':' || CAST(a.id AS TEXT) || ':' || CAST(b.id AS TEXT)) \
             FROM sp_t a, sp_t b WHERE b.id <= 150",
        )
    });
    wait_for_active_queries(&srv, 1);
    send_cancel_request(addr, pid, secret);
    let (_, cancel_errs) = cancel_thread.join().expect("cancel thread panicked");
    assert!(
        cancel_errs
            .iter()
            .any(|(c, m)| c == "57014" && !m.contains("memory pressure")),
        "[{storage:?}] CancelRequest must report 57014 (not memory pressure), got {cancel_errs:?}"
    );

    drop(conn);
    srv.shutdown().expect("shutdown server");
}

#[test]
fn pgwire_memory_pressure_high_admission_and_rollback_bypass_row() {
    run_high_pressure_admission_and_rollback_bypass(StorageKind::Row);
}

#[test]
fn pgwire_memory_pressure_high_admission_and_rollback_bypass_column() {
    run_high_pressure_admission_and_rollback_bypass(StorageKind::Column);
}

#[test]
fn pgwire_memory_pressure_critical_cancels_heaviest_row() {
    run_critical_cancels_heaviest_while_lighter_survives(StorageKind::Row);
}

#[test]
fn pgwire_memory_pressure_critical_cancels_heaviest_column() {
    run_critical_cancels_heaviest_while_lighter_survives(StorageKind::Column);
}

#[test]
fn pgwire_memory_pressure_extended_and_streaming_portal_row() {
    run_extended_portal_and_cancel_discrimination(StorageKind::Row);
}

#[test]
fn pgwire_memory_pressure_extended_and_streaming_portal_column() {
    run_extended_portal_and_cancel_discrimination(StorageKind::Column);
}
