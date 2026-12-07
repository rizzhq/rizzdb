//! Phase 15 work item 2a: column-primary tables through the engine (storage selection, exit
//! criterion 9): `RowStorage::Column` and `column_primary_tables` create `TableStorage::Column`
//! tables whose row runs are column-format; the catalog persists the storage (tag 3), so a
//! reopen under any LSM configuration keeps it; a reference engine refuses column tables;
//! databases mix the three storages.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, TableStorage, Value,
};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, TestHooks};

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        lsm: LsmConfig::tiny(),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn put(e: &Engine, t: TableId, keys: std::ops::Range<i64>, v: &str) {
    let mut tx = e.begin();
    for k in keys {
        let row = Row::new(vec![Value::Int64(k), Value::text(v)]);
        match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            Some((id, _)) => tx.update(t, id, row).unwrap(),
            None => drop(tx.insert(t, row).unwrap()),
        }
    }
    tx.commit().unwrap();
}

fn storage_of(e: &Engine, t: TableId) -> TableStorage {
    e.begin().table_def(t).unwrap().storage
}

/// The format byte (header byte 17) of every run file in the directory: 2 for a column-format
/// row run (run format 2, Phase 25a), 0 for entries runs.
fn run_formats(vfs: &SimVfs) -> Vec<u8> {
    vfs.list()
        .unwrap()
        .iter()
        .filter(|n| n.ends_with(".run"))
        .map(|n| vfs.open(n).unwrap().read_all().unwrap()[17])
        .collect()
}

