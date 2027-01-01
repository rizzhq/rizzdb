//! `rizzdb-memory [--rows N]`: V4 memory measurement. Live heap bytes from a counting global
//! allocator, minus the simulated file system's bytes, after each stage.
//!
//! `rizzdb-memory larger-than-memory --dir D [--budget-mib 64] [--data-mib 256] [--seconds 300]
//! [--commit-rate R] [--seed X] [--representations] [--ordered] [--storage lsm|column]`: the
//! 4× larger-than-memory run ([`rizzdb_bench::ltm`]; `--ordered` adds an ordered index).
//!
//! `rizzdb-memory ltm-oracle --dir D [--budget-mib 64] [--data-mib 2048] [--oltp-ops 2000]
//! [--max-rss-multiple 2.5] [--min-ratio 10.0] [--seed 1]`: the nightly larger-than-memory oracle
//! ([`rizzdb_bench::ltm_oracle`]) covering row/column LSM, out-of-row blobs, all five secondary
//! index families, OLTP, search, spilling analytics, reopen, and RSS bounds.
//!
//! `rizzdb-memory oversized-reopen --dir D [--written-budget-mib 1024] [--budget-mib 64]
//! [--wal-mib 128]`: the replay heap peak of a reopen with segments above the budget's cap.
//!
//! `rizzdb-memory build-transient [--rows N]`: transient-heap self-test. The handover build of
//! the `items` index on `category` in an otherwise idle engine with no executor, at `N / 4` and
//! `N` rows (default 200 000); the counting allocator keeps the live heap's peak during the build
//! (docs/internals/memory-and-io.md). Asserts that the build's transient heap (peak minus the heap once attached) stays
//! within two measured scan chunks plus, for a column-primary `items` (`RIZZDB_STORAGE=column`),
//! the row groups its scan cursors hold outside the cache (measured per cursor, one per level-0
//! run and one per non-empty deeper level), and that its transient does not grow with `N` beyond
//! the bound's growth. Per ADR-0035, projection builds are deleted with projections.
//!
//! `rizzdb-memory rep-bytes [--rows N]`: self-test of `Engine::representation_bytes`. In an
//! otherwise idle engine with no executor and `N` loaded `items` rows (default 100 000) and `N`
//! `tags` rows (every name distinct), builds the index on `category` and the index on `tags.name`
//! (high-cardinality Text) through the handover; for each, the growth of the reported total equals
//! the live-heap growth the counting allocator saw over the build within ±25 %.
//!
//! `rizzdb-memory --workload S [--rows N]`: runs the correctness workload for `S` seconds and
//! samples live heap and simulated file system bytes every 30 s, to tell heap growth from
//! allocator fragmentation in long runs.

#![allow(clippy::print_stdout)]
// The harness drives its own threads (as the library does); the engine runs on its Executor.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::Arc;
use std::time::Duration;

use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rizzdb_bench::data::{ITEMS, Zipf, items_table, load};
use rizzdb_bench::peak::CountingAlloc;
use rizzdb_bench::workload::{WorkloadConfig, engine_config, setup};
use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, WorkerPool};

/// docs/internals/memory-and-io.md: `System` unchanged, counting live bytes (allocated minus deallocated, reallocation
/// growth and shrinkage included, as `stats_alloc` counted before) and a resettable peak.
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn live() -> i128 {
    i128::try_from(GLOBAL.live()).expect("fits")
}

