//! Phase 8 exit criterion 4: commit validation through the recent-change table decides every
//! conflict exactly like P0's checks. Every engine commit runs the debug cross-check against
//! the reference authority's `changed_after` / `key_changed_after`; the model (P0 semantics,
//! first committer wins) decides every commit independently and the results must be equal.
//!
//! High-contention generator: a small key space, many long-lived transactions (stale
//! `read_ts`), GC between begin and commit, delete and reinsert of a key in one transaction,
//! key reuse after another transaction's delete, and reopening the engine mid-history. A
//! second variant runs two tables with a prune budget of 3 items per commit, so prunes stop
//! inside a commit's entries and later writes reach the same rows and keys (review finding 5).

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnId, ConflictTarget, Error, Row, RowId, TableDefInput, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_model::history::{HistoryTarget, RowSpec, items_table};
use rizzdb_model::{Model, ModelTxn, seed};
use rizzdb_txn::{Engine, EngineConfig, TestHooks, Txn};

const ITEMS: TableId = TableId::ZERO;
const KEYS: i64 = 4;

/// One generator configuration.
#[derive(Clone, Copy)]
struct Variant {
    /// Tables written (`items`, then `items2`); 1 keeps the original draws.
    tables: u32,
    /// The engine's minimum prune budget per commit (`None`: the default).
    prune_batch: Option<usize>,
}

const DEFAULT: Variant = Variant {
    tables: 1,
    prune_batch: None,
};

fn config(variant: Variant) -> EngineConfig {
    let config = EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    EngineConfig {
        test: TestHooks {
            conflict_prune_batch: variant
                .prune_batch
                .unwrap_or(config.test.conflict_prune_batch),
            ..config.test
        },
        ..config
    }
}

fn tables() -> Vec<TableDefInput> {
    let second = TableDefInput {
        name: "items2".to_owned(),
        ..items_table()
    };
    vec![items_table(), second]
}

fn row(rng: &mut ChaCha8Rng, key: i64) -> Row {
    RowSpec {
        category: Arc::from(["a", "b"][rng.random_range(0..2)]),
        value: Some(f64::from(rng.random_range(0..100))),
        payload: None,
    }
    .to_row(key)
}

/// Model `RowId` → engine `RowId`, per table. After a reopen the engine allocates sequences
/// from the durable state, while the model also skipped the sequences of aborted inserts, so
/// new rows may get different ids; rows are matched by the insert that created them.
#[derive(Default)]
struct Ids(std::collections::HashMap<(TableId, RowId), RowId>);

impl Ids {
    fn map(&self, table: TableId, id: RowId) -> RowId {
        self.0.get(&(table, id)).copied().unwrap_or(id)
    }
}

#[derive(Default)]
struct Counts {
    commits: usize,
    row_conflicts: usize,
    key_conflicts: usize,
    reinserts: usize,
    reopens: usize,
    /// Commits whose prune stopped at its budget with prunable entries left.
    stopped_prunes: u64,
}

/// An insert of `key` on both; maps the new ids.
#[allow(clippy::too_many_arguments)] // the model and the engine side by side
fn insert<'e>(
    rng: &mut ChaCha8Rng,
    model: &mut Model,
    m: &mut ModelTxn,
    engine: &mut common::EngineTarget<'e>,
    e: &mut Txn<'e>,
    ids: &mut Ids,
    table: TableId,
    key: i64,
) {
    let row = row(rng, key);
    let a = model.insert(m, table, row.clone());
    let b = engine.insert(e, table, row);
    match (a, b) {
        (Ok(a), Ok(b)) => {
            ids.0.insert((table, a), b);
        }
        (a, b) => assert_eq!(a, b, "insert"),
    }
}