fn rows(e: &Engine, t: TableId) -> Vec<(i64, Value)> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values() {
            [Value::Int64(k), v] => (*k, v.clone()),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn row_storage_column_writes_column_runs_and_reopens() {
    let vfs = SimVfs::new(1);
    let e = Engine::create(shared(&vfs), config(RowStorage::Column)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    assert_eq!(storage_of(&e, t), TableStorage::Column);
    for round in 0..6 {
        put(&e, t, 0..200, &format!("r{round}"));
        put(&e, t, 1_000 + round * 10..1_010 + round * 10, "new");
    }
    e.maintain_storage();
    e.checkpoint().unwrap();
    let formats = run_formats(&vfs);
    assert!(
        formats.contains(&2),
        "a column-format (format 2) row run: {formats:?}"
    );
    assert!(
        formats.contains(&3),
        "the key tree's compressed entries runs (format 3): {formats:?}"
    );
    let before = rows(&e, t);
    drop(e);
    // The catalog keeps the storage: a reopen under the default `Lsm` keeps the table
    // column-primary and reads its column runs.
    let e = Engine::open(shared(&vfs), config(RowStorage::Lsm)).unwrap();
    assert_eq!(storage_of(&e, t), TableStorage::Column);
    assert_eq!(rows(&e, t), before);
    // A reference engine refuses it, like an LSM table.
    drop(e);
    let r = Engine::open(shared(&vfs), config(RowStorage::Reference));
    assert!(matches!(r, Err(Error::Unsupported { .. })), "{:?}", r.err());
}

#[test]
fn column_primary_tables_mix_with_lsm_and_reference_tables() {
    let vfs = SimVfs::new(2);
    let cfg = EngineConfig {
        column_primary_tables: vec!["col".to_owned()],
        test: TestHooks {
            columnar_tables: vec!["test_authority".to_owned()],
            ..config(RowStorage::Lsm).test
        },
        ..config(RowStorage::Lsm)
    };
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (c, _) = e.create_table(table("col")).unwrap();
    let (l, _) = e.create_table(table("lsm")).unwrap();
    let (r, _) = e.create_table(table("test_authority")).unwrap();
    assert_eq!(storage_of(&e, c), TableStorage::Column);
    assert_eq!(storage_of(&e, l), TableStorage::Lsm);
    assert_eq!(storage_of(&e, r), TableStorage::Reference);
    for t in [c, l] {
        put(&e, t, 0..300, "a");
        put(&e, t, 100..200, "b");
    }
    put(&e, r, 0..50, "x");
    e.maintain_storage();
    e.checkpoint().unwrap();
    let expected: Vec<_> = [c, l, r].iter().map(|t| rows(&e, *t)).collect();
    assert_eq!(
        expected[0], expected[1],
        "column and LSM tables hold the same rows"
    );
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    for (t, want) in [c, l, r].iter().zip(&expected) {
        assert_eq!(&rows(&e, *t), want);
    }
}

#[test]
fn a_reference_engine_refuses_column_primary_tables() {
    let vfs = SimVfs::new(3);
    let cfg = EngineConfig {
        column_primary_tables: vec!["col".to_owned()],
        ..config(RowStorage::Reference)
    };
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let r = e.create_table(table("col"));
    assert!(matches!(r, Err(Error::Unsupported { .. })), "{r:?}");
    let (t, _) = e.create_table(table("other")).unwrap();
    assert_eq!(storage_of(&e, t), TableStorage::Reference);
}

/// Phase 15 item 3b: `scan_table_columns` with the write-set overlay equals the projection and
/// filter of `scan` on every storage: own updates moving a row into and out of the filter's
/// range, an own delete, an own insert, an update of a key flushed to a run.
#[test]
fn scan_table_columns_overlays_own_writes_on_every_storage() {
    use std::ops::Bound;
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(4);
        let e = Engine::create(shared(&vfs), config(storage)).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        for k in 0..40 {
            put(&e, t, k..k + 1, if k % 2 == 0 { "a" } else { "m" });
        }
        e.maintain_storage();
        let filter = rizzdb_core::ValueRange {
            column: ColumnId::new(1),
            lower: Bound::Included(Value::text("k")),
            upper: Bound::Unbounded,
        };
        let mut tx = e.begin();
        let row = |k: i64, v: &str| Row::new(vec![Value::Int64(k), Value::text(v)]);
        let id = |tx: &rizzdb_txn::Txn<'_>, k: i64| {
            tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap().0
        };
        let (into, out_of, gone) = (id(&tx, 2), id(&tx, 3), id(&tx, 5));
        tx.update(t, into, row(2, "z")).unwrap(); // into the range
        tx.update(t, out_of, row(3, "b")).unwrap(); // out of it
        tx.delete(t, gone).unwrap();
        tx.insert(t, row(100, "q")).unwrap();
        tx.insert(t, row(101, "c")).unwrap();
        for (columns, filter) in [
            (vec![ColumnId::ZERO, ColumnId::new(1)], Some(&filter)),
            (vec![ColumnId::new(1)], None),
            (vec![], Some(&filter)),
        ] {
            let got = tx
                .scan_table_columns(t, &columns, filter.map_or(&[][..], std::slice::from_ref))
                .unwrap();
            let want: Vec<(rizzdb_core::RowId, Vec<Value>)> = tx
                .scan(t)
                .unwrap()
                .into_iter()
                .filter(|(_, r)| filter.is_none_or(|f| f.matches(&r.values()[1])))
                .map(|(i, r)| {
                    (
                        i,
                        columns
                            .iter()
                            .map(|c| r.values()[c.index()].clone())
                            .collect(),
                    )
                })
                .collect();
            assert_eq!(got.rows(), want, "{storage:?} {columns:?} {filter:?}");
        }
        tx.commit().unwrap();
    }
}

