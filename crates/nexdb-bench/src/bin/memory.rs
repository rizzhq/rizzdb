//! `nexdb-memory [--rows N]`: V4 (Phase 7 spec, "Memory (V4)"). Live heap bytes from a counting
//! global allocator, minus the simulated file system's bytes, after each stage.
//!
//! `nexdb-memory larger-than-memory --dir D [--budget-mib 64] [--data-mib 256] [--seconds 300]
//! [--commit-rate R] [--seed X] [--representations] [--ordered] [--storage lsm|column]`: the
//! Phase 13b 4× memory run ([`nexdb_bench::ltm`]; `--ordered`: Phase 23's ordered index).
//!
//! `nexdb-memory oversized-reopen --dir D [--written-budget-mib 1024] [--budget-mib 64]
//! [--wal-mib 128]`: the replay heap peak of a reopen with segments above the budget's cap.
//!
//! `nexdb-memory build-transient [--rows N]`: the Phase 14 item 1 self-test. Handover builds of
//! the `items` projection `(id, category, value)`, the `items` index on `category` and a
//! high-cardinality Text projection `tags (id, name)` (every name distinct) in an otherwise idle
//! engine with no executor, at `N / 4` and `N` rows (default 200 000); the counting allocator
//! keeps the live heap's peak during each build (ADR 0028). Asserts that each build's transient heap (peak minus the
//! heap once attached) stays within two measured scan chunks plus
//! `Segment::builder_transient_bound` (open block, block vector, Text interning), plus, for a
//! column-primary `items` (`NEXDB_STORAGE=column`), the row groups its scan cursors hold
//! outside the cache (Phase 25a item A5: measured per cursor, one per level-0 run and one per
//! non-empty deeper level), and that the low-cardinality builds' transients do not grow with
//! `N` beyond their bound's growth.
//!
//! `nexdb-memory rep-bytes [--rows N]`: the Phase 14 item 5b self-test of
//! `Engine::representation_bytes`. In an otherwise idle engine with no executor and `N` loaded
//! `items` rows (default 100 000) and `N` `tags` rows (every name distinct), builds the
//! projection `(id, category, value)`, the index on `category` and the index on `tags.name`
//! (high-cardinality Text, code review of item 5b, L3) through the handover; for each, the
//! growth of the reported total equals the live-heap growth the counting allocator saw over
//! the build within ±25 %.
//!
//! `nexdb-memory --workload S [--rows N]`: runs the correctness workload for `S` seconds and
//! samples live heap, simulated file system bytes and the projection delta every 30 s, to tell
//! heap growth from allocator fragmentation in long runs.

#![allow(clippy::print_stdout)]
// The harness drives its own threads (as the library does); the engine runs on its Executor.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::Duration;

use nexdb_bench::data::{CATEGORIES, ITEMS, Zipf, items_table, load};
use nexdb_bench::peak::CountingAlloc;
use nexdb_bench::workload::{INDEX, PROJECTION, WorkloadConfig, engine_config, setup};
use nexdb_column::Segment;
use nexdb_core::{ColumnDef, ColumnId, DataType, ProjectionId, Row, TableDefInput, TableId, Value};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, ThreadExecutor};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

/// ADR 0028: `System` unchanged, counting live bytes (allocated minus deallocated, reallocation
/// growth and shrinkage included, as `stats_alloc` counted before) and a resettable peak.
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn live() -> i128 {
    i128::try_from(GLOBAL.live()).expect("fits")
}

fn workload(rows: i64, seconds: u64) {
    let base = live();
    let vfs = Arc::new(SimVfs::new(1));
    let executor = ThreadExecutor::new();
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
                    "t={}s live={} MiB vfs={} MiB delta_rows={:?}",
                    start.elapsed().as_secs(),
                    (live() - base) >> 20,
                    vfs.resident_bytes() >> 20,
                    engine.projection_delta_len(PROJECTION)
                );
                for _ in 0..30 {
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let report = nexdb_bench::workload::run(&engine, rows, &cfg, commits);
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        sampler.join().expect("sampler");
        println!(
            "checked {} divergence {:?}",
            report.checked, report.divergence
        );
    });
}

