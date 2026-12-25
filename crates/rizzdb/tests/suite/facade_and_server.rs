//! Integration tests: public `rizzdb` embedding facade.

use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, Error, SqlResult, StorageKind, Value};
use tempfile::tempdir;

#[test]
fn embedding_facade_persistence_transactions_and_online_backup() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            storage: StorageKind::Column,
            ..DatabaseConfig::embedded()
        },
    )
    .unwrap();

    assert_eq!(
        db.execute(
            "CREATE TABLE products (
                id BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                price DOUBLE,
                in_stock BOOL
            )"
        )
        .unwrap(),
        SqlResult::Ddl
    );
    assert_eq!(
        db.execute(
            "INSERT INTO products VALUES (1, 'Keyboard', 79.5, TRUE), (2, 'Mouse', NULL, FALSE)"
        )
        .unwrap(),
        SqlResult::Affected(2)
    );

    // Named and typed row access.
    let rows = db
        .query("SELECT id, name, price, in_stock FROM products ORDER BY id ASC")
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.row(0).get_i64("id").unwrap(), Some(1));
    assert_eq!(rows.row(0).get_str("name").unwrap(), Some("Keyboard"));
    assert_eq!(rows.row(0).get_f64("price").unwrap(), Some(79.5));
    assert_eq!(rows.row(0).get_bool("in_stock").unwrap(), Some(true));
    assert_eq!(rows.row(1).get_f64("price").unwrap(), None);
    assert_eq!(rows.row(1).get_bool("in_stock").unwrap(), Some(false));

    // Connection explicit transaction: commit persists, drop rolls back.
    let mut conn = db.connect();
    conn.begin().unwrap();
    assert!(conn.in_transaction());
    conn.execute("INSERT INTO products VALUES (3, 'Monitor', 299.0, TRUE)")
        .unwrap();
    conn.commit().unwrap();
    assert!(!conn.in_transaction());

    {
        let mut aborted = db.connect();
        aborted.begin().unwrap();
        aborted
            .execute("INSERT INTO products VALUES (4, 'Ghost', 1.0, FALSE)")
            .unwrap();
        // Dropped without commit -> rolls back.
    }
    drop(conn);

    // Online backup into a fresh directory.
    let backup_dir = tempdir().unwrap();
    let _report = db.backup(backup_dir.path()).unwrap();
    assert!(db.settle(Duration::from_secs(30)).unwrap());
    db.close().unwrap();

    // Reopen original and backup: both have rows 1, 2, 3 (not 4).
    for path in [dir.path(), backup_dir.path()] {
        let reopened = Database::open(path).unwrap();
        let rows = reopened
            .query("SELECT id FROM products ORDER BY id ASC")
            .unwrap();
        let ids: Vec<Option<i64>> = rows.iter().map(|r| r.get_i64("id").unwrap()).collect();
        assert_eq!(ids, vec![Some(1), Some(2), Some(3)]);
        reopened.close().unwrap();
    }
}

#[test]
fn database_close_releases_lock_with_live_prepared_statement_and_connection() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE p (id BIGINT PRIMARY KEY, v TEXT NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO p VALUES (1, 'alpha')").unwrap();

    let stmt = db.prepare("SELECT v FROM p WHERE id = $1").unwrap();
    let mut conn = db.connect();
    assert_eq!(
        stmt.query(&[Value::Int64(1)])
            .unwrap()
            .row(0)
            .get_str("v")
            .unwrap(),
        Some("alpha")
    );
    assert_eq!(
        conn.query("SELECT v FROM p WHERE id = 1")
            .unwrap()
            .row(0)
            .get_str("v")
            .unwrap(),
        Some("alpha")
    );

    // Closing the Database must seal WAL, shut down the engine, and release LOCK immediately
    // even while PreparedStatement and an idle Connection remain in scope.
    db.close().unwrap();

    // Surviving handles must fail cleanly with Error::Closed.
    assert!(matches!(stmt.query(&[Value::Int64(1)]), Err(Error::Closed)));
    assert!(matches!(
        stmt.execute(&[Value::Int64(1)]),
        Err(Error::Closed)
    ));
    assert!(matches!(conn.begin(), Err(Error::Closed)));
    assert!(matches!(
        conn.execute("SELECT 1 FROM p"),
        Err(Error::Closed)
    ));
    assert!(matches!(conn.sync(), Err(Error::Closed)));
    assert!(matches!(conn.prepare("SELECT 1"), Err(Error::Closed)));

    // Reopening the same directory succeeds immediately (LOCK was released) and preserves data.
    let reopened = Database::open(dir.path()).unwrap();
    assert_eq!(
        reopened
            .query("SELECT v FROM p WHERE id = 1")
            .unwrap()
            .row(0)
            .get_str("v")
            .unwrap(),
        Some("alpha")
    );

    // Even when a Connection holds an open transaction, Database::close shuts down the engine
    // immediately so commit returns Error::Closed, and LOCK releases as soon as the txn drops.
    let mut active_conn = reopened.connect();
    active_conn.begin().unwrap();
    active_conn
        .execute("INSERT INTO p VALUES (2, 'uncommitted')")
        .unwrap();
    reopened.close().unwrap();
    assert!(matches!(active_conn.commit(), Err(Error::Closed)));
    drop(active_conn);

    let reopened2 = Database::open(dir.path()).unwrap();
    assert_eq!(
        reopened2
            .query("SELECT COUNT(*) AS n FROM p")
            .unwrap()
            .row(0)
            .get_i64("n")
            .unwrap(),
        Some(1)
    );
    reopened2.close().unwrap();
}

#[test]
fn prepared_statements_oltp_crud_range_and_errors() {
    let db = Database::in_memory().unwrap();
    db.execute(
        "CREATE TABLE accounts (id BIGINT PRIMARY KEY, name TEXT NOT NULL, balance BIGINT NOT NULL)",
    )
    .unwrap();

    let ins = db
        .prepare("INSERT INTO accounts VALUES ($1, $2, $3)")
        .unwrap();
    assert_eq!(ins.param_count(), 3);
    for i in 1..=10_i64 {
        let res = ins
            .execute(&[
                Value::Int64(i),
                Value::text(&format!("user-{i}")),
                Value::Int64(i * 100),
            ])
            .unwrap();
        assert_eq!(res, SqlResult::Affected(1));
    }

    // PK point-read fast path
    let sel_pk = db
        .prepare("SELECT name, balance FROM accounts WHERE id = $1")
        .unwrap();
    assert_eq!(sel_pk.param_count(), 1);
    let rows = sel_pk.query(&[Value::Int64(5)]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.row(0).get_str("name").unwrap(), Some("user-5"));
    assert_eq!(rows.row(0).get_i64("balance").unwrap(), Some(500));

    // NULL parameter on PK equality -> 0 rows
    assert!(sel_pk.query(&[Value::Null]).unwrap().is_empty());
    // A list of keys as parameters: point lookups, absent and repeated keys, a NULL.
    let sel_in = db
        .prepare("SELECT id, balance FROM accounts WHERE id IN ($1, $2, $3) ORDER BY id ASC")
        .unwrap();
    let rows = sel_in
        .query(&[Value::Int64(7), Value::Int64(2), Value::Int64(7)])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.row(0).get_i64("id").unwrap(), Some(2));
    assert_eq!(rows.row(1).get_i64("balance").unwrap(), Some(700));
    let rows = sel_in
        .query(&[Value::Int64(4), Value::Null, Value::Int64(-1)])
        .unwrap();
    assert_eq!(rows.len(), 1);
    // Missing parameter -> error
    assert!(sel_pk.query(&[]).is_err());
    // $0 rejected at prepare time
    assert!(db.prepare("SELECT * FROM accounts WHERE id = $0").is_err());

    // PK UPDATE fast path + Connection transaction
    let upd_pk = db
        .prepare("UPDATE accounts SET balance = $1 WHERE id = $2")
        .unwrap();
    let del_pk = db.prepare("DELETE FROM accounts WHERE id = $1").unwrap();
    let range_q = db
        .prepare("SELECT id, balance FROM accounts WHERE id >= $1 AND id < $2 ORDER BY id")
        .unwrap();

    let mut conn = db.connect();
    conn.begin().unwrap();
    assert_eq!(
        conn.execute_prepared(&upd_pk, &[Value::Int64(999), Value::Int64(5)])
            .unwrap(),
        SqlResult::Affected(1)
    );
    assert_eq!(
        conn.execute_prepared(&del_pk, &[Value::Int64(6)]).unwrap(),
        SqlResult::Affected(1)
    );
    // Visible inside transaction
    let inside = conn
        .query_prepared(&range_q, &[Value::Int64(4), Value::Int64(8)])
        .unwrap();
    assert_eq!(inside.len(), 3); // ids 4, 5, 7
    assert_eq!(inside.row(1).get_i64("balance").unwrap(), Some(999));
    conn.commit().unwrap();

    // Persisted after commit
    let after = sel_pk.query(&[Value::Int64(5)]).unwrap();
    assert_eq!(after.row(0).get_i64("balance").unwrap(), Some(999));
    assert!(sel_pk.query(&[Value::Int64(6)]).unwrap().is_empty());

    db.close().unwrap();
}

#[test]
fn embedded_wal_preset_keeps_small_database_compact_and_projects_pk_reads() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, price BIGINT NOT NULL, payload TEXT NOT NULL)",
    )
    .unwrap();
    let ins = db.prepare("INSERT INTO items VALUES ($1, $2, $3)").unwrap();
    let big_payload = "x".repeat(512);
    // Batch the bulk of the rows in one transaction (plus two standalone autocommits) so the
    // test exercises embedded WAL durability and footprint without 200 serial ext4 fdatasyncs.
    let mut conn = db.connect();
    conn.begin().unwrap();
    for i in 1..=198_i64 {
        conn.execute_prepared(
            &ins,
            &[
                Value::Int64(i),
                Value::Int64(i * 10),
                Value::text(&big_payload),
            ],
        )
        .unwrap();
    }
    conn.commit().unwrap();
    for i in 199..=200_i64 {
        ins.execute(&[
            Value::Int64(i),
            Value::Int64(i * 10),
            Value::text(&big_payload),
        ])
        .unwrap();
    }
    db.settle(Duration::from_secs(10)).unwrap();

    // Verify projected PK read returns the exact price column without fetching payload.
    let sel_price = db.prepare("SELECT price FROM items WHERE id = $1").unwrap();
    for i in [1_i64, 50, 200] {
        let rows = sel_price.query(&[Value::Int64(i)]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows.row(0).get_i64("price").unwrap(), Some(i * 10));
    }

    // Embedded preset uses 1 MiB WAL segments (well below the 16 MiB server default).
    #[allow(clippy::disallowed_methods)]
    let total_bytes: u64 = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok()?.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum();
    assert!(
        total_bytes < 8 * 1024 * 1024,
        "expected compact embedded DB (< 8 MiB), got {total_bytes} bytes"
    );

    db.close().unwrap();
}

