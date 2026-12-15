//! SQL expression evaluator: arithmetic (`+`, `-`, `*`, `/`, unary `-`),
//! `CASE [operand] WHEN ... THEN ... [ELSE ...] END`, scalar functions (`COALESCE`, `NULLIF`,
//! `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`).

use std::cmp::Ordering;

use rizzdb_core::{DataType, Error, Result, Value};

pub(crate) fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

pub(super) fn value_data_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

pub(super) use rizzdb_core::SqlSetKey as SqlSetValue;

/// Type-checked SQL comparison (`NULL` propagates as `Ok(None)`, incompatible types return
/// `Error::InvalidQuery` instead of panicking in `Value::sql_cmp`, and mixed-scale `Decimal`s
/// compare exactly via 128-bit rescaling; ADR-0026).
pub(super) fn safe_sql_cmp(a: &Value, b: &Value) -> Result<Option<Ordering>> {
    a.sql_cmp_mixed(b)
}

thread_local! {
    /// Statement-scoped UTC wall-clock timestamp in microseconds since Unix epoch so
    /// `CURRENT_TIMESTAMP` / `NOW()` / `CURRENT_DATE` are consistent across all rows of a
    /// single SQL statement.
    static STMT_NOW_MICROS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Captures a consistent UTC timestamp for the duration of one SQL statement.
pub(super) struct StatementClockGuard {
    prev: Option<i64>,
}

impl StatementClockGuard {
    pub(super) fn enter() -> Self {
        let prev = STMT_NOW_MICROS.with(|c| c.replace(Some(system_utc_micros())));
        Self { prev }
    }
}

impl Drop for StatementClockGuard {
    fn drop(&mut self) {
        STMT_NOW_MICROS.with(|c| c.set(self.prev));
    }
}

/// Reads wall-clock UTC microseconds strictly for SQL `CURRENT_TIMESTAMP` / `NOW()` /
/// `CURRENT_DATE` (never used for engine scheduling, durability, or liveness; ADR-0017).
#[allow(clippy::disallowed_methods)]
fn system_utc_micros() -> i64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_micros()).unwrap_or(i64::MAX)
}

pub(super) fn current_stmt_utc_micros() -> i64 {
    STMT_NOW_MICROS
        .with(|c| c.get())
        .unwrap_or_else(system_utc_micros)
}

/// Validates that a `WHERE`, `HAVING`, or searched `CASE WHEN` predicate evaluated to a SQL
/// boolean (`Bool` or `NULL`), rejecting integers/strings/other non-boolean values instead of
/// silently treating them as `false`.
pub(super) use rizzdb_exec::expr::expect_bool_condition;

pub(super) use super::agg_state::ExprAggState;
pub(super) use super::select_exec::{
    apply_post_ops_with_keys, cmp_order_val, orders, reconcile_result_columns, reconcile_sort_keys,
    rows_to_result_set,
};
pub(super) use rizzdb_exec::funcs::MAX_SCALAR_STRING_BYTES;

/// Formats values as a PostgreSQL text array, under the thread-local budget.
pub(super) fn format_pg_array_values(values: &[Value]) -> Result<Value> {
    rizzdb_exec::funcs::format_pg_array_values(
        &super::catalog_funcs::BudgetResources::current(),
        values,
    )
}

