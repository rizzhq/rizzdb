//! Evaluation of expressions over at most one table row, bound once per statement by
//! [`rizzdb_sql::row_bind`] (ADR-0062).

use rizzdb_core::{Error, Result, Row, TableDef, Value};
use rizzdb_sql::row_bind::RowBinder;
pub(super) use rizzdb_sql::row_bind::{BoundRowExpr as RowExpr, RowClause, RowScope};

use super::expr_eval::{eval_typed_expr, eval_typed_expr_with_catalog};

/// Evaluation of a [`RowExpr`].
pub(super) trait RowEval {
    /// Evaluates a constant expression.
    fn eval_constant(&self, res: &dyn rizzdb_core::ctx::Resources) -> Result<Value>;
    /// Evaluates a constant expression with a transaction-scoped catalog-function dispatcher.
    fn eval_constant_with_catalog(
        &self,
        res: &dyn rizzdb_core::ctx::Resources,
        catalog_funcs: &rizzdb_exec::ctx::CatalogFuncs,
    ) -> Result<Value>;
    /// Evaluates over `row` of `def` (and `excluded` for an `ON CONFLICT` scope).
    fn eval_row(
        &self,
        res: &dyn rizzdb_core::ctx::Resources,
        def: &TableDef,
        row: &Row,
        excluded: Option<&Row>,
    ) -> Result<Value>;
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
    fn eval_constant(&self, res: &dyn rizzdb_core::ctx::Resources) -> Result<Value> {
        debug_assert!(self.inputs.is_empty());
        eval_typed_expr(res, &self.expr, &[], &[])
    }

    fn eval_constant_with_catalog(
        &self,
        res: &dyn rizzdb_core::ctx::Resources,
        catalog_funcs: &rizzdb_exec::ctx::CatalogFuncs,
    ) -> Result<Value> {
        debug_assert!(self.inputs.is_empty());
        eval_typed_expr_with_catalog(res, &self.expr, &[], &[], catalog_funcs)
    }

    fn eval_row(
        &self,
        res: &dyn rizzdb_core::ctx::Resources,
        def: &TableDef,
        row: &Row,
        excluded: Option<&Row>,
    ) -> Result<Value> {
        if self.inputs.is_empty() {
            return eval_typed_expr(res, &self.expr, &[], &[]);
        }
        let mut vals = Vec::with_capacity(self.inputs.len());
        for &(is_excluded, cid) in &self.inputs {
            let src = if is_excluded {
                excluded.ok_or_else(|| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "EXCLUDED is only available in ON CONFLICT DO UPDATE".to_owned(),
                })?
            } else {
                row
            };
            vals.push(src.slot(def, cid).clone());
        }
        eval_typed_expr(res, &self.expr, &vals, &[])
    }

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

/// A [`RowBinder`] built on its first use, shared by the expressions of one statement.
pub(super) struct LazyRowBinder<'a> {
    scope: RowScope<'a>,
    binder: std::cell::OnceCell<RowBinder<'a>>,
}

impl<'a> LazyRowBinder<'a> {
    pub(super) fn new(scope: RowScope<'a>) -> Self {
        Self {
            scope,
            binder: std::cell::OnceCell::new(),
        }
    }

    /// Parses and binds `sql` in this scope with `catalog` available (e.g. for enum casts).
    pub(super) fn bind_with_catalog<C: rizzdb_sql::CatalogLookup>(
        &self,
        catalog: &C,
        sql: &str,
        clause: RowClause<'_>,
    ) -> Result<RowExpr> {
        if self.binder.get().is_none() {
            let _ = self.binder.set(RowBinder::new(self.scope)?);
        }
        self.binder
            .get()
            .expect("binder is set above")
            .bind_sql_with_catalog(catalog, sql, clause)
    }
}
