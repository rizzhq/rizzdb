//! End-to-end tests for partial and expression ordered indexes (`docs/internals/indexes-and-segments.md`):
//! syntax, `42P17`/`0A000`/`42804` validation, predicate-first maintenance, uniqueness transitions,
//! planner 3VL implication & expression matching (`EXPLAIN` + full-scan parity), `ON CONFLICT`
//! inference, `pg_catalog`/`information_schema`/FK exclusion, `ALTER TABLE` (`RENAME`/`DROP`/
//! `ALTER TYPE`), `TRUNCATE`, out-of-row blobs, WAL/checkpoint v14 reopen, and `VERIFY`.

use std::sync::Arc;

use rizzdb_core::{Error, QueryErrorKind, SchemaErrorKind, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    SessionGucs, SqlResult, SqlSession, Statement, execute_sql, execute_sql_in_txn, prepare_sql,
};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

fn exec(engine: &Engine, sql: &str) {
    execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}"));
}

fn explain_text(engine: &Engine, sql: &str) -> String {
    match execute_sql(engine, &format!("EXPLAIN {sql}"))
        .unwrap_or_else(|e| panic!("EXPLAIN failed: {sql}\nerror: {e}"))
    {
        SqlResult::Explain(plan) => plan,
        other => panic!("expected Explain for {sql}, got {other:?}"),
    }
}

fn verify_clean(engine: &Engine) {
    let report = engine
        .verify(rizzdb_txn::VerifyOptions::default())
        .expect("verify");
    assert!(
        report.findings.is_empty(),
        "expected clean VERIFY, got findings: {:?}",
        report.findings
    );
}

#[test]
fn partial_unique_soft_delete_transitions_mvcc_and_verify_row_and_column() {
    for (idx, storage) in ["row", "column"].into_iter().enumerate() {
        let vfs = Arc::new(SimVfs::new(9100 + idx as u64));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        exec(
            &engine,
            &format!(
                "CREATE TABLE users (id INT PRIMARY KEY, email TEXT NOT NULL, deleted_at INT) \
                 WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "INSERT INTO users VALUES (1, 'a@ex.com', NULL), (2, 'a@ex.com', 10), (3, 'a@ex.com', 20)",
        );
        exec(
            &engine,
            "CREATE UNIQUE INDEX idx_users_active_email ON users (email) WHERE deleted_at IS NULL",
        );
        wait_ordered_indexes_ready(&engine, "users");

        // Duplicate active email fails with UniqueViolation (23505).
        let dup = execute_sql(&engine, "INSERT INTO users VALUES (4, 'a@ex.com', NULL)");
        assert!(
            matches!(dup, Err(Error::UniqueViolation { .. })),
            "storage={storage}: expected UniqueViolation, got {dup:?}"
        );

        // Another soft-deleted row with the same email succeeds.
        exec(&engine, "INSERT INTO users VALUES (4, 'a@ex.com', 30)");

        // Soft-deleting row 1 (`TRUE -> FALSE` via partial-column Patch touching ONLY predicate col)
        // frees uniqueness so row 5 can claim 'a@ex.com'.
        exec(&engine, "UPDATE users SET deleted_at = 40 WHERE id = 1");
        exec(&engine, "INSERT INTO users VALUES (5, 'a@ex.com', NULL)");

        // Restoring row 1 (`FALSE -> TRUE`) must fail because row 5 now holds 'a@ex.com'.
        let restore = execute_sql(&engine, "UPDATE users SET deleted_at = NULL WHERE id = 1");
        assert!(
            matches!(restore, Err(Error::UniqueViolation { .. })),
            "storage={storage}: expected UniqueViolation on restore, got {restore:?}"
        );

        // MVCC uncommitted own-write overlay sees both inserts and predicate transitions.
        {
            let mut tx = engine.begin();
            execute_sql_in_txn(
                &mut tx,
                "INSERT INTO users VALUES (6, 'b@ex.com', NULL), (7, 'c@ex.com', 99)",
            )
            .unwrap();
            let got = match execute_sql_in_txn(
                &mut tx,
                "SELECT id FROM users WHERE deleted_at IS NULL AND email = 'b@ex.com'",
            )
            .unwrap()
            {
                SqlResult::Query(rs) => rs.to_rows(),
                other => panic!("unexpected: {other:?}"),
            };
            assert_eq!(got, vec![vec![Value::Int32(6)]]);
            drop(tx);
        }

        // Predicate-first evaluation: excluded rows never evaluate dangerous key expression `100 / x`.
        exec(
            &engine,
            &format!("CREATE TABLE inv (id INT PRIMARY KEY, x INT) WITH (storage = '{storage}')"),
        );
        exec(
            &engine,
            "INSERT INTO inv VALUES (1, 0), (2, NULL), (3, 5), (4, 10)",
        );
        exec(
            &engine,
            "CREATE INDEX idx_inv_pos ON inv ((100 / x)) WHERE x > 0",
        );
        wait_ordered_indexes_ready(&engine, "inv");
        exec(&engine, "INSERT INTO inv VALUES (5, 0), (6, 20)");
        assert_eq!(
            query_rows(&engine, "SELECT id FROM inv WHERE x > 0 AND (100 / x) = 20"),
            vec![vec![Value::Int32(3)]]
        );

        verify_clean(&engine);
        engine.checkpoint().unwrap();
        engine.close().unwrap();

        // Reopen (v14 WAL/checkpoint replay) preserves partial & expression indexes and VERIFY stays clean.
        let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
        let dup2 = execute_sql(&reopened, "INSERT INTO users VALUES (9, 'a@ex.com', NULL)");
        assert!(matches!(dup2, Err(Error::UniqueViolation { .. })));
        exec(&reopened, "INSERT INTO users VALUES (9, 'a@ex.com', 50)");
        assert_eq!(
            query_rows(
                &reopened,
                "SELECT id FROM inv WHERE x > 0 AND (100 / x) = 5"
            ),
            vec![vec![Value::Int32(6)]]
        );
        verify_clean(&reopened);
        reopened.close().unwrap();
    }
}

#[test]
fn expression_indexes_uniqueness_explain_order_by_and_col_normalization() {
    let vfs = Arc::new(SimVfs::new(9105));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    exec(
        &engine,
        "CREATE TABLE accounts (id INT PRIMARY KEY, email TEXT, a INT, b INT)",
    );
    for i in 1..=200 {
        exec(
            &engine,
            &format!(
                "INSERT INTO accounts VALUES ({i}, 'User{i}@Example.COM', {i}, {})",
                i * 2
            ),
        );
    }
    exec(
        &engine,
        "CREATE UNIQUE INDEX idx_acc_lower_email ON accounts USING btree (lower(email))",
    );
    exec(
        &engine,
        "CREATE INDEX idx_acc_sum_desc ON accounts ((a + b) DESC)",
    );
    exec(&engine, "CREATE INDEX idx_acc_norm_a ON accounts ((a))");
    wait_ordered_indexes_ready(&engine, "accounts");

    // Case-insensitive uniqueness rejects 'user1@example.com'.
    let dup = execute_sql(
        &engine,
        "INSERT INTO accounts VALUES (999, 'user1@example.com', 1, 1)",
    );
    assert!(matches!(dup, Err(Error::UniqueViolation { .. })));

    // Multiple NULLs are allowed in unique expression index.
    exec(&engine, "INSERT INTO accounts VALUES (998, NULL, 0, 0)");
    exec(&engine, "INSERT INTO accounts VALUES (999, NULL, 0, 0)");

    // Expression equality lookup uses `idx_acc_lower_email`.
    let q_email = "SELECT id FROM accounts WHERE lower(email) = 'user42@example.com'";
    let plan = explain_text(&engine, q_email);
    assert!(
        plan.contains("idx_acc_lower_email"),
        "expected idx_acc_lower_email in EXPLAIN:\n{plan}"
    );
    assert_eq!(query_rows(&engine, q_email), vec![vec![Value::Int32(42)]]);

    // Arithmetic expression lookup and `ORDER BY (a + b) DESC LIMIT 3` use `idx_acc_sum_desc`.
    let q_sum = "SELECT id, (a + b) AS s FROM accounts WHERE (a + b) = 300";
    let plan_sum = explain_text(&engine, q_sum);
    assert!(
        plan_sum.contains("idx_acc_sum_desc"),
        "expected idx_acc_sum_desc in EXPLAIN:\n{plan_sum}"
    );
    assert_eq!(
        query_rows(&engine, q_sum),
        vec![vec![Value::Int32(100), Value::Int32(300)]]
    );

    // `ORDER BY (a + b) DESC NULLS LAST LIMIT 3` matches `idx_acc_sum_desc`'s native NULLS LAST order.
    let q_top_nl = "SELECT id FROM accounts ORDER BY (a + b) DESC NULLS LAST LIMIT 3";
    let plan_top_nl = explain_text(&engine, q_top_nl);
    assert!(
        plan_top_nl.contains("idx_acc_sum_desc"),
        "expected idx_acc_sum_desc for ORDER BY expr DESC NULLS LAST LIMIT:\n{plan_top_nl}"
    );
    assert_eq!(
        query_rows(&engine, q_top_nl),
        vec![
            vec![Value::Int32(200)],
            vec![Value::Int32(199)],
            vec![Value::Int32(198)],
        ]
    );

    // Bounded `WHERE (a + b) > 0 ORDER BY (a + b) DESC LIMIT 3` excludes NULLs so uses `idx_acc_sum_desc`!
    let q_top_bounded = "SELECT id FROM accounts WHERE (a + b) > 0 ORDER BY (a + b) DESC LIMIT 3";
    let plan_top_bounded = explain_text(&engine, q_top_bounded);
    assert!(
        plan_top_bounded.contains("idx_acc_sum_desc"),
        "expected idx_acc_sum_desc for bounded ORDER BY expr DESC LIMIT:\n{plan_top_bounded}"
    );
    assert_eq!(
        query_rows(&engine, q_top_bounded),
        vec![
            vec![Value::Int32(200)],
            vec![Value::Int32(199)],
            vec![Value::Int32(198)],
        ]
    );

    // Soundness check: unbounded `DESC` (NULLS FIRST) on a nullable expression index MUST return NULL first!
    exec(&engine, "INSERT INTO accounts VALUES (1000, NULL, NULL, 1)");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM accounts ORDER BY (a + b) DESC LIMIT 1"
        ),
        vec![vec![Value::Int32(1000)]]
    );

    // Normalized `(a)` index has non-zero `indkey` and `indexprs IS NULL`.
    let norm_meta = query_rows(
        &engine,
        "SELECT i.indkey::text, i.indexprs \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname = 'idx_acc_norm_a'",
    );
    assert_eq!(norm_meta.len(), 1);
    assert_eq!(norm_meta[0][0], Value::text("[0:0]={3}")); // `a` is 3rd live column (id=1, email=2, a=3)
    assert_eq!(norm_meta[0][1], Value::Null);

    verify_clean(&engine);
    engine.close().unwrap();
}

