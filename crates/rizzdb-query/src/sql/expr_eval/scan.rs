//! Computed scan, join, JSON pushdown, sort, distinct, and post-op execution (`ADR-0062`).

use super::super::parser::{
    ColRef, JoinClause, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr,
};
use super::agg::exec_agg_with_exprs;
use super::*;
use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};
use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, Value};
use std::cmp::Ordering;
use std::collections::HashMap;

/// Executes a `SELECT` statement that uses computed expression features (`SELECT` without `FROM`,
/// `SelectItem::Expr`, or computed `WHERE`/`HAVING` expressions).
pub(crate) fn exec_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let _clock = StatementClockGuard::enter();
    if select.from.is_none() {
        return exec_select_no_from(select);
    }
    if let Some(rs) = super::super::fts_pushdown::try_exec_fts_select(reader, select)? {
        return Ok(rs);
    }

    let is_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => expr_contains_agg(e),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => false,
        });

    if is_agg {
        exec_agg_with_exprs(reader, select, exec_plain)
    } else {
        exec_scan_with_exprs(reader, select, exec_plain)
    }
}

/// Attempts to stream a non-aggregate expression `SELECT` directly through the vectorized
/// batch evaluator without materializing the full result set. Returns `Ok(None)` when the query
/// requires aggregation, JSON subcolumn pushdown, or row-level fallback.
pub(crate) fn try_stream_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    sink: &mut impl FnMut(super::super::StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    if select.from.is_none() || !select.joins.is_empty() || select.distinct {
        return Ok(None);
    }
    let is_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => expr_contains_agg(e),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => false,
        });
    if is_agg || !select.order_by.is_empty() {
        return Ok(None);
    }
    if super::super::fts_pushdown::select_has_fts_expr(select) {
        return Ok(None);
    }
    if matches!(
        crate::plan::optimizer::optimize_sql_physical(
            reader,
            select,
            crate::plan::optimizer::OptimizeTarget::JsonScan,
            false,
        )?,
        crate::plan::optimizer::SqlPhysicalPlan::JsonBitmapScan { .. }
    ) {
        return Ok(None);
    }

    let Ok(scan_schema) = build_scan_schema(reader, select) else {
        return Ok(None);
    };
    if has_complex_outer_join(&select.joins, &scan_schema) {
        return Ok(None);
    }
    let (pushable_filter, post_filter) =
        split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
    let Ok((base_items, col_qualifiers, kept, schema)) =
        build_pruned_base(reader, select, post_filter.as_ref(), &[], true)
    else {
        return Ok(None);
    };
    let pushed_order = try_push_order_limit(select, post_filter.as_ref(), kept.as_deref(), &schema);
    let pushed_order_limit = pushed_order.is_some();

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: pushable_filter,
        group_by: Vec::new(),
        having: None,
        order_by: pushed_order.unwrap_or_default(),
        limit: if pushed_order_limit {
            select.limit
        } else {
            None
        },
        offset: if pushed_order_limit {
            select.offset
        } else {
            None
        },
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    super::super::vec_expr::try_stream_scan_vectorized(
        reader,
        select,
        &base_stmt,
        post_filter.as_ref(),
        &col_qualifiers,
        pushed_order_limit,
        sink,
    )
}

fn exec_select_no_from(select: &SelectStmt) -> Result<ResultSet> {
    if !select.joins.is_empty() || !select.group_by.is_empty() || select.having.is_some() {
        return Err(invalid("JOIN, GROUP BY, and HAVING require a FROM clause"));
    }
    let no_col = |c: &ColRef| -> Result<Value> {
        Err(invalid(format!(
            "column {:?} requires a FROM clause",
            c.column
        )))
    };
    let no_agg = |f: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid(format!("aggregate {f:?} requires a FROM clause")))
    };
    if let Some(f) = &select.filter
        && !expect_bool_condition(eval_sql_expr(f, &no_col, &no_agg)?, "WHERE")?
    {
        let meta = infer_empty_meta(&select.items, &[], &[])?;
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    let mut meta = infer_empty_meta(&select.items, &[], &[])?;
    let metered = crate::budget::metered();
    let mut row_guard = crate::budget::BudgetGuard::new();
    let mut row = Vec::with_capacity(select.items.len());
    for item in &select.items {
        crate::budget::check_cancel()?;
        let val = match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * requires a FROM clause"));
            }
            SelectItem::Column { col, .. } => no_col(col)?,
            SelectItem::Agg { func, col, .. } => {
                let arg = col.clone().map(SqlExpr::Column);
                no_agg(*func, arg.as_ref())?
            }
            SelectItem::Expr { expr, .. } => eval_sql_expr(expr, &no_col, &no_agg)?,
        };
        if metered {
            row_guard.reserve(crate::budget::value_bytes(&val))?;
        }
        row.push(val);
    }
    let no_group = |_: &SqlExpr| -> Option<Value> { None };
    let eval_order_keys = select
        .order_by
        .iter()
        .any(|o| matches!(o.target, OrderTarget::Expr(_) | OrderTarget::Agg { .. }));
    let sort_keys = if eval_order_keys {
        Some(vec![eval_row_order_keys(
            &select.order_by,
            &row,
            &meta,
            &no_col,
            &no_agg,
            &no_group,
        )?])
    } else {
        None
    };
    let mut rows = vec![row];
    apply_post_ops_with_keys(
        &mut rows,
        sort_keys,
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, rows)
}

