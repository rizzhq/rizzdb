//! Lowering of a bound, coerced single-table [`BoundSelect`] into a typed [`LogicalPlan`]
//! (`ADR-0073`): the plain planner reads the one binder's output instead of binding the
//! statement again.
//!
//! The plan's operators take columns and literals only ([`BoundExpr`]): a statement holding
//! arithmetic, functions, `CASE`, casts of columns or subqueries runs on the expression
//! operators, and lowering it fails with the error the plain planner always gave.

use rizzdb_core::ast::{AggFunc, BoundAgg, BoundExpr, CmpOp, InList, Order};
use rizzdb_core::types::TypeKind;
use rizzdb_core::{ColumnId, DataType, Error, Result, TableDef, Value};

use crate::grouping::{AggregatePlan, PlanAgg};
use crate::ir::{BindMode, BoundFrom, BoundOrderTarget, BoundSelect, TypedExpr};
use crate::logical::{LogicalPlan, Schema};
use crate::parser::SelectStmt;
use crate::{CatalogLookup, bind_and_coerce_select};

const NOT_PLAIN: &str =
    "arithmetic, CASE, scalar functions, CAST, and subqueries are not supported in this clause";

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

fn col_id_from_usize(pos: usize) -> Result<ColumnId> {
    crate::Limit::Columns.check(pos + 1, || "query".into())?;
    u16::try_from(pos)
        .map(ColumnId::new)
        .map_err(|_| invalid("query exceeds maximum column limit"))
}

fn is_boolean(e: &BoundExpr) -> bool {
    e.data_type().is_none_or(|t| t.kind() == TypeKind::Bool)
}

/// Binds `select` against `catalog`, coerces it, and lowers it to an unoptimized
/// [`LogicalPlan`].
///
/// # Errors
///
/// Binding errors, and `InvalidQuery` when the statement is not plain ([`lower_select`]).
pub fn plan_select(catalog: &impl CatalogLookup, select: &SelectStmt) -> Result<LogicalPlan> {
    lower_select(bind_and_coerce_select(
        catalog,
        select,
        BindMode::Strict,
        &mut [],
    )?)
}

/// Lowers a bound, coerced single-table `SELECT` (no joins) to an unoptimized
/// [`LogicalPlan`]. `WITH` and `UNION` parts are not lowered: their callers run them.
///
/// # Errors
///
/// `InvalidQuery` when the statement has no base table, joins, or an expression the plan's
/// operators cannot evaluate, or when operand types do not compare.
pub fn lower_select(bound: BoundSelect) -> Result<LogicalPlan> {
    let Some(from) = &bound.from else {
        return Err(invalid("FROM clause is required for logical planning"));
    };
    if !bound.joins.is_empty() {
        return Err(invalid(
            "joins plan on the bound join tree, not the logical plan",
        ));
    }
    let BoundFrom::Table { table_id, def, .. } = from else {
        return Err(invalid("only a base table lowers to the logical plan"));
    };
    let def = def.clone();
    let input = InputCols { def: &def };
    let mut plan = LogicalPlan::TableScan {
        table: *table_id,
        def: def.clone(),
        projection: None,
        filters: Vec::new(),
        force: None,
    };
    if let Some(filter) = &bound.filter {
        let predicate = lower_expr(filter, &|slot, dt| input.column(slot, dt))?;
        if !is_boolean(&predicate) {
            return Err(invalid("the WHERE filter is not boolean"));
        }
        plan = LogicalPlan::Filter {
            predicate,
            input: Box::new(plan),
        };
    }
    let is_agg = !bound.group_by.is_empty()
        || bound.having.is_some()
        || bound.projections.iter().any(|p| contains_agg(&p.expr))
        || bound.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => contains_agg(e),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    if is_agg {
        lower_aggregate(&bound, &input, plan)
    } else {
        lower_plain(bound, &input, plan)
    }
}

/// Lowers a predicate over a base table's input slots (its live columns in order), for a
/// scan filter.
///
/// # Errors
///
/// `InvalidQuery` when the predicate is not boolean or not plain ([`lower_select`]).
pub fn lower_table_predicate(expr: &TypedExpr, def: &TableDef) -> Result<BoundExpr> {
    let input = InputCols { def };
    let predicate = lower_expr(expr, &|slot, dt| input.column(slot, dt))?;
    if is_boolean(&predicate) {
        Ok(predicate)
    } else {
        Err(invalid("the WHERE filter is not boolean"))
    }
}

