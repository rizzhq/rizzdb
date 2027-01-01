//! End-to-end pgwire SQL tests for row locks: `SELECT ... FOR UPDATE | FOR NO KEY UPDATE |
//! FOR SHARE | FOR KEY SHARE [OF ...] [NOWAIT | SKIP LOCKED]`, `lock_timeout`, `55P03`, `40P01`,
//! first-statement snapshot refresh vs. second-statement `40001`, savepoint retention, and
//! concurrent counter serialization (`ADR-0082`).
#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rizzdb::Database;
use rizzdb_server::{Server, ServerConfig};

struct PgClient {
    stream: TcpStream,
}

struct QueryOutcome {
    rows: Vec<Vec<Option<String>>>,
    error_code: Option<String>,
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

    fn query(&mut self, sql: &str) -> QueryOutcome {
        let mut buf = Vec::with_capacity(sql.len() + 6);
        buf.push(b'Q');
        buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
        buf.extend_from_slice(sql.as_bytes());
        buf.push(0);
        self.stream.write_all(&buf).unwrap();
        self.stream.flush().unwrap();

        let mut rows = Vec::new();
        let mut error_code = None;
        loop {
            let (tag, body) = self.read_msg();
            match tag {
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
                        let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
                        if ftype == b'C' {
                            error_code =
                                Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = end + 1;
                    }
                }
                b'Z' => break,
                _ => {}
            }
        }
        QueryOutcome { rows, error_code }
    }
}

fn start_server() -> rizzdb_server::ServerHandle {
    let db = Database::in_memory().expect("in_memory");
    Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("start")
}

#[test]
fn select_for_update_share_nowait_skip_locked_and_lock_timeout() {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);

    assert!(
        c1.query("CREATE TABLE jobs (id INT PRIMARY KEY, state TEXT)")
            .error_code
            .is_none()
    );
    assert!(
        c1.query("INSERT INTO jobs VALUES (1, 'ready'), (2, 'ready'), (3, 'ready')")
            .error_code
            .is_none()
    );

    // SHOW / SET / RESET lock_timeout GUC.
    let show0 = c2.query("SHOW lock_timeout");
    assert_eq!(show0.rows, vec![vec![Some("0".to_owned())]]);
    assert!(c2.query("SET lock_timeout = '80ms'").error_code.is_none());
    let show1 = c2.query("SHOW lock_timeout");
    assert_eq!(show1.rows, vec![vec![Some("80ms".to_owned())]]);

    // c1 locks row 1 with FOR UPDATE (also exercises FOR NO KEY UPDATE / OF).
    assert!(c1.query("BEGIN").error_code.is_none());
    let locked1 = c1.query("SELECT id FROM jobs WHERE id = 1 FOR UPDATE OF jobs");
    assert!(locked1.error_code.is_none());
    assert_eq!(locked1.rows, vec![vec![Some("1".to_owned())]]);

    // c2 NOWAIT fails immediately with 55P03.
    let nowait = c2.query("SELECT id FROM jobs WHERE id = 1 FOR UPDATE NOWAIT");
    assert_eq!(nowait.error_code.as_deref(), Some("55P03"));

    // c2 lock_timeout expires with 55P03.
    let timed = c2.query("SELECT id FROM jobs WHERE id = 1 FOR NO KEY UPDATE");
    assert_eq!(timed.error_code.as_deref(), Some("55P03"));

    // c2 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED skips locked row 1 and returns row 2!
    let skip = c2.query("SELECT id FROM jobs ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED");
    assert!(skip.error_code.is_none());
    assert_eq!(skip.rows, vec![vec![Some("2".to_owned())]]);

    // Savepoint rollback in c1 retains locks on row 1 (ADR-0082).
    assert!(c1.query("SAVEPOINT sp1").error_code.is_none());
    assert!(
        c1.query("SELECT id FROM jobs WHERE id = 3 FOR UPDATE")
            .error_code
            .is_none()
    );
    assert!(c1.query("ROLLBACK TO SAVEPOINT sp1").error_code.is_none());
    let still_locked = c2.query("SELECT id FROM jobs WHERE id = 3 FOR UPDATE NOWAIT");
    assert_eq!(still_locked.error_code.as_deref(), Some("55P03"));

    assert!(c1.query("COMMIT").error_code.is_none());

    // Shared locks (FOR SHARE / FOR KEY SHARE) coexist between c1 and c2, but block FOR UPDATE NOWAIT.
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("SELECT id FROM jobs WHERE id = 1 FOR SHARE")
            .error_code
            .is_none()
    );
    assert!(
        c2.query("SELECT id FROM jobs WHERE id = 1 FOR KEY SHARE NOWAIT")
            .error_code
            .is_none()
    );
    let mut c3 = PgClient::connect(addr);
    assert_eq!(
        c3.query("SELECT id FROM jobs WHERE id = 1 FOR UPDATE NOWAIT")
            .error_code
            .as_deref(),
        Some("55P03")
    );
    assert!(c1.query("COMMIT").error_code.is_none());
    assert!(c2.query("COMMIT").error_code.is_none());

    // RESET lock_timeout restores 0.
    assert!(c2.query("RESET lock_timeout").error_code.is_none());
    assert_eq!(
        c2.query("SHOW lock_timeout").rows,
        vec![vec![Some("0".to_owned())]]
    );
}

