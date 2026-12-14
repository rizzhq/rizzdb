//! Grouped and streaming aggregate expression execution (`ADR-0062`).

use super::super::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlExpr};
use super::scan::{
    apply_post_ops_with_keys, build_pruned_base, build_scan_schema, collect_expr_cols,
    combine_sql_and, eval_row_order_keys, exec_joins_with_expr_on, has_complex_outer_join,
    resolve_col_in_meta, rows_to_result_set, select_item_name, split_complex_inner_join_on,
    split_pushable_filter_with_schema, validate_distinct_order_by,
};
use super::*;
use crate::reader::Reader;
use crate::{AggFunc, ResultSet};
use rizzdb_core::{DataType, Error, Result, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

pub(crate) enum ExprAggState {
    Count(i64),
    CountDistinct(HashSet<SqlSetValue>),
    Sum {
        distinct: Option<HashSet<SqlSetValue>>,
        acc: Option<Value>,
    },
    Avg {
        distinct: Option<HashSet<SqlSetValue>>,
        acc: rizzdb_core::AvgAcc,
    },
    Extreme {
        is_min: bool,
        best: Option<Value>,
    },
    StringAgg {
        distinct: Option<HashSet<String>>,
        buf: Option<String>,
    },
}

impl ExprAggState {
    pub(crate) fn new(spec: &AggSpec) -> Self {
        match spec {
            AggSpec::Std(AggFunc::Count, _) => Self::Count(0),
            AggSpec::Std(AggFunc::CountDistinct, _) => Self::CountDistinct(HashSet::new()),
            AggSpec::Std(AggFunc::Sum, _) => Self::Sum {
                distinct: None,
                acc: None,
            },
            AggSpec::Std(AggFunc::SumDistinct, _) => Self::Sum {
                distinct: Some(HashSet::new()),
                acc: None,
            },
            AggSpec::Std(AggFunc::Avg, _) => Self::Avg {
                distinct: None,
                acc: rizzdb_core::AvgAcc::default(),
            },
            AggSpec::Std(AggFunc::AvgDistinct, _) => Self::Avg {
                distinct: Some(HashSet::new()),
                acc: rizzdb_core::AvgAcc::default(),
            },
            AggSpec::Std(AggFunc::Min, _) => Self::Extreme {
                is_min: true,
                best: None,
            },
            AggSpec::Std(AggFunc::Max, _) => Self::Extreme {
                is_min: false,
                best: None,
            },
            AggSpec::StringAgg { distinct, .. } => Self::StringAgg {
                distinct: distinct.then(HashSet::new),
                buf: None,
            },
        }
    }

    pub(crate) fn push_star(&mut self) {
        if let Self::Count(n) = self {
            *n += 1;
        }
    }

    pub(crate) fn push(&mut self, val: Value) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n += 1;
            }
            Self::CountDistinct(set) => {
                let bytes = if crate::budget::metered() {
                    crate::budget::value_bytes(&val) + 16
                } else {
                    0
                };
                if set.insert(SqlSetValue(val)) && bytes > 0 {
                    crate::budget::charge_checked(bytes)?;
                }
            }
            Self::Sum { distinct, acc } => {
                if let Some(set) = distinct {
                    let bytes = if crate::budget::metered() {
                        crate::budget::value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetValue(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        crate::budget::charge_checked(bytes)?;
                    }
                }
                *acc = Some(Value::sum_accum(acc.take(), &val)?);
            }
            Self::Avg { distinct, acc } => {
                if let Some(set) = distinct {
                    let bytes = if crate::budget::metered() {
                        crate::budget::value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetValue(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        crate::budget::charge_checked(bytes)?;
                    }
                }
                acc.push(&val)?;
            }
            Self::Extreme { is_min, best } => {
                if matches!(val, Value::Json(_)) {
                    return Err(invalid("MIN/MAX is not supported on Json"));
                }
                match best {
                    None => *best = Some(val),
                    Some(cur) => {
                        let ord = safe_sql_cmp(&val, cur)?.ok_or_else(|| {
                            invalid("MIN/MAX expression produced non-comparable values")
                        })?;
                        let replace = if *is_min {
                            ord == Ordering::Less
                        } else {
                            ord == Ordering::Greater
                        };
                        if replace {
                            *cur = val;
                        }
                    }
                }
            }
            Self::StringAgg { .. } => {
                return Err(invalid("STRING_AGG requires value and delimiter arguments"));
            }
        }
        Ok(())
    }

    pub(crate) fn push_string_agg(&mut self, val: Value, delim: Value) -> Result<()> {
        let Self::StringAgg { distinct, buf } = self else {
            return Err(invalid("push_string_agg called on non-STRING_AGG state"));
        };
        if val == Value::Null {
            return Ok(());
        }
        let s = match val {
            Value::Text(t) => t.to_string(),
            other => other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG cannot convert {:?} to Text",
                    value_data_type(&other)
                ))
            })?,
        };
        let d = match delim {
            Value::Null => None,
            Value::Text(t) => Some(t.to_string()),
            other => Some(other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG delimiter cannot convert {:?} to Text",
                    value_data_type(&other)
                ))
            })?),
        };
        let metered = crate::budget::metered();
        if let Some(set) = distinct {
            if !set.insert(s.clone()) {
                return Ok(());
            }
            if metered {
                crate::budget::charge_checked(s.len() + 40)?;
            }
        }
        match buf {
            None => {
                if s.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: s.len(),
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered {
                    crate::budget::charge_checked(s.len())?;
                }
                *buf = Some(s);
            }
            Some(out) => {
                let d_len = d.as_deref().map_or(0, str::len);
                let added = d_len.saturating_add(s.len());
                let projected = out.len().saturating_add(added);
                if projected > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: projected,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered && added > 0 {
                    crate::budget::charge_checked(added)?;
                }
                if let Some(dl) = d {
                    out.push_str(&dl);
                }
                out.push_str(&s);
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Value> {
        match self {
            Self::Count(n) => Ok(Value::Int64(n)),
            Self::CountDistinct(set) => {
                Ok(Value::Int64(i64::try_from(set.len()).unwrap_or(i64::MAX)))
            }
            Self::Sum { acc, .. } => Ok(acc.unwrap_or(Value::Null)),
            Self::Avg { acc, .. } => acc.finish(),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::StringAgg { buf, .. } => Ok(buf.map_or(Value::Null, |s| Value::text(&s))),
        }
    }
}

pub(crate) fn default_agg_type(func: AggFunc) -> DataType {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => DataType::Int64,
        AggFunc::Avg | AggFunc::AvgDistinct => DataType::Float64,
        _ => DataType::Int64,
    }
}

