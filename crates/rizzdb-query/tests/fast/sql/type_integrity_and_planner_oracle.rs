//! Type-integrity, non-rounding `Decimal` parameter predicate, `Float32` index-guard, and
//! Planner Access-Path Invariant Oracle tests (docs/internals/sql-and-types.md).

use std::sync::Arc;

use rizzdb_core::{Error, Value};
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig};

use super::{query_rows, wait_ordered_indexes_ready};

fn explain(engine: &Engine, sql: &str, params: &[Value]) -> String {
    let prep = prepare_sql(&format!("EXPLAIN {sql}"))
        .unwrap_or_else(|e| panic!("prepare EXPLAIN {sql} failed: {e}"));
    match prep
        .execute(engine, params)
        .unwrap_or_else(|e| panic!("execute EXPLAIN {sql} failed: {e}"))
    {
        SqlResult::Explain(plan) => plan,
        other => panic!("expected Explain for {sql}, got {other:?}"),
    }
}

fn query_params(engine: &Engine, sql: &str, params: &[Value]) -> Vec<Vec<Value>> {
    let prep = prepare_sql(sql).unwrap_or_else(|e| panic!("prepare {sql} failed: {e}"));
    match prep
        .execute(engine, params)
        .unwrap_or_else(|e| panic!("execute {sql} failed: {e}"))
    {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

fn assert_type_mismatch(engine: &Engine, sql: &str) {
    let err = execute_sql(engine, sql).expect_err(&format!("expected TypeMismatch for: {sql}"));
    assert!(
        matches!(err, Error::TypeMismatch { .. }),
        "expected Error::TypeMismatch (42804) for `{sql}`, got {err:?}"
    );
}

fn assert_err(engine: &Engine, sql: &str) {
    assert!(
        execute_sql(engine, sql).is_err(),
        "expected error for `{sql}`, but succeeded"
    );
}

fn eval_scalar(engine: &Engine, expr_sql: &str) -> Value {
    query_rows(engine, &format!("SELECT {expr_sql}"))[0][0].clone()
}

/// Verifies native `Value::Uuid([u8; 16])`, strict 3-tier SQL coercion across writes/DDL/queries,
/// typed array `||` operators, `ARRAY[bytea]` formatting, and WAL/reopen durability (docs/internals/sql-and-types.md).
#[test]
fn sql_uuid_and_array_type_integrity_and_reopen() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(3851));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE uq (id UUID PRIMARY KEY, alt UUID UNIQUE, note TEXT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE TABLE src (t TEXT)").unwrap();
        execute_sql(
            &engine,
            "INSERT INTO src VALUES ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'), ('definitely not a uuid')",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO uq VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'canonical literal')",
        )
        .unwrap();

        // Untyped uppercase UUID literal canonicalizes to the same 16-byte UUID and hits PK violation.
        assert!(
            matches!(
                execute_sql(
                    &engine,
                    "INSERT INTO uq VALUES ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11', NULL, 'dup')"
                ),
                Err(Error::DuplicateKey { .. })
            ),
            "uppercase UUID literal must match canonical lowercase PK ({storage})"
        );

        // Text-typed expressions cannot be implicitly assigned to UUID columns.
        assert_type_mismatch(
            &engine,
            "INSERT INTO uq SELECT t, t, 'dup via INSERT..SELECT' FROM src WHERE t LIKE 'A0%'",
        );
        assert_type_mismatch(
            &engine,
            "INSERT INTO uq SELECT t, NULL, 'garbage' FROM src WHERE t LIKE 'def%'",
        );
        assert_type_mismatch(
            &engine,
            "INSERT INTO uq VALUES ('x' || 'y', NULL, 'garbage via expression')",
        );
        assert_type_mismatch(&engine, "UPDATE uq SET alt = note::text");
        assert_type_mismatch(
            &engine,
            "INSERT INTO uq VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', NULL, 'x') \
             ON CONFLICT (id) DO UPDATE SET alt = EXCLUDED.note",
        );

        // Explicit `::uuid` cast validates and canonicalizes, catching duplicate PK and bad syntax.
        assert!(matches!(
            execute_sql(
                &engine,
                "INSERT INTO uq SELECT t::uuid, NULL, 'cast dup' FROM src WHERE t LIKE 'A0%'"
            ),
            Err(Error::DuplicateKey { .. })
        ));
        assert_err(
            &engine,
            "INSERT INTO uq SELECT t::uuid, NULL, 'cast bad' FROM src WHERE t LIKE 'def%'",
        );

        // Cross-domain UUID/Text comparisons, LIKE, and length-bounded varchar/char casts fail.
        assert_err(&engine, "SELECT id = note FROM uq");
        assert_err(&engine, "SELECT id LIKE 'a0%' FROM uq");
        assert_err(&engine, "SELECT id::varchar(10) FROM uq");
        assert_err(&engine, "SELECT id::char(10) FROM uq");
        assert_err(
            &engine,
            "ALTER TABLE uq ADD COLUMN u2 UUID DEFAULT 'not-a-uuid'",
        );

        // `gen_random_uuid()` yields native `Value::Uuid`.
        let generated = query_rows(
            &engine,
            "SELECT gen_random_uuid(), pg_typeof(gen_random_uuid())",
        );
        assert!(matches!(generated[0][0], Value::Uuid(_)));
        assert_eq!(generated[0][1], Value::text("uuid"));

        // Arrays: typed `||`, element type checks, and rejection of text/mismatched array writes.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE tags (id INT PRIMARY KEY, xs INT[], ts TEXT[]) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO tags VALUES (1, '{1,2,3}', '{a,b}'), (2, '{4}', '{c}')",
        )
        .unwrap();

        let concat = query_rows(
            &engine,
            "SELECT ARRAY[1,2] || 3, 3 || ARRAY[1,2], ARRAY[1,2] || ARRAY[3], \
             pg_typeof(ARRAY[1,2] || 3), pg_typeof(3 || ARRAY[1,2]), pg_typeof(ARRAY[1,2] || ARRAY[3])",
        );
        assert_eq!(
            concat[0],
            vec![
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int32,
                        "{1,2,3}"
                    )
                    .unwrap()
                ),
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int32,
                        "{3,1,2}"
                    )
                    .unwrap()
                ),
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int32,
                        "{1,2,3}"
                    )
                    .unwrap()
                ),
                Value::text("integer[]"),
                Value::text("integer[]"),
                Value::text("integer[]"),
            ]
        );

        execute_sql(
            &engine,
            "UPDATE tags SET xs = xs || 4, ts = ts || 'c' WHERE id = 1",
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT xs, ts FROM tags WHERE id = 1"),
            vec![vec![
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Int32,
                        "{1,2,3,4}"
                    )
                    .unwrap()
                ),
                Value::Array(
                    rizzdb_core::ArrayVal::parse_pg_text(
                        rizzdb_core::ArrayElemType::Text,
                        "{a,b,c}"
                    )
                    .unwrap()
                ),
            ]]
        );

        assert_type_mismatch(
            &engine,
            "INSERT INTO tags VALUES (3, ARRAY['x','y'], ARRAY[1,2])",
        );
        assert_type_mismatch(
            &engine,
            "INSERT INTO tags VALUES (4, 'no' || 'array', NULL)",
        );
        assert_err(&engine, "SELECT xs = 'foo'::text FROM tags");
        assert_err(&engine, "SELECT ARRAY[1, 'x']");
        assert_err(&engine, "SELECT ARRAY[1, 'x'::text]");
        assert_err(&engine, "SELECT ARRAY_APPEND(ARRAY[1,2], 'x'::text)");
        assert_err(&engine, "SELECT ARRAY_CAT(ARRAY[1,2], ARRAY['a'])");
        assert_err(
            &engine,
            "ALTER TABLE tags ADD COLUMN bad_arr INT[] DEFAULT 'not-an-array'",
        );

        // `ARRAY[bytea]` formats hex-escaped elements instead of empty strings.
        let bytea_arr = query_rows(&engine, r"SELECT ARRAY['\x0102'::bytea, '\xff'::bytea]");
        assert_eq!(
            bytea_arr[0][0].pg_text().as_deref(),
            Some(r#"{"\\x0102","\\xff"}"#),
            "ARRAY[bytea] must preserve non-empty hex-escaped bytea values"
        );
        assert!(matches!(bytea_arr[0][0], Value::Array(_)));

        // Empty typed array literals (`ARRAY[]::uuid[]`, `ARRAY[]::timestamptz[]`) retain their
        // declared array type and satisfy strict assignment checks.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE tz_uuid_arr (id UUID PRIMARY KEY, tags UUID[], stamps TIMESTAMPTZ[]) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO tz_uuid_arr VALUES \
             ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', \
              ARRAY['a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid], \
              ARRAY['2025-06-15 10:30:00+00'::timestamptz]), \
             ('ffffffff-ffff-4fff-bfff-ffffffffffff', ARRAY[]::uuid[], ARRAY[]::timestamptz[])",
        )
        .unwrap();
        assert_eq!(
            query_rows(
                &engine,
                "SELECT pg_typeof(ARRAY[]::uuid[]), pg_typeof(ARRAY[]::timestamptz[]), pg_typeof(ARRAY[]::int[])"
            ),
            vec![vec![
                Value::text("uuid[]"),
                Value::text("timestamp with time zone[]"),
                Value::text("integer[]"),
            ]]
        );

        // Secondary index on UUID + reopen durability across WAL/manifest.
        execute_sql(&engine, "CREATE INDEX uq_alt_idx ON uq (alt)").unwrap();
        wait_ordered_indexes_ready(&engine, "uq");
        drop(engine);

        let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
        let rows = query_rows(
            &reopened,
            "SELECT id, alt, pg_typeof(id) FROM uq WHERE id = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'",
        );
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0][0], Value::Uuid(_)));
        assert_eq!(rows[0][0], rows[0][1]);
        assert_eq!(rows[0][2], Value::text("uuid"));
        assert_eq!(
            query_rows(&reopened, "SELECT id, xs, ts FROM tags ORDER BY id"),
            vec![
                vec![
                    Value::Int32(1),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Int32,
                            "{1,2,3,4}"
                        )
                        .unwrap()
                    ),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Text,
                            "{a,b,c}"
                        )
                        .unwrap()
                    ),
                ],
                vec![
                    Value::Int32(2),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Int32,
                            "{4}"
                        )
                        .unwrap()
                    ),
                    Value::Array(
                        rizzdb_core::ArrayVal::parse_pg_text(
                            rizzdb_core::ArrayElemType::Text,
                            "{c}"
                        )
                        .unwrap()
                    ),
                ],
            ]
        );
    }
}

