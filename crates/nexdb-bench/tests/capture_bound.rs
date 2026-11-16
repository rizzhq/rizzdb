//! Phase 14 exit criterion 8 (code review of item 5a, L1): the checkpoint capture's work in the
//! commit section does not depend on the data. The counting global allocator (`stats_alloc`,
//! as `nexdb-memory`) counts the allocations made while the capture holds the commit section
//! (`EngineInner::set_capture_probe`; single-threaded, no executor): the same for 20 rows as
//! for a segment of 20 000 rows with a delta of 20 000 entries and an index with a large D,
//! so the capture does no row work and copies no row structure (its root clones are `Arc`
//! clones). A capture that keeps or raises takes no root at all (L2): it allocates less than
//! one that writes.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::alloc::System;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, ProjectionId, Row, TableDefInput, TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_log::manifest::{DerivedEntry, RepKey};
use nexdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage};
use stats_alloc::{INSTRUMENTED_SYSTEM, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Allocations and allocated bytes at the probe's `true` call, then their growth until its
/// `false` call. The engine has no executor and the test one thread, so every allocation
/// counted is the capture's.
static AT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn probe(on: bool) {
    let s = GLOBAL.stats();
    let now = [s.allocations as u64, s.bytes_allocated as u64];
    for (at, now) in AT.iter().zip(now) {
        if on {
            at.store(now, Ordering::Relaxed);
        } else {
            at.store(now - at.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

const WAIT: Duration = Duration::from_secs(10);
const P: ProjectionId = ProjectionId::ZERO;
const I: IndexId = IndexId::ZERO;

fn table(name: &str) -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: name.to_owned(),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// Upserts keys `keys` of `t` with value `v`, 500 rows per commit.
fn put(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>, v: i64) {
    let keys: Vec<i64> = keys.collect();
    for part in keys.chunks(500) {
        let mut tx = e.begin();
        for &k in part {
            let row = Row::new(vec![Value::Int64(k), Value::Int64(v + k % 5)]);
            match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                Some((id, _)) => tx.update(t, id, row).unwrap(),
                None => {
                    tx.insert(t, row).unwrap();
                }
            }
        }
        tx.commit().unwrap();
    }
}

/// Allocations and bytes inside the capture's commit section.
fn capture_allocs(e: &EngineInner, flushing: bool) -> (u64, u64) {
    e.set_capture_probe(Some(Arc::new(probe)));
    if flushing {
        e.checkpoint_flushing().unwrap();
    } else {
        e.checkpoint().unwrap();
    }
    e.set_capture_probe(None);
    (AT[0].load(Ordering::Relaxed), AT[1].load(Ordering::Relaxed))
}

fn entries(e: &EngineInner) -> [DerivedEntry; 2] {
    let m = e.current_manifest();
    [RepKey::Projection(P), RepKey::Index(I)].map(|k| *m.derived[&k].persisted().unwrap())
}

#[test]
fn the_capture_allocates_the_same_for_twenty_rows_and_twenty_thousand() {
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            row_storage: RowStorage::Reference,
            lsm: LsmConfig {
                checkpoint_wal_bytes: 1 << 40, // only flushing checkpoints write
                ..LsmConfig::default()
            },
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..20, 0);
    put(&e, u, 0..3, 0);
    e.create_projection("p", t, vec![ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_coverage(P, e.visible_ts(), WAIT));
    assert!(e.wait_for_index(I, e.visible_ts(), WAIT));
    e.checkpoint().unwrap(); // both written: their entries exist from here on

    // Small: both changed and written by a flushing checkpoint.
    put(&e, t, 0..1, 1);
    let small = capture_allocs(&e, true);
    let c = e.visible_ts();
    assert!(
        entries(&e).iter().all(|d| d.replay_from == c),
        "both written"
    );

    // Kept: changed, far below the threshold; no root taken.
    put(&e, t, 1..2, 1);
    let kept = capture_allocs(&e, false);
    assert!(entries(&e).iter().all(|d| d.replay_from == c), "both kept");

    // Large: a segment of 20 000 rows (a compaction folds them in), a delta of 20 000 more
    // entries (no compaction runs without maintenance), and a D of every updated row under a
    // held snapshot.
    put(&e, t, 0..20_000, 2);
    let compactions = || e.projection_stats().compactions.load(Ordering::Relaxed);
    let before = compactions();
    e.compact(P);
    while compactions() == before {
        e.maintain();
    }
    let snapshot = e.begin_read_only();
    put(&e, t, 0..20_000, 3);
    let large = capture_allocs(&e, true);
    drop(snapshot);
    let c = e.visible_ts();
    assert!(
        entries(&e).iter().all(|d| d.replay_from == c),
        "both written"
    );
    assert!(
        e.projection_delta_len(P).unwrap_or(0) >= 20_000,
        "a large delta: {:?}",
        e.projection_delta_len(P)
    );
    eprintln!(
        "capture allocations (count, bytes): small {small:?}, kept {kept:?}, large {large:?}"
    );
    assert_eq!(
        large, small,
        "the capture's allocations do not depend on the data"
    );
    assert!(
        kept.0 + 2 <= small.0,
        "a keep takes no roots: {kept:?} against {small:?}"
    );
}