#[test]
fn mvcc_row_cache_preserves_snapshot_isolation_across_updates_and_deletes() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE kv (id BIGINT PRIMARY KEY, val BIGINT NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO kv VALUES (1, 100), (2, 200)")
        .unwrap();

    let sel = db.prepare("SELECT val FROM kv WHERE id = $1").unwrap();
    // Warm the PK row cache for keys 1 and 2.
    assert_eq!(
        sel.query(&[Value::Int64(1)])
            .unwrap()
            .row(0)
            .get_i64("val")
            .unwrap(),
        Some(100)
    );
    assert_eq!(
        sel.query(&[Value::Int64(2)])
            .unwrap()
            .row(0)
            .get_i64("val")
            .unwrap(),
        Some(200)
    );

    // Open a historical snapshot on conn1 before updating key 1 and deleting key 2.
    let mut snap = db.connect();
    snap.begin().unwrap();

    // Update key 1 and delete key 2 on auto-commit Database handle.
    db.execute("UPDATE kv SET val = 999 WHERE id = 1").unwrap();
    db.execute("DELETE FROM kv WHERE id = 2").unwrap();

    // New snapshots see the updated/deleted state via RowCache.
    assert_eq!(
        sel.query(&[Value::Int64(1)])
            .unwrap()
            .row(0)
            .get_i64("val")
            .unwrap(),
        Some(999)
    );
    assert!(sel.query(&[Value::Int64(2)]).unwrap().is_empty());

    // Historical snapshot still sees 100 and 200 (RowCache misses on read_ts < valid_from).
    assert_eq!(
        snap.query_prepared(&sel, &[Value::Int64(1)])
            .unwrap()
            .row(0)
            .get_i64("val")
            .unwrap(),
        Some(100)
    );
    assert_eq!(
        snap.query_prepared(&sel, &[Value::Int64(2)])
            .unwrap()
            .row(0)
            .get_i64("val")
            .unwrap(),
        Some(200)
    );

    snap.rollback().unwrap();
    db.close().unwrap();
}

#[test]
fn prepared_sql_pk_range_fast_path_bounds_mvcc_and_fallbacks() {
    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE items (id BIGINT PRIMARY KEY, score BIGINT, label TEXT)")
        .unwrap();
    let ins = db.prepare("INSERT INTO items VALUES ($1, $2, $3)").unwrap();
    for i in 1..=50_i64 {
        ins.execute(&[
            Value::Int64(i),
            Value::Int64(i * 10),
            Value::text(&format!("item-{i}")),
        ])
        .unwrap();
    }

    // Warm RowCache via point reads on even keys.
    let pt = db.prepare("SELECT score FROM items WHERE id = $1").unwrap();
    for i in (2..=50_i64).step_by(2) {
        assert_eq!(
            pt.query(&[Value::Int64(i)])
                .unwrap()
                .row(0)
                .get_i64("score")
                .unwrap(),
            Some(i * 10)
        );
    }

    // Two-sided range with ORDER BY id ASC and LIMIT
    let range_lim = db
        .prepare("SELECT id, score FROM items WHERE id >= $1 AND id < $2 ORDER BY id ASC LIMIT 5")
        .unwrap();
    let rows = range_lim
        .query(&[Value::Int64(10), Value::Int64(30)])
        .unwrap();
    assert_eq!(rows.len(), 5);
    for (idx, expected_id) in (10..15_i64).enumerate() {
        assert_eq!(rows.row(idx).get_i64("id").unwrap(), Some(expected_id));
        assert_eq!(
            rows.row(idx).get_i64("score").unwrap(),
            Some(expected_id * 10)
        );
    }

    // Flipped bounds, empty range, NULL bound, LIMIT 0
    let flipped = db
        .prepare("SELECT * FROM items WHERE $1 < id AND $2 >= id")
        .unwrap();
    let rows = flipped.query(&[Value::Int64(5), Value::Int64(8)]).unwrap();
    assert_eq!(rows.len(), 3); // 6, 7, 8
    assert_eq!(rows.row(0).get_i64("id").unwrap(), Some(6));
    assert_eq!(rows.row(2).get_i64("id").unwrap(), Some(8));
    assert!(
        flipped
            .query(&[Value::Int64(20), Value::Int64(10)])
            .unwrap()
            .is_empty()
    );
    assert!(
        flipped
            .query(&[Value::Null, Value::Int64(10)])
            .unwrap()
            .is_empty()
    );
    let lim_zero = db
        .prepare("SELECT id FROM items WHERE id >= $1 AND id <= $2 LIMIT 0")
        .unwrap();
    assert!(
        lim_zero
            .query(&[Value::Int64(1), Value::Int64(10)])
            .unwrap()
            .is_empty()
    );

    // Non-PK range and ORDER BY id DESC fall back cleanly to the full planner.
    let non_pk = db
        .prepare("SELECT id FROM items WHERE score >= $1 AND score < $2 ORDER BY id")
        .unwrap();
    let rows = non_pk
        .query(&[Value::Int64(100), Value::Int64(130)])
        .unwrap();
    assert_eq!(rows.len(), 3); // ids 10, 11, 12
    let desc_q = db
        .prepare("SELECT id FROM items WHERE id >= $1 AND id <= $2 ORDER BY id DESC LIMIT 2")
        .unwrap();
    let rows = desc_q.query(&[Value::Int64(1), Value::Int64(5)]).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.row(0).get_i64("id").unwrap(), Some(5));
    assert_eq!(rows.row(1).get_i64("id").unwrap(), Some(4));

    // MVCC snapshot isolation on batched RowCache range scan: pin before update, verify old & new.
    let mut snap = db.connect();
    snap.begin().unwrap();
    let snap_rows = range_lim
        .query(&[Value::Int64(10), Value::Int64(13)])
        .unwrap();
    assert_eq!(snap_rows.row(0).get_i64("score").unwrap(), Some(100));

    db.execute("UPDATE items SET score = 9999 WHERE id = 10")
        .unwrap();
    let fresh = range_lim
        .query(&[Value::Int64(10), Value::Int64(13)])
        .unwrap();
    assert_eq!(fresh.row(0).get_i64("score").unwrap(), Some(9999));
    let old = snap
        .query_prepared(&range_lim, &[Value::Int64(10), Value::Int64(13)])
        .unwrap();
    assert_eq!(old.row(0).get_i64("score").unwrap(), Some(100));

    snap.rollback().unwrap();
    db.close().unwrap();
}

#[test]
fn bytes_type_blob_bytea_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let payload: Vec<u8> = vec![0x00, 0xFF, 0x10, 0x20, 0xFE, 0x42];
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();

        // Native DataType::Bytes via SQL BLOB / BYTEA + prepared parameters.
        db.execute("CREATE TABLE blobs (id BIGINT PRIMARY KEY, raw BLOB, tag BYTEA)")
            .unwrap();
        let ins = db.prepare("INSERT INTO blobs VALUES ($1, $2, $3)").unwrap();
        ins.execute(&[Value::Int64(1), Value::bytes(payload.clone()), Value::Null])
            .unwrap();
        let rows = db
            .query("SELECT id, raw, tag FROM blobs WHERE id = 1")
            .unwrap();
        assert_eq!(
            rows.row(0).get_bytes("raw").unwrap(),
            Some(payload.as_slice())
        );
        assert_eq!(rows.row(0).get_bytes("tag").unwrap(), None);
        assert_eq!(
            rows.row(0).get("raw").unwrap().pg_text().as_deref(),
            Some("\\x00ff1020fe42")
        );
        db.close().unwrap();
    }

    let db = Database::open_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    let rows = db.query("SELECT raw FROM blobs WHERE id = 1").unwrap();
    assert_eq!(
        rows.row(0).get_bytes("raw").unwrap(),
        Some(payload.as_slice())
    );
    db.close().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // inspects persisted .fts files on disk directly
fn phase58_persistent_fulltext_index_ddl_dml_reopen_and_crash_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
        db.execute(
            "CREATE TABLE articles (
                id BIGINT PRIMARY KEY,
                title TEXT NOT NULL,
                body TEXT NOT NULL
            )",
        )
        .unwrap();
        db.execute(
            "INSERT INTO articles VALUES
                (1, 'Asus RT-BE96U Router', 'Quad-band Wi-Fi 7 10GbE USB-C'),
                (2, 'NordTech Ultrabook', 'OLED 64GB USB-C laptop')",
        )
        .unwrap();

        // Create persistent engine-managed FULLTEXT index over existing rows.
        db.execute("CREATE FULLTEXT INDEX idx_art_fts ON articles (title, body)")
            .unwrap();

        // Search existing rows: hyphen folding ("wifi" -> "Wi-Fi 7") & typo tolerance.
        let r1 = db.fts_search("idx_art_fts", "wifi", 10).unwrap();
        assert_eq!(r1.total_hits, 1);
        assert_eq!(r1.rows.row(0).get_i64("id").unwrap(), Some(1));

        // Live DML: INSERT, UPDATE, and DELETE automatically maintain the FULLTEXT index!
        db.execute("INSERT INTO articles VALUES (3, 'Wi-Fi 7 Mesh Pro', 'Tri-band wireless')")
            .unwrap();
        let r2 = db.fts_search("idx_art_fts", "wifi", 10).unwrap();
        assert_eq!(r2.total_hits, 2);
        // Title match (id=3) ranks above body match (id=1).
        assert_eq!(r2.rows.row(0).get_i64("id").unwrap(), Some(3));

        db.execute("UPDATE articles SET body = 'Bluetooth only' WHERE id = 1")
            .unwrap();
        let r3 = db.fts_search("idx_art_fts", "wifi", 10).unwrap();
        assert_eq!(r3.total_hits, 1);
        assert_eq!(r3.rows.row(0).get_i64("id").unwrap(), Some(3));

        db.execute("DELETE FROM articles WHERE id = 2").unwrap();
        assert_eq!(
            db.fts_search("idx_art_fts", "oled", 10).unwrap().total_hits,
            0
        );

        let st = db.fts_stats("idx_art_fts").unwrap();
        assert_eq!(st.doc_count, 2);

        db.close().unwrap();
    }

    // Verify persisted FTS `.seg` file(s) exist on disk (manifest-registered, `ADR-0083`).
    let seg_files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".seg"))
        .collect();
    assert!(
        !seg_files.is_empty(),
        "expected persisted FTS .seg file(s) on disk"
    );

    // Reopen 1: fast-path load directly from manifest `.seg` file(s) (zero table scan).
    {
        let db = Database::open_with(dir.path(), DatabaseConfig::embedded()).unwrap();
        let r = db.fts_search("idx_art_fts", "wifi", 10).unwrap();
        assert_eq!(r.total_hits, 1);
        assert_eq!(r.rows.row(0).get_i64("id").unwrap(), Some(3));
        db.close().unwrap();
    }

    // Simulate missing/corrupt segment by deleting the `.seg` file(s): Engine::open() must rebuild
    // cleanly via P3 recovery!
    let seg_files_to_remove: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".seg"))
        .collect();
    assert!(!seg_files_to_remove.is_empty());
    for f in &seg_files_to_remove {
        std::fs::remove_file(f.path()).unwrap();
    }
    {
        let cfg = DatabaseConfig {
            workers: 0,
            ..DatabaseConfig::embedded()
        };
        let db = Database::open_with(dir.path(), cfg).unwrap();
        let r = db.fts_search("idx_art_fts", "wifi", 10).unwrap();
        assert_eq!(r.total_hits, 1);
        assert_eq!(r.rows.row(0).get_i64("id").unwrap(), Some(3));

        // DROP INDEX + checkpoint retires the manifest-registered `.seg` file(s).
        db.execute("DROP INDEX idx_art_fts").unwrap();
        assert!(db.fts_search("idx_art_fts", "wifi", 10).is_err());
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let remaining_segs: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".seg"))
        .collect();
    assert!(
        remaining_segs.is_empty(),
        "DROP INDEX + checkpoint must retire FTS .seg files, found {remaining_segs:?}"
    );
}