/// The plain aggregation an [`AggregatePlan`] folds: the base table, the `WHERE` filter, and an
/// `Aggregate` whose rows are the plan's aggregate rows `[groups..., aggs...]` (one `COUNT(*)`
/// when the plan folds nothing, so a group still yields its row). `Ok(None)` when the input is
/// not one base table or a key or an aggregate argument is not a column.
///
/// # Errors
///
/// `InvalidQuery` when the filter does not lower ([`lower_select`]).
pub fn lower_aggregate_input(
    bound: &BoundSelect,
    plan: &AggregatePlan,
) -> Result<Option<LogicalPlan>> {
    let (Some(BoundFrom::Table { table_id, def, .. }), true) =
        (&bound.from, bound.joins.is_empty())
    else {
        return Ok(None);
    };
    let input = InputCols { def };
    let mut group_by = Vec::with_capacity(plan.groups.len());
    let mut schema: Schema = Vec::with_capacity(plan.groups.len() + plan.aggs.len());
    for g in &plan.groups {
        let Some((slot, dt)) = local_slot(g) else {
            return Ok(None);
        };
        if dt == DataType::Json {
            return Err(invalid("GROUP BY on Json"));
        }
        let id = input.id(slot)?;
        group_by.push(id);
        schema.push((input.name(id).to_owned(), dt));
    }
    let mut aggs = Vec::with_capacity(plan.aggs.len().max(1));
    for a in &plan.aggs {
        let PlanAgg::Std(func, arg) = a else {
            return Ok(None);
        };
        if arg.as_ref().is_some_and(|e| local_slot(e).is_none()) {
            return Ok(None);
        }
        let (agg, name, out_type) = lower_agg(*func, arg.as_ref(), &input)?;
        aggs.push(agg);
        schema.push((name, out_type));
    }
    if group_by.is_empty() && aggs.is_empty() {
        let (agg, name, out_type) = lower_agg(AggFunc::Count, None, &input)?;
        aggs.push(agg);
        schema.push((name, out_type));
    }
    let mut node = LogicalPlan::TableScan {
        table: *table_id,
        def: def.clone(),
        projection: None,
        filters: Vec::new(),
        force: None,
    };
    if let Some(filter) = &bound.filter {
        let predicate = lower_expr(filter, &|slot, dt| input.column(slot, dt))?;
        if !is_boolean(&predicate) {
            return Err(invalid("the WHERE filter is not boolean"));
        }
        node = LogicalPlan::Filter {
            predicate,
            input: Box::new(node),
        };
    }
    Ok(Some(LogicalPlan::Aggregate {
        group_by,
        aggs,
        schema,
        input: Box::new(node),
    }))
}

/// The input slots of a base table: its live columns in order.
struct InputCols<'a> {
    def: &'a TableDef,
}

impl InputCols<'_> {
    fn id(&self, slot: usize) -> Result<ColumnId> {
        self.def
            .live_columns()
            .nth(slot)
            .map(|(id, _)| id)
            .ok_or_else(|| invalid(format!("column slot {slot} is not an input column")))
    }

    fn column(&self, slot: usize, dt: DataType) -> Result<BoundExpr> {
        Ok(BoundExpr::Column(self.id(slot)?, dt))
    }

    fn name(&self, id: ColumnId) -> &str {
        &self.def.columns[id.index()].name
    }
}

fn contains_agg(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Agg { .. } => true,
        TypedExpr::Func { name, .. } if crate::grouping::is_agg_func(name) => true,
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => false,
        _ => {
            let mut hit = false;
            e.for_each_child(|c| hit |= contains_agg(c));
            hit
        }
    }
}

/// The depth-0 slot a bare column expression reads.
fn local_slot(e: &TypedExpr) -> Option<(usize, DataType)> {
    match e {
        TypedExpr::Column(b) if b.depth == 0 => Some((b.slot.0, b.data_type)),
        _ => None,
    }
}

