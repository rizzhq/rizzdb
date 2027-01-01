//! End-to-end tests for structured `(schema, name)` catalog object identity:
//! - Quoted dotted identifiers (`public."a.b"` vs `"a"."b"`, `"a.b"."c.d"`)
//! - Bare schema-scoped index names across schemas
//! - Exact-case schema/view/sequence/enum/comment coexistence
//! - WAL + checkpoint recovery roundtrip of dotted catalog objects

use std::sync::{Arc, Mutex};

use rizzdb_core::Value;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_query::{SessionSeqState, SqlResult, Statement, execute_sql, execute_sql_with};
use rizzdb_txn::{Engine, EngineConfig};

use super::query_rows;

fn mem_engine() -> Engine {
    Engine::create(Arc::new(SimVfs::new(0x5c23)), EngineConfig::default()).expect("create engine")
}

fn run_with_seq(engine: &Engine, seq: &Arc<Mutex<SessionSeqState>>, sql: &str) -> SqlResult {
    let st = Arc::new(Statement::new().with_seq_state(Arc::clone(seq)));
    execute_sql_with(engine, sql, &st).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}"))
}

fn query_with_seq(
    engine: &Engine,
    seq: &Arc<Mutex<SessionSeqState>>,
    sql: &str,
) -> Vec<Vec<Value>> {
    match run_with_seq(engine, seq, sql) {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

#[test]
fn dotted_public_table_does_not_collide_with_schema_qualified_table() {
    let engine = mem_engine();
    execute_sql(&engine, "CREATE SCHEMA a").unwrap();
    execute_sql(
        &engine,
        r#"CREATE TABLE public."a.b" (id SERIAL PRIMARY KEY, code TEXT UNIQUE, v INT)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE a.b (id SERIAL PRIMARY KEY, code TEXT UNIQUE, v INT)",
    )
    .unwrap();

    // Schema-scoped bare index names may reuse the same local index name in different schemas.
    execute_sql(&engine, r#"CREATE INDEX idx_v ON public."a.b" (v)"#).unwrap();
    execute_sql(&engine, "CREATE INDEX idx_v ON a.b (v)").unwrap();

    // Insert distinct rows into both tables (including unqualified lookup of public."a.b").
    execute_sql(
        &engine,
        r#"INSERT INTO public."a.b" (code, v) VALUES ('pub1', 10), ('pub2', 20)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        r#"INSERT INTO "a.b" (code, v) VALUES ('pub3', 30)"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO a.b (code, v) VALUES ('sch1', 100), ('sch2', 200)",
    )
    .unwrap();

    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT id, code, v FROM public."a.b" ORDER BY id"#
        ),
        vec![
            vec![Value::Int32(1), Value::text("pub1"), Value::Int32(10)],
            vec![Value::Int32(2), Value::text("pub2"), Value::Int32(20)],
            vec![Value::Int32(3), Value::text("pub3"), Value::Int32(30)],
        ]
    );
    assert_eq!(
        query_rows(&engine, r#"SELECT id, code, v FROM "a.b" ORDER BY id"#),
        vec![
            vec![Value::Int32(1), Value::text("pub1"), Value::Int32(10)],
            vec![Value::Int32(2), Value::text("pub2"), Value::Int32(20)],
            vec![Value::Int32(3), Value::text("pub3"), Value::Int32(30)],
        ]
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, code, v FROM a.b ORDER BY id"),
        vec![
            vec![Value::Int32(1), Value::text("sch1"), Value::Int32(100)],
            vec![Value::Int32(2), Value::text("sch2"), Value::Int32(200)],
        ]
    );

    // Foreign keys target each table unambiguously.
    execute_sql(
        &engine,
        r#"CREATE TABLE child_pub (id INT PRIMARY KEY, ref_id INT REFERENCES public."a.b"(id))"#,
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE child_a (id INT PRIMARY KEY, ref_id INT REFERENCES a.b(id))",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO child_pub VALUES (1, 3)").unwrap();
    assert!(
        execute_sql(&engine, "INSERT INTO child_a VALUES (1, 3)").is_err(),
        "a.b only has ids 1..=2; FK must not resolve to public.\"a.b\""
    );
    execute_sql(&engine, "INSERT INTO child_a VALUES (1, 2)").unwrap();

    // Comments stay distinct.
    execute_sql(&engine, r#"COMMENT ON TABLE public."a.b" IS 'in public'"#).unwrap();
    execute_sql(&engine, "COMMENT ON TABLE a.b IS 'in schema a'").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            r#"SELECT n.nspname, c.relname, d.description
               FROM pg_class c
               JOIN pg_namespace n ON n.oid = c.relnamespace
               JOIN pg_description d ON d.objoid = c.oid AND d.objsubid = 0
               WHERE c.relkind = 'r' AND d.description IS NOT NULL
               ORDER BY n.nspname, c.relname"#,
        ),
        vec![
            vec![
                Value::text("a"),
                Value::text("b"),
                Value::text("in schema a")
            ],
            vec![
                Value::text("public"),
                Value::text("a.b"),
                Value::text("in public"),
            ],
        ]
    );

    // pg_get_serial_sequence and sequence OIDs are distinct.
    let seq_pub = query_rows(
        &engine,
        r#"SELECT pg_get_serial_sequence('public."a.b"', 'id')"#,
    );
    let seq_a = query_rows(&engine, "SELECT pg_get_serial_sequence('a.b', 'id')");
    assert_ne!(seq_pub, seq_a);
    let seq_oids = query_rows(
        &engine,
        "SELECT COUNT(DISTINCT oid), COUNT(*) FROM pg_class WHERE relkind = 'S'",
    );
    assert_eq!(seq_oids, vec![vec![Value::Int64(2), Value::Int64(2)]]);

    // Dropping a.idx_v leaves public.idx_v intact.
    execute_sql(&engine, "DROP INDEX a.idx_v").unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT schemaname, tablename, indexname FROM pg_indexes WHERE indexname = 'idx_v'",
        ),
        vec![vec![
            Value::text("public"),
            Value::text("a.b"),
            Value::text("idx_v"),
        ]]
    );
}