#[test]
fn fts_patch_skips_unindexed_columns_and_updates_indexed_columns() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute(
        "CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            stock BIGINT NOT NULL
        )",
    )
    .unwrap();
    db.execute(
        "INSERT INTO products VALUES
            (1, 'NordTech Pro Laptop', 'OLED 64GB USB-C', 10),
            (2, 'Aether Studio Monitor', 'QD-OLED 240Hz', 5)",
    )
    .unwrap();
    db.execute("CREATE FULLTEXT INDEX idx_prod_fts ON products (title, body)")
        .unwrap();

    let mem_before = db.fts_stats("idx_prod_fts").unwrap().memory_bytes;
    // Updating only the unindexed `stock` column leaves FTS untouched (no delta/tombstone growth).
    db.execute("UPDATE products SET stock = 7 WHERE id = 1")
        .unwrap();
    let mem_after_stock = db.fts_stats("idx_prod_fts").unwrap().memory_bytes;
    assert_eq!(mem_after_stock, mem_before);
    let r = db.fts_search("idx_prod_fts", "nordtech", 10).unwrap();
    assert_eq!(r.total_hits, 1);
    assert_eq!(r.rows.row(0).get_i64("stock").unwrap(), Some(7));

    // Updating an indexed text column updates FTS immediately and persists cleanly on reopen.
    db.execute("UPDATE products SET title = 'Quantum Mechanical Keyboard' WHERE id = 1")
        .unwrap();
    assert_eq!(
        db.fts_search("idx_prod_fts", "nordtech", 10)
            .unwrap()
            .total_hits,
        0
    );
    let r_new = db.fts_search("idx_prod_fts", "quantum", 10).unwrap();
    assert_eq!(r_new.total_hits, 1);
    assert_eq!(r_new.rows.row(0).get_i64("id").unwrap(), Some(1));
    assert_eq!(r_new.rows.row(0).get_i64("stock").unwrap(), Some(7));
    db.close().unwrap();

    let db2 = Database::open_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    assert_eq!(
        db2.fts_search("idx_prod_fts", "quantum", 10)
            .unwrap()
            .total_hits,
        1
    );
    assert_eq!(
        db2.fts_search("idx_prod_fts", "nordtech", 10)
            .unwrap()
            .total_hits,
        0
    );
    db2.close().unwrap();
}

/// A facet query restricted to a full-text match counts exactly the matching rows on every path,
/// and `facet_rows` lists them sorted, paged, or by relevance.
#[test]
fn full_text_matches_restrict_facets_and_rows() {
    use rizzdb::{FacetPath, FacetQuery, Order, col, lit};
    let db = Database::in_memory().unwrap();
    db.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL, tags TEXT NOT NULL, \
         brand TEXT NOT NULL, price BIGINT NOT NULL)",
    )
    .unwrap();
    // Item i: brand b{i % 3}, price i * 7 % 100; tags "laptops" for i % 4 == 0, "keyboards"
    // otherwise; name "Apex {i}" or, every 10th, "Apex Pro {i}".
    let rows: Vec<String> = (0..400)
        .map(|i| {
            let tags = if i % 4 == 0 { "laptops" } else { "keyboards" };
            let name = if i % 10 == 0 {
                format!("Apex Pro {i}")
            } else {
                format!("Apex {i}")
            };
            format!("({i}, '{name}', '{tags}', 'b{}', {})", i % 3, i * 7 % 100)
        })
        .collect();
    db.execute(&format!("INSERT INTO items VALUES {}", rows.join(", ")))
        .unwrap();
    db.execute("CREATE INDEX idx_items_facets ON items USING BITMAP (brand)")
        .unwrap();
    db.execute("CREATE FULLTEXT INDEX idx_items_fts ON items (name, tags)")
        .unwrap();
    assert!(
        db.wait_indexes_ready("items", Duration::from_secs(10))
            .unwrap()
    );

    let laptop = |i: &i64| i % 4 == 0;
    let brand_counts = |keep: &dyn Fn(&i64) -> bool| {
        let mut c = [0usize; 3];
        for i in (0..400_i64).filter(|i| keep(i)) {
            c[usize::try_from(i % 3).unwrap()] += 1;
        }
        c.iter()
            .enumerate()
            .filter(|(_, n)| **n > 0)
            .map(|(b, n)| (Value::text(&format!("b{b}")), *n))
            .collect::<Vec<_>>()
    };

    // "laptop" (stemmed: the tags say "laptops"), by brand, on the bitmap and scan paths.
    let base = FacetQuery::table("items")
        .matching("idx_items_fts", "laptop")
        .count("brand");
    for path in [None, Some(FacetPath::Fetch), Some(FacetPath::Scan)] {
        let q = match path {
            Some(p) => base.clone().force(p),
            None => base.clone(),
        };
        let (counts, used) = db.facets(&q).unwrap();
        assert_eq!(counts.matched, 100, "{path:?}");
        assert_eq!(counts.columns[0], brand_counts(&laptop), "{path:?}");
        if path.is_none() {
            assert_eq!(used, FacetPath::Bitmap);
        }
    }
    // With a residual filter and a selection.
    let q = FacetQuery::table("items")
        .matching("idx_items_fts", "laptops")
        .filter(col("price").lt(lit(Value::Int64(50))))
        .select("brand", vec![Value::text("b1")])
        .count("brand");
    let (counts, _) = db.facets(&q).unwrap();
    let keep = |i: &i64| laptop(i) && i * 7 % 100 < 50;
    assert_eq!(counts.columns[0], brand_counts(&keep));
    let expected: Vec<i64> = (0..400_i64).filter(|i| keep(i) && i % 3 == 1).collect();
    assert_eq!(counts.matched, expected.len());

    // The same rows, by price then id, paged.
    let (total, page) = db
        .facet_rows(&q, &["id", "price"], &[("price", Order::Asc)], 2, 5)
        .unwrap();
    assert_eq!(total, expected.len());
    let mut sorted = expected.clone();
    sorted.sort_by_key(|i| (i * 7 % 100, *i));
    let got: Vec<i64> = page
        .iter()
        .map(|r| r.get_i64("id").unwrap().unwrap())
        .collect();
    assert_eq!(got, sorted[2..7].to_vec());

    // By relevance: "pro laptop" matches the laptops named "Apex Pro" only (every 20th).
    let q = FacetQuery::table("items").matching("idx_items_fts", "pro laptop");
    let (total, page) = db.facet_rows(&q, &["id", "name"], &[], 0, 100).unwrap();
    assert_eq!(total, 20);
    let mut got: Vec<i64> = page
        .iter()
        .map(|r| r.get_i64("id").unwrap().unwrap())
        .collect();
    got.sort_unstable();
    assert_eq!(got, (0..400).step_by(20).collect::<Vec<i64>>());
}

/// Read queries share a memory pool; a query that would hold more fails with
/// `MemoryBudgetExceeded` and frees its share, and small queries keep running.
#[test]
fn slow_read_queries_fail_past_the_query_memory_limit() {
    use rizzdb::Error;
    let db = Database::in_memory_with(DatabaseConfig {
        query_memory_limit: Some(2 * 1024 * 1024),
        ..Default::default()
    })
    .unwrap();
    db.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, s TEXT NOT NULL)")
        .unwrap();
    for chunk in (0..60_000).collect::<Vec<i64>>().chunks(2_000) {
        let rows: Vec<String> = chunk
            .iter()
            .map(|i| format!("({i}, {}, 'row number {i} with some text')", i % 10))
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .unwrap();
    }
    let pool = db.query_memory_pool().unwrap();
    let over = |r: rizzdb::Result<rizzdb::QueryRows>| matches!(r, Err(Error::MemoryBudgetExceeded { budget, .. }) if budget == 2 * 1024 * 1024);
    // Unspillable oversized result sets (each > 2 MiB materialized) still fail with
    // `MemoryBudgetExceeded`, while spillable operators whose final output fits within 2 MiB
    // complete by spilling (ADR-0080).
    assert!(over(db.query("SELECT id, s FROM t ORDER BY s DESC")));
    assert!(over(db.query("SELECT id, s FROM t")));
    assert!(over(
        db.query("SELECT id, s, COUNT(*) FROM t GROUP BY id, s")
    ));
    // Columnar `ResultSet` for 60,000 `(BIGINT, BIGINT)` groups fits within 2 MiB (~1.08 MiB)
    // once `GROUP BY` spills, whereas materializing 60,000 `Vec<Value>` rows (~5.4 MiB peak) is
    // honestly bounded by `QueryRows` metering (`ADR-0113`).
    assert!(over(db.query("SELECT id, COUNT(*) FROM t GROUP BY id")));
    assert_eq!(
        pool.used(),
        0,
        "a failed materialized query frees its share"
    );
    let rizzdb::SqlResult::Query(spilled_groups) = db
        .execute("SELECT id, COUNT(*) FROM t GROUP BY id")
        .unwrap()
    else {
        panic!("expected SqlResult::Query");
    };
    assert_eq!(spilled_groups.row_count(), 60_000);
    drop(spilled_groups);
    assert_eq!(pool.used(), 0, "a spilled aggregate frees its share");
    // Streamed aggregates and small results stay within it.
    let rows = db.query("SELECT g, COUNT(*) FROM t GROUP BY g").unwrap();
    assert_eq!(rows.len(), 10);
    let rows = db
        .query("SELECT id FROM t ORDER BY id DESC LIMIT 5")
        .unwrap();
    assert_eq!(rows.len(), 5);
    // Connection, PreparedStatement, expression scans, and oversized DISTINCT outputs are also
    // metered.
    let mut conn = db.connect();
    assert!(over(conn.query("SELECT id, s FROM t")));
    let stmt = db.prepare("SELECT id, s FROM t WHERE g >= $1").unwrap();
    assert!(over(stmt.query(&[Value::Int64(0)])));
    assert!(over(db.query("SELECT id + 1, s FROM t")));
    assert!(over(db.query("SELECT DISTINCT id, s FROM t")));
    // A DISTINCT aggregate whose set exceeds 2 MiB completes by spilling; ten values fit in RAM.
    let distinct_s = db.query("SELECT COUNT(DISTINCT s) AS n FROM t").unwrap();
    assert_eq!(distinct_s.len(), 1);
    assert_eq!(distinct_s.row(0).get_i64("n").unwrap(), Some(60_000));
    let rows = db.query("SELECT COUNT(DISTINCT g) FROM t").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(pool.used(), 0);
}

#[test]
fn facet_rows_without_bitmap_index_uses_direct_fetch_and_topk() {
    use rizzdb::{FacetQuery, Order};
    let db = Database::in_memory().unwrap();
    db.execute("CREATE TABLE docs (id BIGINT PRIMARY KEY, grp BIGINT NOT NULL, price BIGINT NOT NULL, title TEXT NOT NULL)")
        .unwrap();
    db.execute("CREATE FULLTEXT INDEX idx_docs_fts ON docs (title)")
        .unwrap();
    let mut vals = Vec::new();
    for i in 1..=200i64 {
        let title = if i % 2 == 0 {
            format!("Wireless Gadget {i}")
        } else {
            format!("Wired Cable {i}")
        };
        vals.push(format!("({i}, {}, {}, '{title}')", i % 4, (i * 37) % 500));
    }
    db.execute(&format!("INSERT INTO docs VALUES {}", vals.join(", ")))
        .unwrap();

    // No bitmap index exists on `docs`: facet_rows must still return exact BM25 and Top-K sorted pages.
    let q_bm25 = FacetQuery::table("docs")
        .matching("idx_docs_fts", "wireless")
        .select("grp", vec![Value::Int64(2)]);
    let (total, bm25_page) = db
        .facet_rows(&q_bm25, &["id", "grp", "title"], &[], 0, 5)
        .unwrap();
    assert_eq!(total, 50);
    assert_eq!(bm25_page.len(), 5);
    for r in bm25_page.iter() {
        assert_eq!(r.get_i64("grp").unwrap(), Some(2));
        assert!(r.get_str("title").unwrap().unwrap().contains("Wireless"));
    }

    let (total_sorted, sorted_page) = db
        .facet_rows(
            &q_bm25,
            &["id", "price"],
            &[("price", Order::Desc), ("id", Order::Asc)],
            3,
            5,
        )
        .unwrap();
    assert_eq!(total_sorted, 50);
    let mut expected: Vec<(i64, i64)> = (1..=200i64)
        .filter(|&i| i % 2 == 0 && i % 4 == 2)
        .map(|i| ((i * 37) % 500, i))
        .collect();
    expected.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let got: Vec<(i64, i64)> = sorted_page
        .iter()
        .map(|r| {
            (
                r.get_i64("price").unwrap().unwrap(),
                r.get_i64("id").unwrap().unwrap(),
            )
        })
        .collect();
    assert_eq!(got, expected[3..8].to_vec());
}

