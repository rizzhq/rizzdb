//! Phase 25a item A6a: the table-columns scan over run format 2 through the engine (test plan
//! "Scan"): own writes over bulk slices, dropped and added slots as constants, and the scan's
//! memory bound with tiny groups (counting allocator, sampled between batches). Each result is compared with a reference
//! engine fed the same history, and with the Phase 15 merge (`with_merge_all_scan`).

#![allow(clippy::unwrap_used)]

use std::alloc::System;
use std::ops::Bound;
use std::sync::Arc;

use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Value, ValueRange};
use nexdb_log::{SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, TestHooks, capture_scan_stats};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn table(slots: usize) -> TableDefInput {
    TableDefInput {
        name: "t".to_owned(),
        columns: (0..slots)
            .map(|c| ColumnDef {
                name: format!("c{c}"),
                data_type: DataType::Int64,
                nullable: c > 0,
            })
            .collect(),
        primary_key: vec![ColumnId::ZERO],
    }
}

fn config(storage: RowStorage, lsm: LsmConfig) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        lsm,
        ..EngineConfig::default()
    }
}

/// A column engine (tiny groups) and a reference engine, one table each.
fn engines(slots: usize) -> (Engine, Engine, TableId) {
    engines_with(slots, TestHooks::default().work_batch)
}

/// [`engines`] with the column engine's `work_batch` (its scan chunks) set.
fn engines_with(slots: usize, work_batch: usize) -> (Engine, Engine, TableId) {
    let mut lsm = LsmConfig::tiny();
    lsm.group_entries = [16, 16];
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            test: TestHooks {
                work_batch,
                ..TestHooks::default()
            },
            ..config(RowStorage::Column, lsm)
        },
    )
    .unwrap();
    let r = Engine::create(
        Arc::new(SimVfs::new(2)),
        config(RowStorage::Reference, LsmConfig::default()),
    )
    .unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    r.create_table(table(slots)).unwrap();
    (e, r, t)
}

fn row(k: i64, slots: usize) -> Row {
    Row::new(
        (0..slots)
            .map(|c| Value::Int64(k * 10 + c as i64))
            .collect(),
    )
}

/// Inserts `keys` in one commit on each engine.
fn insert(engines: [&Engine; 2], t: TableId, keys: std::ops::Range<i64>, slots: usize) {
    for e in engines {
        let mut tx = e.begin();
        for k in keys.clone() {
            let _ = tx.insert(t, row(k, slots)).unwrap();
        }
        tx.commit().unwrap();
    }
}

/// R3-H1 and the overlay rule: a transaction's own writes (an update, a delete, an insert) over
/// a compacted table's bulk slices read as the reference's with the same writes.
#[test]
fn own_writes_over_bulk_slices() {
    // Review of A6a (4): small scan chunks too, so own writes fall inside, between and at the
    // ends of chunks.
    for work_batch in [1, 3, 17, TestHooks::default().work_batch] {
        own_writes_over_bulk_slices_at(work_batch);
    }
}

fn own_writes_over_bulk_slices_at(work_batch: usize) {
    let (e, r, t) = engines_with(3, work_batch);
    insert([&e, &r], t, 0..80, 3);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    let cols = [ColumnId::ZERO, ColumnId::new(2)];
    let filter = ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(102)),
        upper: Bound::Excluded(Value::Int64(700)),
    };
    let mut results = Vec::new();
    for engine in [&e, &r] {
        let mut tx = engine.begin();
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(170)]).unwrap().unwrap();
        tx.update(
            t,
            id,
            Row::new(vec![Value::Int64(170), Value::Null, Value::Int64(650)]),
        )
        .unwrap();
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(400)]).unwrap().unwrap();
        tx.delete(t, id).unwrap();
        let _ = tx.insert(t, row(500, 3)).unwrap();
        let all = tx.scan_table_columns(t, &cols, None).unwrap().rows();
        let some = tx
            .scan_table_columns(t, &cols, Some(&filter))
            .unwrap()
            .rows();
        results.push((all, some));
    }
    assert_eq!(results[0], results[1], "work_batch {work_batch}");
    let ((), s) = capture_scan_stats(|| {
        e.begin_read_only()
            .scan_table_columns(t, &cols, None)
            .unwrap();
    });
    assert_eq!(
        (s.rows_bulk, s.rows_merged),
        (80, 0),
        "bulk slices underneath"
    );
}