/// Verifies `WHERE dec_col <op> $1` preserves parameter natural scale without rounding to the
/// column's scale or overflowing (docs/internals/sql-and-types.md).
#[test]
fn decimal_where_param_never_silently_rounds() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(3852)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE prices (id INT PRIMARY KEY, price DECIMAL(10, 2) UNIQUE) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        let mut vals = vec![
            "(1, 10.55)".to_owned(),
            "(2, 10.56)".to_owned(),
            "(3, 10.57)".to_owned(),
            "(4, NULL)".to_owned(),
        ];
        for i in 100..400 {
            vals.push(format!("({i}, {i}.00)"));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO prices VALUES {}", vals.join(", ")),
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "prices");

        let p_10_555 = eval_scalar(&engine, "10.555");
        let p_10_550 = eval_scalar(&engine, "10.550");
        let p_high_scale = eval_scalar(&engine, "10.555555555555");

        // Exact equality on 10.555 must match 0 rows (never round to 10.56) and fold to Nothing.
        assert_eq!(
            query_params(
                &engine,
                "SELECT id FROM prices WHERE price = $1 ORDER BY id",
                std::slice::from_ref(&p_10_555),
            ),
            Vec::<Vec<Value>>::new()
        );
        let plan_eq_miss = explain(
            &engine,
            "SELECT id FROM prices WHERE price = $1",
            std::slice::from_ref(&p_10_555),
        );
        assert!(
            plan_eq_miss.contains("Empty") && !plan_eq_miss.contains("TableColumnsScan"),
            "fractional off-scale equality should fold to Empty ({storage}):\n{plan_eq_miss}"
        );

        // Trailing-zero 10.550 equals 10.55 and uses the unique index (not full scan).
        assert_eq!(
            query_params(
                &engine,
                "SELECT id FROM prices WHERE price = $1 ORDER BY id",
                std::slice::from_ref(&p_10_550),
            ),
            vec![vec![Value::Int32(1)]]
        );
        let plan_eq_hit = explain(
            &engine,
            "SELECT id FROM prices WHERE price = $1",
            std::slice::from_ref(&p_10_550),
        );
        assert!(
            !plan_eq_hit.contains("TableColumnsScan"),
            "trailing-zero Decimal equality must use index ({storage}):\n{plan_eq_hit}"
        );

        // Inequalities with 10.555 and high-scale 10.555555555555 never round or overflow.
        for p in [&p_10_555, &p_high_scale] {
            assert_eq!(
                query_params(
                    &engine,
                    "SELECT id FROM prices WHERE price < $1 ORDER BY id",
                    std::slice::from_ref(p),
                ),
                vec![vec![Value::Int32(1)]]
            );
            assert_eq!(
                query_params(
                    &engine,
                    "SELECT id FROM prices WHERE price <= $1 ORDER BY id",
                    std::slice::from_ref(p),
                ),
                vec![vec![Value::Int32(1)]]
            );
            assert_eq!(
                query_params(
                    &engine,
                    "SELECT id FROM prices WHERE price > $1 AND id <= 4 ORDER BY id",
                    std::slice::from_ref(p),
                ),
                vec![vec![Value::Int32(2)], vec![Value::Int32(3)]]
            );
            assert_eq!(
                query_params(
                    &engine,
                    "SELECT id FROM prices WHERE price >= $1 AND id <= 4 ORDER BY id",
                    std::slice::from_ref(p),
                ),
                vec![vec![Value::Int32(2)], vec![Value::Int32(3)]]
            );
        }
    }
}

/// Verifies `Float32` indexed columns preserve signed-zero (`-0.0 = 0.0`) and PostgreSQL `NaN`
/// total-order semantics identically to an unindexed full scan.
#[test]
fn float32_indexed_preserves_signed_zero_and_nan() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(3853)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE f32t (id INT PRIMARY KEY, f REAL) WITH (storage = '{storage}')"),
        )
        .unwrap();
        execute_sql(&engine, "CREATE TABLE f32t_scan (id INT, f REAL)").unwrap();
        execute_sql(&engine, "CREATE INDEX f32t_f_idx ON f32t (f)").unwrap();
        let rows_sql =
            "VALUES (1, (-0.0)::real), (2, 0.0::real), (3, 1.5::real), (4, 'NaN'::real), (5, NULL)";
        execute_sql(&engine, &format!("INSERT INTO f32t {rows_sql}")).unwrap();
        execute_sql(&engine, &format!("INSERT INTO f32t_scan {rows_sql}")).unwrap();
        wait_ordered_indexes_ready(&engine, "f32t");

        for pred in [
            "f = 0.0::real",
            "f = (-0.0)::real",
            "f = 'NaN'::real",
            "f > 0.0::real",
            "f <= 0.0::real",
        ] {
            let got = query_rows(
                &engine,
                &format!("SELECT id FROM f32t WHERE {pred} ORDER BY id"),
            );
            let want = query_rows(
                &engine,
                &format!("SELECT id FROM f32t_scan WHERE {pred} ORDER BY id"),
            );
            assert_eq!(
                got, want,
                "Float32 indexed mismatch for `{pred}` ({storage})"
            );
        }
        assert_eq!(
            query_rows(
                &engine,
                "SELECT id FROM f32t WHERE f = 0.0::real ORDER BY id"
            ),
            vec![vec![Value::Int32(1)], vec![Value::Int32(2)]],
            "-0.0::real must equal 0.0::real ({storage})"
        );
    }
}