pub(crate) fn collect_select_aggs(select: &SelectStmt) -> Result<Vec<AggSpec>> {
    // Collect every aggregate call referenced in SELECT items, HAVING, and ORDER BY.
    let mut aggs: Vec<AggSpec> = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Agg { func, col, .. } => {
                let k = AggSpec::Std(*func, col.clone().map(SqlExpr::Column));
                if !aggs.contains(&k) {
                    aggs.push(k);
                }
            }
            SelectItem::Expr { expr, .. } => collect_aggs(expr, &mut aggs)?,
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            SelectItem::Column { .. } => {}
        }
    }
    if let Some(h) = &select.having {
        collect_aggs(h, &mut aggs)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Agg { func, col } => {
                let expr = SqlExpr::Agg {
                    func: *func,
                    arg: col.clone().map(|c| Box::new(SqlExpr::Column(c))),
                };
                collect_aggs(&expr, &mut aggs)?;
            }
            OrderTarget::Expr(e) => {
                collect_aggs(e, &mut aggs)?;
            }
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => {}
        }
    }
    Ok(aggs)
}

pub(crate) fn exec_agg_widening(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let aggs = collect_select_aggs(select)?;
    exec_agg_from_rows(reader, select, &aggs, exec_plain)
}

pub(crate) fn exec_agg_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let aggs = collect_select_aggs(select)?;

    let all_plain_aggs = aggs.iter().all(|spec| {
        matches!(
            spec,
            AggSpec::Std(_, None) | AggSpec::Std(_, Some(SqlExpr::Column(_)))
        )
    });
    let all_plain_group_by = select.group_by.iter().all(|g| {
        matches!(g, SqlExpr::Column(c) if !(c.table.is_none() && select.items.iter().any(|it| matches!(
            it,
            SelectItem::Expr { alias: Some(a), .. }
                | SelectItem::Column { alias: Some(a), .. }
                if *a == c.column
        ))))
    });
    if !all_plain_aggs
        || !all_plain_group_by
        || select.filter.as_ref().is_some_and(expr_needs_row_eval)
        || select
            .joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(expr_needs_row_eval))
        || select_has_non_coercible_mixed_cmp(reader, select)
    {
        return exec_agg_from_rows(reader, select, &aggs, exec_plain);
    }

    let mut base_items: Vec<SelectItem> = Vec::new();
    for g in &select.group_by {
        let SqlExpr::Column(col) = g else {
            unreachable!("checked all_plain_group_by");
        };
        base_items.push(SelectItem::Column {
            col: col.clone(),
            alias: None,
        });
    }
    for spec in &aggs {
        let AggSpec::Std(func, arg) = spec else {
            unreachable!("checked all_plain_aggs");
        };
        let col = match arg {
            None => None,
            Some(SqlExpr::Column(c)) => Some(c.clone()),
            Some(_) => unreachable!("checked all_plain_aggs"),
        };
        base_items.push(SelectItem::Agg {
            func: *func,
            col,
            alias: None,
        });
    }
    if base_items.is_empty() {
        base_items.push(SelectItem::Agg {
            func: AggFunc::Count,
            col: None,
            alias: None,
        });
    }

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: select.filter.clone(),
        group_by: select.group_by.clone(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let base_rs = match exec_plain(&base_stmt) {
        Ok(rs) => rs,
        Err(Error::NumericOverflow)
            if aggs
                .iter()
                .any(|s| matches!(s, AggSpec::Std(AggFunc::Sum | AggFunc::SumDistinct, _))) =>
        {
            return exec_agg_from_rows(reader, select, &aggs, exec_plain);
        }
        Err(e) => return Err(e),
    };
    let base_cols = base_rs.columns().to_vec();
    let base_rows = base_rs.to_rows();

    let effective_group_by = qualify_group_by_for_join(reader, select, &select.group_by);
    finish_agg_rows(select, &aggs, &base_cols, &base_rows, &effective_group_by)
}