/// Lowers `expr` with `column` resolving each depth-0 slot, under the plain planner's typing
/// (operands of one type kind; Json compares by `=`/`<>` only; `LIKE` reads Text).
fn lower_expr(
    expr: &TypedExpr,
    column: &dyn Fn(usize, DataType) -> Result<BoundExpr>,
) -> Result<BoundExpr> {
    let boolean = |b: &BoundExpr, what: &str| {
        if is_boolean(b) {
            Ok(())
        } else {
            Err(invalid(format!("{what} needs boolean operands")))
        }
    };
    Ok(match expr {
        TypedExpr::Column(b) if b.depth == 0 => column(b.slot.0, b.data_type)?,
        TypedExpr::Literal(v, _) => BoundExpr::Literal(v.clone()),
        TypedExpr::Param { index, .. } => {
            return Err(invalid(format!(
                "unbound parameter ${index}; execute via PreparedSql with params"
            )));
        }
        TypedExpr::Cmp { op, lhs, rhs } => {
            let mut a = lower_expr(lhs, column)?;
            let mut b = lower_expr(rhs, column)?;
            coerce_cmp_literal(&mut a, &b);
            coerce_cmp_literal(&mut b, &a);
            match (a.data_type(), b.data_type()) {
                (Some(x), Some(y)) if x.kind() != y.kind() => {
                    return Err(invalid(format!("comparison of {x:?} with {y:?}")));
                }
                (Some(DataType::Json), _) | (_, Some(DataType::Json))
                    if !matches!(op, CmpOp::Eq | CmpOp::Ne) =>
                {
                    return Err(invalid("Json supports only = and <>"));
                }
                _ => {}
            }
            BoundExpr::Cmp(*op, Box::new(a), Box::new(b))
        }
        TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
            let x = lower_expr(a, column)?;
            let y = lower_expr(b, column)?;
            boolean(&x, "AND/OR")?;
            boolean(&y, "AND/OR")?;
            if matches!(expr, TypedExpr::And(..)) {
                BoundExpr::And(Box::new(x), Box::new(y))
            } else {
                BoundExpr::Or(Box::new(x), Box::new(y))
            }
        }
        TypedExpr::Not(a) => {
            let x = lower_expr(a, column)?;
            boolean(&x, "NOT")?;
            BoundExpr::Not(Box::new(x))
        }
        TypedExpr::IsNull(a) => BoundExpr::IsNull(Box::new(lower_expr(a, column)?)),
        TypedExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let e = lower_expr(expr, column)?;
            let p = lower_expr(pattern, column)?;
            for (side, operand) in [("LIKE subject", &e), ("LIKE pattern", &p)] {
                if let Some(dt) = operand.data_type()
                    && dt != DataType::Text
                {
                    return Err(invalid(format!("{side} requires Text, found {dt:?}")));
                }
            }
            BoundExpr::Like {
                expr: Box::new(e),
                pattern: Box::new(p),
                negated: *negated,
            }
        }
        TypedExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let BoundExpr::Column(col_id, col_dt) = lower_expr(expr, column)? else {
                return Err(invalid(
                    "non-column IN subquery expressions require the expression evaluator",
                ));
            };
            if values.is_empty() {
                return Ok(BoundExpr::Literal(Value::Bool(*negated)));
            }
            if let Some(set_dt) = values.data_type()
                && col_dt.kind() != set_dt.kind()
            {
                return Err(invalid(format!("comparison of {col_dt:?} with {set_dt:?}")));
            }
            let mut list = Vec::with_capacity(values.values().len() + 1);
            for v in values.values() {
                if col_dt.admits(v) {
                    list.push(v.clone());
                } else if let Ok(coerced) = v.clone().coerce_to_type(col_dt) {
                    list.push(coerced);
                }
            }
            if values.has_null() {
                list.push(Value::Null);
            }
            let il = BoundExpr::InList(std::sync::Arc::new(InList::new(col_id, col_dt, list)));
            if *negated {
                BoundExpr::Not(Box::new(il))
            } else {
                il
            }
        }
        TypedExpr::Cast { expr, target } => {
            let TypedExpr::Literal(v, _) = expr.as_ref() else {
                return Err(invalid(NOT_PLAIN));
            };
            let mut ctx = rizzdb_core::CastContext::unbounded();
            BoundExpr::Literal(rizzdb_core::CastRegistry::cast(
                v.clone(),
                target,
                &mut ctx,
            )?)
        }
        TypedExpr::Agg { .. } => {
            return Err(invalid("aggregate functions are not allowed in WHERE/ON"));
        }
        TypedExpr::Column(_)
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Neg { .. }
        | TypedExpr::BinOp { .. }
        | TypedExpr::Case { .. }
        | TypedExpr::Func { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => return Err(invalid(NOT_PLAIN)),
    })
}

/// A non-NULL literal `lit` compared with a column of another type becomes that type when it
/// converts without loss, so index and zone-map reads apply.
fn coerce_cmp_literal(lit: &mut BoundExpr, other: &BoundExpr) {
    if let (BoundExpr::Literal(v), BoundExpr::Column(_, dt)) = (&*lit, other)
        && *v != Value::Null
        && !dt.admits(v)
        && let Some(coerced) = v.try_coerce_cmp_literal(*dt)
    {
        *lit = BoundExpr::Literal(coerced);
    }
}

