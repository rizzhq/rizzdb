//! Phase 23 (ADR-0029, ADR-0030): ordered secondary indexes through the engine.
//!
//! Item 4 (reference storage): uniqueness at the snapshot and against concurrent commits, NULL
//! tuples, own rows, first-touch old entries, the `index_version` rule, and replay of the
//! entries after a reopen. Indexes are created with the test-only
//! `create_ordered_index_empty` until the online build (items 7a–7b).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, IndexId, Row, RowId, TableDefInput,
    TableId, Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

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

thread_local! {
    /// The storage of new tables in the running test (`on_storages!`).
    static STORAGE: std::cell::Cell<RowStorage> = const { std::cell::Cell::new(RowStorage::Reference) };
}

fn storage() -> RowStorage {
    STORAGE.with(std::cell::Cell::get)
}

/// Item 6b: each test runs on the reference storage, LSM (row-primary) and column-primary
/// tables; `RIZZDB_LSM_TINY` makes the LSM ones flush and compact as they go.
macro_rules! on_storages {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            fn run(s: rizzdb_txn::RowStorage) {
                super::STORAGE.with(|c| c.set(s));
                super::$name();
            }
            #[test]
            fn reference() {
                run(rizzdb_txn::RowStorage::Reference);
            }
            #[test]
            fn lsm() {
                run(rizzdb_txn::RowStorage::Lsm);
            }
            #[test]
            fn column() {
                run(rizzdb_txn::RowStorage::Column);
            }
        }
    )*};
}

