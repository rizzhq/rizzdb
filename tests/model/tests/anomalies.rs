//! Anomaly catalogue (Phase 0 spec, exit criteria 3 and 4).
//!
//! Each test pins one expected outcome of snapshot isolation with first-committer-wins
//! (ADR-0005). Cases follow refs/toydb/src/storage/testscripts/mvcc/anomaly_* plus the
//! primary-key and DDL rules of the spec.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use rizzdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, Row, RowId, TableId, Value,
};
use rizzdb_model::{Model, ModelTxn, TableDefInput};

fn kv(name: &str) -> TableDefInput {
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
                data_type: DataType::Int64,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

fn setup() -> (Model, TableId) {
    let mut m = Model::new();
    let (t, _) = m.create_table(kv("kv")).unwrap();
    (m, t)
}

/// Commits rows with keys `ks` (value 0) and returns their ids in order.
fn seed(m: &mut Model, t: TableId, ks: &[i64]) -> Vec<RowId> {
    let mut tx = m.begin();
    let ids = ks
        .iter()
        .map(|k| tx.insert(m, t, row(*k, 0)).unwrap())
        .collect();
    m.commit(tx).unwrap();
    m.check_invariants();
    ids
}

fn value_of(tx: &ModelTxn, m: &Model, t: TableId, k: i64) -> Option<i64> {
    tx.get_by_pk(m, t, &[Value::Int64(k)])
        .unwrap()
        .map(|(_, r)| match r.values()[1] {
            Value::Int64(v) => v,
            ref other => panic!("unexpected value {other:?}"),
        })
}

fn row_conflict(t: TableId, id: RowId) -> Error {
    Error::WriteConflict {
        table: t,
        target: ConflictTarget::Row(id),
    }
}

fn key_conflict(t: TableId, k: i64) -> Error {
    Error::WriteConflict {
        table: t,
        target: ConflictTarget::Key(
            rizzdb_core::Key::encode_typed(&[rizzdb_core::DataType::Int64], &[Value::Int64(k)])
                .unwrap(),
        ),
    }
}

// --- Isolation -------------------------------------------------------------------------------

#[test]
fn dirty_read_prevented() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let mut t1 = m.begin();
    t1.update(&m, t, a, row(1, 9)).unwrap();
    let t2 = m.begin();
    assert_eq!(value_of(&t2, &m, t, 1), Some(0));
}

#[test]
fn dirty_write_conflicts() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let mut t1 = m.begin();
    let mut t2 = m.begin();
    t1.update(&m, t, a, row(1, 1)).unwrap();
    t2.update(&m, t, a, row(1, 2)).unwrap();
    m.commit(t1).unwrap();
    assert_eq!(m.commit(t2), Err(row_conflict(t, a)));
}

#[test]
fn fuzzy_read_prevented() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let t1 = m.begin();
    assert_eq!(value_of(&t1, &m, t, 1), Some(0));
    let mut t2 = m.begin();
    t2.update(&m, t, a, row(1, 5)).unwrap();
    m.commit(t2).unwrap();
    assert_eq!(value_of(&t1, &m, t, 1), Some(0));
}

#[test]
fn lost_update_prevented() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let mut t1 = m.begin();
    let mut t2 = m.begin();
    let v1 = value_of(&t1, &m, t, 1).unwrap();
    let v2 = value_of(&t2, &m, t, 1).unwrap();
    t1.update(&m, t, a, row(1, v1 + 1)).unwrap();
    t2.update(&m, t, a, row(1, v2 + 1)).unwrap();
    m.commit(t1).unwrap();
    assert_eq!(m.commit(t2), Err(row_conflict(t, a)));
    assert_eq!(value_of(&m.begin(), &m, t, 1), Some(1));
}

#[test]
fn phantom_prevented() {
    let (mut m, t) = setup();
    seed(&mut m, t, &[1]);
    let t1 = m.begin();
    let before = t1.scan(&m, t).unwrap();
    let mut t2 = m.begin();
    t2.insert(&mut m, t, row(2, 0)).unwrap();
    m.commit(t2).unwrap();
    assert_eq!(t1.scan(&m, t).unwrap(), before);
    assert_eq!(m.begin().scan(&m, t).unwrap().len(), 2);
}

#[test]
fn read_skew_prevented() {
    let (mut m, t) = setup();
    let [a, b] = seed(&mut m, t, &[1, 2])[..] else {
        unreachable!()
    };
    let t1 = m.begin();
    assert_eq!(value_of(&t1, &m, t, 1), Some(0));
    let mut t2 = m.begin();
    t2.update(&m, t, a, row(1, 7)).unwrap();
    t2.update(&m, t, b, row(2, 7)).unwrap();
    m.commit(t2).unwrap();
    assert_eq!(value_of(&t1, &m, t, 2), Some(0));
}