#[test]
fn first_statement_refreshes_snapshot_after_wait_while_second_statement_fails_40001() {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);

    assert!(
        c1.query("CREATE TABLE accounts (id INT PRIMARY KEY, bal INT)")
            .error_code
            .is_none()
    );
    assert!(
        c1.query("INSERT INTO accounts VALUES (1, 100)")
            .error_code
            .is_none()
    );

    // 1. First statement of an explicit BEGIN waits for c1 to commit, refreshes its snapshot,
    //    and observes c1's updated balance (150).
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("UPDATE accounts SET bal = 150 WHERE id = 1")
            .error_code
            .is_none()
    );

    assert!(c2.query("BEGIN").error_code.is_none());
    let t2 = std::thread::spawn(move || {
        let res = c2.query("SELECT bal FROM accounts WHERE id = 1 FOR UPDATE");
        let _ = c2.query("COMMIT");
        (c2, res)
    });
    std::thread::sleep(Duration::from_millis(40));
    assert!(c1.query("COMMIT").error_code.is_none());

    let (mut c2, res) = t2.join().unwrap();
    assert!(
        res.error_code.is_none(),
        "expected Ok, got {:?}",
        res.error_code
    );
    assert_eq!(res.rows, vec![vec![Some("150".to_owned())]]);

    // 2. Second statement after an earlier SELECT in BEGIN fails with 40001 after waiting.
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("UPDATE accounts SET bal = 200 WHERE id = 1")
            .error_code
            .is_none()
    );

    assert!(c2.query("BEGIN").error_code.is_none());
    // Earlier statement uses the snapshot (bal = 150).
    assert_eq!(
        c2.query("SELECT bal FROM accounts WHERE id = 1").rows,
        vec![vec![Some("150".to_owned())]]
    );
    let t2 = std::thread::spawn(move || {
        let res = c2.query("SELECT bal FROM accounts WHERE id = 1 FOR UPDATE");
        let _ = c2.query("ROLLBACK");
        res
    });
    std::thread::sleep(Duration::from_millis(40));
    assert!(c1.query("COMMIT").error_code.is_none());

    let res = t2.join().unwrap();
    assert_eq!(res.error_code.as_deref(), Some("40001"));
}

