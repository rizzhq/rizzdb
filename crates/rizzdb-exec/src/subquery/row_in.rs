//! Metered multi-column `IN` / `NOT IN` subquery materialization, spillable semi-join fallback,
//! and correlated `Apply` LHS helpers.

use std::sync::Arc;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{DataType, Error, Result, Value};
use rizzdb_sql::{
    BoundFrom, BoundJoin, BoundSelect, ColumnBinding, JoinKind, RowInValueSet, ScopeId, SlotId,
    TypeCoercer, TypedExpr,
};

use crate::expr::Env;
use crate::storage::Storage;

use super::{Statement, SubEval, SubVal};

/// Left-hand expression(s) captured on a correlated `[NOT] IN (SELECT ...)` subquery step.
#[derive(Clone, Debug)]
pub(crate) enum CorrelatedInLhs {
    Scalar(TypedExpr),
    Row(Vec<TypedExpr>),
}

/// Validates that `expr` reads only the local input row (no outer columns or nested subqueries).
pub(super) fn valid_correlated_in_expr(expr: &TypedExpr) -> bool {
    let mut outer = false;
    crate::select::walk(expr, |n| {
        outer |= matches!(n, TypedExpr::Column(b) if b.depth > 0);
    });
    !outer && !crate::decorrelate::has_subquery(expr)
}

/// Materializes a multi-column `IN (SELECT ...)` subquery into a deduplicated, memory-metered
/// [`RowInValueSet`], triggering [`SubEval::SpillIn`] when `soft_in` trips the memory budget or
/// scan-batch headroom.
pub(super) fn eval_row_in_set<'a>(
    plan: &Statement,
    col_types: &[DataType],
    env: Env<'a>,
    storage: &dyn Storage,
    soft_in: bool,
    mut held: Reservation<'a>,
) -> Result<SubEval<'a>> {
    let mut set = RowInValueSet::new_with_seed(
        col_types.iter().copied().map(Some).collect(),
        env.rc.hash_seed(),
    );
    let mut spill_oom: Option<Option<Error>> = None;
    let mut max_batch_bytes = 0usize;
    plan.for_each(env.clone(), storage, &mut |b| {
        env.rc.check_cancel()?;
        let b_bytes = columns_bytes(b.columns(), b.len());
        max_batch_bytes = max_batch_bytes.max(b_bytes);
        let ncols = b.columns().len();
        for r in 0..b.len() {
            let mut row = Vec::with_capacity(ncols);
            for col in b.columns() {
                row.push(col.get(r));
            }
            let delta = row_entry_bytes(&row);
            if !set.insert(row) {
                continue;
            }
            match held.grow(delta) {
                Ok(()) => {}
                Err(e @ Error::MemoryBudgetExceeded { .. }) if soft_in => {
                    spill_oom = Some(Some(e));
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        if soft_in
            && env.rc.remaining_bytes().is_some_and(|rem| {
                rem < max_batch_bytes
                    .max(env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            })
        {
            spill_oom = Some(None);
            return Ok(false);
        }
        Ok(true)
    })?;
    if let Some(oom) = spill_oom {
        return Ok(SubEval::SpillIn { held, oom });
    }
    Ok(SubEval::Done(SubVal::RowSet(Arc::new(set)), held))
}

/// Conservative byte charge for one distinct tuple stored in [`RowInValueSet`] (covering both the
/// `Vec<Value>` clone and its `FoldSet<Vec<SqlSetKey>>` hash entry).
pub(super) fn row_entry_bytes(row: &[Value]) -> usize {
    let payload: usize = row.iter().map(value_bytes).sum();
    payload
        .saturating_mul(2)
        .saturating_add(64usize.saturating_add(32usize.saturating_mul(row.len())))
}

/// Builds a spillable `JoinKind::Semi` for a top-level uncorrelated
/// `(e0, e1, ...) IN (SELECT c0, c1, ...)` conjunct when `RowInValueSet` materialization exceeds
/// `QueryMemoryPool`.
pub(super) fn rewrite_row_in_to_semi(
    exprs: &[TypedExpr],
    subquery: &BoundSelect,
    rhs_slot: usize,
    idx: usize,
    single_conjunct: bool,
) -> Option<BoundJoin> {
    if !subquery.outer_refs.is_empty()
        || subquery.is_volatile()
        || !subquery.locking.is_empty()
        || subquery.output_schema.len() != exprs.len()
        || exprs.iter().any(TypedExpr::is_volatile)
        || !super::split::select_is_pure_infallible(subquery)
        || exprs.iter().any(crate::decorrelate::has_subquery)
        || exprs.iter().any(|e| crate::decorrelate::escapes(e, 0))
    {
        return None;
    }
    let mut on_parts = Vec::with_capacity(exprs.len());
    for (i, lhs) in exprs.iter().enumerate() {
        let col_dt = subquery.output_schema[i].1;
        let rhs_col = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(rhs_slot + i),
            depth: 0,
            data_type: col_dt,
        });
        let eq = TypeCoercer::coerce_expr(TypedExpr::Cmp {
            op: CmpOp::Eq,
            lhs: Box::new(lhs.clone()),
            rhs: Box::new(rhs_col),
        });
        if !single_conjunct && !super::split::expr_is_pure_infallible(&eq) {
            return None;
        }
        on_parts.push(eq);
    }
    Some(BoundJoin {
        kind: JoinKind::Semi,
        natural: false,
        using: Vec::new(),
        right: BoundFrom::Subquery {
            query: Box::new(subquery.clone()),
            qualifier: format!("\u{0}insemi{idx}"),
            columns: subquery.output_schema.clone(),
        },
        on: rizzdb_sql::combine_typed_conjuncts(on_parts),
        lateral: false,
    })
}