#[test]
fn write_skew_allowed() {
    let (mut m, t) = setup();
    let [a, b] = seed(&mut m, t, &[1, 2])[..] else {
        unreachable!()
    };
    let mut t1 = m.begin();
    let mut t2 = m.begin();
    // Each reads both rows, then writes the row the other did not write.
    let sum1 = value_of(&t1, &m, t, 1).unwrap() + value_of(&t1, &m, t, 2).unwrap();
    let sum2 = value_of(&t2, &m, t, 1).unwrap() + value_of(&t2, &m, t, 2).unwrap();
    t1.update(&m, t, a, row(1, sum1 - 1)).unwrap();
    t2.update(&m, t, b, row(2, sum2 - 1)).unwrap();
    assert!(m.commit(t1).unwrap().is_some());
    assert!(
        m.commit(t2).unwrap().is_some(),
        "snapshot isolation allows write skew"
    );
    m.check_invariants();
}

// --- Own writes ------------------------------------------------------------------------------

#[test]
fn read_your_writes() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let mut tx = m.begin();
    tx.update(&m, t, a, row(1, 3)).unwrap();
    let b = tx.insert(&mut m, t, row(2, 4)).unwrap();
    assert_eq!(tx.get(&m, t, a).unwrap(), Some(row(1, 3)));
    assert_eq!(tx.get(&m, t, b).unwrap(), Some(row(2, 4)));
    assert_eq!(
        tx.get_by_pk(&m, t, &[Value::Int64(2)]).unwrap(),
        Some((b, row(2, 4)))
    );
    assert_eq!(
        tx.scan(&m, t).unwrap(),
        vec![(a, row(1, 3)), (b, row(2, 4))]
    );
    assert_eq!(
        tx.get_by_pk(&m, t, &[Value::Int64(1)]).unwrap(),
        Some((a, row(1, 3)))
    );
    tx.delete(&m, t, a).unwrap();
    assert_eq!(tx.scan(&m, t).unwrap(), vec![(b, row(2, 4))]);
    assert_eq!(tx.get(&m, t, a).unwrap(), None);
    assert_eq!(tx.get_by_pk(&m, t, &[Value::Int64(1)]).unwrap(), None);
}

#[test]
fn write_after_own_delete_is_row_not_found() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let mut tx = m.begin();
    tx.delete(&m, t, a).unwrap();
    assert_eq!(
        tx.update(&m, t, a, row(1, 1)),
        Err(Error::RowNotFound { table: t, row: a })
    );
    assert_eq!(
        tx.delete(&m, t, a),
        Err(Error::RowNotFound { table: t, row: a })
    );
}

#[test]
fn insert_delete_reinsert_in_one_txn() {
    let (mut m, t) = setup();
    let mut tx = m.begin();
    let first = tx.insert(&mut m, t, row(1, 1)).unwrap();
    tx.delete(&m, t, first).unwrap();
    let second = tx.insert(&mut m, t, row(1, 2)).unwrap();
    assert_ne!(first, second);
    m.commit(tx).unwrap();
    let rows = m.begin().scan(&m, t).unwrap();
    assert_eq!(rows, vec![(second, row(1, 2))]);
    m.check_invariants();
}

#[test]
fn insert_then_delete_is_read_only() {
    let (mut m, t) = setup();
    let ts = m.visible_ts();
    let mut tx = m.begin();
    let id = tx.insert(&mut m, t, row(1, 1)).unwrap();
    tx.delete(&m, t, id).unwrap();
    assert_eq!(m.commit(tx), Ok(None));
    assert_eq!(m.visible_ts(), ts);
}

// --- Commit ----------------------------------------------------------------------------------

#[test]
fn aborted_writes_invisible() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let mut tx = m.begin();
    tx.update(&m, t, a, row(1, 8)).unwrap();
    tx.insert(&mut m, t, row(2, 8)).unwrap();
    m.abort(tx);
    assert_eq!(m.begin().scan(&m, t).unwrap(), vec![(a, row(1, 0))]);
}

#[test]
fn multi_row_commit_is_atomic() {
    let (mut m, t) = setup();
    let before = m.begin();
    let mut tx = m.begin();
    tx.insert(&mut m, t, row(1, 1)).unwrap();
    tx.insert(&mut m, t, row(2, 2)).unwrap();
    let ts = m.commit(tx).unwrap().unwrap();
    assert!(before.scan(&m, t).unwrap().is_empty());
    assert!(
        m.scan_at(t, rizzdb_core::Timestamp::new(ts.get() - 1))
            .unwrap()
            .is_empty()
    );
    assert_eq!(m.scan_at(t, ts).unwrap().len(), 2);
    assert_eq!(m.begin().scan(&m, t).unwrap().len(), 2);
}

#[test]
fn read_only_commit_never_conflicts() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[1])[..] else {
        unreachable!()
    };
    let reader = m.begin();
    assert_eq!(value_of(&reader, &m, t, 1), Some(0));
    let mut writer = m.begin();
    writer.update(&m, t, a, row(1, 1)).unwrap();
    m.commit(writer).unwrap();
    let ts = m.visible_ts();
    assert_eq!(m.commit(reader), Ok(None));
    assert_eq!(m.visible_ts(), ts, "read-only commit consumes no timestamp");
}

