//! Composite primary keys through the engine (docs/internals/storage-and-wal.md) on the
//! reference, LSM and column-primary storages: insert, `get_by_pk`, delete, `DuplicateKey`, the
//! key conflict of two concurrent inserts of one key (`ConflictTarget::Key`), full and prefix
//! key ranges (with the transaction's own writes), `PrimaryKeyChanged`, and the same reads
//! after a flush, a checkpoint and a reopen.

#![allow(clippy::unwrap_used)]

use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, Key, KeyRange, Row, RowId, TableDef,
    TableDefInput, TableId, Value,
};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

const STORAGES: [RowStorage; 3] = [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column];

/// `lines(order Int64, sku Text, day Date, qty Int64)` keyed `(order, sku, day)`: an integer, a
/// terminated text component and a date, in an order that is not the slot order.
fn lines() -> TableDefInput {
    let c = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("lines"),
        columns: vec![
            c("qty", DataType::Int64),
            c("order", DataType::Int64),
            c("sku", DataType::Text),
            c("day", DataType::Date),
        ],
        primary_key: vec![ColumnId::new(1), ColumnId::new(2), ColumnId::new(3)],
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

fn day(d: i32) -> Value {
    Value::date_days(d).unwrap()
}

fn key(order: i64, sku: &str, d: i32) -> [Value; 3] {
    [Value::Int64(order), Value::text(sku), day(d)]
}

fn row(order: i64, sku: &str, d: i32, qty: i64) -> Row {
    let [o, s, d] = key(order, sku, d);
    Row::new(vec![Value::Int64(qty), o, s, d])
}

/// The keys of the test rows: shared prefixes, text with NULs and the empty string.
const KEYS: [(i64, &str, i32); 9] = [
    (1, "a", 0),
    (1, "a", -3),
    (1, "a\0", 0),
    (1, "", 5),
    (2, "a", 0),
    (2, "b\0b", 1),
    (-1, "z", 0),
    (3, "a", 0),
    (2, "b", 1),
];

/// The value tuple of a row's key, in key order.
fn tuple(r: &Row) -> Vec<Value> {
    vec![
        r.values()[1].clone(),
        r.values()[2].clone(),
        r.values()[3].clone(),
    ]
}

/// The rows of `KEYS` whose key tuple `keep` admits, in key (tuple) order.
fn expected(keep: impl Fn(&[Value]) -> bool) -> Vec<Vec<Value>> {
    let mut want: Vec<Vec<Value>> = KEYS
        .iter()
        .map(|(o, s, d)| key(*o, s, *d).to_vec())
        .filter(|k| keep(k))
        .collect();
    want.sort();
    want
}

fn range(def: &TableDef, lower: Bound<&[Value]>, upper: Bound<&[Value]>) -> KeyRange {
    KeyRange::from_values(def, lower, upper).unwrap()
}

/// The reads of the test plan on a committed table holding `KEYS`.
fn check_reads(e: &Engine, t: TableId, storage: RowStorage) {
    let tx = e.begin_read_only();
    let def = tx.table_def(t).unwrap();
    for (o, s, d) in KEYS {
        let (_, r) = tx.get_by_pk(t, &key(o, s, d)).unwrap().unwrap();
        assert_eq!(r, row(o, s, d, o * 10 + i64::from(d)), "{storage:?}");
    }
    assert_eq!(tx.get_by_pk(t, &key(1, "a\0\0", 0)).unwrap(), None);
    let scan = |r: &KeyRange| -> Vec<Vec<Value>> {
        tx.scan_range(t, r)
            .unwrap()
            .iter()
            .map(|(_, r)| tuple(r))
            .collect()
    };
    assert_eq!(
        scan(&KeyRange::all()),
        expected(|_| true),
        "{storage:?} all"
    );
    let one = [Value::Int64(1)];
    assert_eq!(
        scan(&KeyRange::prefix(&def, &one).unwrap()),
        expected(|k| k[0] == one[0]),
        "{storage:?} prefix (1)"
    );
    let two = [Value::Int64(2), Value::text("b")];
    assert_eq!(
        scan(&KeyRange::prefix(&def, &two).unwrap()),
        expected(|k| k[..2] == two),
        "{storage:?} prefix (2, 'b') excludes (2, 'b\\0b')"
    );
    // Bounds on prefixes of every length and kind against the tuple filter.
    let a = [Value::Int64(1), Value::text("a")];
    let full = key(2, "a", 0);
    for (lower, upper) in [
        (Excluded(&a[..]), Unbounded),
        (Included(&a[..1]), Excluded(&full[..])),
        (Excluded(&one[..]), Included(&full[..2])),
        (Unbounded, Excluded(&a[..])),
    ] {
        let keep = |k: &[Value]| {
            let above = match lower {
                Unbounded => true,
                Included(p) => k[..p.len()] >= *p,
                Excluded(p) => k[..p.len()] > *p,
            };
            let below = match upper {
                Unbounded => true,
                Included(p) => k[..p.len()] <= *p,
                Excluded(p) => k[..p.len()] < *p,
            };
            above && below
        };
        assert_eq!(
            scan(&range(&def, lower, upper)),
            expected(keep),
            "{storage:?} {lower:?} {upper:?}"
        );
    }
}

#[test]
fn composite_keys_on_every_storage() {
    for storage in STORAGES {
        let vfs = SimVfs::new(3);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let e = Engine::create(shared.clone(), config(storage)).unwrap();
        let (t, _) = e.create_table(lines()).unwrap();
        let def = e.begin().table_def(t).unwrap();
        assert_eq!(def.primary_key.len(), 3);
        let mut tx = e.begin();
        for (o, s, d) in KEYS {
            tx.insert(t, row(o, s, d, o * 10 + i64::from(d))).unwrap();
        }
        // Uniqueness in the transaction's own writes: the whole key, not a prefix.
        assert_eq!(
            tx.insert(t, row(1, "a", 0, 0)),
            Err(Error::DuplicateKey { table: t })
        );
        tx.insert(t, row(1, "a", 1, 7)).unwrap();
        let (own, _) = tx.get_by_pk(t, &key(1, "a", 1)).unwrap().unwrap();
        tx.delete(t, own).unwrap();
        tx.commit().unwrap();
        check_reads(&e, t, storage);

        // Uniqueness against committed rows; key errors of `get_by_pk`.
        let mut tx = e.begin();
        assert_eq!(
            tx.insert(t, row(2, "b\0b", 1, 0)),
            Err(Error::DuplicateKey { table: t })
        );
        assert!(matches!(
            tx.get_by_pk(t, &key(1, "a", 0)[..2]),
            Err(Error::ArityMismatch {
                expected: 3,
                actual: 2
            })
        ));
        assert_eq!(
            tx.get_by_pk(t, &[Value::Int64(1), Value::Int64(2), day(0)]),
            Err(Error::TypeMismatch {
                column: ColumnId::new(2)
            })
        );
        // The key must not change; the other columns may.
        let (id, _) = tx.get_by_pk(t, &key(3, "a", 0)).unwrap().unwrap();
        assert_eq!(
            tx.update(t, id, row(3, "a", 1, 30)),
            Err(Error::PrimaryKeyChanged { table: t, row: id })
        );
        tx.update(t, id, row(3, "a", 0, 30)).unwrap();
        // Own writes in a range: an insert and a delete inside the prefix.
        tx.insert(t, row(1, "b", 0, 10)).unwrap();
        let (gone, _) = tx.get_by_pk(t, &key(1, "a\0", 0)).unwrap().unwrap();
        tx.delete(t, gone).unwrap();
        let in_one: Vec<Vec<Value>> = tx
            .scan_range(t, &KeyRange::prefix(&def, &[Value::Int64(1)]).unwrap())
            .unwrap()
            .iter()
            .map(|(_, r)| tuple(r))
            .collect();
        let mut want = expected(|k| k[0] == Value::Int64(1));
        want.retain(|k| *k != key(1, "a\0", 0).to_vec());
        want.push(key(1, "b", 0).to_vec());
        want.sort();
        assert_eq!(in_one, want, "{storage:?} own writes");
        tx.abort();

        // The key conflict of two concurrent inserts of one composite key.
        let (mut a, mut b) = (e.begin(), e.begin());
        a.insert(t, row(4, "k", 2, 1)).unwrap();
        b.insert(t, row(4, "k", 2, 2)).unwrap();
        a.insert(t, row(4, "k", 3, 1)).unwrap();
        a.commit().unwrap();
        assert_eq!(
            b.commit(),
            Err(Error::WriteConflict {
                table: t,
                target: ConflictTarget::Key(Key::encode(&def, &key(4, "k", 2)).unwrap()),
            }),
            "{storage:?}"
        );
        // A key that shares only a prefix does not conflict.
        let mut c = e.begin();
        c.insert(t, row(4, "k", 4, 1)).unwrap();
        c.commit().unwrap();
        let mut tx = e.begin();
        for d in 2..=4 {
            let (id, _) = tx.get_by_pk(t, &key(4, "k", d)).unwrap().unwrap();
            tx.delete(t, id).unwrap();
        }
        tx.commit().unwrap();

        // Through storage maintenance, a checkpoint and a reopen.
        e.maintain_storage();
        e.checkpoint().unwrap();
        check_reads(&e, t, storage);
        drop(e);
        let e = Engine::open(shared, config(storage)).unwrap();
        check_reads(&e, t, storage);
        let tx = e.begin_read_only();
        assert_eq!(
            tx.scan(t).unwrap().len(),
            KEYS.len(),
            "{storage:?}: {:?}",
            tx.scan(t)
                .unwrap()
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<RowId>>()
        );
    }
}

/// Review of items 7b–7d (finding 1): composite keys through WAL replay, without a checkpoint
/// before the reopen: a `(Text, Int64)` key inserted, carried through storage maintenance,
/// deleted and inserted again (so replay validates the delete's freed key and the LSM key tree
/// replays the delete and the new owner), then point reads, ranges with excluded and included
/// text-prefix bounds (`"a"` against `"a\0"`), `DuplicateKey` and a NULL key component.
#[test]
fn composite_keys_through_wal_replay() {
    let c = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    let input = TableDefInput {
        name: rizzdb_core::ObjectName::in_public("kv"),
        columns: vec![
            c("n", DataType::Int64),
            c("s", DataType::Text),
            c("v", DataType::Int64),
        ],
        primary_key: vec![ColumnId::new(1), ColumnId::ZERO],
    };
    let r =
        |s: &str, n: i64, v: i64| Row::new(vec![Value::Int64(n), Value::text(s), Value::Int64(v)]);
    let k = |s: &str, n: i64| [Value::text(s), Value::Int64(n)];
    let all = [
        ("a", 1),
        ("a", 2),
        ("a\0", 1),
        ("a\0b", 0),
        ("", 7),
        ("b", -1),
    ];
    for storage in STORAGES {
        let vfs = SimVfs::new(9);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let e = Engine::create(shared.clone(), config(storage)).unwrap();
        let (t, _) = e.create_table(input.clone()).unwrap();
        let mut tx = e.begin();
        for (s, n) in all {
            tx.insert(t, r(s, n, 0)).unwrap();
        }
        tx.commit().unwrap();
        e.maintain_storage();
        // Delete one key and insert it again (a new row), then change another row's value.
        let mut tx = e.begin();
        let (old, _) = tx.get_by_pk(t, &k("a\0", 1)).unwrap().unwrap();
        tx.delete(t, old).unwrap();
        tx.commit().unwrap();
        let mut tx = e.begin();
        let again = tx.insert(t, r("a\0", 1, 5)).unwrap();
        let (id, _) = tx.get_by_pk(t, &k("a", 2)).unwrap().unwrap();
        tx.update(t, id, r("a", 2, 9)).unwrap();
        tx.commit().unwrap();
        drop(e);
        let e = Engine::open(shared, config(storage)).unwrap();
        let mut tx = e.begin();
        let def = tx.table_def(t).unwrap();
        assert_ne!(again, old);
        assert_eq!(
            tx.get_by_pk(t, &k("a\0", 1)).unwrap(),
            Some((again, r("a\0", 1, 5))),
            "{storage:?}"
        );
        assert_eq!(
            tx.get_by_pk(t, &k("a", 2)).unwrap().unwrap().1,
            r("a", 2, 9)
        );
        assert_eq!(tx.get_by_pk(t, &k("a\0", 2)).unwrap(), None);
        let keys = |range: &KeyRange| -> Vec<(String, i64)> {
            tx.scan_range(t, range)
                .unwrap()
                .iter()
                .map(|(_, row)| {
                    let Value::Text(s) = &row.values()[1] else {
                        panic!()
                    };
                    let Value::Int64(n) = row.values()[0] else {
                        panic!()
                    };
                    (s.to_string(), n)
                })
                .collect()
        };
        let owned = |v: &[(&str, i64)]| -> Vec<(String, i64)> {
            v.iter().map(|(s, n)| ((*s).to_owned(), *n)).collect()
        };
        let a = [Value::text("a")];
        let a0 = [Value::text("a\0")];
        assert_eq!(
            keys(&KeyRange::all()),
            owned(&[
                ("", 7),
                ("a", 1),
                ("a", 2),
                ("a\0", 1),
                ("a\0b", 0),
                ("b", -1)
            ]),
            "{storage:?}"
        );
        assert_eq!(
            keys(&range(&def, Excluded(&a), Included(&a0))),
            owned(&[("a\0", 1)]),
            "{storage:?}: after every key of (\"a\"), up to every key of (\"a\\0\")"
        );
        assert_eq!(
            keys(&range(&def, Included(&a), Excluded(&a0))),
            owned(&[("a", 1), ("a", 2)]),
            "{storage:?}"
        );
        assert_eq!(
            keys(&KeyRange::prefix(&def, &a0).unwrap()),
            owned(&[("a\0", 1)])
        );
        assert_eq!(
            tx.insert(t, r("a\0", 1, 0)),
            Err(Error::DuplicateKey { table: t })
        );
        assert_eq!(
            tx.get_by_pk(t, &[Value::text("a"), Value::Null]),
            Err(Error::NullViolation {
                column: ColumnId::ZERO
            })
        );
        tx.insert(t, r("a\0", 2, 0)).unwrap();
        tx.commit().unwrap();
    }
}

/// `insert`'s own-write check looks up the write set's keys (not a scan of the table's
/// writes): `DuplicateKey` occurs exactly when the key is visible in the
/// transaction's overlaid view, through each way a row enters or leaves the write set: an own
/// insert, updated and patched and deleted; a committed row updated, patched, deleted and its
/// key inserted again; a failed insert, which leaves nothing behind; another table's same key.
#[test]
fn own_write_uniqueness_follows_every_write_kind() {
    let dup = |t| Err(Error::DuplicateKey { table: t });
    for storage in STORAGES {
        let e = Engine::create(Arc::new(SimVfs::new(5)), config(storage)).unwrap();
        let (t, _) = e.create_table(lines()).unwrap();
        let mut other = lines();
        other.name = rizzdb_core::ObjectName::in_public("other");
        let (u, _) = e.create_table(other).unwrap();
        let mut tx = e.begin();
        for o in 0..3 {
            tx.insert(t, row(o, "c", 0, 0)).unwrap();
        }
        tx.commit().unwrap();
        let mut tx = e.begin();
        let qty = |v| [(ColumnId::ZERO, Value::Int64(v))];
        // An own insert: updated, patched (still the transaction's insert), then deleted.
        let own = tx.insert(t, row(9, "a", 0, 0)).unwrap();
        assert_eq!(tx.insert(t, row(9, "a", 0, 1)), dup(t), "{storage:?}");
        tx.update(t, own, row(9, "a", 0, 2)).unwrap();
        assert_eq!(tx.insert(t, row(9, "a", 0, 1)), dup(t), "{storage:?}");
        tx.update_columns(t, own, &qty(3)).unwrap();
        assert_eq!(tx.insert(t, row(9, "a", 0, 1)), dup(t), "{storage:?}");
        tx.delete(t, own).unwrap();
        let again = tx.insert(t, row(9, "a", 0, 4)).unwrap();
        assert_eq!(tx.insert(t, row(9, "a", 0, 1)), dup(t), "{storage:?}");
        // The same key in another table is no duplicate.
        tx.insert(u, row(9, "a", 0, 0)).unwrap();
        // Committed rows: updated, patched, deleted and inserted again, deleted again.
        let id = |tx: &rizzdb_txn::Txn, o| tx.get_by_pk(t, &key(o, "c", 0)).unwrap().unwrap().0;
        let (c0, c1, c2) = (id(&tx, 0), id(&tx, 1), id(&tx, 2));
        assert_eq!(tx.insert(t, row(0, "c", 0, 1)), dup(t), "{storage:?}");
        tx.update(t, c0, row(0, "c", 0, 5)).unwrap();
        assert_eq!(tx.insert(t, row(0, "c", 0, 1)), dup(t), "{storage:?}");
        tx.update_columns(t, c1, &qty(6)).unwrap();
        assert_eq!(tx.insert(t, row(1, "c", 0, 1)), dup(t), "{storage:?}");
        tx.delete(t, c1).unwrap();
        let c1_new = tx.insert(t, row(1, "c", 0, 7)).unwrap();
        assert_eq!(tx.insert(t, row(1, "c", 0, 1)), dup(t), "{storage:?}");
        tx.update_columns(t, c1_new, &qty(8)).unwrap();
        tx.delete(t, c1_new).unwrap();
        tx.insert(t, row(1, "c", 0, 9)).unwrap();
        tx.delete(t, c2).unwrap();
        // A failed insert of an own key leaves no count behind: once the row is deleted, the
        // key is free.
        tx.delete(t, again).unwrap();
        tx.insert(t, row(9, "a", 0, 10)).unwrap();
        tx.insert(t, row(2, "c", 0, 11)).unwrap();
        tx.commit().unwrap();
        let rows = |t| {
            let mut r: Vec<Vec<Value>> = e
                .begin_read_only()
                .scan(t)
                .unwrap()
                .into_iter()
                .map(|(_, r)| r.values().to_vec())
                .collect();
            r.sort();
            r
        };
        let expected = |rows: &[Row]| {
            let mut r: Vec<Vec<Value>> = rows.iter().map(|r| r.values().to_vec()).collect();
            r.sort();
            r
        };
        assert_eq!(
            rows(t),
            expected(&[
                row(0, "c", 0, 5),
                row(1, "c", 0, 9),
                row(2, "c", 0, 11),
                row(9, "a", 0, 10)
            ]),
            "{storage:?}"
        );
        assert_eq!(rows(u), expected(&[row(9, "a", 0, 0)]), "{storage:?}");
    }
}

/// Random inserts, updates, patches and deletes over a small key space in
/// transactions that commit or abort; every insert fails with `DuplicateKey` exactly when a
/// model of the overlaid view holds its key, a read by key after each write returns the
/// model's row, and the committed rows equal the model's.
/// Seeded: `RIZZDB_SEED`.
#[test]
fn own_write_uniqueness_matches_a_model() {
    use rand::{RngExt, SeedableRng};
    use std::collections::BTreeMap;
    let seeds: Vec<u64> = match rizzdb_seed::env_seed() {
        Some(s) => vec![s],
        None => (0..6).collect(),
    };
    for seed in seeds {
        let storage = STORAGES[seed as usize % 3];
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
        let e = Engine::create(Arc::new(SimVfs::new(seed)), config(storage)).unwrap();
        let (t, _) = e.create_table(lines()).unwrap();
        let skus = ["a", "b"];
        // The committed rows: key -> (id, qty).
        let mut committed: BTreeMap<(i64, usize, i32), (RowId, i64)> = BTreeMap::new();
        for round in 0..8 {
            let mut tx = e.begin();
            let mut model = committed.clone();
            for _ in 0..150 {
                let k = (
                    rng.random_range(0..4),
                    rng.random_range(0..2),
                    rng.random_range(0..2),
                );
                let r = |q| row(k.0, skus[k.1], k.2, q);
                let q = rng.random_range(0..1000);
                match (rng.random_range(0..4), model.get(&k).copied()) {
                    (0, Some(_)) | (_, None) => {
                        let got = tx.insert(t, r(q));
                        match model.entry(k) {
                            std::collections::btree_map::Entry::Occupied(_) => assert_eq!(
                                got,
                                Err(Error::DuplicateKey { table: t }),
                                "seed {seed}"
                            ),
                            std::collections::btree_map::Entry::Vacant(v) => {
                                v.insert((got.unwrap(), q));
                            }
                        }
                    }
                    (1, Some((id, _))) => {
                        tx.update(t, id, r(q)).unwrap();
                        model.insert(k, (id, q));
                    }
                    (2, Some((id, _))) => {
                        tx.update_columns(t, id, &[(ColumnId::ZERO, Value::Int64(q))])
                            .unwrap();
                        model.insert(k, (id, q));
                    }
                    (_, Some((id, _))) => {
                        tx.delete(t, id).unwrap();
                        model.remove(&k);
                    }
                }
                // A read by key sees the overlaid view: the own or committed row holding the
                // key, or none (the write set's keys answer it, not a scan of the writes).
                let seen = tx
                    .get_by_pk(t, &key(k.0, skus[k.1], k.2))
                    .unwrap()
                    .map(|(id, r)| (id, r.values().to_vec()));
                let held = model.get(&k).map(|&(id, q)| (id, r(q).values().to_vec()));
                assert_eq!(seen, held, "seed {seed} {storage:?}");
            }
            if round % 3 == 2 {
                drop(tx);
            } else {
                tx.commit().unwrap();
                committed = model;
            }
            let mut got: Vec<(RowId, Vec<Value>)> = e
                .begin_read_only()
                .scan(t)
                .unwrap()
                .into_iter()
                .map(|(id, r)| (id, r.values().to_vec()))
                .collect();
            got.sort();
            let mut expected: Vec<(RowId, Vec<Value>)> = committed
                .iter()
                .map(|(k, &(id, q))| (id, row(k.0, skus[k.1], k.2, q).values().to_vec()))
                .collect();
            expected.sort();
            assert_eq!(got, expected, "seed {seed} {storage:?} round {round}");
        }
    }
}

fn keyless_events() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("events"),
        columns: vec![
            ColumnDef {
                name: "ts".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "tag".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: Vec::new(),
    }
}

/// Keyless tables across Reference, LSM row-primary, and column-primary storages:
/// duplicate rows allowed, update/patch/delete by RowId, concurrent identical inserts commit
/// while concurrent updates to the same RowId conflict by RowId, PK APIs return InvalidQuery,
/// and flush + checkpoint + WAL tail + reopen preserves all rows with zero Tree::Keys runs.
#[test]
fn keyless_tables_crud_concurrency_and_recovery() {
    for storage in STORAGES {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(42));
        let e = Engine::create(Arc::clone(&vfs), config(storage)).unwrap();
        let (t, _) = e.create_table(keyless_events()).unwrap();

        let dup = Row::new(vec![Value::Int64(10), Value::text("click")]);
        let r_other = Row::new(vec![Value::Int64(20), Value::Null]);

        // 1. Insert identical rows in one txn + batch, plus PK API rejections.
        let (id1, id2, id3) = {
            let mut tx = e.begin();
            let id1 = tx.insert(t, dup.clone()).unwrap();
            let id2 = tx.insert(t, dup.clone()).unwrap();
            assert_ne!(id1, id2);
            let id3 = tx.insert(t, r_other.clone()).unwrap();
            assert_eq!(tx.insert_batch(t, [dup.clone()]).unwrap(), 1);
            assert!(matches!(
                tx.get_by_pk(t, &[Value::Int64(10)]),
                Err(Error::InvalidQuery { .. })
            ));
            assert!(matches!(
                tx.row_id_by_pk(t, &[Value::Int64(10)]),
                Err(Error::InvalidQuery { .. })
            ));
            assert!(matches!(
                tx.scan_range(t, &KeyRange::all()),
                Err(Error::InvalidQuery { .. })
            ));
            assert!(matches!(
                tx.pk_extreme(t, &KeyRange::all(), false),
                Err(Error::InvalidQuery { .. })
            ));
            tx.commit().unwrap();
            (id1, id2, id3)
        };
        assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 4);

        // 2. Concurrent identical inserts both commit cleanly (multiset semantics).
        let mut t1 = e.begin();
        let mut t2 = e.begin();
        t1.insert(t, dup.clone()).unwrap();
        t2.insert(t, dup.clone()).unwrap();
        t1.commit().unwrap();
        t2.commit().unwrap();
        assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 6);

        // 3. Concurrent updates to the same RowId trigger FCW WriteConflict(Row).
        let mut u1 = e.begin();
        let mut u2 = e.begin();
        u1.update_columns(t, id1, &[(ColumnId::ZERO, Value::Int64(11))])
            .unwrap();
        u1.commit().unwrap();
        assert!(matches!(
            u2.update_columns(t, id1, &[(ColumnId::ZERO, Value::Int64(12))]),
            Err(Error::WriteConflict {
                table,
                target: ConflictTarget::Row(r),
            }) if table == t && r == id1
        ));

        // 4. Full update + delete, then flush, checkpoint, post-checkpoint WAL tail, reopen.
        {
            let mut tx = e.begin();
            tx.update(t, id2, Row::new(vec![Value::Int64(99), Value::text("upd")]))
                .unwrap();
            tx.delete(t, id3).unwrap();
            tx.commit().unwrap();
        }
        e.checkpoint().unwrap();
        if storage != RowStorage::Reference {
            let status = e.lsm_status(t).unwrap();
            assert!(
                status.key_runs.iter().all(|&n| n == 0),
                "{storage:?}: keyless table must never flush Tree::Keys runs: {:?}",
                status.key_runs
            );
        }

        // Post-checkpoint WAL tail mutations (insert + patch + delete).
        {
            let mut tx = e.begin();
            let tail_id = tx
                .insert(t, Row::new(vec![Value::Int64(30), Value::text("tail")]))
                .unwrap();
            tx.update_columns(t, id1, &[(ColumnId::new(1), Value::text("patched"))])
                .unwrap();
            tx.commit().unwrap();

            let mut tx2 = e.begin();
            tx2.delete(t, tail_id).unwrap();
            tx2.commit().unwrap();
        }

        let before = e.begin_read_only().scan(t).unwrap();
        drop(e);

        let reopened = Engine::open(Arc::clone(&vfs), config(storage)).unwrap();
        let after = reopened.begin_read_only().scan(t).unwrap();
        assert_eq!(after, before, "{storage:?}: state mismatch after reopen");
        assert!(
            !reopened
                .begin_read_only()
                .table_def(t)
                .unwrap()
                .has_primary_key(),
            "{storage:?}: reopened table should stay keyless"
        );
    }
}

