//! Phase 23 (ADR 0029, 0030): ordered secondary indexes through the engine.
//!
//! Item 4 (reference storage): uniqueness at the snapshot and against concurrent commits, NULL
//! tuples, own rows, first-touch old entries, the `index_version` rule, and replay of the
//! entries after a reopen. Indexes are created with the test-only
//! `create_ordered_index_empty` until the online build (items 7a–7b).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, IndexId, Row, RowId, TableDefInput,
    TableId, Value,
};
use nexdb_log::SimVfs;
use nexdb_txn::{Engine, EngineConfig, RowStorage};

/// `people(k Int64 key, email Text NULL, team Int64, score Float64 NULL)`.
fn people() -> TableDefInput {
    let c = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: "people".to_owned(),
        columns: vec![
            c("k", DataType::Int64, false),
            c("email", DataType::Text, true),
            c("team", DataType::Int64, false),
            c("score", DataType::Float64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

const EMAIL: ColumnId = ColumnId::new(1);
const TEAM: ColumnId = ColumnId::new(2);
const SCORE: ColumnId = ColumnId::new(3);

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        ..EngineConfig::default()
    }
}

fn row(k: i64, email: Option<&str>, team: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        email.map_or(Value::Null, Value::text),
        Value::Int64(team),
        Value::Null,
    ])
}

/// An engine with an empty `people` and a unique index on `email` (plus a unique composite
/// one on `(team, score)` when `composite`).
fn engine(vfs: &SimVfs, composite: bool) -> (Engine, TableId, IndexId) {
    let e = Engine::create(Arc::new(vfs.clone()), config(RowStorage::Reference)).unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("people_email", t, vec![EMAIL], true)
        .unwrap();
    if composite {
        e.create_ordered_index_empty("people_team_score", t, vec![TEAM, SCORE], true)
            .unwrap();
    }
    (e, t, i)
}

fn insert(e: &Engine, t: TableId, r: Row) -> Result<RowId, Error> {
    let mut tx = e.begin();
    let id = tx.insert(t, r)?;
    tx.commit()?;
    Ok(id)
}

fn violation(i: IndexId) -> impl Fn(&Error) -> bool {
    move |e| matches!(e, Error::UniqueViolation { index, .. } if *index == i)
}

/// Exit 3: insert, update and patch violations against committed rows; NULLs never conflict;
/// an update that keeps its tuple is not checked.
#[test]
fn uniqueness_at_the_snapshot() {
    let vfs = SimVfs::new(1);
    let (e, t, i) = engine(&vfs, false);
    let a = insert(&e, t, row(1, Some("a"), 0)).unwrap();
    let b = insert(&e, t, row(2, Some("b"), 0)).unwrap();
    let dup = insert(&e, t, row(3, Some("a"), 0)).unwrap_err();
    assert!(violation(i)(&dup), "{dup:?}");
    // NULLs are distinct.
    insert(&e, t, row(4, None, 0)).unwrap();
    insert(&e, t, row(5, None, 0)).unwrap();
    // An update into a taken tuple fails; one keeping its tuple passes.
    let mut tx = e.begin();
    assert!(violation(i)(
        &tx.update(t, b, row(2, Some("a"), 0)).unwrap_err()
    ));
    tx.update(t, b, row(2, Some("b"), 7)).unwrap();
    tx.commit().unwrap();
    // A patch into a taken tuple fails.
    let mut tx = e.begin();
    let err = tx
        .update_columns(t, b, &[(EMAIL, Value::text("a"))])
        .unwrap_err();
    assert!(violation(i)(&err));
    // A patch of another slot is fine.
    tx.update_columns(t, a, &[(TEAM, Value::Int64(3))]).unwrap();
    tx.commit().unwrap();
}

/// Own rows: two own inserts of one tuple, an own insert of a tuple an own update frees, and
/// a delete-then-insert of a committed row's tuple in one transaction.
#[test]
fn uniqueness_against_own_rows() {
    let vfs = SimVfs::new(2);
    let (e, t, i) = engine(&vfs, false);
    let a = insert(&e, t, row(1, Some("a"), 0)).unwrap();
    let mut tx = e.begin();
    tx.insert(t, row(2, Some("x"), 0)).unwrap();
    assert!(violation(i)(
        &tx.insert(t, row(3, Some("x"), 0)).unwrap_err()
    ));
    // Free "a" by an update, then take it with an insert.
    tx.update(t, a, row(1, Some("a2"), 0)).unwrap();
    let four = tx.insert(t, row(4, Some("a"), 0)).unwrap();
    tx.commit().unwrap();
    let mut tx = e.begin();
    // Delete the holder of "a" and insert another row with it.
    tx.delete(t, four).unwrap();
    tx.insert(t, row(5, Some("a"), 0)).unwrap();
    tx.commit().unwrap();
    // An own insert deleted again frees its tuple for a later own insert.
    let mut tx = e.begin();
    let six = tx.insert(t, row(6, Some("y"), 0)).unwrap();
    tx.delete(t, six).unwrap();
    tx.insert(t, row(7, Some("y"), 0)).unwrap();
    tx.commit().unwrap();
}

