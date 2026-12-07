//! Phase 7 exit criterion 3 at CI scale: deterministic crash/recover/continue cycles.

use rizzdb_bench::crash::{CrashStats, crash_loop, crash_loop_durability, crash_loop_with};
use rizzdb_model::seed;

/// Observed 2026-11-03 (Phase 13b item 7, seed 10): 7 recoveries at `A`, 1 at `A + 1`, 7
/// checkpoints, 579 installed LSM components checked. Work item 9 (checkpoints keep small
/// memtables in the WAL) changed the operation counts, and seed 10 no longer reaches the
/// `A + 1` path in 8 iterations. That path is rare at this scale (before the change 1 of seeds
/// 10–49 reached it in debug builds), so a seed that does is pinned: 278 (the first of a
/// debug-build search from 221). Observed 2026-11-03 (code review of item 9, L4; debug):
/// 7 recoveries at `A`, 1 at `A + 1`, 7 checkpoints, 1 252 commits, 699 flushes, 130
/// compactions, 676 installed LSM components checked. Phase 14 item 5a (checkpoints write the
/// attached projection's and index's files) changed the counts again: seeds 278–314 recover
/// only at `A`; 315 (the first of a debug-build search from 278) reaches `A + 1`. Observed
/// 2026-11-04 (debug): 7 recoveries at `A`, 1 at `A + 1`, 2 checkpoints, 794 installed LSM
/// components checked. The `A + 1` path with LSM tables is
/// also covered deterministically by `rizzdb-txn` `checkpoint.rs`
/// `crash_at_every_operation_of_a_checkpoint_wal_interleaving_with_lsm` (14 crash points), so
/// this seed is not the only test of it. Phase 14 item 8 (an LSM loop checkpoints ten times
/// as often) moved them again: seeds 315–331 recover only at `A`; 332 (the first of a
/// `release-checked` search from 316 with `rizzdb-experiment crash --rows 5000 --iterations 8`)
/// reaches `A + 1`.
/// Phase 20 (group commit: a commit's append and sync are separate operations, a rollover
/// syncs the old segment, each segment opens a sync handle) moved them again: seeds 333–373
/// recover only at `A`; 374 (the first of a `release-checked` search from 333) reaches `A + 1`.
/// Phase 21 item 4c (the driver's multi-table transactions and cold table) moved them again:
/// seeds 374–438 miss the `A + 1` path or a loaded recovery; 439 (the first of a
/// `release-checked` search from 374, 2026-11-15) gives 7 recoveries at `A`, 1 at `A + 1`, 55
/// checkpoints, 791 flushes, 168 compactions, 2 205 installed LSM components checked.
/// Phase 22 item 8d (patches, the composite-key `lines` table of new types) moved them again:
/// seeds 439–542 miss the `A + 1` path; 543 (the first of a `release-checked` search from 439,
/// `rizzdb-experiment crash --rows 5000 --iterations 8 --storage lsm`) gives 7 recoveries at
/// `A`, 1 at `A + 1`, 55 checkpoints, 1 013 flushes, 244 compactions, 3 620 installed LSM
/// components checked. The code review of items 8c and 8d (L4: a line patch picks any inserted
/// order, not one of the first 8) moved them again: seeds 543–563 miss the `A + 1` path; 564
/// (the first of a `release-checked` search from 543) gives 7 recoveries at `A`, 1 at `A + 1`,
/// 58 checkpoints, 1 114 flushes, 252 compactions, 4 112 installed LSM components checked and
/// 8 projections rebuilt at a derived-only patch. Phase 23 item 6b (32-byte run headers) moved
/// them again: seeds 564–583 miss the `A + 1` path; 584 (the first of a `release-checked`
/// search from 564) gives 7 recoveries at `A`, 1 at `A + 1`, 22 checkpoints, 448 flushes, 108
/// compactions and 1 588 installed LSM components checked. Phase 23 item 11 (ordered indexes
/// and index DDL in the driver) moved them again: seeds 584–596 miss a path; 597 (the first
/// of a `release-checked` search from 584) gives 7 recoveries at `A`, 1 at `A + 1`, 23
/// checkpoints, 782 flushes, 335 compactions, 2 708 installed LSM components checked, 6
/// index creates and 6 drops. Phase 24b item 6 and its code review (the side table's `w`,
/// the two-position `side_v`, side updates and deletes) moved them again: seeds 597–736 miss
/// a path (now including a recovery that loads `side_v`); 737 (the first of a
/// `release-checked` search from 597, 2026-11-19) gives 7 recoveries at `A`, 1 at `A + 1`, 15
/// checkpoints, 364 flushes, 124 compactions, 1 276 installed LSM components checked, 2 index
/// creates, 1 drop, 38 side updates, 26 side deletes and 8 recoveries loading `side_v`.
/// Phase 25b item B2 (the projection deleted, an index in its place) moved them again: seeds
/// 737–896 miss the `A + 1` path; 897 (the first of a `release-checked` search from 737,
/// 2026-11-21) reaches it with every other path. The review of items B1–B2 (the second
/// `items` index, the driver's stall clock) kept it: 897 still covers every path, a recovery
/// loading both `items` indexes included. Phase 26 item 26a/3 (the manifest edit log changes
/// the operation counts) moved them again: seeds 897–949 miss a path; 950 (the first of a
/// `release-checked` search from 897, 2026-11-23) covers every one, the `A + 1` path included.
/// Phase 26 item 26a/4 (the change-driven storage policy moves flushes and compactions) moved
/// them again: seeds 950–980 miss the `A + 1` path; 981 (the first of a `release-checked`
/// search from 950, 2026-11-23) covers every one. Phase 29a item 5 (`9867e73` and
/// `a302a21`: `DeltaRoot::heap_bytes` no longer counts the removed shadow prefix and the
/// removed `shadows` bit array, so memtables flush at other points) moved them again: seeds
/// 981–1000 miss the `A + 1` path; 1001 (the first of a `release-checked` search from 981,
/// 2026-11-26) covers every one.
const SEED_LSM: u64 = 1001;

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
    // Phase 20 code review (serialized WAL syncs skip covered ones) moved them again: seed 6
    // recovers only at `A`; seed 23 gives 5 at `A`, 3 at `A + 1`, 12 checkpoints (observed
    // 2026-11-15, release-checked).
    // Phase 21 item 4c (multi-table transactions and a cold table in the driver) moved them
    // again: seeds 23–26 miss a path; seed 27 gives 7 at `A`, 1 at `A + 1`, 13 checkpoints, 8
    // re-persists (observed 2026-11-15, release-checked search from 23).
    // Phase 22 item 8d (patches and the `lines` table in the driver) moved them again: seed 27
    // misses `A + 1`; seed 28 gives 7 at `A`, 1 at `A + 1`, 15 checkpoints, 8 re-persists
    // (release-checked search from 28). The code review of items 8c and 8d (a line patch picks
    // any inserted order) moved them again: seed 28 misses `A + 1`; seed 29 gives 7 at `A`, 1 at
    // `A + 1`, 12 checkpoints, 8 re-persists, 4 projections rebuilt at a derived-only patch
    // (release-checked search from 28). Phase 23 item 11 (ordered indexes and index DDL in the
    // driver) moved them again: seeds 29–30 miss a path; seed 31 gives 7 at `A`, 1 at `A + 1`,
    // 11 checkpoints, 8 re-persists, 17 index creates, 16 drops, 1 failed unique build
    // (release-checked search from 29). Phase 24b item 6 and its code review (the side
    // table's `w`, the two-position `side_v`, side updates and deletes) changed the counts but
    // not the outcome: seed 31 gives 6 at `A`, 2 at `A + 1`, 9 checkpoints, 8 re-persists, 23
    // index creates, 23 drops, 395 side updates, 265 side deletes, 8 recoveries loading
    // `side_v` (observed 2026-11-19, release-checked). The review of Phase 25b items B1–B2
    // (the second `items` index `items_id`, the driver's stall clock) moved them again: seeds
    // 31–32 miss `A + 1`; seed 33 gives 7 at `A`, 1 at `A + 1`, 6 checkpoints, 8 re-persists,
    // 14 index creates, 12 drops, 2 failed unique builds, 8 recoveries loading both `items`
    // indexes (release-checked search from 31, 2026-11-21).
    // 2026-12-02 (between Phase 38 and Phase 64, first seen in a full run after Phase 61; not
    // bisected for this loop): seeds 33–35 miss `A + 1`; seed 36 gives 7 at `A`, 1 at `A + 1`,
    // 10 checkpoints (release-checked search from 33).
    let stats = crash_loop(5_000, 8, 36);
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
    assert_phase_22_paths(&stats);
    assert_phase_23_paths(&stats);
}