/// `facet_rows` pages from the query's row set (an ordered index walked within it, the sort
/// column's bitmap values, BM25 within it, or the rows' sort column alone) and returns what
/// sorting every matching row by the keys and then `RowId` returns: every query shape, order,
/// direction and page, before and after rows change; and a page from the set reads only its own
/// rows.
#[test]
fn slow_facet_rows_pages_from_the_row_set_equal_the_sorted_rows() {
    facet_rows_pages_equal_the_sorted_rows(rizzdb::StorageKind::Row);
}

/// The same on a column table, where a wide range is read from the column.
#[test]
fn slow_facet_rows_pages_of_a_column_table_equal_the_sorted_rows() {
    facet_rows_pages_equal_the_sorted_rows(rizzdb::StorageKind::Column);
}

#[allow(clippy::unwrap_used)] // a test's body, shared by the two tests above
fn facet_rows_pages_equal_the_sorted_rows(storage: rizzdb::StorageKind) {
    use rizzdb::profile::{self, Counter};
    use rizzdb::{FacetQuery, Order, col, lit};

    /// A row as the test's model holds it; `pos` is its insertion order (its `RowId` order).
    #[derive(Clone, Debug)]
    struct Item {
        pos: i64,
        id: i64,
        cat: i64,
        rating: i64,
        price: i64,
        w: i64,
        red: bool,
    }
    impl Item {
        fn new(pos: i64, id: i64) -> Self {
            Self {
                pos,
                id,
                cat: id % 5,
                rating: (id * 3) % 10,
                price: (id * 37) % 200,
                w: (id * 13) % 50,
                red: id % 2 == 0,
            }
        }
        fn tier(&self) -> i64 {
            i64::from(self.price >= 180)
        }
        fn values(&self) -> String {
            let name = if self.red { "red item" } else { "blue item" };
            format!(
                "({}, {}, {}, {}, {}, {}, '{name}')",
                self.id,
                self.cat,
                self.rating,
                self.price,
                self.w,
                self.tier()
            )
        }
    }

    const N: i64 = 6_000;
    let dir = tempdir().unwrap();
    let config = rizzdb::DatabaseConfig {
        storage,
        ..DatabaseConfig::embedded()
    };
    let db = Database::create_with(dir.path(), config).unwrap();
    db.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, rating BIGINT NOT NULL, \
         price BIGINT NOT NULL, w BIGINT NOT NULL, tier BIGINT NOT NULL, name TEXT NOT NULL)",
    )
    .unwrap();
    // Ids in a scrambled order, so `RowId` order is not id order.
    let mut model: Vec<Item> = (0..N)
        .map(|pos| Item::new(pos, (pos * 7_919) % N))
        .collect();
    for chunk in model.chunks(1_000) {
        let rows: Vec<String> = chunk.iter().map(Item::values).collect();
        db.execute(&format!("INSERT INTO items VALUES {}", rows.join(", ")))
            .unwrap();
    }
    db.execute("CREATE INDEX idx_items_bits ON items USING BITMAP (cat, rating, tier)")
        .unwrap();
    db.execute("CREATE INDEX idx_items_price ON items USING ORDERED (price, id)")
        .unwrap();
    db.execute("CREATE FULLTEXT INDEX idx_items_fts ON items (name)")
        .unwrap();
    assert!(
        db.wait_indexes_ready("items", Duration::from_secs(30))
            .unwrap()
    );
    db.checkpoint().unwrap();

    type Keep = fn(&Item) -> bool;
    let ints = |v: &[i64]| v.iter().map(|x| Value::Int64(*x)).collect::<Vec<_>>();
    let queries: Vec<(&str, FacetQuery, Keep)> = vec![
        (
            "two categories",
            FacetQuery::table("items").select("cat", ints(&[1, 2])),
            |i| i.cat == 1 || i.cat == 2,
        ),
        (
            "the dearest tenth",
            FacetQuery::table("items").select("tier", ints(&[1])),
            |i| i.tier() == 1,
        ),
        (
            "a match and categories",
            FacetQuery::table("items")
                .matching("idx_items_fts", "red")
                .select("cat", ints(&[0, 1, 3])),
            |i| i.red && [0, 1, 3].contains(&i.cat),
        ),
        (
            "a price range and a category",
            FacetQuery::table("items")
                .filter(col("price").lt(lit(Value::Int64(100))))
                .select("cat", ints(&[2])),
            |i| i.price < 100 && i.cat == 2,
        ),
        (
            "a match alone",
            FacetQuery::table("items").matching("idx_items_fts", "blue"),
            |i| !i.red,
        ),
        (
            "a rating",
            FacetQuery::table("items").select("rating", ints(&[3])),
            |i| i.rating == 3,
        ),
        (
            "a filter no index answers",
            FacetQuery::table("items")
                .filter(col("w").lt(lit(Value::Int64(25))))
                .select("cat", ints(&[4])),
            |i| i.w < 25 && i.cat == 4,
        ),
    ];
    let key_of = |column: &str| -> fn(&Item) -> i64 {
        match column {
            "price" => |i| i.price,
            "rating" => |i| i.rating,
            _ => |i| i.w,
        }
    };
    let ids = |page: &rizzdb::QueryRows| -> Vec<i64> {
        page.iter()
            .map(|r| r.get_i64("id").unwrap().unwrap())
            .collect()
    };
    let check = |model: &[Item], when: &str| {
        for (name, q, keep) in &queries {
            let matching: Vec<&Item> = model.iter().filter(|i| keep(i)).collect();
            let total = matching.len();
            assert!(total > 100, "{name}: {total}");
            for column in ["price", "rating", "w"] {
                for order in [Order::Asc, Order::Desc] {
                    let key = key_of(column);
                    let mut sorted = matching.clone();
                    sorted.sort_by(|a, b| {
                        let o = key(a).cmp(&key(b));
                        let o = if order == Order::Desc { o.reverse() } else { o };
                        o.then(a.pos.cmp(&b.pos))
                    });
                    for (offset, limit) in [
                        (0, 10),
                        (5, 7),
                        (30, 100),
                        (0, 700),
                        (total - 3, 10),
                        (total + 5, 10),
                        (3, 0),
                    ] {
                        let (got_total, page) = db
                            .facet_rows(q, &["id"], &[(column, order)], offset, limit)
                            .unwrap();
                        let want: Vec<i64> = sorted
                            .iter()
                            .skip(offset)
                            .take(limit)
                            .map(|i| i.id)
                            .collect();
                        let at = format!("{when}, {name}, {column} {order:?}, {offset}+{limit}");
                        assert_eq!(got_total, total, "{at}");
                        assert_eq!(ids(&page), want, "{at}");
                    }
                }
            }
            // Without a sort: by relevance for a match (any order of the matching rows),
            // else by `RowId`.
            let (got_total, page) = db.facet_rows(q, &["id"], &[], 2, 9).unwrap();
            assert_eq!(got_total, total, "{when}, {name}");
            let got = ids(&page);
            assert_eq!(got.len(), 9, "{when}, {name}");
            if name.contains("match") {
                assert!(
                    got.iter().all(|id| matching.iter().any(|i| i.id == *id)),
                    "{when}, {name}"
                );
            } else {
                let want: Vec<i64> = matching.iter().skip(2).take(9).map(|i| i.id).collect();
                assert_eq!(got, want, "{when}, {name}");
            }
        }
        // An ordered page under a filter the index does not answer (the rows are read in two
        // steps: the filter's columns, then the page's rows).
        for (direction, limit) in [("ASC", 7), ("DESC", 7), ("ASC", 400), ("DESC", 1)] {
            let (rows, read) = profile::capture(|| {
                db.query(&format!(
                    "SELECT id, price FROM items WHERE w < 25 AND rating >= 2 \
                     ORDER BY price {direction}, id {direction} LIMIT {limit}"
                ))
                .unwrap()
            });
            // A short page walks the index; a long one may scan and sort, whichever the cost
            // model prices lower (about 40% of the rows pass the filter).
            if limit < 100 {
                assert!(read.counter(Counter::OrderedEntries) > 0, "{read}");
            }
            let mut want: Vec<&Item> = model.iter().filter(|i| i.w < 25 && i.rating >= 2).collect();
            want.sort_by_key(|i| (i.price, i.id));
            if direction == "DESC" {
                want.reverse();
            }
            let want: Vec<i64> = want.iter().take(limit).map(|i| i.id).collect();
            assert_eq!(ids(&rows), want, "{when}, {direction} {limit}");
            // By price alone: equal prices in `RowId` order (the read keeps the limit's ties).
            let rows = db
                .query(&format!(
                    "SELECT id, price FROM items WHERE w < 25 AND rating >= 2 \
                     ORDER BY price {direction} LIMIT {limit}"
                ))
                .unwrap();
            let mut want: Vec<&Item> = model.iter().filter(|i| i.w < 25 && i.rating >= 2).collect();
            want.sort_by_key(|i| {
                let price = if direction == "DESC" {
                    -i.price
                } else {
                    i.price
                };
                (price, i.pos)
            });
            let want: Vec<i64> = want.iter().take(limit).map(|i| i.id).collect();
            assert_eq!(ids(&rows), want, "{when}, price {direction} {limit}");
        }
    };
    check(&model, "as loaded");

    // A page from the set reads its own rows only: by the ordered index, by the bitmap
    // values, and by relevance.
    for (q, order) in [
        (&queries[0].1, vec![("price", Order::Asc)]),
        (&queries[0].1, vec![("rating", Order::Desc)]),
        (&queries[4].1, Vec::new()),
    ] {
        let ((_, page), read) =
            profile::capture(|| db.facet_rows(q, &["id"], &order, 20, 10).unwrap());
        assert_eq!(page.len(), 10);
        assert_eq!(read.counter(Counter::RowsFetched), 10, "{order:?}\n{read}");
    }

    // Rows change: some move between categories, prices and ratings, some go, some come.
    let mut next_pos = N;
    for id in (0..N).step_by(97) {
        let item = model.iter_mut().find(|i| i.id == id).unwrap();
        item.cat = (item.cat + 1) % 5;
        item.price = (item.price + 111) % 200;
        item.rating = (item.rating + 4) % 10;
        db.execute(&format!(
            "UPDATE items SET cat = {}, price = {}, rating = {}, tier = {} WHERE id = {id}",
            item.cat,
            item.price,
            item.rating,
            item.tier()
        ))
        .unwrap();
    }
    for id in (5..N).step_by(131) {
        model.retain(|i| i.id != id);
        db.execute(&format!("DELETE FROM items WHERE id = {id}"))
            .unwrap();
    }
    for id in N..N + 60 {
        let item = Item::new(next_pos, id);
        next_pos += 1;
        db.execute(&format!("INSERT INTO items VALUES {}", item.values()))
            .unwrap();
        model.push(item);
    }
    check(&model, "after changes");
}

