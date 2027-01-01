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
    backend_key: Option<(u32, u32)>,
}

#[derive(Debug)]
struct PgResponse {
    columns: Vec<(String, i32)>,
    rows: Vec<Vec<Option<String>>>,
    commands: Vec<String>,
    notices: Vec<(String, String)>,
    errors: Vec<(String, String)>,
    param_statuses: Vec<(String, String)>,
    copy_data: Vec<u8>,
    ready_status: u8,
}

impl PgClient {
    fn connect(addr: SocketAddr, request_ssl: bool) -> Self {
        Self::connect_with_params(addr, request_ssl, &[])
    }

    fn connect_with_params(
        addr: SocketAddr,
        request_ssl: bool,
        extra_params: &[(&str, &str)],
    ) -> Self {
        let mut stream = TcpStream::connect(addr).expect("connect to server");
        let _ = stream.set_nodelay(true);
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
        body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0");
        for (k, v) in extra_params {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let len = i32::try_from(body.len() + 4).expect("startup len fits i32");
        stream
            .write_all(&len.to_be_bytes())
            .expect("write startup len");
        stream.write_all(&body).expect("write startup body");
        stream.flush().expect("flush startup");

        let mut client = Self {
            stream,
            backend_key: None,
        };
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

    fn read_msg(&mut self) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        self.stream.read_exact(&mut hdr).expect("read msg header");
        let tag = hdr[0];
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        self.stream.read_exact(&mut body).expect("read msg body");
        (tag, body)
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
            param_statuses: Vec::new(),
            copy_data: Vec::new(),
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
                b'S' => {
                    let k_end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                    let k = String::from_utf8_lossy(&body[..k_end]).into_owned();
                    let v_start = (k_end + 1).min(body.len());
                    let v_end = body[v_start..]
                        .iter()
                        .position(|&b| b == 0)
                        .map_or(body.len(), |p| v_start + p);
                    let v = String::from_utf8_lossy(&body[v_start..v_end]).into_owned();
                    resp.param_statuses.push((k, v));
                }
                b'Z' => {
                    resp.ready_status = body[0];
                    return resp;
                }
                b'K' => {
                    if body.len() == 8 {
                        let pid = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                        let key = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                        self.backend_key = Some((pid, key));
                    }
                }
                b'd' => resp.copy_data.extend_from_slice(&body),
                b'R' | b'I' | b'1' | b'2' | b'3' | b't' | b'n' | b's' | b'H' | b'c' => {}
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
            ("id".to_owned(), 23),
            ("owner".to_owned(), 25),
            ("balance".to_owned(), 23),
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
    let backup_root = tempdir().unwrap();

    // 1. Default config (allow_maintenance: false, backup_root: None) fails with 42501.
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
    assert_eq!(r.errors[0].0, "42501", "unexpected error: {:?}", r.errors);
    c.terminate();
    handle.shutdown().unwrap();

    // 2. backup_root set without allow_maintenance still fails with 42501.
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
    let r = c.query("BACKUP TO 'snap_denied'");
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].0, "42501", "unexpected error: {:?}", r.errors);
    assert!(!backup_root.path().join("snap_denied").exists());
    c.terminate();
    handle.shutdown().unwrap();

    // 3. allow_maintenance set without backup_root fails with 0A000.
    let db = Database::open(data_dir.path()).unwrap();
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
    let r = c.query("BACKUP TO 'snap_no_root'");
    assert_eq!(r.errors.len(), 1);
    assert_eq!(r.errors[0].0, "0A000", "unexpected error: {:?}", r.errors);
    c.terminate();
    handle.shutdown().unwrap();

    // 4. Both allow_maintenance and backup_root configured: blocks traversal, external abs,
    //    sibling prefix, symlinks, and non-empty directories; allows valid targets inside root.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside_dir.path(), backup_root.path().join("sym_final"))
            .unwrap();
        std::os::unix::fs::symlink(outside_dir.path(), backup_root.path().join("sym_mid")).unwrap();
    }
    let nonempty_file = backup_root.path().join("nonempty_file");
    std::fs::create_dir_all(&nonempty_file).unwrap();
    std::fs::write(nonempty_file.join("keep.txt"), b"keep").unwrap();
    let nonempty_sub = backup_root.path().join("nonempty_sub");
    std::fs::create_dir_all(nonempty_sub.join("sub")).unwrap();

    let db = Database::open(data_dir.path()).unwrap();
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
    let mut c = PgClient::connect(handle.local_addr(), false);
    c.query("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1);");

    let r_trav = c.query("BACKUP TO '../escape'");
    assert_eq!(r_trav.errors.len(), 1);
    assert_eq!(r_trav.errors[0].0, "22P02");

    let r_abs = c.query(&format!("BACKUP TO '{}'", outside_dir.path().display()));
    assert_eq!(r_abs.errors.len(), 1);
    assert_eq!(r_abs.errors[0].0, "22P02");

    let r_sib = c.query(&format!(
        "BACKUP TO '{}2/snap'",
        backup_root.path().display()
    ));
    assert_eq!(r_sib.errors.len(), 1);
    assert_eq!(r_sib.errors[0].0, "22P02");

    #[cfg(unix)]
    {
        let r_sym = c.query("BACKUP TO 'sym_final'");
        assert_eq!(r_sym.errors.len(), 1);
        assert_eq!(r_sym.errors[0].0, "22P02");

        let r_sym_mid = c.query("BACKUP TO 'sym_mid/sub/deep'");
        assert_eq!(r_sym_mid.errors.len(), 1);
        assert_eq!(r_sym_mid.errors[0].0, "22P02");
        assert!(
            std::fs::read_dir(outside_dir.path())
                .unwrap()
                .next()
                .is_none()
        );
    }

    for name in ["nonempty_file", "nonempty_sub"] {
        let r_ne = c.query(&format!("BACKUP TO '{name}'"));
        assert_eq!(r_ne.errors.len(), 1);
        assert_eq!(r_ne.errors[0].0, "XX000", "{name}: {:?}", r_ne.errors);
        assert!(
            !backup_root
                .path()
                .join(name)
                .join(rizzdb_log::LOCK_FILE)
                .exists()
        );
    }
    assert_eq!(
        std::fs::read(nonempty_file.join("keep.txt")).unwrap(),
        b"keep"
    );

    let r_ok = c.query("BACKUP TO 'snap1'");
    assert!(r_ok.errors.is_empty(), "{:?}", r_ok.errors);
    assert_eq!(r_ok.rows.len(), 1);

    let r_nested = c.query("BACKUP TO 'nested/snap2'");
    assert!(r_nested.errors.is_empty(), "{:?}", r_nested.errors);
    assert_eq!(r_nested.rows.len(), 1);

    let abs_inside = backup_root.path().join("abs_snap");
    let r_abs_ok = c.query(&format!("BACKUP TO '{}'", abs_inside.display()));
    assert!(r_abs_ok.errors.is_empty(), "{:?}", r_abs_ok.errors);
    assert_eq!(r_abs_ok.rows.len(), 1);

    c.terminate();
    handle.shutdown().unwrap();

    for snap in [
        backup_root.path().join("snap1"),
        backup_root.path().join("nested/snap2"),
        abs_inside,
    ] {
        let reopened = Database::open(snap).unwrap();
        assert_eq!(reopened.query("SELECT id FROM t").unwrap().len(), 1);
        reopened.close().unwrap();
    }
}

#[test]
fn pgwire_rejects_unsupported_txn_and_set_with_0a000() {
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

    // Unsupported BEGIN modes and SETs rejected with 0A000 (not silently downgraded to SI RW).
    for sql in [
        "BEGIN ISOLATION LEVEL SERIALIZABLE",
        "BEGIN ISOLATION LEVEL READ COMMITTED",
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SET work_mem = '64MB'",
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
    // BEGIN READ ONLY enforces 25006 on writes.
    assert!(c.query("BEGIN TRANSACTION READ ONLY").errors.is_empty());
    let ro_err = c.query("INSERT INTO s VALUES (1, 10)");
    assert_eq!(ro_err.errors.len(), 1);
    assert_eq!(ro_err.errors[0].0, "25006");
    assert!(c.query("ROLLBACK").errors.is_empty());

    // Savepoint commands outside a transaction return 25P01 (no active SQL transaction).
    for sql in [
        "SAVEPOINT sp1",
        "RELEASE SAVEPOINT sp1",
        "ROLLBACK TO SAVEPOINT sp1",
    ] {
        let r = c.query(sql);
        assert_eq!(r.errors.len(), 1, "expected 25P01 for {sql:?}, got {r:?}");
        assert_eq!(r.errors[0].0, "25P01", "{sql}: {:?}", r.errors);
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

    // Inside BEGIN: ROLLBACK TO an unknown savepoint errors with 3B001 and enters aborted 'E'
    // state until explicit ROLLBACK (or rollback to a valid outer savepoint).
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
    assert_eq!(sp_err.errors[0].0, "3B001");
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
    let stmt_mem = handle.database_metrics().query_memory_used_bytes;
    assert!(
        stmt_mem > 0,
        "prepared statement must hold a live QueryMemoryPool reservation"
    );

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
    let with_portal_mem = handle.database_metrics().query_memory_used_bytes;
    assert!(
        with_portal_mem > stmt_mem,
        "suspended portal must hold additional QueryMemoryPool reservation"
    );

    // ROLLBACK destroys suspended portals and releases their QueryMemoryPool reservation
    // (leaving only the prepared statement's own reservation).
    assert_eq!(c.query("ROLLBACK").ready_status, b'I');
    let after_rollback_mem = handle.database_metrics().query_memory_used_bytes;
    assert!(
        after_rollback_mem < with_portal_mem && after_rollback_mem >= stmt_mem,
        "ROLLBACK must release suspended portal memory while keeping s1 reserved: before={with_portal_mem}, after={after_rollback_mem}, stmt={stmt_mem}"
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

    assert_eq!(c.query("DEALLOCATE ALL").ready_status, b'I');
    assert_eq!(
        handle.database_metrics().query_memory_used_bytes,
        0,
        "DEALLOCATE ALL must release all prepared statement reservations"
    );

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
            connection_timeout: Some(Duration::from_millis(220)),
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
    thread::sleep(Duration::from_millis(20));

    // 2. Partial 4-byte startup length prefix split across SO_RCVTIMEO ticks (>100ms) succeeds!
    let mut c1 = {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0\0");
        let len_bytes = i32::try_from(body.len() + 4).unwrap().to_be_bytes();
        // Split the 4-byte length prefix across a 120ms pause (> 100ms SO_RCVTIMEO).
        s.write_all(&len_bytes[..2]).unwrap();
        s.flush().unwrap();
        thread::sleep(Duration::from_millis(120));
        s.write_all(&len_bytes[2..]).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        let mut client = PgClient {
            stream: s,
            backend_key: None,
        };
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
            precision: 38,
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

#[test]
fn pgwire_streams_large_result_sets_under_tight_memory_budget() {
    let budget = 512 * 1024;
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        query_memory_limit: Some(budget),
        ..Default::default()
    })
    .unwrap();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY, v INT NOT NULL, payload TEXT NOT NULL)")
        .unwrap();
    // 1,200 rows × ~1.5 KiB text = ~1.8 MiB total (> 3.5× the 512 KiB query memory limit).
    let payload = "p".repeat(1_500);
    for chunk_start in (1..=1_200_i64).step_by(100) {
        let mut sql = String::from("INSERT INTO big VALUES ");
        for i in chunk_start..(chunk_start + 100).min(1_201) {
            if i > chunk_start {
                sql.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(sql, "({i}, {}, '{payload}')", i * 2);
        }
        db.execute(&sql).unwrap();
    }
    // Checkpoint so the scan streams from LSM/column runs in bounded batches.
    db.checkpoint().unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(budget),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    // 1. Simple Query full scan streams past the 512 KiB budget cleanly.
    let simple = c.query("SELECT id, v, payload FROM big");
    assert!(
        simple.errors.is_empty(),
        "simple errors: {:?}",
        simple.errors
    );
    assert_eq!(simple.rows.len(), 1_200);
    assert_eq!(simple.commands, vec!["SELECT 1200".to_owned()]);
    assert_eq!(simple.rows[0][2].as_deref().map(str::len), Some(1_500));

    // 2. Extended Query unbounded Execute (max_rows = 0) streams cleanly.
    let mut parse = Vec::new();
    parse.extend_from_slice(b"scan_all\0SELECT id, v, payload FROM big\0");
    parse.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &parse);
    let mut bind = Vec::new();
    bind.extend_from_slice(b"\0scan_all\0");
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
    assert!(ext.errors.is_empty(), "ext errors: {:?}", ext.errors);
    assert_eq!(ext.rows.len(), 1_200);
    assert_eq!(ext.commands, vec!["SELECT 1200".to_owned()]);

    // 3. Vectorized expression streaming scan under the same 512 KiB budget.
    let expr = c.query("SELECT id, v + 1 AS v1, payload FROM big WHERE v >= 0");
    assert!(expr.errors.is_empty(), "expr errors: {:?}", expr.errors);
    assert_eq!(expr.rows.len(), 1_200);
    assert_eq!(expr.commands, vec!["SELECT 1200".to_owned()]);

    // 4. Streaming LIMIT + OFFSET without ORDER BY.
    let page = c.query("SELECT id, v FROM big LIMIT 250 OFFSET 100");
    assert!(page.errors.is_empty(), "page errors: {:?}", page.errors);
    assert_eq!(page.rows.len(), 250);
    assert_eq!(page.commands, vec!["SELECT 250".to_owned()]);

    // 5. Pipeline-breaking full sort on ~1.8 MiB completes under the 512 KiB budget by spilling
    //    sorted runs to disk (ADR-0080).
    let sorted = c.query("SELECT id, payload FROM big ORDER BY payload DESC");
    assert!(
        sorted.errors.is_empty(),
        "spilling sort errors: {:?}",
        sorted.errors
    );
    assert_eq!(sorted.rows.len(), 1_200);
    assert_eq!(sorted.commands, vec!["SELECT 1200".to_owned()]);

    // 6. Contrast: an unspillable single scalar allocation exceeding the 512 KiB budget still
    //    fails cleanly with SQLSTATE 53200.
    let oom = c.query("SELECT STRING_AGG(payload, ',') FROM big");
    assert_eq!(oom.errors.len(), 1, "expected 53200 OOM, got {oom:?}");
    assert_eq!(oom.errors[0].0, "53200");

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_mixed_direction_top_n_and_spilled_sort_under_tight_budget() {
    let budget = 512 * 1024;
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        query_memory_limit: Some(budget),
        ..Default::default()
    })
    .unwrap();
    db.execute(
        "CREATE TABLE catalog (id BIGINT PRIMARY KEY, price BIGINT NOT NULL, score BIGINT NOT NULL, payload TEXT NOT NULL)",
    )
    .unwrap();
    db.execute("CREATE INDEX idx_catalog_price ON catalog USING ORDERED (price, id)")
        .unwrap();
    let payload = "q".repeat(1_200);
    for chunk_start in (1..=1_500_i64).step_by(100) {
        let mut sql = String::from("INSERT INTO catalog VALUES ");
        for i in chunk_start..(chunk_start + 100).min(1_501) {
            if i > chunk_start {
                sql.push(',');
            }
            use std::fmt::Write as _;
            let price = ((i * 37) % 25) * 100;
            let score = (i * 19) % 30;
            let _ = write!(sql, "({i}, {price}, {score}, '{payload}')");
        }
        db.execute(&sql).unwrap();
    }
    db.checkpoint().unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(budget),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    // 1. Mixed-direction indexed Top-N ORDER BY price DESC, id ASC LIMIT 24 succeeds with 0 OOM.
    let indexed = c.query(
        "SELECT id, price, payload FROM catalog ORDER BY price DESC, id ASC LIMIT 24 OFFSET 5",
    );
    assert!(indexed.errors.is_empty(), "{:?}", indexed.errors);
    assert_eq!(indexed.rows.len(), 24);
    for pair in indexed.rows.windows(2) {
        let p0: i64 = pair[0][1].as_deref().unwrap().parse().unwrap();
        let p1: i64 = pair[1][1].as_deref().unwrap().parse().unwrap();
        let id0: i64 = pair[0][0].as_deref().unwrap().parse().unwrap();
        let id1: i64 = pair[1][0].as_deref().unwrap().parse().unwrap();
        assert!(p0 > p1 || (p0 == p1 && id0 < id1));
    }

    // 2. Unindexed Top-N ORDER BY score DESC, id ASC LIMIT 24 succeeds via bounded heap with 0 OOM.
    let unindexed =
        c.query("SELECT id, score, payload FROM catalog ORDER BY score DESC, id ASC LIMIT 24");
    assert!(unindexed.errors.is_empty(), "{:?}", unindexed.errors);
    assert_eq!(unindexed.rows.len(), 24);
    for pair in unindexed.rows.windows(2) {
        let s0: i64 = pair[0][1].as_deref().unwrap().parse().unwrap();
        let s1: i64 = pair[1][1].as_deref().unwrap().parse().unwrap();
        let id0: i64 = pair[0][0].as_deref().unwrap().parse().unwrap();
        let id1: i64 = pair[1][0].as_deref().unwrap().parse().unwrap();
        assert!(s0 > s1 || (s0 == s1 && id0 < id1));
    }

    // 3. Unbounded mixed-direction sort over ~1.8 MiB spills cleanly under the 512 KiB budget.
    let full = c.query("SELECT id, score, payload FROM catalog ORDER BY score DESC, id ASC");
    assert!(full.errors.is_empty(), "{:?}", full.errors);
    assert_eq!(full.rows.len(), 1_500);
    assert_eq!(
        unindexed.rows.iter().map(|r| &r[0]).collect::<Vec<_>>(),
        full.rows[..24].iter().map(|r| &r[0]).collect::<Vec<_>>()
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_bitmap_and_json_bitmap_aggregates_and_counts() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })
    .unwrap();
    db.execute(
        "CREATE TABLE catalog (
            id BIGINT PRIMARY KEY,
            grp BIGINT NOT NULL,
            stock BIGINT NOT NULL,
            amount BIGINT NOT NULL,
            attrs JSON
        ) WITH (storage = 'column')",
    )
    .unwrap();
    db.execute("CREATE INDEX idx_cat_grp ON catalog USING BITMAP (grp)")
        .unwrap();
    db.execute("CREATE INDEX idx_cat_stock ON catalog USING BITMAP (stock BANDS (1, 10, 20, 50))")
        .unwrap();
    db.execute("CREATE INDEX idx_cat_amt ON catalog USING ORDERED (amount, id)")
        .unwrap();
    db.execute("CREATE INDEX idx_cat_attrs ON catalog USING BITMAP (attrs)")
        .unwrap();
    db.execute(
        r#"INSERT INTO catalog VALUES
            (1, 1, 0,  100, JSON '{"cpu":"M3","touch":true}'),
            (2, 1, 15, 500, JSON '{"cpu":"M3","touch":false}'),
            (3, 1, 20, 300, JSON '{"cpu":"i7","touch":true}'),
            (4, 2, 25, 900, JSON '{"cpu":"i7","touch":false}'),
            (5, 2, 60, 200, NULL)"#,
    )
    .unwrap();
    db.checkpoint().unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    let cnt = c.query("SELECT COUNT(*) FROM catalog");
    assert!(cnt.errors.is_empty(), "{:?}", cnt.errors);
    assert_eq!(cnt.rows, vec![vec![Some("5".to_owned())]]);

    let low = c.query("SELECT COUNT(*) FROM catalog WHERE stock <= 20");
    assert!(low.errors.is_empty(), "{:?}", low.errors);
    assert_eq!(low.rows, vec![vec![Some("3".to_owned())]]);

    let mm = c.query("SELECT MIN(amount), MAX(amount) FROM catalog WHERE grp = 1");
    assert!(mm.errors.is_empty(), "{:?}", mm.errors);
    assert_eq!(
        mm.rows,
        vec![vec![Some("100".to_owned()), Some("500".to_owned())]]
    );

    let jgrp = c.query(
        "SELECT attrs->>'cpu', COUNT(*) FROM catalog GROUP BY attrs->>'cpu' ORDER BY 1 ASC NULLS LAST",
    );
    assert!(jgrp.errors.is_empty(), "{:?}", jgrp.errors);
    assert_eq!(
        jgrp.rows,
        vec![
            vec![Some("M3".to_owned()), Some("2".to_owned())],
            vec![Some("i7".to_owned()), Some("2".to_owned())],
            vec![None, Some("1".to_owned())],
        ]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_fts_ordered_stop_and_facet_pushdown() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })
    .unwrap();
    db.execute(
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            grp BIGINT NOT NULL,
            maker TEXT NOT NULL,
            score BIGINT NOT NULL,
            title TEXT NOT NULL,
            attrs JSON
        ) WITH (storage = 'column')",
    )
    .unwrap();
    db.execute("CREATE INDEX idx_p_fts ON products USING FULLTEXT (title)")
        .unwrap();
    db.execute("CREATE INDEX idx_p_grp ON products USING BITMAP (grp)")
        .unwrap();
    db.execute("CREATE INDEX idx_p_maker ON products USING BITMAP (maker)")
        .unwrap();
    db.execute("CREATE INDEX idx_p_score ON products USING ORDERED (score, id)")
        .unwrap();
    db.execute("CREATE INDEX idx_p_attrs ON products USING BITMAP (attrs)")
        .unwrap();
    db.execute(
        r#"INSERT INTO products VALUES
            (1, 1, 'Alpha', 90, 'Pro Laptop 14', JSON '{"cpu":"M3"}'),
            (2, 1, 'Alpha', 85, 'Pro Laptop 16', JSON '{"cpu":"M3"}'),
            (3, 1, 'Beta',  95, 'Air Book 13',   JSON '{"cpu":"M2"}'),
            (4, 1, 'Beta',  92, 'Pro Studio',    JSON '{"cpu":"i7"}'),
            (5, 2, 'Alpha', 99, 'Pro Desktop',   JSON '{"cpu":"M3"}')"#,
    )
    .unwrap();
    db.checkpoint().unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    let sug = c.query(
        "SELECT id, score FROM products WHERE fts_match('pro') AND grp = 1 ORDER BY score DESC, id DESC LIMIT 2",
    );
    assert!(sug.errors.is_empty(), "{:?}", sug.errors);
    assert_eq!(
        sug.rows,
        vec![
            vec![Some("4".to_owned()), Some("92".to_owned())],
            vec![Some("1".to_owned()), Some("90".to_owned())],
        ]
    );

    let cnt = c.query("SELECT COUNT(*) FROM products WHERE fts_match('pro') AND grp = 1");
    assert!(cnt.errors.is_empty(), "{:?}", cnt.errors);
    assert_eq!(cnt.rows, vec![vec![Some("3".to_owned())]]);

    let jf = c.query(
        "SELECT attrs->>'cpu', COUNT(*) FROM products WHERE fts_match('pro') AND grp = 1 GROUP BY attrs->>'cpu' ORDER BY 1 ASC",
    );
    assert!(jf.errors.is_empty(), "{:?}", jf.errors);
    assert_eq!(
        jf.rows,
        vec![
            vec![Some("M3".to_owned()), Some("2".to_owned())],
            vec![Some("i7".to_owned()), Some("1".to_owned())],
        ]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_htap_pre_agg_join_late_pk_lookup() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })
    .unwrap();
    db.execute(
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            sku TEXT NOT NULL,
            name TEXT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    db.execute(
        "CREATE TABLE order_items (
            id BIGINT PRIMARY KEY,
            product_id BIGINT,
            qty BIGINT NOT NULL,
            line_cents BIGINT NOT NULL
        ) WITH (storage = 'column')",
    )
    .unwrap();
    db.execute(
        "INSERT INTO products VALUES
            (1, 'SKU-1', 'Alpha'),
            (2, 'SKU-2', 'Beta'),
            (3, 'SKU-3', 'Gamma')",
    )
    .unwrap();
    db.execute(
        "INSERT INTO order_items VALUES
            (1, 1, 2, 500),
            (2, 1, 3, 750),
            (3, 2, 1, 2000),
            (4, NULL, 9, 99999),
            (5, 999, 9, 88888)",
    )
    .unwrap();
    db.checkpoint().unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    let r = c.query(
        "SELECT p.id, p.sku, p.name, SUM(oi.qty) AS units, SUM(oi.line_cents) AS rev
         FROM order_items oi
         JOIN products p ON p.id = oi.product_id
         GROUP BY p.id, p.sku, p.name
         ORDER BY rev DESC, p.id ASC
         LIMIT 2",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.rows,
        vec![
            vec![
                Some("2".to_owned()),
                Some("SKU-2".to_owned()),
                Some("Beta".to_owned()),
                Some("1".to_owned()),
                Some("2000".to_owned()),
            ],
            vec![
                Some("1".to_owned()),
                Some("SKU-1".to_owned()),
                Some("Alpha".to_owned()),
                Some("5".to_owned()),
                Some("1250".to_owned()),
            ],
        ]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_pooler_session_gucs_reset_discard_deallocate_and_listen() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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
    let mut c = PgClient::connect_with_params(
        handle.local_addr(),
        false,
        &[("application_name", "pool-client")],
    );

    // Startup parameter is reflected by SHOW.
    let r = c.query("SHOW application_name");
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.rows, vec![vec![Some("pool-client".to_owned())]]);

    // SET updates GUC state and emits ParameterStatus for reported GUCs.
    let r = c.query("SET application_name = 'worker-1'");
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.commands, vec!["SET"]);
    assert!(
        r.param_statuses
            .contains(&("application_name".to_owned(), "worker-1".to_owned())),
        "expected ParameterStatus for application_name, got {:?}",
        r.param_statuses
    );
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("worker-1".to_owned())]]
    );

    // SET TO / TIME ZONE / NAMES / search_path / IntervalStyle / DateStyle / extra_float_digits.
    for (set_sql, show_sql, expected) in [
        (
            "SET search_path TO app, public",
            "SHOW search_path",
            "app, public",
        ),
        ("SET TIME ZONE 'Etc/UTC'", "SHOW TIME ZONE", "Etc/UTC"),
        ("SET DateStyle = 'ISO, YMD'", "SHOW DateStyle", "ISO, YMD"),
        (
            "SET IntervalStyle = 'iso_8601'",
            "SHOW IntervalStyle",
            "iso_8601",
        ),
        ("SET extra_float_digits = 3", "SHOW extra_float_digits", "3"),
        ("SET NAMES 'UTF8'", "SHOW client_encoding", "UTF8"),
        (
            "SET default_transaction_read_only = off",
            "SHOW default_transaction_read_only",
            "off",
        ),
    ] {
        let s = c.query(set_sql);
        assert!(s.errors.is_empty(), "{set_sql}: {s:?}");
        let sh = c.query(show_sql);
        assert!(sh.errors.is_empty(), "{show_sql}: {sh:?}");
        assert_eq!(sh.rows, vec![vec![Some(expected.to_owned())]], "{show_sql}");
    }
    let prague_tz = c.query("SET TIME ZONE 'Europe/Prague'");
    assert!(
        prague_tz.errors.is_empty(),
        "SET TIME ZONE 'Europe/Prague' should succeed: {prague_tz:?}"
    );
    assert_eq!(
        c.query("SHOW TIME ZONE").rows,
        vec![vec![Some("Europe/Prague".to_owned())]]
    );
    let bad_tz = c.query("SET TIME ZONE 'Mars/Olympus_Mons'");
    assert!(
        bad_tz.errors.iter().any(|(code, _)| code == "22023"),
        "invalid SET TIME ZONE must fail with 22023: {bad_tz:?}"
    );
    assert_eq!(
        c.query("SHOW TIME ZONE").rows,
        vec![vec![Some("Europe/Prague".to_owned())]]
    );

    // SHOW server_version / server_version_num, SHOW ALL, and unrecognized SHOW parameter -> 42704.
    assert_eq!(
        c.query("SHOW server_version").rows,
        vec![vec![Some("19.0 (RizzDB)".to_owned())]]
    );
    assert_eq!(
        c.query("SHOW server_version_num").rows,
        vec![vec![Some("190000".to_owned())]]
    );
    let all = c.query("SHOW ALL");
    assert!(all.errors.is_empty(), "{all:?}");
    assert_eq!(all.columns.len(), 3);
    assert!(
        all.rows
            .iter()
            .any(|row| row[0].as_deref() == Some("application_name")
                && row[1].as_deref() == Some("worker-1"))
    );
    let bad_show = c.query("SHOW no_such_guc_xyz");
    assert_eq!(bad_show.errors.len(), 1);
    assert_eq!(bad_show.errors[0].0, "42704");

    // RESET <param> and RESET ALL restore startup defaults and emit ParameterStatus.
    let r = c.query("RESET application_name");
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.commands, vec!["RESET"]);
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("pool-client".to_owned())]]
    );

    let r = c.query("RESET ALL");
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.commands, vec!["RESET"]);
    assert_eq!(
        c.query("SHOW TimeZone").rows,
        vec![vec![Some("UTC".to_owned())]]
    );
    assert_eq!(
        c.query("SHOW search_path").rows,
        vec![vec![Some("\"$user\", public".to_owned())]]
    );

    // Prepare statements, then test DEALLOCATE <name>, DEALLOCATE ALL, DISCARD PLANS/TEMP/ALL, CLOSE ALL.
    let mut parse = Vec::new();
    parse.extend_from_slice(b"ps1\0SELECT 1\0");
    parse.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &parse);
    let mut parse2 = Vec::new();
    parse2.extend_from_slice(b"ps2\0SELECT 2\0");
    parse2.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &parse2);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    assert!(c.read_until_ready().errors.is_empty());

    assert_eq!(
        c.query("DEALLOCATE PREPARE ps1").commands,
        vec!["DEALLOCATE"]
    );
    assert_eq!(c.query("DEALLOCATE ALL").commands, vec!["DEALLOCATE ALL"]);
    assert_eq!(c.query("DISCARD PLANS").commands, vec!["DISCARD PLANS"]);
    assert_eq!(
        c.query("DISCARD SEQUENCES").commands,
        vec!["DISCARD SEQUENCES"]
    );
    assert_eq!(c.query("DISCARD TEMP").commands, vec!["DISCARD TEMP"]);
    assert_eq!(c.query("CLOSE ALL").commands, vec!["CLOSE CURSOR"]);

    c.query("SET application_name = 'before-discard'");
    let disc = c.query("DISCARD ALL");
    assert!(disc.errors.is_empty(), "{disc:?}");
    assert_eq!(disc.commands, vec!["DISCARD ALL"]);
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("pool-client".to_owned())]]
    );

    // DISCARD ALL inside a transaction block fails with 25001 and aborts until ROLLBACK.
    assert_eq!(c.query("BEGIN").ready_status, b'T');
    let disc_tx = c.query("DISCARD ALL");
    assert_eq!(disc_tx.errors.len(), 1);
    assert_eq!(disc_tx.errors[0].0, "25001");
    assert_eq!(disc_tx.ready_status, b'E');
    assert_eq!(c.query("ROLLBACK").ready_status, b'I');

    // LISTEN / UNLISTEN / NOTIFY return clean 0A000 (not 42601 syntax error).
    for sql in [
        "LISTEN events",
        "UNLISTEN events",
        "UNLISTEN *",
        "NOTIFY events, 'hi'",
    ] {
        let r = c.query(sql);
        assert_eq!(r.errors.len(), 1, "{sql}: {r:?}");
        assert_eq!(r.errors[0].0, "0A000", "{sql}: {:?}", r.errors);
        assert_eq!(r.ready_status, b'I');
    }

    c.terminate();
    handle.shutdown().unwrap();
}

