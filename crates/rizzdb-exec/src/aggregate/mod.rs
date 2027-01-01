//! Grouped and ungrouped aggregation (ADR-0079): the input rows (keys and arguments, computed
//! by a plan of the `FROM` and `WHERE` alone) folded into one row per group,
//! `[groups..., aggs...]`, which the select list, `HAVING`, sort and limit then read.

use rizzdb_core::FoldMap;
use rizzdb_core::profile::{self, Counter, Phase};

use rizzdb_core::ast::{BoundAgg, BoundQuery};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{
    Batch, Column, ColumnId, DataType, Error, Result, ResultBatch, RowId, SqlSetKey, TableId, Value,
};
use rizzdb_sql::grouping::is_agg_func;
use rizzdb_sql::{AggregatePlan, BoundProjection, BoundSelect, ExprType, PlanAgg, TypedExpr};

use crate::agg::{AggState, SoftCharge};
use crate::aggregator::Aggregator;
use crate::expr::Env;
use crate::kernels::Layout;
use crate::meter::Meter;
use crate::select::{self, OUT_BATCH_ROWS, SelectPlan, walk};
use crate::storage::Storage;

mod spill;
use self::spill::{
    FinishedGroupsIter, SortedAggIter, SpilledAggregateIter, max_group_finish_extra,
};

/// Bytes counted per group besides its key and states.
const GROUP_BYTES: usize = 96;

/// The input positions of one aggregate's argument, `STRING_AGG` delimiter, `FILTER` predicate,
/// and intra-aggregate `ORDER BY` expressions.
#[derive(Clone, Debug)]
struct AggArgs {
    arg: Option<usize>,
    delim: Option<usize>,
    filter: Option<usize>,
    order: Vec<usize>,
}

/// The aggregation a plan's rows come from.
#[derive(Clone, Debug)]
pub(crate) struct Aggregate {
    /// The input rows: the group keys, then the arguments.
    input: SelectPlan,
    groups: usize,
    aggs: Vec<PlanAgg>,
    /// The input positions for each aggregate.
    args: Vec<AggArgs>,
    /// Types of the aggregate row.
    types: Vec<DataType>,
    /// The column kernels' form of the aggregation, when every aggregate is one they fold.
    kernel: Option<BoundQuery>,
    /// The input positions as the kernels name them.
    positions: Vec<ColumnId>,
    /// Optional functional-dependency pre-aggregation pushdown over a `fact JOIN dim` on `dim.pk`.
    pre_agg_join: Option<Box<crate::pre_agg_join::PreAggJoin>>,
}

/// Whether `s` aggregates: grouping, `HAVING`, or an aggregate call in its select list or
/// `ORDER BY`.
pub(crate) fn aggregates(s: &BoundSelect) -> bool {
    let mut found = !s.group_by.is_empty() || s.having.is_some();
    let order = s.order_by.iter().filter_map(|o| match &o.target {
        rizzdb_sql::BoundOrderTarget::Expr(e) => Some(e),
        rizzdb_sql::BoundOrderTarget::OutputSlot(_) => None,
    });
    for e in s.projections.iter().map(|p| &p.expr).chain(order) {
        walk(e, |n| {
            found |= match n {
                TypedExpr::Agg { .. } => true,
                TypedExpr::Func { name, .. } => is_agg_func(name),
                _ => false,
            };
        });
    }
    found
}

/// Plans an [`Aggregate`] directly from an already-decomposed `groups` and `aggs` over `s`.
pub(crate) fn plan_from_parts(
    s: &BoundSelect,
    groups: Vec<TypedExpr>,
    aggs: Vec<PlanAgg>,
) -> Option<Aggregate> {
    plan_from_parts_with_widened(s, groups, aggs, &[])
}

