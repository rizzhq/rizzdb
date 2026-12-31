//! Execution paths for joined DML (`UPDATE ... FROM`, `DELETE ... USING`, `WITH ... UPDATE/DELETE`)
//! and multi-column sub-SELECT `UPDATE` assignments (`SET (c1, c2) = (SELECT ...)`).
//!
//! All joined DML paths propagate the target table's physical `RowId` as a trailing `Int64` column
//! through the joined query plan (covering PK and keyless tables on both `Lsm` and `Column`
//! storage), deduplicate repeated target `RowId` matches keeping the first match only (PostgreSQL
//! `TM_SelfModified` semantics), and complete the snapshot scan before applying mutations so
//! self-joins never observe partial statement writes.

use rizzdb_core::{ColumnId, Error, FxSet, Result, Row, RowId, Value};

use crate::expr::Env;
use crate::subquery::{RowExprMemos, RowExprPlan, Statement};

use super::{
    Assign, Capture, Delete, MultiAssign, Update, WriteResult, check_row, default_value,
    dml_row_bytes, targets,
};
use crate::storage::Writer;

/// Evaluates a multi-column `SET (c1, c2, ...) = (SELECT x1, x2, ...)` sub-SELECT once for one
/// target row.
fn eval_multi_subquery(
    ma: &MultiAssign,
    outer: &[Value],
    env: &Env<'_>,
    writer: &dyn Writer,
) -> Result<Vec<Value>> {
    ma.plan.eval_single_row(outer, env.clone(), writer)
}

/// Decodes the trailing `Int64` target `RowId` column emitted by a joined DML plan.
#[inline]
fn decode_row_id(val: &Value) -> Result<RowId> {
    match val {
        Value::Int64(seq) => Ok(RowId::new(*seq as u64)),
        other => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("expected Int64 target RowId in joined DML plan, found {other:?}"),
        }),
    }
}

/// Streams a joined DML `target` plan (`[joined_cols..., target_rowid]`), keeping only the first
/// matched joined row per distinct target `RowId` (`TM_SelfModified` first-match-wins semantics),
/// charging both the dedup set and retained joined rows to `held`.
fn collect_joined_first_matches<'a>(
    plan: &Statement,
    env: Env<'a>,
    writer: &dyn Writer,
) -> Result<(
    Vec<RowId>,
    Vec<Vec<Value>>,
    rizzdb_core::ctx::Reservation<'a>,
)> {
    let storage: &dyn crate::storage::Storage = writer;
    let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
    let mut seen: FxSet<RowId> = FxSet::new();
    let mut ids: Vec<RowId> = Vec::new();
    let mut rows: Vec<Vec<Value>> = Vec::new();

    for batch in plan.run(env.clone(), storage)? {
        let batch = batch?;
        let ncols = batch.columns().len();
        if ncols == 0 || batch.is_empty() {
            continue;
        }
        let rowid_col = &batch.columns()[ncols - 1];
        let payload_cols = &batch.columns()[..ncols - 1];
        for r in 0..batch.len() {
            env.rc.check_cancel()?;
            let rid = decode_row_id(&rowid_col.get(r))?;
            if !seen.insert(rid) {
                continue;
            }
            let row_vals: Vec<Value> = payload_cols.iter().map(|c| c.get(r)).collect();
            let row_bytes: usize = row_vals
                .iter()
                .map(|v| {
                    std::mem::size_of::<Value>()
                        .saturating_add(rizzdb_core::query_memory::value_bytes(v))
                })
                .fold(
                    std::mem::size_of::<RowId>().saturating_mul(3),
                    usize::saturating_add,
                );
            held.grow(row_bytes)?;
            ids.push(rid);
            rows.push(row_vals);
        }
    }
    Ok((ids, rows, held))
}