/// One write op, run on the model and the engine with the same outcome.
#[allow(clippy::too_many_arguments)] // the model and the engine side by side
fn write_op<'e>(
    rng: &mut ChaCha8Rng,
    model: &mut Model,
    m: &mut ModelTxn,
    engine: &mut common::EngineTarget<'e>,
    e: &mut Txn<'e>,
    ids: &mut Ids,
    counts: &mut Counts,
    tables: u32,
) {
    let table = if tables > 1 {
        TableId::new(rng.random_range(0..tables))
    } else {
        ITEMS
    };
    let key = rng.random_range(0..KEYS);
    let k = Value::Int64(key);
    let found = model.get_by_pk(m, table, std::slice::from_ref(&k)).unwrap();
    assert_eq!(
        found.clone().map(|(id, r)| (ids.map(table, id), r)),
        engine
            .get_by_pk(e, table, std::slice::from_ref(&k))
            .unwrap(),
        "get_by_pk"
    );
    match (rng.random_range(0..4), found.map(|(id, _)| id)) {
        (0, _) | (_, None) => insert(rng, model, m, engine, e, ids, table, key),
        (1, Some(id)) => {
            let row = row(rng, key);
            assert_eq!(
                model.update(m, table, id, row.clone()),
                engine.update(e, table, ids.map(table, id), row),
                "update"
            );
        }
        (2, Some(id)) => {
            assert_eq!(
                model.delete(m, table, id),
                engine.delete(e, table, ids.map(table, id)),
                "delete"
            );
        }
        (_, Some(id)) => {
            // Delete and reinsert the key in one transaction.
            assert_eq!(
                model.delete(m, table, id),
                engine.delete(e, table, ids.map(table, id)),
                "delete"
            );
            insert(rng, model, m, engine, e, ids, table, key);
            counts.reinserts += 1;
        }
    }
}

fn run(seed: u64, variant: Variant, counts: &mut Counts) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut vfs = SimVfs::new(seed);
    let mut model = Model::new();
    let mut ids = Ids::default();
    let defs = &tables()[..variant.tables as usize];
    for def in defs {
        model.create_table(def.clone()).unwrap();
    }
    let epochs = rng.random_range(1..=3);
    for epoch in 0..epochs {
        let engine = if epoch == 0 {
            let engine = Engine::create(Arc::new(vfs.clone()), config(variant)).unwrap();
            for def in defs {
                engine.create_table(def.clone()).unwrap();
            }
            engine
        } else {
            counts.reopens += 1;
            vfs = vfs.crash(rng.random());
            Engine::open(Arc::new(vfs.clone()), config(variant)).unwrap()
        };
        let mut target = common::EngineTarget::new(&engine);
        let mut open: Vec<(ModelTxn, Txn<'_>)> = Vec::new();
        for _ in 0..rng.random_range(50..150) {
            match rng.random_range(0..100) {
                0..20 if open.len() < 8 => {
                    let m = model.begin();
                    let e = target.begin();
                    assert_eq!(model.snapshot(&m), target.snapshot(&e), "snapshot");
                    open.push((m, e));
                }
                20..25 => {
                    model.gc();
                    target.gc();
                }
                _ if open.is_empty() => {}
                25..40 => {
                    let (m, e) = open.swap_remove(rng.random_range(0..open.len()));
                    let a = model.commit(m).map_err(|err| match err {
                        Error::WriteConflict {
                            table,
                            target: ConflictTarget::Row(id),
                        } => Error::WriteConflict {
                            table,
                            target: ConflictTarget::Row(ids.map(table, id)),
                        },
                        other => other,
                    });
                    let b = target.commit(e);
                    assert_eq!(a, b, "commit");
                    match b {
                        Ok(Some(_)) => counts.commits += 1,
                        Err(Error::WriteConflict {
                            target: ConflictTarget::Row(_),
                            ..
                        }) => counts.row_conflicts += 1,
                        Err(Error::WriteConflict {
                            target: ConflictTarget::Key(_),
                            ..
                        }) => counts.key_conflicts += 1,
                        _ => {}
                    }
                }
                40..43 => {
                    let (m, e) = open.swap_remove(rng.random_range(0..open.len()));
                    model.abort(m);
                    target.abort(e);
                }
                _ => {
                    let i = rng.random_range(0..open.len());
                    let (m, e) = &mut open[i];
                    write_op(
                        &mut rng,
                        &mut model,
                        m,
                        &mut target,
                        e,
                        &mut ids,
                        counts,
                        variant.tables,
                    );
                }
            }
        }
        // Reopen mid-history: open transactions are lost (aborted).
        for (m, e) in open {
            model.abort(m);
            target.abort(e);
        }
        counts.stopped_prunes += engine.conflict_prunes_stopped().unwrap();
    }
}