impl PgClient {
    /// Runs a `COPY ... FROM STDIN` statement, verifies `CopyInResponse ('G')`, sends `chunks`
    /// as `CopyData ('d')` frames, then sends either `CopyDone ('c')` or `CopyFail ('f')`, and
    /// returns the final `PgResponse` through `ReadyForQuery`.
    fn copy_in(&mut self, sql: &str, chunks: &[&[u8]], fail_reason: Option<&str>) -> PgResponse {
        let mut payload = sql.as_bytes().to_vec();
        payload.push(0);
        self.send_msg(b'Q', &payload);
        self.stream.flush().expect("flush COPY Q");

        // Expect CopyInResponse ('G').
        let mut hdr = [0u8; 5];
        self.stream
            .read_exact(&mut hdr)
            .expect("read CopyInResponse header");
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        self.stream
            .read_exact(&mut body)
            .expect("read CopyInResponse body");
        assert_eq!(
            hdr[0],
            b'G',
            "expected CopyInResponse ('G'), got '{}' ({:?})",
            hdr[0] as char,
            String::from_utf8_lossy(&body)
        );
        assert_eq!(body[0], 0, "expected overall text format 0");

        for chunk in chunks {
            self.send_msg(b'd', chunk);
        }
        match fail_reason {
            None => self.send_msg(b'c', &[]),
            Some(reason) => {
                let mut fb = reason.as_bytes().to_vec();
                fb.push(0);
                self.send_msg(b'f', &fb);
            }
        }
        self.stream.flush().expect("flush COPY data + terminator");
        self.read_until_ready()
    }
}