fn check_orderable(dt: DataType) -> Result<()> {
    if dt.is_orderable() {
        Ok(())
    } else {
        Err(invalid("ORDER BY on Json"))
    }
}

fn with_limit(plan: LogicalPlan, bound: &BoundSelect) -> LogicalPlan {
    limited(plan, bound.limit, bound.offset, bound.distinct)
}

/// `LIMIT` fetches the rows `OFFSET` skips too; `DISTINCT` limits after deduplicating.
fn limited(
    plan: LogicalPlan,
    limit: Option<usize>,
    offset: Option<usize>,
    distinct: bool,
) -> LogicalPlan {
    match limit {
        Some(count) if !distinct => LogicalPlan::Limit {
            count: count.saturating_add(offset.unwrap_or(0)),
            input: Box::new(plan),
        },
        _ => plan,
    }
}

fn lower_plain(
    bound: BoundSelect,
    input: &InputCols<'_>,
    mut plan: LogicalPlan,
) -> Result<LogicalPlan> {
    let BoundSelect {
        projections,
        order_by,
        limit,
        offset,
        distinct,
        ..
    } = bound;
    let out_len = projections.len();
    let mut cols = Vec::with_capacity(out_len);
    let mut schema: Schema = Vec::with_capacity(out_len);
    for p in projections {
        let Some((slot, dt)) = local_slot(&p.expr) else {
            return Err(invalid(
                "expression projection items are evaluated outside the plain planner",
            ));
        };
        crate::Limit::Columns.check(cols.len() + 1, || "SELECT projection".into())?;
        cols.push(input.id(slot)?);
        schema.push((p.name, dt));
    }
    let mut keys: Vec<(usize, Order)> = Vec::with_capacity(order_by.len());
    let mut pre_sort_schema = None::<Schema>;
    for item in &order_by {
        let (pos, dt) = match &item.target {
            BoundOrderTarget::OutputSlot(s) => (s.0, schema[s.0].1),
            BoundOrderTarget::Expr(e) => {
                let Some((slot, dt)) = local_slot(e) else {
                    return Err(invalid(
                        "ORDER BY expression is evaluated outside the plain planner",
                    ));
                };
                let id = input.id(slot)?;
                let pos = match cols.iter().position(|&c| c == id) {
                    Some(pos) => pos,
                    None => {
                        cols.push(id);
                        pre_sort_schema
                            .get_or_insert_with(|| schema.clone())
                            .push((input.name(id).to_owned(), dt));
                        cols.len() - 1
                    }
                };
                (pos, dt)
            }
        };
        check_orderable(dt)?;
        keys.push((pos, item.order));
    }
    let extra = cols.len() > out_len;
    if distinct && extra {
        return Err(invalid(
            "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
        ));
    }
    let (project_schema, final_schema) = match pre_sort_schema {
        Some(pre) => (pre, Some(schema)),
        None => (schema, None),
    };
    plan = LogicalPlan::Project {
        columns: cols,
        schema: project_schema,
        input: Box::new(plan),
    };
    if !keys.is_empty() {
        plan = LogicalPlan::Sort {
            keys,
            input: Box::new(plan),
        };
    }
    plan = limited(plan, limit, offset, distinct);
    if let Some(schema) = final_schema {
        plan = LogicalPlan::Project {
            columns: (0..out_len)
                .map(col_id_from_usize)
                .collect::<Result<Vec<_>>>()?,
            schema,
            input: Box::new(plan),
        };
    }
    Ok(plan)
}

