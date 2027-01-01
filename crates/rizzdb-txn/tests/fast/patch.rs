//! `Txn::update_columns` (docs/internals/storage-and-wal.md) on the reference, LSM and column-primary
//! storages: every cell of the write-set merge table, the own-write overlay, row-level conflicts
//! with `update` and with patches of other slots, a patch of a row stored before an `ADD`
//! (its image carries the default), `SchemaChanged`, the argument errors, the insert-only
//! columnar authority, the WAL size of a patch, a reopen after patches (in the WAL only, after
//! a checkpoint, with the base in a run), and an index built while patches commit.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, ConflictTarget, DataType, Error, Row, RowId, TableDefInput, TableId, Value,
};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

const STORAGES: [RowStorage; 3] = [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column];

/// `items(k Int64 key, a Int64, b Text NULL, c Int64)`.
fn items() -> TableDefInput {
    let c = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("items"),
        columns: vec![
            c("k", DataType::Int64, false),
            c("a", DataType::Int64, false),
            c("b", DataType::Text, true),
            c("c", DataType::Int64, false),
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

fn row(k: i64, a: i64, b: Option<&str>, c: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64(a),
        b.map_or(Value::Null, Value::text),
        Value::Int64(c),
    ])
}

const A: ColumnId = ColumnId::new(1);
const B: ColumnId = ColumnId::new(2);
const C: ColumnId = ColumnId::new(3);

fn int(v: i64) -> Value {
    Value::Int64(v)
}

/// An engine with `items` holding rows `k = 0..n` (`a = k`, `b = "x"`, `c = 0`).
fn engine(vfs: &SimVfs, storage: RowStorage, n: i64) -> (Engine, TableId, Vec<RowId>) {
    let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    let mut tx = e.begin();
    let ids = (0..n)
        .map(|k| tx.insert(t, row(k, k, Some("x"), 0)).unwrap())
        .collect();
    tx.commit().unwrap();
    (e, t, ids)
}

fn get(e: &Engine, t: TableId, id: RowId) -> Option<Row> {
    e.begin_read_only().get(t, id).unwrap()
}

#[test]
fn merge_table_and_overlay_on_every_storage() {
    for storage in STORAGES {
        let vfs = SimVfs::new(1);
        let (e, t, ids) = engine(&vfs, storage, 6);
        let mut tx = e.begin();
        // none → Patch; Patch + patch → merged; the own-write overlay sees the image.
        tx.update_columns(t, ids[0], &[(A, int(10))]).unwrap();
        tx.update_columns(t, ids[0], &[(B, Value::Null)]).unwrap();
        assert_eq!(tx.get(t, ids[0]).unwrap(), Some(row(0, 10, None, 0)));
        // Insert + patch → Insert.
        let new = tx.insert(t, row(9, 9, None, 9)).unwrap();
        tx.update_columns(t, new, &[(C, int(90))]).unwrap();
        // Update + patch → Update.
        tx.update(t, ids[1], row(1, 11, Some("u"), 1)).unwrap();
        tx.update_columns(t, ids[1], &[(C, int(12))]).unwrap();
        // Patch + update → Update; patch + delete → Delete.
        tx.update_columns(t, ids[2], &[(A, int(20))]).unwrap();
        tx.update(t, ids[2], row(2, 21, Some("v"), 2)).unwrap();
        tx.update_columns(t, ids[3], &[(A, int(30))]).unwrap();
        tx.delete(t, ids[3]).unwrap();
        // Delete + patch → RowNotFound, the write set unchanged.
        tx.delete(t, ids[4]).unwrap();
        assert_eq!(
            tx.update_columns(t, ids[4], &[(A, int(1))]),
            Err(Error::RowNotFound {
                table: t,
                row: ids[4]
            })
        );
        // A slot that keeps its value is still a change.
        tx.update_columns(t, ids[5], &[(A, int(5))]).unwrap();
        let scan = tx.scan(t).unwrap();
        tx.commit().unwrap();
        let read = e.begin_read_only().scan(t).unwrap();
        assert_eq!(
            read, scan,
            "{storage:?}: the committed rows are the overlay"
        );
        assert_eq!(get(&e, t, ids[0]), Some(row(0, 10, None, 0)), "{storage:?}");
        assert_eq!(get(&e, t, new), Some(row(9, 9, None, 90)));
        assert_eq!(get(&e, t, ids[1]), Some(row(1, 11, Some("u"), 12)));
        assert_eq!(get(&e, t, ids[2]), Some(row(2, 21, Some("v"), 2)));
        assert_eq!(get(&e, t, ids[3]), None);
        assert_eq!(get(&e, t, ids[4]), None);
        assert_eq!(get(&e, t, ids[5]), Some(row(5, 5, Some("x"), 0)));
        // A patch of a row patched before: the base is the patched version.
        let mut tx = e.begin();
        tx.update_columns(t, ids[0], &[(C, int(7))]).unwrap();
        tx.commit().unwrap();
        assert_eq!(get(&e, t, ids[0]), Some(row(0, 10, None, 7)));
        let (id, _) = e.begin().get_by_pk(t, &[int(0)]).unwrap().unwrap();
        assert_eq!(id, ids[0], "the key is unchanged");
    }
}