/// A captured profile names the phases and counters of what a query did, and `EXPLAIN ANALYZE`
/// prints the plan with the profile of a real run.
#[test]
fn query_profile_and_explain_analyze() {
    use rizzdb::profile::{self, Counter, Phase};

    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute("CREATE TABLE cats (id BIGINT PRIMARY KEY, name TEXT NOT NULL)")
        .unwrap();
    db.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, price BIGINT NOT NULL)",
    )
    .unwrap();
    db.execute("CREATE INDEX items_price ON items (price, id)")
        .unwrap();
    db.execute("INSERT INTO cats VALUES (1, 'a'), (2, 'b'), (3, 'c')")
        .unwrap();
    let mut conn = db.connect();
    conn.begin().unwrap();
    for i in 0..3000 {
        conn.execute(&format!(
            "INSERT INTO items VALUES ({i}, {}, {})",
            i % 3 + 1,
            i * 7 % 1000
        ))
        .unwrap();
    }
    conn.commit().unwrap();
    drop(conn);
    // Rows in run files, so a read after the reopen below goes to the files.
    db.checkpoint().unwrap();
    assert!(
        db.wait_indexes_ready("items", Duration::from_secs(30))
            .unwrap()
    );

    // Nothing is captured outside `capture`.
    db.query("SELECT COUNT(*) AS c FROM items").unwrap();
    let ((), idle) = profile::capture(|| {});
    assert_eq!(idle.counters().count() + idle.phases().count(), 0);

    // A point read.
    let (rows, p) = profile::capture(|| db.query("SELECT price FROM items WHERE id = 7"));
    assert_eq!(rows.unwrap().len(), 1);
    assert_eq!(p.counter(Counter::PointReads), 1);
    assert_eq!(p.phase_calls(Phase::PointRead), 1);
    assert!(p.phase_calls(Phase::Plan) >= 1);

    // An ordered-index page: entries read, rows fetched.
    let (rows, p) = profile::capture(|| {
        db.query("SELECT id, price FROM items WHERE price >= 990 ORDER BY price ASC, id ASC")
    });
    let n = rows.unwrap().len() as u64;
    assert_eq!(n, 30);
    assert!(p.counter(Counter::OrderedEntries) >= n, "{p}");
    assert_eq!(p.counter(Counter::RowsFetched), n, "{p}");
    assert!(p.phase_calls(Phase::OrderedRead) >= 1, "{p}");

    // An aggregate over a join: a scan, a build, a probe, an aggregate; the phases are exclusive.
    // `COUNT(DISTINCT i.price)` without `c.id` in `GROUP BY` exercises the standard HashJoin + HashAggregate path.
    let sql = "SELECT c.name, COUNT(*) AS n, SUM(i.price) AS total, COUNT(DISTINCT i.price) AS uniq_p \
               FROM items i JOIN cats c ON i.cat = c.id GROUP BY c.name ORDER BY c.name ASC";
    let (rows, p) = profile::capture(|| db.query(sql));
    assert_eq!(rows.unwrap().len(), 3);
    for phase in [
        Phase::Scan,
        Phase::JoinBuild,
        Phase::JoinProbe,
        Phase::Aggregate,
    ] {
        assert!(p.phase_calls(phase) >= 1, "{}: {p}", phase.name());
    }
    assert_eq!(p.counter(Counter::JoinProbeRows), 3000, "{p}");
    assert_eq!(p.counter(Counter::AggregateRows), 3000, "{p}");
    assert_eq!(p.counter(Counter::ScanRows), 3003, "{p}");
    let phases: u64 = p.phases().map(|(_, nanos, _)| nanos).sum();
    assert!(phases <= p.total_nanos(), "{p}");
    assert_eq!(p.other_nanos(), p.total_nanos() - phases);

    // After a reopen the first scan reads the run files: cache misses and file reads.
    db.close().unwrap();
    let db = Database::open(dir.path()).unwrap();
    let (rows, cold) = profile::capture(|| db.query("SELECT SUM(price) AS s FROM items"));
    assert_eq!(rows.unwrap().len(), 1);
    assert!(cold.counter(Counter::FileReads) >= 1, "{cold}");
    assert!(cold.counter(Counter::FileReadBytes) > 0, "{cold}");
    assert!(cold.counter(Counter::BlockCacheMisses) >= 1, "{cold}");
    assert_eq!(
        cold.phase_calls(Phase::FileRead),
        cold.counter(Counter::FileReads)
    );

    // `EXPLAIN ANALYZE`: the plan, the row count and the profile; plain `EXPLAIN` runs nothing.
    let SqlResult::Explain(text) = db.execute(&format!("EXPLAIN ANALYZE {sql}")).unwrap() else {
        panic!("an explain result");
    };
    for part in [
        "Join",
        "Rows: 3\n",
        "Total: ",
        "Phases (exclusive):",
        "join_probe",
        "aggregate",
        "(other)",
        "Counters:",
        "join_probe_rows",
        "scan_rows",
    ] {
        assert!(text.contains(part), "{part:?} in\n{text}");
    }
    let SqlResult::Explain(plain) = db.execute(&format!("EXPLAIN {sql}")).unwrap() else {
        panic!("an explain result");
    };
    assert!(text.starts_with(&plain), "{plain}\n---\n{text}");
    assert!(!plain.contains("Total: "));
    println!("{text}");
}

/// `EXPLAIN ANALYZE` also covers the query forms evaluated above the planner (expressions over
/// aggregates, CTEs): it prints the plan of each plain select that ran.
#[test]
fn explain_analyze_covers_expressions_and_ctes() {
    let db = Database::in_memory().unwrap();
    db.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT NOT NULL, v BIGINT NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1, 1, 100), (2, 1, 300), (3, 2, 500)")
        .unwrap();
    let explain = |sql: &str| match db.execute(sql).unwrap() {
        SqlResult::Explain(text) => text,
        other => panic!("{other:?}"),
    };
    let text = explain("EXPLAIN ANALYZE SELECT g, SUM(v) / 100 AS hundreds FROM t GROUP BY g");
    assert!(
        text.contains("Rows: 2\n") && text.contains("aggregate_rows"),
        "{text}"
    );
    let text = explain(
        "EXPLAIN ANALYZE WITH top AS (SELECT g, SUM(v) AS s FROM t GROUP BY g) \
         SELECT t.id, top.s FROM top JOIN t ON t.g = top.g ORDER BY t.id ASC",
    );
    assert!(text.contains("Rows: 3\n"), "{text}");
    assert!(
        text.contains("Join") && text.contains("join_probe"),
        "{text}"
    );
    // A failing query fails the statement, and the next statement is not an analyze.
    assert!(db.execute("EXPLAIN ANALYZE SELECT nope FROM t").is_err());
    assert!(matches!(
        db.execute("SELECT id FROM t").unwrap(),
        SqlResult::Query(_)
    ));
}

mod slow {
    use super::*;

    /// `Database::compact_table`: an insert-only table's flushes (increasing keys) move down
    /// without a rewrite and keep a flush's row groups; the rewrite gives them the deep levels'
    /// bounds, so a scan of a column table reads fewer chunks, with the same answer; an unknown
    /// table is refused.
    #[test]
    fn compact_table_rewrites_flushed_runs_into_larger_row_groups() {
        use rizzdb::profile::{self, Counter};

        let storage = StorageKind::Column;
        let dir = tempdir().unwrap();
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage,
                ..DatabaseConfig::embedded()
            },
        )
        .unwrap();
        db.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT NOT NULL, pad TEXT NOT NULL)")
            .unwrap();
        for batch in 0..8 {
            let mut conn = db.connect();
            conn.begin().unwrap();
            for i in batch * 4_000..(batch + 1) * 4_000 {
                conn.execute(&format!(
                    "INSERT INTO t VALUES ({i}, {}, 'row {i} padding padding')",
                    i % 97
                ))
                .unwrap();
            }
            conn.commit().unwrap();
            drop(conn);
            db.checkpoint().unwrap();
        }
        let scan = |db: &Database| {
            let (rows, p) =
                profile::capture(|| db.query("SELECT SUM(x) AS s, COUNT(*) AS n FROM t"));
            let rows = rows.unwrap();
            let row = rows.row(0);
            (
                (row.get_i64("s").unwrap(), row.get_i64("n").unwrap()),
                p.counter(Counter::ScanChunksRead),
            )
        };
        let (before, chunks_before) = scan(&db);
        let compaction_bytes_before = db.metrics().engine.lsm.compaction_bytes;
        db.compact_table("t").unwrap();
        let compaction_bytes_written = db
            .metrics()
            .engine
            .lsm
            .compaction_bytes
            .saturating_sub(compaction_bytes_before);
        let (after, chunks_after) = scan(&db);
        assert_eq!(before, after, "{storage:?}");
        assert_eq!(after.1, Some(32_000), "{storage:?}");

        // Derive the post-compaction chunk bound directly from the active LSM configuration
        // (`ADR-0034`): full deep groups compress shallow groups by at least `group_ratio`, and
        // each output run closed at `run_target_bytes` (across up to `LEVELS - 1` deep levels)
        // contributes at most one trailing partial row group.
        let lsm = rizzdb_txn::LsmConfig::default();
        let [shallow_entries, deep_entries] = lsm.group_entries;
        let [shallow_bytes, raw_deep_bytes] = lsm.group_bytes;
        // `LsmAuthority::group_bounds` caps deep groups at a quarter of a block-cache shard
        // (ADR-0034, ADR-0088).
        let fits = match lsm.block_cache_bytes() {
            0 => usize::MAX,
            bytes => usize::try_from(bytes / 16 / 4)
                .unwrap_or(usize::MAX)
                .max(shallow_bytes),
        };
        let deep_bytes = raw_deep_bytes.min(fits).max(1);
        let group_ratio = (deep_entries / shallow_entries)
            .min(deep_bytes / shallow_bytes)
            .max(1) as u64;
        let run_splits = compaction_bytes_written / lsm.run_target_bytes;
        let deep_levels = 6u64; // L1..=L6 (ADR-0014)
        let max_chunks_after = chunks_before.div_ceil(group_ratio) + run_splits + deep_levels;
        assert!(
            chunks_after > 0 && chunks_after < chunks_before && chunks_after <= max_chunks_after,
            "{storage:?}: chunks read {chunks_before} before, {chunks_after} after \
             (bound {max_chunks_after}, ratio {group_ratio}, run_splits {run_splits}, \
             compaction_bytes_written {compaction_bytes_written})"
        );
        // `group_bytes` bounds uncompressed raw row bytes (~56 B/row for this schema, ~1.8 MiB
        // total), not compressed `compaction_bytes_written`. Assert a single deep group only when
        // the uncompressed input fits inside `deep_bytes`.
        let raw_bytes_est = 32_000usize * 56;
        if 32_000 <= deep_entries && raw_bytes_est <= deep_bytes && run_splits == 0 {
            assert_eq!(chunks_after, 1, "{storage:?}");
        }
        assert!(db.compact_table("missing").is_err());
    }
}

