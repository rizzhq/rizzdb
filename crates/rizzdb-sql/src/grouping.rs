//! Grouping rules of an aggregate `SELECT`: output aliases in `GROUP BY` and `HAVING`, which
//! columns a grouped query may read, and the [`AggregatePlan`] the executor runs (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::ir::BindScope;
use crate::ir::{BoundOrderItem, BoundOrderTarget, BoundSelect, ColumnBinding, SlotId, TypedExpr};
use crate::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlExpr};
use rizzdb_core::ast::AggFunc;
use rizzdb_core::{DataType, Error, Result};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

/// Whether `name` is an aggregate written as a function call (`STRING_AGG`).
#[must_use]
pub fn is_agg_func(name: &str) -> bool {
    name == "STRING_AGG" || name == "STRING_AGG_DISTINCT"
}

/// Whether `e` holds an aggregate outside any subquery.
#[must_use]
pub(crate) fn contains_agg(e: &SqlExpr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match cur {
            SqlExpr::Agg { .. } => return true,
            SqlExpr::Func { name, .. } if is_agg_func(name) => return true,
            _ => cur.for_each_child(|c| stack.push(c)),
        }
    }
    false
}

/// Whether `select` aggregates: it groups, or an item, `HAVING` or `ORDER BY` holds an aggregate.
#[must_use]
pub(crate) fn select_is_aggregate(select: &SelectStmt) -> bool {
    !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => contains_agg(expr),
            _ => false,
        })
        || select.distinct_on.iter().any(contains_agg)
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => contains_agg(e),
            _ => false,
        })
}

/// The select item a `GROUP BY` output-column ordinal (`GROUP BY 2`) names, 1-based over the
/// select list. `Ok(None)` when `key` is not an ordinal.
///
/// # Errors
///
/// An ordinal outside the select list, an ordinal naming an aggregate, or an ordinal reached
/// past a `*` (a grouped statement never selects `*`).
pub(crate) fn group_by_ordinal(select: &SelectStmt, key: &SqlExpr) -> Result<Option<SqlExpr>> {
    let SqlExpr::Literal(v) = key else {
        return Ok(None);
    };
    let Some(n) = v.as_i64() else {
        return Ok(None);
    };
    let out_of_range = || {
        Error::query_error(
            rizzdb_core::QueryErrorKind::InvalidColumnReference,
            format!("GROUP BY position {n} is not in select list"),
        )
    };
    let mut left = usize::try_from(n)
        .ok()
        .and_then(|n| n.checked_sub(1))
        .ok_or_else(out_of_range)?;
    for item in &select.items {
        match item {
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            _ if left > 0 => left -= 1,
            SelectItem::Column { col, .. } => return Ok(Some(SqlExpr::Column(col.clone()))),
            SelectItem::Expr { expr, .. } if !contains_agg(expr) => {
                return Ok(Some(expr.clone()));
            }
            SelectItem::Expr { .. } | SelectItem::Agg { .. } => {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::GroupingError,
                    "aggregate functions are not allowed in GROUP BY",
                ));
            }
        }
    }
    Err(out_of_range())
}

/// `GROUP BY` keys with an output-column ordinal replaced by the select item it names, and an
/// unqualified name that is not an input column replaced by the one non-aggregate `SELECT`
/// item carrying that alias.
pub(crate) fn expand_group_by_aliases(
    select: &SelectStmt,
    scope: &BindScope,
) -> Result<Vec<SqlExpr>> {
    select
        .group_by
        .iter()
        .map(|g| {
            if let Some(item) = group_by_ordinal(select, g)? {
                return Ok(item);
            }
            if let SqlExpr::Column(col) = g
                && col.table.is_none()
                && !matches!(scope.resolve_local(col), Ok(Some(_)))
            {
                let hits: Vec<&SelectItem> = select
                    .items
                    .iter()
                    .filter(|it| match it {
                        SelectItem::Column { alias: Some(a), .. }
                        | SelectItem::Expr { alias: Some(a), .. } => *a == col.column,
                        _ => false,
                    })
                    .collect();
                match hits.as_slice() {
                    [SelectItem::Column { col: c, .. }] => return Ok(SqlExpr::Column(c.clone())),
                    [SelectItem::Expr { expr, .. }] if !contains_agg(expr) => {
                        return Ok(expr.clone());
                    }
                    _ => {}
                }
            }
            if contains_agg(g) {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::GroupingError,
                    "aggregate functions are not allowed in GROUP BY",
                ));
            }
            Ok(g.clone())
        })
        .collect()
}