#[test]
fn partial_index_planner_3vl_implication_positive_and_negative_soundness() {
    let vfs = Arc::new(SimVfs::new(9105));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    exec(
        &engine,
        "CREATE TABLE orders (id INT PRIMARY KEY, amount INT, status TEXT, active BOOL)",
    );
    for i in 1..=300 {
        let amount = if i <= 250 { -i } else { i };
        let status = if i % 10 == 0 { "open" } else { "closed" };
        let active = i > 280;
        exec(
            &engine,
            &format!("INSERT INTO orders VALUES ({i}, {amount}, '{status}', {active})"),
        );
    }
    exec(&engine, "INSERT INTO orders VALUES (301, NULL, NULL, NULL)");
    exec(
        &engine,
        "CREATE INDEX idx_orders_pos_amt ON orders (amount) WHERE amount > 0",
    );
    exec(
        &engine,
        "CREATE INDEX idx_orders_active ON orders (id) WHERE active = true",
    );
    exec(
        &engine,
        "CREATE INDEX idx_orders_nonnull_status ON orders (status) WHERE status IS NOT NULL",
    );
    wait_ordered_indexes_ready(&engine, "orders");

    // POSITIVE: tighter range `amount > 290` implies `amount > 0`, and residual filter is preserved!
    let q_pos = "SELECT id FROM orders WHERE amount > 290 ORDER BY id";
    let plan_pos = explain_text(&engine, q_pos);
    assert!(
        plan_pos.contains("idx_orders_pos_amt"),
        "expected idx_orders_pos_amt in EXPLAIN:\n{plan_pos}"
    );
    assert_eq!(query_rows(&engine, q_pos).len(), 10);

    // POSITIVE: boolean shorthand `WHERE active` implies `WHERE active = true`.
    let q_act = "SELECT id FROM orders WHERE active ORDER BY id";
    let plan_act = explain_text(&engine, q_act);
    assert!(
        plan_act.contains("idx_orders_active"),
        "expected idx_orders_active in EXPLAIN:\n{plan_act}"
    );
    assert_eq!(query_rows(&engine, q_act).len(), 20);

    // POSITIVE: strict equality `status = 'open'` implies `status IS NOT NULL`.
    let q_stat = "SELECT COUNT(*) FROM orders WHERE status = 'open'";
    let plan_stat = explain_text(&engine, q_stat);
    assert!(
        plan_stat.contains("idx_orders_nonnull_status"),
        "expected idx_orders_nonnull_status in EXPLAIN:\n{plan_stat}"
    );
    assert_eq!(query_rows(&engine, q_stat), vec![vec![Value::Int64(30)]]);

    // NEGATIVE (3VL soundness): weaker range `amount > -10` MUST NOT use `WHERE amount > 0`!
    let q_weak = "SELECT COUNT(*) FROM orders WHERE amount > -10";
    let plan_weak = explain_text(&engine, q_weak);
    assert!(
        !plan_weak.contains("idx_orders_pos_amt"),
        "weaker filter must NOT use idx_orders_pos_amt:\n{plan_weak}"
    );
    assert_eq!(query_rows(&engine, q_weak), vec![vec![Value::Int64(59)]]);

    // NEGATIVE: disjunction `amount > 290 OR active = false` MUST NOT use `WHERE amount > 0`!
    let q_or = "SELECT COUNT(*) FROM orders WHERE amount > 290 OR active = false";
    let plan_or = explain_text(&engine, q_or);
    assert!(
        !plan_or.contains("idx_orders_pos_amt"),
        "disjunction must NOT use idx_orders_pos_amt:\n{plan_or}"
    );
    assert_eq!(query_rows(&engine, q_or), vec![vec![Value::Int64(290)]]);

    // NEGATIVE: `SELECT MIN(amount), MAX(amount) FROM orders` MUST NOT use partial index!
    assert_eq!(
        query_rows(&engine, "SELECT MIN(amount), MAX(amount) FROM orders"),
        vec![vec![Value::Int32(-250), Value::Int32(300)]]
    );

    // NEGATIVE: `WHERE status IS NULL` MUST NOT use `WHERE status IS NOT NULL`!
    let q_null = "SELECT id FROM orders WHERE status IS NULL";
    let plan_null = explain_text(&engine, q_null);
    assert!(!plan_null.contains("idx_orders_nonnull_status"));
    assert_eq!(query_rows(&engine, q_null), vec![vec![Value::Int32(301)]]);

    engine.close().unwrap();
}

#[test]
fn immutability_42p17_include_0a000_and_datatype_42804_guards() {
    let vfs = Arc::new(SimVfs::new(9105));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    exec(&engine, "CREATE TYPE mood AS ENUM ('happy', 'sad')");
    exec(&engine, "CREATE SEQUENCE s1");
    exec(
        &engine,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, txt TEXT, ts TIMESTAMP, tstz TIMESTAMPTZ, m mood)",
    );

    let assert_42p17 = |sql: &str| {
        let err = execute_sql(&engine, sql).expect_err(&format!("expected 42P17 for: {sql}"));
        assert!(
            matches!(
                err,
                Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidObjectDefinition,
                    ..
                }
            ),
            "expected InvalidObjectDefinition (42P17) for `{sql}`, got {err:?}"
        );
    };

    // Volatile / stable functions
    assert_42p17("CREATE INDEX i_now ON t (now())");
    assert_42p17("CREATE INDEX i_rand ON t (random())");
    assert_42p17("CREATE INDEX i_cdate ON t (a) WHERE ts > CURRENT_DATE");
    assert_42p17("CREATE INDEX i_seq ON t (nextval('s1'))");
    // Session-timezone casts & functions
    assert_42p17("CREATE INDEX i_tz1 ON t ((ts::timestamptz))");
    assert_42p17("CREATE INDEX i_tz2 ON t ((tstz::date))");
    assert_42p17("CREATE INDEX i_tz3 ON t ((tstz::text))");
    assert_42p17("CREATE INDEX i_tz4 ON t (date_trunc('day', tstz))");
    // EnumDef label cast
    assert_42p17("CREATE INDEX i_enum_txt ON t ((m::text))");
    // Subqueries, aggregates, window functions, parameters
    assert_42p17("CREATE INDEX i_subq ON t ((SELECT 1))");
    assert_42p17("CREATE INDEX i_agg ON t (count(a))");
    assert_42p17("CREATE INDEX i_win ON t ((row_number() OVER ()))");
    assert_42p17("CREATE INDEX i_param ON t ((a + $1))");
    assert_42p17("CREATE INDEX i_param_p ON t (a) WHERE a > $1");

    // INCLUDE rejected with 0A000 (`Error::Unsupported`).
    for sql in [
        "CREATE INDEX i_inc1 ON t (a) INCLUDE (txt)",
        "CREATE INDEX i_inc2 ON t (a) INCLUDE ((a + 1))",
        "CREATE INDEX i_bm_p ON t USING BITMAP (a) WHERE a > 0",
        "CREATE INDEX i_fts_e ON t USING FULLTEXT (lower(txt))",
    ] {
        let err = execute_sql(&engine, sql).expect_err(&format!("expected 0A000 for: {sql}"));
        assert!(
            matches!(err, Error::Unsupported { .. }),
            "expected Unsupported (0A000) for `{sql}`, got {err:?}"
        );
    }

    // Non-boolean WHERE predicate rejected with DatatypeMismatch (42804).
    let err_bool = execute_sql(&engine, "CREATE INDEX i_nonbool ON t (a) WHERE a + 1").unwrap_err();
    assert!(
        matches!(
            err_bool,
            Error::InvalidQuery {
                kind: QueryErrorKind::DatatypeMismatch,
                ..
            }
        ),
        "expected DatatypeMismatch (42804), got {err_bool:?}"
    );

    engine.close().unwrap();
}

#[test]
fn on_conflict_partial_and_expression_unique_indexes() {
    let vfs = Arc::new(SimVfs::new(9105));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    exec(
        &engine,
        "CREATE TABLE members (id INT PRIMARY KEY, email TEXT NOT NULL, active BOOL NOT NULL, hits INT NOT NULL)",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX idx_members_active_lower_email \
         ON members (lower(email)) WHERE active = true",
    );
    wait_ordered_indexes_ready(&engine, "members");

    exec(
        &engine,
        "INSERT INTO members VALUES (1, 'Alice@Ex.com', true, 1), (2, 'Alice@Ex.com', false, 1)",
    );

    // Targeted ON CONFLICT without matching WHERE must fail with 42P10.
    let no_pred = execute_sql(
        &engine,
        "INSERT INTO members VALUES (3, 'alice@ex.com', true, 5) \
         ON CONFLICT (lower(email)) DO UPDATE SET hits = members.hits + EXCLUDED.hits",
    );
    assert!(
        matches!(
            no_pred,
            Err(Error::InvalidQuery {
                kind: QueryErrorKind::InvalidColumnReference,
                ..
            })
        ),
        "expected 42P10 without matching WHERE, got {no_pred:?}"
    );

    // Targeted ON CONFLICT with matching expression & implied predicate updates row 1!
    exec(
        &engine,
        "INSERT INTO members VALUES (3, 'ALICE@EX.COM', true, 5) \
         ON CONFLICT (lower(email)) WHERE active DO UPDATE SET hits = members.hits + EXCLUDED.hits",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, hits FROM members ORDER BY id"),
        vec![
            vec![Value::Int32(1), Value::Int32(6)],
            vec![Value::Int32(2), Value::Int32(1)],
        ]
    );

    // Inserting an inactive row with the same email does NOT conflict with the partial index.
    exec(
        &engine,
        "INSERT INTO members VALUES (3, 'alice@ex.com', false, 9) \
         ON CONFLICT (lower(email)) WHERE active DO UPDATE SET hits = 999",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, active, hits FROM members WHERE id = 3"),
        vec![vec![Value::Int32(3), Value::Bool(false), Value::Int32(9)]]
    );

    // Untargeted `ON CONFLICT DO NOTHING` enforces the partial expression unique index too.
    exec(
        &engine,
        "INSERT INTO members VALUES (4, 'aLiCe@eX.cOm', true, 100) ON CONFLICT DO NOTHING",
    );
    assert_eq!(
        query_rows(&engine, "SELECT COUNT(*) FROM members"),
        vec![vec![Value::Int64(3)]]
    );

    verify_clean(&engine);
    engine.close().unwrap();
}