#[test]
fn conflict_table_decides_like_p0_under_contention() {
    let mut counts = Counts::default();
    seed::for_each_seed(500, |s| run(s, DEFAULT, &mut counts));
    if seed::env_seed().is_some() {
        return; // one reproduced history
    }
    assert!(counts.commits > 3_000, "commits: {}", counts.commits);
    assert!(
        counts.row_conflicts > 1_000,
        "row conflicts: {}",
        counts.row_conflicts
    );
    assert!(
        counts.key_conflicts > 500,
        "key conflicts: {}",
        counts.key_conflicts
    );
    assert!(counts.reinserts > 3_000, "reinserts: {}", counts.reinserts);
    assert!(counts.reopens > 300, "reopens: {}", counts.reopens);
}

/// Two tables and a prune budget of 3 items per commit (at least; up to twice what the commit
/// records): a prune stops inside a commit's entries and resumes on the next commit, while
/// later commits write the same rows and keys (whose newer entries must survive the resumed
/// prune). The count of prunes stopped by their budget shows that it happens (batch C review,
/// finding 2).
#[test]
fn conflict_table_decides_like_p0_with_two_tables_and_small_prunes() {
    let variant = Variant {
        tables: 2,
        prune_batch: Some(3),
    };
    let mut counts = Counts::default();
    seed::for_each_seed(300, |s| run(s, variant, &mut counts));
    if seed::env_seed().is_some() {
        return;
    }
    assert!(counts.commits > 1_500, "commits: {}", counts.commits);
    assert!(
        counts.row_conflicts > 300,
        "row conflicts: {}",
        counts.row_conflicts
    );
    assert!(
        counts.key_conflicts > 150,
        "key conflicts: {}",
        counts.key_conflicts
    );
    assert!(
        counts.stopped_prunes > 0,
        "prunes stopped by their budget: {}",
        counts.stopped_prunes
    );
}

