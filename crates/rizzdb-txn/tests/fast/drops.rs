//! `drop_index` (ordered and bitmap) on every storage (docs/internals/indexes-and-segments.md).
//!
//! After a drop every read of the representation answers `NotCovered`, also at a snapshot
//! older than the drop that still lists it; a writer of the table from before a drop of an
//! ordered index retries (`index_version`), its uniqueness probe of the dropped index skipped;
//! `drop_column` of the formerly referenced column succeeds; the name is free again; the LSM
//! table's tree leaves the version and the manifest; recovery replays the drops (with the drop
//! above and below a checkpoint).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexColumn, KeyRange, Row, TableDefInput, TableId, Value,
};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

const A: ColumnId = ColumnId::new(1);
const B: ColumnId = ColumnId::new(2);
const STORAGES: [RowStorage; 3] = [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column];

fn table() -> TableDefInput {
    let c = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: vec![c("k"), c("a"), c("b")],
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

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(k % 5), Value::Int64(k)])
}

fn all() -> KeyRange {
    KeyRange::index(
        &[IndexColumn {
            data_type: DataType::Int64,
            nullable: false,
            desc: false,
        }],
        &[],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap()
}

fn not_covered<T: std::fmt::Debug>(r: rizzdb_core::Result<T>) -> bool {
    matches!(r, Err(Error::NotCovered(_)))
}

fn load(e: &Engine, t: TableId, n: i64) {
    let mut tx = e.begin();
    for k in 0..n {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
}

/// An ordered index (unique, built by the empty create, and non-unique, built online) dropped
/// with a reader and a writer from before the drop; then the column, the name, the tree and
/// a reopen.
#[test]
fn dropping_an_ordered_index() {
    for storage in STORAGES {
        for checkpoint_after in [false, true] {
            let vfs = SimVfs::new(1);
            let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            let (u, _) = e
                .create_ordered_index_empty("t_b", t, vec![B], true)
                .unwrap();
            load(&e, t, 300);
            let (i, _) = e.create_ordered_index("t_a", t, vec![A], false).unwrap();
            e.wait_index_ready(i, Duration::from_secs(30)).unwrap();
            e.checkpoint_flushing().unwrap();
            assert_eq!(
                e.begin_read_only()
                    .index_entries(i, &all(), None)
                    .unwrap()
                    .len(),
                300
            );
            let runs_before: Vec<_> = if storage.is_lsm() {
                assert!(e.lsm_status(t).unwrap().index_runs > 0);
                e.lsm_run_ids(t)
            } else {
                Vec::new()
            };
            let old = e.begin_read_only();
            let mut writer = e.begin();
            e.drop_index(i).unwrap();
            e.drop_index(u).unwrap();
            assert!(not_covered(old.index_entries(i, &all(), None)));
            assert!(not_covered(old.get_by_unique(u, &[Value::Int64(3)])));
            assert!(not_covered(e.begin_read_only().index_range(
                i,
                &all(),
                None
            )));
            // The probe of the dropped unique index is skipped; the commit retries.
            writer.insert(t, row(3_000)).unwrap();
            assert_eq!(
                writer.commit().unwrap_err(),
                Error::SchemaChanged { table: t }
            );
            assert!(matches!(e.drop_index(i), Err(Error::UnknownIndex { .. })));
            // Writes after the drop, the column and the name.
            load_more(&e, t);
            if storage.is_lsm() {
                let status = e.lsm_status(t).unwrap();
                assert_eq!(status.index_trees, 0, "{status:?}");
            }
            e.drop_column(t, A).unwrap();
            let (again, _) = e.create_ordered_index("t_b", t, vec![B], false).unwrap();
            e.wait_index_ready(again, Duration::from_secs(30)).unwrap();
            drop(old);
            if checkpoint_after {
                e.checkpoint_flushing().unwrap();
                // The dropped trees' runs left the version and the manifest: their files are
                // gone once no root holds them.
                let now = e.lsm_run_ids(t);
                let files = vfs.list().unwrap();
                for id in runs_before.iter().filter(|r| !now.contains(r)) {
                    let name = rizzdb_log::files::file_name(*id, rizzdb_log::files::FileKind::Run);
                    assert!(!files.contains(&name), "{name} retired");
                }
            }
            drop(e);
            let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
            let tx = e.begin_read_only();
            assert!(not_covered(tx.index_entries(i, &all(), None)));
            assert_eq!(tx.index_entries(again, &all(), None).unwrap().len(), 310);
            assert_eq!(tx.scan(t).unwrap().len(), 310);
            if storage.is_lsm() {
                assert_eq!(e.lsm_status(t).unwrap().index_trees, 1);
            }
        }
    }
}

fn load_more(e: &Engine, t: TableId) {
    let mut tx = e.begin();
    for k in 1_000..1_010 {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
}

/// A drop during an online build ends the build: `wait_index_ready` answers `UnknownIndex`.
#[test]
fn dropping_an_index_while_it_builds() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let mut cfg = config(storage);
        cfg.test.work_batch = 16;
        let e = Engine::create(Arc::new(SimVfs::new(2)), cfg).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 200);
        let (i, _) = e.create_ordered_index("t_a", t, vec![A], false).unwrap();
        for _ in 0..4 {
            e.build_step(i);
        }
        e.drop_index(i).unwrap();
        assert!(matches!(
            e.wait_index_ready(i, Duration::from_secs(5)),
            Err(Error::UnknownIndex { .. })
        ));
        assert!(e.index_build_state(i).is_none());
        load_more(&e, t);
        e.checkpoint_flushing().unwrap();
    }
}

