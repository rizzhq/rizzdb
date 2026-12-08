//! Deterministic crash/recover/continue cycles at CI scale.

use rizzdb_bench::crash::{CrashStats, crash_loop, crash_loop_durability, crash_loop_with};
use rizzdb_model::seed;

/// Pinned LSM crash-loop seed that covers both recovery outcomes (`A` and `A + 1`) along with
/// checkpoints, flushes, compactions, intra-L0 merges, ordered-index DDL, side updates/deletes,
/// and loaded recoveries in 8 iterations. The `A + 1` path is rare at this scale (it is also
/// covered deterministically by `rizzdb-txn` `checkpoint.rs`
/// `crash_at_every_operation_of_a_checkpoint_wal_interleaving_with_lsm`, 14 crash points); any
/// change to VFS/driver operation counts can shift it, in which case search forward with a
/// `release-checked` run of `rizzdb-experiment crash --rows 5000 --iterations 8 --storage lsm`.
const SEED_LSM: u64 = 1001;

#[test]
fn crash_loop_recovers_every_time() {
    // Seed 36 with 8 iterations covers both recovery outcomes (`A` and `A + 1`), checkpoints,
    // re-persists, index DDL, and loaded recoveries (if operation counts shift, search forward
    // in a `release-checked` run).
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

/// Verifies that the patch and composite-key paths ran on the pinned seed: acknowledged `items`
/// patches, `lines` inserts and patches, and the `lines` checks.
fn assert_phase_22_paths(stats: &CrashStats) {
    assert!(stats.item_patches > 0, "items patched: {stats:?}");
    assert!(
        stats.line_inserts > 0 && stats.line_patches > 0,
        "lines inserted and patched: {stats:?}"
    );
    assert!(stats.lines_checked > 0, "{stats:?}");
}

/// Verifies that run-time index DDL ran (creates and drops during the run), every recovery
/// compared the ready ordered indexes with a fresh build (the setup's two at least), side rows
/// were updated and deleted, and `side_v` was loaded from its file.
fn assert_phase_23_paths(stats: &CrashStats) {
    assert!(
        stats.index_creates > 0 && stats.index_drops > 0,
        "index DDL during the run: {stats:?}"
    );
    assert!(
        stats.ordered_checked >= 2 * stats.iterations,
        "ordered indexes checked after every recovery: {stats:?}"
    );
    // The side table was updated and deleted from, and a recovery loaded the two-position
    // `side_v` from its file (then compared with a fresh build).
    assert!(
        stats.side_updates > 0 && stats.side_deletes > 0,
        "side rows updated and deleted: {stats:?}"
    );
    assert!(
        stats.side_v_loaded >= 1,
        "side_v loaded at a recovery: {stats:?}"
    );
    // A recovery loaded both representations of `items` (two decisions of one checkpoint on one
    // table), each then checked.
    assert!(
        stats.items_both_loaded >= 1,
        "items_category and items_id loaded at a recovery: {stats:?}"
    );
}

/// The crash loop with an LSM table at CI scale (tiny settings: flushes, compactions, lease
/// extensions and checkpoints interleaved with commits and GC), the install content check after
/// every install, and both recovery outcomes.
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
    // Intra-L0 merges ran, so crashes hit their installs too.
    assert!(stats.intra_l0_merges > 0, "{stats:?}");
    assert!(
        stats.lsm_components_checked >= 10,
        "installed LSM components were checked: {stats:?}"
    );
    // Persisted files checked for content equality, and recoveries that found persisted entries
    // loaded them (asserted inside the loop).
    assert!(stats.derived_files_checked >= 10, "{stats:?}");
    assert!(stats.recoveries_loading >= 1, "{stats:?}");
    // The composite-key `lines` table with patches survived every recovery.
    assert_phase_22_paths(&stats);
    assert_phase_23_paths(&stats);
}

/// The crash loop with column-primary tables reads their column-format runs in every install
/// content check.
#[test]
fn crash_loop_recovers_every_time_with_column_tables() {
    let stats = crash_loop_with(3_000, 4, 1, rizzdb_txn::RowStorage::Column);
    eprintln!("{stats:#?}");
    assert_eq!(stats.iterations, 4);
    assert!(stats.flushes > 0, "{stats:?}");
    assert!(stats.intra_l0_merges > 0, "{stats:?}");
    assert!(stats.lsm_components_checked >= 4, "{stats:?}");
    // `side_v` loaded from its file (4 of 4 on seed 1).
    assert!(stats.side_v_loaded >= 1, "{stats:?}");
}