/// Direct-run `bulk_load` on keyless LSM row-primary and column-primary tables skips `Tree::Keys`
/// completely, accepts duplicate rows, and survives reopen.
#[test]
fn keyless_table_bulk_load_skips_key_tree() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(99));
        let e = Engine::create(Arc::clone(&vfs), config(storage)).unwrap();
        let (t, _) = e.create_table(keyless_events()).unwrap();

        let rows: Vec<Row> = (0..200)
            .map(|i| Row::new(vec![Value::Int64(i % 10), Value::text("dup")]))
            .collect();
        let loaded = e.bulk_load(t, rows).unwrap();
        assert_eq!(loaded, 200);
        let status = e.lsm_status(t).unwrap();
        assert!(
            status.key_runs.iter().all(|&n| n == 0),
            "{storage:?}: bulk_load on keyless table must write zero Tree::Keys runs"
        );
        assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 200);
        drop(e);

        let reopened = Engine::open(Arc::clone(&vfs), config(storage)).unwrap();
        assert_eq!(reopened.begin_read_only().scan(t).unwrap().len(), 200);
    }
}

/// Validates `assert_unique_index_exists` NULL/type safety (no panic on NULL in a NOT NULL
/// unique column or mismatched value type) and atomic DDL foreign-key guards in `create_table`,
/// `drop_table`, and `drop_index` (`ADR-0017`).
#[test]
fn fk_ref_validation_and_atomic_ddl_guards() {
    use rizzdb_core::{ForeignKeyAction, ForeignKeyConstraint, TableConstraints};

    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(77));
    let e = Engine::create(vfs, config(RowStorage::Lsm)).unwrap();

    let (parent_id, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("parents"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "code".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (u_idx, _) = e
        .create_ordered_index("parents_code_u", parent_id, vec![ColumnId::new(1)], true)
        .unwrap();

    let mut tx = e.begin();
    tx.insert(
        parent_id,
        Row::new(vec![Value::Int64(1), Value::text("k1")]),
    )
    .unwrap();
    tx.commit().unwrap();

    // `assert_unique_index_exists` handles NULL in a NOT NULL unique column without panicking
    // and returns `TypeMismatch` on wrong value types.
    let mut probe_tx = e.begin();
    assert!(
        !probe_tx
            .assert_unique_index_exists(parent_id, u_idx, &Row::new(vec![Value::Null, Value::Null]))
            .unwrap()
    );
    assert_eq!(
        probe_tx.assert_unique_index_exists(
            parent_id,
            u_idx,
            &Row::new(vec![Value::Null, Value::Int64(42)]),
        ),
        Err(Error::TypeMismatch {
            column: ColumnId::new(1),
        })
    );
    assert!(
        probe_tx
            .assert_unique_index_exists(
                parent_id,
                u_idx,
                &Row::new(vec![Value::Null, Value::text("k1")]),
            )
            .unwrap()
    );
    probe_tx.abort();

    // `create_table_with_options` atomically rejects missing parents and non-unique parent keys.
    let bad_parent = TableConstraints {
        foreign_keys: vec![ForeignKeyConstraint {
            name: None,
            columns: vec![ColumnId::new(1)],
            parent_table: TableId::new(999),
            parent_columns: vec![ColumnId::new(0)],
            on_delete: ForeignKeyAction::Restrict,
            on_update: ForeignKeyAction::Restrict,
            validated: true,
        }],
        ..TableConstraints::default()
    };
    let child_input = |name: &str| TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "pcode".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::new(0)],
    };
    assert!(matches!(
        e.create_table_with_options(child_input("bad_child"), None, bad_parent),
        Err(Error::UnknownTable { .. })
    ));

    // Create a valid child referencing `parents(code)`: rejected while `u_idx` is still building
    // (not yet `IndexReady`), then accepted once `u_idx` finishes building.
    let good_fk = TableConstraints {
        foreign_keys: vec![ForeignKeyConstraint {
            name: None,
            columns: vec![ColumnId::new(1)],
            parent_table: parent_id,
            parent_columns: vec![ColumnId::new(1)],
            on_delete: ForeignKeyAction::Restrict,
            on_update: ForeignKeyAction::Restrict,
            validated: true,
        }],
        ..TableConstraints::default()
    };
    assert!(matches!(
        e.create_table_with_options(child_input("children_unready"), None, good_fk.clone()),
        Err(Error::InvalidSchema { .. })
    ));
    while e.build_step(u_idx) != rizzdb_txn::Step::Done {}
    let (child_id, _) = e
        .create_table_with_options(child_input("children"), None, good_fk)
        .unwrap();

    // Dropping or truncating the referenced parent table, or dropping its sole backing unique
    // index, is rejected atomically.
    assert!(matches!(
        e.drop_table(parent_id),
        Err(Error::ForeignKeyViolation(_))
    ));
    assert!(matches!(
        e.truncate_table(parent_id),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        e.drop_index(u_idx),
        Err(Error::ForeignKeyViolation(_))
    ));

    // A second unique index does not satisfy the FK until it is ready; once ready, dropping the
    // first unique index succeeds and the second becomes the sole backing index.
    let (u_idx2, _) = e
        .create_ordered_index("parents_code_u2", parent_id, vec![ColumnId::new(1)], true)
        .unwrap();
    assert!(matches!(
        e.drop_index(u_idx),
        Err(Error::ForeignKeyViolation(_))
    ));
    while e.build_step(u_idx2) != rizzdb_txn::Step::Done {}
    e.drop_index(u_idx).unwrap();
    assert!(matches!(
        e.drop_index(u_idx2),
        Err(Error::ForeignKeyViolation(_))
    ));

    // Dropping an FK column on the child table is rejected atomically (so truncate_table can
    // never encounter a dangling dropped ColumnId in `constraints.foreign_keys`).
    assert!(matches!(
        e.drop_column(child_id, ColumnId::new(1)),
        Err(Error::ForeignKeyViolation(_))
    ));

    // Truncating the child preserves its outgoing FK and still blocks dropping the parent.
    let (new_child_id, _, _) = e.truncate_table(child_id).unwrap();
    assert_ne!(new_child_id, child_id);
    assert!(matches!(
        e.drop_table(parent_id),
        Err(Error::ForeignKeyViolation(_))
    ));

    // Dropping the truncated child removes the dependency and allows dropping the parent table.
    e.drop_table(new_child_id).unwrap();
    e.drop_table(parent_id).unwrap();

    // Self-referencing FK survives `truncate_table` with remapped column slots and self TableId
    // after a prior column drop.
    let self_fk = TableConstraints {
        foreign_keys: vec![ForeignKeyConstraint {
            name: Some("nodes_self_fk".to_owned()),
            columns: vec![ColumnId::new(2)],
            parent_table: ForeignKeyConstraint::SELF_TABLE_SENTINEL,
            parent_columns: vec![ColumnId::new(1)],
            on_delete: ForeignKeyAction::Restrict,
            on_update: ForeignKeyAction::Restrict,
            validated: true,
        }],
        ..TableConstraints::default()
    };
    let (nodes_id, _) = e
        .create_table_with_options(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("nodes"),
                columns: vec![
                    ColumnDef {
                        name: "drop_me".to_owned(),
                        data_type: DataType::Int64,
                        nullable: true,
                    },
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "parent_id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: true,
                    },
                ],
                primary_key: vec![ColumnId::new(1)],
            },
            None,
            self_fk,
        )
        .unwrap();
    e.drop_column(nodes_id, ColumnId::new(0)).unwrap();
    let (new_nodes_id, _, _) = e.truncate_table(nodes_id).unwrap();
    assert_ne!(new_nodes_id, nodes_id);
    let new_nodes_def = e.begin_read_only().table_def(new_nodes_id).unwrap();
    assert_eq!(new_nodes_def.constraints.foreign_keys.len(), 1);
    let remapped_fk = &new_nodes_def.constraints.foreign_keys[0];
    assert_eq!(remapped_fk.parent_table, new_nodes_id);
    assert_eq!(remapped_fk.columns, vec![ColumnId::new(1)]);
    assert_eq!(remapped_fk.parent_columns, vec![ColumnId::new(0)]);
}