/// Two bitmap indexes dropped: their reads answer `NotCovered` at an older
/// snapshot too, `drop_column` of their columns succeeds, the names are free, and a reopen
/// (after a checkpoint that persisted them, and with the drop in the replayed tail) does not
/// bring them back.
#[test]
fn dropping_two_bitmap_indexes() {
    for storage in [RowStorage::Reference, RowStorage::Lsm] {
        for drop_in_tail in [false, true] {
            let vfs = SimVfs::new(3);
            let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            load(&e, t, 100);
            let (i, _) = e.create_index("t_a_bitmap", t, A).unwrap();
            let (j, _) = e.create_index("t_b_bitmap", t, B).unwrap();
            let ts = e.visible_ts();
            assert!(e.wait_for_index(i, ts, Duration::from_secs(30)));
            assert!(e.wait_for_index(j, ts, Duration::from_secs(30)));
            assert_eq!(
                e.begin_read_only()
                    .index_lookup(i, &Value::Int64(2))
                    .unwrap()
                    .len(),
                20
            );
            if drop_in_tail {
                e.checkpoint().unwrap();
            }
            let old = e.begin_read_only();
            e.drop_index(i).unwrap();
            e.drop_index(j).unwrap();
            assert!(not_covered(old.index_lookup(i, &Value::Int64(2))));
            assert!(not_covered(old.facet_counts(j)));
            assert!(matches!(e.drop_index(j), Err(Error::UnknownIndex { .. })));
            drop(old);
            e.drop_column(t, B).unwrap();
            let (i2, _) = e.create_index("t_a_bitmap", t, A).unwrap();
            if !drop_in_tail {
                e.checkpoint().unwrap();
            }
            drop(e);
            let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
            let tx = e.begin_read_only();
            assert!(not_covered(tx.facet_counts(j)));
            let ts = e.visible_ts();
            assert!(e.wait_for_index(i2, ts, Duration::from_secs(30)));
            assert_eq!(
                e.begin_read_only()
                    .index_lookup(i2, &Value::Int64(2))
                    .unwrap()
                    .len(),
                20
            );
            assert!(not_covered(
                e.begin_read_only().index_lookup(i, &Value::Int64(2))
            ));
        }
    }
}