#[test]
fn pgwire_copy_from_stdin_text_csv_atomicity_and_errors() {
    let dir = tempdir().unwrap();
    let db = Database::open_or_create(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            ..Default::default()
        },
    )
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

    // 1. Direct-run bulk load path: empty unindexed on-disk LSM table, text COPY split mid-line,
    //    with escapes, \N NULLs, Decimal, Bool, Bytes, Json, and `\.` EOF sentinel.
    let ddl = c.query(
        "CREATE TABLE copy_t (
            id INT PRIMARY KEY,
            name TEXT,
            active BOOL NOT NULL,
            price DECIMAL(10, 2),
            raw BYTES,
            meta JSON
        )",
    );
    assert!(ddl.errors.is_empty(), "{ddl:?}");

    let chunk1 = b"1\talpha\\tbeta\\nline2\\\\end\tt\t12.50\t\\\\xdeadbeef\t{\"a\":1}\n2\t";
    let chunk2 = b"\\N\tf\t\\N\t\\N\t\\N\n\\.\n";
    let r = c.copy_in("COPY public.copy_t FROM STDIN", &[chunk1, chunk2], None);
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.commands, vec!["COPY 2".to_owned()]);
    assert_eq!(r.ready_status, b'I');

    let q = c.query("SELECT id, name, active, price, raw, meta FROM copy_t ORDER BY id");
    assert!(q.errors.is_empty(), "{q:?}");
    assert_eq!(q.rows.len(), 2);
    assert_eq!(q.rows[0][1].as_deref(), Some("alpha\tbeta\nline2\\end"));
    assert_eq!(q.rows[0][2].as_deref(), Some("t"));
    assert_eq!(q.rows[0][3].as_deref(), Some("12.50"));
    assert_eq!(q.rows[0][4].as_deref(), Some("\\xdeadbeef"));
    assert_eq!(q.rows[0][5].as_deref(), Some("{\"a\":1}"));
    assert_eq!(q.rows[1][1], None);
    assert_eq!(q.rows[1][2].as_deref(), Some("f"));
    assert_eq!(q.rows[1][3], None);

    // 2. Non-empty table + column subset + CSV with HEADER, custom DELIMITER/NULL/QUOTE,
    //    embedded delimiter/quote/newline, and quoted empty string "" vs unquoted NULL.
    let csv_part1 = b"id;name;active\r\n3;\"hello; \"\"world\"\"\nline2\";true\r\n4;\"\";";
    let csv_part2 = b"false\n5;NULL;t\n";
    let r = c.copy_in(
        "COPY copy_t (id, name, active) FROM STDIN WITH (FORMAT csv, HEADER true, DELIMITER ';', NULL 'NULL', QUOTE '\"', ESCAPE '\"')",
        &[csv_part1, csv_part2],
        None,
    );
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.commands, vec!["COPY 3".to_owned()]);

    let q = c.query("SELECT id, name, active, price FROM copy_t WHERE id >= 3 ORDER BY id");
    assert!(q.errors.is_empty(), "{q:?}");
    assert_eq!(
        q.rows,
        vec![
            vec![
                Some("3".to_owned()),
                Some("hello; \"world\"\nline2".to_owned()),
                Some("t".to_owned()),
                None,
            ],
            vec![
                Some("4".to_owned()),
                Some(String::new()),
                Some("f".to_owned()),
                None,
            ],
            vec![Some("5".to_owned()), None, Some("t".to_owned()), None],
        ]
    );

    // 3. Mid-stream bad row aborts atomically (0 partial rows) and drains remaining CopyData
    //    so the connection remains synchronized.
    let bad = c.copy_in(
        "COPY copy_t (id, name, active) FROM STDIN",
        &[b"100\tgood1\tt\nnot_an_int\tbad\tt\n", b"101\tgood2\tt\n"],
        None,
    );
    assert_eq!(bad.errors.len(), 1, "{bad:?}");
    assert_eq!(bad.errors[0].0, "22P02");
    assert_eq!(bad.ready_status, b'I');
    assert_eq!(
        c.query("SELECT COUNT(*) FROM copy_t WHERE id >= 100").rows,
        vec![vec![Some("0".to_owned())]]
    );

    // 4. CopyFail ('f') rolls back cleanly without committing partial rows.
    let fail = c.copy_in(
        "COPY copy_t (id, name, active) FROM STDIN",
        &[b"200\tpartial\tt\n"],
        Some("client aborted"),
    );
    assert_eq!(fail.errors.len(), 1, "{fail:?}");
    assert_eq!(fail.errors[0].0, "57014");
    assert_eq!(fail.ready_status, b'I');
    assert_eq!(
        c.query("SELECT COUNT(*) FROM copy_t WHERE id = 200").rows,
        vec![vec![Some("0".to_owned())]]
    );

    // 5. Explicit transaction: COPY inside BEGIN + ROLLBACK discards rows; BEGIN + COMMIT keeps them.
    assert_eq!(c.query("BEGIN").ready_status, b'T');
    let tx_copy = c.copy_in(
        "COPY copy_t (id, name, active) FROM STDIN WITH CSV",
        &[b"300,in_tx,true\n"],
        None,
    );
    assert!(tx_copy.errors.is_empty(), "{tx_copy:?}");
    assert_eq!(tx_copy.commands, vec!["COPY 1".to_owned()]);
    assert_eq!(tx_copy.ready_status, b'T');
    assert_eq!(c.query("ROLLBACK").ready_status, b'I');
    assert_eq!(
        c.query("SELECT COUNT(*) FROM copy_t WHERE id = 300").rows,
        vec![vec![Some("0".to_owned())]]
    );

    assert_eq!(c.query("BEGIN").ready_status, b'T');
    let tx_copy2 = c.copy_in(
        "COPY copy_t (id, name, active) FROM STDIN WITH CSV",
        &[b"301,committed,true\n"],
        None,
    );
    assert!(tx_copy2.errors.is_empty(), "{tx_copy2:?}");
    assert_eq!(c.query("COMMIT").ready_status, b'I');
    assert_eq!(
        c.query("SELECT COUNT(*) FROM copy_t WHERE id = 301").rows,
        vec![vec![Some("1".to_owned())]]
    );

    // 6. COPY TO STDOUT (text, CSV with HEADER & FORCE_QUOTE, column subset, and parenthesized query).
    let r =
        c.query("COPY copy_t (id, name) TO STDOUT WITH (FORMAT csv, HEADER, FORCE_QUOTE (name))");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.commands, vec!["COPY 6"]);
    let csv_out = String::from_utf8(r.copy_data).unwrap();
    assert_eq!(
        csv_out,
        "id,name\n1,\"alpha\tbeta\nline2\\end\"\n2,\n3,\"hello; \"\"world\"\"\nline2\"\n4,\"\"\n5,\n301,\"committed\"\n"
    );

    let r =
        c.query("COPY (SELECT id, name FROM copy_t WHERE id IN (1, 2, 301) ORDER BY id) TO STDOUT");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.commands, vec!["COPY 3"]);
    assert_eq!(
        String::from_utf8(r.copy_data).unwrap(),
        "1\talpha\\tbeta\\nline2\\\\end\n2\t\\N\n301\tcommitted\n"
    );

    // 7. Unsupported COPY variants return clean 0A000 before entering COPY mode.
    for sql in [
        "COPY copy_t FROM '/tmp/nope.csv'",
        "COPY copy_t TO '/tmp/nope.csv'",
        "COPY copy_t TO PROGRAM 'cat'",
        "COPY copy_t FROM STDIN WITH (FORMAT binary)",
    ] {
        let r = c.query(sql);
        assert_eq!(r.errors.len(), 1, "{sql}: {r:?}");
        assert_eq!(r.errors[0].0, "0A000", "{sql}: {:?}", r.errors);
        assert_eq!(r.ready_status, b'I');
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_savepoints_abort_recovery_and_check_constraints() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    let ddl = c.query(
        "CREATE TABLE ledgers (
            id INT PRIMARY KEY,
            tag TEXT NOT NULL DEFAULT 'general',
            amount INT NOT NULL CHECK (amount >= 0)
        )",
    );
    assert!(ddl.errors.is_empty(), "{ddl:?}");

    // 1. SAVEPOINT + CHECK violation (23514) puts txn in 'E'; ROLLBACK TO SAVEPOINT recovers to 'T'!
    assert_eq!(c.query("BEGIN").ready_status, b'T');
    assert_eq!(
        c.query("INSERT INTO ledgers (id, amount) VALUES (1, 100)")
            .ready_status,
        b'T'
    );
    let sp = c.query("SAVEPOINT sp1");
    assert!(sp.errors.is_empty(), "{sp:?}");
    assert_eq!(sp.commands, vec!["SAVEPOINT"]);
    assert_eq!(sp.ready_status, b'T');

    assert_eq!(
        c.query("INSERT INTO ledgers (id, tag, amount) VALUES (2, 'temp', 50)")
            .ready_status,
        b'T'
    );
    let bad_chk = c.query("INSERT INTO ledgers (id, amount) VALUES (3, -10)");
    assert_eq!(bad_chk.errors.len(), 1, "{bad_chk:?}");
    assert_eq!(bad_chk.errors[0].0, "23514");
    assert_eq!(bad_chk.ready_status, b'E');

    // Ordinary queries are rejected with 25P02 while aborted.
    let ignored = c.query("SELECT * FROM ledgers");
    assert_eq!(ignored.errors.len(), 1);
    assert_eq!(ignored.errors[0].0, "25P02");
    assert_eq!(ignored.ready_status, b'E');

    // ROLLBACK TO SAVEPOINT recovers back to 'T' and discards row 2 while preserving row 1.
    let rec = c.query("ROLLBACK TO SAVEPOINT sp1");
    assert!(rec.errors.is_empty(), "{rec:?}");
    assert_eq!(rec.commands, vec!["ROLLBACK"]);
    assert_eq!(rec.ready_status, b'T');

    // Duplicate key error inside sp1 -> recover again (savepoint stays active after ROLLBACK TO).
    let dup = c.query("INSERT INTO ledgers (id, amount) VALUES (1, 999)");
    assert_eq!(dup.errors.len(), 1);
    assert_eq!(dup.errors[0].0, "23505");
    assert_eq!(dup.ready_status, b'E');
    let rec2 = c.query("ROLLBACK TO sp1");
    assert!(rec2.errors.is_empty(), "{rec2:?}");
    assert_eq!(rec2.ready_status, b'T');

    // Insert row 4, RELEASE SAVEPOINT sp1, and COMMIT.
    assert_eq!(
        c.query("INSERT INTO ledgers (id, amount) VALUES (4, 250)")
            .ready_status,
        b'T'
    );
    let rel = c.query("RELEASE SAVEPOINT sp1");
    assert!(rel.errors.is_empty(), "{rel:?}");
    assert_eq!(rel.commands, vec!["RELEASE"]);
    assert_eq!(rel.ready_status, b'T');
    assert_eq!(c.query("COMMIT").ready_status, b'I');

    let final_rows = c.query("SELECT id, tag, amount FROM ledgers ORDER BY id ASC");
    assert!(final_rows.errors.is_empty(), "{final_rows:?}");
    assert_eq!(
        final_rows.rows,
        vec![
            vec![
                Some("1".to_owned()),
                Some("general".to_owned()),
                Some("100".to_owned()),
            ],
            vec![
                Some("4".to_owned()),
                Some("general".to_owned()),
                Some("250".to_owned()),
            ],
        ]
    );

    // 2. COPY FROM STDIN evaluates DEFAULT expressions for omitted columns and enforces CHECK (23514).
    let ok_copy = c.copy_in(
        "COPY ledgers (id, amount) FROM STDIN WITH CSV",
        &[b"10,42\n11,99\n"],
        None,
    );
    assert!(ok_copy.errors.is_empty(), "{ok_copy:?}");
    assert_eq!(ok_copy.commands, vec!["COPY 2"]);
    assert_eq!(
        c.query("SELECT id, tag, amount FROM ledgers WHERE id >= 10 ORDER BY id ASC")
            .rows,
        vec![
            vec![
                Some("10".to_owned()),
                Some("general".to_owned()),
                Some("42".to_owned()),
            ],
            vec![
                Some("11".to_owned()),
                Some("general".to_owned()),
                Some("99".to_owned()),
            ],
        ]
    );

    let bad_copy = c.copy_in(
        "COPY ledgers (id, amount) FROM STDIN WITH CSV",
        &[b"20,5\n21,-1\n"],
        None,
    );
    assert_eq!(bad_copy.errors.len(), 1, "{bad_copy:?}");
    assert_eq!(bad_copy.errors[0].0, "23514");
    assert_eq!(bad_copy.ready_status, b'I');
    assert_eq!(
        c.query("SELECT COUNT(*) FROM ledgers WHERE id >= 20").rows,
        vec![vec![Some("0".to_owned())]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_on_conflict_and_returning_simple_and_extended() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    let ddl = c.query("CREATE TABLE kv (k TEXT PRIMARY KEY, v INT NOT NULL DEFAULT 0)");
    assert!(ddl.errors.is_empty(), "{ddl:?}");

    // 1. Simple Query INSERT ... RETURNING * emits RowDescription + DataRows + "INSERT 0 2".
    let ins = c.query("INSERT INTO kv (k, v) VALUES ('a', 1), ('b', 2) RETURNING k, v");
    assert!(ins.errors.is_empty(), "{ins:?}");
    assert_eq!(
        ins.columns,
        vec![("k".to_owned(), 25), ("v".to_owned(), 23)]
    );
    assert_eq!(
        ins.rows,
        vec![
            vec![Some("a".to_owned()), Some("1".to_owned())],
            vec![Some("b".to_owned()), Some("2".to_owned())],
        ]
    );
    assert_eq!(ins.commands, vec!["INSERT 0 2"]);

    // 2. Extended Query Parse + Describe('S') + Bind + Describe('P') + Execute + Sync on UPSERT RETURNING.
    let mut parse = Vec::new();
    parse.extend_from_slice(
        b"upsert_kv\0INSERT INTO kv (k, v) VALUES ($1, $2) ON CONFLICT (k) DO UPDATE SET v = kv.v + EXCLUDED.v RETURNING k, v\0",
    );
    parse.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &parse);
    c.send_msg(b'D', b"Supsert_kv\0");
    let mut bind = Vec::new();
    bind.extend_from_slice(b"\0upsert_kv\0");
    bind.extend_from_slice(&0_i16.to_be_bytes()); // default text param formats
    bind.extend_from_slice(&2_i16.to_be_bytes()); // 2 params
    bind.extend_from_slice(&1_i32.to_be_bytes());
    bind.extend_from_slice(b"a");
    bind.extend_from_slice(&2_i32.to_be_bytes());
    bind.extend_from_slice(b"10");
    bind.extend_from_slice(&0_i16.to_be_bytes()); // text result format
    c.send_msg(b'B', &bind);
    c.send_msg(b'D', b"P\0");
    let mut exec = Vec::new();
    exec.push(0);
    exec.extend_from_slice(&0_i32.to_be_bytes());
    c.send_msg(b'E', &exec);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let ext = c.read_until_ready();
    assert!(ext.errors.is_empty(), "{ext:?}");
    // Both Describe('S') and Describe('P') emit RowDescription [("k", 25), ("v", 23)].
    assert_eq!(
        ext.columns,
        vec![
            ("k".to_owned(), 25),
            ("v".to_owned(), 23),
            ("k".to_owned(), 25),
            ("v".to_owned(), 23),
        ]
    );
    assert_eq!(
        ext.rows,
        vec![vec![Some("a".to_owned()), Some("11".to_owned())]]
    );
    assert_eq!(ext.commands, vec!["INSERT 0 1"]);

    // 3. UPDATE ... RETURNING and DELETE ... RETURNING emit UPDATE N and DELETE N tags.
    let upd = c.query("UPDATE kv SET v = v * 2 WHERE k = 'b' RETURNING k, v");
    assert!(upd.errors.is_empty(), "{upd:?}");
    assert_eq!(
        upd.rows,
        vec![vec![Some("b".to_owned()), Some("4".to_owned())]]
    );
    assert_eq!(upd.commands, vec!["UPDATE 1"]);

    let del = c.query("DELETE FROM kv WHERE k = 'a' RETURNING k, v");
    assert!(del.errors.is_empty(), "{del:?}");
    assert_eq!(
        del.rows,
        vec![vec![Some("a".to_owned()), Some("11".to_owned())]]
    );
    assert_eq!(del.commands, vec!["DELETE 1"]);

    // 4. Invalid ON CONFLICT target returns PostgreSQL SQLSTATE 42P10.
    let bad = c.query("INSERT INTO kv VALUES ('c', 1) ON CONFLICT (v) DO NOTHING");
    assert_eq!(bad.errors.len(), 1, "{bad:?}");
    assert_eq!(bad.errors[0].0, "42P10");

    // 5. Cardinality violation (21000), NOT NULL (23502), and CHECK (23514) on ON CONFLICT.
    let dup = c.query(
        "INSERT INTO kv VALUES ('b', 10), ('b', 20) ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v",
    );
    assert_eq!(dup.errors.len(), 1, "{dup:?}");
    assert_eq!(dup.errors[0].0, "21000");

    assert!(
        c.query("CREATE TABLE chk_kv (k TEXT PRIMARY KEY, v INT NOT NULL CHECK (v > 0))")
            .errors
            .is_empty()
    );
    assert!(
        c.query("INSERT INTO chk_kv VALUES ('a', 1)")
            .errors
            .is_empty()
    );
    let bad_null = c.query("INSERT INTO chk_kv VALUES ('a', NULL) ON CONFLICT (k) DO NOTHING");
    assert_eq!(bad_null.errors.len(), 1, "{bad_null:?}");
    assert_eq!(bad_null.errors[0].0, "23502");
    let bad_chk =
        c.query("INSERT INTO chk_kv VALUES ('a', -1) ON CONFLICT (k) DO UPDATE SET v = 5");
    assert_eq!(bad_chk.errors.len(), 1, "{bad_chk:?}");
    assert_eq!(bad_chk.errors[0].0, "23514");

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_foreign_keys_sqlstate_and_copy() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    assert!(
        c.query("CREATE TABLE parents (id INT PRIMARY KEY, name TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query(
            "CREATE TABLE children_restrict (
                id INT PRIMARY KEY,
                parent_id INT REFERENCES parents(id) ON DELETE RESTRICT
            )"
        )
        .errors
        .is_empty()
    );
    assert!(
        c.query(
            "CREATE TABLE children_cascade (
                id INT PRIMARY KEY,
                parent_id INT REFERENCES parents(id) ON DELETE CASCADE
            )"
        )
        .errors
        .is_empty()
    );
    assert!(
        c.query("INSERT INTO parents VALUES (1, 'p1'), (2, 'p2')")
            .errors
            .is_empty()
    );

    // 1. Child INSERT with missing parent returns SQLSTATE 23503.
    let bad_ins = c.query("INSERT INTO children_restrict VALUES (10, 999)");
    assert_eq!(bad_ins.errors.len(), 1, "{bad_ins:?}");
    assert_eq!(bad_ins.errors[0].0, "23503");

    // 2. Valid child rows + parent DELETE RESTRICT returns SQLSTATE 23001 (PostgreSQL 19).
    assert!(
        c.query("INSERT INTO children_restrict VALUES (10, 1)")
            .errors
            .is_empty()
    );
    let bad_del = c.query("DELETE FROM parents WHERE id = 1");
    assert_eq!(bad_del.errors.len(), 1, "{bad_del:?}");
    assert_eq!(bad_del.errors[0].0, "23001");

    // 3. CASCADE delete removes child rows.
    assert!(
        c.query("INSERT INTO children_cascade VALUES (20, 2), (21, 2)")
            .errors
            .is_empty()
    );
    let ok_del = c.query("DELETE FROM parents WHERE id = 2");
    assert!(ok_del.errors.is_empty(), "{ok_del:?}");
    let rem = c.query("SELECT COUNT(*) FROM children_cascade");
    assert_eq!(rem.rows, vec![vec![Some("0".to_owned())]]);

    // 4. COPY FROM STDIN validates FKs and rolls back atomically with SQLSTATE 23503.
    let mut q = Vec::from(&b"COPY children_cascade FROM STDIN\0"[..]);
    c.send_msg(b'Q', &q);
    c.stream.flush().unwrap();
    // Expect CopyInResponse ('G').
    let (tag, _) = c.read_msg();
    assert_eq!(tag, b'G');
    c.send_msg(b'd', b"30\t1\n31\t999\n");
    c.send_msg(b'c', &[]);
    c.stream.flush().unwrap();
    let copy_err = c.read_until_ready();
    assert_eq!(copy_err.errors.len(), 1, "{copy_err:?}");
    assert_eq!(copy_err.errors[0].0, "23503");
    let rem = c.query("SELECT COUNT(*) FROM children_cascade");
    assert_eq!(rem.rows, vec![vec![Some("0".to_owned())]]);

    // Valid COPY into FK table succeeds.
    q.clear();
    q.extend_from_slice(b"COPY children_cascade FROM STDIN\0");
    c.send_msg(b'Q', &q);
    c.stream.flush().unwrap();
    let (tag, _) = c.read_msg();
    assert_eq!(tag, b'G');
    c.send_msg(b'd', b"30\t1\n31\t\\N\n");
    c.send_msg(b'c', &[]);
    c.stream.flush().unwrap();
    let copy_ok = c.read_until_ready();
    assert!(copy_ok.errors.is_empty(), "{copy_ok:?}");
    assert_eq!(copy_ok.commands, vec!["COPY 2"]);

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_catalog_and_psql_introspection() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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
    let addr = handle.local_addr();
    let mut c = PgClient::connect(addr, false);

    assert!(
        c.query(
            "CREATE TABLE users (\
                id BIGINT PRIMARY KEY, \
                email TEXT UNIQUE NOT NULL, \
                age BIGINT DEFAULT 18 CHECK (age >= 0), \
                balance NUMERIC(12, 2) DEFAULT 0.00\
             )"
        )
        .errors
        .is_empty()
    );
    assert!(
        c.query("CREATE INDEX idx_users_age ON users (age)")
            .errors
            .is_empty()
    );
    assert!(
        c.query(
            "CREATE TABLE orders (\
                id BIGINT PRIMARY KEY, \
                user_id BIGINT REFERENCES users(id) ON DELETE CASCADE, \
                total NUMERIC(12, 2) NOT NULL\
             )"
        )
        .errors
        .is_empty()
    );

    // Simple Query catalog check.
    let tables = c.query(
        "SELECT table_schema, table_name FROM information_schema.tables ORDER BY table_name",
    );
    assert!(tables.errors.is_empty(), "{tables:?}");
    assert_eq!(
        tables.rows,
        vec![
            vec![Some("public".to_owned()), Some("orders".to_owned())],
            vec![Some("public".to_owned()), Some("users".to_owned())],
        ]
    );
    // Run the exact catalog queries issued by `psql \d users` (including PG 15–19 branches)
    // directly over pgwire so regressions are caught on hosts without a local `psql` binary.
    let oid_q = c.query(
        "SELECT c.oid, n.nspname, c.relname
         FROM pg_catalog.pg_class c
              LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relname ~ '^(users)$'
           AND pg_catalog.pg_table_is_visible(c.oid)
         ORDER BY 2, 3",
    );
    assert!(oid_q.errors.is_empty(), "{oid_q:?}");
    assert_eq!(oid_q.rows.len(), 1, "{oid_q:?}");
    let oid = oid_q.rows[0][0].as_deref().unwrap();

    let psql_d_queries = [
        format!(
            "SELECT c.relchecks, c.relkind, c.relhasindex, c.relhasrules, \
             c.relhastriggers, c.relrowsecurity, c.relforcerowsecurity, \
             false AS relhasoids, c.relispartition, '', c.reltablespace, \
             CASE WHEN c.reloftype = 0 THEN '' ELSE c.reloftype::pg_catalog.regtype::pg_catalog.text END, \
             c.relpersistence, c.relreplident, am.amname \
             FROM pg_catalog.pg_class c \
             LEFT JOIN pg_catalog.pg_class tc ON (c.reltoastrelid = tc.oid) \
             LEFT JOIN pg_catalog.pg_am am ON (c.relam = am.oid) \
             WHERE c.oid = '{oid}'"
        ),
        format!(
            "SELECT a.attname, \
             pg_catalog.format_type(a.atttypid, a.atttypmod), \
             (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) \
              FROM pg_catalog.pg_attrdef d \
              WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef), \
             a.attnotnull, \
             (SELECT c.collname FROM pg_catalog.pg_collation c, pg_catalog.pg_type t \
              WHERE c.oid = a.attcollation AND t.oid = a.atttypid AND a.attcollation <> t.typcollation) AS attcollation, \
             a.attidentity, \
             a.attgenerated \
             FROM pg_catalog.pg_attribute a \
             WHERE a.attrelid = '{oid}' AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum"
        ),
        format!(
            "SELECT c2.relname, i.indisprimary, i.indisunique, \
             i.indisclustered, i.indisvalid, \
             pg_catalog.pg_get_indexdef(i.indexrelid, 0, true), \
             pg_catalog.pg_get_constraintdef(con.oid, true), \
             contype, condeferrable, condeferred, i.indisreplident, c2.reltablespace, con.conperiod \
             FROM pg_catalog.pg_class c, pg_catalog.pg_class c2, pg_catalog.pg_index i \
             LEFT JOIN pg_catalog.pg_constraint con ON (conrelid = i.indrelid AND conindid = i.indexrelid AND contype IN ('p','u','x')) \
             WHERE c.oid = '{oid}' AND c.oid = i.indrelid AND i.indexrelid = c2.oid \
             ORDER BY i.indisprimary DESC, c2.relname"
        ),
        format!(
            "SELECT r.conname, pg_catalog.pg_get_constraintdef(r.oid, true) \
             FROM pg_catalog.pg_constraint r \
             WHERE r.conrelid = '{oid}' AND r.contype = 'c' \
             ORDER BY 1"
        ),
        format!(
            "SELECT true as sametable, conname, \
             pg_catalog.pg_get_constraintdef(r.oid, true) as condef, \
             conrelid::pg_catalog.regclass AS ontable \
             FROM pg_catalog.pg_constraint r \
             WHERE r.conrelid = '{oid}' AND r.contype = 'f' AND conparentid = 0 \
             ORDER BY conname"
        ),
        format!(
            "SELECT conname, conrelid::pg_catalog.regclass AS ontable, \
             pg_catalog.pg_get_constraintdef(oid, true) AS condef \
             FROM pg_catalog.pg_constraint c \
             WHERE confrelid IN (SELECT pg_catalog.pg_partition_ancestors('{oid}') \
                                 UNION ALL VALUES ('{oid}'::pg_catalog.regclass)) \
               AND contype = 'f' AND conparentid = 0 \
             ORDER BY conname"
        ),
        format!(
            "SELECT pol.polname, pol.polpermissive, \
             CASE WHEN pol.polroles = '{{0}}' THEN NULL ELSE pg_catalog.array_to_string(array(select rolname from pg_catalog.pg_roles where oid = any (pol.polroles) order by 1),',') END, \
             pg_catalog.pg_get_expr(pol.polqual, pol.polrelid), \
             pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid), \
             CASE pol.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' END AS cmd \
             FROM pg_catalog.pg_policy pol \
             WHERE pol.polrelid = '{oid}' ORDER BY 1"
        ),
        format!(
            "SELECT oid, stxrelid::pg_catalog.regclass, \
             stxnamespace::pg_catalog.regnamespace::pg_catalog.text AS nsp, stxname, \
             pg_catalog.pg_get_statisticsobjdef_columns(oid) AS columns, \
             'd' = any(stxkind) AS ndist_enabled, \
             'f' = any(stxkind) AS deps_enabled, \
             'm' = any(stxkind) AS mcv_enabled, \
             stxstattarget \
             FROM pg_catalog.pg_statistic_ext \
             WHERE stxrelid = '{oid}' \
             ORDER BY nsp, stxname"
        ),
        format!(
            "SELECT pubname, NULL, NULL \
             FROM pg_catalog.pg_publication p \
             JOIN pg_catalog.pg_publication_namespace pn ON p.oid = pn.pnpubid \
             JOIN pg_catalog.pg_class pc ON pc.relnamespace = pn.pnnspid \
             WHERE pc.oid = '{oid}' and pg_catalog.pg_relation_is_publishable('{oid}') \
             UNION \
             SELECT pubname, pg_catalog.pg_get_expr(pr.prqual, c.oid), \
             (CASE WHEN pr.prattrs IS NOT NULL THEN \
               (SELECT pg_catalog.string_agg(attname, ', ') \
                 FROM pg_catalog.generate_series(0, pg_catalog.array_upper(pr.prattrs::pg_catalog.int2[], 1)) s, \
                      pg_catalog.pg_attribute \
                WHERE attrelid = pr.prrelid AND attnum = prattrs[s]) \
              ELSE NULL END) \
             FROM pg_catalog.pg_publication p \
             JOIN pg_catalog.pg_publication_rel pr ON p.oid = pr.prpubid \
             JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid \
             WHERE pr.prrelid = '{oid}' \
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_publication_namespace pn WHERE pn.pnpubid = p.oid AND pn.pnnspid = c.relnamespace) \
               AND NOT pr.prexcept \
             UNION \
             SELECT pubname, NULL, NULL \
             FROM pg_catalog.pg_publication p \
             WHERE p.puballtables AND pg_catalog.pg_relation_is_publishable('{oid}') \
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_publication_rel pr WHERE pr.prpubid = p.oid AND (pr.prrelid = '{oid}' OR pr.prrelid = pg_catalog.pg_partition_root('{oid}'))) \
             ORDER BY 1"
        ),
        format!(
            "SELECT c.oid::pg_catalog.regclass \
             FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i \
             WHERE c.oid = i.inhparent AND i.inhrelid = '{oid}' \
               AND c.relkind != 'p' AND c.relkind != 'I' \
             ORDER BY inhseqno"
        ),
        format!(
            "SELECT c.oid::pg_catalog.regclass, c.relkind, inhdetachpending, \
             pg_catalog.pg_get_expr(c.relpartbound, c.oid) \
             FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i \
             WHERE c.oid = i.inhrelid AND i.inhparent = '{oid}' \
             ORDER BY pg_catalog.pg_get_expr(c.relpartbound, c.oid) = 'DEFAULT', \
             c.oid::pg_catalog.regclass::pg_catalog.text"
        ),
        format!(
            "SELECT t.tgname, pg_catalog.pg_get_triggerdef(t.oid, true), t.tgenabled, t.tgisinternal, \
             CASE WHEN t.tgparentid != 0 THEN \
               (SELECT u.tgrelid::pg_catalog.regclass \
                FROM pg_catalog.pg_trigger AS u, \
                     pg_catalog.pg_partition_ancestors(t.tgrelid) WITH ORDINALITY AS a(relid, depth) \
                WHERE u.tgname = t.tgname AND u.tgrelid = a.relid \
                      AND u.tgparentid = 0 \
                ORDER BY a.depth LIMIT 1) \
             END AS parent \
             FROM pg_catalog.pg_trigger t \
             WHERE t.tgrelid = '{oid}' AND (NOT t.tgisinternal OR (t.tgisinternal AND t.tgenabled = 'D')) \
             ORDER BY 1"
        ),
    ];
    for (idx, q) in psql_d_queries.iter().enumerate() {
        let r = c.query(q);
        assert!(
            r.errors.is_empty(),
            "psql \\d query #{idx} failed: {:?}\nSQL: {q}",
            r.errors
        );
    }

    // Assert exact returned rows for `\dt`, `\dn`, `\di`, `\d users` (columns, unique index,
    // check constraint, referenced-by FK), and `\d orders` (outgoing FK) directly over PgClient
    // so every `psql` meta-command is verified even when no `psql` binary is installed.
    let dt_q = c.query(
        "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
         CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' END AS \"Type\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('r','p','') \
           AND n.nspname <> 'pg_catalog' AND n.nspname !~ '^pg_toast' \
           AND n.nspname <> 'information_schema' \
           AND pg_catalog.pg_table_is_visible(c.oid) \
         ORDER BY 1, 2",
    );
    assert!(dt_q.errors.is_empty(), "\\dt failed: {dt_q:?}");
    assert_eq!(
        dt_q.rows,
        vec![
            vec![
                Some("public".to_owned()),
                Some("orders".to_owned()),
                Some("table".to_owned())
            ],
            vec![
                Some("public".to_owned()),
                Some("users".to_owned()),
                Some("table".to_owned())
            ],
        ]
    );

    let dn_q = c.query(
        "SELECT n.nspname AS \"Name\" \
         FROM pg_catalog.pg_namespace n \
         WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
         ORDER BY 1",
    );
    assert!(dn_q.errors.is_empty(), "\\dn failed: {dn_q:?}");
    assert!(
        dn_q.rows
            .iter()
            .any(|row| row.first().and_then(Option::as_deref) == Some("public")),
        "\\dn missing public schema: {dn_q:?}"
    );

    let di_q = c.query(
        "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", c2.relname AS \"Table\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
         LEFT JOIN pg_catalog.pg_class c2 ON i.indrelid = c2.oid \
         WHERE c.relkind IN ('i','I','') \
           AND n.nspname <> 'pg_catalog' AND n.nspname <> 'information_schema' \
           AND pg_catalog.pg_table_is_visible(c.oid) \
         ORDER BY 1, 2",
    );
    assert!(di_q.errors.is_empty(), "\\di failed: {di_q:?}");
    assert!(
        di_q.rows
            .iter()
            .any(|row| row.get(1).and_then(Option::as_deref) == Some("idx_users_age")),
        "\\di missing idx_users_age: {di_q:?}"
    );
    assert!(
        di_q.rows
            .iter()
            .any(|row| row.get(1).and_then(Option::as_deref) == Some("users_email_key")),
        "\\di missing users_email_key: {di_q:?}"
    );

    let checks_q = c.query(&psql_d_queries[3]);
    assert!(
        checks_q.rows.iter().any(|row| {
            row.get(1)
                .and_then(Option::as_deref)
                .is_some_and(|def| def.contains("CHECK (age >= 0)"))
        }),
        "\\d users missing CHECK (age >= 0): {checks_q:?}"
    );
    let ref_by_q = c.query(&psql_d_queries[5]);
    assert!(
        ref_by_q.rows.iter().any(|row| {
            row.get(2).and_then(Option::as_deref).is_some_and(|def| {
                def.contains("FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE")
            })
        }),
        "\\d users missing Referenced-by FK from orders: {ref_by_q:?}"
    );

    let orders_oid_q = c.query(
        "SELECT c.oid FROM pg_catalog.pg_class c \
         WHERE c.relname ~ '^(orders)$' AND pg_catalog.pg_table_is_visible(c.oid)",
    );
    assert!(orders_oid_q.errors.is_empty(), "{orders_oid_q:?}");
    let orders_oid = orders_oid_q.rows[0][0].as_deref().unwrap();
    let orders_fk_q = c.query(&format!(
        "SELECT true AS sametable, conname, \
         pg_catalog.pg_get_constraintdef(r.oid, true) AS condef, \
         conrelid::pg_catalog.regclass AS ontable \
         FROM pg_catalog.pg_constraint r \
         WHERE r.conrelid = '{orders_oid}' AND r.contype = 'f' AND conparentid = 0 \
         ORDER BY conname"
    ));
    assert!(orders_fk_q.errors.is_empty(), "{orders_fk_q:?}");
    assert!(
        orders_fk_q.rows.iter().any(|row| {
            row.get(2).and_then(Option::as_deref).is_some_and(|def| {
                def.contains("FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE")
            })
        }),
        "\\d orders missing outgoing FK constraint: {orders_fk_q:?}"
    );
    c.terminate();

    // Live psql \dt / \dn / \di / \d E2E check when psql is installed.
    if let Ok(ver) = std::process::Command::new("psql").arg("--version").output()
        && ver.status.success()
    {
        let mut child = std::process::Command::new("psql")
            .args([
                "-h",
                "127.0.0.1",
                "-p",
                &addr.port().to_string(),
                "-U",
                "rizzdb",
                "-d",
                "rizzdb",
                "-v",
                "ON_ERROR_STOP=1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write as _;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"\\dt\n\\dn\n\\di\n\\d users\n\\d orders\n")
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stderr.is_empty(),
            "psql introspection failed (status={}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
        assert!(stdout.contains("public | users  | table"), "{stdout}");
        assert!(stdout.contains("public | orders | table"), "{stdout}");
        assert!(stdout.contains("users_email_key"), "{stdout}");
        assert!(stdout.contains("CHECK (age >= 0)"), "{stdout}");
        assert!(
            stdout.contains("FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE"),
            "{stdout}"
        );
        assert!(stdout.contains("Referenced by:"), "{stdout}");
    }

    handle.shutdown().unwrap();
}

#[test]
fn pgwire_show_isolation_level_and_ddl_in_txn() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    // SQLAlchemy dialect initialization issues multi-word SHOW TRANSACTION ISOLATION LEVEL.
    let iso = c.query("show transaction isolation level");
    assert!(iso.errors.is_empty(), "{iso:?}");
    assert_eq!(iso.rows, vec![vec![Some("repeatable read".to_owned())]]);

    // ORM migrations (SQLAlchemy create_all, Drizzle, sqlx) execute DDL inside BEGIN...COMMIT.
    assert!(c.query("BEGIN").errors.is_empty());
    assert!(
        c.query("CREATE TABLE parents (id BIGINT PRIMARY KEY)")
            .errors
            .is_empty()
    );
    assert!(
        c.query(
            "CREATE TABLE children (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES parents(id) ON DELETE CASCADE)"
        )
        .errors
        .is_empty()
    );
    assert!(c.query("INSERT INTO parents VALUES (1)").errors.is_empty());
    assert!(
        c.query("INSERT INTO children VALUES (10, 1)")
            .errors
            .is_empty()
    );
    assert!(c.query("COMMIT").errors.is_empty());

    let cnt = c.query("SELECT COUNT(*) FROM children");
    assert_eq!(cnt.rows, vec![vec![Some("1".to_owned())]]);

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_keyless_table_and_copy_in() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    assert!(
        c.query("CREATE TABLE events (ts BIGINT NOT NULL, kind TEXT NOT NULL)")
            .errors
            .is_empty()
    );
    let r = c.copy_in(
        "COPY events FROM STDIN WITH CSV",
        &[b"1,click\n1,click\n2,view\n"],
        None,
    );
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.commands, vec!["COPY 3"]);

    let rows = c.query("SELECT ts, kind FROM events ORDER BY ts, kind");
    assert!(rows.errors.is_empty(), "{rows:?}");
    assert_eq!(
        rows.rows,
        vec![
            vec![Some("1".to_owned()), Some("click".to_owned())],
            vec![Some("1".to_owned()), Some("click".to_owned())],
            vec![Some("2".to_owned()), Some("view".to_owned())],
        ]
    );

    assert!(c.query("DELETE FROM events WHERE ts = 1").errors.is_empty());
    let after = c.query("SELECT COUNT(*) FROM events");
    assert_eq!(after.rows, vec![vec![Some("1".to_owned())]]);

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_concurrent_copy_and_insert_vs_parent_delete_prevent_orphans() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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
    let mut c1 = PgClient::connect(handle.local_addr(), false);
    let mut c2 = PgClient::connect(handle.local_addr(), false);

    assert!(
        c1.query("CREATE TABLE par (id INT PRIMARY KEY)")
            .errors
            .is_empty()
    );
    assert!(
        c1.query(
            "CREATE TABLE ch (id INT PRIMARY KEY, pid INT REFERENCES par(id) ON DELETE RESTRICT)"
        )
        .errors
        .is_empty()
    );
    assert!(
        c1.query("INSERT INTO par VALUES (1), (2), (3), (4)")
            .errors
            .is_empty()
    );

    // 1. Concurrent COPY FROM STDIN (child) vs DELETE (parent) in both commit orders.
    for (k, child_first) in [(1, true), (2, false)] {
        assert!(c1.query("BEGIN").errors.is_empty());
        assert!(c2.query("BEGIN").errors.is_empty());
        // Take snapshots seeing parent(k).
        assert_eq!(
            c1.query(&format!("SELECT id FROM par WHERE id = {k}"))
                .rows
                .len(),
            1
        );
        assert_eq!(
            c2.query(&format!("SELECT id FROM par WHERE id = {k}"))
                .rows
                .len(),
            1
        );

        let payload = format!("{k},{k}\n");
        let cp = c1.copy_in("COPY ch FROM STDIN WITH CSV", &[payload.as_bytes()], None);
        assert!(cp.errors.is_empty(), "{cp:?}");
        assert!(
            c2.query(&format!("DELETE FROM par WHERE id = {k}"))
                .errors
                .is_empty()
        );

        if child_first {
            assert!(c1.query("COMMIT").errors.is_empty());
            let r2 = c2.query("COMMIT");
            assert_eq!(
                r2.errors.len(),
                1,
                "parent DELETE must conflict with COPY child"
            );
            assert_eq!(r2.errors[0].0, "40001");
        } else {
            assert!(c2.query("COMMIT").errors.is_empty());
            let r1 = c1.query("COMMIT");
            assert_eq!(
                r1.errors.len(),
                1,
                "child COPY must conflict with parent DELETE"
            );
            assert_eq!(r1.errors[0].0, "40001");
        }
    }

    // 2. Concurrent INSERT (child) vs DELETE (parent) in both commit orders.
    for (k, child_first) in [(3, true), (4, false)] {
        assert!(c1.query("BEGIN").errors.is_empty());
        assert!(c2.query("BEGIN").errors.is_empty());
        assert_eq!(
            c1.query(&format!("SELECT id FROM par WHERE id = {k}"))
                .rows
                .len(),
            1
        );
        assert_eq!(
            c2.query(&format!("SELECT id FROM par WHERE id = {k}"))
                .rows
                .len(),
            1
        );

        assert!(
            c1.query(&format!("INSERT INTO ch VALUES ({k}, {k})"))
                .errors
                .is_empty()
        );
        assert!(
            c2.query(&format!("DELETE FROM par WHERE id = {k}"))
                .errors
                .is_empty()
        );

        if child_first {
            assert!(c1.query("COMMIT").errors.is_empty());
            let r2 = c2.query("COMMIT");
            assert_eq!(r2.errors.len(), 1);
            assert_eq!(r2.errors[0].0, "40001");
        } else {
            assert!(c2.query("COMMIT").errors.is_empty());
            let r1 = c1.query("COMMIT");
            assert_eq!(r1.errors.len(), 1);
            assert_eq!(r1.errors[0].0, "40001");
        }
    }

    // Verify zero orphans remain.
    let orphans =
        c1.query("SELECT c.id FROM ch c WHERE NOT EXISTS (SELECT 1 FROM par p WHERE p.id = c.pid)");
    assert!(orphans.errors.is_empty(), "{orphans:?}");
    assert!(orphans.rows.is_empty(), "orphans found: {:?}", orphans.rows);

    c1.terminate();
    c2.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_check_constraint_across_rename_copy_and_introspection() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    assert!(
        c.query(
            "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount INT NOT NULL CHECK (amount > 0))"
        )
        .errors
        .is_empty()
    );
    assert!(
        c.query("ALTER TABLE ledger RENAME COLUMN amount TO total")
            .errors
            .is_empty()
    );
    assert!(
        c.query("ALTER TABLE ledger ADD COLUMN amount INT NOT NULL DEFAULT -10")
            .errors
            .is_empty()
    );

    // Valid INSERT and COPY with negative reused `amount` and positive `total` succeed.
    assert!(
        c.query("INSERT INTO ledger (id, total, amount) VALUES (1, 5, -10)")
            .errors
            .is_empty()
    );
    let copy_ok = c.copy_in(
        "COPY ledger (id, total, amount) FROM STDIN",
        &[b"2\t7\t-20\n"],
        None,
    );
    assert!(copy_ok.errors.is_empty(), "{copy_ok:?}");

    // COPY with negative `total` fails with SQLSTATE 23514 (even with positive reused `amount`).
    let copy_bad = c.copy_in(
        "COPY ledger (id, total, amount) FROM STDIN",
        &[b"3\t-5\t100\n"],
        None,
    );
    assert_eq!(copy_bad.errors.len(), 1, "{copy_bad:?}");
    assert_eq!(copy_bad.errors[0].0, "23514");

    // Introspection reflects `total > 0`.
    let def = c.query(
        "SELECT pg_get_constraintdef(oid) FROM pg_catalog.pg_constraint WHERE contype = 'c'",
    );
    assert!(def.errors.is_empty(), "{def:?}");
    assert_eq!(def.rows.len(), 1);
    assert!(
        def.rows[0][0]
            .as_deref()
            .is_some_and(|s| s.contains("total > 0")),
        "unexpected constraintdef: {:?}",
        def.rows
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_wide_decimal_and_sqlstates() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    // Invalid precision / scale produce SQLSTATE 22023.
    for q in [
        "CREATE TABLE bad1 (x DECIMAL(0, 0))",
        "CREATE TABLE bad2 (x NUMERIC(39, 0))",
        "CREATE TABLE bad3 (x DECIMAL(5, 6))",
    ] {
        let r = c.query(q);
        assert_eq!(r.errors.len(), 1, "{q}: {r:?}");
        assert_eq!(r.errors[0].0, "22023", "{q}: {r:?}");
    }

    // Overflow produces SQLSTATE 22003.
    let ov = c
        .query("SELECT 99999999999999999999999999999999999999::numeric(38, 0) + 1::numeric(38, 0)");
    assert_eq!(ov.errors.len(), 1, "{ov:?}");
    assert_eq!(ov.errors[0].0, "22003");

    // 25-digit and 38-digit exact results round-trip over pgwire text format.
    let res =
        c.query("SELECT 12345678901234567890.12345::numeric(25, 5) + 0.87655::numeric(25, 5)");
    assert!(res.errors.is_empty(), "{res:?}");
    assert_eq!(
        res.rows,
        vec![vec![Some("12345678901234567891.00000".to_owned())]]
    );

    assert!(
        c.query("CREATE TABLE wide_t (k DECIMAL(25, 5) PRIMARY KEY, v NUMERIC(38, 10))")
            .errors
            .is_empty()
    );
    assert!(
        c.query(
            "INSERT INTO wide_t VALUES \
                (12345678901234567890.12345, 9876543210987654321098765432.1234567890)"
        )
        .errors
        .is_empty()
    );
    let sel = c.query("SELECT k, v FROM wide_t");
    assert!(sel.errors.is_empty(), "{sel:?}");
    assert_eq!(
        sel.rows,
        vec![vec![
            Some("12345678901234567890.12345".to_owned()),
            Some("9876543210987654321098765432.1234567890".to_owned()),
        ]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_binary_numeric_and_sqlstate_parity() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    assert!(
        c.query(
            "CREATE TABLE t (
                id BIGINT PRIMARY KEY,
                d NUMERIC(18, 2),
                wide NUMERIC(38, 10)
            )"
        )
        .errors
        .is_empty()
    );
    assert!(
        c.query(
            "INSERT INTO t VALUES
                (1, 12345.67, 9876543210987654321098765432.1234567890),
                (2, -10000.00, 0.0000500000),
                (3, NULL, 0.0000000000)"
        )
        .errors
        .is_empty()
    );

    // 1. Multi-column binary=1 query with binary NUMERIC parameter (OID 1700) and binary result.
    let mut parse = Vec::new();
    parse.extend_from_slice(
        b"bin_num\0SELECT id, d, wide FROM t WHERE d = $1 OR id = 3 ORDER BY id\0",
    );
    parse.extend_from_slice(&1_i16.to_be_bytes()); // 1 param type OID
    parse.extend_from_slice(&1700_i32.to_be_bytes()); // NUMERIC OID 1700
    c.send_msg(b'P', &parse);

    let mut param_bytes = Vec::new();
    rizzdb_core::Decimal::parse("12345.67", 2)
        .unwrap()
        .write_pg_binary(&mut param_bytes);
    let mut bind = Vec::new();
    bind.extend_from_slice(b"\0bin_num\0");
    bind.extend_from_slice(&1_i16.to_be_bytes()); // 1 param format code
    bind.extend_from_slice(&1_i16.to_be_bytes()); // binary format
    bind.extend_from_slice(&1_i16.to_be_bytes()); // 1 param value
    bind.extend_from_slice(&(param_bytes.len() as i32).to_be_bytes());
    bind.extend_from_slice(&param_bytes);
    bind.extend_from_slice(&1_i16.to_be_bytes()); // 1 result format code (applies to all cols)
    bind.extend_from_slice(&1_i16.to_be_bytes()); // binary
    c.send_msg(b'B', &bind);
    c.send_msg(b'D', b"P\0");
    let mut exec = Vec::new();
    exec.push(0);
    exec.extend_from_slice(&0_i32.to_be_bytes());
    c.send_msg(b'E', &exec);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();

    let mut row_formats = Vec::new();
    let mut raw_rows: Vec<Vec<Option<Vec<u8>>>> = Vec::new();
    loop {
        let (tag, body) = c.read_msg();
        match tag {
            b'T' => {
                let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                let mut pos = 2;
                for _ in 0..count {
                    let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
                    pos = end + 1;
                    let fmt = i16::from_be_bytes([body[pos + 16], body[pos + 17]]);
                    row_formats.push(fmt);
                    pos += 18;
                }
            }
            b'D' => {
                let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                let mut pos = 2;
                let mut row = Vec::with_capacity(count);
                for _ in 0..count {
                    let len = i32::from_be_bytes([
                        body[pos],
                        body[pos + 1],
                        body[pos + 2],
                        body[pos + 3],
                    ]);
                    pos += 4;
                    if len < 0 {
                        row.push(None);
                    } else {
                        let n = len as usize;
                        row.push(Some(body[pos..pos + n].to_vec()));
                        pos += n;
                    }
                }
                raw_rows.push(row);
            }
            b'E' => panic!(
                "unexpected ErrorResponse: {:?}",
                String::from_utf8_lossy(&body)
            ),
            b'Z' => break,
            _ => {}
        }
    }
    assert_eq!(
        row_formats,
        vec![1, 1, 1],
        "all columns must use binary format 1"
    );
    assert_eq!(raw_rows.len(), 2);
    // Row 0: (1, 12345.67, 9876543210987654321098765432.1234567890)
    assert_eq!(
        i64::from_be_bytes(
            raw_rows[0][0]
                .as_ref()
                .unwrap()
                .as_slice()
                .try_into()
                .unwrap()
        ),
        1
    );
    assert_eq!(
        rizzdb_core::Decimal::decode_pg_binary(raw_rows[0][1].as_ref().unwrap()).unwrap(),
        rizzdb_core::Decimal::parse("12345.67", 2).unwrap()
    );
    assert_eq!(
        rizzdb_core::Decimal::decode_pg_binary(raw_rows[0][2].as_ref().unwrap()).unwrap(),
        rizzdb_core::Decimal::parse("9876543210987654321098765432.1234567890", 10).unwrap()
    );
    // Row 1: (3, NULL, 0.0000000000)
    assert_eq!(
        i64::from_be_bytes(
            raw_rows[1][0]
                .as_ref()
                .unwrap()
                .as_slice()
                .try_into()
                .unwrap()
        ),
        3
    );
    assert!(raw_rows[1][1].is_none());
    assert_eq!(
        rizzdb_core::Decimal::decode_pg_binary(raw_rows[1][2].as_ref().unwrap()).unwrap(),
        rizzdb_core::Decimal::parse("0.0000000000", 10).unwrap()
    );

    // 2. PostgreSQL SQLSTATE parity across arithmetic, regex, cardinality, and parameter errors.
    for (sql, want_state) in [
        ("SELECT 1 / 0", "22012"),
        ("SELECT 1 % 0", "22012"),
        ("SELECT 1.0 / 0.0", "22012"),
        ("SELECT 1.50 / 0.00", "22012"),
        ("SELECT 9223372036854775807 + 1", "22003"),
        ("SELECT -(-9223372036854775807 - 1)", "22003"),
        ("SELECT 'abc' ~ '[unclosed'", "2201B"),
        ("SELECT (SELECT id FROM t)", "21000"),
        ("SELECT 1::numeric(39, 0)", "22023"),
        ("SELECT 'not-a-date'::date", "22007"),
        ("SELECT '2023-02-29'::date", "22008"),
        ("SELECT 'not-a-bool'::boolean", "22P02"),
        ("SELECT SQRT(CAST(-1.0 AS DOUBLE PRECISION))", "2201F"),
        ("SELECT LN(CAST(0.0 AS DOUBLE PRECISION))", "2201E"),
    ] {
        let r = c.query(sql);
        assert_eq!(r.errors.len(), 1, "{sql}: {r:?}");
        assert_eq!(r.errors[0].0, want_state, "{sql}: {r:?}");
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_create_unique_index_synchronous_enforcement_and_23505() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 2,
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

    for storage in ["row", "column"] {
        let t = format!("u_{storage}");
        let r = c.query(&format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, u INT) WITH (storage = '{storage}')"
        ));
        assert!(r.errors.is_empty(), "{r:?}");
        let r = c.query(&format!("INSERT INTO {t} VALUES (1, 1)"));
        assert!(r.errors.is_empty(), "{r:?}");
        let r = c.query(&format!("CREATE UNIQUE INDEX {t}_u ON {t} (u)"));
        assert!(r.errors.is_empty(), "{r:?}");
        // Immediate duplicate INSERT (0 ms delay) must fail with 23505.
        let dup = c.query(&format!("INSERT INTO {t} VALUES (2, 1)"));
        assert_eq!(dup.errors.len(), 1, "{storage}: {dup:?}");
        assert_eq!(dup.errors[0].0, "23505", "{storage}: {dup:?}");

        // Table with pre-existing duplicates must fail CREATE UNIQUE INDEX with 23505.
        let td = format!("ud_{storage}");
        assert!(
            c.query(&format!(
                "CREATE TABLE {td} (id INT PRIMARY KEY, u INT) WITH (storage = '{storage}')"
            ))
            .errors
            .is_empty()
        );
        assert!(
            c.query(&format!("INSERT INTO {td} VALUES (1, 7), (2, 7)"))
                .errors
                .is_empty()
        );
        let bad = c.query(&format!("CREATE UNIQUE INDEX {td}_u ON {td} (u)"));
        assert_eq!(bad.errors.len(), 1, "{storage}: {bad:?}");
        assert_eq!(bad.errors[0].0, "23505", "{storage}: {bad:?}");
        // Failed index must not appear in pg_indexes.
        let idxs = c.query(&format!(
            "SELECT indexname FROM pg_indexes WHERE tablename = '{td}' AND indexname = '{td}_u'"
        ));
        assert!(idxs.errors.is_empty(), "{idxs:?}");
        assert!(
            idxs.rows.is_empty(),
            "{storage}: failed index leaked into pg_indexes: {:?}",
            idxs.rows
        );
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_regex_adversarial_liveness_and_2201b() {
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

    // 1. Deeply nested regex must return SQLSTATE 2201B without crashing the server.
    let nested = c.query("SELECT 'a' ~ repeat('(', 200000)");
    assert_eq!(nested.errors.len(), 1, "{nested:?}");
    assert_eq!(nested.errors[0].0, "2201B", "{nested:?}");

    // 2. Classic exponential-backtracking pattern must finish quickly in linear time.
    let redos = c.query("SELECT repeat('a', 30000) ~ '(a*)*b'");
    assert!(redos.errors.is_empty(), "{redos:?}");
    assert_eq!(redos.rows, vec![vec![Some("f".to_owned())]]);

    // 3. Normal regex operators (~, ~*, !~, !~*) and server liveness check.
    let ok =
        c.query("SELECT 'Hello123' ~ '^[A-Z][a-z]+[0-9]{3}$', 'Hello' ~* 'hel+', 'abc' !~ 'z', 1");
    assert!(ok.errors.is_empty(), "{ok:?}");
    assert_eq!(
        ok.rows,
        vec![vec![
            Some("t".to_owned()),
            Some("t".to_owned()),
            Some("t".to_owned()),
            Some("1".to_owned()),
        ]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_ast_blowup_scalar_memory_and_per_row_cancellation() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(16 * 1024 * 1024),
            statement_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    // 1. Deeply nested IS TRUE / BETWEEN / IN must parse and evaluate in O(depth) time & memory.
    let mut nested = "true".to_owned();
    for _ in 0..28 {
        nested = format!("({nested} IS TRUE)");
    }
    let r = c.query(&format!("SELECT {nested}"));
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.rows, vec![vec![Some("t".to_owned())]]);

    // Verify exact 3VL semantics for non-cloning predicate evaluators.
    let r = c.query(
        "SELECT (NULL::boolean IS TRUE), (NULL::boolean IS NOT TRUE), \
         (NULL::boolean IS FALSE), (NULL::boolean IS NOT FALSE), \
         ((1 + 1) BETWEEN 1 AND 3), ((1 + 1) NOT BETWEEN 1 AND 3), \
         ((1 + 1) IN (1, 2, 3)), ((1 + 1) NOT IN (1, NULL))",
    );
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(
        r.rows,
        vec![vec![
            Some("f".to_owned()),
            Some("t".to_owned()),
            Some("f".to_owned()),
            Some("t".to_owned()),
            Some("t".to_owned()),
            Some("f".to_owned()),
            Some("t".to_owned()),
            None,
        ]]
    );

    // 2. Amplifying replace() must be rejected before allocating with SQLSTATE 53200.
    let rep = c.query("SELECT length(replace(repeat('a', 1000000), 'a', repeat('b', 4000)))");
    assert_eq!(rep.errors.len(), 1, "{rep:?}");
    assert_eq!(rep.errors[0].0, "53200", "{rep:?}");

    // 3. Per-row cancellation in aggregate/scalar loops must abort promptly on statement_timeout.
    assert!(
        c.query("CREATE TABLE h (id INT PRIMARY KEY)")
            .errors
            .is_empty()
    );
    let mut ins = String::from("INSERT INTO h VALUES ");
    for i in 1..=2000 {
        if i > 1 {
            ins.push(',');
        }
        ins.push_str(&format!("({i})"));
    }
    assert!(c.query(&ins).errors.is_empty());
    c.terminate();
    handle.shutdown().unwrap();

    // Re-open with a tight 50 ms statement_timeout and run a per-row heavy replace() aggregate.
    let db2 = Database::in_memory().unwrap();
    db2.execute("CREATE TABLE h (id INT PRIMARY KEY)").unwrap();
    db2.execute(&ins).unwrap();
    let handle2 = Server::start(
        db2,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(64 * 1024 * 1024),
            statement_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c2 = PgClient::connect(handle2.local_addr(), false);
    let slow =
        c2.query("SELECT sum(length(replace(repeat('a', 100000), 'a', repeat('b', 20)))) FROM h");
    assert_eq!(slow.errors.len(), 1, "{slow:?}");
    assert_eq!(slow.errors[0].0, "57014", "{slow:?}");

    // Server remains healthy immediately after cancellation.
    let ok = c2.query("SELECT 1");
    assert!(ok.errors.is_empty(), "{ok:?}");
    assert_eq!(ok.rows, vec![vec![Some("1".to_owned())]]);

    c2.terminate();
    handle2.shutdown().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // spawns concurrent client thread for CancelRequest test
fn pgwire_jsonb_contains_cancels_on_timeout_and_cancel_request() {
    use std::time::Instant;

    // Small (~66 KB) valid depth-2 JSONB documents whose uncancelled `@>` performs >1e9 comparisons.
    let k = 180;
    let mut h_inner = String::from("[");
    let mut n_inner = String::from("[");
    for i in 0..k {
        if i > 0 {
            h_inner.push(',');
            n_inner.push(',');
        }
        h_inner.push('2');
        n_inner.push('1');
    }
    let h_bad = format!("{h_inner},1,3]");
    let h_ok = format!("{h_inner},1,9]");
    let n_sub = format!("{n_inner},9]");
    let mut h = String::from("[");
    let mut n = String::from("[");
    for i in 0..k {
        if i > 0 {
            h.push(',');
            n.push(',');
        }
        h.push_str(if i + 1 == k { &h_ok } else { &h_bad });
        n.push_str(&n_sub);
    }
    h.push(']');
    n.push(']');

    let contains_sql = format!("SELECT '{h}'::jsonb @> '{n}'::jsonb");
    let contained_sql = format!("SELECT '{n}'::jsonb <@ '{h}'::jsonb");

    // 1. Cancelled promptly by statement_timeout (both @> and <@).
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(64 * 1024 * 1024),
            statement_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);
    for sql in [&contains_sql, &contained_sql] {
        let t0 = Instant::now();
        let resp = c.query(sql);
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "statement_timeout should cancel promptly, took {:?}",
            t0.elapsed()
        );
        assert_eq!(resp.errors.len(), 1, "{resp:?}");
        assert_eq!(resp.errors[0].0, "57014", "{resp:?}");
    }
    let ok = c.query("SELECT 1");
    assert!(ok.errors.is_empty(), "{ok:?}");
    assert_eq!(ok.rows, vec![vec![Some("1".to_owned())]]);
    c.terminate();
    handle.shutdown().unwrap();

    // 2. Cancelled promptly by out-of-band CancelRequest.
    let db2 = Database::in_memory().unwrap();
    let handle2 = Server::start(
        db2,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(64 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle2.local_addr();
    let mut c2 = PgClient::connect(addr, false);
    let (pid, secret_key) = c2.backend_key.expect("BackendKeyData");
    let q_thread = thread::spawn(move || {
        let resp = c2.query(&contains_sql);
        (c2, resp)
    });
    thread::sleep(Duration::from_millis(60));
    let t0 = Instant::now();
    let mut cancel_sock = TcpStream::connect(addr).unwrap();
    let mut cancel_pkt = Vec::with_capacity(16);
    cancel_pkt.extend_from_slice(&16_i32.to_be_bytes());
    cancel_pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
    cancel_pkt.extend_from_slice(&pid.to_be_bytes());
    cancel_pkt.extend_from_slice(&secret_key.to_be_bytes());
    cancel_sock.write_all(&cancel_pkt).unwrap();
    cancel_sock.flush().unwrap();
    drop(cancel_sock);

    let (mut c2, cancelled) = q_thread.join().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "CancelRequest should cancel promptly, took {:?}",
        t0.elapsed()
    );
    assert_eq!(cancelled.errors.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled.errors[0].0, "57014", "{cancelled:?}");
    let ok2 = c2.query("SELECT 1");
    assert!(ok2.errors.is_empty(), "{ok2:?}");
    assert_eq!(ok2.rows, vec![vec![Some("1".to_owned())]]);
    c2.terminate();
    handle2.shutdown().unwrap();
}

#[test]
fn pgwire_jsonb_depth_limit_127_enforced_across_ops() {
    let nested_obj = |d: usize| {
        let mut s = String::with_capacity(d * 6 + 1);
        for _ in 0..d {
            s.push_str(r#"{"a":"#);
        }
        s.push('1');
        for _ in 0..d {
            s.push('}');
        }
        s
    };

    let d126 = nested_obj(126);
    let d127 = nested_obj(127);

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

    // Store depth-126 and depth-127 values so queries stay well below expression recursion limit.
    assert!(
        c.query("CREATE TABLE docs (id INT PRIMARY KEY, doc JSONB)")
            .errors
            .is_empty()
    );
    assert!(
        c.query(&format!(
            "INSERT INTO docs VALUES (1, '{d126}'::jsonb), (2, '{d127}'::jsonb)"
        ))
        .errors
        .is_empty()
    );

    // Depth 127 succeeds across jsonb_set, ||, jsonb_build_array, jsonb_build_object, jsonb_agg,
    // and jsonb_object_agg.
    for ok_sql in [
        "SELECT jsonb_set('{\"b\":1}'::jsonb, '{b}', doc) FROM docs WHERE id = 1",
        "SELECT '[]'::jsonb || doc FROM docs WHERE id = 1",
        "SELECT doc || '1'::jsonb FROM docs WHERE id = 1",
        "SELECT jsonb_build_array(doc) FROM docs WHERE id = 1",
        "SELECT jsonb_build_object('k', doc) FROM docs WHERE id = 1",
        "SELECT jsonb_agg(doc) FROM docs WHERE id = 1",
        "SELECT jsonb_object_agg('k', doc) FROM docs WHERE id = 1",
    ] {
        let resp = c.query(ok_sql);
        assert!(resp.errors.is_empty(), "{ok_sql} failed: {resp:?}");
        assert_eq!(resp.rows.len(), 1, "{ok_sql}: {resp:?}");
    }

    // Depth 128 fails cleanly with SQLSTATE 22P02 across every op.
    for err_sql in [
        "SELECT jsonb_set('{\"b\":1}'::jsonb, '{b}', doc) FROM docs WHERE id = 2",
        "SELECT '[]'::jsonb || doc FROM docs WHERE id = 2",
        "SELECT doc || '[]'::jsonb FROM docs WHERE id = 2",
        "SELECT doc || '1'::jsonb FROM docs WHERE id = 2",
        "SELECT '1'::jsonb || doc FROM docs WHERE id = 2",
        "SELECT jsonb_build_array(doc) FROM docs WHERE id = 2",
        "SELECT jsonb_build_object('k', doc) FROM docs WHERE id = 2",
        "SELECT jsonb_agg(doc) FROM docs WHERE id = 2",
        "SELECT jsonb_object_agg('k', doc) FROM docs WHERE id = 2",
    ] {
        let resp = c.query(err_sql);
        assert_eq!(resp.errors.len(), 1, "{err_sql}: {resp:?}");
        assert_eq!(resp.errors[0].0, "22P02", "{err_sql}: {resp:?}");
    }

    // UPDATE chaining past depth 127 fails with 22P02 and leaves the original row intact.
    for bad_update in [
        "UPDATE docs SET doc = jsonb_set('{\"b\":1}'::jsonb, '{b}', doc) WHERE id = 2",
        "UPDATE docs SET doc = '[]'::jsonb || doc WHERE id = 2",
    ] {
        let resp = c.query(bad_update);
        assert_eq!(resp.errors.len(), 1, "{bad_update}: {resp:?}");
        assert_eq!(resp.errors[0].0, "22P02", "{bad_update}: {resp:?}");
    }
    let check = c.query("SELECT doc::text, jsonb_typeof(doc) FROM docs WHERE id = 2");
    assert!(check.errors.is_empty(), "{check:?}");
    assert_eq!(
        check.rows,
        vec![vec![Some(d127), Some("object".to_owned())]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // spawns concurrent client writer for COPY fallback race
fn pgwire_copy_atomicity_bounded_buffer_and_constraint_parity() {
    use rizzdb::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();

    // 1. Unified CHECK and FOREIGN KEY enforcement on Database::insert_rows and bulk_load_with_mode.
    db.execute("CREATE TABLE parents (id BIGINT PRIMARY KEY)")
        .unwrap();
    db.execute("INSERT INTO parents VALUES (1)").unwrap();
    db.execute(
        "CREATE TABLE kids (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES parents(id), v BIGINT CHECK (v > 0))",
    )
    .unwrap();
    db.execute("CREATE TABLE checked_only (id BIGINT PRIMARY KEY, v BIGINT CHECK (v > 0))")
        .unwrap();

    // insert_rows rejects CHECK violation (0 rows committed).
    let err = db
        .insert_rows(
            "kids",
            vec![
                vec![Value::Int64(1), Value::Int64(1), Value::Int64(10)],
                vec![Value::Int64(2), Value::Int64(1), Value::Int64(-5)],
            ],
        )
        .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::CheckViolation(_)),
        "{err:?}"
    );
    assert_eq!(
        db.query("SELECT count(*) AS n FROM kids")
            .unwrap()
            .row(0)
            .get("n")
            .unwrap(),
        &Value::Int64(0)
    );

    // insert_rows rejects FK violation (0 rows committed).
    let err = db
        .insert_rows(
            "kids",
            vec![
                vec![Value::Int64(1), Value::Int64(1), Value::Int64(10)],
                vec![Value::Int64(2), Value::Int64(999), Value::Int64(20)],
            ],
        )
        .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::ForeignKeyViolation(_)),
        "{err:?}"
    );
    assert_eq!(
        db.query("SELECT count(*) AS n FROM kids")
            .unwrap()
            .row(0)
            .get("n")
            .unwrap(),
        &Value::Int64(0)
    );

    // bulk_load rejects CHECK violation on empty direct-eligible table (0 rows committed).
    let err = db
        .bulk_load_with_mode(
            "checked_only",
            vec![
                vec![Value::Int64(1), Value::Int64(5)],
                vec![Value::Int64(2), Value::Int64(0)],
            ],
            rizzdb::BulkLoadMode::Atomic,
        )
        .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::CheckViolation(_)),
        "{err:?}"
    );
    assert_eq!(
        db.query("SELECT count(*) AS n FROM checked_only")
            .unwrap()
            .row(0)
            .get("n")
            .unwrap(),
        &Value::Int64(0)
    );

    // bulk_load rejects DirectOnly on FK table and enforces FK on Atomic/BestEffort.
    let err = db
        .bulk_load_with_mode(
            "kids",
            vec![vec![Value::Int64(1), Value::Int64(1), Value::Int64(10)]],
            rizzdb::BulkLoadMode::DirectOnly,
        )
        .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::Unsupported { .. }),
        "{err:?}"
    );
    let err = db
        .bulk_load_with_mode(
            "kids",
            vec![vec![Value::Int64(1), Value::Int64(999), Value::Int64(10)]],
            rizzdb::BulkLoadMode::Atomic,
        )
        .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::ForeignKeyViolation(_)),
        "{err:?}"
    );
    let rep = db
        .bulk_load_with_mode(
            "kids",
            vec![vec![Value::Int64(1), Value::Int64(1), Value::Int64(10)]],
            rizzdb::BulkLoadMode::Atomic,
        )
        .unwrap();
    assert_eq!(rep.rows, 1);

    // 2. Start pgwire server with a tight 4 MiB QueryMemoryPool and test COPY atomicity + bounds.
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(4 * 1024 * 1024),
            statement_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    let mut c = PgClient::connect(addr, false);
    assert!(
        c.query("CREATE TABLE b (id INT PRIMARY KEY, v INT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE TABLE b2 (id INT PRIMARY KEY, v INT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE TABLE b3 (id INT PRIMARY KEY, s TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE TABLE noise (id INT PRIMARY KEY)")
            .errors
            .is_empty()
    );

    // Build 5,100 valid rows (> 5,000 old batch size) + 1 bad row.
    let mut good_buf = String::with_capacity(5100 * 12);
    for i in 1..=5100 {
        good_buf.push_str(&format!("{i}\t{i}\n"));
    }
    let bad_chunk = b"5101\tnot_an_int\n";

    // Concurrent writer commits to `noise` so `b`'s COPY cannot stay on the direct path.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut cw = PgClient::connect(addr, false);
        let mut k = 1;
        while !stop_bg.load(Ordering::Relaxed) {
            let _ = cw.query(&format!("INSERT INTO noise VALUES ({k})"));
            k += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
        cw.terminate();
    });
    std::thread::sleep(Duration::from_millis(10));

    // Autocommit COPY failing after 6,200 rows must leave 0 rows in `b`.
    let r = c.copy_in("COPY b FROM STDIN", &[good_buf.as_bytes(), bad_chunk], None);
    assert_eq!(r.errors.len(), 1, "{r:?}");
    let cnt = c.query("SELECT count(*) FROM b");
    assert!(cnt.errors.is_empty(), "{cnt:?}");
    assert_eq!(cnt.rows, vec![vec![Some("0".to_owned())]]);

    // Autocommit COPY aborted via CopyFail after 6,200 rows must leave 0 rows in `b2`.
    let r2 = c.copy_in(
        "COPY b2 FROM STDIN",
        &[good_buf.as_bytes()],
        Some("client aborted"),
    );
    assert_eq!(r2.errors.len(), 1, "{r2:?}");
    let cnt2 = c.query("SELECT count(*) FROM b2");
    assert!(cnt2.errors.is_empty(), "{cnt2:?}");
    assert_eq!(cnt2.rows, vec![vec![Some("0".to_owned())]]);

    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();

    // 3. Unterminated COPY row exceeding the 4 MiB QueryMemoryPool fails with 53200 cleanly.
    let chunk_64k = vec![b'x'; 64 * 1024];
    let mut chunks: Vec<&[u8]> = vec![b"1\t"];
    for _ in 0..80 {
        chunks.push(&chunk_64k);
    }
    let big = c.copy_in("COPY b3 FROM STDIN", &chunks, None);
    assert_eq!(big.errors.len(), 1, "{big:?}");
    assert_eq!(big.errors[0].0, "53200", "{big:?}");

    // Connection remains synchronized and table `b3` remains empty.
    let cnt3 = c.query("SELECT count(*) FROM b3");
    assert!(cnt3.errors.is_empty(), "{cnt3:?}");
    assert_eq!(cnt3.rows, vec![vec![Some("0".to_owned())]]);

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_type_bounds_case_folding_copy_and_sqlstates() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    let mut c = PgClient::connect(addr, false);

    assert!(
        c.query("CREATE TABLE Bounded (ID SMALLINT PRIMARY KEY, N INT, VC VARCHAR(4), CH CHAR(3))")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE INDEX idx_bounded_n ON bounded (n)")
            .errors
            .is_empty()
    );

    // 1. COPY enforces SMALLINT, INT, VARCHAR(4), CHAR(3) and trims/pads like PostgreSQL.
    let ok = c.copy_in(
        "COPY BOUNDED (id, n, vc, ch) FROM STDIN",
        &[b"1\t100\tabcd  \tx\n"],
        None,
    );
    assert!(ok.errors.is_empty(), "{ok:?}");
    let rows = c.query("SELECT id, n, vc, ch FROM bounded");
    assert!(rows.errors.is_empty(), "{rows:?}");
    assert_eq!(
        rows.rows,
        vec![vec![
            Some("1".to_owned()),
            Some("100".to_owned()),
            Some("abcd".to_owned()),
            Some("x  ".to_owned()),
        ]]
    );

    let bad_smallint = c.copy_in("COPY bounded FROM STDIN", &[b"40000\t1\ta\ta\n"], None);
    assert_eq!(bad_smallint.errors.len(), 1, "{bad_smallint:?}");
    assert_eq!(bad_smallint.errors[0].0, "22003", "{bad_smallint:?}");

    let bad_varchar = c.copy_in("COPY bounded FROM STDIN", &[b"2\t1\tabcde\ta\n"], None);
    assert_eq!(bad_varchar.errors.len(), 1, "{bad_varchar:?}");
    assert_eq!(bad_varchar.errors[0].0, "22001", "{bad_varchar:?}");

    // 2. Quoted vs unquoted identifier SQLSTATEs (42P01, 42703) and quoted COPY target.
    let missing_tbl = c.query(r#"SELECT * FROM "Bounded""#);
    assert_eq!(missing_tbl.errors.len(), 1, "{missing_tbl:?}");
    assert_eq!(missing_tbl.errors[0].0, "42P01", "{missing_tbl:?}");

    let missing_col = c.query(r#"SELECT "ID" FROM bounded"#);
    assert_eq!(missing_col.errors.len(), 1, "{missing_col:?}");
    assert_eq!(missing_col.errors[0].0, "42703", "{missing_col:?}");

    assert!(
        c.query(r#"CREATE TABLE "MixedCopy" ("Id" INT PRIMARY KEY, "Tag" VARCHAR(3))"#)
            .errors
            .is_empty()
    );
    let quoted_copy = c.copy_in(
        r#"COPY "MixedCopy" ("Id", "Tag") FROM STDIN"#,
        &[b"7\tok\n"],
        None,
    );
    assert!(quoted_copy.errors.is_empty(), "{quoted_copy:?}");
    let quoted_rows = c.query(r#"SELECT "Id", "Tag" FROM "MixedCopy""#);
    assert!(quoted_rows.errors.is_empty(), "{quoted_rows:?}");
    assert_eq!(
        quoted_rows.rows,
        vec![vec![Some("7".to_owned()), Some("ok".to_owned())]]
    );

    // 3. User-error SQLSTATE parity: never XX000.
    let pk_upd = c.query("UPDATE bounded SET id = 2 WHERE id = 1");
    assert_eq!(pk_upd.errors.len(), 1, "{pk_upd:?}");
    assert_eq!(pk_upd.errors[0].0, "0A000", "{pk_upd:?}");

    let drop_indexed = c.query("ALTER TABLE bounded DROP COLUMN n");
    assert_eq!(drop_indexed.errors.len(), 1, "{drop_indexed:?}");
    assert_eq!(drop_indexed.errors[0].0, "2BP01", "{drop_indexed:?}");

    let dup_col = c.query("CREATE TABLE dup_c (a INT PRIMARY KEY, A INT)");
    assert_eq!(dup_col.errors.len(), 1, "{dup_col:?}");
    assert_eq!(dup_col.errors[0].0, "42701", "{dup_col:?}");

    let bad_vc = c.query("INSERT INTO bounded VALUES (3, 1, 'toolong', 'a')");
    assert_eq!(bad_vc.errors.len(), 1, "{bad_vc:?}");
    assert_eq!(bad_vc.errors[0].0, "22001", "{bad_vc:?}");

    let bad_int = c.query("INSERT INTO bounded VALUES (3, 3000000000, 'ok', 'a')");
    assert_eq!(bad_int.errors.len(), 1, "{bad_int:?}");
    assert_eq!(bad_int.errors[0].0, "22003", "{bad_int:?}");

    let bad_distinct = c.query("SELECT DISTINCT n FROM bounded ORDER BY id");
    assert_eq!(bad_distinct.errors.len(), 1, "{bad_distinct:?}");
    assert_eq!(bad_distinct.errors[0].0, "42P10", "{bad_distinct:?}");

    // 4. Special float8 COPY + wire text formatting + PG space-separated timestamp wire text.
    assert!(
        c.query("CREATE TABLE spf (id INT PRIMARY KEY, f DOUBLE)")
            .errors
            .is_empty()
    );
    let sp_copy = c.copy_in(
        "COPY spf FROM STDIN",
        &[b"1\tNaN\n2\tInfinity\n3\t-Infinity\n"],
        None,
    );
    assert!(sp_copy.errors.is_empty(), "{sp_copy:?}");
    let sp_rows = c.query("SELECT id, f FROM spf ORDER BY f ASC");
    assert!(sp_rows.errors.is_empty(), "{sp_rows:?}");
    assert_eq!(
        sp_rows.rows,
        vec![
            vec![Some("3".to_owned()), Some("-Infinity".to_owned())],
            vec![Some("2".to_owned()), Some("Infinity".to_owned())],
            vec![Some("1".to_owned()), Some("NaN".to_owned())],
        ]
    );
    let ts_wire = c.query("SELECT '2024-01-01 10:00:00'::timestamp");
    assert!(ts_wire.errors.is_empty(), "{ts_wire:?}");
    assert_eq!(
        ts_wire.rows,
        vec![vec![Some("2024-01-01 10:00:00".to_owned())]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)]
fn pgwire_portal_params_budget_guc_savepoint_and_saturated_cancel() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(1),
            query_memory_limit: Some(512 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();

    let mut c = PgClient::connect(addr, false);
    let (pid, secret_key) = c.backend_key.expect("BackendKeyData");

    // 1. Bind decoded parameters are metered under QueryMemoryPool and released on Close
    //    (multi-Sync portals live inside an explicit transaction block per PostgreSQL protocol).
    assert!(c.query("BEGIN").errors.is_empty());
    let mut parse_body = Vec::new();
    parse_body.extend_from_slice(b"s1\0SELECT $1::text\0");
    parse_body.extend_from_slice(&0_i16.to_be_bytes());
    c.send_msg(b'P', &parse_body);
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    let r = c.read_until_ready();
    assert!(r.errors.is_empty(), "{r:?}");

    let big_param = vec![b'x'; 200 * 1024];
    let send_bind = |client: &mut PgClient, portal: &str, val: &[u8]| -> PgResponse {
        let mut b = Vec::new();
        b.extend_from_slice(portal.as_bytes());
        b.push(0);
        b.extend_from_slice(b"s1\0");
        b.extend_from_slice(&0_i16.to_be_bytes()); // param formats
        b.extend_from_slice(&1_i16.to_be_bytes()); // 1 param
        b.extend_from_slice(&(val.len() as i32).to_be_bytes());
        b.extend_from_slice(val);
        b.extend_from_slice(&0_i16.to_be_bytes()); // result formats
        client.send_msg(b'B', &b);
        client.send_msg(b'S', &[]);
        client.stream.flush().unwrap();
        client.read_until_ready()
    };
    assert!(send_bind(&mut c, "p1", &big_param).errors.is_empty());
    assert!(send_bind(&mut c, "p2", &big_param).errors.is_empty());
    // Close p1 & p2 -> reservation released, binding p3 & p4 succeeds.
    for p in ["p1", "p2"] {
        let mut close = vec![b'P'];
        close.extend_from_slice(p.as_bytes());
        close.push(0);
        c.send_msg(b'C', &close);
    }
    c.send_msg(b'S', &[]);
    c.stream.flush().unwrap();
    assert!(c.read_until_ready().errors.is_empty());
    assert!(send_bind(&mut c, "p3", &big_param).errors.is_empty());
    assert!(send_bind(&mut c, "p4", &big_param).errors.is_empty());
    // 3rd simultaneous 200 KiB portal exceeds 512 KiB QueryMemoryPool and fails with 53200.
    let oom = send_bind(&mut c, "p5", &big_param);
    assert_eq!(oom.errors.len(), 1, "{oom:?}");
    assert_eq!(oom.errors[0].0, "53200", "{oom:?}");
    assert!(c.query("ROLLBACK").errors.is_empty());

    // 2. Session GUC string values exceeding 4 KiB are rejected cleanly.
    let huge_guc = "a".repeat(5000);
    let guc_err = c.query(&format!("SET application_name = '{huge_guc}'"));
    assert_eq!(guc_err.errors.len(), 1, "{guc_err:?}");

    // 3. Savepoint count per transaction is capped cleanly at 256.
    assert!(c.query("BEGIN").errors.is_empty());
    for i in 0..256 {
        let r = c.query(&format!("SAVEPOINT sp_{i}"));
        assert!(r.errors.is_empty(), "sp_{i}: {r:?}");
    }
    let sp_cap = c.query("SAVEPOINT sp_256");
    assert_eq!(sp_cap.errors.len(), 1, "{sp_cap:?}");
    assert!(c.query("ROLLBACK").errors.is_empty());

    // 4. With max_connections=1 saturated, a normal Startup login still gets 53300 while a
    //    valid CancelRequest cancels the active query with 57014.
    let mut excess = TcpStream::connect(addr).unwrap();
    excess
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(&196_608_i32.to_be_bytes());
    body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
    let len = (body.len() + 4) as i32;
    excess.write_all(&len.to_be_bytes()).unwrap();
    excess.write_all(&body).unwrap();
    excess.flush().unwrap();
    let mut excess_client = PgClient {
        stream: excess,
        backend_key: None,
    };
    let (tag, err_body) = excess_client.read_msg();
    assert_eq!(tag, b'E', "expected FATAL ErrorResponse when saturated");
    assert!(
        String::from_utf8_lossy(&err_body).contains("53300"),
        "expected SQLSTATE 53300, got {:?}",
        String::from_utf8_lossy(&err_body)
    );

    let q_thread = thread::spawn(move || {
        let resp = c.query(
            "SELECT COUNT(*) FROM generate_series(1, 4000) a WHERE REPEAT('a', 2000) ~ '([a-z]{1,4}){12}z'",
        );
        c.terminate();
        resp
    });
    // Give the query a brief moment to enter execution, then send CancelRequest while saturated.
    thread::sleep(Duration::from_millis(80));
    let mut cancel_sock = TcpStream::connect(addr).unwrap();
    let mut cancel_pkt = Vec::with_capacity(16);
    cancel_pkt.extend_from_slice(&16_i32.to_be_bytes());
    cancel_pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
    cancel_pkt.extend_from_slice(&pid.to_be_bytes());
    cancel_pkt.extend_from_slice(&secret_key.to_be_bytes());
    cancel_sock.write_all(&cancel_pkt).unwrap();
    cancel_sock.flush().unwrap();
    drop(cancel_sock);

    let cancelled = q_thread.join().unwrap();
    assert_eq!(cancelled.errors.len(), 1, "{cancelled:?}");
    assert_eq!(cancelled.errors[0].0, "57014", "{cancelled:?}");

    handle.shutdown().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)]
fn pgwire_metrics_slowloris_and_copy_nonblocking_checkpoint_and_chunked_csv() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    let metrics_addr = handle.metrics_addr().expect("metrics bound");

    // 1. Open 2 slowloris TCP sockets against the metrics endpoint and verify /healthz stays fast.
    let mut slow1 = TcpStream::connect(metrics_addr).unwrap();
    slow1.write_all(b"G").unwrap();
    let mut slow2 = TcpStream::connect(metrics_addr).unwrap();
    slow2.write_all(b"GET /").unwrap();

    let mut health = TcpStream::connect(metrics_addr).unwrap();
    health
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    health
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut resp_buf = String::new();
    health.read_to_string(&mut resp_buf).unwrap();
    assert!(
        resp_buf.contains("200 OK"),
        "unexpected healthz: {resp_buf}"
    );

    // 2. Empty COPY on an empty table must not force a flushing checkpoint; active wire COPY must
    //    not block concurrent CHECKPOINT; chunked CSV rows must parse in O(N) time.
    let mut c1 = PgClient::connect(addr, false);
    let mut c2 = PgClient::connect(addr, false);
    assert!(
        c1.query("CREATE TABLE dirty_peer (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c1.query("INSERT INTO dirty_peer VALUES (1, 'unflushed')")
            .errors
            .is_empty()
    );
    assert!(
        c1.query("CREATE TABLE copy_live (id INT PRIMARY KEY, body TEXT)")
            .errors
            .is_empty()
    );
    let flushes_before = handle.database_metrics().engine.lsm.flushes;
    let empty_copy = c1.copy_in("COPY copy_live FROM STDIN", &[], None);
    assert!(empty_copy.errors.is_empty(), "{empty_copy:?}");
    assert_eq!(
        handle.database_metrics().engine.lsm.flushes,
        flushes_before,
        "empty wire COPY must not trigger a flushing checkpoint"
    );

    // Begin a multi-row COPY CSV stream on c1 and pause mid-stream before CopyDone.
    let mut q_body = b"COPY copy_live FROM STDIN WITH (FORMAT csv)\0".to_vec();
    c1.send_msg(b'Q', &q_body);
    q_body.clear();
    c1.stream.flush().unwrap();
    let (tag, _) = c1.read_msg();
    assert_eq!(tag, b'G', "expected CopyInResponse");

    // Stream a 64 KiB quoted CSV row split across 1 KiB CopyData chunks (would be quadratic without
    // persisted scan_offset/csv_in_quotes).
    let payload = "a".repeat(64 * 1024);
    let csv_row = format!("1,\"{payload}\"\n");
    let start = std::time::Instant::now();
    for chunk in csv_row.as_bytes().chunks(1024) {
        c1.send_msg(b'd', chunk);
    }
    c1.stream.flush().unwrap();

    // While c1 is still mid-COPY (has not sent CopyDone), c2's CHECKPOINT must complete promptly
    // because wire COPY does not hold `checkpoint_run` across network I/O.
    let cp_start = std::time::Instant::now();
    let cp_res = c2.query("CHECKPOINT");
    assert!(cp_res.errors.is_empty(), "{cp_res:?}");
    assert!(
        cp_start.elapsed() < Duration::from_secs(2),
        "CHECKPOINT was blocked by in-flight wire COPY: {:?}",
        cp_start.elapsed()
    );

    // Finish c1's COPY and verify the full 64 KiB row landed intact and quickly.
    c1.send_msg(b'c', &[]);
    c1.stream.flush().unwrap();
    let copy_done = c1.read_until_ready();
    assert!(copy_done.errors.is_empty(), "{copy_done:?}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "chunked CSV COPY took too long: {:?}",
        start.elapsed()
    );
    let check = c1.query("SELECT id, length(body) FROM copy_live");
    assert!(check.errors.is_empty(), "{check:?}");
    assert_eq!(
        check.rows,
        vec![vec![Some("1".to_owned()), Some("65536".to_owned())]]
    );

    c1.terminate();
    c2.terminate();

    // 3. ServerHandle::shutdown() must finish promptly even while slowloris metrics sockets stay open.
    let shut_start = std::time::Instant::now();
    handle.shutdown().unwrap();
    assert!(
        shut_start.elapsed() < Duration::from_secs(1),
        "shutdown stalled on slowloris metrics sockets: {:?}",
        shut_start.elapsed()
    );
    drop((slow1, slow2));
}

#[test]
fn pgwire_copy_utf8_text_escapes_csv_quotes_and_config_debug_redaction() {
    // 1. AuthConfig and TlsConfig Debug impls must redact secrets.
    let auth_dbg = format!(
        "{:?}",
        rizzdb_server::AuthConfig::scram_sha256(Some("admin".to_owned()), "super-secret-password")
    );
    assert!(auth_dbg.contains("admin"), "{auth_dbg}");
    assert!(
        !auth_dbg.contains("super-secret-password"),
        "AuthConfig Debug leaked password: {auth_dbg}"
    );
    let tls_dbg = format!(
        "{:?}",
        rizzdb_server::TlsConfig {
            cert_pem: b"CERT-DATA".to_vec(),
            key_pem: b"PRIVATE-KEY-SECRET".to_vec(),
            require_tls: true,
        }
    );
    assert!(
        !tls_dbg.contains("PRIVATE-KEY-SECRET"),
        "TlsConfig Debug leaked private key: {tls_dbg}"
    );

    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    let mut c = PgClient::connect(addr, false);
    assert!(
        c.query("CREATE TABLE cp_t (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );

    // 2. Multi-byte UTF-8 in COPY options/keywords must never panic: invalid syntax returns an
    //    error, while valid E'\é' escape parses cleanly as NULL 'é'.
    for bad_sql in [
        "COPY cp_t FROM STDIN aa\u{20ac}",
        "COPY cp_t FROM STDIN DELIMITER a\u{20ac}",
        "COPY cp_t FROM STDIN WITH (FORMAT text, DELIMITER '\\')",
    ] {
        let resp = c.query(bad_sql);
        assert!(
            !resp.errors.is_empty(),
            "expected error for `{bad_sql}`, got {resp:?}"
        );
    }
    let utf8_null = c.copy_in(
        "COPY cp_t FROM STDIN (NULL E'\\\u{00e9}')",
        &["0\t\u{00e9}\n".as_bytes()],
        None,
    );
    assert!(utf8_null.errors.is_empty(), "{utf8_null:?}");
    let r0 = c.query("SELECT id, v FROM cp_t WHERE id = 0");
    assert_eq!(r0.rows, vec![vec![Some("0".to_owned()), None]]);
    assert!(c.query("DELETE FROM cp_t WHERE id = 0").errors.is_empty());

    // 3. COPY TEXT format must honor backslash-escaped delimiters and reject trailing backslash.
    let text_ok = c.copy_in(
        "COPY cp_t FROM STDIN WITH (FORMAT text, DELIMITER ',')",
        &[b"1,hello\\,world\n"],
        None,
    );
    assert!(text_ok.errors.is_empty(), "{text_ok:?}");
    let text_esc_bs = c.copy_in(
        "COPY cp_t FROM STDIN WITH (FORMAT text, DELIMITER ',')",
        &[b"2,foo\\\\\n"],
        None,
    );
    assert!(text_esc_bs.errors.is_empty(), "{text_esc_bs:?}");
    // Escaped delimiter is literal data, so `3\,only_one_col` has 1 column, not 2.
    let text_one_col = c.copy_in(
        "COPY cp_t FROM STDIN WITH (FORMAT text, DELIMITER ',')",
        &[b"3\\,only_one_col\n"],
        None,
    );
    assert!(
        !text_one_col.errors.is_empty(),
        "expected missing column error: {text_one_col:?}"
    );
    // Dangling trailing backslash in TEXT format must fail cleanly.
    let text_trailing_bs = c.copy_in(
        "COPY cp_t FROM STDIN WITH (FORMAT text, DELIMITER ',')",
        &[b"4,dangling\\\n"],
        None,
    );
    assert!(
        !text_trailing_bs.errors.is_empty(),
        "expected trailing backslash error: {text_trailing_bs:?}"
    );

    let rows = c.query("SELECT id, v FROM cp_t ORDER BY id");
    assert!(rows.errors.is_empty(), "{rows:?}");
    assert_eq!(
        rows.rows,
        vec![
            vec![Some("1".to_owned()), Some("hello,world".to_owned())],
            vec![Some("2".to_owned()), Some("foo\\".to_owned())],
        ]
    );

    // 4. COPY CSV format must reject unquoted embedded quotes instead of merging rows.
    let csv_bad = c.copy_in(
        "COPY cp_t FROM STDIN WITH (FORMAT csv)",
        &[b"10,5\" bolt\n11,6\" nut\n"],
        None,
    );
    assert!(
        !csv_bad.errors.is_empty(),
        "expected CSV unquoted quote error, got {csv_bad:?}"
    );
    let after_bad = c.query("SELECT id FROM cp_t ORDER BY id");
    assert_eq!(
        after_bad.rows,
        vec![vec![Some("1".to_owned())], vec![Some("2".to_owned())]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_ident_length_prepared_param_budget_and_copy_crlf() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    // 1. Over-long quoted and unquoted identifiers (> 256 bytes) are rejected by the lexer.
    let long_ident = "a".repeat(257);
    let r_unquoted = c.query(&format!("SELECT 1 AS {long_ident}"));
    assert!(
        !r_unquoted.errors.is_empty(),
        "expected unquoted identifier length rejection: {r_unquoted:?}"
    );
    let r_quoted = c.query(&format!("SELECT 1 AS \"{long_ident}\""));
    assert!(
        !r_quoted.errors.is_empty(),
        "expected quoted identifier length rejection: {r_quoted:?}"
    );
    // Boundary 256-byte identifier is accepted.
    let ok_ident = "a".repeat(256);
    let r_ok = c.query(&format!("SELECT 1 AS \"{ok_ident}\""));
    assert!(
        r_ok.errors.is_empty(),
        "expected 256-byte ident to pass: {r_ok:?}"
    );

    // 2. High-numbered sparse placeholders ($32767) are accounted against
    //    MAX_PREPARED_BYTES_PER_CONN so repeated Parse+Describe cannot pin tens of MiB.
    let mut rejected_budget = false;
    for i in 0..32 {
        let stmt_name = format!("bigp_{i}");
        let mut parse = Vec::new();
        parse.extend_from_slice(stmt_name.as_bytes());
        parse.push(0);
        parse.extend_from_slice(b"SELECT $32767\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        let mut desc = Vec::new();
        desc.push(b'S');
        desc.extend_from_slice(stmt_name.as_bytes());
        desc.push(0);
        c.send_msg(b'D', &desc);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();

        let mut saw_err = None;
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => {
                    let s = String::from_utf8_lossy(&body).into_owned();
                    saw_err = Some(s);
                }
                b'Z' => break,
                _ => {}
            }
        }
        if let Some(err) = saw_err {
            assert!(
                err.contains("53200") || err.contains("memory budget"),
                "expected 53200 memory budget error, got {err:?}"
            );
            rejected_budget = true;
            break;
        }
    }
    assert!(
        rejected_budget,
        "expected MAX_PREPARED_BYTES_PER_CONN rejection for repeated SELECT $32767"
    );

    // 3. COPY QUOTE and ESCAPE must reject CR and LF.
    assert!(
        c.query("CREATE TABLE cp_crlf (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );
    for bad_opt in [
        "COPY cp_crlf FROM STDIN WITH (FORMAT csv, QUOTE E'\\n')",
        "COPY cp_crlf FROM STDIN WITH (FORMAT csv, QUOTE E'\\r')",
        "COPY cp_crlf FROM STDIN WITH (FORMAT csv, ESCAPE E'\\n')",
        "COPY cp_crlf FROM STDIN WITH (FORMAT csv, ESCAPE E'\\r')",
    ] {
        let r = c.query(bad_opt);
        assert!(
            !r.errors.is_empty(),
            "expected COPY QUOTE/ESCAPE CR/LF rejection for {bad_opt}: {r:?}"
        );
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_round4_server_hardening() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })
    .unwrap();

    // 0. Embedded Connection::execute strips leading SQL comments before control commands.
    {
        let mut conn = db.connect();
        conn.execute("/* start */ BEGIN").unwrap();
        conn.execute("CREATE TABLE emb_c (id INT PRIMARY KEY)")
            .unwrap();
        conn.execute("-- abort\n/* nested /* block */ */ ROLLBACK")
            .unwrap();
        assert!(conn.query("SELECT * FROM emb_c").is_err());
    }

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    // 1a. Suspended portal created outside explicit BEGIN is destroyed on Sync.
    assert!(
        c.query("CREATE TABLE p_sync (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("INSERT INTO p_sync VALUES (1, 'a'), (2, 'b'), (3, 'c')")
            .errors
            .is_empty()
    );
    {
        let mut parse = Vec::new();
        parse.extend_from_slice(b"s_sync\0SELECT id, v FROM p_sync ORDER BY id\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        let mut bind = Vec::new();
        bind.extend_from_slice(b"p_sync\0s_sync\0");
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'B', &bind);
        let mut exec = Vec::new();
        exec.extend_from_slice(b"p_sync\0");
        exec.extend_from_slice(&1_i32.to_be_bytes());
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();

        let mut saw_suspended = false;
        let ready_status = loop {
            let (tag, body) = c.read_msg();
            match tag {
                b's' => saw_suspended = true,
                b'E' => panic!("unexpected error: {}", String::from_utf8_lossy(&body)),
                b'Z' => break body[0],
                _ => {}
            }
        };
        assert!(saw_suspended, "expected PortalSuspended");
        assert_eq!(ready_status, b'I');

        // Re-executing p_sync after Sync must fail because portals outside BEGIN do not survive Sync.
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        let mut saw_err = String::new();
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => saw_err = String::from_utf8_lossy(&body).into_owned(),
                b'Z' => break,
                _ => {}
            }
        }
        assert!(
            saw_err.contains("does not exist"),
            "expected portal cleared on Sync, got: {saw_err:?}"
        );
    }

    // 1b. Inside explicit BEGIN, accumulated suspended portal results exceeding the 16 MiB
    //     per-connection ceiling are rejected with SQLSTATE 53200 without starving other connections.
    assert!(
        c.query("CREATE TABLE p_big (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );
    let payload = "x".repeat(600 * 1024);
    for i in 0..2 {
        let r = c.query(&format!(
            "INSERT INTO p_big VALUES ({i}, '{i:04}_{payload}')"
        ));
        assert!(r.errors.is_empty(), "{r:?}");
    }
    assert!(c.query("BEGIN").errors.is_empty());
    {
        let mut parse = Vec::new();
        parse.extend_from_slice(b"s_big\0SELECT id, v FROM p_big\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => panic!("unexpected parse error: {}", String::from_utf8_lossy(&body)),
                b'Z' => break,
                _ => {}
            }
        }
        let mut hit_cap = false;
        for i in 0..20 {
            let pname = format!("p_big_{i}");
            let mut bind = Vec::new();
            bind.extend_from_slice(pname.as_bytes());
            bind.extend_from_slice(b"\0s_big\0");
            bind.extend_from_slice(&0_i16.to_be_bytes());
            bind.extend_from_slice(&0_i16.to_be_bytes());
            bind.extend_from_slice(&0_i16.to_be_bytes());
            c.send_msg(b'B', &bind);
            let mut exec = Vec::new();
            exec.extend_from_slice(pname.as_bytes());
            exec.push(0);
            exec.extend_from_slice(&1_i32.to_be_bytes());
            c.send_msg(b'E', &exec);
            c.send_msg(b'S', &[]);
            c.stream.flush().unwrap();
            let mut saw_err = None;
            loop {
                let (tag, body) = c.read_msg();
                match tag {
                    b'E' => saw_err = Some(String::from_utf8_lossy(&body).into_owned()),
                    b'Z' => break,
                    _ => {}
                }
            }
            if let Some(err) = saw_err {
                assert!(
                    err.contains("53200") || err.contains("memory budget"),
                    "expected 53200 per-connection portal result ceiling error, got {err:?}"
                );
                hit_cap = true;
                break;
            }
        }
        assert!(
            hit_cap,
            "expected MAX_PORTAL_RESULT_BYTES_PER_CONN rejection across accumulated portals"
        );
    }
    assert!(c.query("ROLLBACK").errors.is_empty());

    // 2. Extended Query error followed by Flush ('H') without Sync must flush ErrorResponse
    //    immediately rather than deadlocking the client.
    {
        c.stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut parse = Vec::new();
        parse.extend_from_slice(b"\0SELECT * FROM nonexistent_flush_tbl\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        let mut bind = Vec::new();
        bind.extend_from_slice(b"\0\0");
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'B', &bind);
        c.send_msg(b'D', b"P\0");
        let mut exec = Vec::new();
        exec.push(0);
        exec.extend_from_slice(&0_i32.to_be_bytes());
        c.send_msg(b'E', &exec);
        c.send_msg(b'H', &[]);
        c.stream.flush().unwrap();

        let mut saw_err = false;
        for _ in 0..8 {
            let (tag, _) = c.read_msg();
            if tag == b'E' {
                saw_err = true;
                break;
            }
        }
        assert!(
            saw_err,
            "expected ErrorResponse immediately after Flush without Sync"
        );
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        let (tag, body) = c.read_msg();
        assert_eq!(tag, b'Z');
        assert_eq!(body[0], b'I');
        c.stream.set_read_timeout(None).unwrap();
    }

    // 3. Autocommit COPY ... FROM STDIN detects concurrent ALTER TABLE RENAME COLUMN TOCTOU
    //    between CopyInResponse and CopyDone and aborts with SQLSTATE 40001 across row and column.
    let mut c2 = PgClient::connect(handle.local_addr(), false);
    for storage in ["row", "column"] {
        let tbl = format!("cp_toctou_{storage}");
        assert!(
            c.query(&format!(
                "CREATE TABLE {tbl} (id INT PRIMARY KEY, a TEXT, b TEXT) WITH (storage = '{storage}')"
            ))
            .errors
            .is_empty()
        );
        let mut q = format!("COPY {tbl} (id, a, b) FROM STDIN").into_bytes();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.stream.flush().unwrap();
        let (tag, _) = c.read_msg();
        assert_eq!(tag, b'G', "{storage}: expected CopyInResponse");

        // Swap columns a <-> b on a second session while COPY-IN is open.
        assert!(
            c2.query(&format!("ALTER TABLE {tbl} RENAME COLUMN a TO tmp_col"))
                .errors
                .is_empty()
        );
        assert!(
            c2.query(&format!("ALTER TABLE {tbl} RENAME COLUMN b TO a"))
                .errors
                .is_empty()
        );
        assert!(
            c2.query(&format!("ALTER TABLE {tbl} RENAME COLUMN tmp_col TO b"))
                .errors
                .is_empty()
        );

        c.send_msg(b'd', b"1\talpha\tbeta\n");
        c.send_msg(b'c', &[]);
        c.stream.flush().unwrap();

        let mut saw_err = String::new();
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => saw_err = String::from_utf8_lossy(&body).into_owned(),
                b'Z' => break,
                _ => {}
            }
        }
        assert!(
            saw_err.contains("40001"),
            "{storage}: expected SQLSTATE 40001 on schema-drift COPY, got {saw_err:?}"
        );
        let check = c2.query(&format!("SELECT COUNT(*) FROM {tbl}"));
        assert!(check.errors.is_empty(), "{check:?}");
        assert_eq!(check.rows, vec![vec![Some("0".to_owned())]]);
    }
    c2.terminate();

    // 4. Re-parsing unnamed statement "" after Bind("p_keep", "") must not redirect p_keep.
    assert!(
        c.query("CREATE TABLE pt_snap (id INT PRIMARY KEY)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("INSERT INTO pt_snap VALUES (1), (2)")
            .errors
            .is_empty()
    );
    {
        let mut p1 = Vec::new();
        p1.extend_from_slice(b"\0SELECT id FROM pt_snap ORDER BY id\0");
        p1.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &p1);
        let mut bind = Vec::new();
        bind.extend_from_slice(b"p_keep\0\0");
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'B', &bind);
        // Overwrite unnamed statement "" with DELETE before Describing/Executing p_keep.
        let mut p2 = Vec::new();
        p2.extend_from_slice(b"\0DELETE FROM pt_snap\0");
        p2.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &p2);
        c.send_msg(b'D', b"Pp_keep\0");
        let mut exec = Vec::new();
        exec.extend_from_slice(b"p_keep\0");
        exec.extend_from_slice(&0_i32.to_be_bytes());
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();

        let mut saw_row_desc = false;
        let mut data_rows = 0usize;
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'T' => saw_row_desc = true,
                b'D' => data_rows += 1,
                b'E' => panic!("unexpected error: {}", String::from_utf8_lossy(&body)),
                b'Z' => break,
                _ => {}
            }
        }
        assert!(saw_row_desc, "expected RowDescription for p_keep");
        assert_eq!(data_rows, 2, "expected p_keep to run original SELECT");
        let cnt = c.query("SELECT COUNT(*) FROM pt_snap");
        assert_eq!(cnt.rows, vec![vec![Some("2".to_owned())]]);
    }

    // 5. Leading SQL comments before BEGIN/ROLLBACK work in Extended Query Parse.
    {
        let mut p_begin = Vec::new();
        p_begin.extend_from_slice(b"\0/* c */ BEGIN\0");
        p_begin.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &p_begin);
        let mut bind = Vec::new();
        bind.extend_from_slice(b"\0\0");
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
        let ready = loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => panic!("unexpected error: {}", String::from_utf8_lossy(&body)),
                b'Z' => break body[0],
                _ => {}
            }
        };
        assert_eq!(ready, b'T', "expected explicit txn after /* c */ BEGIN");

        // Abort the transaction, then recover using commented ROLLBACK via Parse.
        let err = c.query("SELECT 1 / 0");
        assert!(!err.errors.is_empty());

        let mut p_rb = Vec::new();
        p_rb.extend_from_slice(b"\0-- recover\n/* a /* b */ c */ ROLLBACK\0");
        p_rb.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &p_rb);
        c.send_msg(b'B', &bind);
        c.send_msg(b'E', &exec);
        c.send_msg(b'S', &[]);
        c.stream.flush().unwrap();
        let ready_after = loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => panic!("unexpected error: {}", String::from_utf8_lossy(&body)),
                b'Z' => break body[0],
                _ => {}
            }
        };
        assert_eq!(
            ready_after, b'I',
            "expected idle txn after commented ROLLBACK"
        );
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_round5_portal_ast_and_max_ast_node_bounds() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })
    .unwrap();

    // 0. Embedded Connection::query and Connection::query_prepared reject non-row-returning DML
    //    BEFORE executing or committing any mutation.
    {
        let mut conn = db.connect();
        conn.execute("CREATE TABLE cq_safe (id INT PRIMARY KEY)")
            .unwrap();
        conn.execute("INSERT INTO cq_safe VALUES (1), (2)").unwrap();
        assert!(conn.query("DELETE FROM cq_safe").is_err());
        let prep_del = conn.prepare("DELETE FROM cq_safe WHERE id = $1").unwrap();
        assert!(
            conn.query_prepared(&prep_del, &[rizzdb_core::Value::Int64(1)])
                .is_err()
        );
        assert_eq!(conn.query("SELECT id FROM cq_safe").unwrap().len(), 2);
    }

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(4 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    // 1. Detached BoundStatement ASTs retained in portals after Close('S') remain charged against
    //    QueryMemoryPool / MAX_PORTAL_PARAMS_BYTES_PER_CONN so single-connection OOM is blocked.
    assert!(
        c.query("CREATE TABLE ast_t (a NUMERIC(5, 1))")
            .errors
            .is_empty()
    );
    assert!(c.query("BEGIN").errors.is_empty());
    {
        // Build a ~24 KiB INSERT VALUES (0.1),(0.1),... (~4k rows -> ~0.5 MiB AST).
        let mut sql = String::from("INSERT INTO ast_t VALUES ");
        for i in 0..4_000 {
            if i > 0 {
                sql.push(',');
            }
            sql.push_str("(0.1)");
        }
        let mut hit_53200 = false;
        for i in 0..16 {
            let mut parse = Vec::new();
            parse.extend_from_slice(b"s_ast\0");
            parse.extend_from_slice(sql.as_bytes());
            parse.push(0);
            parse.extend_from_slice(&0_i16.to_be_bytes());
            c.send_msg(b'P', &parse);
            let pname = format!("p_ast_{i}");
            let mut bind = Vec::new();
            bind.extend_from_slice(pname.as_bytes());
            bind.extend_from_slice(b"\0s_ast\0");
            bind.extend_from_slice(&0_i16.to_be_bytes());
            bind.extend_from_slice(&0_i16.to_be_bytes());
            bind.extend_from_slice(&0_i16.to_be_bytes());
            c.send_msg(b'B', &bind);
            c.send_msg(b'C', b"Ss_ast\0");
            c.send_msg(b'S', &[]);
            c.stream.flush().unwrap();

            let mut saw_err = None;
            loop {
                let (tag, body) = c.read_msg();
                match tag {
                    b'E' => saw_err = Some(String::from_utf8_lossy(&body).into_owned()),
                    b'Z' => break,
                    _ => {}
                }
            }
            if let Some(err) = saw_err {
                assert!(
                    err.contains("53200") || err.contains("memory budget"),
                    "expected 53200 memory budget error for detached portal ASTs, got {err:?}"
                );
                hit_53200 = true;
                break;
            }
        }
        assert!(
            hit_53200,
            "expected QueryMemoryPool rejection when accumulating detached BoundStatement portals"
        );
    }
    assert!(c.query("ROLLBACK").errors.is_empty());

    // 2. InsertValue::DecimalText and InsertValue::Default are counted against MAX_AST_NODES.
    {
        let mut big_dec = String::from("INSERT INTO ast_t VALUES (");
        for i in 0..132_000 {
            if i > 0 {
                big_dec.push(',');
            }
            big_dec.push_str("0.1");
        }
        big_dec.push(')');
        assert!(
            rizzdb_query::prepare_sql(&big_dec).is_err(),
            "132k DecimalText values must exceed MAX_AST_NODES"
        );

        let mut big_def = String::from("INSERT INTO ast_t VALUES (");
        for i in 0..132_000 {
            if i > 0 {
                big_def.push(',');
            }
            big_def.push_str("DEFAULT");
        }
        big_def.push(')');
        assert!(
            rizzdb_query::prepare_sql(&big_def).is_err(),
            "132k Default values must exceed MAX_AST_NODES"
        );
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_round5_copy_external_key_spill_and_duplicate_detection() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        ..Default::default()
    })
    .unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(4 * 1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);

    // 3. COPY ... FROM STDIN with out-of-order 15 KiB primary keys (110 rows, ~1.65 MiB >
    //    DIRECT_BULK_MIN_BYTES and > 1 MiB key_buf_cap under 4 MiB QueryMemoryPool, within
    //    MAX_ENCODED_KEY_BYTES = 16 KiB) succeeds via external key spilling, and cross-spill
    //    duplicate PKs fail cleanly with 23505 across both row and column storage.
    let pad = "k".repeat(15 * 1024);
    const SPILL_ROWS: i64 = 110;
    let expected_sum = SPILL_ROWS * (SPILL_ROWS - 1) / 2;
    for storage in ["row", "column"] {
        let tbl = format!("cp_spill_{storage}");
        assert!(
            c.query(&format!(
                "CREATE TABLE {tbl} (k TEXT PRIMARY KEY, v INT NOT NULL) WITH (storage = '{storage}')"
            ))
            .errors
            .is_empty()
        );
        let mut q = format!("COPY {tbl} FROM STDIN").into_bytes();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.stream.flush().unwrap();
        assert_eq!(c.read_msg().0, b'G');

        for i in 0..SPILL_ROWS {
            let perm = (i * 7 + 3) % SPILL_ROWS;
            let line = format!("pk_{perm:04}_{pad}\t{perm}\n");
            c.send_msg(b'd', line.as_bytes());
        }
        c.send_msg(b'c', &[]);
        c.stream.flush().unwrap();
        let mut copy_err = None;
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => copy_err = Some(String::from_utf8_lossy(&body).into_owned()),
                b'Z' => break,
                _ => {}
            }
        }
        assert!(
            copy_err.is_none(),
            "{storage}: unexpected COPY error: {copy_err:?}"
        );
        let cnt = c.query(&format!("SELECT COUNT(*), SUM(v) FROM {tbl}"));
        assert!(cnt.errors.is_empty(), "{cnt:?}");
        assert_eq!(
            cnt.rows,
            vec![vec![
                Some(SPILL_ROWS.to_string()),
                Some(expected_sum.to_string())
            ]]
        );

        // Cross-spill duplicate PK in COPY must fail with 23505 and commit 0 rows.
        let dup_tbl = format!("cp_spill_dup_{storage}");
        assert!(
            c.query(&format!(
                "CREATE TABLE {dup_tbl} (k TEXT PRIMARY KEY, v INT NOT NULL) WITH (storage = '{storage}')"
            ))
            .errors
            .is_empty()
        );
        let mut q2 = format!("COPY {dup_tbl} FROM STDIN").into_bytes();
        q2.push(0);
        c.send_msg(b'Q', &q2);
        c.stream.flush().unwrap();
        assert_eq!(c.read_msg().0, b'G');

        for i in 0..SPILL_ROWS {
            let key_idx = if i == SPILL_ROWS - 1 { 0 } else { i };
            let line = format!("dk_{key_idx:04}_{pad}\t{i}\n");
            c.send_msg(b'd', line.as_bytes());
        }
        c.send_msg(b'c', &[]);
        c.stream.flush().unwrap();
        let mut dup_err = String::new();
        loop {
            let (tag, body) = c.read_msg();
            match tag {
                b'E' => dup_err = String::from_utf8_lossy(&body).into_owned(),
                b'Z' => break,
                _ => {}
            }
        }
        assert!(
            dup_err.contains("23505"),
            "{storage}: expected SQLSTATE 23505 on cross-spill duplicate PK COPY, got {dup_err:?}"
        );
        let cnt2 = c.query(&format!("SELECT COUNT(*) FROM {dup_tbl}"));
        assert_eq!(cnt2.rows, vec![vec![Some("0".to_owned())]]);
    }

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // CLI verify test injects on-disk bit-rot on real tempdir files
fn pgwire_verify_and_cli_and_scrub_metrics() {
    let dir = tempdir().unwrap();

    // 1. Default config (`allow_maintenance: false`) rejects `VERIFY` over pgwire.
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::default()).unwrap();
        db.execute("CREATE TABLE items (id INT PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        db.execute(&format!(
            "INSERT INTO items VALUES (1, '{}'), (2, 'short')",
            "blob-payload-".repeat(20)
        ))
        .unwrap();
        db.checkpoint().unwrap();

        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..ServerConfig::default()
            },
        )
        .unwrap();
        let mut c = PgClient::connect(handle.local_addr(), false);
        let denied = c.query("VERIFY DATABASE");
        assert_eq!(
            denied.errors.len(),
            1,
            "expected VERIFY to be rejected when allow_maintenance=false: {denied:?}"
        );
        assert_eq!(
            denied.errors[0].0, "42501",
            "expected SQLSTATE 42501 (insufficient_privilege) for VERIFY, got {:?}",
            denied.errors
        );
        c.terminate();
        handle.shutdown().unwrap();
    }

    // 2. With `allow_maintenance: true`, `VERIFY` succeeds outside a transaction, fails inside
    //    `BEGIN`, and scrub metrics appear in both Prometheus and JSON formats.
    {
        let db = Database::open_with(dir.path(), DatabaseConfig::default()).unwrap();
        let scrub_step = db.scrub_step().unwrap();
        assert!(scrub_step.is_ok(), "{scrub_step:?}");
        let metrics = db.metrics();
        assert!(metrics.to_prometheus().contains("rizzdb_scrub_steps_total"));
        assert!(metrics.to_json().contains("\"scrub\":{"));

        let cfg = ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            ..ServerConfig::default()
        };
        let handle = Server::start(db, cfg).unwrap();
        let mut c = PgClient::connect(handle.local_addr(), false);

        let ok = c.query("VERIFY DATABASE");
        assert!(ok.errors.is_empty(), "{ok:?}");
        assert_eq!(ok.commands, vec!["VERIFY".to_owned()]);
        assert_eq!(ok.rows.len(), 1);
        assert_eq!(ok.rows[0][0].as_deref(), Some("OK"));
        assert_eq!(ok.rows[0][8].as_deref(), Some("0"));

        // Inside BEGIN, VERIFY fails cleanly.
        assert!(c.query("BEGIN").errors.is_empty());
        let in_tx = c.query("VERIFY");
        assert!(
            !in_tx.errors.is_empty(),
            "expected VERIFY inside BEGIN to fail: {in_tx:?}"
        );
        assert!(c.query("ROLLBACK").errors.is_empty());

        c.terminate();
        handle.shutdown().unwrap();
    }

    // 3. CLI `rizzdb-server verify --data <dir> --json` exits 0 on clean DB and 1 after bit-rot.
    let bin = std::env::var("NEXTEST_BIN_EXE_rizzdb-server")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_rizzdb-server"))
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_rizzdb-server").to_string());
    let clean_out = std::process::Command::new(&bin)
        .args(["verify", "--data"])
        .arg(dir.path())
        .arg("--json")
        .output()
        .expect("run rizzdb-server verify");
    assert!(
        clean_out.status.success(),
        "expected exit 0 on clean DB, stderr={}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let clean_stdout = String::from_utf8_lossy(&clean_out.stdout);
    assert!(
        clean_stdout.contains("\"ok\":true"),
        "expected ok:true JSON, got {clean_stdout}"
    );

    // Flip a byte in a `.run` file and confirm CLI `verify` exits non-zero with `"ok":false`.
    let run_path = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("run"))
        .expect("at least one .run file in data dir");
    let mut bytes = std::fs::read(&run_path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    std::fs::write(&run_path, &bytes).unwrap();

    let bad_out = std::process::Command::new(&bin)
        .args(["verify", "--data"])
        .arg(dir.path())
        .arg("--json")
        .output()
        .expect("run rizzdb-server verify on corrupted DB");
    assert!(
        !bad_out.status.success(),
        "expected non-zero exit on corrupted DB, stdout={}",
        String::from_utf8_lossy(&bad_out.stdout)
    );
    let bad_stdout = String::from_utf8_lossy(&bad_out.stdout);
    assert!(
        bad_stdout.contains("\"ok\":false"),
        "expected ok:false JSON, got {bad_stdout}"
    );
}