#[test]
fn sql_deadlock_returns_40p01_and_concurrent_counter_updates_serialize() {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut setup = PgClient::connect(addr);
    assert!(
        setup
            .query("CREATE TABLE counters (id INT PRIMARY KEY, n INT)")
            .error_code
            .is_none()
    );
    assert!(
        setup
            .query("INSERT INTO counters VALUES (1, 0), (2, 0)")
            .error_code
            .is_none()
    );

    // 1. Two-session deadlock returns 40P01 immediately.
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("SELECT id FROM counters WHERE id = 1 FOR UPDATE")
            .error_code
            .is_none()
    );
    assert!(
        c2.query("SELECT id FROM counters WHERE id = 2 FOR UPDATE")
            .error_code
            .is_none()
    );

    let h1 = std::thread::spawn(move || {
        let r = c1.query("SELECT id FROM counters WHERE id = 2 FOR UPDATE");
        let _ = c1.query("ROLLBACK");
        r.error_code
    });
    let h2 = std::thread::spawn(move || {
        let r = c2.query("SELECT id FROM counters WHERE id = 1 FOR UPDATE");
        let _ = c2.query("ROLLBACK");
        r.error_code
    });
    let e1 = h1.join().unwrap();
    let e2 = h2.join().unwrap();
    let deadlocks = [&e1, &e2]
        .iter()
        .filter(|e| e.as_deref() == Some("40P01"))
        .count();
    assert_eq!(
        deadlocks, 1,
        "expected 1 deadlock (40P01), got {e1:?} / {e2:?}"
    );

    // 2. Concurrent autocommit counter increments on the same hot row serialize without lost
    //    updates (ADR-0082: first-statement snapshot refresh after waiting).
    const WRITERS: usize = 6;
    const INCREMENTS: usize = 10;
    let mut handles = Vec::new();
    for _ in 0..WRITERS {
        handles.push(std::thread::spawn(move || {
            let mut c = PgClient::connect(addr);
            for _ in 0..INCREMENTS {
                let r = c.query("UPDATE counters SET n = n + 1 WHERE id = 1");
                assert!(
                    r.error_code.is_none(),
                    "autocommit counter increment failed: {:?}",
                    r.error_code
                );
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let final_n = setup.query("SELECT n FROM counters WHERE id = 1");
    assert_eq!(
        final_n.rows,
        vec![vec![Some((WRITERS * INCREMENTS).to_string())]]
    );
}

impl PgClient {
    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as u32;
        self.stream.write_all(&[tag]).unwrap();
        self.stream.write_all(&len.to_be_bytes()).unwrap();
        self.stream.write_all(body).unwrap();
    }

    fn send_copy_from_stdin(&mut self, sql: &str, payload: &[u8]) -> Option<String> {
        let mut buf = Vec::with_capacity(sql.len() + 6);
        buf.push(b'Q');
        buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
        buf.extend_from_slice(sql.as_bytes());
        buf.push(0);
        self.stream.write_all(&buf).unwrap();
        self.stream.flush().unwrap();

        let (tag, _) = self.read_msg();
        assert_eq!(tag, b'G', "expected CopyInResponse ('G')");
        self.send_msg(b'd', payload);
        self.send_msg(b'c', &[]);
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
                        let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
                        if ftype == b'C' {
                            error_code =
                                Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = end + 1;
                    }
                }
                b'Z' => break,
                _ => {}
            }
        }
        error_code
    }

    fn query_status(&mut self, sql: &str) -> (QueryOutcome, u8) {
        let mut buf = Vec::with_capacity(sql.len() + 6);
        buf.push(b'Q');
        buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
        buf.extend_from_slice(sql.as_bytes());
        buf.push(0);
        self.stream.write_all(&buf).unwrap();
        self.stream.flush().unwrap();

        let mut rows = Vec::new();
        let mut error_code = None;
        let ready;
        loop {
            let (tag, body) = self.read_msg();
            match tag {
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
                        let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
                        if ftype == b'C' {
                            error_code =
                                Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = end + 1;
                    }
                }
                b'Z' => {
                    ready = body[0];
                    break;
                }
                _ => {}
            }
        }
        (QueryOutcome { rows, error_code }, ready)
    }

    fn send_extended_exec(&mut self, sql: &str) {
        let mut p = Vec::new();
        p.push(0);
        p.extend_from_slice(sql.as_bytes());
        p.push(0);
        p.extend_from_slice(&0i16.to_be_bytes());
        self.send_msg(b'P', &p);
        let mut b = Vec::new();
        b.push(0);
        b.push(0);
        b.extend_from_slice(&0i16.to_be_bytes());
        b.extend_from_slice(&0i16.to_be_bytes());
        b.extend_from_slice(&0i16.to_be_bytes());
        self.send_msg(b'B', &b);
        let mut e = Vec::new();
        e.push(0);
        e.extend_from_slice(&0i32.to_be_bytes());
        self.send_msg(b'E', &e);
    }
}

