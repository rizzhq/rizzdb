//! End-to-end pgwire integration tests for SQL `PREPARE`, `EXECUTE`, `DEALLOCATE`,
//! unified Extended Query interop, and `COMMENT` command tags (`docs/internals/mvcc-and-transactions.md`).

#![allow(clippy::unwrap_used, clippy::type_complexity)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rizzdb::Database;
use rizzdb_server::{Server, ServerConfig};

struct WireMsg {
    tag: u8,
    body: Vec<u8>,
}

struct WireClient {
    stream: TcpStream,
}

impl WireClient {
    fn connect(addr: SocketAddr) -> Self {
        let tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        let mut c = Self { stream: tcp };
        c.startup();
        c
    }

    fn startup(&mut self) {
        let mut payload = Vec::new();
        payload.extend_from_slice(&196_608_i32.to_be_bytes());
        payload.extend_from_slice(b"user\0postgres\0database\0postgres\0\0");
        let len = (payload.len() + 4) as i32;
        self.stream.write_all(&len.to_be_bytes()).unwrap();
        self.stream.write_all(&payload).unwrap();
        self.stream.flush().unwrap();
        loop {
            let m = self.read_msg();
            if m.tag == b'Z' {
                break;
            }
            assert_ne!(
                m.tag,
                b'E',
                "startup error: {:?}",
                String::from_utf8_lossy(&m.body)
            );
        }
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as i32;
        let mut buf = Vec::with_capacity(5 + body.len());
        buf.push(tag);
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(body);
        self.stream.write_all(&buf).unwrap();
    }

    fn read_msg(&mut self) -> WireMsg {
        let mut hdr = [0u8; 5];
        self.stream.read_exact(&mut hdr).unwrap();
        let tag = hdr[0];
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        assert!(len >= 4);
        let mut body = vec![0u8; len - 4];
        self.stream.read_exact(&mut body).unwrap();
        WireMsg { tag, body }
    }

    fn simple(&mut self, sql: &str) -> Vec<WireMsg> {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);
        self.stream.flush().unwrap();
        let mut out = Vec::new();
        loop {
            let m = self.read_msg();
            let done = m.tag == b'Z';
            out.push(m);
            if done {
                break;
            }
        }
        out
    }

    fn exec_ok(&mut self, sql: &str) -> Vec<WireMsg> {
        let msgs = self.simple(sql);
        if let Some(err) = msgs.iter().find(|m| m.tag == b'E') {
            panic!(
                "expected Ok for `{sql}`, got ErrorResponse: {:?}",
                String::from_utf8_lossy(&err.body)
            );
        }
        msgs
    }

    fn exec_err_code(&mut self, sql: &str) -> String {
        let msgs = self.simple(sql);
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .unwrap_or_else(|| panic!("expected ErrorResponse for `{sql}`"));
        extract_sqlstate(&err.body)
    }

    fn parse_stmt(&mut self, name: &str, sql: &str, oids: &[i32]) {
        let mut body = Vec::new();
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(sql.as_bytes());
        body.push(0);
        body.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for &oid in oids {
            body.extend_from_slice(&oid.to_be_bytes());
        }
        self.send_msg(b'P', &body);
    }

    fn describe_stmt(&mut self, name: &str) {
        let mut body = vec![b'S'];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.send_msg(b'D', &body);
    }

    fn describe_portal(&mut self, name: &str) {
        let mut body = vec![b'P'];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.send_msg(b'D', &body);
    }

    fn bind_text(&mut self, portal: &str, stmt: &str, params: &[Option<&str>]) {
        let mut body = Vec::new();
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        body.extend_from_slice(stmt.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i16.to_be_bytes()); // all text param formats
        body.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for p in params {
            match p {
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(s) => {
                    body.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    body.extend_from_slice(s.as_bytes());
                }
            }
        }
        body.extend_from_slice(&0i16.to_be_bytes()); // all text result formats
        self.send_msg(b'B', &body);
    }

    fn execute_portal(&mut self, portal: &str, max_rows: i32) {
        let mut body = Vec::new();
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        body.extend_from_slice(&max_rows.to_be_bytes());
        self.send_msg(b'E', &body);
    }

    fn sync_and_read(&mut self) -> Vec<WireMsg> {
        self.send_msg(b'S', &[]);
        self.stream.flush().unwrap();
        let mut out = Vec::new();
        loop {
            let m = self.read_msg();
            let done = m.tag == b'Z';
            out.push(m);
            if done {
                break;
            }
        }
        out
    }
}

