//! Live server parity test for every SQLSTATE named in `docs/user/reference/postgresql-compatibility.md`
//! (`ADR-0058`). Parses every backticked 5-character PostgreSQL SQLSTATE code from both table rows
//! and prose in the compatibility matrix and verifies each one against a live `rizzdb-server` over
//! `pgwire`, failing if any row adds an untested SQLSTATE or if the server returns a different
//! code.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use rizzdb::Database;
use rizzdb_server::{Server, ServerConfig};

const COMPAT_DOC: &str =
    include_str!("../../../../docs/user/reference/postgresql-compatibility.md");

struct PgClient {
    stream: TcpStream,
}

impl PgClient {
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
        payload.extend_from_slice(&196_608u32.to_be_bytes());
        payload.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
        let len = (payload.len() as u32 + 4).to_be_bytes();
        self.stream.write_all(&len).unwrap();
        self.stream.write_all(&payload).unwrap();
        self.stream.flush().unwrap();
        loop {
            let (tag, _) = self.read_msg();
            if tag == b'Z' {
                break;
            }
        }
    }

    fn read_msg(&mut self) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        self.stream.read_exact(&mut hdr).expect("read header");
        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        self.stream.read_exact(&mut body).expect("read body");
        (hdr[0], body)
    }

    fn query_sqlstate(&mut self, sql: &str) -> Option<String> {
        let mut buf = Vec::with_capacity(sql.len() + 6);
        buf.push(b'Q');
        buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
        buf.extend_from_slice(sql.as_bytes());
        buf.push(0);
        self.stream.write_all(&buf).unwrap();
        self.stream.flush().unwrap();

        let mut error_code = None;
        loop {
            let (tag, body) = self.read_msg();
            match tag {
                b'E' => {
                    let mut pos = 0;
                    while pos < body.len() && body[pos] != 0 {
                        let ftype = body[pos];
                        pos += 1;
                        let end = body[pos..]
                            .iter()
                            .position(|&b| b == 0)
                            .map_or(body.len(), |off| pos + off);
                        if ftype == b'C' {
                            error_code =
                                Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = (end + 1).min(body.len());
                    }
                }
                b'Z' => return error_code,
                _ => {}
            }
        }
    }

    fn exec_ok(&mut self, sql: &str) {
        let code = self.query_sqlstate(sql);
        assert_eq!(code, None, "expected Ok for `{sql}`, got SQLSTATE {code:?}");
    }

    fn send_msg(&mut self, tag: u8, payload: &[u8]) {
        let mut buf = Vec::with_capacity(payload.len() + 5);
        buf.push(tag);
        buf.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
        buf.extend_from_slice(payload);
        self.stream.write_all(&buf).unwrap();
    }

    fn sync_sqlstate(&mut self) -> Option<String> {
        self.send_msg(b'S', &[]);
        self.stream.flush().unwrap();
        let mut error_code = None;
        loop {
            let (tag, body) = self.read_msg();
            match tag {
                b'E' => {
                    let mut pos = 0;
                    while pos < body.len() && body[pos] != 0 {
                        let ftype = body[pos];
                        pos += 1;
                        let end = body[pos..]
                            .iter()
                            .position(|&b| b == 0)
                            .map_or(body.len(), |off| pos + off);
                        if ftype == b'C' {
                            error_code =
                                Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = (end + 1).min(body.len());
                    }
                }
                b'Z' => return error_code,
                _ => {}
            }
        }
    }

    fn parse_sqlstate(&mut self, stmt_name: &str, sql: &str) -> Option<String> {
        let mut payload = Vec::new();
        payload.extend_from_slice(stmt_name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(sql.as_bytes());
        payload.push(0);
        payload.extend_from_slice(&0u16.to_be_bytes());
        self.send_msg(b'P', &payload);
        self.sync_sqlstate()
    }

    fn bind_extra_param_sqlstate(&mut self, stmt_name: &str) -> Option<String> {
        let mut payload = Vec::new();
        payload.push(0); // unnamed portal
        payload.extend_from_slice(stmt_name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(&0u16.to_be_bytes()); // 0 param formats
        payload.extend_from_slice(&1u16.to_be_bytes()); // 1 param for 0-param stmt
        payload.extend_from_slice(&(-1i32).to_be_bytes()); // NULL value
        payload.extend_from_slice(&0u16.to_be_bytes()); // 0 result formats
        self.send_msg(b'B', &payload);
        self.sync_sqlstate()
    }
}

/// Extracts every backticked 5-character PostgreSQL SQLSTATE code (`0-9` class followed by 4
/// uppercase ASCII alphanumeric characters, e.g. `` `0A000` ``, `` `22P02` ``, `` `55P03` ``) from
/// `text`.
fn extract_sqlstates(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut codes = BTreeSet::new();
    let mut i = 0;
    while i + 6 < bytes.len() {
        if bytes[i] == b'`' && bytes[i + 6] == b'`' {
            let cand = &bytes[i + 1..i + 6];
            if cand[0].is_ascii_digit()
                && cand
                    .iter()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
                && cand.iter().filter(|b| b.is_ascii_digit()).count() >= 3
            {
                codes.insert(std::str::from_utf8(cand).unwrap().to_owned());
                i += 7;
                continue;
            }
        }
        i += 1;
    }
    codes
}

#[test]
fn extract_sqlstates_handles_backtick_ending_table_rows() {
    let sample = "| `25P02` | commands ignored until `ROLLBACK` |\n| `26000` | unknown stmt |\n";
    let codes = extract_sqlstates(sample);
    assert!(codes.contains("25P02"), "got {codes:?}");
    assert!(codes.contains("26000"), "got {codes:?}");
}

#[test]
fn documented_postgresql_sqlstates_match_live_server() {
    let doc_codes = extract_sqlstates(COMPAT_DOC);
    assert!(
        !doc_codes.is_empty(),
        "expected SQLSTATE codes in docs/user/reference/postgresql-compatibility.md"
    );

    let db = Database::in_memory().expect("in_memory");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .expect("start server");
    let addr = handle.local_addr();

    let mut c = PgClient::connect(addr);
    c.exec_ok("CREATE TABLE upsert_t (id INT PRIMARY KEY, v TEXT)");
    c.exec_ok("CREATE TABLE parent_r (id INT PRIMARY KEY)");
    c.exec_ok(
        "CREATE TABLE child_r (id INT PRIMARY KEY, pid INT REFERENCES parent_r(id) ON DELETE RESTRICT)",
    );
    c.exec_ok("INSERT INTO parent_r VALUES (1)");
    c.exec_ok("INSERT INTO child_r VALUES (1, 1)");
    c.exec_ok("CREATE TABLE parent_n (id INT PRIMARY KEY)");
    c.exec_ok(
        "CREATE TABLE child_n (id INT PRIMARY KEY, pid INT REFERENCES parent_n(id) ON DELETE NO ACTION)",
    );
    c.exec_ok("INSERT INTO parent_n VALUES (1)");
    c.exec_ok("INSERT INTO child_n VALUES (1, 1)");
    c.exec_ok("CREATE TABLE lock_t (id INT PRIMARY KEY, v INT)");
    c.exec_ok("INSERT INTO lock_t VALUES (1, 10), (2, 20)");
    c.exec_ok("CREATE SEQUENCE parity_seq");
    c.exec_ok(
        "CREATE TABLE parity_ident (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v TEXT)",
    );

    let mut verified_codes: BTreeSet<String> = BTreeSet::new();
    let mut check_code = |expected: &str, label: &'static str, actual: Option<String>| {
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "SQLSTATE mismatch for `{expected}` ({label}): got {actual:?}"
        );
        verified_codes.insert(expected.to_owned());
    };

    // Extended wire protocol: `08P01` and `42P05`.
    assert_eq!(c.parse_sqlstate("dup_stmt", "SELECT 1"), None);
    check_code(
        "42P05",
        "duplicate prepared statement name",
        c.parse_sqlstate("dup_stmt", "SELECT 2"),
    );
    check_code(
        "08P01",
        "extra Bind parameter count",
        c.bind_extra_param_sqlstate("dup_stmt"),
    );

    // Unsupported features: `0A000`.
    check_code("0A000", "LISTEN unsupported", c.query_sqlstate("LISTEN ch"));
    check_code(
        "0A000",
        "UNLISTEN unsupported",
        c.query_sqlstate("UNLISTEN ch"),
    );
    check_code(
        "0A000",
        "NOTIFY unsupported",
        c.query_sqlstate("NOTIFY ch, 'hi'"),
    );

    // Data & expression errors: `21000`, `22003`, `22007`, `22008`, `2201B`, `2201E`, `2201F`,
    // `22023`, `22P02`.
    check_code(
        "21000",
        "ON CONFLICT DO UPDATE affecting row twice",
        c.query_sqlstate(
            "INSERT INTO upsert_t VALUES (1, 'a'), (1, 'b') ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v",
        ),
    );
    check_code(
        "22003",
        "int64 out of range",
        c.query_sqlstate("SELECT '99999999999999999999'::bigint"),
    );
    check_code(
        "22003",
        "decimal > 38 digits",
        c.query_sqlstate("SELECT '123456789012345678901234567890123456789'::numeric"),
    );
    check_code(
        "22007",
        "invalid date syntax",
        c.query_sqlstate("SELECT 'not-a-date'::date"),
    );
    check_code(
        "22008",
        "date field overflow",
        c.query_sqlstate("SELECT '2026-02-30'::date"),
    );
    check_code(
        "2201B",
        "invalid regular expression",
        c.query_sqlstate("SELECT 'a' ~ '['"),
    );
    check_code("2201E", "ln(0)", c.query_sqlstate("SELECT ln(0)"));
    check_code("2201F", "sqrt(-1)", c.query_sqlstate("SELECT sqrt(-1)"));
    check_code(
        "2201W",
        "negative FETCH/LIMIT row count",
        c.query_sqlstate("SELECT 1 FETCH FIRST -1 ROWS ONLY"),
    );
    check_code(
        "2201X",
        "negative OFFSET row count",
        c.query_sqlstate("SELECT 1 OFFSET -1 ROWS"),
    );
    check_code(
        "26000",
        "unknown prepared statement name",
        c.query_sqlstate("EXECUTE nonexistent_parity_stmt"),
    );
    check_code(
        "22023",
        "generate_series step 0",
        c.query_sqlstate("SELECT * FROM generate_series(1, 5, 0)"),
    );
    check_code(
        "22023",
        "unrecognized TimeZone",
        c.query_sqlstate("SET TIME ZONE 'Not/A_Real_Zone'"),
    );
    check_code(
        "22P02",
        "invalid integer text input",
        c.query_sqlstate("SELECT 'abc'::int"),
    );

    // Constraint & syntax/binder errors: `23001`, `23502`, `23503`, `42601`, `42702`, `42704`,
    // `42712`, `42803`, `42804`, `42883`, `428C9`, `42P01`, `42P10`, `55000`.
    check_code(
        "23001",
        "FK ON DELETE RESTRICT",
        c.query_sqlstate("DELETE FROM parent_r WHERE id = 1"),
    );
    check_code(
        "23502",
        "ALTER TABLE non-empty ADD COLUMN NOT NULL without DEFAULT",
        c.query_sqlstate("ALTER TABLE lock_t ADD COLUMN nn INT NOT NULL"),
    );
    check_code(
        "23503",
        "FK missing parent",
        c.query_sqlstate("INSERT INTO child_n VALUES (2, 999)"),
    );
    check_code(
        "23503",
        "FK ON DELETE NO ACTION",
        c.query_sqlstate("DELETE FROM parent_n WHERE id = 1"),
    );
    check_code("42601", "syntax error", c.query_sqlstate("SELECT 1 FROM ("));
    check_code(
        "42702",
        "ambiguous column reference",
        c.query_sqlstate("SELECT id FROM lock_t a JOIN lock_t b ON a.id = b.id"),
    );
    check_code(
        "42704",
        "unrecognized configuration parameter",
        c.query_sqlstate("SHOW no_such_guc"),
    );
    check_code(
        "42712",
        "duplicate table alias",
        c.query_sqlstate("SELECT * FROM lock_t a, lock_t a"),
    );
    check_code(
        "42803",
        "ungrouped column in SELECT",
        c.query_sqlstate("SELECT v FROM lock_t GROUP BY id"),
    );
    check_code(
        "42804",
        "datatype mismatch on fractional LIMIT",
        c.query_sqlstate("SELECT id FROM lock_t LIMIT 1.5"),
    );
    check_code(
        "42883",
        "undefined operator int = text",
        c.query_sqlstate("SELECT 1 = 'a'::text"),
    );
    check_code(
        "428C9",
        "INSERT explicit value into GENERATED ALWAYS AS IDENTITY",
        c.query_sqlstate("INSERT INTO parity_ident (id, v) VALUES (1, 'x')"),
    );
    check_code(
        "42P01",
        "undefined table",
        c.query_sqlstate("SELECT * FROM no_such_table"),
    );
    check_code(
        "42P10",
        "out-of-range GROUP BY ordinal",
        c.query_sqlstate("SELECT id FROM lock_t GROUP BY 5"),
    );
    check_code(
        "55000",
        "currval before nextval in session",
        c.query_sqlstate("SELECT currval('parity_seq')"),
    );

    // Aborted transaction block: `25P02`.
    c.exec_ok("BEGIN");
    assert!(c.query_sqlstate("SELECT 1 / 0").is_some());
    check_code(
        "25P02",
        "in failed sql transaction",
        c.query_sqlstate("SELECT 1"),
    );
    c.exec_ok("ROLLBACK");

    // Transactional DDL FCW conflict: `40001`.
    let mut c2 = PgClient::connect(addr);
    c.exec_ok("BEGIN");
    c2.exec_ok("BEGIN");
    c.exec_ok("CREATE TABLE ddl_conflict_t (id INT PRIMARY KEY)");
    c2.exec_ok("CREATE TABLE ddl_conflict_t (id INT PRIMARY KEY)");
    c.exec_ok("COMMIT");
    check_code(
        "40001",
        "concurrent CREATE TABLE FCW conflict",
        c2.query_sqlstate("COMMIT"),
    );
    let _ = c2.query_sqlstate("ROLLBACK");

    // Row locks: `55P03` (NOWAIT), `40001` (SI conflict), `40P01` (deadlock).
    c.exec_ok("BEGIN");
    c.exec_ok("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE");
    c2.exec_ok("BEGIN");
    check_code(
        "55P03",
        "FOR UPDATE NOWAIT lock_not_available",
        c2.query_sqlstate("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE NOWAIT"),
    );
    let _ = c2.query_sqlstate("ROLLBACK");
    c.exec_ok("ROLLBACK");

    c.exec_ok("BEGIN");
    c2.exec_ok("BEGIN");
    c.exec_ok("SELECT v FROM lock_t WHERE id = 1");
    c2.exec_ok("SELECT v FROM lock_t WHERE id = 1");
    c.exec_ok("UPDATE lock_t SET v = 11 WHERE id = 1");
    c.exec_ok("COMMIT");
    let si_lock_code = c2
        .query_sqlstate("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE")
        .or_else(|| c2.query_sqlstate("COMMIT"));
    check_code("40001", "FOR UPDATE SI write-write conflict", si_lock_code);
    let _ = c2.query_sqlstate("ROLLBACK");

    let barrier = Arc::new(Barrier::new(2));
    let b2 = Arc::clone(&barrier);
    let t2 = thread::spawn(move || {
        let mut s = PgClient::connect(addr);
        s.exec_ok("BEGIN");
        s.exec_ok("SELECT id FROM lock_t WHERE id = 2 FOR UPDATE");
        b2.wait();
        let res = s.query_sqlstate("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE");
        let _ = s.query_sqlstate("ROLLBACK");
        res
    });
    c.exec_ok("BEGIN");
    c.exec_ok("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE");
    barrier.wait();
    let r1 = c.query_sqlstate("SELECT id FROM lock_t WHERE id = 2 FOR UPDATE");
    let _ = c.query_sqlstate("ROLLBACK");
    let r2 = t2.join().unwrap();
    let deadlock_code = [r1, r2].into_iter().flatten().find(|code| code == "40P01");
    check_code("40P01", "FOR UPDATE deadlock_detected", deadlock_code);

    // Query/COPY cancellation: `57014` (deterministic CopyFail, independent of host speed).
    c.send_msg(b'Q', b"COPY lock_t (id, v) FROM STDIN\0");
    c.stream.flush().unwrap();
    loop {
        let (tag, _) = c.read_msg();
        if tag == b'G' {
            break;
        }
    }
    c.send_msg(b'f', b"client canceled\0");
    c.stream.flush().unwrap();
    let mut copy_cancel_code = None;
    loop {
        let (tag, body) = c.read_msg();
        if tag == b'E' {
            let mut pos = 0;
            while pos < body.len() && body[pos] != 0 {
                let ftype = body[pos];
                pos += 1;
                let end = body[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .map_or(body.len(), |off| pos + off);
                if ftype == b'C' {
                    copy_cancel_code = Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                }
                pos = (end + 1).min(body.len());
            }
        } else if tag == b'Z' {
            break;
        }
    }
    check_code("57014", "COPY CopyFail query canceled", copy_cancel_code);

    // Read-only SQL transaction: `25006`.
    assert_eq!(c.query_sqlstate("BEGIN READ ONLY"), None);
    let ro_code = c.query_sqlstate("INSERT INTO lock_t VALUES (999, 1)");
    check_code("25006", "INSERT inside BEGIN READ ONLY", ro_code);
    assert_eq!(c.query_sqlstate("ROLLBACK"), None);

    // Everyday & MS-0052 deterministic SQLSTATEs: 22012, 23505, 23514, 2BP01, 42703, 42P17.
    check_code("22012", "SELECT 1 / 0", c.query_sqlstate("SELECT 1 / 0"));
    check_code(
        "23505",
        "duplicate PK INSERT",
        c.query_sqlstate("INSERT INTO lock_t VALUES (1, 99)"),
    );
    c.exec_ok("CREATE TABLE parity_chk (id INT PRIMARY KEY, n INT CHECK (n > 0))");
    check_code(
        "23514",
        "CHECK constraint violation",
        c.query_sqlstate("INSERT INTO parity_chk VALUES (1, -1)"),
    );
    c.exec_ok("CREATE VIEW parity_dep_v AS SELECT id FROM parity_chk");
    check_code(
        "2BP01",
        "DROP TABLE RESTRICT with dependent view",
        c.query_sqlstate("DROP TABLE parity_chk RESTRICT"),
    );
    check_code(
        "42703",
        "undefined column",
        c.query_sqlstate("SELECT no_such_col FROM lock_t"),
    );
    check_code(
        "42P17",
        "non-immutable index expression",
        c.query_sqlstate("CREATE INDEX idx_bad_vol ON lock_t ((now()))"),
    );

    drop(c);
    drop(c2);
    drop(handle);

    let missing_codes: Vec<String> = doc_codes.difference(&verified_codes).cloned().collect();
    assert!(
        missing_codes.is_empty(),
        "docs/user/reference/postgresql-compatibility.md names SQLSTATE(s) with no live server assertion: {missing_codes:?}"
    );
    let undocumented_codes: Vec<String> = verified_codes.difference(&doc_codes).cloned().collect();
    assert!(
        undocumented_codes.is_empty(),
        "sqlstate_doc_parity verifies SQLSTATE(s) missing from docs/user/reference/postgresql-compatibility.md: {undocumented_codes:?}"
    );
}