#[test]
fn argument_errors() {
    let vfs = SimVfs::new(2);
    let (e, t, ids) = engine(&vfs, RowStorage::Reference, 2);
    let mut tx = e.begin();
    let schema = |r: Result<(), Error>| matches!(r, Err(Error::InvalidSchema { .. }));
    assert!(schema(tx.update_columns(t, ids[0], &[])));
    assert!(schema(tx.update_columns(
        t,
        ids[0],
        &[(ColumnId::new(9), int(1))]
    )));
    assert!(schema(tx.update_columns(
        t,
        ids[0],
        &[(A, int(1)), (A, int(2))]
    )));
    assert_eq!(
        tx.update_columns(t, ids[0], &[(ColumnId::ZERO, int(5))]),
        Err(Error::PrimaryKeyChanged {
            table: t,
            row: ids[0]
        })
    );
    assert_eq!(
        tx.update_columns(t, ids[0], &[(A, Value::text("no"))]),
        Err(Error::TypeMismatch { column: A })
    );
    assert_eq!(
        tx.update_columns(t, ids[0], &[(C, Value::Null)]),
        Err(Error::NullViolation { column: C })
    );
    assert_eq!(
        tx.update_columns(t, RowId::new(99), &[(A, int(1))]),
        Err(Error::RowNotFound {
            table: t,
            row: RowId::new(99)
        }),
        "RowNotFound before the value checks"
    );
    tx.commit().unwrap();
    assert_eq!(
        get(&e, t, ids[0]),
        Some(row(0, 0, Some("x"), 0)),
        "nothing written"
    );
    let ro = e.begin_read_only();
    let mut ro = ro;
    assert_eq!(
        ro.update_columns(t, ids[0], &[(A, int(1))]),
        Err(Error::ReadOnlyTransaction)
    );
}

#[test]
fn patches_conflict_by_row() {
    for storage in STORAGES {
        let vfs = SimVfs::new(3);
        let (e, t, ids) = engine(&vfs, storage, 2);
        // A patch against a concurrent update, and a patch of another slot of the same row.
        for other in [true, false] {
            let (mut first, mut second) = (e.begin(), e.begin());
            if other {
                first.update(t, ids[0], row(0, 100, Some("x"), 0)).unwrap();
            } else {
                first
                    .update_columns(t, ids[0], &[(B, Value::text("y"))])
                    .unwrap();
            }
            first.commit().unwrap();
            assert_eq!(
                second.update_columns(t, ids[0], &[(C, int(1))]),
                Err(Error::WriteConflict {
                    table: t,
                    target: ConflictTarget::Row(ids[0])
                }),
                "{storage:?}"
            );
        }
        // Patches of different rows do not conflict.
        let (mut first, mut second) = (e.begin(), e.begin());
        first.update_columns(t, ids[0], &[(C, int(5))]).unwrap();
        second.update_columns(t, ids[1], &[(C, int(6))]).unwrap();
        first.commit().unwrap();
        second.commit().unwrap();
        assert_eq!(get(&e, t, ids[1]), Some(row(1, 1, Some("x"), 6)));
    }
}