fn extract_sqlstate(body: &[u8]) -> String {
    let mut pos = 0;
    while pos < body.len() && body[pos] != 0 {
        let ftype = body[pos];
        pos += 1;
        let end = body[pos..]
            .iter()
            .position(|&b| b == 0)
            .map_or(body.len(), |off| pos + off);
        if ftype == b'C' {
            return String::from_utf8_lossy(&body[pos..end]).into_owned();
        }
        pos = (end + 1).min(body.len());
    }
    String::new()
}

fn command_tag(msgs: &[WireMsg]) -> String {
    let c = msgs
        .iter()
        .find(|m| m.tag == b'C')
        .expect("CommandComplete");
    let end = c.body.iter().position(|&b| b == 0).unwrap_or(c.body.len());
    String::from_utf8_lossy(&c.body[..end]).into_owned()
}

fn decode_text_rows(msgs: &[WireMsg]) -> Vec<Vec<Option<String>>> {
    let mut rows = Vec::new();
    for m in msgs.iter().filter(|m| m.tag == b'D') {
        let ncols = i16::from_be_bytes([m.body[0], m.body[1]]) as usize;
        let mut off = 2;
        let mut row = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            let len = i32::from_be_bytes([
                m.body[off],
                m.body[off + 1],
                m.body[off + 2],
                m.body[off + 3],
            ]);
            off += 4;
            if len < 0 {
                row.push(None);
            } else {
                let n = len as usize;
                row.push(Some(
                    String::from_utf8_lossy(&m.body[off..off + n]).into_owned(),
                ));
                off += n;
            }
        }
        rows.push(row);
    }
    rows
}

