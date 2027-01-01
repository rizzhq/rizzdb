//! Vortex-inspired stateful `pgwire` protocol & multi-session oracle tests (`docs/internals/sql-and-types.md`, `docs/internals/server-and-security.md`).
//!
//! Exercises a live `rizzdb-server` over raw TCP sockets:
//! 1. Strict PG v3.0 wire framing grammar verification under TCP backpressure + out-of-band
//!    `CancelRequest`, `COPY TO STDOUT` mid-stream errors, unknown frontend message tags, and
//!    invalid UTF-8 payloads.
//! 2. Seeded (`RIZZDB_SEED=`) multi-session randomized state machine covering `BEGIN`, `SAVEPOINT`,
//!    `ROLLBACK TO SAVEPOINT`, `RELEASE SAVEPOINT`, `COPY FROM STDIN`, `INSERT`/`UPDATE`/`DELETE`,
//!    intentional error -> `25P02` -> savepoint recovery, and concurrent lock-wait retry, verified
//!    against an in-process reference model and `ReadyForQuery` (`I`/`T`/`E`) status invariants.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
use rizzdb_server::{Server, ServerConfig};
use tempfile::tempdir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxnStatus {
    Idle,
    InTxn,
    Failed,
}

impl TxnStatus {
    fn from_wire(b: u8) -> Self {
        match b {
            b'I' => Self::Idle,
            b'T' => Self::InTxn,
            b'E' => Self::Failed,
            other => panic!("illegal ReadyForQuery status byte: 0x{other:02x}"),
        }
    }
}

#[derive(Debug)]
struct WireOutcome {
    rows: Vec<Vec<Option<String>>>,
    commands: Vec<String>,
    errors: Vec<(String, String)>,
    copy_out_bytes: Vec<u8>,
    saw_copy_out_header: bool,
    saw_copy_out_done: bool,
    ready: TxnStatus,
}

struct VortexClient {
    stream: TcpStream,
    backend_key: Option<(u32, u32)>,
}

impl VortexClient {
    fn connect(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).expect("connect to server");
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("set write timeout");

        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
        let len = i32::try_from(body.len() + 4).expect("startup len");
        stream.write_all(&len.to_be_bytes()).expect("write len");
        stream.write_all(&body).expect("write startup");
        stream.flush().expect("flush startup");

