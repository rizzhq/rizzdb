//! Integration tests for `rizzdb-server`: basic TCP sessions, FTS search, and security / protocol
//! state-machine hardening (`BACKUP` gating, `0A000`, `25P02`, suspended portal cleanup & memory
//! accounting, partial startup prefixes, malformed frames, `SSLRequest` under `max_connections`,
//! empty-result `RowDescription` OIDs, and `Decimal` OID 1700).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_server::{Server, ServerConfig};
use tempfile::tempdir;

/// Minimal PostgreSQL v3.0 wire protocol test client over raw TCP.
struct PgClient {
    stream: TcpStream,
}

#[derive(Debug)]
struct PgResponse {
    columns: Vec<(String, i32)>,
    rows: Vec<Vec<Option<String>>>,
    commands: Vec<String>,
    notices: Vec<(String, String)>,
    errors: Vec<(String, String)>,
    ready_status: u8,
}

impl PgClient {
    fn connect(addr: SocketAddr, request_ssl: bool) -> Self {
        let mut stream = TcpStream::connect(addr).expect("connect to server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");

        if request_ssl {
            let mut ssl = Vec::new();
            ssl.extend_from_slice(&8_i32.to_be_bytes());
            ssl.extend_from_slice(&80_877_103_i32.to_be_bytes());
            stream.write_all(&ssl).expect("write SSLRequest");
            let mut reply = [0u8; 1];
            stream.read_exact(&mut reply).expect("read SSL reply");
            assert_eq!(reply[0], b'N', "expected SSL refusal 'N'");
        }

        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
        let len = i32::try_from(body.len() + 4).expect("startup len fits i32");
        stream
            .write_all(&len.to_be_bytes())
            .expect("write startup len");
        stream.write_all(&body).expect("write startup body");
        stream.flush().expect("flush startup");

        let mut client = Self { stream };
        let resp = client.read_until_ready();
        assert_eq!(resp.ready_status, b'I');
        assert!(resp.errors.is_empty(), "startup errors: {:?}", resp.errors);
        client
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = i32::try_from(body.len() + 4).expect("msg len fits i32");
        self.stream.write_all(&[tag]).expect("write tag");
        self.stream
            .write_all(&len.to_be_bytes())
            .expect("write len");
        self.stream.write_all(body).expect("write body");
    }

    fn query(&mut self, sql: &str) -> PgResponse {
        let mut payload = sql.as_bytes().to_vec();
        payload.push(0);
        self.send_msg(b'Q', &payload);
        self.stream.flush().expect("flush Q");
        self.read_until_ready()
    }

    fn terminate(mut self) {
        self.send_msg(b'X', &[]);
        let _ = self.stream.flush();
    }