/// Phase 22 (code review of items 8c and 8d, M2): the driver's new paths ran on the pinned
/// seed: acknowledged `items` patches, `lines` inserts and patches, and the `lines` checks
/// (Phase 25b: the projection rebuilt at a patch in its derived-only replay, decision 10, is
/// deleted with projections).
fn assert_phase_22_paths(stats: &CrashStats) {
    assert!(stats.item_patches > 0, "items patched: {stats:?}");
    assert!(
        stats.line_inserts > 0 && stats.line_patches > 0,
        "lines inserted and patched: {stats:?}"
    );
    assert!(stats.lines_checked > 0, "{stats:?}");
}

/// Phase 23 (item 11): the run-time index DDL ran (creates and drops during the run), and
/// every recovery compared the ready ordered indexes with a fresh build (the setup's two at
/// least). Phase 24b: side rows were updated and deleted, and `side_v` was loaded from its file.
fn assert_phase_23_paths(stats: &CrashStats) {
    assert!(
        stats.index_creates > 0 && stats.index_drops > 0,
        "index DDL during the run: {stats:?}"
    );
    assert!(
        stats.ordered_checked >= 2 * stats.iterations,
        "ordered indexes checked after every recovery: {stats:?}"
    );
    // Phase 24b (code review of items 5 and 6): the side table was updated and deleted from,
    // and a recovery loaded the two-position `side_v` from its file (then compared with a
    // fresh build).
    assert!(
        stats.side_updates > 0 && stats.side_deletes > 0,
        "side rows updated and deleted: {stats:?}"
    );
    assert!(
        stats.side_v_loaded >= 1,
        "side_v loaded at a recovery: {stats:?}"
    );
    // Phase 25b (review of items B1–B2): a recovery loaded both representations of `items`
    // (two decisions of one checkpoint on one table), each then checked.
    assert!(
        stats.items_both_loaded >= 1,
        "items_category and items_id loaded at a recovery: {stats:?}"
    );
}