/// Permanent Planner Access-Path Invariant Oracle (docs/internals/sql-and-types.md):
/// over `(row, column) × column types × (literal, same/cross-width param, CAST($1), CAST(col))
/// × (=, IN, <, <=, >, >=, LookupJoin)`, asserts BOTH:
/// 1. Exact result equivalence against an unindexed full-scan oracle table (including NULLs,
///    boundary values, and out-of-range values that fold to `AlwaysFalse` / `AlwaysTrue`), and
/// 2. Fast `EXPLAIN` access path selection (never falling back to `TableColumnsScan`) on every
///    eligible keyed/indexed query.
#[test]
fn planner_access_path_invariant_oracle() {
    for storage in ["row", "column"] {
        let engine = Engine::create(Arc::new(SimVfs::new(3854)), EngineConfig::default()).unwrap();

        // Populate enough rows (> 256) so index selectivity beats full scan on point/narrow-range queries.
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE idx_i16 (k SMALLINT PRIMARY KEY, v INT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE TABLE scan_i16 (k SMALLINT, v INT)").unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE idx_i32 (k INT PRIMARY KEY, v INT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE TABLE scan_i32 (k INT, v INT)").unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE idx_i64 (k BIGINT PRIMARY KEY, v INT) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE TABLE scan_i64 (k BIGINT, v INT)").unwrap();

        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE idx_null (id INT PRIMARY KEY, k INT, d DECIMAL(10,2), dt DATE, ts TIMESTAMP, u UUID, s TEXT, f REAL) \
                 WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE scan_null (id INT, k INT, d DECIMAL(10,2), dt DATE, ts TIMESTAMP, u UUID, s TEXT, f REAL)",
        )
        .unwrap();
        for col in ["k", "d", "dt", "ts", "u", "s", "f"] {
            execute_sql(
                &engine,
                &format!("CREATE INDEX idx_null_{col} ON idx_null ({col})"),
            )
            .unwrap();
        }

        let mut i16_vals = Vec::new();
        let mut i32_vals = Vec::new();
        let mut i64_vals = Vec::new();
        for i in 0..300i32 {
            let k16 = if i == 0 {
                i16::MIN
            } else if i == 299 {
                i16::MAX
            } else {
                i as i16
            };
            let k32 = if i == 0 {
                i32::MIN
            } else if i == 299 {
                i32::MAX
            } else {
                i
            };
            let k64 = i64::from(k32);
            i16_vals.push(format!("({k16}, {i})"));
            i32_vals.push(format!("({k32}, {i})"));
            i64_vals.push(format!("({k64}, {i})"));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO idx_i16 VALUES {}", i16_vals.join(", ")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO scan_i16 VALUES {}", i16_vals.join(", ")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO idx_i32 VALUES {}", i32_vals.join(", ")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO scan_i32 VALUES {}", i32_vals.join(", ")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO idx_i64 VALUES {}", i64_vals.join(", ")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO scan_i64 VALUES {}", i64_vals.join(", ")),
        )
        .unwrap();

        let mut null_vals = Vec::new();
        for i in 0..300i32 {
            if i % 50 == 0 {
                null_vals.push(format!("({i}, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"));
            } else {
                let day = (i % 28) + 1;
                let month = ((i / 28) % 12) + 1;
                let u = format!("00000000-0000-4000-8000-{i:012x}");
                null_vals.push(format!(
                    "({i}, {i}, {i}.50, DATE '2024-{month:02}-{day:02}', \
                     TIMESTAMP '2024-{month:02}-{day:02} 00:00:00', '{u}', 's{i:03}', {i}.5::real)"
                ));
            }
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO idx_null VALUES {}", null_vals.join(", ")),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("INSERT INTO scan_null VALUES {}", null_vals.join(", ")),
        )
        .unwrap();
        wait_ordered_indexes_ready(&engine, "idx_null");

        let assert_equiv_and_fast = |idx_sql: &str,
                                     scan_sql: &str,
                                     params: &[Value],
                                     require_fast: bool,
                                     label: &str| {
            let got = query_params(&engine, idx_sql, params);
            let want = query_params(&engine, scan_sql, params);
            assert_eq!(
                got, want,
                "result mismatch ({storage}) [{label}]: {idx_sql}"
            );
            if require_fast {
                let plan = explain(&engine, idx_sql, params);
                assert!(
                    !plan.contains("TableColumnsScan"),
                    "expected fast access path, got full scan ({storage}) [{label}]: {idx_sql}\n{plan}"
                );
            }
        };

        // 1. Primary-key cross-width & CAST unwrapping across Int16 / Int32 / Int64.
        let pk_cases = vec![
            // Int32 PK with int2 / int4 / int8 / CAST($1) / CAST(col)
            (
                "idx_i32",
                "scan_i32",
                "k = $1",
                vec![Value::Int16(77)],
                true,
                "i32=i16_param",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = $1",
                vec![Value::Int32(77)],
                true,
                "i32=i32_param",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = $1",
                vec![Value::Int64(77)],
                true,
                "i32=i64_param",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = $1",
                vec![Value::Int64(3_000_000_000)],
                true,
                "i32=i64_oor_hi",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = $1",
                vec![Value::Int64(-3_000_000_000)],
                true,
                "i32=i64_oor_lo",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = $1::int",
                vec![Value::Int16(77)],
                true,
                "i32=cast_i16_to_i32",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = $1::bigint",
                vec![Value::Int16(77)],
                true,
                "i32=cast_i16_to_i64",
            ),
            (
                "idx_i32",
                "scan_i32",
                "CAST(k AS BIGINT) = $1",
                vec![Value::Int64(77)],
                true,
                "cast_i32_col=i64",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = 77::bigint",
                vec![],
                true,
                "i32=i64_lit",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k = 3000000000::bigint",
                vec![],
                true,
                "i32=i64_oor_lit",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k IN ($1, $2)",
                vec![Value::Int16(5), Value::Int16(6)],
                true,
                "i32_in_i16_params",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k IN ($1, $2)",
                vec![Value::Int64(5), Value::Int64(3_000_000_000)],
                true,
                "i32_in_i64_mixed_oor",
            ),
            (
                "idx_i32",
                "scan_i32",
                "k IN ($1, $2)",
                vec![Value::Int64(3_000_000_000), Value::Int64(-3_000_000_000)],
                true,
                "i32_in_all_oor",
            ),
            // Int16 PK with int4 / int8 in-range, boundary, out-of-range
            (
                "idx_i16",
                "scan_i16",
                "k = $1",
                vec![Value::Int32(77)],
                true,
                "i16=i32_param",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k = $1",
                vec![Value::Int64(i64::from(i16::MAX))],
                true,
                "i16=i64_max",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k = $1",
                vec![Value::Int64(40_000)],
                true,
                "i16=i64_oor_hi",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k = $1",
                vec![Value::Int32(-40_000)],
                true,
                "i16=i32_oor_lo",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k > $1",
                vec![Value::Int32(40_000)],
                true,
                "i16>oor_hi_empty",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k < $1",
                vec![Value::Int32(-40_000)],
                true,
                "i16<oor_lo_empty",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k < $1",
                vec![Value::Int32(40_000)],
                false,
                "i16<oor_hi_all",
            ),
            (
                "idx_i16",
                "scan_i16",
                "k >= $1 AND k <= $2",
                vec![Value::Int64(10), Value::Int64(15)],
                true,
                "i16_range_i64",
            ),
            // Int64 PK with int2 / int4 params & CAST
            (
                "idx_i64",
                "scan_i64",
                "k = $1",
                vec![Value::Int16(77)],
                true,
                "i64=i16_param",
            ),
            (
                "idx_i64",
                "scan_i64",
                "k = $1",
                vec![Value::Int32(77)],
                true,
                "i64=i32_param",
            ),
            (
                "idx_i64",
                "scan_i64",
                "k IN ($1, $2)",
                vec![Value::Int16(10), Value::Int32(20)],
                true,
                "i64_in_mixed",
            ),
        ];

        for (idx_t, scan_t, pred, params, require_fast, label) in &pk_cases {
            let idx_sql = format!("SELECT k, v FROM {idx_t} WHERE {pred} ORDER BY k");
            let scan_sql = format!("SELECT k, v FROM {scan_t} WHERE {pred} ORDER BY k");
            assert_equiv_and_fast(&idx_sql, &scan_sql, params, *require_fast, label);
        }

        // 2. Nullable indexed columns: AlwaysTrue bounds MUST still filter out NULL rows!
        let p_dec_hit = eval_scalar(&engine, "77.500");
        let p_dec_miss = eval_scalar(&engine, "77.505");
        let p_date = eval_scalar(&engine, "DATE '2024-02-05'");
        let p_ts_mid = eval_scalar(&engine, "TIMESTAMP '2024-02-05 00:00:00'");
        let p_ts_noon = eval_scalar(&engine, "TIMESTAMP '2024-02-05 12:00:00'");
        let p_uuid = eval_scalar(&engine, "UUID '00000000-0000-4000-8000-00000000004d'");

        let nullable_cases: Vec<(&str, Vec<Value>, bool, &str)> = vec![
            // AlwaysTrue on nullable INT column must exclude NULL rows!
            (
                "k < $1",
                vec![Value::Int64(3_000_000_000)],
                false,
                "nullable_i32_lt_always_true",
            ),
            (
                "k > $1",
                vec![Value::Int64(-3_000_000_000)],
                false,
                "nullable_i32_gt_always_true",
            ),
            (
                "k < 3000000000::bigint",
                vec![],
                false,
                "nullable_i32_lt_lit_always_true",
            ),
            (
                "k = $1",
                vec![Value::Int16(77)],
                true,
                "nullable_i32_eq_i16",
            ),
            (
                "k = $1",
                vec![Value::Int64(3_000_000_000)],
                true,
                "nullable_i32_eq_oor",
            ),
            // Decimal indexed
            (
                "d = $1",
                vec![p_dec_hit],
                true,
                "nullable_dec_eq_trailing_zero",
            ),
            (
                "d = $1",
                vec![p_dec_miss.clone()],
                true,
                "nullable_dec_eq_fractional_miss",
            ),
            (
                "d < $1",
                vec![p_dec_miss],
                false,
                "nullable_dec_lt_fractional",
            ),
            // Date / Timestamp cross-type indexed
            (
                "dt = $1",
                vec![p_ts_mid.clone()],
                true,
                "nullable_date_eq_ts_midnight",
            ),
            (
                "dt = $1",
                vec![p_ts_noon.clone()],
                true,
                "nullable_date_eq_ts_noon_empty",
            ),
            (
                "dt <= $1",
                vec![p_ts_noon],
                false,
                "nullable_date_le_ts_noon",
            ),
            ("ts = $1", vec![p_date], true, "nullable_ts_eq_date"),
            // UUID & Text indexed
            ("u = $1", vec![p_uuid], true, "nullable_uuid_eq"),
            (
                "s = $1",
                vec![Value::text("s077")],
                true,
                "nullable_text_eq",
            ),
            // Float32 indexed (must remain exact; index pushdown disabled for Float32)
            (
                "f = $1",
                vec![Value::Float32(rizzdb_core::F32::new(77.5))],
                false,
                "nullable_f32_eq",
            ),
        ];

        for (pred, params, require_fast, label) in &nullable_cases {
            let idx_sql = format!("SELECT id FROM idx_null WHERE {pred} ORDER BY id");
            let scan_sql = format!("SELECT id FROM scan_null WHERE {pred} ORDER BY id");
            assert_equiv_and_fast(&idx_sql, &scan_sql, params, *require_fast, label);
        }

        // 3. Cross-width LookupJoin: probe table (Int64 / Int16) joining into Int32 PK table.
        execute_sql(
            &engine,
            "CREATE TABLE probe_i64 (id INT PRIMARY KEY, fk BIGINT)",
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO probe_i64 VALUES (1, 10), (2, 77), (3, 3000000000), (4, NULL)",
        )
        .unwrap();
        let join_idx =
            "SELECT p.id, t.v FROM probe_i64 p JOIN idx_i32 t ON t.k = p.fk ORDER BY p.id";
        let join_scan =
            "SELECT p.id, t.v FROM probe_i64 p JOIN scan_i32 t ON t.k = p.fk ORDER BY p.id";
        let (join_rs, join_stats) =
            rizzdb_query::execute_sql_query_with_stats(&engine.begin_read_only(), join_idx)
                .unwrap();
        assert_eq!(
            join_rs.to_rows(),
            query_rows(&engine, join_scan),
            "cross-width join result mismatch ({storage})"
        );
        assert_eq!(
            join_stats.rows_fetched, 2,
            "cross-width integer PK join should execute keyed DriveLeft lookup fetching only matching keys ({storage}): stats={join_stats:?}"
        );

        // 4. InSet (`IN (SELECT ...)`) cross-width integer coercion & equivalence.
        let inset_idx = "SELECT k, v FROM idx_i32 WHERE k IN (SELECT fk FROM probe_i64) ORDER BY k";
        let inset_scan =
            "SELECT k, v FROM scan_i32 WHERE k IN (SELECT fk FROM probe_i64) ORDER BY k";
        assert_eq!(
            query_rows(&engine, inset_idx),
            query_rows(&engine, inset_scan),
            "cross-width IN (SELECT) result mismatch ({storage})"
        );
        let not_inset_idx = "SELECT COUNT(*) FROM idx_null WHERE k NOT IN (SELECT fk FROM probe_i64 WHERE fk IS NOT NULL)";
        let not_inset_scan = "SELECT COUNT(*) FROM scan_null WHERE k NOT IN (SELECT fk FROM probe_i64 WHERE fk IS NOT NULL)";
        assert_eq!(
            query_rows(&engine, not_inset_idx),
            query_rows(&engine, not_inset_scan),
            "cross-width NOT IN (SELECT) with NULL LHS mismatch ({storage})"
        );

        // 5. Length-bounded `CAST(s AS VARCHAR(3))` must NOT be unwrapped on scans or joins.
        let bounded_idx = "SELECT id FROM idx_null WHERE CAST(s AS VARCHAR(3)) = 's07' ORDER BY id";
        let bounded_scan =
            "SELECT id FROM scan_null WHERE CAST(s AS VARCHAR(3)) = 's07' ORDER BY id";
        assert_eq!(
            query_rows(&engine, bounded_idx),
            query_rows(&engine, bounded_scan),
            "CAST(s AS VARCHAR(3)) must not unwrap ({storage})"
        );
        assert!(
            !query_rows(&engine, bounded_idx).is_empty(),
            "CAST('s077' AS VARCHAR(3)) must match 's07' ({storage})"
        );

        // 6. Nullable indexed `ORDER BY k LIMIT 1` with AlwaysTrue bound (`k > -3000000000`)
        //    must still skip NULLs via residual filtering (never return 0 rows).
        let lim_idx = "SELECT id FROM idx_null WHERE k > $1 ORDER BY k ASC LIMIT 1";
        let lim_scan = "SELECT id FROM scan_null WHERE k > $1 ORDER BY k ASC LIMIT 1";
        let neg_oor = vec![Value::Int64(-3_000_000_000)];
        let got_lim = query_params(&engine, lim_idx, &neg_oor);
        let want_lim = query_params(&engine, lim_scan, &neg_oor);
        assert_eq!(
            got_lim, want_lim,
            "AlwaysTrue ORDER BY LIMIT mismatch ({storage})"
        );
        assert_eq!(got_lim.len(), 1, "must return 1 non-NULL row ({storage})");

        // 7. Cross-domain hash joins (`Date = Timestamp`, `Decimal = Int`, `Int = Decimal`).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT a.id, b.id FROM idx_null a JOIN scan_null b ON a.dt = b.ts \
                 WHERE a.id <= 10 ORDER BY a.id, b.id"
            ),
            query_rows(
                &engine,
                "SELECT a.id, b.id FROM scan_null a JOIN scan_null b ON a.dt = b.ts \
                 WHERE a.id <= 10 ORDER BY a.id, b.id"
            ),
            "Date = Timestamp join mismatch ({storage})"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT COUNT(*) FROM idx_i32 a JOIN idx_null b ON a.k = b.d"
            ),
            query_rows(
                &engine,
                "SELECT COUNT(*) FROM scan_i32 a JOIN scan_null b ON a.k = b.d"
            ),
            "Int = Decimal join mismatch ({storage})"
        );

        // 8. Text-typed Decimal WHERE param ("10.555") must not round to 10.56.
        assert_eq!(
            query_params(
                &engine,
                "SELECT id FROM idx_null WHERE d = $1",
                &[Value::text("77.505")],
            ),
            Vec::<Vec<Value>>::new(),
            "Text Decimal param 77.505 must not round to 77.50/77.51 ({storage})"
        );

        // 9. Lowered pattern / IN / BETWEEN checks reject UUID vs TEXT at bind time (even on empty).
        execute_sql(&engine, "CREATE TABLE empty_u (u UUID, t TEXT)").unwrap();
        assert_err(&engine, "SELECT u ILIKE '%a%' FROM empty_u");
        assert_err(&engine, "SELECT u LIKE '%a%' ESCAPE '\\' FROM empty_u");
        assert_err(&engine, "SELECT u ~* 'a' FROM empty_u");
        assert_err(&engine, "SELECT u IN (t) FROM empty_u");
        assert_err(&engine, "SELECT u BETWEEN t AND t FROM empty_u");
    }
}