/// Review of 8, 7b, 9 (H1): a plain flush after a drop leaves the dropped index's tree out of
/// the manifest entry and raises its `replay_from` above the index's creation. A reopen without
/// a checkpoint replays the `DropIndex` and opens: (A) the index created below the last
/// checkpoint (the open-time check), (B) above it (the replayed `CreateIndex`'s check).
#[test]
fn a_flush_after_a_drop_reopens() {
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        for created_below_checkpoint in [true, false] {
            let vfs = SimVfs::new(5);
            let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            load(&e, t, 50);
            if !created_below_checkpoint {
                e.checkpoint_flushing().unwrap();
            }
            let (i, _) = e.create_ordered_index("t_a", t, vec![A], false).unwrap();
            e.wait_index_ready(i, Duration::from_secs(30)).unwrap();
            if created_below_checkpoint {
                e.checkpoint_flushing().unwrap();
            }
            load_more(&e, t);
            e.drop_index(i).unwrap();
            let mut tx = e.begin();
            tx.insert(t, row(2_000)).unwrap();
            tx.commit().unwrap();
            e.lsm_freeze(t).unwrap();
            while e.lsm_flush(t).unwrap() {}
            drop(e);
            let e = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
            assert_eq!(e.begin_read_only().scan(t).unwrap().len(), 61);
            assert!(not_covered(e.begin_read_only().index_entries(
                i,
                &all(),
                None
            )));
        }
    }
}

/// A delete-only transaction whose snapshot predates `DROP TABLE` must fail at commit with
/// `UnknownTable` instead of writing tombstones into a dropped table.
#[test]
fn delete_only_txn_into_concurrently_dropped_table_fails() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(42);
        let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        load(&e, t, 5);

        let mut tx = e.begin();
        let rows = tx.scan(t).unwrap();
        assert_eq!(rows.len(), 5);
        tx.delete(t, rows[0].0).unwrap();

        // Concurrently drop the table before the delete-only transaction commits.
        e.drop_table(t).unwrap();

        assert!(
            matches!(tx.commit(), Err(Error::UnknownTable { .. })),
            "delete-only commit into dropped table must fail with UnknownTable ({storage:?})"
        );

        // Reopen recovers cleanly with the table dropped.
        drop(e);
        let reopened = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
        assert!(matches!(
            reopened.begin_read_only().scan(t),
            Err(Error::UnknownTable { .. })
        ));
    }
}

