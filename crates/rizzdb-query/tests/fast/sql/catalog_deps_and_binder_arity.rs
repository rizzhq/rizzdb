//! Tests for ID-based catalog dependency graph (`docs/internals/mvcc-and-transactions.md`), view wildcard expansion,
//! `CASCADE`/`RESTRICT` across DDL statements, bind-time arity & `CASE WHEN` boolean enforcement,
//! PostgreSQL alias grammar, postfix `ISNULL`/`NOTNULL`, `Decimal` multiplication scale capping,
//! and `ALTER TABLE ADD COLUMN` serial/identity rejection.

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::execute_sql;
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn open_sim() -> (Arc<SimVfs>, Engine) {
    let vfs = Arc::new(SimVfs::new(42_991));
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

fn assert_dependent_err(engine: &Engine, sql: &str) {
    let err = execute_sql(engine, sql)
        .expect_err(&format!("expected DependentObjectsStillExist for: {sql}"));
    assert!(
        matches!(err, Error::DependentObjectsStillExist { .. }),
        "expected Error::DependentObjectsStillExist (2BP01) for `{sql}`, got {err:?}"
    );
}

#[test]
fn view_wildcard_expansion_column_deps_and_cascade_persist_across_reopen() {
    let (vfs, engine) = open_sim();
    execute_sql(
        &engine,
        "CREATE TABLE vt (id INT PRIMARY KEY, a INT, b TEXT)",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO vt VALUES (1, 10, 'hello')").unwrap();
    execute_sql(&engine, "CREATE VIEW v1 AS SELECT * FROM vt").unwrap();
    execute_sql(&engine, "CREATE VIEW v2 AS SELECT id, a FROM v1").unwrap();
    execute_sql(&engine, "CREATE VIEW v_qual AS SELECT vt.* FROM vt").unwrap();
    execute_sql(
        &engine,
        "CREATE VIEW v_sub AS SELECT * FROM (SELECT * FROM vt) sub",
    )
    .unwrap();
    execute_sql(&engine, "CREATE VIEW v_cnt AS SELECT COUNT(*) AS n FROM vt").unwrap();

    // Adding a column to vt must NOT change the column list of v1, v_qual, or v_sub.
    execute_sql(&engine, "ALTER TABLE vt ADD COLUMN c INT DEFAULT 99").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v1"),
        vec![vec![
            Value::Int32(1),
            Value::Int32(10),
            Value::text("hello")
        ]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v_qual"),
        vec![vec![
            Value::Int32(1),
            Value::Int32(10),
            Value::text("hello")
        ]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v_sub"),
        vec![vec![
            Value::Int32(1),
            Value::Int32(10),
            Value::text("hello")
        ]]
    );

    // Dropping an unreferenced column `c` succeeds and views continue working.
    execute_sql(&engine, "ALTER TABLE vt DROP COLUMN c").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v2"),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );

    // Dropping or renaming a column referenced by persisted views is rejected with 2BP01.
    assert_dependent_err(&engine, "ALTER TABLE vt DROP COLUMN a");
    assert_dependent_err(&engine, "ALTER TABLE vt RENAME COLUMN a TO a2");
    assert_dependent_err(&engine, "DROP TABLE vt");
    assert_dependent_err(&engine, "DROP VIEW v1");

    // Reopen and verify persisted v11 ViewDef.deps still enforce every guard.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert_dependent_err(&engine, "ALTER TABLE vt DROP COLUMN a");
    assert_dependent_err(&engine, "ALTER TABLE vt RENAME COLUMN a TO a2");
    assert_dependent_err(&engine, "DROP TABLE vt");
    assert_dependent_err(&engine, "DROP VIEW v1");

    // TRUNCATE vt creates a new TableId and compacts ColumnIds; persisted ViewDef.deps MUST be
    // remapped so view dependency guards still hold both live and after reopen.
    execute_sql(&engine, "TRUNCATE vt").unwrap();
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert_dependent_err(&engine, "ALTER TABLE vt DROP COLUMN a");
    assert_dependent_err(&engine, "ALTER TABLE vt RENAME COLUMN a TO a2");
    assert_dependent_err(&engine, "DROP TABLE vt");

    // DROP COLUMN ... CASCADE drops dependent views transitively (v1 -> v2, v_qual, v_sub),
    // while v_cnt (which only has a whole-table dep, not a column dep on `a`) survives.
    execute_sql(&engine, "ALTER TABLE vt DROP COLUMN a CASCADE").unwrap();
    assert!(execute_sql(&engine, "SELECT * FROM v1").is_err());
    assert!(execute_sql(&engine, "SELECT * FROM v2").is_err());
    assert!(execute_sql(&engine, "SELECT * FROM v_qual").is_err());
    assert!(execute_sql(&engine, "SELECT * FROM v_sub").is_err());
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v_cnt"),
        vec![vec![Value::Int64(0)]]
    );

    // Renaming `b` succeeds now because v_cnt has no column dep on `b`.
    execute_sql(&engine, "ALTER TABLE vt RENAME COLUMN b TO b2").unwrap();
    // DROP TABLE vt without CASCADE still fails because v_cnt depends on vt as a table.
    assert_dependent_err(&engine, "DROP TABLE vt");
    // DROP TABLE vt CASCADE drops v_cnt and vt atomically.
    execute_sql(&engine, "DROP TABLE vt CASCADE").unwrap();
    assert!(execute_sql(&engine, "SELECT * FROM v_cnt").is_err());
    assert!(execute_sql(&engine, "SELECT * FROM vt").is_err());
}

#[test]
fn drop_table_cascade_truncate_cascade_and_cross_schema_drop_schema_cascade() {
    let (vfs, engine) = open_sim();
    execute_sql(
        &engine,
        "CREATE TABLE parent (id SERIAL PRIMARY KEY, label TEXT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE child (id SERIAL PRIMARY KEY, pid INT REFERENCES parent(id))",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE grandchild (id SERIAL PRIMARY KEY, cid INT REFERENCES child(id))",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO parent (label) VALUES ('p1')").unwrap();
    execute_sql(&engine, "INSERT INTO child (pid) VALUES (1)").unwrap();
    execute_sql(&engine, "INSERT INTO grandchild (cid) VALUES (1)").unwrap();

    // TRUNCATE parent without CASCADE fails with SQLSTATE 0A000 (matching PostgreSQL).
    assert!(matches!(
        execute_sql(&engine, "TRUNCATE parent"),
        Err(Error::Unsupported { .. })
    ));

    // TRUNCATE parent RESTART IDENTITY CASCADE truncates the full transitive FK closure and
    // restarts sequences across all truncated tables while preserving FK enforcement.
    execute_sql(&engine, "TRUNCATE parent RESTART IDENTITY CASCADE").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM parent"),
        vec![vec![Value::Int64(0)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM child"),
        vec![vec![Value::Int64(0)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM grandchild"),
        vec![vec![Value::Int64(0)]]
    );

    // Reopen and verify sequences restarted to 1 across all truncated tables AND FKs still enforce
    // referential integrity.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    execute_sql(&engine, "INSERT INTO parent (label) VALUES ('p_after')").unwrap();
    execute_sql(&engine, "INSERT INTO child (pid) VALUES (1)").unwrap();
    execute_sql(&engine, "INSERT INTO grandchild (cid) VALUES (1)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id FROM parent"),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM child"),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM grandchild"),
        vec![vec![Value::Int32(1)]]
    );
    assert!(matches!(
        execute_sql(&engine, "INSERT INTO child (pid) VALUES (999)"),
        Err(Error::ForeignKeyViolation(_))
    ));

    // DROP TABLE parent without CASCADE fails; with CASCADE drops parent and strips incoming FK
    // from child so child stays alive and accepts arbitrary pid values.
    assert!(matches!(
        execute_sql(&engine, "DROP TABLE parent"),
        Err(Error::ForeignKeyViolation(_))
    ));
    execute_sql(&engine, "DROP TABLE parent CASCADE").unwrap();
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    execute_sql(&engine, "INSERT INTO child (pid) VALUES (9999)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM child"),
        vec![vec![Value::Int64(2)]]
    );

    // Cross-schema DROP SCHEMA CASCADE drops cross-schema dependent views and strips cross-schema FKs.
    execute_sql(&engine, "CREATE SCHEMA s1").unwrap();
    execute_sql(&engine, "CREATE TABLE s1.p (id INT PRIMARY KEY, v INT)").unwrap();
    execute_sql(&engine, "CREATE VIEW public.v_cross AS SELECT v FROM s1.p").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE public.c_cross (id INT PRIMARY KEY, pid INT REFERENCES s1.p(id))",
    )
    .unwrap();
    assert_dependent_err(&engine, "DROP SCHEMA s1");
    execute_sql(&engine, "DROP SCHEMA s1 CASCADE").unwrap();
    assert!(execute_sql(&engine, "SELECT * FROM public.v_cross").is_err());
    execute_sql(&engine, "INSERT INTO public.c_cross VALUES (1, 42)").unwrap();
}

#[test]
fn sequence_id_ownership_rename_drop_column_and_drop_sequence_cascade() {
    let (vfs, engine) = open_sim();
    execute_sql(
        &engine,
        "CREATE TABLE idt (pk INT PRIMARY KEY, gen INT GENERATED ALWAYS AS IDENTITY, ser SERIAL)",
    )
    .unwrap();

    // Renaming GENERATED ALWAYS column preserves GENERATED ALWAYS via owned_by_id.
    execute_sql(&engine, "ALTER TABLE idt RENAME COLUMN gen TO gen2").unwrap();
    assert!(
        execute_sql(&engine, "INSERT INTO idt (pk, gen2) VALUES (1, 100)").is_err(),
        "GENERATED ALWAYS must remain enforced after RENAME COLUMN"
    );
    execute_sql(
        &engine,
        "INSERT INTO idt (pk, gen2) OVERRIDING SYSTEM VALUE VALUES (1, 100)",
    )
    .unwrap();
    // Reopen and verify renamed identity ownership persists.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert!(execute_sql(&engine, "INSERT INTO idt (pk, gen2) VALUES (2, 200)").is_err());

    // Dropping an internal identity sequence directly is forbidden even with CASCADE.
    assert_dependent_err(&engine, "DROP SEQUENCE idt_gen_seq");
    assert_dependent_err(&engine, "DROP SEQUENCE idt_gen_seq CASCADE");

    // Dropping the owning column cascade-drops its owned sequence.
    execute_sql(&engine, "ALTER TABLE idt DROP COLUMN gen2").unwrap();
    assert!(execute_sql(&engine, "SELECT nextval('idt_gen_seq')").is_err());

    // SERIAL sequence cannot be dropped with RESTRICT while owned, and CASCADE clears column DEFAULT.
    assert_dependent_err(&engine, "DROP SEQUENCE idt_ser_seq");
    execute_sql(
        &engine,
        "CREATE VIEW v_seq AS SELECT nextval('idt_ser_seq') AS n",
    )
    .unwrap();
    assert_dependent_err(&engine, "DROP SEQUENCE idt_ser_seq");
    execute_sql(&engine, "DROP SEQUENCE idt_ser_seq CASCADE").unwrap();
    assert!(execute_sql(&engine, "SELECT * FROM v_seq").is_err());
    assert!(execute_sql(&engine, "SELECT nextval('idt_ser_seq')").is_err());
    // Default was cleared so omitting `ser` fails NOT NULL instead of failing on missing sequence.
    assert!(execute_sql(&engine, "INSERT INTO idt (pk) VALUES (3)").is_err());
    execute_sql(&engine, "INSERT INTO idt (pk, ser) VALUES (3, 7)").unwrap();
}

#[test]
fn bind_time_arity_case_boolean_aliases_isnull_decimal_mul_and_add_serial() {
    let (_vfs, engine) = open_sim();
    execute_sql(&engine, "CREATE TABLE t (id INT PRIMARY KEY, val INT)").unwrap();
    execute_sql(&engine, "INSERT INTO t VALUES (1, 10), (2, NULL)").unwrap();

    // Set operation arity errors.
    for bad in [
        "SELECT 1, 2 UNION SELECT 3",
        "SELECT 1 UNION ALL SELECT 2, 3",
        "SELECT 1, 2 INTERSECT SELECT 1",
        "SELECT 1 EXCEPT SELECT 1, 2",
        "VALUES (1), (2, 3)",
        "INSERT INTO t VALUES (3, 30), (4)",
        "INSERT INTO t SELECT 3, 30, 300",
        "INSERT INTO t (id, val) SELECT 3",
        "SELECT 1 WHERE 1 IN (SELECT 1, 2)",
        "SELECT (SELECT 1, 2)",
        "SELECT ARRAY(SELECT 1, 2)",
        "SELECT CASE WHEN 1 THEN 'a' ELSE 'b' END",
        "SELECT CASE WHEN 'abc' THEN 1 ELSE 2 END",
    ] {
        assert!(
            execute_sql(&engine, bad).is_err(),
            "expected bind/parse error for `{bad}`"
        );
    }

    // Valid CASE WHEN NULL and simple CASE.
    assert_eq!(
        query_rows(&engine, "SELECT CASE WHEN NULL THEN 1 ELSE 2 END"),
        vec![vec![Value::Int32(2)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT CASE 1 WHEN 1 THEN 'ok' ELSE 'no' END"),
        vec![vec![Value::text("ok")]]
    );

    // Postfix ISNULL / NOTNULL (never misparsed as column alias).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, val ISNULL, val NOTNULL FROM t ORDER BY id"
        ),
        vec![
            vec![Value::Int32(1), Value::Bool(false), Value::Bool(true)],
            vec![Value::Int32(2), Value::Bool(true), Value::Bool(false)],
        ]
    );

    // Bare double-quoted column alias without AS.
    assert_eq!(
        query_rows(&engine, "SELECT 1 \"b c\", 2 \"x\""),
        vec![vec![Value::Int32(1), Value::Int32(2)]]
    );

    // Unaliased SELECT ... FROM t FOR UPDATE (FOR must NOT be consumed as table alias).
    assert_eq!(
        query_rows(&engine, "SELECT id FROM t ORDER BY id FOR UPDATE"),
        vec![vec![Value::Int32(1)], vec![Value::Int32(2)]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT * FROM t FOR UPDATE"),
        vec![
            vec![Value::Int32(1), Value::Int32(10)],
            vec![Value::Int32(2), Value::Null],
        ]
    );

    // JOIN (...) USING (id) equijoins on `id` and coalesces the common column (never misparsing
    // USING as a subquery alias + CROSS JOIN).
    assert_eq!(
        query_rows(&engine, "SELECT * FROM t JOIN (SELECT 1 AS id) USING (id)"),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );

    // Chained Decimal division * multiplication retains integer headroom without overflow.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT CAST((10.0 / 4) * (10.0 / 4) * (10.0 / 4) AS TEXT)"
        ),
        vec![vec![Value::text("15.6250000000000000")]]
    );

    // ALTER TABLE ADD COLUMN SERIAL / BIGSERIAL / SMALLSERIAL / GENERATED AS IDENTITY succeeds
    // and backfills existing rows via owned sequences.
    for add_col in [
        "ALTER TABLE t ADD COLUMN s SERIAL",
        "ALTER TABLE t ADD COLUMN bs BIGSERIAL",
        "ALTER TABLE t ADD COLUMN ss SMALLSERIAL",
        "ALTER TABLE t ADD COLUMN gi INT GENERATED ALWAYS AS IDENTITY",
    ] {
        execute_sql(&engine, add_col)
            .unwrap_or_else(|e| panic!("expected `{add_col}` to succeed: {e}"));
    }
    assert_eq!(
        query_rows(&engine, "SELECT s, bs, ss, gi FROM t ORDER BY s"),
        vec![
            vec![
                Value::Int32(1),
                Value::Int64(1),
                Value::Int16(1),
                Value::Int32(1)
            ],
            vec![
                Value::Int32(2),
                Value::Int64(2),
                Value::Int16(2),
                Value::Int32(2)
            ],
        ]
    );
}