/// Phase 13b exit criterion 3 at CI scale: the crash loop with an LSM table (tiny settings:
/// flushes, compactions, lease extensions and checkpoints interleaved with commits and GC),
/// the install content check after every install, both recovery outcomes.
#[test]
fn crash_loop_recovers_every_time_with_lsm() {
    let stats = crash_loop_with(5_000, 8, SEED_LSM, rizzdb_txn::RowStorage::Lsm);
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 8);
    assert!(stats.commits >= 50, "{stats:?}");
    assert!(stats.at_acknowledged >= 1, "{stats:?}");
    assert!(stats.with_in_flight >= 1, "the A + 1 path ran: {stats:?}");
    assert!(stats.checkpoints >= 1, "{stats:?}");
    assert!(stats.flushes > 0 && stats.compactions > 0, "{stats:?}");
    // Phase 26 (review of 26a/4): intra-L0 merges ran, so crashes hit their installs too.
    assert!(stats.intra_l0_merges > 0, "{stats:?}");
    assert!(
        stats.lsm_components_checked >= 10,
        "installed LSM components were checked: {stats:?}"
    );
    // Phase 14 item 8: persisted files checked for content equality, and recoveries that
    // found persisted entries loaded them (asserted inside the loop).
    assert!(stats.derived_files_checked >= 10, "{stats:?}");
    assert!(stats.recoveries_loading >= 1, "{stats:?}");
    // Phase 22 item 8d: the composite-key `lines` table with patches survived every recovery.
    assert_phase_22_paths(&stats);
    assert_phase_23_paths(&stats);
}

