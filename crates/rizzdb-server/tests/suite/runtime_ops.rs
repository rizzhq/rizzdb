//! Integration tests for `ADR-0110` server runtime ops:
//! - Pre-auth slowloris + `max_connections` saturation with `CancelRequest` fast-path (`ADR-0105`)
//! - Two-phase `SIGTERM` graceful drain (`/readyz` `200 -> 503`, `57P01` new login
//!   rejection, immediate idle disconnect, active txn completion, clean `verify_offline`)
//! - Fast-shutdown escalation via `ShutdownController`
//! - Cooperative cancellation of `BACKUP`, `VERIFY`, `CHECKPOINT`, and `COMPACT`
//! - Real OS `SIGTERM` delivery to the `rizzdb-server` binary with zero `orphan_file` findings.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use rizzdb::{Database, DatabaseConfig, VerifyOptions};
use rizzdb_core::Error;
use rizzdb_server::{Server, ServerConfig};
use tempfile::tempdir;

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

fn connect_pg(addr: SocketAddr) -> (TcpStream, u32, u32) {
    let mut s = TcpStream::connect(addr).expect("connect pgwire");
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    send_startup(&mut s);
    let mut key = (0u32, 0u32);
    loop {
        let (tag, body) = read_frame(&mut s).expect("expected frame during startup");
        match tag {
            b'K' => {
                key = (
                    u32::from_be_bytes(body[0..4].try_into().unwrap()),
                    u32::from_be_bytes(body[4..8].try_into().unwrap()),
                );
            }
            b'Z' => return (s, key.0, key.1),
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

fn read_query_errors(stream: &mut TcpStream) -> Vec<String> {
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(stream) {
        if tag == b'E'
            && let Some(code) = extract_sqlstate(&body)
        {
            errs.push(code);
        }
        if tag == b'Z' {
            break;
        }
    }
    errs
}

fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect http");
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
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

#[test]
fn cancel_request_fast_path_under_max_connections_and_slowloris_pre_auth() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(1),
            max_pre_auth_connections: Some(2),
            statement_timeout: Some(Duration::from_secs(15)),
            shutdown_drain_timeout: Duration::from_secs(1),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    // 1. Saturate max_connections = 1 with an authenticated client.
    let (mut c1, pid, secret_key) = connect_pg(addr);

    // 2. Saturate max_pre_auth_connections = 2 with 4 slowloris sockets dripping 2 bytes.
    let mut slowloris = Vec::new();
    for _ in 0..4 {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(&[0x00, 0x00]).unwrap();
        s.flush().unwrap();
        slowloris.push(s);
    }

    // 3. Verify a normal new Startup is rejected with 53300 while saturated.
    {
        let mut rej = TcpStream::connect(addr).unwrap();
        rej.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        send_startup(&mut rej);
        let (tag, body) = read_frame(&mut rej).expect("expected 53300 FATAL");
        assert_eq!(tag, b'E');
        assert_eq!(extract_sqlstate(&body).as_deref(), Some("53300"));
    }

    // 4. Launch a slow recursive CTE on c1.
    let query_thread = thread::spawn(move || {
        send_simple_query(
            &mut c1,
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 2000000) SELECT sum(n) FROM t",
        );
        let errs = read_query_errors(&mut c1);
        (c1, errs)
    });

    // Give the query a moment to start executing.
    thread::sleep(Duration::from_millis(40));

    // 5. Send CancelRequest on a fresh socket — must succeed on the inline fast-path despite
    //    both max_connections and max_pre_auth_connections being saturated.
    let t0 = Instant::now();
    {
        let mut cancel = TcpStream::connect(addr).unwrap();
        let mut pkt = Vec::with_capacity(16);
        pkt.extend_from_slice(&16_i32.to_be_bytes());
        pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
        pkt.extend_from_slice(&pid.to_be_bytes());
        pkt.extend_from_slice(&secret_key.to_be_bytes());
        cancel.write_all(&pkt).unwrap();
        cancel.flush().unwrap();
    }

    let (mut c1, errs) = query_thread.join().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "CancelRequest should cancel promptly, took {:?}",
        t0.elapsed()
    );
    assert_eq!(errs, vec!["57014".to_owned()]);

    // Cleanly terminate c1 and drop slowloris sockets before shutdown.
    c1.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
    drop(c1);
    drop(slowloris);
    handle.shutdown().unwrap();
}