/// Review finding 1: a bulk load (commits far above 512 writes) keeps the recent-change table
/// bounded once GC advances the horizon: each commit prunes up to twice the entries it records.
#[test]
fn bulk_load_keeps_conflict_table_bounded() {
    const PER_COMMIT: i64 = 2_000;
    let engine = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            durable: DurableConfig {
                segment_size: 1 << 22,
                phase_probe: None,
                ..DurableConfig::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    engine.create_table(items_table()).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    for commit in 0..20 {
        let mut txn = engine.begin();
        for i in 0..PER_COMMIT {
            txn.insert(ITEMS, row(&mut rng, commit * PER_COMMIT + i))
                .unwrap();
        }
        txn.commit().unwrap();
        engine.gc();
        let (rows, keys) = engine.conflict_table_len().unwrap();
        let bound = 2 * usize::try_from(PER_COMMIT).unwrap();
        assert!(
            rows <= bound && keys <= bound,
            "commit {commit}: {rows} rows, {keys} keys"
        );
    }
}

/// Phase 30a item 9: with a unique ordered index a commit records one more entry per write
/// (the tuple it takes), so a budget of two per write fell behind; a commit prunes twice the
/// entries it records (tuples included) and the table stays under the same bound.
#[test]
fn bulk_load_with_a_unique_index_keeps_conflict_table_bounded() {
    const PER_COMMIT: i64 = 2_000;
    let engine = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            durable: DurableConfig {
                segment_size: 1 << 22,
                phase_probe: None,
                ..DurableConfig::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    engine.create_table(items_table()).unwrap();
    engine
        .create_ordered_index_empty("items_value", ITEMS, vec![ColumnId::new(2)], true)
        .unwrap();
    for commit in 0..10 {
        let mut txn = engine.begin();
        for i in 0..PER_COMMIT {
            let key = commit * PER_COMMIT + i;
            let spec = RowSpec {
                category: Arc::from("a"),
                // A distinct value per row: each insert takes one tuple of the index.
                value: Some(f64::from(i32::try_from(key).unwrap())),
                payload: None,
            };
            txn.insert(ITEMS, spec.to_row(key)).unwrap();
        }
        txn.commit().unwrap();
        engine.gc();
        let (rows, keys) = engine.conflict_table_len().unwrap();
        let bound = 2 * usize::try_from(PER_COMMIT).unwrap();
        assert!(
            rows <= bound && keys <= bound,
            "commit {commit}: {rows} rows, {keys} keys"
        );
    }
}

/// An engine with a large segment, the `items` table and `rows` rows inserted in commits of
/// 5 000 without GC (the horizon stays below them), then a GC: every entry is prunable.
fn engine_with_a_prunable_backlog(rows: i64) -> Engine {
    let engine = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            durable: DurableConfig {
                segment_size: 1 << 24,
                phase_probe: None,
                ..DurableConfig::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    engine.create_table(items_table()).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    for start in (0..rows).step_by(5_000) {
        let mut txn = engine.begin();
        for key in start..rows.min(start + 5_000) {
            txn.insert(ITEMS, row(&mut rng, key)).unwrap();
        }
        txn.commit().unwrap();
    }
    engine.gc();
    assert_eq!(
        engine.conflict_table_len().unwrap(),
        (
            usize::try_from(rows).unwrap(),
            usize::try_from(rows).unwrap()
        ),
        "nothing pruned before the horizon moved"
    );
    engine
}

/// One single-row commit on `engine` after a GC; returns the entries it pruned (each removes
/// one distinct row or key; the commit itself adds a row and a key above the horizon).
fn single_row_commit_prunes(engine: &Engine, key: i64) -> usize {
    let (rows, keys) = engine.conflict_table_len().unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(2);
    let mut txn = engine.begin();
    txn.insert(ITEMS, row(&mut rng, key)).unwrap();
    txn.commit().unwrap();
    engine.gc();
    let (after_rows, after_keys) = engine.conflict_table_len().unwrap();
    rows + keys + 2 - after_rows - after_keys
}

/// Phase 30a batch C review, finding 1 (decision row 110): a commit's prune is proportional to
/// its own size. A one-row commit after a backlog of 40 000 prunable entries prunes the batch
/// (1 024), not the backlog, under the commit mutex.
#[test]
fn a_single_row_commit_after_a_backlog_prunes_at_most_the_batch() {
    let engine = engine_with_a_prunable_backlog(20_000);
    assert_eq!(single_row_commit_prunes(&engine, 20_000), 1_024);
}

/// Decision row 110: the backlog drains over the commits that follow, a batch per commit.
#[test]
fn a_prunable_backlog_drains_over_following_commits() {
    let engine = engine_with_a_prunable_backlog(20_000);
    let mut commits = 0;
    while engine.conflict_table_len().unwrap() != (1, 1) {
        let pruned = single_row_commit_prunes(&engine, 20_000 + commits);
        assert!(pruned <= 1_024, "commit {commits} pruned {pruned}");
        commits += 1;
        assert!(commits <= 40, "40 000 entries drain in 40 commits");
    }
    assert_eq!(commits, 40);
}

/// Phase 30a item 9 (decision row 110): the budget counts the unique-index tuples a commit
/// records. With three unique indexes each insert records five entries (a row, a key, three
/// tuples), more than twice its two row-and-key entries, so a budget that left the tuples out
/// would fall behind; the table stays at one commit's entries.
#[test]
fn bulk_load_with_three_unique_indexes_keeps_conflict_table_bounded() {
    const PER_COMMIT: i64 = 1_000;
    let engine = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            durable: DurableConfig {
                segment_size: 1 << 22,
                phase_probe: None,
                ..DurableConfig::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    engine.create_table(items_table()).unwrap();
    let (category, value) = (ColumnId::new(1), ColumnId::new(2));
    for (name, columns) in [
        ("items_value", vec![value]),
        ("items_category", vec![category]),
        ("items_both", vec![category, value]),
    ] {
        engine
            .create_ordered_index_empty(name, ITEMS, columns, true)
            .unwrap();
    }
    for commit in 0..6 {
        let mut txn = engine.begin();
        for i in 0..PER_COMMIT {
            let key = commit * PER_COMMIT + i;
            let spec = RowSpec {
                category: Arc::from(format!("c{key}")),
                value: Some(f64::from(i32::try_from(key).unwrap())),
                payload: None,
            };
            txn.insert(ITEMS, spec.to_row(key)).unwrap();
        }
        txn.commit().unwrap();
        engine.gc();
        let (rows, keys) = engine.conflict_table_len().unwrap();
        let bound = 5 * usize::try_from(PER_COMMIT).unwrap();
        assert!(
            rows + keys <= bound,
            "commit {commit}: {rows} rows, {keys} keys"
        );
    }
}
