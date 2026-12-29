//! Deterministic (`RIZZDB_SEED`), tight-budget adversarial SQL and multi-session `pgwire` OOM
//! oracle (`ADR-0113`, `ADR-0121`, `ADR-0122`).
//!
//! Exercises wide computed expressions, large `IN`/`VALUES` lists, deep/wide AST/JSON/array
//! expressions, concurrent `pgwire` sessions holding prepared statements / portal parameters /
//! suspended portals / nested savepoints / active queries, and large multi-chunk `UPDATE`/`DELETE`
//! DML on tables with `BITMAP`, `FULLTEXT`, and `JSON` derived indexes across both
//! `StorageKind::Row` and `StorageKind::Column` under a hard `CountingAlloc::set_cap` ceiling of
//! `<= 2.5x` engine budget above steady-state baseline.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::{CountingAlloc, MemoryClass, MemoryDriftTracker};
use rizzdb_server::{Server, ServerConfig};

#[global_allocator]
static ALLOC: CountingAlloc<std::alloc::System> = CountingAlloc::new();

/// Serializes process-global `CountingAlloc` cap/measurements if invoked under `cargo test`.
static ALLOC_LOCK: Mutex<()> = Mutex::new(());

struct AllocReset;
impl Drop for AllocReset {
    fn drop(&mut self) {
        ALLOC.clear_fail_after();
        ALLOC.set_cap(None);
    }
}

/// Deterministic SplitMix64 PRNG so every adversarial workload reproduces byte-for-byte from
/// `RIZZDB_SEED=<seed>`.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: usize, hi_excl: usize) -> usize {
        if hi_excl <= lo {
            return lo;
        }
        lo + (self.next_u64() as usize % (hi_excl - lo))
    }
}

fn oracle_seeds(default_seeds: &[u64]) -> Vec<u64> {
    if let Ok(raw) = std::env::var("RIZZDB_SEED") {
        let trimmed = raw.trim();
        let parsed = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16)
        } else {
            trimmed.parse::<u64>()
        };
        if let Ok(seed) = parsed {
            return vec![seed];
        }
    }
    let cap = std::env::var("RIZZDB_SEED_CAP")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default_seeds.len());
    default_seeds.iter().copied().take(cap.max(1)).collect()
}

// ---------------------------------------------------------------------------
// Minimal pgwire v3 client helpers (Simple + Extended Query)
// ---------------------------------------------------------------------------

fn send_startup(stream: &mut TcpStream) {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608_i32.to_be_bytes());
    body.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
    let len = i32::try_from(body.len() + 4).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();
}

fn read_frame(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    if stream.read_exact(&mut hdr).is_err() {
        return None;
    }
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    if stream.read_exact(&mut body).is_err() {
        return None;
    }
    Some((hdr[0], body))
}

fn extract_error_fields(body: &[u8]) -> (Option<String>, String) {
    let mut sqlstate = None;
    let mut message = String::new();
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let code = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0).unwrap_or(0);
        let val = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        if code == b'C' {
            sqlstate = Some(val);
        } else if code == b'M' {
            message = val;
        }
    }
    (sqlstate, message)
}

fn connect_pg(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect pgwire");
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
    send_startup(&mut s);
    loop {
        let (tag, body) = read_frame(&mut s).expect("expected startup frame");
        match tag {
            b'Z' => return s,
            b'E' => panic!(
                "unexpected startup error: {:?}",
                extract_error_fields(&body)
            ),
            _ => {}
        }
    }
}

fn decode_data_row(body: &[u8]) -> Vec<String> {
    let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut row = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let flen = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        if flen < 0 {
            row.push("NULL".to_owned());
        } else {
            let n = flen as usize;
            row.push(String::from_utf8_lossy(&body[pos..pos + n]).into_owned());
            pos += n;
        }
    }
    row
}

#[derive(Debug, Default)]
struct QueryOutcome {
    rows: Vec<Vec<String>>,
    /// `(sqlstate, message)` for every ErrorResponse received before ReadyForQuery.
    errors: Vec<(String, String)>,
    suspended: bool,
    disconnected: bool,
}