/// Verifies that `Engine::create_table_with_unique_indexes` publishes a table and all its unique
/// indexes atomically: index-name collisions leave neither table nor stray indexes, WAL write/sync
/// failure injection + reopen leaves either the complete table + all ready unique indexes or
/// neither, and concurrent readers/writers never observe the table before all unique indexes are
/// ready and enforced (`docs/internals/mvcc-and-transactions.md` amendment).
#[test]
#[allow(clippy::disallowed_methods)]
fn create_table_with_unique_indexes_is_atomic_on_collision_failure_and_reopen() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(4317);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let engine = Arc::new(Engine::create(Arc::clone(&shared), config(storage)).unwrap());

        let (base_id, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("base"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "k".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (taken_idx, _) = engine
            .create_ordered_index("taken_u", base_id, vec![ColumnId::new(1)], true)
            .unwrap();
        while engine.build_step(taken_idx) != rizzdb_txn::Step::Done {}

        let make_input = |name: &str| TableDefInput {
            name: rizzdb_core::ObjectName::in_public(name),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "a".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "b".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        };

        // 1. Collision on the 1st unique index leaves neither table nor stray indexes (even with
        //    `if_not_exists = true`).
        assert_eq!(
            engine.create_table_with_unique_indexes(
                make_input("t_first"),
                None,
                Default::default(),
                vec![
                    ("taken_u".to_owned(), vec![ColumnId::new(1)]),
                    ("t_first_b_u".to_owned(), vec![ColumnId::new(2)]),
                ],
                true,
            ),
            Err(Error::TableExists {
                name: "taken_u".to_owned()
            })
        );
        let ro = engine.begin_read_only();
        assert!(
            ro.table(&rizzdb_core::ObjectName::in_public("t_first"))
                .is_err()
        );
        assert!(ro.index("public", "t_first_b_u").is_none());
        drop(ro);

        // 2. Collision on the 2nd unique index leaves neither table nor the 1st unique index.
        assert_eq!(
            engine.create_table_with_unique_indexes(
                make_input("t_second"),
                None,
                Default::default(),
                vec![
                    ("t_second_a_u".to_owned(), vec![ColumnId::new(1)]),
                    ("taken_u".to_owned(), vec![ColumnId::new(2)]),
                ],
                false,
            ),
            Err(Error::TableExists {
                name: "taken_u".to_owned()
            })
        );
        let ro = engine.begin_read_only();
        assert!(
            ro.table(&rizzdb_core::ObjectName::in_public("t_second"))
                .is_err()
        );
        assert!(ro.index("public", "t_second_a_u").is_none());
        drop(ro);

        // 3. Concurrent observer during publication: the moment the table becomes visible, BOTH
        //    unique indexes are already ready and duplicate writes are rejected immediately.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let obs_engine = Arc::clone(&engine);
        let obs_stop = Arc::clone(&stop);
        let observer = std::thread::spawn(move || {
            while !obs_stop.load(std::sync::atomic::Ordering::Acquire) {
                let mut tx = obs_engine.begin();
                if let Ok(tid) = tx.table(&rizzdb_core::ObjectName::in_public("t_live")) {
                    let ready = tx.ready_unique_indexes_of(tid);
                    assert_eq!(
                        ready.len(),
                        3,
                        "{storage:?}: visible table must expose PK and both ready unique indexes immediately"
                    );
                    tx.insert(
                        tid,
                        Row::new(vec![Value::Int64(1), Value::text("x"), Value::text("y")]),
                    )
                    .unwrap();
                    assert!(matches!(
                        tx.insert(
                            tid,
                            Row::new(vec![Value::Int64(2), Value::text("x"), Value::text("z")]),
                        ),
                        Err(Error::UniqueViolation { .. })
                    ));
                    assert!(matches!(
                        tx.insert(
                            tid,
                            Row::new(vec![Value::Int64(3), Value::text("w"), Value::text("y")]),
                        ),
                        Err(Error::UniqueViolation { .. })
                    ));
                    tx.abort();
                    break;
                }
                tx.abort();
                std::thread::yield_now();
            }
        });
        let (live_id, _) = engine
            .create_table_with_unique_indexes(
                make_input("t_live"),
                None,
                Default::default(),
                vec![
                    ("t_live_a_u".to_owned(), vec![ColumnId::new(1)]),
                    ("t_live_b_u".to_owned(), vec![ColumnId::new(2)]),
                ],
                false,
            )
            .unwrap()
            .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Release);
        observer.join().unwrap();

        // `if_not_exists = true` returns `Ok(None)` when the table itself already exists.
        assert_eq!(
            engine
                .create_table_with_unique_indexes(
                    make_input("t_live"),
                    None,
                    Default::default(),
                    vec![("taken_u".to_owned(), vec![ColumnId::new(1)])],
                    true,
                )
                .unwrap(),
            None
        );

        // 4. WAL write failure injection: failed `create_table_with_unique_indexes` leaves neither
        //    the failed table nor any of its indexes after reopen, while `t_live` + its 2 unique
        //    indexes survive intact and enforce uniqueness after reopen + checkpoint.
        vfs.fail_writes(1.0);
        let fail_res = engine.create_table_with_unique_indexes(
            make_input("t_failed_wal"),
            None,
            Default::default(),
            vec![
                ("t_failed_a_u".to_owned(), vec![ColumnId::new(1)]),
                ("t_failed_b_u".to_owned(), vec![ColumnId::new(2)]),
            ],
            false,
        );
        assert!(matches!(fail_res, Err(Error::CommitOutcomeUnknown)));
        drop(engine);

        vfs.fail_writes(0.0);
        let reopened = Engine::open(Arc::clone(&shared), config(storage)).unwrap();
        {
            let ro = reopened.begin_read_only();
            assert!(
                ro.table(&rizzdb_core::ObjectName::in_public("t_failed_wal"))
                    .is_err()
            );
            assert!(ro.index("public", "t_failed_a_u").is_none());
            assert!(ro.index("public", "t_failed_b_u").is_none());
            assert_eq!(
                ro.table(&rizzdb_core::ObjectName::in_public("t_live"))
                    .unwrap(),
                live_id
            );
            assert_eq!(ro.ready_unique_indexes_of(live_id).len(), 3);
        }
        let mut tx = reopened.begin();
        tx.insert(
            live_id,
            Row::new(vec![Value::Int64(1), Value::text("x"), Value::text("y")]),
        )
        .unwrap();
        tx.commit().unwrap();
        let mut tx2 = reopened.begin();
        assert!(matches!(
            tx2.insert(
                live_id,
                Row::new(vec![Value::Int64(2), Value::text("x"), Value::text("z")]),
            ),
            Err(Error::UniqueViolation { .. })
        ));
        tx2.abort();

        // Checkpoint + reopen preserves the atomic v6 catalog record cleanly.
        reopened.checkpoint_flushing().unwrap();
        drop(reopened);
        let after_ckpt = Engine::open(Arc::clone(&shared), config(storage)).unwrap();
        let mut tx3 = after_ckpt.begin();
        assert_eq!(tx3.ready_unique_indexes_of(live_id).len(), 3);
        assert!(matches!(
            tx3.insert(
                live_id,
                Row::new(vec![Value::Int64(3), Value::text("w"), Value::text("y")]),
            ),
            Err(Error::UniqueViolation { .. })
        ));
        tx3.abort();
    }
}

