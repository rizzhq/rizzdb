//! The measurement runs work end to end at a tiny scale (their numbers are not checked here).

use std::time::Duration;

use rizzdb_bench::experiments;
use rizzdb_query::AccessPath;

#[test]
fn measurement_runs_complete_at_small_scale() {
    // Phase 25b (ADR-0035): V1 (the projection's delta fraction) is deleted with projections.
    let v3 = experiments::v3(3_000, 1);
    assert_eq!(v3.len(), 4);
    for p in &v3 {
        // B1 (Phase 12): both forced lookups take the zero-copy path (pushdown exactness).
        for (path, t) in [
            (AccessPath::Index, p.index_trace),
            (AccessPath::TableColumns, p.column_trace),
        ] {
            assert_eq!(t.path, path, "{p:?}");
            assert!(!t.fallback, "{p:?}");
            // Three columns a batch (a stream's first batches are small, so there are two).
            assert_eq!(
                (t.moved_columns, t.gathered_columns),
                (3 * u32::try_from(t.batches).expect("few batches"), 0),
                "{} on {path:?}: {t:?}",
                p.category
            );
        }
        assert!(p.index_result_rows > 0, "{p:?}");
        assert_eq!(p.index_result_rows, p.column_result_rows, "{p:?}");
    }
    assert!(v3[0].to_rows.is_none(), "5 % category: no to_rows");
    assert!(
        v3[1..].iter().all(|p| p.to_rows.is_some()),
        "≤ 1 %: to_rows"
    );
    let (engine, executor, _vfs) = experiments::background_engine(3_000, 1);
    let r = experiments::v2(&engine, 3_000, 2_000.0, Duration::from_secs(1), 1);
    assert!(r.achieved_rows_per_s > 0.0);
    drop(engine);
    assert!(executor.panics().is_empty());
}

