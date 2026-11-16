//! Phase 22 exit 2 (ADR 0025 decision 3): composite primary keys through the engine on the
//! reference, LSM and column-primary storages: insert, `get_by_pk`, delete, `DuplicateKey`, the
//! key conflict of two concurrent inserts of one key (`ConflictTarget::Key`), full and prefix
//! key ranges (with the transaction's own writes), `PrimaryKeyChanged`, and the same reads
//! after a flush, a checkpoint and a reopen.

#![allow(clippy::unwrap_used)]

use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, Key, KeyRange, Row, RowId, TableDef,
    TableDefInput, TableId, Value,
};
use nexdb_log::{SimVfs, Vfs};
use nexdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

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
        name: "lines".to_owned(),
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
        name: "kv".to_owned(),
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