#[test]
fn pgwire_sql_prepare_execute_deallocate_and_extended_interop() {
    let db = Database::in_memory().unwrap();
    let server = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let addr = server.local_addr();
    let mut c = WireClient::connect(addr);

    c.exec_ok("CREATE TYPE mood AS ENUM ('happy', 'sad')");
    c.exec_ok("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, m mood, created DATE)");
    let cm = c.exec_ok("COMMENT ON TABLE users IS 'user directory'");
    assert_eq!(command_tag(&cm), "COMMENT");

    // 1. SQL PREPARE with explicit types (including enum & unknown) + INSERT / SELECT / UPDATE / DELETE.
    let m = c.exec_ok(
        "PREPARE ins_u (int, text, mood, unknown) AS INSERT INTO users VALUES ($1, $2, $3, $4) RETURNING id, name",
    );
    assert_eq!(command_tag(&m), "PREPARE");

    let ins1 = c.exec_ok("EXECUTE ins_u (1, 'alice', 'happy', '2026-01-15')");
    assert_eq!(
        decode_text_rows(&ins1),
        vec![vec![Some("1".into()), Some("alice".into())]]
    );
    assert_eq!(command_tag(&ins1), "INSERT 0 1");

    // Expression & NULL arguments in EXECUTE.
    let ins2 = c.exec_ok("EXECUTE ins_u (1 + 1, upper('bob'), NULL, '2026-02-20')");
    assert_eq!(
        decode_text_rows(&ins2),
        vec![vec![Some("2".into()), Some("BOB".into())]]
    );

    // 2. Case folding: unquoted folds to lowercase, quoted preserves exact case.
    c.exec_ok("PREPARE MyLookup (int) AS SELECT name, m::text FROM users WHERE id = $1");
    let res = c.exec_ok("EXECUTE MYLOOKUP (1)");
    assert_eq!(
        decode_text_rows(&res),
        vec![vec![Some("alice".into()), Some("happy".into())]]
    );
    assert_eq!(command_tag(&res), "SELECT 1");

    c.exec_ok("PREPARE \"MyCase\" AS SELECT COUNT(*) FROM users");
    assert_eq!(c.exec_err_code("EXECUTE mycase"), "26000");
    let cnt = c.exec_ok("EXECUTE \"MyCase\"");
    assert_eq!(decode_text_rows(&cnt), vec![vec![Some("2".into())]]);

    // 3. Unified namespace interop: SQL PREPARE -> Extended Describe + Bind + Execute.
    c.describe_stmt("mylookup");
    c.bind_text("", "mylookup", &[Some("1")]);
    c.execute_portal("", 0);
    let ext_msgs = c.sync_and_read();
    assert!(
        ext_msgs.iter().any(|m| m.tag == b't'),
        "expected ParameterDescription"
    );
    assert!(
        ext_msgs.iter().any(|m| m.tag == b'T'),
        "expected RowDescription"
    );
    assert_eq!(
        decode_text_rows(&ext_msgs),
        vec![vec![Some("alice".into()), Some("happy".into())]]
    );

    // Reverse interop: Extended Parse -> SQL EXECUTE -> SQL DEALLOCATE.
    c.parse_stmt(
        "ext_q",
        "SELECT id FROM users WHERE id > $1 ORDER BY id",
        &[23],
    );
    let parse_msgs = c.sync_and_read();
    assert!(parse_msgs.iter().any(|m| m.tag == b'1'));
    let via_sql = c.exec_ok("EXECUTE ext_q (0)");
    assert_eq!(
        decode_text_rows(&via_sql),
        vec![vec![Some("1".into())], vec![Some("2".into())]]
    );
    let dealloc = c.exec_ok("DEALLOCATE PREPARE ext_q");
    assert_eq!(command_tag(&dealloc), "DEALLOCATE");
    assert_eq!(c.exec_err_code("DEALLOCATE ext_q"), "26000");

    // 4. Prepared statement persists across transaction ROLLBACK (matching PostgreSQL).
    c.exec_ok("BEGIN");
    c.exec_ok("PREPARE in_tx AS SELECT 42");
    c.exec_ok("ROLLBACK");
    let after_rb = c.exec_ok("EXECUTE in_tx");
    assert_eq!(decode_text_rows(&after_rb), vec![vec![Some("42".into())]]);

    // 5. PREPARE transaction AS SELECT 1 works, while PREPARE TRANSACTION 'gid' fails 0A000.
    c.exec_ok("PREPARE transaction AS SELECT 7");
    let tx_stmt = c.exec_ok("EXECUTE transaction");
    assert_eq!(decode_text_rows(&tx_stmt), vec![vec![Some("7".into())]]);
    assert_eq!(c.exec_err_code("PREPARE TRANSACTION 'gid_1'"), "0A000");

    // 6. DDL result-shape invalidation fails 0A000.
    c.exec_ok("PREPARE star_u AS SELECT * FROM users ORDER BY id");
    c.exec_ok("ALTER TABLE users ADD COLUMN extra INT");
    assert_eq!(c.exec_err_code("EXECUTE star_u"), "0A000");

    // 7. Error SQLSTATE matrix matching PostgreSQL 19.
    assert_eq!(c.exec_err_code("PREPARE in_tx AS SELECT 1"), "42P05");
    assert_eq!(
        c.exec_err_code("PREPARE bad_ddl AS CREATE TABLE x (id INT)"),
        "42601"
    );
    assert_eq!(c.exec_err_code("EXECUTE nope"), "26000");
    assert_eq!(c.exec_err_code("EXECUTE mylookup (1, 2)"), "42601");
    assert_eq!(c.exec_err_code("EXECUTE mylookup (col_x)"), "42703");
    assert_eq!(c.exec_err_code("EXECUTE mylookup (count(*))"), "42803");
    assert_eq!(c.exec_err_code("EXECUTE mylookup ((SELECT 1))"), "0A000");
    assert_eq!(c.exec_err_code("EXECUTE mylookup ($1)"), "42601");
    assert_eq!(c.exec_err_code("EXECUTE mylookup (DEFAULT)"), "42601");
    assert_eq!(c.exec_err_code("DEALLOCATE \"\""), "42601");

    // 8. Extended Bind on nonexistent statement returns 26000.
    c.bind_text("", "no_such_stmt", &[]);
    let bind_msgs = c.sync_and_read();
    let bind_err = bind_msgs
        .iter()
        .find(|m| m.tag == b'E')
        .expect("ErrorResponse");
    assert_eq!(extract_sqlstate(&bind_err.body), "26000");

    // 9. DEALLOCATE ALL clears every statement.
    let dealloc_all = c.exec_ok("DEALLOCATE ALL");
    assert_eq!(command_tag(&dealloc_all), "DEALLOCATE ALL");
    assert_eq!(c.exec_err_code("EXECUTE in_tx"), "26000");

    drop(c);
    server.shutdown().unwrap();
}