/// Verifies `docs/internals/sql-and-types.md`: native binary `ArrayVal` ordered indexes (`ASC` and `DESC`), PG inner-NULL
/// ordering (`{1,2} < {1,NULL}`), mixed-scale `NUMERIC[]` equality/grouping, `JSON[]` rejection in
/// `ORDER BY`/`USING ORDERED`, and distinct `Value::Timestamptz` formatting across WAL reopen.
#[test]
fn native_array_ordered_index_asc_desc_mixed_scale_and_timestamptz() {
    for storage in ["row", "column"] {
        let vfs = Arc::new(SimVfs::new(0xA104));
        let engine = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!(
                "CREATE TABLE arr_ord (id INT PRIMARY KEY, xs INT[], ns NUMERIC(10,2)[], \
                 js JSON[], ts TIMESTAMP, tz TIMESTAMPTZ) WITH (storage = '{storage}')"
            ),
        )
        .unwrap();
        execute_sql(&engine, "CREATE INDEX arr_xs_asc ON arr_ord (xs ASC)").unwrap();
        execute_sql(&engine, "CREATE INDEX arr_xs_desc ON arr_ord (xs DESC)").unwrap();
        wait_ordered_indexes_ready(&engine, "arr_ord");

        // JSON[] is not orderable and cannot be indexed with USING ORDERED.
        assert_err(&engine, "CREATE INDEX arr_js_ord ON arr_ord (js)");
        assert_err(&engine, "SELECT id FROM arr_ord ORDER BY js");

        execute_sql(
            &engine,
            "INSERT INTO arr_ord VALUES \
             (1, '{}', '{1.0}', ARRAY['{\"a\":1}'::json], '2026-06-15 12:00:00', '2026-06-15 12:00:00+00'), \
             (2, '{1,NULL}', '{1.00}', ARRAY['{\"b\":2}'::json], '2026-06-15 12:00:00', '2026-06-15 12:00:00+00'), \
             (3, '{1,2}', '{2.50}', NULL, '2026-06-15 12:00:00', '2026-06-15 12:00:00+00'), \
             (4, '{2}', '{2.5}', NULL, '2026-06-15 12:00:00', '2026-06-15 12:00:00+00'), \
             (5, '{NULL}', NULL, NULL, '2026-06-15 12:00:00', '2026-06-15 12:00:00+00')",
        )
        .unwrap();

        // PG array order: {} < {1,2} < {1,NULL} < {2} < {NULL}.
        assert_eq!(
            query_rows(&engine, "SELECT id FROM arr_ord ORDER BY xs ASC"),
            vec![
                vec![Value::Int32(1)],
                vec![Value::Int32(3)],
                vec![Value::Int32(2)],
                vec![Value::Int32(4)],
                vec![Value::Int32(5)],
            ],
            "ASC array order mismatch ({storage})"
        );
        assert_eq!(
            query_rows(&engine, "SELECT id FROM arr_ord ORDER BY xs DESC"),
            vec![
                vec![Value::Int32(5)],
                vec![Value::Int32(4)],
                vec![Value::Int32(2)],
                vec![Value::Int32(3)],
                vec![Value::Int32(1)],
            ],
            "DESC array order mismatch ({storage})"
        );

        // Mixed-scale NUMERIC[] equality and GROUP BY.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT COUNT(*) FROM arr_ord WHERE ns = '{1.000}'::numeric(10,3)[]"
            ),
            vec![vec![Value::Int64(2)]],
            "mixed-scale NUMERIC[] equality mismatch ({storage})"
        );
        assert_eq!(
            query_rows(
                &engine,
                "SELECT COUNT(*) FROM (SELECT ns FROM arr_ord WHERE ns IS NOT NULL GROUP BY ns) g"
            ),
            vec![vec![Value::Int64(2)]],
            "mixed-scale NUMERIC[] GROUP BY mismatch ({storage})"
        );

        // WAL reopen preserves Value::Array and distinct Value::Timestamptz vs Value::Timestamp.
        drop(engine);
        let reopened = Engine::open(vfs, EngineConfig::default()).unwrap();
        let row = query_rows(&reopened, "SELECT xs, ts, tz FROM arr_ord WHERE id = 2");
        assert!(matches!(row[0][0], Value::Array(_)));
        assert_eq!(row[0][0].pg_text().as_deref(), Some("{1,NULL}"));
        assert!(matches!(row[0][1], Value::Timestamp(_)));
        assert_eq!(row[0][1].pg_text().as_deref(), Some("2026-06-15 12:00:00"));
        assert!(matches!(row[0][2], Value::Timestamptz(_)));
        assert_eq!(
            row[0][2].pg_text().as_deref(),
            Some("2026-06-15 12:00:00+00")
        );
    }
}