/// Phase 22 item 5a (ADR-0026): `Decimal`, `Date` and `Timestamp` columns and a `Date` primary
/// key through every storage: rows inserted, updated and deleted, flushed to runs
/// (column-format for the column-primary table) and checkpointed, then reread after a reopen;
/// `get_by_pk` and a key range on the `Date` key; `scan_table_columns` with a `Date` filter
/// (zone maps on the column runs) equals the filtered row scan.
#[test]
fn new_types_through_every_storage() {
    use std::ops::Bound;
    let def = TableDefInput {
        name: "lines".to_owned(),
        columns: vec![
            ColumnDef {
                name: "day".to_owned(),
                data_type: DataType::Date,
                nullable: false,
            },
            ColumnDef {
                name: "price".to_owned(),
                data_type: DataType::decimal(12, 2).unwrap(),
                nullable: false,
            },
            ColumnDef {
                name: "at".to_owned(),
                data_type: DataType::Timestamp,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    };
    let day = |k: i32| Value::date_days(k - 100).unwrap();
    let row = |k: i32, cents: i64| {
        Row::new(vec![
            day(k),
            Value::decimal(cents, 2).unwrap(),
            if k % 5 == 0 {
                Value::Null
            } else {
                Value::timestamp_micros(i64::from(k) * 86_400_000_000 + 1).unwrap()
            },
        ])
    };
    let mut want: Vec<Row> = (0..200)
        .map(|k| row(k, i64::from(k) * 125 - 5_000))
        .collect();
    want[10] = row(10, 999_999_999_999);
    want.remove(11);
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(5);
        let e = Engine::create(shared(&vfs), config(storage)).unwrap();
        let (t, _) = e.create_table(def.clone()).unwrap();
        for chunk in 0..4 {
            let mut tx = e.begin();
            for k in chunk * 50..chunk * 50 + 50 {
                tx.insert(t, row(k, i64::from(k) * 125 - 5_000)).unwrap();
            }
            tx.commit().unwrap();
            e.maintain_storage();
        }
        let mut tx = e.begin();
        let (id, _) = tx
            .get_by_pk(t, std::slice::from_ref(&day(10)))
            .unwrap()
            .unwrap();
        tx.update(t, id, want[10].clone()).unwrap();
        let (id, _) = tx
            .get_by_pk(t, std::slice::from_ref(&day(11)))
            .unwrap()
            .unwrap();
        tx.delete(t, id).unwrap();
        tx.commit().unwrap();
        e.maintain_storage();
        e.checkpoint().unwrap();
        if storage == RowStorage::Column {
            assert!(run_formats(&vfs).contains(&2), "a column-format row run");
        }
        let check = |e: &Engine| {
            let tx = e.begin_read_only();
            let rows: Vec<Row> = tx.scan(t).unwrap().into_iter().map(|(_, r)| r).collect();
            assert_eq!(rows, want, "{storage:?}");
            assert_eq!(
                tx.get_by_pk(t, std::slice::from_ref(&day(10)))
                    .unwrap()
                    .unwrap()
                    .1,
                want[10]
            );
            assert!(
                tx.get_by_pk(t, std::slice::from_ref(&day(11)))
                    .unwrap()
                    .is_none()
            );
            let range = rizzdb_model::history::value_range(
                &tx.table_def(t).unwrap(),
                Bound::Excluded(day(9)),
                Bound::Included(day(12)),
            );
            let got: Vec<Row> = tx
                .scan_range(t, &range)
                .unwrap()
                .into_iter()
                .map(|(_, r)| r)
                .collect();
            assert_eq!(got, want[10..12].to_vec(), "{storage:?}");
            let filter = rizzdb_core::ValueRange {
                column: ColumnId::ZERO,
                lower: Bound::Included(day(150)),
                upper: Bound::Excluded(day(160)),
            };
            let columns = [ColumnId::new(2), ColumnId::new(1)];
            let skipped = e.lsm_stats().column_values_skipped;
            let got = tx
                .scan_table_columns(t, &columns, std::slice::from_ref(&filter))
                .unwrap();
            if storage == RowStorage::Column {
                // Review of items 4–5b (finding 2): the `Date` zone maps exclude blocks.
                assert!(
                    e.lsm_stats().column_values_skipped > skipped,
                    "a Date zone map excluded a block"
                );
            }
            assert_eq!(got.columns[1].data_type(), def.columns[1].data_type);
            let expect: Vec<Vec<Value>> = want
                .iter()
                .filter(|r| filter.matches(&r.values()[0]))
                .map(|r| vec![r.values()[2].clone(), r.values()[1].clone()])
                .collect();
            let got: Vec<Vec<Value>> = got.rows().into_iter().map(|(_, v)| v).collect();
            assert_eq!(got, expect, "{storage:?}");
            assert_eq!(got.len(), 10);
        };
        check(&e);
        drop(e);
        let e = Engine::open(shared(&vfs), config(storage)).unwrap();
        check(&e);
    }
}

/// Phase 25 (item A0; spec "Scan", R2-L11): the scan and stream counters land on today's code.
/// A table-columns scan of a column-primary table with runs and memtable rows merges every
/// sequence (`rows_merged = rows_examined`), builds a `Value` per run and memtable cell, and
/// streams every row through the per-row path; the format-2 counters stay 0. With a filter,
/// zone-excluded blocks are still merged (and read). A capture sees only its thread's scans,
/// and the engine-wide sums include them. The group histogram counts every block of the row
/// tree once, and a cold `multi_get` counts the values of the blocks it decodes whole.
#[test]
#[allow(clippy::disallowed_methods)] // a second reader thread, outside the engine
fn scan_counters_on_todays_merge() {
    // Phase 25a item A6a: today's merge is kept as the oracle (`merge_all`); this thread's
    // scans run on it (the other thread's scan below runs the new scan, which examines the
    // same sequences).
    rizzdb_txn::testing::with_merge_all_scan(scan_counters_on_the_phase_15_merge);
}

#[allow(clippy::disallowed_methods)] // a second reader thread, outside the engine
fn scan_counters_on_the_phase_15_merge() {
    let vfs = SimVfs::new(31);
    let e = Engine::create(shared(&vfs), config(RowStorage::Column)).unwrap();
    let (t, _) = e.create_table(table("c")).unwrap();
    put(&e, t, 0..300, "run");
    e.checkpoint_flushing().unwrap();
    put(&e, t, 300..320, "mem");
    let before = e.lsm_stats().scan;
    let tx = e.begin_read_only();
    let columns = [ColumnId::ZERO, ColumnId::new(1)];
    let (got, s) = rizzdb_txn::capture_scan_stats(|| tx.scan_table_columns(t, &columns, &[]));
    assert_eq!(got.unwrap().row_ids.len(), 320);
    assert_eq!(
        (s.rows_examined, s.rows_merged, s.rows_emitted),
        (320, 320, 320)
    );
    assert_eq!(s.filter_evaluations, 0);
    assert_eq!(s.mem_values, 20 * 2);
    assert_eq!(s.values_boxed, 300 * 2);
    assert_eq!(s.values_decoded, s.values_boxed + s.mem_values);
    // Item A6b: no own write, so the stream appends the chunks in bulk (or moves them).
    assert_eq!(s.stream_rows_per_row, 0);
    assert_eq!(s.stream_rows_moved + s.stream_rows_bulk, 320);
    assert!(s.chunks_read > 0);
    assert_eq!(
        (s.rows_bulk, s.rows_local, s.rows_skipped, s.groups_total),
        (0, 0, 0, 0)
    );
    // A filter the zones exclude for the first blocks: every sequence is still merged.
    let filter = rizzdb_core::ValueRange {
        column: ColumnId::ZERO,
        lower: std::ops::Bound::Included(Value::Int64(250)),
        upper: std::ops::Bound::Unbounded,
    };
    let (got, f) = rizzdb_txn::capture_scan_stats(|| {
        tx.scan_table_columns(t, &columns, std::slice::from_ref(&filter))
    });
    assert_eq!(got.unwrap().row_ids.len(), 70);
    assert_eq!(
        (f.rows_examined, f.rows_merged, f.rows_emitted),
        (320, 320, 70)
    );
    assert!(f.filter_evaluations >= 70 && f.filter_evaluations <= 320);
    assert_eq!(
        f.chunks_read, s.chunks_read,
        "excluded blocks are read today"
    );
    assert!(f.values_skipped > 0);
    // Another thread's scan is not in this thread's capture, but in the engine's sums.
    let ((), mine) = rizzdb_txn::capture_scan_stats(|| {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let tx = e.begin_read_only();
                tx.scan_table_columns(t, &columns, &[]).unwrap();
            });
        });
    });
    assert_eq!(mine, rizzdb_txn::ScanStats::default());
    let total = e.lsm_stats().scan.since(&before);
    assert_eq!(total.rows_examined, 3 * 320);
    assert_eq!(total.stream_rows_per_row, 0);
    assert_eq!(
        total.stream_rows_moved + total.stream_rows_bulk,
        320 + 70 + 320
    );
    // One histogram entry per block of the row tree, and the bins hold its 300 entries:
    // Σ n_k 2^k ≤ 300 < Σ n_k 2^(k+1), with at most 16 entries a block (tiny settings).
    let histogram = e.lsm_group_histogram(t).unwrap();
    let status = e.lsm_status(t).unwrap();
    assert_eq!(histogram.iter().sum::<u64>(), status.row_blocks as u64);
    let low: u64 = histogram.iter().enumerate().map(|(k, n)| n << k).sum();
    let high: u64 = histogram
        .iter()
        .enumerate()
        .map(|(k, n)| n << (k + 1))
        .sum();
    assert!(low <= 300 && 300 < high, "{histogram:?}");
    assert!(histogram[5..].iter().all(|n| *n == 0), "{histogram:?}");
    assert!(
        histogram[4] >= 300 / 16 - 1,
        "mostly full blocks of 16: {histogram:?}"
    );
    let ids: Vec<_> = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .take(3)
        .map(|(id, _)| id)
        .collect();
    drop(tx);
    drop(e);
    // A cold `multi_get` decodes the blocks it reads whole (2 slots each).
    let e = Engine::open(shared(&vfs), config(RowStorage::Column)).unwrap();
    let decoded = e.lsm_stats().point_values_decoded;
    assert_eq!(e.begin_read_only().get_many(t, &ids).unwrap().len(), 3);
    let n = e.lsm_stats().point_values_decoded - decoded;
    assert!(n >= 3 * 2 && n.is_multiple_of(2), "{n}");
}

