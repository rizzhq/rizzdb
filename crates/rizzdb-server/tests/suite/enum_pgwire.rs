//! End-to-end pgwire integration tests for user-defined `ENUM` types (`docs/internals/sql-and-types.md`):
//! - Extended Query Protocol binary (`fmt = 1`) and text (`fmt = 0`) bind/result codecs for
//!   `Enum` and `Array(Enum)` (including `NULL`, quoted/comma/unicode labels, and `22P02`).
//! - `COPY TO STDOUT` and `COPY FROM STDIN` (text & CSV) with enum columns, arrays, and defaults.
//! - Restart/crash recovery across both `RowStorage::Lsm` and `RowStorage::Column` after
//!   `CREATE TYPE`, `ALTER TYPE ADD VALUE BEFORE/AFTER`, `RENAME VALUE`, and `RENAME TO`.

#![allow(clippy::unwrap_used, clippy::type_complexity)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_server::{Server, ServerConfig};
use tempfile::tempdir;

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

    fn read_until_ready(&mut self) -> Vec<WireMsg> {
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

    fn simple_query(&mut self, sql: &str) -> (Vec<Vec<Option<String>>>, Vec<(String, String)>) {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);
        self.stream.flush().unwrap();
        let mut rows = Vec::new();
        let mut errors = Vec::new();
        for m in self.read_until_ready() {
            match m.tag {
                b'D' => {
                    let raw = parse_data_row(&m.body);
                    rows.push(
                        raw.into_iter()
                            .map(|c| c.map(|b| String::from_utf8(b).unwrap()))
                            .collect(),
                    );
                }
                b'E' => errors.push(parse_error(&m.body)),
                _ => {}
            }
        }
        (rows, errors)
    }

    fn copy_from_stdin(&mut self, sql: &str, data: &[u8]) -> Vec<(String, String)> {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);
        self.stream.flush().unwrap();
        let m = self.read_msg();
        assert_eq!(
            m.tag, b'G',
            "expected CopyInResponse, got {}",
            m.tag as char
        );
        self.send_msg(b'd', data);
        self.send_msg(b'c', &[]);
        self.stream.flush().unwrap();
        let mut errors = Vec::new();
        for m in self.read_until_ready() {
            if m.tag == b'E' {
                errors.push(parse_error(&m.body));
            }
        }
        errors
    }

    fn copy_to_stdout(&mut self, sql: &str) -> Vec<u8> {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);
        self.stream.flush().unwrap();
        let mut payload = Vec::new();
        for m in self.read_until_ready() {
            match m.tag {
                b'd' => payload.extend_from_slice(&m.body),
                b'E' => panic!("COPY TO failed: {:?}", parse_error(&m.body)),
                _ => {}
            }
        }
        payload
    }

    fn extended_query(
        &mut self,
        sql: &str,
        param_oids: &[i32],
        param_fmts: &[i16],
        params: &[Option<&[u8]>],
        result_fmts: &[i16],
    ) -> (Vec<i32>, Vec<Vec<Option<Vec<u8>>>>, Vec<(String, String)>) {
        // Parse
        let mut p = Vec::new();
        p.push(0); // unnamed stmt
        p.extend_from_slice(sql.as_bytes());
        p.push(0);
        p.extend_from_slice(&(param_oids.len() as i16).to_be_bytes());
        for &oid in param_oids {
            p.extend_from_slice(&oid.to_be_bytes());
        }
        self.send_msg(b'P', &p);

        // Bind
        let mut b = Vec::new();
        b.push(0); // unnamed portal
        b.push(0); // unnamed stmt
        b.extend_from_slice(&(param_fmts.len() as i16).to_be_bytes());
        for &f in param_fmts {
            b.extend_from_slice(&f.to_be_bytes());
        }
        b.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for param in params {
            match param {
                None => b.extend_from_slice(&(-1_i32).to_be_bytes()),
                Some(bytes) => {
                    b.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    b.extend_from_slice(bytes);
                }
            }
        }
        b.extend_from_slice(&(result_fmts.len() as i16).to_be_bytes());
        for &f in result_fmts {
            b.extend_from_slice(&f.to_be_bytes());
        }
        self.send_msg(b'B', &b);

        // Describe Portal + Execute + Sync
        self.send_msg(b'D', &[b'P', 0]);
        let mut e = Vec::new();
        e.push(0);
        e.extend_from_slice(&0_i32.to_be_bytes());
        self.send_msg(b'E', &e);
        self.send_msg(b'S', &[]);
        self.stream.flush().unwrap();

        let mut col_oids = Vec::new();
        let mut rows = Vec::new();
        let mut errors = Vec::new();
        for m in self.read_until_ready() {
            match m.tag {
                b'T' => col_oids = parse_row_desc_oids(&m.body),
                b'D' => rows.push(parse_data_row(&m.body)),
                b'E' => errors.push(parse_error(&m.body)),
                _ => {}
            }
        }
        (col_oids, rows, errors)
    }

    fn terminate(mut self) {
        self.send_msg(b'X', &[]);
        let _ = self.stream.flush();
    }
}

