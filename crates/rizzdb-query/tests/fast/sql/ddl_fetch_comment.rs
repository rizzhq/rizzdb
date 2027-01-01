//! Integration tests for multi-table `TRUNCATE`, `ON DELETE/UPDATE SET DEFAULT`,
//! `COMMENT ON` / `pg_description`, and `FETCH FIRST/NEXT ... {ONLY | WITH TIES}` (`docs/internals/mvcc-and-transactions.md`).

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, execute_sql_in_txn, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn open_sim(seed: u64) -> (Arc<SimVfs>, Engine) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(
        Arc::clone(&vfs) as Arc<dyn rizzdb_log::Vfs>,
        EngineConfig::default(),
    )
    .expect("create engine");
    (vfs, engine)
}

fn reopen_sim(vfs: Arc<SimVfs>) -> Engine {
    Engine::open(vfs as Arc<dyn rizzdb_log::Vfs>, EngineConfig::default()).expect("reopen engine")
}

#[test]
fn truncate_multi_table_only_and_restrict_sqlstate() {
    let (_, engine) = open_sim(1001);
    execute_sql(&engine, "CREATE TABLE p (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE c (id SERIAL PRIMARY KEY, pid INT REFERENCES p(id))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE standalone (id INT PRIMARY KEY, v INT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO p (name) VALUES ('a'), ('b')").unwrap();
    execute_sql(&engine, "INSERT INTO c (pid) VALUES (1), (2)").unwrap();
    execute_sql(&engine, "INSERT INTO standalone VALUES (1, 10), (2, 20)").unwrap();

    // TRUNCATE parent RESTRICT fails with SQLSTATE 0A000 (matching PostgreSQL).
    let err = execute_sql(&engine, "TRUNCATE TABLE ONLY p RESTRICT").unwrap_err();
    assert_eq!(err.sqlstate(), "0A000", "got {err:?}");

    // Multi-table TRUNCATE including both parent and child succeeds without CASCADE and
    // restarts sequences on RESTART IDENTITY.
    execute_sql(
        &engine,
        "TRUNCATE TABLE ONLY p, ONLY c, standalone RESTART IDENTITY",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM p"),
        vec![vec![Value::Int64(0)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM c"),
        vec![vec![Value::Int64(0)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM standalone"),
        vec![vec![Value::Int64(0)]]
    );
    execute_sql(&engine, "INSERT INTO p (name) VALUES ('fresh')").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id FROM p"),
        vec![vec![Value::Int32(1)]]
    );

    // Duplicate table in list is idempotent; missing table fails atomically without truncating first.
    execute_sql(&engine, "INSERT INTO standalone VALUES (7, 70)").unwrap();
    assert!(execute_sql(&engine, "TRUNCATE standalone, does_not_exist").is_err());
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM standalone"),
        vec![vec![Value::Int64(1)]]
    );
    execute_sql(&engine, "TRUNCATE standalone, standalone").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM standalone"),
        vec![vec![Value::Int64(0)]]
    );

    // Transactional rollback restores rows after multi-table TRUNCATE.
    execute_sql(&engine, "INSERT INTO standalone VALUES (9, 90)").unwrap();
    let mut txn = engine.begin();
    execute_sql_in_txn(&mut txn, "TRUNCATE p, c, standalone").unwrap();
    drop(txn);
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM standalone"),
        vec![vec![Value::Int64(1)]]
    );
}

#[test]
fn fk_on_delete_and_on_update_set_default_full_semantics_and_recovery() {
    let (vfs, engine) = open_sim(1002);
    {
        execute_sql(
            &engine,
            "CREATE TYPE status_t AS ENUM ('fallback', 'active')",
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE parent (id INT PRIMARY KEY, st status_t UNIQUE)",
        )
        .unwrap();
        execute_sql(&engine, "CREATE SEQUENCE def_seq START 100").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO parent VALUES (0, 'fallback'), (1, 'active'), (100, NULL), (101, NULL)",
        )
        .unwrap();

        // Child 1: explicit literal & enum defaults on ON DELETE/UPDATE SET DEFAULT.
        execute_sql(
            &engine,
            "CREATE TABLE child_lit (
                id INT PRIMARY KEY,
                pid INT NOT NULL DEFAULT 0 REFERENCES parent(id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT,
                pst status_t DEFAULT 'fallback' REFERENCES parent(st) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT
            )",
        )
        .unwrap();
        // Child 2: volatile sequence default (evaluated per updated child row!).
        execute_sql(
            &engine,
            "CREATE TABLE child_seq (
                id INT PRIMARY KEY,
                pid INT DEFAULT nextval('def_seq') REFERENCES parent(id) ON DELETE SET DEFAULT
            )",
        )
        .unwrap();
        // Child 3: no explicit default -> falls back to NULL (nullable succeeds, NOT NULL fails 23502).
        execute_sql(
            &engine,
            "CREATE TABLE child_null (
                id INT PRIMARY KEY,
                pid INT REFERENCES parent(id) ON DELETE SET DEFAULT
            )",
        )
        .unwrap();

        // Verify pg_constraint, pg_get_constraintdef, and information_schema.referential_constraints.
        let conf = query_rows(
            &engine,
            "SELECT confdeltype, confupdtype, pg_get_constraintdef(oid)
             FROM pg_constraint
             WHERE conname = 'child_lit_pid_fkey'",
        );
        assert_eq!(conf.len(), 1);
        assert_eq!(conf[0][0], Value::text("d"));
        assert_eq!(conf[0][1], Value::text("d"));
        let Value::Text(def_sql) = &conf[0][2] else {
            panic!("expected text constraintdef, got {:?}", conf[0][2]);
        };
        assert!(def_sql.contains("ON UPDATE SET DEFAULT"), "got {def_sql}");
        assert!(def_sql.contains("ON DELETE SET DEFAULT"), "got {def_sql}");
        assert_eq!(
            query_rows(
                &engine,
                "SELECT update_rule, delete_rule FROM information_schema.referential_constraints
                 WHERE constraint_name = 'child_lit_pid_fkey'"
            ),
            vec![vec![Value::text("SET DEFAULT"), Value::text("SET DEFAULT")]]
        );

        execute_sql(&engine, "INSERT INTO child_lit VALUES (10, 1, 'active')").unwrap();
        execute_sql(&engine, "INSERT INTO child_seq VALUES (1, 1), (2, 1)").unwrap();
        execute_sql(&engine, "INSERT INTO child_null VALUES (1, 1)").unwrap();

        // Deleting parent(1) triggers ON DELETE SET DEFAULT across all 3 children.
        execute_sql(&engine, "DELETE FROM parent WHERE id = 1").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id, pid, pst::text FROM child_lit"),
            vec![vec![
                Value::Int32(10),
                Value::Int32(0),
                Value::text("fallback")
            ]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT id, pid FROM child_seq ORDER BY id"),
            vec![
                vec![Value::Int32(1), Value::Int32(100)],
                vec![Value::Int32(2), Value::Int32(101)],
            ]
        );
        assert_eq!(
            query_rows(&engine, "SELECT id, pid FROM child_null"),
            vec![vec![Value::Int32(1), Value::Null]]
        );

        // Re-insert parent(2, 'active') and test ON UPDATE SET DEFAULT on mutable UNIQUE column `st`.
        execute_sql(&engine, "INSERT INTO parent VALUES (2, 'active')").unwrap();
        execute_sql(&engine, "UPDATE child_lit SET pst = 'active' WHERE id = 10").unwrap();
        execute_sql(&engine, "UPDATE parent SET st = NULL WHERE id = 2").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT pst::text FROM child_lit WHERE id = 10"),
            vec![vec![Value::text("fallback")]]
        );
        // Re-insert parent(3, NULL) for child_nn test below.
        execute_sql(&engine, "INSERT INTO parent VALUES (3, NULL)").unwrap();

        // Deleting parent(0) fails 23503 because default 0 no longer exists in parent!
        let err = execute_sql(&engine, "DELETE FROM parent WHERE id = 0").unwrap_err();
        assert_eq!(err.sqlstate(), "23503", "got {err:?}");

        // NOT NULL column with no explicit default fails 23502 on ON DELETE SET DEFAULT.
        execute_sql(
            &engine,
            "CREATE TABLE child_nn (
                id INT PRIMARY KEY,
                pid INT NOT NULL REFERENCES parent(id) ON DELETE SET DEFAULT
            )",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO child_nn VALUES (1, 3)").unwrap();
        let err = execute_sql(&engine, "DELETE FROM parent WHERE id = 3").unwrap_err();
        assert_eq!(err.sqlstate(), "23502", "got {err:?}");

        // CHECK constraint violation on default value fails 23514.
        execute_sql(&engine, "INSERT INTO parent VALUES (50, NULL)").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE child_chk (
                id INT PRIMARY KEY,
                pid INT DEFAULT 0 CHECK (pid > 0),
                FOREIGN KEY (pid) REFERENCES parent(id) ON DELETE SET DEFAULT
            )",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO child_chk VALUES (1, 50)").unwrap();
        let err = execute_sql(&engine, "DELETE FROM parent WHERE id = 50").unwrap_err();
        assert_eq!(err.sqlstate(), "23514", "got {err:?}");

        // ALTER TABLE ADD FOREIGN KEY ... ON DELETE SET DEFAULT also works and persists.
        execute_sql(
            &engine,
            "CREATE TABLE child_alter (id INT PRIMARY KEY, pid INT DEFAULT 0)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE child_alter ADD CONSTRAINT fk_alt FOREIGN KEY (pid) REFERENCES parent(id) ON DELETE SET DEFAULT",
        )
        .unwrap();
        execute_sql(&engine, "INSERT INTO parent VALUES (60, NULL)").unwrap();
        execute_sql(&engine, "INSERT INTO child_alter VALUES (1, 60)").unwrap();
    }
    drop(engine);

    // Crash-recovery / reopen round-trip: WAL v15 SetDefault FKs replay cleanly and enforce.
    let engine = reopen_sim(vfs);
    execute_sql(&engine, "DELETE FROM parent WHERE id = 60").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT pid FROM child_alter WHERE id = 1"),
        vec![vec![Value::Int32(0)]]
    );
}