/// Phase 25a item A4 (decision 3; finding M5): a flush writes shallow groups, a trivial move
/// into level 1 keeps them (known limit), and `lsm_compact_all`'s rewrite into level 1 writes
/// deep groups. Group bounds 16 / 64 entries, as under tiny settings.
#[test]
fn deep_rewrites_use_the_deep_target_and_trivial_moves_keep_shallow_groups() {
    let vfs = SimVfs::new(41);
    let mut lsm = LsmConfig::standard();
    lsm.group_entries = [16, 64];
    lsm.group_bytes = [1 << 20, 1 << 20];
    lsm.max_group_entries = 128;
    let cfg = EngineConfig {
        row_storage: RowStorage::Column,
        lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("c")).unwrap();
    put(&e, t, 0..320, "x");
    e.checkpoint_flushing().unwrap();
    let flushed = e.lsm_group_histogram(t).unwrap();
    assert_eq!(flushed[4], 20, "groups of 16 entries: {flushed:?}");
    assert_eq!(flushed.iter().sum::<u64>(), 20);
    e.lsm_drain_level0(t).unwrap();
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 0);
    assert_eq!(
        e.lsm_group_histogram(t).unwrap(),
        flushed,
        "a trivial move keeps them"
    );
    e.lsm_compact_all(t).unwrap();
    let deep = e.lsm_group_histogram(t).unwrap();
    assert_eq!(deep[6], 5, "groups of 64 entries: {deep:?}");
    assert_eq!(deep.iter().sum::<u64>(), 5);
    assert_eq!(rows(&e, t).len(), 320);
}

