//! Parameterized [`HistoryTarget`] conformance suite across [`Model`] and [`EngineTarget`].

use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, KeyRange, Row, TableDefInput, TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_model::Model;
use rizzdb_model::history::HistoryTarget;
use rizzdb_txn::{Engine, EngineConfig, Maintenance};

use crate::common::EngineTarget;

#[allow(clippy::unwrap_used)]
fn verify_history_target_contract<T: HistoryTarget>(label: &str, target: &mut T) {
    let col = |name: &str, data_type: DataType, nullable: bool| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    let (items, _) = target
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("category", DataType::Text, false),
                col("value", DataType::Float64, true),
                col("payload", DataType::Json, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    // 1. Insert + read-your-own-writes + commit.
    let mut tx1 = target.begin();
    let r1 = target
        .insert(
            &mut tx1,
            items,
            Row::new(vec![
                Value::Int64(10),
                Value::text("alpha"),
                Value::float(1.5),
                Value::Null,
            ]),
        )
        .unwrap();
    let r2 = target
        .insert(
            &mut tx1,
            items,
            Row::new(vec![
                Value::Int64(20),
                Value::text("beta"),
                Value::float(2.5),
                Value::Null,
            ]),
        )
        .unwrap();
    let r3 = target
        .insert(
            &mut tx1,
            items,
            Row::new(vec![
                Value::Int64(30),
                Value::text("alpha"),
                Value::Null,
                Value::Null,
            ]),
        )
        .unwrap();
    assert_eq!(
        target.scan(&tx1, items).unwrap().len(),
        3,
        "{label}: RYOW scan"
    );
    let _ts1 = target.commit(tx1).unwrap();

    // 2. Read-only snapshot + point/range/prefix/key-bounds/get_many + UnknownTable safety.
    let ro = target.begin_read_only();
    assert!(target.table_def(&ro, items).is_some(), "{label}: table_def");
    let got20 = target
        .get_by_pk(&ro, items, &[Value::Int64(20)])
        .unwrap()
        .unwrap();
    assert_eq!(got20.0, r2, "{label}: get_by_pk row_id");
    assert_eq!(
        target
            .scan_range(&ro, items, &KeyRange::all())
            .unwrap()
            .len(),
        3,
        "{label}: scan_range all"
    );
    assert_eq!(
        target
            .scan_prefix(&ro, items, &[Value::Int64(20)])
            .unwrap()
            .len(),
        1,
        "{label}: scan_prefix hit"
    );
    assert_eq!(
        target
            .scan_key_bounds(
                &ro,
                items,
                Bound::Included(&[Value::Int64(10)][..]),
                Bound::Included(&[Value::Int64(20)][..]),
            )
            .unwrap()
            .len(),
        2,
        "{label}: scan_key_bounds [10..=20]"
    );

    // Unknown table must return Err(Error::UnknownTable), never panic.
    let unknown = TableId::new(999);
    assert!(
        matches!(
            target.scan_prefix(&ro, unknown, &[Value::Int64(1)]),
            Err(Error::UnknownTable { table }) if table == unknown
        ),
        "{label}: scan_prefix on unknown table must return UnknownTable"
    );
    assert!(
        matches!(
            target.scan_key_bounds(&ro, unknown, Bound::Unbounded, Bound::Unbounded),
            Err(Error::UnknownTable { table }) if table == unknown
        ),
        "{label}: scan_key_bounds on unknown table must return UnknownTable"
    );

    let many = target.get_many(&ro, items, &[r1, r3]).unwrap();
    assert_eq!(many.len(), 2, "{label}: get_many");
    let projected = target
        .get_many_columns(&ro, items, &[r1, r3], &[ColumnId::ZERO, ColumnId::new(1)])
        .unwrap();
    assert_eq!(projected.len(), 2, "{label}: get_many_columns");
    assert_eq!(
        projected[0].1.values(),
        &[Value::Int64(10), Value::text("alpha")]
    );
    target.abort(ro);

    // 3. Update, update_columns (patch), delete, and aborted transaction rollback.
    let mut tx_abort = target.begin();
    target
        .update_columns(
            &mut tx_abort,
            items,
            r1,
            &[(ColumnId::new(1), Value::text("tmp"))],
        )
        .unwrap();
    target.abort(tx_abort);

    let mut tx2 = target.begin();
    target
        .update_columns(
            &mut tx2,
            items,
            r1,
            &[(ColumnId::new(1), Value::text("gamma"))],
        )
        .unwrap();
    target.delete(&mut tx2, items, r3).unwrap();
    let _ts2 = target.commit(tx2).unwrap();

    let ro2 = target.begin_read_only();
    let all2 = target.scan(&ro2, items).unwrap();
    assert_eq!(all2.len(), 2, "{label}: after delete");
    assert_eq!(
        target
            .get_by_pk(&ro2, items, &[Value::Int64(10)])
            .unwrap()
            .unwrap()
            .1
            .values()[1],
        Value::text("gamma"),
        "{label}: update_columns persisted"
    );
    target.abort(ro2);

    // 4. Bitmap index + GC/pump + extra table lifecycle (create/bulk/truncate/drop).
    target.create_items_index();
    target.pump(16);
    let ro3 = target.begin_read_only();
    let hits = target.index_lookup(&ro3, &Value::text("gamma")).unwrap();
    assert_eq!(hits.len(), 1, "{label}: index_lookup");
    let facets = target.facet_counts(&ro3).unwrap();
    assert!(
        facets.contains(&(Value::text("gamma"), 1)),
        "{label}: facet_counts"
    );
    target.abort(ro3);

    target.gc();
    let (extra_id, _) = target
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("extra"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("label", DataType::Text, false),
                col("doc", DataType::Json, true),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let loaded = target
        .bulk_load(
            extra_id,
            vec![Row::new(vec![
                Value::Int64(1),
                Value::text("bulk"),
                Value::Null,
            ])],
        )
        .unwrap();
    assert_eq!(loaded, 1, "{label}: bulk_load");
    let ro4 = target.begin_read_only();
    assert_eq!(
        target.scan(&ro4, extra_id).unwrap().len(),
        1,
        "{label}: bulk_load scan"
    );
    target.abort(ro4);
    let (trunc_id, _) = target.truncate_table(extra_id).unwrap();
    let ro5 = target.begin_read_only();
    assert!(
        target.scan(&ro5, trunc_id).unwrap().is_empty(),
        "{label}: truncate_table"
    );
    target.abort(ro5);
    target.drop_table(trunc_id).unwrap();
}

#[test]
fn history_target_conformance_model_and_engine_target() {
    let mut model = Model::new();
    verify_history_target_contract("Model", &mut model);

    for row_storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(707));
        let engine = Engine::create(
            vfs,
            EngineConfig {
                maintenance: Maintenance::Manual,
                row_storage,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let mut target = EngineTarget::new(&engine);
        verify_history_target_contract(&format!("EngineTarget({row_storage:?})"), &mut target);
    }
}
