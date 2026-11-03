//! Phase 7 exit criterion 3 at CI scale: deterministic crash/recover/continue cycles.

use nexdb_bench::crash::crash_loop;

#[test]
fn crash_loop_recovers_every_time() {
    // Seed 19 with 8 iterations covers both outcomes (observed 2026-11-02 with WAL format 2:
    // 6 recoveries at `A`, 2 at `A + 1`, 24 checkpoints before halts). Phase 9 changed the
    // operation counts the halts land on, so seed 11 no longer reaches `A + 1`. The Phase 10
    // review (a GC pass after each interleaved checkpoint commit) moved them again: seed 22
    // gives 6 at `A`, 2 at `A + 1`, 10 checkpoints (observed 2026-11-03; seed 19 lost `A + 1`).
    // Phase 13a item 4 (format 2 checkpoints, recovery v2) moved them again: seed 1 gives 6 at
    // `A`, 2 at `A + 1`, 11 checkpoints (observed 2026-11-03; seed 22 lost `A + 1`).
    // Phase 13a item 6 (the checkpoint content check reads a crash view and no longer uses
    // up the halt budget) moved them again: seed 6 gives 6 at `A`, 2 at `A + 1`, 6
    // checkpoints (observed 2026-11-03; seed 1 lost `A + 1`).
    let stats = crash_loop(5_000, 8, 6);
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 8);
    assert!(stats.commits >= 50, "{stats:?}");
    assert!(stats.with_in_flight >= 1, "the A + 1 path ran: {stats:?}");
    assert!(stats.at_acknowledged >= 1, "{stats:?}");
    assert!(
        stats.checkpoints >= 1,
        "a checkpoint preceded a halt: {stats:?}"
    );
    assert!(
        stats.repersists >= 1,
        "a recovery re-persisted (content checked): {stats:?}"
    );
}
