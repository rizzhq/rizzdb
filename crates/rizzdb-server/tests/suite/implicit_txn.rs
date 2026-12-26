//! End-to-end tests for implicit transaction atomicity across pgwire Simple Query batches and
//! Extended Query pipelines, covering row and column storage, Flush vs. Sync, parse/bind/constraint
//! failures, non-transactional statement guards, cancellation, disconnect, explicit transaction
//! controls, connection reuse, and restart durability.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rizzdb::Database;
use rizzdb_server::{Server, ServerConfig};

#[derive(Debug)]
struct WireMsg {
    tag: u8,
    body: Vec<u8>,
}

struct WireClient {
    stream: TcpStream,
    backend_key: Option<(u32, u32)>,
}

impl WireClient {
    fn connect(addr: SocketAddr) -> Self {
        let tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut client = Self {
            stream: tcp,
            backend_key: None,
        };
        let mut payload = Vec::new();
        payload.extend_from_slice(&196_608_i32.to_be_bytes());
        payload.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
        let len = (payload.len() + 4) as i32;
        client.stream.write_all(&len.to_be_bytes()).expect("len");
        client.stream.write_all(&payload).expect("payload");
        client.stream.flush().expect("flush");
        loop {
            let msg = client.read_msg().expect("startup msg");
            match msg.tag {
                b'K' => {
                    let pid = u32::from_be_bytes(msg.body[0..4].try_into().expect("pid"));
                    let key = u32::from_be_bytes(msg.body[4..8].try_into().expect("key"));
                    client.backend_key = Some((pid, key));
                }
                b'Z' => break,
                b'E' => panic!("startup failed: {}", error_code_and_msg(&msg.body)),
                _ => {}
            }
        }
        client
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as i32;
        self.stream.write_all(&[tag]).expect("tag");
        self.stream.write_all(&len.to_be_bytes()).expect("len");
        self.stream.write_all(body).expect("body");
    }

    fn flush(&mut self) {
        self.stream.flush().expect("flush");
    }

    fn read_msg(&mut self) -> std::io::Result<WireMsg> {
        let mut hdr = [0u8; 5];
        self.stream.read_exact(&mut hdr)?;
        let tag = hdr[0];
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        self.stream.read_exact(&mut body)?;
        Ok(WireMsg { tag, body })
    }

    fn read_until_ready(&mut self) -> (Vec<WireMsg>, u8) {
        let mut out = Vec::new();
        loop {
            let msg = self.read_msg().expect("read msg");
            if msg.tag == b'Z' {
                return (out, msg.body[0]);
            }
            out.push(msg);
        }
    }

    fn simple_query(&mut self, sql: &str) -> (Vec<WireMsg>, u8) {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);
        self.flush();
        self.read_until_ready()
    }

    fn send_parse(&mut self, name: &str, sql: &str, oids: &[i32]) {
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

    fn send_bind(
        &mut self,
        portal: &str,
        stmt: &str,
        param_fmts: &[i16],
        params: &[Option<&[u8]>],
        result_fmts: &[i16],
    ) {
        let mut body = Vec::new();
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        body.extend_from_slice(stmt.as_bytes());
        body.push(0);
        body.extend_from_slice(&(param_fmts.len() as i16).to_be_bytes());
        for &f in param_fmts {
            body.extend_from_slice(&f.to_be_bytes());
        }
        body.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for p in params {
            match p {
                None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
                Some(bytes) => {
                    body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    body.extend_from_slice(bytes);
                }
            }
        }
        body.extend_from_slice(&(result_fmts.len() as i16).to_be_bytes());
        for &f in result_fmts {
            body.extend_from_slice(&f.to_be_bytes());
        }
        self.send_msg(b'B', &body);
    }

    fn send_describe(&mut self, kind: u8, name: &str) {
        let mut body = vec![kind];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.send_msg(b'D', &body);
    }

    fn send_execute(&mut self, portal: &str, max_rows: i32) {
        let mut body = portal.as_bytes().to_vec();
        body.push(0);
        body.extend_from_slice(&max_rows.to_be_bytes());
        self.send_msg(b'E', &body);
    }

    fn send_flush(&mut self) {
        self.send_msg(b'H', &[]);
        self.flush();
    }

    fn send_sync(&mut self) {
        self.send_msg(b'S', &[]);
        self.flush();
    }

    fn send_exec_unnamed(&mut self, sql: &str) {
        self.send_parse("", sql, &[]);
        self.send_bind("", "", &[], &[], &[]);
        self.send_describe(b'P', "");
        self.send_execute("", 0);
    }

    fn query_ids(&mut self, table: &str) -> Vec<i64> {
        let (msgs, status) = self.simple_query(&format!("SELECT id FROM {table} ORDER BY id"));
        assert_eq!(status, b'I', "observer query must stay idle");
        assert!(
            error_sqlstate(&msgs).is_none(),
            "observer query failed: {msgs:?}"
        );
        data_rows(&msgs)
            .into_iter()
            .map(|r| {
                std::str::from_utf8(r[0].as_deref().expect("non-null id"))
                    .expect("utf8")
                    .parse::<i64>()
                    .expect("i64")
            })
            .collect()
    }

    fn terminate(mut self) {
        self.send_msg(b'X', &[]);
        self.flush();
    }
}

fn error_code_and_msg(body: &[u8]) -> String {
    let mut i = 0;
    let mut code = String::new();
    let mut msg = String::new();
    while i < body.len() && body[i] != 0 {
        let kind = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0).expect("nul");
        let val = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        if kind == b'C' {
            code = val;
        } else if kind == b'M' {
            msg = val;
        }
    }
    format!("{code}: {msg}")
}

fn error_sqlstate(msgs: &[WireMsg]) -> Option<String> {
    msgs.iter().find(|m| m.tag == b'E').map(|m| {
        let mut i = 0;
        while i < m.body.len() && m.body[i] != 0 {
            let kind = m.body[i];
            i += 1;
            let end = m.body[i..].iter().position(|&b| b == 0).expect("nul");
            let val = String::from_utf8_lossy(&m.body[i..i + end]).into_owned();
            i += end + 1;
            if kind == b'C' {
                return val;
            }
        }
        String::new()
    })
}