fn qualify_group_by_for_join(
    reader: &impl Reader,
    select: &SelectStmt,
    group_by: &[SqlExpr],
) -> Vec<SqlExpr> {
    if select.joins.is_empty() {
        return group_by.to_vec();
    }
    let mut scope_cols: Vec<(String, String)> = Vec::new();
    for tr in select
        .from
        .iter()
        .chain(select.joins.iter().map(|j| &j.table))
    {
        let qual = tr.qualifier();
        if let Ok(tid) = reader.table_id(&tr.name)
            && let Ok(def) = reader.table_def(tid)
        {
            for (_, col) in def.live_columns() {
                scope_cols.push((qual.clone(), col.name.clone()));
            }
        }
    }
    group_by
        .iter()
        .map(|g| {
            if let SqlExpr::Column(col) = g
                && col.table.is_none()
            {
                let mut hit: Option<&str> = None;
                let mut count = 0usize;
                for (q, name) in &scope_cols {
                    if *name == col.column {
                        hit = Some(q.as_str());
                        count += 1;
                    }
                }
                if count == 1
                    && let Some(q) = hit
                {
                    return SqlExpr::Column(ColRef {
                        table: Some(q.to_owned()),
                        column: col.column.clone(),
                    });
                }
            }
            g.clone()
        })
        .collect()
}