#[test]
fn failed_write_then_commit_keeps_successful_writes() {
    let (mut m, t) = setup();
    seed(&mut m, t, &[1]);
    let mut tx = m.begin();
    let ok = tx.insert(&mut m, t, row(2, 2)).unwrap();
    assert_eq!(
        tx.insert(&mut m, t, row(1, 1)),
        Err(Error::DuplicateKey { table: t })
    );
    assert!(m.commit(tx).unwrap().is_some());
    let rows = m.begin().scan(&m, t).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&(ok, row(2, 2))));
    assert_eq!(value_of(&m.begin(), &m, t, 1), Some(0));
}

// --- Keys ------------------------------------------------------------------------------------

#[test]
fn concurrent_insert_same_key_conflicts() {
    let (mut m, t) = setup();
    let mut t1 = m.begin();
    let mut t2 = m.begin();
    t1.insert(&mut m, t, row(5, 1)).unwrap();
    t2.insert(&mut m, t, row(5, 2)).unwrap();
    m.commit(t1).unwrap();
    assert_eq!(m.commit(t2), Err(key_conflict(t, 5)));
}

#[test]
fn insert_visible_key_is_duplicate() {
    let (mut m, t) = setup();
    seed(&mut m, t, &[5]);
    let mut tx = m.begin();
    assert_eq!(
        tx.insert(&mut m, t, row(5, 1)),
        Err(Error::DuplicateKey { table: t })
    );
}

#[test]
fn key_churned_by_others_after_snapshot_conflicts() {
    let (mut m, t) = setup();
    let mut t1 = m.begin();
    let mut other = m.begin();
    let id = other.insert(&mut m, t, row(5, 1)).unwrap();
    m.commit(other).unwrap();
    let mut other = m.begin();
    other.delete(&m, t, id).unwrap();
    m.commit(other).unwrap();
    t1.insert(&mut m, t, row(5, 2)).unwrap();
    assert_eq!(m.commit(t1), Err(key_conflict(t, 5)));
}

#[test]
fn delete_reinsert_vs_concurrent_update_conflicts_on_row() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[5])[..] else {
        unreachable!()
    };
    let mut t1 = m.begin();
    t1.delete(&m, t, a).unwrap();
    t1.insert(&mut m, t, row(5, 9)).unwrap();
    let mut t2 = m.begin();
    t2.update(&m, t, a, row(5, 1)).unwrap();
    m.commit(t2).unwrap();
    assert_eq!(m.commit(t1), Err(row_conflict(t, a)));
}

#[test]
fn primary_key_change_rejected() {
    let (mut m, t) = setup();
    let [a] = seed(&mut m, t, &[5])[..] else {
        unreachable!()
    };
    let mut tx = m.begin();
    assert_eq!(
        tx.update(&m, t, a, row(6, 0)),
        Err(Error::PrimaryKeyChanged { table: t, row: a })
    );
}

#[test]
fn own_insert_delete_vs_concurrent_insert_is_read_only() {
    let (mut m, t) = setup();
    let mut t1 = m.begin();
    let id = t1.insert(&mut m, t, row(5, 1)).unwrap();
    t1.delete(&m, t, id).unwrap();
    let mut t2 = m.begin();
    t2.insert(&mut m, t, row(5, 2)).unwrap();
    m.commit(t2).unwrap();
    assert_eq!(m.commit(t1), Ok(None));
}

// --- DDL and sequences -----------------------------------------------------------------------

#[test]
fn table_created_after_snapshot_is_invisible() {
    let (mut m, _) = setup();
    let mut old = m.begin();
    let (later, _) = m.create_table(kv("later")).unwrap();
    assert_eq!(
        old.table(&m, "later"),
        Err(Error::UnknownTableName {
            name: "later".to_owned()
        })
    );
    assert_eq!(
        old.scan(&m, later),
        Err(Error::UnknownTable { table: later })
    );
    assert_eq!(
        old.get_by_pk(&m, later, &[Value::Int64(1)]),
        Err(Error::UnknownTable { table: later })
    );
    assert_eq!(
        old.insert(&mut m, later, row(1, 1)),
        Err(Error::UnknownTable { table: later })
    );
    let mut writer = m.begin();
    let id = writer.insert(&mut m, later, row(2, 2)).unwrap();
    m.commit(writer).unwrap();
    assert_eq!(
        old.get(&m, later, id),
        Err(Error::UnknownTable { table: later })
    );
    assert_eq!(
        old.update(&m, later, id, row(2, 3)),
        Err(Error::UnknownTable { table: later })
    );
    assert_eq!(
        old.delete(&m, later, id),
        Err(Error::UnknownTable { table: later })
    );
    let mut new = m.begin();
    assert_eq!(new.table(&m, "later"), Ok(later));
    assert!(new.insert(&mut m, later, row(1, 1)).is_ok());
}

#[test]
fn sequences_not_reused_after_abort() {
    let (mut m, t) = setup();
    let mut aborted = m.begin();
    let first = aborted.insert(&mut m, t, row(1, 1)).unwrap();
    m.abort(aborted);
    let mut tx = m.begin();
    let second = tx.insert(&mut m, t, row(1, 1)).unwrap();
    assert_eq!(second.sequence, first.sequence + 1);
}