        let mut cli = Self {
            stream,
            backend_key: None,
        };
        let out = cli.read_until_ready(false);
        assert!(out.errors.is_empty(), "startup errors: {:?}", out.errors);
        assert_eq!(out.ready, TxnStatus::Idle);
        cli
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = i32::try_from(body.len() + 4).expect("msg len");
        self.stream.write_all(&[tag]).expect("write tag");
        self.stream
            .write_all(&len.to_be_bytes())
            .expect("write len");
        self.stream.write_all(body).expect("write body");
    }

    fn send_query_raw(&mut self, bytes: &[u8]) {
        let mut payload = bytes.to_vec();
        payload.push(0);
        self.send_msg(b'Q', &payload);
        self.stream.flush().expect("flush Q");
    }

    fn query(&mut self, sql: &str) -> WireOutcome {
        self.send_query_raw(sql.as_bytes());
        self.read_until_ready(false)
    }

    fn copy_from_stdin(&mut self, sql: &str, data_chunks: &[&[u8]]) -> WireOutcome {
        self.send_query_raw(sql.as_bytes());
        // Read CopyInResponse ('G') or immediate ErrorResponse ('E') + ReadyForQuery ('Z').
        let (tag, body) = self.read_frame();
        if tag == b'G' {
            for chunk in data_chunks {
                self.send_msg(b'd', chunk);
            }
            self.send_msg(b'c', &[]);
            self.stream.flush().expect("flush copy stdin");
            self.read_until_ready(false)
        } else {
            // Unexpected early error before CopyInResponse; validate grammar through ReadyForQuery.
            assert_eq!(
                tag, b'E',
                "expected CopyInResponse 'G' or ErrorResponse 'E', got {:?}",
                tag as char
            );
            let err = parse_error_fields(&body);
            let mut out = self.read_until_ready(false);
            out.errors.insert(0, err);
            out
        }
    }

    fn read_frame(&mut self) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        self.stream
            .read_exact(&mut hdr)
            .expect("read pgwire frame header");
        let tag = hdr[0];
        let raw_len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
        assert!(
            (4..=64 * 1024 * 1024).contains(&raw_len),
            "illegal pgwire frame length {raw_len} for tag 0x{tag:02x}"
        );
        assert!(
            matches!(
                tag,
                b'R' | b'K'
                    | b'S'
                    | b'Z'
                    | b'T'
                    | b'D'
                    | b'C'
                    | b'E'
                    | b'N'
                    | b'I'
                    | b'1'
                    | b'2'
                    | b'3'
                    | b'n'
                    | b't'
                    | b's'
                    | b'G'
                    | b'H'
                    | b'd'
                    | b'c'
                    | b'A'
            ),
            "illegal backend pgwire tag 0x{tag:02x}"
        );
        let body_len = usize::try_from(raw_len - 4).expect("non-negative body len");
        let mut body = vec![0u8; body_len];
        self.stream
            .read_exact(&mut body)
            .expect("read pgwire frame body");
        (tag, body)
    }

    fn read_until_ready(&mut self, slow_read: bool) -> WireOutcome {
        let mut out = WireOutcome {
            rows: Vec::new(),
            commands: Vec::new(),
            errors: Vec::new(),
            copy_out_bytes: Vec::new(),
            saw_copy_out_header: false,
            saw_copy_out_done: false,
            ready: TxnStatus::Idle,
        };
        let mut in_copy_out = false;
        let mut frames = 0usize;
        loop {
            if slow_read && frames > 0 && frames.is_multiple_of(16) {
                thread::sleep(Duration::from_millis(2));
            }
            let (tag, body) = self.read_frame();
            frames += 1;
            match tag {
                b'K' => {
                    assert_eq!(body.len(), 8, "BackendKeyData must be 8 bytes");
                    let pid = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                    let key = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                    self.backend_key = Some((pid, key));
                }
                b'H' => {
                    assert!(!in_copy_out, "nested CopyOutResponse");
                    in_copy_out = true;
                    out.saw_copy_out_header = true;
                }
                b'd' => {
                    assert!(in_copy_out, "CopyData received outside CopyOut");
                    out.copy_out_bytes.extend_from_slice(&body);
                }
                b'c' => {
                    assert!(in_copy_out, "CopyDone received outside CopyOut");
                    in_copy_out = false;
                    out.saw_copy_out_done = true;
                }
                b'D' => {
                    assert!(!in_copy_out, "DataRow received during CopyOut");
                    assert!(body.len() >= 2, "truncated DataRow");
                    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut pos = 2;
                    let mut row = Vec::with_capacity(count);
                    for _ in 0..count {
                        let flen = i32::from_be_bytes([
                            body[pos],
                            body[pos + 1],
                            body[pos + 2],
                            body[pos + 3],
                        ]);
                        pos += 4;
                        if flen == -1 {
                            row.push(None);
                        } else {
                            let n = usize::try_from(flen).expect("non-negative field len");
                            row.push(Some(
                                String::from_utf8(body[pos..pos + n].to_vec())
                                    .expect("valid utf8 DataRow field"),
                            ));
                            pos += n;
                        }
                    }
                    assert_eq!(pos, body.len(), "trailing bytes in DataRow");
                    out.rows.push(row);
                }
                b'C' => {
                    assert!(!in_copy_out, "CommandComplete received before CopyDone");
                    let tag_str = String::from_utf8(body[..body.len().saturating_sub(1)].to_vec())
                        .expect("utf8 CommandComplete");
                    out.commands.push(tag_str);
                }
                b'E' => {
                    in_copy_out = false;
                    out.errors.push(parse_error_fields(&body));
                }
                b'Z' => {
                    assert!(!in_copy_out, "ReadyForQuery received mid-CopyOut");
                    assert_eq!(body.len(), 1, "ReadyForQuery must be 1 byte");
                    out.ready = TxnStatus::from_wire(body[0]);
                    return out;
                }
                _ => {}
            }
        }
    }

    fn terminate(mut self) {
        self.send_msg(b'X', &[]);
        let _ = self.stream.flush();
    }
}

