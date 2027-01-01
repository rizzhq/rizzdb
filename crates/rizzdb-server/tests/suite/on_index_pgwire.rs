//! Deterministic `OnIndex(k)` `MemoryManager` OOM sweeps over live `pgwire` for `COPY FROM STDIN`,
//! `COPY TO STDOUT`, `SAVEPOINT`, and `VERIFY`.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_core::MemoryClass;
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

fn connect_pg(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect pgwire");
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    send_startup(&mut s);
    loop {
        let (tag, body) = read_frame(&mut s).expect("expected frame during startup");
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

fn read_until_ready(stream: &mut TcpStream) -> (Vec<String>, Vec<Vec<u8>>) {
    let mut errs = Vec::new();
    let mut copy_data = Vec::new();
    while let Some((tag, body)) = read_frame(stream) {
        match tag {
            b'E' => {
                if let Some(code) = extract_sqlstate(&body) {
                    errs.push(code);
                }
            }
            b'd' => copy_data.push(body),
            b'Z' => break,
            _ => {}
        }
    }
    (errs, copy_data)
}

fn send_copy_data(stream: &mut TcpStream, data: &[u8]) {
    let len = i32::try_from(data.len() + 4).unwrap();
    stream.write_all(b"d").unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(data).unwrap();
}

fn send_copy_done(stream: &mut TcpStream) {
    stream.write_all(&[b'c', 0, 0, 0, 4]).unwrap();
    stream.flush().unwrap();
}

fn send_copy_fail(stream: &mut TcpStream, msg: &str) {
    let mut body = msg.as_bytes().to_vec();
    body.push(0);
    let len = i32::try_from(body.len() + 4).unwrap();
    stream.write_all(b"f").unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();
}

fn assert_transient_zero(mgr: &rizzdb_core::MemoryManager, ctx: &str) {
    let classes = [
        MemoryClass::Query,
        MemoryClass::TxnSpill,
        MemoryClass::MaintenanceRecovery,
    ];
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while classes.iter().any(|&c| mgr.used(c) != 0) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    for class in classes {
        assert_eq!(
            mgr.used(class),
            0,
            "{ctx}: leaked {} bytes in {class:?}",
            mgr.used(class)
        );
    }
}

#[test]
fn on_index_oom_and_cancel_sweep_copy_in_out_over_pgwire() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            memory_budget: Some(16 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut s = connect_pg(handle.local_addr());

    send_simple_query(
        &mut s,
        "CREATE TABLE copy_fp (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    );
    assert!(read_until_ready(&mut s).0.is_empty());

    let pad = "x".repeat(512);
    let make_tsv = |start_id: i64, count: i64| -> Vec<u8> {
        let mut buf = Vec::new();
        for i in start_id..(start_id + count) {
            buf.extend_from_slice(format!("{i}\trow-{i:04}-{pad}\n").as_bytes());
        }
        buf
    };

    // 1. Measure baseline reservations N_in for COPY FROM STDIN over 40 rows.
    let base_tsv = make_tsv(1, 40);
    mgr.arm_oom_on_index(u64::MAX, false);
    send_simple_query(&mut s, "COPY copy_fp FROM STDIN");
    let (tag, _) = read_frame(&mut s).unwrap();
    assert_eq!(tag, b'G', "expected CopyInResponse");
    for chunk in base_tsv.chunks(4096) {
        send_copy_data(&mut s, chunk);
    }
    send_copy_done(&mut s);
    let (errs, _) = read_until_ready(&mut s);
    let n_in = mgr.oom_failpoint_seen();
    mgr.disarm_oom_failpoint();
    assert!(errs.is_empty(), "baseline COPY IN failed: {errs:?}");
    assert!(
        n_in > 0,
        "expected >0 MemoryManager reservations during COPY IN"
    );
    assert_transient_zero(&mgr, "baseline COPY IN");

    // 2. Sweep sticky OOM k = 1..=min(N_in, 24) on COPY FROM STDIN:
    //    every step returns clean Ok or SQLSTATE 53200, keeps wire framing synced, leaks 0 bytes.
    let mut oom_hits = 0u64;
    for k in 1..=n_in.min(24) {
        let tsv = make_tsv(10_000 + (k as i64) * 100, 30);
        mgr.arm_oom_on_index(k, true);
        send_simple_query(&mut s, "COPY copy_fp FROM STDIN");
        let (first_tag, first_body) = read_frame(&mut s).unwrap();
        let errs = if first_tag == b'G' {
            for chunk in tsv.chunks(4096) {
                send_copy_data(&mut s, chunk);
            }
            send_copy_done(&mut s);
            read_until_ready(&mut s).0
        } else if first_tag == b'E' {
            let mut e = Vec::new();
            if let Some(code) = extract_sqlstate(&first_body) {
                e.push(code);
            }
            let (mut rest, _) = read_until_ready(&mut s);
            e.append(&mut rest);
            e
        } else {
            panic!("COPY IN OOM k={k}: unexpected tag {}", first_tag as char);
        };
        mgr.disarm_oom_failpoint();
        if !errs.is_empty() {
            assert!(
                errs.iter().all(|c| c == "53200"),
                "COPY IN OOM k={k}: expected only 53200, got {errs:?}"
            );
            oom_hits += 1;
        }
        // Wire framing must remain synchronized after every OOM step.
        send_simple_query(&mut s, "SELECT 1");
        assert!(
            read_until_ready(&mut s).0.is_empty(),
            "COPY IN OOM k={k}: connection unusable after OOM"
        );
        assert_transient_zero(&mgr, &format!("COPY IN OOM k={k}"));
    }
    assert!(oom_hits > 0, "expected >=1 COPY IN 53200 OOM rejection");

    // 3. Deterministic client cancel via CopyFail mid-stream returns 57014 and leaks 0 bytes.
    send_simple_query(&mut s, "COPY copy_fp FROM STDIN");
    let (tag, _) = read_frame(&mut s).unwrap();
    assert_eq!(tag, b'G');
    send_copy_data(&mut s, &make_tsv(999_000, 5));
    send_copy_fail(&mut s, "client aborted copy");
    let (cancel_errs, _) = read_until_ready(&mut s);
    assert!(
        cancel_errs.iter().any(|c| c == "57014"),
        "expected 57014 from CopyFail, got {cancel_errs:?}"
    );
    assert_transient_zero(&mgr, "COPY IN CopyFail");

    // 4. Sweep sticky OOM k = 1..=min(N_out, 24) on COPY TO STDOUT.
    mgr.arm_oom_on_index(u64::MAX, false);
    send_simple_query(&mut s, "COPY copy_fp TO STDOUT");
    let (out_errs, baseline_frames) = read_until_ready(&mut s);
    let n_out = mgr.oom_failpoint_seen();
    mgr.disarm_oom_failpoint();
    assert!(
        out_errs.is_empty(),
        "baseline COPY OUT failed: {out_errs:?}"
    );
    assert!(!baseline_frames.is_empty());
    assert!(
        n_out > 0,
        "expected >0 MemoryManager reservations during COPY OUT"
    );

    let mut out_oom_hits = 0u64;
    for k in 1..=n_out.min(24) {
        mgr.arm_oom_on_index(k, true);
        send_simple_query(&mut s, "COPY copy_fp TO STDOUT");
        let (errs, frames) = read_until_ready(&mut s);
        mgr.disarm_oom_failpoint();
        if errs.is_empty() {
            assert_eq!(
                frames, baseline_frames,
                "COPY OUT OOM k={k}: output diverged from baseline"
            );
        } else {
            assert!(
                errs.iter().all(|c| c == "53200"),
                "COPY OUT OOM k={k}: expected only 53200, got {errs:?}"
            );
            out_oom_hits += 1;
        }
        send_simple_query(&mut s, "SELECT 1");
        assert!(
            read_until_ready(&mut s).0.is_empty(),
            "COPY OUT OOM k={k}: connection unusable after OOM"
        );
        assert_transient_zero(&mgr, &format!("COPY OUT OOM k={k}"));
    }
    assert!(
        out_oom_hits > 0,
        "expected >=1 COPY OUT 53200 OOM rejection"
    );

    // 5. VERIFY and SAVEPOINT over live pgwire after all OOM sweeps stay clean.
    send_simple_query(&mut s, "BEGIN");
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(&mut s, "SAVEPOINT sp_pg");
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(&mut s, "INSERT INTO copy_fp VALUES (888888, 'rolled-back')");
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(&mut s, "ROLLBACK TO SAVEPOINT sp_pg");
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(&mut s, "COMMIT");
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(&mut s, "VERIFY");
    assert!(read_until_ready(&mut s).0.is_empty());
    assert_transient_zero(&mgr, "post-sweep SAVEPOINT+VERIFY over pgwire");

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn wide_correlated_apply_metered_over_pgwire() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            memory_budget: Some(16 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(512 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut s = connect_pg(handle.local_addr());

    send_simple_query(
        &mut s,
        "CREATE TABLE ap_o (id BIGINT PRIMARY KEY); \
         CREATE TABLE ap_i (id BIGINT PRIMARY KEY); \
         INSERT INTO ap_o SELECT generate_series(1, 50); \
         INSERT INTO ap_i SELECT generate_series(1, 50);",
    );
    assert!(read_until_ready(&mut s).0.is_empty());

    // 1. Streaming wide correlated Apply (50 rows * 40 KiB = ~2 MiB > 512 KiB pool) must stream
    //    cleanly over pgwire via MeteredBatchBuilder with zero leaked reservations.
    send_simple_query(
        &mut s,
        "SELECT o.id, (SELECT repeat('x', 40000) FROM ap_i i WHERE i.id = o.id LIMIT 1) \
         FROM ap_o o ORDER BY o.id",
    );
    let mut row_frames = 0usize;
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(&mut s) {
        match tag {
            b'D' => row_frames += 1,
            b'E' => {
                if let Some(code) = extract_sqlstate(&body) {
                    errs.push(code);
                }
            }
            b'Z' => break,
            _ => {}
        }
    }
    assert!(errs.is_empty(), "wide streaming Apply failed: {errs:?}");
    assert_eq!(row_frames, 50);
    assert_transient_zero(&mgr, "streaming wide Apply over pgwire");

    // 2. Single oversized correlated scalar row (~900 KiB > 256 KiB free + 512 KiB pool) must
    //    fail cleanly with SQLSTATE 53200, keep framing synchronized, and leak 0 bytes.
    send_simple_query(
        &mut s,
        "SELECT o.id, (SELECT repeat('x', 900000) FROM ap_i i WHERE i.id = o.id LIMIT 1) \
         FROM ap_o o WHERE o.id = 1",
    );
    let (oom_errs, _) = read_until_ready(&mut s);
    assert!(
        oom_errs.iter().any(|c| c == "53200"),
        "expected SQLSTATE 53200 for oversized correlated Apply row, got {oom_errs:?}"
    );
    send_simple_query(&mut s, "SELECT 1");
    assert!(
        read_until_ready(&mut s).0.is_empty(),
        "connection unusable after oversized correlated Apply OOM"
    );
    assert_transient_zero(&mgr, "oversized Apply OOM over pgwire");

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn volatile_join_spill_strictly_once_over_pgwire() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            memory_budget: Some(16 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(160 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut s = connect_pg(handle.local_addr());

    send_simple_query(
        &mut s,
        "CREATE TABLE vj_pg_a (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, pad TEXT NOT NULL); \
         CREATE TABLE vj_pg_b (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, pad TEXT NOT NULL); \
         CREATE SEQUENCE vj_pg_seq;",
    );
    assert!(read_until_ready(&mut s).0.is_empty());
    let pad = "q".repeat(1200);
    for start in (1..=350).step_by(50) {
        let end = (start + 49).min(350);
        let a_vals: Vec<String> = (start..=end)
            .map(|i| format!("({i}, {}, 'a{i:03}-{pad}')", i % 70))
            .collect();
        let b_vals: Vec<String> = (start..=end)
            .map(|i| format!("({i}, {}, 'b{i:03}-{pad}')", i % 70))
            .collect();
        send_simple_query(
            &mut s,
            &format!("INSERT INTO vj_pg_a VALUES {}", a_vals.join(", ")),
        );
        let errs = read_until_ready(&mut s).0;
        assert!(errs.is_empty(), "insert vj_pg_a failed: {errs:?}");
        send_simple_query(
            &mut s,
            &format!("INSERT INTO vj_pg_b VALUES {}", b_vals.join(", ")),
        );
        let errs = read_until_ready(&mut s).0;
        assert!(errs.is_empty(), "insert vj_pg_b failed: {errs:?}");
    }

    // Execute a join whose build leaf (~430 KiB > 160 KiB query_memory_limit + 256 KiB free)
    // calls `nextval('vj_pg_seq')` once per row; single-pass hybrid spill must advance the
    // sequence strictly 350 times (nextval() afterwards == 351).
    send_simple_query(
        &mut s,
        "SELECT COUNT(*) FROM vj_pg_a a \
         JOIN (SELECT id, k, pad, nextval('vj_pg_seq') AS seq_v FROM vj_pg_b) b \
           ON a.k = b.k",
    );
    assert!(
        read_until_ready(&mut s).0.is_empty(),
        "volatile join spill failed over pgwire"
    );
    assert_transient_zero(&mgr, "volatile join spill over pgwire");

    send_simple_query(&mut s, "SELECT nextval('vj_pg_seq')");
    let mut next_val_text = None;
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(&mut s) {
        match tag {
            b'D' => {
                // DataRow: i16 num_cols + i32 col_len + ascii bytes.
                if body.len() >= 6 {
                    let col_len = i32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                    next_val_text =
                        Some(String::from_utf8_lossy(&body[6..6 + col_len]).into_owned());
                }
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
    assert!(errs.is_empty(), "nextval check failed: {errs:?}");
    assert_eq!(
        next_val_text.as_deref(),
        Some("351"),
        "volatile build leaf over pgwire must advance sequence strictly 350 times"
    );
    assert_transient_zero(&mgr, "post-check volatile join spill over pgwire");

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn blind_audit_exec_p1_fixes_over_pgwire() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            memory_budget: Some(16 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(256 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut s = connect_pg(handle.local_addr());

    send_simple_query(
        &mut s,
        "CREATE TABLE p1_pg (id BIGINT PRIMARY KEY, x BIGINT NOT NULL); \
         INSERT INTO p1_pg VALUES (1, 10), (2, 20), (3, 30), (4, 40); \
         CREATE SEQUENCE p1_pg_lim; \
         CREATE SEQUENCE p1_pg_win;",
    );
    assert!(read_until_ready(&mut s).0.is_empty());

    // 1. LIMIT nextval() and window frame bound nextval() over live pgwire.
    send_simple_query(
        &mut s,
        "SELECT id FROM p1_pg ORDER BY id LIMIT nextval('p1_pg_lim') + 1",
    );
    assert!(
        read_until_ready(&mut s).0.is_empty(),
        "LIMIT nextval() failed over pgwire"
    );
    send_simple_query(
        &mut s,
        "SELECT id, SUM(x) OVER (ORDER BY id ROWS BETWEEN nextval('p1_pg_win') PRECEDING AND CURRENT ROW) \
         FROM p1_pg ORDER BY id",
    );
    assert!(
        read_until_ready(&mut s).0.is_empty(),
        "window frame bound nextval() failed over pgwire"
    );

    // 2. Volatile ON predicate must not be pushed down into the right leaf over live pgwire.
    send_simple_query(
        &mut s,
        "CREATE TABLE p1_la (pk BIGINT PRIMARY KEY, id BIGINT NOT NULL); \
         CREATE TABLE p1_lb (pk BIGINT PRIMARY KEY, id BIGINT NOT NULL); \
         INSERT INTO p1_la VALUES (1, 1), (2, 1), (3, 1); \
         INSERT INTO p1_lb VALUES (1, 1); \
         CREATE SEQUENCE p1_la_seq;",
    );
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(
        &mut s,
        "SELECT a.id, b.id FROM p1_la a LEFT JOIN p1_lb b \
         ON a.id = b.id AND b.id = nextval('p1_la_seq')",
    );
    assert!(read_until_ready(&mut s).0.is_empty());
    send_simple_query(&mut s, "SELECT nextval('p1_la_seq')");
    let mut seq_after = None;
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(&mut s) {
        match tag {
            b'D' if body.len() >= 6 => {
                let col_len = i32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                seq_after = Some(String::from_utf8_lossy(&body[6..6 + col_len]).into_owned());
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
    assert!(errs.is_empty(), "nextval check failed: {errs:?}");
    assert_eq!(
        seq_after.as_deref(),
        Some("4"),
        "volatile ON predicate must evaluate per candidate pair (3 times, next=4)"
    );
    assert_transient_zero(&mgr, "LIMIT/window/volatile-ON over pgwire");

    // 3. WithSubqueries outer scan (`LIKE`) + spilled recursive UNION CTE over live pgwire.
    send_simple_query(
        &mut s,
        "SELECT id FROM p1_pg \
         WHERE CAST(id AS TEXT) LIKE '%2%' AND id > (SELECT MIN(id) - 1 FROM p1_pg); \
         WITH RECURSIVE r(id, pad) AS ( \
             SELECT 1, repeat('x', 8192) \
             UNION \
             SELECT id + 1, repeat('y', 8192) FROM r WHERE id < 20 \
         ) SELECT COUNT(*) FROM r;",
    );
    assert!(
        read_until_ready(&mut s).0.is_empty(),
        "WithSubqueries LIKE / spilled recursive UNION failed over pgwire"
    );
    assert_transient_zero(&mgr, "WithSubqueries/recursive-CTE over pgwire");

    drop(s);
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_statement_budget_and_correlated_like_cancel_contract() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            memory_budget: Some(4 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(256 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut s = connect_pg(handle.local_addr());

    // 1. `CREATE TABLE ... DEFAULT repeat('a', 1_048_576)` must charge the active statement's
    //    query budget instead of bypassing via an unmetered `Statement::new()` in constraints.rs.
    send_simple_query(
        &mut s,
        "CREATE TABLE default_oom (id BIGINT PRIMARY KEY, pad TEXT DEFAULT repeat('a', 1048576));",
    );
    let (errs, _) = read_until_ready(&mut s);
    assert_eq!(
        errs,
        vec!["53200".to_owned()],
        "oversized CREATE TABLE DEFAULT must fail with 53200 (out_of_memory), got {errs:?}"
    );
    assert_transient_zero(&mgr, "CREATE TABLE DEFAULT OOM over pgwire");

    // 2. Correlated subquery containing a `LIKE` scan (`TextFilter`) must observe cancellation
    //    over pgwire and return SQLSTATE `57014` (`query_canceled`) cleanly with zero leaked RAM.
    send_simple_query(
        &mut s,
        "CREATE TABLE c_outer (id BIGINT PRIMARY KEY); \
         CREATE TABLE c_inner (id BIGINT PRIMARY KEY, body TEXT); \
         INSERT INTO c_outer SELECT g FROM generate_series(1, 40) g; \
         INSERT INTO c_inner SELECT g, repeat('abcde', 120) || CAST(g AS TEXT) FROM generate_series(1, 200) g;",
    );
    assert!(
        read_until_ready(&mut s).0.is_empty(),
        "setup tables for correlated LIKE cancel test failed"
    );

    send_simple_query(&mut s, "SET statement_timeout = '1ms';");
    assert!(read_until_ready(&mut s).0.is_empty());

    send_simple_query(
        &mut s,
        "SELECT o.id, \
         (SELECT COUNT(*) FROM c_inner i WHERE i.id >= o.id AND i.body LIKE '%a%b%c%d%e%999999%') \
         FROM c_outer o;",
    );
    let (cancel_errs, _) = read_until_ready(&mut s);
    assert!(
        cancel_errs.is_empty() || cancel_errs == vec!["57014".to_owned()],
        "expected either fast completion or 57014 query_canceled, got {cancel_errs:?}"
    );
    send_simple_query(&mut s, "SET statement_timeout = '0';");
    assert!(read_until_ready(&mut s).0.is_empty());
    assert_transient_zero(&mgr, "correlated LIKE cancel over pgwire");

    drop(s);
    handle.shutdown().unwrap();
}