#[test]
fn two_phase_graceful_drain_readyz_57p01_idle_close_and_active_txn_completion() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            shutdown_drain_timeout: Duration::from_secs(5),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    let maddr = handle.metrics_addr().unwrap();

    let http_head = |addr: SocketAddr, path: &str| -> (u16, String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let mut buf = String::new();
        s.read_to_string(&mut buf).unwrap();
        let (head, body) = buf.split_once("\r\n\r\n").unwrap();
        let code: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (code, head.to_owned(), body.to_owned())
    };

    // 1. Probes are healthy and ready before drain (both GET and HEAD).
    assert_eq!(http_get(maddr, "/healthz").0, 200);
    assert_eq!(http_get(maddr, "/readyz").0, 200);
    let (code, head, body) = http_head(maddr, "/healthz");
    assert_eq!(code, 200);
    assert!(
        head.contains("Content-Length: 3"),
        "unexpected head: {head}"
    );
    assert!(body.is_empty(), "HEAD /healthz must return empty body");
    let (code, head, body) = http_head(maddr, "/readyz");
    assert_eq!(code, 200);
    assert!(
        head.contains("Content-Length: 6"),
        "unexpected head: {head}"
    );
    assert!(body.is_empty(), "HEAD /readyz must return empty body");

    // 2. Create table, connect idle client A and in-transaction client B.
    let (mut idle_c, _, _) = connect_pg(addr);
    send_simple_query(&mut idle_c, "CREATE TABLE drain_t (id INT PRIMARY KEY)");
    assert!(read_query_errors(&mut idle_c).is_empty());

    let (mut txn_c, _, _) = connect_pg(addr);
    send_simple_query(&mut txn_c, "BEGIN; INSERT INTO drain_t VALUES (42);");
    assert!(read_query_errors(&mut txn_c).is_empty());

    // 3. Start two-phase graceful shutdown on a background thread.
    let shutdown_t = thread::spawn(move || handle.shutdown());

    // Wait until /readyz flips to 503 while /healthz stays 200.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let (code, _) = http_get(maddr, "/readyz");
        if code == 503 {
            break;
        }
        assert!(Instant::now() < deadline, "/readyz did not flip to 503");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(http_get(maddr, "/healthz").0, 200);
    let (code, _, body) = http_head(maddr, "/readyz");
    assert_eq!(code, 503);
    assert!(
        body.is_empty(),
        "HEAD /readyz draining must return empty body"
    );
    let (code, _, body) = http_head(maddr, "/healthz");
    assert_eq!(code, 200);
    assert!(
        body.is_empty(),
        "HEAD /healthz draining must return empty body"
    );

    // 4. New logins during drain must be rejected with 57P01.
    {
        let mut new_c = TcpStream::connect(addr).unwrap();
        new_c
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        send_startup(&mut new_c);
        let (tag, body) = read_frame(&mut new_c).expect("expected 57P01 FATAL");
        assert_eq!(tag, b'E');
        assert_eq!(extract_sqlstate(&body).as_deref(), Some("57P01"));
    }

    // 5. Idle client A is woken immediately and receives 57P01 FATAL (or EOF).
    idle_c
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    if let Some((tag, body)) = read_frame(&mut idle_c) {
        assert_eq!(tag, b'E');
        assert_eq!(extract_sqlstate(&body).as_deref(), Some("57P01"));
    }
    drop(idle_c);

    // 6. Active transaction on client B completes and commits cleanly during the drain window.
    send_simple_query(&mut txn_c, "COMMIT;");
    assert!(read_query_errors(&mut txn_c).is_empty());
    drop(txn_c);

    // 7. Shutdown finishes cleanly well before the 5s cap.
    shutdown_t.join().unwrap().unwrap();

    // 8. Offline verify reports 0 findings (0 orphan_file) and row 42 is durable.
    let report = Database::verify_offline(
        dir.path(),
        DatabaseConfig::embedded(),
        VerifyOptions::default(),
    )
    .unwrap();
    assert!(report.is_ok(), "verify findings: {:?}", report.findings);
    let reopened = Database::open(dir.path()).unwrap();
    let rows = reopened.query("SELECT id FROM drain_t").unwrap();
    assert_eq!(rows.len(), 1);
    reopened.close().unwrap();
}

#[test]
fn graceful_drain_fast_shutdown_escalation_cancels_stuck_txn() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            shutdown_drain_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    let maddr = handle.metrics_addr().unwrap();
    let ctrl = handle.shutdown_controller().unwrap();

    let (mut stuck_c, _, _) = connect_pg(addr);
    send_simple_query(&mut stuck_c, "CREATE TABLE esc_t (id INT PRIMARY KEY)");
    assert!(read_query_errors(&mut stuck_c).is_empty());
    send_simple_query(&mut stuck_c, "BEGIN; INSERT INTO esc_t VALUES (99);");
    assert!(read_query_errors(&mut stuck_c).is_empty());

    let t0 = Instant::now();
    let shutdown_t = thread::spawn(move || handle.shutdown());

    // Wait for drain phase to begin, then escalate (simulating second SIGTERM / SIGINT).
    let deadline = Instant::now() + Duration::from_secs(2);
    while http_get(maddr, "/readyz").0 != 503 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    ctrl.escalate_fast_shutdown();
    shutdown_t.join().unwrap().unwrap();
    drop(stuck_c);

    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "escalated fast shutdown should not wait for 30s drain timeout, took {:?}",
        t0.elapsed()
    );

    // Uncommitted row 99 must be rolled back and verify_offline must be clean.
    let report = Database::verify_offline(
        dir.path(),
        DatabaseConfig::embedded(),
        VerifyOptions::default(),
    )
    .unwrap();
    assert!(report.is_ok(), "verify findings: {:?}", report.findings);
    let reopened = Database::open(dir.path()).unwrap();
    assert_eq!(reopened.query("SELECT id FROM esc_t").unwrap().len(), 0);
    reopened.close().unwrap();
}

