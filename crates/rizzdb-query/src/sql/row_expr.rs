//! Evaluation of expressions over at most one table row, bound once per statement by
//! [`rizzdb_sql::row_bind`] (ADR-0062).

use rizzdb_core::{Error, Result, Row, TableDef, Value};
use rizzdb_sql::ast::SqlExpr;
use rizzdb_sql::row_bind::RowBinder;
pub(super) use rizzdb_sql::row_bind::{BoundRowExpr as RowExpr, RowClause, RowScope};

use super::expr_eval::eval_typed_expr;

/// Evaluation of a [`RowExpr`].
pub(super) trait RowEval {
    /// Evaluates a constant expression.
    fn eval_constant(&self) -> Result<Value>;
    /// Evaluates over `row` of `def` (and `excluded` for an `ON CONFLICT` scope).
    fn eval_row(&self, def: &TableDef, row: &Row, excluded: Option<&Row>) -> Result<Value>;
}

impl RowEval for RowExpr {
    fn eval_constant(&self) -> Result<Value> {
        debug_assert!(self.inputs.is_empty());
        eval_typed_expr(&self.expr, &[], &[])
    }

    fn eval_row(&self, def: &TableDef, row: &Row, excluded: Option<&Row>) -> Result<Value> {
        if self.inputs.is_empty() {
            return eval_typed_expr(&self.expr, &[], &[]);
        }
        let mut vals = Vec::with_capacity(self.inputs.len());
        for &(is_excluded, cid) in &self.inputs {
            let src = if is_excluded {
                excluded.ok_or_else(|| Error::InvalidQuery {
                    message: "EXCLUDED is only available in ON CONFLICT DO UPDATE".to_owned(),
                })?
            } else {
                row
            };
            vals.push(src.slot(def, cid).clone());
        }
        eval_typed_expr(&self.expr, &vals, &[])
    }
}

/// Binds and evaluates a constant expression (no column references, aggregates or
/// subqueries).
pub(super) fn eval_constant_expr(expr: &SqlExpr) -> Result<Value> {
    RowExpr::bind(expr, RowScope::Constant, RowClause::ANY)?.eval_constant()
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

    /// Binds `expr` in this scope (see [`RowBinder::bind`]).
    pub(super) fn bind(&self, expr: &SqlExpr, clause: RowClause<'_>) -> Result<RowExpr> {
        if self.binder.get().is_none() {
            let _ = self.binder.set(RowBinder::new(self.scope)?);
        }
        self.binder
            .get()
            .expect("binder is set above")
            .bind(expr, clause)
    }
}