/// `drop_table` atomically drops live indexes and the table, keeps older snapshots readable
/// until they finish, and reclaims the table authority and on-disk run files once the version
/// horizon passes the drop commit.
#[test]
fn dropping_table_is_atomic_and_reclaims_memory_and_runs() {
    for storage in STORAGES {
        for checkpoint_after in [false, true] {
            let vfs = SimVfs::new(77);
            let e = Engine::create(Arc::new(vfs.clone()), config(storage)).unwrap();
            let (t, _) = e.create_table(table()).unwrap();
            load(&e, t, 120);
            let (ord, _) = e.create_ordered_index("t_ord", t, vec![A], false).unwrap();
            e.wait_index_ready(ord, Duration::from_secs(30)).unwrap();
            let (bmp, _) = e.create_index("t_bmp", t, B).unwrap();
            let ts = e.visible_ts();
            assert!(e.wait_for_index(bmp, ts, Duration::from_secs(30)));
            e.checkpoint_flushing().unwrap();

            let runs_before: Vec<_> = if storage.is_lsm() {
                let ids = e.lsm_run_ids(t);
                assert!(!ids.is_empty(), "expected flushed LSM runs for {storage:?}");
                ids
            } else {
                Vec::new()
            };

            let old = e.begin_read_only();
            e.drop_table(t).unwrap();

            // Older snapshot still reads the dropped table even across a checkpoint, while its
            // dropped indexes report NotCovered.
            assert_eq!(old.scan(t).unwrap().len(), 120);
            assert!(not_covered(old.index_entries(ord, &all(), None)));
            assert!(not_covered(old.index_lookup(bmp, &Value::Int64(1))));
            if checkpoint_after {
                e.checkpoint_flushing().unwrap();
                assert_eq!(old.scan(t).unwrap().len(), 120);
            }

            // Newer snapshot sees the table and all its indexes gone atomically.
            let newer = e.begin_read_only();
            assert!(matches!(newer.scan(t), Err(Error::UnknownTable { .. })));
            assert!(not_covered(newer.index_entries(ord, &all(), None)));
            assert!(matches!(
                newer.index_lookup(bmp, &Value::Int64(1)),
                Err(Error::UnknownTable { .. } | Error::NotCovered(_))
            ));
            drop(newer);

            // Once the older snapshot drops, GC/checkpoint reaps the table authority and
            // deletes its retired run files from disk.
            drop(old);
            if checkpoint_after {
                e.checkpoint_flushing().unwrap();
                if storage.is_lsm() {
                    assert!(
                        e.lsm_status(t).is_none(),
                        "reaped LSM table authority must be removed from catalog"
                    );
                    let files = vfs.list().unwrap();
                    for id in &runs_before {
                        let name =
                            rizzdb_log::files::file_name(*id, rizzdb_log::files::FileKind::Run);
                        assert!(
                            !files.contains(&name),
                            "dropped table run file {name} must be deleted after checkpoint"
                        );
                    }
                }
            } else {
                e.gc();
                if storage.is_lsm() {
                    assert!(
                        e.lsm_status(t).is_none(),
                        "reaped LSM table authority must be removed from catalog after GC"
                    );
                }
            }

            // Reopen recovers cleanly without the dropped table and allows name reuse.
            drop(e);
            let reopened = Engine::open(Arc::new(vfs.clone()), config(storage)).unwrap();
            assert!(matches!(
                reopened.begin_read_only().scan(t),
                Err(Error::UnknownTable { .. })
            ));
            let (t2, _) = reopened.create_table(table()).unwrap();
            assert_ne!(t2, t);
            load(&reopened, t2, 5);
            assert_eq!(reopened.begin_read_only().scan(t2).unwrap().len(), 5);
        }
    }
}

/// Concurrent `DROP INDEX` racing background LSM flushes and compactions must not panic the
/// table's background storage task or cause `Engine::close()` to return `TaskPanicked`.
#[test]
#[allow(clippy::disallowed_methods)] // client writer thread exercising concurrent DDL vs background compaction
fn drop_index_racing_background_compaction_does_not_panic_storage_task() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let vfs = SimVfs::new(0xD209);
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        lsm: LsmConfig::tiny(),
        maintenance: rizzdb_txn::Maintenance::Background { workers: 2 },
        ..EngineConfig::default()
    };
    let e = Arc::new(Engine::create(Arc::new(vfs.clone()), cfg).unwrap());
    let (t, _) = e.create_table(table()).unwrap();
    load(&e, t, 80);

    let stop = Arc::new(AtomicBool::new(false));
    let writer_engine = Arc::clone(&e);
    let writer_stop = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut next_k = 80i64;
        while !writer_stop.load(Ordering::Acquire) {
            let mut tx = writer_engine.begin();
            for _ in 0..8 {
                let _ = tx.insert(t, row(next_k));
                next_k += 1;
            }
            let _ = tx.commit();
        }
        next_k
    });

    for round in 0..16 {
        let name = format!("idx_race_{round}");
        let (ix, _) = e.create_ordered_index(&name, t, vec![A], false).unwrap();
        let _ = e.wait_index_ready(ix, Duration::from_secs(5));
        // Let background flushes/compactions pick up the new index tree, then drop it mid-flight.
        std::thread::yield_now();
        e.drop_index(ix).unwrap();
    }

    stop.store(true, Ordering::Release);
    let _ = writer.join().unwrap();

    // If the storage task panicked on a dropped index tree, `close()` returns `TaskPanicked`.
    Arc::try_unwrap(e)
        .expect("sole engine handle")
        .close()
        .unwrap();
}