#[test]
fn copy_from_stdin_and_savepoint_forbid_lock_retry_and_preserve_session_health() {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);

    assert!(
        c1.query("CREATE TABLE items (id INT PRIMARY KEY, v INT)")
            .error_code
            .is_none()
    );
    assert!(
        c1.query("CREATE TABLE log (id INT PRIMARY KEY, note TEXT)")
            .error_code
            .is_none()
    );
    assert!(
        c1.query("INSERT INTO items VALUES (1, 10)")
            .error_code
            .is_none()
    );

    // 1. BEGIN; COPY log FROM STDIN; UPDATE items ... (blocked on c1 which commits) MUST return
    //    40001 instead of silently rolling back COPY rows to a fresh snapshot and committing!
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("UPDATE items SET v = 20 WHERE id = 1")
            .error_code
            .is_none()
    );

    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(
        c2.send_copy_from_stdin("COPY log FROM STDIN", b"1\tcopied-row\n")
            .is_none()
    );

    let t2 = std::thread::spawn(move || {
        let (res, ready) = c2.query_status("UPDATE items SET v = 30 WHERE id = 1");
        let _ = c2.query("ROLLBACK");
        (c2, res, ready)
    });
    std::thread::sleep(Duration::from_millis(40));
    assert!(c1.query("COMMIT").error_code.is_none());

    let (mut c2, res, ready) = t2.join().unwrap();
    assert_eq!(res.error_code.as_deref(), Some("40001"));
    assert_eq!(ready, b'E');
    assert_eq!(c1.query("SELECT id FROM log").rows, Vec::<Vec<_>>::new());

    // 2. BEGIN; SAVEPOINT s; UPDATE items ... (blocked on c1 which commits) MUST return 40001
    //    cleanly without panicking, and ROLLBACK TO SAVEPOINT s MUST recover 'E' -> 'T'.
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("UPDATE items SET v = 40 WHERE id = 1")
            .error_code
            .is_none()
    );

    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(c2.query("SAVEPOINT s").error_code.is_none());
    let t2 = std::thread::spawn(move || {
        let (res, ready) = c2.query_status("UPDATE items SET v = 50 WHERE id = 1");
        (c2, res, ready)
    });
    std::thread::sleep(Duration::from_millis(40));
    assert!(c1.query("COMMIT").error_code.is_none());

    let (mut c2, res, ready) = t2.join().unwrap();
    assert_eq!(res.error_code.as_deref(), Some("40001"));
    assert_eq!(ready, b'E');

    let (rb, rb_ready) = c2.query_status("ROLLBACK TO SAVEPOINT s");
    assert!(
        rb.error_code.is_none(),
        "rollback to sp failed: {:?}",
        rb.error_code
    );
    assert_eq!(rb_ready, b'T');
    assert!(
        c2.query("INSERT INTO log VALUES (2, 'after-sp')")
            .error_code
            .is_none()
    );
    assert!(c2.query("COMMIT").error_code.is_none());
    assert_eq!(
        c1.query("SELECT id, note FROM log ORDER BY id").rows,
        vec![vec![Some("2".to_owned()), Some("after-sp".to_owned())]]
    );
}