#[test]
fn dotted_schema_and_objects_roundtrip_across_checkpoint_and_reopen() {
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x5c24));
    {
        let engine = Engine::create(Arc::clone(&vfs), EngineConfig::default()).unwrap();
        execute_sql(&engine, r#"CREATE SCHEMA "a.b""#).unwrap();
        execute_sql(&engine, r#"CREATE TYPE "a.b"."e.1" AS ENUM ('lo', 'hi')"#).unwrap();
        execute_sql(&engine, r#"CREATE SEQUENCE "a.b"."s.1" START 10"#).unwrap();
        execute_sql(
            &engine,
            r#"CREATE TABLE "a.b"."c.d" (
                id INT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                tag "a.b"."e.1" NOT NULL,
                n BIGINT DEFAULT nextval('"a.b"."s.1"'::regclass)
            )"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO "a.b"."c.d" (tag) VALUES ('lo'), ('hi')"#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"CREATE VIEW "a.b"."v.1" AS SELECT id, tag, n FROM "a.b"."c.d""#,
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"CREATE OR REPLACE VIEW "a.b"."v.1" AS SELECT id, tag, n, id + 100 AS plus_id FROM "a.b"."c.d""#,
        )
        .unwrap();
        execute_sql(&engine, r#"COMMENT ON SCHEMA "a.b" IS 'dotted schema'"#).unwrap();
        execute_sql(&engine, r#"COMMENT ON VIEW "a.b"."v.1" IS 'dotted view'"#).unwrap();
        execute_sql(&engine, r#"ALTER TYPE "a.b"."e.1" RENAME TO "e.2""#).unwrap();
        // Renaming a table depended on by a view is rejected, proving ViewDep tracks dotted tables.
        assert!(execute_sql(&engine, r#"ALTER TABLE "a.b"."c.d" RENAME TO "c.e""#).is_err());
        // Renaming an independent dotted table inside a dotted schema succeeds.
        execute_sql(
            &engine,
            r#"CREATE TABLE "a.b"."r.1" (k INT PRIMARY KEY, v TEXT)"#,
        )
        .unwrap();
        execute_sql(&engine, r#"INSERT INTO "a.b"."r.1" VALUES (7, 'seven')"#).unwrap();
        execute_sql(&engine, r#"ALTER TABLE "a.b"."r.1" RENAME TO "r.2""#).unwrap();

        // Checkpoint and also write one WAL-only row after checkpoint to exercise both paths.
        engine.checkpoint_flushing().unwrap();
        execute_sql(&engine, r#"INSERT INTO "a.b"."c.d" (tag) VALUES ('lo')"#).unwrap();
        engine.close().unwrap();
    }

    let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT id, tag::text, n, plus_id FROM "a.b"."v.1" ORDER BY id"#,
        ),
        vec![
            vec![
                Value::Int32(1),
                Value::text("lo"),
                Value::Int64(10),
                Value::Int32(101),
            ],
            vec![
                Value::Int32(2),
                Value::text("hi"),
                Value::Int64(11),
                Value::Int32(102),
            ],
            vec![
                Value::Int32(3),
                Value::text("lo"),
                Value::Int64(12),
                Value::Int32(103),
            ],
        ]
    );
    assert_eq!(
        query_rows(&reopened, r#"SELECT k, v FROM "a.b"."r.2""#),
        vec![vec![Value::Int32(7), Value::text("seven")]]
    );
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT schemaname, tablename FROM pg_tables WHERE schemaname = 'a.b' ORDER BY tablename"#,
        ),
        vec![
            vec![Value::text("a.b"), Value::text("c.d")],
            vec![Value::text("a.b"), Value::text("r.2")],
        ]
    );
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT schemaname, viewname FROM pg_views WHERE schemaname = 'a.b'"#,
        ),
        vec![vec![Value::text("a.b"), Value::text("v.1")]]
    );
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT n.nspname, t.typname
               FROM pg_type t
               JOIN pg_namespace n ON n.oid = t.typnamespace
               WHERE n.nspname = 'a.b' AND t.typtype = 'e'"#,
        ),
        vec![vec![Value::text("a.b"), Value::text("e.2")]]
    );
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT description FROM pg_description ORDER BY description"#,
        ),
        vec![
            vec![Value::text("dotted schema")],
            vec![Value::text("dotted view")],
        ]
    );

    execute_sql(&reopened, r#"DROP SCHEMA "a.b" CASCADE"#).unwrap();
    assert_eq!(
        query_rows(
            &reopened,
            r#"SELECT nspname FROM pg_namespace WHERE nspname = 'a.b'"#,
        ),
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn mixed_case_schemas_views_sequences_and_columns_coexist() {
    let engine = mem_engine();
    let seq = Arc::new(Mutex::new(SessionSeqState::default()));

    run_with_seq(&engine, &seq, r#"CREATE SCHEMA "MySchema""#);
    run_with_seq(&engine, &seq, "CREATE SCHEMA myschema");
    run_with_seq(
        &engine,
        &seq,
        r#"CREATE TABLE "MySchema".t (id INT PRIMARY KEY)"#,
    );
    run_with_seq(
        &engine,
        &seq,
        "CREATE TABLE myschema.t (id INT PRIMARY KEY)",
    );
    run_with_seq(&engine, &seq, r#"INSERT INTO "MySchema".t VALUES (1)"#);
    run_with_seq(&engine, &seq, "INSERT INTO myschema.t VALUES (2)");

    assert_eq!(
        query_with_seq(&engine, &seq, r#"SELECT id FROM "MySchema".t"#),
        vec![vec![Value::Int32(1)]]
    );
    assert_eq!(
        query_with_seq(&engine, &seq, "SELECT id FROM myschema.t"),
        vec![vec![Value::Int32(2)]]
    );

    // Mixed-case view names and view column names coexist.
    run_with_seq(
        &engine,
        &seq,
        r#"CREATE VIEW "MyView" ("A", a) AS SELECT 1, 2"#,
    );
    run_with_seq(&engine, &seq, "CREATE VIEW myview (x) AS SELECT 3");
    run_with_seq(&engine, &seq, r#"COMMENT ON VIEW "MyView" IS 'upper view'"#);
    run_with_seq(&engine, &seq, "COMMENT ON VIEW myview IS 'lower view'");
    run_with_seq(
        &engine,
        &seq,
        r#"COMMENT ON COLUMN "MyView"."A" IS 'col A'"#,
    );
    run_with_seq(&engine, &seq, r#"COMMENT ON COLUMN "MyView".a IS 'col a'"#);
    run_with_seq(
        &engine,
        &seq,
        r#"COMMENT ON SCHEMA "MySchema" IS 'upper schema'"#,
    );
    run_with_seq(
        &engine,
        &seq,
        "COMMENT ON SCHEMA myschema IS 'lower schema'",
    );

    // Exact-case OR REPLACE succeeds when preserving column case, fails when flipping case.
    run_with_seq(
        &engine,
        &seq,
        r#"CREATE OR REPLACE VIEW "MyView" ("A", a) AS SELECT 10, 20"#,
    );
    let err = execute_sql(
        &engine,
        r#"CREATE OR REPLACE VIEW "MyView" (a, "A") AS SELECT 10, 20"#,
    );
    assert!(
        err.is_err(),
        "changing view column case must fail on OR REPLACE"
    );

    assert_eq!(
        query_with_seq(&engine, &seq, r#"SELECT "A", a FROM "MyView""#),
        vec![vec![Value::Int32(10), Value::Int32(20)]]
    );
    assert_eq!(
        query_with_seq(&engine, &seq, "SELECT x FROM myview"),
        vec![vec![Value::Int32(3)]]
    );

    // Mixed-case sequences have distinct state and currval tracking.
    run_with_seq(&engine, &seq, r#"CREATE SEQUENCE "MySeq" START 100"#);
    run_with_seq(&engine, &seq, "CREATE SEQUENCE myseq START 1");
    assert_eq!(
        query_with_seq(
            &engine,
            &seq,
            r#"SELECT nextval('"MySeq"'), nextval('myseq')"#,
        ),
        vec![vec![Value::Int64(100), Value::Int64(1)]]
    );
    assert_eq!(
        query_with_seq(
            &engine,
            &seq,
            r#"SELECT currval('"MySeq"'), currval('myseq')"#,
        ),
        vec![vec![Value::Int64(100), Value::Int64(1)]]
    );

    assert_eq!(
        query_with_seq(
            &engine,
            &seq,
            "SELECT description FROM pg_description ORDER BY description",
        ),
        vec![
            vec![Value::text("col A")],
            vec![Value::text("col a")],
            vec![Value::text("lower schema")],
            vec![Value::text("lower view")],
            vec![Value::text("upper schema")],
            vec![Value::text("upper view")],
        ]
    );
}