#[test]
fn sql_binder_r6_bool_case_insert_select_natural_full_join_cte_and_describe_oracle() {
    use rizzdb_core::DataType;
    use rizzdb_query::prepare_sql;

    let engine = Engine::create(Arc::new(SimVfs::new(0x5016)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t_bind (id INT PRIMARY KEY, v INT, d DATE, flag BOOL)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_bind VALUES (1, 10, DATE '2026-01-01', true)",
    )
    .unwrap();

    // 1. Bare `$1` in WHERE / HAVING / JOIN ON / ON CONFLICT WHERE infers Bool.
    let ro = engine.begin_read_only();
    let d_where = prepare_sql("SELECT id FROM t_bind WHERE $1")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_where.param_types, vec![Some(DataType::Bool)]);
    let d_having = prepare_sql("SELECT id FROM t_bind GROUP BY id HAVING $1")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_having.param_types, vec![Some(DataType::Bool)]);
    let d_on = prepare_sql("SELECT a.id FROM t_bind a JOIN t_bind b ON $1")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_on.param_types, vec![Some(DataType::Bool)]);
    // 2. Describe ON CONFLICT DO UPDATE with unqualified target col + `excluded.*` + WHERE $3.
    let d_upsert = prepare_sql(
        "INSERT INTO t_bind (id, v) VALUES ($1, $2) \
         ON CONFLICT (id) DO UPDATE SET v = v + excluded.v WHERE $3",
    )
    .unwrap()
    .describe(&ro)
    .unwrap();
    assert_eq!(
        d_upsert.param_types,
        vec![
            Some(DataType::Int32),
            Some(DataType::Int32),
            Some(DataType::Bool)
        ]
    );
    // 3. INSERT ... SELECT bare `$1` infers target column types (including across UNION).
    let d_ins_sel = prepare_sql("INSERT INTO t_bind (id, v, d) SELECT $1, $2, $3")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(
        d_ins_sel.param_types,
        vec![
            Some(DataType::Int32),
            Some(DataType::Int32),
            Some(DataType::Date)
        ]
    );
    drop(ro);

    // Executing `WHERE $1` with Bool param works.
    assert_eq!(
        query_params(
            &engine,
            "SELECT id FROM t_bind WHERE $1",
            &[Value::Bool(true)]
        ),
        vec![vec![Value::Int32(1)]]
    );

    // 4. Non-boolean operands in AND / OR / NOT / ON CONFLICT WHERE rejected at bind time.
    assert_err(&engine, "SELECT false AND 1");
    assert_err(&engine, "SELECT true OR 'abc'::text");
    assert_err(&engine, "SELECT NOT 42");
    assert_err(
        &engine,
        "INSERT INTO t_bind (id, v) VALUES (1, 20) \
         ON CONFLICT (id) DO UPDATE SET v = excluded.v WHERE 123",
    );

    // 5. Simple CASE comparability rejected at bind time (even on NULL::int vs 'abc'::text).
    assert_err(
        &engine,
        "SELECT CASE NULL::int WHEN 'abc'::text THEN 1 ELSE 2 END",
    );
    assert_err(&engine, "SELECT CASE 1 WHEN 'abc'::text THEN 1 ELSE 2 END");
    assert_err(
        &engine,
        "SELECT CASE v WHEN true THEN 1 ELSE 2 END FROM t_bind",
    );

    // 6. INSERT ... SELECT with bare params and UNION NULL/untyped-text coercion.
    let d2 = eval_scalar(&engine, "DATE '2026-01-02'");
    let prep_ins = prepare_sql("INSERT INTO t_bind (id, v, d) SELECT $1, $2, $3").unwrap();
    prep_ins
        .execute(&engine, &[Value::Int32(2), Value::Int32(20), d2])
        .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_bind (id, v, d) \
         SELECT 3, NULL, '2026-02-01' UNION ALL SELECT 4, NULL, '2026-02-02'",
    )
    .unwrap();
    assert_eq!(
        query_rows(
            &engine,
            "SELECT id, v FROM t_bind WHERE id >= 2 ORDER BY id"
        ),
        vec![
            vec![Value::Int32(2), Value::Int32(20)],
            vec![Value::Int32(3), Value::Null],
            vec![Value::Int32(4), Value::Null],
        ]
    );

    // 7. NATURAL FULL JOIN mixed integer widths widens merged column metadata to common type.
    execute_sql(
        &engine,
        "CREATE TABLE nfj_l (k SMALLINT PRIMARY KEY, lv INT)",
    )
    .unwrap();
    execute_sql(&engine, "CREATE TABLE nfj_r (k BIGINT PRIMARY KEY, rv INT)").unwrap();
    execute_sql(&engine, "INSERT INTO nfj_l VALUES (1, 10)").unwrap();
    execute_sql(&engine, "INSERT INTO nfj_r VALUES (100000, 20)").unwrap();
    let ro = engine.begin_read_only();
    let d_nfj = prepare_sql("SELECT k, lv, rv FROM nfj_l NATURAL FULL JOIN nfj_r")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_nfj.columns.as_ref().unwrap()[0].1, DataType::Int64);
    drop(ro);
    assert_eq!(
        query_rows(
            &engine,
            "SELECT k, lv, rv FROM nfj_l NATURAL FULL JOIN nfj_r ORDER BY k"
        ),
        vec![
            vec![Value::Int64(1), Value::Int32(10), Value::Null],
            vec![Value::Int64(100000), Value::Null, Value::Int32(20)],
        ]
    );

    // 8. Duplicate CTE names in the same WITH clause rejected at bind time.
    assert_err(
        &engine,
        "WITH c AS (SELECT 1 AS x), c AS (SELECT 2 AS x) SELECT * FROM c",
    );
    // Case-insensitive duplicate CTE names also rejected.
    assert_err(
        &engine,
        "WITH c AS (SELECT 1 AS x), C AS (SELECT 2 AS x) SELECT * FROM c",
    );
}