/// A row stored before an `ADD` is patched with the added slot's default in its image (also
/// in replay); a transaction whose snapshot predates the `ADD` fails with `SchemaChanged`.
#[test]
fn patches_across_schema_changes() {
    for storage in STORAGES {
        let vfs = SimVfs::new(4);
        let (e, t, ids) = engine(&vfs, storage, 2);
        let mut early = e.begin();
        early.update_columns(t, ids[1], &[(A, int(7))]).unwrap();
        let column = ColumnDef {
            name: "d".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        let (d, _) = e.add_column(t, column, int(42)).unwrap();
        assert_eq!(
            early.commit(),
            Err(Error::SchemaChanged { table: t }),
            "{storage:?}"
        );
        let mut tx = e.begin();
        tx.update_columns(t, ids[0], &[(A, int(3))]).unwrap();
        tx.commit().unwrap();
        let mut want = row(0, 3, Some("x"), 0).values().to_vec();
        want.push(int(42));
        assert_eq!(
            get(&e, t, ids[0]),
            Some(Row::new(want.clone())),
            "{storage:?}"
        );
        let mut tx = e.begin();
        tx.update_columns(t, ids[0], &[(d, int(43))]).unwrap();
        tx.commit().unwrap();
        want[4] = int(43);
        assert_eq!(get(&e, t, ids[0]), Some(Row::new(want.clone())));
        // Recovery replays the patches of a row stored under the older shape.
        let all = e.begin_read_only().scan(t).unwrap();
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
        assert_eq!(
            e.begin_read_only().scan(t).unwrap(),
            all,
            "{storage:?}: reopened"
        );
        assert_eq!(get(&e, t, ids[0]), Some(Row::new(want.clone())));
        // Review of items 8–9 (gap a): a `DROP` of `b`, then patches of rows stored before it
        // (row 1 untouched since the load, row 0 patched under both older shapes), a patch
        // of the dropped slot refused, a reopen without a checkpoint.
        e.drop_column(t, B).unwrap();
        let mut tx = e.begin();
        assert!(matches!(
            tx.update_columns(t, ids[1], &[(B, Value::text("z"))]),
            Err(Error::InvalidSchema { .. })
        ));
        tx.update_columns(t, ids[1], &[(C, int(11))]).unwrap();
        tx.update_columns(t, ids[0], &[(A, int(4))]).unwrap();
        tx.commit().unwrap();
        want[1] = int(4);
        want[2] = Value::Null;
        assert_eq!(
            get(&e, t, ids[0]),
            Some(Row::new(want.clone())),
            "{storage:?}"
        );
        let one = Row::new(vec![int(1), int(1), Value::Null, int(11), int(42)]);
        assert_eq!(get(&e, t, ids[1]), Some(one.clone()), "{storage:?}");
        let all = e.begin_read_only().scan(t).unwrap();
        drop(e);
        let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
        assert_eq!(
            e.begin_read_only().scan(t).unwrap(),
            all,
            "{storage:?}: reopened after the drop"
        );
        assert_eq!(get(&e, t, ids[1]), Some(one));
    }
}

/// Review of items 8–9 (gap c): a patch conflicts with a concurrent delete of its row (either
/// order), and a patch from a snapshot that still sees a row deleted since conflicts at
/// commit.
#[test]
fn patches_conflict_with_deletes() {
    for storage in STORAGES {
        let vfs = SimVfs::new(10);
        let (e, t, ids) = engine(&vfs, storage, 3);
        let conflict = |id| {
            Err(Error::WriteConflict {
                table: t,
                target: ConflictTarget::Row(id),
            })
        };
        // A delete commits first: the concurrent patch conflicts.
        let (mut del, mut pat) = (e.begin(), e.begin());
        del.delete(t, ids[0]).unwrap();
        del.commit().unwrap();
        assert_eq!(
            pat.update_columns(t, ids[0], &[(C, int(1))]),
            conflict(ids[0]),
            "{storage:?}"
        );
        // A patch commits first: the concurrent delete conflicts.
        let (mut pat, mut del) = (e.begin(), e.begin());
        pat.update_columns(t, ids[1], &[(C, int(2))]).unwrap();
        pat.commit().unwrap();
        assert_eq!(del.delete(t, ids[1]), conflict(ids[1]), "{storage:?}");
        assert_eq!(get(&e, t, ids[1]), Some(row(1, 1, Some("x"), 2)));
        // A stale snapshot: the row is deleted after it began, before the patch.
        let mut stale = e.begin();
        let mut del = e.begin();
        del.delete(t, ids[2]).unwrap();
        del.commit().unwrap();
        assert_eq!(
            stale.update_columns(t, ids[2], &[(A, int(9))]),
            conflict(ids[2]),
            "{storage:?}"
        );
        assert_eq!(get(&e, t, ids[2]), None);
    }
}

/// The WAL bytes of a one-slot patch against the `Put` of the same row (exit 5's mechanism; the
/// e-shop's numbers are item 11's).
#[test]
fn a_patch_logs_its_slots_only() {
    let vfs = SimVfs::new(6);
    let (e, t, ids) = engine(&vfs, RowStorage::Lsm, 1);
    let mut tx = e.begin();
    let long = "y".repeat(400);
    tx.update(t, ids[0], row(0, 0, Some(&long), 0)).unwrap();
    tx.commit().unwrap();
    let before = e.wal_appended_bytes();
    let mut tx = e.begin();
    tx.update(t, ids[0], row(0, 0, Some(&long), 1)).unwrap();
    tx.commit().unwrap();
    let put = e.wal_appended_bytes() - before;
    let before = e.wal_appended_bytes();
    let mut tx = e.begin();
    tx.update_columns(t, ids[0], &[(C, int(2))]).unwrap();
    tx.commit().unwrap();
    let patch = e.wal_appended_bytes() - before;
    assert!(put > 400 && patch + 400 < put, "put {put}, patch {patch}");
}

/// Reopen after patches: in the WAL only, after a checkpoint (more patches after it), and with
/// the base flushed to a run; rows equal before and after.
#[test]
fn reopen_after_patches_on_every_storage() {
    for storage in STORAGES {
        let vfs = SimVfs::new(7);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let (e, t, ids) = engine(&vfs, storage, 40);
        let patch = |e: &Engine, round: i64| {
            let mut tx = e.begin();
            for (i, id) in ids.iter().enumerate().step_by(3) {
                let i = i64::try_from(i).unwrap();
                tx.update_columns(t, *id, &[(C, int(round * 100 + i))])
                    .unwrap();
                if i % 2 == 0 {
                    tx.update_columns(t, *id, &[(B, Value::text(&format!("r{round}")))])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        };
        let rows = |e: &Engine| e.begin_read_only().scan(t).unwrap();
        let reopen = |e: Engine| {
            drop(e);
            Engine::open(shared.clone(), config(storage)).unwrap()
        };
        patch(&e, 1);
        let want = rows(&e);
        let e = reopen(e);
        assert_eq!(rows(&e), want, "{storage:?}: patches in the WAL");
        e.checkpoint().unwrap();
        patch(&e, 2);
        let want = rows(&e);
        let e = reopen(e);
        assert_eq!(rows(&e), want, "{storage:?}: after a checkpoint");
        e.maintain_storage();
        e.checkpoint().unwrap();
        patch(&e, 3);
        let want = rows(&e);
        let e = reopen(e);
        assert_eq!(rows(&e), want, "{storage:?}: bases in runs");
    }
}

/// An index on a patched column, built while patches of it and of other slots commit, equals
/// a filter of the table.
#[test]
fn an_index_built_during_patches() {
    for storage in STORAGES {
        let vfs = SimVfs::new(8);
        let (e, t, ids) = engine(&vfs, storage, 200);
        let (i, _) = e.create_index("items_a", t, A).unwrap();
        for round in 0..20i64 {
            let mut tx = e.begin();
            for (n, id) in ids
                .iter()
                .enumerate()
                .skip(usize::try_from(round).unwrap())
                .step_by(7)
            {
                let n = i64::try_from(n).unwrap();
                tx.update_columns(t, *id, &[(A, int(n % 5))]).unwrap();
                tx.update_columns(t, *id, &[(C, int(round))]).unwrap();
            }
            tx.commit().unwrap();
        }
        assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(10)));
        let tx = e.begin_read_only();
        let all = tx.scan(t).unwrap();
        for v in 0..200 {
            let mut want: Vec<(RowId, Row)> = all
                .iter()
                .filter(|(_, r)| r.values()[1] == int(v))
                .cloned()
                .collect();
            want.sort_by_key(|(id, _)| *id);
            let mut got = tx.index_lookup(i, &int(v)).unwrap();
            got.sort_by_key(|(id, _)| *id);
            assert_eq!(got, want, "{storage:?} a = {v}");
        }
    }
}

/// Patch rule: with indexes on `k`, `a` and `c`, a patch of `c`
/// leaves the indexes on `k` and `a` untouched (dirty length and `dirty_inserts` unchanged)
/// and their lookups correct; it moves the row's code in the index on `c`. Per docs/internals/indexes-and-segments.md,
/// a full-row update dirties only the indexes whose value it changes.
#[test]
fn patches_skip_indexes_on_other_columns() {
    for storage in STORAGES {
        let vfs = SimVfs::new(9);
        let (e, t, ids) = engine(&vfs, storage, 20);
        let index = |name: &str, c| e.create_index(name, t, c).unwrap().0;
        let (ia, ib, ic) = (index("ia", A), index("ik", ColumnId::ZERO), index("ic", C));
        for i in [ia, ib, ic] {
            assert!(e.wait_for_index(i, e.visible_ts(), Duration::from_secs(10)));
        }
        let counters = |i| (e.index_dirty_len(i), e.index_dirty_inserts(i));
        let (a0, b0, c0) = (counters(ia), counters(ib), counters(ic));
        let mut tx = e.begin();
        for id in &ids[..5] {
            tx.update_columns(t, *id, &[(C, int(7))]).unwrap();
        }
        tx.commit().unwrap();
        assert_eq!(counters(ia), a0, "{storage:?}: the index on a is untouched");
        assert_eq!(counters(ib), b0, "{storage:?}: the index on k is untouched");
        let (_, c_inserts) = counters(ic);
        assert_eq!(
            c_inserts,
            c0.1.map(|n| n + 5),
            "{storage:?}: five rows entered c's D"
        );
        let tx = e.begin_read_only();
        assert_eq!(tx.index_lookup(ic, &int(7)).unwrap().len(), 5);
        assert_eq!(tx.index_lookup(ic, &int(0)).unwrap().len(), 15);
        assert_eq!(tx.index_lookup(ia, &int(3)).unwrap().len(), 1);
        assert_eq!(tx.index_lookup(ib, &int(4)).unwrap().len(), 1);
        drop(tx);
        // docs/internals/indexes-and-segments.md: a full-row update that keeps every indexed value (row 9 written
        // back as it is) dirties no index; each index counts it as an unchanged skip.
        let skips = |i| e.index_unchanged_skips(i).unwrap();
        let skips0 = (skips(ia), skips(ib), skips(ic));
        let c1 = counters(ic);
        let mut tx = e.begin();
        tx.update(t, ids[9], row(9, 9, Some("x"), 0)).unwrap();
        tx.commit().unwrap();
        assert_eq!(counters(ia), a0, "{storage:?}: a kept");
        assert_eq!(counters(ib), b0, "{storage:?}: k kept");
        assert_eq!(counters(ic), c1, "{storage:?}: c kept");
        assert_eq!(
            (skips(ia), skips(ib), skips(ic)),
            (skips0.0 + 1, skips0.1 + 1, skips0.2 + 1),
            "{storage:?}"
        );
        // Review of items 1–2 (L3): the skipped indexes still answer for row 9.
        let lookups = |e: &Engine| {
            let tx = e.begin_read_only();
            let n = |i, v| tx.index_lookup(i, &int(v)).unwrap().len();
            [n(ia, 9), n(ia, 10), n(ib, 9), n(ic, 0), n(ic, 7)]
        };
        assert_eq!(
            lookups(&e),
            [1, 1, 1, 15, 5],
            "{storage:?} after the kept update"
        );
        // A full-row update that changes `a` dirties the index on `a` only.
        let mut tx = e.begin();
        tx.update(t, ids[9], row(9, 10, Some("x"), 0)).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            e.index_dirty_inserts(ia),
            a0.1.map(|n| n + 1),
            "{storage:?}"
        );
        assert_eq!(counters(ib), b0, "{storage:?}: k kept");
        assert_eq!(counters(ic), c1, "{storage:?}: c kept");
        assert_eq!(
            lookups(&e),
            [0, 2, 1, 15, 5],
            "{storage:?} after a = 10 (row 10 holds 10)"
        );
    }
}