#[test]
fn cooperative_cancel_on_maintenance_commands() {
    let dir = tempdir().unwrap();
    let backup_dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE m_t (id INT PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO m_t VALUES (1)").unwrap();

    let cancel = Arc::new(AtomicBool::new(true));
    let engine = db.engine_arc();

    let backup_vfs: Arc<dyn rizzdb_log::Vfs> =
        Arc::new(rizzdb_log::StdVfs::new(backup_dir.path()).unwrap());
    assert!(matches!(
        engine.backup_cancellable(
            backup_vfs,
            rizzdb_txn::BackupOptions::default(),
            Some(&cancel)
        ),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        engine.verify_cancellable(
            VerifyOptions::default(),
            Some(Arc::new(AtomicBool::new(true)))
        ),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        engine.checkpoint_flushing_cancellable(Some(&cancel)),
        Err(Error::QueryCancelled { .. })
    ));
    db.close().unwrap();
}

#[cfg(unix)]
#[test]
fn real_binary_sigterm_exits_cleanly_with_zero_orphans() {
    use std::process::{Command, Stdio};

    let dir = tempdir().unwrap();
    let bin = std::env::var("NEXTEST_BIN_EXE_rizzdb-server")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_rizzdb-server").to_owned());
    let mut child = Command::new(&bin)
        .args([
            "--data",
            dir.path().to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--metrics-listen",
            "127.0.0.1:0",
            "--shutdown-drain-secs",
            "5",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rizzdb-server");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut listen_addr: Option<SocketAddr> = None;
    let mut metrics_addr: Option<SocketAddr> = None;
    for _ in 0..5 {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if let Some(addr_str) = trimmed.strip_prefix("rizzdb-server listening on ") {
            listen_addr = Some(addr_str.parse().expect("parse listen addr"));
        } else if let Some(rest) = trimmed.strip_prefix("rizzdb-server metrics on http://")
            && let Some(addr_str) = rest.strip_suffix("/metrics")
        {
            metrics_addr = Some(addr_str.parse().expect("parse metrics addr"));
        }
        if listen_addr.is_some() && metrics_addr.is_some() {
            break;
        }
    }
    let addr = listen_addr.expect("server did not print listening address");
    let maddr = metrics_addr.expect("server did not print metrics address");

    let (mut c, _, _) = connect_pg(addr);
    send_simple_query(
        &mut c,
        "CREATE TABLE sig_t (id INT PRIMARY KEY); INSERT INTO sig_t VALUES (7);",
    );
    assert!(read_query_errors(&mut c).is_empty());
    c.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
    drop(c);

    // Verify the real CLI binary auto-sized memory limits and wired --data storage telemetry.
    let (metrics_status, prom) = http_get(maddr, "/metrics");
    assert_eq!(metrics_status, 200, "{prom}");
    assert!(prom.contains("process_start_time_seconds"), "{prom}");
    assert!(prom.contains("rizzdb_storage_db_total_bytes"), "{prom}");
    #[cfg(target_os = "linux")]
    {
        assert!(prom.contains("rizzdb_runtime_memory_limit_bytes"), "{prom}");
        assert!(prom.contains("rizzdb_memory_soft_limit_bytes"), "{prom}");
    }

    // Send real OS SIGTERM.
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(status.success());

    let exit = child.wait().expect("wait for rizzdb-server");
    assert!(exit.success(), "rizzdb-server exited with {exit:?}");

    // Verify clean shutdown via `rizzdb-server verify --data`.
    let verify = Command::new(&bin)
        .args(["verify", "--data", dir.path().to_str().unwrap()])
        .output()
        .expect("run verify");
    assert!(
        verify.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn scram_unknown_user_gets_deterministic_mock_salt_and_fails_28p01() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(rizzdb_server::AuthConfig::scram_sha256(
                Some("admin".to_owned()),
                "topsecret",
            )),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let probe_salt = |user: &str| -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0");
        body.extend_from_slice(user.as_bytes());
        body.extend_from_slice(b"\0database\0rizzdb\0\0");
        let len = i32::try_from(body.len() + 4).unwrap();
        s.write_all(&len.to_be_bytes()).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();

        // Expect AuthenticationSASL (tag 'R', auth code 10).
        let (tag, rbody) = read_frame(&mut s).unwrap();
        assert_eq!(tag, b'R');
        assert_eq!(i32::from_be_bytes(rbody[0..4].try_into().unwrap()), 10);

        // Send SASLInitialResponse for SCRAM-SHA-256.
        let cfirst = b"n,,n=,r=clientnonce123";
        let mut init = Vec::new();
        init.extend_from_slice(b"SCRAM-SHA-256\0");
        init.extend_from_slice(&(i32::try_from(cfirst.len()).unwrap()).to_be_bytes());
        init.extend_from_slice(cfirst);
        let init_len = i32::try_from(init.len() + 4).unwrap();
        s.write_all(b"p").unwrap();
        s.write_all(&init_len.to_be_bytes()).unwrap();
        s.write_all(&init).unwrap();
        s.flush().unwrap();

        // Expect AuthenticationSASLContinue (tag 'R', auth code 11) with server-first.
        let (tag, cbody) = read_frame(&mut s).unwrap();
        assert_eq!(tag, b'R');
        assert_eq!(i32::from_be_bytes(cbody[0..4].try_into().unwrap()), 11);
        let sfirst = std::str::from_utf8(&cbody[4..]).unwrap().to_owned();
        let salt = sfirst
            .split(',')
            .find_map(|p| p.strip_prefix("s="))
            .expect("server-first must contain s=")
            .to_owned();
        let full_nonce = sfirst
            .split(',')
            .find_map(|p| p.strip_prefix("r="))
            .expect("server-first must contain r=");

        // Send dummy client-final and verify server rejects with 28P01.
        let cfinal =
            format!("c=biws,r={full_nonce},p=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        let cf_len = i32::try_from(cfinal.len() + 4).unwrap();
        s.write_all(b"p").unwrap();
        s.write_all(&cf_len.to_be_bytes()).unwrap();
        s.write_all(cfinal.as_bytes()).unwrap();
        s.flush().unwrap();

        let (etag, ebody) = read_frame(&mut s).unwrap();
        assert_eq!(etag, b'E');
        assert_eq!(extract_sqlstate(&ebody).as_deref(), Some("28P01"));
        salt
    };

    let ghost1 = probe_salt("ghost");
    let ghost2 = probe_salt("ghost");
    let other = probe_salt("other_ghost");
    let admin = probe_salt("admin");
    assert_eq!(
        ghost1, ghost2,
        "unknown user must receive deterministic mock salt"
    );
    assert_ne!(
        ghost1, other,
        "distinct unknown users must get distinct mock salts"
    );
    assert_ne!(ghost1, admin);

    handle.shutdown().unwrap();
}

#[test]
fn metered_large_wire_frame_rejected_with_53200_under_tight_pool() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(128 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let (mut s, _, _) = connect_pg(handle.local_addr());

    // Send a 256 KiB Simple Query frame — exceeds the 128 KiB QueryMemoryPool before heap read;
    // the server drains unread bytes into a stack buffer and replies with recoverable 53200.
    let payload = vec![b' '; 256 * 1024];
    let declared_len = i32::try_from(payload.len() + 4).unwrap();
    s.write_all(b"Q").unwrap();
    s.write_all(&declared_len.to_be_bytes()).unwrap();
    s.write_all(&payload).unwrap();
    s.flush().unwrap();

    let errs = read_query_errors(&mut s);
    assert_eq!(errs, vec!["53200".to_owned()]);

    // Connection stays alive and usable after the recoverable 53200.
    send_simple_query(&mut s, "SELECT 1");
    let errs2 = read_query_errors(&mut s);
    assert!(
        errs2.is_empty(),
        "follow-up query should succeed: {errs2:?}"
    );

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn parse_respects_statement_timeout() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            statement_timeout: Some(Duration::ZERO),
            ..Default::default()
        },
    )
    .unwrap();
    let (mut s, _, _) = connect_pg(handle.local_addr());

    // Send Parse ('P') + Sync ('S').
    let mut pbody = Vec::new();
    pbody.extend_from_slice(b"\0SELECT 1\0");
    pbody.extend_from_slice(&0_i16.to_be_bytes());
    let plen = i32::try_from(pbody.len() + 4).unwrap();
    s.write_all(b"P").unwrap();
    s.write_all(&plen.to_be_bytes()).unwrap();
    s.write_all(&pbody).unwrap();
    s.write_all(b"S").unwrap();
    s.write_all(&4_i32.to_be_bytes()).unwrap();
    s.flush().unwrap();

    let errs = read_query_errors(&mut s);
    assert_eq!(errs, vec!["57014".to_owned()]);
    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn streaming_portal_max_rows_streams_under_tight_memory_budget_and_releases_on_close() {
    let db = Database::in_memory().unwrap();
    db.execute("CREATE TABLE big_stream (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)")
        .unwrap();
    let pad = "x".repeat(2048);
    // 2,000 rows × 2 KiB ≈ 4 MiB total — far exceeds the 512 KiB QueryMemoryPool if materialized.
    let rows: Vec<Vec<rizzdb::Value>> = (1..=2_000_i64)
        .map(|i| vec![rizzdb::Value::Int64(i), rizzdb::Value::text(&pad)])
        .collect();
    db.bulk_load("big_stream", rows).unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(512 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let (mut s, _, _) = connect_pg(handle.local_addr());

    // Open explicit txn so named portal stays alive across Syncs.
    send_simple_query(&mut s, "BEGIN");
    assert!(read_query_errors(&mut s).is_empty());

    // Parse + Bind named portal `p_stream`.
    let mut pbody = Vec::new();
    pbody.extend_from_slice(b"s_stream\0SELECT id, payload FROM big_stream\0");
    pbody.extend_from_slice(&0_i16.to_be_bytes());
    let plen = i32::try_from(pbody.len() + 4).unwrap();
    s.write_all(b"P").unwrap();
    s.write_all(&plen.to_be_bytes()).unwrap();
    s.write_all(&pbody).unwrap();

    let mut bbody = Vec::new();
    bbody.extend_from_slice(b"p_stream\0s_stream\0");
    bbody.extend_from_slice(&0_i16.to_be_bytes());
    bbody.extend_from_slice(&0_i16.to_be_bytes());
    bbody.extend_from_slice(&0_i16.to_be_bytes());
    let blen = i32::try_from(bbody.len() + 4).unwrap();
    s.write_all(b"B").unwrap();
    s.write_all(&blen.to_be_bytes()).unwrap();
    s.write_all(&bbody).unwrap();

    // Fetch 10 rows via Execute(max_rows = 10) + Sync — must succeed with PortalSuspended ('s')
    // under the 512 KiB pool without materializing the 4 MiB result set.
    let mut ebody = Vec::new();
    ebody.extend_from_slice(b"p_stream\0");
    ebody.extend_from_slice(&10_i32.to_be_bytes());
    let elen = i32::try_from(ebody.len() + 4).unwrap();
    s.write_all(b"E").unwrap();
    s.write_all(&elen.to_be_bytes()).unwrap();
    s.write_all(&ebody).unwrap();
    s.write_all(b"S").unwrap();
    s.write_all(&4_i32.to_be_bytes()).unwrap();
    s.flush().unwrap();

    let mut data_rows = 0usize;
    let mut saw_suspended = false;
    loop {
        let (tag, body) = read_frame(&mut s).unwrap();
        match tag {
            b'D' => data_rows += 1,
            b's' => saw_suspended = true,
            b'E' => panic!(
                "streaming Execute(10) failed unexpectedly: {:?}",
                extract_sqlstate(&body)
            ),
            b'Z' => break,
            _ => {}
        }
    }
    assert_eq!(data_rows, 10);
    assert!(saw_suspended, "expected PortalSuspended ('s')");

    // Close portal and prepared statement; verify pool memory returns to 0 immediately.
    let mut cbody = Vec::new();
    cbody.push(b'P');
    cbody.extend_from_slice(b"p_stream\0");
    let clen = i32::try_from(cbody.len() + 4).unwrap();
    s.write_all(b"C").unwrap();
    s.write_all(&clen.to_be_bytes()).unwrap();
    s.write_all(&cbody).unwrap();

    let mut sbody = Vec::new();
    sbody.push(b'S');
    sbody.extend_from_slice(b"s_stream\0");
    let slen = i32::try_from(sbody.len() + 4).unwrap();
    s.write_all(b"C").unwrap();
    s.write_all(&slen.to_be_bytes()).unwrap();
    s.write_all(&sbody).unwrap();
    s.write_all(b"S").unwrap();
    s.write_all(&4_i32.to_be_bytes()).unwrap();
    s.flush().unwrap();
    assert!(read_query_errors(&mut s).is_empty());

    assert_eq!(
        handle.database_metrics().query_memory_used_bytes,
        0,
        "closing streaming portal and statement must release memory immediately"
    );

    send_simple_query(&mut s, "COMMIT");
    assert!(read_query_errors(&mut s).is_empty());
    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn isolation_level_and_read_only_enforced_across_startup_options_and_set() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let try_startup = |extra: &[(&str, &str)]| -> std::result::Result<TcpStream, String> {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0");
        for (k, v) in extra {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let len = i32::try_from(body.len() + 4).unwrap();
        s.write_all(&len.to_be_bytes()).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        loop {
            let (tag, rbody) = read_frame(&mut s).unwrap();
            match tag {
                b'E' => return Err(extract_sqlstate(&rbody).unwrap_or_default()),
                b'Z' => return Ok(s),
                _ => {}
            }
        }
    };

    // 1. Startup parameters and `options` reject unsupported isolation levels with 0A000.
    for bad in [
        ("default_transaction_isolation", "serializable"),
        ("default_transaction_isolation", "read committed"),
        ("transaction_isolation", "read uncommitted"),
        ("options", "-c default_transaction_isolation=serializable"),
    ] {
        let err = try_startup(&[bad]).unwrap_err();
        assert_eq!(err, "0A000", "expected 0A000 for startup param {bad:?}");
    }

    // 2. Startup parameters and `options` accept REPEATABLE READ and default_transaction_read_only=on/off.
    let _ro_startup = try_startup(&[
        ("default_transaction_read_only", "on"),
        ("options", "--default_transaction_read_only=on"),
    ])
    .expect("default_transaction_read_only=on startup should succeed");
    let mut s = try_startup(&[
        ("default_transaction_isolation", "repeatable read"),
        ("default_transaction_read_only", "off"),
        (
            "options",
            "-c default_transaction_isolation=repeatable\\ read --default_transaction_read_only=off",
        ),
    ])
    .expect("repeatable read + read_only=off startup should succeed");

    // 3. SET / SET TRANSACTION / SET SESSION CHARACTERISTICS / BEGIN accept REPEATABLE READ, READ ONLY & READ WRITE.
    for ok_sql in [
        "SET default_transaction_isolation = 'repeatable read'",
        "SET default_transaction_read_only = on",
        "SET default_transaction_read_only = off",
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ WRITE",
        "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "COMMIT",
        "BEGIN ISOLATION LEVEL REPEATABLE READ",
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ WRITE",
        "COMMIT",
    ] {
        send_simple_query(&mut s, ok_sql);
        let errs = read_query_errors(&mut s);
        assert!(errs.is_empty(), "{ok_sql} failed unexpectedly: {errs:?}");
    }

    // 4. Unsupported isolation levels still fail with 0A000.
    for bad_sql in [
        "SET default_transaction_isolation = 'serializable'",
        "SET default_transaction_isolation = 'read committed'",
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
    ] {
        send_simple_query(&mut s, bad_sql);
        let errs = read_query_errors(&mut s);
        assert_eq!(
            errs,
            vec!["0A000".to_owned()],
            "expected 0A000 for {bad_sql}"
        );
    }

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn connection_thread_survives_parser_depth_limits_in_debug_builds() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let (mut s, _, _) = connect_pg(handle.local_addr());

    // 1. 60 nested derived tables (must either succeed or fail cleanly without stack overflow).
    let mut nested = "SELECT 1 AS x".to_owned();
    for i in 0..60 {
        nested = format!("SELECT x FROM ({nested}) AS d{i}");
    }
    send_simple_query(&mut s, &nested);
    let _ = read_query_errors(&mut s);

    // 2. 180 `||` concatenation operands.
    let concat_sql = format!(
        "SELECT {}",
        std::iter::repeat_n("'a'", 180)
            .collect::<Vec<_>>()
            .join(" || ")
    );
    send_simple_query(&mut s, &concat_sql);
    let errs = read_query_errors(&mut s);
    assert!(errs.is_empty(), "180 || operands failed: {errs:?}");

    // 3. 200 arithmetic `+` operands.
    let arith_sql = format!(
        "SELECT {}",
        std::iter::repeat_n("1", 200)
            .collect::<Vec<_>>()
            .join(" + ")
    );
    send_simple_query(&mut s, &arith_sql);
    let errs = read_query_errors(&mut s);
    assert!(errs.is_empty(), "200 + operands failed: {errs:?}");

    // 4. 200 chained casts.
    let mut cast_expr = "1".to_owned();
    for _ in 0..200 {
        cast_expr = format!("({cast_expr})::INT");
    }
    send_simple_query(&mut s, &format!("SELECT {cast_expr}"));
    let _ = read_query_errors(&mut s);

    // Connection remains healthy after all depth-limit queries.
    send_simple_query(&mut s, "SELECT 42");
    assert!(read_query_errors(&mut s).is_empty());

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn copy_from_stdin_meters_large_frames_and_drains_without_oom_bypass() {
    let db = Database::in_memory_with(DatabaseConfig {
        query_memory_limit: Some(128 * 1024),
        ..Default::default()
    })
    .unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();

    let mut s = TcpStream::connect(handle.local_addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    send_startup(&mut s);
    loop {
        let (tag, _) = read_frame(&mut s).unwrap();
        if tag == b'Z' {
            break;
        }
    }

    send_simple_query(
        &mut s,
        "CREATE TABLE bulk_t (id INT PRIMARY KEY, body TEXT)",
    );
    assert!(read_query_errors(&mut s).is_empty());

    send_simple_query(&mut s, "COPY bulk_t FROM STDIN");
    let (tag, _) = read_frame(&mut s).unwrap();
    assert_eq!(tag, b'G', "expected CopyInResponse");

    // Send a 256 KiB CopyData frame (exceeds 128 KiB QueryMemoryPool) followed by CopyDone.
    let mut payload = b"1\t".to_vec();
    payload.extend(std::iter::repeat_n(b'x', 256 * 1024));
    payload.push(b'\n');
    let len = i32::try_from(payload.len() + 4).unwrap();
    s.write_all(b"d").unwrap();
    s.write_all(&len.to_be_bytes()).unwrap();
    s.write_all(&payload).unwrap();
    // Send CopyDone so drain_until_done completes cleanly on the wire.
    s.write_all(&[b'c', 0, 0, 0, 4]).unwrap();
    s.flush().unwrap();

    let errs = read_query_errors(&mut s);
    assert!(
        errs.iter().any(|code| code == "53200"),
        "expected 53200 MemoryBudgetExceeded from metered COPY frame, got {errs:?}"
    );

    // Session framing stays synchronized and usable after COPY OOM drain.
    send_simple_query(&mut s, "SELECT 1");
    assert!(read_query_errors(&mut s).is_empty());

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn http_ops_drains_multiline_headers_cleanly() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let metrics_addr = handle.metrics_addr().unwrap();

    let mut s = TcpStream::connect(metrics_addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!(
        "GET /readyz HTTP/1.1\r\nHost: {metrics_addr}\r\nUser-Agent: kube-probe/1.31\r\nAccept: */*\r\nX-Extra-Padding: {}\r\n\r\n",
        "a".repeat(1024)
    );
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();

    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    assert!(
        resp.starts_with("HTTP/1.1 200 OK"),
        "unexpected resp: {resp}"
    );
    assert!(resp.ends_with("ready\n"), "unexpected body: {resp}");

    handle.shutdown().unwrap();
}

#[test]
fn pgwire_backup_statement_timeout_cancel_and_shutdown() {
    use rizzdb_txn::BackupPoint;
    use std::sync::mpsc;

    fn extract_sqlstate_and_msg(body: &[u8]) -> (String, String) {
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

    fn read_error_details(stream: &mut TcpStream) -> Vec<(String, String)> {
        let mut errs = Vec::new();
        while let Some((tag, body)) = read_frame(stream) {
            match tag {
                b'E' => errs.push(extract_sqlstate_and_msg(&body)),
                b'Z' => break,
                _ => {}
            }
        }
        errs
    }

    fn assert_no_manifest_or_data_files(dir: &std::path::Path) {
        if !dir.exists() {
            return;
        }
        let entries: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            entries.iter().all(|n| n == rizzdb_log::LOCK_FILE),
            "expected at most LOCK in {}, found {entries:?}",
            dir.display()
        );
    }

    let data_dir = tempdir().unwrap();
    let backup_root = tempdir().unwrap();
    let db = Database::create_with(data_dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE bk_t (id INT PRIMARY KEY, v TEXT NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO bk_t VALUES (1, 'alpha'), (2, 'beta')")
        .unwrap();
    let engine = db.engine_arc();
    engine.checkpoint_flushing().unwrap();

    // 1. statement_timeout cancels BACKUP TO with 57014 and cleans up partial files.
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            backup_root: Some(backup_root.path().to_path_buf()),
            allow_maintenance: true,
            statement_timeout: Some(Duration::from_millis(80)),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let slept = Arc::new(AtomicBool::new(false));
    let slept_hook = Arc::clone(&slept);
    engine.set_backup_hook(Some(Arc::new(move |_eng, point| {
        if matches!(point, BackupPoint::Export(_))
            && !slept_hook.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            thread::sleep(Duration::from_millis(250));
        }
    })));
    let (mut c, _, _) = connect_pg(addr);
    send_simple_query(&mut c, "BACKUP TO 'timeout_snap'");
    let errs = read_error_details(&mut c);
    engine.set_backup_hook(None);
    drop(engine);
    assert_eq!(errs.len(), 1, "expected timeout error, got {errs:?}");
    assert_eq!(errs[0].0, "57014", "got {errs:?}");
    assert_no_manifest_or_data_files(&backup_root.path().join("timeout_snap"));
    c.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
    drop(c);
    handle.shutdown().unwrap();

    // 2. CancelRequest cancels BACKUP TO with 57014 and cleans up partial files.
    let db = Database::open(data_dir.path()).unwrap();
    let engine = db.engine_arc();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            backup_root: Some(backup_root.path().to_path_buf()),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    engine.set_backup_hook(Some(Arc::new(move |_eng, point| {
        if matches!(point, BackupPoint::Export(_))
            && let Some(tx) = entered_tx.lock().unwrap().take()
        {
            let _ = tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    })));

    let (mut c, pid, secret) = connect_pg(addr);
    let q = thread::spawn(move || {
        send_simple_query(&mut c, "BACKUP TO 'cancel_snap'");
        let errs = read_error_details(&mut c);
        (c, errs)
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    {
        let mut cancel = TcpStream::connect(addr).unwrap();
        let mut pkt = Vec::with_capacity(16);
        pkt.extend_from_slice(&16_i32.to_be_bytes());
        pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
        pkt.extend_from_slice(&pid.to_be_bytes());
        pkt.extend_from_slice(&secret.to_be_bytes());
        cancel.write_all(&pkt).unwrap();
        cancel.flush().unwrap();
        let _ = cancel.read(&mut [0u8; 1]);
    }
    let _ = release_tx.send(());
    let (mut c, errs) = q.join().unwrap();
    engine.set_backup_hook(None);
    drop(engine);
    assert_eq!(errs.len(), 1, "expected cancel error, got {errs:?}");
    assert_eq!(errs[0].0, "57014", "got {errs:?}");
    assert_no_manifest_or_data_files(&backup_root.path().join("cancel_snap"));
    c.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
    drop(c);
    handle.shutdown().unwrap();

    // 3. Fast shutdown (SIGTERM escalation) aborts BACKUP TO and cleans up partial files.
    let db = Database::open(data_dir.path()).unwrap();
    let engine = db.engine_arc();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            backup_root: Some(backup_root.path().to_path_buf()),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    engine.set_backup_hook(Some(Arc::new(move |_eng, point| {
        if matches!(point, BackupPoint::Export(_))
            && let Some(tx) = entered_tx.lock().unwrap().take()
        {
            let _ = tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    })));

    let (mut c, _, _) = connect_pg(addr);
    let q = thread::spawn(move || {
        send_simple_query(&mut c, "BACKUP TO 'shutdown_snap'");
        read_error_details(&mut c)
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    handle
        .shutdown_controller()
        .unwrap()
        .escalate_fast_shutdown();
    let _ = release_tx.send(());
    let errs = q.join().unwrap();
    handle.shutdown_fast().unwrap();
    engine.set_backup_hook(None);
    drop(engine);
    // ClientStream::check_write_abort drops the socket once `shutdown` is true, so the client
    // observes either an immediate disconnect or the single 57014 shutdown error frame.
    if !errs.is_empty() {
        assert_eq!(
            errs.len(),
            1,
            "expected single shutdown error, got {errs:?}"
        );
        assert_eq!(errs[0].0, "57014", "got {errs:?}");
        assert!(
            errs[0].1.contains("server shutdown"),
            "expected shutdown cancel message, got {errs:?}"
        );
    }
    assert_no_manifest_or_data_files(&backup_root.path().join("shutdown_snap"));
}

#[test]
fn pgwire_verify_statement_timeout_cancel_shutdown_and_tracking() {
    use std::sync::mpsc;

    fn extract_sqlstate_and_msg(body: &[u8]) -> (String, String) {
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

    fn read_error_details(stream: &mut TcpStream) -> (Vec<(String, String)>, bool) {
        let mut errs = Vec::new();
        let mut saw_command_complete = false;
        while let Some((tag, body)) = read_frame(stream) {
            match tag {
                b'E' => errs.push(extract_sqlstate_and_msg(&body)),
                b'C' => saw_command_complete = true,
                b'Z' => break,
                _ => {}
            }
        }
        (errs, saw_command_complete)
    }

    let data_dir = tempdir().unwrap();
    let db = Database::create_with(data_dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE vf_t (id INT PRIMARY KEY, v TEXT NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO vf_t VALUES (1, 'alpha'), (2, 'beta')")
        .unwrap();
    let engine = db.engine_arc();
    engine.checkpoint_flushing().unwrap();

    // 1. statement_timeout cancels VERIFY DATABASE with 57014.
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            statement_timeout: Some(Duration::from_millis(80)),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let slept = Arc::new(AtomicBool::new(false));
    let slept_hook = Arc::clone(&slept);
    engine.set_verify_hook(Some(Arc::new(move || {
        if !slept_hook.swap(true, std::sync::atomic::Ordering::AcqRel) {
            thread::sleep(Duration::from_millis(250));
        }
    })));
    let (mut c, _, _) = connect_pg(addr);
    send_simple_query(&mut c, "VERIFY DATABASE");
    let (errs, saw_complete) = read_error_details(&mut c);
    engine.set_verify_hook(None);
    drop(engine);
    assert!(!saw_complete, "timeout must abort VERIFY DATABASE");
    assert_eq!(errs.len(), 1, "expected timeout error, got {errs:?}");
    assert_eq!(errs[0].0, "57014", "got {errs:?}");
    assert!(
        errs[0].1.to_lowercase().contains("timeout"),
        "expected timeout message, got {errs:?}"
    );
    assert_eq!(handle.memory_pressure_snapshot().active_queries, 0);
    c.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
    drop(c);
    handle.shutdown().unwrap();

    // 2. CancelRequest cancels VERIFY DATABASE with 57014 while registered in active_queries.
    let db = Database::open(data_dir.path()).unwrap();
    let engine = db.engine_arc();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    engine.set_verify_hook(Some(Arc::new(move || {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    })));

    let (mut c, pid, secret) = connect_pg(addr);
    let q = thread::spawn(move || {
        send_simple_query(&mut c, "VERIFY DATABASE");
        let (errs, saw_complete) = read_error_details(&mut c);
        (c, errs, saw_complete)
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        handle.memory_pressure_snapshot().active_queries,
        1,
        "VERIFY DATABASE must register via pressure.enter_query"
    );
    {
        let mut cancel = TcpStream::connect(addr).unwrap();
        let mut pkt = Vec::with_capacity(16);
        pkt.extend_from_slice(&16_i32.to_be_bytes());
        pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
        pkt.extend_from_slice(&pid.to_be_bytes());
        pkt.extend_from_slice(&secret.to_be_bytes());
        cancel.write_all(&pkt).unwrap();
        cancel.flush().unwrap();
        let _ = cancel.read(&mut [0u8; 1]);
    }
    let _ = release_tx.send(());
    let (mut c, errs, saw_complete) = q.join().unwrap();
    engine.set_verify_hook(None);
    drop(engine);
    assert!(!saw_complete, "CancelRequest must abort VERIFY DATABASE");
    assert_eq!(errs.len(), 1, "expected cancel error, got {errs:?}");
    assert_eq!(errs[0].0, "57014", "got {errs:?}");
    assert!(
        errs[0].1.to_lowercase().contains("user request"),
        "expected user request cancel message, got {errs:?}"
    );
    assert_eq!(handle.memory_pressure_snapshot().active_queries, 0);
    c.write_all(&[b'X', 0, 0, 0, 4]).unwrap();
    drop(c);
    handle.shutdown().unwrap();

    // 3. Fast shutdown (SIGTERM escalation) aborts VERIFY DATABASE.
    let db = Database::open(data_dir.path()).unwrap();
    let engine = db.engine_arc();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    engine.set_verify_hook(Some(Arc::new(move || {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    })));

    let (mut c, _, _) = connect_pg(addr);
    let q = thread::spawn(move || {
        send_simple_query(&mut c, "VERIFY DATABASE");
        read_error_details(&mut c)
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        handle.memory_pressure_snapshot().active_queries,
        1,
        "VERIFY DATABASE must register via pressure.enter_query during shutdown"
    );
    handle
        .shutdown_controller()
        .unwrap()
        .escalate_fast_shutdown();
    let _ = release_tx.send(());
    let (errs, saw_complete) = q.join().unwrap();
    handle.shutdown_fast().unwrap();
    engine.set_verify_hook(None);
    drop(engine);
    assert!(
        !saw_complete,
        "fast shutdown must abort VERIFY DATABASE instead of completing normally"
    );
    if !errs.is_empty() {
        assert_eq!(
            errs.len(),
            1,
            "expected single shutdown error, got {errs:?}"
        );
        assert_eq!(errs[0].0, "57014", "got {errs:?}");
        assert!(
            errs[0].1.contains("server shutdown"),
            "expected shutdown cancel message, got {errs:?}"
        );
    }
}
