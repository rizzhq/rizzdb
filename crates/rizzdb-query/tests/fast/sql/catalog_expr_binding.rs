//! End-to-end tests for OID- and `ColumnId`-bound `CatalogExpr` persistence for `CHECK`
//! constraints and column `DEFAULT` expressions, plus first-class `SequenceId` binding:
//! - `ALTER TYPE ... RENAME VALUE` and `ALTER TYPE ... RENAME TO` preserve `CHECK`, `DEFAULT`,
//!   `INSERT`, `UPDATE`, `FK ON DELETE SET DEFAULT`, `CompiledTableConstraints` (`COPY`), and
//!   on-demand `pg_catalog` / `information_schema` deparsing across WAL reopen and checkpoint.
//! - `DROP TYPE` (`RESTRICT` `2BP01` vs `CASCADE`) tracks enum dependencies inside `CHECK`,
//!   `DEFAULT`, and partial/expression indexes even when no column has that enum type.
//! - `DROP SEQUENCE` (`RESTRICT` `2BP01` vs `CASCADE`) tracks `SequenceId` dependencies in
//!   `DEFAULT` expressions and views.
//! - `TRUNCATE` and `ALTER COLUMN TYPE` after `DROP COLUMN` preserve remapped `ColumnId`s in
//!   `CHECK` constraints across reopen.

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{CompiledTableConstraints, execute_sql};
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
fn alter_type_rename_and_rename_value_keep_check_default_and_pg_catalog_valid() {
    let (vfs, engine) = open_sim(0xd5_2701);
    execute_sql(&engine, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE journal (
            id SERIAL PRIMARY KEY,
            m mood NOT NULL DEFAULT 'happy',
            m2 mood NOT NULL DEFAULT 'ok'::mood,
            tags mood[] NOT NULL DEFAULT '{sad,happy}'::mood[],
            CONSTRAINT chk_in CHECK (m IN ('ok', 'happy')),
            CONSTRAINT chk_neq CHECK (m <> 'sad'::mood),
            CONSTRAINT chk_case CHECK (CASE WHEN m = 'happy' THEN m2 <> 'sad' ELSE true END),
            CONSTRAINT chk_row_cmp CHECK ((m, m2) <> ('sad', 'sad')),
            CONSTRAINT chk_row_in CHECK ((m, m2) IN (('happy', 'ok'), ('ok', 'happy'), ('happy', 'happy'))),
            CONSTRAINT chk_arr CHECK (tags = '{sad,happy}'::mood[])
        )",
    )
    .unwrap();

    execute_sql(&engine, "INSERT INTO journal DEFAULT VALUES").unwrap();

    // Rename both an enum value and the enum type itself.
    execute_sql(
        &engine,
        "ALTER TYPE mood RENAME VALUE 'happy' TO 'ecstatic'",
    )
    .unwrap();
    execute_sql(&engine, "ALTER TYPE mood RENAME TO feeling").unwrap();

    // Subsequent INSERT with DEFAULT, explicit new label, and UPDATE SET = DEFAULT must all work.
    execute_sql(&engine, "INSERT INTO journal DEFAULT VALUES").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO journal (m, m2, tags) VALUES ('ok', 'ecstatic', '{sad,ecstatic}')",
    )
    .unwrap();
    execute_sql(
        &engine,
        "UPDATE journal SET m = DEFAULT, m2 = DEFAULT WHERE id = 3",
    )
    .unwrap();

    // CHECK violations must still fail with CheckViolation (23514) using the bound EnumVal.
    let err = execute_sql(
        &engine,
        "INSERT INTO journal (m, m2, tags) VALUES ('sad', 'ok', '{sad,ecstatic}')",
    )
    .expect_err("sad must violate chk_in / chk_neq");
    assert!(matches!(err, Error::CheckViolation { .. }), "got {err:?}");

    let err_row_in = execute_sql(
        &engine,
        "INSERT INTO journal (m, m2, tags) VALUES ('ok', 'ok', '{sad,ecstatic}')",
    )
    .expect_err("(ok, ok) must violate chk_row_in");
    assert!(
        matches!(err_row_in, Error::CheckViolation { .. }),
        "got {err_row_in:?}"
    );

    // pg_catalog and information_schema must deparse the current type and label names.
    let condefs = query_rows(
        &engine,
        "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contype = 'c' ORDER BY conname",
    );
    assert_eq!(condefs.len(), 6);
    for row in &condefs {
        let def_str = match &row[1] {
            Value::Text(s) => &**s,
            other => panic!("expected text, got {other:?}"),
        };
        assert!(
            !def_str.contains("happy"),
            "stale enum label leaked in pg_get_constraintdef: {def_str}"
        );
        assert!(
            !def_str.contains("mood"),
            "stale enum type name leaked in pg_get_constraintdef: {def_str}"
        );
    }

    let defaults = query_rows(
        &engine,
        "SELECT column_name, column_default FROM information_schema.columns
         WHERE table_name = 'journal' AND column_name IN ('m', 'm2', 'tags')
         ORDER BY column_name",
    );
    for row in &defaults {
        let def_str = match &row[1] {
            Value::Text(s) => &**s,
            other => panic!("expected text default, got {other:?}"),
        };
        assert!(
            !def_str.contains("happy") && !def_str.contains("mood"),
            "stale enum name/label leaked in column_default: {def_str}"
        );
        assert!(
            def_str.contains("feeling"),
            "expected renamed type 'feeling' in column_default: {def_str}"
        );
    }

    // Verify across WAL reopen and after checkpoint + reopen.
    // Note: the two failed CHECK inserts above still advanced the non-transactional SERIAL
    // sequence (ids 4 and 5), so the next inserted row receives id = 6.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    execute_sql(&engine, "INSERT INTO journal DEFAULT VALUES").unwrap();
    let rows = query_rows(
        &engine,
        "SELECT id, m::text, m2::text FROM journal ORDER BY id",
    );
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[3],
        vec![Value::Int32(6), Value::text("ecstatic"), Value::text("ok"),]
    );

    engine.checkpoint().unwrap();
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    execute_sql(&engine, "INSERT INTO journal DEFAULT VALUES").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT count(*) FROM journal"),
        vec![vec![Value::Int64(5)]]
    );
}