fn parse_error_fields(body: &[u8]) -> (String, String) {
    let mut pos = 0;
    let mut code = String::new();
    let mut msg = String::new();
    while pos < body.len() && body[pos] != 0 {
        let field_type = body[pos];
        pos += 1;
        let end = body[pos..]
            .iter()
            .position(|&b| b == 0)
            .expect("null-terminated error field")
            + pos;
        let val = String::from_utf8_lossy(&body[pos..end]).into_owned();
        pos = end + 1;
        match field_type {
            b'C' => code = val,
            b'M' => msg = val,
            _ => {}
        }
    }
    (code, msg)
}

fn send_cancel_request(addr: SocketAddr, pid: u32, secret: u32) {
    if let Ok(mut s) = TcpStream::connect(addr) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let mut msg = Vec::with_capacity(16);
        msg.extend_from_slice(&16_i32.to_be_bytes());
        msg.extend_from_slice(&80_877_102_i32.to_be_bytes());
        msg.extend_from_slice(&pid.to_be_bytes());
        msg.extend_from_slice(&secret.to_be_bytes());
        let _ = s.write_all(&msg);
        let _ = s.flush();
        // Wait for the server to close the cancel socket after dispatching the cancellation so
        // callers joining the cancel thread never race with a late cancel hitting a follow-up query.
        let mut eof = [0u8; 1];
        let _ = s.read(&mut eof);
    }
}

fn start_vortex_server() -> (tempfile::TempDir, rizzdb_server::ServerHandle, SocketAddr) {
    let dir = tempdir().expect("tempdir");
    let db = Database::create_with(dir.path(), DatabaseConfig::default()).expect("create db");
    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        },
    )
    .expect("start server");
    let addr = srv.local_addr();
    (dir, srv, addr)
}

fn vortex_seed() -> u64 {
    std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0x2026_1222)
}