fn exec_scan_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    if let crate::plan::optimizer::SqlPhysicalPlan::JsonBitmapScan { plan } =
        crate::plan::optimizer::optimize_sql_physical(
            reader,
            select,
            crate::plan::optimizer::OptimizeTarget::JsonScan,
            false,
        )?
    {
        return exec_scan_with_json_pushdown(reader, select, &plan);
    }

    let scan_schema = build_scan_schema(reader, select)?;
    let (base_rs, col_qualifiers, post_filter, pushed_order_limit) =
        if has_complex_outer_join(&select.joins, &scan_schema) {
            let (rs, quals) = exec_joins_with_expr_on(reader, select, exec_plain)?;
            (rs, quals, select.filter.clone(), false)
        } else {
            let (pushable_filter, where_post) =
                split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
            let (base_joins, join_post) =
                split_complex_inner_join_on(select.from.as_ref(), &select.joins, &scan_schema);
            let post_filter = combine_sql_and(where_post.into_iter().chain(join_post).collect());

            let mut extra_cols = Vec::new();
            collect_order_by_cols(select, &mut extra_cols);
            let (base_items, col_qualifiers, kept, schema) =
                build_pruned_base(reader, select, post_filter.as_ref(), &extra_cols, true)?;

            let pushed_order =
                try_push_order_limit(select, post_filter.as_ref(), kept.as_deref(), &schema);
            let pushed_order_limit = pushed_order.is_some();

            let base_stmt = SelectStmt {
                ctes: Vec::new(),
                distinct: false,
                items: base_items,
                from: select.from.clone(),
                joins: base_joins,
                filter: pushable_filter,
                group_by: Vec::new(),
                having: None,
                order_by: pushed_order.unwrap_or_default(),
                limit: if pushed_order_limit {
                    select.limit
                } else {
                    None
                },
                offset: if pushed_order_limit {
                    select.offset
                } else {
                    None
                },
                limit_expr: None,
                offset_expr: None,
                unions: Vec::new(),
            };
            if let Some(rs) = super::super::vec_expr::try_exec_scan_vectorized(
                reader,
                select,
                &base_stmt,
                post_filter.as_ref(),
                &col_qualifiers,
                pushed_order_limit,
            )? {
                return Ok(rs);
            }
            (
                exec_plain(&base_stmt)?,
                col_qualifiers,
                post_filter,
                pushed_order_limit,
            )
        };
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::FilterProject);
    let base_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let base_rows = base_rs.to_rows();

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };
    let no_group = |_: &SqlExpr| -> Option<Value> { None };

    let mut meta = infer_empty_meta(&select.items, &base_cols, &col_qualifiers)?;
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let eval_order_keys = !pushed_order_limit && !select.order_by.is_empty();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    for row in &base_rows {
        crate::budget::check_cancel()?;
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &base_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter.as_ref()
            && !expect_bool_condition(eval_sql_expr(pf, &resolve_col, &no_agg)?, "WHERE")?
        {
            continue;
        }
        let mut out_row = Vec::new();
        for item in &select.items {
            match item {
                SelectItem::Wildcard => {
                    for val in row {
                        out_row.push(val.clone());
                    }
                }
                SelectItem::QualifiedWildcard(qual) => {
                    for (ci, val) in row.iter().enumerate() {
                        if col_qualifiers.get(ci).is_some_and(|q| q == qual) {
                            out_row.push(val.clone());
                        }
                    }
                }
                SelectItem::Column { col, .. } => {
                    let idx = resolve_col_in_meta(col, &base_cols, &col_qualifiers)?;
                    out_row.push(row[idx].clone());
                }
                SelectItem::Agg { .. } => {
                    return Err(invalid("unexpected aggregate in non-aggregate query"));
                }
                SelectItem::Expr { expr, .. } => {
                    let val = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    out_row.push(val);
                }
            }
        }
        let order_key = if eval_order_keys {
            Some(eval_row_order_keys(
                &select.order_by,
                &out_row,
                &meta,
                &resolve_col,
                &no_agg,
                &no_group,
            )?)
        } else {
            None
        };
        if metered {
            pending_bytes += std::mem::size_of::<Vec<Value>>()
                + out_row
                    .iter()
                    .map(crate::budget::value_bytes)
                    .sum::<usize>();
            if let Some(ref key) = order_key {
                pending_bytes += std::mem::size_of::<Vec<Value>>()
                    + key.iter().map(crate::budget::value_bytes).sum::<usize>();
            }
            if pending_bytes >= 64 * 1024 {
                crate::budget::charge_checked(pending_bytes)?;
                pending_bytes = 0;
            }
        }
        if let Some(key) = order_key {
            sort_keys.push(key);
        }
        out_rows.push(out_row);
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }

    if !pushed_order_limit {
        validate_distinct_order_by(select, &meta)?;
        apply_post_ops_with_keys(
            &mut out_rows,
            eval_order_keys.then_some(sort_keys),
            &mut meta,
            &select.order_by,
            select.distinct,
            select.offset.unwrap_or(0),
            select.limit,
        )?;
    }
    rows_to_result_set(meta, out_rows)
}

