use super::*;
use crate::{Engine, EngineConfig, ReadTxn};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnDef, ColumnId, DataType, TableDefInput};
use rizzdb_index::testing::quiet_injected_panics;
use rizzdb_log::SimVfs;
use std::sync::atomic::Ordering::Relaxed as StdRelaxed;

const T: TableId = TableId::ZERO;
const I: IndexId = IndexId::ZERO;

fn engine_with(config: EngineConfig) -> Engine {
    let e = Engine::create(std::sync::Arc::new(SimVfs::new(1)), config).unwrap();
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    e.create_index("i", T, ColumnId::new(1)).unwrap();
    e
}

fn engine(work_batch: usize) -> Engine {
    engine_with(EngineConfig {
        stream_capacity: 8,
        test: crate::TestHooks {
            work_batch,
            ..crate::TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    })
}

fn attach(e: &Engine) {
    while e.maintain() != crate::Step::Idle {}
    assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
}

fn shared(e: &Engine) -> Arc<IndexShared> {
    e.index_state(I).unwrap()
}

/// Runs `f` on the attached writer, under the commit section (no authority read in `f`).
fn with_writer<R>(e: &Engine, f: impl FnOnce(&mut IndexWriter) -> R) -> R {
    let mut guard = e.commit_section().unwrap();
    let writer = guard
        .sync
        .get_mut(RepId::Index(I))
        .unwrap()
        .index_writer()
        .unwrap();
    f(writer)
}

/// Superset invariant and exactness of clean rows at `ts`,
/// from one published root, checked against the authority; whether the index covered `ts`.
fn check_superset(e: &Engine, ts: Timestamp) -> bool {
    let Ok(root) = shared(e).rep.covered(&e.locks, ts) else {
        return false;
    };
    let committed: BTreeMap<_, _> = crate::table::read_all(
        &*e.table(T).unwrap().reader,
        ts,
        rizzdb_base::locks::WORK_BOUND,
    )
    .unwrap()
    .into_iter()
    .collect();
    // Check by code (band) at every position of the index.
    let shared = shared(e);
    for p in 0..shared.positions.len() {
        for (id, row) in &committed {
            let value = &*shared.test_row_code(p, row);
            assert!(
                root.position(p)
                    .bitmaps
                    .get(value)
                    .is_some_and(|b| b.contains(id.sequence)),
                "{id:?} = {value:?} missing at {ts}"
            );
        }
        for (value, bits) in root.position(p).bitmaps.iter() {
            assert!(!bits.is_empty(), "an empty bitmap stays in the map");
            for seq in bits.iter().filter(|s| !root.position(p).dirty.contains(*s)) {
                let row = committed.get(&RowId::new(seq));
                assert!(
                    row.is_some_and(|r| *shared.test_row_code(p, r) == *value),
                    "clean row {seq} has a bit for {value:?} at {ts} but is {row:?}"
                );
            }
        }
        let by_ts: Vec<u64> = root
            .position(p)
            .dirty_by_ts
            .iter()
            .map(|((_, s), ())| *s)
            .collect();
        let mut sorted = by_ts.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            root.position(p).dirty.iter().collect::<Vec<_>>(),
            "D and its order"
        );
    }
    true
}

/// The writer's private state agrees with the authority at `visible_ts` and with its root:
/// `latest` holds every row's latest value, D = `dirty_since` = `dirty_values`, a dirty
/// row's bits are exactly its codes, which include its latest value, and a clean row's
/// bits are exactly its latest value.
fn check_writer(e: &Engine) {
    let ts = e.visible_ts();
    let all = crate::table::read_all(
        &*e.table(T).unwrap().reader,
        ts,
        rizzdb_base::locks::WORK_BOUND,
    )
    .unwrap();
    let positions = shared(e).positions.len();
    for p in 0..positions {
        let rows: BTreeMap<u64, Value> = all
            .iter()
            .map(|(id, row)| (id.sequence, shared(e).test_row_code(p, row).into_owned()))
            .collect();
        with_writer(e, |w| {
            let max = rows.keys().max().copied().unwrap_or(0) + 64;
            for seq in 0..max {
                assert_eq!(
                    w.positions()[p]
                        .latest()
                        .get(seq)
                        .map(|c| w.positions()[p].codes().value(c).clone()),
                    rows.get(&seq).cloned(),
                    "latest of {seq}"
                );
            }
            assert_eq!(w.positions()[p].latest().rows(), rows.len() as u64);
            assert_eq!(w.root().rows, rows.len() as u64);
            let dirty: Vec<u64> = w.positions()[p].dirty_since().keys().copied().collect();
            assert_eq!(
                dirty,
                w.positions()[p]
                    .dirty_values()
                    .keys()
                    .copied()
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                dirty,
                w.root().positions[p].dirty.iter().collect::<Vec<_>>()
            );
            let by_ts: BTreeSet<(Timestamp, u64)> = w.positions()[p]
                .dirty_since()
                .iter()
                .map(|(s, t)| (*t, *s))
                .collect();
            assert_eq!(
                by_ts,
                w.root().positions[p]
                    .dirty_by_ts
                    .iter()
                    .map(|(k, ())| *k)
                    .collect()
            );
            // A dirty row's bits are exactly its dirty codes (which include
            // its latest value), a clean row's exactly its latest value.
            w.check_rules_at(p, max);
        });
    }
}

fn put(e: &EngineInner, key: i64, cat: i64) -> Timestamp {
    let mut tx = e.begin();
    match tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
        Some((rid, _)) => tx
            .update(T, rid, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
            .unwrap(),
        None => {
            tx.insert(T, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                .unwrap();
        }
    }
    tx.commit().unwrap().unwrap()
}

fn delete(e: &EngineInner, key: i64) {
    let mut tx = e.begin();
    if let Some((rid, _)) = tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
        tx.delete(T, rid).unwrap();
        tx.commit().unwrap();
    }
}

/// The keep-sets of `seqs` at position 0 of `shared` at `horizon`, as the prune pass reads
/// them (`Gc::retained_values`, at most `max` versions walked) and maps them (`keeps_of`).
fn retained_keeps(
    e: &Engine,
    shared: &IndexShared,
    horizon: Timestamp,
    seqs: &[u64],
    max: usize,
) -> Keeps {
    let ids: Vec<RowId> = seqs.iter().map(|seq| RowId::new(*seq)).collect();
    let position = &shared.positions[0];
    let retained = e
        .table(T)
        .unwrap()
        .gc
        .retained_values(horizon, position.column, &shared.defaults[0], &ids, max)
        .unwrap();
    keeps_of(retained, position)
}

/// Prunes the authority completely at `horizon`, then runs one index prune pass, calling
/// `after` after every install.
fn prune_pass(e: &Engine, horizon: Timestamp, mut after: impl FnMut()) {
    for t in e.tables() {
        while t.gc.prune(horizon, 2).more {}
    }
    e.prune_index(&shared(e), horizon, &mut after);
}

fn put3(e: &EngineInner, k: i64, cat: i64, w: i64) {
    let mut tx = e.begin();
    let row = Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)]);
    match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
        Some((rid, _)) => tx.update(T, rid, row).unwrap(),
        None => {
            tx.insert(T, row).unwrap();
        }
    }
    tx.commit().unwrap();
}

mod banded_and_install;
mod faults_and_freshness;
mod histories;
mod prune;
