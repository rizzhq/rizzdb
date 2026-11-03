//! The measurement runs work end to end at a tiny scale (their numbers are not checked here).

use std::time::Duration;

use nexdb_bench::experiments;
use nexdb_core::query::AccessPath;

#[test]
fn measurement_runs_complete_at_small_scale() {
    let (points, _, _) = experiments::v1(3_000, 1);
    assert_eq!(points.len(), 4);
    assert!(
        points[2].delta_rows >= 140,
        "delta fraction is reached: {points:?}"
    );
    let v3 = experiments::v3(3_000, 1);
    assert_eq!(v3.len(), 4);
    for p in &v3 {
        // B1 (Phase 12): both forced lookups take the zero-copy path (pushdown exactness).
        for (path, t) in [
            (AccessPath::Index, p.index_trace),
            (AccessPath::Column, p.column_trace),
        ] {
            assert_eq!(t.path, path, "{p:?}");
            assert!(!t.fallback, "{p:?}");
            assert_eq!(
                (t.moved_columns, t.gathered_columns),
                (3, 0),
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
    let r = experiments::v2(&engine, 3_000, 2_000.0, Duration::from_secs(1), false, 1);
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
    let dir = std::env::temp_dir().join(format!("nexdb-commit-disk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let report = nexdb_bench::disk::commit_disk(&dir, 1, 1, true);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(report.saturated.len(), 5);
    assert!(report.saturated.iter().all(|r| r.commits_per_s > 0.0));
    assert!(report.paced.commits_per_s > 0.0);
    assert!(!report.outcome.is_empty());
    assert_eq!(report.valid, report.gate_reason.is_none());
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
            assert_eq!(r.sync.applies, [0, 0]);
        } else {
            assert!(r.sync.applies.iter().all(|n| *n > 0), "{mode:?}");
        }
        if mode == LatencyMode::Heavy {
            assert!(r.swaps[1] >= 1, "forced rewrites installed");
        }
    }
}