fn exec_scan_with_json_pushdown(
    reader: &impl Reader,
    select: &SelectStmt,
    plan: &super::super::json_pushdown::JsonSubcolPlan,
) -> Result<ResultSet> {
    super::super::record_analyze_plan(plan.plan_line());
    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };
    let mut meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;

    // Fast path: ordered-index (or PK) walk intersected with `JsonBitmap` already selected the
    // exact `[offset..offset+limit]` rows in `ORDER BY` order — reuse any index-covered columns
    // directly from the walk tuples and fetch only the remaining columns for those rows!
    if let Some(ref top_n) = plan.ordered_top_n {
        if top_n.page_ids.is_empty() {
            return Ok(ResultSet::new(meta, Vec::new()));
        }
        crate::budget::check_cancel()?;
        let has_tuples = top_n.covered_tuples.len() == top_n.page_ids.len();
        let mut fetch_set: std::collections::BTreeSet<rizzdb_core::ColumnId> =
            std::collections::BTreeSet::new();
        for &cid in &plan.needed_cols {
            if !(has_tuples && top_n.covered_cols.contains(&cid)) {
                fetch_set.insert(cid);
            }
        }
        for jp in &plan.json_projs {
            fetch_set.insert(jp.column);
        }
        let fetch_cols: Vec<rizzdb_core::ColumnId> = fetch_set.into_iter().collect();
        let (batch_opt, id_to_row) = if fetch_cols.is_empty() {
            (None, HashMap::new())
        } else {
            let mut sorted_ids = top_n.page_ids.clone();
            sorted_ids.sort_unstable();
            sorted_ids.dedup();
            let batch = reader.fetch_rows_columns(plan.table_id, &sorted_ids, &fetch_cols)?;
            crate::budget::charge_batch(&batch);
            crate::budget::check()?;
            let map: HashMap<rizzdb_core::RowId, usize> = batch
                .row_ids
                .iter()
                .enumerate()
                .map(|(i, &id)| (id, i))
                .collect();
            (Some(batch), map)
        };
        enum ColSource {
            Tuple(usize),
            Batch(usize),
        }
        let needed_src: Vec<ColSource> = plan
            .needed_cols
            .iter()
            .map(|c| {
                if has_tuples && let Some(tp) = top_n.covered_cols.iter().position(|cc| cc == c) {
                    ColSource::Tuple(tp)
                } else {
                    ColSource::Batch(
                        fetch_cols
                            .binary_search(c)
                            .expect("uncovered col in fetch_cols"),
                    )
                }
            })
            .collect();
        let json_proj_src: Vec<usize> = plan
            .json_projs
            .iter()
            .map(|jp| {
                fetch_cols
                    .binary_search(&jp.column)
                    .expect("json proj col in fetch_cols")
            })
            .collect();

        let metered = crate::budget::metered();
        let mut pending_bytes = 0usize;
        let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(top_n.page_ids.len());
        for (pos, &row_id) in top_n.page_ids.iter().enumerate() {
            if pos & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let batch_ri = if batch_opt.is_some() {
                let Some(&ri) = id_to_row.get(&row_id) else {
                    continue;
                };
                Some(ri)
            } else {
                None
            };
            let get_needed = |idx: usize| -> Value {
                match needed_src[idx] {
                    ColSource::Tuple(tp) => top_n.covered_tuples[pos][tp].clone(),
                    ColSource::Batch(bp) => batch_opt.as_ref().expect("batch present").columns[bp]
                        .get(batch_ri.expect("batch row present")),
                }
            };
            let resolve_col = |c: &ColRef| -> Result<Value> {
                let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                Ok(get_needed(idx))
            };
            let resolve_json = |e: &SqlExpr| -> Option<Value> {
                let col_idx = plan.match_json_proj_col(e)?;
                let proj_idx = col_idx - plan.needed_cols.len();
                let jp = &plan.json_projs[proj_idx];
                let b = batch_opt.as_ref().expect("batch present for json_projs");
                let ri = batch_ri.expect("batch row present for json_projs");
                let val = match b.columns[json_proj_src[proj_idx]].get(ri) {
                    Value::Json(j) => {
                        rizzdb_core::json_extract_normalized_typed(&j, &jp.path, jp.target_type)
                            .unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
                Some(val)
            };
            let mut out_row = Vec::new();
            for item in &select.items {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        for ci in 0..needed_src.len() {
                            out_row.push(get_needed(ci));
                        }
                    }
                    SelectItem::Column { col, .. } => {
                        let idx = resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                        out_row.push(get_needed(idx));
                    }
                    SelectItem::Agg { .. } => {
                        return Err(invalid("unexpected aggregate in non-aggregate query"));
                    }
                    SelectItem::Expr { expr, .. } => {
                        let val = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_json)?;
                        out_row.push(val);
                    }
                }
            }
            if metered {
                pending_bytes += std::mem::size_of::<Vec<Value>>()
                    + out_row
                        .iter()
                        .map(crate::budget::value_bytes)
                        .sum::<usize>();
                if pending_bytes >= 64 * 1024 {
                    crate::budget::charge_checked(pending_bytes)?;
                    pending_bytes = 0;
                }
            }
            out_rows.push(out_row);
        }
        if metered && pending_bytes > 0 {
            crate::budget::charge_checked(pending_bytes)?;
        }
        reconcile_result_columns(&mut meta, &mut out_rows)?;
        return rows_to_result_set(meta, out_rows);
    }

    let eval_order_keys = !select.order_by.is_empty();
    let early_stop_at = if !eval_order_keys && !select.distinct {
        select
            .limit
            .map(|l| select.offset.unwrap_or(0).saturating_add(l))
    } else {
        None
    };

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    if early_stop_at != Some(0) {
        let stream = plan.open_batches(reader, early_stop_at)?;
        'batches: for batch_res in stream {
            crate::budget::check_cancel()?;
            let batch = batch_res?;
            let n = batch.len();
            for ri in 0..n {
                if ri & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                let resolve_col = |c: &ColRef| -> Result<Value> {
                    let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                    Ok(batch.columns[idx].get(ri))
                };
                let resolve_json = |e: &SqlExpr| -> Option<Value> {
                    plan.match_json_proj_col(e)
                        .map(|col_idx| batch.columns[col_idx].get(ri))
                };
                if let Some(pf) = plan.post_filter.as_ref()
                    && !expect_bool_condition(
                        eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_json)?,
                        "WHERE",
                    )?
                {
                    continue;
                }
                let mut out_row = Vec::new();
                for item in &select.items {
                    match item {
                        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                            for ci in 0..plan.needed_meta.len() {
                                out_row.push(batch.columns[ci].get(ri));
                            }
                        }
                        SelectItem::Column { col, .. } => {
                            let idx =
                                resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                            out_row.push(batch.columns[idx].get(ri));
                        }
                        SelectItem::Agg { .. } => {
                            return Err(invalid("unexpected aggregate in non-aggregate query"));
                        }
                        SelectItem::Expr { expr, .. } => {
                            let val =
                                eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_json)?;
                            out_row.push(val);
                        }
                    }
                }
                let order_key = if eval_order_keys {
                    Some(eval_row_order_keys(
                        &select.order_by,
                        &out_row,
                        &meta,
                        &resolve_col,
                        &no_agg,
                        &resolve_json,
                    )?)
                } else {
                    None
                };
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + out_row
                            .iter()
                            .map(crate::budget::value_bytes)
                            .sum::<usize>();
                    if let Some(ref key) = order_key {
                        pending_bytes += std::mem::size_of::<Vec<Value>>()
                            + key.iter().map(crate::budget::value_bytes).sum::<usize>();
                    }
                    if pending_bytes >= 64 * 1024 {
                        crate::budget::charge_checked(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                if let Some(key) = order_key {
                    sort_keys.push(key);
                }
                out_rows.push(out_row);
                if early_stop_at.is_some_and(|stop| out_rows.len() >= stop) {
                    break 'batches;
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }

    validate_distinct_order_by(select, &meta)?;
    apply_post_ops_with_keys(
        &mut out_rows,
        eval_order_keys.then_some(sort_keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, out_rows)
}

pub(crate) fn collect_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::And(a, b) => {
            collect_and_conjuncts(a, out);
            collect_and_conjuncts(b, out);
        }
        other => out.push(other),
    }
}

pub(crate) fn combine_sql_and(mut exprs: Vec<SqlExpr>) -> Option<SqlExpr> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| SqlExpr::And(Box::new(acc), Box::new(e))))
}

/// Returns `true` if `expr` contains a cross-numeric comparison (`Int64` vs `Float64` / `Decimal`,
/// `Decimal` vs `Float64`, etc.) that cannot be losslessly coerced to a single column type for
/// index/zone-map pushdown (e.g. `int_col > 1.5`, `int_col = float_col`, `float_col = 2^53 + 1`).
fn infer_plain_operand_dt(
    expr: &SqlExpr,
    schema: &[(String, String, DataType)],
) -> Option<DataType> {
    match expr {
        SqlExpr::Column(c) => resolve_col_in_schema(c, schema).map(|idx| schema[idx].2),
        SqlExpr::Literal(v) => DataType::of_literal(v),
        SqlExpr::Agg { func, arg } => match func {
            AggFunc::Count | AggFunc::CountDistinct => {
                Some(rizzdb_sql::agg_output_type(*func, None))
            }
            _ => arg
                .as_deref()
                .and_then(|a| infer_plain_operand_dt(a, schema))
                .map(|dt| rizzdb_sql::agg_output_type(*func, Some(dt))),
        },
        _ => None,
    }
}

pub(crate) fn expr_has_non_coercible_mixed_cmp(
    expr: &SqlExpr,
    schema: &[(String, String, DataType)],
) -> bool {
    match expr {
        SqlExpr::Cmp(_, a, b) => {
            let mixed = match (a.as_ref(), b.as_ref()) {
                (other, SqlExpr::Literal(v)) | (SqlExpr::Literal(v), other) => {
                    if *v == Value::Null {
                        false
                    } else if let (Some(other_dt), Some(lit_dt)) = (
                        infer_plain_operand_dt(other, schema),
                        DataType::of_literal(v),
                    ) {
                        DataType::is_mixed_comparable(other_dt, lit_dt)
                            && v.try_coerce_cmp_literal(other_dt).is_none()
                    } else {
                        false
                    }
                }
                _ => match (
                    infer_plain_operand_dt(a, schema),
                    infer_plain_operand_dt(b, schema),
                ) {
                    (Some(t1), Some(t2)) => {
                        DataType::is_mixed_comparable(t1, t2) && !DataType::comparable(t1, t2)
                    }
                    _ => false,
                },
            };
            mixed
                || expr_has_non_coercible_mixed_cmp(a, schema)
                || expr_has_non_coercible_mixed_cmp(b, schema)
        }
        SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            expr_has_non_coercible_mixed_cmp(a, schema)
                || expr_has_non_coercible_mixed_cmp(b, schema)
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => {
            expr_has_non_coercible_mixed_cmp(a, schema)
        }
        SqlExpr::InSet { expr, values, .. } => {
            if let Some(lhs_dt) = infer_plain_operand_dt(expr, schema)
                && let Some(set_dt) = values.data_type()
                && DataType::is_mixed_comparable(lhs_dt, set_dt)
                && !DataType::comparable(lhs_dt, set_dt)
            {
                return true;
            }
            expr_has_non_coercible_mixed_cmp(expr, schema)
        }
        _ => false,
    }
}