/// Executes a joined `DELETE ... USING` (or `WITH ... DELETE`).
pub(super) fn run_joined_delete(
    del: &Delete,
    target_base: usize,
    env: Env<'_>,
    writer: &mut dyn Writer,
    cap: &mut Capture,
) -> Result<WriteResult> {
    // Bounded-memory fast path when no RETURNING, no incoming FK actions, and no key capture:
    // stream deduplicated RowIds through IdSpillBuffer without retaining joined rows.
    if del.returning.is_none() && !del.referenced && cap.0.is_none() {
        let storage: &dyn crate::storage::Storage = writer;
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut seen: FxSet<RowId> = FxSet::new();
        let mut id_buf = writer.id_spill_buffer();
        let mut chunk = Vec::with_capacity(1024);
        for batch in del.target.run(env.clone(), storage)? {
            let batch = batch?;
            let ncols = batch.columns().len();
            if ncols == 0 || batch.is_empty() {
                continue;
            }
            let rowid_col = &batch.columns()[ncols - 1];
            for r in 0..batch.len() {
                env.rc.check_cancel()?;
                let rid = decode_row_id(&rowid_col.get(r))?;
                if seen.insert(rid) {
                    held.grow(std::mem::size_of::<RowId>().saturating_mul(2))?;
                    chunk.push(rid);
                    if chunk.len() >= 1024 {
                        id_buf.push_slice(&chunk)?;
                        chunk.clear();
                    }
                }
            }
        }
        if !chunk.is_empty() {
            id_buf.push_slice(&chunk)?;
            chunk.clear();
        }
        drop(seen);
        drop(held);
        let mut affected = 0usize;
        if !id_buf.is_empty() {
            id_buf.for_each_chunk(4096, |ids| {
                affected += writer.delete_rows(del.table, ids)?;
                Ok(())
            })?;
        }
        return Ok(WriteResult {
            affected,
            returning: None,
            written_keys: None,
        });
    }

    let (ids, joined_rows, mut held) =
        collect_joined_first_matches(&del.target, env.clone(), &*writer)?;
    for row in &joined_rows {
        cap.key(|| {
            (!del.key.is_empty()).then(|| {
                del.key
                    .iter()
                    .map(|&i| row[target_base + i].clone())
                    .collect()
            })
        });
    }

    let deleted = if del.referenced {
        let mut rows = Vec::with_capacity(ids.len());
        for id in &ids {
            env.rc.check_cancel()?;
            if let Some(row) = writer.row(del.table, *id)? {
                held.grow(dml_row_bytes(&row))?;
                rows.push(row);
            }
        }
        rows
    } else {
        Vec::new()
    };

    let returning_has_sub = del
        .returning
        .as_ref()
        .is_some_and(super::Returning::has_subqueries);
    let pre_returning = if returning_has_sub {
        del.returning
            .as_ref()
            .map(|r| r.project(&joined_rows, &env, &*writer))
            .transpose()?
    } else {
        None
    };

    let affected = if ids.is_empty() {
        0
    } else {
        writer.delete_rows(del.table, &ids)?
    };
    writer.parent_deleted(&del.def, &deleted, env.catalog_funcs, env.rc)?;

    let returning = if returning_has_sub {
        pre_returning
    } else {
        del.returning
            .as_ref()
            .map(|r| r.project(&joined_rows, &env, &*writer))
            .transpose()?
    };
    Ok(WriteResult {
        affected,
        returning,
        written_keys: None,
    })
}

