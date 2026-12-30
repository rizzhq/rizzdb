//! SQL expression evaluator: arithmetic (`+`, `-`, `*`, `/`, unary `-`),
//! `CASE [operand] WHEN ... THEN ... [ELSE ...] END`, scalar functions (`COALESCE`, `NULLIF`,
//! `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`).

use rizzdb_core::{DataType, Error, Result, Value};

pub(crate) fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

pub(super) fn value_data_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// Evaluates a bound and type-coerced [`rizzdb_sql::TypedExpr`] against a row tuple and optional
/// outer correlated row stack using integer [`rizzdb_sql::SlotId`] indexing (zero post-bind string
/// column lookups; `ADR-0062`).
pub(super) fn eval_typed_expr(
    res: &dyn rizzdb_core::ctx::Resources,
    expr: &rizzdb_sql::TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
) -> Result<Value> {
    eval_typed_expr_with_catalog(
        res,
        expr,
        row,
        outer_rows,
        &super::catalog_funcs::eval_catalog_func,
    )
}

/// Like [`eval_typed_expr`], supplying a caller-provided catalog-function dispatcher (used by
/// `COPY FROM STDIN` to evaluate `DEFAULT nextval(...)` against the active transaction snapshot).
pub(super) fn eval_typed_expr_with_catalog(
    res: &dyn rizzdb_core::ctx::Resources,
    expr: &rizzdb_sql::TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
    catalog_funcs: &rizzdb_exec::ctx::CatalogFuncs,
) -> Result<Value> {
    let env = rizzdb_exec::expr::Env {
        params: rizzdb_exec::expr::EnvRef::Borrowed(&[]),
        rc: res,
        catalog_funcs: Some(catalog_funcs),
        scans: &[],
        cte_tables: None,
    };
    rizzdb_exec::expr::eval_row(expr, row, outer_rows, &env)
}

#[cfg(test)]
mod typed_ir_tests {
    use super::*;
    const RES: rizzdb_core::ctx::Unmetered = rizzdb_core::ctx::Unmetered { micros: 0 };
    use rizzdb_sql::{BoundStatement, ColumnBinding, ExprType, ScopeId, SlotId, TypedExpr};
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
        let parsed = rizzdb_sql::parse(sql).unwrap();
        let txn = engine.begin_read_only();
        let catalog = super::super::ReaderCatalog(&txn);
        let desc = rizzdb_sql::describe::describe(&catalog, &parsed, &[]).unwrap();
        let Ok(BoundStatement::Query(query)) = rizzdb_sql::bind(&parsed, &catalog, &[]) else {
            panic!("expected a query");
        };
        let bound = query.select;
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
            ("score".to_owned(), DataType::Int32)
        );

        // Row-level SlotId evaluator matches exact coerced types and values.
        let row0 = vec![Value::Int32(1), Value::float(2.5), Value::Int32(4)];
        let row1 = vec![Value::Int32(2), Value::float(1.5), Value::Int32(10)];
        assert_eq!(
            eval_typed_expr(&RES, &bound.projections[0].expr, &row0, &[]).unwrap(),
            Value::float(2.5)
        );
        assert_eq!(
            eval_typed_expr(&RES, &bound.projections[0].expr, &row1, &[]).unwrap(),
            Value::float(2.0)
        );
        assert_eq!(
            eval_typed_expr(&RES, &bound.projections[1].expr, &row1, &[]).unwrap(),
            Value::Int32(21)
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
            eval_typed_expr(&RES, &corr, &[Value::Int64(10)], &[&row1]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_typed_expr(&RES, &corr, &[Value::Int64(99)], &[&row1]).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(corr.expr_type(), ExprType::Known(DataType::Bool));
    }
}
