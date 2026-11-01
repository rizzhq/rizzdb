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