    fn read_until_ready(&mut self) -> PgResponse {
        let mut resp = PgResponse {
            columns: Vec::new(),
            rows: Vec::new(),
            commands: Vec::new(),
            notices: Vec::new(),
            errors: Vec::new(),
            ready_status: 0,
        };
        loop {
            let mut hdr = [0u8; 5];
            self.stream.read_exact(&mut hdr).expect("read msg header");
            let tag = hdr[0];
            let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
            let mut body = vec![0u8; len - 4];
            self.stream.read_exact(&mut body).expect("read msg body");

            match tag {
                b'T' => {
                    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut pos = 2;
                    for _ in 0..count {
                        let end = body[pos..]
                            .iter()
                            .position(|&b| b == 0)
                            .expect("null-terminated col name")
                            + pos;
                        let name = String::from_utf8_lossy(&body[pos..end]).into_owned();
                        pos = end + 1;
                        let oid = i32::from_be_bytes([
                            body[pos + 6],
                            body[pos + 7],
                            body[pos + 8],
                            body[pos + 9],
                        ]);
                        pos += 18;
                        resp.columns.push((name, oid));
                    }
                }
                b'D' => {
                    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut pos = 2;
                    let mut row = Vec::with_capacity(count);
                    for _ in 0..count {
                        let clen = i32::from_be_bytes([
                            body[pos],
                            body[pos + 1],
                            body[pos + 2],
                            body[pos + 3],
                        ]);
                        pos += 4;
                        if clen < 0 {
                            row.push(None);
                        } else {
                            let n = clen as usize;
                            row.push(Some(
                                String::from_utf8_lossy(&body[pos..pos + n]).into_owned(),
                            ));
                            pos += n;
                        }
                    }
                    resp.rows.push(row);
                }
                b'C' => {
                    let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                    resp.commands
                        .push(String::from_utf8_lossy(&body[..end]).into_owned());
                }
                b'E' | b'N' => {
                    let mut code = String::new();
                    let mut msg = String::new();
                    let mut pos = 0;
                    while pos < body.len() && body[pos] != 0 {
                        let field = body[pos];
                        pos += 1;
                        let end = body[pos..]
                            .iter()
                            .position(|&b| b == 0)
                            .expect("null-terminated error/notice field")
                            + pos;
                        let val = String::from_utf8_lossy(&body[pos..end]).into_owned();
                        pos = end + 1;
                        if field == b'C' {
                            code = val;
                        } else if field == b'M' {
                            msg = val;
                        }
                    }
                    if tag == b'E' {
                        resp.errors.push((code, msg));
                    } else {
                        resp.notices.push((code, msg));
                    }
                }
                b'Z' => {
                    resp.ready_status = body[0];
                    return resp;
                }
                b'R' | b'S' | b'K' | b'I' | b'1' | b'2' | b'3' | b't' | b'n' | b's' => {}
                other => panic!("unexpected PG backend tag '{}'", other as char),
            }
        }
    }
}