#[test]
fn vortex_backpressure_cancel_copy_errors_and_malformed_frames() {
    let (_dir, srv, addr) = start_vortex_server();
    let mut setup = VortexClient::connect(addr);
    let r = setup.query("CREATE TABLE big_stream (id INT PRIMARY KEY, body TEXT NOT NULL)");
    assert!(r.errors.is_empty(), "{:?}", r.errors);

    // Load 2,000 rows via COPY FROM STDIN so streaming queries exceed TCP send buffers.
    let mut tsv = String::new();
    let pad = "p".repeat(120);
    for i in 1..=2000 {
        tsv.push_str(&format!("{i}\trow-{i}-{pad}\n"));
    }
    let copy_res = setup.copy_from_stdin("COPY big_stream FROM STDIN", &[tsv.as_bytes()]);
    assert!(copy_res.errors.is_empty(), "{:?}", copy_res.errors);
    assert_eq!(copy_res.ready, TxnStatus::Idle);

    // 1. COPY TO STDOUT mid-stream error (division by zero on row 10): wire grammar must remain
    //    intact (CopyOutResponse -> ErrorResponse(22012) -> ReadyForQuery('I')), and session stays
    //    usable afterwards.
    let err_copy =
        setup.query("COPY (SELECT id, 100 / (id - 10) FROM big_stream ORDER BY id) TO STDOUT");
    assert!(
        err_copy.errors.iter().any(|(c, _)| c == "22012"),
        "expected 22012 mid-stream COPY error, got {:?}",
        err_copy
    );
    assert_eq!(err_copy.ready, TxnStatus::Idle);
    let follow = setup.query("SELECT count(*) FROM big_stream");
    assert!(follow.errors.is_empty(), "{:?}", follow.errors);
    assert_eq!(follow.rows, vec![vec![Some("2000".to_owned())]]);

    // 2. TCP backpressure + out-of-band CancelRequest: fire CancelRequest while client reads
    //    slowly; every received frame must obey PG wire grammar and session stays healthy.
    let (pid, secret) = setup.backend_key.expect("BackendKeyData");
    setup.send_query_raw(b"COPY big_stream TO STDOUT");
    #[allow(clippy::disallowed_methods)] // external TCP client peer
    let cancel_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(4));
        send_cancel_request(addr, pid, secret);
    });
    let canceled = setup.read_until_ready(true);
    cancel_handle.join().expect("cancel thread");
    assert_eq!(canceled.ready, TxnStatus::Idle);
    if !canceled.errors.is_empty() {
        assert!(
            canceled.errors.iter().any(|(c, _)| c == "57014"),
            "unexpected error on cancel: {:?}",
            canceled.errors
        );
    } else {
        assert!(canceled.saw_copy_out_header && canceled.saw_copy_out_done);
    }
    let post_cancel = setup.query("SELECT 42");
    assert!(post_cancel.errors.is_empty(), "{:?}", post_cancel.errors);
    assert_eq!(post_cancel.rows, vec![vec![Some("42".to_owned())]]);

    // 3. Invalid UTF-8 in simple Query and in COPY FROM STDIN: must return 22021 without killing
    //    or corrupting framing.
    setup.send_query_raw(b"SELECT '\xff\xfe'");
    let utf8_q = setup.read_until_ready(false);
    assert!(
        utf8_q.errors.iter().any(|(c, _)| c == "22021"),
        "expected 22021 on invalid UTF-8 query, got {:?}",
        utf8_q
    );
    assert_eq!(utf8_q.ready, TxnStatus::Idle);

    let utf8_copy = setup.copy_from_stdin("COPY big_stream FROM STDIN", &[b"9999\tbad-\xff\n"]);
    assert!(
        utf8_copy.errors.iter().any(|(c, _)| c == "22021"),
        "expected 22021 on invalid UTF-8 COPY, got {:?}",
        utf8_copy
    );
    assert_eq!(utf8_copy.ready, TxnStatus::Idle);

    // 4. Unknown frontend message tag on a separate adversarial connection: server must reject
    //    cleanly without crashing or affecting `setup`.
    {
        let mut rogue = VortexClient::connect(addr);
        rogue.send_msg(b'?', b"junk");
        let _ = rogue.stream.flush();
        let mut buf = [0u8; 64];
        let n = rogue.stream.read(&mut buf).unwrap_or(0);
        if n > 0 {
            assert_eq!(
                buf[0], b'E',
                "expected ErrorResponse for unknown tag, got 0x{:02x}",
                buf[0]
            );
        }
    }

    // Healthy peer session remains unaffected and consistent.
    let peer_ok = setup.query("SELECT count(*) FROM big_stream");
    assert!(peer_ok.errors.is_empty(), "{:?}", peer_ok.errors);
    assert_eq!(peer_ok.rows, vec![vec![Some("2000".to_owned())]]);
    setup.terminate();
    drop(srv);
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: u64) -> u64 {
        self.next_u64() % upper
    }
}

type RowOverlay = BTreeMap<i64, Option<(i64, String)>>;
type SavepointStack = Vec<(String, RowOverlay)>;

#[derive(Clone)]
enum SessionModel {
    Idle,
    InTxn {
        snapshot: BTreeMap<i64, (i64, String)>,
        overlay: RowOverlay,
        savepoints: SavepointStack,
    },
    Failed {
        snapshot: BTreeMap<i64, (i64, String)>,
        savepoints: SavepointStack,
    },
}

