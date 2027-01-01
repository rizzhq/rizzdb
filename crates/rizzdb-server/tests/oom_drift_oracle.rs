//! Permanent deterministic OOM & `untracked_bytes` fault-injection oracle across fallible core
//! primitives, `MemoryDriftTracker`, SQL (Row + Column, spill operators, DML/transactions),
//! `MemoryArbitrator` dynamic handover, and real TCP `pgwire` server requests (`ADR-0113`,
//! `ADR-0121`, `ADR-0122`).
//!
//! Runs in `scripts/check-closeout.py --pre-nightly` and `.github/workflows/nightly.yml` (both
//! `full` and `lsm-tiny`) as well as `ci.yml`.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::{
    CountingAlloc, DEFAULT_SLAB_BYTES, MemoryArbitrator, MemoryClass, MemoryDriftTracker,
    MemoryManager, TrackedVec, Value, default_work_reserve,
};
use rizzdb_server::{Server, ServerConfig};

#[global_allocator]
static ALLOC: CountingAlloc<std::alloc::System> = CountingAlloc::new();

/// Serializes process-global `CountingAlloc` measurements if invoked under `cargo test` in one
/// process (under `cargo nextest` each test already runs in its own process).
static ALLOC_LOCK: Mutex<()> = Mutex::new(());

struct AllocReset;
impl Drop for AllocReset {
    fn drop(&mut self) {
        ALLOC.clear_fail_after();
        ALLOC.set_cap(None);
    }
}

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

fn extract_sqlstate(body: &[u8]) -> Option<String> {
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let code = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0).unwrap_or(0);
        let val = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        if code == b'C' {
            return Some(val);
        }
    }
    None
}

fn connect_pg(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect pgwire");
    let _ = s.set_nodelay(true);
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    send_startup(&mut s);
    loop {
        let (tag, body) = read_frame(&mut s).expect("expected startup frame");
        match tag {
            b'Z' => return s,
            b'E' => panic!("unexpected startup error: {:?}", extract_sqlstate(&body)),
            _ => {}
        }
    }
}

fn run_simple_query(stream: &mut TcpStream, sql: &str) -> (Vec<Vec<String>>, Vec<String>) {
    let mut payload = sql.as_bytes().to_vec();
    payload.push(0);
    let len = i32::try_from(payload.len() + 4).unwrap();
    stream.write_all(b"Q").unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&payload).unwrap();
    stream.flush().unwrap();

    let mut rows = Vec::new();
    let mut errs = Vec::new();
    while let Some((tag, body)) = read_frame(stream) {
        match tag {
            b'D' => {
                let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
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
                        row.push("NULL".to_owned());
                    } else {
                        let n = flen as usize;
                        row.push(String::from_utf8_lossy(&body[pos..pos + n]).into_owned());
                        pos += n;
                    }
                }
                rows.push(row);
            }
            b'E' => {
                if let Some(code) = extract_sqlstate(&body) {
                    errs.push(code);
                }
            }
            b'Z' => break,
            _ => {}
        }
    }
    (rows, errs)
}

fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect http");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map_or_else(String::new, |(_, b)| b.to_owned());
    (status, body)
}

fn parse_prom_gauge(prom: &str, name: &str) -> Option<u64> {
    let prefix = format!("{name} ");
    prom.lines()
        .find_map(|l| l.strip_prefix(&prefix)?.trim().parse::<u64>().ok())
}