#[test]
fn review_edge_cases_derived_wildcards_owned_seq_cascades_and_serial_rename() {
    let (_vfs, engine) = open_sim();
    execute_sql(&engine, "CREATE TABLE t (a INT PRIMARY KEY, b INT)").unwrap();
    execute_sql(&engine, "INSERT INTO t VALUES (1, 10)").unwrap();

    // Unaliased derived table `SELECT *` expands without leaking synthetic `__derived_N` alias.
    execute_sql(
        &engine,
        "CREATE VIEW v_unaliased AS SELECT * FROM (SELECT a, b FROM t)",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v_unaliased"),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );
    execute_sql(&engine, "ALTER TABLE t ADD COLUMN c INT DEFAULT 99").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT * FROM v_unaliased"),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );

    // Derived tables with duplicate/anonymous output column names skip ambiguous splice.
    execute_sql(
        &engine,
        "CREATE VIEW v_anon(x, y) AS SELECT * FROM (SELECT 1, 2) sub",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT x, y FROM v_anon"),
        vec![vec![Value::Int32(1), Value::Int32(2)]]
    );
    execute_sql(
        &engine,
        "CREATE VIEW v_dup(x, y) AS SELECT * FROM (SELECT 1 AS a, 2 AS a) sub",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT x, y FROM v_dup"),
        vec![vec![Value::Int32(1), Value::Int32(2)]]
    );

    // Owned-sequence dependents (views + cross-table column DEFAULTs) block DROP TABLE and
    // DROP COLUMN under RESTRICT, and cascade cleanly under CASCADE.
    execute_sql(&engine, "CREATE TABLE src (id SERIAL PRIMARY KEY, v INT)").unwrap();
    execute_sql(
        &engine,
        "CREATE VIEW v_src_seq AS SELECT nextval('PUBLIC.src_id_seq') AS n",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE consumer (k INT PRIMARY KEY, s INT DEFAULT nextval('\"public\".\"src_id_seq\"'))",
    )
    .unwrap();
    assert_dependent_err(&engine, "DROP TABLE src");
    assert_dependent_err(&engine, "ALTER TABLE src DROP COLUMN id");
    execute_sql(&engine, "DROP TABLE src CASCADE").unwrap();
    assert!(execute_sql(&engine, "SELECT * FROM v_src_seq").is_err());
    // Consumer's DEFAULT was cleared instead of left dangling on dropped sequence.
    execute_sql(&engine, "INSERT INTO consumer (k) VALUES (1)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT k, s FROM consumer"),
        vec![vec![Value::Int32(1), Value::Null]]
    );

    // DROP COLUMN CASCADE clears another table's DEFAULT referencing the column's owned sequence.
    execute_sql(&engine, "CREATE TABLE src2 (pk INT PRIMARY KEY, s SERIAL)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE consumer2 (k INT PRIMARY KEY, x INT DEFAULT nextval('public.src2_s_seq'))",
    )
    .unwrap();
    assert_dependent_err(&engine, "ALTER TABLE src2 DROP COLUMN s");
    execute_sql(&engine, "ALTER TABLE src2 DROP COLUMN s CASCADE").unwrap();
    execute_sql(&engine, "INSERT INTO consumer2 (k) VALUES (1)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT k, x FROM consumer2"),
        vec![vec![Value::Int32(1), Value::Null]]
    );

    // DROP SCHEMA CASCADE clears cross-schema column DEFAULT referencing a table-owned sequence
    // inside the dropped schema.
    execute_sql(&engine, "CREATE SCHEMA s_owned").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE s_owned.t (id SERIAL PRIMARY KEY, v INT)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE public.ext_consumer (k INT PRIMARY KEY, x INT DEFAULT nextval('s_owned.t_id_seq'))",
    )
    .unwrap();
    execute_sql(&engine, "DROP SCHEMA s_owned CASCADE").unwrap();
    execute_sql(&engine, "INSERT INTO public.ext_consumer (k) VALUES (1)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT k, x FROM public.ext_consumer"),
        vec![vec![Value::Int32(1), Value::Null]]
    );

    // pg_get_serial_sequence resolves owned_by_id across column renames.
    execute_sql(
        &engine,
        "CREATE TABLE ser_ren (id SERIAL PRIMARY KEY, v INT)",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TABLE ser_ren RENAME COLUMN id TO id2").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT pg_get_serial_sequence('ser_ren', 'id2')"),
        vec![vec![Value::text("public.ser_ren_id_seq")]]
    );
    assert_eq!(
        query_rows(&engine, "SELECT pg_get_serial_sequence('ser_ren', 'id')"),
        vec![vec![Value::Null]]
    );
}