/// Like [`plan_from_parts`], with per-aggregate `widen_sums` target types requesting that
/// integer or narrow-decimal `SUM` finalize to `Decimal(38, s)` without per-row casting or
/// premature narrow overflow checks (used by `PreAggJoin` Stage-1 pushdown).
pub(crate) fn plan_from_parts_with_widened(
    s: &BoundSelect,
    groups: Vec<TypedExpr>,
    aggs: Vec<PlanAgg>,
    widen_sums: &[Option<DataType>],
) -> Option<Aggregate> {
    let mut inputs = groups.clone();
    let mut args = Vec::with_capacity(aggs.len());
    let push = |e: &TypedExpr, inputs: &mut Vec<TypedExpr>| {
        inputs.push(e.clone());
        inputs.len() - 1
    };
    for a in &aggs {
        args.push(match a {
            PlanAgg::Std(_, arg, flt, order_by) => {
                let arg_pos = arg.as_ref().map(|e| push(e, &mut inputs));
                let flt_pos = flt.as_ref().map(|f| push(f, &mut inputs));
                let order: Vec<usize> = order_by
                    .iter()
                    .map(|o| push(&o.expr, &mut inputs))
                    .collect();
                AggArgs {
                    arg: arg_pos,
                    delim: None,
                    filter: flt_pos,
                    order,
                }
            }
            PlanAgg::StringAgg {
                expr,
                delim,
                filter,
                order_by,
                ..
            } => {
                let arg_pos = Some(push(expr, &mut inputs));
                let delim_pos = Some(push(delim, &mut inputs));
                let flt_pos = filter.as_ref().map(|f| push(f, &mut inputs));
                let order: Vec<usize> = order_by
                    .iter()
                    .map(|o| push(&o.expr, &mut inputs))
                    .collect();
                AggArgs {
                    arg: arg_pos,
                    delim: delim_pos,
                    filter: flt_pos,
                    order,
                }
            }
            PlanAgg::JsonbObjectAgg {
                key,
                val,
                filter,
                order_by,
            } => {
                let arg_pos = Some(push(key, &mut inputs));
                let delim_pos = Some(push(val, &mut inputs));
                let flt_pos = filter.as_ref().map(|f| push(f, &mut inputs));
                let order: Vec<usize> = order_by
                    .iter()
                    .map(|o| push(&o.expr, &mut inputs))
                    .collect();
                AggArgs {
                    arg: arg_pos,
                    delim: delim_pos,
                    filter: flt_pos,
                    order,
                }
            }
            PlanAgg::OrderedSet {
                fraction,
                order_expr,
                filter,
                ..
            } => {
                let arg_pos = Some(push(order_expr, &mut inputs));
                let delim_pos = Some(push(fraction, &mut inputs));
                let flt_pos = filter.as_ref().map(|f| push(f, &mut inputs));
                AggArgs {
                    arg: arg_pos,
                    delim: delim_pos,
                    filter: flt_pos,
                    order: Vec::new(),
                }
            }
        });
    }
    // A plan reads at least one output: `COUNT(*)` alone reads a typed constant so the
    // vectorized compiler compiles it as `Const` rather than `Fallback`.
    if inputs.is_empty() {
        inputs.push(TypedExpr::Literal(
            Value::Int64(0),
            ExprType::Known(DataType::Int64),
        ));
    }
    let mut inner = s.clone();
    inner.group_by.clear();
    inner.having = None;
    inner.order_by.clear();
    inner.distinct = false;
    inner.distinct_on.clear();
    inner.wildcard = false;
    (
        inner.limit,
        inner.offset,
        inner.limit_expr,
        inner.offset_expr,
        inner.fetch_with_ties,
    ) = (None, None, None, None, false);
    inner.projections = inputs
        .iter()
        .enumerate()
        .map(|(i, e)| BoundProjection {
            name: format!("#{i}"),
            expr: e.clone(),
            data_type: e.describe_data_type().unwrap_or(DataType::Int64),
        })
        .collect();
    let columns: Vec<(String, DataType)> = inner
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let input = select::plan_rows(&inner, &columns)?;
    let types: Vec<DataType> = groups
        .iter()
        .map(|g| g.describe_data_type().unwrap_or(DataType::Int64))
        .chain(aggs.iter().enumerate().map(|(i, a)| {
            widen_sums
                .get(i)
                .copied()
                .flatten()
                .unwrap_or_else(|| a.data_type())
        }))
        .collect();
    let kernel = kernel_query(&columns, groups.len(), &aggs, &args, &types);
    Some(Aggregate {
        input,
        groups: groups.len(),
        aggs,
        args,
        types,
        kernel,
        positions: (0..columns.len())
            .map_while(|i| u16::try_from(i).ok().map(ColumnId::new))
            .collect(),
        pre_agg_join: None,
    })
}

/// The aggregation of `s` and the plan's view of it: the select list and `ORDER BY`
/// expressions and the `HAVING` predicate over the aggregate row.
pub(crate) fn plan(s: &BoundSelect) -> Option<(Aggregate, Vec<TypedExpr>, Option<TypedExpr>)> {
    let ap = AggregatePlan::from_bound(s).ok()?;
    let mut aggregate = plan_from_parts(s, ap.groups.clone(), ap.aggs.clone())?;
    if let Some(paj) = crate::pre_agg_join::PreAggJoin::plan(s, &ap, &aggregate.types) {
        aggregate.pre_agg_join = Some(Box::new(paj));
    }
    let mut outputs: Vec<TypedExpr> = ap.items.into_iter().map(|(_, e)| e).collect();
    for o in &ap.order_by {
        if let rizzdb_sql::BoundOrderTarget::Expr(e) = &o.target {
            outputs.push(e.clone());
        }
    }
    Some((aggregate, outputs, ap.having))
}