/// `HAVING` with each unqualified name that is not a grouped column but is the alias of exactly
/// one `SELECT` item replaced by that item. A name of an input column keeps reading the input
/// (as in PostgreSQL, which resolves `HAVING` against the input only), and so does every name
/// inside an aggregate's arguments; subqueries keep their own names.
pub(crate) fn resolve_having_aliases(
    having: &SqlExpr,
    select: &SelectStmt,
    group_by: &[SqlExpr],
    scope: Option<&BindScope>,
) -> SqlExpr {
    // recursion-bounded: parsed HAVING expression height is bounded by Limit::TreeDepth
    fn walk(e: &mut SqlExpr, select: &SelectStmt, group_by: &[SqlExpr], scope: Option<&BindScope>) {
        match e {
            SqlExpr::Agg { .. } => return,
            SqlExpr::Func { name, .. } if is_agg_func(name) => return,
            _ => {}
        }
        if let SqlExpr::Column(c) = e {
            if c.table.is_some() {
                return;
            }
            let keys: Vec<&ColRef> = group_by
                .iter()
                .filter_map(|g| match g {
                    SqlExpr::Column(gc) if gc.column == c.column => Some(gc),
                    _ => None,
                })
                .collect();
            if let Some(first) = keys.first() {
                // A grouped column by its bare name reads that key, even when the joined
                // input holds the name twice.
                if keys.iter().all(|k| k.table == first.table) {
                    *e = SqlExpr::Column((*first).clone());
                }
                return;
            }
            if scope.is_some_and(|sc| matches!(sc.resolve_local(c), Ok(Some(_)))) {
                return;
            }
            let hits: Vec<&SelectItem> = select
                .items
                .iter()
                .filter(|it| match it {
                    SelectItem::Column { alias: Some(a), .. }
                    | SelectItem::Agg { alias: Some(a), .. }
                    | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                    _ => false,
                })
                .collect();
            if let [item] = hits.as_slice() {
                *e = match item {
                    SelectItem::Column { col, .. } => SqlExpr::Column(col.clone()),
                    SelectItem::Agg { func, col, .. } => SqlExpr::Agg {
                        func: *func,
                        arg: col.clone().map(|c| Box::new(SqlExpr::Column(c))),
                        delim: None,
                        filter: None,
                        order_by: None,
                    },
                    SelectItem::Expr { expr, .. } => expr.clone(),
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => return,
                };
            }
            return;
        }
        e.for_each_child_mut(|c| walk(c, select, group_by, scope));
    }
    let mut out = having.clone();
    walk(&mut out, select, group_by, scope);
    out
}