#[test]
fn pg_catalog_reflection_fk_exclusion_alter_table_truncate_and_blobs() {
    let vfs = Arc::new(SimVfs::new(9105));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    exec(
        &engine,
        "CREATE TABLE items (id INT PRIMARY KEY, email TEXT, code INT, flag BOOL)",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX idx_items_partial ON items (email) WHERE flag = true",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX idx_items_expr ON items (lower(email), (code + 1) DESC)",
    );
    wait_ordered_indexes_ready(&engine, "items");

    // `pg_index`: indkey has 0 for expression keys, indoption uses 0x0003 (DESC | NULLS_FIRST)
    // in PG int2vector space-separated wire format, indexprs & indpred populated, pg_get_expr works.
    let pg_ix = query_rows(
        &engine,
        "SELECT c.relname, i.indkey::text, i.indoption, \
                pg_get_expr(i.indexprs, i.indrelid), pg_get_expr(i.indpred, i.indrelid), \
                pg_get_indexdef(i.indexrelid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname IN ('idx_items_partial', 'idx_items_expr') \
         ORDER BY c.relname",
    );
    assert_eq!(pg_ix.len(), 2);
    // idx_items_expr: both keys are expressions -> indkey = "[0:1]={0,0}", indoption = "0 3"
    assert_eq!(pg_ix[0][0], Value::text("idx_items_expr"));
    assert_eq!(pg_ix[0][1], Value::text("[0:1]={0,0}"));
    assert_eq!(pg_ix[0][2], Value::text("0 3"));
    assert!(
        matches!(&pg_ix[0][3], Value::Text(s) if s.contains("lower(email)") && s.contains("code + 1"))
    );
    assert_eq!(pg_ix[0][4], Value::Null);
    assert!(
        matches!(&pg_ix[0][5], Value::Text(s) if s.contains("UNIQUE INDEX idx_items_expr") && s.contains("DESC"))
    );

    // idx_items_partial: plain col email (attnum 2), indpred populated, indexprs NULL
    assert_eq!(pg_ix[1][0], Value::text("idx_items_partial"));
    assert_eq!(pg_ix[1][1], Value::text("[0:0]={2}"));
    assert_eq!(pg_ix[1][2], Value::text("0"));
    assert_eq!(pg_ix[1][3], Value::Null);
    assert!(matches!(&pg_ix[1][4], Value::Text(s) if s.contains("flag")));
    assert!(matches!(&pg_ix[1][5], Value::Text(s) if s.contains("WHERE")));

    // Partial & expression unique indexes MUST NOT appear in pg_constraint or information_schema.
    let u_cons = query_rows(
        &engine,
        "SELECT conname FROM pg_constraint WHERE contype = 'u'",
    );
    assert!(
        u_cons.is_empty(),
        "unexpected UNIQUE constraints: {u_cons:?}"
    );
    let info_u = query_rows(
        &engine,
        "SELECT constraint_name FROM information_schema.table_constraints WHERE constraint_type = 'UNIQUE'",
    );
    assert!(
        info_u.is_empty(),
        "unexpected info_schema UNIQUE: {info_u:?}"
    );

    // FK targeting a partial unique index MUST be rejected.
    assert!(
        execute_sql(
            &engine,
            "CREATE TABLE refs_bad (id INT PRIMARY KEY, e TEXT REFERENCES items(email))"
        )
        .is_err()
    );

    // RENAME COLUMN preserves ColumnId-bound expressions & predicates in pg_get_indexdef!
    exec(&engine, "ALTER TABLE items RENAME COLUMN email TO mail");
    let renamed_def = query_rows(
        &engine,
        "SELECT pg_get_indexdef(c.oid) FROM pg_class c WHERE c.relname = 'idx_items_expr'",
    );
    assert!(
        matches!(&renamed_def[0][0], Value::Text(s) if s.contains("lower(mail)")),
        "expected lower(mail) after RENAME COLUMN, got {renamed_def:?}"
    );

    // ALTER COLUMN TYPE: compatible change succeeds & rebuilds; incompatible fails atomically.
    exec(&engine, "INSERT INTO items VALUES (1, 'AbC', 10, true)");
    exec(&engine, "ALTER TABLE items ALTER COLUMN code TYPE BIGINT");
    assert_eq!(
        query_rows(&engine, "SELECT id FROM items WHERE (code + 1) = 11"),
        vec![vec![Value::Int32(1)]]
    );
    assert!(
        execute_sql(
            &engine,
            "ALTER TABLE items ALTER COLUMN mail TYPE INT USING 1"
        )
        .is_err()
    );
    // Table & data remain intact after failed ALTER COLUMN TYPE.
    assert_eq!(
        query_rows(&engine, "SELECT mail FROM items WHERE id = 1"),
        vec![vec![Value::text("AbC")]]
    );

    // TRUNCATE preserves partial and expression indexes.
    exec(&engine, "TRUNCATE TABLE items");
    exec(&engine, "INSERT INTO items VALUES (1, 'Foo', 5, true)");
    assert!(
        execute_sql(&engine, "INSERT INTO items VALUES (2, 'foo', 5, false)").is_err(),
        "expression unique index must survive TRUNCATE"
    );

    // DROP COLUMN referenced only by partial predicate fails without CASCADE, succeeds with CASCADE.
    assert!(matches!(
        execute_sql(&engine, "ALTER TABLE items DROP COLUMN flag"),
        Err(Error::ColumnInUse { .. })
    ));
    exec(&engine, "ALTER TABLE items DROP COLUMN flag CASCADE");
    let rem_ixs = query_rows(
        &engine,
        "SELECT indexname FROM pg_indexes WHERE tablename = 'items' ORDER BY indexname",
    );
    assert!(
        !rem_ixs
            .iter()
            .any(|r| r[0] == Value::text("idx_items_partial")),
        "CASCADE should have dropped idx_items_partial: {rem_ixs:?}"
    );

    // Out-of-row blobs (>4 KiB): excluded partial row skips key-len check, and left(body, 16) works.
    exec(
        &engine,
        "CREATE TABLE docs (id INT PRIMARY KEY, body TEXT NOT NULL, active BOOL NOT NULL)",
    );
    exec(
        &engine,
        "CREATE INDEX idx_docs_active_body ON docs (body) WHERE active = true",
    );
    exec(
        &engine,
        "CREATE INDEX idx_docs_prefix ON docs (left(body, 16))",
    );
    wait_ordered_indexes_ready(&engine, "docs");
    let huge = "X".repeat(12_000);
    // Excluded by `WHERE active = true` -> does NOT trip MAX_ENCODED_KEY_BYTES, while `left(body, 16)` indexes 16 bytes!
    exec(
        &engine,
        &format!("INSERT INTO docs VALUES (1, '{huge}', false)"),
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM docs WHERE left(body, 16) = 'XXXXXXXXXXXXXXXX'"
        ),
        vec![vec![Value::Int32(1)]]
    );

    verify_clean(&engine);
    engine.close().unwrap();
}

fn run_type_erasure_soundness_expr_partial_and_on_conflict(storage: &str, seed: u64) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs, EngineConfig::default()).expect("create engine");

    // 1. Expression index `(a / 2)` MUST NOT match `(a / 2.0)` queries.
    exec(
        &engine,
        &format!("CREATE TABLE t_expr (id INT PRIMARY KEY, a INT) WITH (storage = '{storage}')"),
    );
    for i in 1..=500 {
        exec(&engine, &format!("INSERT INTO t_expr VALUES ({i}, {i})"));
    }
    exec(&engine, "CREATE INDEX ix_div_int ON t_expr ((a / 2))");
    wait_ordered_indexes_ready(&engine, "t_expr");

    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM t_expr WHERE (a / 2.0) = 1.5 ORDER BY id"
        ),
        vec![vec![Value::Int32(3)]],
        "storage={storage}: (a / 2.0) = 1.5 must return row 3"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM t_expr WHERE (a / 2.0) > 249.0 ORDER BY id"
        ),
        vec![vec![Value::Int32(499)], vec![Value::Int32(500)]],
        "storage={storage}: (a / 2.0) > 249.0 must include row 499"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM t_expr WHERE (a / 2.0) IN (1.5, 2.5) ORDER BY id"
        ),
        vec![vec![Value::Int32(3)], vec![Value::Int32(5)]],
        "storage={storage}: (a / 2.0) IN (1.5, 2.5)"
    );

    // 2. Partial index `WHERE (a / 2.0) = 1.0` MUST NOT be used by `WHERE (a / 2) = 1`.
    exec(
        &engine,
        &format!("CREATE TABLE t_part1 (id INT PRIMARY KEY, a INT) WITH (storage = '{storage}')"),
    );
    for i in 1..=50 {
        exec(&engine, &format!("INSERT INTO t_part1 VALUES ({i}, {i})"));
    }
    exec(
        &engine,
        "CREATE INDEX ix_part_dec ON t_part1 (id) WHERE (a / 2.0) = 1.0",
    );
    wait_ordered_indexes_ready(&engine, "t_part1");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM t_part1 WHERE (a / 2) = 1 ORDER BY id"
        ),
        vec![vec![Value::Int32(2)], vec![Value::Int32(3)]],
        "storage={storage}: (a / 2) = 1 must not drop row a=3"
    );

    // 3. Partial index `WHERE (a / 2) > 0` MUST NOT be used by `WHERE (a / 2.0) > 0`.
    exec(
        &engine,
        &format!("CREATE TABLE t_part2 (id INT PRIMARY KEY, a INT) WITH (storage = '{storage}')"),
    );
    for i in 1..=50 {
        exec(
            &engine,
            &format!("INSERT INTO t_part2 VALUES ({i}, {})", i - 48),
        );
    }
    exec(
        &engine,
        "CREATE INDEX ix_part_int ON t_part2 (id) WHERE (a / 2) > 0",
    );
    wait_ordered_indexes_ready(&engine, "t_part2");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM t_part2 WHERE (a / 2.0) > 0 ORDER BY id"
        ),
        vec![vec![Value::Int32(49)], vec![Value::Int32(50)]],
        "storage={storage}: (a / 2.0) > 0 must not drop row a=1"
    );

    // 4. `ON CONFLICT (k) WHERE (a / 2) = 1` MUST fail with 42P10 against `WHERE (a / 2.0) = 1.0`.
    exec(
        &engine,
        &format!(
            "CREATE TABLE t_oc (id INT PRIMARY KEY, k INT, a INT, v INT) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX ix_oc_dec ON t_oc (k) WHERE (a / 2.0) = 1.0",
    );
    wait_ordered_indexes_ready(&engine, "t_oc");
    let err = execute_sql(
        &engine,
        "INSERT INTO t_oc VALUES (1, 100, 3, 10) ON CONFLICT (k) WHERE (a / 2) = 1 DO UPDATE SET v = 999",
    );
    assert!(
        matches!(
            err,
            Err(Error::InvalidQuery {
                kind: QueryErrorKind::InvalidColumnReference,
                ..
            })
        ),
        "storage={storage}: expected 42P10, got {err:?}"
    );

    verify_clean(&engine);
    engine.close().expect("close engine");
}

#[test]
fn type_erasure_soundness_expr_partial_and_on_conflict_row() {
    run_type_erasure_soundness_expr_partial_and_on_conflict("row", 9200);
}

#[test]
fn type_erasure_soundness_expr_partial_and_on_conflict_column() {
    run_type_erasure_soundness_expr_partial_and_on_conflict("column", 9201);
}

#[test]
fn immutability_edge_cases_enum_and_temporal_alter_and_pg_get_indexdef_roundtrip() {
    let vfs = Arc::new(SimVfs::new(9210));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    exec(&engine, "CREATE TYPE mood AS ENUM ('happy', 'sad')");
    exec(
        &engine,
        "CREATE TABLE edge_t (id INT PRIMARY KEY, x INT, s TEXT, d DATE, ts TIMESTAMP, \
         tz TIMESTAMPTZ, tm TIME, f FLOAT8, m mood, arr INT[], tzarr TIMESTAMPTZ[], darr DATE[], jb JSONB)",
    );

    // 1. Immutability 42P17 rejections: tstz::time, temporal[]::text, IS DISTINCT FROM, simple CASE, time AT TIME ZONE
    for bad in [
        "CREATE INDEX b1 ON edge_t ((tz::time))",
        "CREATE INDEX b2 ON edge_t ((s::time))",
        "CREATE INDEX b3 ON edge_t ((tzarr::text))",
        "CREATE INDEX b4 ON edge_t ((darr::text))",
        "CREATE INDEX b5 ON edge_t ((ARRAY[tz]::text))",
        "CREATE INDEX b6 ON edge_t (id) WHERE tz IS DISTINCT FROM ts",
        "CREATE INDEX b7 ON edge_t (id) WHERE tz IS NOT DISTINCT FROM d",
        "CREATE INDEX b8 ON edge_t ((CASE tz WHEN ts THEN 1 ELSE 0 END))",
        "CREATE INDEX b9 ON edge_t ((nullif(tz, ts)))",
        "CREATE INDEX b10 ON edge_t ((least(tz, ts)))",
        "CREATE INDEX b11 ON edge_t ((tm AT TIME ZONE 'UTC'))",
        "CREATE INDEX b12 ON edge_t ((s::timestamptz))",
        "CREATE INDEX b13 ON edge_t ((lower(s)::timestamptz))",
        "CREATE INDEX b14 ON edge_t (id) WHERE tz > '2026-01-01 00:00:00+00'::text::timestamptz",
    ] {
        let res = execute_sql(&engine, bad);
        assert!(
            matches!(
                res,
                Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidObjectDefinition,
                    ..
                })
            ),
            "expected 42P17 for `{bad}`, got {res:?}"
        );
    }

    // 2. Valid PG 19 IMMUTABLE expressions & temporal literals MUST succeed!
    for good in [
        "CREATE INDEX g_to_ts ON edge_t ((to_timestamp(f)))",
        "CREATE INDEX g_tm_txt ON edge_t ((tm::text))",
        "CREATE INDEX g_tz_lit ON edge_t (id) WHERE tz > TIMESTAMPTZ '2026-01-01 00:00:00+00'",
        "CREATE INDEX g_tz_str ON edge_t (id) WHERE tz > '2026-01-01 00:00:00+00'",
        "CREATE INDEX g_date_bin ON edge_t ((date_bin(INTERVAL '1 hour', tz, TIMESTAMPTZ '2020-01-01 00:00:00+00')))",
        "CREATE INDEX g_date_pred ON edge_t (x) WHERE d > DATE '2026-01-01'",
        "CREATE UNIQUE INDEX g_enum_pred ON edge_t (x) WHERE m = 'happy'",
    ] {
        exec(&engine, good);
    }
    wait_ordered_indexes_ready(&engine, "edge_t");

    // 3. Enum deparsing must emit `'happy'` (never `/*enum(...)*/NULL`) and survive ALTER COLUMN TYPE!
    let enum_def = query_rows(
        &engine,
        "SELECT pg_get_indexdef(c.oid), pg_get_expr(i.indpred, i.indrelid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname = 'g_enum_pred'",
    );
    assert!(
        matches!(&enum_def[0][0], Value::Text(s) if s.contains("'happy'") && !s.contains("/*enum")),
        "bad enum pg_get_indexdef: {enum_def:?}"
    );
    assert!(
        matches!(&enum_def[0][1], Value::Text(s) if s.contains("'happy'") && !s.contains("/*enum")),
        "bad enum indpred: {enum_def:?}"
    );

    exec(
        &engine,
        "INSERT INTO edge_t (id, x, d, m) VALUES (1, 10, DATE '2026-05-01', 'happy'), (2, 10, DATE '2026-05-01', 'sad')",
    );
    // ALTER COLUMN x TYPE BIGINT must preserve BOTH enum and date partial predicates cleanly!
    exec(&engine, "ALTER TABLE edge_t ALTER COLUMN x TYPE BIGINT");
    exec(&engine, "ALTER TABLE edge_t ALTER COLUMN d TYPE TIMESTAMP");
    let enum_after = query_rows(
        &engine,
        "SELECT pg_get_indexdef(c.oid) FROM pg_class c WHERE c.relname = 'g_enum_pred'",
    );
    assert!(
        matches!(&enum_after[0][0], Value::Text(s) if s.contains("'happy'") && !s.contains("= NULL")),
        "enum partial predicate corrupted after ALTER: {enum_after:?}"
    );
    // Uniqueness for m = 'happy' MUST still hold after ALTER COLUMN TYPE!
    assert!(matches!(
        execute_sql(
            &engine,
            "INSERT INTO edge_t (id, x, m) VALUES (3, 10, 'happy')"
        ),
        Err(Error::UniqueViolation { .. })
    ));

    // 4. pg_get_indexdef round-trip for CASE, CASE DESC, CAST, arr[1], jb->>'k', jb->'a'->>'b', ILIKE ESCAPE
    exec(
        &engine,
        "CREATE TABLE rp_src (id INT PRIMARY KEY, a INT, s TEXT, jb JSONB, arr INT[])",
    );
    exec(
        &engine,
        "CREATE TABLE rp_dst (id INT PRIMARY KEY, a INT, s TEXT, jb JSONB, arr INT[])",
    );
    for ddl in [
        "CREATE INDEX ix_rp_case ON rp_src ((CASE WHEN a > 0 THEN 1 ELSE 0 END))",
        "CREATE INDEX ix_rp_case_desc ON rp_src ((CASE WHEN a > 0 THEN 1 ELSE 0 END) DESC)",
        "CREATE INDEX ix_rp_cast ON rp_src ((CAST(a AS TEXT)))",
        "CREATE INDEX ix_rp_arr ON rp_src ((arr[1]))",
        "CREATE INDEX ix_rp_json ON rp_src ((jb->>'k'))",
        "CREATE INDEX ix_rp_json_nested ON rp_src ((jb->'a'->>'b'))",
        "CREATE INDEX ix_rp_ilike_esc ON rp_src (a) WHERE s ILIKE 'foo!_%' ESCAPE '!'",
        "CREATE INDEX ix_rp_jb_exists ON rp_src (a) WHERE jb ? 'k'",
    ] {
        exec(&engine, ddl);
    }
    let defs = query_rows(
        &engine,
        "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
         WHERE t.relname = 'rp_src' AND NOT i.indisprimary ORDER BY c.relname",
    );
    for row in &defs {
        let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
            panic!("unexpected row: {row:?}");
        };
        assert!(
            !def_sql.contains("json_text(")
                && !def_sql.contains("pg_ilike_escape(")
                && !def_sql.contains("jsonb_exists("),
            "internal function leaked in {name}: {def_sql}"
        );
        let cloned = def_sql
            .replace("ON public.rp_src", "ON public.rp_dst")
            .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
        exec(&engine, &cloned);
    }

    verify_clean(&engine);
    engine.close().unwrap();
}