#[test]
fn fk_set_default_and_compiled_constraints_survive_enum_rename() {
    let (_vfs, engine) = open_sim(0xd5_2702);
    execute_sql(
        &engine,
        "CREATE TYPE status AS ENUM ('open', 'closed', 'archived')",
    )
    .unwrap();
    execute_sql(&engine, "CREATE TABLE parents (s status PRIMARY KEY)").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE items (
            id INT PRIMARY KEY,
            s status NOT NULL DEFAULT 'open'::status REFERENCES parents(s) ON DELETE SET DEFAULT,
            CONSTRAINT chk_s CHECK (s IN ('open', 'closed'))
        )",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO parents VALUES ('open'), ('closed')").unwrap();
    execute_sql(&engine, "INSERT INTO items VALUES (1, 'closed')").unwrap();

    execute_sql(&engine, "ALTER TYPE status RENAME VALUE 'open' TO 'active'").unwrap();
    execute_sql(&engine, "ALTER TYPE status RENAME TO item_state").unwrap();

    // Deleting 'closed' triggers FK ON DELETE SET DEFAULT -> sets items.s = 'active' and passes CHECK.
    execute_sql(&engine, "DELETE FROM parents WHERE s = 'closed'").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, s::text FROM items"),
        vec![vec![Value::Int32(1), Value::text("active")]]
    );

    // CompiledTableConstraints (used by COPY FROM STDIN) evaluates bound CatalogExpr directly.
    let ro = engine.begin_read_only();
    let tid = ro
        .table(&rizzdb_core::ObjectName::in_public("items"))
        .unwrap();
    let def = ro.table_def(tid).unwrap();
    let compiled = CompiledTableConstraints::compile_for_txn(&ro, &def).unwrap();
    let res = ro.eval_resources();
    let s_cid = rizzdb_core::ColumnId::new(1);
    let def_val = compiled.eval_default(&def, s_cid, &res).unwrap();
    let row = compiled
        .finalize_insert_row(&def, vec![Value::Int32(2), def_val], &res)
        .unwrap();
    assert_eq!(row.values().len(), 2);
}

#[test]
fn drop_type_restrict_and_cascade_track_check_default_and_index_enum_deps() {
    let (vfs, engine) = open_sim(0xd5_2703);
    execute_sql(&engine, "CREATE TYPE tag_chk AS ENUM ('a', 'b')").unwrap();
    execute_sql(&engine, "CREATE TYPE tag_def AS ENUM ('x', 'y')").unwrap();
    execute_sql(&engine, "CREATE TYPE tag_idx AS ENUM ('p', 'q')").unwrap();

    // Table has NO column of those enum types; references exist only inside CHECK, DEFAULT, and INDEX.
    execute_sql(
        &engine,
        "CREATE TABLE plain (
            id INT PRIMARY KEY,
            label TEXT DEFAULT ('x'::tag_def)::text,
            CONSTRAINT chk_tag CHECK ('a'::tag_chk = 'a'::tag_chk)
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE INDEX idx_tag ON plain (id) WHERE 'p'::tag_idx = 'p'::tag_idx",
    )
    .unwrap();

    for ty in ["tag_chk", "tag_def", "tag_idx"] {
        let err = execute_sql(&engine, &format!("DROP TYPE {ty}"))
            .expect_err(&format!("DROP TYPE {ty} RESTRICT must fail with 2BP01"));
        assert!(
            matches!(err, Error::DependentObjectsStillExist { .. }),
            "expected DependentObjectsStillExist for {ty}, got {err:?}"
        );
    }

    // CASCADE must cleanly drop dependent CHECK, DEFAULT, and partial index.
    execute_sql(&engine, "DROP TYPE tag_chk CASCADE").unwrap();
    execute_sql(&engine, "DROP TYPE tag_def CASCADE").unwrap();
    execute_sql(&engine, "DROP TYPE tag_idx CASCADE").unwrap();

    execute_sql(&engine, "INSERT INTO plain (id) VALUES (1)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, label FROM plain"),
        vec![vec![Value::Int32(1), Value::Null]]
    );

    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    assert_eq!(
        query_rows(&engine, "SELECT id, label FROM plain"),
        vec![vec![Value::Int32(1), Value::Null]]
    );
}