/// The real-disk commit measurement runs end to end (1 s windows; its figures are not checked:
/// a temporary directory may not honor `fsync`).
#[cfg(unix)]
#[test]
#[allow(clippy::disallowed_methods)] // the harness owns its temporary directory
fn commit_disk_completes_at_small_scale() {
    let dir = std::env::temp_dir().join(format!("rizzdb-commit-disk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let report = rizzdb_bench::disk::commit_disk(&dir, 1, 1, true, None, false);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(report.saturated.len(), 5);
    assert!(report.saturated.iter().all(|r| r.commits_per_s > 0.0));
    assert!(report.paced.commits_per_s > 0.0);
    assert!(!report.outcome.is_empty());
    assert_eq!(report.valid, report.gate_reason.is_none());
}

/// Phase 26 (item 26b/4): the `backup` measurement runs end to end on `StdVfs` (three backups
/// under paced commits, a window without, the restore checked against the source at `T`
/// inside the run); only the last backup is kept.
#[cfg(unix)]
#[test]
#[allow(clippy::disallowed_methods)] // the harness owns its temporary directory
fn backup_bench_restores_at_small_scale() {
    let dir = std::env::temp_dir().join(format!("rizzdb-backup-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let opts = rizzdb_bench::backup::BackupBenchOpts {
        rows: 2_000,
        commit_rate: 200.0,
        backups: 3,
        seed: 1,
    };
    let report = rizzdb_bench::backup::backup_bench(&dir.join("db"), &dir.join("dest"), &opts);
    let kept: Vec<_> = std::fs::read_dir(dir.join("dest"))
        .expect("dest")
        .map(|e| e.expect("entry").file_name())
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(kept, vec![std::ffi::OsString::from("backup-2")]);
    assert_eq!(report.backups.len(), 3);
    let ts: Vec<_> = report.backups.iter().map(|b| b.report.backup_ts).collect();
    assert!(ts.windows(2).all(|w| w[0] <= w[1]), "{ts:?}");
    assert!(
        report.backups.iter().all(|b| b.report.files > 0
            && b.report.copied_bytes > 0
            && b.seal_hold > Duration::ZERO)
    );
    assert!(report.restore_rows >= 1_800, "{report:?}");
    assert!(
        report.with.commits > 0 && report.without.commits > 0,
        "{report:?}"
    );
    assert_eq!(report.with.length, report.without.length);
    let text = report.render();
    assert!(
        text.contains("window without backups") && text.contains("gate:"),
        "{text}"
    );
}

/// The latency runs (Phase 11: standard, heavy maintenance, control) complete at a tiny scale;
/// the forced paths are never refused once attached (exit criterion 1).
#[test]
fn latency_runs_complete_at_small_scale() {
    use experiments::LatencyMode;
    for mode in [
        LatencyMode::Standard,
        LatencyMode::Heavy,
        LatencyMode::Control,
    ] {
        let r = experiments::latency(5_000, Duration::from_secs(2), 1_000.0, 1, true, mode);
        assert!(r.commits_per_s > 0.0, "{mode:?}");
        assert!(r.single_row_commit.1 > 0, "{mode:?}");
        assert_eq!(r.not_covered.values().sum::<usize>(), 0, "{mode:?}");
        if mode == LatencyMode::Control {
            assert_eq!(r.sync.applies, 0);
        } else {
            assert!(r.sync.applies > 0, "{mode:?}");
        }
    }
}

/// Phase 25 (item A0, decision 8): `latency --representations index` creates the index and no
/// projection: the index applies every commit, and the index facet counts are answered
/// (Phase 25b: the applies count the index only).
#[test]
fn latency_index_only_creates_no_projection() {
    let r = experiments::latency(
        5_000,
        Duration::from_secs(2),
        1_000.0,
        1,
        true,
        experiments::LatencyMode::IndexOnly,
    );
    assert!(r.single_row_commit.1 > 0);
    assert!(r.sync.applies > 0, "the index applies");
    assert!(
        r.ops
            .get("index facet count (Zipf category)")
            .is_some_and(|(_, n)| *n > 0),
        "{:?}",
        r.ops.keys()
    );
    assert!(!r.ops.contains_key("column aggregate scan"));
    assert_eq!(r.not_covered.values().sum::<usize>(), 0);
}

/// The latency run records its storage and WAL segment size and the commit-section anatomy
/// (Phase 13b item 2a): with LSM tables and 1 MiB segments every second yields a window, and
/// the commit holds are taken apart.
#[test]
fn latency_run_records_segment_size_and_anatomy() {
    let opts = experiments::LatencyOptions {
        storage: rizzdb_txn::RowStorage::Lsm,
        segment_size: Some(1 << 20),
        checkpoint_every: Duration::from_secs(10),
        // Two flushing rounds before the window (code review of item 9, M3).
        l0_phase: 2,
        ..experiments::LatencyOptions::default()
    };
    let r = experiments::latency_with(
        5_000,
        Duration::from_secs(3),
        1_000.0,
        1,
        true,
        experiments::LatencyMode::Control,
        &opts,
    );
    assert_eq!(r.storage, "Lsm");
    assert_eq!(r.segment_size, 1 << 20);
    assert!(r.anatomy.windows >= 3, "{:?}", r.anatomy);
    assert!(r.anatomy.kind_max_us[0] > 0, "commit holds recorded");
    let commit = r
        .anatomy
        .top
        .iter()
        .find(|l| l.kind == rizzdb_txn::anatomy::SectionKind::Commit)
        .expect("a window's longest hold is a commit");
    // Each part is truncated to whole µs.
    let parts = commit.phases_us.iter().sum::<u64>() + commit.unmarked_us;
    assert!(
        parts + 9 >= commit.total_us && parts <= commit.total_us,
        "{commit:?}"
    );
}

/// The item 8 harnesses run at a tiny scale: LSM vs reference reads (with Bloom and cache
/// counters), the help-path tail without an executor, and the larger-than-memory run with its
/// digest verification after a reopen.
#[test]
#[allow(clippy::disallowed_methods)] // the harness test owns its scratch directory
fn item_8_harnesses_complete_at_small_scale() {
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
    ] {
        let reports = experiments::lsm_reads(5_000, 200, 1, storage);
        assert_eq!(reports.len(), 2);
        for r in &reports {
            let by_key = &r.reads["point by key"];
            assert!((by_key.rows_per_op - 1.0).abs() < f64::EPSILON, "{r:?}");
            assert!(r.reads["RowId range of 100"].rows_per_op > 50.0, "{r:?}");
            // Phase 23 item 13 (exit 11): the index read kinds return what they read.
            let point = &r.reads["index point (category, id)"];
            assert!((point.rows_per_op - 1.0).abs() < f64::EPSILON, "{r:?}");
            let rows = r.reads["index 100 rows of a category"].rows_per_op;
            let entries = r.reads["index 100 entries of a category"].rows_per_op;
            assert!(
                rows > 50.0 && (rows - entries).abs() < f64::EPSILON,
                "{r:?}"
            );
            assert!(r.index_build > Duration::ZERO, "{r:?}");
            // Phase 24 item 0a (exit 5): the fixed-cost kinds answer what their direct calls
            // answer, and the point query's plan/run split is reported.
            for kind in [
                "query point by key",
                "query point by key, plan + run",
                "query point by key, bitmap copy",
                "query first entry of a category",
                "index first entry of a category",
            ] {
                let line = &r.reads[kind];
                assert!(
                    (line.rows_per_op - 1.0).abs() < f64::EPSILON,
                    "{kind}: {r:?}"
                );
            }
            for kind in [
                "plan only",
                "query point by key: plan",
                "query point by key: run",
            ] {
                assert!(r.reads[kind].latency[0] > Duration::ZERO, "{kind}: {r:?}");
            }
            if storage == rizzdb_txn::RowStorage::Lsm {
                assert!(by_key.blocks_per_op >= 1.0, "{r:?}");
            }
            // Phase 25 (item A0): the ids-only key range returns the rows the whole-row kind
            // returns.
            let ids = r.reads["key range of 100, ids only"].rows_per_op;
            assert!(
                ids > 50.0 && (ids - r.reads["key range of 100"].rows_per_op).abs() < f64::EPSILON,
                "{r:?}"
            );
        }
    }
    // Phase 25 (item A0, exit 8): a column-primary table runs only its kinds.
    let reports = experiments::lsm_reads(5_000, 200, 1, rizzdb_txn::RowStorage::Column);
    assert_eq!(reports.len(), 2);
    for r in &reports {
        let mut kinds: Vec<&str> = r.reads.keys().copied().collect();
        kinds.sort_unstable();
        assert_eq!(
            kinds,
            [
                "RowId range of 10 000",
                "key range of 100, ids only",
                "point by key"
            ],
            "{r:?}"
        );
        assert!((r.reads["point by key"].rows_per_op - 1.0).abs() < f64::EPSILON);
        assert!(
            r.reads["key range of 100, ids only"].rows_per_op > 50.0,
            "{r:?}"
        );
        assert!(
            r.reads["RowId range of 10 000"].rows_per_op > 1_000.0,
            "{r:?}"
        );
    }
    let tail = experiments::help_tail(20_000, 1);
    assert_eq!(tail.all.1, 20_000);
    let dir = std::env::temp_dir().join(format!("rizzdb-ltm-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let report = rizzdb_bench::ltm::larger_than_memory(
        &rizzdb_bench::ltm::LtmOptions {
            dir: dir.clone(),
            budget: 4 << 20,
            data: 4 << 20,
            workload: Duration::from_secs(2),
            commit_rate: 1_000.0,
            seed: 1,
            representations: false,
            storage: rizzdb_txn::RowStorage::Lsm,
            ordered: false,
        },
        &|| 0,
    );
    assert!(report.load.1 >= 4 << 20);
    assert_eq!(report.verified.1, report.verified.2);
    assert!(report.workload.0 > 0);
    let _ = std::fs::remove_dir_all(&dir);
    // Phase 14 item 7: with the representations (Phase 25b: the index alone; its build stage,
    // the third reader, a reopen that loads it, its full verification), and Phase 23's
    // ordered index.
    let report = rizzdb_bench::ltm::larger_than_memory(
        &rizzdb_bench::ltm::LtmOptions {
            dir: dir.clone(),
            budget: 4 << 20,
            data: 4 << 20,
            workload: Duration::from_secs(2),
            commit_rate: 1_000.0,
            seed: 1,
            representations: true,
            storage: rizzdb_txn::RowStorage::Lsm,
            ordered: true,
        },
        &|| 0,
    );
    assert_eq!(report.verified.1, report.verified.2);
    // Phase 25b (ADR-0035): the index is the one representation; the third reader runs index
    // lookups only.
    assert_eq!((report.reopen_loaded.0, report.reopen_loaded.1), (1, 0));
    assert_eq!(
        report.verified_reps.0, report.verified.1,
        "the digest's present keys"
    );
    assert_eq!(report.verified_reps.2, report.verified.1, "index rows");
    assert_eq!(report.verified_reps.3, 0, "no build after the reopen");
    assert!(report.third_reader[0] == 0 && report.third_reader[1] > 0);
    // Phase 23 item 12: the ordered index (built after the load, the index reader, ready at
    // the reopen, its full verification).
    assert_eq!(report.ordered.2, report.verified.1, "ordered-index entries");
    assert!(
        report.ordered.1[0] > 0,
        "ordered-index reads: {:?}",
        report.ordered
    );
    let _ = std::fs::remove_dir_all(&dir);
    // Phase 15 item 4: a column-primary table (the fourth reader's columnar scans, the
    // columnar verification).
    let report = rizzdb_bench::ltm::larger_than_memory(
        &rizzdb_bench::ltm::LtmOptions {
            dir: dir.clone(),
            budget: 4 << 20,
            data: 4 << 20,
            workload: Duration::from_secs(3),
            commit_rate: 1_000.0,
            seed: 1,
            representations: false,
            storage: rizzdb_txn::RowStorage::Column,
            ordered: false,
        },
        &|| 0,
    );
    assert_eq!(report.verified.1, report.verified.2);
    assert_eq!(
        report.verified_columns.0, report.verified.1,
        "columnar rows"
    );
    assert!(report.fourth_reader.0 >= 1, "{:?}", report.fourth_reader);
    assert!(
        report.fourth_reader.3 > 0,
        "bytes read: {:?}",
        report.fourth_reader
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 14 item 1 acceptance: the `rizzdb-memory build-transient` self-test (handover builds
/// of a low-cardinality projection, an index and a high-cardinality Text projection, the live
/// heap's peak kept by the counting allocator during each (ADR-0028), at `N / 4` and `N` rows) finds each
/// build's transient heap within two measured scan chunks plus the builder's computed terms,
/// and the low-cardinality transients flat in `N` (streaming builds; the binary asserts it).
/// `N` is 200 000 in release builds and 100 000 in debug builds, where the full run takes
/// about a minute (review of item 1, L2).
#[test]
#[allow(clippy::disallowed_methods)] // runs the measurement binary
fn handover_builds_stream_within_two_chunks() {
    let rows = if cfg!(debug_assertions) {
        "100000"
    } else {
        "200000"
    };
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rizzdb-memory"))
        .args(["build-transient", "--rows", rows])
        .output()
        .expect("rizzdb-memory runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("verdict: within bounds"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Phase 14 item 5b acceptance: `Engine::representation_bytes` against the counting allocator
/// (`rizzdb-memory rep-bytes`): building the `items` index on `category` and the `tags` index
/// on `name` over 100 000 rows each in an otherwise idle engine, the reported growth of each is
/// within ±25 % of the live heap growth (the binary asserts it; Phase 25b: the projection's
/// build is deleted).
#[test]
#[allow(clippy::disallowed_methods)] // runs the measurement binary
fn representation_bytes_match_the_allocator() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rizzdb-memory"))
        .args(["rep-bytes", "--rows", "100000"])
        .output()
        .expect("rizzdb-memory runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("verdict: within bounds"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Phase 14 item 7: `recovery --storage lsm` at small scale; the loaded open attaches the
/// index with no build (the function asserts it) and the forced rebuild builds it (Phase 25b:
/// no projection); with the large-D tail the loaded open settles the dirty rows.
#[test]
fn loaded_recovery_runs_complete_at_small_scale() {
    let r = rizzdb_bench::recovery::recovery_loaded_vs_rebuilt(
        5_000,
        0,
        1,
        rizzdb_txn::RowStorage::Lsm,
    );
    assert_eq!(r.rebuilt.builds, 1, "{r:?}");
    assert_eq!(r.rebuilt.rebuilt.len(), 1, "{r:?}");
    let r = rizzdb_bench::recovery::recovery_loaded_vs_rebuilt(
        5_000,
        2_000,
        1,
        rizzdb_txn::RowStorage::Lsm,
    );
    assert!(r.loaded.settle.0 > 0, "dirty rows settled: {r:?}");
}

/// Phase 15 item 4: the `column-scan` experiment at small scale: both sides settle to no
/// memtable and no level-0 run, answer alike, and the column side reads column blocks; the
/// filtered query skips values by zone maps (ids are loaded in order, so blocks past
/// `id < 100 000` are excluded).
#[test]
fn column_scan_completes_at_small_scale() {
    let r = rizzdb_bench::experiments::column_scan(150_000, 1);
    assert!(r.column.column_counters[0][0] > 0, "{r:?}");
    assert!(r.column.column_counters[2][2] > 0, "values skipped: {r:?}");
    assert_eq!(r.row.column_counters, [[0; 3]; 3], "{r:?}");
    assert!(r.bytes_ratio.0 > 0.0 && r.bytes_ratio.0 < 1.0, "{r:?}");
}

/// Phase 16 item 5: the `drop-column` experiment at small scale: the dropped column's data
/// leaves the runs of both storages, and the row tree shrinks within target (LSM ≤ 0.95×,
/// column ≤ 0.85×; with FSST text compression the dropped `payload` column accounts for ~20 %
/// of the compressed column run rather than >25 % uncompressed).
#[test]
fn drop_column_completes_at_small_scale() {
    for side in rizzdb_bench::experiments::drop_column(30_000, 1) {
        assert!(side.puts.0 > 0 && side.puts.1 > 0, "{side:?}");
        assert_eq!(side.puts.2, 0, "{side:?}");
        let target = if side.storage == "Column" { 0.85 } else { 0.95 };
        assert!(side.ratio <= target, "{side:?}");
    }
}

/// Phase 24 item 0b (exit 3): `facet-sel` runs at a small scale: every table, sweep and point
/// with both forced paths (whose results the experiment checks equal), the selections near
/// their targets. Phase 24b item 0 (exit 6): only the three untimed check passes of each
/// point convert their answers to rows; the warm-up and timed passes do not.
#[test]
fn facet_sel_completes_at_small_scale() {
    facet_sel_at_small_scale(false);
}

/// Phase 24b item 10 (exit 6): `facet-sel --multi` (one three-position index per table)
/// completes the same way, and every point selects and answers as many rows as with three
/// single-column indexes.
#[test]
fn facet_sel_multi_completes_and_equals_single_column_indexes() {
    let multi = facet_sel_at_small_scale(true);
    let single = experiments::facet_sel(20_000, 1, 3, false).expect("facet-sel");
    // Review of items 9–10 (L3): the shapes themselves.
    assert!(multi.iter().all(|p| p.bitmap_positions == [3]), "{multi:?}");
    assert!(
        single.iter().all(|p| p.bitmap_positions == [1, 1, 1]),
        "{single:?}"
    );
    assert_eq!(multi.len(), single.len());
    for (m, s) in multi.iter().zip(&single) {
        assert_eq!(
            (&m.table, &m.sweep, m.selected, m.result_rows),
            (&s.table, &s.sweep, s.selected, s.result_rows),
            "{m:?} against {s:?}"
        );
    }
}

fn facet_sel_at_small_scale(multi: bool) -> Vec<experiments::FacetSelPoint> {
    let rows = 20_000;
    let before = experiments::facet_sel_conversions();
    let points = experiments::facet_sel(rows, 1, 3, multi).expect("facet-sel");
    // Phase 25b (decision 15(b)): two swept tables; `sel_proj` is loaded but not swept.
    assert_eq!(points.len(), 2 * 3 * experiments::FACET_SEL_POINTS.len());
    assert_eq!(
        experiments::facet_sel_conversions() - before,
        3 * points.len() as u64,
        "conversions outside the three check passes"
    );
    for p in &points {
        // Phase 25 (item A0, decision 17): `sel_col` and `sel_proj` were compacted after the
        // load (`lsm_compact_all` installed rewrites), `sel_row` was not.
        assert_eq!(
            p.compactions_after_load > 0,
            p.table != "row",
            "{}: {} compactions",
            p.table,
            p.compactions_after_load
        );
        // Item 9: the index path (`bitmap`, or `fetch` with the residual), the scan and the
        // automatic choice, whose path is reported.
        let index_path = if p.sweep == "counts+residual" {
            "fetch"
        } else {
            "bitmap"
        };
        assert!(
            p.p50(index_path).is_some()
                && p.p50("scan").is_some()
                && p.p50("auto").is_some()
                && !p.auto_path.is_empty(),
            "{p:?}"
        );
        assert_eq!(p.estimate.is_some(), p.sweep != "counts", "{p:?}");
        #[allow(clippy::cast_precision_loss)]
        let share = p.selected as f64 * 100.0 / rows as f64;
        assert!(
            (share - p.target).abs() <= 0.25 * p.target + 0.2,
            "{share}% against {}%: {p:?}",
            p.target
        );
        if p.sweep != "lookup" {
            // `matched`, then at most 20 counted values.
            assert!(p.result_rows > 1 && p.result_rows <= 21, "{p:?}");
        }
    }
    points
}

/// Phase 26 (item 26a/0, exit 4's equal work): `--commits N` commits exactly `N`, the
/// checkpoints and gc rounds follow the commit count, and the per-source bytes, level-0 samples
/// and open run handles are reported on today's engine.
#[test]
fn latency_by_commits_reports_counts_and_sources() {
    let opts = experiments::LatencyOptions {
        storage: rizzdb_txn::RowStorage::Lsm,
        commits: Some(3_000),
        checkpoint_commits: Some(1_000),
        gc_commits: Some(100),
        ..experiments::LatencyOptions::default()
    };
    let r = experiments::latency_with(
        5_000,
        Duration::from_secs(3_600), // ignored with `commits`
        5_000.0,
        1,
        false,
        experiments::LatencyMode::Standard,
        &opts,
    );
    assert_eq!(r.commits, 3_000);
    assert_eq!(r.harness_checkpoints_gc, [3, 30]);
    let w = r.window_bytes;
    assert!(w.wal > 0 && w.manifest > 0 && w.sys > 0, "{w:?}");
    assert!(
        w.run >= w.flush + w.merge_by_kind.iter().sum::<u64>(),
        "{w:?}"
    );
    let debt = r.debt_bytes.expect("LSM debt");
    assert!(debt.flush > 0, "the debt step flushes: {debt:?}");
    assert!(r.with_debt_over_wal.is_some_and(|x| x >= 1.0), "{r:?}");
    let last = r.level0.last().expect("a final level-0 sample");
    assert_eq!(last.commits, 3_000);
    assert!(
        r.open_run_handles.0 > 0 && r.open_run_handles.1 > 0,
        "{r:?}"
    );
}

/// Phase 26 (item 26a/0, finding M4): `lsm-reads --unsettled` reads the updated, unsettled
/// state and names its runs.
#[test]
fn lsm_reads_unsettled_completes() {
    let reports = experiments::lsm_reads_with(
        5_000,
        200,
        1,
        rizzdb_txn::RowStorage::Lsm,
        experiments::Unsettled::Updates,
    );
    assert_eq!(reports.len(), 2);
    assert!(
        reports[0].run.ends_with("cold unsettled"),
        "{}",
        reports[0].run
    );
    let by_key = &reports[0].reads["point by key"];
    assert!((by_key.rows_per_op - 1.0).abs() < f64::EPSILON);
    // Unsettled: the reads see a non-empty level 0 (no settle, no flushing checkpoint).
    assert!(reports[0].shape.0[0] > 0, "{:?}", reports[0].shape);
}

/// Spec note 71: `lsm-reads --unsettled-updates 3` reads several flushed rounds of updates in
/// level 0 and names its runs.
#[test]
fn lsm_reads_unsettled_updates_completes() {
    let reports = experiments::lsm_reads_with(
        5_000,
        200,
        1,
        rizzdb_txn::RowStorage::Lsm,
        experiments::Unsettled::FlushedUpdates(3),
    );
    assert!(
        reports[0].run.ends_with("cold unsettled-updates 3"),
        "{}",
        reports[0].run
    );
    let by_key = &reports[0].reads["point by key"];
    assert!((by_key.rows_per_op - 1.0).abs() < f64::EPSILON);
    assert!(reports[0].shape.0[0] > 0, "{:?}", reports[0].shape);
}

/// Phase 26 (item 26a/0, exit 1): the `manifest-install` command measures both cases.
#[test]
fn manifest_install_completes() {
    let r = rizzdb_bench::manifest_install::manifest_install(100, 20, 1);
    assert!(
        r.small.other_runs >= 10 && r.large.other_runs >= 100,
        "{r:?}"
    );
    assert_eq!(r.large.installs, 20);
    assert!(r.large.manifest_bytes_per_install > 0.0, "{r:?}");
    assert!(r.median_ratio > 0.0);
}
