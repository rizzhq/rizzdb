//! Live `pgwire` pinning tests for every intentional (`keep`) PostgreSQL behavioural difference
//! and dialect contract catalogued in `docs/user/reference/postgresql-compatibility.md` (`ADR-0005`, `docs/internals/sql-and-types.md`,
//! `docs/internals/sql-and-types.md`, `ADR-0058`, `ADR-0062`, `ADR-0082`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rizzdb::Database;
use rizzdb_server::{Server, ServerConfig};

struct PgClient {
    stream: TcpStream,
}

#[derive(Debug)]
struct QueryResult {
    /// `(column_name, type_oid)` from `RowDescription`.
    cols: Vec<(String, i32)>,
    /// Decoded UTF-8 text cells (`None` for SQL `NULL`).
    rows: Vec<Vec<Option<String>>>,
    /// PostgreSQL 5-character `SQLSTATE` if the query errored.
    sqlstate: Option<String>,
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

    fn query(&mut self, sql: &str) -> QueryResult {
        let mut buf = Vec::with_capacity(sql.len() + 6);
        buf.push(b'Q');
        buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
        buf.extend_from_slice(sql.as_bytes());
        buf.push(0);
        self.stream.write_all(&buf).unwrap();
        self.stream.flush().unwrap();

        let mut cols = Vec::new();
        let mut rows = Vec::new();
        let mut sqlstate = None;
        loop {
            let (tag, body) = self.read_msg();
            match tag {
                b'T' => {
                    let ncols = u16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut pos = 2;
                    for _ in 0..ncols {
                        let nul = body[pos..].iter().position(|&b| b == 0).unwrap();
                        let name = String::from_utf8_lossy(&body[pos..pos + nul]).into_owned();
                        pos += nul + 1;
                        // Skip table_oid (4) + col_attr (2).
                        pos += 6;
                        let type_oid = i32::from_be_bytes([
                            body[pos],
                            body[pos + 1],
                            body[pos + 2],
                            body[pos + 3],
                        ]);
                        // Skip type_oid (4) + type_len (2) + type_mod (4) + fmt (2).
                        pos += 12;
                        cols.push((name, type_oid));
                    }
                }
                b'D' => {
                    let ncols = u16::from_be_bytes([body[0], body[1]]) as usize;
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
                            row.push(None);
                        } else {
                            let n = flen as usize;
                            row.push(Some(
                                String::from_utf8_lossy(&body[pos..pos + n]).into_owned(),
                            ));
                            pos += n;
                        }
                    }
                    rows.push(row);
                }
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
                            sqlstate = Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = (end + 1).min(body.len());
                    }
                }
                b'Z' => {
                    return QueryResult {
                        cols,
                        rows,
                        sqlstate,
                    };
                }
                _ => {}
            }
        }
    }

    fn exec_ok(&mut self, sql: &str) -> QueryResult {
        let res = self.query(sql);
        assert_eq!(
            res.sqlstate, None,
            "expected Ok for `{sql}`, got SQLSTATE {:?}",
            res.sqlstate
        );
        res
    }

    fn exec_err(&mut self, sql: &str, expected_sqlstate: &str) {
        let res = self.query(sql);
        assert_eq!(
            res.sqlstate.as_deref(),
            Some(expected_sqlstate),
            "expected SQLSTATE {expected_sqlstate} for `{sql}`, got {:?}",
            res.sqlstate
        );
    }
}

fn cell(res: &QueryResult, row: usize, col: usize) -> &str {
    res.rows[row][col].as_deref().expect("non-null cell")
}

