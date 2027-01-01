//! Batch streams: `Txn::table_columns` and
//! `Txn::rows` on every storage return the overlaid rows in `RowId` order as batches of at
//! most `stream_batch_rows` rows (the first ones smaller and growing), whatever the chunk size, and
//! `scan_table_columns` is the stream collected.

#![allow(clippy::unwrap_used)]

use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnDef, ColumnId, DataType, Row, RowId, TableDefInput, TableId, Value, ValueRange,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, RowStorage, TestHooks, Txn};

fn items(name: &str) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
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
            ColumnDef {
                name: "n".to_owned(),
                data_type: DataType::Int64,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, n: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        if k % 4 == 0 {
            Value::Null
        } else {
            Value::text(&format!("v{k}"))
        },
        Value::Int64(n),
    ])
}

/// The engines: reference, LSM and column tables, `stream_batch_rows` 64, chunks of 50.
fn engines() -> Vec<(&'static str, Engine, TableId)> {
    let mut out = Vec::new();
    for (name, storage, column) in [
        ("reference", RowStorage::Reference, false),
        ("lsm", RowStorage::Lsm, false),
        ("column", RowStorage::Lsm, true),
    ] {
        let cfg = EngineConfig {
            row_storage: storage,
            stream_batch_rows: 64,
            column_primary_tables: if column {
                vec!["items".to_owned()]
            } else {
                Vec::new()
            },
            test: TestHooks {
                work_batch: 50,
                ..TestHooks::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(5)), cfg).unwrap();
        let (t, _) = e.create_table(items("items")).unwrap();
        for c in 0..10 {
            let mut tx = e.begin();
            for k in c * 100..(c + 1) * 100 {
                tx.insert(t, row(k, k % 7)).unwrap();
            }
            tx.commit().unwrap();
            if c == 4 {
                e.checkpoint().unwrap(); // half the rows in runs or files, half in memory
            }
        }
        out.push((name, e, t));
    }
    out
}

/// The overlaid view projected and filtered, from `Txn::scan` (the reference result).
fn expected(tx: &Txn<'_>, t: TableId, columns: &[ColumnId], filter: &[ValueRange]) -> Batch {
    let def = tx.table_def(t).unwrap();
    let mut out = Batch {
        row_ids: Vec::new(),
        columns: columns
            .iter()
            .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
            .collect(),
    };
    for (id, r) in tx.scan(t).unwrap() {
        if filter.iter().any(|f| !f.matches(r.slot(&def, f.column))) {
            continue;
        }
        out.row_ids.push(id);
        for (col, c) in out.columns.iter_mut().zip(columns) {
            col.push(r.slot(&def, *c));
        }
    }
    out
}

/// How a stream's batches before the last may be sized.
#[derive(Clone, Copy)]
enum Shape {
    /// The row path (`txn.rows`, `rows_columns`): every batch but the last is full.
    Rows,
    /// A column stream: a chunk with no own write in range moves through
    /// as its own batch when it holds at least `max(1, max / 8)` rows, so a batch before the
    /// last is full or at least that large. (A chunk above `max` is split, and its remainder
    /// could be smaller; these streams read chunks of 50 rows, below `max`, so there is none.)
    Columns,
}

/// Collects a stream, checking the batch bound: every batch has at most `max` rows, the
/// batches before the last are sized as `shape` says, the last is not an empty one after
/// others, and there is at least one batch.
fn collect_checked(
    stream: rizzdb_txn::BatchStream<'_>,
    max: usize,
    shape: Shape,
) -> Vec<(RowId, Vec<Value>)> {
    let batches: Vec<Batch> = stream.map(Result::unwrap).collect();
    assert!(!batches.is_empty(), "a stream yields at least one batch");
    let (last, full) = batches.split_last().unwrap();
    let least = match shape {
        Shape::Rows => max,
        Shape::Columns => (max / 8).max(1),
    };
    let sizes: Vec<usize> = batches.iter().map(|b| b.row_ids.len()).collect();
    assert!(
        full.iter()
            .all(|b| b.row_ids.len() >= least && b.row_ids.len() <= max),
        "batches before the last: {sizes:?}"
    );
    assert!(last.row_ids.len() <= max);
    assert!(
        full.is_empty() || !last.row_ids.is_empty(),
        "no trailing empty batch"
    );
    batches.iter().flat_map(Batch::rows).collect()
}

