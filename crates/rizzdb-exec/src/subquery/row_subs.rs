//! Row-level correlated subquery evaluation for DML expressions (`UPDATE SET`, `RETURNING`,
//! `ON CONFLICT`) with volatility-guarded memoization.

use std::collections::HashMap;

use rizzdb_core::{Result, TableId, Value};
use rizzdb_sql::{ColumnBinding, ExprType, ScopeId, SlotId, TypedExpr};

use crate::expr::Env;
use crate::storage::Storage;

use super::apply::{Correlated, Memo, correlated_of};
use super::cte::{flatten_derived, inline_ctes, subquery_mut, subquery_of};
use super::split::correlated_type;

/// A compiled row expression for DML clauses (`VALUES`, `UPDATE SET`, `ON CONFLICT`, `RETURNING`)
/// that may contain zero or more scalar, `EXISTS`, `IN`, or `ARRAY` subqueries (uncorrelated or
/// correlated against `0..input_len`).
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct RowExprPlan {
    expr: TypedExpr,
    subs: Vec<Correlated>,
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
                subs: Vec::new(),
            });
        }
        let mut rewritten = expr.clone();
        let mut subs = Vec::new();
        if !extract_row_subs(&mut rewritten, input_len, &mut subs) {
            return None;
        }
        crate::select::covered(&rewritten).then_some(Self {
            expr: rewritten,
            subs,
        })
    }

    pub(crate) fn has_subqueries(&self) -> bool {
        !self.subs.is_empty()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        crate::select::calls_expr(&self.expr, names)
            || self.subs.iter().any(|s| s.sub.plan.calls(names))
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        for s in &mut self.subs {
            s.sub.plan.number_scans(next);
        }
    }

    pub(crate) fn tables(&self) -> Vec<TableId> {
        self.subs.iter().flat_map(|s| s.sub.plan.tables()).collect()
    }

    pub(crate) fn eval_pure(&self, input: &[Value], env: &Env<'_>) -> Result<Value> {
        debug_assert!(self.subs.is_empty());
        crate::expr::eval_row(&self.expr, input, &[], env)
    }

    pub(crate) fn eval(
        &self,
        input: &[Value],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Value> {
        if self.subs.is_empty() {
            return crate::expr::eval_row(&self.expr, input, &[], env);
        }
        let mut memos: Vec<HashMap<Vec<Value>, Memo>> = vec![HashMap::new(); self.subs.len()];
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
        if self.subs.is_empty() {
            return crate::expr::eval_row(&self.expr, input, &[], env);
        }
        let mut row = Vec::with_capacity(input.len() + self.subs.len());
        row.extend_from_slice(input);
        for (sub, memo) in self.subs.iter().zip(memos.iter_mut()) {
            let v = sub.eval_row(memo, &row, *env, storage, held)?;
            row.push(v);
        }
        crate::expr::eval_row(&self.expr, &row, &[], env)
    }
}

/// Evaluates a slice of [`RowExprPlan`]s with per-subquery memoization across rows of a DML
/// statement (`UPDATE`, `INSERT VALUES`, `RETURNING`).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct RowExprMemos(Vec<Vec<HashMap<Vec<Value>, Memo>>>);

impl RowExprMemos {
    pub(crate) fn new<'a>(plans: impl IntoIterator<Item = &'a RowExprPlan>) -> Self {
        Self(
            plans
                .into_iter()
                .map(|p| vec![HashMap::new(); p.subs.len()])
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

/// Bottom-up extraction of subquery nodes inside a DML row expression, replacing each with a
/// synthetic slot `input_len + k` on the row tuple.
fn extract_row_subs(e: &mut TypedExpr, input_len: usize, subs: &mut Vec<Correlated>) -> bool {
    if let TypedExpr::InSubquery { expr, .. } = e
        && !extract_row_subs(expr, input_len, subs)
    {
        return false;
    }
    if subquery_of(e).is_some() {
        let Some(data_type) = correlated_type(e) else {
            return false;
        };
        let mut sub_node = std::mem::replace(e, TypedExpr::Literal(Value::Null, ExprType::Null));
        if let Some(q) = subquery_mut(&mut sub_node) {
            let Some(inlined) = inline_ctes(q) else {
                return false;
            };
            *q = inlined;
            flatten_derived(q);
            crate::decorrelate::decorrelate(q);
        }
        let Some(c) = correlated_of(&sub_node) else {
            return false;
        };
        let slot = input_len + subs.len();
        subs.push(c);
        *e = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type,
        });
        return true;
    }
    let mut ok = true;
    e.for_each_child_mut(|c| {
        if ok {
            ok = extract_row_subs(c, input_len, subs);
        }
    });
    ok
}
