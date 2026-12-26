//! Row-level subquery evaluation for DML expressions (`UPDATE SET`, `RETURNING`, `ON CONFLICT`,
//! `INSERT VALUES`) using the single-authority short-circuit guard extractor (`split.rs`) and
//! volatility-guarded [`ApplyStep`] memoization (`apply.rs`).

use std::collections::HashMap;

use rizzdb_core::{Result, TableId, Value};
use rizzdb_sql::TypedExpr;

use crate::expr::Env;
use crate::storage::Storage;

use super::apply::{ApplyStep, Memo, pulled_to_steps};
use super::cte::subquery_of;
use super::split::pull_all_guarded;

/// A compiled row expression for DML clauses (`VALUES`, `UPDATE SET`, `ON CONFLICT`, `RETURNING`)
/// that may contain zero or more scalar, `EXISTS`, `IN`, or `ARRAY` subqueries (uncorrelated or
/// correlated against `0..input_len`) with exact SQL short-circuit guards.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct RowExprPlan {
    expr: TypedExpr,
    steps: Vec<ApplyStep>,
}

impl RowExprPlan {
    /// Plans `expr` over a row of `input_len` slots, returning `None` if `expr` or any nested
    /// subquery uses an unsupported shape.
    pub(crate) fn of(expr: &TypedExpr, input_len: usize) -> Option<Self> {
        let mut has_sub = false;
        crate::select::walk(expr, |n| {
            has_sub |= subquery_of(n).is_some();
        });
        if !has_sub {
            return crate::select::covered(expr).then(|| Self {
                expr: expr.clone(),
                steps: Vec::new(),
            });
        }
        let mut rewritten = expr.clone();
        let mut pulled = Vec::new();
        let mut ok = true;
        pull_all_guarded(&mut rewritten, input_len, &mut pulled, &mut ok);
        if !ok {
            return None;
        }
        let steps = pulled_to_steps(&pulled, true, true)?;
        crate::select::covered(&rewritten).then_some(Self {
            expr: rewritten,
            steps,
        })
    }

    pub(crate) fn has_subqueries(&self) -> bool {
        !self.steps.is_empty()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        crate::select::calls_expr(&self.expr, names) || self.steps.iter().any(|s| s.calls(names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        for s in &mut self.steps {
            s.number_scans(next);
        }
    }

    pub(crate) fn tables(&self) -> Vec<TableId> {
        self.steps.iter().flat_map(|s| s.tables()).collect()
    }

    pub(crate) fn eval_pure(&self, input: &[Value], env: &Env<'_>) -> Result<Value> {
        debug_assert!(self.steps.is_empty());
        crate::expr::eval_row(&self.expr, input, &[], env)
    }

    pub(crate) fn eval(
        &self,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Value> {
        if self.steps.is_empty() {
            return crate::expr::eval_row(&self.expr, input, &[], env);
        }
        let mut memos: Vec<HashMap<Vec<Value>, Memo>> = vec![HashMap::new(); self.steps.len()];
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        self.eval_cached(input, env, storage, &mut memos, &mut held)
    }

    fn eval_cached(
        &self,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
        memos: &mut [HashMap<Vec<Value>, Memo>],
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        if self.steps.is_empty() {
            return crate::expr::eval_row(&self.expr, input, &[], env);
        }
        let mut row = Vec::with_capacity(input.len() + self.steps.len());
        row.extend_from_slice(input);
        for (step, memo) in self.steps.iter().zip(memos.iter_mut()) {
            let v = step.eval_row(memo, &row, *env, storage, held)?;
            row.push(v);
        }
        crate::expr::eval_row(&self.expr, &row, &[], env)
    }
}

/// Evaluates a slice of [`RowExprPlan`]s with per-step memoization across rows of a DML
/// statement (`UPDATE`, `INSERT VALUES`, `RETURNING`).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct RowExprMemos(Vec<Vec<HashMap<Vec<Value>, Memo>>>);

impl RowExprMemos {
    pub(crate) fn new<'a>(plans: impl IntoIterator<Item = &'a RowExprPlan>) -> Self {
        Self(
            plans
                .into_iter()
                .map(|p| vec![HashMap::new(); p.steps.len()])
                .collect(),
        )
    }

    pub(crate) fn eval(
        &mut self,
        idx: usize,
        plan: &RowExprPlan,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
        held: &mut rizzdb_core::ctx::Reservation<'_>,
    ) -> Result<Value> {
        plan.eval_cached(input, env, storage, &mut self.0[idx], held)
    }
}