/// A seed of one async crash loop (300 rows, 2 iterations, 50 % `Async`) pinned because it
/// covers what random seeds reach only sometimes. A torn group (valid frames after a tear)
/// needs the halt to leave two or more unsynced frames spanning sectors in the last segment
/// and the crash to keep an earlier differing sector's durable bytes and a later one's
/// current bytes (`SimVfs::crash`, rule 4): about 3 % of reference seeds without
/// preallocation, so 40 random seeds missed it about one run in four. Each pin was found by a
/// `release-checked` search from 0 with `rizzdb-experiment crash --rows 300 --iterations 2
/// --async-percent 50` (and `--storage`, `--preallocate`), the runs being deterministic in
/// either build; a change to the driver's operation counts can move it, and the coverage
/// assertions then fail on every run (search again, as for `SEED_LSM`). `PIN_LSM` is the most
/// fragile: few LSM seeds tear a group at all (freezes drain the WAL often, so unsynced groups
/// are short), and its search may need to run past 120.
struct Pinned {
    seed: u64,
    /// The pinned seed recovers a torn group (asserted).
    torn: bool,
}

/// Reference storage: seed 7 tears a group, loses an `Async` suffix, checkpoints and loads
/// `side_v` from its file at a recovery (first match of a `release-checked` search from 0).
const PIN_REFERENCE: Pinned = Pinned {
    seed: 7,
    torn: true,
};
/// Reference storage, preallocated: seed 0 tears (inside the zeros' sectors), loses an `Async`
/// suffix, checkpoints and loads `side_v` (first match of a `release-checked` search from 0).
const PIN_REFERENCE_PREALLOCATED: Pinned = Pinned {
    seed: 0,
    torn: true,
};
/// LSM storage: seed 847 tears a group, loses an `Async` suffix, checkpoints and loads `side_v`
/// (first match of a `release-checked` search from 0 after format-3 LZ4/prefix run compression).
const PIN_LSM: Pinned = Pinned {
    seed: 847,
    torn: true,
};
/// LSM storage, preallocated: seed 38 tears (inside the zeros' sectors), loses an `Async`
/// suffix, checkpoints and loads `side_v` (first match of a `release-checked` search from 0).
const PIN_LSM_PREALLOCATED: Pinned = Pinned {
    seed: 38,
    torn: true,
};

/// Crash loop with durability modes: half of the driver's commits are `Async`, so the WAL holds
/// several unsynced frames when the halt hits (inside an append, a leader's sync or a drain's
/// sync, or between them and the publish); every recovery opens (a torn group recovers its
/// prefix, never `WalCorrupted`) and lands between the last commit known durable (every
/// acknowledged `Sync` commit) and the last acknowledged one, with the contents of that prefix.
/// Checkpoints after `Async` commits sync them first (the drain), so a crash after one opens.
/// The `pinned` seed runs first and must cover a lost `Async` suffix, a checkpoint and (if
/// `pinned.torn`) a torn group, so coverage does not depend on the random seeds; then
/// `seeds - 1` random small loops, or `RIZZDB_CRASH_SEEDS` of them (200 per storage in release
/// campaigns; the debug defaults keep CI short). With `RIZZDB_SEED` only that seed runs,
/// without coverage assertions.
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

/// Async crash loops with preallocated WAL segments (zero tails read as the end of the log; torn
/// groups inside the zeros).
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

/// An `Async` commit, then a checkpoint, then a crash before any other sync: the checkpoint's
/// drain synced the commit (nothing persisted covers a timestamp above `durable_ts`), so the
/// database opens with it.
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

/// A crash at every operation of an ordered-index build, unique (failing over duplicates) and
/// not, on every storage: each recovery resumes the build to a ready index equal to a fresh
/// build, or to the unique build's failure, and its orphan scan leaves no file outside the
/// manifest. The halts land in every build step by construction: the workload's interleaving
/// depends on the seed alone, so every run is the same up to its halt and the stride-1 sweep
/// halts in each of the build's operations, and a commit follows every step that enters a phase,
/// so the flag step (no I/O of its own) holds operations too. Seeds 23 to 28 all cover every
/// step, also under `RIZZDB_LSM_TINY=1` (`RIZZDB_SEED` picks the seed; the reference storage's
/// index is complete when added, so its builds have the flag, validation and `IndexReady` only,
/// in memory except for the commits).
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

/// Backup crash safety: a halt at every operation of one backup, on the source and on the
/// destination, on every storage. Each crashed destination is refused as an interrupted backup
/// or recovers to exactly `T`; each crashed source recovers its acknowledged commits (the
/// hook's, made between exports) and at most the one in flight.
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

/// The crash loop with its backup stream (LSM storage, half the commits `Async`): backups into a
/// second file system at random points, the driver's halt landing in one and the stream's own
/// halts in the destinations; each crashed destination was refused as an interrupted backup or
/// recovered to the model at `T` (asserted inside the loop). Seed 3 is the first of a
/// `release-checked` search from 1 whose driver halt lands on both sides of a backup;
/// `backup_crash_points` covers every operation of both sides deterministically.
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
