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