#[test]
fn pgwire_sequences_schemas_uuid_timestamptz_copy_and_reopen_durability() {
    let dir = tempdir().unwrap();

    // Stage 1: create schemas, sequences, SERIAL/IDENTITY/UUID/TIMESTAMPTZ tables, COPY with
    // SERIAL defaults, verify session currval/lastval isolation, rollback survival, and checkpoint.
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
        let cfg = ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            ..ServerConfig::default()
        };
        let handle = Server::start(db, cfg).unwrap();
        let addr = handle.local_addr();

        let mut c1 = PgClient::connect(addr, false);
        let mut c2 = PgClient::connect(addr, false);

        // Native UUID & TIMESTAMPTZ wire OIDs (2950, 2951, 1184, 1185).
        assert!(
            c1.query(
                "CREATE TABLE events (id UUID PRIMARY KEY DEFAULT gen_random_uuid(), \
                 at TIMESTAMPTZ NOT NULL, ids UUID[], ats TIMESTAMPTZ[])"
            )
            .errors
            .is_empty()
        );
        assert!(
            c1.query(
                "INSERT INTO events (at, ids, ats) VALUES \
                 ('2025-06-15 12:00:00+02', ARRAY['a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid], \
                  ARRAY['2025-06-15 10:00:00+00'::timestamptz])"
            )
            .errors
            .is_empty()
        );
        let r = c1.query("SELECT id, at, ids, ats FROM events");
        assert!(r.errors.is_empty(), "{r:?}");
        assert_eq!(r.columns[0].1, 2950);
        assert_eq!(r.columns[1].1, 1184);
        assert_eq!(r.columns[2].1, 2951);
        assert_eq!(r.columns[3].1, 1185);
        assert_eq!(r.rows[0][1].as_deref(), Some("2025-06-15 10:00:00+00"));

        // Schemas + search_path isolation across two connections.
        assert!(c1.query("CREATE SCHEMA app").errors.is_empty());
        assert!(
            c1.query("CREATE TABLE public.cfg (v TEXT PRIMARY KEY)")
                .errors
                .is_empty()
        );
        assert!(
            c1.query("CREATE TABLE app.cfg (v TEXT PRIMARY KEY)")
                .errors
                .is_empty()
        );
        assert!(
            c1.query("INSERT INTO public.cfg VALUES ('pub')")
                .errors
                .is_empty()
        );
        assert!(
            c1.query("INSERT INTO app.cfg VALUES ('app')")
                .errors
                .is_empty()
        );
        assert!(c1.query("SET search_path TO app, public").errors.is_empty());
        assert_eq!(
            c1.query("SELECT v FROM cfg").rows,
            vec![vec![Some("app".to_owned())]]
        );
        assert_eq!(
            c2.query("SELECT v FROM cfg").rows,
            vec![vec![Some("pub".to_owned())]]
        );

        // COPY TO STDOUT honors session search_path.
        let cout = c1.query("COPY cfg TO STDOUT WITH (FORMAT csv)");
        assert!(cout.errors.is_empty(), "{cout:?}");
        assert_eq!(String::from_utf8_lossy(&cout.copy_data), "app\n");

        // Sequences: per-session currval/lastval isolation + non-transactional ROLLBACK survival.
        assert!(
            c1.query("CREATE SEQUENCE app.order_seq START WITH 10 INCREMENT BY 5")
                .errors
                .is_empty()
        );
        assert_eq!(
            c1.query("SELECT nextval('order_seq')").rows,
            vec![vec![Some("10".to_owned())]]
        );
        assert_eq!(
            c1.query("SELECT currval('order_seq'), lastval()").rows,
            vec![vec![Some("10".to_owned()), Some("10".to_owned())]]
        );
        // Session c2 has never called nextval -> SQLSTATE 55000.
        let err_c2 = c2.query("SELECT currval('app.order_seq')");
        assert_eq!(err_c2.errors.len(), 1);
        assert_eq!(err_c2.errors[0].0, "55000");

        // DISCARD SEQUENCES clears c1's session currval/lastval state.
        assert!(c1.query("DISCARD SEQUENCES").errors.is_empty());
        let err_after_discard = c1.query("SELECT lastval()");
        assert_eq!(err_after_discard.errors.len(), 1);
        assert_eq!(err_after_discard.errors[0].0, "55000");

        // nextval inside a rolled-back transaction still persists.
        assert!(c1.query("BEGIN").errors.is_empty());
        assert_eq!(
            c1.query("SELECT nextval('order_seq')").rows,
            vec![vec![Some("15".to_owned())]]
        );
        assert!(c1.query("ROLLBACK").errors.is_empty());
        assert_eq!(
            c1.query("SELECT nextval('order_seq')").rows,
            vec![vec![Some("20".to_owned())]]
        );

        // COPY FROM STDIN into a SERIAL table advances the owned sequence per row.
        assert!(
            c1.query("CREATE TABLE app.items (id SERIAL PRIMARY KEY, label TEXT NOT NULL)")
                .errors
                .is_empty()
        );
        let mut copy_sql = b"COPY items (label) FROM STDIN WITH (FORMAT csv)\0".to_vec();
        c1.send_msg(b'Q', &copy_sql);
        c1.stream.flush().unwrap();
        let (tag, _) = c1.read_msg();
        assert_eq!(tag, b'G', "expected CopyInResponse");
        c1.send_msg(b'd', b"first\nsecond\nthird\n");
        c1.send_msg(b'c', &[]);
        c1.stream.flush().unwrap();
        let copy_done = c1.read_until_ready();
        assert!(copy_done.errors.is_empty(), "{copy_done:?}");
        assert_eq!(copy_done.commands, vec!["COPY 3".to_owned()]);
        copy_sql.clear();

        assert_eq!(
            c1.query("SELECT id, label FROM app.items ORDER BY id").rows,
            vec![
                vec![Some("1".to_owned()), Some("first".to_owned())],
                vec![Some("2".to_owned()), Some("second".to_owned())],
                vec![Some("3".to_owned()), Some("third".to_owned())],
            ]
        );

        assert!(c1.query("CHECKPOINT").errors.is_empty());
        c1.terminate();
        c2.terminate();
        handle.shutdown().unwrap();
    }

    // Stage 2: reopen from disk (checkpoint + WAL) and verify schemas, sequences, UUID, TIMESTAMPTZ,
    // and sequence last_value all survived restart cleanly.
    {
        let db = Database::open_with(dir.path(), DatabaseConfig::embedded()).unwrap();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..ServerConfig::default()
            },
        )
        .unwrap();
        let mut c = PgClient::connect(handle.local_addr(), false);

        assert_eq!(
            c.query("SELECT nextval('app.order_seq')").rows,
            vec![vec![Some("25".to_owned())]]
        );
        assert!(
            c.query("INSERT INTO app.items (label) VALUES ('after-reopen')")
                .errors
                .is_empty()
        );
        assert_eq!(
            c.query("SELECT id, label FROM app.items ORDER BY id").rows,
            vec![
                vec![Some("1".to_owned()), Some("first".to_owned())],
                vec![Some("2".to_owned()), Some("second".to_owned())],
                vec![Some("3".to_owned()), Some("third".to_owned())],
                vec![Some("4".to_owned()), Some("after-reopen".to_owned())],
            ]
        );
        let ev = c.query("SELECT at FROM events");
        assert!(ev.errors.is_empty(), "{ev:?}");
        assert_eq!(ev.rows[0][0].as_deref(), Some("2025-06-15 10:00:00+00"));

        c.terminate();
        handle.shutdown().unwrap();
    }
}