#[test]
fn comment_on_all_objects_lifecycle_and_recovery() {
    let (vfs, engine) = open_sim(1003);
    {
        execute_sql(&engine, "CREATE SCHEMA app").unwrap();
        execute_sql(&engine, "CREATE TYPE app.color AS ENUM ('red', 'blue')").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE app.items (
                id INT PRIMARY KEY,
                qty INT CONSTRAINT chk_qty CHECK (qty >= 0),
                c app.color
            )",
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX idx_items_qty ON app.items (qty)").unwrap();
        execute_sql(
            &engine,
            "CREATE VIEW app.item_v AS SELECT id FROM app.items",
        )
        .unwrap();

        // Set comments on all 7 supported object kinds (including 3-part schema.table.col).
        execute_sql(&engine, "COMMENT ON SCHEMA app IS 'app schema'").unwrap();
        execute_sql(&engine, "COMMENT ON TYPE app.color IS 'color enum'").unwrap();
        execute_sql(&engine, "COMMENT ON TABLE app.items IS 'items table'").unwrap();
        execute_sql(&engine, "COMMENT ON COLUMN app.items.qty IS 'quantity col'").unwrap();
        execute_sql(&engine, "COMMENT ON INDEX app.idx_items_qty IS 'qty index'").unwrap();
        execute_sql(&engine, "COMMENT ON VIEW app.item_v IS 'items view'").unwrap();
        execute_sql(&engine, "COMMENT ON COLUMN app.item_v.id IS 'view id'").unwrap();
        execute_sql(
            &engine,
            "COMMENT ON CONSTRAINT chk_qty ON app.items IS 'non-negative qty'",
        )
        .unwrap();

        // Verify system catalog regclass resolution + obj_description / col_description / pg_description.
        assert_eq!(
            query_rows(&engine, "SELECT 'pg_catalog.pg_class'::regclass::bigint"),
            vec![vec![Value::Int64(1259)]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description('app.items'::regclass, 'pg_class'),
                        obj_description('app.items'::regclass),
                        col_description('app.items'::regclass, 2),
                        obj_description('app.idx_items_qty'::regclass, 'pg_class'),
                        obj_description('app.item_v'::regclass, 'pg_class'),
                        col_description('app.item_v'::regclass, 1)"
            ),
            vec![vec![
                Value::text("items table"),
                Value::text("items table"),
                Value::text("quantity col"),
                Value::text("qty index"),
                Value::text("items view"),
                Value::text("view id"),
            ]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = 'app'"
            ),
            vec![vec![Value::text("app schema")]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description(oid, 'pg_type') FROM pg_type WHERE typname = 'color'"
            ),
            vec![vec![Value::text("color enum")]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'chk_qty'"
            ),
            vec![vec![Value::text("non-negative qty")]]
        );
        assert_eq!(
            query_rows(&engine, "SELECT COUNT(*) FROM pg_description"),
            vec![vec![Value::Int64(8)]]
        );

        // Overwrite + empty string '' deletes comment + IS NULL deletes comment.
        execute_sql(&engine, "COMMENT ON TABLE app.items IS 'updated items'").unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description('app.items'::regclass, 'pg_class')"
            ),
            vec![vec![Value::text("updated items")]]
        );
        execute_sql(&engine, "COMMENT ON COLUMN app.item_v.id IS ''").unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT col_description('app.item_v'::regclass, 1)"),
            vec![vec![Value::Null]]
        );

        // Transactional ROLLBACK undoes COMMENT ON cleanly.
        let mut txn = engine.begin();
        execute_sql_in_txn(&mut txn, "COMMENT ON TABLE app.items IS NULL").unwrap();
        drop(txn);
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description('app.items'::regclass, 'pg_class')"
            ),
            vec![vec![Value::text("updated items")]]
        );

        // Verify CREATE OR REPLACE VIEW preserves view and existing column comments.
        execute_sql(&engine, "COMMENT ON COLUMN app.item_v.id IS 'view id 2'").unwrap();
        execute_sql(
            &engine,
            "CREATE OR REPLACE VIEW app.item_v AS SELECT id, c FROM app.items",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description('app.item_v'::regclass, 'pg_class'),
                        col_description('app.item_v'::regclass, 1)"
            ),
            vec![vec![Value::text("items view"), Value::text("view id 2"),]]
        );

        // Error SQLSTATEs match PostgreSQL 19 (while view still exists for 42809 check).
        assert_eq!(
            execute_sql(&engine, "COMMENT ON TABLE app.item_v IS 'wrong'")
                .unwrap_err()
                .sqlstate(),
            "42809"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON VIEW app.items IS 'wrong'")
                .unwrap_err()
                .sqlstate(),
            "42809"
        );
        assert_eq!(
            execute_sql(
                &engine,
                "COMMENT ON COLUMN app.idx_items_qty.qty IS 'wrong'"
            )
            .unwrap_err()
            .sqlstate(),
            "42809"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON TABLE app.nope IS 'x'")
                .unwrap_err()
                .sqlstate(),
            "42P01"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON COLUMN app.items.nope IS 'x'")
                .unwrap_err()
                .sqlstate(),
            "42703"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON SCHEMA nope IS 'x'")
                .unwrap_err()
                .sqlstate(),
            "3F000"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON TYPE app.nope IS 'x'")
                .unwrap_err()
                .sqlstate(),
            "42704"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON CONSTRAINT nope ON app.items IS 'x'")
                .unwrap_err()
                .sqlstate(),
            "42704"
        );
        assert_eq!(
            execute_sql(&engine, "COMMENT ON FUNCTION foo IS 'x'")
                .unwrap_err()
                .sqlstate(),
            "0A000"
        );

        // Comments survive TRUNCATE, ALTER TABLE RENAME COLUMN, ALTER COLUMN TYPE (rewrite!),
        // and ALTER TABLE RENAME CONSTRAINT!
        execute_sql(&engine, "TRUNCATE app.items").unwrap();
        execute_sql(&engine, "ALTER TABLE app.items RENAME COLUMN qty TO amount").unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE app.items ALTER COLUMN amount TYPE BIGINT",
        )
        .unwrap();
        execute_sql(
            &engine,
            "ALTER TABLE app.items RENAME CONSTRAINT chk_qty TO chk_amount",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description('app.items'::regclass, 'pg_class'),
                        col_description('app.items'::regclass, 2),
                        obj_description('app.idx_items_qty'::regclass, 'pg_class')"
            ),
            vec![vec![
                Value::text("updated items"),
                Value::text("quantity col"),
                Value::text("qty index"),
            ]]
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'chk_amount'"
            ),
            vec![vec![Value::text("non-negative qty")]]
        );
    }

    drop(engine);

    // Reopen and verify WAL v15 comments survive crash recovery.
    let engine = reopen_sim(vfs);
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description('app.items'::regclass, 'pg_class'),
                    col_description('app.items'::regclass, 2)"
        ),
        vec![vec![
            Value::text("updated items"),
            Value::text("quantity col")
        ]]
    );

    // Dropping objects hides/cleans their comments.
    execute_sql(&engine, "DROP VIEW app.item_v").unwrap();
    execute_sql(&engine, "DROP INDEX app.idx_items_qty").unwrap();
    execute_sql(&engine, "ALTER TABLE app.items DROP CONSTRAINT chk_amount").unwrap();
    execute_sql(&engine, "DROP TABLE app.items").unwrap();
    execute_sql(&engine, "DROP TYPE app.color").unwrap();
    execute_sql(&engine, "DROP SCHEMA app").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM pg_description"),
        vec![vec![Value::Int64(0)]]
    );
}

#[test]
fn fetch_first_only_and_with_ties_edge_cases_and_errors() {
    let (_, engine) = open_sim(1004);
    execute_sql(
        &engine,
        "CREATE TABLE scores (id INT PRIMARY KEY, grp INT, pts INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO scores VALUES
            (1, 1, 10), (2, 1, 20), (3, 1, 20), (4, 2, 20),
            (5, 2, 30), (6, 2, NULL), (7, 2, NULL)",
    )
    .unwrap();

    // Basic ONLY, NEXT, omitted count (= 1), leading `+`, OFFSET ... ROW/ROWS.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM scores ORDER BY id FETCH FIRST ROW ONLY"
        ),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM scores ORDER BY id OFFSET +1 ROW FETCH NEXT +2 ROWS ONLY"
        ),
        vec![vec![Value::Int32(2)], vec![Value::Int32(3)]]
    );

    // WITH TIES expands past N when rows tie on full ORDER BY key.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, pts FROM scores WHERE pts IS NOT NULL ORDER BY pts ASC, id ASC FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![
            vec![Value::Int32(1), Value::Int32(10)],
            vec![Value::Int32(2), Value::Int32(20)],
        ]
    );
    let tied = query_rows(
        &engine,
        "SELECT pts FROM scores WHERE pts IS NOT NULL ORDER BY pts ASC FETCH FIRST 2 ROWS WITH TIES",
    );
    assert_eq!(
        tied,
        vec![
            vec![Value::Int32(10)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
        ]
    );

    // NULL ties under NULLS FIRST and NULLS LAST.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT pts FROM scores ORDER BY pts ASC NULLS FIRST FETCH FIRST 1 ROW WITH TIES"
        ),
        vec![vec![Value::Null], vec![Value::Null]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT pts FROM scores ORDER BY pts DESC NULLS FIRST FETCH FIRST ROW WITH TIES"
        ),
        vec![vec![Value::Null], vec![Value::Null]]
    );

    // 0 ROWS WITH TIES returns 0 rows.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM scores ORDER BY pts FETCH FIRST 0 ROWS WITH TIES"
        ),
        Vec::<Vec<Value>>::new()
    );

    // DISTINCT ON + WITH TIES.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT DISTINCT ON (pts) pts FROM scores WHERE pts IS NOT NULL ORDER BY pts ASC FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![vec![Value::Int32(10)], vec![Value::Int32(20)]]
    );

    // Parenthesized SELECT with inner ORDER BY + outer FETCH FIRST ... WITH TIES.
    assert_eq!(
        query_rows(
            &engine,
            "(SELECT pts FROM scores WHERE pts IS NOT NULL ORDER BY pts ASC) FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![
            vec![Value::Int32(10)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
        ]
    );

    // UNION + ORDER BY + WITH TIES.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT pts FROM scores WHERE id <= 3 UNION ALL SELECT pts FROM scores WHERE id = 4 ORDER BY pts ASC FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![
            vec![Value::Int32(10)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
        ]
    );

    // Runtime parameterized FETCH FIRST ($1) ROWS WITH TIES, including runtime NULL -> ALL and negative -> 2201W.
    let prep = prepare_sql(
        "SELECT pts FROM scores WHERE pts IS NOT NULL ORDER BY pts ASC FETCH FIRST ($1) ROWS WITH TIES",
    )
    .unwrap();
    let SqlResult::Query(rs) = prep.execute(&engine, &[Value::Int64(2)]).unwrap() else {
        panic!("expected query");
    };
    assert_eq!(rs.row_count(), 4);
    let SqlResult::Query(rs_all) = prep.execute(&engine, &[Value::Null]).unwrap() else {
        panic!("expected query");
    };
    assert_eq!(rs_all.row_count(), 5);
    assert_eq!(
        prep.execute(&engine, &[Value::Int64(-1)])
            .unwrap_err()
            .sqlstate(),
        "2201W"
    );

    // EXPLAIN shows `Limit N with ties`.
    let SqlResult::Explain(plan) = execute_sql(
        &engine,
        "EXPLAIN SELECT pts FROM scores ORDER BY pts FETCH FIRST 2 ROWS WITH TIES",
    )
    .unwrap() else {
        panic!("expected explain");
    };
    assert!(plan.contains("Limit 2 with ties"), "got plan:\n{plan}");

    // Error SQLSTATEs matching PG 19.
    assert_eq!(
        execute_sql(
            &engine,
            "SELECT id FROM scores FETCH FIRST 2 ROWS WITH TIES"
        )
        .unwrap_err()
        .sqlstate(),
        "42601"
    );
    assert_eq!(
        execute_sql(
            &engine,
            "SELECT id FROM scores ORDER BY pts FETCH FIRST NULL ROWS WITH TIES"
        )
        .unwrap_err()
        .sqlstate(),
        "2201W"
    );
    assert_eq!(
        execute_sql(
            &engine,
            "SELECT id FROM scores ORDER BY pts FETCH FIRST -1 ROWS ONLY"
        )
        .unwrap_err()
        .sqlstate(),
        "2201W"
    );
    assert_eq!(
        execute_sql(&engine, "SELECT id FROM scores ORDER BY pts OFFSET -1 ROWS")
            .unwrap_err()
            .sqlstate(),
        "2201X"
    );
    assert_eq!(
        execute_sql(
            &engine,
            "SELECT id FROM scores ORDER BY pts FETCH FIRST 2 ROWS WITH TIES FOR UPDATE SKIP LOCKED"
        )
        .unwrap_err()
        .sqlstate(),
        "42601"
    );
    assert_eq!(
        execute_sql(
            &engine,
            "SELECT id FROM scores ORDER BY pts LIMIT 2 FETCH FIRST 2 ROWS ONLY"
        )
        .unwrap_err()
        .sqlstate(),
        "42601"
    );

    // FOR UPDATE + WITH TIES locks and returns all tied rows.
    let mut txn = engine.begin();
    let SqlResult::Query(locked_rs) = execute_sql_in_txn(
        &mut txn,
        "SELECT id, pts FROM scores WHERE pts IS NOT NULL ORDER BY pts ASC FETCH FIRST 2 ROWS WITH TIES FOR UPDATE",
    )
    .unwrap()
    else {
        panic!("expected query");
    };
    assert_eq!(locked_rs.row_count(), 4);
    txn.commit().unwrap();
}

