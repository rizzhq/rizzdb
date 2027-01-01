//! Evaluation of expressions over at most one table row, bound once per statement by
//! [`rizzdb_sql::row_bind`] (ADR-0062).

use rizzdb_core::{Result, Row, TableDef, Value};
pub(super) use rizzdb_sql::row_bind::{BoundRowExpr as RowExpr, RowClause, RowScope};

use super::expr_eval::eval_typed_expr_with_catalog;

/// Evaluation of a [`RowExpr`].
pub(super) trait RowEval {
    /// Evaluates over `row` of `def` with a transaction-scoped catalog-function dispatcher.
    fn eval_row_with_catalog(
        &self,
        res: &dyn rizzdb_core::ctx::Resources,
        def: &TableDef,
        row: &Row,
        catalog_funcs: &rizzdb_exec::ctx::CatalogFuncs,
    ) -> Result<Value>;
}

impl RowEval for RowExpr {
    fn eval_row_with_catalog(
        &self,
        res: &dyn rizzdb_core::ctx::Resources,
        def: &TableDef,
        row: &Row,
        catalog_funcs: &rizzdb_exec::ctx::CatalogFuncs,
    ) -> Result<Value> {
        if self.inputs.is_empty() {
            return eval_typed_expr_with_catalog(res, &self.expr, &[], &[], catalog_funcs);
        }
        let mut vals = Vec::with_capacity(self.inputs.len());
        for &(_, cid) in &self.inputs {
            vals.push(row.slot(def, cid).clone());
        }
        eval_typed_expr_with_catalog(res, &self.expr, &vals, &[], catalog_funcs)
    }
}