/// Phase 25a item A4 (R3-M5): an engine with `max_group_entries` below the deep target, or
/// above 2^20, is refused.
#[test]
fn max_group_entries_below_the_deep_target_is_refused() {
    for max in [32, (1 << 20) + 1] {
        let mut lsm = LsmConfig::standard();
        lsm.group_entries = [16, 64];
        lsm.max_group_entries = max;
        let cfg = EngineConfig {
            row_storage: RowStorage::Column,
            lsm,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        match Engine::create(Arc::new(SimVfs::new(1)), cfg) {
            Err(Error::Unsupported { message }) => assert!(message.contains("max_group_entries")),
            other => panic!("expected Unsupported, got {:?}", other.map(|_| ())),
        }
    }
}

/// Every group of `t`'s row runs equals its directory entry recomputed from its chunks;
/// returns the groups and the continued ones.
fn assert_directory_exact(e: &Engine, t: TableId, at: &str) -> (usize, usize) {
    let (mut groups, mut continued) = (0, 0);
    for run in e.lsm_row_runs(t).unwrap() {
        let rizzdb_lsm::colblock::BlockFormat::Columns(specs) = run.format() else {
            panic!("{at}: an entries run in a column-primary row tree");
        };
        for (i, m) in run.groups().iter().enumerate() {
            let block = run.read_block(i).unwrap();
            let g = block.column_block().expect("a row group");
            assert_eq!(&g.recomputed_meta(specs, m), m, "{at}: group {i}");
            groups += 1;
            continued += usize::from(m.continued);
        }
    }
    (groups, continued)
}

/// Phase 25a item A4 (exit 1; review of A3–A4, L1): the directory is exact after a flush, a
/// compaction into the deep level and a replay's spill: every group's entry equals the one
/// recomputed from its chunks, with versions, tombstones and continued sequences (a pinned
/// reader keeps a hot row's 150 versions, above `max_group_entries` = 64).
#[test]
fn directory_is_exact_after_flush_compaction_and_spill() {
    let vfs = SimVfs::new(43);
    let cfg = || {
        let mut c = config(RowStorage::Column);
        c.lsm.l0_stop = 1_000; // no helper checkpoint: the WAL tail stays long
        c.lsm.max_group_entries = 64;
        c.lsm = c.lsm.with_memtable_bytes(64 << 10); // the hot row's versions in one memtable
        c
    };
    let e = Engine::create(shared(&vfs), cfg()).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    e.checkpoint().unwrap();
    let pin = e.begin_read_only();
    put(&e, t, 0..200, "a");
    for v in 0..150 {
        put(&e, t, 7..8, &format!("hot{v}"));
    }
    let mut tx = e.begin();
    for k in 100..120 {
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
        tx.delete(t, id).unwrap();
    }
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    let (flushed, cont) = assert_directory_exact(&e, t, "flush");
    assert!(
        flushed > 1 && cont > 0,
        "{flushed} groups, {cont} continued"
    );
    e.lsm_compact_all(t).unwrap();
    let (compacted, cont) = assert_directory_exact(&e, t, "compaction");
    assert!(
        compacted > 0 && cont > 0,
        "{compacted} groups, {cont} continued"
    );
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 0);
    drop(pin);
    // A tail of several memtables, spilled by the replay.
    for round in 0..30 {
        put(&e, t, 0..100, &format!("r{round}"));
    }
    let want = rows(&e, t);
    drop(e);
    let e = Engine::open(shared(&vfs), cfg()).unwrap();
    assert!(e.recovery_report().replayed > 0);
    let status = e.lsm_status(t).unwrap();
    assert!(status.row_runs[0] > 0, "the replay spilled: {status:?}");
    assert_eq!(status.spills_skipped, 0);
    let (all, _) = assert_directory_exact(&e, t, "spill");
    assert!(all > compacted);
    assert_eq!(rows(&e, t), want);
}