impl SessionModel {
    fn expected_ready(&self) -> TxnStatus {
        match self {
            Self::Idle => TxnStatus::Idle,
            Self::InTxn { .. } => TxnStatus::InTxn,
            Self::Failed { .. } => TxnStatus::Failed,
        }
    }

    fn visible_row(
        snapshot: &BTreeMap<i64, (i64, String)>,
        overlay: &BTreeMap<i64, Option<(i64, String)>>,
        k: i64,
    ) -> Option<(i64, String)> {
        match overlay.get(&k) {
            Some(v) => v.clone(),
            None => snapshot.get(&k).cloned(),
        }
    }
}

#[test]
fn vortex_randomized_multi_session_state_machine_matches_model() {
    let seed = vortex_seed();
    let mut rng = SplitMix64(seed ^ 0x7057_E11E);
    let (_dir, srv, addr) = start_vortex_server();

    let mut clients = [
        VortexClient::connect(addr),
        VortexClient::connect(addr),
        VortexClient::connect(addr),
    ];
    let init = clients[0]
        .query("CREATE TABLE vortex_kv (id INT PRIMARY KEY, val INT NOT NULL, tag TEXT NOT NULL)");
    assert!(init.errors.is_empty(), "{:?}", init.errors);

    let mut committed: BTreeMap<i64, (i64, String)> = BTreeMap::new();
    let mut models = [SessionModel::Idle, SessionModel::Idle, SessionModel::Idle];
    let mut seq = 0i64;
    let mut sp_seq = 0u64;

    // 1. Seed initial rows so UPDATE/DELETE/SAVEPOINT/retry all have active targets immediately.
    for k in 1..=6i64 {
        seq += 1;
        let tag = format!("init-{k}");
        let r = clients[0].query(&format!(
            "INSERT INTO vortex_kv VALUES ({k}, {seq}, '{tag}')"
        ));
        assert!(r.errors.is_empty(), "seed={seed}: {:?}", r.errors);
        assert_eq!(r.ready, TxnStatus::Idle);
        committed.insert(k, (seq, tag));
    }

    // 2. Run 120 seeded stateful protocol/session transitions across 3 sessions.
    //    Use single-writer non-blocking steps (or explicit concurrent retry check below) so the
    //    reference model tracks exact visibility and ReadyForQuery transitions without deadlock.
    for step in 0..120usize {
        let s = (rng.range(3)) as usize;
        let has_other_in_txn = models
            .iter()
            .enumerate()
            .any(|(i, m)| i != s && !matches!(m, SessionModel::Idle));

        match models[s].clone() {
            SessionModel::Idle => {
                let roll = rng.range(10);
                if roll < 5 {
                    let r = clients[s].query("BEGIN");
                    assert!(
                        r.errors.is_empty(),
                        "seed={seed} step={step}: {:?}",
                        r.errors
                    );
                    assert_eq!(r.ready, TxnStatus::InTxn);
                    models[s] = SessionModel::InTxn {
                        snapshot: committed.clone(),
                        overlay: BTreeMap::new(),
                        savepoints: Vec::new(),
                    };
                } else if roll < 7 && !has_other_in_txn {
                    // Autocommit COPY FROM STDIN inserting fresh keys.
                    let k1 = 100 + seq + 1;
                    let k2 = 100 + seq + 2;
                    seq += 2;
                    let payload = format!("{k1}\t{seq}\tcopy-a\n{k2}\t{}\tcopy-b\n", seq + 1);
                    let r = clients[s]
                        .copy_from_stdin("COPY vortex_kv FROM STDIN", &[payload.as_bytes()]);
                    assert!(
                        r.errors.is_empty(),
                        "seed={seed} step={step}: {:?}",
                        r.errors
                    );
                    assert_eq!(r.ready, TxnStatus::Idle);
                    committed.insert(k1, (seq, "copy-a".to_owned()));
                    committed.insert(k2, (seq + 1, "copy-b".to_owned()));
                } else if !has_other_in_txn {
                    // Autocommit single-row upsert/delete.
                    let key = (rng.range(12) + 1) as i64;
                    seq += 1;
                    let tag = format!("auto-{seq}");
                    if committed.contains_key(&key) && rng.range(3) == 0 {
                        let r =
                            clients[s].query(&format!("DELETE FROM vortex_kv WHERE id = {key}"));
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::Idle);
                        committed.remove(&key);
                    } else {
                        match committed.entry(key) {
                            std::collections::btree_map::Entry::Occupied(mut e) => {
                                let r = clients[s].query(&format!(
                                    "UPDATE vortex_kv SET val = {seq}, tag = '{tag}' WHERE id = {key}"
                                ));
                                assert!(
                                    r.errors.is_empty(),
                                    "seed={seed} step={step}: {:?}",
                                    r.errors
                                );
                                assert_eq!(r.ready, TxnStatus::Idle);
                                e.insert((seq, tag));
                            }
                            std::collections::btree_map::Entry::Vacant(e) => {
                                let r = clients[s].query(&format!(
                                    "INSERT INTO vortex_kv VALUES ({key}, {seq}, '{tag}')"
                                ));
                                assert!(
                                    r.errors.is_empty(),
                                    "seed={seed} step={step}: {:?}",
                                    r.errors
                                );
                                assert_eq!(r.ready, TxnStatus::Idle);
                                e.insert((seq, tag));
                            }
                        }
                    }
                }
            }
            SessionModel::InTxn {
                snapshot,
                mut overlay,
                mut savepoints,
            } => {
                // Partition keys by session (`s + 1 + 3*j`) when other sessions are active to
                // avoid single-threaded blocking deadlocks while still testing multi-session SI.
                let key = (rng.range(6) * 3 + (s as u64) + 1) as i64;
                let roll = rng.range(12);
                match roll {
                    0..=1 => {
                        // SAVEPOINT
                        sp_seq += 1;
                        let name = format!("sp_{sp_seq}");
                        let r = clients[s].query(&format!("SAVEPOINT {name}"));
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::InTxn);
                        savepoints.push((name, overlay.clone()));
                        models[s] = SessionModel::InTxn {
                            snapshot,
                            overlay,
                            savepoints,
                        };
                    }
                    2 if !savepoints.is_empty() => {
                        // ROLLBACK TO SAVEPOINT
                        let (name, saved) = savepoints.last().expect("sp").clone();
                        let r = clients[s].query(&format!("ROLLBACK TO SAVEPOINT {name}"));
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::InTxn);
                        overlay = saved;
                        models[s] = SessionModel::InTxn {
                            snapshot,
                            overlay,
                            savepoints,
                        };
                    }
                    3 if !savepoints.is_empty() => {
                        // RELEASE SAVEPOINT
                        let (name, _) = savepoints.pop().expect("sp");
                        let r = clients[s].query(&format!("RELEASE SAVEPOINT {name}"));
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::InTxn);
                        models[s] = SessionModel::InTxn {
                            snapshot,
                            overlay,
                            savepoints,
                        };
                    }
                    4 => {
                        // Intentional error -> FailedTxn ('E')
                        let r = clients[s].query("SELECT 1 / 0");
                        assert!(
                            r.errors.iter().any(|(c, _)| c == "22012"),
                            "seed={seed} step={step}: expected 22012, got {:?}",
                            r
                        );
                        assert_eq!(r.ready, TxnStatus::Failed);
                        models[s] = SessionModel::Failed {
                            snapshot,
                            savepoints,
                        };
                    }
                    5..=6 => {
                        // INSERT or UPDATE on session-partitioned key
                        seq += 1;
                        let tag = format!("tx-{s}-{seq}");
                        let cur = SessionModel::visible_row(&snapshot, &overlay, key);
                        let r = if cur.is_some() {
                            clients[s].query(&format!(
                                "UPDATE vortex_kv SET val = {seq}, tag = '{tag}' WHERE id = {key}"
                            ))
                        } else {
                            clients[s].query(&format!(
                                "INSERT INTO vortex_kv VALUES ({key}, {seq}, '{tag}')"
                            ))
                        };
                        if r.errors.is_empty() {
                            assert_eq!(r.ready, TxnStatus::InTxn);
                            overlay.insert(key, Some((seq, tag)));
                            models[s] = SessionModel::InTxn {
                                snapshot,
                                overlay,
                                savepoints,
                            };
                        } else {
                            // Write conflict with another session committed after snapshot.
                            assert_eq!(r.ready, TxnStatus::Failed);
                            models[s] = SessionModel::Failed {
                                snapshot,
                                savepoints,
                            };
                        }
                    }
                    7 => {
                        // DELETE on session-partitioned key
                        let r =
                            clients[s].query(&format!("DELETE FROM vortex_kv WHERE id = {key}"));
                        if r.errors.is_empty() {
                            assert_eq!(r.ready, TxnStatus::InTxn);
                            overlay.insert(key, None);
                            models[s] = SessionModel::InTxn {
                                snapshot,
                                overlay,
                                savepoints,
                            };
                        } else {
                            assert_eq!(r.ready, TxnStatus::Failed);
                            models[s] = SessionModel::Failed {
                                snapshot,
                                savepoints,
                            };
                        }
                    }
                    8 => {
                        // COPY FROM STDIN inside an explicit transaction
                        seq += 1;
                        let ck = 10_000 + (s as i64) * 1000 + seq;
                        let tag = format!("txcopy-{s}-{seq}");
                        let payload = format!("{ck}\t{seq}\t{tag}\n");
                        let r = clients[s]
                            .copy_from_stdin("COPY vortex_kv FROM STDIN", &[payload.as_bytes()]);
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::InTxn);
                        overlay.insert(ck, Some((seq, tag)));
                        models[s] = SessionModel::InTxn {
                            snapshot,
                            overlay,
                            savepoints,
                        };
                    }
                    9 => {
                        // Point read verified against snapshot + overlay
                        let r = clients[s]
                            .query(&format!("SELECT val, tag FROM vortex_kv WHERE id = {key}"));
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::InTxn);
                        let want = SessionModel::visible_row(&snapshot, &overlay, key)
                            .map(|(v, t)| vec![vec![Some(v.to_string()), Some(t)]])
                            .unwrap_or_default();
                        assert_eq!(
                            r.rows, want,
                            "seed={seed} step={step}: session {s} visibility mismatch on key {key}"
                        );
                        models[s] = SessionModel::InTxn {
                            snapshot,
                            overlay,
                            savepoints,
                        };
                    }
                    10 => {
                        // COMMIT
                        let r = clients[s].query("COMMIT");
                        assert_eq!(r.ready, TxnStatus::Idle);
                        if r.errors.is_empty() {
                            for (k, v) in overlay {
                                match v {
                                    Some(row) => {
                                        committed.insert(k, row);
                                    }
                                    None => {
                                        committed.remove(&k);
                                    }
                                }
                            }
                        }
                        models[s] = SessionModel::Idle;
                    }
                    _ => {
                        // ROLLBACK
                        let r = clients[s].query("ROLLBACK");
                        assert!(
                            r.errors.is_empty(),
                            "seed={seed} step={step}: {:?}",
                            r.errors
                        );
                        assert_eq!(r.ready, TxnStatus::Idle);
                        models[s] = SessionModel::Idle;
                    }
                }
            }
            SessionModel::Failed {
                snapshot,
                savepoints,
            } => {
                // Verify 25P02 rejects ordinary queries while failed.
                let rej = clients[s].query("SELECT 1");
                assert!(
                    rej.errors.iter().any(|(c, _)| c == "25P02"),
                    "seed={seed} step={step}: expected 25P02, got {:?}",
                    rej
                );
                assert_eq!(rej.ready, TxnStatus::Failed);

                if !savepoints.is_empty() && rng.range(2) == 0 {
                    let (name, saved) = savepoints.last().expect("sp").clone();
                    let r = clients[s].query(&format!("ROLLBACK TO SAVEPOINT {name}"));
                    assert!(
                        r.errors.is_empty(),
                        "seed={seed} step={step}: {:?}",
                        r.errors
                    );
                    assert_eq!(r.ready, TxnStatus::InTxn);
                    models[s] = SessionModel::InTxn {
                        snapshot,
                        overlay: saved,
                        savepoints,
                    };
                } else {
                    let r = clients[s].query("ROLLBACK");
                    assert!(
                        r.errors.is_empty(),
                        "seed={seed} step={step}: {:?}",
                        r.errors
                    );
                    assert_eq!(r.ready, TxnStatus::Idle);
                    models[s] = SessionModel::Idle;
                }
            }
        }
        assert_eq!(
            models[s].expected_ready(),
            match &models[s] {
                SessionModel::Idle => TxnStatus::Idle,
                SessionModel::InTxn { .. } => TxnStatus::InTxn,
                SessionModel::Failed { .. } => TxnStatus::Failed,
            }
        );
    }

    // Drain any open transactions with ROLLBACK.
    for s in 0..3 {
        if !matches!(models[s], SessionModel::Idle) {
            let r = clients[s].query("ROLLBACK");
            assert_eq!(r.ready, TxnStatus::Idle);
            models[s] = SessionModel::Idle;
        }
    }

    // 3. Concurrent lock-wait + ADR-0082 retry verification across two real TCP threads.
    let retry_key = 999_999i64;
    let r = clients[0].query(&format!(
        "INSERT INTO vortex_kv VALUES ({retry_key}, 10, 'retry')"
    ));
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    committed.insert(retry_key, (10, "retry".to_owned()));

    let r = clients[0].query("BEGIN");
    assert_eq!(r.ready, TxnStatus::InTxn);
    let r = clients[0].query(&format!(
        "UPDATE vortex_kv SET val = val + 5 WHERE id = {retry_key}"
    ));
    assert!(r.errors.is_empty(), "{:?}", r.errors);

    #[allow(clippy::disallowed_methods)] // external TCP client peer
    let waiter = thread::spawn(move || {
        let mut c = VortexClient::connect(addr);
        // Autocommit UPDATE blocks on clients[0]'s exclusive row lock, wakes on COMMIT, and
        // retries cleanly against the updated committed row (`10 + 5 + 7 = 22`).
        let r = c.query(&format!(
            "UPDATE vortex_kv SET val = val + 7 WHERE id = {retry_key}"
        ));
        assert!(r.errors.is_empty(), "waiter retry failed: {:?}", r.errors);
        assert_eq!(r.ready, TxnStatus::Idle);
        c.terminate();
    });
    thread::sleep(Duration::from_millis(30));
    let r = clients[0].query("COMMIT");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.ready, TxnStatus::Idle);
    waiter.join().expect("waiter thread");
    committed.insert(retry_key, (22, "retry".to_owned()));

    // 4. Final full-table comparison against reference model.
    let final_scan = clients[0].query("SELECT id, val, tag FROM vortex_kv ORDER BY id");
    assert!(final_scan.errors.is_empty(), "{:?}", final_scan.errors);
    let mut got: BTreeMap<i64, (i64, String)> = BTreeMap::new();
    for row in final_scan.rows {
        let id: i64 = row[0].as_deref().expect("id").parse().expect("i64");
        let val: i64 = row[1].as_deref().expect("val").parse().expect("i64");
        let tag = row[2].clone().expect("tag");
        got.insert(id, (val, tag));
    }
    assert_eq!(
        got, committed,
        "seed={seed}: final vortex_kv table diverged from reference model"
    );

    for c in clients {
        c.terminate();
    }
    drop(srv);
}