#[test]
fn pgwire_large_dml_exceeds_16mib_under_statement_savepoints() {
    let dir = tempdir().unwrap();
    let cfg = DatabaseConfig::embedded();
    let db = Database::create_with(dir.path(), cfg).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let mut c = PgClient::connect(handle.local_addr(), false);
    c.stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("set read timeout");

    assert!(
        c.query("CREATE TABLE big (id BIGINT PRIMARY KEY, body TEXT)")
            .errors
            .is_empty()
    );
    // 5,000 rows * ~3,800 inline bytes = ~19 MiB > 16 MiB MAX_RECORD in a single INSERT ... SELECT.
    let r = c.query("INSERT INTO big SELECT g, repeat('a', 3800) FROM generate_series(1, 5000) g");
    assert!(
        r.errors.is_empty(),
        "19 MiB INSERT SELECT failed: {:?}",
        r.errors
    );
    assert_eq!(
        c.query("SELECT count(*) FROM big").rows,
        vec![vec![Some("5000".to_owned())]]
    );

    // 19 MiB UPDATE in a single statement under statement savepoint.
    let r = c.query("UPDATE big SET body = repeat('b', 3800)");
    assert!(r.errors.is_empty(), "19 MiB UPDATE failed: {:?}", r.errors);

    // Explicit BEGIN + SAVEPOINT + large INSERT exceeding spill + ROLLBACK TO SAVEPOINT + COMMIT.
    assert!(c.query("BEGIN").errors.is_empty());
    assert!(
        c.query("INSERT INTO big VALUES (100001, repeat('k', 3800))")
            .errors
            .is_empty()
    );
    assert!(c.query("SAVEPOINT sp1").errors.is_empty());
    let r = c.query(
        "INSERT INTO big SELECT 200000 + g, repeat('z', 3800) FROM generate_series(1, 1500) g",
    );
    assert!(
        r.errors.is_empty(),
        "spilled INSERT inside SAVEPOINT failed: {:?}",
        r.errors
    );
    assert!(c.query("ROLLBACK TO SAVEPOINT sp1").errors.is_empty());
    assert!(c.query("COMMIT").errors.is_empty());

    assert_eq!(
        c.query("SELECT count(*) FROM big").rows,
        vec![vec![Some("5001".to_owned())]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn pgwire_transactional_gucs_view_qualification_and_copy_public() {
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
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

    // 1. SET LOCAL outside a transaction block emits 25P01 notice and is a no-op.
    assert!(
        c.query("SET application_name = 'session_base'")
            .errors
            .is_empty()
    );
    let outside = c.query("SET LOCAL application_name = 'ignored'");
    assert!(outside.errors.is_empty(), "{outside:?}");
    assert_eq!(outside.notices.len(), 1, "{outside:?}");
    assert_eq!(outside.notices[0].0, "25P01");
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("session_base".to_owned())]]
    );

    // 2. SET -> SET LOCAL -> COMMIT restores the SET value and syncs ParameterStatus.
    assert!(c.query("BEGIN").errors.is_empty());
    assert!(
        c.query("SET application_name = 'txn_set'")
            .errors
            .is_empty()
    );
    assert!(
        c.query("SET LOCAL application_name = 'txn_local'")
            .errors
            .is_empty()
    );
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("txn_local".to_owned())]]
    );
    let committed = c.query("COMMIT");
    assert!(committed.errors.is_empty(), "{committed:?}");
    assert!(
        committed
            .param_statuses
            .contains(&("application_name".to_owned(), "txn_set".to_owned())),
        "expected ParameterStatus sync on COMMIT: {:?}",
        committed.param_statuses
    );
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("txn_set".to_owned())]]
    );

    // 3. Savepoint ROLLBACK TO SAVEPOINT and RELEASE SAVEPOINT merge rules + error abort.
    assert!(c.query("BEGIN").errors.is_empty());
    assert!(c.query("SET application_name = 'outer1'").errors.is_empty());
    assert!(c.query("SAVEPOINT sp1").errors.is_empty());
    assert!(
        c.query("SET application_name = 'sp1_set'")
            .errors
            .is_empty()
    );
    let rb_sp = c.query("ROLLBACK TO SAVEPOINT sp1");
    assert!(rb_sp.errors.is_empty(), "{rb_sp:?}");
    assert!(
        rb_sp
            .param_statuses
            .contains(&("application_name".to_owned(), "outer1".to_owned())),
        "{:?}",
        rb_sp.param_statuses
    );
    assert!(
        c.query("SET LOCAL application_name = 'sp1_local'")
            .errors
            .is_empty()
    );
    assert!(c.query("RELEASE SAVEPOINT sp1").errors.is_empty());
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("sp1_local".to_owned())]]
    );
    let commit2 = c.query("COMMIT");
    assert!(commit2.errors.is_empty(), "{commit2:?}");
    assert!(
        commit2
            .param_statuses
            .contains(&("application_name".to_owned(), "outer1".to_owned())),
        "{:?}",
        commit2.param_statuses
    );
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("outer1".to_owned())]]
    );

    // Error abort restores GUC and emits ParameterStatus immediately.
    assert!(c.query("BEGIN").errors.is_empty());
    assert!(
        c.query("SET application_name = 'will_abort'")
            .errors
            .is_empty()
    );
    let err_resp = c.query("SELECT 1 / 0");
    assert!(!err_resp.errors.is_empty());
    assert!(
        err_resp
            .param_statuses
            .contains(&("application_name".to_owned(), "outer1".to_owned())),
        "expected ParameterStatus restore on error abort: {:?}",
        err_resp.param_statuses
    );
    assert!(c.query("ROLLBACK").errors.is_empty());
    assert_eq!(
        c.query("SHOW application_name").rows,
        vec![vec![Some("outer1".to_owned())]]
    );

    // 4. List-quoted search_path (`SET search_path = 's1', 's2'`), view bind-time sequence +
    //    nested-view qualification, and COPY public.<table> under shadowed search_path.
    assert!(c.query("CREATE SCHEMA s1").errors.is_empty());
    assert!(c.query("CREATE SCHEMA s2").errors.is_empty());
    assert!(
        c.query("CREATE TABLE public.dup (id INT PRIMARY KEY, src TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE TABLE s1.dup (id INT PRIMARY KEY, src TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE SEQUENCE s1.my_seq START 100")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE SEQUENCE s2.my_seq START 500")
            .errors
            .is_empty()
    );
    assert!(
        c.query("CREATE TABLE s2.items (id INT PRIMARY KEY, tag TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        c.query("INSERT INTO s2.items VALUES (1, 'from_s2')")
            .errors
            .is_empty()
    );

    // List-quoted SET search_path preserves both schemas.
    assert!(c.query("SET search_path = 's1', 's2'").errors.is_empty());
    assert_eq!(
        c.query("SELECT tag FROM items").rows,
        vec![vec![Some("from_s2".to_owned())]]
    );

    // Create a view referencing unqualified `my_seq` (resolves to s1.my_seq) and `items` (s2.items).
    assert!(
        c.query("CREATE VIEW public.v_seq AS SELECT nextval('my_seq') AS n, tag FROM items")
            .errors
            .is_empty()
    );
    // Switch search_path so s2 comes first (s2.my_seq would start at 500 if not bind-qualified).
    assert!(c.query("SET search_path = 's2', 's1'").errors.is_empty());
    assert_eq!(
        c.query("SELECT n, tag FROM public.v_seq").rows,
        vec![vec![Some("100".to_owned()), Some("from_s2".to_owned())]]
    );

    // COPY public.dup MUST target public.dup even when search_path = s1, public (where s1.dup shadows).
    assert!(c.query("SET search_path = s1, public").errors.is_empty());
    let cp = c.copy_in("COPY public.dup FROM STDIN", &[b"1\tpublic_row\n"], None);
    assert!(cp.errors.is_empty(), "{cp:?}");
    assert_eq!(cp.commands, vec!["COPY 1".to_owned()]);
    let q_pub = c.query("SELECT id, src FROM public.dup");
    assert!(q_pub.errors.is_empty(), "{q_pub:?}");
    assert_eq!(
        q_pub.rows,
        vec![vec![Some("1".to_owned()), Some("public_row".to_owned())]]
    );
    let q_s1 = c.query("SELECT id, src FROM s1.dup");
    assert!(q_s1.errors.is_empty(), "{q_s1:?}");
    assert!(q_s1.rows.is_empty(), "{q_s1:?}");

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn embedded_and_pgwire_guc_transactions_and_catalog_quoting_parity() {
    let db_emb = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        statement_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();
    let db_srv = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        statement_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();
    let handle = Server::start(
        db_srv,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            statement_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut emb = db_emb.connect();
    let mut pg = PgClient::connect(handle.local_addr(), false);

    // 1. Run identical transactional GUC script (SET / SET LOCAL / SAVEPOINT / ROLLBACK TO /
    //    RELEASE / COMMIT / ROLLBACK / RESET) on embedded Connection and live pgwire server.
    let script = [
        "SET application_name = 'app_base'",
        "SET statement_timeout = '2500ms'",
        "SET lock_timeout = '400ms'",
        "BEGIN",
        "SET statement_timeout = '1200ms'",
        "SET LOCAL statement_timeout = '150ms'",
        "SET LOCAL lock_timeout = '80ms'",
        "SET LOCAL application_name = 'app_local'",
        "SHOW statement_timeout",
        "SHOW lock_timeout",
        "SHOW application_name",
        "COMMIT",
        "SHOW statement_timeout",
        "SHOW lock_timeout",
        "SHOW application_name",
        "BEGIN",
        "SAVEPOINT sp1",
        "SET statement_timeout = '300ms'",
        "SET search_path = 'alt, public'",
        "SHOW statement_timeout",
        "SHOW search_path",
        "ROLLBACK TO SAVEPOINT sp1",
        "SHOW statement_timeout",
        "SHOW search_path",
        "SET LOCAL statement_timeout = '90ms'",
        "RELEASE SAVEPOINT sp1",
        "SHOW statement_timeout",
        "ROLLBACK",
        "SHOW statement_timeout",
        "RESET statement_timeout",
        "SHOW statement_timeout",
    ];

    for sql in script {
        let pg_res = pg.query(sql);
        assert!(
            pg_res.errors.is_empty(),
            "pgwire failed on {sql:?}: {:?}",
            pg_res.errors
        );
        let emb_res = emb.execute(sql).unwrap_or_else(|e| {
            panic!("embedded Connection failed on {sql:?}: {e:?}");
        });
        if sql.starts_with("SHOW ") {
            let rizzdb::SqlResult::Query(rs) = emb_res else {
                panic!("expected query result for embedded {sql:?}");
            };
            let emb_val = match &rs.to_rows()[0][0] {
                rizzdb::Value::Text(s) => s.to_string(),
                other => panic!("expected text from embedded SHOW {sql:?}, got {other:?}"),
            };
            let pg_val = pg_res.rows[0][0].clone().expect("non-null pgwire SHOW");
            assert_eq!(
                emb_val, pg_val,
                "embedded vs pgwire GUC divergence on {sql:?}"
            );
        }
    }

    // 2. Non-public schema + quoted/reserved identifiers in pg_get_indexdef & pg_get_constraintdef.
    assert!(pg.query(r#"CREATE SCHEMA "My Schema""#).errors.is_empty());
    assert!(
        pg.query(
            r#"CREATE TABLE "My Schema"."Order Parent" ("select" INT PRIMARY KEY, "col""1" INT)"#
        )
        .errors
        .is_empty()
    );
    assert!(
        pg.query(
            r#"CREATE TABLE "My Schema"."Order Child" (
                id INT PRIMARY KEY,
                "parent ref" INT REFERENCES "My Schema"."Order Parent"("select"),
                "tag name" TEXT
            )"#
        )
        .errors
        .is_empty()
    );
    assert!(
        pg.query(r#"CREATE INDEX "idx order" ON "My Schema"."Order Child" ("tag name")"#)
            .errors
            .is_empty()
    );
    let idx_def = pg.query(
        "SELECT pg_catalog.pg_get_indexdef(i.indexrelid, 0, true) \
         FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname = 'idx order'",
    );
    assert!(idx_def.errors.is_empty(), "{idx_def:?}");
    assert_eq!(
        idx_def.rows,
        vec![vec![Some(
            r#"CREATE INDEX "idx order" ON "My Schema"."Order Child" USING btree ("tag name")"#
                .to_owned()
        )]]
    );
    let fk_def = pg.query(
        "SELECT pg_catalog.pg_get_constraintdef(con.oid, true) \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
         WHERE c.relname = 'Order Child' AND con.contype = 'f'",
    );
    assert!(fk_def.errors.is_empty(), "{fk_def:?}");
    assert_eq!(
        fk_def.rows,
        vec![vec![Some(
            r#"FOREIGN KEY ("parent ref") REFERENCES "My Schema"."Order Parent"("select")"#
                .to_owned()
        )]]
    );

    // 3. Synthetic pg_catalog OIDs remain globally unique past TableId > 100 (no * 1000 collision).
    for i in 0..105u32 {
        let r = pg.query(&format!(
            "CREATE TABLE t_oid_{i} (id INT PRIMARY KEY, v INT DEFAULT {i} CHECK (v >= 0))"
        ));
        assert!(r.errors.is_empty(), "create t_oid_{i}: {:?}", r.errors);
    }
    let dup_check = pg.query(
        "SELECT count(*), count(DISTINCT oid) FROM ( \
            SELECT oid FROM pg_catalog.pg_class \
            UNION ALL SELECT oid FROM pg_catalog.pg_constraint \
            UNION ALL SELECT oid FROM pg_catalog.pg_attrdef \
         ) all_oids",
    );
    assert!(dup_check.errors.is_empty(), "{dup_check:?}");
    assert_eq!(
        dup_check.rows[0][0], dup_check.rows[0][1],
        "pg_catalog OID collision detected past 100 tables: {:?}",
        dup_check.rows
    );

    // 4. TIMESTAMPTZ assignment/array parsing returns Value::Timestamptz cleanly.
    let tz_arr = pg.query("SELECT '{2026-01-01 00:00:00+00}'::TIMESTAMPTZ[]");
    assert!(tz_arr.errors.is_empty(), "TIMESTAMPTZ[] failed: {tz_arr:?}");
    assert_eq!(
        tz_arr.rows,
        vec![vec![Some("{\"2026-01-01 00:00:00+00\"}".to_owned())]]
    );

    // 5. COPY public.<table> TO STDOUT must not be shadowed by search_path.
    assert!(pg.query("CREATE SCHEMA s_shadow").errors.is_empty());
    assert!(
        pg.query("CREATE TABLE public.copy_pub (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        pg.query("INSERT INTO public.copy_pub VALUES (1, 'from_public')")
            .errors
            .is_empty()
    );
    assert!(
        pg.query("CREATE TABLE s_shadow.copy_pub (id INT PRIMARY KEY, v TEXT)")
            .errors
            .is_empty()
    );
    assert!(
        pg.query("INSERT INTO s_shadow.copy_pub VALUES (2, 'from_shadow')")
            .errors
            .is_empty()
    );
    assert!(
        pg.query("SET search_path = 's_shadow, public'")
            .errors
            .is_empty()
    );
    let copy_shadowed = pg.query("COPY public.copy_pub TO STDOUT");
    assert!(copy_shadowed.errors.is_empty(), "{copy_shadowed:?}");
    assert_eq!(
        String::from_utf8(copy_shadowed.copy_data).unwrap(),
        "1\tfrom_public\n",
        "COPY public.t TO STDOUT must export public.t even when search_path shadows public"
    );
    assert!(pg.query("SET search_path = ''").errors.is_empty());
    let copy_empty_sp = pg.query("COPY public.copy_pub TO STDOUT");
    assert!(copy_empty_sp.errors.is_empty(), "{copy_empty_sp:?}");
    assert_eq!(
        String::from_utf8(copy_empty_sp.copy_data).unwrap(),
        "1\tfrom_public\n",
        "COPY public.t TO STDOUT must succeed under empty search_path"
    );
    assert!(pg.query("RESET search_path").errors.is_empty());

    // 6. Value::Array heap bytes are metered by copy::estimate_value_bytes (prevents Bind OOM bypass).
    let big_arr = rizzdb::Value::Array(
        rizzdb_core::ArrayVal::parse_pg_text(
            rizzdb_core::ArrayElemType::Text,
            &format!("{{{}}}", vec!["x".repeat(1024); 32].join(",")),
        )
        .unwrap(),
    );
    assert!(
        big_arr.heap_bytes() >= 32 * 1024,
        "Value::Array::heap_bytes must report backing bytes"
    );

    pg.terminate();
    handle.shutdown().unwrap();
    db_emb.close().unwrap();
}

#[test]
fn pgwire_depth_10_000_nested_sql_and_json_return_clean_errors() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let mut pg = PgClient::connect(handle.local_addr(), false);

    let depth = 10_000usize;
    let deep_json = format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth));
    let queries = [
        (
            "nested parens",
            format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth)),
        ),
        ("NOT chain", format!("SELECT {}true", "NOT ".repeat(depth))),
        (
            "nested CASE",
            format!(
                "SELECT {}1{}",
                "CASE WHEN true THEN ".repeat(depth),
                " END".repeat(depth)
            ),
        ),
        (
            "binary + chain",
            format!("SELECT 1{}", " + 1".repeat(depth)),
        ),
        (
            "nested subqueries",
            format!("SELECT {}1{}", "(SELECT ".repeat(depth), ")".repeat(depth)),
        ),
        ("nested JSON cast", format!("SELECT '{deep_json}'::json")),
        (
            "nested JSON_EXTRACT",
            format!("SELECT JSON_EXTRACT('{deep_json}', '$.a')"),
        ),
    ];

    for (label, sql) in queries {
        let resp = pg.query(&sql);
        assert!(
            !resp.errors.is_empty(),
            "pgwire {label} (depth={depth}) must return a clean PostgreSQL error, got {resp:?}"
        );
        assert_eq!(
            resp.ready_status, b'I',
            "pgwire connection must return to Idle after {label} error"
        );
    }

    // Connection and server remain healthy after rejecting all 10,000-deep payloads.
    let ok = pg.query("SELECT 42");
    assert!(ok.errors.is_empty(), "{ok:?}");
    assert_eq!(ok.rows, vec![vec![Some("42".to_owned())]]);

    pg.terminate();
    handle.shutdown().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // wall-clock poll deadline for async connection teardown
fn pgwire_global_and_per_connection_session_memory_caps_and_recovery() {
    // 1. Explicit `session_memory_limit = 512 KiB` (`per_conn_limit = 128 KiB`,
    //    `max_message_len = 512 KiB`) enforces per-connection combined caps, multi-connection
    //    global caps, and budget-scaled wire frame limits without dropping healthy connections.
    let db = Database::in_memory_with(DatabaseConfig {
        memory_budget: Some(16 * 1024 * 1024),
        query_memory_limit: Some(2 * 1024 * 1024),
        ..Default::default()
    })
    .unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            session_memory_limit: Some(512 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = handle.local_addr();
    assert_eq!(handle.session_memory_limit_bytes(), 512 * 1024);

    // Check Prometheus metrics expose both session memory gauges.
    let maddr = handle.metrics_addr().expect("metrics_addr");
    let prom = {
        let mut s = TcpStream::connect(maddr).unwrap();
        s.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    assert!(
        prom.contains("rizzdb_server_session_memory_limit_bytes 524288"),
        "missing session memory limit gauge in /metrics: {prom}"
    );
    assert!(
        prom.contains("rizzdb_server_session_memory_used_bytes "),
        "missing session memory used gauge in /metrics: {prom}"
    );

    // (a) Combined per-connection cap (prepared statement + bound portal params > 128 KiB -> 53200).
    let mut c_comb = PgClient::connect(addr, false);
    assert!(c_comb.query("BEGIN").errors.is_empty());
    let stmt_72k = format!("SELECT '{}', $1::text", "a".repeat(9 * 1024));
    let mut p_msg = Vec::new();
    p_msg.extend_from_slice(b"s_comb\0");
    p_msg.extend_from_slice(stmt_72k.as_bytes());
    p_msg.push(0);
    p_msg.extend_from_slice(&0_i16.to_be_bytes());
    c_comb.send_msg(b'P', &p_msg);
    c_comb.send_msg(b'S', &[]);
    c_comb.stream.flush().unwrap();
    assert!(c_comb.read_until_ready().errors.is_empty());

    let param_70k = vec![b'b'; 70 * 1024];
    let mut b_msg = Vec::new();
    b_msg.extend_from_slice(b"p_comb\0s_comb\0");
    b_msg.extend_from_slice(&0_i16.to_be_bytes());
    b_msg.extend_from_slice(&1_i16.to_be_bytes());
    b_msg.extend_from_slice(&(param_70k.len() as i32).to_be_bytes());
    b_msg.extend_from_slice(&param_70k);
    b_msg.extend_from_slice(&0_i16.to_be_bytes());
    c_comb.send_msg(b'B', &b_msg);
    c_comb.send_msg(b'S', &[]);
    c_comb.stream.flush().unwrap();
    let r_comb = c_comb.read_until_ready();
    assert_eq!(r_comb.errors.len(), 1, "{r_comb:?}");
    assert_eq!(r_comb.errors[0].0, "53200", "{r_comb:?}");
    assert!(c_comb.query("ROLLBACK").errors.is_empty());
    c_comb.terminate();

    // (b) Multi-connection global cap: 5 connections each hold ~96 KiB (under 128 KiB per-conn);
    //     a 6th connection trips the global 512 KiB session pool with 53200 while connections 0..5
    //     remain intact and usable.
    let stmt_96k = format!("SELECT '{}'", "m".repeat(12 * 1024));
    let parse_96k = |client: &mut PgClient, name: &str| -> PgResponse {
        let mut msg = Vec::new();
        msg.extend_from_slice(name.as_bytes());
        msg.push(0);
        msg.extend_from_slice(stmt_96k.as_bytes());
        msg.push(0);
        msg.extend_from_slice(&0_i16.to_be_bytes());
        client.send_msg(b'P', &msg);
        client.send_msg(b'S', &[]);
        client.stream.flush().unwrap();
        client.read_until_ready()
    };
    let mut conns: Vec<PgClient> = (0..5).map(|_| PgClient::connect(addr, false)).collect();
    for (idx, client) in conns.iter_mut().enumerate() {
        let r = parse_96k(client, &format!("g_{idx}"));
        assert!(r.errors.is_empty(), "holder {idx} must fit: {r:?}");
    }
    assert!(
        handle.session_memory_used_bytes() > 400 * 1024
            && handle.session_memory_used_bytes() <= 512 * 1024,
        "unexpected global session used bytes: {}",
        handle.session_memory_used_bytes()
    );

    let mut c_extra = PgClient::connect(addr, false);
    let r_oom = parse_96k(&mut c_extra, "g_overflow");
    assert_eq!(r_oom.errors.len(), 1, "{r_oom:?}");
    assert_eq!(r_oom.errors[0].0, "53200", "{r_oom:?}");

    // Existing holders remain healthy.
    for (idx, client) in conns.iter_mut().enumerate() {
        let ok = client.query("SELECT 1");
        assert!(ok.errors.is_empty(), "holder {idx} corrupted: {ok:?}");
    }

    // (c) Budget-scaled wire frame cap (> max_message_len = 512 KiB) rejects cleanly with 53200
    //     without closing or desynchronizing the connection.
    let huge_query = format!("SELECT '{}'", "z".repeat(600 * 1024));
    let r_frame = c_extra.query(&huge_query);
    assert_eq!(r_frame.errors.len(), 1, "{r_frame:?}");
    assert_eq!(r_frame.errors[0].0, "53200", "{r_frame:?}");
    let r_after = c_extra.query("SELECT 7");
    assert!(r_after.errors.is_empty(), "{r_after:?}");
    assert_eq!(r_after.rows, vec![vec![Some("7".to_owned())]]);

    // (d) Closing all holders releases 100% of session and query pool reservations.
    for client in conns {
        client.terminate();
    }
    c_extra.terminate();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while handle.session_memory_used_bytes() != 0
        || handle.database_metrics().query_memory_used_bytes != 0
    {
        assert!(
            std::time::Instant::now() < deadline,
            "leaked session={} query={}",
            handle.session_memory_used_bytes(),
            handle.database_metrics().query_memory_used_bytes
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Healthy recovery: fresh client can now prepare the 96 KiB statement.
    let mut c_fresh = PgClient::connect(addr, false);
    assert!(parse_96k(&mut c_fresh, "g_recovered").errors.is_empty());
    c_fresh.terminate();
    handle.shutdown().unwrap();

    // 2. Even when `query_memory_limit: None`, `SessionMemoryPool` auto-scales from
    //    `MemoryManager` (`32 MiB` budget -> `4 MiB` query share -> `2 MiB` global session cap,
    //    `512 KiB` per connection) so idle connections cannot bypass `MemoryManager`.
    let db_unmetered = Database::in_memory_with(DatabaseConfig {
        memory_budget: Some(32 * 1024 * 1024),
        query_memory_limit: None,
        ..Default::default()
    })
    .unwrap();
    let handle2 = Server::start(
        db_unmetered,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(handle2.session_memory_limit_bytes(), 2 * 1024 * 1024);
    let mut c_auto = PgClient::connect(handle2.local_addr(), false);
    // Single statement > 512 KiB per-conn limit fails 53200 even with query_memory_limit: None.
    let stmt_600k = format!("SELECT '{}'", "q".repeat(75 * 1024));
    let mut msg = Vec::new();
    msg.extend_from_slice(b"too_big\0");
    msg.extend_from_slice(stmt_600k.as_bytes());
    msg.push(0);
    msg.extend_from_slice(&0_i16.to_be_bytes());
    c_auto.send_msg(b'P', &msg);
    c_auto.send_msg(b'S', &[]);
    c_auto.stream.flush().unwrap();
    let r_auto = c_auto.read_until_ready();
    assert_eq!(r_auto.errors.len(), 1, "{r_auto:?}");
    assert_eq!(r_auto.errors[0].0, "53200", "{r_auto:?}");
    c_auto.terminate();
    handle2.shutdown().unwrap();
}

#[test]
fn copy_from_stdin_uses_engine_vfs_rng() {
    let run_with_seed = |seed: u64| -> String {
        let vfs = std::sync::Arc::new(rizzdb_log::SimVfs::new(seed));
        let db = Database::create_with_vfs(vfs, DatabaseConfig::default()).unwrap();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut c = PgClient::connect(handle.local_addr(), false);
        assert!(
            c.query("CREATE TABLE u (id UUID DEFAULT gen_random_uuid(), label TEXT)")
                .errors
                .is_empty()
        );
        let r = c.copy_in("COPY u (label) FROM STDIN", &[b"row1\n\\.\n"], None);
        assert!(r.errors.is_empty(), "{r:?}");
        let q = c.query("SELECT id FROM u");
        assert!(q.errors.is_empty(), "{q:?}");
        let id = q.rows[0][0].clone().expect("generated uuid");
        c.terminate();
        handle.shutdown().unwrap();
        id
    };

    // Deterministic SimVfs engines with the same seed must produce identical UUIDs via COPY,
    // proving COPY FROM STDIN wired the engine VFS RNG instead of the global fallback counter.
    let s1 = run_with_seed(99);
    let s2 = run_with_seed(99);
    assert_eq!(s1, s2);

    // Separate ephemeral in-memory servers must produce distinct UUIDs via COPY.
    let run_ephemeral = || -> String {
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
        assert!(
            c.query("CREATE TABLE u (id UUID DEFAULT gen_random_uuid(), label TEXT)")
                .errors
                .is_empty()
        );
        let r = c.copy_in("COPY u (label) FROM STDIN", &[b"row1\n\\.\n"], None);
        assert!(r.errors.is_empty(), "{r:?}");
        let q = c.query("SELECT id FROM u");
        assert!(q.errors.is_empty(), "{q:?}");
        let id = q.rows[0][0].clone().expect("generated uuid");
        c.terminate();
        handle.shutdown().unwrap();
        id
    };
    assert_ne!(run_ephemeral(), run_ephemeral());
}

#[test]
fn to_char_many_fractional_digits_over_pgwire() {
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
    let expected = format!(" 1.{}", "0".repeat(39));
    for sql in [
        "SELECT to_char(1, '9.' || repeat('9', 39))",
        "SELECT to_char(1::numeric, '9.' || repeat('9', 39))",
    ] {
        let r = c.query(sql);
        assert!(r.errors.is_empty(), "{sql}: {r:?}");
        assert_eq!(r.rows, vec![vec![Some(expected.clone())]], "{sql}");
    }
    c.terminate();
    handle.shutdown().unwrap();
}