fn config(storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        maintenance: rizzdb_txn::Maintenance::Manual,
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
    let e = Engine::create(Arc::new(vfs.clone()), config(storage())).unwrap();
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
///
/// Review of items 1–5 (H1, M2): the same history, plus a delete of an own insert and updates
/// that keep the tuple, then a reopen that replays all of it. The reference storage's debug
/// check compares every applied delta, live and replayed, with the chain's versions, and the
/// replayed index enforces the same tuples.
fn old_entries_come_from_the_committed_version() {
    let vfs = SimVfs::new(4);
    let (e, t, i) = engine(&vfs, false);
    first_touch_history(&e, t, i);
    drop(e);
    let e = Engine::open(Arc::new(vfs.clone()), config(storage())).unwrap();
    for tuple in ["v0", "v1", "v2", "p0", "p1", "p2", "kept"] {
        assert!(
            violation(i)(&insert(&e, t, row(900, Some(tuple), 0)).unwrap_err()),
            "{tuple} is taken after replay"
        );
    }
    for tuple in ["own", "u0"] {
        insert(
            &e,
            t,
            row(901 + i64::from(tuple.as_bytes()[0]), Some(tuple), 0),
        )
        .unwrap();
    }
}

fn first_touch_history(e: &Engine, t: TableId, i: IndexId) {
    // A delete of an own insert writes nothing; an update keeping the tuple has no delta.
    let mut tx = e.begin();
    let own = tx.insert(t, row(50, Some("own"), 0)).unwrap();
    tx.delete(t, own).unwrap();
    tx.commit().unwrap();
    let kept = insert(e, t, row(51, Some("u0"), 0)).unwrap();
    let mut tx = e.begin();
    tx.update(t, kept, row(51, Some("u0"), 7)).unwrap();
    tx.update_columns(t, kept, &[(TEAM, Value::Int64(8))])
        .unwrap();
    tx.commit().unwrap();
    let mut tx = e.begin();
    tx.update_columns(t, kept, &[(EMAIL, Value::text("kept"))])
        .unwrap();
    tx.commit().unwrap();
    let r = insert(e, t, row(1, Some("v0"), 0)).unwrap();
    let mut tx = e.begin();
    tx.update(t, r, row(1, Some("v1"), 0)).unwrap();
    tx.update(t, r, row(1, Some("v2"), 0)).unwrap();
    tx.delete(t, r).unwrap();
    tx.commit().unwrap();
    for tuple in ["v0", "v1", "v2"] {
        insert(
            e,
            t,
            row(100 + i64::from(tuple.as_bytes()[1]), Some(tuple), 0),
        )
        .unwrap();
    }
    let p = insert(e, t, row(2, Some("p0"), 0)).unwrap();
    let mut tx = e.begin();
    tx.update_columns(t, p, &[(EMAIL, Value::text("p1"))])
        .unwrap();
    tx.update_columns(t, p, &[(EMAIL, Value::text("p2"))])
        .unwrap();
    tx.commit().unwrap();
    insert(e, t, row(3, Some("p0"), 0)).unwrap();
    insert(e, t, row(4, Some("p1"), 0)).unwrap();
    assert!(violation(i)(
        &insert(e, t, row(5, Some("p2"), 0)).unwrap_err()
    ));
}

/// The `index_version` rule (ADR-0029 decision 5): a transaction whose snapshot predates an
/// ordered index of its table is refused at commit, deletes included.
fn writers_from_before_an_index_are_refused() {
    let vfs = SimVfs::new(5);
    let e = Engine::create(Arc::new(vfs.clone()), config(storage())).unwrap();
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
fn the_empty_create_checks() {
    let vfs = SimVfs::new(6);
    let e = Engine::create(Arc::new(vfs.clone()), config(storage())).unwrap();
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
    // The insert-only columnar test authority has no ordered indexes.
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Reference,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    cfg.test.columnar_tables = vec!["people".to_owned()];
    let col = Engine::create(Arc::new(SimVfs::new(7)), cfg).unwrap();
    let (l, _) = col.create_table(people()).unwrap();
    assert!(matches!(
        col.create_ordered_index_empty("i", l, vec![EMAIL], false),
        Err(Error::Unsupported { .. })
    ));
    // Nothing was written: the next DDL gets the next catalog version without a gap.
    col.create_index("b", l, TEAM).unwrap();
}

/// Composite unique index with a nullable `Float64`: NaN duplicates NaN, NULL never does.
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

/// Review of item 6a, M1: a table, a checkpoint, an index, a write, a checkpoint, then writes
/// (or none), and a reopen. A full-state table's checkpoint raises its `replay_from` past `T0`, so
/// here the index attaches at open; an LSM table whose small memtable keeps the WAL
/// (`CheckpointTicket::keeps_wal`) keeps the older `replay_from`, and its index attaches when
/// replay passes `T0` (`RecoveredTable::pending`): item 6b runs this test on LSM storage. The
/// replayed entries enforce what the live ones did.
fn an_index_above_replay_from_attaches_at_its_creation() {
    for later_writes in [true, false] {
        let vfs = SimVfs::new(10);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage())).unwrap();
        let (t, _) = e.create_table(people()).unwrap();
        e.checkpoint().unwrap(); // the table's component: replay_from = this checkpoint
        let (i, _) = e
            .create_ordered_index_empty("people_email", t, vec![EMAIL], true)
            .unwrap();
        // A small LSM memtable keeps the WAL at this checkpoint (its replay_from stays below
        // T0); a full-state table is written and raised.
        insert(&e, t, row(0, Some("z"), 0)).unwrap();
        e.checkpoint().unwrap();
        if later_writes {
            let a = insert(&e, t, row(1, Some("a"), 0)).unwrap();
            let b = insert(&e, t, row(2, Some("b"), 0)).unwrap();
            insert(&e, t, row(3, Some("c"), 0)).unwrap();
            let mut tx = e.begin();
            tx.update(t, a, row(1, Some("a2"), 0)).unwrap();
            tx.delete(t, b).unwrap();
            tx.commit().unwrap();
        }
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(storage())).unwrap();
        assert!(violation(i)(
            &insert(&e, t, row(9, Some("z"), 0)).unwrap_err()
        ));
        if later_writes {
            for taken in ["a2", "c"] {
                assert!(violation(i)(
                    &insert(&e, t, row(10, Some(taken), 0)).unwrap_err()
                ));
            }
            insert(&e, t, row(11, Some("a"), 0)).unwrap();
            insert(&e, t, row(12, Some("b"), 0)).unwrap();
        } else {
            insert(&e, t, row(11, Some("a"), 0)).unwrap();
            assert!(violation(i)(
                &insert(&e, t, row(12, Some("a"), 0)).unwrap_err()
            ));
        }
        // And through a checkpoint of the rows and another reopen.
        e.checkpoint().unwrap();
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(storage())).unwrap();
        assert!(violation(i)(
            &insert(&e, t, row(13, Some("a"), 0)).unwrap_err()
        ));
    }
}