#[test]
fn copy_from_stdin_ignores_unrelated_ddl_but_rejects_target_table_ddl() {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);

    assert!(
        c1.query("CREATE TABLE bulk_t (id INT PRIMARY KEY, v TEXT)")
            .error_code
            .is_none()
    );

    // Helper: open COPY FROM STDIN, pause after 'G' so c2 can execute DDL, then send rows + 'c'.
    let run_copy_with_concurrent_ddl = |copy_client: &mut PgClient,
                                        ddl_client: &mut PgClient,
                                        ddl_sql: &str,
                                        num_rows: usize|
     -> Option<String> {
        let sql = "COPY bulk_t (id, v) FROM STDIN";
        let mut buf = Vec::with_capacity(sql.len() + 6);
        buf.push(b'Q');
        buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
        buf.extend_from_slice(sql.as_bytes());
        buf.push(0);
        copy_client.stream.write_all(&buf).unwrap();
        copy_client.stream.flush().unwrap();

        let (tag, _) = copy_client.read_msg();
        assert_eq!(tag, b'G', "expected CopyInResponse");

        assert!(
            ddl_client.query(ddl_sql).error_code.is_none(),
            "concurrent DDL {ddl_sql} failed"
        );

        let mut payload = String::new();
        for i in 0..num_rows {
            payload.push_str(&format!("{}\tv{i}\n", i + 1));
        }
        copy_client.send_msg(b'd', payload.as_bytes());
        copy_client.send_msg(b'c', &[]);
        copy_client.stream.flush().unwrap();

        let mut error_code = None;
        loop {
            let (tag, body) = copy_client.read_msg();
            match tag {
                b'E' => {
                    let mut pos = 0;
                    while pos < body.len() && body[pos] != 0 {
                        let ftype = body[pos];
                        pos += 1;
                        let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
                        if ftype == b'C' {
                            error_code =
                                Some(String::from_utf8_lossy(&body[pos..end]).into_owned());
                        }
                        pos = end + 1;
                    }
                }
                b'Z' => break,
                _ => {}
            }
        }
        error_code
    };

    // 1. Small prefix path (<4096 rows): concurrent CREATE TABLE unrelated MUST succeed.
    assert_eq!(
        run_copy_with_concurrent_ddl(&mut c1, &mut c2, "CREATE TABLE unrelated1 (x INT)", 10),
        None
    );

    // 2. Direct bulk-load path (>4096 rows): concurrent CREATE TABLE unrelated MUST succeed.
    assert!(c1.query("TRUNCATE TABLE bulk_t").error_code.is_none());
    assert_eq!(
        run_copy_with_concurrent_ddl(&mut c1, &mut c2, "CREATE TABLE unrelated2 (x INT)", 4200),
        None
    );

    // 3. Concurrent ALTER TABLE on the target table itself MUST still abort COPY with 40001 on
    //    both the small-prefix path and the >4096-row direct bulk-load path.
    assert!(c1.query("TRUNCATE TABLE bulk_t").error_code.is_none());
    assert_eq!(
        run_copy_with_concurrent_ddl(
            &mut c1,
            &mut c2,
            "ALTER TABLE bulk_t ADD COLUMN extra INT",
            10
        )
        .as_deref(),
        Some("40001")
    );
    assert!(c1.query("TRUNCATE TABLE bulk_t").error_code.is_none());
    assert_eq!(
        run_copy_with_concurrent_ddl(
            &mut c1,
            &mut c2,
            "ALTER TABLE bulk_t ADD COLUMN extra2 INT",
            4200
        )
        .as_deref(),
        Some("40001")
    );
}