fn drain_until_ready(stream: &mut TcpStream) -> QueryOutcome {
    let mut out = QueryOutcome::default();
    while let Some((tag, body)) = read_frame(stream) {
        match tag {
            b'D' => out.rows.push(decode_data_row(&body)),
            b's' => out.suspended = true,
            b'E' => {
                let (code, msg) = extract_error_fields(&body);
                out.errors.push((code.unwrap_or_default(), msg));
            }
            b'Z' => return out,
            _ => {}
        }
    }
    out.disconnected = true;
    out
}

fn send_frame(stream: &mut TcpStream, tag: u8, payload: &[u8]) -> bool {
    let len = i32::try_from(payload.len() + 4).unwrap();
    stream.write_all(&[tag]).is_ok()
        && stream.write_all(&len.to_be_bytes()).is_ok()
        && stream.write_all(payload).is_ok()
        && stream.flush().is_ok()
}

fn run_simple(stream: &mut TcpStream, sql: &str) -> QueryOutcome {
    let mut payload = Vec::with_capacity(sql.len() + 1);
    payload.extend_from_slice(sql.as_bytes());
    payload.push(0);
    if !send_frame(stream, b'Q', &payload) {
        return QueryOutcome {
            disconnected: true,
            ..Default::default()
        };
    }
    drain_until_ready(stream)
}

fn send_parse_sync(stream: &mut TcpStream, name: &str, sql: &str) -> QueryOutcome {
    let mut p = Vec::with_capacity(name.len() + sql.len() + 4);
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    p.extend_from_slice(sql.as_bytes());
    p.push(0);
    p.extend_from_slice(&0_i16.to_be_bytes());
    if !send_frame(stream, b'P', &p) || !send_frame(stream, b'S', &[]) {
        return QueryOutcome {
            disconnected: true,
            ..Default::default()
        };
    }
    drain_until_ready(stream)
}

fn send_bind_exec_sync(
    stream: &mut TcpStream,
    portal: &str,
    stmt: &str,
    params: &[&[u8]],
    max_rows: i32,
) -> QueryOutcome {
    let mut b = Vec::new();
    b.extend_from_slice(portal.as_bytes());
    b.push(0);
    b.extend_from_slice(stmt.as_bytes());
    b.push(0);
    b.extend_from_slice(&0_i16.to_be_bytes()); // text param formats
    b.extend_from_slice(&i16::try_from(params.len()).unwrap().to_be_bytes());
    for p in params {
        b.extend_from_slice(&i32::try_from(p.len()).unwrap().to_be_bytes());
        b.extend_from_slice(p);
    }
    b.extend_from_slice(&0_i16.to_be_bytes()); // text result formats

    let mut e = Vec::with_capacity(portal.len() + 5);
    e.extend_from_slice(portal.as_bytes());
    e.push(0);
    e.extend_from_slice(&max_rows.to_be_bytes());

    if !send_frame(stream, b'B', &b)
        || !send_frame(stream, b'E', &e)
        || !send_frame(stream, b'S', &[])
    {
        return QueryOutcome {
            disconnected: true,
            ..Default::default()
        };
    }
    drain_until_ready(stream)
}

fn send_close_sync(stream: &mut TcpStream, kind: u8, name: &str) -> QueryOutcome {
    let mut c = Vec::with_capacity(name.len() + 2);
    c.push(kind);
    c.extend_from_slice(name.as_bytes());
    c.push(0);
    if !send_frame(stream, b'C', &c) || !send_frame(stream, b'S', &[]) {
        return QueryOutcome {
            disconnected: true,
            ..Default::default()
        };
    }
    drain_until_ready(stream)
}

fn send_terminate(stream: &mut TcpStream) {
    let _ = send_frame(stream, b'X', &[]);
}

// ---------------------------------------------------------------------------
// Adversarial workload runner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Expectation {
    MustSucceed,
    MustOom53200,
    SucceedOr53200,
}