/// Replay (ADR-0029 decision 5): after a reopen, the replayed entries enforce the same
/// uniqueness as the live ones (an update's old tuple is free, its new one taken), with the
/// index created both above and below the checkpoint.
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
        let e = Engine::open(Arc::new(vfs.clone()), config(storage())).unwrap();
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
        let e = Engine::open(Arc::new(vfs.clone()), config(storage())).unwrap();
        assert!(violation(i)(
            &insert(&e, t, row(6, Some("a"), 0)).unwrap_err()
        ));
        insert(&e, t, row(7, Some("c"), 0)).unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// Item 5: index reads (reference storage)
// ---------------------------------------------------------------------------------------------

/// The rows of a scan with `email` in `[lo, hi)` and non-NULL, sorted by `(email, RowId)`.
fn filtered(tx: &rizzdb_txn::Txn<'_>, t: TableId, lo: &str, hi: &str) -> Vec<(RowId, Row)> {
    let mut rows: Vec<(RowId, Row)> = tx
        .scan(t)
        .unwrap()
        .into_iter()
        .filter(|(_, r)| match &r.values()[1] {
            Value::Text(s) => s.as_ref() >= lo && s.as_ref() < hi,
            _ => false,
        })
        .collect();
    rows.sort_by(|a, b| (&a.1.values()[1], a.0).cmp(&(&b.1.values()[1], b.0)));
    rows
}

fn email_range(e: &Engine, i: IndexId, lo: &str, hi: &str) -> rizzdb_core::KeyRange {
    let _ = (e, i);
    let col = rizzdb_core::IndexColumn {
        data_type: DataType::Text,
        nullable: true,
        desc: false,
    };
    rizzdb_core::KeyRange::index(
        &[col],
        &[],
        std::ops::Bound::Included(&Value::text(lo)),
        std::ops::Bound::Excluded(&Value::text(hi)),
    )
    .unwrap()
}