#[test]
fn on_conflict_multi_arbiter_inference() {
    let vfs = Arc::new(SimVfs::new(9220));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // Case A: partial unique index created BEFORE full unique index on same column.
    exec(
        &engine,
        "CREATE TABLE oc_pf (id INT PRIMARY KEY, email TEXT, active BOOL, v INT)",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX u_pf_part ON oc_pf (email) WHERE active = true",
    );
    exec(&engine, "CREATE UNIQUE INDEX u_pf_full ON oc_pf (email)");
    wait_ordered_indexes_ready(&engine, "oc_pf");
    exec(
        &engine,
        "INSERT INTO oc_pf VALUES (1, 'a@b.com', false, 10)",
    );
    exec(
        &engine,
        "INSERT INTO oc_pf VALUES (2, 'a@b.com', false, 20) ON CONFLICT (email) WHERE active = true DO NOTHING",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM oc_pf ORDER BY id"),
        vec![vec![Value::Int32(1), Value::Int32(10)]]
    );
    exec(
        &engine,
        "INSERT INTO oc_pf VALUES (3, 'a@b.com', false, 99) ON CONFLICT (email) WHERE active = true DO UPDATE SET v = EXCLUDED.v",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM oc_pf ORDER BY id"),
        vec![vec![Value::Int32(1), Value::Int32(99)]]
    );

    // Case B: narrower partial unique + wider partial unique on same column.
    exec(
        &engine,
        "CREATE TABLE oc_sub (id INT PRIMARY KEY, email TEXT, org INT, active BOOL)",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX u_sub ON oc_sub (email) WHERE org = 1 AND active = true",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX u_sup ON oc_sub (email) WHERE org = 1",
    );
    wait_ordered_indexes_ready(&engine, "oc_sub");
    exec(&engine, "INSERT INTO oc_sub VALUES (1, 'a@b', 1, false)");
    exec(
        &engine,
        "INSERT INTO oc_sub VALUES (2, 'a@b', 1, true) \
         ON CONFLICT (email) WHERE org = 1 AND active = true DO UPDATE SET active = EXCLUDED.active",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, active FROM oc_sub ORDER BY id"),
        vec![vec![Value::Int32(1), Value::Bool(true)]]
    );

    // Case C: two disjointly-predicated partial unique indexes both implied by `a = 1 AND b = 1`.
    exec(
        &engine,
        "CREATE TABLE oc_two (id INT PRIMARY KEY, k TEXT, a INT, b INT, v INT)",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX uq_a ON oc_two (k) WHERE a = 1",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX uq_b ON oc_two (k) WHERE b = 1",
    );
    wait_ordered_indexes_ready(&engine, "oc_two");
    exec(
        &engine,
        "INSERT INTO oc_two VALUES (1, 'x', 1, 0, 10), (2, 'y', 0, 1, 20)",
    );
    exec(
        &engine,
        "INSERT INTO oc_two VALUES (4, 'y', 1, 1, 40) ON CONFLICT (k) WHERE a = 1 AND b = 1 DO NOTHING",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM oc_two WHERE k = 'y'"),
        vec![vec![Value::Int32(2), Value::Int32(20)]]
    );
    exec(
        &engine,
        "INSERT INTO oc_two VALUES (5, 'y', 1, 1, 50) \
         ON CONFLICT (k) WHERE a = 1 AND b = 1 DO UPDATE SET v = EXCLUDED.v",
    );
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM oc_two WHERE k = 'y'"),
        vec![vec![Value::Int32(2), Value::Int32(50)]]
    );

    verify_clean(&engine);
    engine.close().unwrap();
}

fn exec_session(session: &mut SqlSession, sql: &str) -> rizzdb_core::Result<SqlResult> {
    let prepared = prepare_sql(sql)?;
    let (res, _) = session.execute_prepared(&prepared, &[], false, |gucs, seq_state| {
        Arc::new(
            Statement::default()
                .with_time_zone(gucs.time_zone().clone())
                .with_seq_state(Arc::clone(seq_state))
                .with_read_only(gucs.effective_transaction_read_only()),
        )
    })?;
    Ok(res)
}