#[test]
fn cross_type_array_comparison_hashing_and_join_semantics() {
    let engine = Engine::create(Arc::new(SimVfs::new(0x8a51)), EngineConfig::default()).unwrap();

    // 1. Scalar mixed-type array comparisons (numeric & temporal families, inner NULLs, -0.0).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT \
                ARRAY[1::int] = ARRAY[1::bigint], \
                ARRAY[1::int] < ARRAY[2::bigint], \
                ARRAY[1::int, NULL] = ARRAY[1::bigint, NULL], \
                ARRAY[1::int, NULL] > ARRAY[1::bigint, 2::bigint], \
                ARRAY[1::int] IS DISTINCT FROM ARRAY[1::bigint], \
                NULLIF(ARRAY[1::int], ARRAY[1::bigint]) IS NULL, \
                ARRAY[1::smallint] = ARRAY[1.00::decimal(10,2)], \
                ARRAY[-0.0::double precision] = ARRAY[0.0::double precision], \
                ARRAY[DATE '2024-01-01'] = ARRAY[TIMESTAMP '2024-01-01 00:00:00']"
        ),
        vec![vec![
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
        ]]
    );

    // Incompatible array element families return InvalidQuery rather than panicking.
    assert_err(&engine, "SELECT ARRAY[1::int] = ARRAY['1'::text]");

    // 2. HashJoin, GROUP BY, DISTINCT, UNION, and ORDER BY across INT[] and BIGINT[].
    execute_sql(
        &engine,
        "CREATE TABLE arr_i32 (id INT PRIMARY KEY, a INT[])",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE arr_i64 (id INT PRIMARY KEY, a BIGINT[])",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO arr_i32 VALUES (1, ARRAY[1, 2]), (2, ARRAY[3, NULL]), (3, ARRAY[9])",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO arr_i64 VALUES (10, ARRAY[1::bigint, 2::bigint]), (20, ARRAY[3::bigint, NULL]), (30, ARRAY[8::bigint])",
    )
    .unwrap();

    // HashJoin across INT[] and BIGINT[] must find matching keys (equal hash + equal sql_set_eq).
    assert_eq!(
        query_rows(
            &engine,
            "SELECT l.id, r.id FROM arr_i32 l JOIN arr_i64 r ON l.a = r.a ORDER BY l.id"
        ),
        vec![
            vec![Value::Int32(1), Value::Int32(10)],
            vec![Value::Int32(2), Value::Int32(20)],
        ]
    );

    // UNION distinct deduplicates identical INT[] and BIGINT[] arrays.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT COUNT(*) FROM (SELECT a FROM arr_i32 UNION SELECT a FROM arr_i64) u"
        ),
        vec![vec![Value::Int64(4)]]
    );

    // GROUP BY over UNION ALL of INT[] and BIGINT[] merges equal arrays into the same group.
    assert_eq!(
        query_rows(
            &engine,
            "SELECT a, COUNT(*) FROM (SELECT a FROM arr_i32 UNION ALL SELECT a FROM arr_i64) u \
             GROUP BY a ORDER BY a"
        )
        .len(),
        4
    );
}

