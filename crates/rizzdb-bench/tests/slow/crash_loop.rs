//! Deterministic crash/recover/continue cycles at CI scale.

use rizzdb_bench::crash::{CrashStats, crash_loop_durability, crash_loop_targeted};
use rizzdb_seed as seed;

#[test]
fn crash_loop_recovers_every_time() {
    seed::for_each_seed(1, |s| {
        let stats = crash_loop_targeted(
            5_000,
            8,
            s,
            rizzdb_txn::RowStorage::Reference,
            0.0,
            false,
            false,
        );
        eprintln!("seed {s}: {stats:#?}");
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
        assert!(
            stats.clean_row_index_checks > 0,
            "clean-row bitmap checks ran after ordinary commits: {stats:?}"
        );
        assert_composite_and_patch_paths(&stats);
        assert_runtime_ddl_and_side_paths(&stats);
    });
}

/// Verifies that the patch and composite-key paths ran: acknowledged `items` patches, `lines`
/// inserts and patches, and the `lines` checks.
fn assert_composite_and_patch_paths(stats: &CrashStats) {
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
fn assert_runtime_ddl_and_side_paths(stats: &CrashStats) {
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
    // Index-versus-scan oracle ran across all four index families on every recovery.
    assert!(
        stats.index_oracle.bitmap_checked >= 3 * stats.iterations
            && stats.index_oracle.ordered_checked >= 2 * stats.iterations
            && stats.index_oracle.json_bitmap_checked >= stats.iterations
            && stats.index_oracle.fulltext_checked >= stats.iterations
            && stats.index_oracle.queries_checked > 0,
        "index-versus-scan oracle checked all four families on every recovery: {stats:?}"
    );
}

/// The crash loop with an LSM table at CI scale (tiny settings: flushes, compactions, lease
/// extensions and checkpoints interleaved with commits and GC), the install content check after
/// every install, and both recovery outcomes.
#[test]
fn crash_loop_recovers_every_time_with_lsm() {
    seed::for_each_seed(1, |s| {
        let stats =
            crash_loop_targeted(5_000, 8, s, rizzdb_txn::RowStorage::Lsm, 0.0, false, false);
        eprintln!("seed {s}: {stats:#?}");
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
        assert!(
            stats.clean_row_index_checks > 0,
            "clean-row bitmap checks ran after ordinary commits: {stats:?}"
        );
        // The composite-key `lines` table with patches survived every recovery.
        assert_composite_and_patch_paths(&stats);
        assert_runtime_ddl_and_side_paths(&stats);
    });
}

/// The crash loop with column-primary tables reads their column-format runs in every install
/// content check.
#[test]
fn crash_loop_recovers_every_time_with_column_tables() {
    seed::for_each_seed(1, |s| {
        let stats = crash_loop_targeted(
            3_000,
            4,
            s,
            rizzdb_txn::RowStorage::Column,
            0.0,
            false,
            false,
        );
        eprintln!("seed {s}: {stats:#?}");
        assert_eq!(stats.iterations, 4);
        assert!(stats.flushes > 0, "{stats:?}");
        assert!(stats.intra_l0_merges > 0, "{stats:?}");
        assert!(stats.lsm_components_checked >= 4, "{stats:?}");
        assert!(stats.side_v_loaded >= 1, "{stats:?}");
        assert!(stats.clean_row_index_checks > 0, "{stats:?}");
    });
}

/// Crash loop with durability modes: half of the driver's commits are `Async`, so the WAL holds
/// several unsynced frames when the halt hits (inside an append, a leader's sync or a drain's
/// sync, or between them and the publish); every recovery opens (a torn group recovers its
/// prefix, never `WalCorrupted`) and lands between the last commit known durable (every
/// acknowledged `Sync` commit) and the last acknowledged one, with the contents of that prefix.
/// Checkpoints after `Async` commits sync them first (the drain), so a crash after one opens.
/// The first seed runs in self-maintaining phase-targeted mode (`ADR-0011`) and must cover a lost
/// `Async` suffix, a checkpoint, a torn group, and a loaded `side_v` independent of VFS operation
/// counts; then `seeds - 1` untargeted random small loops run (or `RIZZDB_CRASH_SEEDS` of them).
const UNTARGETED_SEED_MASK: u64 = 0x51a7_ed01;

/// Runs the targeted branch (1 seed) and, when `seeds > 1`, the untargeted durability branch
/// (`seeds - 1` seeds, XOR-masked with [`UNTARGETED_SEED_MASK`]).
///
/// When `explicit_seed` (`RIZZDB_SEED`) is `Some(s)`, **both** branches run once with `s` (and
/// `s ^ UNTARGETED_SEED_MASK` for the untargeted branch) so a printed `RIZZDB_SEED=<s>` command
/// deterministically reproduces failures from either branch (`ADR-0011`).
fn run_async_crash_branches(
    seeds: usize,
    explicit_seed: Option<u64>,
    mut run: impl FnMut(bool, u64),
) {
    let targeted_seeds = match explicit_seed {
        Some(s) => vec![s],
        None => seed::history_seeds(1),
    };
    seed::for_seeds(targeted_seeds, |s| run(true, s));
    if seeds > 1 {
        let untargeted_seeds = match explicit_seed {
            Some(s) => vec![s],
            None => seed::history_seeds(seeds - 1),
        };
        seed::for_seeds(untargeted_seeds, |s| run(false, s ^ UNTARGETED_SEED_MASK));
    }
}

fn async_crash_loops(
    storage: rizzdb_txn::RowStorage,
    seeds: usize,
    preallocate: bool,
) -> CrashStats {
    let seeds = std::env::var("RIZZDB_CRASH_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(seeds);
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
        total.clean_row_index_checks += stats.clean_row_index_checks;
    };
    run_async_crash_branches(seeds, seed::env_seed(), |targeted, s| {
        let stats = if targeted {
            let stats = crash_loop_targeted(300, 2, s, storage, 0.5, preallocate, false);
            assert_eq!(stats.iterations, 2);
            assert!(
                stats.async_commits > 0 && stats.async_lost > 0,
                "targeted seed {s} lost an Async suffix: {stats:?}"
            );
            assert!(
                stats.checkpoints > 0,
                "targeted seed {s} checkpointed: {stats:?}"
            );
            assert!(
                stats.torn_groups > 0,
                "targeted seed {s} recovered a torn group: {stats:?}"
            );
            assert!(
                stats.side_v_loaded > 0,
                "targeted seed {s} loaded side_v from its file: {stats:?}"
            );
            stats
        } else {
            let stats = crash_loop_durability(300, 2, s, storage, 0.5, preallocate, false);
            assert_eq!(stats.iterations, 2);
            stats
        };
        add(&stats);
    });
    eprintln!("{storage:?}: {total:#?}");
    total
}

#[test]
fn async_crash_loops_env_seed_reproduces_both_targeted_and_untargeted_branches() {
    let repro_seed = 0x1234_5678_u64;
    let mut seen = Vec::new();
    run_async_crash_branches(8, Some(repro_seed), |targeted, s| {
        seen.push((targeted, s));
    });
    assert_eq!(
        seen,
        vec![
            (true, repro_seed),
            (false, repro_seed ^ UNTARGETED_SEED_MASK)
        ]
    );

    // A failure in the untargeted branch must still fire when re-run with the printed seed.
    let untargeted_fail = std::panic::catch_unwind(|| {
        run_async_crash_branches(8, Some(repro_seed), |targeted, s| {
            if !targeted {
                assert_ne!(
                    s,
                    repro_seed ^ UNTARGETED_SEED_MASK,
                    "reproduced untargeted failure"
                );
            }
        });
    });
    assert!(untargeted_fail.is_err());

    // And a failure in the targeted branch must also reproduce with the same seed mechanism.
    let targeted_fail = std::panic::catch_unwind(|| {
        run_async_crash_branches(8, Some(repro_seed), |targeted, s| {
            if targeted {
                assert_ne!(s, repro_seed, "reproduced targeted failure");
            }
        });
    });
    assert!(targeted_fail.is_err());
}

#[test]
fn async_crash_loops_recover_a_prefix_on_reference_storage() {
    async_crash_loops(rizzdb_txn::RowStorage::Reference, 40, false);
}

#[test]
fn async_crash_loops_recover_a_prefix_on_lsm_storage() {
    async_crash_loops(rizzdb_txn::RowStorage::Lsm, 8, false);
}

/// Async crash loops with preallocated WAL segments (zero tails read as the end of the log; torn
/// groups inside the zeros).
#[test]
fn async_crash_loops_recover_a_prefix_with_preallocated_segments() {
    async_crash_loops(rizzdb_txn::RowStorage::Reference, 20, true);
    async_crash_loops(rizzdb_txn::RowStorage::Lsm, 16, true);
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
                name: rizzdb_core::ObjectName::in_public("t"),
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
    let seed = seed::env_seed().unwrap_or(23);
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
    let seed = seed::env_seed().unwrap_or(26);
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
/// second file system at random points, halted on both sides (targeted on iteration 0 so every
/// seed covers a complete backup restore, a destination halt, and a source export halt without
/// depending on VFS operation counts; `ADR-0011`).
#[test]
fn crash_loop_with_backup_stream() {
    seed::for_each_seed(1, |seed| {
        let stats = crash_loop_targeted(
            1_000,
            4,
            seed,
            rizzdb_txn::RowStorage::Lsm,
            0.5,
            false,
            true,
        );
        eprintln!("seed {seed}: {stats:#?}");
        assert_eq!(stats.iterations, 4);
        assert!(
            stats.backups_restored > 0 && stats.backups_refused > 0,
            "seed {seed}: {stats:?}"
        );
        assert!(
            stats.backup_halts[0] > 0 && stats.backup_halts[1] > 0,
            "seed {seed}: halts on both sides of a backup: {stats:?}"
        );
    });
}

/// Multi-writer crash loop across `Reference`, `Lsm`, and `Column` storage: concurrent group-commit
/// writers (`Sync` + `Async`, updates + column patches) race alongside `Engine::bulk_load`,
/// `CREATE`/`DROP INDEX` (ordered, FTS, JSON bitmap), `ALTER TABLE`, and `checkpoint` into
/// mid-flight `SimVfs` halts, verifying post-crash recovery of every acknowledged `Sync` commit,
/// bulk-loaded table, clean-row + fresh bitmap index, ordered index, FTS index, and JSON bitmap
/// index (`docs/internals/mvcc-and-transactions.md`, `ADR-0011`, `docs/internals/indexes-and-segments.md`, `docs/internals/indexes-and-segments.md`, `docs/internals/storage-and-wal.md`).
#[test]
fn multi_writer_crash_loop_recovers_every_time() {
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        seed::for_each_seed(2, |s| {
            let stats = rizzdb_bench::crash::multi_writer_crash_loop(80, 3, 4, s, storage);
            eprintln!("{storage:?} seed {s}: {stats:?}");
            assert_eq!(stats.iterations, 4);
            assert!(stats.sync_commits > 0, "{storage:?} seed {s}: {stats:?}");
            assert!(stats.bulk_loads > 0, "{storage:?} seed {s}: {stats:?}");
            assert!(stats.index_ddl > 0, "{storage:?} seed {s}: {stats:?}");
            assert!(stats.schema_alters > 0, "{storage:?} seed {s}: {stats:?}");
            assert_eq!(stats.clean_row_checks, 4);
            assert!(stats.ordered_checked >= 4);
            assert_eq!(stats.fts_checked, 4);
            assert_eq!(stats.json_bitmap_checked, 4);
            assert!(
                stats.index_oracle.bitmap_checked >= 4
                    && stats.index_oracle.ordered_checked >= 4
                    && stats.index_oracle.json_bitmap_checked >= 4
                    && stats.index_oracle.fulltext_checked >= 4
                    && stats.index_oracle.queries_checked > 0,
                "{storage:?} seed {s}: index oracle coverage: {stats:?}"
            );
        });
    }
}