#[test]
fn fetch_with_ties_under_tight_memory_budget_spills_cleanly() {
    let (_, engine) = open_sim(1005);
    execute_sql(
        &engine,
        "CREATE TABLE big_ties (id INT PRIMARY KEY, grp INT, pad TEXT)",
    )
    .unwrap();
    let mut txn = engine.begin();
    for i in 0..300 {
        let grp = if i < 200 { 1 } else { 2 };
        let pad = format!("row-{i:04}-{}", "x".repeat(120));
        execute_sql_in_txn(
            &mut txn,
            &format!("INSERT INTO big_ties VALUES ({i}, {grp}, '{pad}')"),
        )
        .unwrap();
    }
    txn.commit().unwrap();

    // Tight pool forces external RunSorter spill while WithTiesIter streams all 200 tied rows.
    let pool = rizzdb_query::QueryMemoryPool::new(512 * 1024);
    let stmt = pool.statement();
    let SqlResult::Query(rs) = rizzdb_query::execute_sql_with(
        &engine,
        "SELECT id, grp, pad FROM big_ties ORDER BY grp ASC FETCH FIRST 1 ROW WITH TIES",
        &stmt,
    )
    .unwrap() else {
        panic!("expected query");
    };
    assert_eq!(rs.row_count(), 200);
    // Verify no Error::MemoryBudgetExceeded occurred and all returned rows have grp = 1.
    for row in rs.to_rows() {
        assert_eq!(row[1], Value::Int32(1));
    }
}

#[test]
fn rename_constraint_then_create_index_and_verify() {
    let (_, engine) = open_sim(1006);
    execute_sql(
        &engine,
        "CREATE TABLE t_ren (id INT PRIMARY KEY, u INT CONSTRAINT uq UNIQUE, x INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_ren VALUES (1, 10, 100), (2, 20, 200)",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE t_ren RENAME CONSTRAINT uq TO uq2").unwrap();
    execute_sql(&engine, "CREATE INDEX ix_ren_x ON t_ren (x)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id FROM t_ren WHERE x = 200"),
        vec![vec![Value::Int32(2)]]
    );
    let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
    assert!(report.is_ok(), "unexpected verify findings: {report:?}");
}

#[test]
fn fk_set_default_with_enum_check_passes_and_enforces_23514() {
    let (_, engine) = open_sim(1007);
    execute_sql(
        &engine,
        "CREATE TYPE fk_st AS ENUM ('unknown', 'active', 'archived')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE p_echk (id INT PRIMARY KEY, st fk_st UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO p_echk VALUES (0, 'unknown'), (1, 'active'), (2, 'archived')",
    )
    .unwrap();

    // Child whose enum CHECK fails when SET DEFAULT assigns 'unknown' -> 23514.
    execute_sql(
        &engine,
        "CREATE TABLE c_echk_fail (
            id INT PRIMARY KEY,
            st fk_st DEFAULT 'unknown'::fk_st REFERENCES p_echk(st) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT,
            CHECK (st <> 'unknown'::fk_st)
        )",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO c_echk_fail VALUES (1, 'active')").unwrap();
    assert_eq!(
        execute_sql(&engine, "DELETE FROM p_echk WHERE id = 1")
            .unwrap_err()
            .sqlstate(),
        "23514"
    );
    assert_eq!(
        execute_sql(&engine, "UPDATE p_echk SET st = NULL WHERE id = 1")
            .unwrap_err()
            .sqlstate(),
        "23514"
    );

    // Child whose enum CHECK passes when SET DEFAULT assigns 'unknown' -> succeeds.
    execute_sql(
        &engine,
        "CREATE TABLE c_echk_pass (
            id INT PRIMARY KEY,
            st fk_st DEFAULT 'unknown'::fk_st REFERENCES p_echk(st) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT,
            CHECK (st <> 'archived'::fk_st)
        )",
    )
    .unwrap();
    execute_sql(&engine, "DELETE FROM c_echk_fail").unwrap();
    execute_sql(&engine, "INSERT INTO c_echk_pass VALUES (1, 'active')").unwrap();
    execute_sql(&engine, "DELETE FROM p_echk WHERE id = 1").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, st::text FROM c_echk_pass"),
        vec![vec![Value::Int32(1), Value::text("unknown")]]
    );
}

#[test]
fn comment_constraint_lifecycle_custom_schema_and_sqlstates() {
    let (_, engine) = open_sim(1008);
    // 1. DROP CONSTRAINT on UNIQUE and PRIMARY KEY never resurrects stale comments.
    execute_sql(
        &engine,
        "CREATE TABLE t_uq (id INT PRIMARY KEY, a INT, CONSTRAINT uq_a UNIQUE (a))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT uq_a ON t_uq IS 'old uniq comment'",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE t_uq DROP CONSTRAINT uq_a").unwrap();
    execute_sql(&engine, "ALTER TABLE t_uq ADD CONSTRAINT uq_a UNIQUE (a)").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'uq_a'"
        ),
        vec![vec![Value::Null]]
    );

    execute_sql(&engine, "CREATE TABLE t_pk (id INT NOT NULL PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT t_pk_pkey ON t_pk IS 'old pk comment'",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE t_pk DROP CONSTRAINT t_pk_pkey").unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE t_pk ADD CONSTRAINT t_pk_pkey PRIMARY KEY (id)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 't_pk_pkey'"
        ),
        vec![vec![Value::Null]]
    );

    // 2. Repeated TRUNCATE tombstones replaced comments (zero zombie accumulation).
    execute_sql(&engine, "COMMENT ON TABLE t_uq IS 'live table doc'").unwrap();
    execute_sql(&engine, "COMMENT ON COLUMN t_uq.a IS 'live col doc'").unwrap();
    for _ in 0..5 {
        execute_sql(&engine, "TRUNCATE t_uq").unwrap();
    }
    let ro = engine.begin_read_only();
    assert_eq!(ro.live_comments().len(), 2);
    drop(ro);

    // 3. ALTER TABLE RENAME TO preserves default-named FK, CHECK, and PK constraint comments.
    execute_sql(&engine, "CREATE TABLE defren_p (id INT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE defren (
            id INT PRIMARY KEY,
            pid INT REFERENCES defren_p(id),
            x INT CHECK (x > 0)
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT defren_pkey ON defren IS 'default pk'",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT defren_pid_fkey ON defren IS 'default fk'",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT defren_check_1 ON defren IS 'default ck'",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE defren RENAME TO defren_moved").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT d.description FROM pg_constraint c
             JOIN pg_description d ON d.objoid = c.oid AND d.classoid = 2606
             WHERE c.conrelid = 'defren_moved'::regclass
             ORDER BY d.description"
        ),
        vec![
            vec![Value::text("default ck")],
            vec![Value::text("default fk")],
            vec![Value::text("default pk")],
        ]
    );

    // 4. Custom-schema default PK (bare `<tbl>_pkey`) and unnamed FK (`"sch.tbl_col_fkey"`).
    execute_sql(&engine, "CREATE SCHEMA sch_d").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE sch_d.pk_sch_def (id INT PRIMARY KEY)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT pk_sch_def_pkey ON sch_d.pk_sch_def IS 'sch def pk'",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c JOIN pg_class r ON r.oid = c.conrelid
             WHERE r.relname = 'pk_sch_def' AND c.contype = 'p'"
        ),
        vec![vec![Value::text("sch def pk")]]
    );

    execute_sql(
        &engine,
        "CREATE TABLE sch_d.child_fk (id INT PRIMARY KEY, pid INT REFERENCES sch_d.pk_sch_def(id))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT \"sch_d.child_fk_pid_fkey\" ON sch_d.child_fk IS 'sch fk doc'",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c JOIN pg_class r ON r.oid = c.conrelid
             WHERE r.relname = 'child_fk' AND c.contype = 'f'"
        ),
        vec![vec![Value::text("sch fk doc")]]
    );

    // 5. Strict 2-arg obj_description catalog matching vs flexible regclass.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description('t_uq'::regclass, 'pg_class'),
                    obj_description('t_uq'::regclass, 'pg_catalog.pg_class'),
                    obj_description('t_uq'::regclass, 'PG_CLASS')"
        ),
        vec![vec![
            Value::text("live table doc"),
            Value::Null,
            Value::Null,
        ]]
    );

    // 6. SQLSTATE parity: TRUNCATE <view> (42809), COMMENT ON TABLE/VIEW <index> (42809),
    // COMMENT ON CONSTRAINT c ON <view> (42704), and parenthesized UNION + WITH TIES.
    execute_sql(&engine, "CREATE VIEW v_tr AS SELECT id FROM t_pk").unwrap();
    execute_sql(&engine, "CREATE INDEX idx_t_uq_a ON t_uq (a)").unwrap();
    assert_eq!(
        execute_sql(&engine, "TRUNCATE v_tr")
            .unwrap_err()
            .sqlstate(),
        "42809"
    );
    assert_eq!(
        execute_sql(&engine, "COMMENT ON TABLE idx_t_uq_a IS 'bad'")
            .unwrap_err()
            .sqlstate(),
        "42809"
    );
    assert_eq!(
        execute_sql(&engine, "COMMENT ON VIEW idx_t_uq_a IS 'bad'")
            .unwrap_err()
            .sqlstate(),
        "42809"
    );
    assert_eq!(
        execute_sql(&engine, "COMMENT ON CONSTRAINT c ON v_tr IS 'bad'")
            .unwrap_err()
            .sqlstate(),
        "42704"
    );

    execute_sql(&engine, "CREATE TABLE t_ties (id INT PRIMARY KEY, a INT)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_ties VALUES (1, 10), (2, 20), (3, 20)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "(SELECT a FROM t_ties WHERE id <= 2 UNION ALL SELECT a FROM t_ties WHERE id = 3 ORDER BY a) FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![
            vec![Value::Int32(10)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
        ]
    );
    let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
    assert!(report.is_ok(), "unexpected verify findings: {report:?}");
}

