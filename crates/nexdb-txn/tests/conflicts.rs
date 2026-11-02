//! Phase 8 exit criterion 4: commit validation through the recent-change table decides every
//! conflict exactly like P0's checks. Every engine commit runs the debug cross-check against
//! the reference authority's `changed_after` / `key_changed_after`; the model (P0 semantics,
//! first committer wins) decides every commit independently and the results must be equal.
//!
//! High-contention generator: a small key space, many long-lived transactions (stale
//! `read_ts`), GC between begin and commit, delete and reinsert of a key in one transaction,
//! key reuse after another transaction's delete, and reopening the engine mid-history.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use nexdb_core::{ConflictTarget, Error, Row, RowId, TableId, Value};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_model::history::{HistoryTarget, RowSpec, items_table};
use nexdb_model::{Model, ModelTxn, seed};
use nexdb_txn::{Engine, EngineConfig, Txn};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const ITEMS: TableId = TableId::ZERO;
const KEYS: i64 = 4;

fn config() -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
        },
        ..EngineConfig::default()
    }
}

fn row(rng: &mut ChaCha8Rng, key: i64) -> Row {
    RowSpec {
        category: Arc::from(["a", "b"][rng.random_range(0..2)]),
        value: Some(f64::from(rng.random_range(0..100))),
        payload: None,
    }
    .to_row(key)
}

/// Model `RowId` → engine `RowId`. After a reopen the engine allocates sequences from the
/// durable state, while the model also skipped the sequences of aborted inserts, so new rows
/// may get different ids; rows are matched by the insert that created them.
#[derive(Default)]
struct Ids(std::collections::HashMap<RowId, RowId>);

impl Ids {
    fn map(&self, id: RowId) -> RowId {
        self.0.get(&id).copied().unwrap_or(id)
    }
}

#[derive(Default)]
struct Counts {
    commits: usize,
    row_conflicts: usize,
    key_conflicts: usize,
    reinserts: usize,
    reopens: usize,
}

/// An insert of `key` on both; maps the new ids.
fn insert<'e>(
    rng: &mut ChaCha8Rng,
    model: &mut Model,
    m: &mut ModelTxn,
    engine: &mut common::EngineTarget<'e>,
    e: &mut Txn<'e>,
    ids: &mut Ids,
    key: i64,
) {
    let row = row(rng, key);
    let a = model.insert(m, ITEMS, row.clone());
    let b = engine.insert(e, ITEMS, row);
    match (a, b) {
        (Ok(a), Ok(b)) => {
            ids.0.insert(a, b);
        }
        (a, b) => assert_eq!(a, b, "insert"),
    }
}

/// One write op, run on the model and the engine with the same outcome.
fn write_op<'e>(
    rng: &mut ChaCha8Rng,
    model: &mut Model,
    m: &mut ModelTxn,
    engine: &mut common::EngineTarget<'e>,
    e: &mut Txn<'e>,
    ids: &mut Ids,
    counts: &mut Counts,
) {
    let key = rng.random_range(0..KEYS);
    let k = Value::Int64(key);
    let found = model.get_by_pk(m, ITEMS, &k).unwrap();
    assert_eq!(
        found.clone().map(|(id, r)| (ids.map(id), r)),
        engine.get_by_pk(e, ITEMS, &k).unwrap(),
        "get_by_pk"
    );
    match (rng.random_range(0..4), found.map(|(id, _)| id)) {
        (0, _) | (_, None) => insert(rng, model, m, engine, e, ids, key),
        (1, Some(id)) => {
            let row = row(rng, key);
            assert_eq!(
                model.update(m, ITEMS, id, row.clone()),
                engine.update(e, ITEMS, ids.map(id), row),
                "update"
            );
        }
        (2, Some(id)) => {
            assert_eq!(
                model.delete(m, ITEMS, id),
                engine.delete(e, ITEMS, ids.map(id)),
                "delete"
            );
        }
        (_, Some(id)) => {
            // Delete and reinsert the key in one transaction.
            assert_eq!(
                model.delete(m, ITEMS, id),
                engine.delete(e, ITEMS, ids.map(id)),
                "delete"
            );
            insert(rng, model, m, engine, e, ids, key);
            counts.reinserts += 1;
        }
    }
}

fn run(seed: u64, counts: &mut Counts) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut vfs = SimVfs::new(seed);
    let mut model = Model::new();
    let mut ids = Ids::default();
    model.create_table(items_table()).unwrap();
    let epochs = rng.random_range(1..=3);
    for epoch in 0..epochs {
        let engine = if epoch == 0 {
            let engine = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
            engine.create_table(items_table()).unwrap();
            engine
        } else {
            counts.reopens += 1;
            vfs = vfs.crash(rng.random());
            Engine::open(Arc::new(vfs.clone()), config()).unwrap()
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
                            target: ConflictTarget::Row(ids.map(id)),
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
                    write_op(&mut rng, &mut model, m, &mut target, e, &mut ids, counts);
                }
            }
        }
        // Reopen mid-history: open transactions are lost (aborted).
        for (m, e) in open {
            model.abort(m);
            target.abort(e);
        }
    }
}

#[test]
fn conflict_table_decides_like_p0_under_contention() {
    let mut counts = Counts::default();
    seed::for_each_seed(500, |s| run(s, &mut counts));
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
