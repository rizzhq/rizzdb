//! Grouped and streaming aggregate expression execution (`ADR-0062`).

use super::super::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlExpr};
use super::scan::{
    build_pruned_base, build_scan_schema, collect_expr_cols, resolve_col_in_meta,
    split_pushable_filter_with_schema,
};
use super::*;
use crate::reader::Reader;
use crate::{AggFunc, ResultSet};
use rizzdb_core::{DataType, Error, Result, Value};
use std::cmp::Ordering;
use std::collections::HashSet;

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

    pub(crate) fn for_plan(agg: &rizzdb_sql::PlanAgg) -> Self {
        match agg {
            rizzdb_sql::PlanAgg::Std(func, _) => Self::new(&AggSpec::Std(*func, None)),
            rizzdb_sql::PlanAgg::StringAgg { distinct, .. } => Self::StringAgg {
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

pub(crate) fn exec_agg_widening(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    let aggs = collect_select_aggs(select)?;
    exec_agg_from_rows(reader, select, &aggs)
}

pub(crate) fn exec_agg_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let aggs = collect_select_aggs(select)?;
    let plain_input = select
        .filter
        .as_ref()
        .is_none_or(|f| !expr_needs_row_eval(f))
        && !select_has_non_coercible_mixed_cmp(reader, select);
    if plain_input
        && let Some(rs) = super::super::vec_agg::exec_aggregate_native(reader, select, exec_plain)?
    {
        return Ok(rs);
    }
    exec_agg_from_rows(reader, select, &aggs)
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
) -> Result<ResultSet> {
    let scan_schema = build_scan_schema(reader, select)?;
    {
        let (pushable_filter, where_post) =
            split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
        let post_filter = where_post;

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
            joins: Vec::new(),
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
        let input = super::super::vec_agg::AggInput {
            base_stmt: &base_stmt,
            post_filter: post_filter.as_ref(),
            col_qualifiers: &col_qualifiers,
        };
        super::super::vec_agg::exec_aggregate(reader, select, &input)?
            .ok_or_else(|| invalid("aggregate input reads outside its FROM clause"))
    }
}

pub(crate) fn group_expr_matches(a: &SqlExpr, b: &SqlExpr) -> bool {
    match (a, b) {
        (SqlExpr::Column(ca), SqlExpr::Column(cb)) => col_ref_matches(ca, cb),
        _ => a == b,
    }
}