#[test]
fn pgwire_server_end_to_end_tcp_sessions_transactions_and_clean_shutdown() {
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

    let mut c1 = PgClient::connect(addr, true);
    let r = c1.query(
        "CREATE TABLE accounts (id INT PRIMARY KEY, owner TEXT NOT NULL, balance INT);
         INSERT INTO accounts VALUES (1, 'Alice', 100), (2, 'Bob', NULL);",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.commands, vec!["CREATE TABLE", "INSERT 0 2"]);

    let r = c1.query("SELECT id, owner, balance FROM accounts ORDER BY id ASC");
    assert_eq!(
        r.columns,
        vec![
            ("id".to_owned(), 20),
            ("owner".to_owned(), 25),
            ("balance".to_owned(), 20),
        ]
    );
    assert_eq!(
        r.rows,
        vec![
            vec![
                Some("1".to_owned()),
                Some("Alice".to_owned()),
                Some("100".to_owned()),
            ],
            vec![Some("2".to_owned()), Some("Bob".to_owned()), None],
        ]
    );
    assert_eq!(r.commands, vec!["SELECT 2"]);

    let r = c1.query("BEGIN");
    assert_eq!(r.ready_status, b'T');
    let r = c1.query("INSERT INTO accounts VALUES (3, 'Temp', 50)");
    assert_eq!(r.ready_status, b'T');
    let r = c1.query("ROLLBACK");
    assert_eq!(r.ready_status, b'I');

    {
        let mut c2 = PgClient::connect(addr, false);
        assert_eq!(c2.query("BEGIN").ready_status, b'T');
        assert_eq!(
            c2.query("INSERT INTO accounts VALUES (4, 'Dropped', 99)")
                .ready_status,
            b'T'
        );
    }

    let err_r = c1.query("SELECT * FROM nonexistent_table");
    assert_eq!(err_r.errors.len(), 1);
    assert_eq!(err_r.errors[0].0, "42P01");
    assert_eq!(err_r.ready_status, b'I');

    let final_r = c1.query("SELECT COUNT(*) AS n FROM accounts");
    assert_eq!(final_r.rows, vec![vec![Some("2".to_owned())]]);

    c1.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_sql_fts_search_and_bm25_ranking() {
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
    let mut client = PgClient::connect(addr, false);

    let r = client.query(
        "CREATE TABLE products (id BIGINT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
         CREATE FULLTEXT INDEX idx_prod_fts ON products (title, body);
         INSERT INTO products VALUES
             (1, 'NordTech OLED Ultrabook', 'Lightweight titanium laptop with OLED screen'),
             (2, 'OLED 4K Monitor', 'Bright OLED monitor for color grading'),
             (3, 'Wireless Headphones', 'Noise cancelling wireless audio');",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);

    let r = client.query(
        "SELECT id, title, bm25() AS score
         FROM products
         WHERE fts_match('oled')
         ORDER BY bm25() DESC
         LIMIT 5",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.columns[2], ("score".to_owned(), 701));
    let s0: f64 = r.rows[0][2].as_deref().unwrap().parse().unwrap();
    let s1: f64 = r.rows[1][2].as_deref().unwrap().parse().unwrap();
    assert!(s0 >= s1 && s1 > 0.0);

    let sql = b"SELECT id, bm25() AS score FROM products WHERE MATCH (title, body) AGAINST ($1) ORDER BY bm25() DESC LIMIT 3";
    let mut parse = Vec::new();
    parse.extend_from_slice(b"fts_q\0");
    parse.extend_from_slice(sql);
    parse.push(0);
    parse.extend_from_slice(&0_i16.to_be_bytes());
    client.send_msg(b'P', &parse);

    let mut describe = Vec::new();
    describe.push(b'S');
    describe.extend_from_slice(b"fts_q\0");
    client.send_msg(b'D', &describe);

    let param = b"ultrabok";
    let mut bind = Vec::new();
    bind.push(0);
    bind.extend_from_slice(b"fts_q\0");
    bind.extend_from_slice(&0_i16.to_be_bytes());
    bind.extend_from_slice(&1_i16.to_be_bytes());
    bind.extend_from_slice(&(param.len() as i32).to_be_bytes());
    bind.extend_from_slice(param);
    bind.extend_from_slice(&0_i16.to_be_bytes());
    client.send_msg(b'B', &bind);

    let mut exec = Vec::new();
    exec.push(0);
    exec.extend_from_slice(&0_i32.to_be_bytes());
    client.send_msg(b'E', &exec);
    client.send_msg(b'S', &[]);
    client.stream.flush().unwrap();

    let ext = client.read_until_ready();
    assert!(ext.errors.is_empty(), "{:?}", ext.errors);
    assert_eq!(ext.rows.len(), 1);
    assert_eq!(ext.rows[0][0].as_deref(), Some("1"));
    assert_eq!(ext.columns[1], ("score".to_owned(), 701));

    client.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_backup_disabled_by_default_and_blocks_traversal_escape() {
    let data_dir = tempdir().unwrap();
    let outside_dir = tempdir().unwrap();

    // 1. Default config disables BACKUP TO over pgwire with SQLSTATE 0A000.
    let db = Database::create_with(data_dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);
    let r = c.query(&format!("BACKUP TO '{}'", outside_dir.path().display()));
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].0, "0A000", "unexpected error: {:?}", r.errors);
    c.terminate();
    handle.shutdown().unwrap();

    // 2. With backup_root configured, paths outside backup_root and `..` traversal are rejected,
    //    while relative subdirectories inside backup_root succeed.
    let backup_root = tempdir().unwrap();
    let db = Database::open(data_dir.path()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            backup_root: Some(backup_root.path().to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);
    c.query("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);");

    let r_trav = c.query("BACKUP TO '../escape'");
    assert_eq!(r_trav.errors.len(), 1);
    assert_eq!(r_trav.errors[0].0, "22P02");

    let r_abs = c.query(&format!("BACKUP TO '{}'", outside_dir.path().display()));
    assert_eq!(r_abs.errors.len(), 1);
    assert_eq!(r_abs.errors[0].0, "22P02");

    let r_ok = c.query("BACKUP TO 'snap1'");
    assert!(r_ok.errors.is_empty(), "{:?}", r_ok.errors);
    assert_eq!(r_ok.rows.len(), 1);

    c.terminate();
    handle.shutdown().unwrap();

    let reopened = Database::open(backup_root.path().join("snap1")).unwrap();
    assert_eq!(reopened.query("SELECT id FROM t").unwrap().len(), 1);
    reopened.close().unwrap();
}

#[test]
fn pgwire_rejects_unsupported_txn_savepoint_and_set_with_0a000() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);
    c.query("CREATE TABLE s (id INT PRIMARY KEY, v INT NOT NULL)");

    // Unsupported BEGIN modes rejected with 0A000 (not silently downgraded to SI RW).
    for sql in [
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
        "BEGIN TRANSACTION READ ONLY",
        "BEGIN ISOLATION LEVEL READ COMMITTED",
        "START TRANSACTION READ ONLY",
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SET statement_timeout = '1s'",
        "SET default_transaction_read_only = on",
        "SAVEPOINT sp1",
        "RELEASE SAVEPOINT sp1",
        "ROLLBACK TO SAVEPOINT sp1",
    ] {
        let r = c.query(sql);
        assert_eq!(r.errors.len(), 1, "expected error for {sql:?}, got {r:?}");
        assert_eq!(
            r.errors[0].0, "0A000",
            "expected SQLSTATE 0A000 for {sql:?}, got {:?}",
            r.errors
        );
        assert_eq!(r.ready_status, b'I');
    }

    // Benign driver SET parameters remain accepted.
    for sql in [
        "SET client_encoding = 'UTF8'",
        "SET application_name = 'test-suite'",
        "SET TimeZone = 'UTC'",
    ] {
        let r = c.query(sql);
        assert!(
            r.errors.is_empty(),
            "expected ok for {sql:?}: {:?}",
            r.errors
        );
    }

    // Inside BEGIN: ROLLBACK TO SAVEPOINT must NOT silently commit/rollback the transaction as a
    // clean 'I' state; it errors with 0A000 and enters aborted 'E' state until explicit ROLLBACK.
    assert_eq!(
        c.query("BEGIN ISOLATION LEVEL REPEATABLE READ READ WRITE")
            .ready_status,
        b'T'
    );
    // Nested BEGIN emits notice without aborting the active transaction.
    let nested = c.query("BEGIN");
    assert!(nested.errors.is_empty(), "{:?}", nested.errors);
    assert_eq!(nested.ready_status, b'T');
    assert_eq!(nested.notices.len(), 1);

    assert_eq!(c.query("INSERT INTO s VALUES (1, 10)").ready_status, b'T');
    let sp_err = c.query("ROLLBACK TO SAVEPOINT sp1");
    assert_eq!(sp_err.errors.len(), 1);
    assert_eq!(sp_err.errors[0].0, "0A000");
    assert_eq!(sp_err.ready_status, b'E');
    assert_eq!(c.query("ROLLBACK").ready_status, b'I');

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_extended_query_25p02_across_parse_bind_describe_and_portal_memory_cleanup() {
    let db = Database::in_memory_with(DatabaseConfig {
        query_memory_limit: Some(2 * 1024 * 1024),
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
    let mut c = PgClient::connect(handle.local_addr(), false);
    c.query("CREATE TABLE items (id INT PRIMARY KEY, body TEXT NOT NULL)");
    c.query("INSERT INTO items VALUES (1, 'aaaa'), (2, 'bbbb'), (3, 'cccc'), (4, 'dddd')");

    // Prepare a statement before entering BEGIN.
    let mut parse = Vec::new();
    parse.extend_from_slice(b"s1\0SELECT id, body FROM items ORDER BY id\0");
    parse.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &parse);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert!(r.errors.is_empty(), "{:?}", r.errors);

    // Start txn, suspend portal p1 (max_rows=1) -> pool accounts for retained portal memory.
    assert_eq!(c.query("BEGIN").ready_status, b'T');
    let mut bind = Vec::new();
    bind.extend_from_slice(b"p1\0s1\0");
    bind.extend_from_slice(&0_i16.to_be_bytes());
    bind.extend_from_slice(&0_i16.to_be_bytes());
    bind.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'B', &bind);
    let mut exec = Vec::new();
    exec.extend_from_slice(b"p1\0");
    exec.extend_from_slice(&1_i32.to_be_bytes());
    c.send_msg(b'E', &exec);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.rows.len(), 1);
    assert!(
        handle.database_metrics().query_memory_used_bytes > 0,
        "suspended portal must hold a live QueryMemoryPool reservation"
    );

    // ROLLBACK destroys suspended portals and releases their QueryMemoryPool reservation.
    assert_eq!(c.query("ROLLBACK").ready_status, b'I');
    assert_eq!(
        handle.database_metrics().query_memory_used_bytes,
        0,
        "ROLLBACK must release suspended portal memory"
    );
    // Executing the old portal name now fails because ROLLBACK destroyed it.
    c.send_msg(b'E', &exec);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert_eq!(r.errors.len(), 1);

    // Enter aborted transaction state ('E') and verify Parse, Bind, and Describe all return 25P02.
    assert_eq!(c.query("BEGIN").ready_status, b'T');
    let fail = c.query("SELECT * FROM missing_tbl");
    assert_eq!(fail.ready_status, b'E');

    // Parse in 'E' state -> 25P02.
    let mut p_bad = Vec::new();
    p_bad.extend_from_slice(b"s2\0SELECT 1 FROM items\0");
    p_bad.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &p_bad);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].0, "25P02");
    assert_eq!(r.ready_status, b'E');

    // Bind in 'E' state -> 25P02.
    c.send_msg(b'B', &bind);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].0, "25P02");
    assert_eq!(r.ready_status, b'E');

    // Describe statement in 'E' state -> 25P02.
    c.send_msg(b'D', b"Ss1\0");
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].0, "25P02");
    assert_eq!(r.ready_status, b'E');

    // Extended Query Parse+Bind+Execute("ROLLBACK") recovers cleanly to 'I'.
    let mut p_rb = Vec::new();
    p_rb.extend_from_slice(b"rb\0ROLLBACK\0");
    p_rb.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &p_rb);
    let mut b_rb = Vec::new();
    b_rb.extend_from_slice(b"\0rb\0");
    b_rb.extend_from_slice(&0_i16.to_be_bytes());
    b_rb.extend_from_slice(&0_i16.to_be_bytes());
    b_rb.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'B', &b_rb);
    let mut e_rb = Vec::new();
    e_rb.push(0);
    e_rb.extend_from_slice(&0_i32.to_be_bytes());
    c.send_msg(b'E', &e_rb);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.ready_status, b'I');

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_partial_startup_prefix_malformed_frames_and_ssl_before_max_connections() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(1),
            connection_timeout: Some(Duration::from_millis(400)),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    // 1. Oversized pre-auth startup packet (> 64 KiB) is closed immediately without OOM.
    {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let huge_len: i32 = 16 * 1024 * 1024;
        s.write_all(&huge_len.to_be_bytes()).unwrap();
        s.flush().unwrap();
        let mut buf = [0u8; 8];
        let n = s.read(&mut buf).unwrap_or(0);
        assert_eq!(n, 0, "oversized pre-auth packet should close connection");
    }

    // Wait briefly for the rejected connection's guard to drop before taking the single slot.
    thread::sleep(Duration::from_millis(50));

    // 2. Partial 4-byte startup length prefix split across SO_RCVTIMEO ticks (>100ms) succeeds!
    let mut c1 = {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0\0");
        let len_bytes = i32::try_from(body.len() + 4).unwrap().to_be_bytes();
        // Split the 4-byte length prefix across a 130ms pause (> 100ms SO_RCVTIMEO).
        s.write_all(&len_bytes[..2]).unwrap();
        s.flush().unwrap();
        thread::sleep(Duration::from_millis(130));
        s.write_all(&len_bytes[2..]).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        let mut client = PgClient { stream: s };
        let resp = client.read_until_ready();
        assert_eq!(resp.ready_status, b'I');
        assert!(resp.errors.is_empty(), "{:?}", resp.errors);
        client
    };

    // 3. While c1 occupies max_connections=1, a second client sending SSLRequest gets 'N' first,
    //    then sends StartupMessage and receives SQLSTATE 53300 FATAL.
    {
        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut ssl = Vec::new();
        ssl.extend_from_slice(&8_i32.to_be_bytes());
        ssl.extend_from_slice(&80_877_103_i32.to_be_bytes());
        s2.write_all(&ssl).unwrap();
        s2.flush().unwrap();
        let mut reply = [0u8; 1];
        s2.read_exact(&mut reply).unwrap();
        assert_eq!(
            reply[0], b'N',
            "SSLRequest must be answered with 'N' before 53300 rejection"
        );

        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0\0");
        let len = i32::try_from(body.len() + 4).unwrap();
        s2.write_all(&len.to_be_bytes()).unwrap();
        s2.write_all(&body).unwrap();
        s2.flush().unwrap();

        let mut hdr = [0u8; 5];
        s2.read_exact(&mut hdr).unwrap();
        assert_eq!(hdr[0], b'E');
        let msg_len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut err_body = vec![0u8; msg_len - 4];
        s2.read_exact(&mut err_body).unwrap();
        let text = String::from_utf8_lossy(&err_body);
        assert!(text.contains("53300"), "expected 53300 FATAL, got {text:?}");
    }

    // 4. Stalled partial regular frame body hits connection_timeout (closes stalled-byte bypass).
    c1.stream.write_all(b"Q").unwrap();
    c1.stream.write_all(&100_i32.to_be_bytes()).unwrap();
    c1.stream.write_all(b"SELECT").unwrap();
    c1.stream.flush().unwrap();
    let mut hdr = [0u8; 5];
    c1.stream.read_exact(&mut hdr).unwrap();
    assert_eq!(hdr[0], b'E');
    let msg_len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut err_body = vec![0u8; msg_len - 4];
    c1.stream.read_exact(&mut err_body).unwrap();
    let text = String::from_utf8_lossy(&err_body);
    assert!(
        text.contains("57P01"),
        "expected 57P01 timeout, got {text:?}"
    );

    handle.shutdown().unwrap();
}

