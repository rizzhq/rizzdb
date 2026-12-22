//! Live server parity test for every SQLSTATE named in `docs/postgresql-compatibility.md`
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

const COMPAT_DOC: &str = include_str!("../../../../docs/postgresql-compatibility.md");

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
            }
            i += 7;
        } else {
            i += 1;
        }
    }
    codes
}

struct DocTableRow {
    line_no: usize,
    capability: String,
    codes: BTreeSet<String>,
}

fn extract_doc_table_rows(doc: &str) -> Vec<DocTableRow> {
    let mut rows = Vec::new();
    for (idx, line) in doc.lines().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let Some(first_col) = trimmed.split('|').nth(1).map(str::trim) else {
            continue;
        };
        if first_col.is_empty()
            || first_col.starts_with("---")
            || first_col == "Capability"
            || first_col == "Extension"
        {
            continue;
        }
        let codes = extract_sqlstates(trimmed);
        if !codes.is_empty() {
            rows.push(DocTableRow {
                line_no: idx + 1,
                capability: first_col.to_owned(),
                codes,
            });
        }
    }
    rows
}

#[test]
fn documented_postgresql_sqlstates_match_live_server() {
    // Sections 1–6 state RizzDB's capability matrix; Section 7 contrasts PostgreSQL 19's
    // SQLSTATEs against RizzDB's (pinned by its own difference tests), so only parse the
    // capability matrix here.
    let matrix_doc = COMPAT_DOC
        .split("\n## 7. Behavioural Difference Catalogue")
        .next()
        .unwrap_or(COMPAT_DOC);
    let doc_codes = extract_sqlstates(matrix_doc);
    let table_rows = extract_doc_table_rows(matrix_doc);
    assert!(
        !doc_codes.is_empty() && !table_rows.is_empty(),
        "expected SQLSTATE codes in docs/postgresql-compatibility.md"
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

    let mut verified_codes: BTreeSet<String> = BTreeSet::new();
    let mut verified_rows: BTreeSet<(usize, String)> = BTreeSet::new();

    let mut check_row =
        |row_marker: &str, expected: &str, label: &'static str, actual: Option<String>| {
            let matches: Vec<&DocTableRow> = table_rows
                .iter()
                .filter(|row| row.capability.contains(row_marker))
                .collect();
            assert_eq!(
                matches.len(),
                1,
                "expected exactly 1 compatibility matrix row matching `{row_marker}`, found {}",
                matches.len()
            );
            assert!(
                matches[0].codes.contains(expected),
                "row `{}` (line {}) does not mention `{expected}`",
                matches[0].capability,
                matches[0].line_no
            );
            assert_eq!(
                actual.as_deref(),
                Some(expected),
                "SQLSTATE mismatch for `{expected}` on row `{row_marker}` ({label}): got {actual:?}"
            );
            verified_codes.insert(expected.to_owned());
            verified_rows.insert((matches[0].line_no, expected.to_owned()));
        };

    // Row: Async pub/sub (`LISTEN`, `UNLISTEN`, `NOTIFY`) -> `0A000`.
    check_row(
        "Async pub/sub",
        "0A000",
        "LISTEN unsupported",
        c.query_sqlstate("LISTEN ch"),
    );
    check_row(
        "Async pub/sub",
        "0A000",
        "UNLISTEN unsupported",
        c.query_sqlstate("UNLISTEN ch"),
    );
    check_row(
        "Async pub/sub",
        "0A000",
        "NOTIFY unsupported",
        c.query_sqlstate("NOTIFY ch, 'hi'"),
    );

    // Row: Core scalar types -> `22003`/`22007`/`22008`/`22P02`.
    check_row(
        "`SMALLINT`/`INT2`",
        "22003",
        "int64 out of range",
        c.query_sqlstate("SELECT '99999999999999999999'::bigint"),
    );
    check_row(
        "`SMALLINT`/`INT2`",
        "22007",
        "invalid date syntax",
        c.query_sqlstate("SELECT 'not-a-date'::date"),
    );
    check_row(
        "`SMALLINT`/`INT2`",
        "22008",
        "date field overflow",
        c.query_sqlstate("SELECT '2026-02-30'::date"),
    );
    check_row(
        "`SMALLINT`/`INT2`",
        "22P02",
        "invalid integer text input",
        c.query_sqlstate("SELECT 'abc'::int"),
    );
    check_row(
        "`SMALLINT`/`INT2`",
        "0A000",
        "non-UTC SET TIME ZONE unsupported",
        c.query_sqlstate("SET TIME ZONE 'America/New_York'"),
    );

    // Row: CREATE TABLE / ALTER TABLE ADD COLUMN NOT NULL on non-empty table -> `23502`.
    check_row(
        "`ALTER TABLE ADD/DROP/RENAME COLUMN`",
        "23502",
        "ALTER TABLE non-empty ADD COLUMN NOT NULL without DEFAULT",
        c.query_sqlstate("ALTER TABLE lock_t ADD COLUMN nn INT NOT NULL"),
    );

    // Row: Exact 128-bit DECIMAL/NUMERIC -> `22003`.
    check_row(
        "Exact 128-bit `DECIMAL(p, s)`",
        "22003",
        "decimal > 38 digits",
        c.query_sqlstate("SELECT '123456789012345678901234567890123456789'::numeric"),
    );

    // Row: SEQUENCE / SERIAL / IDENTITY -> `55000` (currval before nextval), `428C9` (GENERATED ALWAYS).
    c.exec_ok("CREATE SEQUENCE parity_seq");
    c.exec_ok(
        "CREATE TABLE parity_ident (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v TEXT)",
    );
    check_row(
        "`SEQUENCE` (`CREATE`/`ALTER`/`DROP SEQUENCE`)",
        "55000",
        "currval before nextval in session",
        c.query_sqlstate("SELECT currval('parity_seq')"),
    );
    check_row(
        "`SEQUENCE` (`CREATE`/`ALTER`/`DROP SEQUENCE`)",
        "428C9",
        "INSERT explicit value into GENERATED ALWAYS AS IDENTITY",
        c.query_sqlstate("INSERT INTO parity_ident (id, v) VALUES (1, 'x')"),
    );

    // Row: Expressions, regex & math functions -> `2201B`, `2201E`, `2201F`.
    check_row(
        "`::` casts, `CAST(...)`",
        "2201B",
        "invalid regular expression",
        c.query_sqlstate("SELECT 'a' ~ '['"),
    );
    check_row(
        "`::` casts, `CAST(...)`",
        "2201E",
        "ln(0)",
        c.query_sqlstate("SELECT ln(0)"),
    );
    check_row(
        "`::` casts, `CAST(...)`",
        "2201F",
        "sqrt(-1)",
        c.query_sqlstate("SELECT sqrt(-1)"),
    );

    // Row: ON CONFLICT DO UPDATE -> `21000`.
    check_row(
        "ON CONFLICT DO NOTHING",
        "21000",
        "ON CONFLICT DO UPDATE affecting row twice",
        c.query_sqlstate(
            "INSERT INTO upsert_t VALUES (1, 'a'), (1, 'b') ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v",
        ),
    );

    // Row: Transactional DDL inside explicit `BEGIN ... COMMIT` -> FCW conflict `40001`.
    let mut c2 = PgClient::connect(addr);
    c.exec_ok("BEGIN");
    c2.exec_ok("BEGIN");
    c.exec_ok("CREATE TABLE ddl_conflict_t (id INT PRIMARY KEY)");
    c2.exec_ok("CREATE TABLE ddl_conflict_t (id INT PRIMARY KEY)");
    c.exec_ok("COMMIT");
    check_row(
        "Transactional DDL",
        "40001",
        "concurrent CREATE TABLE FCW conflict",
        c2.query_sqlstate("COMMIT"),
    );
    let _ = c2.query_sqlstate("ROLLBACK");

    // Row: SELECT ... FOR UPDATE / FOR SHARE -> `55P03` (NOWAIT), `40001` (SI conflict), `40P01`
    // (deadlock).
    c.exec_ok("BEGIN");
    c.exec_ok("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE");
    c2.exec_ok("BEGIN");
    check_row(
        "SELECT ... FOR UPDATE",
        "55P03",
        "FOR UPDATE NOWAIT lock_not_available",
        c2.query_sqlstate("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE NOWAIT"),
    );
    let _ = c2.query_sqlstate("ROLLBACK");
    c.exec_ok("ROLLBACK");

    // Second statement in a transaction attempting FOR UPDATE after a concurrent updater commits.
    c.exec_ok("BEGIN");
    c2.exec_ok("BEGIN");
    c.exec_ok("SELECT v FROM lock_t WHERE id = 1");
    c2.exec_ok("SELECT v FROM lock_t WHERE id = 1");
    c.exec_ok("UPDATE lock_t SET v = 11 WHERE id = 1");
    c.exec_ok("COMMIT");
    let si_lock_code = c2
        .query_sqlstate("SELECT id FROM lock_t WHERE id = 1 FOR UPDATE")
        .or_else(|| c2.query_sqlstate("COMMIT"));
    check_row(
        "SELECT ... FOR UPDATE",
        "40001",
        "FOR UPDATE SI write-write conflict",
        si_lock_code,
    );
    let _ = c2.query_sqlstate("ROLLBACK");

    // Deadlock between two transactions locking rows 1 and 2 in opposite order -> `40P01`.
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
    check_row(
        "SELECT ... FOR UPDATE",
        "40P01",
        "FOR UPDATE deadlock_detected",
        deadlock_code,
    );

    // Section 6 prose SQLSTATEs: FK `23001` (RESTRICT), `23503` (NO ACTION / missing parent),
    // and `25P02` (aborted transaction block).
    let mut check_code = |expected: &str, label: &'static str, actual: Option<String>| {
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "SQLSTATE mismatch for `{expected}` ({label}): got {actual:?}"
        );
        verified_codes.insert(expected.to_owned());
    };
    check_code(
        "23001",
        "FK ON DELETE RESTRICT",
        c.query_sqlstate("DELETE FROM parent_r WHERE id = 1"),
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
    c.exec_ok("BEGIN");
    assert!(c.query_sqlstate("SELECT 1 / 0").is_some());
    check_code(
        "25P02",
        "in failed sql transaction",
        c.query_sqlstate("SELECT 1"),
    );
    c.exec_ok("ROLLBACK");

    drop(c);
    drop(c2);
    drop(handle);

    let mut missing_rows = Vec::new();
    for row in &table_rows {
        for code in &row.codes {
            if !verified_rows.contains(&(row.line_no, code.clone())) {
                missing_rows.push(format!(
                    "line {} (`{}`): `{code}`",
                    row.line_no, row.capability
                ));
            }
        }
    }
    assert!(
        missing_rows.is_empty(),
        "docs/postgresql-compatibility.md table row(s) name SQLSTATE(s) with no live server assertion:\n  {}",
        missing_rows.join("\n  ")
    );

    let missing_codes: Vec<String> = doc_codes.difference(&verified_codes).cloned().collect();
    assert!(
        missing_codes.is_empty(),
        "docs/postgresql-compatibility.md names SQLSTATE(s) with no live server assertion: {missing_codes:?}"
    );
}