/// Phase 15 (code review of item 2a, finding 1): the crash loop with column-primary tables
/// reads their column-format runs in every install content check; item 4 runs the campaign.
#[test]
fn crash_loop_recovers_every_time_with_column_tables() {
    let stats = crash_loop_with(3_000, 4, 1, rizzdb_txn::RowStorage::Column);
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 4);
    assert!(stats.flushes > 0, "{stats:?}");
    assert!(stats.intra_l0_merges > 0, "{stats:?}");
    assert!(stats.lsm_components_checked >= 4, "{stats:?}");
    // Phase 24b (code review of items 5 and 6): `side_v` loaded from its file (4 of 4 on seed
    // 1, observed 2026-11-19).
    assert!(stats.side_v_loaded >= 1, "{stats:?}");
}

/// A seed of one async crash loop (300 rows, 2 iterations, 50 % `Async`) pinned because it
/// covers what random seeds reach only sometimes. A torn group (valid frames after a tear)
/// needs the halt to leave two or more unsynced frames spanning sectors in the last segment
/// and the crash to keep an earlier differing sector's durable bytes and a later one's
/// current bytes (`SimVfs::crash`, rule 4): about 3 % of reference seeds without
/// preallocation (6 of seeds 0–199, debug, 2026-11-15), so 40 random seeds missed it about one
/// run in four. Each pin was found by a `release-checked` search from 0 with `rizzdb-experiment
/// crash --rows 300 --iterations 2 --async-percent 50` (and `--storage`, `--preallocate`), the
/// runs being deterministic in either build; a change to the driver's operation counts can
/// move it, and the coverage assertions then fail on every run (search again, as for
/// `SEED_LSM`). `PIN_LSM` is the most fragile: few LSM seeds tear a group at all (freezes
/// drain the WAL often, so unsynced groups are short), and its search may need to run past
/// 120.
struct Pinned {
    seed: u64,
    /// The pinned seed recovers a torn group (asserted).
    torn: bool,
}