#[test]
fn renamed_index_dedup_comment_lifecycle_and_recovery() {
    let (vfs, engine) = open_sim(2026);

    // 1. Reproducer A: PK + UNIQUE comments, chained RENAME CONSTRAINT, pg_constraint / pg_index,
    //    stale-name rejection for COMMENT ON and DROP CONSTRAINT (including renamed PK), savepoint
    //    rollback, and persistence across WAL replay + CHECKPOINT reopen.
    execute_sql(
        &engine,
        "CREATE TABLE a1_t (id INT PRIMARY KEY, u INT CONSTRAINT a1_uq UNIQUE, x INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT a1_t_pkey ON a1_t IS 'pk_desc'",
    )
    .unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT a1_uq ON a1_t IS 'uq_desc'").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX a1_uq IS 'uq_idx_desc'").unwrap();

    // Savepoint rollback of RENAME CONSTRAINT preserves original name and comment.
    {
        let mut txn = engine.begin();
        let sp = txn.savepoint();
        execute_sql_in_txn(
            &mut txn,
            "ALTER TABLE a1_t RENAME CONSTRAINT a1_uq TO a1_uq_tmp",
        )
        .unwrap();
        txn.rollback_to(sp);
        txn.commit().unwrap();
    }
    execute_sql(
        &engine,
        "ALTER TABLE a1_t RENAME CONSTRAINT a1_t_pkey TO a1_pk1",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_t RENAME CONSTRAINT a1_pk1 TO a1_pk2",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_t RENAME CONSTRAINT a1_uq TO a1_uq1",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_t RENAME CONSTRAINT a1_uq1 TO a1_uq2",
    )
    .unwrap();

    let assert_a1_catalog = |eng: &Engine| {
        assert_eq!(
            query_rows(
                eng,
                "SELECT c.conname, c.contype, obj_description(c.oid, 'pg_constraint')
                 FROM pg_constraint c
                 WHERE c.conrelid = 'a1_t'::regclass AND c.contype IN ('p', 'u')
                 ORDER BY c.conname"
            ),
            vec![
                vec![
                    Value::text("a1_pk2"),
                    Value::text("p"),
                    Value::text("pk_desc"),
                ],
                vec![
                    Value::text("a1_uq2"),
                    Value::text("u"),
                    Value::text("uq_desc"),
                ],
            ]
        );
        assert_eq!(
            query_rows(
                eng,
                "SELECT i.relname, obj_description(i.oid, 'pg_class')
                 FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
                 WHERE ix.indrelid = 'a1_t'::regclass
                 ORDER BY i.relname"
            ),
            vec![
                vec![Value::text("a1_pk2"), Value::Null],
                vec![Value::text("a1_uq2"), Value::text("uq_idx_desc")],
            ]
        );
    };
    assert_a1_catalog(&engine);

    // Stale pre-rename names rejected by COMMENT ON and DROP CONSTRAINT (including old PK name).
    for (sql, want) in [
        ("COMMENT ON CONSTRAINT a1_uq ON a1_t IS 'stale'", "42704"),
        ("COMMENT ON INDEX a1_uq IS 'stale'", "42P01"),
        ("ALTER TABLE a1_t DROP CONSTRAINT a1_uq", "42704"),
        ("ALTER TABLE a1_t DROP CONSTRAINT a1_t_pkey", "42704"),
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            want,
            "{sql}"
        );
    }
    assert_a1_catalog(&engine);

    // 2. Reproducer B: DROP TYPE CASCADE & DROP COLUMN CASCADE after RENAME CONSTRAINT.
    execute_sql(&engine, "CREATE TYPE a1_enum AS ENUM ('x', 'y')").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a1_et (id INT PRIMARY KEY, e a1_enum CONSTRAINT a1_euq UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_et RENAME CONSTRAINT a1_euq TO a1_euq2",
    )
    .unwrap();
    execute_sql(&engine, "DROP TYPE a1_enum CASCADE").unwrap();

    execute_sql(
        &engine,
        "CREATE TABLE a1_dc (id INT PRIMARY KEY, v INT CONSTRAINT a1_duq UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_dc RENAME CONSTRAINT a1_duq TO a1_duq2",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE a1_dc DROP COLUMN v CASCADE").unwrap();

    // 3. Reproducer C: reuse old constraint name in CREATE INDEX (ordered & bitmap) and CREATE TABLE.
    execute_sql(
        &engine,
        "CREATE TABLE a1_reuse (id INT PRIMARY KEY, u INT CONSTRAINT a1_old UNIQUE, x INT, y INT NOT NULL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_reuse RENAME CONSTRAINT a1_old TO a1_new",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX a1_old ON a1_reuse (x)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a1_reuse2 (id INT PRIMARY KEY, b INT CONSTRAINT a1_bm_old UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_reuse2 RENAME CONSTRAINT a1_bm_old TO a1_bm_new",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX a1_bm_old ON a1_reuse USING bitmap (y)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a1_reuse3 (id INT PRIMARY KEY, z INT CONSTRAINT a1_tbl_old UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a1_reuse3 RENAME CONSTRAINT a1_tbl_old TO a1_tbl_new",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a1_reuse4 (id INT PRIMARY KEY, z INT CONSTRAINT a1_tbl_old UNIQUE)",
    )
    .unwrap();

    // Reopen via WAL replay, then after CHECKPOINT, and verify database integrity.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert_a1_catalog(&engine);
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert_a1_catalog(&engine);
    let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
    assert!(report.is_ok(), "unexpected verify findings: {report:?}");
}

#[test]
fn unnamed_check_shift_custom_schema_unique_col_desc_zero_and_ties_offset() {
    let (vfs, engine) = open_sim(2027);

    // 1. Unnamed CHECK drop remaps comments of subsequent unnamed CHECKs, prevents hijack,
    //    rolls back cleanly on savepoint, survives WAL replay, and works with DROP COLUMN CASCADE.
    execute_sql(
        &engine,
        "CREATE TABLE ck_t (
            id INT PRIMARY KEY,
            a INT CHECK (a > 0),
            b INT CHECK (b > 0),
            m INT CONSTRAINT chk_m CHECK (m > 0),
            d INT CHECK (d > 0),
            c INT
        )",
    )
    .unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT ck_t_check_1 ON ck_t IS 'a'").unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT ck_t_check_2 ON ck_t IS 'b'").unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT chk_m ON ck_t IS 'm'").unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT ck_t_check_4 ON ck_t IS 'd'").unwrap();

    // Savepoint rollback restores all 4 check comments.
    {
        let mut txn = engine.begin();
        let sp = txn.savepoint();
        execute_sql_in_txn(&mut txn, "ALTER TABLE ck_t DROP CONSTRAINT ck_t_check_1").unwrap();
        txn.rollback_to(sp);
        txn.commit().unwrap();
    }
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'ck_t'::regclass AND c.contype = 'c'
             ORDER BY c.conname"
        ),
        vec![
            vec![Value::text("chk_m"), Value::text("m")],
            vec![Value::text("ck_t_check_1"), Value::text("a")],
            vec![Value::text("ck_t_check_2"), Value::text("b")],
            vec![Value::text("ck_t_check_4"), Value::text("d")],
        ]
    );

    execute_sql(&engine, "ALTER TABLE ck_t DROP CONSTRAINT ck_t_check_1").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'ck_t'::regclass AND c.contype = 'c'
             ORDER BY c.conname"
        ),
        vec![
            vec![Value::text("chk_m"), Value::text("m")],
            vec![Value::text("ck_t_check_1"), Value::text("b")],
            vec![Value::text("ck_t_check_3"), Value::text("d")],
        ]
    );

    // Adding a new unnamed CHECK must NOT hijack the vacated slot comment.
    execute_sql(&engine, "ALTER TABLE ck_t ADD CHECK (c > 0)").unwrap();
    // Dropping named check chk_m shifts subsequent unnamed checks (d -> check_2, c -> check_3).
    execute_sql(&engine, "ALTER TABLE ck_t DROP CONSTRAINT chk_m").unwrap();
    let expected_checks = vec![
        vec![Value::text("ck_t_check_1"), Value::text("b")],
        vec![Value::text("ck_t_check_2"), Value::text("d")],
        vec![Value::text("ck_t_check_3"), Value::Null],
    ];
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'ck_t'::regclass AND c.contype = 'c'
             ORDER BY c.conname"
        ),
        expected_checks
    );

    // DROP COLUMN CASCADE with >= 2 unnamed CHECK constraints drops highest index first.
    execute_sql(
        &engine,
        "CREATE TABLE ck_casc (id INT PRIMARY KEY, a INT CHECK (a > 0) CHECK (a < 10), b INT CHECK (b > 0))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT ck_casc_check_3 ON ck_casc IS 'keep_b'",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE ck_casc DROP COLUMN a CASCADE").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'ck_casc'::regclass AND c.contype = 'c'"
        ),
        vec![vec![Value::text("ck_casc_check_1"), Value::text("keep_b")]]
    );

    // 2. RENAME COLUMN remaps unnamed FK comment.
    execute_sql(&engine, "CREATE TABLE fk_p (id INT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE fk_c (id INT PRIMARY KEY, pid INT REFERENCES fk_p(id))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT fk_c_pid_fkey ON fk_c IS 'unnamed_fk_doc'",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE fk_c RENAME COLUMN pid TO pid2").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'fk_c'::regclass AND c.contype = 'f'"
        ),
        vec![vec![
            Value::text("fk_c_pid2_fkey"),
            Value::text("unnamed_fk_doc"),
        ]]
    );

    // 3. Custom-schema default UNIQUE + PK lifecycle.
    execute_sql(&engine, "CREATE SCHEMA a2_sch").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a2_sch.t (id INT PRIMARY KEY, u INT UNIQUE, a INT, b INT, UNIQUE (a, b))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT t_u_key ON a2_sch.t IS 'sch_uq_desc'",
    )
    .unwrap();
    assert_eq!(
        execute_sql(
            &engine,
            "COMMENT ON CONSTRAINT \"a2_sch.t_u_key\" ON a2_sch.t IS 'sch_uq_v2'",
        )
        .unwrap_err()
        .sqlstate(),
        "42704"
    );
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT t_u_key ON a2_sch.t IS 'sch_uq_v2'",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT t_a_b_key ON a2_sch.t IS 'comp_uq'",
    )
    .unwrap();
    execute_sql(&engine, "COMMENT ON INDEX a2_sch.t_u_key IS 'sch_idx_doc'").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM pg_description d
             JOIN pg_constraint c ON d.objoid = c.oid AND d.classoid = 2606
             WHERE c.conrelid = 'a2_sch.t'::regclass AND c.contype = 'u'"
        ),
        vec![vec![Value::Int64(2)]]
    );
    execute_sql(&engine, "TRUNCATE a2_sch.t").unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a2_sch.t RENAME CONSTRAINT t_u_key TO u_ren",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c WHERE c.conrelid = 'a2_sch.t'::regclass AND c.conname = 'u_ren'"
        ),
        vec![vec![Value::text("sch_uq_v2")]]
    );
    execute_sql(&engine, "ALTER TABLE a2_sch.t DROP CONSTRAINT t_a_b_key").unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE a2_sch.t ADD CONSTRAINT t_a_b_key UNIQUE (a, b)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c WHERE c.conrelid = 'a2_sch.t'::regclass AND c.conname = 't_a_b_key'"
        ),
        vec![vec![Value::Null]]
    );
    execute_sql(
        &engine,
        "ALTER TABLE a2_sch.t RENAME CONSTRAINT t_pkey TO pk_ren",
    )
    .unwrap();
    assert_eq!(
        execute_sql(&engine, "ALTER TABLE a2_sch.t DROP CONSTRAINT t_pkey")
            .unwrap_err()
            .sqlstate(),
        "42704"
    );

    // 4. col_description(oid, 0) parity + edge COMMENT ON SQLSTATEs.
    execute_sql(&engine, "CREATE TABLE cd_t (id INT PRIMARY KEY, v INT)").unwrap();
    execute_sql(&engine, "CREATE VIEW cd_v AS SELECT id, v FROM cd_t").unwrap();
    execute_sql(&engine, "CREATE INDEX cd_ix ON cd_t (v)").unwrap();
    execute_sql(&engine, "CREATE SEQUENCE cd_sq").unwrap();
    execute_sql(&engine, "COMMENT ON TABLE cd_t IS 'tbl_doc'").unwrap();
    execute_sql(&engine, "COMMENT ON VIEW cd_v IS 'view_doc'").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX cd_ix IS 'idx_doc'").unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT cd_t_pkey ON cd_t IS 'pk_doc'",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT col_description('cd_t'::regclass, 0),
                    col_description('cd_v'::regclass, 0),
                    col_description('cd_ix'::regclass, 0),
                    col_description('cd_t'::regclass, -1),
                    col_description('cd_t'::regclass, 99),
                    col_description((SELECT oid FROM pg_constraint WHERE conrelid = 'cd_t'::regclass AND contype = 'p'), 0)"
        ),
        vec![vec![
            Value::text("tbl_doc"),
            Value::text("view_doc"),
            Value::text("idx_doc"),
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
    for (sql, want) in [
        ("COMMENT ON COLUMN cd_sq.v IS 'bad'", "42703"),
        ("COMMENT ON COLUMN cd_sq.last_value IS 'bad'", "42809"),
        ("COMMENT ON COLUMN cd_ix.no_such IS 'bad'", "42703"),
        ("COMMENT ON COLUMN cd_ix.v IS 'bad'", "42809"),
        ("COMMENT ON CONSTRAINT c ON cd_sq IS 'bad'", "42704"),
        ("COMMENT ON CONSTRAINT c ON cd_ix IS 'bad'", "42809"),
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            want,
            "{sql}"
        );
    }

    // 5. Parenthesized ORDER BY + OFFSET / WITH TIES / SKIP LOCKED clause merging.
    execute_sql(&engine, "CREATE TABLE u1 (id INT PRIMARY KEY, score INT)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO u1 VALUES (1, 10), (2, 20), (3, 20), (4, 30), (5, NULL)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "(SELECT id, score FROM u1 ORDER BY score ASC OFFSET 1) FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![
            vec![Value::Int32(2), Value::Int32(20)],
            vec![Value::Int32(3), Value::Int32(20)],
        ]
    );
    // Tie on the first row proves OFFSET 1 runs BEFORE FETCH FIRST 1 ROW WITH TIES.
    execute_sql(&engine, "CREATE TABLE u2 (id INT PRIMARY KEY, score INT)").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO u2 VALUES (1, 10), (2, 10), (3, 20), (4, 20)",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "(SELECT id, score FROM u2 ORDER BY score ASC FETCH FIRST 1 ROW WITH TIES) OFFSET 1"
        ),
        vec![vec![Value::Int32(2), Value::Int32(10)]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "(SELECT id, score FROM u2 ORDER BY score ASC FETCH FIRST 2 ROWS WITH TIES) OFFSET 1"
        ),
        vec![
            vec![Value::Int32(2), Value::Int32(10)],
            vec![Value::Int32(3), Value::Int32(20)],
            vec![Value::Int32(4), Value::Int32(20)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "(SELECT score FROM u2 WHERE id <= 2 UNION ALL SELECT score FROM u2 WHERE id >= 3 ORDER BY score ASC OFFSET 1) FETCH FIRST 2 ROWS WITH TIES"
        ),
        vec![
            vec![Value::Int32(10)],
            vec![Value::Int32(20)],
            vec![Value::Int32(20)],
        ]
    );
    for sql in [
        "(SELECT id, score FROM u1 ORDER BY score ASC OFFSET 1) OFFSET 1 FETCH FIRST 2 ROWS WITH TIES",
        "(SELECT id, score FROM u1 ORDER BY score ASC LIMIT 3) FETCH FIRST 2 ROWS WITH TIES",
        "(SELECT id, score FROM u1 ORDER BY score ASC FETCH FIRST 2 ROWS WITH TIES) FOR UPDATE SKIP LOCKED",
        "(SELECT id, score FROM u1 ORDER BY score ASC FOR UPDATE SKIP LOCKED) FETCH FIRST 2 ROWS WITH TIES",
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            "42601",
            "{sql}"
        );
    }

    // Reopen via WAL v15 replay and confirm unnamed CHECK comments persisted.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'ck_t'::regclass AND c.contype = 'c'
             ORDER BY c.conname"
        ),
        expected_checks
    );
    let report = engine.verify(rizzdb_txn::VerifyOptions::default()).unwrap();
    assert!(report.is_ok(), "unexpected verify findings: {report:?}");
}