/// Returns `true` if `select`'s `WHERE`, `HAVING`, or `JOIN ON` predicate contains a
/// cross-numeric comparison that must run via `expr_eval`'s `sql_cmp_mixed` instead of the
/// strict same-type `BoundExpr` planner.
pub(crate) fn select_has_non_coercible_mixed_cmp(
    reader: &impl Reader,
    select: &SelectStmt,
) -> bool {
    if select.filter.is_none()
        && select.having.is_none()
        && select.joins.iter().all(|j| j.on.is_none())
    {
        return false;
    }
    let Ok(schema) = build_scan_schema(reader, select) else {
        return false;
    };
    select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_non_coercible_mixed_cmp(f, &schema))
        || select
            .having
            .as_ref()
            .is_some_and(|h| expr_has_non_coercible_mixed_cmp(h, &schema))
        || select.joins.iter().any(|j| {
            j.on.as_ref()
                .is_some_and(|on| expr_has_non_coercible_mixed_cmp(on, &schema))
        })
}

/// Splits top-level `AND` conjuncts of `filter` into plain predicates (pushable into the base
/// planner/index scan) and row-expression predicates that stay in `post_filter`.
pub(crate) fn split_pushable_filter(
    filter: Option<&SqlExpr>,
) -> (Option<SqlExpr>, Option<SqlExpr>) {
    split_pushable_filter_with_schema(filter, &[])
}

pub(crate) fn split_pushable_filter_with_schema(
    filter: Option<&SqlExpr>,
    schema: &[(String, String, DataType)],
) -> (Option<SqlExpr>, Option<SqlExpr>) {
    let Some(f) = filter else {
        return (None, None);
    };
    let mut parts = Vec::new();
    collect_and_conjuncts(f, &mut parts);
    let mut plain = Vec::new();
    let mut post = Vec::new();
    for part in parts {
        if expr_needs_row_eval(part) || expr_has_non_coercible_mixed_cmp(part, schema) {
            post.push(part.clone());
        } else {
            plain.push(part.clone());
        }
    }
    (combine_sql_and(plain), combine_sql_and(post))
}

pub(crate) fn has_complex_outer_join(
    joins: &[JoinClause],
    schema: &[(String, String, DataType)],
) -> bool {
    joins.iter().any(|jc| {
        jc.kind != crate::JoinKind::Inner
            && jc.on.as_ref().is_some_and(|on| {
                expr_needs_row_eval(on) || expr_has_non_coercible_mixed_cmp(on, schema)
            })
    })
}