/// Peak live heap while `f` runs (the allocator's peak, reset before it: ADR 0028), and `f`'s
/// result.
fn peak_during<T>(f: impl FnOnce() -> T) -> (i128, T) {
    GLOBAL.reset_peak();
    let out = f();
    (i128::try_from(GLOBAL.peak()).expect("fits"), out)
}

/// The `tags(id Int64 PK, name Text NOT NULL)` table of `build-transient`: one distinct name
/// per row (a high-cardinality Text projection, review of Phase 14 item 1, M1).
const TAGS: TableId = TableId::new(1);

/// Creates the [`TAGS`] table (after `items`).
fn create_tags(engine: &Engine) {
    let (tags, _) = engine
        .create_table(TableDefInput {
            name: "tags".to_owned(),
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

/// Phase 25a item A5: the heap of the row groups `table`'s scan cursors may hold at once,
/// outside the block cache. A row-read run cursor over a format-2 row tree holds one group
/// built from the cached chunks (its row keys and the row it is on; spec "Row cursors over
/// format 2"), which the warm-up scan cannot keep out of a build's transient. A merge has one
/// cursor per level-0 run and one per non-empty deeper level; each is charged the largest peak
/// a real `RunCursor::seek` walk over one run reached, every row touched, with the run's chunks
/// already cached. 0 for entries runs, whose blocks are cached.
fn cursor_groups(engine: &Engine, table: TableId) -> i128 {
    let (Ok(runs), Some(status)) = (engine.lsm_row_runs(table), engine.lsm_status(table)) else {
        return 0;
    };
    if runs.iter().all(|r| r.groups().is_empty()) {
        return 0;
    }
    let walk = |run: &std::sync::Arc<nexdb_lsm::RunHandle>| {
        let mut c = nexdb_lsm::RunCursor::seek(run.clone(), nexdb_lsm::Seek::First).expect("seek");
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
/// `items` projection, the `items` index and the `tags` projection builds, each with its bound.
fn build_transient(rows: i64) -> [Transient; 3] {
    let vfs = Arc::new(SimVfs::new(1));
    let config = engine_config(None);
    let (work_batch, block_rows) = (config.test.work_batch, config.block_rows);
    let engine = Engine::create(vfs, config).expect("create");
    engine.create_table(items_table()).expect("table");
    create_tags(&engine);
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    drop(load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    load_tags(&engine, rows);
    engine.checkpoint_flushing().expect("checkpoint");
    engine.gc();
    // A full chunked scan of each table first, so the LSM caches are warm and their growth is
    // not counted; the second scan measures the chunks.
    max_chunk(&engine, ITEMS, work_batch);
    max_chunk(&engine, TAGS, work_batch);
    let (items_chunk, tags_chunk) = (
        max_chunk(&engine, ITEMS, work_batch),
        max_chunk(&engine, TAGS, work_batch),
    );
    let groups = cursor_groups(&engine, ITEMS);
    let n = usize::try_from(rows).expect("rows");
    let builder = |types: &[DataType], distinct: &[usize]| {
        i128::try_from(Segment::builder_transient_bound(
            types, block_rows, n, distinct,
        ))
        .expect("fits")
    };
    let bounds = [
        (
            "items projection (id, category, value)",
            2 * items_chunk,
            groups
                + builder(
                    &[DataType::Int64, DataType::Text, DataType::Int64],
                    &[0, CATEGORIES, 0],
                ),
        ),
        ("items index (category)", 2 * items_chunk, groups),
        (
            "tags projection (id, name), every name distinct",
            2 * tags_chunk,
            builder(&[DataType::Int64, DataType::Text], &[0, n]),
        ),
    ];
    println!(
        "build-transient rows {rows}: largest chunk {} KiB (items), {} KiB (tags); items \
         cursor groups {} KiB",
        items_chunk >> 10,
        tags_chunk >> 10,
        groups >> 10
    );
    let wait = Duration::from_secs(600);
    let builds: [&dyn Fn(); 3] = [
        &|| {
            engine
                .create_projection(
                    "items_p",
                    ITEMS,
                    vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
                )
                .expect("projection");
            assert!(engine.wait_for_coverage(PROJECTION, engine.visible_ts(), wait));
        },
        &|| {
            engine
                .create_index("items_category", ITEMS, ColumnId::new(1))
                .expect("index");
            assert!(engine.wait_for_index(INDEX, engine.visible_ts(), wait));
        },
        &|| {
            engine
                .create_projection("tags_p", TAGS, vec![ColumnId::ZERO, ColumnId::new(1)])
                .expect("projection");
            assert!(engine.wait_for_coverage(ProjectionId::new(1), engine.visible_ts(), wait));
        },
    ];
    let mut out = [Transient {
        transient: 0,
        bound: 0,
        chunk: 0,
    }; 3];
    for (k, ((what, chunks, terms), build)) in bounds.iter().zip(builds).enumerate() {
        let base = live();
        let (peak, ()) = peak_during(build);
        let after = live();
        let (rep, transient, bound) = (after - base, peak - after, chunks + terms);
        out[k] = Transient {
            transient,
            bound,
            chunk: chunks / 2,
        };
        println!(
            "  {what}: representation {} KiB, transient {} KiB (bound {} KiB = 2 chunks {} KiB \
             + builder terms {} KiB): {}",
            rep >> 10,
            transient >> 10,
            bound >> 10,
            chunks >> 10,
            terms >> 10,
            if transient <= bound { "ok" } else { "EXCEEDED" }
        );
    }
    out
}

/// `rep-bytes` at `rows` rows: see the module docs. Returns whether every reported figure is
/// within ±25 % of the allocator's.
fn rep_bytes(rows: i64) -> bool {
    let vfs = Arc::new(SimVfs::new(1));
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
    let work_batch = engine_config(None).test.work_batch;
    for table in [ITEMS, TAGS] {
        max_chunk(&engine, table, work_batch);
        max_chunk(&engine, table, work_batch);
    }
    let wait = Duration::from_secs(600);
    let mut ok = true;
    let builds: [(&str, &dyn Fn()); 3] = [
        ("projection (id, category, value)", &|| {
            engine
                .create_projection(
                    "items_p",
                    ITEMS,
                    vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
                )
                .expect("projection");
            assert!(engine.wait_for_coverage(PROJECTION, engine.visible_ts(), wait));
        }),
        ("index (category)", &|| {
            engine
                .create_index("items_category", ITEMS, ColumnId::new(1))
                .expect("index");
            assert!(engine.wait_for_index(INDEX, engine.visible_ts(), wait));
        }),
        // A high-cardinality Text index (code review of item 5b, L3): its strings are
        // counted once, by the writer's interned values.
        ("index (tags.name), every name distinct", &|| {
            let (i, _) = engine
                .create_index("tags_name", TAGS, ColumnId::new(1))
                .expect("tags index");
            assert!(engine.wait_for_index(i, engine.visible_ts(), wait));
        }),
    ];
    for (what, build) in builds {
        let (base, reported0) = (live(), engine.representation_bytes());
        build();
        let measured = live() - base;
        let reported = engine.representation_bytes();
        let delta = i128::try_from(reported.total() - reported0.total()).expect("fits");
        #[allow(clippy::cast_precision_loss)]
        let ratio = delta as f64 / measured.max(1) as f64;
        let within = (0.75..=1.25).contains(&ratio);
        ok &= within;
        println!(
            "rep-bytes rows {rows}: {what}: reported {} KiB ({reported:?}), allocator {} KiB, \
             ratio {ratio:.3}: {}",
            delta >> 10,
            measured >> 10,
            if within { "ok" } else { "OUTSIDE ±25 %" }
        );
    }
    ok
}

fn main() {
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
        let opts = nexdb_bench::ltm::LtmOptions {
            dir: flag("--dir").expect("--dir <empty directory>").into(),
            budget,
            data: flag("--data-mib").map_or(4 * budget, |v| v.parse::<u64>().expect("MiB") << 20),
            workload: Duration::from_secs(flag("--seconds").map_or(300, |v| v.parse().expect("s"))),
            commit_rate: flag("--commit-rate").map_or(2_000.0, |v| v.parse().expect("rate")),
            seed: flag("--seed").map_or(1, |v| v.parse().expect("seed")),
            representations: args.iter().any(|a| a == "--representations"),
            storage: nexdb_bench::parse_storage(
                flag("--storage").map(String::as_str),
                nexdb_txn::RowStorage::Lsm,
            ),
            ordered: args.iter().any(|a| a == "--ordered"),
        };
        let report = nexdb_bench::ltm::larger_than_memory(&opts, &live);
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
    if args.get(1).map(String::as_str) == Some("oversized-reopen") {
        let mib = |name: &str, default: u64| {
            flag(name).map_or(default, |v| v.parse::<u64>().expect("MiB")) << 20
        };
        let dir: std::path::PathBuf = flag("--dir").expect("--dir <empty directory>").into();
        let report = nexdb_bench::ltm::oversized_reopen(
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
        // At rows / 4 and at rows: each build within its bound, and the transient of the
        // low-cardinality builds does not grow with the row count (review M2).
        let small = build_transient(rows / 4);
        let large = build_transient(rows);
        let mut ok = small.iter().chain(&large).all(|t| t.transient <= t.bound);
        for (k, what) in ["items projection", "items index"].iter().enumerate() {
            let (a, b) = (small[k].transient, large[k].transient);
            // The computed bound grows with the rows only by the builder's block vector. The
            // peak is exact (ADR 0028), but it varies with where the chunks end relative to
            // the builder's vector growth, by up to one chunk (an index build: 25 KiB at
            // 25 000 rows, 33 KiB at 100 000), so the check allows one chunk.
            let slack = large[k].bound - small[k].bound + large[k].chunk;
            let flat = b <= a + slack;
            ok &= flat;
            println!(
                "  {what}: transient {} KiB at {} rows, {} KiB at {rows} rows (flat within {} \
                 KiB: the bound's growth + one chunk): {}",
                a >> 10,
                rows / 4,
                b >> 10,
                slack >> 10,
                if flat { "ok" } else { "GROWS" }
            );
        }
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
        workload(rows, seconds.parse().expect("seconds"));
        return;
    }
    let base = live();
    let vfs = Arc::new(SimVfs::new(1));
    let engine = Engine::create(vfs.clone(), engine_config(None)).expect("create");
    engine.create_table(items_table()).expect("table");
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    drop(load(&engine, &mut rng, &Zipf::default(), rows, 1_000).expect("load"));
    let debug = std::env::var("NEXDB_MEMORY_DEBUG").is_ok();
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
    engine
        .create_projection(
            "items_p",
            ITEMS,
            vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
        )
        .expect("projection");
    assert!(engine.wait_for_coverage(PROJECTION, engine.visible_ts(), wait));
    let before = engine
        .projection_stats()
        .compactions
        .load(std::sync::atomic::Ordering::Relaxed);
    engine.compact(PROJECTION);
    while engine
        .projection_stats()
        .compactions
        .load(std::sync::atomic::Ordering::Relaxed)
        == before
    {
        engine.maintain();
    }
    engine.gc();
    let with_projection = heap(&vfs);
    engine
        .create_index("items_category", ITEMS, ColumnId::new(1))
        .expect("index");
    assert!(engine.wait_for_index(INDEX, engine.visible_ts(), wait));
    engine.gc();
    let with_index = heap(&vfs);
    let per_row = |b: i128| b / i128::from(rows);
    println!("V4 rows {rows}");
    println!(
        "  row store (authorities and durable meta state): {row_store} B ({} B/row)",
        per_row(row_store)
    );
    println!(
        "  projection: {} B ({} B/row)",
        with_projection - row_store,
        per_row(with_projection - row_store)
    );
    println!(
        "  index: {} B ({} B/row)",
        with_index - with_projection,
        per_row(with_index - with_projection)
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