#[test]
fn session_timezone_timestamptz_index_and_on_conflict() {
    for (idx, storage) in ["row", "column"].into_iter().enumerate() {
        let vfs = Arc::new(SimVfs::new(9230 + idx as u64));
        let engine = Arc::new(Engine::create(vfs, EngineConfig::default()).unwrap());
        let mut sess = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());

        // Asia/Tokyo (UTC+9): `2026-01-01 12:00:00` folds to `2026-01-01 03:00:00+00`.
        sess.set_guc("TimeZone", Some("Asia/Tokyo"), rizzdb_query::GucAction::Set)
            .unwrap();
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE tz_tok (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_tok ON tz_tok (k) WHERE tz > TIMESTAMPTZ '2026-01-01 12:00:00'",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "tz_tok");
        let def_tok = query_rows(
            &engine,
            "SELECT pg_get_indexdef(c.oid) FROM pg_class c WHERE c.relname = 'uq_tok'",
        );
        assert!(
            matches!(&def_tok[0][0], Value::Text(s) if s.contains("2026-01-01 03:00:00+00")),
            "storage={storage}: expected 03:00:00+00 in {def_tok:?}"
        );
        exec_session(
            &mut sess,
            "INSERT INTO tz_tok VALUES (1, 'dup', '2026-01-01 05:00:00+00')",
        )
        .unwrap();
        assert!(matches!(
            exec_session(
                &mut sess,
                "INSERT INTO tz_tok VALUES (2, 'dup', '2026-01-01 06:00:00+00')"
            ),
            Err(Error::UniqueViolation { .. })
        ));

        // Untyped string literal under Asia/Tokyo: `2026-01-01 00:00:00` -> `2025-12-31 15:00:00+00`.
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE tz_tok2 (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_tok2 ON tz_tok2 (k) WHERE tz > '2026-01-01 00:00:00'",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "tz_tok2");
        exec_session(
            &mut sess,
            "INSERT INTO tz_tok2 VALUES (1, 'dup', '2025-12-31 20:00:00+00')",
        )
        .unwrap();
        assert!(matches!(
            exec_session(
                &mut sess,
                "INSERT INTO tz_tok2 VALUES (2, 'dup', '2025-12-31 20:00:00+00')"
            ),
            Err(Error::UniqueViolation { .. })
        ));

        // ON CONFLICT under Asia/Tokyo: `'2026-01-01 00:00:00'` (= 2025-12-31 15:00+00) does NOT imply > 2025-12-31 20:00+00 -> 42P10.
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE oc_tok (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_oc_tok ON oc_tok (k) WHERE tz > TIMESTAMPTZ '2025-12-31 20:00:00+00'",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "oc_tok");
        assert!(matches!(
            exec_session(
                &mut sess,
                "INSERT INTO oc_tok VALUES (1, 'a', '2026-01-01 06:00:00+00') \
                 ON CONFLICT (k) WHERE tz > '2026-01-01 00:00:00' DO NOTHING"
            ),
            Err(Error::InvalidQuery {
                kind: QueryErrorKind::InvalidColumnReference,
                ..
            })
        ));

        // Pacific/Kiritimati (+14:00): `2026-01-01 00:00:00` (= 2025-12-31 10:00+00) does NOT imply > 2026-01-01 00:00+00 -> 42P10.
        sess.set_guc(
            "TimeZone",
            Some("Pacific/Kiritimati"),
            rizzdb_query::GucAction::Set,
        )
        .unwrap();
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE oc_ki (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_oc_ki ON oc_ki (k) WHERE tz > TIMESTAMPTZ '2026-01-01 00:00:00+00'",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "oc_ki");
        assert!(matches!(
            exec_session(
                &mut sess,
                "INSERT INTO oc_ki VALUES (1, 'a', '2025-12-31 15:00:00+00') \
                 ON CONFLICT (k) WHERE tz > TIMESTAMPTZ '2026-01-01 00:00:00' DO NOTHING"
            ),
            Err(Error::InvalidQuery {
                kind: QueryErrorKind::InvalidColumnReference,
                ..
            })
        ));

        // America/New_York (UTC-5): `2026-01-01 00:00:00` -> `2026-01-01 05:00:00+00`.
        sess.set_guc(
            "TimeZone",
            Some("America/New_York"),
            rizzdb_query::GucAction::Set,
        )
        .unwrap();
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE tz_ny (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_ny_a ON tz_ny (k) WHERE tz > TIMESTAMPTZ '2026-01-01 00:00:00'",
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_ny_b ON tz_ny (k) WHERE tz > '2026-01-01 00:00:00'",
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_ny_c ON tz_ny (k) WHERE tz > '2026-01-01 00:00:00'::timestamptz",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "tz_ny");
        exec_session(
            &mut sess,
            "INSERT INTO tz_ny VALUES (1, 'dup', '2026-01-01 02:00:00+00'), (2, 'dup', '2026-01-01 03:00:00+00')",
        )
        .unwrap();

        // date_bin origin under America/New_York buckets on NY midnight.
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE db_ny (id INT PRIMARY KEY, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_db_ny ON db_ny ((date_bin(INTERVAL '1 day', tz, TIMESTAMPTZ '2020-01-01 00:00:00')))",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "db_ny");
        exec_session(
            &mut sess,
            "INSERT INTO db_ny VALUES (1, '2026-01-01 02:00:00+00'), (2, '2026-01-01 06:00:00+00')",
        )
        .unwrap();

        // ON CONFLICT under America/New_York: `05:00+00 > 03:00+00` implies index predicate -> OK.
        exec_session(
            &mut sess,
            &format!(
                "CREATE TABLE oc_ny (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        exec_session(
            &mut sess,
            "CREATE UNIQUE INDEX uq_oc_ny ON oc_ny (k) WHERE tz > TIMESTAMPTZ '2026-01-01 03:00:00+00'",
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "oc_ny");
        exec_session(
            &mut sess,
            "INSERT INTO oc_ny VALUES (1, 'a', '2026-01-01 06:00:00+00')",
        )
        .unwrap();
        exec_session(
            &mut sess,
            "INSERT INTO oc_ny VALUES (2, 'a', '2026-01-01 07:00:00+00') \
             ON CONFLICT (k) WHERE tz > '2026-01-01 00:00:00' DO NOTHING",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT id FROM oc_ny ORDER BY id"),
            vec![vec![Value::Int32(1)]]
        );

        verify_clean(&engine);
        drop(sess);
        let Ok(engine) = Arc::try_unwrap(engine) else {
            panic!("unique engine");
        };
        engine.close().unwrap();
    }
}

#[test]
fn decimal_scale_and_cross_family_implication_soundness() {
    for (idx, storage) in ["row", "column"].into_iter().enumerate() {
        let vfs = Arc::new(SimVfs::new(9240 + idx as u64));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

        // 1. Decimal display scale preserved: `s || 1.0` MUST NOT match `s || 1.00`.
        exec(
            &engine,
            &format!(
                "CREATE TABLE dec_cat (id INT PRIMARY KEY, s TEXT) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "INSERT INTO dec_cat SELECT g, 'v' || g || '_' FROM generate_series(1, 50) g",
        );
        exec(&engine, "CREATE INDEX ix_dec_cat ON dec_cat ((s || 1.0))");
        wait_ordered_indexes_ready(&engine, "dec_cat");
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM dec_cat WHERE (s || 1.00) = 'v1_1.00'"
            ),
            vec![vec![Value::Int32(1)]],
            "storage={storage}: scale-distinct Decimal expression wrongly used index"
        );

        // 2. Repro 1A: Decimal subject with Float64 predicate vs Int64 IN / BETWEEN around 2^53.
        exec(
            &engine,
            &format!(
                "CREATE TABLE b1_idx (id INT PRIMARY KEY, a BIGINT) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "INSERT INTO b1_idx VALUES (1, 9007199254740992), (2, 9007199254740993), (3, 9007199254740995)",
        );
        exec(
            &engine,
            "INSERT INTO b1_idx SELECT g, -g FROM generate_series(10, 200) g",
        );
        exec(
            &engine,
            "CREATE INDEX ix_b1 ON b1_idx (id) WHERE (a / 1.0) > 9007199254740992.0::float8",
        );
        wait_ordered_indexes_ready(&engine, "b1_idx");
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM b1_idx WHERE (a / 1.0) IN (9007199254740993, 9007199254740995) ORDER BY id"
            ),
            vec![vec![Value::Int32(2)], vec![Value::Int32(3)]],
            "storage={storage}: IN dropped row id=2"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM b1_idx WHERE (a / 1.0) BETWEEN 9007199254740993 AND 9007199254740995 ORDER BY id"
            ),
            vec![vec![Value::Int32(2)], vec![Value::Int32(3)]],
            "storage={storage}: BETWEEN dropped row id=2"
        );

        // 3. Repro 1B: Float64 subject with Decimal NOT IN vs Int64 IN around 2^53.
        exec(
            &engine,
            &format!(
                "CREATE TABLE f8_idx (id INT PRIMARY KEY, f DOUBLE PRECISION) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "INSERT INTO f8_idx VALUES (1, 9007199254740990.0), (2, 9007199254740992.0)",
        );
        exec(
            &engine,
            "INSERT INTO f8_idx SELECT g, 9007199254740992.0 FROM generate_series(3, 100) g",
        );
        exec(
            &engine,
            "CREATE INDEX ix_f8_ni ON f8_idx (id) WHERE (f + 0.0::float8) NOT IN (9007199254740993.0)",
        );
        wait_ordered_indexes_ready(&engine, "f8_idx");
        assert_eq!(
            query_rows(
                &engine,
                "SELECT count(*) FROM f8_idx WHERE (f + 0.0::float8) IN (9007199254740990, 9007199254740992)"
            ),
            vec![vec![Value::Int64(100)]],
            "storage={storage}: Float64 NOT IN implication dropped rows"
        );

        // 4. Repro 1C: ON CONFLICT cross-family implication around 2^53 MUST reject with 42P10.
        exec(
            &engine,
            &format!(
                "CREATE TABLE oc_b1 (id INT PRIMARY KEY, k INT, a BIGINT, v INT) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "CREATE UNIQUE INDEX ix_oc_b1 ON oc_b1 (k) WHERE (a / 1.0) > 9007199254740992.0::float8",
        );
        wait_ordered_indexes_ready(&engine, "oc_b1");
        exec(
            &engine,
            "INSERT INTO oc_b1 VALUES (1, 10, 9007199254740993, 100)",
        );
        assert!(matches!(
            execute_sql(
                &engine,
                "INSERT INTO oc_b1 VALUES (2, 10, 9007199254740993, 200) \
                 ON CONFLICT (k) WHERE (a / 1.0) IN (9007199254740993, 9007199254740995) DO UPDATE SET v = 999"
            ),
            Err(Error::InvalidQuery {
                kind: QueryErrorKind::InvalidColumnReference,
                ..
            })
        ));

        verify_clean(&engine);
        engine.close().unwrap();
    }
}

#[test]
fn round3_deparsing_alter_and_immutability_parity() {
    let vfs = Arc::new(SimVfs::new(9250));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

    // 1. Scale-0 Decimal (`2e0`) preserves decimal division in pg_get_indexdef & across ALTER COLUMN TYPE.
    exec(
        &engine,
        "CREATE TABLE f_t (id INT PRIMARY KEY, k TEXT, a INT)",
    );
    exec(&engine, "CREATE INDEX ix_f ON f_t ((a / 2e0))");
    exec(
        &engine,
        "CREATE UNIQUE INDEX uq_f_part ON f_t (k) WHERE (a / 2e0) = 1.0",
    );
    wait_ordered_indexes_ready(&engine, "f_t");
    exec(&engine, "INSERT INTO f_t VALUES (1, 'x', 2), (2, 'x', 3)");
    exec(
        &engine,
        "INSERT INTO f_t SELECT g, 'k' || g, g * 10 FROM generate_series(10, 70) g",
    );
    let f_def = query_rows(
        &engine,
        "SELECT pg_get_indexdef(c.oid) FROM pg_class c WHERE c.relname = 'ix_f'",
    );
    assert!(
        matches!(&f_def[0][0], Value::Text(s) if s.contains("2e0")),
        "expected scale-0 Decimal 2e0 preserved in pg_get_indexdef, got {f_def:?}"
    );
    exec(&engine, "ALTER TABLE f_t ALTER COLUMN a TYPE BIGINT");
    assert!(
        explain_text(&engine, "SELECT id FROM f_t WHERE (a / 2e0) = 1.5")
            .contains("OrderedIndex ix_f"),
        "ix_f should still match `(a / 2e0)` after ALTER COLUMN a TYPE BIGINT"
    );
    assert_eq!(
        query_rows(&engine, "SELECT id FROM f_t WHERE (a / 2e0) = 1.5"),
        vec![vec![Value::Int32(2)]]
    );

    // 2. Enum identity cast (`m::mood_e`) and JSONB cast (`'{"k":1}'::jsonb`) deparsing & ALTER.
    exec(&engine, "CREATE TYPE mood_e AS ENUM ('happy', 'sad')");
    exec(
        &engine,
        "CREATE TABLE ec_t (id INT PRIMARY KEY, m mood_e, jb JSONB, x INT, arr INT[])",
    );
    exec(
        &engine,
        "CREATE TABLE ec_dst (id INT PRIMARY KEY, m mood_e, jb JSONB, x INT, arr INT[])",
    );
    exec(&engine, "CREATE INDEX ix_ec_cast ON ec_t ((m::mood_e))");
    exec(
        &engine,
        "CREATE INDEX ix_jb_cont ON ec_t (id) WHERE jb @> '{\"k\":1}'::jsonb",
    );
    exec(
        &engine,
        "CREATE INDEX ix_jb_cat ON ec_t (((jb || '{\"k\":1}'::jsonb)->>'k'))",
    );
    exec(
        &engine,
        "CREATE INDEX ix_any_eq ON ec_t (id) WHERE x = ANY(arr)",
    );
    exec(
        &engine,
        "CREATE INDEX ix_any_gt ON ec_t (id) WHERE x > ANY(arr)",
    );
    exec(&engine, "CREATE INDEX ix_any_key ON ec_t ((x = ANY(arr)))");
    exec(
        &engine,
        "CREATE INDEX ix_all_gt ON ec_t (id) WHERE x > ALL(arr)",
    );
    wait_ordered_indexes_ready(&engine, "ec_t");

    let defs = query_rows(
        &engine,
        "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
         WHERE t.relname = 'ec_t' AND NOT i.indisprimary ORDER BY c.relname",
    );
    for row in &defs {
        let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
            panic!("unexpected row: {row:?}");
        };
        assert!(
            !def_sql.contains("ENUM#")
                && !def_sql.contains("AS JSON)")
                && !def_sql.contains("pg_cmp_any_array")
                && !def_sql.contains("pg_cmp_all_array")
                && !def_sql.contains("pg_any_eq"),
            "invalid SQL leaked in {name}: {def_sql}"
        );
        if matches!(name.as_ref(), "ix_jb_cont" | "ix_jb_cat") {
            assert!(
                def_sql.contains("'{\"k\":1}'::jsonb") && !def_sql.contains("CAST("),
                "expected canonical jsonb literal in {name}: {def_sql}"
            );
        }
        let cloned = def_sql
            .replace("ON public.ec_t", "ON public.ec_dst")
            .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
        exec(&engine, &cloned);
    }
    exec(&engine, "ALTER TABLE ec_t ALTER COLUMN m TYPE mood_e");

    // 3. Remaining PG 19 IMMUTABLE rejections (42P17) & valid array literal casts.
    exec(
        &engine,
        "CREATE TABLE im_r3 (id INT PRIMARY KEY, i4 INT, s TEXT, d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, \
         i_arr INT[], s_arr TEXT[], b_arr BOOLEAN[], tm_arr TIME[], d_arr DATE[])",
    );
    for bad in [
        "CREATE INDEX b_r3_1 ON im_r3 ((i_arr::text))",
        "CREATE INDEX b_r3_2 ON im_r3 ((s_arr::text))",
        "CREATE INDEX b_r3_3 ON im_r3 ((b_arr::text))",
        "CREATE INDEX b_r3_4 ON im_r3 ((tm_arr::text))",
        "CREATE INDEX b_r3_5 ON im_r3 ((ARRAY[i4, i4]::text))",
        "CREATE INDEX b_r3_6 ON im_r3 ((s::int[]))",
        "CREATE INDEX b_r3_7 ON im_r3 ((s::text[]))",
        "CREATE INDEX b_r3_8 ON im_r3 ((s::boolean[]))",
        "CREATE INDEX b_r3_9 ON im_r3 ((d AT TIME ZONE 'UTC'))",
        "CREATE INDEX b_r3_10 ON im_r3 ((array_position(ARRAY[tz], ts)))",
        "CREATE INDEX b_r3_11 ON im_r3 (id) WHERE ARRAY[tz] @> ARRAY[ts]",
        "CREATE INDEX b_r3_12 ON im_r3 (id) WHERE ARRAY[tz] <@ ARRAY[ts]",
    ] {
        let res = execute_sql(&engine, bad);
        assert!(
            matches!(
                res,
                Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidObjectDefinition,
                    ..
                })
            ),
            "expected 42P17 for `{bad}`, got {res:?}"
        );
    }
    // Untyped string-literal array casts MUST still work (and survive ALTER COLUMN TYPE).
    exec(
        &engine,
        "CREATE INDEX g_r3_iarr ON im_r3 (i4) WHERE i_arr = '{1,2}'::int[]",
    );
    exec(
        &engine,
        "CREATE INDEX g_r3_darr ON im_r3 (i4) WHERE d_arr = '{2026-01-01}'::date[]",
    );
    exec(&engine, "ALTER TABLE im_r3 ALTER COLUMN i4 TYPE BIGINT");

    verify_clean(&engine);
    engine.close().unwrap();
}

fn run_round4_array_implication_bounded_arrays_float_cast_neg_date_bin_and_deparsing(
    storage: &str,
    seed: u64,
) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs, EngineConfig::default()).expect("create engine");

    // 1A: DOUBLE PRECISION[] with f64-collapsing NUMERIC[] predicate MUST NOT silently drop row 1.
    exec(
        &engine,
        &format!(
            "CREATE TABLE arr_f8 (id INT PRIMARY KEY, f DOUBLE PRECISION[]) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        "INSERT INTO arr_f8 VALUES (1, ARRAY[9007199254740992.0::float8])",
    );
    exec(
        &engine,
        "INSERT INTO arr_f8 SELECT g, ARRAY[1.0::float8] FROM generate_series(2, 120) g",
    );
    exec(
        &engine,
        "CREATE INDEX ix_arr_f8 ON arr_f8 (id) WHERE f != '{9007199254740993.0}'::numeric[]",
    );
    wait_ordered_indexes_ready(&engine, "arr_f8");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM arr_f8 WHERE f = '{9007199254740992.0}'::numeric[]"
        ),
        vec![vec![Value::Int32(1)]],
        "storage={storage}: Repro 1A dropped row 1"
    );

    // 1B & 1C: NUMERIC(20, 1)[] with float8[] predicate vs bigint[] query & ON CONFLICT.
    exec(
        &engine,
        &format!(
            "CREATE TABLE arr_dec (id INT PRIMARY KEY, k INT, a NUMERIC(20, 1)[]) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        "INSERT INTO arr_dec VALUES (1, 10, '{9007199254740993.0}'::numeric[])",
    );
    exec(
        &engine,
        "INSERT INTO arr_dec SELECT g, g + 100, ARRAY[(-g)::numeric] FROM generate_series(2, 120) g",
    );
    exec(
        &engine,
        "CREATE INDEX ix_arr_dec ON arr_dec (id) WHERE a > '{9007199254740992.0}'::float8[]",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX uq_arr_dec ON arr_dec (k) WHERE a > '{9007199254740992.0}'::float8[]",
    );
    wait_ordered_indexes_ready(&engine, "arr_dec");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM arr_dec WHERE a = '{9007199254740993}'::bigint[]"
        ),
        vec![vec![Value::Int32(1)]],
        "storage={storage}: Repro 1B dropped row 1"
    );
    assert!(
        matches!(
            execute_sql(
                &engine,
                "INSERT INTO arr_dec VALUES (999, 10, '{9007199254740993.0}'::numeric[]) \
                 ON CONFLICT (k) WHERE a = '{9007199254740993}'::bigint[] DO UPDATE SET a = '{1.0}'::numeric[]"
            ),
            Err(Error::InvalidQuery {
                kind: QueryErrorKind::InvalidColumnReference,
                ..
            })
        ),
        "storage={storage}: Repro 1C ON CONFLICT must reject with 42P10"
    );

    // 2: Bounded non-enum array literals (`varchar(2)[]`, `char(3)[]`, `numeric(10, 2)[]`).
    exec(
        &engine,
        &format!(
            "CREATE TABLE ba_t (id INT PRIMARY KEY, k TEXT, t_arr TEXT[], n_arr NUMERIC[]) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        "INSERT INTO ba_t VALUES \
         (1, 'x', ARRAY['ab', 'ef'], ARRAY[1.23::numeric]), \
         (2, 'y', ARRAY['abcd', 'efgh'], ARRAY[1.234::numeric]), \
         (3, 'z', ARRAY['a  '], ARRAY[9.99::numeric])",
    );
    exec(
        &engine,
        "INSERT INTO ba_t SELECT g, 'k' || g, ARRAY['other'], ARRAY[g::numeric] FROM generate_series(10, 120) g",
    );
    exec(
        &engine,
        "CREATE INDEX ix_ba_text ON ba_t (id) WHERE t_arr = '{abcd,efgh}'::text[]",
    );
    exec(
        &engine,
        "CREATE INDEX ix_ba_num ON ba_t (id) WHERE n_arr = '{1.234}'::numeric[]",
    );
    exec(
        &engine,
        "CREATE INDEX ix_ba_char ON ba_t (id) WHERE t_arr = '{a}'::text[]",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX uq_ba_vc ON ba_t (k) WHERE t_arr = '{abcd,efgh}'::varchar(2)[]",
    );
    wait_ordered_indexes_ready(&engine, "ba_t");
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM ba_t WHERE t_arr = '{abcd,efgh}'::varchar(2)[]"
        ),
        vec![vec![Value::Int32(1)]],
        "storage={storage}: varchar(2)[] query must match row 1"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM ba_t WHERE n_arr = '{1.234}'::numeric(10, 2)[]"
        ),
        vec![vec![Value::Int32(1)]],
        "storage={storage}: numeric(10, 2)[] query must match row 1"
    );
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM ba_t WHERE t_arr = '{a}'::char(3)[]"
        ),
        vec![vec![Value::Int32(3)]],
        "storage={storage}: char(3)[] query must match row 3"
    );
    // Duplicate matching row (`['ab','ef']`) MUST raise 23505; non-matching (`['abcd','efgh']`) MUST succeed.
    assert!(
        matches!(
            execute_sql(
                &engine,
                "INSERT INTO ba_t VALUES (201, 'x', ARRAY['ab', 'ef'], ARRAY[0::numeric])"
            ),
            Err(Error::UniqueViolation { .. })
        ),
        "storage={storage}: uq_ba_vc must enforce uniqueness on truncated ['ab','ef']"
    );
    exec(
        &engine,
        "INSERT INTO ba_t VALUES (202, 'y', ARRAY['abcd', 'efgh'], ARRAY[0::numeric])",
    );

    // 3: Float32 & scientific Token::Float CAST round-trip across 2 consecutive ALTERs & pg_get_indexdef restore.
    exec(
        &engine,
        &format!(
            "CREATE TABLE flt_t (id INT PRIMARY KEY, k INT, f REAL, f4 REAL, d DOUBLE PRECISION) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        &format!(
            "CREATE TABLE flt_dst (id INT PRIMARY KEY, k INT, f REAL, f4 REAL, d DOUBLE PRECISION) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        "INSERT INTO flt_t VALUES (1, 1, 5.0::real, 0.0::real, 1e301), (2, 2, -0.5::real, -1.0::real, 0.0), (3, 3, 2e38::real, 0.0::real, 0.0)",
    );
    exec(
        &engine,
        "INSERT INTO flt_t SELECT g, g + 100, (-g)::real, (-g)::real, (-g)::float8 * 1e40 FROM generate_series(10, 120) g",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX ix_f32_gt1 ON flt_t (k) WHERE f > 1",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX ix_f32_neg ON flt_t (k) WHERE f > -1",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX ix_f32_big ON flt_t (k) WHERE f > '1e38'",
    );
    exec(
        &engine,
        "CREATE UNIQUE INDEX ix_f64_big ON flt_t (k) WHERE d > 1e300",
    );
    exec(&engine, "CREATE INDEX ix_f8_1e40 ON flt_t ((d + 1e40))");
    exec(
        &engine,
        "CREATE INDEX ix_f8_1e40_p ON flt_t (id) WHERE (d + 1e40) = 1e40",
    );
    exec(
        &engine,
        "CREATE INDEX ix_f4_max ON flt_t ((f4 + 3.4028235e38::real))",
    );
    wait_ordered_indexes_ready(&engine, "flt_t");

    // Overflow cast into REAL MUST still fail with NumericOverflow!
    assert!(
        matches!(
            execute_sql(
                &engine,
                "CREATE INDEX ix_f32_ovf ON flt_t (k) WHERE f > CAST(1e40 AS REAL)"
            ),
            Err(Error::NumericOverflow)
        ),
        "storage={storage}: CAST(1e40 AS REAL) must error with NumericOverflow"
    );

    let defs_before = query_rows(
        &engine,
        "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
         WHERE t.relname = 'flt_t' AND NOT i.indisprimary ORDER BY c.relname",
    );
    // Dump & restore all 7 indexes onto flt_dst and verify ON CONFLICT works on restored table.
    for row in &defs_before {
        let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
            panic!("unexpected row: {row:?}");
        };
        assert!(
            !def_sql.contains("CAST(CAST("),
            "storage={storage}: nested CAST in {name}: {def_sql}"
        );
        let cloned = def_sql
            .replace("ON public.flt_t", "ON public.flt_dst")
            .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
        exec(&engine, &cloned);
    }
    wait_ordered_indexes_ready(&engine, "flt_dst");
    exec(
        &engine,
        "INSERT INTO flt_dst VALUES (1, 1, 5.0::real, 0.0::real, 1e301) ON CONFLICT (k) WHERE f > 1 DO NOTHING",
    );
    exec(
        &engine,
        "INSERT INTO flt_dst VALUES (2, 2, 0.0::real, 0.0::real, 1e301) ON CONFLICT (k) WHERE d > 1e300 DO NOTHING",
    );
    exec(
        &engine,
        "INSERT INTO flt_dst VALUES (3, 3, 2e38::real, 0.0::real, 0.0) ON CONFLICT (k) WHERE f > '1e38' DO NOTHING",
    );

    // Run TWO consecutive ALTER COLUMN TYPE passes on f, f4, and d.
    for pass in 1..=2 {
        exec(&engine, "ALTER TABLE flt_t ALTER COLUMN f TYPE REAL");
        exec(&engine, "ALTER TABLE flt_t ALTER COLUMN f4 TYPE REAL");
        exec(
            &engine,
            "ALTER TABLE flt_t ALTER COLUMN d TYPE DOUBLE PRECISION",
        );
        let defs_after = query_rows(
            &engine,
            "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
             WHERE t.relname = 'flt_t' AND NOT i.indisprimary ORDER BY c.relname",
        );
        assert_eq!(
            defs_after, defs_before,
            "storage={storage} pass={pass}: pg_get_indexdef drifted across ALTER COLUMN TYPE"
        );
        assert!(
            explain_text(&engine, "SELECT id FROM flt_t WHERE f > 2")
                .contains("OrderedIndex ix_f32_gt1"),
            "storage={storage} pass={pass}: lost OrderedIndex ix_f32_gt1 after ALTER"
        );
        assert!(
            explain_text(&engine, "SELECT id FROM flt_t WHERE d > 1e301")
                .contains("OrderedIndex ix_f64_big"),
            "storage={storage} pass={pass}: lost OrderedIndex ix_f64_big after ALTER"
        );
        assert!(
            explain_text(&engine, "SELECT id FROM flt_t WHERE (d + 1e40) = 1e40")
                .contains("OrderedIndex ix_f8_1e40_p"),
            "storage={storage} pass={pass}: lost OrderedIndex ix_f8_1e40_p after ALTER"
        );
        exec(
            &engine,
            &format!(
                "INSERT INTO flt_t VALUES ({}, 1, 5.0::real, 0.0::real, 1e301) ON CONFLICT (k) WHERE f > 1 DO NOTHING",
                300 + pass
            ),
        );
        exec(
            &engine,
            &format!(
                "INSERT INTO flt_t VALUES ({}, 2, -0.5::real, 0.0::real, 0.0) ON CONFLICT (k) WHERE f > -1 DO NOTHING",
                310 + pass
            ),
        );
        exec(
            &engine,
            &format!(
                "INSERT INTO flt_t VALUES ({}, 3, 2e38::real, 0.0::real, 0.0) ON CONFLICT (k) WHERE f > '1e38' DO NOTHING",
                320 + pass
            ),
        );
        exec(
            &engine,
            &format!(
                "INSERT INTO flt_t VALUES ({}, 1, 0.0::real, 0.0::real, 1e301) ON CONFLICT (k) WHERE d > 1e300 DO NOTHING",
                330 + pass
            ),
        );
    }

    // 4 & 6: Neg `--` SQL comment injection, PG_IN_LIST non-literal, and PG_ARRAY_INDEX over ARRAY[...].
    exec(
        &engine,
        &format!(
            "CREATE TABLE dep_t (id INT PRIMARY KEY, a INT, b INT) WITH (storage = '{storage}')"
        ),
    );
    exec(
        &engine,
        &format!(
            "CREATE TABLE dep_dst (id INT PRIMARY KEY, a INT, b INT) WITH (storage = '{storage}')"
        ),
    );
    exec(&engine, "INSERT INTO dep_t VALUES (1, 10, 11), (2, 20, 1)");
    for ddl in [
        "CREATE INDEX ix_neg_int ON dep_t ((a + (-(-2))))",
        "CREATE INDEX ix_neg_dec0 ON dep_t ((a + (-(-2e0))))",
        "CREATE INDEX ix_neg_dec1 ON dep_t ((a + (-(-2.5))))",
        "CREATE INDEX ix_in_nonlit ON dep_t (id) WHERE (a + 1) IN (b, 1)",
        "CREATE INDEX ix_arr_lit_idx ON dep_t (((ARRAY[a, b])[1]))",
    ] {
        exec(&engine, ddl);
    }
    wait_ordered_indexes_ready(&engine, "dep_t");
    let dep_defs = query_rows(
        &engine,
        "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
         WHERE t.relname = 'dep_t' AND NOT i.indisprimary ORDER BY c.relname",
    );
    for row in &dep_defs {
        let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
            panic!("unexpected row: {row:?}");
        };
        assert!(
            !def_sql.contains("--") && !def_sql.contains("pg_in_list("),
            "storage={storage}: bad deparsed SQL in {name}: {def_sql}"
        );
        if name.as_ref() == "ix_arr_lit_idx" {
            assert!(
                def_sql.contains("(ARRAY[a, b])[1]"),
                "storage={storage}: missing parens around ARRAY[...] in {def_sql}"
            );
        }
        let cloned = def_sql
            .replace("ON public.dep_t", "ON public.dep_dst")
            .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
        exec(&engine, &cloned);
    }
    exec(&engine, "ALTER TABLE dep_t ALTER COLUMN a TYPE BIGINT");

    // 5: DATE_BIN immutability parity with PG 19 (5 rejected 42P17, 4 accepted).
    exec(
        &engine,
        &format!(
            "CREATE TABLE db_imm (id INT PRIMARY KEY, d DATE, ts TIMESTAMP, tstz TIMESTAMPTZ) WITH (storage = '{storage}')"
        ),
    );
    for bad in [
        "CREATE INDEX db_bad_1 ON db_imm ((date_bin(INTERVAL '1 day', tstz, ts)))",
        "CREATE INDEX db_bad_2 ON db_imm ((date_bin(INTERVAL '1 day', ts, tstz)))",
        "CREATE INDEX db_bad_3 ON db_imm ((date_bin(INTERVAL '1 day', tstz, d)))",
        "CREATE INDEX db_bad_4 ON db_imm ((date_bin(INTERVAL '1 day', d, tstz)))",
        "CREATE INDEX db_bad_5 ON db_imm ((date_bin(INTERVAL '1 day', d, d)))",
    ] {
        let res = execute_sql(&engine, bad);
        assert!(
            matches!(
                res,
                Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidObjectDefinition,
                    ..
                })
            ),
            "storage={storage}: expected 42P17 for `{bad}`, got {res:?}"
        );
    }
    for good in [
        "CREATE INDEX db_ok_1 ON db_imm ((date_bin(INTERVAL '1 day', d, ts)))",
        "CREATE INDEX db_ok_2 ON db_imm ((date_bin(INTERVAL '1 day', ts, d)))",
        "CREATE INDEX db_ok_3 ON db_imm ((date_bin(INTERVAL '1 day', ts, TIMESTAMP '2020-01-01 00:00:00')))",
        "CREATE INDEX db_ok_4 ON db_imm ((date_bin(INTERVAL '1 day', tstz, TIMESTAMPTZ '2020-01-01 00:00:00+00')))",
    ] {
        exec(&engine, good);
    }

    verify_clean(&engine);
    engine.close().expect("close engine");
}