fn lower_aggregate(
    bound: &BoundSelect,
    input: &InputCols<'_>,
    mut plan: LogicalPlan,
) -> Result<LogicalPlan> {
    let agg_plan = AggregatePlan::from_bound(bound)?;
    let mut group_by = Vec::with_capacity(agg_plan.groups.len());
    let mut agg_schema: Schema = Vec::with_capacity(agg_plan.groups.len() + agg_plan.aggs.len());
    for g in &agg_plan.groups {
        let Some((slot, dt)) = local_slot(g) else {
            return Err(invalid(
                "expression GROUP BY must run via expression evaluator",
            ));
        };
        if dt == DataType::Json {
            return Err(invalid("GROUP BY on Json"));
        }
        let id = input.id(slot)?;
        group_by.push(id);
        agg_schema.push((input.name(id).to_owned(), dt));
    }
    let mut aggs = Vec::with_capacity(agg_plan.aggs.len());
    for a in &agg_plan.aggs {
        let PlanAgg::Std(func, arg) = a else {
            return Err(invalid(
                "expression projection items are evaluated outside the plain planner",
            ));
        };
        let (agg, name, out_type) = lower_agg(*func, arg.as_ref(), input)?;
        aggs.push(agg);
        agg_schema.push((name, out_type));
    }
    let agg_row = |slot: usize, dt: DataType| Ok(BoundExpr::Column(col_id_from_usize(slot)?, dt));
    let mut proj_positions = Vec::with_capacity(agg_plan.items.len());
    let mut proj_schema: Schema = Vec::with_capacity(agg_plan.items.len());
    for (name, e) in &agg_plan.items {
        let Some((slot, _)) = local_slot(e) else {
            return Err(invalid(
                "expression projection items are evaluated outside the plain planner",
            ));
        };
        proj_positions.push(slot);
        proj_schema.push((name.clone(), agg_schema[slot].1));
    }
    let having = match &agg_plan.having {
        Some(h) => {
            let pred = lower_expr(h, &agg_row)?;
            if !is_boolean(&pred) {
                return Err(invalid("the HAVING predicate is not boolean"));
            }
            Some(pred)
        }
        None => None,
    };
    // `(aggregate row position, output position, direction)`.
    let mut order_keys: Vec<(usize, Option<usize>, Order)> =
        Vec::with_capacity(agg_plan.order_by.len());
    for item in &agg_plan.order_by {
        let (row_pos, out_pos) = match &item.target {
            BoundOrderTarget::OutputSlot(s) => (proj_positions[s.0], Some(s.0)),
            BoundOrderTarget::Expr(e) => {
                let Some((slot, _)) = local_slot(e) else {
                    return Err(invalid(
                        "ORDER BY expression is evaluated outside the plain planner",
                    ));
                };
                (slot, proj_positions.iter().position(|&p| p == slot))
            }
        };
        check_orderable(agg_schema[row_pos].1)?;
        order_keys.push((row_pos, out_pos, item.order));
    }
    let unprojected_order = order_keys.iter().any(|(_, out, _)| out.is_none());
    if bound.distinct && unprojected_order {
        return Err(invalid(
            "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
        ));
    }
    let identity = !unprojected_order
        && proj_positions.len() == agg_schema.len()
        && proj_positions.iter().enumerate().all(|(i, &p)| i == p);
    plan = LogicalPlan::Aggregate {
        group_by,
        aggs,
        // An identity projection names the aggregate's own columns.
        schema: if identity {
            proj_schema.clone()
        } else {
            agg_schema
        },
        input: Box::new(plan),
    };
    if let Some(predicate) = having {
        plan = LogicalPlan::Filter {
            predicate,
            input: Box::new(plan),
        };
    }
    let project = |plan: LogicalPlan, positions: Vec<usize>, schema: Schema| -> Result<_> {
        Ok(LogicalPlan::Project {
            columns: positions
                .into_iter()
                .map(col_id_from_usize)
                .collect::<Result<Vec<_>>>()?,
            schema,
            input: Box::new(plan),
        })
    };
    if unprojected_order {
        // Sort on the aggregate row, then project the output.
        plan = LogicalPlan::Sort {
            keys: order_keys.into_iter().map(|(p, _, o)| (p, o)).collect(),
            input: Box::new(plan),
        };
        plan = with_limit(plan, bound);
        return project(plan, proj_positions, proj_schema);
    }
    if !identity {
        plan = project(plan, proj_positions, proj_schema)?;
    }
    if !order_keys.is_empty() {
        plan = LogicalPlan::Sort {
            keys: order_keys
                .into_iter()
                .map(|(_, out, o)| (out.unwrap_or_default(), o))
                .collect(),
            input: Box::new(plan),
        };
    }
    Ok(with_limit(plan, bound))
}

fn lower_agg(
    func: AggFunc,
    arg: Option<&TypedExpr>,
    input: &InputCols<'_>,
) -> Result<(BoundAgg, String, DataType)> {
    let Some(arg) = arg else {
        if func != AggFunc::Count {
            return Err(invalid("only COUNT takes *"));
        }
        let agg = BoundAgg {
            func: AggFunc::Count,
            column: None,
            input: DataType::Int64,
        };
        return Ok((agg, "count(*)".to_owned(), DataType::Int64));
    };
    let Some((slot, dt)) = local_slot(arg) else {
        return Err(invalid(
            "aggregate expression in HAVING must run via expression evaluator",
        ));
    };
    let Some(out_type) = func.output_type(dt) else {
        return Err(invalid(format!("{}({dt:?})", func.name())));
    };
    let id = input.id(slot)?;
    let agg = BoundAgg {
        func,
        column: Some(id),
        input: dt,
    };
    Ok((agg, func.output_name(Some(input.name(id))), out_type))
}