/// Evaluates a bound and type-coerced [`rizzdb_sql::TypedExpr`] against a row tuple and optional
/// outer correlated row stack using integer [`rizzdb_sql::SlotId`] indexing (zero post-bind string
/// column lookups; `ADR-0062`).
/// Runs `f` with the evaluation environment of the running statement: its budget and the
/// catalog functions.
pub(in crate::sql) fn with_env<R>(f: impl FnOnce(&rizzdb_exec::expr::Env<'_>) -> R) -> R {
    let rc = super::catalog_funcs::BudgetResources::current();
    let env = rizzdb_exec::expr::Env {
        params: &[],
        rc: &rc,
        catalog_funcs: Some(&super::catalog_funcs::eval_catalog_func),
    };
    f(&env)
}

pub(super) fn eval_typed_expr(
    expr: &rizzdb_sql::TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
) -> Result<Value> {
    with_env(|env| rizzdb_exec::expr::eval_row(expr, row, outer_rows, env))
}

#[cfg(test)]
mod typed_ir_tests {
    use super::*;
    use rizzdb_sql::{
        BindMode, ColumnBinding, ExprType, ScopeId, SlotId, TypedExpr, ast::Statement,
        ast::parse_sql, bind_and_coerce_select, describe_stmt,
    };
    use std::sync::Arc;

    #[test]
    fn describe_binder_vec_expr_and_eval_typed_expr_agree_on_types_and_values() {
        let engine = rizzdb_txn::Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(0x17A9)),
            rizzdb_txn::EngineConfig::default(),
        )
        .unwrap();
        super::super::execute_sql(
            &engine,
            "CREATE TABLE items (id INT PRIMARY KEY, weight FLOAT64, qty INT)",
        )
        .unwrap();
        super::super::execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 2.5, 4), (2, 1.5, 10)",
        )
        .unwrap();

        let sql = "SELECT CASE WHEN qty > 5 THEN id ELSE weight END AS mix, \
                   qty * 2 + 1 AS score FROM items";
        let stmt = parse_sql(sql).unwrap();
        let Statement::Select(sel) = &stmt else {
            panic!("expected SELECT");
        };
        let txn = engine.begin_read_only();
        let catalog = super::super::ReaderCatalog(&txn);
        let desc = describe_stmt(&catalog, &stmt, 0).unwrap();
        let mut params = [];
        let bound = bind_and_coerce_select(&catalog, sel, BindMode::Strict, &mut params).unwrap();
        assert_eq!(
            desc.columns.as_deref(),
            Some(bound.output_schema.as_slice())
        );
        assert_eq!(
            bound.output_schema[0],
            ("mix".to_owned(), DataType::Float64)
        );
        assert_eq!(
            bound.output_schema[1],
            ("score".to_owned(), DataType::Int64)
        );

        // Vectorized compiler consumes the exact coerced TypedExpr via SlotId without string lookup.
        let compiled_score = super::super::vec_expr::compile_typed_expr(&bound.projections[1].expr)
            .expect("score must compile cleanly in vec_expr");
        assert_eq!(compiled_score.data_type(), DataType::Int64);

        // Row-level SlotId evaluator matches exact coerced types and values.
        let row0 = vec![Value::Int64(1), Value::float(2.5), Value::Int64(4)];
        let row1 = vec![Value::Int64(2), Value::float(1.5), Value::Int64(10)];
        assert_eq!(
            eval_typed_expr(&bound.projections[0].expr, &row0, &[]).unwrap(),
            Value::float(2.5)
        );
        assert_eq!(
            eval_typed_expr(&bound.projections[0].expr, &row1, &[]).unwrap(),
            Value::float(2.0)
        );
        assert_eq!(
            eval_typed_expr(&bound.projections[1].expr, &row1, &[]).unwrap(),
            Value::Int64(21)
        );

        // Correlated outer slot (`depth = 1`) resolves by integer coordinate with zero string lookup.
        let corr = TypedExpr::Cmp {
            op: rizzdb_core::ast::CmpOp::Eq,
            lhs: Box::new(TypedExpr::Column(ColumnBinding {
                scope: ScopeId(1),
                slot: SlotId(0),
                depth: 0,
                data_type: DataType::Int64,
            })),
            rhs: Box::new(TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(2),
                depth: 1,
                data_type: DataType::Int64,
            })),
        };
        assert_eq!(
            eval_typed_expr(&corr, &[Value::Int64(10)], &[&row1]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_typed_expr(&corr, &[Value::Int64(99)], &[&row1]).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(corr.expr_type(), ExprType::Known(DataType::Bool));
    }
}