fn assert_outcome(
    out: &QueryOutcome,
    expect: Expectation,
    storage: StorageKind,
    seed: u64,
    label: &str,
) {
    let repro = format!(
        "reproduce: RIZZDB_SEED={seed} cargo nextest run -p rizzdb-server --test adversarial_oom_oracle adversarial_oom_oracle_{}",
        match storage {
            StorageKind::Row => "row",
            StorageKind::Column => "column",
        }
    );
    assert!(
        !out.disconnected,
        "[{storage:?}/{label}] connection dropped unexpectedly ({repro})"
    );
    match expect {
        Expectation::MustSucceed => {
            assert!(
                out.errors.is_empty(),
                "[{storage:?}/{label}] expected success, got errors={:?} ({repro})",
                out.errors
            );
        }
        Expectation::MustOom53200 => {
            assert!(
                out.errors.iter().any(|(c, _)| c == "53200"),
                "[{storage:?}/{label}] expected SQLSTATE 53200, got rows={} errors={:?} ({repro})",
                out.rows.len(),
                out.errors
            );
            for (c, m) in &out.errors {
                assert_eq!(
                    c, "53200",
                    "[{storage:?}/{label}] unexpected non-53200 error {c}: {m} ({repro})"
                );
            }
        }
        Expectation::SucceedOr53200 => {
            for (c, m) in &out.errors {
                assert_eq!(
                    c, "53200",
                    "[{storage:?}/{label}] expected Ok or SQLSTATE 53200, got {c}: {m} ({repro})"
                );
            }
        }
    }
}