/// Per-index dirty-column skip on `WriteOp::Patch` for both `ORDERED` and `UNIQUE` secondary
/// indexes: patching a column untouched by a `UNIQUE` or `ORDERED` index leaves that index
/// uninvolved while preserving same-transaction unique checks, `row_id_by_unique_index`,
/// multi-step patches, savepoint rollbacks, composite unique keys, and post-delete pre-images.
#[test]
fn patch_skips_untouched_ordered_and_unique_indexes_per_index() {
    use rizzdb_core::KeyRange;

    for storage in STORAGES {
        let vfs = SimVfs::new(41);
        let (e, t, ids) = engine(&vfs, storage, 10);
        // Seed unique b values ("sku-0".."sku-9") before creating UNIQUE(b) and UNIQUE(a, b).
        let mut seed = e.begin();
        for (i, &id) in ids.iter().enumerate() {
            seed.update_columns(t, id, &[(B, Value::Text(format!("sku-{i}").into()))])
                .unwrap();
        }
        seed.commit().unwrap();

        // Table schema: (k: Int64 PK, a: Int64, b: Text, c: Int64).
        let (ix_uniq_b, _) = e
            .create_ordered_index("ix_uniq_b", t, vec![B], true)
            .unwrap();
        let (ix_ord_a, _) = e
            .create_ordered_index("ix_ord_a", t, vec![A], false)
            .unwrap();
        let (ix_ord_c, _) = e
            .create_ordered_index("ix_ord_c", t, vec![C], false)
            .unwrap();
        let (ix_comp_ab, _) = e
            .create_ordered_index("ix_comp_ab", t, vec![A, B], true)
            .unwrap();
        for ix in [ix_uniq_b, ix_ord_a, ix_ord_c, ix_comp_ab] {
            e.wait_index_ready(ix, Duration::from_secs(10)).unwrap();
        }

        // 1. Patch `c` via `update_columns` and `update_batch_with` on a table with UNIQUE(b):
        //    same-txn unique lookup & duplicate-insert detection must still see untouched `sku-0`.
        let mut tx = e.begin();
        tx.update_columns(t, ids[0], &[(C, int(77))]).unwrap();
        tx.update_batch_with(t, &[ids[1]], &[C], |_, out| {
            out[0] = int(88);
            Ok(())
        })
        .unwrap();
        // Same-txn lookup and FK-existence check by unchanged UNIQUE(b) must still find patched rows.
        let probe_row0 = row(999, 0, Some("sku-0"), 0);
        let probe_row1 = row(999, 0, Some("sku-1"), 0);
        assert_eq!(
            tx.row_id_by_unique_index(t, ix_uniq_b, &probe_row0)
                .unwrap(),
            Some(ids[0]),
            "{storage:?}: unique lookup on patched row 0"
        );
        assert_eq!(
            tx.row_id_by_unique_index(t, ix_uniq_b, &probe_row1)
                .unwrap(),
            Some(ids[1]),
            "{storage:?}: unique lookup on batch-patched row 1"
        );
        assert!(
            tx.assert_unique_index_exists(t, ix_uniq_b, &probe_row0)
                .unwrap(),
            "{storage:?}: assert_unique_index_exists on patched row 0"
        );
        assert!(
            tx.assert_unique_index_exists(t, ix_uniq_b, &probe_row1)
                .unwrap(),
            "{storage:?}: assert_unique_index_exists on batch-patched row 1"
        );
        // Same-txn INSERT colliding with patched row 0's untouched UNIQUE(b) must fail.
        let dup_err = tx
            .insert(t, row(100, 100, Some("sku-0"), 0))
            .expect_err("duplicate sku-0 against patched row must fail");
        assert!(
            matches!(dup_err, Error::UniqueViolation { index, .. } if index == ix_uniq_b),
            "{storage:?}: expected UniqueViolation on ix_uniq_b, got {dup_err:?}"
        );
        // Same-txn composite UNIQUE(a, b): updating `b` on row 2 to `"sku-1"` fails.
        let dup_b = tx
            .update_columns(t, ids[2], &[(B, Value::Text("sku-1".into()))])
            .expect_err("duplicate sku-1 via update_columns must fail");
        assert!(
            matches!(dup_b, Error::UniqueViolation { index, .. } if index == ix_uniq_b),
            "{storage:?}: expected UniqueViolation on ix_uniq_b, got {dup_b:?}"
        );
        tx.commit().unwrap();

        // 2. Multi-step patches on the same row (`c` -> `a` -> savepoint -> `b` -> rollback -> delete)
        //    must capture every touched index's committed pre-image and clean up all indexes.
        let mut tx = e.begin();
        tx.update_columns(t, ids[3], &[(C, int(55))]).unwrap();
        tx.update_columns(t, ids[3], &[(A, int(333))]).unwrap();
        let sp = tx.savepoint();
        tx.update_columns(t, ids[3], &[(B, Value::Text("sku-3-new".into()))])
            .unwrap();
        // Inside savepoint, old "sku-3" is freed and "sku-3-new" is held.
        assert_eq!(
            tx.row_id_by_unique_index(t, ix_uniq_b, &row(0, 0, Some("sku-3-new"), 0))
                .unwrap(),
            Some(ids[3])
        );
        assert_eq!(
            tx.row_id_by_unique_index(t, ix_uniq_b, &row(0, 0, Some("sku-3"), 0))
                .unwrap(),
            None
        );
        tx.rollback_to(sp);
        // After rollback, "sku-3" is live again and colliding insert must fail.
        assert_eq!(
            tx.row_id_by_unique_index(t, ix_uniq_b, &row(0, 0, Some("sku-3"), 0))
                .unwrap(),
            Some(ids[3])
        );
        assert!(matches!(
            tx.insert(t, row(101, 101, Some("sku-3"), 0)),
            Err(Error::UniqueViolation { index, .. }) if index == ix_uniq_b
        ));
        // Now delete patched row 3: must emit tombstones for ALL four ordered/unique indexes.
        tx.delete(t, ids[3]).unwrap();
        // Re-inserting "sku-3" after deleting row 3 must now succeed.
        let r_re = tx.insert(t, row(102, 30, Some("sku-3"), 9)).unwrap();
        tx.commit().unwrap();

        // 3. Composite UNIQUE(a, c): patching only `a` on row 4 to match row 5's `(a, c)`
        //    must still enforce UniqueViolation on the composite index.
        let (ix_comp_ac, _) = e
            .create_ordered_index("ix_comp_ac", t, vec![A, C], true)
            .unwrap();
        e.wait_index_ready(ix_comp_ac, Duration::from_secs(10))
            .unwrap();
        let mut tx = e.begin();
        // Rows 4 and 5 both have c = 0; row 5 has a = 5.
        let dup_comp = tx
            .update_columns(t, ids[4], &[(A, int(5))])
            .expect_err("single-column patch colliding on composite UNIQUE(a, c) must fail");
        assert!(
            matches!(dup_comp, Error::UniqueViolation { index, .. } if index == ix_comp_ac),
            "{storage:?}: expected UniqueViolation on ix_comp_ac, got {dup_comp:?}"
        );
        tx.update_columns(t, ids[4], &[(A, int(444))]).unwrap();
        tx.commit().unwrap();

        // Verify exact ordered index contents and online structural integrity.
        let ro = e.begin_read_only();
        assert_eq!(
            ro.row_id_by_unique_index(t, ix_uniq_b, &row(0, 0, Some("sku-3"), 0))
                .unwrap(),
            Some(r_re),
            "{storage:?}: sku-3 belongs to re-inserted row"
        );
        let all_a = ro.index_range(ix_ord_a, &KeyRange::all(), None).unwrap();
        assert_eq!(all_a.len(), 10, "{storage:?}: ix_ord_a exact cardinality");
        assert!(
            !all_a.iter().any(|(rid, _)| *rid == ids[3]),
            "{storage:?}: deleted row 3 absent from ix_ord_a"
        );
        let all_c = ro.index_range(ix_ord_c, &KeyRange::all(), None).unwrap();
        assert_eq!(all_c.len(), 10, "{storage:?}: ix_ord_c exact cardinality");
        drop(ro);

        // 4. Patch non-indexed col + staged non-unique CREATE INDEX + DROP COLUMN upgrading
        //    Patch -> Update must keep untouched UNIQUE(b) enforced for subsequent inserts.
        e.add_column(
            t,
            ColumnDef {
                name: "extra".to_owned(),
                data_type: DataType::Int64,
                nullable: true,
            },
            Value::Null,
        )
        .unwrap();
        let extra = ColumnId::new(4);
        let mut tx = e.begin();
        tx.update_columns(t, ids[0], &[(extra, int(123))]).unwrap();
        tx.create_index_def(
            "ix_a_extra",
            t,
            rizzdb_core::IndexKind::ordered_plain(vec![A], vec![false], false),
            false,
        )
        .unwrap();
        tx.drop_column(t, extra).unwrap();
        let dup_after_ddl = tx
            .insert(
                t,
                Row::new(vec![
                    int(900),
                    int(900),
                    Value::Text("sku-0".into()),
                    int(0),
                    Value::Null,
                ]),
            )
            .expect_err("UNIQUE(b) must stay enforced after non-unique CREATE INDEX + DROP COLUMN");
        assert!(
            matches!(dup_after_ddl, Error::UniqueViolation { index, .. } if index == ix_uniq_b),
            "{storage:?}: expected UniqueViolation on ix_uniq_b after DDL upgrade, got {dup_after_ddl:?}"
        );
        tx.commit().unwrap();

        let report = e.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
        assert!(report.is_ok(), "{storage:?}: verify failed: {report:?}");
    }
}