#[test]
fn round4_array_implication_bounded_arrays_float_cast_neg_date_bin_and_deparsing_row() {
    run_round4_array_implication_bounded_arrays_float_cast_neg_date_bin_and_deparsing("row", 9260);
}

#[test]
fn round4_array_implication_bounded_arrays_float_cast_neg_date_bin_and_deparsing_column() {
    run_round4_array_implication_bounded_arrays_float_cast_neg_date_bin_and_deparsing(
        "column", 9261,
    );
}

#[test]
fn deparse_numeric_array_extract_position_2d_bitnot_roundtrip() {
    for (idx, storage) in ["row", "column"].into_iter().enumerate() {
        let vfs = Arc::new(SimVfs::new(9700 + idx as u64));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();

        // 1. Value::Array(Decimal) deparses as unbounded ::NUMERIC[] (never ::NUMERIC(38, 0)[]),
        // preserving fractional scales across ALTER COLUMN TYPE and pg_get_indexdef dump/restore.
        exec(
            &engine,
            &format!(
                "CREATE TABLE num_arr (id INT PRIMARY KEY, k INT, n NUMERIC(10, 2)[], nu NUMERIC[]) \
                 WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            &format!(
                "CREATE TABLE num_dst (id INT PRIMARY KEY, k INT, n NUMERIC(12, 3)[], nu NUMERIC[]) \
                 WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "CREATE UNIQUE INDEX uq_n102 ON num_arr (k) WHERE n = '{1.234,2.5}'::numeric(10, 2)[]",
        );
        exec(
            &engine,
            "CREATE UNIQUE INDEX uq_nu ON num_arr (k) WHERE nu = '{1.23,2.50}'::numeric[]",
        );
        exec(
            &engine,
            "INSERT INTO num_arr VALUES (1, 10, ARRAY[1.23, 2.50], ARRAY[1.23, 2.50])",
        );
        exec(
            &engine,
            "INSERT INTO num_arr VALUES (2, 10, ARRAY[1.00, 3.00], ARRAY[1.00, 3.00])",
        );
        wait_ordered_indexes_ready(&engine, "num_arr");

        let num_defs_before = query_rows(
            &engine,
            "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
             WHERE t.relname = 'num_arr' AND NOT i.indisprimary ORDER BY c.relname",
        );
        for row in &num_defs_before {
            let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
                panic!("unexpected row: {row:?}");
            };
            assert!(
                def_sql.contains("'{1.23,2.50}'::NUMERIC[]") && !def_sql.contains("NUMERIC(38, 0)"),
                "storage={storage}: bad decimal array deparse in {name}: {def_sql}"
            );
            let cloned = def_sql
                .replace("ON public.num_arr", "ON public.num_dst")
                .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
            exec(&engine, &cloned);
        }
        exec(
            &engine,
            "ALTER TABLE num_arr ALTER COLUMN n TYPE NUMERIC(12, 3)[]",
        );
        exec(
            &engine,
            "ALTER TABLE num_arr ALTER COLUMN nu TYPE NUMERIC[]",
        );
        let num_defs_after = query_rows(
            &engine,
            "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
             WHERE t.relname = 'num_arr' AND NOT i.indisprimary ORDER BY c.relname",
        );
        assert_eq!(
            num_defs_after, num_defs_before,
            "storage={storage}: numeric[] pg_get_indexdef drifted across ALTER COLUMN TYPE"
        );
        assert!(
            matches!(
                execute_sql(
                    &engine,
                    "INSERT INTO num_arr VALUES (10, 10, ARRAY[1.23, 2.50], ARRAY[9.99])"
                ),
                Err(Error::UniqueViolation { .. })
            ),
            "storage={storage}: uq_n102 must still reject duplicate {{1.23, 2.50}} after ALTER"
        );
        exec(
            &engine,
            "INSERT INTO num_arr VALUES (11, 10, ARRAY[1.00, 3.00], ARRAY[9.99])",
        );
        assert!(
            matches!(
                execute_sql(
                    &engine,
                    "INSERT INTO num_arr VALUES (12, 10, ARRAY[8.88], ARRAY[1.23, 2.50])"
                ),
                Err(Error::UniqueViolation { .. })
            ),
            "storage={storage}: uq_nu must still reject duplicate {{1.23, 2.50}} after ALTER"
        );
        exec(
            &engine,
            "INSERT INTO num_arr VALUES (13, 10, ARRAY[8.88], ARRAY[1.00, 3.00])",
        );
        // Same semantics on pg_get_indexdef-restored num_dst.
        exec(
            &engine,
            "INSERT INTO num_dst VALUES (1, 10, ARRAY[1.23, 2.50], ARRAY[1.23, 2.50])",
        );
        assert!(
            matches!(
                execute_sql(
                    &engine,
                    "INSERT INTO num_dst VALUES (2, 10, ARRAY[1.23, 2.50], ARRAY[9.99])"
                ),
                Err(Error::UniqueViolation { .. })
            ),
            "storage={storage}: restored uq_n102_clone must reject duplicate {{1.23, 2.50}}"
        );
        exec(
            &engine,
            "INSERT INTO num_dst VALUES (3, 10, ARRAY[1.00, 3.00], ARRAY[1.00, 3.00])",
        );

        // 3. EXTRACT & POSITION deparse using keyword syntax (`FROM` / `IN`), surviving
        // pg_get_indexdef restore and ALTER COLUMN TYPE.
        exec(
            &engine,
            &format!(
                "CREATE TABLE ep_t (id INT PRIMARY KEY, ts TIMESTAMP, s TEXT) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            &format!(
                "CREATE TABLE ep_dst (id INT PRIMARY KEY, ts TIMESTAMP, s TEXT) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            "INSERT INTO ep_t VALUES (1, TIMESTAMP '2025-06-15 12:00:00', 'hello'), \
             (2, TIMESTAMP '2021-01-01 00:00:00', 'world')",
        );
        for ddl in [
            "CREATE INDEX ix_ext ON ep_t ((extract(year FROM ts)))",
            "CREATE INDEX ix_ext_desc ON ep_t ((extract(year FROM ts)) DESC)",
            "CREATE INDEX ix_ext_pred ON ep_t (id) WHERE extract(year FROM ts) > 2020",
            "CREATE INDEX ix_pos ON ep_t ((position('lo' IN s)))",
            "CREATE INDEX ix_pos_desc ON ep_t ((position('lo' IN s)) DESC)",
            "CREATE INDEX ix_pos_pred ON ep_t (id) WHERE position('lo' IN s) > 0",
        ] {
            exec(&engine, ddl);
        }
        wait_ordered_indexes_ready(&engine, "ep_t");
        let ep_defs = query_rows(
            &engine,
            "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
             WHERE t.relname = 'ep_t' AND NOT i.indisprimary ORDER BY c.relname",
        );
        for row in &ep_defs {
            let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
                panic!("unexpected row: {row:?}");
            };
            assert!(
                !def_sql.contains("extract('") && !def_sql.contains("position('lo',"),
                "storage={storage}: comma syntax leaked in {name}: {def_sql}"
            );
            let cloned = def_sql
                .replace("ON public.ep_t", "ON public.ep_dst")
                .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
            exec(&engine, &cloned);
        }
        exec(&engine, "ALTER TABLE ep_t ALTER COLUMN ts TYPE TIMESTAMP");
        exec(&engine, "ALTER TABLE ep_t ALTER COLUMN s TYPE VARCHAR(100)");

        // 4 & 5. 2D PG_ARRAY_INDEX (no extra inner parens) & BIT_NOT (`~ `) spacing.
        exec(
            &engine,
            &format!(
                "CREATE TABLE fg2_t (id INT PRIMARY KEY, a INT, b INT, arr2d INT[][]) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            &format!(
                "CREATE TABLE fg2_dst (id INT PRIMARY KEY, a INT, b INT, arr2d INT[][]) WITH (storage = '{storage}')"
            ),
        );
        for ddl in [
            "CREATE INDEX ix_2d ON fg2_t ((arr2d[1][2]))",
            "CREATE INDEX ix_2d_lit ON fg2_t (((ARRAY[ARRAY[a, b]])[1][2]))",
            "CREATE INDEX ix_bnot ON fg2_t (((~(-2))))",
        ] {
            exec(&engine, ddl);
        }
        wait_ordered_indexes_ready(&engine, "fg2_t");
        let fg2_defs = query_rows(
            &engine,
            "SELECT c.relname, pg_get_indexdef(i.indexrelid) \
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid \
             WHERE t.relname = 'fg2_t' AND NOT i.indisprimary ORDER BY c.relname",
        );
        for row in &fg2_defs {
            let (Value::Text(name), Value::Text(def_sql)) = (&row[0], &row[1]) else {
                panic!("unexpected row: {row:?}");
            };
            match name.as_ref() {
                "ix_2d" => assert!(
                    def_sql.contains("(arr2d[1][2])") && !def_sql.contains("(arr2d[1])[2]"),
                    "storage={storage}: bad 2D subscript deparse: {def_sql}"
                ),
                "ix_2d_lit" => assert!(
                    def_sql.contains("((ARRAY[ARRAY[a, b]])[1][2])")
                        && !def_sql.contains(")[1])[2]"),
                    "storage={storage}: bad nested ARRAY literal 2D subscript deparse: {def_sql}"
                ),
                "ix_bnot" => assert!(
                    def_sql.contains("(~ -2)") && !def_sql.contains("(~-2)"),
                    "storage={storage}: unspaced BIT_NOT deparse: {def_sql}"
                ),
                other => panic!("unexpected index {other}"),
            }
            let cloned = def_sql
                .replace("ON public.fg2_t", "ON public.fg2_dst")
                .replace(&format!("INDEX {name}"), &format!("INDEX {name}_clone"));
            exec(&engine, &cloned);
        }

        verify_clean(&engine);
        engine.close().unwrap();
    }
}

