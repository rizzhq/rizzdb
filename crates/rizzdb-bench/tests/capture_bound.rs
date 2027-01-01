//! Bounded checkpoint capture work: the checkpoint capture's work in the commit section does not
//! depend on the data. The counting global allocator (`CountingAlloc`, as `rizzdb-memory`) counts
//! the allocations made while the capture holds the commit section
//! (`EngineInner::set_capture_probe`; single-threaded, no executor): the same for 20 rows as for
//! 20 000 rows with two indexes, one with a large D, so the capture does no row work and copies
//! no row structure (its root clones are `Arc` clones). Per ADR-0035, the second representation
//! is an index on `k` (its segment and delta). A capture that keeps or raises takes no root at
//! all: it allocates less than one that writes.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::alloc::System;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, CountingAlloc, DataType, IndexId, QueryAllocScope, QueryAllocStats, Row,
    TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage};

#[global_allocator]
static GLOBAL: CountingAlloc<System> = CountingAlloc::new();

/// Allocations and allocated bytes at the probe's `true` call, then their growth until its
/// `false` call. The engine has no executor and the test one thread, so every allocation
/// counted is the capture's.
static AT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn make_probe(stats: Arc<QueryAllocStats>) -> impl Fn(bool) + Send + Sync + 'static {
    move |on: bool| {
        QueryAllocScope::flush_current();
        let snap = stats.snapshot();
        let now = [snap.alloc_count, snap.alloc_bytes];
        for (at, now) in AT.iter().zip(now) {
            if on {
                at.store(now, Ordering::Relaxed);
            } else {
                at.store(now - at.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
    }
}

const WAIT: Duration = Duration::from_secs(10);

fn table(name: &str) -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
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
    let stats = QueryAllocStats::new();
    let _scope = QueryAllocScope::enter(Arc::clone(&stats));
    e.set_capture_probe(Some(Arc::new(make_probe(stats))));
    if flushing {
        e.checkpoint_flushing().unwrap();
    } else {
        e.checkpoint().unwrap();
    }
    e.set_capture_probe(None);
    (AT[0].load(Ordering::Relaxed), AT[1].load(Ordering::Relaxed))
}

fn replay_froms(e: &EngineInner, ids: [IndexId; 2]) -> [Timestamp; 2] {
    let m = e.current_manifest();
    ids.map(|id| m.index_segments[&id].replay_from)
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
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..20, 0);
    put(&e, u, 0..3, 0);
    let (p, _) = e.create_index("p", t, ColumnId::ZERO).unwrap();
    let (i, _) = e.create_index("i", t, ColumnId::new(1)).unwrap();
    let ids = [p, i];
    assert!(e.wait_for_index(p, e.visible_ts(), WAIT));
    assert!(e.wait_for_index(i, e.visible_ts(), WAIT));
    e.checkpoint().unwrap(); // both written: their entries exist from here on

    // Small: both changed and written by a flushing checkpoint.
    put(&e, t, 0..1, 1);
    let small = capture_allocs(&e, true);
    let c = e.visible_ts();
    assert!(
        replay_froms(&e, ids).iter().all(|&rf| rf == c),
        "both written"
    );

    // Raised: unrelated table `u` changed; neither index has an active delta to freeze.
    put(&e, u, 0..1, 1);
    let raised = capture_allocs(&e, false);
    let c_raised = e.visible_ts();
    assert!(
        replay_froms(&e, ids).iter().all(|&rf| rf == c_raised),
        "both raised without freezing a delta"
    );

    // Large: 20 000 rows (20 000 keys in `p`), and a D of every updated row under a held
    // snapshot.
    put(&e, t, 0..20_000, 2);
    while e.maintain() == rizzdb_txn::Step::Progress {}
    let snapshot = e.begin_read_only();
    put(&e, t, 0..20_000, 3);
    let large = capture_allocs(&e, true);
    drop(snapshot);
    let c = e.visible_ts();
    assert!(
        replay_froms(&e, ids).iter().all(|&rf| rf == c),
        "both written"
    );
    assert!(
        e.index_dirty_len(i).unwrap_or(0) >= 10_000,
        "a large D: {:?}",
        e.index_dirty_len(i)
    );
    eprintln!(
        "capture allocations (count, bytes): small {small:?}, raised {raised:?}, large {large:?}"
    );
    // Bounded segment-list metadata (`deltas.len() <= MAX_DELTA_SEGMENTS` + frozen list) can add
    // at most a handful of small pointer-slice allocations; row count (20 vs 20,000) and dirty
    // set size must not scale capture allocations.
    assert!(
        large.0 <= small.0 + 8 && large.1 <= small.1 + 1024,
        "the capture's allocations do not depend on the data: large {large:?} against small {small:?}"
    );
    assert!(
        raised.0 + 2 <= small.0,
        "a raise takes no active delta: {raised:?} against {small:?}"
    );
}