#[test]
fn streams_are_bounded_and_equal_the_overlaid_scan() {
    let filter = ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(2)),
        upper: Bound::Excluded(Value::Int64(5)),
    };
    let all = [ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)];
    let some = [ColumnId::new(2), ColumnId::ZERO];
    for (name, e, t) in engines() {
        // A read-write transaction with own updates, deletes and inserts (the inserts get the
        // highest RowIds, so the stream's end merges them), and one read-only.
        let mut tx = e.begin();
        let ids: Vec<RowId> = tx.scan(t).unwrap().into_iter().map(|(id, _)| id).collect();
        for (j, id) in ids.iter().enumerate().step_by(13) {
            let k = i64::try_from(j).unwrap();
            if j % 2 == 0 {
                tx.update(t, *id, row(k, 3)).unwrap();
            } else {
                tx.delete(t, *id).unwrap();
            }
        }
        for k in 5_000..5_070 {
            tx.insert(t, row(k, k % 7)).unwrap();
        }
        let ro = e.begin_read_only();
        for (what, txn) in [("read-write", &tx), ("read-only", &ro)] {
            for (columns, f) in [(&all[..], None), (&some[..], Some(&filter))] {
                let want = expected(txn, t, columns, f.map_or(&[][..], std::slice::from_ref));
                let got = collect_checked(
                    txn.table_columns(t, columns, f.map_or(&[][..], std::slice::from_ref))
                        .unwrap(),
                    64,
                    Shape::Columns,
                );
                assert_eq!(got, want.rows(), "{name} {what} table_columns {f:?}");
                let collected = txn
                    .scan_table_columns(t, columns, f.map_or(&[][..], std::slice::from_ref))
                    .unwrap();
                assert_eq!(collected.rows(), want.rows(), "{name} {what} collected");
            }
            let want = expected(txn, t, &all, &[]);
            let got = collect_checked(txn.rows(t).unwrap(), 64, Shape::Rows);
            assert_eq!(got, want.rows(), "{name} {what} rows");
            // The row path's stream of some columns only (`Scan::RowFull`).
            let want = expected(txn, t, &some, &[]);
            let got = collect_checked(txn.rows_columns(t, &some).unwrap(), 64, Shape::Rows);
            assert_eq!(got, want.rows(), "{name} {what} rows_columns");
        }
    }
}

/// An empty table streams one empty batch; a table of exactly two batches streams two.
/// A stream's first batches are small and grow by four to `stream_batch_rows`: the row
/// path fills each exactly; a filtered column stream returns its first batch after the
/// chunks that hold 64 passing rows, not after a full batch of them. Rows and order equal
/// the whole scan's.
#[test]
fn the_first_batches_are_small_and_grow() {
    for (name, storage, column) in [
        ("reference", RowStorage::Reference, false),
        ("lsm", RowStorage::Lsm, false),
        ("column", RowStorage::Lsm, true),
    ] {
        let cfg = EngineConfig {
            row_storage: storage,
            stream_batch_rows: 1_024,
            column_primary_tables: if column {
                vec!["items".to_owned()]
            } else {
                Vec::new()
            },
            test: TestHooks {
                work_batch: 100,
                ..TestHooks::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(6)), cfg).unwrap();
        let (t, _) = e.create_table(items("items")).unwrap();
        let mut tx = e.begin();
        for k in 0..3_000 {
            tx.insert(t, row(k, k % 10)).unwrap();
        }
        tx.commit().unwrap();
        e.checkpoint().unwrap();
        let tx = e.begin_read_only();
        let sizes: Vec<usize> = tx
            .rows(t)
            .unwrap()
            .map(|b| b.unwrap().row_ids.len())
            .collect();
        assert_eq!(sizes, vec![64, 256, 1_024, 1_024, 632], "{name}: rows");
        // One row in ten passes: a chunk of 100 examined rows gives 10.
        let columns = [ColumnId::ZERO, ColumnId::new(2)];
        let filter = [ValueRange {
            column: ColumnId::new(2),
            lower: Bound::Included(Value::Int64(3)),
            upper: Bound::Included(Value::Int64(3)),
        }];
        let batches: Vec<Batch> = tx
            .table_columns(t, &columns, &filter)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let sizes: Vec<usize> = batches.iter().map(|b| b.row_ids.len()).collect();
        assert_eq!(sizes.iter().sum::<usize>(), 300, "{name}");
        assert!(
            (64..256).contains(&sizes[0]) && sizes.len() >= 2,
            "{name}: the first batch is early: {sizes:?}"
        );
        let want = expected(&tx, t, &columns, &filter);
        let ids: Vec<RowId> = batches.iter().flat_map(|b| b.row_ids.clone()).collect();
        assert_eq!(ids, want.row_ids, "{name}");
    }
}