pub(crate) fn exec_joins_with_expr_on(
    _reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<(ResultSet, Vec<String>)> {
    let Some(from) = &select.from else {
        return Err(invalid("JOIN requires a FROM clause"));
    };
    let metered = crate::budget::metered();
    type ScannedTable = (Vec<(String, DataType)>, Vec<String>, Vec<Vec<Value>>);
    let scan_table = |table: &super::super::parser::TableRef| -> Result<ScannedTable> {
        let stmt = SelectStmt {
            ctes: Vec::new(),
            distinct: false,
            items: vec![SelectItem::Wildcard],
            from: Some(table.clone()),
            joins: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };
        let rs = exec_plain(&stmt)?;
        if metered {
            crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
        }
        let cols = rs.columns().to_vec();
        let qual = table.alias.clone().unwrap_or_else(|| {
            table
                .name
                .rsplit_once('.')
                .map_or_else(|| table.name.clone(), |(_, tbl)| tbl.to_owned())
        });
        let quals = vec![qual; cols.len()];
        Ok((cols, quals, rs.to_rows()))
    };

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed in JOIN ON"))
    };

    let (mut cur_cols, mut cur_quals, mut cur_rows) = scan_table(from)?;
    let mut join_guard = crate::budget::BudgetGuard::new();

    for jc in &select.joins {
        let (r_cols, r_quals, r_rows) = scan_table(&jc.table)?;
        let mut natural_pairs: Vec<(usize, usize)> = Vec::new();
        let mut r_keep: Vec<usize> = Vec::with_capacity(r_cols.len());
        if jc.natural {
            for (ri, (rname, _)) in r_cols.iter().enumerate() {
                if let Some(li) = cur_cols.iter().position(|(lname, _)| lname == rname) {
                    natural_pairs.push((li, ri));
                } else {
                    r_keep.push(ri);
                }
            }
        } else {
            r_keep.extend(0..r_cols.len());
        }

        let left_len = cur_cols.len();
        let mut eval_cols = Vec::with_capacity(left_len + r_cols.len());
        eval_cols.extend_from_slice(&cur_cols);
        eval_cols.extend_from_slice(&r_cols);
        let mut eval_quals = Vec::with_capacity(left_len + r_quals.len());
        eval_quals.extend_from_slice(&cur_quals);
        eval_quals.extend_from_slice(&r_quals);

        let mut next_rows: Vec<Vec<Value>> = Vec::new();
        let mut pending_bytes = 0usize;
        let charge_row = |row: &[Value],
                          pending: &mut usize,
                          guard: &mut crate::budget::BudgetGuard|
         -> Result<()> {
            if metered {
                *pending += std::mem::size_of::<Vec<Value>>()
                    + row.iter().map(crate::budget::value_bytes).sum::<usize>();
                if *pending >= 64 * 1024 {
                    guard.reserve(*pending)?;
                    *pending = 0;
                }
            }
            Ok(())
        };

        for l_row in &cur_rows {
            crate::budget::check_cancel()?;
            let mut matched = false;
            for (ri_idx, r_row) in r_rows.iter().enumerate() {
                if ri_idx & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                let mut ok = true;
                for &(li, ri) in &natural_pairs {
                    if !matches!(safe_sql_cmp(&l_row[li], &r_row[ri])?, Some(Ordering::Equal)) {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
                if let Some(on_expr) = jc.on.as_ref() {
                    let resolve_col = |c: &ColRef| -> Result<Value> {
                        let idx = resolve_col_in_meta(c, &eval_cols, &eval_quals)?;
                        if idx < left_len {
                            Ok(l_row[idx].clone())
                        } else {
                            Ok(r_row[idx - left_len].clone())
                        }
                    };
                    if !expect_bool_condition(
                        eval_sql_expr(on_expr, &resolve_col, &no_agg)?,
                        "JOIN ON",
                    )? {
                        continue;
                    }
                }
                match jc.kind {
                    crate::JoinKind::Inner | crate::JoinKind::Left => {
                        matched = true;
                        let mut combined = Vec::with_capacity(l_row.len() + r_keep.len());
                        combined.extend_from_slice(l_row);
                        for &ri in &r_keep {
                            combined.push(r_row[ri].clone());
                        }
                        charge_row(&combined, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(combined);
                    }
                    crate::JoinKind::Semi => {
                        matched = true;
                        charge_row(l_row, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(l_row.clone());
                        break;
                    }
                    crate::JoinKind::Anti => {
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                match jc.kind {
                    crate::JoinKind::Left => {
                        let mut padded = Vec::with_capacity(l_row.len() + r_keep.len());
                        padded.extend_from_slice(l_row);
                        padded.resize(l_row.len() + r_keep.len(), Value::Null);
                        charge_row(&padded, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(padded);
                    }
                    crate::JoinKind::Anti => {
                        charge_row(l_row, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(l_row.clone());
                    }
                    crate::JoinKind::Inner | crate::JoinKind::Semi => {}
                }
            }
        }
        if metered && pending_bytes > 0 {
            join_guard.reserve(pending_bytes)?;
        }
        cur_rows = next_rows;
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            for &ri in &r_keep {
                cur_cols.push(r_cols[ri].clone());
                cur_quals.push(r_quals[ri].clone());
            }
        }
    }

    Ok((rows_to_result_set(cur_cols, cur_rows)?, cur_quals))
}

fn table_ref_qualifier(tr: &rizzdb_sql::TableRef) -> String {
    tr.alias.clone().unwrap_or_else(|| {
        tr.name
            .rsplit_once('.')
            .map_or_else(|| tr.name.clone(), |(_, tbl)| tbl.to_owned())
    })
}

pub(crate) fn qualify_expr_cols(expr: SqlExpr, scope: &[(String, String, DataType)]) -> SqlExpr {
    match expr {
        SqlExpr::Column(c) if c.table.is_none() => {
            if let Some(idx) = resolve_col_in_schema(&c, scope) {
                SqlExpr::Column(ColRef {
                    table: Some(scope[idx].0.clone()),
                    column: c.column,
                })
            } else {
                SqlExpr::Column(c)
            }
        }
        SqlExpr::Column(c) => SqlExpr::Column(c),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => expr,
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            op,
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            op,
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(qualify_expr_cols(*a, scope))),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(qualify_expr_cols(*a, scope))),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(qualify_expr_cols(*a, scope))),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(qualify_expr_cols(*expr, scope)),
            pattern: Box::new(qualify_expr_cols(*pattern, scope)),
            negated,
        },
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(qualify_expr_cols(*expr, scope)),
            target,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(qualify_expr_cols(*expr, scope)),
            values,
            negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand.map(|o| Box::new(qualify_expr_cols(*o, scope))),
            branches: branches
                .into_iter()
                .map(|(w, t)| (qualify_expr_cols(w, scope), qualify_expr_cols(t, scope)))
                .collect(),
            else_expr: else_expr.map(|e| Box::new(qualify_expr_cols(*e, scope))),
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name,
            args: args
                .into_iter()
                .map(|a| qualify_expr_cols(a, scope))
                .collect(),
        },
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func,
            arg: arg.map(|a| Box::new(qualify_expr_cols(*a, scope))),
        },
    }
}

pub(super) fn split_complex_inner_join_on(
    from: Option<&rizzdb_sql::TableRef>,
    joins: &[JoinClause],
    schema: &[(String, String, DataType)],
) -> (Vec<JoinClause>, Option<SqlExpr>) {
    let mut out_joins = Vec::with_capacity(joins.len());
    let mut post_parts = Vec::new();
    let mut visible_quals: Vec<String> = Vec::with_capacity(joins.len() + 1);
    if let Some(tr) = from {
        visible_quals.push(table_ref_qualifier(tr));
    }
    for jc in joins {
        visible_quals.push(table_ref_qualifier(&jc.table));
        if jc.kind == crate::JoinKind::Inner
            && let Some(on_expr) = jc.on.as_ref()
        {
            let prefix_schema: Vec<(String, String, DataType)> = schema
                .iter()
                .filter(|(q, _, _)| visible_quals.iter().any(|vq| vq == q))
                .cloned()
                .collect();
            let (plain_on, post_on) =
                split_pushable_filter_with_schema(Some(on_expr), &prefix_schema);
            if let Some(p) = post_on {
                post_parts.push(qualify_expr_cols(p, &prefix_schema));
                out_joins.push(JoinClause {
                    kind: jc.kind,
                    table: jc.table.clone(),
                    on: plain_on,
                    natural: jc.natural,
                });
                continue;
            }
        }
        out_joins.push(jc.clone());
    }
    (out_joins, combine_sql_and(post_parts))
}

pub(crate) fn collect_expr_cols(expr: &SqlExpr, out: &mut Vec<ColRef>) {
    match expr {
        SqlExpr::Column(c) => out.push(c.clone()),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_expr_cols(a, out);
            collect_expr_cols(b, out);
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::InSet { expr: a, .. } => {
            collect_expr_cols(a, out)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_expr_cols(expr, out);
            collect_expr_cols(pattern, out);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_expr_cols(op, out);
            }
            for (w, t) in branches {
                collect_expr_cols(w, out);
                collect_expr_cols(t, out);
            }
            if let Some(el) = else_expr {
                collect_expr_cols(el, out);
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_expr_cols(a, out);
            }
        }
        SqlExpr::Cast { expr, .. } => collect_expr_cols(expr, out),
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_expr_cols(a, out);
            }
        }
    }
}

fn select_item_output_name(item: &SelectItem) -> Option<&str> {
    match item {
        SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
        SelectItem::Expr { alias, .. } | SelectItem::Agg { alias, .. } => alias.as_deref(),
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
    }
}

/// Collects base-table column references needed to evaluate `select.order_by` (excluding
/// unqualified names that resolve to an output alias in `select.items`).
pub(crate) fn collect_order_by_cols(select: &SelectStmt, out: &mut Vec<ColRef>) {
    for item in &select.order_by {
        match &item.target {
            OrderTarget::Expr(e) => collect_expr_cols(e, out),
            OrderTarget::Col(col) => {
                let matches_output = col.table.is_none()
                    && select.items.iter().any(|it| {
                        select_item_output_name(it).is_some_and(|name| name == col.column)
                    });
                if !matches_output {
                    out.push(col.clone());
                }
            }
            OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => {}
        }
    }
}

/// Returns `(qualifier, column_name, data_type)` for every live column exposed by `FROM` and
/// `INNER`/`LEFT` `JOIN`s in `SELECT *` order.
pub(crate) fn build_scan_schema(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Vec<(String, String, DataType)>> {
    let mut schema = Vec::new();
    let Some(from) = &select.from else {
        return Ok(schema);
    };
    let tid = reader.table_id(&from.name)?;
    let def = reader.table_def(tid)?;
    let q = from.alias.clone().unwrap_or_else(|| {
        from.name
            .rsplit_once('.')
            .map_or_else(|| from.name.clone(), |(_, tbl)| tbl.to_owned())
    });
    for (_, col) in def.live_columns() {
        schema.push((q.clone(), col.name.clone(), col.data_type));
    }
    for jc in &select.joins {
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            let rtid = reader.table_id(&jc.table.name)?;
            let rdef = reader.table_def(rtid)?;
            let rq = jc.table.alias.clone().unwrap_or_else(|| {
                jc.table
                    .name
                    .rsplit_once('.')
                    .map_or_else(|| jc.table.name.clone(), |(_, tbl)| tbl.to_owned())
            });
            for (_, col) in rdef.live_columns() {
                if jc.natural && schema.iter().any(|(_, name, _)| *name == col.name) {
                    continue;
                }
                schema.push((rq.clone(), col.name.clone(), col.data_type));
            }
        }
    }
    Ok(schema)
}