/// Exit 6 (reference): `index_range` equals a filtered, sorted scan after random writes, with
/// and without a write set to overlay, with limits; `index_entries` is the same without rows.
fn index_reads_equal_a_filtered_scan() {
    use rand::{Rng, SeedableRng};
    rizzdb_model::seed::for_each_seed(4, |seed| {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
        let vfs = SimVfs::new(seed);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage())).unwrap();
        let (t, _) = e.create_table(people()).unwrap();
        let (i, _) = e
            .create_ordered_index_empty("email_any", t, vec![EMAIL], false)
            .unwrap();
        let mut ids: Vec<RowId> = Vec::new();
        let email = |rng: &mut rand_chacha::ChaCha8Rng| -> Option<String> {
            (rng.random_range(0..5) != 0).then(|| format!("m{:02}", rng.random_range(0..30)))
        };
        for round in 0..40 {
            let mut tx = e.begin();
            for _ in 0..rng.random_range(1..6) {
                match rng.random_range(0..4) {
                    0 | 1 => ids.push(
                        tx.insert(
                            t,
                            row(round * 10 + ids.len() as i64, email(&mut rng).as_deref(), 0),
                        )
                        .unwrap(),
                    ),
                    2 if !ids.is_empty() => {
                        let id = ids[rng.random_range(0..ids.len())];
                        if let Some(old) = tx.get(t, id).unwrap() {
                            let mut v = old.values().to_vec();
                            v[1] = email(&mut rng).map_or(Value::Null, |s| Value::text(&s));
                            tx.update(t, id, Row::new(v)).unwrap();
                        }
                    }
                    3 if !ids.is_empty() => {
                        let id = ids[rng.random_range(0..ids.len())];
                        if tx.get(t, id).unwrap().is_some() {
                            tx.delete(t, id).unwrap();
                        }
                    }
                    _ => {}
                }
            }
            // Check inside the transaction (overlay) every few rounds, then commit.
            let (lo, hi) = (format!("m{:02}", rng.random_range(0..30)), "m2".to_owned());
            let (lo, hi) = if lo < hi {
                (lo, hi)
            } else {
                ("m".to_owned(), lo)
            };
            let range = email_range(&e, i, &lo, &hi);
            let expect = filtered(&tx, t, &lo, &hi);
            assert_eq!(
                tx.index_range(i, &range, None).unwrap(),
                expect,
                "seed {seed}"
            );
            let n = rng.random_range(0..4);
            assert_eq!(
                tx.index_range(i, &range, Some(n)).unwrap(),
                expect.iter().take(n).cloned().collect::<Vec<_>>()
            );
            let entries = tx.index_entries(i, &range, None).unwrap();
            assert_eq!(
                entries,
                expect
                    .iter()
                    .map(|(id, r)| (vec![r.values()[1].clone()], *id))
                    .collect::<Vec<_>>()
            );
            if rng.random_range(0..5) == 0 {
                drop(tx);
            } else {
                tx.commit().unwrap();
            }
        }
    });
}

/// `get_by_unique`, the refusals of a bitmap index and of a non-unique index, and a reopen
/// with the index (replay attaches it).
fn unique_gets_and_refusals() {
    let vfs = SimVfs::new(10);
    let (e, t, i) = engine(&vfs, false);
    let a = insert(&e, t, row(1, Some("a"), 0)).unwrap();
    let tx = e.begin_read_only();
    let got = tx.get_by_unique(i, &[Value::text("a")]).unwrap().unwrap();
    assert_eq!(got.0, a);
    assert_eq!(tx.get_by_unique(i, &[Value::text("b")]).unwrap(), None);
    assert!(tx.get_by_unique(i, &[Value::Null]).is_err());
    // An own insert is found; a bitmap index refuses the ordered reads and vice versa.
    let mut tx = e.begin();
    let b = tx.insert(t, row(2, Some("b"), 4)).unwrap();
    assert_eq!(
        tx.get_by_unique(i, &[Value::text("b")]).unwrap().unwrap().0,
        b
    );
    tx.commit().unwrap();
    let (bitmap, _) = e.create_index("team", t, TEAM).unwrap();
    let tx = e.begin_read_only();
    let all = rizzdb_core::KeyRange::all();
    assert!(matches!(
        tx.index_range(bitmap, &all, None),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        tx.index_lookup(i, &Value::text("a")),
        Err(Error::Unsupported { .. })
    ));
    drop(tx);
    let vfs2 = SimVfs::new(11);
    let e2 = Engine::create(Arc::new(vfs2.clone()), config(storage())).unwrap();
    let (t2, _) = e2.create_table(people()).unwrap();
    let (any, _) = e2
        .create_ordered_index_empty("team_any", t2, vec![TEAM], false)
        .unwrap();
    assert!(matches!(
        e2.begin_read_only().get_by_unique(any, &[Value::Int64(1)]),
        Err(Error::Unsupported { .. })
    ));
    // Reopen: the index is attached and answers.
    drop(e);
    let e = Engine::open(Arc::new(vfs.clone()), config(storage())).unwrap();
    let tx = e.begin_read_only();
    assert_eq!(
        tx.get_by_unique(i, &[Value::text("a")]).unwrap().unwrap().0,
        a
    );
    assert_eq!(tx.index_range(i, &all, None).unwrap().len(), 2);
}

