//! Integration tests for `Database::bulk_load` across row-primary LSM, column-primary LSM, and
//! ephemeral in-memory databases, covering crash-safe reopen, WAL replay after bulk load, snapshot
//! isolation, error atomicity, and fallback paths.

use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, Error, StorageKind, Value};
use tempfile::tempdir;

fn open_db(path: &std::path::Path, storage: StorageKind, create: bool) -> Database {
    let cfg = DatabaseConfig {
        storage,
        // Use compact WAL segments (32 KiB instead of the 64 MiB default) so StdVfs
        // preallocation and bulk-load rollovers stay fast on loaded CI runners while still
        // exercising full durable preallocation, rollover, and WAL replay.
        wal_segment_size: Some(32 * 1024),
        ..Default::default()
    };
    if create {
        Database::create_with(path, cfg).expect("create test database")
    } else {
        Database::open_with(path, cfg).expect("open test database")
    }
}

#[test]
fn bulk_load_row_reopen_wal_replay_and_indexes() {
    check_bulk_load_reopen_wal_replay_and_indexes(StorageKind::Row);
}

#[test]
fn bulk_load_column_reopen_wal_replay_and_indexes() {
    check_bulk_load_reopen_wal_replay_and_indexes(StorageKind::Column);
}

#[allow(clippy::unwrap_used)] // test helper shared by the row and column #[test]s above
fn check_bulk_load_reopen_wal_replay_and_indexes(storage: StorageKind) {
    {
        let dir = tempdir().unwrap();
        {
            let db = open_db(dir.path(), storage, true);
            db.execute("CREATE TABLE dims (id INT PRIMARY KEY, name TEXT NOT NULL)")
                .unwrap();
            db.execute(
                "CREATE TABLE facts (id INT PRIMARY KEY, dim_id INT NOT NULL, amount INT NOT NULL, note TEXT)",
            )
            .unwrap();

            // Sorted keys on `dims` (fast path skipping key sort).
            let dims_rows =
                (1..=25_i64).map(|i| vec![Value::Int64(i), Value::Text(format!("d-{i}").into())]);
            assert_eq!(db.bulk_load("dims", dims_rows).unwrap(), 25);

            // Unsorted keys on `facts` (exercises key sorting and duplicate scan) plus NULLs.
            let facts_rows = (0..200_i64).map(|idx| {
                let id = ((idx * 17) % 200) + 1;
                let dim_id = (id % 25) + 1;
                let note = if id % 5 == 0 {
                    Value::Null
                } else {
                    Value::Text(format!("n-{id}").into())
                };
                vec![
                    Value::Int64(id),
                    Value::Int64(dim_id),
                    Value::Int64(id * 10),
                    note,
                ]
            });
            assert_eq!(db.bulk_load("facts", facts_rows).unwrap(), 200);

            // Build a secondary index after bulk loading and settle.
            db.execute("CREATE INDEX facts_dim ON facts (dim_id, id)")
                .unwrap();
            assert!(
                db.wait_indexes_ready("facts", Duration::from_secs(30))
                    .unwrap()
            );
            assert!(db.settle(Duration::from_secs(30)).unwrap());

            let q = db
                .query("SELECT COUNT(*) AS n, SUM(amount) AS s FROM facts")
                .unwrap();
            assert_eq!(q.row(0).get_i64("n").unwrap(), Some(200));
            assert_eq!(q.row(0).get_i64("s").unwrap(), Some(200 * 201 / 2 * 10));

            let joined = db
                .query(
                    "SELECT f.id AS fid, d.name AS dname, f.note AS fnote FROM facts f JOIN dims d ON d.id = f.dim_id WHERE f.id = 100",
                )
                .unwrap();
            assert_eq!(joined.len(), 1);
            assert_eq!(joined.row(0).get_i64("fid").unwrap(), Some(100));
            assert_eq!(joined.row(0).get_str("dname").unwrap(), Some("d-1"));
            assert_eq!(joined.row(0).get_str("fnote").unwrap(), None);

            db.close().unwrap();
        }

        // Reopen 1: verify bulk-loaded data and index, then perform WAL-logged writes WITHOUT
        // checkpointing before close to test WAL continuity after bulk load's segment rollover.
        {
            let db = open_db(dir.path(), storage, false);
            let dims_cnt = db.query("SELECT COUNT(*) AS n FROM dims").unwrap();
            assert_eq!(dims_cnt.row(0).get_i64("n").unwrap(), Some(25));
            let idx_rows = db
                .query("SELECT id FROM facts WHERE dim_id = 7 ORDER BY id LIMIT 3")
                .unwrap();
            assert_eq!(idx_rows.len(), 3);
            assert_eq!(idx_rows.row(0).get_i64("id").unwrap(), Some(6));

            db.execute("INSERT INTO facts VALUES (201, 7, 9999, 'after-bulk')")
                .unwrap();
            db.execute("UPDATE facts SET amount = amount + 1 WHERE id = 10")
                .unwrap();
            db.execute("DELETE FROM facts WHERE id = 20").unwrap();
            db.close().unwrap();
        }

        // Reopen 2: verify WAL replay on top of the bulk-loaded runs, then checkpoint and reopen.
        {
            let db = open_db(dir.path(), storage, false);
            let q = db
                .query("SELECT COUNT(*) AS n, SUM(amount) AS s FROM facts")
                .unwrap();
            let expected_sum = 200 * 201 / 2 * 10 + 9999 + 1 - 200;
            assert_eq!(q.row(0).get_i64("n").unwrap(), Some(200));
            assert_eq!(q.row(0).get_i64("s").unwrap(), Some(expected_sum));

            let r201 = db
                .query("SELECT amount, note FROM facts WHERE id = 201")
                .unwrap();
            assert_eq!(r201.row(0).get_i64("amount").unwrap(), Some(9999));
            assert_eq!(r201.row(0).get_str("note").unwrap(), Some("after-bulk"));

            let r10 = db.query("SELECT amount FROM facts WHERE id = 10").unwrap();
            assert_eq!(r10.row(0).get_i64("amount").unwrap(), Some(101));

            let r20 = db.query("SELECT id FROM facts WHERE id = 20").unwrap();
            assert_eq!(r20.len(), 0);

            db.checkpoint().unwrap();
            db.close().unwrap();
        }

        // Reopen 3: post-checkpoint clean reopen.
        {
            let db = open_db(dir.path(), storage, false);
            let q = db.query("SELECT COUNT(*) AS n FROM facts").unwrap();
            assert_eq!(q.row(0).get_i64("n").unwrap(), Some(200));
            db.close().unwrap();
        }
    }
}