#[test]
fn savepoint_undo_log_nested_indexes_key_refs_and_linear_scaling() {
    let e = Engine::create(Arc::new(SimVfs::new(0x5A7E)), config(RowStorage::Reference)).unwrap();
    let (t, _) = e
        .create_table_with_unique_indexes(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("sp_items"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "u".to_owned(),
                        data_type: DataType::Text,
                        nullable: true,
                    },
                    ColumnDef {
                        name: "v".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            },
            None,
            Default::default(),
            vec![("sp_items_u".to_owned(), vec![ColumnId::new(1)])],
            false,
        )
        .unwrap()
        .unwrap();
    let u_idx = e.begin_read_only().index("public", "sp_items_u").unwrap();

    // Seed two committed rows.
    let (id1, id2) = {
        let mut tx = e.begin();
        let id1 = tx
            .insert(
                t,
                Row::new(vec![Value::Int64(1), Value::text("a"), Value::Int64(10)]),
            )
            .unwrap();
        let id2 = tx
            .insert(
                t,
                Row::new(vec![Value::Int64(2), Value::text("b"), Value::Int64(20)]),
            )
            .unwrap();
        tx.commit().unwrap();
        (id1, id2)
    };

    // Part 1: Nested savepoints with insert, update, patch, delete (committed + own-insert),
    // unique-index key swap, and repeated overwrites.
    {
        let mut tx = e.begin();
        let id3 = tx
            .insert(
                t,
                Row::new(vec![Value::Int64(3), Value::text("c"), Value::Int64(30)]),
            )
            .unwrap();

        let sp1 = tx.savepoint();
        // Swap unique keys between committed id1 ("a") and own-inserted id3 ("c") via "tmp".
        tx.update_columns(t, id1, &[(ColumnId::new(1), Value::text("tmp"))])
            .unwrap();
        tx.update_columns(t, id3, &[(ColumnId::new(1), Value::text("a"))])
            .unwrap();
        tx.update_columns(t, id1, &[(ColumnId::new(1), Value::text("c"))])
            .unwrap();

        let sp2 = tx.savepoint();
        // Delete both a committed row (id2) and an own-inserted row (id3), plus insert id4.
        tx.delete(t, id2).unwrap();
        tx.delete(t, id3).unwrap();
        let id4 = tx
            .insert(
                t,
                Row::new(vec![Value::Int64(4), Value::text("b"), Value::Int64(40)]),
            )
            .unwrap();
        tx.update_columns(t, id4, &[(ColumnId::new(2), Value::Int64(41))])
            .unwrap();

        // Roll back sp2: id2 and id3 return, id4 disappears, unique key "b" belongs to id2 again.
        tx.rollback_to(sp2);
        assert_eq!(
            tx.get_by_pk(t, &[Value::Int64(2)]).unwrap().unwrap().1,
            Row::new(vec![Value::Int64(2), Value::text("b"), Value::Int64(20)])
        );
        assert_eq!(
            tx.get_by_pk(t, &[Value::Int64(3)]).unwrap().unwrap().1,
            Row::new(vec![Value::Int64(3), Value::text("a"), Value::Int64(30)])
        );
        assert!(tx.get_by_pk(t, &[Value::Int64(4)]).unwrap().is_none());

        // Roll back sp1: id1 returns to "a", id3 returns to "c".
        tx.rollback_to(sp1);
        assert_eq!(
            tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap().1,
            Row::new(vec![Value::Int64(1), Value::text("a"), Value::Int64(10)])
        );
        assert_eq!(
            tx.get_by_pk(t, &[Value::Int64(3)]).unwrap().unwrap().1,
            Row::new(vec![Value::Int64(3), Value::text("c"), Value::Int64(30)])
        );
        // Unique index still enforces "a" and "c" after rollback.
        assert!(matches!(
            tx.insert(
                t,
                Row::new(vec![Value::Int64(5), Value::text("c"), Value::Int64(50)]),
            ),
            Err(Error::UniqueViolation { .. })
        ));
        tx.commit().unwrap();
    }

    // Part 2: key_refs rollback — rolling back assert_pk_exists / assert_unique_index_exists
    // must not spuriously conflict against a concurrent delete of that parent key.
    {
        let mut t_ref = e.begin();
        let mut t_del = e.begin();
        let sp = t_ref.savepoint();
        assert!(t_ref.assert_pk_exists(t, &[Value::Int64(1)]).unwrap());
        assert!(
            t_ref
                .assert_unique_index_exists(
                    t,
                    u_idx,
                    &Row::new(vec![Value::Int64(99), Value::text("a"), Value::Int64(0)]),
                )
                .unwrap()
        );
        t_ref.rollback_to(sp);
        t_del.delete(t, id1).unwrap();
        t_del.commit().unwrap();
        // t_ref still touches another row so it runs full commit validation; must NOT conflict.
        t_ref
            .insert(
                t,
                Row::new(vec![Value::Int64(6), Value::text("f"), Value::Int64(60)]),
            )
            .unwrap();
        t_ref.commit().unwrap();
    }

    // Part 3: Linear scaling — 3,000 per-statement savepoint+release updates in one transaction
    // must stay O(N) (previously O(N^2) deep clones of the entire write set).
    {
        let mut seed_tx = e.begin();
        let mut row_ids = Vec::with_capacity(3_000);
        for i in 100..3_100i64 {
            let rid = seed_tx
                .insert(
                    t,
                    Row::new(vec![Value::Int64(i), Value::Null, Value::Int64(0)]),
                )
                .unwrap();
            row_ids.push(rid);
        }
        seed_tx.commit().unwrap();

        let mut tx = e.begin();
        for (idx, &rid) in row_ids.iter().enumerate() {
            let sp = tx.savepoint();
            tx.update_columns(t, rid, &[(ColumnId::new(2), Value::Int64(idx as i64 + 1))])
                .unwrap();
            tx.release_savepoint(sp);
        }
        tx.commit().unwrap();

        let ro = e.begin_read_only();
        let (_, last) = ro.get_by_pk(t, &[Value::Int64(3_099)]).unwrap().unwrap();
        assert_eq!(last.values()[2], Value::Int64(3_000));
    }
}