#[test]
fn pgwire_cyclic_execute_describe_and_control_targets() {
    let db = Database::in_memory().unwrap();
    let server = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let addr = server.local_addr();
    let mut c = WireClient::connect(addr);

    // 1-cycle: Parse("self_loop", "EXECUTE self_loop") + Describe('S', "self_loop") -> NoData.
    c.parse_stmt("self_loop", "EXECUTE self_loop", &[]);
    c.describe_stmt("self_loop");
    let msgs1 = c.sync_and_read();
    assert!(!msgs1.iter().any(|m| m.tag == b'E'), "unexpected error");
    assert!(msgs1.iter().any(|m| m.tag == b'n'), "expected NoData");

    // 2-cycle: Parse("cyc_a", "EXECUTE cyc_b"), Parse("cyc_b", "EXECUTE cyc_a") + Describe('S').
    c.parse_stmt("cyc_a", "EXECUTE cyc_b", &[]);
    c.parse_stmt("cyc_b", "EXECUTE cyc_a", &[]);
    c.describe_stmt("cyc_a");
    let msgs2 = c.sync_and_read();
    assert!(!msgs2.iter().any(|m| m.tag == b'E'), "unexpected error");
    assert!(msgs2.iter().any(|m| m.tag == b'n'), "expected NoData");

    // Bind + Describe('P') on cyclic EXECUTE -> NoData, no stack overflow.
    c.parse_stmt("bind_loop", "EXECUTE bind_loop", &[]);
    c.bind_text("", "bind_loop", &[]);
    c.describe_portal("");
    let msgs3 = c.sync_and_read();
    assert!(!msgs3.iter().any(|m| m.tag == b'E'), "unexpected error");
    assert!(msgs3.iter().any(|m| m.tag == b'n'), "expected NoData");

    // Executing cyclic EXECUTE returns clean 0A000 and keeps server alive.
    assert_eq!(c.exec_err_code("EXECUTE self_loop"), "0A000");
    let alive = c.exec_ok("SELECT 1");
    assert_eq!(decode_text_rows(&alive), vec![vec![Some("1".into())]]);

    // Extended Parse of control command (SHOW) executed via SQL EXECUTE succeeds (not 26000).
    c.parse_stmt("c_show", "SHOW TimeZone", &[]);
    let p_show = c.sync_and_read();
    assert!(p_show.iter().any(|m| m.tag == b'1'));
    let show_res = c.exec_ok("EXECUTE c_show");
    assert_eq!(decode_text_rows(&show_res), vec![vec![Some("UTC".into())]]);
    assert_eq!(c.exec_err_code("EXECUTE c_show (1)"), "42601");

    drop(c);
    server.shutdown().unwrap();
}

