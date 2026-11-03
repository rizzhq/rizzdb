//! The measurement runs work end to end at a tiny scale (their numbers are not checked here).

use std::time::Duration;

use nexdb_bench::experiments;

#[test]
fn measurement_runs_complete_at_small_scale() {
    let (points, _, _) = experiments::v1(3_000, 1);
    assert_eq!(points.len(), 4);
    assert!(
        points[2].delta_rows >= 140,
        "delta fraction is reached: {points:?}"
    );
    assert_eq!(experiments::v3(3_000, 1).len(), 4);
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