/// An index built over rows of two shapes (stored before and after `ADD COLUMN` with a
/// default), some in runs and some in the memtable, some updated and some deleted, holds
/// what the table holds: a query through it equals the model, on both storages.
#[test]
fn an_index_built_over_rows_of_two_shapes_holds_the_added_columns_default() {
    for storage in [StorageKind::Row, StorageKind::Column] {
        let db = Database::in_memory_with(DatabaseConfig {
            storage,
            ..DatabaseConfig::embedded()
        })
        .unwrap();
        db.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT NOT NULL)")
            .unwrap();
        let insert = |from: i64, to: i64, with_c: bool| {
            let rows: Vec<String> = (from..to)
                .map(|i| {
                    if with_c {
                        format!("({i}, {}, {})", i % 11, i % 5 + 5)
                    } else {
                        format!("({i}, {})", i % 11)
                    }
                })
                .collect();
            db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
                .unwrap();
        };
        // More rows than a build's 256-row step reads, in a run and then in the memtable.
        insert(0, 600, false);
        db.checkpoint().unwrap();
        insert(600, 750, false);
        db.execute("ALTER TABLE t ADD COLUMN c BIGINT NOT NULL DEFAULT 7")
            .unwrap();
        insert(750, 1_000, true);
        db.checkpoint().unwrap();
        db.execute("UPDATE t SET c = 9 WHERE id < 40").unwrap();
        db.execute("DELETE FROM t WHERE id >= 100 AND id < 130")
            .unwrap();
        db.execute("CREATE INDEX t_c ON t USING ORDERED (c, id)")
            .unwrap();
        assert!(
            db.wait_indexes_ready("t", Duration::from_secs(30)).unwrap(),
            "{storage:?}"
        );
        let c_of = |i: i64| match i {
            0..40 => Some(9),
            100..130 => None,
            40..100 | 130..750 => Some(7),
            _ => Some(i % 5 + 5),
        };
        for c in [5, 7, 9] {
            let sql = format!("SELECT id FROM t WHERE c = {c} ORDER BY id");
            let SqlResult::Explain(plan) = db.execute(&format!("EXPLAIN {sql}")).unwrap() else {
                panic!("EXPLAIN did not explain")
            };
            assert!(
                plan.contains("t_c"),
                "{storage:?}: the plan reads the index: {plan}"
            );
            let rows = db.query(&sql).unwrap();
            let got: Vec<i64> = (0..rows.len())
                .map(|r| rows.row(r).get_i64("id").unwrap().unwrap())
                .collect();
            let want: Vec<i64> = (0..1_000).filter(|i| c_of(*i) == Some(c)).collect();
            assert_eq!(got, want, "{storage:?}, c = {c}");
        }
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // verifies per-OS-thread isolation of thread-local counter
fn query_with_stats_ordered_entries_asked_is_isolated_per_thread() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let db = Arc::new(Database::in_memory().unwrap());
    db.execute("CREATE TABLE items (id BIGINT PRIMARY KEY, score BIGINT NOT NULL)")
        .unwrap();
    let vals: Vec<String> = (1..=2_000)
        .map(|i| format!("({i}, {})", (i * 37) % 500))
        .collect();
    db.execute(&format!("INSERT INTO items VALUES {}", vals.join(", ")))
        .unwrap();
    db.execute("CREATE INDEX idx_items_score ON items USING ORDERED (score, id)")
        .unwrap();
    assert!(
        db.wait_indexes_ready("items", Duration::from_secs(10))
            .unwrap()
    );

    // Sanity check: ordered-index query on this thread reports > 0 entries asked.
    let (_, ord_stats) = db
        .query_with_stats("SELECT id, score FROM items ORDER BY score ASC, id ASC LIMIT 25")
        .unwrap();
    assert!(
        ord_stats.ordered_entries_asked > 0,
        "expected ordered index query to ask entries, got {ord_stats:?}"
    );

    // Run continuous ordered-index scans on a background thread while this thread runs plain
    // PK/full-scan queries; this thread must never observe cross-thread ordered_entries_asked.
    let stop = Arc::new(AtomicBool::new(false));
    let db_bg = Arc::clone(&db);
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut total_asked = 0usize;
        while !stop_bg.load(Ordering::Relaxed) {
            let (_, st) = db_bg
                .query_with_stats("SELECT id, score FROM items ORDER BY score ASC, id ASC LIMIT 50")
                .unwrap();
            total_asked += st.ordered_entries_asked;
        }
        total_asked
    });

    for _ in 0..30 {
        let (_, plain_stats) = db
            .query_with_stats("SELECT COUNT(*) AS c FROM items")
            .unwrap();
        assert_eq!(
            plain_stats.ordered_entries_asked, 0,
            "plain COUNT(*) must not inherit concurrent thread's ordered_entries_asked"
        );
    }
    stop.store(true, Ordering::Relaxed);
    let bg_asked = handle.join().unwrap();
    assert!(bg_asked > 0);
}

#[test]
fn facet_rows_after_matches_full_sorted_order_across_all_paths() {
    use rizzdb::{FacetQuery, Order, col, lit};

    let dir = tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, rating BIGINT NOT NULL, \
         price BIGINT NOT NULL, weight BIGINT NOT NULL, name TEXT NOT NULL)",
    )
    .unwrap();
    let mut vals = Vec::new();
    for pos in 0..400_i64 {
        let id = (pos * 397) % 400 + 1;
        let cat = id % 4;
        let rating = 30 + (id * 7) % 21;
        let price = 100 + ((id * 29) % 50) * 10;
        let weight = (id * 11) % 30;
        let tag = if id % 2 == 0 { "wireless" } else { "wired" };
        vals.push(format!(
            "({id}, {cat}, {rating}, {price}, {weight}, '{tag} item {id}')"
        ));
    }
    db.execute(&format!("INSERT INTO items VALUES {}", vals.join(", ")))
        .unwrap();
    db.execute("CREATE INDEX idx_items_bits ON items USING BITMAP (cat, rating)")
        .unwrap();
    db.execute("CREATE INDEX idx_items_price ON items USING ORDERED (price, id)")
        .unwrap();
    db.execute("CREATE INDEX idx_items_cat_price ON items USING ORDERED (cat, price, id)")
        .unwrap();
    db.execute("CREATE FULLTEXT INDEX idx_items_fts ON items (name)")
        .unwrap();

    let verify_keyset = |fq: &FacetQuery, order_by: &[(&str, Order)], page_size: usize| {
        let cols: Vec<&str> = order_by.iter().map(|(c, _)| *c).collect();
        let (expected_total, full) = db.facet_rows(fq, &cols, order_by, 0, 10_000).unwrap();
        let expected_tuples: Vec<Vec<Value>> = (0..full.len())
            .map(|i| {
                let row = full.row(i);
                cols.iter()
                    .map(|c| Value::Int64(row.get_i64(c).unwrap().unwrap()))
                    .collect()
            })
            .collect();
        assert_eq!(expected_tuples.len(), expected_total);

        let mut collected: Vec<Vec<Value>> = Vec::new();
        let mut after: Vec<Value> = Vec::new();
        loop {
            let (total, page) = db
                .facet_rows_after(fq, &cols, order_by, &after, page_size)
                .unwrap();
            assert_eq!(total, expected_total);
            if page.is_empty() {
                break;
            }
            assert!(page.len() <= page_size);
            for i in 0..page.len() {
                let row = page.row(i);
                collected.push(
                    cols.iter()
                        .map(|c| Value::Int64(row.get_i64(c).unwrap().unwrap()))
                        .collect(),
                );
            }
            after = collected.last().unwrap().clone();
            if page.len() < page_size {
                // One more call past the last row must return empty.
                let (t2, tail) = db
                    .facet_rows_after(fq, &cols, order_by, &after, page_size)
                    .unwrap();
                assert_eq!(t2, expected_total);
                assert!(tail.is_empty());
                break;
            }
        }
        assert_eq!(collected, expected_tuples);
    };

    // 1. Bitmap bucket pruning (`page_by_values`) on `rating` + PK tiebreaker `id`.
    let fq_cat = FacetQuery::table("items").select("cat", vec![Value::Int64(1)]);
    verify_keyset(&fq_cat, &[("rating", Order::Desc), ("id", Order::Desc)], 7);
    verify_keyset(&fq_cat, &[("rating", Order::Asc), ("id", Order::Asc)], 9);

    // 2. PK walk (`walk_pk_sorted`) ASC and DESC.
    verify_keyset(&fq_cat, &[("id", Order::Asc)], 11);
    verify_keyset(&fq_cat, &[("id", Order::Desc)], 11);

    // 3. Ordered index walk (`walk_sorted`) with equality prefix `(cat, price, id)` and without.
    verify_keyset(&fq_cat, &[("price", Order::Asc), ("id", Order::Asc)], 8);
    verify_keyset(&fq_cat, &[("price", Order::Desc), ("id", Order::Desc)], 8);
    let fq_all = FacetQuery::table("items").matching("idx_items_fts", "wireless");
    verify_keyset(&fq_all, &[("price", Order::Asc), ("id", Order::Asc)], 13);
    verify_keyset(&fq_all, &[("price", Order::Desc), ("id", Order::Desc)], 13);
    verify_keyset(&fq_all, &[("id", Order::Asc)], 13);

    // 4. Column-only sort fallback (`weight` has no ordered/bitmap index).
    verify_keyset(&fq_cat, &[("weight", Order::Asc), ("id", Order::Asc)], 10);
    verify_keyset(&fq_cat, &[("weight", Order::Desc), ("id", Order::Desc)], 10);

    // 5. Residual filter fallback (unindexed `weight >= 10` disables `matched` set).
    let fq_res = FacetQuery::table("items")
        .select("cat", vec![Value::Int64(2)])
        .filter(col("weight").ge(lit(Value::Int64(10))));
    verify_keyset(&fq_res, &[("price", Order::Asc), ("id", Order::Asc)], 6);
    verify_keyset(&fq_res, &[("rating", Order::Desc), ("id", Order::Desc)], 6);

    // 6. Arity mismatch error check.
    let err = db.facet_rows_after(
        &fq_cat,
        &["id"],
        &[("price", Order::Asc), ("id", Order::Asc)],
        &[Value::Int64(100)],
        5,
    );
    assert!(err.is_err());
}

#[test]
fn insert_rows_batches_with_live_columns_atomicity_and_durability() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
    db.execute(
        "CREATE TABLE events (id BIGINT PRIMARY KEY, obsolete TEXT, tag TEXT NOT NULL, score BIGINT NOT NULL)",
    )
    .unwrap();
    db.execute("CREATE INDEX idx_events_tag ON events USING ORDERED (tag, id)")
        .unwrap();
    db.execute("ALTER TABLE events DROP COLUMN obsolete")
        .unwrap();

    // 1. Sync batched insert maps live columns cleanly after DROP COLUMN.
    let n = db
        .insert_rows(
            "events",
            vec![
                vec![Value::Int64(1), Value::text("alpha"), Value::Int64(10)],
                vec![Value::Int64(2), Value::text("beta"), Value::Int64(20)],
            ],
        )
        .unwrap();
    assert_eq!(n, 2);

    // 2. Duplicate key inside batch rolls back the entire batch atomically.
    let dup = db.insert_rows(
        "events",
        vec![
            vec![Value::Int64(3), Value::text("gamma"), Value::Int64(30)],
            vec![Value::Int64(2), Value::text("dup"), Value::Int64(99)],
        ],
    );
    assert!(dup.is_err(), "duplicate key must fail batch");
    let rows = db.query("SELECT id FROM events ORDER BY id").unwrap();
    assert_eq!(rows.len(), 2, "failed batch must leave no partial inserts");

    // 3. Async batched insert is immediately visible via secondary index and survives close/reopen.
    let n2 = db
        .insert_rows_with_durability(
            "events",
            vec![
                vec![Value::Int64(3), Value::text("alpha"), Value::Int64(30)],
                vec![Value::Int64(4), Value::text("gamma"), Value::Int64(40)],
            ],
            rizzdb::Durability::Async,
        )
        .unwrap();
    assert_eq!(n2, 2);
    let alpha = db
        .query("SELECT id FROM events WHERE tag = 'alpha' ORDER BY id")
        .unwrap();
    assert_eq!(alpha.len(), 2);
    db.close().unwrap();

    let reopened = Database::open(dir.path()).unwrap();
    let all = reopened
        .query("SELECT id, tag, score FROM events ORDER BY id")
        .unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(all.row(3).get_str("tag").unwrap(), Some("gamma"));
    reopened.close().unwrap();
}