#[test]
fn bulk_load_respects_snapshot_isolation() {
    for storage in [StorageKind::Row, StorageKind::Column] {
        let dir = tempdir().unwrap();
        let db = open_db(dir.path(), storage, true);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT NOT NULL)")
            .unwrap();

        let mut reader = db.connect();
        reader.begin().unwrap();
        let before = reader.query("SELECT COUNT(*) AS n FROM t").unwrap();
        assert_eq!(before.row(0).get_i64("n").unwrap(), Some(0));

        let loaded = db
            .bulk_load(
                "t",
                (1..=100_i64).map(|i| vec![Value::Int64(i), Value::Int64(i * 2)]),
            )
            .unwrap();
        assert_eq!(loaded, 100);

        // Snapshot started before bulk_load must still see 0 rows.
        let still_before = reader.query("SELECT COUNT(*) AS n FROM t").unwrap();
        assert_eq!(still_before.row(0).get_i64("n").unwrap(), Some(0));
        reader.rollback().unwrap();

        // A fresh snapshot sees all 100 rows.
        let after = db
            .query("SELECT COUNT(*) AS n, SUM(v) AS s FROM t")
            .unwrap();
        assert_eq!(after.row(0).get_i64("n").unwrap(), Some(100));
        assert_eq!(after.row(0).get_i64("s").unwrap(), Some(10100));

        db.close().unwrap();
    }
}

#[test]
fn bulk_load_validation_and_duplicate_errors_are_atomic() {
    for storage in [StorageKind::Row, StorageKind::Column] {
        let dir = tempdir().unwrap();
        {
            let db = open_db(dir.path(), storage, true);
            db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL)")
                .unwrap();

            // Duplicate primary key (non-adjacent).
            let err = db
                .bulk_load(
                    "t",
                    vec![
                        vec![Value::Int64(1), Value::Text("a".into())],
                        vec![Value::Int64(2), Value::Text("b".into())],
                        vec![Value::Int64(1), Value::Text("c".into())],
                    ],
                )
                .unwrap_err();
            assert!(matches!(err, Error::DuplicateKey { .. }), "got {err:?}");

            // Type mismatch.
            let err = db
                .bulk_load("t", vec![vec![Value::Int64(1), Value::Int64(99)]])
                .unwrap_err();
            assert!(matches!(err, Error::TypeMismatch { .. }), "got {err:?}");

            // Null violation on NOT NULL column.
            let err = db
                .bulk_load("t", vec![vec![Value::Int64(1), Value::Null]])
                .unwrap_err();
            assert!(matches!(err, Error::NullViolation { .. }), "got {err:?}");

            // Arity mismatch.
            let err = db.bulk_load("t", vec![vec![Value::Int64(1)]]).unwrap_err();
            assert!(matches!(err, Error::ArityMismatch { .. }), "got {err:?}");

            // Empty iterator succeeds as a no-op.
            assert_eq!(db.bulk_load("t", std::iter::empty()).unwrap(), 0);

            // Table is still completely empty after all failed loads.
            assert_eq!(
                db.query("SELECT COUNT(*) AS n FROM t")
                    .unwrap()
                    .row(0)
                    .get_i64("n")
                    .unwrap(),
                Some(0)
            );

            // Subsequent valid direct bulk load into the same table succeeds.
            assert_eq!(
                db.bulk_load(
                    "t",
                    (1..=20_i64)
                        .map(|i| vec![Value::Int64(i), Value::Text(format!("ok-{i}").into())])
                )
                .unwrap(),
                20
            );
            db.close().unwrap();
        }

        let db = open_db(dir.path(), storage, false);
        assert_eq!(
            db.query("SELECT COUNT(*) AS n FROM t")
                .unwrap()
                .row(0)
                .get_i64("n")
                .unwrap(),
            Some(20)
        );
        db.close().unwrap();
    }
}