fn data_rows(msgs: &[WireMsg]) -> Vec<Vec<Option<Vec<u8>>>> {
    msgs.iter()
        .filter(|m| m.tag == b'D')
        .map(|m| {
            let n = i16::from_be_bytes([m.body[0], m.body[1]]) as usize;
            let mut off = 2;
            let mut cells = Vec::with_capacity(n);
            for _ in 0..n {
                let len = i32::from_be_bytes(m.body[off..off + 4].try_into().expect("len"));
                off += 4;
                if len < 0 {
                    cells.push(None);
                } else {
                    let len = len as usize;
                    cells.push(Some(m.body[off..off + len].to_vec()));
                    off += len;
                }
            }
            cells
        })
        .collect()
}

fn send_cancel_request(addr: SocketAddr, pid: u32, secret_key: u32) {
    let mut tcp = TcpStream::connect(addr).expect("connect cancel");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let mut pkt = Vec::with_capacity(16);
    pkt.extend_from_slice(&16_i32.to_be_bytes());
    pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
    pkt.extend_from_slice(&pid.to_be_bytes());
    pkt.extend_from_slice(&secret_key.to_be_bytes());
    tcp.write_all(&pkt).expect("write cancel");
    tcp.flush().expect("flush cancel");
    // The server handles CancelRequest synchronously and immediately closes the connection,
    // so reading until EOF deterministically synchronizes without sleeping.
    let mut buf = [0u8; 1];
    let _ = tcp.read(&mut buf);
}