#[test]
#[allow(clippy::disallowed_methods)] // inspects and corrupts persisted .fts/.jbm files on disk
fn fts_facade_conforms_after_alter_table_cleans_orphans_rejects_future_ts_and_propagates_corruption()
 {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap();
        db.execute(
            "CREATE TABLE items (
                id BIGINT PRIMARY KEY,
                obsolete TEXT,
                title TEXT NOT NULL,
                attrs JSON
            )",
        )
        .unwrap();
        db.execute("CREATE FULLTEXT INDEX idx_items_fts ON items (title)")
            .unwrap();
        db.execute("CREATE INDEX idx_items_json ON items USING BITMAP (attrs)")
            .unwrap();
        db.execute(
            "INSERT INTO items VALUES (1, 'old', 'Titanium Laptop', JSON '{\"brand\":\"nord\"}')",
        )
        .unwrap();
        db.execute("ALTER TABLE items DROP COLUMN obsolete")
            .unwrap();
        db.execute("ALTER TABLE items ADD COLUMN tier TEXT DEFAULT 'standard'")
            .unwrap();
        db.execute(
            "INSERT INTO items VALUES (2, 'Carbon Laptop', JSON '{\"brand\":\"aether\"}', 'pro')",
        )
        .unwrap();

        // 1. Database::fts_search must project only live_columns() and conform added-column defaults.
        let res = db.fts_search("idx_items_fts", "laptop", 10).unwrap();
        assert_eq!(res.total_hits, 2);
        let col_names: Vec<&str> = res.rows.columns().iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(col_names, vec!["id", "title", "attrs", "tier"]);
        let mut by_id = std::collections::HashMap::new();
        for i in 0..res.rows.len() {
            let r = res.rows.row(i);
            let id = r.get_i64("id").unwrap().unwrap();
            let tier = r.get_str("tier").unwrap().unwrap().to_owned();
            by_id.insert(id, tier);
        }
        assert_eq!(by_id.get(&1).map(String::as_str), Some("standard"));
        assert_eq!(by_id.get(&2).map(String::as_str), Some("pro"));
        db.close().unwrap();
    }

    // 2. Plant orphan legacy .fts/.jbm/.tmp files and verify an FTS `.seg` file was persisted
    //    (RZSF footer at end - 48: meta_offset at 0..8, family byte == 2 at 36, magic at 40..44).
    let find_fts_seg = || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                if p.extension().and_then(|s| s.to_str()) != Some("seg") {
                    return false;
                }
                let Ok(raw) = std::fs::read(p) else {
                    return false;
                };
                if raw.len() < 48 {
                    return false;
                }
                let footer = &raw[raw.len() - 48..];
                &footer[40..44] == b"RZSF" && footer[36] == 2
            })
            .expect("persisted FTS .seg file")
    };
    let _ = find_fts_seg();
    // Pick an unused FileId strictly below the manifest's `next_file_id` floor (ADR-0018).
    let used_ids: std::collections::BTreeSet<u64> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let s = e.file_name().to_string_lossy().into_owned();
            let stem = s.split('.').next()?;
            (stem.len() == 20)
                .then(|| stem.parse::<u64>().ok())
                .flatten()
        })
        .collect();
    let max_id = *used_ids.iter().next_back().expect("at least one data file");
    let orphan_id = (1..max_id)
        .find(|id| !used_ids.contains(id))
        .unwrap_or(max_id + 1);
    let orphan_seg = dir.path().join(format!("{orphan_id:020}.seg"));
    std::fs::write(&orphan_seg, b"orphan").unwrap();

    // Reopen + checkpoint must sweep the unreferenced orphan .seg file and serve live data cleanly.
    {
        let db = Database::open_with(dir.path(), DatabaseConfig::embedded()).unwrap();
        assert_eq!(
            db.fts_search("idx_items_fts", "laptop", 10)
                .unwrap()
                .total_hits,
            2
        );
        let real_q = db
            .query("SELECT id FROM items WHERE attrs->>'brand' = 'nord'")
            .unwrap();
        assert_eq!(real_q.len(), 1);
        db.checkpoint().unwrap();
        assert!(
            !orphan_seg.exists(),
            "orphan .seg file must be swept by manifest orphan cleanup: {orphan_seg:?}"
        );
        db.close().unwrap();
    }

    // 3. Corrupt an uncached dictionary block on disk (header + metadata + footer stay valid)
    //    -> lazy search must return StorageCorrupted instead of silently returning 0 hits!
    {
        // Re-locate after reopen+close because background maintenance may have merged segments.
        let fts_path = find_fts_seg();
        let mut raw = std::fs::read(&fts_path).unwrap();
        let footer_off = raw.len() - 48;
        let meta_off =
            u64::from_le_bytes(raw[footer_off..footer_off + 8].try_into().unwrap()) as usize;
        let corrupt_at = meta_off - 6;
        raw[corrupt_at] ^= 0xff;
        std::fs::write(&fts_path, &raw).unwrap();
    }
    {
        // Disable background workers so background FTS maintenance cannot race on the
        // intentionally corrupted segment and fail `close()` before foreground search finishes.
        let cfg = DatabaseConfig {
            workers: 0,
            ..DatabaseConfig::embedded()
        };
        let db = Database::open_with(dir.path(), cfg).unwrap();
        let err = db.fts_search("idx_items_fts", "laptop", 10).unwrap_err();
        assert!(
            matches!(err, rizzdb::Error::StorageCorrupted { .. }),
            "corrupted dict block must return StorageCorrupted, got {err:?}"
        );
        db.close().unwrap();
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // spawns concurrent writer thread against Database facade
fn online_fts_and_json_bitmap_builds_catch_up_concurrent_commits() {
    let dir = tempfile::tempdir().unwrap();
    let db =
        std::sync::Arc::new(Database::create_with(dir.path(), DatabaseConfig::embedded()).unwrap());
    db.execute(
        "CREATE TABLE catalog (
            id BIGINT PRIMARY KEY,
            title TEXT NOT NULL,
            meta JSON NOT NULL
        )",
    )
    .unwrap();

    // Seed 2,000 initial rows so the backfill scan runs long enough to overlap concurrent commits.
    let mut seed_rows = Vec::with_capacity(2_000);
    for i in 1..=2_000i64 {
        let title = format!("Baseline Product {i} Ultrabook");
        seed_rows.push(vec![
            Value::Int64(i),
            Value::text(&title),
            Value::Json(
                rizzdb_core::Json::parse(&format!(r#"{{"batch":"seed","tier":{}}}"#, i % 5))
                    .unwrap(),
            ),
        ]);
    }
    db.insert_rows("catalog", seed_rows).unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let committed = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    let db_w = std::sync::Arc::clone(&db);
    let stop_w = std::sync::Arc::clone(&stop);
    let committed_w = std::sync::Arc::clone(&committed);

    let writer = std::thread::spawn(move || {
        let mut next_id = 10_000i64;
        while !stop_w.load(std::sync::atomic::Ordering::Acquire) || next_id < 10_040 {
            let sql = format!(
                "INSERT INTO catalog VALUES ({next_id}, 'ConcurrentToken{next_id} Quantum', JSON '{{\"batch\":\"live\",\"seq\":{next_id}}}')"
            );
            db_w.execute(&sql).unwrap();
            next_id += 1;
            committed_w.store(next_id - 10_000, std::sync::atomic::Ordering::Release);
            if next_id >= 10_200 {
                break;
            }
        }
    });

    // Build BOTH FTS and JSON bitmap indexes while the writer is actively committing.
    db.execute("CREATE FULLTEXT INDEX idx_cat_fts ON catalog (title)")
        .unwrap();
    db.execute("CREATE INDEX idx_cat_jbm ON catalog USING BITMAP (meta)")
        .unwrap();
    stop.store(true, std::sync::atomic::Ordering::Release);
    writer.join().unwrap();

    let n_live = committed.load(std::sync::atomic::Ordering::Acquire);
    assert!(
        n_live >= 40,
        "expected >= 40 concurrent commits, got {n_live}"
    );

    // Every single concurrently committed row must be indexed in both FTS and JSON bitmap!
    let fts_hits = db.fts_search("idx_cat_fts", "quantum", 500).unwrap();
    assert_eq!(
        fts_hits.total_hits, n_live as u64,
        "FTS index lost concurrent commits during online build"
    );
    let jbm_rows = db
        .query("SELECT id FROM catalog WHERE meta->>'batch' = 'live'")
        .unwrap();
    assert_eq!(
        jbm_rows.len(),
        n_live as usize,
        "JSON bitmap index lost concurrent commits during online build"
    );
    let table_total = db.query("SELECT COUNT(*) AS cnt FROM catalog").unwrap();
    assert_eq!(
        table_total.row(0).get_i64("cnt").unwrap(),
        Some(2_000 + n_live)
    );
}

#[test]
fn statement_timeout_and_metadata_truncate_through_facade() {
    let db = Database::in_memory_with(DatabaseConfig {
        statement_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    })
    .unwrap();
    db.execute("CREATE TABLE big (id BIGINT PRIMARY KEY, v BIGINT NOT NULL, k BIGINT NOT NULL)")
        .unwrap();
    for base in (0..15_000i64).step_by(2_500) {
        let mut rows = Vec::with_capacity(2_500);
        for i in base..(base + 2_500) {
            rows.push(vec![Value::Int64(i), Value::Int64(i), Value::Int64(1)]);
        }
        db.insert_rows("big", rows).unwrap();
    }

    // Heavy 225M-pair nested-loop join (non-equi ON filter evaluated inside cross_join before
    // output allocation -> 0 output bytes) must be interrupted promptly by statement_timeout.
    let err = db
        .query("SELECT COUNT(*) FROM big a INNER JOIN big b ON a.id < b.id AND a.id > b.id")
        .unwrap_err();
    assert!(
        matches!(err, rizzdb::Error::QueryCancelled { .. }),
        "expected QueryCancelled on nested-loop join statement_timeout, got {err:?}"
    );

    // Skewed 225M-pair streaming equi-join (hash join inner match loop, streamed in bounded
    // chunks into COUNT(*)) must also abort promptly on timeout.
    let err_eq = db
        .query("SELECT COUNT(*) FROM big a INNER JOIN big b ON a.k = b.k")
        .unwrap_err();
    assert!(
        matches!(err_eq, rizzdb::Error::QueryCancelled { .. }),
        "expected QueryCancelled on equi-join statement_timeout, got {err_eq:?}"
    );

    // Subsequent point lookup, metadata-level TRUNCATE, and empty COUNT(*) succeed cleanly.
    let hit = db.query("SELECT v FROM big WHERE id = 42").unwrap();
    assert_eq!(hit.row(0).get_i64("v").unwrap(), Some(42));
    db.execute("TRUNCATE TABLE big").unwrap();
    let after = db.query("SELECT COUNT(*) AS c FROM big").unwrap();
    assert_eq!(after.row(0).get_i64("c").unwrap(), Some(0));

    // Statement-level atomicity on embedded Connection inside BEGIN ... COMMIT.
    let mut conn = db.connect();
    conn.begin().unwrap();
    conn.execute("INSERT INTO big VALUES (1, 10, 1)").unwrap();
    assert!(
        conn.execute("INSERT INTO big VALUES (10, 10, 1), (11, 11, 1), (1, 99, 1)")
            .is_err()
    );
    conn.commit().unwrap();
    let surviving = db.query("SELECT id FROM big ORDER BY id").unwrap();
    assert_eq!(surviving.len(), 1);
    assert_eq!(surviving.row(0).get_i64("id").unwrap(), Some(1));
}

#[test]
fn sql_checkpoint_and_compact_table_flush_and_reject_active_transactions() {
    for storage in [StorageKind::Row, StorageKind::Column] {
        let db = Database::in_memory_with(DatabaseConfig {
            storage,
            workers: 0,
            ..Default::default()
        })
        .unwrap();
        db.execute("CREATE TABLE items (id BIGINT PRIMARY KEY, v TEXT NOT NULL)")
            .unwrap();
        db.execute("INSERT INTO items VALUES (1, 'a'), (2, 'b')")
            .unwrap();

        let flushes_before = db.metrics().engine.lsm.flushes;
        assert_eq!(db.execute("CHECKPOINT").unwrap(), SqlResult::Ddl);
        assert!(
            db.metrics().engine.lsm.flushes > flushes_before,
            "{storage:?}: expected SQL CHECKPOINT to flush memtable"
        );

        db.execute("ALTER TABLE items ADD COLUMN tag TEXT NOT NULL DEFAULT 'd'")
            .unwrap();
        db.execute("INSERT INTO items VALUES (3, 'c', 'x')")
            .unwrap();
        assert_eq!(db.execute("CHECKPOINT").unwrap(), SqlResult::Ddl);

        let compactions_before = db.metrics().engine.lsm.compactions;
        assert_eq!(db.execute("COMPACT TABLE items").unwrap(), SqlResult::Ddl);
        assert!(
            db.metrics().engine.lsm.compactions > compactions_before,
            "{storage:?}: expected SQL COMPACT TABLE to rewrite runs"
        );
        assert_eq!(db.execute("COMPACT items").unwrap(), SqlResult::Ddl);

        let rows = db
            .query("SELECT id, v, tag FROM items ORDER BY id ASC")
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.row(0).get_str("tag").unwrap(), Some("d"));
        assert_eq!(rows.row(2).get_str("tag").unwrap(), Some("x"));

        let missing = db.execute("COMPACT TABLE no_such_table").unwrap_err();
        assert!(matches!(missing, rizzdb::Error::UnknownTableName { .. }));

        let mut conn = db.connect();
        conn.begin().unwrap();
        assert!(conn.execute("CHECKPOINT").is_err());
        assert!(conn.execute("COMPACT TABLE items").is_err());
        conn.rollback().unwrap();
        assert_eq!(conn.execute("CHECKPOINT").unwrap(), SqlResult::Ddl);
    }
}

fn assert_sql_compact_after_multiple_checkpoints_preserves_manifest(
    storage: StorageKind,
) -> rizzdb::Result<()> {
    use rizzdb::Value;
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage,
                workers: 0,
                ..DatabaseConfig::embedded()
            },
        )?;
        db.execute("CREATE TABLE items (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)")?;

        // Create 5 separate flushed runs across disjoint key bands so L1 holds multiple
        // disjoint runs after draining L0.
        for band in 0..5i64 {
            let b = band * 100;
            db.execute(&format!(
                "INSERT INTO items VALUES ({b}, {b}), ({}, {}), ({}, {}), ({}, {})",
                b + 1,
                b + 1,
                b + 2,
                b + 2,
                b + 3,
                b + 3,
            ))?;
            db.execute("CHECKPOINT")?;
        }
        // Move disjoint L0 runs into L1 via an initial compact, then add 2 more disjoint
        // checkpoints + a middle-band update + CHECKPOINT before COMPACT.
        db.execute("COMPACT TABLE items")?;
        db.execute("INSERT INTO items VALUES (500, 500)")?;
        db.execute("CHECKPOINT")?;
        db.execute("INSERT INTO items VALUES (600, 600)")?;
        db.execute("CHECKPOINT")?;
        db.execute("UPDATE items SET v = 999 WHERE id = 201")?;
        db.execute("CHECKPOINT")?;

        // Previously failed with manifest L1 overlap when compact_all rewrote non-contiguous
        // pending runs around the newly merged middle L1 run.
        db.execute("COMPACT TABLE items")?;

        // Also test repeating interleaved updates + checkpoints + compact.
        db.execute("UPDATE items SET v = 888 WHERE id = 100")?;
        db.execute("CHECKPOINT")?;
        db.execute("UPDATE items SET v = 777 WHERE id = 302")?;
        db.execute("CHECKPOINT")?;
        db.execute("COMPACT TABLE items")?;
        db.close()?;
    }

    // Reopen from disk to validate the persisted MANIFEST shape and row contents.
    let reopened = Database::open_with(
        dir.path(),
        DatabaseConfig {
            storage,
            workers: 0,
            ..DatabaseConfig::embedded()
        },
    )?;
    let rows = reopened
        .query("SELECT id, v FROM items ORDER BY id ASC")?
        .into_raw();
    assert_eq!(rows.len(), 22, "{storage:?}");
    assert!(rows.contains(&vec![Value::Int64(100), Value::Int64(888)]));
    assert!(rows.contains(&vec![Value::Int64(201), Value::Int64(999)]));
    assert!(rows.contains(&vec![Value::Int64(302), Value::Int64(777)]));
    assert!(rows.contains(&vec![Value::Int64(500), Value::Int64(500)]));
    assert!(rows.contains(&vec![Value::Int64(600), Value::Int64(600)]));
    reopened.close()?;
    Ok(())
}