#[test]
fn sequence_id_dependencies_and_column_remap_across_truncate_and_alter_type() {
    let (vfs, engine) = open_sim(0xd5_2704);
    execute_sql(&engine, "CREATE SEQUENCE custom_seq START 10").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE ledger (
            pad TEXT,
            id INT PRIMARY KEY DEFAULT nextval('custom_seq'),
            amount INT NOT NULL,
            CONSTRAINT chk_amount CHECK (amount > 0)
        )",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE VIEW v_next AS SELECT nextval('custom_seq') AS n",
    )
    .unwrap();

    // DROP SEQUENCE RESTRICT must fail because both ledger.id DEFAULT and v_next reference its SequenceId.
    let err = execute_sql(&engine, "DROP SEQUENCE custom_seq")
        .expect_err("DROP SEQUENCE RESTRICT must reject dependent DEFAULT/VIEW");
    assert!(
        matches!(err, Error::DependentObjectsStillExist { .. }),
        "got {err:?}"
    );

    // Drop leading column `pad`, then TRUNCATE (compacts ColumnIds) and verify CHECK + DEFAULT survived.
    execute_sql(&engine, "ALTER TABLE ledger DROP COLUMN pad").unwrap();
    execute_sql(&engine, "TRUNCATE TABLE ledger").unwrap();

    let err_chk = execute_sql(&engine, "INSERT INTO ledger (amount) VALUES (-5)")
        .expect_err("remapped CHECK (amount > 0) must still reject -5 after TRUNCATE");
    assert!(
        matches!(err_chk, Error::CheckViolation { .. }),
        "got {err_chk:?}"
    );

    // Failed CHECK insert consumed value 10 from non-transactional custom_seq, so next gets 11.
    execute_sql(&engine, "INSERT INTO ledger (amount) VALUES (42)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, amount FROM ledger"),
        vec![vec![Value::Int32(11), Value::Int32(42)]]
    );

    // ALTER COLUMN TYPE after DROP COLUMN must preserve remapped CHECK and reject invalid rows.
    execute_sql(
        &engine,
        "ALTER TABLE ledger ALTER COLUMN amount TYPE BIGINT",
    )
    .unwrap();
    let err_chk2 = execute_sql(&engine, "INSERT INTO ledger (amount) VALUES (0)")
        .expect_err("CHECK (amount > 0) must reject 0 after ALTER COLUMN TYPE");
    assert!(
        matches!(err_chk2, Error::CheckViolation { .. }),
        "got {err_chk2:?}"
    );
    // Failed CHECK insert consumed 12; next inserts receive 13 and 14.
    execute_sql(&engine, "INSERT INTO ledger (amount) VALUES (100)").unwrap();

    // Reopen and verify WAL recovery preserves SequenceId default and remapped CHECK.
    drop(engine);
    let engine = reopen_sim(Arc::clone(&vfs));
    execute_sql(&engine, "INSERT INTO ledger (amount) VALUES (200)").unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, amount FROM ledger ORDER BY id"),
        vec![
            vec![Value::Int32(11), Value::Int64(42)],
            vec![Value::Int32(13), Value::Int64(100)],
            vec![Value::Int32(14), Value::Int64(200)],
        ]
    );

    // DROP SEQUENCE CASCADE drops both dependent view and column default cleanly.
    execute_sql(&engine, "DROP SEQUENCE custom_seq CASCADE").unwrap();
    assert!(execute_sql(&engine, "SELECT * FROM v_next").is_err());
    let err_no_def = execute_sql(&engine, "INSERT INTO ledger (amount) VALUES (300)")
        .expect_err("PK column id has no default after DROP SEQUENCE CASCADE");
    assert!(
        matches!(err_no_def, Error::NullViolation { .. }),
        "got {err_no_def:?}"
    );
}