#[test]
fn sql_binder_r7_cte_depth_arith_json_natural_join_and_describe_parity_oracle() {
    use rizzdb_core::DataType;
    use rizzdb_query::prepare_sql;

    let engine = Engine::create(Arc::new(SimVfs::new(0x5017)), EngineConfig::default()).unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t_upd (id INT PRIMARY KEY, v INT, d DATE, j JSON)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "INSERT INTO t_upd VALUES (1, 10, DATE '2026-01-01', '{\"a\":1}'::json), (2, 20, DATE '2026-01-02', '{\"a\":2}'::json)",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE t_empty (id INT PRIMARY KEY, v INT, s TEXT, j JSON)",
    )
    .unwrap();

    // 1. Correlated CTE inside DML subquery (`row_bind` CTE depth + 1): must not OOB-panic.
    execute_sql(
        &engine,
        "UPDATE t_upd SET v = (WITH c AS (SELECT t_upd.v + 5 AS x) SELECT x FROM c)",
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM t_upd ORDER BY id"),
        vec![
            vec![Value::Int32(1), Value::Int32(15)],
            vec![Value::Int32(2), Value::Int32(25)],
        ]
    );

    // 2. Strict bind-time rejection of non-numeric unary `-` and binary arithmetic (even on empty).
    for bad in [
        "SELECT -true",
        "SELECT -'abc'",
        "SELECT 1 + 'a'",
        "SELECT 'a' + 1",
        "SELECT NULL + 'a'",
        "SELECT id FROM t_empty WHERE 1 + 'a'",
        "SELECT id FROM t_empty WHERE -true",
        "SELECT id FROM t_empty WHERE v + s > 0",
        // Ordered comparisons on Json must fail at bind time even on empty tables.
        "SELECT id FROM t_empty WHERE j < j",
        "SELECT id FROM t_empty WHERE j <= j",
        "SELECT id FROM t_empty WHERE j > j",
        "SELECT id FROM t_empty WHERE j >= j",
        "SELECT id FROM t_empty WHERE j BETWEEN j AND j",
        // NULLIF and ANY/ALL list/array comparability checks at bind time.
        "SELECT NULLIF(1, 'a') FROM t_empty",
        "SELECT id FROM t_empty WHERE 1 = ANY(ARRAY['a'])",
        "SELECT id FROM t_empty WHERE (v + 0) = ANY(ARRAY['a', 'b'])",
    ] {
        assert_err(&engine, bad);
    }

    // 3. NATURAL [FULL] JOIN uses single-authority BinaryTypeCoercer::comparison_type:
    // rejects INT[] vs TEXT[] while allowing INT[] vs BIGINT[].
    execute_sql(&engine, "CREATE TABLE nj_i32 (id INT PRIMARY KEY, a INT[])").unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nj_i64 (id INT PRIMARY KEY, a BIGINT[])",
    )
    .unwrap();
    execute_sql(
        &engine,
        "CREATE TABLE nj_txt (id INT PRIMARY KEY, a TEXT[])",
    )
    .unwrap();
    execute_sql(&engine, "INSERT INTO nj_i32 VALUES (1, ARRAY[1, 2])").unwrap();
    execute_sql(
        &engine,
        "INSERT INTO nj_i64 VALUES (1, ARRAY[1::bigint, 2::bigint])",
    )
    .unwrap();
    assert_err(&engine, "SELECT * FROM nj_i32 NATURAL JOIN nj_txt");
    assert_err(&engine, "SELECT * FROM nj_i32 NATURAL FULL JOIN nj_txt");
    assert_eq!(
        query_rows(&engine, "SELECT id FROM nj_i32 NATURAL JOIN nj_i64"),
        vec![vec![Value::Int32(1)]]
    );

    // 4. `describe` vs `bind` parity on UPDATE/DELETE `WHERE $1`, schema-qualified `public.t`,
    // and `INSERT ... SELECT $1, $2`.
    let ro = engine.begin_read_only();
    let d_upd_where = prepare_sql("UPDATE t_upd SET v = 1 WHERE $1")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_upd_where.param_types, vec![Some(DataType::Bool)]);

    let d_del_where = prepare_sql("DELETE FROM t_upd WHERE $1")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_del_where.param_types, vec![Some(DataType::Bool)]);

    let d_pub_upd = prepare_sql("UPDATE public.t_upd SET v = $1 WHERE t_upd.id = $2")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(
        d_pub_upd.param_types,
        vec![Some(DataType::Int32), Some(DataType::Int32)]
    );

    let d_ins_sel = prepare_sql("INSERT INTO t_upd (id, v, d) SELECT $1, $2, $3")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(
        d_ins_sel.param_types,
        vec![
            Some(DataType::Int32),
            Some(DataType::Int32),
            Some(DataType::Date),
        ]
    );
    drop(ro);

    // Execute the prepared `INSERT ... SELECT` with params matching `describe` (including Date).
    let prep = prepare_sql("INSERT INTO t_upd (id, v, d) SELECT $1, $2, $3").unwrap();
    prep.execute(
        &engine,
        &[
            Value::Int32(3),
            Value::Int32(30),
            eval_scalar(&engine, "DATE '2026-03-04'"),
        ],
    )
    .unwrap();
    assert_eq!(
        query_rows(&engine, "SELECT id, v FROM t_upd WHERE id = 3"),
        vec![vec![Value::Int32(3), Value::Int32(30)]]
    );

    // 5. Non-public schema DML `describe` parity, non-array ANY/ALL rejection, IS TRUE bool check,
    // and LIMIT window rejection.
    execute_sql(&engine, "CREATE SCHEMA s_r8").unwrap();
    execute_sql(&engine, "CREATE TABLE s_r8.t (id INT PRIMARY KEY, v INT)").unwrap();
    let ro = engine.begin_read_only();
    let d_schema_upd = prepare_sql("UPDATE s_r8.t SET v = t.id + $1 WHERE t.v = $2")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(
        d_schema_upd.param_types,
        vec![Some(DataType::Int32), Some(DataType::Int32)]
    );
    let d_schema_del = prepare_sql("DELETE FROM s_r8.t WHERE t.v = $1")
        .unwrap()
        .describe(&ro)
        .unwrap();
    assert_eq!(d_schema_del.param_types, vec![Some(DataType::Int32)]);
    drop(ro);

    for bad in [
        "SELECT 1 = ANY(1)",
        "SELECT 1 = ALL(5)",
        "SELECT id FROM t_empty WHERE id = ANY(true)",
        "SELECT id FROM t_empty WHERE id IS TRUE",
        "SELECT CASE WHEN false THEN 1 IS FALSE ELSE false END",
        "SELECT 1 LIMIT (ROW_NUMBER() OVER ())",
    ] {
        assert_err(&engine, bad);
    }
}