/// Phase 25a item A5 (exit 2): a cold `multi_get` decodes only the values it hands out: found
/// ids × slots (fails before: a column block decoded and checked whole, its puts × slots).
#[test]
fn multi_get_decodes_only_found_ids() {
    let vfs = SimVfs::new(44);
    let e = Engine::create(shared(&vfs), config(RowStorage::Column)).unwrap();
    let (t, _) = e.create_table(table("c")).unwrap();
    put(&e, t, 0..300, "run");
    e.checkpoint_flushing().unwrap();
    let ids: Vec<_> = e
        .begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .step_by(37)
        .map(|(id, _)| id)
        .collect();
    drop(e);
    let e = Engine::open(shared(&vfs), config(RowStorage::Column)).unwrap();
    let before = e.lsm_stats().point_values_decoded;
    let mut asked = ids.clone();
    asked.push(rizzdb_core::RowId::new(1 << 40)); // absent
    let got = e.begin_read_only().get_many(t, &asked).unwrap();
    assert_eq!(got.len(), ids.len());
    assert_eq!(
        e.lsm_stats().point_values_decoded - before,
        2 * ids.len() as u64,
        "found ids × 2 slots"
    );
}

/// R2-M3 (item A5): a `RowId`-range read through `LsmRowScan` (run cursors) across a row whose
/// 40 versions continue across groups (`max_group_entries` 16, kept by a pinned reader) sees
/// the newest version, and the pinned reader its own.
#[test]
fn rowid_range_across_a_continuation() {
    let vfs = SimVfs::new(45);
    let mut cfg = config(RowStorage::Column);
    cfg.lsm.group_entries = [16, 16];
    cfg.lsm.max_group_entries = 16;
    cfg.lsm = cfg.lsm.with_memtable_bytes(64 << 10);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (t, _) = e.create_table(table("c")).unwrap();
    put(&e, t, 0..10, "a");
    let pin = e.begin_read_only();
    for v in 0..40 {
        put(&e, t, 3..4, &format!("v{v}"));
    }
    e.checkpoint_flushing().unwrap();
    let continued = e
        .lsm_row_runs(t)
        .unwrap()
        .iter()
        .flat_map(|r| r.groups().to_vec())
        .filter(|m| m.continued)
        .count();
    assert!(continued >= 2, "{continued} continued groups");
    let ids: Vec<_> = pin.scan(t).unwrap().into_iter().map(|(id, _)| id).collect();
    let from = Some(ids[1]);
    let now = e.begin_read_only();
    let chunk = now.scan_chunk(t, from, 4).unwrap();
    let got: Vec<Value> = chunk
        .rows
        .iter()
        .map(|(_, _, r)| r.values()[1].clone())
        .collect();
    assert_eq!(
        got,
        [
            Value::text("a"),
            Value::text("v39"),
            Value::text("a"),
            Value::text("a")
        ],
        "keys 2 to 5, key 3 at its newest version"
    );
    let chunk = pin.scan_chunk(t, from, 4).unwrap();
    assert!(
        chunk
            .rows
            .iter()
            .all(|(_, _, r)| r.values()[1] == Value::text("a"))
    );
    assert_eq!(chunk.rows.len(), 4);
}