pub(crate) fn expand_group_by_aliases(
    select: &SelectStmt,
    scan_cols: &[(String, DataType)],
    col_qualifiers: &[String],
) -> Vec<SqlExpr> {
    select
        .group_by
        .iter()
        .map(|g| {
            if let SqlExpr::Column(col) = g
                && col.table.is_none()
            {
                match resolve_col_in_meta(col, scan_cols, col_qualifiers) {
                    Ok(idx) => {
                        if let Some(q) = col_qualifiers.get(idx)
                            && !q.is_empty()
                        {
                            return SqlExpr::Column(ColRef {
                                table: Some(q.clone()),
                                column: col.column.clone(),
                            });
                        }
                    }
                    Err(_) => {
                        let matches: Vec<&SelectItem> = select
                            .items
                            .iter()
                            .filter(|it| match it {
                                SelectItem::Column { alias: Some(a), .. }
                                | SelectItem::Expr { alias: Some(a), .. } => *a == col.column,
                                _ => false,
                            })
                            .collect();
                        if let [item] = matches.as_slice() {
                            match item {
                                SelectItem::Column { col: c, .. } => {
                                    if c.table.is_none()
                                        && let Ok(idx) =
                                            resolve_col_in_meta(c, scan_cols, col_qualifiers)
                                        && let Some(q) = col_qualifiers.get(idx)
                                        && !q.is_empty()
                                    {
                                        return SqlExpr::Column(ColRef {
                                            table: Some(q.clone()),
                                            column: c.column.clone(),
                                        });
                                    }
                                    return SqlExpr::Column(c.clone());
                                }
                                SelectItem::Expr { expr, .. } if !expr_contains_agg(expr) => {
                                    return expr.clone();
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            g.clone()
        })
        .collect()
}

fn exec_agg_from_rows(
    reader: &impl Reader,
    select: &SelectStmt,
    aggs: &[AggSpec],
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let std_aggs: Option<Vec<(AggFunc, Option<SqlExpr>)>> = aggs
        .iter()
        .map(|s| match s {
            AggSpec::Std(f, a) => Some((*f, a.clone())),
            AggSpec::StringAgg { .. } => None,
        })
        .collect();

    if select.joins.is_empty()
        && std_aggs.is_some()
        && let Some(from) = &select.from
        && from.subquery.is_none()
        && let Ok(tid) = reader.table_id(&from.name)
        && let Ok(def) = reader.table_def(tid)
    {
        let full_quals: Vec<String> = build_scan_schema(reader, select)?
            .into_iter()
            .map(|(q, _, _)| q)
            .collect();
        let full_meta: Vec<(String, DataType)> = def
            .live_columns()
            .map(|(_, c)| (c.name.clone(), c.data_type))
            .collect();
        let effective_group_by = expand_group_by_aliases(select, &full_meta, &full_quals);
        if let crate::plan::optimizer::SqlPhysicalPlan::JsonBitmapAgg { plan } =
            crate::plan::optimizer::optimize_sql_physical(
                reader,
                select,
                crate::plan::optimizer::OptimizeTarget::JsonAgg,
                false,
            )?
        {
            return exec_agg_with_json_pushdown(reader, select, aggs, &effective_group_by, &plan);
        }
    }

    let scan_schema = build_scan_schema(reader, select)?;
    let (base_rs, col_qualifiers, post_filter) =
        if has_complex_outer_join(&select.joins, &scan_schema) {
            let (rs, quals) = exec_joins_with_expr_on(reader, select, exec_plain)?;
            (rs, quals, select.filter.clone())
        } else {
            let (pushable_filter, where_post) =
                split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
            let (base_joins, join_post) =
                split_complex_inner_join_on(select.from.as_ref(), &select.joins, &scan_schema);
            let post_filter = combine_sql_and(where_post.into_iter().chain(join_post).collect());

            let mut extra_cols: Vec<ColRef> = Vec::new();
            for expr in &select.group_by {
                collect_expr_cols(expr, &mut extra_cols);
            }
            for spec in aggs {
                match spec {
                    AggSpec::Std(_, Some(expr)) => collect_expr_cols(expr, &mut extra_cols),
                    AggSpec::Std(_, None) => {}
                    AggSpec::StringAgg { expr, delim, .. } => {
                        collect_expr_cols(expr, &mut extra_cols);
                        collect_expr_cols(delim, &mut extra_cols);
                    }
                }
            }
            let (base_items, col_qualifiers, _, _) =
                build_pruned_base(reader, select, post_filter.as_ref(), &extra_cols, false)?;

            let base_stmt = SelectStmt {
                ctes: Vec::new(),
                distinct: false,
                items: base_items,
                from: select.from.clone(),
                joins: base_joins,
                filter: pushable_filter,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_expr: None,
                offset_expr: None,
                unions: Vec::new(),
            };
            if let Some(ref std) = std_aggs {
                match super::super::vec_expr::try_exec_agg_vectorized(
                    reader,
                    select,
                    &base_stmt,
                    post_filter.as_ref(),
                    std,
                    &col_qualifiers,
                ) {
                    Ok(Some(rs)) => return Ok(rs),
                    Ok(None) => {}
                    Err(Error::NumericOverflow)
                        if std
                            .iter()
                            .any(|(f, _)| matches!(f, AggFunc::Sum | AggFunc::SumDistinct)) => {}
                    Err(e) => return Err(e),
                }
            }
            if let Some(rs) = super::super::vec_expr::try_exec_agg_states(
                reader,
                select,
                &base_stmt,
                post_filter.as_ref(),
                aggs,
                &col_qualifiers,
            )? {
                return Ok(rs);
            }
            (exec_plain(&base_stmt)?, col_qualifiers, post_filter)
        };
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::Aggregate);
    let scan_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let scan_rows = base_rs.to_rows();

    let effective_group_by = expand_group_by_aliases(select, &scan_cols, &col_qualifiers);

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("nested aggregate functions are not allowed"))
    };

    let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let metered = crate::budget::metered();
    let mut agg_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;

    for row in &scan_rows {
        crate::budget::check_cancel()?;
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &scan_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter.as_ref()
            && !expect_bool_condition(eval_sql_expr(pf, &resolve_col, &no_agg)?, "WHERE")?
        {
            continue;
        }
        let mut key = Vec::with_capacity(effective_group_by.len());
        let mut key_set = Vec::with_capacity(effective_group_by.len());
        for g in &effective_group_by {
            let v = eval_sql_expr(g, &resolve_col, &no_agg)?;
            if matches!(v, Value::Json(_)) {
                return Err(invalid("GROUP BY on Json"));
            }
            key_set.push(SqlSetValue(v.clone()));
            key.push(v);
        }
        let gid = match group_map.get(&key_set) {
            Some(&id) => id,
            None => {
                let id = groups.len();
                let states = aggs.iter().map(ExprAggState::new).collect();
                if metered {
                    let kb: usize = key.iter().map(crate::budget::value_bytes).sum();
                    pending_bytes += crate::budget::GROUP_BYTES + kb * 2 + aggs.len() * 64;
                    if pending_bytes >= 64 * 1024 {
                        agg_guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                group_map.insert(key_set, id);
                groups.push((key, states));
                id
            }
        };
        let states = &mut groups[gid].1;
        for (state, spec) in states.iter_mut().zip(aggs.iter()) {
            match spec {
                AggSpec::Std(_, None) => state.push_star(),
                AggSpec::Std(_, Some(expr)) => {
                    let v = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    state.push(v)?;
                }
                AggSpec::StringAgg { expr, delim, .. } => {
                    let v = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    let d = eval_sql_expr(delim, &resolve_col, &no_agg)?;
                    state.push_string_agg(v, d)?;
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        agg_guard.reserve(pending_bytes)?;
    }

    if groups.is_empty() && effective_group_by.is_empty() {
        let states = aggs.iter().map(ExprAggState::new).collect();
        groups.push((Vec::new(), states));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish()?);
        }
        agg_rows.push(key);
    }

    let agg_cols = build_agg_base_cols(
        &effective_group_by,
        aggs,
        &scan_cols,
        &col_qualifiers,
        &agg_rows,
    );

    finish_agg_rows(select, aggs, &agg_cols, &agg_rows, &effective_group_by)
}

pub(crate) fn build_agg_base_cols(
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    scan_cols: &[(String, DataType)],
    col_qualifiers: &[String],
    agg_rows: &[Vec<Value>],
) -> Vec<(String, DataType)> {
    let mut agg_cols: Vec<(String, DataType)> =
        Vec::with_capacity(effective_group_by.len() + aggs.len());
    for (gi, g) in effective_group_by.iter().enumerate() {
        if let SqlExpr::Column(c) = g
            && let Ok(idx) = resolve_col_in_meta(c, scan_cols, col_qualifiers)
        {
            agg_cols.push(scan_cols[idx].clone());
        } else {
            let dt = super::super::describe::infer_expr_type_in_meta(g, scan_cols, col_qualifiers)
                .unwrap_or(DataType::Int64);
            agg_cols.push((format!("group_{gi}"), dt));
        }
    }
    for (i, spec) in aggs.iter().enumerate() {
        let out_dt = match spec {
            AggSpec::Std(func, arg) => {
                let input_dt = arg.as_ref().and_then(|e| {
                    super::super::describe::infer_expr_type_in_meta(e, scan_cols, col_qualifiers)
                });
                super::super::describe::agg_output_type(*func, input_dt)
            }
            AggSpec::StringAgg { .. } => DataType::Text,
        };
        agg_cols.push((format!("agg_{i}"), out_dt));
    }
    for (ci, (_, dt)) in agg_cols.iter_mut().enumerate() {
        let mut obs: Option<DataType> = None;
        for r in agg_rows {
            if let Some(vdt) = value_data_type(&r[ci]) {
                obs = Some(match obs {
                    None => vdt,
                    Some(prev) => prev.common_type(vdt).unwrap_or(vdt),
                });
            }
        }
        if let Some(obs_dt) = obs
            && !agg_rows
                .iter()
                .all(|r| r[ci] == Value::Null || dt.admits(&r[ci]))
        {
            *dt = dt.common_type(obs_dt).unwrap_or(obs_dt);
        }
    }
    agg_cols
}

fn substitute_agg_slots(
    expr: &SqlExpr,
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
) -> SqlExpr {
    let gb_len = effective_group_by.len();
    if let Some(p) = effective_group_by
        .iter()
        .position(|g| group_expr_matches(expr, g))
    {
        return SqlExpr::Column(ColRef {
            table: None,
            column: base_cols[p].0.clone(),
        });
    }
    match expr {
        SqlExpr::Column(col) => effective_group_by
            .iter()
            .position(|g| matches!(g, SqlExpr::Column(gc) if col_ref_matches(col, gc)))
            .map_or_else(
                || expr.clone(),
                |p| {
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: base_cols[p].0.clone(),
                    })
                },
            ),
        SqlExpr::Agg { func, arg } => {
            let arg_expr = arg.as_deref().cloned();
            aggs.iter()
                .position(|s| matches!(s, AggSpec::Std(f, a) if f == func && a == &arg_expr))
                .map_or_else(
                    || expr.clone(),
                    |p| {
                        SqlExpr::Column(ColRef {
                            table: None,
                            column: base_cols[gb_len + p].0.clone(),
                        })
                    },
                )
        }
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(substitute_agg_slots(
            a,
            effective_group_by,
            aggs,
            base_cols,
        ))),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(substitute_agg_slots(a, effective_group_by, aggs, base_cols)),
            Box::new(substitute_agg_slots(b, effective_group_by, aggs, base_cols)),
        ),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand
                .as_deref()
                .map(|e| Box::new(substitute_agg_slots(e, effective_group_by, aggs, base_cols))),
            branches: branches
                .iter()
                .map(|(w, t)| {
                    (
                        substitute_agg_slots(w, effective_group_by, aggs, base_cols),
                        substitute_agg_slots(t, effective_group_by, aggs, base_cols),
                    )
                })
                .collect(),
            else_expr: else_expr
                .as_deref()
                .map(|e| Box::new(substitute_agg_slots(e, effective_group_by, aggs, base_cols))),
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| substitute_agg_slots(a, effective_group_by, aggs, base_cols))
                .collect(),
        },
        SqlExpr::Cast {
            expr: inner,
            target,
        } => SqlExpr::Cast {
            expr: Box::new(substitute_agg_slots(
                inner,
                effective_group_by,
                aggs,
                base_cols,
            )),
            target: target.clone(),
        },
        other => other.clone(),
    }
}