// ---------------------------------------------------------------------------------------------
// Item 6b: index trees of LSM tables
// ---------------------------------------------------------------------------------------------

/// Index trees flush, compact and reopen with their table: after flushes (several level-0 runs
/// of every tree), a compaction and a reopen from the manifest alone (the WAL truncated by the
/// checkpoints), the index reads equal a filtered scan; a probe of an absent tuple is answered
/// by the runs' prefix filters (filter negatives counted).
#[test]
fn lsm_index_trees_flush_compact_and_reopen() {
    let vfs = SimVfs::new(21);
    let e = Engine::create(Arc::new(vfs.clone()), config(RowStorage::Lsm)).unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("people_email", t, vec![EMAIL], true)
        .unwrap();
    let mut ids = Vec::new();
    for round in 0..4i64 {
        let mut tx = e.begin();
        for k in 0..50 {
            let key = round * 100 + k;
            let email = format!("m{:03}", (key * 7) % 1000);
            ids.push(tx.insert(t, row(key, Some(&email), round)).unwrap());
        }
        tx.commit().unwrap();
        // Updates and deletes of earlier rounds' rows: tombstones in later runs.
        if round > 0 {
            let mut tx = e.begin();
            let r = ids[usize::try_from(round).unwrap() * 3];
            tx.update_columns(t, r, &[(EMAIL, Value::text(&format!("u{round}")))])
                .unwrap();
            tx.delete(t, ids[usize::try_from(round).unwrap() * 5])
                .unwrap();
            tx.commit().unwrap();
        }
        e.checkpoint_flushing().unwrap();
    }
    let status = e.lsm_status(t).unwrap();
    assert_eq!(status.index_trees, 1);
    assert!(status.index_runs >= 2, "{status:?}");
    let check = |e: &Engine| {
        let tx = e.begin_read_only();
        let want: Vec<RowId> = filtered(&tx, t, "", "\u{10ffff}")
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let got: Vec<RowId> = tx
            .index_entries(i, &email_range(e, i, "", "\u{10ffff}"), None)
            .unwrap()
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        assert_eq!(got, want);
        assert_eq!(
            tx.get_by_unique(i, &[Value::text("u2")])
                .unwrap()
                .map(|(id, _)| id),
            Some(ids[6])
        );
    };
    check(&e);
    while e.lsm_compact(t).unwrap() {}
    check(&e);
    // The uniqueness probe of a new tuple (`index_probe`) skips runs by their filters.
    let before = e.lsm_cache_stats().filter_negatives;
    insert(&e, t, row(5_000, Some("m0001"), 0)).unwrap();
    assert!(
        e.lsm_cache_stats().filter_negatives > before,
        "a prefix filter skipped a run"
    );
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(Arc::new(vfs.clone()), config(RowStorage::Lsm)).unwrap();
    check(&e);
    assert!(violation(i)(
        &insert(&e, t, row(9_999, Some("u3"), 0)).unwrap_err()
    ));
}

on_storages!(
    uniqueness_at_the_snapshot,
    uniqueness_against_own_rows,
    concurrent_takers_conflict,
    old_entries_come_from_the_committed_version,
    writers_from_before_an_index_are_refused,
    the_empty_create_checks,
    composite_unique_with_floats,
    an_index_above_replay_from_attaches_at_its_creation,
    replayed_entries_equal_live_ones,
    index_reads_equal_a_filtered_scan,
    unique_gets_and_refusals,
    projected_keep_reads_equal_projected_rows,
);