/// Shared harness verifying that direct string-literal casts preserve byte-identical
/// `pg_get_indexdef`, `ON CONFLICT`, and `OrderedIndex` plans across `ALTER COLUMN TYPE`
/// and `pg_get_indexdef` restore.
fn run_text_literal_cast_roundtrip_cases(
    storage: &str,
    seed: u64,
    lit_cases: &[(&str, &str, &str, &str, &str, &str)],
) {
    let vfs = Arc::new(SimVfs::new(seed));
    let engine = Engine::create(vfs, EngineConfig::default()).expect("create engine");

    for &(tag, col_ty, active_val, noise_val, pred_sql, query_pred) in lit_cases {
        let tbl = format!("df_{tag}");
        let dst = format!("dfr_{tag}");
        let idx = format!("uix_{tag}");
        let dst_idx = format!("uix_{tag}_r");
        exec(
            &engine,
            &format!(
                "CREATE TABLE {tbl} (id INT PRIMARY KEY, k INT, x {col_ty}) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            &format!(
                "CREATE TABLE {dst} (id INT PRIMARY KEY, k INT, x {col_ty}) WITH (storage = '{storage}')"
            ),
        );
        exec(
            &engine,
            &format!("INSERT INTO {tbl} VALUES (1, 1, {active_val})"),
        );
        exec(
            &engine,
            &format!("INSERT INTO {tbl} SELECT g, g, {noise_val} FROM generate_series(2, 120) g"),
        );
        exec(
            &engine,
            &format!("INSERT INTO {dst} VALUES (1, 1, {active_val})"),
        );
        exec(
            &engine,
            &format!("INSERT INTO {dst} SELECT g, g, {noise_val} FROM generate_series(2, 120) g"),
        );
        exec(
            &engine,
            &format!("CREATE UNIQUE INDEX {idx} ON {tbl} (k) WHERE {pred_sql}"),
        );
        wait_ordered_indexes_ready(&engine, &tbl);

        let def_before = query_rows(
            &engine,
            &format!("SELECT pg_get_indexdef(c.oid) FROM pg_class c WHERE c.relname = '{idx}'"),
        );
        let Value::Text(ref def_sql) = def_before[0][0] else {
            panic!("unexpected indexdef row: {def_before:?}");
        };
        assert!(
            !def_sql.contains("CAST("),
            "storage={storage} tag={tag}: unexpected CAST(...) in initial def: {def_sql}"
        );
        let restored_sql = def_sql
            .replace(&format!("ON public.{tbl}"), &format!("ON public.{dst}"))
            .replace(&format!("INDEX {idx}"), &format!("INDEX {dst_idx}"));
        exec(&engine, &restored_sql);
        wait_ordered_indexes_ready(&engine, &dst);

        exec(
            &engine,
            &format!(
                "INSERT INTO {tbl} VALUES (901, 1, {active_val}) \
                 ON CONFLICT (k) WHERE {pred_sql} DO NOTHING"
            ),
        );
        assert!(
            explain_text(
                &engine,
                &format!("SELECT id FROM {tbl} WHERE {query_pred} AND k = 1")
            )
            .contains(&format!("OrderedIndex {idx}")),
            "storage={storage} tag={tag}: expected OrderedIndex before ALTER"
        );

        exec(
            &engine,
            &format!("ALTER TABLE {tbl} ALTER COLUMN x TYPE {col_ty}"),
        );
        let def_after = query_rows(
            &engine,
            &format!("SELECT pg_get_indexdef(c.oid) FROM pg_class c WHERE c.relname = '{idx}'"),
        );
        assert_eq!(
            def_after, def_before,
            "storage={storage} tag={tag}: pg_get_indexdef drifted across ALTER COLUMN TYPE"
        );
        exec(
            &engine,
            &format!(
                "INSERT INTO {tbl} VALUES (902, 1, {active_val}) \
                 ON CONFLICT (k) WHERE {pred_sql} DO NOTHING"
            ),
        );
        assert!(
            explain_text(
                &engine,
                &format!("SELECT id FROM {tbl} WHERE {query_pred} AND k = 1")
            )
            .contains(&format!("OrderedIndex {idx}")),
            "storage={storage} tag={tag}: lost OrderedIndex after ALTER"
        );
        exec(
            &engine,
            &format!(
                "INSERT INTO {dst} VALUES (903, 1, {active_val}) \
                 ON CONFLICT (k) WHERE {pred_sql} DO NOTHING"
            ),
        );
        assert!(
            explain_text(
                &engine,
                &format!("SELECT id FROM {dst} WHERE {query_pred} AND k = 1")
            )
            .contains(&format!("OrderedIndex {dst_idx}")),
            "storage={storage} tag={tag}: lost OrderedIndex after pg_get_indexdef restore"
        );
    }

    verify_clean(&engine);
    engine.close().expect("close engine");
}