#[test]
fn sql_r9_unification_and_validation_regressions() {
    use rizzdb_core::DataType;

    for (seed, suffix) in [(0x5019u64, ""), (0x501au64, " WITH (storage = 'column')")] {
        let engine = Engine::create(Arc::new(SimVfs::new(seed)), EngineConfig::default()).unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, j JSON){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE t2 (id INT PRIMARY KEY){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            &format!("CREATE TABLE empty_t (id INT PRIMARY KEY, name TEXT, j JSON){suffix}"),
        )
        .unwrap();
        execute_sql(
            &engine,
            "INSERT INTO t VALUES (1, 'a', '{\"k\":1}'), (2, 'b', '{\"k\":2}')",
        )
        .unwrap();

        // 1. Persisted views run through the unified bind-and-coerce pipeline so CASE/COALESCE
        // mixed numeric literals execute cleanly and report unified types via DESCRIBE/pg_typeof.
        execute_sql(
            &engine,
            "CREATE VIEW v_coerced AS \
             SELECT id, CASE WHEN id = 1 THEN 1 ELSE 1.5 END AS c, COALESCE(1, 2.5) AS d FROM t",
        )
        .unwrap();
        let rows = query_rows(&engine, "SELECT id, c, d FROM v_coerced ORDER BY id");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0][1].format_text().as_deref(),
            Some("1.0"),
            "row0={rows:?}"
        );
        assert_eq!(
            rows[1][1].format_text().as_deref(),
            Some("1.5"),
            "row1={rows:?}"
        );
        assert_eq!(rows[0][2].format_text().as_deref(), Some("1.0"));
        let ro = engine.begin_read_only();
        let v_desc = prepare_sql("SELECT id, c, d FROM v_coerced")
            .unwrap()
            .describe(&ro)
            .unwrap();
        assert!(v_desc.columns.as_ref().unwrap()[1].1.is_decimal());
        assert!(v_desc.columns.as_ref().unwrap()[2].1.is_decimal());
        drop(ro);

        // 2. Persisted view referencing a mixed-case sequence quotes its regclass properly.
        execute_sql(&engine, r#"CREATE SEQUENCE "MixedSeq" START 10"#).unwrap();
        execute_sql(
            &engine,
            r#"CREATE VIEW v_seq AS SELECT nextval('"MixedSeq"') AS n"#,
        )
        .unwrap();
        assert_eq!(
            query_rows(&engine, "SELECT n FROM v_seq"),
            vec![vec![Value::Int64(10)]]
        );

        // 3. RETURNING NULL consistently describes as DataType::Text (matching SELECT NULL).
        let ro = engine.begin_read_only();
        for sql in [
            "INSERT INTO t (id, name) VALUES (99, 'z') RETURNING id, NULL AS n",
            "UPDATE t SET name = 'x' WHERE id = 1 RETURNING id, NULL AS n",
            "DELETE FROM t WHERE id = 1 RETURNING id, NULL AS n",
        ] {
            let desc = prepare_sql(sql).unwrap().describe(&ro).unwrap();
            let cols = desc.columns.unwrap();
            assert_eq!(cols[1], ("n".to_owned(), DataType::Text), "{sql}");
        }

        // 4. Strict DML describe/bind parity: malformed DML fails at describe() as well as bind().
        for bad_dml in [
            "INSERT INTO v_coerced VALUES (1, 1.0, 1.0)",
            "UPDATE v_coerced SET id = 2",
            "DELETE FROM v_coerced WHERE id = 1",
            "INSERT INTO t (id) VALUES (1, 2)",
            "INSERT INTO t (id, name) VALUES ('bad_int', 'x')",
            "INSERT INTO t (id, name) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET name = missing_col",
            "UPDATE t SET id = 1, id = 2",
            "UPDATE t SET id = 'bad_int'",
            "UPDATE t SET name = 'x' WHERE missing_col = 1",
            "UPDATE t SET name = 'x' WHERE id",
            "DELETE FROM t WHERE missing_col = 1",
            "DELETE FROM t WHERE id",
        ] {
            let prep = prepare_sql(bad_dml).unwrap();
            assert!(
                prep.describe(&ro).is_err(),
                "describe() must reject malformed DML: {bad_dml}"
            );
            assert_err(&engine, bad_dml);
        }
        drop(ro);

        // 5. IN (...) parses full expressions (boolean comparisons).
        assert_eq!(
            query_rows(
                &engine,
                "SELECT true IN (1 = 1, 2 = 3), false IN (1 = 2, 3 > 4)"
            ),
            vec![vec![Value::Bool(true), Value::Bool(true)]]
        );

        // 6. IS [NOT] UNKNOWN enforces boolean operand at bind time while evaluating PG semantics.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT true IS UNKNOWN, false IS UNKNOWN, NULL::bool IS UNKNOWN, \
                 NULL IS UNKNOWN, true IS NOT UNKNOWN, NULL IS NOT UNKNOWN"
            ),
            vec![vec![
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(false),
            ]]
        );
        for bad in [
            "SELECT 1 IS UNKNOWN",
            "SELECT 'a'::text IS NOT UNKNOWN",
            "SELECT id FROM empty_t WHERE id IS UNKNOWN",
        ] {
            assert_err(&engine, bad);
        }

        // 7. Empty ARRAY[]::type[] in ANY/ALL preserves element type for bind-time validation.
        assert_eq!(
            query_rows(
                &engine,
                "SELECT 1 = ANY(ARRAY[]::int[]), 1 = ALL(ARRAY[]::int[])"
            ),
            vec![vec![Value::Bool(false), Value::Bool(true)]]
        );
        for bad in [
            "SELECT 1 = ANY(ARRAY[]::text[])",
            "SELECT 'a'::text = ALL(ARRAY[]::int[])",
        ] {
            assert_err(&engine, bad);
        }

        // 8. Bind-time aggregate operand validation rejects invalid types even on 0-row tables.
        for bad in [
            "SELECT SUM(name) FROM empty_t",
            "SELECT AVG(name) FROM empty_t",
            "SELECT MIN(j) FROM empty_t",
            "SELECT MAX(j) FROM empty_t",
            "SELECT SUM(name) OVER () FROM empty_t",
            "SELECT MIN(j) OVER () FROM empty_t",
            "SELECT id FROM empty_t GROUP BY id ORDER BY SUM(name)",
        ] {
            assert_err(&engine, bad);
        }

        // 9. JOIN without ON (non-CROSS, non-NATURAL) and CROSS JOIN with ON are rejected.
        for bad in [
            "SELECT * FROM t INNER JOIN t2",
            "SELECT * FROM t JOIN t2",
            "SELECT * FROM t LEFT JOIN t2",
            "SELECT * FROM t LEFT OUTER JOIN t2",
            "SELECT * FROM t RIGHT JOIN t2",
            "SELECT * FROM t FULL JOIN t2",
            "SELECT * FROM t CROSS JOIN t2 ON true",
        ] {
            assert_err(&engine, bad);
        }
        // Valid CROSS JOIN, NATURAL JOIN, and comma join still work.
        assert_eq!(
            query_rows(&engine, "SELECT * FROM t CROSS JOIN t2").len(),
            0
        );
        assert_eq!(
            query_rows(&engine, "SELECT * FROM t NATURAL JOIN t2").len(),
            0
        );
        assert_eq!(query_rows(&engine, "SELECT * FROM t, t2").len(), 0);
    }
}