/// Reference storage: seed 20 tears a group, loses an `Async` suffix, checkpoints and loads
/// `side_v` from its file at a recovery (the review of Phase 25b items B1–B2, the second
/// `items` index: the first of 0–20, a `release-checked` search; item B2, the projection's
/// deletion, had pinned 3; the code review of Phase 24b items 5 and 6,
/// side-table updates and deletes, had pinned 22, item 6, the side table's `w` and
/// two-position `side_v`, 34, Phase 23 item 11 19, the code review of items 8c and 8d 32,
/// Phase 22 item 8d 3, item 2 24, Phase 21 item 4c 25).
// Phase 26 item 26a/3 (the manifest edit log changes the operation counts): 4, the first of
// a `release-checked` search from 0.
// 2026-12-02: the operation counts moved again between Phase 38 and Phase 64 (first seen in
// a full run after Phase 61; `git bisect` names `696b8e8`, the Phase 38 primary-key `RowCache`,
// for the preallocated LSM loop; the reference-storage loops moved too, not bisected). Every
// recovery still passed its content checks; only the pinned coverage was lost.
// 7, the first of a `release-checked` search from 0 (4 no longer tears a group).
const PIN_REFERENCE: Pinned = Pinned {
    seed: 7,
    torn: true,
};
/// Reference storage, preallocated: seed 3 tears (inside the zeros' sectors), loses,
/// checkpoints, loads `side_v` (the review of Phase 25b items B1–B2: the first of 0–3; item
/// B2 had pinned 17; the code review of Phase
/// 24b items 5 and 6 had pinned 9, item 6 13, Phase 23 item 11 5, the code review of items 8c
/// and 8d 11, item 8d 6, item 2 1, before it 18, and 0 before Phase 21 item 4c).
// Phase 26 item 26a/3: 21, the first of a `release-checked` search from 0.
// 2026-12-02 (as for `PIN_REFERENCE`): 0, the first of a `release-checked` search from 0.
const PIN_REFERENCE_PREALLOCATED: Pinned = Pinned {
    seed: 0,
    torn: true,
};
/// LSM storage: seed 132 tears a group, loses an `Async` suffix, checkpoints and loads
/// `side_v` (Phase 25b item B2: the first of 0–132; the code review of Phase 24b items 5 and 6
/// had pinned 62, item 6 75, Phase 23 item 11 81, item 6b 72, the code review of items 8c and
/// 8d 31, item 8d 0, item 2 9, and seed 5 was pinned without a tear before it).
// Phase 26 item 26a/3: 24, the first of a `release-checked` search from 0. Item 26a/4 (the
// change-driven storage policy): 195, the first of a `release-checked` search from 0 (no seed
// of 0–194 tears a group). Phase 29a item 5 (`9867e73` and `a302a21`: `DeltaRoot::heap_bytes`
// no longer counts the removed shadow prefix and `shadows` bit array, so memtables flush at
// other points; 195 no longer tears a group): 238, the first of a `release-checked` search
// from 195 (of 0–800 only 192 and 238 tear a group).
// 2026-12-02 (as for `PIN_REFERENCE`): 192, the first of a `release-checked` search from 0
// (of 0–378 only 192 and 378 tear a group).
// 2026-12-07 (format-3 LZ4/prefix run compression reduced VFS write counts): 847, the first
// of a `release-checked` search from 0 (0–846 passed every recovery check without tearing a group).
const PIN_LSM: Pinned = Pinned {
    seed: 847,
    torn: true,
};
/// LSM storage, preallocated: seed 32 tears, loses, checkpoints, loads `side_v` (the review of
/// Phase 25b items B1–B2: the first of 0–32; item B2 had pinned 22; the code review of Phase 24b items 5 and 6 had pinned 32, item
/// 6 and Phase 23 item 11 26, the code review of items 8c and 8d 21, item 8d 8, item 2 18,
/// before it 33, and 16 before Phase 21 item 4c).
// Phase 26 item 26a/3: 76, the first of a `release-checked` search from 0. Item 26a/4: 63, the
// first of a `release-checked` search from 0. Phase 29a item 5 (`9867e73` and `a302a21`, as
// for `PIN_LSM`; 63 no longer tears a group): 98, the first of a `release-checked` search
// from 0.
// 2026-12-02 (as for `PIN_REFERENCE`): 32, the first of a `release-checked` search from 0.
// 2026-12-07 (as for `PIN_LSM`): 38, the first of a `release-checked` search from 0.
const PIN_LSM_PREALLOCATED: Pinned = Pinned {
    seed: 38,
    torn: true,
};