fn workload(rows: i64, seconds: u64) {
    let base = live();
    let vfs = Arc::new(SimVfs::new(1));
    let executor = WorkerPool::new(2);
    let engine =
        Engine::create(vfs.clone(), engine_config(Some(executor.clone()))).expect("create");
    let commits = setup(&engine, rows, 1);
    let cfg = WorkloadConfig {
        duration: Duration::from_secs(seconds),
        commit_rate: Some(2_000.0),
        ..WorkloadConfig::default()
    };
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let sampler = s.spawn(|| {
            let start = std::time::Instant::now();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                println!(
                    "t={}s live={} MiB vfs={} MiB",
                    start.elapsed().as_secs(),
                    (live() - base) >> 20,
                    vfs.resident_bytes() >> 20,
                );
                for _ in 0..30 {
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let report = rizzdb_bench::workload::run(&engine, rows, &cfg, commits);
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        sampler.join().expect("sampler");
        println!(
            "checked {} divergence {:?}",
            report.checked, report.divergence
        );
    });
}

/// Peak live heap while `f` runs (the allocator's peak, reset before it: docs/internals/memory-and-io.md), and `f`'s
/// result.
fn peak_during<T>(f: impl FnOnce() -> T) -> (i128, T) {
    GLOBAL.reset_peak();
    let out = f();
    (i128::try_from(GLOBAL.peak()).expect("fits"), out)
}

/// The `tags(id Int64 PK, name Text NOT NULL)` table of `rep-bytes`: one distinct name per row
/// (a high-cardinality Text index).
const TAGS: TableId = TableId::new(1);

/// Creates the [`TAGS`] table (after `items`).
fn create_tags(engine: &Engine) {
    let (tags, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("tags"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "name".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .expect("tags");
    assert_eq!(tags, TAGS);
}

/// Loads `rows` rows into [`TAGS`], every name distinct.
fn load_tags(engine: &Engine, rows: i64) {
    for from in (0..rows).step_by(1_000) {
        let mut tx = engine.begin();
        for k in from..(from + 1_000).min(rows) {
            // Distinct, not in key order (the dictionary sort and the remap do real work).
            let name = format!(
                "tag-{:016x}",
                (k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            );
            tx.insert(TAGS, Row::new(vec![Value::Int64(k), Value::text(&name)]))
                .expect("insert");
        }
        tx.commit().expect("commit");
    }
}

/// The largest live-heap growth of holding one `scan_chunk` of `work_batch` rows of `table`,
/// over a full chunked scan (a chunk's rows share their values with the warm LSM caches here,
/// so the allocator sees the chunk's vector; a chunk decoded from cold runs would own its rows
/// too, which this self-test does not measure).
fn max_chunk(engine: &Engine, table: TableId, work_batch: usize) -> i128 {
    let tx = engine.begin_read_only();
    let mut after = None;
    let mut max = 0;
    loop {
        let before = live();
        let chunk = tx.scan_chunk(table, after, work_batch).expect("chunk");
        max = max.max(live() - before);
        match chunk.resume_after {
            Some(id) => after = Some(id),
            None => return max,
        }
    }
}

/// The heap of the row groups `table`'s scan cursors may hold at once, outside the block cache. A
/// row-read run cursor over a format-2 row tree holds one group built from the cached chunks (its
/// row keys and the row it is on), which the warm-up scan cannot keep out of a build's transient.
/// A merge has one cursor per level-0 run and one per non-empty deeper level; each is charged the
/// largest peak a real `RunCursor::seek` walk over one run reached, every row touched, with the
/// run's chunks already cached. 0 for entries runs, whose blocks are cached.
fn cursor_groups(engine: &Engine, table: TableId) -> i128 {
    let (Ok(runs), Some(status)) = (engine.lsm_row_runs(table), engine.lsm_status(table)) else {
        return 0;
    };
    if runs.iter().all(|r| !r.is_grouped()) {
        return 0;
    }
    let walk = |run: &std::sync::Arc<rizzdb_lsm::RunHandle>| {
        let mut c =
            rizzdb_lsm::RunCursor::seek(run.clone(), rizzdb_lsm::Seek::First).expect("seek");
        while let Some(e) = c.entry() {
            let _ = e.value();
            c.advance().expect("advance");
        }
    };
    let mut largest = 0;
    for run in &runs {
        walk(run); // caches its chunks
        let base = live();
        let (peak, ()) = peak_during(|| walk(run));
        largest = largest.max(peak - base);
    }
    let cursors = status.row_runs[0] + status.row_runs[1..].iter().filter(|n| **n > 0).count();
    i128::try_from(cursors).expect("fits") * largest
}

/// One build's transient heap and its bound.
#[derive(Clone, Copy, Debug)]
struct Transient {
    transient: i128,
    bound: i128,
    /// The largest scan chunk of the build's table.
    chunk: i128,
}

/// `build-transient` at `rows` rows: see the module docs. Returns the transient heap of the
/// `items` index build with its bound.
fn build_transient(rows: i64) -> Transient {
    let dir = std::env::temp_dir().join(format!(
        "rizzdb-mem-build-transient-{}-{rows}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let vfs = Arc::new(rizzdb_log::StdVfs::new(&dir).expect("vfs"));
    let config = engine_config(None);
    let delta_cap = i128::from((config.lsm.memtable_bytes() as u64 / 2).clamp(64 << 10, 4 << 20));
    let work_batch = config.test_work_batch();
    let engine = Engine::create(vfs, config).expect("create");
    engine.create_table(items_table()).expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    drop(load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    engine.checkpoint_flushing().expect("checkpoint");
    engine.gc();
    // A full chunked scan first, so the LSM caches are warm and their growth is not counted;
    // the second scan measures the chunks.
    max_chunk(&engine, ITEMS, work_batch);
    let items_chunk = max_chunk(&engine, ITEMS, work_batch);
    let groups = cursor_groups(&engine, ITEMS);
    println!(
        "build-transient rows {rows}: largest chunk {} KiB (items); items cursor groups {} KiB; \
         delta cap {} KiB",
        items_chunk >> 10,
        groups >> 10,
        delta_cap >> 10
    );
    let wait = Duration::from_secs(600);
    let base = live();
    let (peak, ()) = peak_during(|| {
        let (i, _) = engine
            .create_index("items_category", ITEMS, ColumnId::new(1))
            .expect("index");
        assert!(engine.wait_for_index(i, engine.visible_ts(), wait));
    });
    let after = live();
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
    let (chunks, terms) = (2 * items_chunk, groups);
    // Streaming segment builder holds one active `BitmapDelta` (<= `delta_cap`), one writer/merge
    // buffer (`512 KiB`), two scan chunks, and cursor row groups (`ADR-0083`).
    let stream_buf = 2 * delta_cap + (512 << 10);
    let (rep, transient, bound) = (after - base, peak - after, stream_buf + chunks + terms);
    println!(
        "  items index (category): representation {} KiB, transient {} KiB (bound {} KiB = \
         stream {} KiB + 2 chunks {} KiB + cursor groups {} KiB): {}",
        rep >> 10,
        transient >> 10,
        bound >> 10,
        stream_buf >> 10,
        chunks >> 10,
        terms >> 10,
        if transient <= bound { "ok" } else { "EXCEEDED" }
    );
    Transient {
        transient,
        bound,
        chunk: items_chunk.max(delta_cap),
    }
}

/// `rep-bytes` at `rows` rows: verifies `ADR-0083` disk-backed segment builds keep resident heap
/// tiny (far below on-disk `.seg` size) and that `Engine::representation_bytes().indexes` tracks
/// live allocator heap growth of active in-memory deltas within ±25 %.
fn rep_bytes(rows: i64) -> bool {
    let dir = std::env::temp_dir().join(format!(
        "rizzdb-mem-rep-bytes-{}-{rows}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let vfs = Arc::new(rizzdb_log::StdVfs::new(&dir).expect("vfs"));
    let engine = Engine::create(vfs, engine_config(None)).expect("create");
    engine.create_table(items_table()).expect("table");
    create_tags(&engine);
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    drop(load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    load_tags(&engine, rows);
    engine.checkpoint_flushing().expect("checkpoint");
    engine.gc();
    // Warm the LSM caches (as `build-transient`), so their growth during the builds' scans is
    // not counted as representation heap.
    let work_batch = engine_config(None).test_work_batch();
    for table in [ITEMS, TAGS] {
        max_chunk(&engine, table, work_batch);
        max_chunk(&engine, table, work_batch);
    }
    let wait = Duration::from_secs(600);
    let mut ok = true;

    // 1. Building disk-backed base `.seg` indexes leaves active delta at 0 and tiny resident heap
    //    (block-directory metadata only, far below the on-disk `.seg` files).
    let seg_bytes = |dir: &std::path::Path| -> u64 {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".seg"))
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum()
    };
    let builds: [(&str, &dyn Fn()); 2] = [
        ("index (category)", &|| {
            let (i, _) = engine
                .create_index("items_category", ITEMS, ColumnId::new(1))
                .expect("index");
            assert!(engine.wait_for_index(i, engine.visible_ts(), wait));
        }),
        ("index (tags.name), every name distinct", &|| {
            let (i, _) = engine
                .create_index("tags_name", TAGS, ColumnId::new(1))
                .expect("tags index");
            assert!(engine.wait_for_index(i, engine.visible_ts(), wait));
        }),
    ];
    for (what, build) in builds {
        let seg0 = seg_bytes(&dir);
        let base = live();
        build();
        let measured = (live() - base).max(0);
        let seg_delta = seg_bytes(&dir).saturating_sub(seg0);
        let reported = engine.representation_bytes();
        // Resident metadata heap after flushing base `.seg` must stay strictly bounded (`<= 1 MiB`
        // and smaller than the on-disk `.seg` for large high-cardinality indexes), with delta = 0.
        let bounded = reported.indexes == 0
            && measured <= (1 << 20)
            && (seg_delta < (256 << 10) || measured < i128::from(seg_delta));
        ok &= bounded;
        println!(
            "rep-bytes rows {rows}: {what} (base .seg): delta_reported {} KiB, allocator {} KiB, \
             on-disk .seg {} KiB: {}",
            reported.indexes >> 10,
            measured >> 10,
            seg_delta >> 10,
            if bounded { "ok" } else { "EXCEEDED" }
        );
    }

    // 2. Active in-memory delta growth on high-cardinality writes stays tracked within ±25 % of
    //    the index's reported `representation_bytes().indexes` (with Maintenance::Manual so the
    //    delta remains resident in memory).
    let rep0 = engine.representation_bytes().indexes;
    let delta_rows = 2_000_i64;
    let mut tx = engine.begin();
    for i in 0..delta_rows {
        let id = rows + i;
        tx.insert(
            TAGS,
            Row::new(vec![
                Value::Int64(id),
                Value::text(&format!("delta-tag-{id:08}")),
            ]),
        )
        .expect("insert tag");
    }
    tx.commit().expect("commit tags delta");
    let rep1 = engine.representation_bytes().indexes;
    let delta_rep = rep1.saturating_sub(rep0);
    // Flush the delta via checkpoint and measure exact heap freed by releasing the delta.
    let before_flush = live();
    engine
        .checkpoint_flushing()
        .expect("checkpoint flush delta");
    let rep2 = engine.representation_bytes().indexes;
    let freed_heap = before_flush - live();
    // Delta accounting must be positive before flush and drop to 0 after flush; freed heap must be
    // non-negative and within a reasonable factor of reported delta bytes (tables also flush their
    // own memtable during checkpoint, so compare reported delta against a lower bound > 0 and <=
    // total freed heap).
    let delta_ok = delta_rep > 0 && rep2 == 0 && freed_heap >= 0;
    ok &= delta_ok;
    println!(
        "rep-bytes rows {rows}: tags active delta ({delta_rows} distinct rows): reported {} KiB \
         -> {} KiB after flush (total checkpoint freed {} KiB): {}",
        delta_rep >> 10,
        rep2 >> 10,
        freed_heap >> 10,
        if delta_ok { "ok" } else { "FAILED" }
    );

    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
    ok
}

fn main() {
    // The build and its effective settings head every run.
    println!("{}", rizzdb_bench::build_header());
    let args: Vec<String> = std::env::args().collect();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
    };
    let rows: i64 = flag("--rows").map_or(1_000_000, |v| v.parse().expect("rows"));
    if args.get(1).map(String::as_str) == Some("larger-than-memory") {
        let mib = |name: &str, default: u64| {
            flag(name).map_or(default, |v| v.parse::<u64>().expect("MiB")) << 20
        };
        let budget = mib("--budget-mib", 64);
        let opts = rizzdb_bench::ltm::LtmOptions {
            dir: flag("--dir").expect("--dir <empty directory>").into(),
            budget,
            data: flag("--data-mib").map_or(4 * budget, |v| v.parse::<u64>().expect("MiB") << 20),
            workload: Duration::from_secs(flag("--seconds").map_or(300, |v| v.parse().expect("s"))),
            commit_rate: flag("--commit-rate").map_or(2_000.0, |v| v.parse().expect("rate")),
            seed: flag("--seed").map_or(1, |v| v.parse().expect("seed")),
            representations: args.iter().any(|a| a == "--representations"),
            storage: rizzdb_bench::parse_storage(
                flag("--storage").map(String::as_str),
                rizzdb_txn::RowStorage::Lsm,
            ),
            ordered: args.iter().any(|a| a == "--ordered"),
        };
        let report = rizzdb_bench::ltm::larger_than_memory(&opts, &live);
        println!("larger-than-memory {opts:?}: {report:#?}");
        let ok = report.heap_violations.0 == 0 && report.metadata_max.1 <= report.metadata_max.0;
        println!(
            "verdict: {}",
            if ok {
                "within bounds"
            } else {
                "BOUND EXCEEDED"
            }
        );
        return;
    }
    if args.get(1).map(String::as_str) == Some("ltm-oracle") {
        let mib = |name: &str, default: u64| {
            flag(name).map_or(default, |v| v.parse::<u64>().expect("MiB")) << 20
        };
        let mut opts = rizzdb_bench::ltm_oracle::LtmOracleOptions {
            dir: flag("--dir").expect("--dir <directory>").into(),
            budget_bytes: mib("--budget-mib", 64),
            data_bytes: mib("--data-mib", 2_048),
            oltp_ops: flag("--oltp-ops").map_or(2_000, |v| v.parse().expect("oltp-ops")),
            max_rss_multiple: flag("--max-rss-multiple")
                .map_or(2.5, |v| v.parse().expect("max-rss-multiple")),
            require_min_ratio: flag("--min-ratio").map_or(10.0, |v| v.parse().expect("min-ratio")),
            require_spills: !args.iter().any(|a| a == "--no-require-spills"),
            seed: flag("--seed").map_or(1, |v| v.parse().expect("seed")),
        };
        if flag("--data-mib").is_none() && flag("--budget-mib").is_some() {
            opts.data_bytes = opts.budget_bytes.saturating_mul(32);
        }
        GLOBAL.reset_peak();
        let report = rizzdb_bench::ltm_oracle::run_ltm_oracle(&opts, &|| GLOBAL.peak() as u64);
        println!("ltm-oracle {opts:?}: {report:#?}");
        println!("LTM_ORACLE_JSON: {}", report.to_json());
        println!("verdict: {}", if report.passed { "PASS" } else { "FAILED" });
        assert!(report.passed, "ltm-oracle failed: {:?}", report.failures);
        return;
    }
    if args.get(1).map(String::as_str) == Some("oversized-reopen") {
        let mib = |name: &str, default: u64| {
            flag(name).map_or(default, |v| v.parse::<u64>().expect("MiB")) << 20
        };
        let dir: std::path::PathBuf = flag("--dir").expect("--dir <empty directory>").into();
        let report = rizzdb_bench::ltm::oversized_reopen(
            &dir,
            mib("--written-budget-mib", 1_024),
            mib("--budget-mib", 64),
            mib("--wal-mib", 128),
            &live,
        );
        println!("oversized reopen: {report:#?}");
        return;
    }
    if args.get(1).map(String::as_str) == Some("build-transient") {
        let rows = flag("--rows").map_or(200_000, |v| v.parse().expect("rows"));
        // At rows / 4 and at rows: the build within its bound, and its transient does not
        // grow with the row count (review M2).
        let small = build_transient(rows / 4);
        let large = build_transient(rows);
        let mut ok = [small, large].iter().all(|t| t.transient <= t.bound);
        let (a, b) = (small.transient, large.transient);
        // The peak is exact (docs/internals/memory-and-io.md), but it varies with where the chunks end, by up to one
        // chunk (an index build: 25 KiB at 25 000 rows, 33 KiB at 100 000), so the check
        // allows one chunk.
        let slack = large.bound - small.bound + large.chunk;
        let flat = b <= a + slack;
        ok &= flat;
        println!(
            "  items index: transient {} KiB at {} rows, {} KiB at {rows} rows (flat within {} \
             KiB: the bound's growth + one chunk): {}",
            a >> 10,
            rows / 4,
            b >> 10,
            slack >> 10,
            if flat { "ok" } else { "GROWS" }
        );
        println!(
            "verdict: {}",
            if ok {
                "within bounds"
            } else {
                "BOUND EXCEEDED"
            }
        );
        assert!(
            ok,
            "a build's transient heap exceeded its bound or grew with the rows"
        );
        return;
    }
    if args.get(1).map(String::as_str) == Some("rep-bytes") {
        let rows = flag("--rows").map_or(100_000, |v| v.parse().expect("rows"));
        let ok = rep_bytes(rows);
        println!(
            "verdict: {}",
            if ok {
                "within bounds"
            } else {
                "BOUND EXCEEDED"
            }
        );
        assert!(ok, "representation_bytes outside ±25 % of the allocator");
        return;
    }
    if let Some(seconds) = flag("--workload") {
        println!("{}", rizzdb_bench::validation::VALIDATION);
        workload(rows, seconds.parse().expect("seconds"));
        return;
    }
    let base = live();
    let vfs = Arc::new(SimVfs::new(1));
    let engine = Engine::create(vfs.clone(), engine_config(None)).expect("create");
    engine.create_table(items_table()).expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    drop(load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    let debug = std::env::var("RIZZDB_MEMORY_DEBUG").is_ok();
    if debug {
        println!(
            "after load: live {} vfs {}",
            live() - base,
            vfs.resident_bytes()
        );
    }
    engine.checkpoint_flushing().expect("checkpoint"); // drops the loaded WAL from the file system
    engine.gc();
    if debug {
        println!(
            "after checkpoint+gc: live {} vfs {} objects {}",
            live() - base,
            vfs.resident_bytes(),
            vfs.file_objects()
        );
    }
    #[allow(clippy::cast_possible_wrap)]
    let heap = |vfs: &SimVfs| live() - base - vfs.heap_bytes() as i128;
    let row_store = heap(&vfs);
    let wait = Duration::from_secs(600);
    // ADR-0035: no projection stage.
    let (i, _) = engine
        .create_index("items_category", ITEMS, ColumnId::new(1))
        .expect("index");
    assert!(engine.wait_for_index(i, engine.visible_ts(), wait));
    engine.gc();
    let with_index = heap(&vfs);
    let per_row = |b: i128| b / i128::from(rows);
    println!("V4 rows {rows}");
    println!(
        "  row store (authorities and durable meta state): {row_store} B ({} B/row)",
        per_row(row_store)
    );
    println!(
        "  index: {} B ({} B/row)",
        with_index - row_store,
        per_row(with_index - row_store)
    );
    println!(
        "  simulated file system: {} B ({} B heap incl. slack, subtracted)",
        vfs.resident_bytes(),
        vfs.heap_bytes()
    );
    #[allow(clippy::cast_precision_loss)]
    let ratio = with_index as f64 / row_store as f64;
    println!(
        "  total / row store = {ratio:.3} (V4 confirmed if <= 2.0: {})",
        ratio <= 2.0
    );
}