#[test]
fn sql_compact_after_multiple_checkpoints_and_middle_update_preserves_manifest_row() {
    assert_sql_compact_after_multiple_checkpoints_preserves_manifest(StorageKind::Row).unwrap();
}

#[test]
fn sql_compact_after_multiple_checkpoints_and_middle_update_preserves_manifest_column() {
    assert_sql_compact_after_multiple_checkpoints_preserves_manifest(StorageKind::Column).unwrap();
}

#[test]
fn json_dollar_key_single_strip_parity_and_dml_returning_memory_budget_and_conn_explain() {
    use rizzdb::{Error, FacetQuery, Value};

    // 1. JSON '$.$.a' single-strip parity across scalar, row/column pushdown, shredded
    // subcolumns, and JSON facets.
    for storage in [StorageKind::Row, StorageKind::Column] {
        let db = Database::in_memory_with(DatabaseConfig {
            storage,
            workers: 0,
            ..DatabaseConfig::embedded()
        })
        .unwrap();
        db.execute("CREATE TABLE docs (id BIGINT PRIMARY KEY, doc JSON NOT NULL)")
            .unwrap();
        db.execute(
            "INSERT INTO docs VALUES \
             (1, '{\"$\":{\"a\":\"nested_dollar\"},\"a\":\"top_a\"}'), \
             (2, '{\"$\":{\"a\":\"other\"},\"a\":\"top_a\"}'), \
             (3, '{\"a\":\"top_a\"}')",
        )
        .unwrap();
        for i in 4..=20 {
            db.execute(&format!(
                "INSERT INTO docs VALUES ({i}, '{{\"$\":{{\"a\":\"pad_{i}\"}},\"a\":\"pad_top\"}}')"
            ))
            .unwrap();
        }
        // Flush to disk so column-primary storage exercises JsonShredded subcolumns + zone maps.
        db.execute("CHECKPOINT").unwrap();

        let filtered = db
            .query(
                "SELECT id, JSON_TEXT(doc, '$.$.a') FROM docs \
                 WHERE JSON_TEXT(doc, '$.$.a') = 'nested_dollar'",
            )
            .unwrap()
            .into_raw();
        assert_eq!(
            filtered,
            vec![vec![Value::Int64(1), Value::text("nested_dollar")]],
            "[{storage:?}] pushdown + shredded subcolumn must strip '$.' only once"
        );

        let top_a = db
            .query("SELECT id FROM docs WHERE JSON_TEXT(doc, '$.a') = 'top_a' ORDER BY id")
            .unwrap()
            .into_raw();
        assert_eq!(
            top_a,
            vec![
                vec![Value::Int64(1)],
                vec![Value::Int64(2)],
                vec![Value::Int64(3)],
            ],
            "[{storage:?}] '$.a' must match top-level 'a' only"
        );

        let fq = FacetQuery::table("docs")
            .select_json("doc", "$.$.a", vec![Value::text("nested_dollar")])
            .count_json("doc", "$.$.a");
        let (counts, _) = db.facets(&fq).unwrap();
        assert_eq!(
            counts.matched, 1,
            "[{storage:?}] JSON facet path '$.$.a' must strip '$.' only once"
        );

        // Connection::query and query_prepared handle EXPLAIN cleanly.
        let mut conn = db.connect();
        let exp = conn
            .query("EXPLAIN SELECT id FROM docs WHERE id = 1")
            .unwrap();
        assert_eq!(exp.columns()[0].0, "QUERY PLAN");
        assert!(!exp.is_empty());
        let prep = conn
            .prepare("EXPLAIN SELECT id FROM docs WHERE id = 1")
            .unwrap();
        let exp2 = conn.query_prepared(&prep, &[]).unwrap();
        assert_eq!(exp2.columns()[0].0, "QUERY PLAN");
        assert!(!exp2.is_empty());

        db.close().unwrap();
    }

    // 2. DML RETURNING buffers and expressions are metered against QueryMemoryPool.
    let db = Database::in_memory_with(DatabaseConfig {
        storage: StorageKind::Row,
        workers: 0,
        query_memory_limit: Some(1024 * 1024),
        ..DatabaseConfig::embedded()
    })
    .unwrap();
    db.execute("CREATE TABLE big_ret (id BIGINT PRIMARY KEY)")
        .unwrap();
    let ins_err = db.execute(
        "INSERT INTO big_ret SELECT g FROM generate_series(1, 100) AS g \
         RETURNING REPEAT('x', 50000)",
    );
    assert!(
        matches!(ins_err, Err(Error::MemoryBudgetExceeded { .. })),
        "expected MemoryBudgetExceeded on bloated INSERT..RETURNING, got {ins_err:?}"
    );
    db.execute("INSERT INTO big_ret SELECT g FROM generate_series(1, 60) AS g")
        .unwrap();
    let upd_err = db.execute("UPDATE big_ret SET id = id RETURNING REPEAT('y', 50000)");
    assert!(
        matches!(upd_err, Err(Error::MemoryBudgetExceeded { .. })),
        "expected MemoryBudgetExceeded on bloated UPDATE..RETURNING, got {upd_err:?}"
    );
    db.close().unwrap();
}

#[test]
fn default_query_pool_array_metering_and_share_sum_bounds() {
    // 1. Default Database::in_memory() wires QueryMemoryPool::from_manager out of the box,
    //    and all share caps stay <= total_budget.
    let default_db = Database::in_memory().unwrap();
    let default_pool = default_db
        .query_memory_pool()
        .expect("default Database must wire QueryMemoryPool");
    let snap = default_db.engine_arc().memory_manager().snapshot();
    assert_eq!(
        default_pool.limit() as u64,
        snap.share(rizzdb_core::MemoryClass::Query)
    );
    let share_sum: u64 = snap.shares.iter().copied().sum();
    assert!(
        share_sum <= snap.total_budget,
        "default shares sum {share_sum} > total_budget {}",
        snap.total_budget
    );
    default_db.close().unwrap();

    // 2. Explicit memory_budget + query_memory_limit rebalances so share sum <= total_budget.
    let rebalanced = Database::in_memory_with(DatabaseConfig {
        memory_budget: Some(16 * 1024 * 1024),
        query_memory_limit: Some(8 * 1024 * 1024),
        workers: 0,
        ..DatabaseConfig::default()
    })
    .unwrap();
    let rsnap = rebalanced.engine_arc().memory_manager().snapshot();
    assert_eq!(rsnap.total_budget, 16 * 1024 * 1024);
    assert_eq!(
        rsnap.share(rizzdb_core::MemoryClass::Query),
        8 * 1024 * 1024
    );
    assert!(rsnap.shares.iter().copied().sum::<u64>() <= rsnap.total_budget);
    rebalanced.close().unwrap();

    // 3. query_memory_limit without explicit memory_budget expands total_budget so shares fit.
    let expanded = Database::in_memory_with(DatabaseConfig {
        memory_budget: None,
        query_memory_limit: Some(128 * 1024 * 1024),
        workers: 0,
        ..DatabaseConfig::default()
    })
    .unwrap();
    let esnap = expanded.engine_arc().memory_manager().snapshot();
    assert_eq!(
        esnap.share(rizzdb_core::MemoryClass::Query),
        128 * 1024 * 1024
    );
    assert!(esnap.shares.iter().copied().sum::<u64>() <= esnap.total_budget);
    expanded.close().unwrap();

    // 4. ColumnVec::Array payloads are metered under QueryMemoryPool on both Row and Column storage.
    for storage in [StorageKind::Row, StorageKind::Column] {
        let db = Database::in_memory_with(DatabaseConfig {
            storage,
            workers: 0,
            memory_budget: Some(8 * 1024 * 1024),
            query_memory_limit: Some(512 * 1024),
            ..DatabaseConfig::default()
        })
        .unwrap();
        db.execute("CREATE TABLE arr_big (id INT PRIMARY KEY, tags TEXT[])")
            .unwrap();
        let big = "x".repeat(40_000);
        for id in 0..30 {
            db.execute(&format!(
                "INSERT INTO arr_big VALUES ({id}, ARRAY['{big}', '{big}'])"
            ))
            .unwrap();
        }
        let err = db.query("SELECT id, tags FROM arr_big");
        assert!(
            matches!(err, Err(Error::MemoryBudgetExceeded { .. })),
            "expected MemoryBudgetExceeded materializing large Array column on {storage:?}, got {err:?}"
        );
        db.close().unwrap();
    }
}