/// Concurrent takers of one tuple conflict in both commit orders (the recent-change table).
#[test]
fn concurrent_takers_conflict() {
    let vfs = SimVfs::new(3);
    let (e, t, i) = engine(&vfs, false);
    let held = insert(&e, t, row(9, Some("free"), 0)).unwrap();
    for first_inserts in [true, false] {
        let name = if first_inserts { "p" } else { "q" };
        let mut one = e.begin();
        let mut two = e.begin();
        one.insert(t, row(if first_inserts { 10 } else { 20 }, Some(name), 0))
            .unwrap();
        two.update(t, held, row(9, Some(name), 0)).unwrap();
        let (winner, loser) = if first_inserts {
            (one, two)
        } else {
            (two, one)
        };
        winner.commit().unwrap();
        match loser.commit().unwrap_err() {
            Error::WriteConflict {
                target: ConflictTarget::IndexKey { index, .. },
                ..
            } => assert_eq!(index, i),
            other => panic!("expected an index-key conflict, got {other:?}"),
        }
        if !first_inserts {
            // The update moved "free" to "q"; restore for clarity.
            let mut tx = e.begin();
            tx.update(t, held, row(9, Some("free"), 0)).unwrap();
            tx.commit().unwrap();
        }
    }
    // A tuple freed by a commit after the snapshot is still held at it (snapshot isolation).
    let mut taker = e.begin();
    let mut freer = e.begin();
    freer.update(t, held, row(9, Some("elsewhere"), 0)).unwrap();
    freer.commit().unwrap();
    assert!(violation(i)(
        &taker.insert(t, row(30, Some("free"), 0)).unwrap_err()
    ));
}

/// First touch (review round 2, finding 1): update → update → delete, patch → patch and
/// delete-after-update write the committed version's tombstone: afterwards the tuples the row
/// held are free and only the final one is taken.
#[test]
fn old_entries_come_from_the_committed_version() {
    let vfs = SimVfs::new(4);
    let (e, t, i) = engine(&vfs, false);
    let r = insert(&e, t, row(1, Some("v0"), 0)).unwrap();
    let mut tx = e.begin();
    tx.update(t, r, row(1, Some("v1"), 0)).unwrap();
    tx.update(t, r, row(1, Some("v2"), 0)).unwrap();
    tx.delete(t, r).unwrap();
    tx.commit().unwrap();
    for tuple in ["v0", "v1", "v2"] {
        insert(
            &e,
            t,
            row(100 + i64::from(tuple.as_bytes()[1]), Some(tuple), 0),
        )
        .unwrap();
    }
    let p = insert(&e, t, row(2, Some("p0"), 0)).unwrap();
    let mut tx = e.begin();
    tx.update_columns(t, p, &[(EMAIL, Value::text("p1"))])
        .unwrap();
    tx.update_columns(t, p, &[(EMAIL, Value::text("p2"))])
        .unwrap();
    tx.commit().unwrap();
    insert(&e, t, row(3, Some("p0"), 0)).unwrap();
    insert(&e, t, row(4, Some("p1"), 0)).unwrap();
    assert!(violation(i)(
        &insert(&e, t, row(5, Some("p2"), 0)).unwrap_err()
    ));
}

/// The `index_version` rule (ADR 0029 decision 5): a transaction whose snapshot predates an
/// ordered index of its table is refused at commit, deletes included.
#[test]
fn writers_from_before_an_index_are_refused() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(Arc::new(vfs.clone()), config(RowStorage::Reference)).unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (other, _) = e
        .create_table(TableDefInput {
            name: "other".to_owned(),
            ..people()
        })
        .unwrap();
    // Both snapshots predate the index; the writes come after it.
    let mut early = e.begin();
    let mut elsewhere = e.begin();
    e.create_ordered_index_empty("people_email", t, vec![EMAIL], true)
        .unwrap();
    early.insert(t, row(1, Some("a"), 0)).unwrap();
    elsewhere.insert(other, row(1, Some("a"), 0)).unwrap();
    assert_eq!(
        early.commit().unwrap_err(),
        Error::SchemaChanged { table: t }
    );
    // A writer of another table is not affected.
    elsewhere.commit().unwrap();
}