/// Phase 20 exit criterion 4 (the crash loop with durability modes): half of the driver's
/// commits are `Async`, so the WAL holds several unsynced frames when the halt hits (inside an
/// append, a leader's sync or a drain's sync, or between them and the publish); every
/// recovery opens (a torn group recovers its prefix, never `WalCorrupted`) and lands between
/// the last commit known durable (every acknowledged `Sync` commit) and the last acknowledged
/// one, with the contents of that prefix. Checkpoints after `Async` commits sync them first
/// (the drain), so a crash after one opens. The `pinned` seed runs first and must cover a lost
/// `Async` suffix, a checkpoint and (if `pinned.torn`) a torn group, so coverage does not
/// depend on the random seeds; then `seeds - 1` random small loops, or `RIZZDB_CRASH_SEEDS` of
/// them (the spec's campaign: 200 per storage, run in release builds; the debug defaults keep
/// CI short). With `RIZZDB_SEED` only that seed runs, without coverage assertions.
fn async_crash_loops(
    storage: rizzdb_txn::RowStorage,
    seeds: usize,
    preallocate: bool,
    pinned: &Pinned,
) -> CrashStats {
    let seeds = std::env::var("RIZZDB_CRASH_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(seeds);
    let run = |s| {
        let stats = crash_loop_durability(300, 2, s, storage, 0.5, preallocate, false);
        assert_eq!(stats.iterations, 2);
        stats
    };
    let mut total = CrashStats::default();
    let mut add = |stats: &CrashStats| {
        total.iterations += stats.iterations;
        total.commits += stats.commits;
        total.async_commits += stats.async_commits;
        total.async_lost += stats.async_lost;
        total.torn_groups += stats.torn_groups;
        total.with_in_flight += stats.with_in_flight;
        total.at_acknowledged += stats.at_acknowledged;
        total.checkpoints += stats.checkpoints;
    };
    if seed::env_seed().is_none() {
        let stats = run(pinned.seed);
        let seed = pinned.seed;
        assert!(
            stats.async_commits > 0 && stats.async_lost > 0,
            "pinned seed {seed} lost an Async suffix: {stats:?}"
        );
        assert!(
            stats.checkpoints > 0,
            "pinned seed {seed} checkpointed: {stats:?}"
        );
        if pinned.torn {
            assert!(
                stats.torn_groups > 0,
                "pinned seed {seed} recovered a torn group: {stats:?}"
            );
        }
        assert!(
            stats.side_v_loaded > 0,
            "pinned seed {seed} loaded side_v from its file: {stats:?}"
        );
        add(&stats);
    }
    seed::for_each_seed(seeds.saturating_sub(1).max(1), |s| add(&run(s)));
    eprintln!("{storage:?}: {total:#?}");
    total
}

#[test]
fn async_crash_loops_recover_a_prefix_on_reference_storage() {
    async_crash_loops(rizzdb_txn::RowStorage::Reference, 40, false, &PIN_REFERENCE);
}

#[test]
fn async_crash_loops_recover_a_prefix_on_lsm_storage() {
    async_crash_loops(rizzdb_txn::RowStorage::Lsm, 8, false, &PIN_LSM);
}

/// Phase 20 exit 6: the async crash loops with preallocated WAL segments (zero tails read as the
/// end of the log; torn groups inside the zeros).
#[test]
fn async_crash_loops_recover_a_prefix_with_preallocated_segments() {
    async_crash_loops(
        rizzdb_txn::RowStorage::Reference,
        20,
        true,
        &PIN_REFERENCE_PREALLOCATED,
    );
    async_crash_loops(rizzdb_txn::RowStorage::Lsm, 16, true, &PIN_LSM_PREALLOCATED);
}

/// Phase 20: an `Async` commit, then a checkpoint, then a crash before any other sync: the
/// checkpoint's drain synced the commit (nothing persisted covers a timestamp above
/// `durable_ts`), so the database opens with it.
#[test]
fn async_commit_then_checkpoint_then_crash_opens() {
    use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
    use rizzdb_txn::{Durability, Engine, EngineConfig};
    use std::sync::Arc;
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
    ] {
        let vfs = rizzdb_log::SimVfs::new(5);
        let config = || EngineConfig {
            row_storage: storage,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: "t".to_owned(),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                }],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap();
        let mut last = None;
        for k in 0..5 {
            let mut tx = engine.begin();
            tx.set_durability(Durability::Async);
            tx.insert(t, Row::new(vec![Value::Int64(k)])).unwrap();
            last = tx.commit().unwrap();
        }
        let last = last.unwrap();
        assert!(
            engine.durable_ts() < last,
            "{storage:?}: nothing synced the Async commits"
        );
        engine.checkpoint().unwrap();
        assert_eq!(
            engine.durable_ts(),
            last,
            "the checkpoint's drain synced them"
        );
        drop(engine);
        for seed in 0..10 {
            let recovered = Engine::open(Arc::new(vfs.crash(seed)), config()).unwrap();
            assert_eq!(recovered.visible_ts(), last, "{storage:?} seed {seed}");
            assert_eq!(recovered.begin().scan(t).unwrap().len(), 5);
        }
    }
}