/// The aggregation as the column kernels take it: keys and arguments at their input
/// positions, `None` for `STRING_AGG`/`ARRAY_AGG`/`BOOL_AND`/`BOOL_OR`, a filtered or ordered
/// aggregate, a `Json` key, or a result type the kernels name differently.
fn kernel_query(
    inputs: &[(String, DataType)],
    groups: usize,
    aggs: &[PlanAgg],
    args: &[AggArgs],
    types: &[DataType],
) -> Option<BoundQuery> {
    use rizzdb_core::ast::AggFunc;
    let col = |i: usize| u16::try_from(i).ok().map(ColumnId::new);
    if inputs[..groups].iter().any(|(_, t)| *t == DataType::Json) {
        return None;
    }
    let mut bound = Vec::with_capacity(aggs.len());
    for ((a, arg_pos), ty) in aggs.iter().zip(args).zip(&types[groups..]) {
        if arg_pos.filter.is_some() || !arg_pos.order.is_empty() {
            return None;
        }
        let PlanAgg::Std(func, _, None, order_by) = a else {
            return None;
        };
        if !order_by.is_empty()
            || !matches!(
                func,
                AggFunc::Count
                    | AggFunc::CountDistinct
                    | AggFunc::Sum
                    | AggFunc::SumDistinct
                    | AggFunc::Avg
                    | AggFunc::AvgDistinct
                    | AggFunc::Min
                    | AggFunc::Max
            )
        {
            return None;
        }
        let agg = match arg_pos.arg {
            None => BoundAgg {
                func: *func,
                column: None,
                input: DataType::Int64,
            },
            Some(i) => {
                let input = inputs[i].1;
                if input == DataType::Interval
                    && matches!(
                        func,
                        AggFunc::Sum | AggFunc::SumDistinct | AggFunc::Avg | AggFunc::AvgDistinct
                    )
                {
                    return None;
                }
                let widened_sum =
                    *func == AggFunc::Sum && input.pre_agg_widened_sum_type() == Some(*ty);
                if !widened_sum && func.output_type(input) != Some(*ty) {
                    return None;
                }
                BoundAgg {
                    func: *func,
                    column: Some(col(i)?),
                    input,
                }
            }
        };
        bound.push(agg);
    }
    let output = inputs[..groups]
        .iter()
        .cloned()
        .chain(
            types[groups..]
                .iter()
                .enumerate()
                .map(|(i, t)| (format!("#a{i}"), *t)),
        )
        .collect();
    Some(BoundQuery {
        filter: None,
        select: Vec::new(),
        group_by: (0..groups).map(col).collect::<Option<_>>()?,
        aggs: bound,
        order_by: Vec::new(),
        limit: None,
        output,
    })
}

impl Aggregate {
    /// Column types of the aggregate output row `[groups..., aggs...]`.
    pub(crate) fn types(&self) -> &[DataType] {
        &self.types
    }