fn parse_data_row(body: &[u8]) -> Vec<Option<Vec<u8>>> {
    let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut out = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        if len < 0 {
            out.push(None);
        } else {
            let n = len as usize;
            out.push(Some(body[pos..pos + n].to_vec()));
            pos += n;
        }
    }
    out
}

fn parse_row_desc_oids(body: &[u8]) -> Vec<i32> {
    let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut oids = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        while body[pos] != 0 {
            pos += 1;
        }
        pos += 1; // NUL
        pos += 4 + 2; // table_oid + attr_num
        let type_oid = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        oids.push(type_oid);
        pos += 4 + 2 + 4 + 2; // type_oid + size + mod + fmt
    }
    oids
}

fn parse_error(body: &[u8]) -> (String, String) {
    let mut code = String::new();
    let mut msg = String::new();
    let mut pos = 0;
    while pos < body.len() && body[pos] != 0 {
        let field = body[pos];
        pos += 1;
        let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
        let val = String::from_utf8_lossy(&body[pos..end]).into_owned();
        pos = end + 1;
        if field == b'C' {
            code = val;
        } else if field == b'M' {
            msg = val;
        }
    }
    (code, msg)
}

fn encode_pg_binary_enum_array(elem_oid: i32, labels: &[Option<&str>]) -> Vec<u8> {
    let has_null = i32::from(labels.iter().any(Option::is_none));
    let mut out = Vec::new();
    out.extend_from_slice(&1_i32.to_be_bytes()); // ndim = 1
    out.extend_from_slice(&has_null.to_be_bytes());
    out.extend_from_slice(&elem_oid.to_be_bytes());
    out.extend_from_slice(&(labels.len() as i32).to_be_bytes()); // dim_len
    out.extend_from_slice(&1_i32.to_be_bytes()); // lower_bound
    for item in labels {
        match item {
            None => out.extend_from_slice(&(-1_i32).to_be_bytes()),
            Some(s) => {
                out.extend_from_slice(&(s.len() as i32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
    out
}

fn decode_pg_binary_enum_array(bytes: &[u8]) -> (i32, Vec<Option<String>>) {
    let ndim = i32::from_be_bytes(bytes[0..4].try_into().unwrap());
    assert_eq!(ndim, 1);
    let elem_oid = i32::from_be_bytes(bytes[8..12].try_into().unwrap());
    let dim_len = i32::from_be_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let mut pos = 20;
    let mut out = Vec::with_capacity(dim_len);
    for _ in 0..dim_len {
        let len = i32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if len < 0 {
            out.push(None);
        } else {
            let n = len as usize;
            out.push(Some(
                String::from_utf8(bytes[pos..pos + n].to_vec()).unwrap(),
            ));
            pos += n;
        }
    }
    (elem_oid, out)
}

#[test]
fn enum_extended_protocol_binary_and_text_params_and_results() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let mut c = WireClient::connect(handle.local_addr());

    let (_, errs) = c.simple_query(
        "CREATE TYPE mood AS ENUM ('sad', 'a,b', 'café', 'happy'); \
         CREATE TABLE t (id INT PRIMARY KEY, m mood, arr mood[]);",
    );
    assert!(errs.is_empty(), "{errs:?}");

    // Discover the allocated wire OID for `mood` from pg_type.
    let (oid_rows, errs) =
        c.simple_query("SELECT oid::text FROM pg_catalog.pg_type WHERE typname = 'mood'");
    assert!(errs.is_empty(), "{errs:?}");
    let mood_oid: i32 = oid_rows[0][0].as_deref().unwrap().parse().unwrap();
    assert!(mood_oid >= rizzdb_core::ENUM_OID_BASE);

    // Row 1: Extended protocol TEXT params (fmt = 0) -> TEXT & BINARY results.
    let (_, _, errs) = c.extended_query(
        "INSERT INTO t VALUES ($1, $2, $3)",
        &[],
        &[0, 0, 0],
        &[
            Some(b"1"),
            Some(b"a,b"),
            Some(b"{\"sad\",\"a,b\",NULL,\"caf\xC3\xA9\"}"),
        ],
        &[],
    );
    assert!(errs.is_empty(), "{errs:?}");

    // Row 2: Extended protocol BINARY params (fmt = 1) for both scalar Enum and Enum[].
    let id2 = 2_i32.to_be_bytes();
    let bin_arr = encode_pg_binary_enum_array(mood_oid, &[Some("café"), None, Some("happy")]);
    let (_, _, errs) = c.extended_query(
        "INSERT INTO t VALUES ($1, $2, $3)",
        &[],
        &[1, 1, 1],
        &[Some(&id2), Some("café".as_bytes()), Some(&bin_arr)],
        &[],
    );
    assert!(errs.is_empty(), "{errs:?}");

    // Invalid binary label fails cleanly with SQLSTATE 22P02.
    let id3 = 3_i32.to_be_bytes();
    let (_, _, errs) = c.extended_query(
        "INSERT INTO t VALUES ($1, $2, NULL)",
        &[],
        &[1, 1],
        &[Some(&id3), Some(b"not_a_label")],
        &[],
    );
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].0, "22P02");

    // Fetch with BINARY result format (fmt = 1) and verify wire OIDs + binary payloads.
    let (oids, rows, errs) =
        c.extended_query("SELECT m, arr FROM t ORDER BY id", &[], &[], &[], &[1, 1]);
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(oids, vec![mood_oid, mood_oid + 1]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0].as_deref(), Some(b"a,b".as_slice()));
    assert_eq!(
        decode_pg_binary_enum_array(rows[0][1].as_deref().unwrap()),
        (
            mood_oid,
            vec![
                Some("sad".to_owned()),
                Some("a,b".to_owned()),
                None,
                Some("café".to_owned()),
            ]
        )
    );
    assert_eq!(rows[1][0].as_deref(), Some("café".as_bytes()));
    assert_eq!(
        decode_pg_binary_enum_array(rows[1][1].as_deref().unwrap()),
        (
            mood_oid,
            vec![Some("café".to_owned()), None, Some("happy".to_owned())]
        )
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn enum_copy_to_and_copy_from_text_and_csv() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let mut c = WireClient::connect(handle.local_addr());

    let (_, errs) = c.simple_query(
        "CREATE TYPE prio AS ENUM ('low', 'med', 'high'); \
         CREATE TABLE jobs (id INT PRIMARY KEY, p prio NOT NULL DEFAULT 'med', tags prio[]);",
    );
    assert!(errs.is_empty(), "{errs:?}");

    // COPY FROM STDIN (text format) exercising explicit labels, arrays, NULL, and DEFAULT column omission.
    let errs = c.copy_from_stdin(
        "COPY jobs (id, p, tags) FROM STDIN",
        b"1\thigh\t{low,high}\n2\tlow\t\\N\n",
    );
    assert!(errs.is_empty(), "{errs:?}");
    let errs = c.copy_from_stdin("COPY jobs (id) FROM STDIN", b"3\n");
    assert!(errs.is_empty(), "{errs:?}");

    // COPY TO STDOUT (text format).
    let text_out = c.copy_to_stdout("COPY (SELECT id, p, tags FROM jobs ORDER BY id) TO STDOUT");
    assert_eq!(
        String::from_utf8(text_out).unwrap(),
        "1\thigh\t{low,high}\n2\tlow\t\\N\n3\tmed\t\\N\n"
    );

    // COPY TO STDOUT (CSV) + reload via COPY FROM STDIN (CSV).
    let csv_out = c.copy_to_stdout(
        "COPY (SELECT id, p, tags FROM jobs ORDER BY id) TO STDOUT WITH (FORMAT csv)",
    );
    let (_, errs) = c.simple_query("TRUNCATE TABLE jobs");
    assert!(errs.is_empty(), "{errs:?}");
    let errs = c.copy_from_stdin(
        "COPY jobs (id, p, tags) FROM STDIN WITH (FORMAT csv)",
        &csv_out,
    );
    assert!(errs.is_empty(), "{errs:?}");

    let (rows, errs) = c.simple_query("SELECT id, p, tags FROM jobs ORDER BY p, id");
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(
        rows,
        vec![
            vec![Some("2".to_owned()), Some("low".to_owned()), None],
            vec![Some("3".to_owned()), Some("med".to_owned()), None],
            vec![
                Some("1".to_owned()),
                Some("high".to_owned()),
                Some("{low,high}".to_owned()),
            ],
        ]
    );

    c.terminate();
    handle.shutdown().unwrap();
}

#[test]
fn enum_restart_recovery_lsm_and_column() {
    for storage in ["row", "column"] {
        let dir = tempdir().unwrap();
        {
            let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
            let handle = Server::start(
                db,
                ServerConfig {
                    listen_addr: "127.0.0.1:0".to_owned(),
                    ..ServerConfig::default()
                },
            )
            .unwrap();
            let mut c = WireClient::connect(handle.local_addr());

            let (_, errs) = c.simple_query(&format!(
                "CREATE TYPE stage AS ENUM ('init', 'run', 'done'); \
                 CREATE TABLE jobs (id INT PRIMARY KEY, s stage NOT NULL DEFAULT 'init') WITH (storage = '{storage}'); \
                 CREATE INDEX jobs_s_idx ON jobs (s); \
                 INSERT INTO jobs VALUES (1, 'done'), (2, 'init'), (3, 'run'); \
                 ALTER TYPE stage ADD VALUE 'queued' BEFORE 'init'; \
                 ALTER TYPE stage ADD VALUE 'verify' AFTER 'run'; \
                 ALTER TYPE stage RENAME VALUE 'run' TO 'running'; \
                 ALTER TYPE stage RENAME TO job_stage; \
                 INSERT INTO jobs VALUES (4, 'queued'), (5, 'verify');"
            ));
            assert!(errs.is_empty(), "storage={storage}: {errs:?}");
            c.terminate();
            handle.shutdown().unwrap();
        }

        // Reopen from disk and verify catalog, stored rows, index scans, and new inserts.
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
            let mut c = WireClient::connect(handle.local_addr());

            let (rows, errs) =
                c.simple_query("SELECT id, s, pg_typeof(s)::text FROM jobs ORDER BY s, id");
            assert!(errs.is_empty(), "storage={storage}: {errs:?}");
            assert_eq!(
                rows,
                vec![
                    vec![
                        Some("4".into()),
                        Some("queued".into()),
                        Some("job_stage".into())
                    ],
                    vec![
                        Some("2".into()),
                        Some("init".into()),
                        Some("job_stage".into())
                    ],
                    vec![
                        Some("3".into()),
                        Some("running".into()),
                        Some("job_stage".into())
                    ],
                    vec![
                        Some("5".into()),
                        Some("verify".into()),
                        Some("job_stage".into())
                    ],
                    vec![
                        Some("1".into()),
                        Some("done".into()),
                        Some("job_stage".into())
                    ],
                ]
            );

            let (rng, errs) = c.simple_query("SELECT enum_range(NULL::job_stage)");
            assert!(errs.is_empty(), "storage={storage}: {errs:?}");
            assert_eq!(
                rng,
                vec![vec![Some("{queued,init,running,verify,done}".into())]]
            );

            let (_, errs) = c.simple_query("INSERT INTO jobs VALUES (6, 'running')");
            assert!(errs.is_empty(), "storage={storage}: {errs:?}");
            let (filtered, errs) =
                c.simple_query("SELECT id FROM jobs WHERE s = 'running' ORDER BY id");
            assert!(errs.is_empty(), "storage={storage}: {errs:?}");
            assert_eq!(
                filtered,
                vec![vec![Some("3".into())], vec![Some("6".into())]]
            );

            c.terminate();
            handle.shutdown().unwrap();
        }
    }
}

#[test]
fn copy_from_stdin_evaluates_enum_defaults_checks_and_qualified_indexdef_under_search_path() {
    let db = Database::in_memory().unwrap();
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let mut c = WireClient::connect(handle.local_addr());

    // 1. COPY FROM STDIN (text & CSV, autocommit & explicit txn) must evaluate ENUM DEFAULTs
    //    (including volatile expressions) and CHECK constraints using live enum labels, never
    //    fabricating `"enum(id:ord)"`.
    let (_, errs) = c.simple_query(
        "CREATE TYPE mood AS ENUM ('sad', 'happy'); \
         CREATE TABLE t_copy ( \
             id INT PRIMARY KEY, \
             m mood NOT NULL DEFAULT 'happy', \
             tag TEXT NOT NULL DEFAULT (CASE WHEN gen_random_uuid() IS NOT NULL THEN ('happy'::mood)::text ELSE 'sad' END), \
             CHECK (m::text IN ('happy', 'sad')), \
             CHECK (m::text = 'happy' AND to_jsonb(m) = '\"happy\"'::jsonb) \
         );",
    );
    assert!(errs.is_empty(), "{errs:?}");

    // Autocommit text COPY omitting `m` and `tag` exercises non-volatile + volatile DEFAULTs and CHECKs.
    let copy_errs = c.copy_from_stdin("COPY t_copy (id) FROM STDIN", b"1\n2\n");
    assert!(copy_errs.is_empty(), "{copy_errs:?}");

    // Explicit-txn CSV COPY supplying `m = 'happy'` succeeds; `m = 'sad'` fails CHECK (23514).
    let (_, errs) = c.simple_query("BEGIN");
    assert!(errs.is_empty(), "{errs:?}");
    let copy_errs = c.copy_from_stdin(
        "COPY t_copy (id, m) FROM STDIN WITH (FORMAT csv)",
        b"3,happy\n",
    );
    assert!(copy_errs.is_empty(), "{copy_errs:?}");
    let (_, errs) = c.simple_query("COMMIT");
    assert!(errs.is_empty(), "{errs:?}");

    let bad_errs = c.copy_from_stdin(
        "COPY t_copy (id, m) FROM STDIN WITH (FORMAT csv)",
        b"4,sad\n",
    );
    assert_eq!(
        bad_errs.len(),
        1,
        "expected CHECK violation, got {bad_errs:?}"
    );
    assert_eq!(bad_errs[0].0, "23514", "expected 23514, got {bad_errs:?}");

    let (rows, errs) = c.simple_query("SELECT id, m, tag FROM t_copy ORDER BY id");
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(
        rows,
        vec![
            vec![Some("1".into()), Some("happy".into()), Some("happy".into())],
            vec![Some("2".into()), Some("happy".into()), Some("happy".into())],
            vec![Some("3".into()), Some("happy".into()), Some("happy".into())],
        ]
    );

    // 2. Qualified `public.mood` deparsing in `pg_get_indexdef` and `TRUNCATE` survives
    //    `SET search_path = alt` (excluding `public`).
    let (_, errs) = c.simple_query(
        "CREATE SCHEMA alt; \
         CREATE TABLE t_qual (id INT PRIMARY KEY, m mood NOT NULL DEFAULT 'happy'); \
         CREATE INDEX idx_qual ON t_qual (id) WHERE m = 'happy'::mood; \
         ALTER TABLE t_qual ADD COLUMN m2 mood NOT NULL DEFAULT 'sad'; \
         TRUNCATE TABLE t_qual; \
         SET search_path = alt;",
    );
    assert!(errs.is_empty(), "{errs:?}");

    let (idxdef, errs) = c.simple_query(
        "SELECT pg_get_indexdef(c.oid) FROM pg_catalog.pg_class c WHERE c.relname = 'idx_qual'",
    );
    assert!(errs.is_empty(), "{errs:?}");
    let def_str = idxdef[0][0].as_deref().unwrap();
    assert!(
        def_str.contains("public.mood"),
        "expected schema-qualified public.mood in indexdef: {def_str}"
    );

    // Insert into `public.t_qual` omitting `m2` under `search_path = alt` (excludes `public`):
    // TRUNCATE preserved `m2`'s default as `'sad'::public.mood`, so re-binding succeeds.
    let (_, errs) = c.simple_query("INSERT INTO public.t_qual (id) VALUES (10)");
    assert!(errs.is_empty(), "{errs:?}");
    let (rows, errs) = c.simple_query("SELECT id, m, m2 FROM public.t_qual");
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(
        rows,
        vec![vec![
            Some("10".into()),
            Some("happy".into()),
            Some("sad".into())
        ]]
    );

    c.terminate();
    handle.shutdown().unwrap();
}