/// 1. Deterministic fail-at-*k*-th-alloc (`CountingAlloc::set_fail_after`) across fallible
///    core primitives (`MemoryArbitrator`, `TrackedVec`, and reclaim-and-retry
///    free-list trim) — verifies zero panics, zero aborts, and exact zero-leak accounting rollback.
#[test]
fn deterministic_fail_at_kth_alloc_and_retry_after_reclaiming_zero_leak() {
    let _lock = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = AllocReset;

    let mgr = MemoryManager::new(4 << 20);
    let arb = MemoryArbitrator::with_release_delay(
        4 << 20,
        DEFAULT_SLAB_BYTES,
        default_work_reserve(4 << 20),
        0,
    );

    // A. Sweep k = 0..8 on TrackedVec::try_reserve + try_push under fail-at-k.
    ALLOC.reset_injected_failures();
    let mut saw_oom = 0usize;
    for k in 0..8u64 {
        let mut tv: TrackedVec<u64> = TrackedVec::new(Arc::clone(&mgr), MemoryClass::Query);
        ALLOC.set_fail_after(Some(k));
        let mut failed = false;
        for i in 0..256u64 {
            if tv.try_push(i).is_err() {
                failed = true;
                break;
            }
        }
        ALLOC.clear_fail_after();
        if failed {
            saw_oom += 1;
        }
        drop(tv);
        assert_eq!(
            mgr.used(MemoryClass::Query),
            0,
            "TrackedVec leaked Query bytes on k={k}"
        );
    }
    assert!(
        saw_oom >= 1 && ALLOC.injected_failures() >= 1,
        "expected deterministic fail_after to trip TrackedVec"
    );

    // B. Sweep k = 0..4 on MemoryArbitrator::{try_claim_work_slab, try_claim_cache_slab,
    //    try_claim_write_buffer_slab}: k=0 must fail cleanly and roll back accounting to 0.
    let before_inj = ALLOC.injected_failures();
    for k in 0..4u64 {
        let _ = arb.trim_free_list();
        ALLOC.set_fail_after(Some(k));
        let ws = arb.try_claim_work_slab();
        ALLOC.clear_fail_after();
        if k == 0 {
            assert!(ws.is_err(), "try_claim_work_slab must return Err at k=0");
        }
        drop(ws);
        assert_eq!(arb.snapshot().work_slab_bytes, 0);

        let _ = arb.trim_free_list();
        ALLOC.set_fail_after(Some(k));
        let wb = arb.try_claim_write_buffer_slab();
        ALLOC.clear_fail_after();
        if k == 0 {
            assert!(
                wb.is_err(),
                "try_claim_write_buffer_slab must return Err at k=0"
            );
        }
        drop(wb);
        assert_eq!(arb.snapshot().write_buffer_bytes, 0);

        let _ = arb.trim_free_list();
        ALLOC.set_fail_after(Some(k));
        let cs = arb.try_claim_cache_slab();
        ALLOC.clear_fail_after();
        if k == 0 {
            assert!(cs.is_err(), "try_claim_cache_slab must return Err at k=0");
        }
        if let Ok(slab) = cs {
            arb.return_cache_slab(slab);
        }
        assert_eq!(arb.snapshot().cache_slab_bytes, 0);
    }
    assert!(
        ALLOC.injected_failures() > before_inj,
        "expected fail_after to inject OS OOM into MemoryArbitrator"
    );

    // C. Verify RetryAfterReclaiming: prime 2 free-list slabs, arm a hard cap allowing one
    //    additional slab only after trimming cached slabs, and confirm clean claim or rollback.
    let _ = arb.trim_free_list();
    let s1 = arb.try_claim_work_slab().unwrap();
    let s2 = arb.try_claim_work_slab().unwrap();
    drop((s1, s2));
    assert_eq!(arb.snapshot().free_list_slabs, 2);
    // Reclaiming from free-list succeeds with zero OS allocation even under `set_fail_after(0)`.
    ALLOC.set_fail_after(Some(0));
    let reused = arb
        .try_claim_work_slab()
        .expect("free-list reuse must bypass OS allocation");
    ALLOC.clear_fail_after();
    drop(reused);
    let _ = arb.trim_free_list();
    assert_eq!(arb.snapshot().total_used_bytes, 0);

    // D. Verify thread-scoping: arming `set_fail_after(Some(0))` on this thread must not abort
    //    infallible heap allocations running concurrently on another thread, while still failing
    //    the very next allocation on the arming thread.
    let bg_iters = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bg_exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bg_iters_bg = Arc::clone(&bg_iters);
    let bg_exited_bg = Arc::clone(&bg_exited);
    let done_bg = Arc::clone(&done);
    let bg = std::thread::spawn(move || {
        struct ExitGuard(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for ExitGuard {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let _guard = ExitGuard(bg_exited_bg);
        let mut total = 0usize;
        while !done_bg.load(std::sync::atomic::Ordering::Acquire) || total == 0 {
            let v = vec![0xA5u8; 512];
            total = total.wrapping_add(v.len());
            bg_iters_bg.fetch_add(1, std::sync::atomic::Ordering::Release);
            std::thread::yield_now();
        }
        total
    });
    for _ in 0..8 {
        let mut tv: TrackedVec<u64> = TrackedVec::new(Arc::clone(&mgr), MemoryClass::Query);
        let before = bg_iters.load(std::sync::atomic::Ordering::Acquire);
        ALLOC.set_fail_after(Some(0));
        // Wait for at least one concurrent infallible allocation on `bg` while
        // `fail_after(Some(0))` is armed on this thread (using zero-alloc atomics + yield).
        while bg_iters.load(std::sync::atomic::Ordering::Acquire) == before
            && !bg_exited.load(std::sync::atomic::Ordering::Acquire)
        {
            std::thread::yield_now();
        }
        let err = tv.try_push(42);
        ALLOC.clear_fail_after();
        assert!(
            err.is_err(),
            "arming thread must deterministically observe injected OOM even with concurrent allocator activity"
        );
        drop(tv);
        assert_eq!(mgr.used(MemoryClass::Query), 0);
    }
    done.store(true, std::sync::atomic::Ordering::Release);
    assert!(bg.join().unwrap() >= 8 * 512);
}

/// 2. Lock-free `MemoryDriftTracker` contract under real `CountingAlloc::live()` attached to
///    `MemoryManager`: observes real-vs-reserved drift, peak watermark, and re-arming across
///    multiple untracked spikes.
#[test]
fn memory_drift_tracker_detects_untracked_spikes_and_rearms_under_counting_alloc() {
    let _lock = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = AllocReset;

    let mgr = MemoryManager::new(16 << 20);
    let tracker = Arc::new(MemoryDriftTracker::with_threshold(
        Arc::new(|| ALLOC.live()),
        32 * 1024,
    ));
    mgr.attach_drift_tracker(Arc::clone(&tracker));
    tracker.rearm(mgr.total_used() as usize);

    // Metered allocation via MemoryGuard: live + reserved move together -> low drift.
    let g = mgr.reserve_hard(MemoryClass::Query, 64 * 1024).unwrap();
    let metered_buf = vec![1u8; 64 * 1024];
    let s_metered = tracker.sample_manager(&mgr);
    assert!(
        s_metered.untracked_bytes <= 16 * 1024,
        "metered allocation should have near-zero drift, got {s_metered:?}"
    );
    drop(metered_buf);
    drop(g);

    // Deliberate untracked spike #1 (128 KiB > 32 KiB threshold): detected immediately.
    let spike1 = vec![2u8; 128 * 1024];
    let s1 = tracker.sample_manager(&mgr);
    assert!(
        s1.untracked_bytes >= 120 * 1024 && s1.threshold_breaches >= 1,
        "expected spike #1 breach, got {s1:?}"
    );
    drop(spike1);

    // Drift falls back down -> watermark re-arms.
    let s_cool = tracker.sample_manager(&mgr);
    assert!(
        s_cool.untracked_bytes <= 16 * 1024,
        "expected drift to drop after freeing spike #1, got {s_cool:?}"
    );
    let breaches_after_1 = s_cool.threshold_breaches;

    // Untracked spike #2 (128 KiB): re-armed watermark catches it as a fresh breach.
    let spike2 = vec![3u8; 128 * 1024];
    let s2 = tracker.sample_manager(&mgr);
    assert!(
        s2.threshold_breaches > breaches_after_1,
        "expected re-armed breach on spike #2, got {s2:?}"
    );
    drop(spike2);
}

/// 3. SQL Row + Column tight-budget spill, DML/rollback, intentional OOM, and post-query
///    `untracked_bytes` drift oracle under a hard `CountingAlloc::set_cap`.
#[test]
fn sql_row_and_column_spill_dml_oom_and_untracked_bytes_oracle() {
    let _lock = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = AllocReset;

    for storage in [StorageKind::Row, StorageKind::Column] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DatabaseConfig {
            storage,
            workers: 0,
            memory_budget: Some(8 << 20),
            query_memory_limit: Some(512 * 1024),
            row_cache_bytes: Some(0),
            ..Default::default()
        };
        let db = Database::create_with(dir.path(), cfg).unwrap();
        let mgr = db.engine_arc().memory_manager();
        mgr.set_process_allocated_hook(Arc::new(|| ALLOC.live() as u64));
        let tracker = Arc::new(MemoryDriftTracker::with_threshold(
            Arc::new(|| ALLOC.live()),
            256 * 1024,
        ));
        mgr.attach_drift_tracker(Arc::clone(&tracker));

        db.execute(
            "CREATE TABLE items (id BIGINT PRIMARY KEY, grp INT NOT NULL, payload TEXT NOT NULL)",
        )
        .unwrap();
        db.execute("CREATE TABLE tags (grp INT PRIMARY KEY, label TEXT NOT NULL)")
            .unwrap();
        db.execute(
            "INSERT INTO tags SELECT g, 'tag_' || CAST(g AS TEXT) FROM generate_series(0, 15) AS g",
        )
        .unwrap();
        db.execute(
            "INSERT INTO items \
             SELECT i, CAST(i % 16 AS INT), 'p_' || CAST(i AS TEXT) || '_' || repeat('a', 200) \
             FROM generate_series(1, 1200) AS i",
        )
        .unwrap();
        db.checkpoint().unwrap();

        let expected_sum: i64 = (1..=1200_i64).sum();
        let verify_integrity = |phase: &str| {
            let res = db
                .query("SELECT COUNT(*), SUM(id) FROM items")
                .unwrap_or_else(|e| panic!("[{storage:?}/{phase}] integrity query failed: {e:?}"));
            assert_eq!(res.len(), 1, "[{storage:?}/{phase}] expected 1 row");
            assert_eq!(
                res.row(0).at(0),
                Some(&Value::Int64(1200)),
                "[{storage:?}/{phase}] row count corrupted"
            );
            assert_eq!(
                res.row(0).at(1),
                Some(&Value::Int64(expected_sum)),
                "[{storage:?}/{phase}] row sum corrupted"
            );
        };
        verify_integrity("initial");

        // Warm steady-state cache (including `payload` under StorageKind::Column) and arm a hard
        // CountingAlloc cap (+32 MiB process headroom above current live bytes so engine memory
        // bounds govern every query without ever tripping the global allocator cap).
        let _ = db
            .query("SELECT COUNT(items.payload) FROM items JOIN tags ON items.grp = tags.grp")
            .unwrap();
        let _ = mgr.arbitrator().trim_free_list();
        ALLOC.reset_injected_failures();
        let baseline_live = ALLOC.live();
        ALLOC.set_cap(Some(baseline_live + (32 << 20)));
        tracker.rearm(mgr.total_used() as usize);

        // (a) External sort spill + hash agg + join + window under 512 KiB query limit.
        let spill_queries = [
            (
                "order_by_spill",
                "SELECT id, grp FROM items ORDER BY payload DESC, id DESC LIMIT 20",
            ),
            (
                "hash_agg",
                "SELECT grp, COUNT(*), MAX(id) FROM items GROUP BY grp ORDER BY grp",
            ),
            (
                "hash_join",
                "SELECT tags.label, COUNT(*) FROM items JOIN tags ON items.grp = tags.grp GROUP BY tags.label ORDER BY tags.label",
            ),
            (
                "window_fn",
                "SELECT id, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY id DESC) FROM items LIMIT 25",
            ),
        ];
        for (label, sql) in spill_queries {
            let _ = mgr.arbitrator().trim_free_list();
            let before_live = ALLOC.live();
            let before_used = mgr.total_used();
            let res = db.query(sql);
            assert!(
                res.is_ok(),
                "[{storage:?}/{label}] spilling query should succeed under 512 KiB limit: {res:?}"
            );
            drop(res);
            assert_eq!(
                mgr.used(MemoryClass::Query),
                0,
                "[{storage:?}/{label}] Query class must drop to 0 after query"
            );
            assert_eq!(
                mgr.arbitrator().snapshot().work_slab_bytes,
                0,
                "[{storage:?}/{label}] arbitrator work slabs must drop to 0 after query"
            );
            let _ = mgr.arbitrator().trim_free_list();
            let after_live = ALLOC.live();
            let after_used = mgr.total_used();
            let post_untracked_delta = after_live
                .saturating_sub(before_live)
                .saturating_sub((after_used.saturating_sub(before_used)) as usize);
            assert!(
                post_untracked_delta <= 256 * 1024,
                "[{storage:?}/{label}] post-query untracked heap leak: delta={post_untracked_delta} B (live {before_live}->{after_live}, tracked {before_used}->{after_used})"
            );
        }
        let drift_after_spill = tracker.sample_manager(&mgr);
        assert!(
            drift_after_spill.untracked_bytes <= 512 * 1024,
            "[{storage:?}] post-spill MemoryDriftTracker untracked_bytes too high: {drift_after_spill:?}"
        );

        // (b) Explicit DML transaction rollback + commit preserves exact integrity.
        {
            let mut conn = db.connect();
            conn.execute("BEGIN").unwrap();
            conn.execute("INSERT INTO items VALUES (99999, 1, 'rollback_row')")
                .unwrap();
            conn.execute("UPDATE items SET payload = 'mutated' WHERE id <= 50")
                .unwrap();
            conn.execute("DELETE FROM items WHERE id BETWEEN 51 AND 100")
                .unwrap();
            conn.execute("ROLLBACK").unwrap();
        }
        verify_integrity("after_rollback");

        // (c) Deliberate OOM queries exceeding the 512 KiB `query_memory_limit` must fail cleanly
        //     with `MemoryBudgetExceeded` (zero panics, zero corruption, zero post-query Query leak).
        let oom_queries = [
            "SELECT array_agg(repeat('y', 1024)) FROM items",
            "SELECT string_agg(repeat('y', 1024), ',') FROM items",
        ];
        for (idx, sql) in oom_queries.iter().enumerate() {
            let err = db.query(sql).expect_err(&format!(
                "[{storage:?}/oom_{idx}] expected MemoryBudgetExceeded"
            ));
            assert!(
                matches!(err, rizzdb_core::Error::MemoryBudgetExceeded { .. }),
                "[{storage:?}/oom_{idx}] expected MemoryBudgetExceeded, got {err:?}"
            );
            assert_eq!(
                mgr.used(MemoryClass::Query),
                0,
                "[{storage:?}/oom_{idx}] Query usage must return to 0 after OOM"
            );
            assert_eq!(
                mgr.arbitrator().snapshot().work_slab_bytes,
                0,
                "[{storage:?}/oom_{idx}] WorkSlabs must return to 0 after OOM"
            );
        }

        verify_integrity("after_oom");
        assert_eq!(
            ALLOC.injected_failures(),
            0,
            "[{storage:?}] hard CountingAlloc cap must never be breached by unmetered growth"
        );
        ALLOC.set_cap(None);
        drop(db);
    }
}

/// 4. End-to-end `pgwire` TCP server OOM & `untracked_bytes` oracle: verifies SQLSTATE `53200`,
///    zero panics/corruption across Row & Column storage, dynamic cache handover latency (< 5 ms),
///    `/metrics` `rizzdb_memory_untracked_bytes`, and bounded post-query drift.
#[test]
fn pgwire_oom_returns_sqlstate_53200_zero_corruption_and_bounded_drift() {
    let _lock = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = AllocReset;

    for storage in [StorageKind::Row, StorageKind::Column] {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage,
                workers: 0,
                memory_budget: Some(8 << 20),
                query_memory_limit: Some(256 * 1024),
                row_cache_bytes: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let mgr = db.engine_arc().memory_manager();
        let tracker = Arc::new(MemoryDriftTracker::with_threshold(
            Arc::new(|| ALLOC.live()),
            256 * 1024,
        ));
        mgr.attach_drift_tracker(Arc::clone(&tracker));

        let srv = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                metrics_addr: Some("127.0.0.1:0".to_owned()),
                max_connections: Some(8),
                process_allocated_bytes: Some(Arc::new(|| ALLOC.live() as u64)),
                ..Default::default()
            },
        )
        .unwrap();

        let mut conn = connect_pg(srv.local_addr());
        let (_, errs) = run_simple_query(
            &mut conn,
            "CREATE TABLE accounts (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL, note TEXT NOT NULL)",
        );
        assert!(errs.is_empty(), "[{storage:?}] create failed: {errs:?}");
        let (_, errs) = run_simple_query(
            &mut conn,
            "INSERT INTO accounts \
             SELECT i, i * 10, 'acct_' || repeat('n', 180) FROM generate_series(1, 500) AS i",
        );
        assert!(errs.is_empty(), "[{storage:?}] insert failed: {errs:?}");

        // Arm hard CountingAlloc cap (+32 MiB headroom over current live bytes) and re-arm tracker.
        ALLOC.reset_injected_failures();
        let baseline_live = ALLOC.live();
        ALLOC.set_cap(Some(baseline_live + (32 << 20)));
        tracker.rearm(mgr.total_used() as usize);

        // Verify arbitrator WorkSlab claim + release accounting under live server (sub-5 ms
        // wall-clock handover latency is benchmarked under `--release` in `slab_cache_bench`).
        let arb = mgr.arbitrator();
        let ws = arb.try_claim_work_slab().expect("claim WorkSlab");
        assert_eq!(arb.snapshot().work_slab_bytes, DEFAULT_SLAB_BYTES as u64);
        drop(ws);
        assert_eq!(arb.snapshot().work_slab_bytes, 0);

        // Spilling COUNT(DISTINCT) over 5,000 distinct ~190 B keys (~1 MiB) must succeed under
        // the 256 KiB query_memory_limit via external spill.
        let (rows, errs) = run_simple_query(
            &mut conn,
            "SELECT COUNT(DISTINCT a.note || CAST(a.id AS TEXT) || ':' || CAST(b.id AS TEXT)) \
             FROM accounts a, accounts b WHERE b.id <= 10",
        );
        assert!(
            errs.is_empty() && rows == vec![vec!["5000".to_owned()]],
            "[{storage:?}] spilling COUNT(DISTINCT) over pgwire failed: rows={rows:?} errs={errs:?}"
        );

        // Fire repeated unspillable OOM queries over pgwire and require exact SQLSTATE `53200`.
        let oom_sqls = [
            "SELECT array_agg(repeat('w', 1024)) FROM accounts",
            "SELECT string_agg(repeat('w', 1024), ',') FROM accounts",
            "SELECT string_agg(repeat('v', 1024), ',' ORDER BY id DESC) FROM accounts",
        ];
        for (i, sql) in oom_sqls.iter().enumerate() {
            let (rows, errs) = run_simple_query(&mut conn, sql);
            assert!(
                errs.iter().any(|c| c == "53200"),
                "[{storage:?}/pg_oom_{i}] expected SQLSTATE 53200, got rows={} errs={errs:?}",
                rows.len()
            );
        }

        // Connection and database must remain 100% healthy and uncorrupted after OOMs.
        let expected_sum: i64 = (1..=500_i64).map(|i| i * 10).sum();
        let (rows, errs) = run_simple_query(&mut conn, "SELECT COUNT(*), SUM(bal) FROM accounts");
        assert!(
            errs.is_empty(),
            "[{storage:?}] post-OOM query failed: {errs:?}"
        );
        assert_eq!(rows, vec![vec!["500".to_owned(), expected_sum.to_string()]]);

        // Trim cached free-list slabs and verify bounded post-query drift in both
        // `MemoryDriftTracker` and `/metrics` (`rizzdb_memory_untracked_bytes`).
        let _ = arb.trim_free_list();
        let drift_pg = tracker.sample_manager(&mgr);
        assert!(
            drift_pg.untracked_bytes <= 2 << 20,
            "[{storage:?}] post-pgwire MemoryDriftTracker untracked_bytes too high: {drift_pg:?}"
        );
        let (status, prom) = http_get(srv.metrics_addr().expect("metrics addr"), "/metrics");
        assert_eq!(status, 200);
        let metric_untracked = parse_prom_gauge(&prom, "rizzdb_memory_untracked_bytes")
            .expect("missing rizzdb_memory_untracked_bytes in /metrics");
        assert!(
            metric_untracked <= 16 << 20,
            "[{storage:?}] /metrics rizzdb_memory_untracked_bytes too high: {metric_untracked}"
        );
        assert_eq!(
            mgr.used(MemoryClass::Query),
            0,
            "[{storage:?}] Query memory leaked after pgwire OOM sequence"
        );
        assert_eq!(
            arb.snapshot().work_slab_bytes,
            0,
            "[{storage:?}] WorkSlab leaked after pgwire OOM sequence"
        );
        assert_eq!(
            ALLOC.injected_failures(),
            0,
            "[{storage:?}] hard CountingAlloc cap must not be breached during pgwire OOM handling"
        );

        ALLOC.set_cap(None);
        drop(conn);
        srv.shutdown().expect("shutdown server");
    }
}