#[test]
fn implicit_txn_holds_row_locks_in_multi_simple_and_extended_pipeline_and_streaming_select_pins_snapshot()
 {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);

    assert!(
        c1.query("CREATE TABLE t_pipe (id INT PRIMARY KEY, v INT)")
            .error_code
            .is_none()
    );
    assert!(
        c1.query("INSERT INTO t_pipe VALUES (1, 10), (2, 20)")
            .error_code
            .is_none()
    );

    // 1. Extended Query pipeline: SELECT ... FOR UPDATE + Flush opens an implicit transaction and
    //    keeps the row lock held until Sync!
    c1.send_extended_exec("SELECT v FROM t_pipe WHERE id = 1 FOR UPDATE");
    c1.send_msg(b'H', &[]); // Flush (no Sync yet)
    c1.stream.flush().unwrap();
    loop {
        let (tag, _) = c1.read_msg();
        if tag == b'C' {
            break;
        }
    }

    // c2's NOWAIT MUST observe the row lock held by c1's implicit Extended Query transaction!
    assert_eq!(
        c2.query("SELECT id FROM t_pipe WHERE id = 1 FOR UPDATE NOWAIT")
            .error_code
            .as_deref(),
        Some("55P03")
    );

    // Now finish c1's pipeline with UPDATE + Sync; lock releases on Sync and update commits.
    c1.send_extended_exec("UPDATE t_pipe SET v = 11 WHERE id = 1");
    c1.send_msg(b'S', &[]);
    c1.stream.flush().unwrap();
    loop {
        let (tag, _) = c1.read_msg();
        if tag == b'Z' {
            break;
        }
    }
    assert_eq!(
        c2.query("SELECT v FROM t_pipe WHERE id = 1 FOR UPDATE NOWAIT")
            .rows,
        vec![vec![Some("11".to_owned())]]
    );

    // 2. Multi-statement Simple Query: SELECT ... FOR UPDATE; UPDATE ... runs in one implicit txn
    //    and commits atomically; if a later statement fails, earlier writes in the batch roll back.
    let multi = c1.query(
        "SELECT v FROM t_pipe WHERE id = 2 FOR UPDATE; UPDATE t_pipe SET v = 22 WHERE id = 2",
    );
    assert!(multi.error_code.is_none());
    assert_eq!(
        c2.query("SELECT v FROM t_pipe WHERE id = 2").rows,
        vec![vec![Some("22".to_owned())]]
    );
    let multi_fail = c1.query(
        "SELECT v FROM t_pipe WHERE id = 2 FOR UPDATE; UPDATE t_pipe SET v = 999 WHERE id = 2; INSERT INTO t_pipe VALUES (2, 0)",
    );
    assert_eq!(multi_fail.error_code.as_deref(), Some("23505"));
    assert_eq!(
        c2.query("SELECT v FROM t_pipe WHERE id = 2").rows,
        vec![vec![Some("22".to_owned())]]
    );

    // 3. Streaming SELECT inside BEGIN marks snapshot used before row 0 so a subsequent lock-wait
    //    conflict returns 40001 instead of retrying onto a newer snapshot.
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("UPDATE t_pipe SET v = 30 WHERE id = 1")
            .error_code
            .is_none()
    );
    assert!(c2.query("BEGIN").error_code.is_none());
    // Simple non-locking SELECT hits stream_prepared_select.
    assert_eq!(
        c2.query("SELECT v FROM t_pipe WHERE id = 1").rows,
        vec![vec![Some("11".to_owned())]]
    );
    let t2 = std::thread::spawn(move || {
        let (res, ready) = c2.query_status("UPDATE t_pipe SET v = 99 WHERE id = 1");
        let _ = c2.query("ROLLBACK");
        (c2, res, ready)
    });
    std::thread::sleep(Duration::from_millis(40));
    assert!(c1.query("COMMIT").error_code.is_none());

    let (mut c2, res, ready) = t2.join().unwrap();
    assert_eq!(res.error_code.as_deref(), Some("40001"));
    assert_eq!(ready, b'E');

    // 4. COPY TO STDOUT inside BEGIN also marks snapshot used before row 0 so a subsequent
    //    lock-wait conflict returns 40001 instead of silently advancing the snapshot.
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("UPDATE t_pipe SET v = 40 WHERE id = 1")
            .error_code
            .is_none()
    );
    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(
        c2.query("COPY t_pipe TO STDOUT").error_code.is_none(),
        "COPY TO STDOUT must succeed"
    );
    let t3 = std::thread::spawn(move || {
        let (res, ready) = c2.query_status("UPDATE t_pipe SET v = 100 WHERE id = 1");
        let _ = c2.query("ROLLBACK");
        (res, ready)
    });
    std::thread::sleep(Duration::from_millis(40));
    assert!(c1.query("COMMIT").error_code.is_none());

    let (res, ready) = t3.join().unwrap();
    assert_eq!(res.error_code.as_deref(), Some("40001"));
    assert_eq!(ready, b'E');
}