/// Phase 61 (ISS-0036): `index_range_keep_columns` returns the columns `index_range_keep`'s rows
/// hold, in `RowId` order, for every `keep`, with the write set's inserts, updates and deletes
/// overlaid, and only the row ids when no column is asked (`COUNT(*)`).
fn projected_keep_reads_equal_projected_rows() {
    let vfs = SimVfs::new(61);
    let (e, t, _) = engine(&vfs, false);
    let (team_ix, _) = e
        .create_ordered_index_empty("people_team", t, vec![TEAM], false)
        .unwrap();
    let mut ids = Vec::new();
    for k in 0..60_i64 {
        let email = format!("p{k}@x");
        ids.push(insert(&e, t, row(k, Some(&email), k % 4)).unwrap());
    }
    let mut tx = e.begin();
    tx.insert(t, row(100, Some("new1@x"), 2)).unwrap();
    tx.insert(t, row(101, None, 0)).unwrap();
    tx.update(t, ids[3], row(3, Some("moved@x"), 0)).unwrap();
    tx.update(t, ids[8], row(8, Some("p8@x"), 3)).unwrap();
    tx.delete(t, ids[5]).unwrap();
    tx.delete(t, ids[12]).unwrap();
    let all = rizzdb_core::KeyRange::all();
    let keeps = [
        rizzdb_txn::IndexKeep::All,
        rizzdb_txn::IndexKeep::First { n: 7, tie: 0..1 },
        rizzdb_txn::IndexKeep::Last { n: 9, tie: 0..1 },
        rizzdb_txn::IndexKeep::First { n: 0, tie: 0..1 },
    ];
    let def = tx.table_def(t).unwrap();
    for keep in &keeps {
        for columns in [vec![EMAIL, TEAM], vec![TEAM], Vec::new()] {
            let mut rows = tx.index_range_keep(team_ix, &all, keep).unwrap();
            rows.sort_by_key(|(id, _)| *id);
            let batch = tx
                .index_range_keep_columns(team_ix, &all, keep, &columns)
                .unwrap();
            assert_eq!(
                batch.row_ids,
                rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                "{keep:?} {columns:?}"
            );
            assert_eq!(batch.columns.len(), columns.len());
            for (j, c) in columns.iter().enumerate() {
                let want: Vec<Value> = rows.iter().map(|(_, r)| r.slot(&def, *c).clone()).collect();
                let got: Vec<Value> = (0..batch.row_ids.len())
                    .map(|r| batch.columns[j].get(r))
                    .collect();
                assert_eq!(got, want, "{keep:?} column {c:?}");
            }
        }
    }
}