/// The empty create refuses a table that ever allocated a row sequence, a storage without
/// ordered indexes, and the index rules.
#[test]
fn the_empty_create_checks() {
    let vfs = SimVfs::new(6);
    let e = Engine::create(Arc::new(vfs.clone()), config(RowStorage::Reference)).unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let mut tx = e.begin();
    tx.insert(t, row(1, None, 0)).unwrap();
    drop(tx); // aborted: the sequence was allocated anyway
    assert!(matches!(
        e.create_ordered_index_empty("i", t, vec![EMAIL], false),
        Err(Error::InvalidSchema { .. })
    ));
    let (u, _) = e
        .create_table(TableDefInput {
            name: "u".to_owned(),
            ..people()
        })
        .unwrap();
    assert!(matches!(
        e.create_ordered_index_empty("i", u, vec![ColumnId::ZERO], false),
        Err(Error::InvalidSchema { .. })
    ));
    let lsm = Engine::create(Arc::new(SimVfs::new(7)), config(RowStorage::Lsm)).unwrap();
    let (l, _) = lsm.create_table(people()).unwrap();
    assert!(matches!(
        lsm.create_ordered_index_empty("i", l, vec![EMAIL], false),
        Err(Error::Unsupported { .. })
    ));
    // Nothing was written: the next DDL gets the next catalog version without a gap.
    lsm.create_index("b", l, TEAM).unwrap();
}

/// Composite unique index with a nullable `Float64`: NaN duplicates NaN, NULL never does.
#[test]
fn composite_unique_with_floats() {
    let vfs = SimVfs::new(8);
    let (e, t, _) = engine(&vfs, true);
    let with = |k: i64, team: i64, score: Value| {
        Row::new(vec![
            Value::Int64(k),
            Value::Null,
            Value::Int64(team),
            score,
        ])
    };
    insert(&e, t, with(1, 1, Value::float(f64::NAN))).unwrap();
    assert!(matches!(
        insert(&e, t, with(2, 1, Value::float(f64::NAN))),
        Err(Error::UniqueViolation { .. })
    ));
    insert(&e, t, with(3, 2, Value::float(f64::NAN))).unwrap();
    insert(&e, t, with(4, 1, Value::Null)).unwrap();
    insert(&e, t, with(5, 1, Value::Null)).unwrap();
    insert(&e, t, with(6, 1, Value::float(-0.0))).unwrap();
    assert!(matches!(
        insert(&e, t, with(7, 1, Value::float(0.0))),
        Err(Error::UniqueViolation { .. })
    ));
}

/// Replay (ADR 0029 decision 5): after a reopen, the replayed entries enforce the same
/// uniqueness as the live ones (an update's old tuple is free, its new one taken), with the
/// index created both above and below the checkpoint.
#[test]
fn replayed_entries_equal_live_ones() {
    for checkpoint_first in [false, true] {
        let vfs = SimVfs::new(9);
        let (e, t, i) = engine(&vfs, false);
        if checkpoint_first {
            e.checkpoint().unwrap();
        }
        let a = insert(&e, t, row(1, Some("a"), 0)).unwrap();
        insert(&e, t, row(2, Some("b"), 0)).unwrap();
        let mut tx = e.begin();
        tx.update(t, a, row(1, Some("a2"), 0)).unwrap();
        tx.commit().unwrap();
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(RowStorage::Reference)).unwrap();
        insert(&e, t, row(3, Some("a"), 0)).unwrap();
        assert!(violation(i)(
            &insert(&e, t, row(4, Some("a2"), 0)).unwrap_err()
        ));
        assert!(violation(i)(
            &insert(&e, t, row(5, Some("b"), 0)).unwrap_err()
        ));
        // And after a checkpoint of the rows (the index is rebuilt from them at load).
        e.checkpoint().unwrap();
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(RowStorage::Reference)).unwrap();
        assert!(violation(i)(
            &insert(&e, t, row(6, Some("a"), 0)).unwrap_err()
        ));
        insert(&e, t, row(7, Some("c"), 0)).unwrap();
    }
}