fn resolve_col_in_schema(c: &ColRef, schema: &[(String, String, DataType)]) -> Option<usize> {
    let mut found = None;
    for (i, (qual, name, _)) in schema.iter().enumerate() {
        if *name == c.column && c.table.as_ref().is_none_or(|t| qual == t) {
            if found.is_some() {
                return None;
            }
            found = Some(i);
        }
    }
    found
}

/// Builds a column-pruned `base_stmt.items` projection (falling back to `SelectItem::Wildcard`
/// when the query selects `*` or any column reference cannot be unambiguously resolved) along
/// with its aligned qualifier vector, optional kept schema indices, and full scan schema.
#[allow(clippy::type_complexity)]
pub(crate) fn build_pruned_base(
    reader: &impl Reader,
    select: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    extra_cols: &[ColRef],
    include_select_items: bool,
) -> Result<(
    Vec<SelectItem>,
    Vec<String>,
    Option<Vec<usize>>,
    Vec<(String, String, DataType)>,
)> {
    let schema = build_scan_schema(reader, select)?;
    let all_quals = || schema.iter().map(|(q, _, _)| q.clone()).collect();
    if schema.is_empty()
        || select
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)))
    {
        return Ok((vec![SelectItem::Wildcard], all_quals(), None, schema));
    }

    let mut refs = Vec::new();
    if include_select_items {
        for item in &select.items {
            match item {
                SelectItem::Column { col, .. } => refs.push(col.clone()),
                SelectItem::Expr { expr, .. } => collect_expr_cols(expr, &mut refs),
                SelectItem::Agg { col: Some(c), .. } => refs.push(c.clone()),
                SelectItem::Agg { col: None, .. }
                | SelectItem::Wildcard
                | SelectItem::QualifiedWildcard(_) => {}
            }
        }
    }
    if let Some(pf) = post_filter {
        collect_expr_cols(pf, &mut refs);
    }
    refs.extend_from_slice(extra_cols);

    let mut kept = Vec::new();
    for c in &refs {
        let Some(idx) = resolve_col_in_schema(c, &schema) else {
            return Ok((vec![SelectItem::Wildcard], all_quals(), None, schema));
        };
        kept.push(idx);
    }
    kept.sort_unstable();
    kept.dedup();
    if kept.is_empty() {
        // Constant expressions (`SELECT 1 + 1 FROM t`) still need one column to preserve row count.
        kept.push(0);
    }

    let qualified = !select.joins.is_empty();
    let items: Vec<SelectItem> = kept
        .iter()
        .map(|&idx| SelectItem::Column {
            col: ColRef {
                table: qualified.then(|| schema[idx].0.clone()),
                column: schema[idx].1.clone(),
            },
            alias: None,
        })
        .collect();
    let quals: Vec<String> = kept.iter().map(|&idx| schema[idx].0.clone()).collect();
    Ok((items, quals, Some(kept), schema))
}

/// Maps `select.order_by` onto 1-based ordinals of `base_stmt.items` when `ORDER BY`, `LIMIT`,
/// and `OFFSET` can be pushed down cleanly into the base query (no residual `post_filter`, no
/// `DISTINCT`, and every sort key resolves unambiguously to an orderable base table column).
fn try_push_order_limit(
    select: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    kept: Option<&[usize]>,
    schema: &[(String, String, DataType)],
) -> Option<Vec<OrderItem>> {
    if post_filter.is_some() || select.distinct {
        return None;
    }
    if select.order_by.is_empty() && select.limit.is_none() && select.offset.is_none() {
        return None;
    }
    let has_wildcard = select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)));
    let base_pos_of = |schema_idx: usize| -> Option<usize> {
        match kept {
            Some(k) => k.iter().position(|&idx| idx == schema_idx),
            None => (schema_idx < schema.len()).then_some(schema_idx),
        }
    };

    let mut pushed = Vec::with_capacity(select.order_by.len());
    for item in &select.order_by {
        let schema_idx = match &item.target {
            OrderTarget::Expr(_) | OrderTarget::Agg { .. } => return None,
            OrderTarget::Ordinal(n) => {
                if has_wildcard {
                    return None;
                }
                match select.items.get(n.checked_sub(1)?)? {
                    SelectItem::Column { col, .. } => resolve_col_in_schema(col, schema)?,
                    _ => return None,
                }
            }
            OrderTarget::Col(col) => {
                if col.table.is_none() {
                    let matches: Vec<&SelectItem> = select
                        .items
                        .iter()
                        .filter(|it| {
                            select_item_output_name(it).is_some_and(|name| name == col.column)
                        })
                        .collect();
                    match matches.as_slice() {
                        [SelectItem::Column { col: base_col, .. }] => {
                            if has_wildcard {
                                // Wildcard may also emit a column with the same name (ambiguous).
                                return None;
                            }
                            resolve_col_in_schema(base_col, schema)?
                        }
                        [] => resolve_col_in_schema(col, schema)?,
                        // Computed expression alias or ambiguous output alias: evaluate post-scan.
                        _ => return None,
                    }
                } else {
                    resolve_col_in_schema(col, schema)?
                }
            }
        };
        if !schema[schema_idx].2.is_orderable() {
            return None;
        }
        let base_pos = base_pos_of(schema_idx)?;
        pushed.push(OrderItem {
            target: OrderTarget::Ordinal(base_pos + 1),
            order: item.order,
        });
    }
    Some(pushed)
}

pub(crate) fn resolve_col_in_meta(
    c: &ColRef,
    cols: &[(String, DataType)],
    quals: &[String],
) -> Result<usize> {
    let mut found: Option<usize> = None;
    for (i, (name, _)) in cols.iter().enumerate() {
        if *name == c.column
            && match &c.table {
                Some(t) => quals.get(i).is_some_and(|q| q == t),
                None => true,
            }
        {
            if found.is_some() {
                return Err(invalid(format!("ambiguous column {:?}", c.column)));
            }
            found = Some(i);
        }
    }
    found.ok_or_else(|| Error::UnknownColumnName {
        name: c.column.clone(),
    })
}

pub(crate) fn col_ref_matches(a: &ColRef, b: &ColRef) -> bool {
    if a.column != b.column {
        return false;
    }
    match (&a.table, &b.table) {
        (Some(ta), Some(tb)) => ta == tb,
        _ => true,
    }
}