fn run_adversarial_oracle_seed(storage: StorageKind, seed: u64) {
    const ENGINE_BUDGET: u64 = 8 << 20; // 8 MiB engine budget
    const QUERY_LIMIT: usize = 512 * 1024; // 512 KiB query pool -> auto session pool = 256 KiB global, 64 KiB/conn
    const INITIAL_ROWS: i64 = 360; // > 256 derived-delta sub-batch

    let mut rng = Rng::new(seed);
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            storage,
            workers: 0,
            memory_budget: Some(ENGINE_BUDGET),
            query_memory_limit: Some(QUERY_LIMIT),
            row_cache_bytes: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    let mgr = db.engine_arc().memory_manager();
    let tracker = Arc::new(MemoryDriftTracker::with_threshold(
        Arc::new(|| ALLOC.live()),
        512 * 1024,
    ));
    mgr.attach_drift_tracker(Arc::clone(&tracker));

    let srv = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(12),
            session_memory_limit: None, // auto-scaled: 256 KiB global, 64 KiB per connection
            process_allocated_bytes: Some(Arc::new(|| ALLOC.live() as u64)),
            ..Default::default()
        },
    )
    .unwrap();
    let addr = srv.local_addr();

    // Seed table with BITMAP, FULLTEXT, and JSON_BITMAP derived indexes plus real out-of-row blobs
    // (> 4 KiB default inline threshold).
    let mut setup = connect_pg(addr);
    for (label, sql) in [
        (
            "create_docs",
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, cat TEXT NOT NULL, grp INT NOT NULL, body TEXT NOT NULL, meta JSON NOT NULL)",
        ),
        (
            "create_bm",
            "CREATE INDEX idx_docs_cat ON docs USING BITMAP (cat)",
        ),
        (
            "create_fts",
            "CREATE INDEX idx_docs_fts ON docs USING FULLTEXT (body)",
        ),
        (
            "create_jbm",
            "CREATE INDEX idx_docs_meta ON docs USING BITMAP (meta)",
        ),
    ] {
        let out = run_simple(&mut setup, sql);
        assert_outcome(&out, Expectation::MustSucceed, storage, seed, label);
    }

    // Seed in 2 batches to stay well below query_memory_limit during setup.
    for chunk_start in (1..=INITIAL_ROWS).step_by(180) {
        let chunk_end = (chunk_start + 179).min(INITIAL_ROWS);
        let sql = format!(
            "INSERT INTO docs \
             SELECT i, \
                    'cat_' || CAST(i % 6 AS TEXT), \
                    CAST(i % 8 AS INT), \
                    'alpha' || CAST(i AS TEXT) || ' ' || repeat('t ', 2300), \
                    json_build_object('tier', CAST(i % 4 AS INT), 'src', 'seed') \
             FROM generate_series({chunk_start}, {chunk_end}) AS i"
        );
        let out = run_simple(&mut setup, &sql);
        assert_outcome(&out, Expectation::MustSucceed, storage, seed, "seed_docs");
    }

    // Warm steady-state queries so static caches/buffers are settled before baseline measurement.
    for (label, sql) in [
        ("warm_count", "SELECT COUNT(*), SUM(id) FROM docs"),
        ("warm_bm", "SELECT COUNT(*) FROM docs WHERE cat = 'cat_0'"),
        (
            "warm_fts",
            "SELECT COUNT(*) FROM docs WHERE fts_match('alpha1')",
        ),
        (
            "warm_jbm",
            "SELECT COUNT(*) FROM docs WHERE meta->>'tier' = '0'",
        ),
    ] {
        let out = run_simple(&mut setup, sql);
        assert_outcome(&out, Expectation::MustSucceed, storage, seed, label);
    }
    let _ = mgr.arbitrator().trim_free_list();

    // Arm tight process-wide CountingAlloc cap: <= 2.5x engine budget above fixed runtime baseline.
    ALLOC.reset_injected_failures();
    let baseline_live = ALLOC.live();
    let tight_headroom = (ENGINE_BUDGET as usize * 5) / 2; // 2.5x * 8 MiB = 20 MiB
    ALLOC.set_cap(Some(baseline_live.saturating_add(tight_headroom)));
    tracker.rearm(mgr.total_used() as usize);

    // -----------------------------------------------------------------------
    // Phase A: Wide computed expressions (chunked streaming + oversized OOM)
    // -----------------------------------------------------------------------
    let wide_rep = rng.range(6_000, 9_000);
    let out = run_simple(
        &mut setup,
        &format!(
            "SELECT id, repeat('x', {wide_rep}) || ':' || cat FROM docs ORDER BY id LIMIT 100"
        ),
    );
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "phase_a_wide_stream",
    );
    assert_eq!(out.rows.len(), 100);

    // Single computed value exceeding 512 KiB query_memory_limit must fail cleanly with 53200.
    let out = run_simple(
        &mut setup,
        "SELECT repeat('a', 320000) || repeat('b', 320000)",
    );
    assert_outcome(
        &out,
        Expectation::MustOom53200,
        storage,
        seed,
        "phase_a_single_wide_oom",
    );

    for (label, sql) in [
        (
            "phase_a_array_agg_oom",
            "SELECT array_agg(repeat('y', 4096)) FROM docs",
        ),
        (
            "phase_a_string_agg_oom",
            "SELECT string_agg(repeat('z', 4096), ',') FROM docs",
        ),
        (
            "phase_a_array_agg_blob_oom",
            "SELECT array_agg(body) FROM docs",
        ),
    ] {
        let out = run_simple(&mut setup, sql);
        assert_outcome(&out, Expectation::MustOom53200, storage, seed, label);
    }

    // -----------------------------------------------------------------------
    // Phase B: Large IN (...) and VALUES (...) lists
    // -----------------------------------------------------------------------
    let in_count = rng.range(250, 450);
    let mut in_ids = Vec::with_capacity(in_count);
    for _ in 0..in_count {
        in_ids.push(rng.range(1, (INITIAL_ROWS + 20) as usize).to_string());
    }
    let out = run_simple(
        &mut setup,
        &format!(
            "SELECT COUNT(*) FROM docs WHERE id IN ({})",
            in_ids.join(",")
        ),
    );
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "phase_b_bounded_in",
    );

    // Oversized IN list of long literals (~350-450 KiB SQL/AST, exercising parser/AST metering).
    let big_in_n = rng.range(1_400, 1_800);
    let mut big_in = String::with_capacity(big_in_n * 240);
    big_in.push_str("SELECT COUNT(*) FROM docs WHERE cat IN (");
    for i in 0..big_in_n {
        if i > 0 {
            big_in.push(',');
        }
        big_in.push_str(&format!("'in_item_{i:06}_"));
        for _ in 0..200 {
            big_in.push('v');
        }
        big_in.push('\'');
    }
    big_in.push(')');
    let out = run_simple(&mut setup, &big_in);
    assert_outcome(
        &out,
        Expectation::SucceedOr53200,
        storage,
        seed,
        "phase_b_large_in_list",
    );
    drop(big_in);

    // Bounded VALUES list + oversized VALUES list.
    let val_rows = rng.range(40, 80);
    let mut vals_sql = String::from("SELECT COUNT(*) FROM (VALUES ");
    for i in 0..val_rows {
        if i > 0 {
            vals_sql.push(',');
        }
        vals_sql.push_str(&format!("({i}, 'v_{i}')"));
    }
    vals_sql.push_str(") AS t(k, s)");
    let out = run_simple(&mut setup, &vals_sql);
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "phase_b_bounded_values",
    );
    assert_eq!(out.rows, vec![vec![val_rows.to_string()]]);

    let mut huge_vals = String::from("SELECT COUNT(*) FROM (VALUES ");
    for i in 0..280 {
        if i > 0 {
            huge_vals.push(',');
        }
        huge_vals.push_str(&format!("({i}, '"));
        for _ in 0..1_200 {
            huge_vals.push('m');
        }
        huge_vals.push_str("')");
    }
    huge_vals.push_str(") AS t(k, s)");
    let out = run_simple(&mut setup, &huge_vals);
    assert_outcome(
        &out,
        Expectation::SucceedOr53200,
        storage,
        seed,
        "phase_b_large_values",
    );
    drop(huge_vals);

    // -----------------------------------------------------------------------
    // Phase C: Deep/wide AST, JSON, and array expressions
    // -----------------------------------------------------------------------
    // Bounded deep AST (< 64 parser recursion depth: 3 nesting levels per iteration).
    let depth = rng.range(10, 16);
    let mut nested = String::from("id");
    for d in 0..depth {
        nested = format!("COALESCE(CASE WHEN id > {d} THEN ({nested}) ELSE 0 END, 0)");
    }
    let out = run_simple(
        &mut setup,
        &format!("SELECT SUM({nested}) FROM docs WHERE id <= 40"),
    );
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "phase_c_deep_ast",
    );

    // Over-limit deep AST (> 64 parser recursion depth) must fail cleanly with 42601 and zero leak.
    let mut too_deep = String::from("id");
    for d in 0..28 {
        too_deep = format!("COALESCE(CASE WHEN id > {d} THEN ({too_deep}) ELSE 0 END, 0)");
    }
    let out = run_simple(
        &mut setup,
        &format!("SELECT SUM({too_deep}) FROM docs WHERE id <= 40"),
    );
    assert!(
        !out.disconnected && out.errors.iter().any(|(c, _)| c == "42601"),
        "[{storage:?}/phase_c_recursion_limit] expected clean 42601 recursion guard, got {out:?}"
    );

    let wide_keys = rng.range(24, 40);
    let mut jbo = String::from("SELECT json_build_object(");
    for k in 0..wide_keys {
        if k > 0 {
            jbo.push(',');
        }
        jbo.push_str(&format!("'k{k}', repeat('j', 256)"));
    }
    jbo.push_str(") FROM docs WHERE id <= 10");
    let out = run_simple(&mut setup, &jbo);
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "phase_c_wide_json",
    );
    assert_eq!(out.rows.len(), 10);

    let out = run_simple(
        &mut setup,
        "SELECT ARRAY[repeat('a', 150000), repeat('b', 150000), repeat('c', 150000), repeat('d', 150000)]",
    );
    assert_outcome(
        &out,
        Expectation::MustOom53200,
        storage,
        seed,
        "phase_c_wide_array_oom",
    );

    // -----------------------------------------------------------------------
    // Phase D: Concurrent multi-session pgwire pressure
    //   Prepared statements + portal parameters + suspended portals +
    //   nested savepoints + active spilling/unspillable queries simultaneously.
    // -----------------------------------------------------------------------
    let workers = 6usize;
    let start_barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let barrier = Arc::clone(&start_barrier);
        let worker_seed = seed.wrapping_add((w as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95));
        handles.push(thread::spawn(move || {
            let mut wrng = Rng::new(worker_seed);
            let mut conn = connect_pg(addr);
            barrier.wait();

            // 1. Parse several prepared statements (some oversized to push per-conn 64 KiB and
            //    global 256 KiB SessionMemoryPool limits).
            let mut opened_stmts: Vec<String> = Vec::new();
            for s_idx in 0..4 {
                let sname = format!("w{w}_s{s_idx}");
                let pad_len = if s_idx == 3 {
                    wrng.range(6_000, 12_000)
                } else {
                    wrng.range(256, 1_500)
                };
                let sql = format!(
                    "SELECT id, cat, $1::TEXT FROM docs WHERE id <= 40 AND cat <> '{}'",
                    "p".repeat(pad_len)
                );
                let out = send_parse_sync(&mut conn, &sname, &sql);
                assert_outcome(
                    &out,
                    Expectation::SucceedOr53200,
                    storage,
                    seed,
                    "phase_d_parse",
                );
                if out.errors.is_empty() {
                    opened_stmts.push(sname);
                }
            }

            // 2. Bind large portal params and suspend portals (`max_rows = 1`) so multiple
            //    sessions retain live `StoredPortal` + `StreamingPortal` state simultaneously.
            let mut opened_portals: Vec<String> = Vec::new();
            for (p_idx, sname) in opened_stmts.iter().take(2).enumerate() {
                let pname = format!("w{w}_p{p_idx}");
                let param_len = if p_idx == 1 {
                    wrng.range(24_000, 48_000)
                } else {
                    wrng.range(4_000, 10_000)
                };
                let param = vec![b'q'; param_len];
                let out = send_bind_exec_sync(&mut conn, &pname, sname, &[&param], 1);
                assert_outcome(
                    &out,
                    Expectation::SucceedOr53200,
                    storage,
                    seed,
                    "phase_d_bind_suspend",
                );
                if out.errors.is_empty() {
                    opened_portals.push(pname);
                }
            }

            // 3. Explicit transaction with nested savepoints + DML + rollback to savepoint +
            //    full rollback (zero net data mutation).
            let out = run_simple(&mut conn, "BEGIN");
            assert_outcome(&out, Expectation::MustSucceed, storage, seed, "phase_d_begin");
            let out = run_simple(&mut conn, "SAVEPOINT sp1");
            assert_outcome(&out, Expectation::MustSucceed, storage, seed, "phase_d_sp1");
            let fake_id = 100_000 + (w as i64) * 100;
            let out = run_simple(
                &mut conn,
                &format!(
                    "INSERT INTO docs VALUES ({fake_id}, 'tmp', 1, repeat('s ', 600), '{{\"tier\":1}}')"
                ),
            );
            assert_outcome(
                &out,
                Expectation::SucceedOr53200,
                storage,
                seed,
                "phase_d_sp1_insert",
            );
            let out = run_simple(&mut conn, "ROLLBACK TO SAVEPOINT sp1");
            assert_outcome(
                &out,
                Expectation::MustSucceed,
                storage,
                seed,
                "phase_d_rollback_sp1",
            );
            let out = run_simple(&mut conn, "SAVEPOINT sp2");
            assert_outcome(&out, Expectation::MustSucceed, storage, seed, "phase_d_sp2");
            // Fire an unspillable OOM query inside the savepoint and recover cleanly via
            // ROLLBACK TO SAVEPOINT.
            let out = run_simple(&mut conn, "SELECT array_agg(repeat('o', 4096)) FROM docs");
            assert_outcome(
                &out,
                Expectation::MustOom53200,
                storage,
                seed,
                "phase_d_in_txn_oom",
            );
            let out = run_simple(&mut conn, "ROLLBACK TO SAVEPOINT sp2");
            assert_outcome(
                &out,
                Expectation::MustSucceed,
                storage,
                seed,
                "phase_d_recover_sp2",
            );
            let out = run_simple(&mut conn, "ROLLBACK");
            assert_outcome(
                &out,
                Expectation::MustSucceed,
                storage,
                seed,
                "phase_d_rollback",
            );

            // 4. Concurrent spilling query under active session pressure.
            let out = run_simple(
                &mut conn,
                "SELECT grp, COUNT(*), MAX(id) FROM docs GROUP BY grp ORDER BY grp",
            );
            assert_outcome(
                &out,
                Expectation::SucceedOr53200,
                storage,
                seed,
                "phase_d_spilling_agg",
            );

            // 5. Explicitly close portals & statements, then terminate cleanly.
            for pname in &opened_portals {
                let out = send_close_sync(&mut conn, b'P', pname);
                assert_outcome(
                    &out,
                    Expectation::MustSucceed,
                    storage,
                    seed,
                    "phase_d_close_portal",
                );
            }
            for sname in &opened_stmts {
                let out = send_close_sync(&mut conn, b'S', sname);
                assert_outcome(
                    &out,
                    Expectation::MustSucceed,
                    storage,
                    seed,
                    "phase_d_close_stmt",
                );
            }
            send_terminate(&mut conn);
        }));
    }
    for h in handles {
        h.join().expect("phase D worker thread panicked");
    }

    // Wait briefly for server worker threads to finish tearing down terminated sockets.
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (srv.session_memory_used_bytes() != 0 || mgr.used(MemoryClass::Query) != 0)
        && std::time::Instant::now() < wait_deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        srv.session_memory_used_bytes(),
        0,
        "[{storage:?}/seed={seed}] session memory leaked after multi-session phase D"
    );
    assert_eq!(
        mgr.used(MemoryClass::Query),
        0,
        "[{storage:?}/seed={seed}] Query memory leaked after multi-session phase D"
    );
    assert_eq!(
        mgr.used(MemoryClass::TxnSpill),
        0,
        "[{storage:?}/seed={seed}] TxnSpill leaked after multi-session phase D"
    );

    // Verify zero corruption after Phase A-D.
    let init_sum: i64 = (1..=INITIAL_ROWS).sum();
    let out = run_simple(&mut setup, "SELECT COUNT(*), SUM(id) FROM docs");
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "post_phase_d_integrity",
    );
    assert_eq!(
        out.rows,
        vec![vec![INITIAL_ROWS.to_string(), init_sum.to_string()]]
    );

    // -----------------------------------------------------------------------
    // Phase E: Large multi-chunk UPDATE + DELETE DML on derived-indexed table
    //          (BITMAP + FULLTEXT + JSON_BITMAP) with out-of-row blobs
    // -----------------------------------------------------------------------
    // E1. Rollback multi-chunk DML over >256 rows leaves table & derived indexes unchanged.
    for (label, sql) in [
        ("phase_e_rb_begin", "BEGIN"),
        (
            "phase_e_rb_upd",
            "UPDATE docs SET cat = 'rb_cat', body = 'rb_tok ' || repeat('r ', 2300), meta = '{\"tier\":7}' WHERE id <= 280",
        ),
        ("phase_e_rb_del", "DELETE FROM docs WHERE id > 280"),
        ("phase_e_rb_end", "ROLLBACK"),
    ] {
        let out = run_simple(&mut setup, sql);
        assert_outcome(&out, Expectation::MustSucceed, storage, seed, label);
    }
    let out = run_simple(&mut setup, "SELECT COUNT(*), SUM(id) FROM docs");
    assert_outcome(
        &out,
        Expectation::MustSucceed,
        storage,
        seed,
        "phase_e_after_rb_check",
    );
    assert_eq!(
        out.rows,
        vec![vec![INITIAL_ROWS.to_string(), init_sum.to_string()]]
    );

    // E2. Commit multi-chunk UPDATE (300 rows > 256) + DELETE (60 rows) with 4.6 KiB blobs.
    const SURVIVING_ROWS: i64 = 300;
    for (label, sql) in [
        ("phase_e_begin", "BEGIN"),
        (
            "phase_e_upd",
            "UPDATE docs \
             SET cat = 'updated_' || CAST(grp AS TEXT), \
                 body = 'omega' || CAST(id AS TEXT) || ' ' || repeat('w ', 2300), \
                 meta = json_build_object('tier', 9, 'id', id) \
             WHERE id <= 300",
        ),
        ("phase_e_del", "DELETE FROM docs WHERE id > 300"),
        ("phase_e_commit", "COMMIT"),
    ] {
        let out = run_simple(&mut setup, sql);
        assert_outcome(&out, Expectation::MustSucceed, storage, seed, label);
    }

    // Verify exact post-DML table + BITMAP + FULLTEXT + JSON_BITMAP integrity.
    let expected_sum: i64 = (1..=SURVIVING_ROWS).sum();
    let expected_grp0 = (1..=SURVIVING_ROWS).filter(|i| i % 8 == 0).count();
    for (label, sql, expected) in [
        (
            "verify_table_digest",
            "SELECT COUNT(*), SUM(id) FROM docs",
            vec![vec![SURVIVING_ROWS.to_string(), expected_sum.to_string()]],
        ),
        (
            "verify_bitmap_new",
            "SELECT COUNT(*) FROM docs WHERE cat = 'updated_0'",
            vec![vec![expected_grp0.to_string()]],
        ),
        (
            "verify_bitmap_old_gone",
            "SELECT COUNT(*) FROM docs WHERE cat = 'cat_0'",
            vec![vec!["0".to_owned()]],
        ),
        (
            "verify_fts_new",
            "SELECT COUNT(*) FROM docs WHERE fts_match('omega1')",
            vec![vec!["1".to_owned()]],
        ),
        (
            "verify_fts_deleted_gone",
            "SELECT COUNT(*) FROM docs WHERE fts_match('alpha350')",
            vec![vec!["0".to_owned()]],
        ),
        (
            "verify_jbm_new",
            "SELECT COUNT(*) FROM docs WHERE meta->>'tier' = '9'",
            vec![vec![SURVIVING_ROWS.to_string()]],
        ),
    ] {
        let out = run_simple(&mut setup, sql);
        assert_outcome(&out, Expectation::MustSucceed, storage, seed, label);
        assert_eq!(
            out.rows, expected,
            "[{storage:?}/seed={seed}/{label}] post-DML digest mismatch"
        );
    }

    send_terminate(&mut setup);
    drop(setup);

    // Wait for setup connection teardown so all session/query accounting returns to exact 0.
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (srv.session_memory_used_bytes() != 0 || mgr.used(MemoryClass::Query) != 0)
        && std::time::Instant::now() < wait_deadline
    {
        thread::sleep(Duration::from_millis(10));
    }

    let _ = mgr.arbitrator().trim_free_list();
    let drift = tracker.sample_manager(&mgr);

    assert_eq!(
        ALLOC.injected_failures(),
        0,
        "[{storage:?}/seed={seed}] tight 2.5x CountingAlloc cap ({tight_headroom} B over baseline {baseline_live} B) was breached!"
    );
    assert_eq!(
        srv.session_memory_used_bytes(),
        0,
        "[{storage:?}/seed={seed}] Server session memory leaked at shutdown"
    );
    assert_eq!(
        mgr.used(MemoryClass::Query),
        0,
        "[{storage:?}/seed={seed}] MemoryClass::Query leaked at shutdown"
    );
    assert_eq!(
        mgr.used(MemoryClass::TxnSpill),
        0,
        "[{storage:?}/seed={seed}] MemoryClass::TxnSpill leaked at shutdown"
    );
    assert_eq!(
        mgr.arbitrator().snapshot().work_slab_bytes,
        0,
        "[{storage:?}/seed={seed}] WorkSlab leaked at shutdown"
    );
    assert!(
        drift.untracked_bytes <= 2 << 20,
        "[{storage:?}/seed={seed}] post-workload untracked_bytes too high: {drift:?}"
    );

    ALLOC.set_cap(None);
    srv.shutdown().expect("shutdown server");
}

#[test]
fn adversarial_oom_oracle_row() {
    let _lock = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = AllocReset;
    for seed in oracle_seeds(&[0x5501_0001, 0x5501_0002, 0x5501_0003]) {
        run_adversarial_oracle_seed(StorageKind::Row, seed);
    }
}

#[test]
fn adversarial_oom_oracle_column() {
    let _lock = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = AllocReset;
    for seed in oracle_seeds(&[0x5502_0001, 0x5502_0002, 0x5502_0003]) {
        run_adversarial_oracle_seed(StorageKind::Column, seed);
    }
}