/// Phase 16 (exit 2): a filter on a slot a group does not hold (added later: its default) or
/// on a dropped slot (`Null`) is a constant for the group: an isolated group it excludes is
/// skipped without a chunk read, one it admits is bulk with the constant.
#[test]
fn dropped_and_added_slots_skip_as_constants() {
    let (e, r, t) = engines(2);
    insert([&e, &r], t, 0..48, 2);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    for engine in [&e, &r] {
        engine
            .add_column(
                t,
                ColumnDef {
                    name: "n".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                Value::Int64(-1),
            )
            .unwrap();
    }
    let cols = [ColumnId::ZERO, ColumnId::new(2)];
    let filter_on = |v: i64| ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(v)),
        upper: Bound::Included(Value::Int64(v)),
    };
    let read = |engine: &Engine, f: &ValueRange| {
        engine
            .begin_read_only()
            .scan_table_columns(t, &cols, Some(f))
            .unwrap()
            .rows()
    };
    // The default -1: every old row matches, as a constant (no chunk of slot 2 exists).
    let ((), s) =
        capture_scan_stats(|| assert_eq!(read(&e, &filter_on(-1)), read(&r, &filter_on(-1))));
    assert_eq!(s.rows_bulk, 48);
    assert_eq!(s.rows_emitted, 48);
    // Another value: every group excluded by the constant, skipped whole.
    let ((), s) = capture_scan_stats(|| assert!(read(&e, &filter_on(5)).is_empty()));
    assert_eq!(s.groups_skipped, s.groups_total);
    assert_eq!((s.chunks_read, s.rows_skipped), (0, 48));
    // A dropped slot reads NULL: a filter on it (here `c1 IS` any value) excludes every group.
    for engine in [&e, &r] {
        engine.drop_column(t, ColumnId::new(1)).unwrap();
    }
    let on_c1 = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
    };
    let rows = |engine: &Engine| {
        engine
            .begin_read_only()
            .scan_table_columns(t, &[ColumnId::ZERO], Some(&on_c1))
            .unwrap()
            .rows()
    };
    let ((), s) = capture_scan_stats(|| assert_eq!(rows(&e), rows(&r)));
    assert_eq!(
        (s.groups_skipped, s.chunks_read, s.rows_emitted),
        (s.groups_total, 0, 0)
    );
    // The oracle agrees.
    assert_eq!(
        nexdb_txn::testing::with_merge_all_scan(|| rows(&e)),
        rows(&r)
    );
}

/// R4-L9 (item A6a's case of `scan_memory_is_bounded`): 21 sources (a memtable and 20 level-0
/// runs, each holding every row: all merged, winners waiting in every source's group) of tiny
/// groups (deep `group_bytes` 4 KiB, 8 slots), scanned in chunks of 16: the scan holds one
/// group's needed chunks per source and one output chunk, within
/// `21 × (4 096 + 66) + 16 × 32 + 65 536` bytes.
#[test]
fn scan_memory_is_bounded_with_tiny_groups() {
    let slots = 8;
    let mut lsm = LsmConfig::tiny();
    lsm.l0_trigger = 1_000;
    lsm.l0_stop = 1_000;
    lsm.max_frozen = 1_000;
    let cfg = EngineConfig {
        test: TestHooks {
            work_batch: 16,
            ..TestHooks::default()
        },
        ..config(RowStorage::Column, lsm)
    };
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    // Round 0 inserts 60 rows; rounds 1–19 update them all (review of A6a, 3): every
    // level-0 run holds every row, so the scan merges across all 21 sources and its winners
    // wait in their groups.
    let mut ids = Vec::new();
    for round in 0..20 {
        let mut tx = e.begin();
        for k in 0..60 {
            if round == 0 {
                ids.push(tx.insert(t, row(k, slots)).unwrap());
            } else {
                let mut values = row(k, slots).values().to_vec();
                values[7] = Value::Int64(round);
                tx.update(t, ids[usize::try_from(k).unwrap()], Row::new(values))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        e.checkpoint_flushing().unwrap();
    }
    let mut tx = e.begin();
    tx.update(t, ids[7], row(7, slots)).unwrap();
    tx.commit().unwrap();
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 20);
    let cols = [ColumnId::ZERO, ColumnId::new(7)];
    let tx = e.begin_read_only();
    // The heap the stream holds between its batches (its sources' chunks and its state),
    // sampled after each batch is dropped.
    let region = Region::new(GLOBAL);
    let ((rows, peak), stats) = capture_scan_stats(|| {
        let mut stream = tx.table_columns(t, &cols, None).unwrap();
        let mut rows = 0;
        let mut peak = 0i64;
        for batch in stream.by_ref() {
            rows += batch.unwrap().len();
            let s = region.change();
            peak = peak.max(s.bytes_allocated as i64 - s.bytes_deallocated as i64);
        }
        (rows, peak)
    });
    assert_eq!(stats.rows_merged, 60, "every row merged across the sources");
    assert_eq!(rows, 60);
    let limit = 21 * (4_096 + 66) + 16 * 32 + 65_536;
    println!("tiny groups: scan held {peak} bytes at most, limit {limit}");
    assert!(peak <= limit, "scan peak {peak} above {limit}");
}