pub(crate) fn select_item_name(item: &SelectItem, idx: usize) -> String {
    match item {
        SelectItem::Wildcard => "*".to_owned(),
        SelectItem::QualifiedWildcard(q) => format!("{q}.*"),
        SelectItem::Column { col, alias } => alias.clone().unwrap_or_else(|| col.column.clone()),
        SelectItem::Agg { func, col, alias } => alias
            .clone()
            .unwrap_or_else(|| func.output_name(col.as_ref().map(|c| c.column.as_str()))),
        SelectItem::Expr { alias, .. } => alias.clone().unwrap_or_else(|| format!("expr_{idx}")),
    }
}

pub(crate) fn infer_empty_meta(
    items: &[SelectItem],
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Result<Vec<(String, DataType)>> {
    let mut meta = Vec::new();
    let check_cap = |len: usize| -> Result<()> {
        if len >= rizzdb_sql::MAX_COLUMNS {
            return Err(invalid(format!(
                "SELECT projection exceeds maximum column limit ({})",
                rizzdb_sql::MAX_COLUMNS
            )));
        }
        Ok(())
    };
    for (i, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                if meta.len().saturating_add(base_cols.len()) > rizzdb_sql::MAX_COLUMNS {
                    return Err(invalid(format!(
                        "SELECT projection exceeds maximum column limit ({})",
                        rizzdb_sql::MAX_COLUMNS
                    )));
                }
                meta.extend(base_cols.iter().cloned());
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for (ci, col) in base_cols.iter().enumerate() {
                    if quals.get(ci).is_some_and(|q| q == qual) {
                        found = true;
                        check_cap(meta.len())?;
                        meta.push(col.clone());
                    }
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
            }
            SelectItem::Column { col, alias } => {
                check_cap(meta.len())?;
                let idx = resolve_col_in_meta(col, base_cols, quals)?;
                let name = alias.clone().unwrap_or_else(|| base_cols[idx].0.clone());
                meta.push((name, base_cols[idx].1));
            }
            SelectItem::Agg { func, col, .. } => {
                check_cap(meta.len())?;
                let input = col.as_ref().and_then(|c| {
                    resolve_col_in_meta(c, base_cols, quals)
                        .ok()
                        .map(|idx| base_cols[idx].1)
                });
                meta.push((
                    select_item_name(item, i),
                    super::super::describe::agg_output_type(*func, input),
                ));
            }
            SelectItem::Expr { expr, .. } => {
                check_cap(meta.len())?;
                let dt = super::super::describe::infer_expr_type_in_meta(expr, base_cols, quals)
                    .unwrap_or(DataType::Int64);
                meta.push((select_item_name(item, i), dt));
            }
        }
    }
    Ok(meta)
}

/// PostgreSQL rule (`SQLSTATE 42P10`): under `SELECT DISTINCT`, every `ORDER BY` expression must
/// appear in the `SELECT` list.
pub(crate) fn validate_distinct_order_by(
    select: &SelectStmt,
    meta: &[(String, DataType)],
) -> Result<()> {
    if !select.distinct || select.order_by.is_empty() {
        return Ok(());
    }
    let col_in_select = |c: &ColRef| -> bool {
        select.items.iter().any(|it| match it {
            SelectItem::Wildcard => true,
            SelectItem::QualifiedWildcard(q) => {
                c.table.as_deref() == Some(q.as_str())
                    || (c.table.is_none() && meta.iter().any(|(n, _)| *n == c.column))
            }
            SelectItem::Column { col, alias } => {
                (c.table.is_none() && alias.as_deref().unwrap_or(&col.column) == c.column)
                    || col_ref_matches(c, col)
            }
            SelectItem::Agg { alias: Some(a), .. } => c.table.is_none() && *a == c.column,
            SelectItem::Expr { expr, alias } => {
                (c.table.is_none() && alias.as_deref() == Some(c.column.as_str()))
                    || matches!(expr, SqlExpr::Column(ec) if col_ref_matches(c, ec))
            }
            _ => false,
        })
    };
    for item in &select.order_by {
        let ok = match &item.target {
            OrderTarget::Ordinal(n) => *n >= 1 && *n <= meta.len(),
            OrderTarget::Col(c) => col_in_select(c),
            OrderTarget::Agg { func, col } => select.items.iter().any(|it| match it {
                SelectItem::Agg {
                    func: f, col: c, ..
                } => f == func && c == col,
                SelectItem::Expr {
                    expr: SqlExpr::Agg { func: f, arg },
                    ..
                } => {
                    f == func
                        && match (arg.as_deref(), col) {
                            (None, None) => true,
                            (Some(SqlExpr::Column(a)), Some(b)) => col_ref_matches(a, b),
                            _ => false,
                        }
                }
                _ => false,
            }),
            OrderTarget::Expr(e) => match e {
                SqlExpr::Literal(_) => true,
                SqlExpr::Column(c) => col_in_select(c),
                _ => select.items.iter().any(|it| match it {
                    SelectItem::Expr { expr, .. } => group_expr_matches(e, expr),
                    _ => false,
                }),
            },
        };
        if !ok {
            return Err(invalid(
                "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
            ));
        }
    }
    Ok(())
}

pub(crate) fn eval_row_order_keys(
    order_by: &[OrderItem],
    out_row: &[Value],
    meta: &[(String, DataType)],
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
    resolve_group: &dyn Fn(&SqlExpr) -> Option<Value>,
) -> Result<Vec<Value>> {
    let mut keys = Vec::with_capacity(order_by.len());
    for item in order_by {
        let v = match &item.target {
            OrderTarget::Col(col) => {
                if col.table.is_some() {
                    resolve_col(col)?
                } else {
                    let matches: Vec<usize> = meta
                        .iter()
                        .enumerate()
                        .filter(|(_, (name, _))| *name == col.column)
                        .map(|(i, _)| i)
                        .collect();
                    match matches.as_slice() {
                        [one] => out_row[*one].clone(),
                        [] => resolve_col(col)?,
                        _ => {
                            return Err(invalid(format!(
                                "ambiguous ORDER BY column {:?}",
                                col.column
                            )));
                        }
                    }
                }
            }
            OrderTarget::Ordinal(n) => {
                if *n == 0 || *n > out_row.len() {
                    return Err(invalid(format!(
                        "ORDER BY position {n} is not in select list"
                    )));
                }
                out_row[*n - 1].clone()
            }
            OrderTarget::Agg { func, col } => {
                let arg = col.clone().map(SqlExpr::Column);
                resolve_agg(*func, arg.as_ref())?
            }
            OrderTarget::Expr(expr) => {
                eval_sql_expr_with(expr, resolve_col, resolve_agg, resolve_group)?
            }
        };
        if matches!(v, Value::Json(_)) {
            return Err(invalid("ORDER BY on Json"));
        }
        keys.push(v);
    }
    Ok(keys)
}

pub(crate) fn cmp_order_val(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (x, y) if x.kind().is_some() && x.kind() == y.kind() => {
            let ord = x.sql_cmp(y).unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
        _ => Ordering::Equal,
    }
}