#[test]
fn custom_schema_index_regclass_catalog_and_mixed_case() {
    use rizzdb_query::{Statement, execute_sql_with};

    let rows_with = |engine: &Engine, sql: &str, stmt: &Arc<Statement>| match execute_sql_with(
        engine, sql, stmt,
    )
    .expect(sql)
    {
        SqlResult::Query(rs) => rs.rows().map(|r| r.to_vec()).collect::<Vec<_>>(),
        other => panic!("expected rows for {sql}, got {other:?}"),
    };

    let (_, engine) = open_sim(1041);

    // 1. Custom schema default PK/UNIQUE + explicit index.
    execute_sql(&engine, "CREATE SCHEMA a2_sch").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a2_sch.t (id INT PRIMARY KEY, u INT UNIQUE, v INT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE INDEX my_ix ON a2_sch.t (v)").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX a2_sch.t_pkey IS 'pk_i'").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX a2_sch.t_u_key IS 'uq_i'").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX a2_sch.my_ix IS 'ex_i'").unwrap();

    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description('a2_sch.t_pkey'::regclass, 'pg_class'),
                    obj_description('a2_sch.t_u_key'::regclass, 'pg_class'),
                    col_description('a2_sch.t_u_key'::regclass, 0),
                    obj_description('a2_sch.my_ix'::regclass, 'pg_class'),
                    to_regclass('\"a2_sch\".\"t_u_key\"') IS NOT NULL"
        ),
        vec![vec![
            Value::text("pk_i"),
            Value::text("uq_i"),
            Value::text("uq_i"),
            Value::text("ex_i"),
            Value::Bool(true),
        ]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT i.relname, i.oid::regclass::text, pg_get_indexdef(i.oid)
             FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
             WHERE ix.indrelid = 'a2_sch.t'::regclass
             ORDER BY 1"
        ),
        vec![
            vec![
                Value::text("my_ix"),
                Value::text("a2_sch.my_ix"),
                Value::text("CREATE INDEX my_ix ON a2_sch.t USING btree (v)"),
            ],
            vec![
                Value::text("t_pkey"),
                Value::text("a2_sch.t_pkey"),
                Value::text("CREATE UNIQUE INDEX t_pkey ON a2_sch.t USING btree (id)"),
            ],
            vec![
                Value::text("t_u_key"),
                Value::text("a2_sch.t_u_key"),
                Value::text("CREATE UNIQUE INDEX t_u_key ON a2_sch.t USING btree (u)"),
            ],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT indexname FROM pg_indexes WHERE schemaname = 'a2_sch' ORDER BY 1"
        ),
        vec![
            vec![Value::text("my_ix")],
            vec![Value::text("t_pkey")],
            vec![Value::text("t_u_key")],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT conname FROM pg_constraint WHERE conrelid = 'a2_sch.t'::regclass ORDER BY 1"
        ),
        vec![vec![Value::text("t_pkey")], vec![Value::text("t_u_key")]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT constraint_name FROM information_schema.table_constraints
             WHERE table_schema = 'a2_sch' AND table_name = 't'
             ORDER BY 1"
        ),
        vec![vec![Value::text("t_pkey")], vec![Value::text("t_u_key")]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT constraint_name FROM information_schema.key_column_usage
             WHERE table_schema = 'a2_sch' AND table_name = 't'
             ORDER BY 1"
        ),
        vec![vec![Value::text("t_pkey")], vec![Value::text("t_u_key")]]
    );

    // 2. search_path resolution and regclassout formatting.
    let sp_a2 =
        Arc::new(Statement::new().with_search_path(vec!["a2_sch".to_owned(), "public".to_owned()]));
    assert_eq!(
        rows_with(
            &engine,
            "SELECT obj_description('t_u_key'::regclass, 'pg_class'),
                    col_description('t_pkey'::regclass, 0)",
            &sp_a2,
        ),
        vec![vec![Value::text("uq_i"), Value::text("pk_i")]]
    );
    assert_eq!(
        rows_with(
            &engine,
            "SELECT i.oid::regclass::text
             FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
             WHERE ix.indrelid = 'a2_sch.t'::regclass
             ORDER BY 1",
            &sp_a2,
        ),
        vec![
            vec![Value::text("my_ix")],
            vec![Value::text("t_pkey")],
            vec![Value::text("t_u_key")],
        ]
    );

    // 3. Post-RENAME TABLE preserves index names and comments.
    execute_sql(&engine, "ALTER TABLE a2_sch.t RENAME TO t2").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description('a2_sch.t_pkey'::regclass, 'pg_class'),
                    obj_description('a2_sch.t_u_key'::regclass, 'pg_class'),
                    pg_get_indexdef('a2_sch.t_pkey'::regclass)"
        ),
        vec![vec![
            Value::text("pk_i"),
            Value::text("uq_i"),
            Value::text("CREATE UNIQUE INDEX t_pkey ON a2_sch.t2 USING btree (id)"),
        ]]
    );

    // 4. Post-RENAME CONSTRAINT updates index relname/regclass and retires old name.
    execute_sql(
        &engine,
        "ALTER TABLE a2_sch.t2 RENAME CONSTRAINT t_u_key TO u_ren",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT i.relname, i.oid::regclass::text, obj_description('a2_sch.u_ren'::regclass, 'pg_class')
             FROM pg_class i WHERE i.oid = 'a2_sch.u_ren'::regclass"
        ),
        vec![vec![
            Value::text("u_ren"),
            Value::text("a2_sch.u_ren"),
            Value::text("uq_i"),
        ]]
    );
    assert_eq!(
        execute_sql(&engine, "SELECT 'a2_sch.t_u_key'::regclass")
            .unwrap_err()
            .sqlstate(),
        "42P01"
    );

    // 5. Colliding bare index names across two custom schemas + pg_table_is_visible shadowing.
    execute_sql(&engine, "CREATE SCHEMA s1").unwrap();
    execute_sql(&engine, "CREATE SCHEMA s2").unwrap();
    execute_sql(&engine, "CREATE TABLE s1.t (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "CREATE TABLE s2.t (id INT PRIMARY KEY)").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX s1.t_pkey IS 's1_pk'").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX s2.t_pkey IS 's2_pk'").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description('s1.t_pkey'::regclass, 'pg_class'),
                    obj_description('s2.t_pkey'::regclass, 'pg_class')"
        ),
        vec![vec![Value::text("s1_pk"), Value::text("s2_pk")]]
    );
    let sp_s12 = Arc::new(Statement::new().with_search_path(vec![
        "s1".to_owned(),
        "s2".to_owned(),
        "public".to_owned(),
    ]));
    assert_eq!(
        rows_with(
            &engine,
            "SELECT obj_description('t_pkey'::regclass, 'pg_class'),
                    pg_table_is_visible('s1.t_pkey'::regclass),
                    pg_table_is_visible('s2.t_pkey'::regclass),
                    ('s1.t_pkey'::regclass)::regclass::text,
                    ('s2.t_pkey'::regclass)::regclass::text",
            &sp_s12,
        ),
        vec![vec![
            Value::text("s1_pk"),
            Value::Bool(true),
            Value::Bool(false),
            Value::text("t_pkey"),
            Value::text("s2.t_pkey"),
        ]]
    );

    // 6. Mixed-case quoted schema/table/index names.
    execute_sql(&engine, r#"CREATE SCHEMA "MySch""#).unwrap();
    execute_sql(
        &engine,
        r#"CREATE TABLE "MySch"."MyTbl" (id INT PRIMARY KEY, u INT UNIQUE, v INT)"#,
    )
    .unwrap();
    execute_sql(&engine, r#"CREATE INDEX "MyIx" ON "MySch"."MyTbl" (v)"#).unwrap();
    execute_sql(
        &engine,
        r#"COMMENT ON INDEX "MySch"."MyTbl_pkey" IS 'mc_pk'"#,
    )
    .unwrap();
    execute_sql(&engine, r#"COMMENT ON INDEX "MySch"."MyIx" IS 'mc_ix'"#).unwrap();
    for sql in [
        "COMMENT ON INDEX mysch.mytbl_pkey IS 'bad'",
        "COMMENT ON INDEX mysch.myix IS 'bad'",
        "SELECT 'mysch.mytbl_pkey'::regclass",
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            "42P01",
            "{sql}"
        );
    }
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT obj_description('"MySch"."MyTbl_pkey"'::regclass, 'pg_class'),
                      to_regclass('"MySch"."MyTbl_u_key"') IS NOT NULL,
                      to_regclass('mysch.mytbl_pkey') IS NULL"#
        ),
        vec![vec![
            Value::text("mc_pk"),
            Value::Bool(true),
            Value::Bool(true),
        ]]
    );
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT i.relname, i.oid::regclass::text, pg_get_indexdef(i.oid)
               FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
               WHERE ix.indrelid = '"MySch"."MyTbl"'::regclass
               ORDER BY 1"#
        ),
        vec![
            vec![
                Value::text("MyIx"),
                Value::text(r#""MySch"."MyIx""#),
                Value::text(r#"CREATE INDEX "MyIx" ON "MySch"."MyTbl" USING btree (v)"#),
            ],
            vec![
                Value::text("MyTbl_pkey"),
                Value::text(r#""MySch"."MyTbl_pkey""#),
                Value::text(
                    r#"CREATE UNIQUE INDEX "MyTbl_pkey" ON "MySch"."MyTbl" USING btree (id)"#
                ),
            ],
            vec![
                Value::text("MyTbl_u_key"),
                Value::text(r#""MySch"."MyTbl_u_key""#),
                Value::text(
                    r#"CREATE UNIQUE INDEX "MyTbl_u_key" ON "MySch"."MyTbl" USING btree (u)"#
                ),
            ],
        ]
    );
}

#[test]
fn quoted_mixed_case_constraints_and_comments_exact_case() {
    let (_, engine) = open_sim(1042);

    // 1. Unquoted names must NOT match quoted mixed-case constraints, indexes, or columns.
    execute_sql(&engine, "CREATE TABLE mc_p (id INT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        r#"CREATE TABLE mc_t (
            id INT PRIMARY KEY,
            u1 INT CONSTRAINT "MyUq" UNIQUE,
            u2 INT CONSTRAINT "MyUq2" UNIQUE,
            a INT CONSTRAINT "MyCk" CHECK (a > 0),
            pid INT CONSTRAINT "MyFk" REFERENCES mc_p(id),
            "MyCol" INT
        )"#,
    )
    .unwrap();
    execute_sql(&engine, r#"COMMENT ON CONSTRAINT "MyUq" ON mc_t IS 'uq1'"#).unwrap();
    execute_sql(&engine, r#"COMMENT ON CONSTRAINT "MyCk" ON mc_t IS 'ck1'"#).unwrap();
    execute_sql(&engine, r#"COMMENT ON CONSTRAINT "MyFk" ON mc_t IS 'fk1'"#).unwrap();
    execute_sql(&engine, r#"COMMENT ON INDEX "MyUq" IS 'ix1'"#).unwrap();
    execute_sql(&engine, r#"COMMENT ON COLUMN mc_t."MyCol" IS 'col1'"#).unwrap();

    for (sql, want) in [
        ("ALTER TABLE mc_t DROP CONSTRAINT myuq", "42704"),
        ("ALTER TABLE mc_t DROP CONSTRAINT myck", "42704"),
        ("ALTER TABLE mc_t DROP CONSTRAINT myfk", "42704"),
        (
            "ALTER TABLE mc_t RENAME CONSTRAINT myuq2 TO bad_ren",
            "42704",
        ),
        (
            "ALTER TABLE mc_t RENAME CONSTRAINT myck TO bad_ren",
            "42704",
        ),
        (
            "ALTER TABLE mc_t RENAME CONSTRAINT myfk TO bad_ren",
            "42704",
        ),
        ("ALTER TABLE mc_t VALIDATE CONSTRAINT myuq", "42704"),
        ("ALTER TABLE mc_t VALIDATE CONSTRAINT myck", "42704"),
        ("ALTER TABLE mc_t VALIDATE CONSTRAINT myfk", "42704"),
        ("COMMENT ON CONSTRAINT myuq ON mc_t IS 'bad'", "42704"),
        ("COMMENT ON CONSTRAINT myck ON mc_t IS 'bad'", "42704"),
        ("COMMENT ON CONSTRAINT myfk ON mc_t IS 'bad'", "42704"),
        ("COMMENT ON INDEX myuq IS 'bad'", "42P01"),
        ("COMMENT ON COLUMN mc_t.mycol IS 'bad'", "42703"),
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            want,
            "{sql}"
        );
    }

    // 2. Coexisting case-distinct constraints, indexes, and columns on the same table.
    execute_sql(&engine, "ALTER TABLE mc_t ADD COLUMN u3 INT").unwrap();
    execute_sql(&engine, "ALTER TABLE mc_t ADD CONSTRAINT myuq UNIQUE (u3)").unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE mc_t ADD CONSTRAINT myck CHECK (a < 100)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE mc_t ADD CONSTRAINT myfk FOREIGN KEY (pid) REFERENCES mc_p(id)",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE mc_t ADD COLUMN mycol INT").unwrap();

    execute_sql(&engine, "COMMENT ON CONSTRAINT myuq ON mc_t IS 'uq_lo'").unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT myck ON mc_t IS 'ck_lo'").unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT myfk ON mc_t IS 'fk_lo'").unwrap();
    execute_sql(&engine, "COMMENT ON INDEX myuq IS 'ix_lo'").unwrap();
    execute_sql(&engine, "COMMENT ON COLUMN mc_t.mycol IS 'col_lo'").unwrap();

    // Both TRUNCATE and table-rewriting ALTER COLUMN TYPE preserve all distinct comments.
    execute_sql(&engine, "TRUNCATE mc_t").unwrap();
    execute_sql(&engine, "ALTER TABLE mc_t ALTER COLUMN a TYPE BIGINT").unwrap();

    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'mc_t'::regclass AND c.conname IN ('MyUq', 'myuq', 'MyCk', 'myck', 'MyFk', 'myfk')
             ORDER BY c.conname"
        ),
        vec![
            vec![Value::text("MyCk"), Value::text("ck1")],
            vec![Value::text("MyFk"), Value::text("fk1")],
            vec![Value::text("MyUq"), Value::text("uq1")],
            vec![Value::text("myck"), Value::text("ck_lo")],
            vec![Value::text("myfk"), Value::text("fk_lo")],
            vec![Value::text("myuq"), Value::text("uq_lo")],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT obj_description('"MyUq"'::regclass, 'pg_class'),
                      obj_description('myuq'::regclass, 'pg_class'),
                      col_description('mc_t'::regclass, (SELECT attnum FROM pg_attribute WHERE attrelid = 'mc_t'::regclass AND attname = 'MyCol')),
                      col_description('mc_t'::regclass, (SELECT attnum FROM pg_attribute WHERE attrelid = 'mc_t'::regclass AND attname = 'mycol'))"#
        ),
        vec![vec![
            Value::text("ix1"),
            Value::text("ix_lo"),
            Value::text("col1"),
            Value::text("col_lo"),
        ]]
    );

    // Dropping lowercase drops ONLY lowercase; mixed-case constraints + comments survive.
    execute_sql(&engine, "ALTER TABLE mc_t DROP CONSTRAINT myuq").unwrap();
    execute_sql(&engine, "ALTER TABLE mc_t DROP CONSTRAINT myck").unwrap();
    execute_sql(&engine, "ALTER TABLE mc_t DROP CONSTRAINT myfk").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'mc_t'::regclass AND c.conname IN ('MyUq', 'myuq', 'MyCk', 'myck', 'MyFk', 'myfk')
             ORDER BY c.conname"
        ),
        vec![
            vec![Value::text("MyCk"), Value::text("ck1")],
            vec![Value::text("MyFk"), Value::text("fk1")],
            vec![Value::text("MyUq"), Value::text("uq1")],
        ]
    );

    // Rename mixed-case to lowercase carries original mixed-case comments.
    execute_sql(
        &engine,
        r#"ALTER TABLE mc_t RENAME CONSTRAINT "MyUq" TO myuq"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"ALTER TABLE mc_t RENAME CONSTRAINT "MyCk" TO myck"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"ALTER TABLE mc_t RENAME CONSTRAINT "MyFk" TO myfk"#,
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c
             WHERE c.conrelid = 'mc_t'::regclass AND c.conname IN ('myuq', 'myck', 'myfk')
             ORDER BY c.conname"
        ),
        vec![
            vec![Value::text("myck"), Value::text("ck1")],
            vec![Value::text("myfk"), Value::text("fk1")],
            vec![Value::text("myuq"), Value::text("uq1")],
        ]
    );

    // 3. Case-only column & table renames remap unnamed FK and CHECK comments.
    execute_sql(
        &engine,
        "CREATE TABLE cr_t (id INT PRIMARY KEY, pid INT REFERENCES mc_p(id), v INT CHECK (v > 0))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT cr_t_pid_fkey ON cr_t IS 'fk_u'",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT cr_t_check_1 ON cr_t IS 'ck_u'",
    )
    .unwrap();
    execute_sql(&engine, r#"ALTER TABLE cr_t RENAME COLUMN pid TO "Pid""#).unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c WHERE c.conrelid = 'cr_t'::regclass AND c.contype = 'f'"
        ),
        vec![vec![Value::text("cr_t_Pid_fkey"), Value::text("fk_u")]]
    );
    execute_sql(&engine, r#"ALTER TABLE cr_t RENAME TO "Cr_T""#).unwrap();
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT c.conname, obj_description(c.oid, 'pg_constraint')
               FROM pg_constraint c WHERE c.conrelid = '"Cr_T"'::regclass AND c.contype = 'c'"#
        ),
        vec![vec![Value::text("Cr_T_check_1"), Value::text("ck_u")]]
    );

    // 4. Custom-schema mixed-case default UNIQUE constraint exact matching + lifecycle.
    execute_sql(&engine, "CREATE SCHEMA mc_sch").unwrap();
    execute_sql(
        &engine,
        r#"CREATE TABLE mc_sch.mc_s (id INT PRIMARY KEY, "U2" INT UNIQUE)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"COMMENT ON CONSTRAINT "mc_s_U2_key" ON mc_sch.mc_s IS 'v1'"#,
    )
    .unwrap();
    assert_eq!(
        execute_sql(
            &engine,
            r#"COMMENT ON CONSTRAINT "mc_sch.mc_s_U2_key" ON mc_sch.mc_s IS 'v2'"#,
        )
        .unwrap_err()
        .sqlstate(),
        "42704"
    );
    execute_sql(
        &engine,
        r#"COMMENT ON CONSTRAINT "mc_s_U2_key" ON mc_sch.mc_s IS 'v2'"#,
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*), MIN(d.description) FROM pg_description d
             JOIN pg_constraint c ON d.objoid = c.oid AND d.classoid = 2606
             WHERE c.conrelid = 'mc_sch.mc_s'::regclass AND c.contype = 'u'"
        ),
        vec![vec![Value::Int64(1), Value::text("v2")]]
    );
    for sql in [
        "COMMENT ON CONSTRAINT mc_s_u2_key ON mc_sch.mc_s IS 'bad'",
        "ALTER TABLE mc_sch.mc_s DROP CONSTRAINT mc_s_u2_key",
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            "42704",
            "{sql}"
        );
    }
    execute_sql(
        &engine,
        r#"ALTER TABLE mc_sch.mc_s RENAME CONSTRAINT "mc_s_U2_key" TO "U2Ren""#,
    )
    .unwrap();
    execute_sql(&engine, "TRUNCATE mc_sch.mc_s").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c WHERE c.conrelid = 'mc_sch.mc_s'::regclass AND c.contype = 'u'"
        ),
        vec![vec![Value::text("U2Ren"), Value::text("v2")]]
    );
    execute_sql(
        &engine,
        r#"ALTER TABLE mc_sch.mc_s DROP CONSTRAINT "U2Ren""#,
    )
    .unwrap();

    // 5. Dropping quoted PK "MyPk" clears its comment while lowercase UNIQUE mypk survives.
    execute_sql(
        &engine,
        "CREATE TABLE pk_case (id INT NOT NULL, u INT CONSTRAINT mypk UNIQUE)",
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"ALTER TABLE pk_case ADD CONSTRAINT "MyPk" PRIMARY KEY (id)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"COMMENT ON CONSTRAINT "MyPk" ON pk_case IS 'pk_doc'"#,
    )
    .unwrap();
    execute_sql(&engine, "COMMENT ON CONSTRAINT mypk ON pk_case IS 'uq_doc'").unwrap();
    execute_sql(&engine, r#"ALTER TABLE pk_case DROP CONSTRAINT "MyPk""#).unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT c.conname, obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c WHERE c.conrelid = 'pk_case'::regclass"
        ),
        vec![vec![Value::text("mypk"), Value::text("uq_doc")]]
    );
    // Re-adding "MyPk" must NOT resurrect stale comment.
    execute_sql(
        &engine,
        r#"ALTER TABLE pk_case ADD CONSTRAINT "MyPk" PRIMARY KEY (id)"#,
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT obj_description(c.oid, 'pg_constraint')
             FROM pg_constraint c WHERE c.conrelid = 'pk_case'::regclass AND c.contype = 'p'"
        ),
        vec![vec![Value::Null]]
    );
}