    /// Pushes the `EXPLAIN` lines of the aggregation to `out` (docs/internals/query-execution.md).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let input: Vec<String> = (0..self.input.output_count())
            .map(|i| self.input.output_text(i))
            .collect();
        let groups = &input[..self.groups];
        let aggs: Vec<String> = self
            .aggs
            .iter()
            .zip(&self.args)
            .map(|(a, ap)| {
                let arg = ap.arg.map_or_else(|| "*".to_owned(), |i| input[i].clone());
                match a {
                    PlanAgg::Std(f, _, flt, obs) => {
                        let ord = if obs.is_empty() { "" } else { " ORDER BY ..." };
                        let base = format!("{}({arg}{ord})", format!("{f:?}").to_uppercase());
                        if flt.is_some() {
                            format!("{base} FILTER")
                        } else {
                            base
                        }
                    }
                    PlanAgg::StringAgg {
                        filter, order_by, ..
                    } => {
                        let ord = if order_by.is_empty() {
                            ""
                        } else {
                            " ORDER BY ..."
                        };
                        let base = format!("STRING_AGG({arg}{ord})");
                        if filter.is_some() {
                            format!("{base} FILTER")
                        } else {
                            base
                        }
                    }
                    PlanAgg::JsonbObjectAgg {
                        filter, order_by, ..
                    } => {
                        let ord = if order_by.is_empty() {
                            ""
                        } else {
                            " ORDER BY ..."
                        };
                        let base = format!("JSONB_OBJECT_AGG({arg}{ord})");
                        if filter.is_some() {
                            format!("{base} FILTER")
                        } else {
                            base
                        }
                    }
                    PlanAgg::OrderedSet { func, filter, .. } => {
                        let base = format!(
                            "{}(...) WITHIN GROUP (ORDER BY {arg})",
                            func.name().to_ascii_uppercase()
                        );
                        if filter.is_some() {
                            format!("{base} FILTER")
                        } else {
                            base
                        }
                    }
                }
            })
            .collect();
        if let Some((t, ends)) = self.extremes(env, storage)? {
            let def = storage.table_def(t)?;
            let indexes = storage.indexes_of(t);
            let items: Vec<String> = ends
                .iter()
                .zip(&self.aggs)
                .zip(&self.args)
                .map(|((e, a), ap)| {
                    let f = match a {
                        PlanAgg::Std(rizzdb_core::ast::AggFunc::Max, _, _, _) => "max",
                        _ => "min",
                    };
                    let col = ap.arg.map_or_else(String::new, |i| input[i].clone());
                    format!("{f}({col}) <- {}", e.source(&def, &indexes))
                })
                .collect();
            out.push(format!("IndexExtremes {} [{}]", def.name, items.join(", ")));
            return Ok(());
        }
        if self.counts_rows()
            && let Some(line) = self.input.count_read_line(env, storage)?
        {
            // The rows are counted where the read finds them, none is fetched.
            out.push(format!("IndexCount aggs=[{}]", aggs.join(", ")));
            out.push(line);
            return Ok(());
        }
        if self.is_bitmap_group_count_shape()
            && let Some(line) = self.input.bitmap_group_explain(0, env, storage)?
        {
            out.push(format!(
                "{line} group=[{}] aggs=[{}]",
                groups.join(", "),
                aggs.join(", ")
            ));
            return Ok(());
        }
        if let Some(specs) = self.bitmap_conditional_specs()
            && let Some(line) = self
                .input
                .bitmap_conditional_explain(&specs, env, storage)?
        {
            out.push(format!("{line} aggs=[{}]", aggs.join(", ")));
            return Ok(());
        }
        if let Some(paj) = &self.pre_agg_join
            && paj.should_use(storage, env)
        {
            return paj.explain(env, storage, out);
        }
        out.push(format!(
            "HashAggregate group=[{}] aggs=[{}]",
            groups.join(", "),
            aggs.join(", ")
        ));
        self.input.explain_input(env, storage, None, out)
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        self.input.tables()
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.input.calls(names)
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.input.number_scans(next);
        if let Some(paj) = &mut self.pre_agg_join {
            paj.number_scans(next);
        }
    }

    /// The aggregate rows and the memory they hold: by the column kernels where they fold
    /// every aggregate (an overflow there, which they report where a row fold might widen,
    /// folds again row by row), else by rows in the order their groups first appear.
    /// Executes the aggregation, streaming output batches and spilling to disk if the grouping
    /// or `DISTINCT` state exceeds the query memory budget (`ADR-0080`).
    pub(crate) fn fold<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        self.fold_keyed(env, storage, None)
    }

    /// Like [`Aggregate::fold`], optionally narrowing a single-table input scan with a semi-join
    /// `IN` key list (`slot`, `keys`) for index selection (used by `PreAggJoin` filtered-dimension
    /// pushdown).
    pub(crate) fn fold_keyed<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        keys: Option<(usize, Vec<Value>)>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let volatile = self.input.calls(rizzdb_sql::VOLATILE_FUNC_NAMES);
        let can_spill = storage.create_spill_file().is_some();
        if volatile {
            // Volatile inputs (e.g. `nextval()`) must be scanned exactly once: never risk a
            // kernel `Overflow` or `Spill` retry that would re-evaluate input expressions.
            if can_spill && env.rc.metered() {
                return self.fold_spilled(env, storage, keys.as_ref());
            }
            return match self.fold_rows(env, storage, false, keys.as_ref())? {
                RowsOutcome::Done(iter) => Ok(iter),
                RowsOutcome::Spill => unreachable!("can_spill is false for non-spilling fold_rows"),
            };
        }
        if keys.is_none() {
            if let Some((t, ends)) = self.extremes(&env, storage)? {
                let row = self.read_extremes(t, &ends, env, storage)?;
                return Ok(Box::new(std::iter::once(Ok(row))));
            }
            if let Some(n) = self.count_only(env.clone(), storage)? {
                let mut cols: Vec<Column> = self
                    .types
                    .iter()
                    .map(|t| Column::with_capacity(*t, 1))
                    .collect();
                let n = Value::Int64(i64::try_from(n).unwrap_or(i64::MAX));
                for c in &mut cols {
                    c.try_push(&n).map_err(|e| Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: e.to_string(),
                    })?;
                }
                return Ok(Box::new(std::iter::once(Ok(ResultBatch::new(cols)))));
            }
            if let Some(batches) = self.bitmap_group_count(env.clone(), storage)? {
                return Ok(Box::new(batches.into_iter().map(Ok)));
            }
            if let Some(row) = self.bitmap_conditional_row(env.clone(), storage)? {
                return Ok(Box::new(std::iter::once(Ok(row))));
            }
            if let Some(paj) = &self.pre_agg_join
                && paj.should_use(storage, &env)
                && let Some(iter) = paj.try_run(env.clone(), storage)?
            {
                return Ok(iter);
            }
        }
        if let Some(q) = &self.kernel {
            match self.fold_kernel(q, env.clone(), storage, can_spill, keys.as_ref())? {
                KernelOutcome::Done(batches, held) => {
                    return Ok(Box::new(HeldBatches {
                        rows: batches.into_iter(),
                        _held: held,
                    }));
                }
                KernelOutcome::Overflow => {}
                KernelOutcome::Spill => {
                    return self.fold_spilled(env, storage, keys.as_ref());
                }
            }
        }
        match self.fold_rows(env.clone(), storage, can_spill, keys.as_ref())? {
            RowsOutcome::Done(iter) => Ok(iter),
            RowsOutcome::Spill => self.fold_spilled(env, storage, keys.as_ref()),
        }
    }

    fn open_input<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        keys: Option<&(usize, Vec<Value>)>,
    ) -> Result<crate::select::Rows<'a>> {
        match keys {
            Some((slot, vals)) => self.input.rows_keyed(env, storage, *slot, vals.clone()),
            None => self.input.rows(env, storage),
        }
    }

    /// The ends that answer an ungrouped aggregation of `MIN` and `MAX` of columns alone.
    fn extremes(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<(rizzdb_core::TableId, Vec<crate::access::Extreme>)>> {
        use rizzdb_core::ast::AggFunc;
        if self.groups > 0 || self.aggs.is_empty() {
            return Ok(None);
        }
        let mut wanted = Vec::with_capacity(self.aggs.len());
        for (a, ap) in self.aggs.iter().zip(&self.args) {
            if ap.filter.is_some() || !ap.order.is_empty() {
                return Ok(None);
            }
            let max = match a {
                PlanAgg::Std(AggFunc::Min, Some(_), None, obs) if obs.is_empty() => false,
                PlanAgg::Std(AggFunc::Max, Some(_), None, obs) if obs.is_empty() => true,
                _ => return Ok(None),
            };
            let Some(pos) = ap.arg else {
                return Ok(None);
            };
            wanted.push((pos, max));
        }
        self.input.extremes(&wanted, env, storage)
    }

    /// The one row of the aggregation the ends `ends` answer.
    fn read_extremes(
        &self,
        _t: rizzdb_core::TableId,
        ends: &[crate::access::Extreme],
        env: Env<'_>,
        storage: &dyn Storage,
    ) -> Result<ResultBatch> {
        let _t = profile::timer(Phase::Aggregate);
        let mut cols = Vec::with_capacity(ends.len());
        for (end, ty) in ends.iter().zip(&self.types) {
            env.rc.check_cancel()?;
            let v = end.read(storage)?;
            let mut c = Column::with_capacity(*ty, 1);
            c.try_push(&v).map_err(|e| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: e.to_string(),
            })?;
            cols.push(c);
        }
        Ok(ResultBatch::new(cols))
    }

    /// The row count of an ungrouped aggregation of `COUNT(*)` alone, when the index read
    /// counts it.
    /// Whether every aggregate is `COUNT(*)` over the whole input (no groups).
    fn counts_rows(&self) -> bool {
        let star = |a: &PlanAgg| {
            matches!(
                a,
                PlanAgg::Std(rizzdb_core::ast::AggFunc::Count, None, None, obs) if obs.is_empty()
            )
        };
        self.groups == 0 && !self.aggs.is_empty() && self.aggs.iter().all(star)
    }

    fn count_only(&self, env: Env<'_>, storage: &dyn Storage) -> Result<Option<u64>> {
        if !self.counts_rows() {
            return Ok(None);
        }
        self.input.count_in_index(&env, storage)
    }

    /// Whether this aggregation groups by a single key and computes zero or more plain `COUNT(*)`
    /// aggregates (no `FILTER`, no `ORDER BY`).
    fn is_bitmap_group_count_shape(&self) -> bool {
        let star = |a: &PlanAgg| {
            matches!(
                a,
                PlanAgg::Std(rizzdb_core::ast::AggFunc::Count, None, None, obs) if obs.is_empty()
            )
        };
        self.groups == 1 && self.aggs.iter().all(star)
    }

    /// Answers a single-key `GROUP BY ... COUNT(*)` directly from bitmap / JSON-path bitmap
    /// indexes without scanning table rows when eligible.
    fn bitmap_group_count(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<Vec<ResultBatch>>> {
        if !self.is_bitmap_group_count_shape() {
            return Ok(None);
        }
        let Some(counts) = self.input.bitmap_group_counts(0, &env, storage)? else {
            return Ok(None);
        };
        let _t = profile::timer(Phase::Aggregate);
        if counts.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut out = Vec::with_capacity(counts.len().div_ceil(OUT_BATCH_ROWS));
        for chunk in counts.chunks(OUT_BATCH_ROWS) {
            env.rc.check_cancel()?;
            let mut cols: Vec<Column> = self
                .types
                .iter()
                .map(|t| Column::with_capacity(*t, chunk.len()))
                .collect();
            for (val, cnt) in chunk {
                cols[0].try_push(val).map_err(|e| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: e.to_string(),
                })?;
                let n = Value::Int64(i64::try_from(*cnt).unwrap_or(i64::MAX));
                for c in &mut cols[1..] {
                    c.try_push(&n).map_err(|e| Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: e.to_string(),
                    })?;
                }
            }
            out.push(ResultBatch::new(cols));
        }
        Ok(Some(out))
    }

    /// Extracts conditional-count specs when every aggregate in an ungrouped aggregation is a
    /// `COUNT(*)`, `COUNT(*) FILTER (WHERE ...)`, `COUNT(CASE ...)`, or `SUM(CASE ...)` over
    /// `Int64`.
    fn bitmap_conditional_specs(&self) -> Option<Vec<select::CondAggSpec>> {
        use rizzdb_core::ast::AggFunc;
        if self.groups != 0 || self.aggs.is_empty() {
            return None;
        }
        let mut specs = Vec::with_capacity(self.aggs.len());
        let mut has_cond = false;
        for ((agg, ap), &ty) in self.aggs.iter().zip(&self.args).zip(&self.types) {
            if !ap.order.is_empty() {
                return None;
            }
            match agg {
                PlanAgg::Std(AggFunc::Count, None, None, obs) if obs.is_empty() => {
                    specs.push(select::CondAggSpec::CountStar);
                }
                PlanAgg::Std(AggFunc::Count, None, Some(_), obs) if obs.is_empty() => {
                    specs.push(select::CondAggSpec::CountFilter(ap.filter?));
                    has_cond = true;
                }
                PlanAgg::Std(AggFunc::Count, Some(_), None, obs) if obs.is_empty() => {
                    specs.push(select::CondAggSpec::CountCase(ap.arg?));
                    has_cond = true;
                }
                PlanAgg::Std(AggFunc::Sum, Some(_), None, obs)
                    if obs.is_empty() && ty == DataType::Int64 =>
                {
                    specs.push(select::CondAggSpec::SumCase(ap.arg?));
                    has_cond = true;
                }
                _ => return None,
            }
        }
        has_cond.then_some(specs)
    }

    /// Evaluates an ungrouped conditional-count aggregation directly from bitmap histograms.
    fn bitmap_conditional_row(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<ResultBatch>> {
        let Some(specs) = self.bitmap_conditional_specs() else {
            return Ok(None);
        };
        let Some(vals) = self
            .input
            .bitmap_conditional_counts(&specs, &env, storage)?
        else {
            return Ok(None);
        };
        let _t = profile::timer(Phase::Aggregate);
        let mut cols: Vec<Column> = self
            .types
            .iter()
            .map(|t| Column::with_capacity(*t, 1))
            .collect();
        for (c, v) in cols.iter_mut().zip(&vals) {
            c.try_push(v).map_err(|e| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: e.to_string(),
            })?;
        }
        Ok(Some(ResultBatch::new(cols)))
    }

    fn fold_kernel<'a>(
        &'a self,
        q: &BoundQuery,
        env: Env<'a>,
        storage: &'a dyn Storage,
        can_spill: bool,
        keys: Option<&(usize, Vec<Value>)>,
    ) -> Result<KernelOutcome<'a>> {
        let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
        let mem = if can_spill {
            Meter::new_spillable(env.rc)
        } else {
            Meter::new(env.rc)
        };
        let layout = Layout(&self.positions);
        let mut agg = Aggregator::new(q, &mem);
        // The row positions a batch is folded with, rebuilt only when a batch's length differs
        // from the last one's.
        let mut row_ids: Vec<RowId> = Vec::new();
        let mut max_batch_bytes = 0usize;
        let input = match self.open_input(env.clone(), storage, keys) {
            Ok(it) => it,
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                return Ok(KernelOutcome::Spill);
            }
            Err(e) => return Err(e),
        };
        for batch in input {
            let batch = match batch {
                Ok(b) => b,
                Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                    return Ok(KernelOutcome::Spill);
                }
                Err(e) => return Err(e),
            };
            let len = batch.len();
            max_batch_bytes = max_batch_bytes.max(columns_bytes(batch.columns(), len));
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, len as u64);
            if len > 0 {
                if row_ids.len() != len {
                    row_ids.clear();
                    row_ids.extend((0..len as u64).map(RowId::new));
                }
                let batch = Batch {
                    row_ids: std::mem::take(&mut row_ids),
                    columns: batch.into_columns(),
                };
                agg.fold_all(&layout, &batch);
                row_ids = batch.row_ids;
            }
            if mem.budget_exceeded()
                || (can_spill
                    && env.rc.remaining_bytes().is_some_and(|rem| {
                        rem < max_batch_bytes
                            .max(env.rc.scan_batch_headroom())
                            .saturating_add(8192)
                    }))
            {
                // Release Aggregator memory before spilling.
                return Ok(KernelOutcome::Spill);
            }
            match mem.check() {
                Ok(()) => {}
                Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                    return Ok(KernelOutcome::Spill);
                }
                Err(e) => return Err(e),
            }
        }
        let (out, _) = match agg.finish() {
            Ok(v) => v,
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill || mem.budget_exceeded() => {
                return Ok(KernelOutcome::Spill);
            }
            Err(Error::NumericOverflow) => return Ok(KernelOutcome::Overflow),
            Err(e) => return Err(e),
        };
        // Release the folding meter before reserving the finished output batch so folding tables
        // and output columns are never charged concurrently (`ADR-0080`).
        drop(mem);
        let mut held = Reservation::new(env.rc);
        if let Some(b) = &out
            && env.rc.metered()
        {
            let bytes = columns_bytes(b.columns(), b.len());
            if can_spill && !held.try_grow(bytes)? {
                return Ok(KernelOutcome::Spill);
            }
            if !can_spill {
                held.grow(bytes)?;
            }
        }
        Ok(KernelOutcome::Done(out.into_iter().collect(), held))
    }

    /// Pre-evaluates direct fraction expressions for [`PlanAgg::OrderedSet`] aggregates that do
    /// not reference row-local (`depth == 0`) columns so empty tables and `FILTER (WHERE false)`
    /// groups still validate out-of-range scalar fractions matching PostgreSQL.
    fn eval_const_ordered_set_fractions(&self, env: &Env<'_>) -> Result<Vec<Option<Value>>> {
        let mut out = Vec::with_capacity(self.aggs.len());
        for a in &self.aggs {
            if let PlanAgg::OrderedSet { fraction, .. } = a {
                let mut has_local = false;
                walk(fraction, |n| {
                    if let TypedExpr::Column(c) = n
                        && c.depth == 0
                    {
                        has_local = true;
                    }
                });
                if !has_local {
                    out.push(Some(crate::expr::eval_row(fraction, &[], &[], env)?));
                    continue;
                }
            }
            out.push(None);
        }
        Ok(out)
    }

    /// Creates fresh [`AggState`]s for one group, configuring each `SUM` state with its planned
    /// output type (widened `Decimal(38, s)` or narrow `Decimal(18, s)` / `Int64`) and attaching
    /// pre-evaluated ordered-set fractions.
    fn make_agg_states(&self, const_fracs: &[Option<Value>], seed: (u64, u64)) -> Vec<AggState> {
        self.aggs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mut st = AggState::for_plan_with_seed(a, seed);
                if matches!(
                    a,
                    PlanAgg::Std(
                        rizzdb_core::ast::AggFunc::Sum | rizzdb_core::ast::AggFunc::SumDistinct,
                        ..
                    )
                ) {
                    st = st.with_sum_output(Some(self.types[self.groups + i]));
                }
                if let Some(Some(frac)) = const_fracs.get(i) {
                    st.set_ordered_set_fraction_if_unset(frac.clone());
                }
                st
            })
            .collect()
    }

    /// Non-distinct equivalent of [`Self::make_agg_states`] for external sort-aggregation.
    fn make_agg_states_non_distinct(&self, const_fracs: &[Option<Value>]) -> Vec<AggState> {
        self.aggs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mut st = AggState::for_plan_non_distinct(a);
                if matches!(
                    a,
                    PlanAgg::Std(
                        rizzdb_core::ast::AggFunc::Sum | rizzdb_core::ast::AggFunc::SumDistinct,
                        ..
                    )
                ) {
                    st = st.with_sum_output(Some(self.types[self.groups + i]));
                }
                if let Some(Some(frac)) = const_fracs.get(i) {
                    st.set_ordered_set_fraction_if_unset(frac.clone());
                }
                st
            })
            .collect()
    }

    fn fold_rows<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        can_spill: bool,
        keys: Option<&(usize, Vec<Value>)>,
    ) -> Result<RowsOutcome<'a>> {
        let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
        let const_fracs = self.eval_const_ordered_set_fractions(&env)?;
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let seed = env.rc.hash_seed();
        let mut index: FoldMap<Vec<SqlSetKey>, usize> = FoldMap::with_seed(seed);
        let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
        let mut max_batch_bytes = 0usize;
        let input = match self.open_input(env.clone(), storage, keys) {
            Ok(it) => it,
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                return Ok(RowsOutcome::Spill);
            }
            Err(e) => return Err(e),
        };
        for batch in input {
            let batch = match batch {
                Ok(b) => b,
                Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                    return Ok(RowsOutcome::Spill);
                }
                Err(e) => return Err(e),
            };
            max_batch_bytes = max_batch_bytes.max(columns_bytes(batch.columns(), batch.len()));
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, batch.len() as u64);
            let cols = batch.columns();
            for i in 0..batch.len() {
                if (i & 0xff) == 0 {
                    env.rc.check_cancel()?;
                }
                let key: Vec<Value> = cols[..self.groups].iter().map(|c| c.get(i)).collect();
                if key.iter().any(|v| matches!(v, Value::Json(_))) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "GROUP BY on Json".into(),
                    });
                }
                let set: Vec<SqlSetKey> = key.iter().cloned().map(SqlSetKey).collect();
                let gid = match index.get(&set) {
                    Some(g) => *g,
                    None => {
                        if metered {
                            let kb: usize = key.iter().map(value_bytes).sum();
                            let bytes = GROUP_BYTES + kb * 2 + self.aggs.len() * 64;
                            if can_spill {
                                if !held.try_grow(bytes)? {
                                    return Ok(RowsOutcome::Spill);
                                }
                            } else {
                                held.grow(bytes)?;
                            }
                        }
                        index.insert(set, groups.len());
                        groups.push((key, self.make_agg_states(&const_fracs, seed)));
                        groups.len() - 1
                    }
                };
                if can_spill {
                    let mut soft = SoftCharge {
                        held: &mut held,
                        hit: false,
                    };
                    for ((plan_agg, state), ap) in self
                        .aggs
                        .iter()
                        .zip(groups[gid].1.iter_mut())
                        .zip(&self.args)
                    {
                        if AggState::is_ordered_set_plan(plan_agg)
                            && let Some(d) = ap.delim
                        {
                            state.set_ordered_set_fraction_if_unset(cols[d].get(i));
                        }
                        if let Some(fp) = ap.filter
                            && cols[fp].get(i) != Value::Bool(true)
                        {
                            continue;
                        }
                        let keys: Vec<Value> = ap.order.iter().map(|&op| cols[op].get(i)).collect();
                        let res = match (ap.arg, ap.delim) {
                            (None, _) => {
                                state.push_star();
                                Ok(())
                            }
                            (Some(a), None) => state.push_ordered(cols[a].get(i), keys, &mut soft),
                            (Some(a), Some(d)) => state.push_string_agg_ordered(
                                cols[a].get(i),
                                cols[d].get(i),
                                keys,
                                &mut soft,
                            ),
                        };
                        if let Err(e) = res {
                            if soft.hit || matches!(e, Error::MemoryBudgetExceeded { .. }) {
                                return Ok(RowsOutcome::Spill);
                            }
                            return Err(e);
                        }
                    }
                } else {
                    for ((plan_agg, state), ap) in self
                        .aggs
                        .iter()
                        .zip(groups[gid].1.iter_mut())
                        .zip(&self.args)
                    {
                        if AggState::is_ordered_set_plan(plan_agg)
                            && let Some(d) = ap.delim
                        {
                            state.set_ordered_set_fraction_if_unset(cols[d].get(i));
                        }
                        if let Some(fp) = ap.filter
                            && cols[fp].get(i) != Value::Bool(true)
                        {
                            continue;
                        }
                        let keys: Vec<Value> = ap.order.iter().map(|&op| cols[op].get(i)).collect();
                        match (ap.arg, ap.delim) {
                            (None, _) => state.push_star(),
                            (Some(a), None) => {
                                state.push_ordered(cols[a].get(i), keys, &mut held)?
                            }
                            (Some(a), Some(d)) => {
                                state.push_string_agg_ordered(
                                    cols[a].get(i),
                                    cols[d].get(i),
                                    keys,
                                    &mut held,
                                )?;
                            }
                        }
                    }
                }
            }
            env.rc.check_cancel()?;
            if can_spill
                && !groups.is_empty()
                && env.rc.remaining_bytes().is_some_and(|rem| {
                    rem < max_batch_bytes
                        .max(env.rc.scan_batch_headroom())
                        .saturating_add(8192)
                })
            {
                return Ok(RowsOutcome::Spill);
            }
        }
        if groups.is_empty() && self.groups == 0 {
            groups.push((
                Vec::new(),
                self.make_agg_states(&const_fracs, env.rc.hash_seed()),
            ));
        }
        if can_spill
            && (groups.len() > 1
                || self
                    .aggs
                    .iter()
                    .any(|a| AggState::is_distinct_plan(a) || AggState::is_ordered_set_plan(a)))
        {
            let finish_extra = max_group_finish_extra(&groups);
            if finish_extra > 0
                && env
                    .rc
                    .remaining_bytes()
                    .is_some_and(|rem| rem < finish_extra.saturating_add(4096))
            {
                return Ok(RowsOutcome::Spill);
            }
        }
        Ok(RowsOutcome::Done(Box::new(FinishedGroupsIter {
            groups: groups.into_iter(),
            types: &self.types,
            pending: None,
            rc: env.rc,
            _held: held,
        })))
    }

    /// Spilling aggregation: partitions raw input rows across [`SPILL_PARTITIONS`] VFS spill
    /// files (or goes directly to external sort-aggregation for ungrouped `DISTINCT`/ordered-set
    /// queries), then streams output batches partition by partition (`ADR-0080`).
    fn fold_spilled<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        keys: Option<&(usize, Vec<Value>)>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let const_fracs = self.eval_const_ordered_set_fractions(&env)?;
        if self.groups == 0 {
            // Ungrouped query that exceeded budget (e.g. `COUNT(DISTINCT x)` or `percentile_cont`
            // over many values): spill raw rows to one file and run external sort-aggregation.
            let mut sf = storage
                .create_spill_file()
                .expect("spill support checked by caller");
            let mut saw_any = false;
            for batch in self.open_input(env.clone(), storage, keys)? {
                let batch = batch?;
                let _t = profile::timer(Phase::Aggregate);
                profile::count(Counter::AggregateRows, batch.len() as u64);
                let cols = batch.columns();
                for i in 0..batch.len() {
                    let row: Vec<Value> = cols.iter().map(|c| c.get(i)).collect();
                    sf.append_row(&row)?;
                    saw_any = true;
                }
                env.rc.check_cancel()?;
            }
            sf.finish_write()?;
            if !saw_any {
                let empty_states: Vec<AggState> =
                    self.make_agg_states(&const_fracs, env.rc.hash_seed());
                return Ok(Box::new(FinishedGroupsIter {
                    groups: vec![(Vec::new(), empty_states)].into_iter(),
                    types: &self.types,
                    pending: None,
                    rc: env.rc,
                    _held: Reservation::new(env.rc),
                }));
            }
            let sorted = SortedAggIter::new(self, sf, const_fracs, env.rc, storage)?;
            return Ok(Box::new(sorted));
        }

        let mut parts =
            crate::spill::create_partition_files(storage, crate::spill::SPILL_PARTITIONS)
                .expect("spill support checked by caller");
        for batch in self.open_input(env.clone(), storage, keys)? {
            let batch = batch?;
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, batch.len() as u64);
            let cols = batch.columns();
            for i in 0..batch.len() {
                let row: Vec<Value> = cols.iter().map(|c| c.get(i)).collect();
                if row[..self.groups]
                    .iter()
                    .any(|v| matches!(v, Value::Json(_)))
                {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "GROUP BY on Json".into(),
                    });
                }
                let p = crate::spill::partition_of(
                    &row[..self.groups],
                    env.rc.hash_seed(),
                    crate::spill::SPILL_PARTITIONS,
                );
                parts[p].append_row(&row)?;
            }
            env.rc.check_cancel()?;
        }

        let mut pending = Vec::new();
        for mut sf in parts {
            sf.finish_write()?;
            if !sf.is_empty() {
                pending.push((sf, 1usize));
            }
        }
        pending.reverse();
        Ok(Box::new(SpilledAggregateIter {
            agg: self,
            const_fracs,
            pending,
            current: None,
            rc: env.rc,
            storage,
        }))
    }
}

enum KernelOutcome<'a> {
    Done(Vec<ResultBatch>, Reservation<'a>),
    Overflow,
    Spill,
}

enum RowsOutcome<'a> {
    Done(Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>),
    Spill,
}

struct HeldBatches<'a> {
    rows: std::vec::IntoIter<ResultBatch>,
    _held: Reservation<'a>,
}

impl Iterator for HeldBatches<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(Ok)
    }
}