#[test]
fn pgwire_empty_result_oids_match_non_empty_and_decimal_oid_1700_works() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);
    let setup = c.query(
        "CREATE TABLE docs (id INT PRIMARY KEY, title TEXT NOT NULL, price DECIMAL(10, 2) NOT NULL);
         CREATE FULLTEXT INDEX idx_docs_fts ON docs (title);",
    );
    assert!(setup.errors.is_empty(), "setup failed: {:?}", setup.errors);

    // Insert the Decimal row via Extended Query with NUMERICOID (1700).
    {
        let mut parse = Vec::new();
        parse.extend_from_slice(b"ins_dec\0INSERT INTO docs VALUES (1, 'laptop camera', $1)\0");
        parse.extend_from_slice(&1_i16.to_be_bytes());
        parse.extend_from_slice(&1700_i32.to_be_bytes());
        c.send_msg(b'P', &parse);
        let param = b"19.95";
        let mut bind = Vec::new();
        bind.extend_from_slice(b"\0ins_dec\0");
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&1_i16.to_be_bytes());
        bind.extend_from_slice(&(param.len() as i32).to_be_bytes());
        bind.extend_from_slice(param);
        bind.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'B', &bind);
        let mut exec = Vec::new();
        exec.push(0);
        exec.extend_from_slice(&0_i32.to_be_bytes());
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        let ins_r = c.read_until_ready();
        assert!(
            ins_r.errors.is_empty(),
            "decimal insert failed: {:?}",
            ins_r.errors
        );
    }

    // 1. Empty results and LIMIT 0 must produce identical RowDescription OIDs to non-empty hits.
    let hit = c.query(
        "SELECT NOT fts_match('camera') AS no_cam, CAST(id AS TEXT) AS id_txt
         FROM docs
         WHERE fts_match('laptop')",
    );
    assert!(hit.errors.is_empty(), "{:?}", hit.errors);
    assert_eq!(hit.rows.len(), 1);
    assert_eq!(
        hit.columns,
        vec![("no_cam".to_owned(), 16), ("id_txt".to_owned(), 25)]
    );

    let miss = c.query(
        "SELECT NOT fts_match('camera') AS no_cam, CAST(id AS TEXT) AS id_txt
         FROM docs
         WHERE fts_match('unfindable')",
    );
    assert!(miss.errors.is_empty(), "{:?}", miss.errors);
    assert_eq!(miss.rows.len(), 0);
    assert_eq!(miss.columns, hit.columns);

    let lim0 = c.query(
        "SELECT NOT fts_match('camera') AS no_cam, CAST(id AS TEXT) AS id_txt
         FROM docs
         WHERE fts_match('laptop')
         LIMIT 0",
    );
    assert!(lim0.errors.is_empty(), "{:?}", lim0.errors);
    assert_eq!(lim0.rows.len(), 0);
    assert_eq!(lim0.columns, hit.columns);

    // 2. DataType::from_pg_oid(1700) decodes NUMERICOID parameters in Extended Query.
    assert_eq!(
        rizzdb::DataType::from_pg_oid(1700),
        Some(rizzdb::DataType::Decimal {
            precision: 18,
            scale: 6
        })
    );
    let mut parse = Vec::new();
    parse.extend_from_slice(b"dec_q\0SELECT id, price FROM docs WHERE price = $1\0");
    parse.extend_from_slice(&1_i16.to_be_bytes());
    parse.extend_from_slice(&1700_i32.to_be_bytes()); // NUMERICOID
    c.send_msg(b'P', &parse);

    let param = b"19.95";
    let mut bind = Vec::new();
    bind.extend_from_slice(b"\0dec_q\0");
    bind.extend_from_slice(&0_i16.to_be_bytes());
    bind.extend_from_slice(&1_i16.to_be_bytes());
    bind.extend_from_slice(&(param.len() as i32).to_be_bytes());
    bind.extend_from_slice(param);
    bind.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'B', &bind);

    let mut exec = Vec::new();
    exec.push(0);
    exec.extend_from_slice(&0_i32.to_be_bytes());
    c.send_msg(b'E', &exec);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();

    let dec_r = c.read_until_ready();
    assert!(dec_r.errors.is_empty(), "{:?}", dec_r.errors);
    assert_eq!(dec_r.rows.len(), 1);
    assert_eq!(dec_r.rows[0][0].as_deref(), Some("1"));
    assert_eq!(dec_r.rows[0][1].as_deref(), Some("19.95"));

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_checkpoint_and_compact_gating_and_execution() {
    // 1. Default ServerConfig (`allow_maintenance: false`) rejects CHECKPOINT and COMPACT with 42501
    //    over both Simple Query and Extended Query.
    {
        let db = Database::in_memory().unwrap();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut c = PgClient::connect(handle.local_addr(), false);
        let setup = c.query(
            "CREATE TABLE items (id INT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'one');",
        );
        assert!(setup.errors.is_empty(), "{:?}", setup.errors);

        let chk = c.query("CHECKPOINT");
        assert_eq!(chk.errors.len(), 1, "{chk:?}");
        assert_eq!(chk.errors[0].0, "42501");

        let cmp = c.query("COMPACT TABLE items");
        assert_eq!(cmp.errors.len(), 1, "{cmp:?}");
        assert_eq!(cmp.errors[0].0, "42501");

        // Extended Query Parse + Describe + Bind + Execute also fails Execute with 42501.
        let mut parse = Vec::new();
        parse.extend_from_slice(b"maint_q\0COMPACT TABLE items\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        c.send_msg(b'D', b"Smaint_q\0");
        let mut bind = Vec::new();
        bind.extend_from_slice(b"\0maint_q\0");
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'B', &bind);
        let mut exec = Vec::new();
        exec.push(0);
        exec.extend_from_slice(&0_i32.to_be_bytes());
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        let ext = c.read_until_ready();
        assert_eq!(ext.errors.len(), 1, "{ext:?}");
        assert_eq!(ext.errors[0].0, "42501");

        c.terminate();
        handle.shutdown().unwrap();
    }

    // 2. Opt-in `allow_maintenance: true` runs CHECKPOINT and COMPACT TABLE over Simple and
    //    Extended Query, reports 42P01 on unknown tables, and rejects execution inside BEGIN.
    {
        let db = Database::in_memory_with(DatabaseConfig {
            workers: 0,
            ..Default::default()
        })
        .unwrap();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                allow_maintenance: true,
                ..Default::default()
            },
        )
        .unwrap();
        let mut c = PgClient::connect(handle.local_addr(), false);
        let setup = c.query(
            "CREATE TABLE items (id INT PRIMARY KEY, v TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'alpha'), (2, 'beta');",
        );
        assert!(setup.errors.is_empty(), "{:?}", setup.errors);

        let chk = c.query("CHECKPOINT");
        assert!(chk.errors.is_empty(), "{chk:?}");
        assert_eq!(chk.commands, vec!["CHECKPOINT".to_owned()]);

        let more = c.query(
            "ALTER TABLE items ADD COLUMN extra INT NOT NULL DEFAULT 7;
             INSERT INTO items VALUES (3, 'gamma', 9);",
        );
        assert!(more.errors.is_empty(), "{:?}", more.errors);

        let cmp = c.query("COMPACT TABLE items");
        assert!(cmp.errors.is_empty(), "{cmp:?}");
        assert_eq!(cmp.commands, vec!["COMPACT TABLE".to_owned()]);

        // Extended Query execution of COMPACT items succeeds with CommandComplete "COMPACT TABLE".
        let mut parse = Vec::new();
        parse.extend_from_slice(b"cmp_ext\0COMPACT items\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        let mut bind = Vec::new();
        bind.extend_from_slice(b"\0cmp_ext\0");
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'B', &bind);
        let mut exec = Vec::new();
        exec.push(0);
        exec.extend_from_slice(&0_i32.to_be_bytes());
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        let ext = c.read_until_ready();
        assert!(ext.errors.is_empty(), "{ext:?}");
        assert_eq!(ext.commands, vec!["COMPACT TABLE".to_owned()]);

        let q = c.query("SELECT id, v, extra FROM items ORDER BY id ASC");
        assert!(q.errors.is_empty(), "{q:?}");
        assert_eq!(q.rows.len(), 3);
        assert_eq!(q.rows[0][2].as_deref(), Some("7"));
        assert_eq!(q.rows[2][2].as_deref(), Some("9"));

        let missing = c.query("COMPACT TABLE missing_tbl");
        assert_eq!(missing.errors.len(), 1, "{missing:?}");
        assert_eq!(missing.errors[0].0, "42P01");

        // Inside BEGIN, CHECKPOINT fails and aborts the transaction block; ROLLBACK recovers.
        let b = c.query("BEGIN");
        assert_eq!(b.ready_status, b'T');
        let in_tx = c.query("CHECKPOINT");
        assert_eq!(in_tx.errors.len(), 1, "{in_tx:?}");
        assert_eq!(in_tx.ready_status, b'E');
        let rb = c.query("ROLLBACK");
        assert!(rb.errors.is_empty(), "{rb:?}");
        assert_eq!(rb.ready_status, b'I');

        c.terminate();
        handle.shutdown().unwrap();
    }
}
