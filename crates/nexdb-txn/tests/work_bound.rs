//! The lock-hold invariant in CI (ADR 0019; Phase 10 spec, exit criterion 9): over a workload
//! that exercises every bounded operation on a table larger than 3 N rows, no hold outside
//! the commit section reports more than N = 1 024 work items, for every lock class but
//! `Commit`. Deterministic, no executor.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, KeyRange, Row, RowId, TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, EngineConfig, LockClass, LockStatsSnapshot, Step};

const N: usize = nexdb_txn::locks::WORK_BOUND;
const ROWS: i64 = 3 * N as i64 + 17;
const T: TableId = TableId::ZERO;

fn items() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: "items".to_owned(),
        columns: vec![col("k"), col("cat"), col("v")],
        primary_key: ColumnId::ZERO,
    }
}

fn row(k: i64, round: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64((k + round) % 5),
        Value::Int64(round),
    ])
}

fn maintain(e: &Engine) {
    while e.maintain() == Step::Progress {}
}

/// Every read path at the transaction's snapshot.
fn read_everything(tx: &nexdb_txn::Txn<'_>) {
    let p = nexdb_core::ProjectionId::ZERO;
    let i = nexdb_core::IndexId::ZERO;
    assert!(!tx.scan(T).unwrap().is_empty());
    let all = KeyRange {
        lower: std::ops::Bound::Unbounded,
        upper: std::ops::Bound::Unbounded,
    };
    tx.scan_range(T, &all).unwrap();
    tx.get_by_pk(T, &Value::Int64(5)).unwrap();
    tx.scan_projection(p, None).unwrap();
    tx.scan_projected(p, None).unwrap();
    tx.index_lookup(i, &Value::Int64(1)).unwrap();
    tx.facet_counts(i).unwrap();
}

/// The workload of the spec's CI assertion; returns the lock statistics.
fn workload(work_batch: usize) -> BTreeMap<LockClass, LockStatsSnapshot> {
    let vfs = SimVfs::new(9);
    let config = EngineConfig {
        lock_stats: true,
        work_batch,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    let validator = ShadowValidator::attach(&e).unwrap();
    e.create_table(items()).unwrap();
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..ROWS)
        .map(|k| tx.insert(T, row(k, 0)).unwrap())
        .collect();
    tx.commit().unwrap();
    e.create_projection(
        "p",
        T,
        vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
    )
    .unwrap();
    e.create_index("i", T, ColumnId::new(1)).unwrap();
    maintain(&e); // builds (chunked reads at a pin)
    let old = e.begin_read_only();
    // Two update rounds over every row (one row per commit for the second, so the
    // projection and index pumps see many records), and deletes of a third.
    let mut tx = e.begin();
    for (k, id) in ids.iter().enumerate() {
        tx.update(T, *id, row(k as i64, 1)).unwrap();
    }
    tx.commit().unwrap();
    for (k, id) in ids.iter().enumerate() {
        let mut tx = e.begin();
        tx.update(T, *id, row(k as i64, 2)).unwrap();
        tx.commit().unwrap();
    }
    let middle = e.begin_read_only();
    let mut tx = e.begin();
    for id in ids.iter().step_by(3) {
        tx.delete(T, *id).unwrap();
    }
    tx.commit().unwrap();
    maintain(&e); // pumps
    // Read-only and read-write reads on every path, at old and new snapshots.
    read_everything(&middle);
    read_everything(&e.begin_read_only());
    read_everything(&e.begin());
    // GC with pins held, then released: multi-batch passes of authority, delta and index.
    e.gc();
    drop(old);
    e.gc();
    read_everything(&middle);
    drop(middle);
    e.gc();
    // Compaction (two maintenance steps), more GC.
    e.compact(nexdb_core::ProjectionId::ZERO);
    maintain(&e);
    e.gc();
    read_everything(&e.begin_read_only());
    e.checkpoint().unwrap();
    drop(validator);
    let mut stats: BTreeMap<LockClass, LockStatsSnapshot> = e.lock_stats().into_iter().collect();
    drop(e);
    // Reopen and a second checkpoint.
    let e = Engine::open(Arc::new(vfs), config).unwrap();
    maintain(&e);
    read_everything(&e.begin_read_only());
    let mut tx = e.begin();
    tx.update(T, ids[1], row(1, 3)).unwrap();
    tx.commit().unwrap();
    e.checkpoint().unwrap();
    for (class, s) in e.lock_stats() {
        let entry = stats.entry(class).or_default();
        entry.max_work = entry.max_work.max(s.max_work);
        entry.count += s.count;
    }
    stats
}

/// Exit criterion 9 (ADR 0019): at most N items per hold for every class but `Commit`; the
/// authority's batches were full (the test exercises the bound).
#[test]
fn every_hold_outside_the_commit_section_is_bounded() {
    let stats = workload(N);
    for (class, s) in &stats {
        eprintln!(
            "{class:?}: holds {}, max work {}, max exempt {}",
            s.count, s.max_work, s.max_exempt_work
        );
        if *class != LockClass::Commit {
            assert!(
                s.max_work <= N as u64,
                "{class:?}: {} items in one hold",
                s.max_work
            );
        }
    }
    // Non-vacuity: the bounded operations of these classes ran with full batches (review of
    // items 6b–10, finding 6). `Store` and `Registry` report 0 here: store holds are map
    // lookups and report no items, and registry work comes only from exclusions and
    // revocations, which this workload does not trigger (the registry unit tests bound them
    // with 3 000 pins).
    for class in [
        LockClass::Authority,
        LockClass::Projection,
        LockClass::Index,
        LockClass::Subscription,
    ] {
        assert!(
            stats[&class].max_work >= N as u64,
            "{class:?}: full batches expected, max work {}",
            stats[&class].max_work
        );
    }
}

/// With `work_batch = 7` every bounded operation of the authority, the projection and the
/// index uses batches of at most 7 items.
#[test]
fn a_lower_work_batch_bounds_every_batch() {
    let stats = workload(7);
    for class in [
        LockClass::Authority,
        LockClass::Projection,
        LockClass::Index,
    ] {
        assert!(
            stats[&class].max_work <= 7,
            "{class:?}: {} items in one hold",
            stats[&class].max_work
        );
    }
}