#[test]
fn pg_compat_catalogue_differences_are_pinned_over_pgwire() {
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

    // Setup shared tables for types, JSON, catalog, constraints, and SI tests.
    c.exec_ok(
        "CREATE TABLE d_num (id INT PRIMARY KEY, s SMALLINT, i INT, b BIGINT, f4 REAL, f8 DOUBLE PRECISION, d NUMERIC(10, 2))",
    );
    c.exec_ok("INSERT INTO d_num VALUES (1, 10, 100, 1000, 1.5, 2.5, 10.00), (2, 20, 200, 2000, 2.5, 3.5, 20.00)");
    c.exec_ok("CREATE TABLE d_big (id INT PRIMARY KEY, b BIGINT)");
    c.exec_ok("INSERT INTO d_big VALUES (1, 9223372036854775800), (2, 100)");
    c.exec_ok("CREATE TABLE d_json (id INT PRIMARY KEY, j JSON, jb JSONB)");
    c.exec_ok(r#"INSERT INTO d_json VALUES (1, '{"b":1, "a":2, "a":3}', '{"a":3,"b":1}')"#);
    c.exec_ok("CREATE TABLE d_txt (id INT PRIMARY KEY, t TEXT)");

    // DIFF-01 & DIFF-34 (closed): native int2/int4/int8/float4/float8 wire OIDs & pg_attribute.atttypid.
    let r = c.exec_ok("SELECT s, i, b, f4, f8 FROM d_num ORDER BY id LIMIT 1");
    assert_eq!(
        r.cols.iter().map(|(_, oid)| *oid).collect::<Vec<_>>(),
        vec![21, 23, 20, 700, 701]
    );
    let r = c.exec_ok(
        "SELECT attname, atttypid FROM pg_attribute WHERE attrelid = 'd_num'::regclass AND attnum > 0 ORDER BY attnum",
    );
    assert_eq!(cell(&r, 1, 0), "s");
    assert_eq!(cell(&r, 1, 1), "21");
    assert_eq!(cell(&r, 2, 0), "i");
    assert_eq!(cell(&r, 2, 1), "23");
    assert_eq!(cell(&r, 3, 0), "b");
    assert_eq!(cell(&r, 3, 1), "20");
    assert_eq!(cell(&r, 4, 0), "f4");
    assert_eq!(cell(&r, 4, 1), "700");
    assert_eq!(cell(&r, 5, 0), "f8");
    assert_eq!(cell(&r, 5, 1), "701");

    // DIFF-03 (keep, docs/internals/sql-and-types.md): static NUMERIC division scale max(s1, s2, 16).
    let r = c.exec_ok("SELECT 1.00 / 3, 100000.00 / 3");
    assert_eq!(cell(&r, 0, 0), "0.3333333333333333");
    assert_eq!(cell(&r, 0, 1), "33333.3333333333333333");

    // DIFF-04 (keep, docs/internals/sql-and-types.md): bare ::numeric uses scale 16; max 38 digits; no numeric NaN.
    let r = c.exec_ok("SELECT '1.5'::numeric, '1.50'::numeric");
    assert_eq!(cell(&r, 0, 0), "1.5000000000000000");
    assert_eq!(cell(&r, 0, 1), "1.5000000000000000");
    c.exec_err("SELECT 'NaN'::numeric", "22P02");

    // DIFF-05 (keep, ADR-0058): -0.0::float8 canonicalizes to 0.
    let r = c.exec_ok("SELECT (-0.0::float8)::text");
    assert_eq!(cell(&r, 0, 0), "0");

    // DIFF-06 (keep, ADR-0058): CHAR(n) pads on write and compares/measures as TEXT (OID 25).
    let r = c.exec_ok("SELECT 'a'::char(4) = 'a'::char(2), length('xy'::char(4)), 'a'::char(4)");
    assert_eq!(cell(&r, 0, 0), "f");
    assert_eq!(cell(&r, 0, 1), "4");
    assert_eq!(r.cols[2].1, 25);

    // DIFF-07 (keep, ADR-0058): JSON and JSONB both canonicalize keys and support `=`.
    let r = c.exec_ok("SELECT j::text, j = jb FROM d_json");
    assert_eq!(cell(&r, 0, 0), r#"{"a":3,"b":1}"#);
    assert_eq!(cell(&r, 0, 1), "t");

    // DIFF-08 (closed): ARRAY(SELECT int_col) sends native int4[] OID 1007.
    let r = c.exec_ok("SELECT ARRAY(SELECT i FROM d_num ORDER BY id)");
    assert_eq!(r.cols[0].1, 1007);
    assert_eq!(cell(&r, 0, 0), "{100,200}");

    // DIFF-10 (closed): PG 16+ radix integer literals, `_` separators, and `E'...'` strings.
    let r = c.exec_ok(r"SELECT 0x10, 0o77, 0b1010, 1_000_000, E'a\nb'");
    assert_eq!(cell(&r, 0, 0), "16");
    assert_eq!(cell(&r, 0, 1), "63");
    assert_eq!(cell(&r, 0, 2), "10");
    assert_eq!(cell(&r, 0, 3), "1000000");
    assert_eq!(cell(&r, 0, 4), "a\nb");

    // DIFF-11 (keep, ADR-0058): SUM(BIGINT) returns int8 (OID 20) and overflows with 22003 past i64::MAX.
    let r = c.exec_ok("SELECT SUM(b) FROM d_num");
    assert_eq!(r.cols[0].1, 20);
    assert_eq!(cell(&r, 0, 0), "3000");
    c.exec_err("SELECT SUM(b) FROM d_big", "22003");

    // DIFF-12 (keep, docs/internals/sql-and-types.md / ADR-0058): AVG(INT/BIGINT) returns float8 (OID 701).
    let r = c.exec_ok("SELECT AVG(i), AVG(b) FROM d_num");
    assert_eq!(r.cols[0].1, 701);
    assert_eq!(r.cols[1].1, 701);
    assert_eq!(cell(&r, 0, 0), "150");
    assert_eq!(cell(&r, 0, 1), "1500");

    // DIFF-16 (keep, ADR-0058): fractional LIMIT is rejected (42804) instead of rounded.
    c.exec_err("SELECT id FROM d_num ORDER BY id LIMIT 1.5", "42804");

    // DIFF-21 (keep, ADR-0062): exact Int64/Float64 comparison above 2^53.
    let r = c.exec_ok("SELECT 9007199254740993 = 9007199254740992.0::float8");
    assert_eq!(cell(&r, 0, 0), "f");

    // DIFF-22 (keep, ADR-0058): deterministic UTF-8 byte order (matches PostgreSQL C locale).
    let r = c.exec_ok("SELECT 'a' < 'B', 'A' < 'a'");
    assert_eq!(cell(&r, 0, 0), "f");
    assert_eq!(cell(&r, 0, 1), "t");

    // DIFF-23 (closed): accurate SQLSTATEs 42883, 42804, 42P10, 42702, 42712, 42803.
    c.exec_err("SELECT id = 'abc'::text FROM d_num", "42883");
    c.exec_err("SELECT 1 UNION SELECT 'x'::text", "42804");
    c.exec_err("SELECT i, COUNT(*) FROM d_num GROUP BY 5", "42P10");
    c.exec_err(
        "SELECT id, CASE WHEN id = 1 THEN 10 ELSE id END FROM d_num ORDER BY id",
        "42702",
    );
    c.exec_err("SELECT * FROM d_num, d_num", "42712");
    c.exec_err("SELECT i FROM d_num GROUP BY COUNT(*)", "42803");

    // DIFF-24 (keep, ADR-0058): strict assignment casts reject lossy numeric->int and int->text (42804).
    c.exec_err("INSERT INTO d_num (id, i) VALUES (9, 1.5)", "42804");
    c.exec_err("INSERT INTO d_txt VALUES (1, 123)", "42804");

    // DIFF-26 (keep, ADR-0058): VARCHAR(n) truncates on cast and reports wire OID 25 (text).
    let r = c.exec_ok("SELECT 'abcdef'::varchar(3)");
    assert_eq!(r.cols[0].1, 25);
    assert_eq!(cell(&r, 0, 0), "abc");

    // DIFF-27 (keep, ADR-0005): primary-key UPDATE is disallowed (0A000).
    c.exec_err("UPDATE d_num SET id = 99 WHERE id = 1", "0A000");

    // DIFF-28 (closed): ALTER TABLE ADD COLUMN NOT NULL allowed on empty table, 23502 on non-empty.
    c.exec_ok("CREATE TABLE d_alter (id INT PRIMARY KEY)");
    c.exec_ok("ALTER TABLE d_alter ADD COLUMN nn INT NOT NULL");
    c.exec_err("INSERT INTO d_alter VALUES (1, NULL)", "23502");
    c.exec_ok("INSERT INTO d_alter VALUES (1, 7)");
    c.exec_err("ALTER TABLE d_alter ADD COLUMN nn2 INT NOT NULL", "23502");

    // DIFF-30 (closed): pg_typeof returns PostgreSQL format_type names.
    let r = c.exec_ok("SELECT pg_typeof(s), pg_typeof(i), pg_typeof(b), pg_typeof(f4), pg_typeof(f8) FROM d_num LIMIT 1");
    assert_eq!(cell(&r, 0, 0), "smallint");
    assert_eq!(cell(&r, 0, 1), "integer");
    assert_eq!(cell(&r, 0, 2), "bigint");
    assert_eq!(cell(&r, 0, 3), "real");
    assert_eq!(cell(&r, 0, 4), "double precision");

    // DIFF-31 (keep, ADR-0058): default isolation is repeatable read (SI); other levels -> 0A000,
    // while BEGIN READ ONLY runs read-only and rejects writes with 25006.
    let r = c.exec_ok("SHOW transaction_isolation");
    assert_eq!(cell(&r, 0, 0), "repeatable read");
    c.exec_err("BEGIN ISOLATION LEVEL READ COMMITTED", "0A000");
    c.exec_err("BEGIN ISOLATION LEVEL SERIALIZABLE", "0A000");
    c.exec_ok("BEGIN READ ONLY");
    c.exec_err("UPDATE d_num SET i = 0 WHERE id = 1", "25006");
    c.exec_ok("ROLLBACK");

    // DIFF-32 (keep, ADR-0058): unsupported or unknown SET GUCs fail with 0A000.
    c.exec_err("SET work_mem = '64MB'", "0A000");
    c.exec_err("SET totally_nonexistent_guc = '1'", "0A000");

    // DIFF-33 (keep, ADR-0005 / ADR-0082): concurrent Snapshot Isolation write conflict raises 40001.
    let mut c2 = PgClient::connect(addr);
    c.exec_ok("BEGIN");
    c2.exec_ok("BEGIN");
    // Pin c2's snapshot before c commits.
    c2.exec_ok("SELECT i FROM d_num WHERE id = 1");
    c.exec_ok("UPDATE d_num SET i = 101 WHERE id = 1");
    c.exec_ok("COMMIT");
    let upd = c2.query("UPDATE d_num SET i = 102 WHERE id = 1");
    let conflict_code = if upd.sqlstate.is_some() {
        upd.sqlstate
    } else {
        c2.query("COMMIT").sqlstate
    };
    assert_eq!(conflict_code.as_deref(), Some("40001"));
    c2.exec_ok("ROLLBACK");

    // DIFF-35 (keep, docs/internals/sql-and-types.md / ADR-0058): virtual pg_catalog views use core wire OIDs (25 / 20 / 23 / 16).
    let r = c.exec_ok("SELECT relname, relkind FROM pg_class WHERE relname = 'd_num'");
    assert_eq!(r.cols[0].1, 25);
    assert_eq!(r.cols[1].1, 25);
    assert_eq!(cell(&r, 0, 0), "d_num");
    assert_eq!(cell(&r, 0, 1), "r");

    handle.shutdown().unwrap();
}

#[test]
fn pgwire_native_array_binary_roundtrip_and_wal_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = ServerConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        ..ServerConfig::default()
    };

    // 1. Create a table with 1D and 2D array columns and insert via text & binary extended protocol.
    {
        let db = Database::create(dir.path()).unwrap();
        let handle = Server::start(db, cfg.clone()).unwrap();
        let mut c = PgClient::connect(handle.local_addr());
        c.exec_ok("CREATE TABLE arr_persist (id INT PRIMARY KEY, nums INT[], grid TEXT[][])");

        // Binary-encode 1D int4[] {10, NULL, 30} and 2D text[][] {{"a,b","c"},{"d",NULL}}.
        let mut bin_nums = Vec::new();
        rizzdb_core::array::encode_pg_binary_array(
            "{10,NULL,30}",
            rizzdb_core::DataType::Int32,
            &mut bin_nums,
        )
        .unwrap();
        let mut bin_grid = Vec::new();
        rizzdb_core::array::encode_pg_binary_array(
            r#"{{"a,b","c"},{"d",NULL}}"#,
            rizzdb_core::DataType::Text,
            &mut bin_grid,
        )
        .unwrap();

        // Parse + Bind (binary params) + Execute + Sync.
        let mut parse = Vec::new();
        parse.push(0); // unnamed stmt
        parse.extend_from_slice(b"INSERT INTO arr_persist VALUES (1, $1, $2)\0");
        parse.extend_from_slice(&2i16.to_be_bytes());
        parse.extend_from_slice(&1007i32.to_be_bytes()); // _int4
        parse.extend_from_slice(&1009i32.to_be_bytes()); // _text
        let mut msg = vec![b'P'];
        msg.extend_from_slice(&((parse.len() + 4) as u32).to_be_bytes());
        msg.extend_from_slice(&parse);
        c.stream.write_all(&msg).unwrap();

        let mut bind = Vec::new();
        bind.push(0); // portal
        bind.push(0); // stmt
        bind.extend_from_slice(&2i16.to_be_bytes()); // 2 param format codes
        bind.extend_from_slice(&1i16.to_be_bytes()); // binary
        bind.extend_from_slice(&1i16.to_be_bytes()); // binary
        bind.extend_from_slice(&2i16.to_be_bytes()); // 2 param values
        bind.extend_from_slice(&(bin_nums.len() as i32).to_be_bytes());
        bind.extend_from_slice(&bin_nums);
        bind.extend_from_slice(&(bin_grid.len() as i32).to_be_bytes());
        bind.extend_from_slice(&bin_grid);
        bind.extend_from_slice(&0i16.to_be_bytes()); // default text result formats
        let mut bmsg = vec![b'B'];
        bmsg.extend_from_slice(&((bind.len() + 4) as u32).to_be_bytes());
        bmsg.extend_from_slice(&bind);
        c.stream.write_all(&bmsg).unwrap();

        let mut emsg = vec![b'E'];
        emsg.extend_from_slice(&9u32.to_be_bytes());
        emsg.push(0);
        emsg.extend_from_slice(&0i32.to_be_bytes());
        c.stream.write_all(&emsg).unwrap();
        c.stream.write_all(&[b'S', 0, 0, 0, 4]).unwrap();
        c.stream.flush().unwrap();

        // Drain until ReadyForQuery.
        loop {
            let mut hdr = [0u8; 5];
            c.stream.read_exact(&mut hdr).unwrap();
            let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
            let mut body = vec![0u8; len];
            c.stream.read_exact(&mut body).unwrap();
            assert_ne!(
                hdr[0],
                b'E',
                "unexpected wire error: {:?}",
                String::from_utf8_lossy(&body)
            );
            if hdr[0] == b'Z' {
                break;
            }
        }

        // Request binary result format for SELECT nums, grid.
        let mut parse2 = Vec::new();
        parse2.push(0);
        parse2.extend_from_slice(b"SELECT nums, grid FROM arr_persist WHERE id = 1\0");
        parse2.extend_from_slice(&0i16.to_be_bytes());
        let mut p2 = vec![b'P'];
        p2.extend_from_slice(&((parse2.len() + 4) as u32).to_be_bytes());
        p2.extend_from_slice(&parse2);
        c.stream.write_all(&p2).unwrap();

        let mut bind2 = Vec::new();
        bind2.push(0);
        bind2.push(0);
        bind2.extend_from_slice(&0i16.to_be_bytes()); // 0 param formats
        bind2.extend_from_slice(&0i16.to_be_bytes()); // 0 params
        bind2.extend_from_slice(&2i16.to_be_bytes()); // 2 result format codes
        bind2.extend_from_slice(&1i16.to_be_bytes()); // binary
        bind2.extend_from_slice(&1i16.to_be_bytes()); // binary
        let mut b2 = vec![b'B'];
        b2.extend_from_slice(&((bind2.len() + 4) as u32).to_be_bytes());
        b2.extend_from_slice(&bind2);
        c.stream.write_all(&b2).unwrap();
        c.stream.write_all(&emsg).unwrap();
        c.stream.write_all(&[b'S', 0, 0, 0, 4]).unwrap();
        c.stream.flush().unwrap();

        let mut raw_cells: Vec<Vec<u8>> = Vec::new();
        loop {
            let mut hdr = [0u8; 5];
            c.stream.read_exact(&mut hdr).unwrap();
            let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
            let mut body = vec![0u8; len];
            c.stream.read_exact(&mut body).unwrap();
            assert_ne!(
                hdr[0],
                b'E',
                "unexpected wire error: {:?}",
                String::from_utf8_lossy(&body)
            );
            if hdr[0] == b'D' {
                let ncols = u16::from_be_bytes([body[0], body[1]]) as usize;
                let mut pos = 2usize;
                for _ in 0..ncols {
                    let flen = i32::from_be_bytes([
                        body[pos],
                        body[pos + 1],
                        body[pos + 2],
                        body[pos + 3],
                    ]) as usize;
                    pos += 4;
                    raw_cells.push(body[pos..pos + flen].to_vec());
                    pos += flen;
                }
            } else if hdr[0] == b'Z' {
                break;
            }
        }
        assert_eq!(raw_cells.len(), 2);
        assert_eq!(
            rizzdb_core::array::decode_pg_binary_array(
                &raw_cells[0],
                Some(rizzdb_core::DataType::Int32)
            )
            .unwrap(),
            "{10,NULL,30}"
        );
        assert_eq!(
            rizzdb_core::array::decode_pg_binary_array(
                &raw_cells[1],
                Some(rizzdb_core::DataType::Text)
            )
            .unwrap(),
            r#"{{"a,b",c},{d,NULL}}"#
        );

        handle.shutdown().unwrap();
    }

    // 2. Reopen database from WAL and verify array column types (OIDs 1007 & 1009) and data survive.
    {
        let db = Database::open(dir.path()).unwrap();
        let handle = Server::start(db, cfg).unwrap();
        let mut c = PgClient::connect(handle.local_addr());
        let r = c.exec_ok("SELECT nums, grid, pg_typeof(nums), pg_typeof(grid) FROM arr_persist");
        assert_eq!(r.cols[0].1, 1007);
        assert_eq!(r.cols[1].1, 1009);
        assert_eq!(cell(&r, 0, 0), "{10,NULL,30}");
        assert_eq!(cell(&r, 0, 1), r#"{{"a,b",c},{d,NULL}}"#);
        assert_eq!(cell(&r, 0, 2), "integer[]");
        assert_eq!(cell(&r, 0, 3), "text[]");
        handle.shutdown().unwrap();
    }
}