#[test]
fn stream_edges() {
    for (name, e, _) in engines() {
        let (u, _) = e.create_table(items("u")).unwrap();
        let tx = e.begin_read_only();
        let batches: Vec<Batch> = tx.rows(u).unwrap().map(Result::unwrap).collect();
        assert_eq!(batches.len(), 1, "{name}");
        assert!(batches[0].row_ids.is_empty());
        drop(tx);
        let mut tx = e.begin();
        for k in 0..128 {
            tx.insert(u, row(k, 0)).unwrap();
        }
        tx.commit().unwrap();
        let tx = e.begin_read_only();
        let mut stream = tx.rows(u).unwrap();
        let sizes: Vec<usize> = stream.by_ref().map(|b| b.unwrap().row_ids.len()).collect();
        assert_eq!(sizes, vec![64, 64], "{name}");
        assert_eq!(stream.batches(), 2);
    }
}

#[test]
fn column_move_through_splits_batches_within_query_memory_pool() {
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        column_primary_tables: vec!["wide".to_owned()],
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(9)), cfg).unwrap();
    let (t, _) = e.create_table(items("wide")).unwrap();
    let payload = "x".repeat(256);
    let mut tx = e.begin();
    for k in 0..800 {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(k),
                Value::text(&payload),
                Value::Int64(k),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    e.checkpoint().unwrap();

    struct BudgetRes(usize);
    impl rizzdb_core::ctx::Resources for BudgetRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            Ok(())
        }
        fn reserve(&self, _bytes: usize) -> rizzdb_core::Result<()> {
            Ok(())
        }
        fn release(&self, _bytes: usize) {}
        fn statement_micros(&self) -> i64 {
            0
        }
        fn remaining_bytes(&self) -> Option<usize> {
            Some(self.0)
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let cols = [ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)];
    let ro = e.begin_read_only();
    let _guard = ro.enter_statement(rizzdb_core::ctx::SharedResources::new(Arc::new(BudgetRes(
        64 * 1024,
    ))));
    let mut total_rows = 0usize;
    let mut batch_count = 0usize;
    let mut max_batch_bytes = 0usize;
    for batch in ro.table_columns(t, &cols, &[]).unwrap() {
        let batch = batch.unwrap();
        total_rows += batch.row_ids.len();
        batch_count += 1;
        max_batch_bytes = max_batch_bytes.max(rizzdb_core::query_memory::batch_bytes(&batch));
    }
    assert_eq!(total_rows, 800);
    assert!(
        batch_count > 1,
        "expected columnar chunk (>200 KiB) to split under 64 KiB pool"
    );
    assert!(
        max_batch_bytes <= 64 * 1024,
        "expected every emitted columnar batch to fit within 64 KiB pool, got {max_batch_bytes} bytes"
    );
}