fn infer_agg_expr_dt(
    expr: &SqlExpr,
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
) -> Option<DataType> {
    let rewritten = substitute_agg_slots(expr, effective_group_by, aggs, base_cols);
    let empty_quals: Vec<String> = vec![String::new(); base_cols.len()];
    super::super::describe::infer_expr_type_in_meta(&rewritten, base_cols, &empty_quals)
}

fn infer_agg_select_meta(
    items: &[SelectItem],
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
) -> Vec<(String, DataType)> {
    let gb_len = effective_group_by.len();
    items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let dt = match it {
                SelectItem::Column { col, .. } => effective_group_by
                    .iter()
                    .position(|g| matches!(g, SqlExpr::Column(gc) if col_ref_matches(col, gc)))
                    .map_or(DataType::Int64, |p| base_cols[p].1),
                SelectItem::Agg { func, col, .. } => {
                    let arg = col.clone().map(SqlExpr::Column);
                    aggs.iter()
                        .position(|s| matches!(s, AggSpec::Std(f, a) if f == func && a == &arg))
                        .map_or_else(|| default_agg_type(*func), |p| base_cols[gb_len + p].1)
                }
                SelectItem::Expr { expr, .. } => {
                    infer_agg_expr_dt(expr, effective_group_by, aggs, base_cols)
                        .unwrap_or(DataType::Int64)
                }
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => DataType::Int64,
            };
            (select_item_name(it, i), dt)
        })
        .collect()
}