#[test]
fn pgwire_prepare_numeric_scale_enum_to_text_and_memory_budget() {
    let db = Database::in_memory().unwrap();
    let server = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let addr = server.local_addr();
    let mut c = WireClient::connect(addr);

    // 1. NUMERIC, NUMERIC(p, s), NUMERIC[] preserve natural scale without 0A000.
    c.exec_ok("PREPARE p_num (numeric) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num (1.2345678)")),
        vec![vec![Some("1.2345678".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num ('1.2345678')")),
        vec![vec![Some("1.2345678".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num (1.5)")),
        vec![vec![Some("1.5".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num (NULL)")),
        vec![vec![None]]
    );

    c.exec_ok("PREPARE p_num_ps (numeric(10, 2)) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_ps (1.25)")),
        vec![vec![Some("1.25".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_ps (NULL)")),
        vec![vec![None]]
    );

    c.exec_ok("PREPARE p_num_arr (numeric[]) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_arr ('{1.5,2.5}')")),
        vec![vec![Some("{1.5,2.5}".into())]]
    );

    c.exec_ok("PREPARE p_num_add (numeric) AS SELECT $1 + 1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_add (1.2345678)")),
        vec![vec![Some("2.2345678".into())]]
    );

    c.exec_ok("PREPARE p_num_txt (numeric) AS SELECT $1::text");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_txt (1.2345678)")),
        vec![vec![Some("1.2345678".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_txt ('1.2345678')")),
        vec![vec![Some("1.2345678".into())]]
    );

    // 2. Enum -> Text parameter in EXECUTE converts to label (never internal enum(...)).
    c.exec_ok("CREATE TYPE mood_t AS ENUM ('happy', 'sad')");
    c.exec_ok("CREATE TABLE txt_t (id INT PRIMARY KEY, v TEXT)");
    c.exec_ok("PREPARE p_txt (text) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_txt ('happy'::mood_t)")),
        vec![vec![Some("happy".into())]]
    );
    c.exec_ok("PREPARE p_ins_txt (int, text) AS INSERT INTO txt_t VALUES ($1, $2) RETURNING id, v");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_ins_txt (1, 'happy'::mood_t)")),
        vec![vec![Some("1".into()), Some("happy".into())]]
    );

    // 3. > 16 KiB PREPARE body succeeds within budget, over-budget fails 53200, and DEALLOCATE reclaims.
    let pad = "a".repeat(20 * 1024);
    let big_prepare = format!("PREPARE big_ok AS SELECT length('{pad}')");
    c.exec_ok(&big_prepare);
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE big_ok")),
        vec![vec![Some((20 * 1024).to_string())]]
    );
    c.exec_ok("DEALLOCATE ALL");

    // Fill past MAX_PREPARED_BYTES_PER_CONN using 64 KiB bodies (each ~512 KiB approx).
    let chunk = "b".repeat(64 * 1024);
    let mut hit_53200 = false;
    for i in 0..16 {
        let sql = format!("PREPARE fill_{i} AS SELECT {i}, length('{chunk}')");
        let msgs = c.simple(&sql);
        if let Some(err) = msgs.iter().find(|m| m.tag == b'E') {
            assert_eq!(extract_sqlstate(&err.body), "53200");
            hit_53200 = true;
            break;
        }
    }
    assert!(hit_53200, "expected 53200 when exceeding prepared byte cap");
    c.exec_ok("DEALLOCATE ALL");
    c.exec_ok(&format!(
        "PREPARE after_reclaim AS SELECT 99, length('{chunk}')"
    ));
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE after_reclaim")),
        vec![vec![Some("99".into()), Some((64 * 1024).to_string())]]
    );

    drop(c);
    server.shutdown().unwrap();
}

#[test]
fn pgwire_execute_untyped_text_params_and_float_array_numeric_precision() {
    let db = Database::in_memory().unwrap();
    let server = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let addr = server.local_addr();
    let mut c = WireClient::connect(addr);

    // 1. SQL EXECUTE untyped string parameters: PG booleans, trimmed ints + 22003, PG timestamps.
    c.exec_ok("PREPARE pb (bool) AS SELECT $1");
    for (lit, want) in [
        ("'t'", "t"),
        ("'f'", "f"),
        ("'TRUE'", "t"),
        ("'yes'", "t"),
        ("'no'", "f"),
        ("'on'", "t"),
        ("'off'", "f"),
        ("'1'", "t"),
        ("'0'", "f"),
        ("'  true  '", "t"),
        ("'tru'", "t"),
        ("'fals'", "f"),
    ] {
        assert_eq!(
            decode_text_rows(&c.exec_ok(&format!("EXECUTE pb ({lit})"))),
            vec![vec![Some(want.to_owned())]],
            "EXECUTE pb ({lit})"
        );
    }
    assert_eq!(c.exec_err_code("EXECUTE pb ('o')"), "22P02");

    c.exec_ok("PREPARE pi2 (smallint) AS SELECT $1");
    c.exec_ok("PREPARE pi4 (int) AS SELECT $1");
    c.exec_ok("PREPARE pi8 (bigint) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE pi2 ('  42  ')")),
        vec![vec![Some("42".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE pi4 ('  42  ')")),
        vec![vec![Some("42".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE pi8 ('  42  ')")),
        vec![vec![Some("42".into())]]
    );
    assert_eq!(c.exec_err_code("EXECUTE pi2 ('99999')"), "22003");
    assert_eq!(c.exec_err_code("EXECUTE pi4 ('3000000000')"), "22003");

    c.exec_ok("PREPARE pts (timestamp) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE pts ('2025-07-04')")),
        vec![vec![Some("2025-07-04 00:00:00".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE pts ('  2025-07-04 12:30:00  ')")),
        vec![vec![Some("2025-07-04 12:30:00".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE pts ('2025-07-04 12:30:00+02')")),
        vec![vec![Some("2025-07-04 12:30:00".into())]]
    );

    // Extended Query Bind parity for trimmed int4, overflow 22003, trimmed bool, and date-only timestamp.
    c.parse_stmt("ext_i4", "SELECT $1::int4", &[23]);
    c.bind_text("", "ext_i4", &[Some("  42  ")]);
    c.execute_portal("", 0);
    let msgs = c.sync_and_read();
    assert_eq!(decode_text_rows(&msgs), vec![vec![Some("42".into())]]);

    c.bind_text("", "ext_i4", &[Some("3000000000")]);
    c.execute_portal("", 0);
    let msgs = c.sync_and_read();
    let err = msgs.iter().find(|m| m.tag == b'E').expect("overflow error");
    assert_eq!(extract_sqlstate(&err.body), "22003");

    c.parse_stmt("ext_b", "SELECT $1::bool", &[16]);
    c.bind_text("", "ext_b", &[Some("  true  ")]);
    c.execute_portal("", 0);
    let msgs = c.sync_and_read();
    assert_eq!(decode_text_rows(&msgs), vec![vec![Some("t".into())]]);

    c.parse_stmt("ext_ts", "SELECT $1::timestamp", &[1114]);
    c.bind_text("", "ext_ts", &[Some("2025-07-04")]);
    c.execute_portal("", 0);
    let msgs = c.sync_and_read();
    assert_eq!(
        decode_text_rows(&msgs),
        vec![vec![Some("2025-07-04 00:00:00".into())]]
    );

    // 2. Float4/Float8 -> Numeric and Int[]/Float[] -> Numeric[] preserve natural precision;
    //    non-numeric scalars/arrays reject with 42804.
    c.exec_ok("PREPARE p_num (numeric) AS SELECT $1");
    for (expr, want) in [
        ("0.0000001::float8", "0.0000001"),
        ("0.0000001::real", "0.0000001"),
        ("1.2345678::float8", "1.2345678"),
        ("1.5::float8", "1.5"),
        ("1.5::real", "1.5"),
        ("1e15::float8", "1000000000000000"),
    ] {
        assert_eq!(
            decode_text_rows(&c.exec_ok(&format!("EXECUTE p_num ({expr})"))),
            vec![vec![Some(want.to_owned())]],
            "EXECUTE p_num ({expr})"
        );
    }
    assert_eq!(c.exec_err_code("EXECUTE p_num ('NaN'::float8)"), "22P02");
    assert_eq!(c.exec_err_code("EXECUTE p_num ('1.23'::text)"), "42804");

    c.exec_ok("PREPARE p_num_arr (numeric[]) AS SELECT $1");
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_arr (ARRAY[1, 2])")),
        vec![vec![Some("{1,2}".into())]]
    );
    assert_eq!(
        decode_text_rows(
            &c.exec_ok("EXECUTE p_num_arr (ARRAY[1.2345678::float8, 0.0000001::float8])")
        ),
        vec![vec![Some("{1.2345678,0.0000001}".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_arr (ARRAY[]::int[])")),
        vec![vec![Some("{}".into())]]
    );
    assert_eq!(
        decode_text_rows(&c.exec_ok("EXECUTE p_num_arr ('{1.2345678, 2.5}')")),
        vec![vec![Some("{1.2345678,2.5}".into())]]
    );
    assert_eq!(
        c.exec_err_code("EXECUTE p_num_arr (ARRAY[]::bool[])"),
        "42804"
    );
    assert_eq!(
        c.exec_err_code("EXECUTE p_num_arr (ARRAY[NULL]::bool[])"),
        "42804"
    );
    assert_eq!(
        c.exec_err_code("EXECUTE p_num_arr (ARRAY['1.23']::text[])"),
        "42804"
    );

    drop(c);
    server.shutdown().unwrap();
}