#[test]
fn serial_sequence_defaults_quote_identifiers_and_increment() {
    let (_vfs, engine) = open_sim();
    execute_sql(&engine, r#"CREATE SCHEMA "My Schema""#).unwrap();

    let cases = [
        (
            r#"CREATE TABLE "MixedCase" ("Id" SERIAL PRIMARY KEY, v INT)"#,
            r#"INSERT INTO "MixedCase" (v) VALUES (10), (20)"#,
            r#"SELECT "Id", v FROM "MixedCase" ORDER BY "Id""#,
            "MixedCase",
            "public",
            r#"public."MixedCase_Id_seq""#,
        ),
        (
            r#"CREATE TABLE "a""b" ("select" SERIAL PRIMARY KEY, v INT)"#,
            r#"INSERT INTO "a""b" (v) VALUES (10), (20)"#,
            r#"SELECT "select", v FROM "a""b" ORDER BY "select""#,
            "a\"b",
            "public",
            r#"public."a""b_select_seq""#,
        ),
        (
            r#"CREATE TABLE "it's" ("order" SERIAL PRIMARY KEY, v INT)"#,
            r#"INSERT INTO "it's" (v) VALUES (10), (20)"#,
            r#"SELECT "order", v FROM "it's" ORDER BY "order""#,
            "it's",
            "public",
            r#"public."it''s_order_seq""#,
        ),
        (
            r#"CREATE TABLE "has space" ("col name" SERIAL PRIMARY KEY, v INT)"#,
            r#"INSERT INTO "has space" (v) VALUES (10), (20)"#,
            r#"SELECT "col name", v FROM "has space" ORDER BY "col name""#,
            "has space",
            "public",
            r#"public."has space_col name_seq""#,
        ),
        (
            r#"CREATE TABLE "My Schema"."select" ("order" SERIAL PRIMARY KEY, v INT)"#,
            r#"INSERT INTO "My Schema"."select" (v) VALUES (10), (20)"#,
            r#"SELECT "order", v FROM "My Schema"."select" ORDER BY "order""#,
            "select",
            "My Schema",
            r#""My Schema".select_order_seq"#,
        ),
    ];

    for (ddl, ins, sel, tbl_name, schema_name, expected_regclass) in cases {
        execute_sql(&engine, ddl).unwrap();
        execute_sql(&engine, ins).unwrap();
        assert_eq!(
            query_rows(&engine, sel),
            vec![
                vec![Value::Int32(1), Value::Int32(10)],
                vec![Value::Int32(2), Value::Int32(20)],
            ],
            "ddl={ddl}"
        );
        let default_sql = query_rows(
            &engine,
            &format!(
                "SELECT pg_get_expr(d.adbin, d.adrelid) \
                 FROM pg_attrdef d \
                 JOIN pg_class c ON c.oid = d.adrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = '{}' AND c.relname = '{}'",
                schema_name.replace('\'', "''"),
                tbl_name.replace('\'', "''"),
            ),
        );
        assert_eq!(
            default_sql,
            vec![vec![Value::text(&format!(
                "nextval('{expected_regclass}'::regclass)"
            ))]],
            "ddl={ddl}"
        );
    }

    // ALTER TABLE ... ADD COLUMN ... SERIAL on a table with quotes and spaces.
    execute_sql(&engine, r#"CREATE TABLE "My Schema"."tbl""s" (v INT)"#).unwrap();
    execute_sql(
        &engine,
        r#"INSERT INTO "My Schema"."tbl""s" (v) VALUES (7)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"ALTER TABLE "My Schema"."tbl""s" ADD COLUMN "from" SERIAL"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"INSERT INTO "My Schema"."tbl""s" (v) VALUES (8)"#,
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT v, "from" FROM "My Schema"."tbl""s" ORDER BY v"#
        ),
        vec![
            vec![Value::Int32(7), Value::Int32(1)],
            vec![Value::Int32(8), Value::Int32(2)],
        ]
    );
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT pg_get_expr(d.adbin, d.adrelid)
               FROM pg_attrdef d
               JOIN pg_class c ON c.oid = d.adrelid
               JOIN pg_namespace n ON n.oid = c.relnamespace
               WHERE n.nspname = 'My Schema' AND c.relname = 'tbl"s'"#
        ),
        vec![vec![Value::text(
            r#"nextval('"My Schema"."tbl""s_from_seq"'::regclass)"#
        )]]
    );
}