#[test]
fn catalog_description_and_oid_funcs_input_validation() {
    let (_, engine) = open_sim(1043);
    execute_sql(&engine, "CREATE TABLE cd_t (id INT PRIMARY KEY, v INT)").unwrap();
    execute_sql(&engine, "CREATE INDEX cd_ix ON cd_t (v)").unwrap();
    execute_sql(&engine, "COMMENT ON TABLE cd_t IS 'tbl_doc'").unwrap();
    execute_sql(&engine, "COMMENT ON COLUMN cd_t.id IS 'id_doc'").unwrap();

    let Value::Int64(oid) = query_rows(&engine, "SELECT 'cd_t'::regclass")[0][0] else {
        panic!("expected i64 oid");
    };

    // Valid trimmed, signed, and radix text inputs + NULL propagation.
    assert_eq!(
        query_rows(
            &engine,
            &format!(
                "SELECT obj_description('  {oid}  ', 'pg_class'),
                        obj_description('  {oid}  '),
                        obj_description('  0  ', 'pg_class'),
                        obj_description('-1', 'pg_class'),
                        col_description('  {oid}  ', '  0  '),
                        col_description('cd_t'::regclass, '  1  '),
                        col_description('cd_t'::regclass, '+1'),
                        col_description('cd_t'::regclass, '0x1'),
                        col_description('cd_t'::regclass, '-1'),
                        col_description('cd_t'::regclass, '2147483647'),
                        obj_description(NULL, 'pg_class'),
                        obj_description('cd_t'::regclass, NULL),
                        col_description(NULL, 1),
                        col_description('cd_t'::regclass, NULL)"
            )
        ),
        vec![vec![
            Value::text("tbl_doc"),
            Value::text("tbl_doc"),
            Value::Null,
            Value::Null,
            Value::text("tbl_doc"),
            Value::text("id_doc"),
            Value::text("id_doc"),
            Value::text("id_doc"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );

    // Invalid syntax (22P02), integer overflow (22003), and wrong-type arguments (42883).
    for (sql, want) in [
        ("SELECT col_description('cd_t'::regclass, 'abc')", "22P02"),
        ("SELECT col_description('cd_t'::regclass, '')", "22P02"),
        ("SELECT col_description('cd_t'::regclass, '   ')", "22P02"),
        ("SELECT col_description('abc', 1)", "22P02"),
        ("SELECT col_description(NULL, 'abc')", "22P02"),
        ("SELECT col_description('abc', NULL)", "22P02"),
        ("SELECT obj_description('abc', 'pg_class')", "22P02"),
        ("SELECT obj_description('', 'pg_class')", "22P02"),
        ("SELECT obj_description('abc')", "22P02"),
        ("SELECT obj_description('abc', NULL)", "22P02"),
        ("SELECT pg_get_constraintdef('abc')", "22P02"),
        ("SELECT pg_get_indexdef('abc')", "22P02"),
        (
            "SELECT pg_get_indexdef('cd_ix'::regclass, 'abc', true)",
            "22P02",
        ),
        ("SELECT pg_table_is_visible('abc')", "22P02"),
        (
            "SELECT obj_description('99999999999999999999', 'pg_class')",
            "22003",
        ),
        ("SELECT obj_description('99999999999999999999')", "22003"),
        ("SELECT col_description('99999999999999999999', 1)", "22003"),
        (
            "SELECT col_description('cd_t'::regclass, '2147483648')",
            "22003",
        ),
        (
            "SELECT col_description('cd_t'::regclass, '-2147483649')",
            "22003",
        ),
        (
            "SELECT col_description('cd_t'::regclass, '99999999999999999999')",
            "22003",
        ),
        ("SELECT obj_description(true, 'pg_class')", "42883"),
        ("SELECT obj_description(1.5, 'pg_class')", "42883"),
        ("SELECT obj_description('cd_t'::regclass, 123)", "42883"),
        ("SELECT col_description('cd_t'::regclass, true)", "42883"),
        ("SELECT col_description('cd_t'::regclass, 1.5)", "42883"),
    ] {
        assert_eq!(
            execute_sql(&engine, sql).unwrap_err().sqlstate(),
            want,
            "{sql}"
        );
    }
}

#[test]
fn reflection_and_pgx_compat_fixes() {
    let (_vfs, engine) = open_sim(1099);

    // 1. default_table_access_method GUC (current_setting + pg_settings).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT current_setting('default_table_access_method')"
        ),
        vec![vec![Value::text("heap")]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT setting FROM pg_settings WHERE name = 'default_table_access_method'"
        ),
        vec![vec![Value::text("heap")]]
    );

    // 2. Named PRIMARY KEY + COMMENT ON CONSTRAINT + PK-superset UNIQUE constraint.
    execute_sql(
        &engine,
        "CREATE TABLE email_addresses (
            id INT,
            user_id INT,
            CONSTRAINT email_ad_pk PRIMARY KEY (id),
            CONSTRAINT zz_superset_uq UNIQUE (user_id, id)
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "COMMENT ON CONSTRAINT email_ad_pk ON email_addresses IS 'ea pk comment'",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT conname, obj_description(oid, 'pg_constraint')
             FROM pg_constraint
             WHERE contype = 'p'"
        ),
        vec![vec![
            Value::text("email_ad_pk"),
            Value::text("ea pk comment")
        ]]
    );

    // 3. pg_get_viewdef(oid[, pretty]).
    execute_sql(
        &engine,
        "CREATE VIEW active_emails AS SELECT id, user_id FROM email_addresses",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT pg_get_viewdef(oid), pg_get_viewdef(oid, true)
             FROM pg_class
             WHERE relname = 'active_emails'"
        ),
        vec![vec![
            Value::text("SELECT id, user_id FROM \"public\".\"email_addresses\""),
            Value::text("SELECT id, user_id FROM \"public\".\"email_addresses\""),
        ]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT pg_get_viewdef(NULL)"),
        vec![vec![Value::Null]]
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT pg_get_viewdef('active_emails'::regclass, NULL::bool),
                    pg_get_viewdef('active_emails'::regclass, NULL::int),
                    pg_get_viewdef('active_emails'::regclass, 40)"
        ),
        vec![vec![
            Value::Null,
            Value::Null,
            Value::text("SELECT id, user_id FROM \"public\".\"email_addresses\""),
        ]]
    );
    assert_eq!(
        execute_sql(
            &engine,
            "SELECT pg_get_viewdef('active_emails'::regclass, 'notabool')"
        )
        .unwrap_err()
        .sqlstate(),
        "42883"
    );

    // 4. Schema-scoped index names + DROP INDEX [IF EXISTS] [schema.]name & search_path isolation.
    execute_sql(&engine, "CREATE SCHEMA s1").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE s1.email_addresses (id INT PRIMARY KEY, user_id INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX shared_idx ON email_addresses (user_id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX shared_idx ON s1.email_addresses (user_id)",
    )
    .unwrap();
    execute_sql(&engine, "DROP INDEX s1.shared_idx").unwrap();
    execute_sql(&engine, "DROP INDEX IF EXISTS s1.shared_idx").unwrap();
    assert_eq!(
        execute_sql(&engine, "DROP INDEX s1.shared_idx")
            .unwrap_err()
            .sqlstate(),
        "42704"
    );
    // With search_path excluding public, DROP INDEX must NOT silently drop public.shared_idx.
    use rizzdb_query::{Statement, execute_sql_with};
    let sp_s1 = Arc::new(Statement::new().with_search_path(vec!["s1".to_owned()]));
    let sp_empty = Arc::new(Statement::new().with_search_path(Vec::new()));
    assert_eq!(
        execute_sql_with(&engine, "DROP INDEX shared_idx", &sp_s1)
            .unwrap_err()
            .sqlstate(),
        "42704"
    );
    execute_sql_with(&engine, "DROP INDEX IF EXISTS shared_idx", &sp_s1).unwrap();
    execute_sql_with(&engine, "DROP INDEX IF EXISTS shared_idx", &sp_empty).unwrap();
    // Public schema's shared_idx must still exist and now drop cleanly.
    execute_sql(&engine, "DROP INDEX shared_idx").unwrap();

    // 5. ::regtype and to_regtype with built-ins, quoted/uppercase pg_catalog, typmods,
    // numeric OIDs, live ENUMs, `_`-prefixed ENUMs, and shadowed display.
    execute_sql(&engine, "CREATE TYPE job_status AS ENUM ('queued', 'done')").unwrap();
    let base_oid = query_rows(&engine, "SELECT 'job_status'::regtype::bigint")[0][0].clone();
    let arr_oid = query_rows(&engine, "SELECT '_job_status'::regtype::bigint")[0][0].clone();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT oid FROM pg_type WHERE typname = 'job_status'"
        )[0][0],
        base_oid
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT oid FROM pg_type WHERE typname = '_job_status'"
        )[0][0],
        arr_oid
    );
    assert_eq!(
        query_rows(&engine, "SELECT to_regtype('job_status')")[0][0],
        base_oid
    );
    assert_eq!(
        query_rows(&engine, "SELECT 'job_status[]'::regtype::bigint")[0][0],
        arr_oid
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT '\"pg_catalog\".\"int4\"'::regtype::bigint,
                    'PG_CATALOG.int4'::regtype::bigint,
                    to_regtype('23'),
                    'varchar(10)'::regtype::bigint,
                    'numeric(10, 2)[]'::regtype::bigint,
                    to_regtype('varchar(10)')"
        ),
        vec![vec![
            Value::Int64(23),
            Value::Int64(23),
            Value::Int64(23),
            Value::Int64(1043),
            Value::Int64(1231),
            Value::Int64(1043),
        ]]
    );
    // Exact `_`-prefixed enum name takes precedence over array-name `_` prefix lookup.
    execute_sql(&engine, "CREATE TYPE _job_status AS ENUM ('raw')").unwrap();
    let raw_enum_oid = query_rows(
        &engine,
        "SELECT oid FROM pg_type WHERE typname = '_job_status' AND typtype = 'e'",
    )[0][0]
        .clone();
    assert_eq!(
        query_rows(&engine, "SELECT '_job_status'::regtype::bigint")[0][0],
        raw_enum_oid
    );
    // Shadowed enum display: later search_path schema must be schema-qualified.
    execute_sql(
        &engine,
        "CREATE TYPE s1.job_status AS ENUM ('s1_a', 's1_b')",
    )
    .unwrap();
    let sp_s1_pub =
        Arc::new(Statement::new().with_search_path(vec!["s1".to_owned(), "public".to_owned()]));
    let shadowed_rows = match execute_sql_with(
        &engine,
        "SELECT n.nspname, t.oid::regtype::text, t.typarray::regtype::text
         FROM pg_type t
         JOIN pg_namespace n ON n.oid = t.typnamespace
         WHERE t.typname = 'job_status'
         ORDER BY n.nspname",
        &sp_s1_pub,
    )
    .unwrap()
    {
        SqlResult::Query(rs) => rs.rows().map(|r| r.to_vec()).collect::<Vec<_>>(),
        other => panic!("expected query rows, got {other:?}"),
    };
    assert_eq!(
        shadowed_rows,
        vec![
            vec![
                Value::text("public"),
                Value::text("public.job_status"),
                Value::text("public.job_status[]"),
            ],
            vec![
                Value::text("s1"),
                Value::text("job_status"),
                Value::text("job_status[]"),
            ],
        ]
    );
    assert_eq!(
        execute_sql(&engine, "SELECT 'no_such_type'::regtype")
            .unwrap_err()
            .sqlstate(),
        "42704"
    );
}