#[test]
fn bulk_load_fallbacks_nonempty_indexed_dropped_column_and_in_memory() {
    for storage in [StorageKind::Row, StorageKind::Column] {
        let dir = tempdir().unwrap();
        {
            let db = open_db(dir.path(), storage, true);
            db.execute("CREATE TABLE nonempty (id INT PRIMARY KEY, v INT NOT NULL)")
                .unwrap();
            db.execute("INSERT INTO nonempty VALUES (1, 10)").unwrap();
            assert_eq!(
                db.bulk_load(
                    "nonempty",
                    (2..=25_i64).map(|i| vec![Value::Int64(i), Value::Int64(i * 10)])
                )
                .unwrap(),
                24
            );

            db.execute("CREATE TABLE indexed (id INT PRIMARY KEY, grp INT NOT NULL)")
                .unwrap();
            db.execute("CREATE INDEX indexed_grp ON indexed (grp, id)")
                .unwrap();
            assert!(
                db.wait_indexes_ready("indexed", Duration::from_secs(30))
                    .unwrap()
            );
            assert_eq!(
                db.bulk_load(
                    "indexed",
                    (1..=30_i64).map(|i| vec![Value::Int64(i), Value::Int64(i % 3)])
                )
                .unwrap(),
                30
            );
            let grp0 = db
                .query("SELECT COUNT(*) AS n FROM indexed WHERE grp = 0")
                .unwrap();
            assert_eq!(grp0.row(0).get_i64("n").unwrap(), Some(10));

            db.execute("CREATE TABLE dropped (id INT PRIMARY KEY, dead TEXT, keep INT NOT NULL)")
                .unwrap();
            db.execute("ALTER TABLE dropped DROP COLUMN dead").unwrap();
            assert_eq!(
                db.bulk_load(
                    "dropped",
                    (1..=15_i64).map(|i| vec![Value::Int64(i), Value::Int64(i + 100)])
                )
                .unwrap(),
                15
            );
            let keep = db.query("SELECT SUM(keep) AS s FROM dropped").unwrap();
            assert_eq!(
                keep.row(0).get_i64("s").unwrap(),
                Some(15 * 100 + 15 * 16 / 2)
            );

            db.close().unwrap();
        }

        let db = open_db(dir.path(), storage, false);
        assert_eq!(
            db.query("SELECT COUNT(*) AS n FROM nonempty")
                .unwrap()
                .row(0)
                .get_i64("n")
                .unwrap(),
            Some(25)
        );
        assert_eq!(
            db.query("SELECT COUNT(*) AS n FROM indexed WHERE grp = 0")
                .unwrap()
                .row(0)
                .get_i64("n")
                .unwrap(),
            Some(10)
        );
        assert_eq!(
            db.query("SELECT COUNT(*) AS n FROM dropped")
                .unwrap()
                .row(0)
                .get_i64("n")
                .unwrap(),
            Some(15)
        );
        db.close().unwrap();
    }

    // Ephemeral in-memory database (SimVfs).
    let db = Database::in_memory().unwrap();
    db.execute("CREATE TABLE mem (id INT PRIMARY KEY, v INT NOT NULL)")
        .unwrap();
    assert_eq!(
        db.bulk_load(
            "mem",
            (1..=40_i64).map(|i| vec![Value::Int64(i), Value::Int64(i)])
        )
        .unwrap(),
        40
    );
    assert_eq!(
        db.query("SELECT SUM(v) AS s FROM mem")
            .unwrap()
            .row(0)
            .get_i64("s")
            .unwrap(),
        Some(820)
    );
    db.close().unwrap();
}