#[test]
fn simple_query_implicit_txn_atomicity_row_and_column() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db =
            Database::create_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("create");
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                allow_maintenance: true,
                ..Default::default()
            },
        )
        .expect("start");
        let addr = handle.local_addr();
        let mut w = WireClient::connect(addr);
        let mut obs = WireClient::connect(addr);

        for layout in ["row", "column"] {
            let t = format!("ledger_sq_{layout}");
            let (msgs, status) = w.simple_query(&format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, qty INT CHECK (qty > 0)) WITH (storage = '{layout}')"
            ));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());

            // 1. Multi-statement batch success commits both rows atomically.
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (1, 1); INSERT INTO {t} VALUES (2, 1);"
            ));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 2. Duplicate PK on 2nd statement rolls back 1st statement (no partial write).
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (10, 1); INSERT INTO {t} VALUES (10, 1);"
            ));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 3. CHECK failure on 2nd statement rolls back 1st statement.
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (11, 1); INSERT INTO {t} VALUES (12, -1);"
            ));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23514"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 4. Parse error on 2nd statement rolls back 1st statement.
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (13, 1); SELECT * FROM (BROKEN;"
            ));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42601"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 5. Read-your-writes inside batch, followed by constraint failure -> rolled back.
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (14, 1); SELECT id FROM {t} WHERE id = 14; INSERT INTO {t} VALUES (14, 1);"
            ));
            assert_eq!(status, b'I');
            assert_eq!(data_rows(&msgs), vec![vec![Some(b"14".to_vec())]]);
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 6. Mixed DML+DDL in an implicit multi-statement batch is atomic: a later error
            // rolls back both the prior write and the staged table; non-transactional control
            // statements still fail with 25001/25P01 before committing prior writes.
            let bad_ddl_tbl = format!("never_created_{layout}");
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (15, 1); \
                 CREATE TABLE {bad_ddl_tbl} (id INT PRIMARY KEY); \
                 INSERT INTO {bad_ddl_tbl} VALUES (1); \
                 INSERT INTO {t} VALUES (1, 1);"
            ));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);
            let (probe_msgs, _) = obs.simple_query(&format!("SELECT * FROM {bad_ddl_tbl}"));
            assert_eq!(error_sqlstate(&probe_msgs).as_deref(), Some("42P01"));

            let (msgs, status) =
                w.simple_query(&format!("INSERT INTO {t} VALUES (16, 1); CHECKPOINT;"));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("25001"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            let (msgs, status) =
                w.simple_query(&format!("INSERT INTO {t} VALUES (17, 1); DISCARD ALL;"));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("25001"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            let (msgs, status) =
                w.simple_query(&format!("INSERT INTO {t} VALUES (18, 1); SAVEPOINT s;"));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("25P01"));
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 7. Explicit rollback control: BEGIN + duplicate pair -> 'E' -> ROLLBACK -> 'I'.
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (20, 1); INSERT INTO {t} VALUES (20, 1);"
            ));
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&t), vec![1, 2]);

            // 8. Explicit commit inside batch commits earlier group; later implicit group rolls back.
            let (msgs, status) = w.simple_query(&format!(
                "BEGIN; INSERT INTO {t} VALUES (3, 1); COMMIT; INSERT INTO {t} VALUES (21, 1); INSERT INTO {t} VALUES (21, 1);"
            ));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), vec![1, 2, 3]);

            // 9. BEGIN after implicit DML promotes the implicit txn to explicit.
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (22, 1); BEGIN; INSERT INTO {t} VALUES (23, 1);"
            ));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 2, 3]);
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&t), vec![1, 2, 3]);

            // 10. Explicit COMMIT/ROLLBACK on implicit group & connection reuse.
            let (msgs, status) = w.simple_query(&format!(
                "INSERT INTO {t} VALUES (4, 1); COMMIT; INSERT INTO {t} VALUES (24, 1); ROLLBACK;"
            ));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 2, 3, 4]);

            let (msgs, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (5, 1)"));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 2, 3, 4, 5]);
        }

        w.terminate();
        obs.terminate();
        handle.shutdown().expect("shutdown");
    }

    // Restart durability verification across both layouts.
    let db = Database::open(dir.path()).expect("reopen");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("restart");
    let mut obs = WireClient::connect(handle.local_addr());
    for layout in ["row", "column"] {
        assert_eq!(
            obs.query_ids(&format!("ledger_sq_{layout}")),
            vec![1, 2, 3, 4, 5],
            "reopened {layout} table must match committed rows"
        );
    }
    obs.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn extended_query_pipeline_atomicity_flush_sync_and_controls() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db =
            Database::create_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("create");
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .expect("start");
        let addr = handle.local_addr();
        let mut w = WireClient::connect(addr);
        let mut obs = WireClient::connect(addr);

        for layout in ["row", "column"] {
            let t = format!("ledger_ext_{layout}");
            let (msgs, status) = w.simple_query(&format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, qty INT CHECK (qty > 0)) WITH (storage = '{layout}')"
            ));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());

            // 1. Pipeline duplicate pair without intervening Sync rolls back 1st insert.
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (1, 1)"));
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (1, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 2. Flush ('H') delivers read-your-writes without committing; subsequent failure rolls back.
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (1, 1)"));
            w.send_exec_unnamed(&format!("SELECT id FROM {t} ORDER BY id"));
            w.send_flush();
            let mut flush_msgs = Vec::new();
            loop {
                let m = w.read_msg().expect("flush reply");
                let is_second_complete =
                    m.tag == b'C' && flush_msgs.iter().any(|prev: &WireMsg| prev.tag == b'C');
                flush_msgs.push(m);
                if is_second_complete {
                    break;
                }
            }
            assert_eq!(data_rows(&flush_msgs), vec![vec![Some(b"1".to_vec())]]);
            assert_eq!(
                obs.query_ids(&t),
                Vec::<i64>::new(),
                "Flush must not commit implicit pipeline writes"
            );
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (1, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 3. Parse error mid-pipeline rolls back earlier executed insert.
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (2, 1)"));
            w.send_parse("bad_parse", "SELECT * FROM (BROKEN", &[]);
            w.send_bind("", "bad_parse", &[], &[], &[]);
            w.send_execute("", 0);
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42601"));
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 4. Bind error mid-pipeline rolls back earlier executed insert.
            let param_stmt = format!("param_ins_{layout}");
            w.send_parse(
                &param_stmt,
                &format!("INSERT INTO {t} VALUES ($1, 1)"),
                &[23],
            );
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());

            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (3, 1)"));
            w.send_bind("", &param_stmt, &[0], &[Some(b"not_an_int")], &[]);
            w.send_execute("", 0);
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("22P02"));
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 5. Mixed DML+DDL mid-pipeline with a trailing error rolls back both prior insert
            //    and staged DDL atomically; non-transactional CHECKPOINT still fails with 25001.
            let bad_tbl = format!("pipe_never_{layout}");
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (4, 1)"));
            w.send_exec_unnamed(&format!("CREATE TABLE {bad_tbl} (id INT PRIMARY KEY)"));
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (4, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());
            let (probe_msgs, _) = obs.simple_query(&format!("SELECT * FROM {bad_tbl}"));
            assert_eq!(error_sqlstate(&probe_msgs).as_deref(), Some("42P01"));

            // 6. Split-Sync control: first group commits at Sync; later duplicate fails independently.
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (1, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1]);

            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (1, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
            assert_eq!(obs.query_ids(&t), vec![1]);

            // 7. Explicit BEGIN + pipeline failure -> 'E' -> ROLLBACK -> 'I'.
            w.send_exec_unnamed("BEGIN");
            w.send_sync();
            let (_, status) = w.read_until_ready();
            assert_eq!(status, b'T');

            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (2, 1)"));
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (2, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));

            w.send_exec_unnamed("ROLLBACK");
            w.send_sync();
            let (_, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&t), vec![1]);

            // 8. Successful multi-statement pipeline commits all writes at Sync on the reused conn.
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (2, 1)"));
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (3, 1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 2, 3]);
        }

        w.terminate();
        obs.terminate();
        handle.shutdown().expect("shutdown");
    }

    // Restart durability verification across both layouts.
    let db = Database::open(dir.path()).expect("reopen");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("restart");
    let mut obs = WireClient::connect(handle.local_addr());
    for layout in ["row", "column"] {
        assert_eq!(
            obs.query_ids(&format!("ledger_ext_{layout}")),
            vec![1, 2, 3],
            "reopened {layout} table must preserve split-Sync and pipeline commits only"
        );
    }
    obs.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn implicit_txn_cancellation_and_disconnect_roll_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db =
            Database::create_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("create");
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .expect("start");
        let addr = handle.local_addr();
        let mut obs = WireClient::connect(addr);

        for layout in ["row", "column"] {
            let t = format!("ledger_cd_{layout}");
            let (msgs, status) = obs.simple_query(&format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, qty INT CHECK (qty > 0)) WITH (storage = '{layout}')"
            ));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());

            // 1. Abrupt disconnect after Flush without Sync rolls back implicit pipeline writes.
            {
                let mut c = WireClient::connect(addr);
                c.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (100, 1)"));
                c.send_flush();
                loop {
                    if c.read_msg().expect("reply").tag == b'C' {
                        break;
                    }
                }
                // Drop TCP connection without sending Sync.
            }
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 2. Graceful Terminate ('X') after Flush without Sync rolls back implicit writes.
            {
                let mut c = WireClient::connect(addr);
                c.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (101, 1)"));
                c.send_flush();
                loop {
                    if c.read_msg().expect("reply").tag == b'C' {
                        break;
                    }
                }
                c.terminate();
            }
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 3. CancelRequest during an open implicit pipeline aborts and rolls back at Sync
            // with SQLSTATE 57014, leaving the connection idle and reusable.
            let mut c = WireClient::connect(addr);
            let (pid, key) = c.backend_key.expect("BackendKeyData");
            c.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (102, 1)"));
            c.send_flush();
            loop {
                if c.read_msg().expect("reply").tag == b'C' {
                    break;
                }
            }
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            send_cancel_request(addr, pid, key);

            c.send_sync();
            let (msgs, status) = c.read_until_ready();
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("57014"));
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // Connection remains healthy and reusable after cancellation.
            c.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (103, 1)"));
            c.send_sync();
            let (msgs, status) = c.read_until_ready();
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![103]);
            c.terminate();
        }

        obs.terminate();
        handle.shutdown().expect("shutdown");
    }

    let db = Database::open(dir.path()).expect("reopen");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("restart");
    let mut obs = WireClient::connect(handle.local_addr());
    for layout in ["row", "column"] {
        assert_eq!(obs.query_ids(&format!("ledger_cd_{layout}")), vec![103]);
    }
    obs.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn implicit_txn_dml_copy_pins_and_commit_conflict() {
    let db = Database::in_memory().expect("in_memory");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .expect("start");
    let addr = handle.local_addr();
    let mut w = WireClient::connect(addr);
    let mut w2 = WireClient::connect(addr);
    let mut obs = WireClient::connect(addr);

    let rw_pins = || {
        handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count
    };

    for layout in ["row", "column"] {
        let t = format!("ledger_extra_{layout}");
        let (msgs, status) = w.simple_query(&format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, qty INT CHECK (qty > 0)) WITH (storage = '{layout}')"
        ));
        assert_eq!(status, b'I');
        assert!(error_sqlstate(&msgs).is_none());
        let (_, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (1, 10), (2, 20)"));
        assert_eq!(status, b'I');
        assert_eq!(rw_pins(), 0);

        // 1. UPDATE, DELETE, and TRUNCATE in implicit groups roll back completely on error.
        let (msgs, status) = w.simple_query(&format!(
            "UPDATE {t} SET qty = 99 WHERE id = 1; DELETE FROM {t} WHERE id = 2; INSERT INTO {t} VALUES (1, 1);"
        ));
        assert_eq!(status, b'I');
        assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        let (q_msgs, _) = obs.simple_query(&format!("SELECT qty FROM {t} WHERE id = 1"));
        assert_eq!(data_rows(&q_msgs), vec![vec![Some(b"10".to_vec())]]);
        assert_eq!(rw_pins(), 0);

        let (msgs, status) = w.simple_query(&format!(
            "TRUNCATE TABLE {t}; INSERT INTO {t} VALUES (3, -5);"
        ));
        assert_eq!(status, b'I');
        assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23514"));
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);

        // Explicit BEGIN; TRUNCATE; ROLLBACK; preserves rows too.
        let (_, status) = w.simple_query(&format!("BEGIN; TRUNCATE TABLE {t}; ROLLBACK;"));
        assert_eq!(status, b'I');
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);

        // 2. Non-transactional controls without prior DML in multi-statement Simple Query.
        for sql in [
            "SELECT 1; DISCARD ALL;".to_owned(),
            "SELECT 1; CHECKPOINT;".to_owned(),
            format!("INSERT INTO {t} VALUES (3, 1); RELEASE SAVEPOINT s;"),
            format!("INSERT INTO {t} VALUES (4, 1); ROLLBACK TO SAVEPOINT s;"),
        ] {
            let (msgs, status) = w.simple_query(&sql);
            assert_eq!(status, b'I');
            let code = error_sqlstate(&msgs).expect("expected error");
            assert!(code == "25001" || code == "25P01", "got {code} for {sql}");
            assert_eq!(obs.query_ids(&t), vec![1, 2]);
            assert_eq!(rw_pins(), 0);
        }

        // 3. MVCC pin held across Flush before Sync, and released on Describe/Close error,
        // mid-pipeline CancelRequest at Execute, and Sync commit.
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (10, 1)"));
        w.send_flush();
        loop {
            if w.read_msg().expect("reply").tag == b'C' {
                break;
            }
        }
        assert_eq!(rw_pins(), 1, "implicit txn must hold pin until Sync");
        // Describe error mid-pipeline aborts and releases the pin.
        w.send_describe(b'S', "no_such_stmt");
        w.send_sync();
        let (msgs, status) = w.read_until_ready();
        assert_eq!(status, b'I');
        assert!(error_sqlstate(&msgs).is_some());
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);

        // Close error mid-pipeline aborts and releases the pin.
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (11, 1)"));
        w.send_msg(b'C', b"?bad\0");
        w.send_sync();
        let (msgs, status) = w.read_until_ready();
        assert_eq!(status, b'I');
        assert!(error_sqlstate(&msgs).is_some());
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);

        // CancelRequest caught at a subsequent pipelined Execute skips remaining messages.
        let (pid, key) = w.backend_key.expect("BackendKeyData");
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (12, 1)"));
        w.send_flush();
        loop {
            if w.read_msg().expect("reply").tag == b'C' {
                break;
            }
        }
        send_cancel_request(addr, pid, key);
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (13, 1)"));
        w.send_sync();
        let (msgs, status) = w.read_until_ready();
        assert_eq!(status, b'I');
        assert_eq!(error_sqlstate(&msgs).as_deref(), Some("57014"));
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);

        // 4. Extended Query BEGIN promotion from Implicit to Explicit survives Sync with 'T'.
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (14, 1)"));
        w.send_exec_unnamed("BEGIN");
        w.send_sync();
        let (msgs, status) = w.read_until_ready();
        assert_eq!(status, b'T');
        assert!(error_sqlstate(&msgs).is_none());
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        let (_, status) = w.simple_query("ROLLBACK");
        assert_eq!(status, b'I');
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);

        // 5. Commit-time 40001 (WriteConflict) at Sync rolls back the entire implicit pipeline
        // cleanly with ReadyForQuery('I') and releases the pin (INSERT takes no row lock, ADR-0082).
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (20, 1)"));
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (21, 11)"));
        w.send_flush();
        let mut completes = 0;
        while completes < 2 {
            if w.read_msg().expect("reply").tag == b'C' {
                completes += 1;
            }
        }
        assert_eq!(rw_pins(), 1);
        // Concurrent session inserts row 21 and commits first.
        let (msgs, status) = w2.simple_query(&format!("INSERT INTO {t} VALUES (21, 12)"));
        assert_eq!(status, b'I');
        assert!(error_sqlstate(&msgs).is_none());
        // Now w sends Sync -> first-committer-wins returns 40001 and discards row 20 as well.
        w.send_sync();
        let (msgs, status) = w.read_until_ready();
        assert_eq!(status, b'I');
        assert_eq!(error_sqlstate(&msgs).as_deref(), Some("40001"));
        assert_eq!(obs.query_ids(&t), vec![1, 2, 21]);
        let (q_msgs, _) = obs.simple_query(&format!("SELECT qty FROM {t} WHERE id = 21"));
        assert_eq!(data_rows(&q_msgs), vec![vec![Some(b"12".to_vec())]]);
        let (_, status) = w2.simple_query(&format!("DELETE FROM {t} WHERE id = 21"));
        assert_eq!(status, b'I');
        assert_eq!(rw_pins(), 0);

        // 6. COPY FROM STDIN in an Extended Query pipeline rolls back when followed by a failing
        // statement before Sync.
        let cp_stmt = format!("cp_stmt_{layout}");
        w.send_parse(&cp_stmt, &format!("COPY {t} FROM STDIN"), &[]);
        w.send_bind("", &cp_stmt, &[], &[], &[]);
        w.send_execute("", 0);
        w.send_flush();
        loop {
            let m = w.read_msg().expect("copy in response");
            if m.tag == b'G' {
                break;
            }
        }
        w.send_msg(b'd', b"30\t1\n31\t1\n");
        w.send_msg(b'c', &[]);
        w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (30, 1)"));
        w.send_sync();
        let (msgs, status) = w.read_until_ready();
        assert_eq!(status, b'I');
        assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23505"));
        assert_eq!(obs.query_ids(&t), vec![1, 2]);
        assert_eq!(rw_pins(), 0);
    }

    w.terminate();
    w2.terminate();
    obs.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn quoted_savepoint_case_identity_row_and_column() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db =
            Database::create_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("create");
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .expect("start");
        let addr = handle.local_addr();
        let mut w = WireClient::connect(addr);
        let mut obs = WireClient::connect(addr);

        for layout in ["row", "column"] {
            let t = format!("sp_case_{layout}");
            let (msgs, status) = w.simple_query(&format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, qty INT CHECK (qty > 0)) WITH (storage = '{layout}')"
            ));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());

            // 1. Distinct quoted names: "A" and "a" do NOT collide.
            for sql in [
                "BEGIN".to_owned(),
                format!("INSERT INTO {t} VALUES (1, 1)"),
                r#"SAVEPOINT "A""#.to_owned(),
                format!("INSERT INTO {t} VALUES (2, 1)"),
                r#"SAVEPOINT "a""#.to_owned(),
                format!("INSERT INTO {t} VALUES (3, 1)"),
                r#"ROLLBACK TO "A""#.to_owned(),
                "COMMIT".to_owned(),
            ] {
                let (msgs, _) = w.simple_query(&sql);
                assert!(error_sqlstate(&msgs).is_none(), "failed {sql}: {msgs:?}");
            }
            assert_eq!(obs.query_ids(&t), vec![1]);

            // 2. Unquoted A and a fold to the same identity "a" (inner shadows outer).
            for sql in [
                "BEGIN".to_owned(),
                format!("INSERT INTO {t} VALUES (10, 1)"),
                "SAVEPOINT A".to_owned(),
                format!("INSERT INTO {t} VALUES (11, 1)"),
                "SAVEPOINT a".to_owned(),
                format!("INSERT INTO {t} VALUES (12, 1)"),
                "ROLLBACK TO A".to_owned(),
                "COMMIT".to_owned(),
            ] {
                let (msgs, _) = w.simple_query(&sql);
                assert!(error_sqlstate(&msgs).is_none(), "failed {sql}: {msgs:?}");
            }
            assert_eq!(obs.query_ids(&t), vec![1, 10, 11]);

            // 3. Mixed quoted & unquoted: unquoted A matches "a", while "A" does NOT match A.
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let _ = w.simple_query(&format!("INSERT INTO {t} VALUES (20, 1)"));
            let (msgs, _) = w.simple_query(r#"SAVEPOINT "A""#);
            assert!(error_sqlstate(&msgs).is_none());
            let _ = w.simple_query(&format!("INSERT INTO {t} VALUES (21, 1)"));
            let (msgs, _) = w.simple_query("SAVEPOINT A");
            assert!(error_sqlstate(&msgs).is_none());
            let _ = w.simple_query(&format!("INSERT INTO {t} VALUES (22, 1)"));
            // Unquoted A folded to "a", so ROLLBACK TO "a" matches SAVEPOINT A and discards 22 only.
            let (msgs, status) = w.simple_query(r#"ROLLBACK TO "a""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            // Release inner "a" via unquoted RELEASE A, then confirm unquoted A is gone while "A" remains.
            let (msgs, status) = w.simple_query("RELEASE SAVEPOINT A");
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query("ROLLBACK TO A");
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("3B001"));
            // Recover from aborted 'E' state by rolling back to outer quoted "A" (discards 21).
            let (msgs, status) = w.simple_query(r#"ROLLBACK TO SAVEPOINT "A""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query("COMMIT");
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 10, 11, 20]);

            // 4. Escaped quotes & semicolons inside quoted savepoint names + repeated rollback
            // and rollback after constraint error.
            let (msgs, status) = w.simple_query(&format!(
                r#"BEGIN; SAVEPOINT "sp""A;1"; INSERT INTO {t} VALUES (30, 1); SAVEPOINT "sp""a;1"; INSERT INTO {t} VALUES (31, 1);"#
            ));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            // Release inner "sp""a;1" keeps 31, then ROLLBACK TO "sp""A;1" discards both 30 and 31.
            let (msgs, status) = w.simple_query(r#"RELEASE SAVEPOINT "sp""a;1""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query(r#"ROLLBACK TO "sp""A;1""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            // Repeated rollback to the same savepoint after a write and after a CHECK error.
            let _ = w.simple_query(&format!("INSERT INTO {t} VALUES (32, 1)"));
            let (msgs, status) = w.simple_query(r#"ROLLBACK TO "sp""A;1""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (33, -5)"));
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23514"));
            let (msgs, status) = w.simple_query(r#"ROLLBACK TO "sp""A;1""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let _ = w.simple_query(&format!("INSERT INTO {t} VALUES (34, 1)"));
            let (msgs, status) = w.simple_query(r#"RELEASE "sp""A;1""#);
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query("COMMIT");
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 10, 11, 20, 34]);

            // 5. UTF-8, spaces, SQL keyword quoted names, shadowed RELEASE leaving outer active,
            // and Extended Query quoted savepoint + 'E' -> 'T' recovery.
            for sql in [
                "BEGIN".to_owned(),
                format!("INSERT INTO {t} VALUES (40, 1)"),
                r#"SAVEPOINT "aaaaaaaé""#.to_owned(),
                r#"SAVEPOINT "éééé""#.to_owned(),
                r#"SAVEPOINT "SAVEPOINT""#.to_owned(),
                format!("INSERT INTO {t} VALUES (41, 1)"),
                r#"ROLLBACK TO "éééé""#.to_owned(),
                r#"RELEASE "aaaaaaaé""#.to_owned(),
                "SAVEPOINT A".to_owned(),
                format!("INSERT INTO {t} VALUES (42, 1)"),
                "SAVEPOINT a".to_owned(),
                format!("INSERT INTO {t} VALUES (43, 1)"),
                "RELEASE A".to_owned(),
                r#"ROLLBACK TO "a""#.to_owned(),
                "COMMIT".to_owned(),
            ] {
                let (msgs, _) = w.simple_query(&sql);
                assert!(error_sqlstate(&msgs).is_none(), "failed {sql}: {msgs:?}");
            }
            assert_eq!(obs.query_ids(&t), vec![1, 10, 11, 20, 34, 40]);

            // Extended Query quoted savepoint identity & 'E' -> 'T' recovery.
            w.send_exec_unnamed("BEGIN");
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (50, 1)"));
            w.send_exec_unnamed(r#"SAVEPOINT "Ext Sp""#);
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (51, 1)"));
            w.send_exec_unnamed(r#"SAVEPOINT "ext sp""#);
            w.send_exec_unnamed(&format!("INSERT INTO {t} VALUES (52, -1)"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("23514"));

            // Wrong-case unquoted/quoted target returns 3B001 and stays in 'E'.
            w.send_exec_unnamed(r#"ROLLBACK TO "EXT SP""#);
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("3B001"));

            // Exact-case "Ext Sp" rolls back 51 and 52 and recovers 'E' -> 'T'.
            w.send_exec_unnamed(r#"ROLLBACK TO "Ext Sp""#);
            w.send_exec_unnamed("COMMIT");
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(obs.query_ids(&t), vec![1, 10, 11, 20, 34, 40, 50]);

            // 6. Malformed savepoint names are rejected cleanly across SAVEPOINT/RELEASE/ROLLBACK TO.
            for bad in [
                r#"SAVEPOINT """#,
                r#"SAVEPOINT "a" "b""#,
                r#"SAVEPOINT "unterminated"#,
                r#"SAVEPOINT a"b""#,
                "SAVEPOINT 123",
                "SAVEPOINT a;b",
                r#"RELEASE """#,
                r#"ROLLBACK TO "a"b"#,
            ] {
                let (_, _) = w.simple_query("BEGIN");
                let (msgs, status) = w.simple_query(bad);
                assert_eq!(status, b'E');
                assert!(error_sqlstate(&msgs).is_some(), "expected error for {bad}");
                let (_, status) = w.simple_query("ROLLBACK");
                assert_eq!(status, b'I');
            }
        }

        w.terminate();
        obs.terminate();
        handle.shutdown().expect("shutdown");
    }

    // Reopen on disk and verify identical committed rows on both layouts.
    let db = Database::open(dir.path()).expect("reopen");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("restart");
    let mut obs = WireClient::connect(handle.local_addr());
    for layout in ["row", "column"] {
        assert_eq!(
            obs.query_ids(&format!("sp_case_{layout}")),
            vec![1, 10, 11, 20, 34, 40, 50],
            "reopened {layout} table must preserve exact savepoint rollback outcomes"
        );
    }
    obs.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn explicit_txn_mixed_ddl_never_commits_prior_dml_row() {
    run_explicit_txn_mixed_ddl_never_commits_prior_dml("row", "");
}

#[test]
fn explicit_txn_mixed_ddl_never_commits_prior_dml_column() {
    run_explicit_txn_mixed_ddl_never_commits_prior_dml("column", " WITH (storage = 'column')");
}

fn run_explicit_txn_mixed_ddl_never_commits_prior_dml(layout: &str, with_clause: &str) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    {
        let db =
            Database::create_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("create");
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .expect("start");
        let rw_pins = || {
            handle
                .database_metrics()
                .engine
                .retention
                .ages
                .read_write
                .count
        };
        let addr = handle.local_addr();
        let mut w = WireClient::connect(addr);
        let mut obs = WireClient::connect(addr);

        {
            let t = format!("ddl_mix_{layout}");
            let (_, status) = w.simple_query(&format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, qty INT){with_clause}"
            ));
            assert_eq!(status, b'I');

            // 1. BEGIN; INSERT; CREATE TABLE <duplicate>; ROLLBACK -> 42P07, 0 rows committed.
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (1, 10)"));
            assert_eq!(status, b'T');
            let (msgs, status) = w.simple_query(&format!("CREATE TABLE {t} (id INT PRIMARY KEY)"));
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P07"));
            assert_eq!(rw_pins(), 0, "aborted txn without savepoints must drop pin");
            let (msgs, status) = w.simple_query("SELECT 1");
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("25P02"));
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());

            // 2. BEGIN; INSERT; CREATE TABLE <fresh>; INSERT INTO <fresh>; ROLLBACK ->
            //    visible inside txn before ROLLBACK, neither row nor table exists after ROLLBACK
            //    or after COMMIT on an aborted txn.
            let fresh = format!("ddl_never_created_{layout}");
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (2, 20)"));
            assert_eq!(status, b'T');
            let (msgs, status) = w.simple_query(&format!(
                "CREATE TABLE {fresh} (id INT PRIMARY KEY){with_clause}"
            ));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query(&format!("INSERT INTO {fresh} VALUES (77)"));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (q_msgs, status) = w.simple_query(&format!("SELECT id FROM {fresh}"));
            assert_eq!(status, b'T');
            assert_eq!(data_rows(&q_msgs), vec![vec![Some(b"77".to_vec())]]);
            // Invisible to concurrent observer before COMMIT.
            let (obs_msgs, _) = obs.simple_query(&format!("SELECT * FROM {fresh}"));
            assert_eq!(error_sqlstate(&obs_msgs).as_deref(), Some("42P01"));
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());
            let (msgs, status) = obs.simple_query(&format!("SELECT * FROM {fresh}"));
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P01"));

            // 3. All 5 catalog DDL statements (ALTER, CREATE INDEX, DROP INDEX, DROP TABLE)
            //    interleaved with INSERT/UPDATE/DELETE/TRUNCATE/COPY inside BEGIN ... ROLLBACK
            //    leave the database completely untouched on ROLLBACK.
            let keep_idx = format!("idx_keep_{layout}");
            let (_, status) = w.simple_query(&format!("CREATE INDEX {keep_idx} ON {t} (qty)"));
            assert_eq!(status, b'I');

            for ddl in [
                format!("ALTER TABLE {t} ADD COLUMN extra INT DEFAULT 5"),
                format!("CREATE INDEX idx_never_{layout} ON {t} (qty)"),
                format!("DROP INDEX {keep_idx}"),
                format!("DROP TABLE {t}"),
            ] {
                let (_, status) = w.simple_query("BEGIN");
                assert_eq!(status, b'T');
                let (_, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (3, 30)"));
                assert_eq!(status, b'T');
                let (msgs, status) = w.simple_query(&ddl);
                assert_eq!(status, b'T', "ddl={ddl}");
                assert!(error_sqlstate(&msgs).is_none(), "ddl={ddl}");
                let (_, status) = w.simple_query("ROLLBACK");
                assert_eq!(status, b'I');
                assert_eq!(obs.query_ids(&t), Vec::<i64>::new());
            }
            // Verify ALTER/CREATE INDEX/DROP INDEX/DROP TABLE were completely rolled back.
            let (msgs, _) = obs.simple_query(&format!("SELECT extra FROM {t}"));
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42703"));
            let (msgs, _) = obs.simple_query(&format!(
                "SELECT indexname FROM pg_indexes WHERE indexname = 'idx_never_{layout}'"
            ));
            assert!(data_rows(&msgs).is_empty(), "idx_never must not exist");
            let (msgs, _) = obs.simple_query(&format!("DROP INDEX idx_never_{layout}"));
            assert!(error_sqlstate(&msgs).is_some());
            let (msgs, status) = obs.simple_query(&format!("DROP INDEX {keep_idx}"));
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());

            // Non-INSERT preceding DML (UPDATE, DELETE, TRUNCATE) + DDL + ROLLBACK restores state.
            let seed_t = format!("ddl_dml_seed_{layout}");
            let (_, status) = w.simple_query(&format!(
                "CREATE TABLE {seed_t} (id INT PRIMARY KEY, qty INT){with_clause}; \
                 INSERT INTO {seed_t} VALUES (1, 100);"
            ));
            assert_eq!(status, b'I');
            for dml in [
                format!("UPDATE {seed_t} SET qty = 999 WHERE id = 1"),
                format!("DELETE FROM {seed_t} WHERE id = 1"),
                format!("TRUNCATE {seed_t}"),
            ] {
                let (_, status) = w.simple_query("BEGIN");
                assert_eq!(status, b'T');
                let (_, status) = w.simple_query(&dml);
                assert_eq!(status, b'T', "dml={dml}");
                let (msgs, status) =
                    w.simple_query(&format!("CREATE TABLE {fresh} (id INT PRIMARY KEY)"));
                assert_eq!(status, b'T', "dml={dml}");
                assert!(error_sqlstate(&msgs).is_none(), "dml={dml}");
                let (_, status) = w.simple_query("ROLLBACK");
                assert_eq!(status, b'I');
                let (q_msgs, _) = obs.simple_query(&format!("SELECT id, qty FROM {seed_t}"));
                assert_eq!(
                    data_rows(&q_msgs),
                    vec![vec![Some(b"1".to_vec()), Some(b"100".to_vec())]],
                    "dml={dml} must roll back cleanly"
                );
                let (probe, _) = obs.simple_query(&format!("SELECT * FROM {fresh}"));
                assert_eq!(error_sqlstate(&probe).as_deref(), Some("42P01"));
            }

            // COPY FROM STDIN followed by DDL inside explicit txn rolls back atomically.
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            w.send_msg(b'Q', format!("COPY {t} FROM STDIN\0").as_bytes());
            assert_eq!(w.read_msg().expect("CopyIn").tag, b'G');
            w.send_msg(b'd', b"6\t60\n");
            w.send_msg(b'c', &[]);
            let (_, status) = w.read_until_ready();
            assert_eq!(status, b'T');
            let (msgs, status) =
                w.simple_query(&format!("CREATE TABLE {fresh} (id INT PRIMARY KEY)"));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&t), Vec::<i64>::new());
            let (probe, _) = obs.simple_query(&format!("SELECT * FROM {fresh}"));
            assert_eq!(error_sqlstate(&probe).as_deref(), Some("42P01"));

            // 4. SAVEPOINT + DDL + ROLLBACK TO SAVEPOINT: rolls back staged CREATE TABLE / DROP TABLE
            //    and inner INSERT while preserving outer INSERT on COMMIT.
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (10, 100)"));
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query("SAVEPOINT sp1");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!("INSERT INTO {t} VALUES (11, 110)"));
            assert_eq!(status, b'T');
            let (msgs, status) =
                w.simple_query(&format!("CREATE TABLE {fresh} (id INT PRIMARY KEY)"));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query(&format!("DROP TABLE {t}"));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            assert_eq!(rw_pins(), 1);
            let (_, status) = w.simple_query("ROLLBACK TO SAVEPOINT sp1");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query("COMMIT");
            assert_eq!(status, b'I');
            assert_eq!(rw_pins(), 0);
            assert_eq!(obs.query_ids(&t), vec![10]);
            let (msgs, _) = obs.simple_query(&format!("SELECT * FROM {fresh}"));
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P01"));

            // 5. Full ORM migration pattern in one atomic txn: CREATE parent + CREATE child
            //    referencing parent + CREATE UNIQUE INDEX + INSERT + ALTER TABLE ADD COLUMN +
            //    SELECT + COMMIT (and concurrent DDL FCW 40001).
            let mig_a = format!("orm_a_{layout}");
            let mig_b = format!("orm_b_{layout}");
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (msgs, status) = w.simple_query("SELECT 1");
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query(&format!(
                "CREATE TABLE {mig_a} (id INT PRIMARY KEY, v INT){with_clause}"
            ));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) = w.simple_query(&format!(
                "CREATE TABLE {mig_b} (id INT PRIMARY KEY, a_id INT REFERENCES {mig_a}(id)){with_clause}"
            ));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (msgs, status) =
                w.simple_query(&format!("CREATE UNIQUE INDEX idx_{mig_a}_v ON {mig_a} (v)"));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (_, status) = w.simple_query(&format!("INSERT INTO {mig_a} VALUES (1, 42)"));
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!("INSERT INTO {mig_b} VALUES (10, 1)"));
            assert_eq!(status, b'T');
            let (msgs, status) = w.simple_query(&format!(
                "ALTER TABLE {mig_a} ADD COLUMN tag TEXT DEFAULT 'v1'"
            ));
            assert_eq!(status, b'T');
            assert!(error_sqlstate(&msgs).is_none());
            let (q_msgs, status) = w.simple_query(&format!("SELECT id, v, tag FROM {mig_a}"));
            assert_eq!(status, b'T');
            assert_eq!(
                data_rows(&q_msgs),
                vec![vec![
                    Some(b"1".to_vec()),
                    Some(b"42".to_vec()),
                    Some(b"v1".to_vec()),
                ]]
            );
            let (_, status) = w.simple_query("COMMIT");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&mig_a), vec![1]);
            assert_eq!(obs.query_ids(&mig_b), vec![10]);

            // A described prepared statement whose result a staged ALTER TABLE changes fails
            // (`0A000`, as in PostgreSQL) instead of describing or sending other columns, and
            // describes as before once the ALTER rolls back.
            let prep_name = format!("prep_{layout}");
            w.send_parse(&prep_name, &format!("SELECT * FROM {mig_a}"), &[]);
            w.send_describe(b'S', &prep_name);
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs).is_none());
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!(
                "ALTER TABLE {mig_a} ADD COLUMN ephemeral INT DEFAULT 0"
            ));
            assert_eq!(status, b'T');
            w.send_describe(b'S', &prep_name);
            w.send_sync();
            let (msgs_in_tx, status) = w.read_until_ready();
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs_in_tx).as_deref(), Some("0A000"));
            assert!(!msgs_in_tx.iter().any(|m| m.tag == b'T'));
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            w.send_describe(b'S', &prep_name);
            w.send_sync();
            let (msgs_after_rb, status) = w.read_until_ready();
            assert_eq!(status, b'I');
            let row_desc_after_rb = msgs_after_rb
                .iter()
                .find(|m| m.tag == b'T')
                .expect("RowDescription after rollback");
            assert_eq!(
                i16::from_be_bytes([row_desc_after_rb.body[0], row_desc_after_rb.body[1]]),
                3,
                "Describe after ROLLBACK must not serve rolled-back column"
            );

            // Concurrent DDL FCW: two transactions both stage DDL -> first commits, second gets 40001.
            let mig_c = format!("orm_c_{layout}");
            let mig_d = format!("orm_d_{layout}");
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (_, status) = obs.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (_, status) = w.simple_query(&format!(
                "CREATE TABLE {mig_c} (id INT PRIMARY KEY){with_clause}"
            ));
            assert_eq!(status, b'T');
            let (_, status) = obs.simple_query(&format!(
                "CREATE TABLE {mig_d} (id INT PRIMARY KEY){with_clause}"
            ));
            assert_eq!(status, b'T');
            let (msgs_ok, status) = obs.simple_query("COMMIT");
            assert_eq!(status, b'I');
            assert!(error_sqlstate(&msgs_ok).is_none());
            let (msgs_conflict, status) = w.simple_query("COMMIT");
            assert_eq!(status, b'I');
            assert_eq!(error_sqlstate(&msgs_conflict).as_deref(), Some("40001"));
            let (probe_c, _) = obs.simple_query(&format!("SELECT * FROM {mig_c}"));
            assert_eq!(error_sqlstate(&probe_c).as_deref(), Some("42P01"));
            assert_eq!(obs.query_ids(&mig_d), Vec::<i64>::new());

            // 6. Failing DDL inside an explicit transaction returns 42P07, transitions to 'E',
            //    and holds zero MVCC pins (both Simple and Extended Query).
            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            let (msgs, status) =
                w.simple_query(&format!("CREATE TABLE {mig_a} (id INT PRIMARY KEY)"));
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P07"));
            assert_eq!(rw_pins(), 0);
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');

            let (_, status) = w.simple_query("BEGIN");
            assert_eq!(status, b'T');
            w.send_exec_unnamed(&format!("CREATE TABLE {mig_a} (id INT PRIMARY KEY)"));
            w.send_exec_unnamed(&format!("INSERT INTO {mig_a} VALUES (2, 99, 'x')"));
            w.send_sync();
            let (msgs, status) = w.read_until_ready();
            assert_eq!(status, b'E');
            assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P07"));
            assert_eq!(rw_pins(), 0);
            let (_, status) = w.simple_query("ROLLBACK");
            assert_eq!(status, b'I');
            assert_eq!(obs.query_ids(&mig_a), vec![1]);
        }

        w.terminate();
        obs.terminate();
        handle.shutdown().expect("shutdown");
    }

    // Reopen on disk and verify committed rows, staged DDL+DML durability, and absence of
    // rolled-back/conflicted tables on this layout.
    let db = Database::open_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("reopen");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("restart");
    let mut obs = WireClient::connect(handle.local_addr());
    assert_eq!(obs.query_ids(&format!("ddl_mix_{layout}")), vec![10]);
    assert_eq!(obs.query_ids(&format!("orm_a_{layout}")), vec![1]);
    assert_eq!(obs.query_ids(&format!("orm_b_{layout}")), vec![10]);
    assert_eq!(obs.query_ids(&format!("orm_d_{layout}")), Vec::<i64>::new());
    let (msgs, _) = obs.simple_query(&format!("SELECT * FROM orm_c_{layout}"));
    assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P01"));
    let (msgs, _) = obs.simple_query(&format!("SELECT * FROM ddl_never_created_{layout}"));
    assert_eq!(error_sqlstate(&msgs).as_deref(), Some("42P01"));
    obs.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn implicit_txn_set_reset_reverts_on_abort_simple_and_extended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(dir.path(), rizzdb::DatabaseConfig::embedded()).expect("create");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("start");
    let mut w = WireClient::connect(handle.local_addr());

    let show_app = |c: &mut WireClient| -> String {
        let (msgs, status) = c.simple_query("SHOW application_name");
        assert_eq!(status, b'I');
        let rows = data_rows(&msgs);
        String::from_utf8(rows[0][0].clone().expect("non-null")).expect("utf8")
    };

    let (_, status) = w.simple_query("SET application_name = 'base_app'");
    assert_eq!(status, b'I');
    assert_eq!(show_app(&mut w), "base_app");

    // 1. Simple Query multi-statement implicit txn: `SET` followed by error must revert `SET`.
    let (msgs, status) = w.simple_query("SET application_name = 'leaked_simple'; SELECT 1 / 0;");
    assert_eq!(status, b'I');
    assert_eq!(error_sqlstate(&msgs).as_deref(), Some("22012"));
    assert_eq!(show_app(&mut w), "base_app");

    // 2. Simple Query multi-statement implicit txn: `RESET` followed by error must revert `RESET`.
    let (msgs, status) = w.simple_query("RESET application_name; SELECT 1 / 0;");
    assert_eq!(status, b'I');
    assert_eq!(error_sqlstate(&msgs).as_deref(), Some("22012"));
    assert_eq!(show_app(&mut w), "base_app");

    // 3. Extended Query pipeline: `SET` followed by error before `Sync` must revert `SET`.
    w.send_exec_unnamed("SET application_name = 'leaked_ext'");
    w.send_exec_unnamed("SELECT 1 / 0");
    w.send_sync();
    let (msgs, status) = w.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(error_sqlstate(&msgs).as_deref(), Some("22012"));
    assert_eq!(show_app(&mut w), "base_app");

    // 4. Extended Query pipeline: `RESET` followed by error before `Sync` must revert `RESET`.
    w.send_exec_unnamed("RESET application_name");
    w.send_exec_unnamed("SELECT 1 / 0");
    w.send_sync();
    let (msgs, status) = w.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(error_sqlstate(&msgs).as_deref(), Some("22012"));
    assert_eq!(show_app(&mut w), "base_app");

    w.terminate();
    handle.shutdown().expect("shutdown");
}