/// Item 13 (found by the `lsm-reads` index kinds): a limited index read over a long prefix
/// reads about the blocks its `limit` entries need, not a work batch of entries (it asked
/// the storage for a whole batch per chunk, ~10 × the entries of a limit of 100).
#[test]
fn a_limited_index_read_reads_only_what_it_returns() {
    let e = Engine::create(
        Arc::new(SimVfs::new(13)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    for chunk in (0..20_000i64).collect::<Vec<_>>().chunks(1_000) {
        let mut tx = e.begin();
        for k in chunk {
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(*k),
                    Value::text(&format!("person-{k:08}@example.org")),
                    Value::Int64(1),
                    Value::Null,
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let (i, _) = e
        .create_ordered_index("p_team_email", t, vec![TEAM, EMAIL], false)
        .unwrap();
    e.wait_index_ready(i, std::time::Duration::from_secs(60))
        .unwrap();
    e.checkpoint_flushing().unwrap();
    let tx = e.begin_read_only();
    let def = tx.table_def(t).unwrap();
    let cols = [
        rizzdb_core::IndexColumn::of(&def, TEAM),
        rizzdb_core::IndexColumn::of(&def, EMAIL),
    ];
    let range = rizzdb_core::KeyRange::index_prefix(&cols, &[Value::Int64(1)]).unwrap();
    let blocks = |e: &Engine| {
        let c = e.lsm_cache_stats();
        c.hits + c.misses
    };
    let before = blocks(&e);
    assert_eq!(tx.index_entries(i, &range, Some(10)).unwrap().len(), 10);
    let limited = blocks(&e) - before;
    let before = blocks(&e);
    assert_eq!(
        tx.index_entries(i, &range, Some(1_000)).unwrap().len(),
        1_000
    );
    let thousand = blocks(&e) - before;
    assert!(
        limited * 4 <= thousand,
        "10 entries touched {limited} blocks, 1 000 touched {thousand}"
    );
}

/// Review of items 12–13 (M2): a unique point read over a churned tuple (300 earlier owners,
/// each deleted, their entries tombstones across several runs) walks the dead keys in chunks
/// that grow, not one seek per dead key.
#[test]
fn a_point_read_over_a_churned_tuple_does_not_seek_per_dead_key() {
    let e = Engine::create(
        Arc::new(SimVfs::new(14)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("p_email", t, vec![EMAIL], true)
        .unwrap();
    let row = |k: i64| {
        Row::new(vec![
            Value::Int64(k),
            Value::text("churned@example.org"),
            Value::Int64(1),
            Value::Null,
        ])
    };
    let mut last = None;
    for n in 0..300 {
        let mut tx = e.begin();
        if let Some(id) = last {
            tx.delete(t, id).unwrap();
        }
        last = Some(tx.insert(t, row(n)).unwrap());
        tx.commit().unwrap();
        if n % 50 == 49 {
            e.lsm_freeze(t).unwrap();
            while e.lsm_flush(t).unwrap() {}
        }
    }
    let tx = e.begin_read_only();
    let blocks = |e: &Engine| {
        let c = e.lsm_cache_stats();
        c.hits + c.misses
    };
    let before = blocks(&e);
    let found = tx
        .get_by_unique(i, &[Value::text("churned@example.org")])
        .unwrap();
    let touched = blocks(&e) - before;
    assert_eq!(found.map(|(id, _)| id), last);
    assert!(touched < 150, "{touched} blocks touched for one point read");
}

/// Phase 24 item 1 (Phase 23 review, L1): after a full chunk a limited read's ask returns to
/// the entries it still needs. Reference storage (its walk is exact): `team = 1` holds five
/// dead entries (rows moved to team 2), then ten rows this transaction rewrote (so a full
/// chunk of them commits nothing), then committed rows. With `limit 5` the read asks 5 (all
/// dead: short, so the ask doubles), 10 (full, all own rows), then 5 again: 20 entries,
/// where a doubled ask that never shrinks asked 25 (`IndexStats::ordered_entries_asked`).
#[test]
fn a_limited_read_asks_for_its_need_after_a_full_chunk() {
    let e = Engine::create(Arc::new(SimVfs::new(24)), config(RowStorage::Reference)).unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("p_team", t, vec![TEAM], false)
        .unwrap();
    let row = |k: i64, email: &str, team: i64| {
        Row::new(vec![
            Value::Int64(k),
            Value::text(email),
            Value::Int64(team),
            Value::Null,
        ])
    };
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..25)
        .map(|k| tx.insert(t, row(k, "a", 1)).unwrap())
        .collect();
    tx.commit().unwrap();
    let mut tx = e.begin();
    for (k, id) in ids.iter().enumerate().take(5) {
        tx.update(t, *id, row(i64::try_from(k).unwrap(), "a", 2))
            .unwrap();
    }
    tx.commit().unwrap();
    let mut tx = e.begin();
    for (k, id) in ids.iter().enumerate().skip(5).take(10) {
        tx.update(t, *id, row(i64::try_from(k).unwrap(), "b", 1))
            .unwrap();
    }
    let team = rizzdb_core::IndexColumn {
        data_type: DataType::Int64,
        nullable: false,
        desc: false,
    };
    let range = rizzdb_core::KeyRange::index(
        &[team],
        &[Value::Int64(1)],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap();
    let asked = || {
        e.index_stats()
            .ordered_entries_asked
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before = asked();
    let got = tx.index_range(i, &range, Some(5)).unwrap();
    assert_eq!(asked() - before, 5 + 10 + 5, "entries asked of the storage");
    // The first five in index order are this transaction's own rows 5..10.
    let got: Vec<RowId> = got.into_iter().map(|(id, _)| id).collect();
    assert_eq!(got, ids[5..10].to_vec());
}

/// The index range over every `Int64` tuple.
fn all_teams() -> rizzdb_core::KeyRange {
    let col = rizzdb_core::IndexColumn {
        data_type: DataType::Int64,
        nullable: false,
        desc: false,
    };
    rizzdb_core::KeyRange::index(
        &[col],
        &[],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap()
}

/// Phase 30a item 15: in a debug build an ordered-index read rechecks each committed row's
/// entry against the entry it read. Under `TestHooks::skip_index_tombstones` an update leaves
/// the row's old entry behind; a range read over the old tuple finds the entry of an untouched
/// row, then the old entry and its row (now outside the range), and must panic as an engine
/// bug naming that row instead of returning it (batch C review, finding 4: not the first row).
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "names row")]
fn an_ordered_read_rechecks_the_entry_of_each_row() {
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            test: rizzdb_txn::TestHooks {
                skip_index_tombstones: true,
                ..rizzdb_txn::TestHooks::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("people_team", t, vec![TEAM], false)
        .unwrap();
    insert(&e, t, row(1, None, 1)).unwrap(); // its entry is right, and first in the range
    let id = insert(&e, t, row(2, None, 5)).unwrap();
    let mut tx = e.begin();
    tx.update(t, id, row(2, None, 9)).unwrap();
    tx.commit().unwrap();
    let col = rizzdb_core::IndexColumn {
        data_type: DataType::Int64,
        nullable: false,
        desc: false,
    };
    let range = rizzdb_core::KeyRange::index(
        &[col],
        &[],
        std::ops::Bound::Included(&Value::Int64(0)),
        std::ops::Bound::Excluded(&Value::Int64(7)),
    )
    .unwrap();
    let rows = e.begin_read_only().index_range(i, &range, None).unwrap();
    panic!("the read returned {rows:?}, a row whose team is 9");
}

/// Phase 30a item 15 (batch C review, finding 3): a read whose pin is excluded between its
/// entry read and its row fetch, followed by a flush at the raised horizon, fetches a row
/// whose entry is not the one it read. The read guard's contract is `SnapshotTooOld`; the
/// recheck must not panic first.
#[test]
fn an_ordered_read_under_an_excluded_pin_is_too_old() {
    let clock = rizzdb_txn::SimClock::new();
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            clock: clock.clone(),
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(people()).unwrap();
    let (i, _) = e
        .create_ordered_index_empty("people_team", t, vec![TEAM], false)
        .unwrap();
    let id = insert(&e, t, row(1, None, 5)).unwrap(); // v0: team 5
    assert!(e.lsm_freeze(t).unwrap());
    assert!(e.lsm_flush(t).unwrap()); // v0 in a run
    let mut tx = e.begin();
    tx.update(t, id, row(1, None, 7)).unwrap(); // v1: team 7
    tx.commit().unwrap();
    let reader = e.begin(); // reads v1
    let mut tx = e.begin();
    tx.update(t, id, row(1, None, 9)).unwrap(); // v2: team 9
    tx.commit().unwrap();
    e.set_index_read_probe(Some(Arc::new(move |e: &rizzdb_txn::EngineInner| {
        // A concurrent GC excludes the reader's read-write pin (past its age limit) and raises
        // the horizon; the storage task then freezes and flushes at that horizon.
        clock.advance(std::time::Duration::from_secs(16 * 60));
        e.gc();
        assert!(e.lsm_freeze(t).unwrap());
        assert!(e.lsm_flush(t).unwrap());
    })));
    let got = reader.index_range(i, &all_teams(), None);
    assert!(
        matches!(got, Err(Error::SnapshotTooOld { requested, .. }) if requested == reader.snapshot().read_ts),
        "{got:?}"
    );
}