/// Helper: creates table `t(k, u0..u{n-1})` with `n` ready UNIQUE ordered indexes and 1 row.
fn create_multi_unique_table(e: &Engine, n_unique: usize) -> TableId {
    let mut columns = vec![ColumnDef {
        name: "k".to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    }];
    for i in 0..n_unique {
        columns.push(ColumnDef {
            name: format!("u{i}"),
            data_type: DataType::Int64,
            nullable: false,
        });
    }
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("t"),
            columns,
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    for i in 0..n_unique {
        let (ix, _) = e
            .create_ordered_index_on_empty_table(
                &format!("u_idx_{i}"),
                t,
                vec![ColumnId::new(u16::try_from(i + 1).unwrap())],
                vec![false],
                true,
            )
            .unwrap();
        e.wait_index_ready(ix, Duration::from_secs(5)).unwrap();
    }
    let mut vals = vec![Value::Int64(1)];
    for _ in 0..n_unique {
        vals.push(Value::Int64(100));
    }
    let mut tx = e.begin();
    tx.insert(t, Row::new(vals)).unwrap();
    tx.commit().unwrap();
    t
}

fn check_all_unique_enforced(e: &Engine, t: TableId, n_unique: usize, seed_key: i64) {
    // Verify every unique index exists in the catalog and rejects duplicates.
    let ro = e.begin_read_only();
    for i in 0..n_unique {
        assert!(
            ro.index("public", &format!("u_idx_{i}")).is_some(),
            "unique index u_idx_{i} missing after reopen"
        );
    }
    drop(ro);

    // Insert a baseline row with unique values = seed_key, then verify each column rejects a dup.
    let mut base = vec![Value::Int64(seed_key)];
    for i in 0..n_unique {
        base.push(Value::Int64(seed_key * 1000 + i64::try_from(i).unwrap()));
    }
    let mut tx = e.begin();
    tx.insert(t, Row::new(base.clone())).unwrap();
    tx.commit().unwrap();

    for i in 0..n_unique {
        let mut dup = vec![Value::Int64(seed_key + 100 + i64::try_from(i).unwrap())];
        for j in 0..n_unique {
            if j == i {
                dup.push(base[j + 1].clone());
            } else {
                dup.push(Value::Int64(
                    (seed_key + 500) * 1000 + i64::try_from(i * 100 + j).unwrap(),
                ));
            }
        }
        let mut tx = e.begin();
        let res = tx
            .insert(t, Row::new(dup))
            .and_then(|_| tx.commit().map(|_| ()));
        assert!(
            matches!(res, Err(Error::UniqueViolation { .. })),
            "unique index u_idx_{i} failed to enforce after reopen: {res:?}"
        );
    }
}