#[test]
fn drop_cascade_and_drop_object_comment_hygiene_survives_checkpoint_and_reopen() {
    let vfs = Arc::new(SimVfs::new(4109));
    {
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(&engine, "CREATE TYPE hyg_status AS ENUM ('a', 'b')").unwrap();
        execute_sql(&engine, "COMMENT ON TYPE hyg_status IS 'enum_doc'").unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE hyg_parent (id INT PRIMARY KEY, v INT, CONSTRAINT hyg_chk CHECK (v >= 0))",
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX hyg_p_idx ON hyg_parent (v)").unwrap();
        execute_sql(&engine, "COMMENT ON TABLE hyg_parent IS 'parent_tbl_doc'").unwrap();
        execute_sql(
            &engine,
            "COMMENT ON COLUMN hyg_parent.v IS 'parent_col_doc'",
        )
        .unwrap();
        execute_sql(&engine, "COMMENT ON INDEX hyg_p_idx IS 'parent_idx_doc'").unwrap();
        execute_sql(
            &engine,
            "COMMENT ON CONSTRAINT hyg_chk ON hyg_parent IS 'parent_chk_doc'",
        )
        .unwrap();

        // Child table with TWO foreign keys referencing hyg_parent (one named, one unnamed),
        // plus an extra column with a comment.
        execute_sql(
            &engine,
            "CREATE TABLE hyg_child (
                id INT PRIMARY KEY,
                p1 INT CONSTRAINT fk_named_1 REFERENCES hyg_parent(id),
                p2 INT REFERENCES hyg_parent(id),
                extra TEXT
            )",
        )
        .unwrap();
        execute_sql(
            &engine,
            "COMMENT ON CONSTRAINT fk_named_1 ON hyg_child IS 'stale_fk1'",
        )
        .unwrap();
        execute_sql(
            &engine,
            "COMMENT ON CONSTRAINT hyg_child_p2_fkey ON hyg_child IS 'stale_fk2'",
        )
        .unwrap();
        execute_sql(
            &engine,
            "COMMENT ON COLUMN hyg_child.extra IS 'stale_extra_col'",
        )
        .unwrap();

        // Drop parent CASCADE (must clear BOTH child FK comments AND all parent comments),
        // drop child column (must clear column comment), and drop enum (must clear enum comment).
        execute_sql(&engine, "DROP TABLE hyg_parent CASCADE").unwrap();
        execute_sql(&engine, "ALTER TABLE hyg_child DROP COLUMN extra").unwrap();
        execute_sql(&engine, "DROP TYPE hyg_status").unwrap();

        assert_eq!(
            query_rows(&engine, "SELECT count(*) FROM pg_description"),
            vec![vec![Value::Int64(0)]],
            "all dropped object and cascaded child FK comments must be cleared immediately"
        );
        engine.checkpoint().unwrap();
        engine.close().unwrap();
    }

    // Reopen after checkpoint and re-create same-named objects/constraints: zero comment resurrection.
    let engine = Engine::open(vfs, EngineConfig::default()).unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT count(*) FROM pg_description"),
        vec![vec![Value::Int64(0)]],
        "zero stale comments may survive checkpoint + reopen"
    );
    execute_sql(&engine, "CREATE TABLE hyg_parent (id INT PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE hyg_child ADD CONSTRAINT fk_named_1 FOREIGN KEY (p1) REFERENCES hyg_parent(id)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "ALTER TABLE hyg_child ADD FOREIGN KEY (p2) REFERENCES hyg_parent(id)",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE hyg_child ADD COLUMN extra TEXT").unwrap();
    execute_sql(&engine, "CREATE TYPE hyg_status AS ENUM ('x')").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT count(*) FROM pg_description"),
        vec![vec![Value::Int64(0)]],
        "re-created same-named FKs, columns, tables, and enums must not resurrect old comments"
    );
    engine.close().unwrap();
}