#[test]
fn pgwire_four_mode_row_lock_matrix_and_key_vs_non_key_update() {
    let handle = start_server();
    let addr = handle.local_addr();
    let mut c1 = PgClient::connect(addr);
    let mut c2 = PgClient::connect(addr);

    assert!(
        c1.query("CREATE TABLE users_m4 (id INT PRIMARY KEY, email TEXT UNIQUE, bio TEXT)")
            .error_code
            .is_none()
    );
    assert!(
        c1.query("INSERT INTO users_m4 VALUES (1, 'a@example.com', 'init')")
            .error_code
            .is_none()
    );

    // 1. c1 holds FOR KEY SHARE on row 1:
    //    - concurrent non-key UPDATE (bio) succeeds immediately without blocking
    //    - concurrent no-op UPDATE on unique key column (same value) succeeds immediately
    //    - concurrent key-modifying UPDATE (new email) blocks -> 55P03
    //    - concurrent DELETE blocks -> 55P03
    assert!(c1.query("BEGIN").error_code.is_none());
    assert_eq!(
        c1.query("SELECT id FROM users_m4 WHERE id = 1 FOR KEY SHARE")
            .rows,
        vec![vec![Some("1".to_owned())]]
    );

    assert!(c2.query("SET lock_timeout = '50ms'").error_code.is_none());
    assert!(
        c2.query("UPDATE users_m4 SET bio = 'updated_bio' WHERE id = 1")
            .error_code
            .is_none(),
        "FOR KEY SHARE must not block concurrent non-key UPDATE"
    );
    assert!(
        c2.query("UPDATE users_m4 SET email = 'a@example.com' WHERE id = 1")
            .error_code
            .is_none(),
        "FOR KEY SHARE must not block UPDATE that does not change unique key column value"
    );
    assert_eq!(
        c2.query("UPDATE users_m4 SET email = 'b@example.com' WHERE id = 1")
            .error_code
            .as_deref(),
        Some("55P03"),
        "FOR KEY SHARE must block UPDATE that modifies a UNIQUE key column"
    );
    assert_eq!(
        c2.query("DELETE FROM users_m4 WHERE id = 1")
            .error_code
            .as_deref(),
        Some("55P03"),
        "FOR KEY SHARE must block DELETE"
    );
    assert!(c1.query("COMMIT").error_code.is_none());

    // 2. c1 holds FOR SHARE on row 1:
    //    - FOR KEY SHARE NOWAIT and FOR SHARE NOWAIT succeed
    //    - FOR NO KEY UPDATE NOWAIT and non-key UPDATE fail with 55P03
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("SELECT id FROM users_m4 WHERE id = 1 FOR SHARE")
            .error_code
            .is_none()
    );
    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(
        c2.query("SELECT id FROM users_m4 WHERE id = 1 FOR KEY SHARE NOWAIT")
            .error_code
            .is_none()
    );
    assert!(
        c2.query("SELECT id FROM users_m4 WHERE id = 1 FOR SHARE NOWAIT")
            .error_code
            .is_none()
    );
    assert_eq!(
        c2.query("SELECT id FROM users_m4 WHERE id = 1 FOR NO KEY UPDATE NOWAIT")
            .error_code
            .as_deref(),
        Some("55P03")
    );
    assert!(c2.query("ROLLBACK").error_code.is_none());
    assert_eq!(
        c2.query("UPDATE users_m4 SET bio = 'blocked' WHERE id = 1")
            .error_code
            .as_deref(),
        Some("55P03")
    );
    assert!(c1.query("COMMIT").error_code.is_none());

    // 3. c1 holds FOR NO KEY UPDATE on row 1:
    //    - FOR KEY SHARE NOWAIT succeeds
    //    - FOR SHARE NOWAIT and FOR NO KEY UPDATE NOWAIT fail with 55P03
    assert!(c1.query("BEGIN").error_code.is_none());
    assert!(
        c1.query("SELECT id FROM users_m4 WHERE id = 1 FOR NO KEY UPDATE")
            .error_code
            .is_none()
    );
    assert!(c2.query("BEGIN").error_code.is_none());
    assert!(
        c2.query("SELECT id FROM users_m4 WHERE id = 1 FOR KEY SHARE NOWAIT")
            .error_code
            .is_none()
    );
    assert_eq!(
        c2.query("SELECT id FROM users_m4 WHERE id = 1 FOR SHARE NOWAIT")
            .error_code
            .as_deref(),
        Some("55P03")
    );
    assert!(c2.query("ROLLBACK").error_code.is_none());
    assert_eq!(
        c2.query("SELECT id FROM users_m4 WHERE id = 1 FOR NO KEY UPDATE NOWAIT")
            .error_code
            .as_deref(),
        Some("55P03")
    );
    assert!(c1.query("COMMIT").error_code.is_none());
}