/// One aggregate call an [`AggregatePlan`] folds.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanAgg {
    /// `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `BOOL_AND`, `BOOL_OR`, `ARRAY_AGG` (and their
    /// `DISTINCT` forms); `None` is `COUNT(*)`.
    /// Third element is an optional `FILTER (WHERE ...)` boolean predicate; fourth is optional
    /// intra-aggregate `ORDER BY` items.
    Std(
        AggFunc,
        Option<TypedExpr>,
        Option<TypedExpr>,
        Vec<crate::ir::BoundWindowOrder>,
    ),
    /// `STRING_AGG(expr, delimiter [ORDER BY ...]) [FILTER (WHERE ...)]`, optionally `DISTINCT`.
    StringAgg {
        /// Value expression.
        expr: TypedExpr,
        /// Delimiter expression.
        delim: TypedExpr,
        /// `STRING_AGG(DISTINCT ...)`.
        distinct: bool,
        /// Optional `FILTER (WHERE ...)` boolean predicate.
        filter: Option<TypedExpr>,
        /// Optional intra-aggregate `ORDER BY` items.
        order_by: Vec<crate::ir::BoundWindowOrder>,
    },
    /// `JSONB_OBJECT_AGG(key, val [ORDER BY ...]) [FILTER (WHERE ...)]` / `JSON_OBJECT_AGG(...)`.
    JsonbObjectAgg {
        /// Object key expression (non-NULL; converted to text).
        key: TypedExpr,
        /// Object value expression (any SQL type; encoded via `to_jsonb`).
        val: TypedExpr,
        /// Optional `FILTER (WHERE ...)` boolean predicate.
        filter: Option<TypedExpr>,
        /// Optional intra-aggregate `ORDER BY` items.
        order_by: Vec<crate::ir::BoundWindowOrder>,
    },
    /// `PERCENTILE_CONT(f)` / `PERCENTILE_DISC(f)` `WITHIN GROUP (ORDER BY expr [ASC|DESC])`.
    OrderedSet {
        /// `AggFunc::PercentileCont` or `AggFunc::PercentileDisc`.
        func: AggFunc,
        /// Direct fraction expression (scalar float/numeric or array of fractions).
        fraction: TypedExpr,
        /// Aggregated `ORDER BY` expression.
        order_expr: TypedExpr,
        /// Sort direction (`ASC`/`DESC`, `NULLS FIRST`/`LAST`).
        order: rizzdb_core::ast::Order,
        /// Optional `FILTER (WHERE ...)` boolean predicate.
        filter: Option<TypedExpr>,
    },
}

impl PlanAgg {
    /// Static output type.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Std(func, arg, _, _) => crate::ir::agg_output_type(
                *func,
                arg.as_ref().and_then(TypedExpr::describe_data_type),
            ),
            Self::StringAgg { .. } => DataType::Text,
            Self::JsonbObjectAgg { .. } => DataType::Json,
            Self::OrderedSet {
                func,
                fraction,
                order_expr,
                ..
            } => crate::ir::agg_expr_output_type(
                *func,
                order_expr.describe_data_type(),
                fraction.describe_data_type(),
            ),
        }
    }
}

/// A grouped `SELECT` split into what is folded per input row and what is computed per group.
///
/// `groups` and the arguments in `aggs` read the input scope. Every output expression
/// (`items`, `having`, `order_by`) reads the aggregate row `[groups..., aggs...]` through
/// depth-0 column slots; outer references and subqueries are left as bound.
#[derive(Clone, Debug, PartialEq)]
pub struct AggregatePlan {
    /// Grouping keys over the input scope.
    pub groups: Vec<TypedExpr>,
    /// Aggregate calls over the input scope, deduplicated.
    pub aggs: Vec<PlanAgg>,
    /// Output items over the aggregate row, with their output names.
    pub items: Vec<(String, TypedExpr)>,
    /// `HAVING` over the aggregate row.
    pub having: Option<TypedExpr>,
    /// `DISTINCT ON`; expressions read the aggregate row, slots name output items.
    pub distinct_on: Vec<BoundOrderTarget>,
    /// `ORDER BY`; expressions read the aggregate row, slots name output items.
    pub order_by: Vec<BoundOrderItem>,
}