/// Phase 23 item 11 (exit 9): a crash at every operation of an ordered-index build, unique
/// (failing over duplicates) and not, on every storage: each recovery resumes the build to a
/// ready index equal to a fresh build, or to the unique build's failure, and its orphan scan
/// leaves no file outside the manifest. The halts land in every build step by construction
/// (review of A5, 9): the workload's interleaving depends on the seed alone, so every run is
/// the same up to its halt and the stride-1 sweep halts in each of the build's operations,
/// and a commit follows every step that enters a phase, so the flag step (no I/O of its own)
/// holds operations too. Seeds 23 to 28 all cover every step, also under `RIZZDB_LSM_TINY=1`
/// (`RIZZDB_SEED` picks the seed; observed 2026-11-20, debug, seed 23: scan 1 238, install
/// 72, flag 5, validation 13, `IndexReady` 7; the reference storage's index is complete when
/// added, so its builds have the flag, validation and `IndexReady` only, in memory but the
/// commits).
#[test]
fn crashes_in_every_build_step() {
    let seed = std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(23);
    let mut halts = [0; 6];
    let mut orphans_deleted = 0;
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        for unique in [false, true] {
            let stats = rizzdb_bench::crash::build_crash_points(400, storage, unique, 1, seed);
            eprintln!("{storage:?} unique {unique}: {stats:?}");
            assert!(stats.crashes > 0, "{stats:?}");
            if unique {
                assert_eq!(stats.ready, 0, "{stats:?}");
            } else {
                assert_eq!(stats.failed, 0, "{stats:?}");
            }
            if storage.is_lsm() {
                assert!(stats.resumed * 10 >= stats.crashes * 9, "{stats:?}");
            }
            for (h, n) in halts.iter_mut().zip(stats.halts) {
                *h += n;
            }
            orphans_deleted += stats.orphans_deleted;
        }
    }
    assert!(
        halts[1..].iter().all(|n| *n > 0),
        "seed {seed}: halts per build step: {halts:?}"
    );
    assert!(halts[3] >= 1, "seed {seed}: the flag step: {halts:?}");
    assert!(
        orphans_deleted > 0,
        "recoveries deleted the crashed builds' spills"
    );
}

/// Phase 26 item 26b/5 (exit 8's crash safety): a halt at every operation of one backup, on
/// the source and on the destination, on every storage. Each crashed destination is refused as
/// an interrupted backup or recovers to exactly `T`; each crashed source recovers its
/// acknowledged commits (the hook's, made between exports) and at most the one in flight.
#[test]
fn backup_crash_points() {
    let seed = std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(26);
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        let stats = rizzdb_bench::crash::backup_crash_points(400, storage, 1, seed);
        eprintln!("{storage:?}: {stats:?}");
        assert!(
            stats.crashes[0] > 0 && stats.crashes[1] > 0,
            "both sides halted: {stats:?}"
        );
        // A halt before each operation of each side (stride 1), and one right after the
        // last (`k` = the operations: the backup completes, the next operation would fail).
        assert_eq!(
            [stats.crashes[0] as u64, stats.crashes[1] as u64],
            stats.backup_ops.map(|n| n + 1),
            "{stats:?}"
        );
        assert!(stats.refused > 0 && stats.complete > 2, "{stats:?}");
        assert!(stats.hook_commits > 0, "{stats:?}");
    }
}

/// Phase 26 item 26b/5: the crash loop with its backup stream (LSM storage, half the commits
/// `Async`): backups into a second file system at random points, the driver's halt landing in
/// one and the stream's own halts in the destinations; each crashed destination was refused as
/// an interrupted backup or recovered to the model at `T` (asserted inside the loop). Seed 10
/// is the first of a `release-checked` search from 1 (2026-11-23) whose driver halt lands in a
/// backup (10 restores, 2 refusals, one halt on each side); `backup_crash_points` covers every
/// operation of both sides deterministically.
// 2026-12-07 (format-3 run compression): seed 3 is the first of a `release-checked` search from 1
// whose driver halt lands on both sides of a backup (9 restores, 7 refusals, halts [1, 6]).
#[test]
fn crash_loop_with_backup_stream() {
    let seed = seed::env_seed().unwrap_or(3);
    let stats = crash_loop_durability(
        1_000,
        4,
        seed,
        rizzdb_txn::RowStorage::Lsm,
        0.5,
        false,
        true,
    );
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 4);
    assert!(
        stats.backups_restored > 0 && stats.backups_refused > 0,
        "{stats:?}"
    );
    if seed::env_seed().is_none() {
        assert!(
            stats.backup_halts[0] > 0 && stats.backup_halts[1] > 0,
            "halts on both sides of a backup: {stats:?}"
        );
    }
}