/// Executes a joined `UPDATE ... FROM` (or `WITH ... UPDATE`) and/or any `UPDATE` carrying
/// multi-column sub-SELECT assignments (`SET (c1, c2) = (SELECT ...)`).
pub(super) fn run_joined_or_multi_update(
    upd: &Update,
    env: Env<'_>,
    writer: &mut dyn Writer,
    cap: &mut Capture,
) -> Result<WriteResult> {
    let def = &*upd.def;
    let returning_has_sub = upd
        .returning
        .as_ref()
        .is_some_and(super::Returning::has_subqueries);
    let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
    let mut returned: Vec<Vec<Value>> = Vec::new();

    // Collect deduplicated (RowId, optional joined_row) against the pre-statement snapshot.
    let (ids, joined_rows, _scan_held): (
        Vec<RowId>,
        Option<Vec<Vec<Value>>>,
        rizzdb_core::ctx::Reservation<'_>,
    ) = if let Some(target_base) = upd.target_slot_base {
        let (ids, rows, scan_held) =
            collect_joined_first_matches(&upd.target, env.clone(), &*writer)?;
        for row in &rows {
            cap.key(|| {
                (!upd.key.is_empty()).then(|| {
                    upd.key
                        .iter()
                        .map(|&i| row[target_base + i].clone())
                        .collect()
                })
            });
        }
        (ids, Some(rows), scan_held)
    } else {
        let (rows, ids, scan_held) =
            targets(&upd.target, &upd.key, &upd.def, env.clone(), &*writer)?;
        for row in &rows {
            cap.key(|| {
                (!upd.key.is_empty()).then(|| upd.key.iter().map(|&i| row[i].clone()).collect())
            });
        }
        (ids, None, scan_held)
    };

    let expr_plans: Vec<&RowExprPlan> = upd
        .assigns
        .iter()
        .filter_map(|a| match a {
            Assign::Expr(e) => Some(&e.plan),
            Assign::JoinedExpr { plan, .. } => Some(plan),
            _ => None,
        })
        .collect();
    let mut memos = RowExprMemos::new(expr_plans, env.rc.hash_seed());
    let mut pending: Vec<(RowId, Row, Row)> = Vec::with_capacity(ids.len());

    for (row_idx, &id) in ids.iter().enumerate() {
        env.rc.check_cancel()?;
        let Some(old) = writer.row(upd.table, id)? else {
            continue;
        };
        let mut values: Vec<Value> = (0..def.columns.len())
            .map(|i| {
                old.slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                    .clone()
            })
            .collect();
        let joined_row_ref = joined_rows.as_ref().map(|rows| rows[row_idx].as_slice());

        // Single-column assignments (evaluated against pre-update row / pre-update joined row).
        let mut single_out = Vec::with_capacity(upd.changed.len());
        let mut expr_idx = 0usize;
        for (cid, assign) in upd.changed.iter().zip(&upd.assigns) {
            let dt = def.columns[cid.index()].data_type;
            let v = match assign {
                Assign::Default(d) => default_value(def, *cid, d.as_ref(), &env)?,
                Assign::Literal(v) => v.clone(),
                Assign::Expr(e) => {
                    let input = e.build_input(&values, &[]);
                    let val = memos.eval(expr_idx, &e.plan, &input, &env, &*writer, &mut held)?;
                    expr_idx += 1;
                    val
                }
                Assign::JoinedExpr { plan, inputs } => {
                    let jrow = joined_row_ref.expect("JoinedExpr requires joined row");
                    let input: Vec<Value> = inputs.iter().map(|&s| jrow[s].clone()).collect();
                    let val = memos.eval(expr_idx, plan, &input, &env, &*writer, &mut held)?;
                    expr_idx += 1;
                    val
                }
            };
            let v = v.coerce_for_assignment_with_enums(dt, env.rc.time_zone(), &|id| {
                env.rc.enum_def(id)
            })?;
            let v = match def.constraints.type_bounds.get(cid) {
                Some(&bound) => bound.enforce_assignment(v)?,
                None => v,
            };
            single_out.push((*cid, v));
        }

        // Multi-column sub-SELECT assignments (each sub-SELECT evaluated once per row against
        // pre-update outer scope).
        let mut multi_out: Vec<(ColumnId, Value)> = Vec::new();
        if !upd.multi_assigns.is_empty() {
            let live_outer: Vec<Value>;
            let outer_slice: &[Value] = if let Some(jrow) = joined_row_ref {
                jrow
            } else {
                live_outer = def
                    .live_columns()
                    .map(|(cid, _)| values[cid.index()].clone())
                    .collect();
                &live_outer
            };
            for ma in &upd.multi_assigns {
                let tuple = eval_multi_subquery(ma, outer_slice, &env, &*writer)?;
                for (&cid, raw) in ma.columns.iter().zip(tuple) {
                    let dt = def.columns[cid.index()].data_type;
                    let v =
                        raw.coerce_for_assignment_with_enums(dt, env.rc.time_zone(), &|id| {
                            env.rc.enum_def(id)
                        })?;
                    let v = match def.constraints.type_bounds.get(&cid) {
                        Some(&bound) => bound.enforce_assignment(v)?,
                        None => v,
                    };
                    multi_out.push((cid, v));
                }
            }
        }

        for (cid, v) in single_out.into_iter().chain(multi_out) {
            values[cid.index()] = v;
        }
        check_row(def, &upd.checks, &values, &env)?;

        if upd.returning.is_some() {
            let ret_row: Vec<Value> =
                if let (Some(base), Some(jrow)) = (upd.target_slot_base, joined_row_ref) {
                    let mut post = jrow.to_vec();
                    for (offset, (cid, _)) in def.live_columns().enumerate() {
                        post[base + offset] = values[cid.index()].clone();
                    }
                    post
                } else {
                    def.live_columns()
                        .map(|(cid, _)| values[cid.index()].clone())
                        .collect()
                };
            held.grow(
                ret_row
                    .iter()
                    .map(rizzdb_core::query_memory::value_bytes)
                    .sum(),
            )?;
            returned.push(ret_row);
        }

        let new = Row::new(values);
        held.grow(dml_row_bytes(&new))?;
        pending.push((id, old, new));
    }

    let pre_returning = if returning_has_sub {
        upd.returning
            .as_ref()
            .map(|r| r.project(&returned, &env, &*writer))
            .transpose()?
    } else {
        None
    };

    let mut changed_rows = Vec::new();
    let mut affected = 0usize;
    for (rid, old, new) in pending {
        writer.update_row(upd.table, rid, new.clone())?;
        if upd.parent_keys {
            changed_rows.push((old, new));
        }
        affected += 1;
    }
    if upd.parent_keys {
        writer.parent_updated(def, &changed_rows, env.catalog_funcs, env.rc)?;
    }
    if upd.child_keys {
        for id in &ids {
            env.rc.check_cancel()?;
            if let Some(row) = writer.row(upd.table, *id)? {
                writer.check_foreign_keys(def, &row)?;
            }
        }
    }
    let returning = if returning_has_sub {
        pre_returning
    } else {
        upd.returning
            .as_ref()
            .map(|r| r.project(&returned, &env, &*writer))
            .transpose()?
    };
    Ok(WriteResult {
        affected,
        returning,
        written_keys: None,
    })
}