const NONFINITE_FLOAT_LIT_CASES: &[(&str, &str, &str, &str, &str, &str)] = &[
    (
        "d_inf",
        "DOUBLE PRECISION",
        "1.0::double precision",
        "'Infinity'::double precision",
        "x < 'Infinity'",
        "x < 'Infinity'",
    ),
    (
        "f_inf",
        "REAL",
        "1.0::real",
        "'Infinity'::real",
        "x < 'Infinity'",
        "x < 'Infinity'",
    ),
    (
        "d_ninf",
        "DOUBLE PRECISION",
        "1.0::double precision",
        "'-Infinity'::double precision",
        "x > '-Infinity'",
        "x > '-Infinity'",
    ),
    (
        "f_ninf",
        "REAL",
        "1.0::real",
        "'-Infinity'::real",
        "x > '-Infinity'",
        "x > '-Infinity'",
    ),
    (
        "d_nan",
        "DOUBLE PRECISION",
        "1.0::double precision",
        "'NaN'::double precision",
        "x <> 'NaN'",
        "x <> 'NaN'",
    ),
    (
        "f_nan",
        "REAL",
        "1.0::real",
        "'NaN'::real",
        "x <> 'NaN'",
        "x <> 'NaN'",
    ),
];

#[test]
fn deparse_text_literal_casts_uuid_bytea_jsonb_roundtrip() {
    const CASES: &[(&str, &str, &str, &str, &str, &str)] = &[
        (
            "uuid",
            "UUID",
            "'00000000-0000-0000-0000-000000000002'::uuid",
            "'00000000-0000-0000-0000-000000000001'::uuid",
            "x <> '00000000-0000-0000-0000-000000000001'",
            "x > '00000000-0000-0000-0000-000000000001'",
        ),
        (
            "bytea",
            "BYTEA",
            "'\\x01'::bytea",
            "'\\x00'::bytea",
            "x <> '\\x00'",
            "x > '\\x00'",
        ),
        (
            "jsonb",
            "JSONB",
            "'{\"a\":2}'::jsonb",
            "'{\"a\":1}'::jsonb",
            "x <> '{\"a\":1}'",
            "x <> '{\"a\":1}'",
        ),
    ];
    for (idx, storage) in ["row", "column"].into_iter().enumerate() {
        run_text_literal_cast_roundtrip_cases(storage, 9710 + idx as u64, CASES);
    }
}

#[test]
fn deparse_text_literal_casts_nonfinite_float_row() {
    run_text_literal_cast_roundtrip_cases("row", 9720, NONFINITE_FLOAT_LIT_CASES);
}

#[test]
fn deparse_text_literal_casts_nonfinite_float_column() {
    run_text_literal_cast_roundtrip_cases("column", 9721, NONFINITE_FLOAT_LIT_CASES);
}

#[test]
fn builtin_scalar_op_immutability_and_multidim_array_parity() {
    let vfs = Arc::new(SimVfs::new(9730));
    let engine = Arc::new(Engine::create(vfs, EngineConfig::default()).unwrap());
    execute_sql(&engine, "CREATE TYPE mood_imm AS ENUM ('sad', 'happy')").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE imm_t (\
            id INT PRIMARY KEY, \
            m mood_imm, \
            tz TIMESTAMPTZ, \
            ts TIMESTAMP, \
            txt TEXT, \
            tz_arr TIMESTAMPTZ[], \
            ts_arr TIMESTAMP[], \
            int_arr INT[]\
        )",
    )
    .unwrap();

    // Every non-immutable scalar/array expression must be rejected with 42P17 (InvalidObjectDefinition).
    for sql in [
        "CREATE INDEX idx_qi_enum ON imm_t (quote_ident(m))",
        "CREATE INDEX idx_qi_tz ON imm_t (quote_ident(tz))",
        "CREATE INDEX idx_aa_tz_ts ON imm_t (array_append(tz_arr, ts))",
        "CREATE INDEX idx_ap_ts_tz ON imm_t (array_prepend(ts, tz_arr))",
        "CREATE INDEX idx_ac_tz_ts ON imm_t (array_cat(tz_arr, ts_arr))",
        "CREATE INDEX idx_arr_tz_ts ON imm_t ((ARRAY[tz, ts]::timestamptz[]))",
    ] {
        let err = execute_sql(&engine, sql).unwrap_err();
        assert!(
            matches!(
                err,
                Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidObjectDefinition,
                    ..
                }
            ),
            "expected InvalidObjectDefinition (42P17) for {sql:?}, got {err:?}"
        );
    }

    // Immutable `quote_ident(txt)` is allowed and matches index scan exactly.
    execute_sql(
        &engine,
        "CREATE INDEX idx_qi_txt ON imm_t (quote_ident(txt))",
    )
    .unwrap();
    wait_ordered_indexes_ready(&engine, "imm_t");
    execute_sql(
        &engine,
        "INSERT INTO imm_t VALUES (1, 'happy', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00', 'select', NULL, NULL, ARRAY[1, 2])",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id FROM imm_t WHERE quote_ident(txt) = '\"select\"'"
        ),
        vec![vec![Value::Int32(1)]]
    );

    // Multidimensional `ARRAY[int_arr]` in an expression index rejects NULL `int_arr` identically
    // to `SELECT ARRAY[int_arr]`.
    execute_sql(&engine, "CREATE INDEX idx_md ON imm_t ((ARRAY[int_arr]))").unwrap();
    wait_ordered_indexes_ready(&engine, "imm_t");
    let err = execute_sql(
        &engine,
        "INSERT INTO imm_t VALUES (2, 'sad', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00', 'ok', NULL, NULL, NULL)",
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::InvalidQuery { ref message, .. } if message.contains("multidimensional arrays")),
        "expected multidimensional array error for NULL array column in index, got {err:?}"
    );
}