pub(crate) fn exec_agg_with_json_pushdown(
    reader: &impl Reader,
    select: &SelectStmt,
    aggs: &[AggSpec],
    effective_group_by: &[SqlExpr],
    plan: &super::super::json_pushdown::JsonSubcolPlan,
) -> Result<ResultSet> {
    super::super::record_analyze_plan(plan.plan_line());
    let stream = plan.open_batches(reader, None)?;

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("nested aggregate functions are not allowed"))
    };

    enum DirectSlot<'a> {
        BatchCol(usize),
        Expr(&'a SqlExpr),
    }
    fn resolve_direct<'a>(
        plan: &super::super::json_pushdown::JsonSubcolPlan,
        e: &'a SqlExpr,
    ) -> DirectSlot<'a> {
        if let Some(col_idx) = plan.match_json_proj_col(e) {
            return DirectSlot::BatchCol(col_idx);
        }
        if let SqlExpr::Column(c) = e
            && let Ok(col_idx) = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)
        {
            return DirectSlot::BatchCol(col_idx);
        }
        DirectSlot::Expr(e)
    }
    let group_slots: Vec<DirectSlot<'_>> = effective_group_by
        .iter()
        .map(|e| resolve_direct(plan, e))
        .collect();
    let agg_slots: Vec<Option<DirectSlot<'_>>> = aggs
        .iter()
        .map(|spec| match spec {
            AggSpec::Std(_, arg) => arg.as_ref().map(|e| resolve_direct(plan, e)),
            AggSpec::StringAgg { .. } => unreachable!("json_pushdown only handles AggSpec::Std"),
        })
        .collect();

    let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let mut key_buf: Vec<Value> = Vec::with_capacity(effective_group_by.len());
    let mut key_set_buf: Vec<SqlSetValue> = Vec::with_capacity(effective_group_by.len());
    let metered = crate::budget::metered();
    let mut agg_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;

    for batch_res in stream {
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
            key_buf.clear();
            key_set_buf.clear();
            for slot in &group_slots {
                let v = match slot {
                    DirectSlot::BatchCol(idx) => batch.columns[*idx].get(ri),
                    DirectSlot::Expr(g) => {
                        eval_sql_expr_with(g, &resolve_col, &no_agg, &resolve_json)?
                    }
                };
                if matches!(v, Value::Json(_)) {
                    return Err(invalid("GROUP BY on Json"));
                }
                key_set_buf.push(SqlSetValue(v.clone()));
                key_buf.push(v);
            }
            let gid = match group_map.get(&key_set_buf) {
                Some(&id) => id,
                None => {
                    let id = groups.len();
                    let states = aggs.iter().map(ExprAggState::new).collect();
                    let owned = key_buf.clone();
                    if metered {
                        let kb: usize = owned.iter().map(crate::budget::value_bytes).sum();
                        pending_bytes += crate::budget::GROUP_BYTES + kb * 2 + aggs.len() * 64;
                        if pending_bytes >= 64 * 1024 {
                            agg_guard.reserve(pending_bytes)?;
                            pending_bytes = 0;
                        }
                    }
                    group_map.insert(key_set_buf.clone(), id);
                    groups.push((owned, states));
                    id
                }
            };
            let states = &mut groups[gid].1;
            for (state, arg_slot) in states.iter_mut().zip(agg_slots.iter()) {
                match arg_slot {
                    None => state.push_star(),
                    Some(DirectSlot::BatchCol(idx)) => state.push(batch.columns[*idx].get(ri))?,
                    Some(DirectSlot::Expr(expr)) => {
                        let v = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_json)?;
                        state.push(v)?;
                    }
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        agg_guard.reserve(pending_bytes)?;
    }

    if groups.is_empty() && effective_group_by.is_empty() {
        let states = aggs.iter().map(ExprAggState::new).collect();
        groups.push((Vec::new(), states));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish()?);
        }
        agg_rows.push(key);
    }

    let agg_cols = build_agg_base_cols(
        effective_group_by,
        aggs,
        &plan.needed_meta,
        &plan.needed_quals,
        &agg_rows,
    );

    finish_agg_rows(select, aggs, &agg_cols, &agg_rows, effective_group_by)
}

pub(crate) fn group_expr_matches(a: &SqlExpr, b: &SqlExpr) -> bool {
    match (a, b) {
        (SqlExpr::Column(ca), SqlExpr::Column(cb)) => col_ref_matches(ca, cb),
        _ => a == b,
    }
}