/// Reconciles per-column value types across all output rows (`ADR-0026`):
/// - Mixed-scale `Decimal` values in the same column are losslessly widened via
///   [`DataType::common_type`] + [`Value::coerce_to_type`] (or rejected if rescaling overflows 18
///   digits).
/// - Incompatible types in the same column return `InvalidQuery` instead of panicking or silently
///   reinterpreting physical storage in `Column::push`.
pub(crate) fn reconcile_result_columns(
    meta: &mut [(String, DataType)],
    rows: &mut [Vec<Value>],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    for (ci, (col_name, col_dt)) in meta.iter_mut().enumerate() {
        let mut common: Option<DataType> = None;
        for row in rows.iter() {
            if let Some(dt) = value_data_type(&row[ci]) {
                common = Some(match common {
                    None => dt,
                    Some(prev) => prev.common_type(dt).ok_or_else(|| {
                        invalid(format!(
                            "incompatible types {prev:?} and {dt:?} in column {col_name:?}"
                        ))
                    })?,
                });
            }
        }
        let Some(target) = common else {
            continue;
        };
        // Preserve a table column's exact declared `DataType` (e.g. `Decimal(10, 2)`) when it
        // already admits every non-NULL value in the column; otherwise adopt the reconciled type.
        let keep_declared = rows
            .iter()
            .all(|r| r[ci] == Value::Null || col_dt.admits(&r[ci]));
        if !keep_declared {
            let can_coerce_to_declared = col_dt.decimal_scale_ge(target)
                && rows
                    .iter()
                    .all(|r| r[ci] == Value::Null || r[ci].clone().coerce_to_type(*col_dt).is_ok());
            if can_coerce_to_declared {
                for row in rows.iter_mut() {
                    if row[ci] != Value::Null && !col_dt.admits(&row[ci]) {
                        let val = std::mem::replace(&mut row[ci], Value::Null);
                        row[ci] = val.coerce_to_type(*col_dt)?;
                    }
                }
            } else {
                let target = col_dt.common_type(target).unwrap_or(target);
                *col_dt = target;
                for row in rows.iter_mut() {
                    if row[ci] != Value::Null && !target.admits(&row[ci]) {
                        let val = std::mem::replace(&mut row[ci], Value::Null);
                        row[ci] = val.coerce_to_type(target)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Reconciles pre-evaluated `ORDER BY` sort keys so mixed-scale `Decimal`s compare at a common
/// scale and incompatible types fail with `InvalidQuery` instead of panicking in `sql_cmp`.
pub(crate) fn reconcile_sort_keys(keys: &mut [Vec<Value>], key_count: usize) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    for ki in 0..key_count {
        let mut common: Option<DataType> = None;
        for row_keys in keys.iter() {
            if let Some(dt) = value_data_type(&row_keys[ki]) {
                common = Some(match common {
                    None => dt,
                    Some(prev) => prev.common_type(dt).ok_or_else(|| {
                        invalid(format!(
                            "incompatible types {prev:?} and {dt:?} in ORDER BY key {}",
                            ki + 1
                        ))
                    })?,
                });
            }
        }
        let Some(target) = common else {
            continue;
        };
        for row_keys in keys.iter_mut() {
            if row_keys[ki] != Value::Null && !target.admits(&row_keys[ki]) {
                let val = std::mem::replace(&mut row_keys[ki], Value::Null);
                row_keys[ki] = val.coerce_to_type(target)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn apply_post_ops_with_keys(
    rows: &mut Vec<Vec<Value>>,
    mut sort_keys: Option<Vec<Vec<Value>>>,
    meta: &mut [(String, DataType)],
    order_by: &[OrderItem],
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<()> {
    reconcile_result_columns(meta, rows)?;
    if !order_by.is_empty() {
        if let Some(ref mut keys) = sort_keys {
            reconcile_sort_keys(keys, order_by.len())?;
            let mut idx: Vec<usize> = (0..rows.len()).collect();
            idx.sort_by(|&ai, &bi| {
                for (ki, item) in order_by.iter().enumerate() {
                    let ord = cmp_order_val(&keys[ai][ki], &keys[bi][ki], item.order);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            let old = std::mem::take(rows);
            let mut slots: Vec<Option<Vec<Value>>> = old.into_iter().map(Some).collect();
            rows.reserve(idx.len());
            for i in idx {
                rows.push(slots[i].take().expect("unique index"));
            }
        } else {
            let mut keys: Vec<(usize, Order)> = Vec::with_capacity(order_by.len());
            for item in order_by {
                let pos = match &item.target {
                    OrderTarget::Col(col) => {
                        let matches: Vec<usize> = meta
                            .iter()
                            .enumerate()
                            .filter(|(_, (name, _))| *name == col.column)
                            .map(|(i, _)| i)
                            .collect();
                        match matches.as_slice() {
                            [one] => *one,
                            [] => {
                                return Err(Error::UnknownColumnName {
                                    name: col.column.clone(),
                                });
                            }
                            _ => {
                                return Err(invalid(format!(
                                    "ambiguous ORDER BY column {:?}",
                                    col.column
                                )));
                            }
                        }
                    }
                    OrderTarget::Ordinal(n) => {
                        if *n == 0 || *n > meta.len() {
                            return Err(invalid(format!(
                                "ORDER BY position {n} is not in select list"
                            )));
                        }
                        *n - 1
                    }
                    OrderTarget::Agg { .. } | OrderTarget::Expr(_) => {
                        unreachable!("pre-evaluated in sort_keys")
                    }
                };
                if !meta[pos].1.is_orderable() {
                    return Err(invalid("ORDER BY on Json"));
                }
                keys.push((pos, item.order));
            }
            rows.sort_by(|a, b| {
                for &(pos, order) in &keys {
                    let ord = cmp_order_val(&a[pos], &b[pos], order);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
        }
    }
    if distinct {
        let mut seen: HashSet<
            Vec<SqlSetValue>,
            std::hash::BuildHasherDefault<crate::kernels::FxHasher>,
        > = HashSet::with_capacity_and_hasher(rows.len(), Default::default());
        let mut unique: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        let mut guard = crate::budget::BudgetGuard::new();
        let metered = crate::budget::metered();
        let mut pending_bytes = 0usize;
        for (i, row) in rows.drain(..).enumerate() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let key: Vec<SqlSetValue> = row.iter().cloned().map(SqlSetValue).collect();
            if seen.insert(key) {
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + row.iter().map(crate::budget::value_bytes).sum::<usize>();
                    if pending_bytes >= 64 * 1024 {
                        guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                unique.push(row);
            }
        }
        if metered && pending_bytes > 0 {
            guard.reserve(pending_bytes)?;
        }
        *rows = unique;
    }
    if offset >= rows.len() {
        rows.clear();
        return Ok(());
    }
    if offset > 0 {
        rows.drain(..offset);
    }
    if let Some(lim) = limit
        && rows.len() > lim
    {
        rows.truncate(lim);
    }
    Ok(())
}

pub(crate) fn rows_to_result_set(
    mut meta: Vec<(String, DataType)>,
    mut rows: Vec<Vec<Value>>,
) -> Result<ResultSet> {
    if rows.is_empty() {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    reconcile_result_columns(&mut meta, &mut rows)?;
    let mut cols: Vec<Column> = meta.iter().map(|(_, dt)| Column::empty(*dt)).collect();
    for row in &rows {
        for (col, val) in cols.iter_mut().zip(row.iter()) {
            col.push(val);
        }
    }
    Ok(ResultSet::new(meta, vec![ResultBatch::new(cols)]))
}