/// A projected point read of a column-primary table with RowCache enabled reads only the
/// requested column chunks rather than loading every column to fill the row cache.
#[test]
fn projected_point_read_on_column_table_reads_only_requested_chunks() {
    let vfs = SimVfs::new(47);
    let mut cfg = config(RowStorage::Column);
    cfg.lsm.row_cache_bytes = 4 << 20;
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let cols: Vec<ColumnDef> = (0..10)
        .map(|i| ColumnDef {
            name: format!("c{i}"),
            data_type: if i % 2 == 0 {
                DataType::Int64
            } else {
                DataType::Text
            },
            nullable: false,
        })
        .collect();
    let (t, _) = e
        .create_table(TableDefInput {
            name: "wide".into(),
            columns: cols,
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    {
        let mut tx = e.begin();
        for k in 0..64i64 {
            let vals: Vec<Value> = (0..10)
                .map(|i| {
                    if i % 2 == 0 {
                        Value::Int64(k * 10 + i)
                    } else {
                        Value::text(&format!("v-{k}-{i}"))
                    }
                })
                .collect();
            tx.insert(t, Row::new(vals)).unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint_flushing().unwrap();

    let tx = e.begin_read_only();
    let before = e.lsm_cache_stats().chunks_read;
    let (_, vals) = tx
        .get_by_pk_projected(t, &[Value::Int64(300)], &[ColumnId::new(3)])
        .unwrap()
        .expect("row exists");
    let after_one = e.lsm_cache_stats().chunks_read;
    assert_eq!(vals, vec![Value::text("v-30-3")]);
    let delta = after_one - before;
    // Dense clean group: at most the single requested slot chunk (plus sequences if non-dense).
    assert!(
        delta <= 2,
        "projected point read of 1 of 10 columns read {delta} chunks"
    );

    // Full-row projected read reads the remaining columns and populates the RowCache so a repeat
    // hits the RowCache without reading any chunks.
    let all_cols: Vec<ColumnId> = (0..10).map(ColumnId::new).collect();
    let (_, full) = tx
        .get_by_pk_projected(t, &[Value::Int64(300)], &all_cols)
        .unwrap()
        .expect("row exists");
    assert_eq!(full[3], Value::text("v-30-3"));
    let before_cached = e.lsm_cache_stats().chunks_read;
    let (_, cached) = tx
        .get_by_pk_projected(t, &[Value::Int64(300)], &[ColumnId::new(5)])
        .unwrap()
        .expect("row exists");
    assert_eq!(cached, vec![Value::text("v-30-5")]);
    assert_eq!(
        e.lsm_cache_stats().chunks_read,
        before_cached,
        "RowCache hit after full-row read should read zero chunks"
    );
}
