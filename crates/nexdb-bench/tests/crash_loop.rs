//! Phase 7 exit criterion 3 at CI scale: deterministic crash/recover/continue cycles.

use nexdb_bench::crash::crash_loop;

#[test]
fn crash_loop_recovers_every_time() {
    // Seed 11 with 8 iterations covers both outcomes (observed 2026-11-01: 7 recoveries at
    // `A`, 1 at `A + 1`, 20 checkpoints before halts).
    let stats = crash_loop(5_000, 8, 11);
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 8);
    assert!(stats.commits >= 50, "{stats:?}");
    assert!(stats.with_in_flight >= 1, "the A + 1 path ran: {stats:?}");
    assert!(stats.at_acknowledged >= 1, "{stats:?}");
    assert!(
        stats.checkpoints >= 1,
        "a checkpoint preceded a halt: {stats:?}"
    );
}