/// Resolves column reference `c` against `effective_group_by`:
/// - When `c` is table-qualified and any `GROUP BY` column carries a qualifier, requires an exact
///   `(qualifier, column)` match so `b.x` never silently resolves to `a.x`.
/// - When `c` is unqualified and matches two distinct qualifiers in `effective_group_by`, returns
///   an ambiguity error instead of silently picking the first one.
fn resolve_grouped_col_idx(c: &ColRef, effective_group_by: &[SqlExpr]) -> Result<Option<usize>> {
    let any_qualified = effective_group_by
        .iter()
        .any(|g| matches!(g, SqlExpr::Column(gc) if gc.table.is_some()));
    if let Some(tbl) = &c.table {
        for (i, g) in effective_group_by.iter().enumerate() {
            if let SqlExpr::Column(gc) = g
                && gc.column == c.column
            {
                let matches = match &gc.table {
                    Some(gt) => gt == tbl,
                    None => !any_qualified,
                };
                if matches {
                    return Ok(Some(i));
                }
            }
        }
        return Ok(None);
    }
    let mut found: Option<(usize, Option<&str>)> = None;
    for (i, g) in effective_group_by.iter().enumerate() {
        if let SqlExpr::Column(gc) = g
            && gc.column == c.column
        {
            match found {
                None => found = Some((i, gc.table.as_deref())),
                Some((_, prev_tbl)) => {
                    if prev_tbl != gc.table.as_deref() {
                        return Err(invalid(format!("ambiguous column {:?}", c.column)));
                    }
                }
            }
        }
    }
    Ok(found.map(|(i, _)| i))
}

/// Validates that every column referenced outside aggregates in `expr` appears in
/// `effective_group_by` (or matches a SELECT output alias when allowed by `HAVING`/`ORDER BY`).
fn validate_grouped_expr(
    expr: &SqlExpr,
    effective_group_by: &[SqlExpr],
    select_items: &[SelectItem],
    allow_all_aliases: bool,
) -> Result<()> {
    if !matches!(expr, SqlExpr::Column(_))
        && effective_group_by
            .iter()
            .any(|g| group_expr_matches(expr, g))
    {
        return Ok(());
    }
    match expr {
        SqlExpr::Agg { .. }
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => Ok(()),
        SqlExpr::Column(c) => {
            if resolve_grouped_col_idx(c, effective_group_by)?.is_some() {
                return Ok(());
            }
            if c.table.is_none() {
                if allow_all_aliases {
                    let alias_hit = select_items
                        .iter()
                        .enumerate()
                        .any(|(i, it)| select_item_name(it, i) == c.column);
                    if alias_hit {
                        return Ok(());
                    }
                } else {
                    let group_alias_hit = select_items.iter().any(|it| {
                        matches!(
                            it,
                            SelectItem::Expr {
                                expr,
                                alias: Some(a)
                            } if *a == c.column
                                && effective_group_by
                                    .iter()
                                    .any(|g| group_expr_matches(expr, g))
                        )
                    });
                    if group_alias_hit {
                        return Ok(());
                    }
                }
            }
            Err(invalid(format!(
                "column {:?} must appear in GROUP BY",
                c.column
            )))
        }
        SqlExpr::BinOp(_, a, b)
        | SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b) => {
            validate_grouped_expr(a, effective_group_by, select_items, allow_all_aliases)?;
            validate_grouped_expr(b, effective_group_by, select_items, allow_all_aliases)
        }
        SqlExpr::Neg(a)
        | SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_grouped_expr(a, effective_group_by, select_items, allow_all_aliases)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_grouped_expr(expr, effective_group_by, select_items, allow_all_aliases)?;
            validate_grouped_expr(pattern, effective_group_by, select_items, allow_all_aliases)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_grouped_expr(op, effective_group_by, select_items, allow_all_aliases)?;
            }
            for (w, t) in branches {
                validate_grouped_expr(w, effective_group_by, select_items, allow_all_aliases)?;
                validate_grouped_expr(t, effective_group_by, select_items, allow_all_aliases)?;
            }
            if let Some(el) = else_expr {
                validate_grouped_expr(el, effective_group_by, select_items, allow_all_aliases)?;
            }
            Ok(())
        }
        SqlExpr::Func { name, args } => {
            if name == "STRING_AGG" || name == "STRING_AGG_DISTINCT" {
                return Ok(());
            }
            for a in args {
                validate_grouped_expr(a, effective_group_by, select_items, allow_all_aliases)?;
            }
            Ok(())
        }
    }
}

