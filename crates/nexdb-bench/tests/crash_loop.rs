//! Phase 7 exit criterion 3 at CI scale: deterministic crash/recover/continue cycles.

use nexdb_bench::crash::crash_loop;

#[test]
fn crash_loop_recovers_every_time() {
    let stats = crash_loop(5_000, 5, 11);
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 5);
    assert!(stats.commits >= 50, "{stats:?}");
}