/// `DROP TABLE` and `TRUNCATE` on a multi-UNIQUE-index table commit as one atomic WAL batch
/// frame (`docs/internals/mvcc-and-transactions.md` amendment): tearing the WAL at any byte offset recovers either the complete
/// pre-DDL state (all unique indexes intact) or the complete post-DDL state, never a table
/// missing a subset of its unique indexes.
#[test]
fn drop_table_and_truncate_are_crash_atomic_with_many_unique_indexes() {
    const N_UNIQUE: usize = 6;
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        for is_truncate in [false, true] {
            let vfs = SimVfs::new(if is_truncate { 0xE780 } else { 0xD809 });
            let mut cfg = config(storage);
            cfg.durable.preallocate = false;
            let e = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
            let t = create_multi_unique_table(&e, N_UNIQUE);

            // Find the active WAL file length before the DDL statement.
            let wal_name = vfs
                .list()
                .unwrap()
                .into_iter()
                .filter(|n| n.starts_with("wal-"))
                .max()
                .unwrap();
            let pre_len = vfs.open(&wal_name).unwrap().read_all().unwrap().len();

            if is_truncate {
                e.truncate_table(t).unwrap();
            } else {
                e.drop_table(t).unwrap();
            }

            // Pick the segment where the DDL frame landed (may have rolled over).
            let post_wal_name = vfs
                .list()
                .unwrap()
                .into_iter()
                .filter(|n| n.starts_with("wal-"))
                .max()
                .unwrap();
            let full_wal = vfs.open(&post_wal_name).unwrap().read_all().unwrap();
            let start_off = if post_wal_name == wal_name {
                pre_len
            } else {
                // New segment starts with the segment header; tear across the entire new file.
                0
            };
            assert!(full_wal.len() > start_off, "DDL must append a WAL frame");

            // Tear the WAL frame across byte offsets spanning the entire newly appended DDL
            // record BEFORE dropping `e` (simulating SIGKILL without clean shutdown): every
            // partial prefix must recover the untouched pre-DDL table with all `N_UNIQUE`
            // indexes; the full record must recover the complete post-DDL state.
            let delta = full_wal.len() - start_off;
            let mut offsets: Vec<usize> = (0..delta)
                .step_by((delta / 6).max(1))
                .map(|off| start_off + off)
                .collect();
            offsets.push(full_wal.len() - 1);
            offsets.push(full_wal.len());

            for cut in offsets {
                let crashed = vfs.crash(cut as u64);
                // Replace the active WAL segment with its torn prefix.
                crashed.remove(&post_wal_name).unwrap();
                let mut f = crashed.create(&post_wal_name).unwrap();
                f.append(&full_wal[..cut]).unwrap();
                f.sync().unwrap();
                drop(f);
                crashed.sync_dir().unwrap();

                let reopened = Engine::open(Arc::new(crashed), cfg.clone()).unwrap();
                let ro = reopened.begin_read_only();
                match ro.table(&rizzdb_core::ObjectName::in_public("t")) {
                    Err(Error::UnknownTableName { .. }) => {
                        assert!(
                            !is_truncate && cut == full_wal.len(),
                            "table vanished unexpectedly (is_truncate={is_truncate}, cut={cut}/{})",
                            full_wal.len()
                        );
                    }
                    Ok(tid) => {
                        assert!(
                            is_truncate || cut < full_wal.len(),
                            "dropped table survived full WAL frame"
                        );
                        let rows = ro.scan(tid).unwrap();
                        if cut == full_wal.len() {
                            assert!(is_truncate);
                            assert_eq!(rows.len(), 0, "truncated table must be empty");
                        } else {
                            assert_eq!(rows.len(), 1, "torn DDL must preserve existing row");
                        }
                        drop(ro);
                        check_all_unique_enforced(&reopened, tid, N_UNIQUE, 50);
                    }
                    Err(e) => panic!("unexpected error looking up table t: {e:?}"),
                }
            }
        }
    }
}

/// Tiny WAL segment sizes force segment rollovers right across `drop_table` and `truncate_table`
/// on a multi-index table; because each statement is one atomic `CatalogChange::Batch` frame,
/// recovery across a rollover never exposes a half-applied DDL.
#[test]
fn drop_table_and_truncate_across_wal_rollover_are_atomic() {
    const N_UNIQUE: usize = 12;
    for is_truncate in [false, true] {
        let vfs = SimVfs::new(if is_truncate { 0x7001 } else { 0x7002 });
        let mut cfg = config(RowStorage::Column);
        cfg.durable.segment_size = 512;
        let e = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
        let t = create_multi_unique_table(&e, N_UNIQUE);

        if is_truncate {
            e.truncate_table(t).unwrap();
        } else {
            e.drop_table(t).unwrap();
        }
        e.close().unwrap();

        let reopened = Engine::open(Arc::new(vfs), cfg).unwrap();
        let ro = reopened.begin_read_only();
        if is_truncate {
            let tid = ro.table(&rizzdb_core::ObjectName::in_public("t")).unwrap();
            assert_eq!(ro.scan(tid).unwrap().len(), 0);
            drop(ro);
            check_all_unique_enforced(&reopened, tid, N_UNIQUE, 200);
        } else {
            assert!(matches!(
                ro.table(&rizzdb_core::ObjectName::in_public("t")),
                Err(Error::UnknownTableName { .. })
            ));
        }
    }
}