pub(crate) fn finish_agg_rows(
    select: &SelectStmt,
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
    base_rows: &[Vec<Value>],
    effective_group_by: &[SqlExpr],
) -> Result<ResultSet> {
    // Validate ungrouped column references up front so queries with 0 matching groups
    // (empty input or restrictive HAVING) still fail with the same error as non-empty ones.
    for item in &select.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            SelectItem::Column { col, .. } => {
                validate_grouped_expr(
                    &SqlExpr::Column(col.clone()),
                    effective_group_by,
                    &select.items,
                    false,
                )?;
            }
            SelectItem::Agg { .. } => {}
            SelectItem::Expr { expr, .. } => {
                validate_grouped_expr(expr, effective_group_by, &select.items, false)?;
            }
        }
    }
    if let Some(h) = &select.having {
        validate_grouped_expr(h, effective_group_by, &select.items, true)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Expr(e) => {
                validate_grouped_expr(e, effective_group_by, &select.items, true)?;
            }
            OrderTarget::Col(c) => {
                validate_grouped_expr(
                    &SqlExpr::Column(c.clone()),
                    effective_group_by,
                    &select.items,
                    true,
                )?;
            }
            OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => {}
        }
    }

    let gb_len = effective_group_by.len();
    let eval_order_keys = !select.order_by.is_empty();
    let known_quals: Vec<&str> = select
        .from
        .iter()
        .map(|tr| tr.alias.as_deref().unwrap_or(tr.name.as_str()))
        .chain(
            select
                .joins
                .iter()
                .map(|j| j.table.alias.as_deref().unwrap_or(j.table.name.as_str())),
        )
        .collect();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut meta = infer_agg_select_meta(&select.items, effective_group_by, aggs, base_cols);

    for (row_idx, row) in base_rows.iter().enumerate() {
        if row_idx & 0x3f == 0 {
            crate::budget::check_cancel()?;
        }
        let resolve_group = |expr: &SqlExpr| -> Option<Value> {
            if !matches!(expr, SqlExpr::Column(_)) {
                for (i, g) in effective_group_by.iter().enumerate() {
                    if group_expr_matches(expr, g) {
                        return Some(row[i].clone());
                    }
                }
            }
            if let SqlExpr::Func { name, args } = expr
                && (name == "STRING_AGG" || name == "STRING_AGG_DISTINCT")
                && let Some(pos) = aggs.iter().position(|s| s.matches_string_agg(name, args))
            {
                return Some(row[gb_len + pos].clone());
            }
            None
        };
        let resolve_col = |c: &ColRef| -> Result<Value> {
            if let Some(tbl) = &c.table
                && !known_quals.is_empty()
                && !known_quals.contains(&tbl.as_str())
            {
                return Err(Error::UnknownTableName { name: tbl.clone() });
            }
            if let Some(i) = resolve_grouped_col_idx(c, effective_group_by)? {
                return Ok(row[i].clone());
            }
            if c.table.is_none() {
                let matches: Vec<&SelectItem> = select
                    .items
                    .iter()
                    .filter(|it| match it {
                        SelectItem::Column { alias: Some(a), .. }
                        | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                        _ => false,
                    })
                    .collect();
                if let [SelectItem::Expr { expr, .. }] = matches.as_slice()
                    && let Some(v) = resolve_group(expr)
                {
                    return Ok(v);
                }
            }
            Err(invalid(format!(
                "column {:?} must appear in GROUP BY",
                c.column
            )))
        };
        let resolve_agg = |func: AggFunc, arg: Option<&SqlExpr>| -> Result<Value> {
            let pos = aggs
                .iter()
                .position(|s| matches!(s, AggSpec::Std(f, a) if *f == func && a.as_ref() == arg))
                .ok_or_else(|| invalid(format!("aggregate {func:?} not found")))?;
            Ok(row[gb_len + pos].clone())
        };

        if let Some(h) = &select.having {
            let resolve_having_col = |c: &ColRef| -> Result<Value> {
                if let Ok(v) = resolve_col(c) {
                    return Ok(v);
                }
                if c.table.is_none() {
                    let matches: Vec<&SelectItem> = select
                        .items
                        .iter()
                        .filter(|it| match it {
                            SelectItem::Column { alias: Some(a), .. }
                            | SelectItem::Agg { alias: Some(a), .. }
                            | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                            _ => false,
                        })
                        .collect();
                    if let [item] = matches.as_slice() {
                        return match item {
                            SelectItem::Column { col, .. } => resolve_col(col),
                            SelectItem::Agg { func, col, .. } => {
                                let arg = col.clone().map(SqlExpr::Column);
                                resolve_agg(*func, arg.as_ref())
                            }
                            SelectItem::Expr { expr, .. } => {
                                eval_sql_expr_with(expr, &resolve_col, &resolve_agg, &resolve_group)
                            }
                            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                                unreachable!()
                            }
                        };
                    }
                }
                Err(invalid(format!(
                    "HAVING column {:?} must appear in GROUP BY or be an aggregate alias",
                    c.column
                )))
            };
            if !expect_bool_condition(
                eval_sql_expr_with(h, &resolve_having_col, &resolve_agg, &resolve_group)?,
                "HAVING",
            )? {
                continue;
            }
        }

        let mut out_row = Vec::with_capacity(select.items.len());
        for item in &select.items {
            let val = match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => unreachable!(),
                SelectItem::Column { col, .. } => resolve_col(col)?,
                SelectItem::Agg { func, col, .. } => {
                    let arg = col.clone().map(SqlExpr::Column);
                    resolve_agg(*func, arg.as_ref())?
                }
                SelectItem::Expr { expr, .. } => {
                    eval_sql_expr_with(expr, &resolve_col, &resolve_agg, &resolve_group)?
                }
            };
            out_row.push(val);
        }
        let order_key = if eval_order_keys {
            Some(eval_row_order_keys(
                &select.order_by,
                &out_row,
                &meta,
                &resolve_col,
                &resolve_agg,
                &resolve_group,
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