impl AggregatePlan {
    /// Splits a bound aggregate `SELECT`, rejecting input columns read outside an aggregate
    /// that are not grouped.
    pub fn from_bound(bound: &BoundSelect) -> Result<Self> {
        if bound.wildcard {
            return Err(invalid("SELECT * cannot be used with aggregates"));
        }
        let mut b = PlanBuilder {
            groups: &bound.group_by,
            scope: &bound.input_scope,
            aggs: Vec::new(),
        };
        let items = bound
            .projections
            .iter()
            .map(|p| Ok((p.name.clone(), b.rewrite(&p.expr)?)))
            .collect::<Result<Vec<_>>>()?;
        let having = bound.having.as_ref().map(|h| b.rewrite(h)).transpose()?;
        let distinct_on = bound
            .distinct_on
            .iter()
            .map(|t| match t {
                BoundOrderTarget::OutputSlot(s) => Ok(BoundOrderTarget::OutputSlot(*s)),
                BoundOrderTarget::Expr(e) => Ok(BoundOrderTarget::Expr(b.rewrite(e)?)),
            })
            .collect::<Result<Vec<_>>>()?;
        let order_by = bound
            .order_by
            .iter()
            .map(|o| {
                Ok(BoundOrderItem {
                    target: match &o.target {
                        BoundOrderTarget::OutputSlot(s) => BoundOrderTarget::OutputSlot(*s),
                        BoundOrderTarget::Expr(e) => BoundOrderTarget::Expr(b.rewrite(e)?),
                    },
                    order: o.order,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let aggs = b.aggs;
        Ok(Self {
            groups: bound.group_by.clone(),
            aggs,
            items,
            having,
            distinct_on,
            order_by,
        })
    }

    /// Schema of the aggregate row `[groups..., aggs...]`.
    #[must_use]
    pub fn row_types(&self) -> Vec<DataType> {
        self.groups
            .iter()
            .map(|g| g.describe_data_type().unwrap_or(DataType::Int64))
            .chain(self.aggs.iter().map(PlanAgg::data_type))
            .collect()
    }
}

struct PlanBuilder<'a> {
    groups: &'a [TypedExpr],
    scope: &'a BindScope,
    aggs: Vec<PlanAgg>,
}

impl PlanBuilder<'_> {
    fn slot(&self, i: usize, data_type: DataType) -> TypedExpr {
        TypedExpr::Column(ColumnBinding {
            scope: self.scope.scope_id,
            slot: SlotId(i),
            depth: 0,
            data_type,
        })
    }

    fn agg_slot(&mut self, agg: PlanAgg) -> TypedExpr {
        let dt = agg.data_type();
        let pos = match self.aggs.iter().position(|a| *a == agg) {
            Some(p) => p,
            None => {
                self.aggs.push(agg);
                self.aggs.len() - 1
            }
        };
        self.slot(self.groups.len() + pos, dt)
    }

    fn rewrite(&mut self, e: &TypedExpr) -> Result<TypedExpr> {
        let mut out = e.clone();
        self.rewrite_in_place(&mut out)?;
        Ok(out)
    }

    // recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
    fn rewrite_in_place(&mut self, e: &mut TypedExpr) -> Result<()> {
        if !matches!(e, TypedExpr::Column(_))
            && let Some(i) = self.groups.iter().position(|g| g == e)
        {
            *e = self.slot(i, e.describe_data_type().unwrap_or(DataType::Int64));
            return Ok(());
        }
        match e {
            TypedExpr::Agg {
                func,
                arg,
                delim,
                filter,
                order_by,
                ..
            } => {
                let agg = if matches!(func, AggFunc::StringAgg | AggFunc::StringAggDistinct) {
                    let (Some(expr), Some(delim)) = (arg.as_deref(), delim.as_deref()) else {
                        return Err(invalid("STRING_AGG takes 2 arguments"));
                    };
                    PlanAgg::StringAgg {
                        expr: expr.clone(),
                        delim: delim.clone(),
                        distinct: matches!(func, AggFunc::StringAggDistinct),
                        filter: filter.as_deref().cloned(),
                        order_by: order_by.as_deref().cloned().unwrap_or_default(),
                    }
                } else if *func == AggFunc::JsonbObjectAgg {
                    let (Some(key), Some(val)) = (arg.as_deref(), delim.as_deref()) else {
                        return Err(invalid("JSONB_OBJECT_AGG takes 2 arguments"));
                    };
                    PlanAgg::JsonbObjectAgg {
                        key: key.clone(),
                        val: val.clone(),
                        filter: filter.as_deref().cloned(),
                        order_by: order_by.as_deref().cloned().unwrap_or_default(),
                    }
                } else if matches!(func, AggFunc::PercentileCont | AggFunc::PercentileDisc) {
                    let (Some(order_expr), Some(fraction)) = (arg.as_deref(), delim.as_deref())
                    else {
                        return Err(invalid(format!(
                            "{} requires a fraction and WITHIN GROUP (ORDER BY ...)",
                            func.name()
                        )));
                    };
                    let order = order_by
                        .as_deref()
                        .and_then(|v| v.first())
                        .map_or(rizzdb_core::ast::Order::Asc, |o| o.order);
                    PlanAgg::OrderedSet {
                        func: *func,
                        fraction: fraction.clone(),
                        order_expr: order_expr.clone(),
                        order,
                        filter: filter.as_deref().cloned(),
                    }
                } else {
                    PlanAgg::Std(
                        *func,
                        arg.as_deref().cloned(),
                        filter.as_deref().cloned(),
                        order_by.as_deref().cloned().unwrap_or_default(),
                    )
                };
                *e = self.agg_slot(agg);
            }
            TypedExpr::Func { name, args, .. } if is_agg_func(name) => {
                let [expr, delim] = args.as_slice() else {
                    return Err(invalid(format!("{name} takes 2 arguments")));
                };
                let agg = PlanAgg::StringAgg {
                    expr: expr.clone(),
                    delim: delim.clone(),
                    distinct: name == "STRING_AGG_DISTINCT",
                    filter: None,
                    order_by: Vec::new(),
                };
                *e = self.agg_slot(agg);
            }
            TypedExpr::Column(b) if b.depth == 0 => {
                let pos = self.groups.iter().position(
                    |g| matches!(g, TypedExpr::Column(gb) if gb.depth == 0 && gb.slot == b.slot),
                );
                match pos {
                    Some(i) => *e = self.slot(i, b.data_type),
                    None => {
                        let name = self
                            .scope
                            .col_ref_for_slot(b.slot)
                            .map_or_else(|| format!("#{}", b.slot.0), |c: ColRef| c.column);
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::GroupingError,
                            format!("column {name:?} must appear in GROUP BY"),
                        ));
                    }
                }
            }
            TypedExpr::Exists { subquery, .. }
            | TypedExpr::InSubquery { subquery, .. }
            | TypedExpr::RowInSubquery { subquery, .. }
            | TypedExpr::ScalarSubquery { subquery, .. }
            | TypedExpr::ArraySubquery { subquery, .. } => {
                // A subquery reads one row of its group: only grouped columns of it.
                for b in subquery.outer_refs.iter().filter(|b| b.depth == 1) {
                    if !self.groups.iter().any(|g| {
                        matches!(g, TypedExpr::Column(gb) if gb.depth == 0 && gb.slot == b.slot)
                    }) {
                        let name = self
                            .scope
                            .col_ref_for_slot(b.slot)
                            .map_or_else(|| format!("#{}", b.slot.0), |c: ColRef| c.column);
                        return Err(invalid(format!(
                            "subquery uses ungrouped column {name:?} from outer query; it must \
                             appear in GROUP BY"
                        )));
                    }
                }
                match e {
                    TypedExpr::InSubquery { expr, .. } => self.rewrite_in_place(expr)?,
                    TypedExpr::RowInSubquery { exprs, .. } => {
                        for ex in exprs {
                            self.rewrite_in_place(ex)?;
                        }
                    }
                    _ => {}
                }
            }
            _ => {
                let mut res = Ok(());
                e.for_each_child_mut(|c| {
                    if res.is_ok() {
                        res = self.rewrite_in_place(c);
                    }
                });
                res?;
            }
        }
        Ok(())
    }
}
