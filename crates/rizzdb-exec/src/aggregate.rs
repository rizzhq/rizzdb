//! Grouped and ungrouped aggregation (ADR-0079): the input rows (keys and arguments, computed
//! by a plan of the `FROM` and `WHERE` alone) folded into one row per group,
//! `[groups..., aggs...]`, which the select list, `HAVING`, sort and limit then read.

use rizzdb_core::FxMap;
use rizzdb_core::profile::{self, Counter, Phase};

use rizzdb_core::ast::{BoundAgg, BoundQuery};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{
    Batch, Column, ColumnId, DataType, Error, Result, ResultBatch, RowId, SqlSetKey, TableId, Value,
};
use rizzdb_sql::grouping::is_agg_func;
use rizzdb_sql::{AggregatePlan, BoundProjection, BoundSelect, ExprType, PlanAgg, TypedExpr};

use crate::agg::AggState;
use crate::aggregator::Aggregator;
use crate::expr::Env;
use crate::kernels::Layout;
use crate::meter::Meter;
use crate::select::{self, OUT_BATCH_ROWS, SelectPlan, walk};
use crate::storage::Storage;

/// Bytes counted per group besides its key and states.
const GROUP_BYTES: usize = 96;

/// The input positions of one aggregate's argument, `STRING_AGG` delimiter, `FILTER` predicate,
/// and intra-aggregate `ORDER BY` expressions.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct AggArgs {
    arg: Option<usize>,
    delim: Option<usize>,
    filter: Option<usize>,
    order: Vec<usize>,
}

/// The aggregation a plan's rows come from.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
    inner.wildcard = false;
    (
        inner.limit,
        inner.offset,
        inner.limit_expr,
        inner.offset_expr,
    ) = (None, None, None, None);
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

    /// Pushes the `EXPLAIN` lines of the aggregation to `out` (ADR-0086).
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
            if let Some(n) = self.count_only(env, storage)? {
                let mut cols: Vec<Column> = self
                    .types
                    .iter()
                    .map(|t| Column::with_capacity(*t, 1))
                    .collect();
                let n = Value::Int64(i64::try_from(n).unwrap_or(i64::MAX));
                for c in &mut cols {
                    c.try_push(&n)
                        .map_err(|message| Error::InvalidQuery { message })?;
                }
                return Ok(Box::new(std::iter::once(Ok(ResultBatch::new(cols)))));
            }
            if let Some(batches) = self.bitmap_group_count(env, storage)? {
                return Ok(Box::new(batches.into_iter().map(Ok)));
            }
            if let Some(row) = self.bitmap_conditional_row(env, storage)? {
                return Ok(Box::new(std::iter::once(Ok(row))));
            }
            if let Some(paj) = &self.pre_agg_join
                && paj.should_use(storage, &env)
                && let Some(iter) = paj.try_run(env, storage)?
            {
                return Ok(iter);
            }
        }
        if let Some(q) = &self.kernel {
            match self.fold_kernel(q, env, storage, can_spill, keys.as_ref())? {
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
        match self.fold_rows(env, storage, can_spill, keys.as_ref())? {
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
            c.try_push(&v)
                .map_err(|message| Error::InvalidQuery { message })?;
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
                cols[0]
                    .try_push(val)
                    .map_err(|message| Error::InvalidQuery { message })?;
                let n = Value::Int64(i64::try_from(*cnt).unwrap_or(i64::MAX));
                for c in &mut cols[1..] {
                    c.try_push(&n)
                        .map_err(|message| Error::InvalidQuery { message })?;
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
            c.try_push(v)
                .map_err(|message| Error::InvalidQuery { message })?;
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
        let input = match self.open_input(env, storage, keys) {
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

    /// Creates fresh [`AggState`]s for one group, configuring each `SUM` state with its planned
    /// output type (widened `Decimal(38, s)` or narrow `Decimal(18, s)` / `Int64`).
    fn make_agg_states(&self) -> Vec<AggState> {
        self.aggs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let st = AggState::for_plan(a);
                if matches!(
                    a,
                    PlanAgg::Std(
                        rizzdb_core::ast::AggFunc::Sum | rizzdb_core::ast::AggFunc::SumDistinct,
                        ..
                    )
                ) {
                    st.with_sum_output(Some(self.types[self.groups + i]))
                } else {
                    st
                }
            })
            .collect()
    }

    /// Non-distinct equivalent of [`Self::make_agg_states`] for external sort-aggregation.
    fn make_agg_states_non_distinct(&self) -> Vec<AggState> {
        self.aggs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let st = AggState::for_plan_non_distinct(a);
                if matches!(
                    a,
                    PlanAgg::Std(
                        rizzdb_core::ast::AggFunc::Sum | rizzdb_core::ast::AggFunc::SumDistinct,
                        ..
                    )
                ) {
                    st.with_sum_output(Some(self.types[self.groups + i]))
                } else {
                    st
                }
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
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let mut index: FxMap<Vec<SqlSetKey>, usize> = FxMap::new();
        let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
        let mut max_batch_bytes = 0usize;
        let input = match self.open_input(env, storage, keys) {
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
                let key: Vec<Value> = cols[..self.groups].iter().map(|c| c.get(i)).collect();
                if key.iter().any(|v| matches!(v, Value::Json(_))) {
                    return Err(Error::InvalidQuery {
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
                        groups.push((key, self.make_agg_states()));
                        groups.len() - 1
                    }
                };
                if can_spill {
                    let mut soft = SoftCharge {
                        held: &mut held,
                        hit: false,
                    };
                    for (state, ap) in groups[gid].1.iter_mut().zip(&self.args) {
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
                    for (state, ap) in groups[gid].1.iter_mut().zip(&self.args) {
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
            groups.push((Vec::new(), self.make_agg_states()));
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
    /// files (or goes directly to external sort-aggregation for ungrouped `DISTINCT` queries),
    /// then streams output batches partition by partition (`ADR-0080`).
    fn fold_spilled<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        keys: Option<&(usize, Vec<Value>)>,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if self.groups == 0 {
            // Ungrouped query that exceeded budget (e.g. `COUNT(DISTINCT x)` over many values):
            // spill raw rows to one file and run external sort-distinct aggregation in O(1) RAM.
            let mut sf = storage
                .create_spill_file()
                .expect("spill support checked by caller");
            let mut saw_any = false;
            for batch in self.open_input(env, storage, keys)? {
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
                let empty_states: Vec<AggState> = self.make_agg_states();
                return Ok(Box::new(FinishedGroupsIter {
                    groups: vec![(Vec::new(), empty_states)].into_iter(),
                    types: &self.types,
                    pending: None,
                    rc: env.rc,
                    _held: Reservation::new(env.rc),
                }));
            }
            let sorted = SortedAggIter::new(self, sf, env.rc, storage)?;
            return Ok(Box::new(sorted));
        }

        let mut parts =
            crate::spill::create_partition_files(storage, crate::spill::SPILL_PARTITIONS)
                .expect("spill support checked by caller");
        for batch in self.open_input(env, storage, keys)? {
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
                        message: "GROUP BY on Json".into(),
                    });
                }
                let p = crate::spill::partition_of(
                    &row[..self.groups],
                    0,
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
            pending,
            current: None,
            rc: env.rc,
            storage,
        }))
    }
}

// mem-bounded: metered explicitly via held Reservation
enum KernelOutcome<'a> {
    Done(Vec<ResultBatch>, Reservation<'a>),
    Overflow,
    Spill,
}

enum RowsOutcome<'a> {
    Done(Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>),
    Spill,
}

pub(crate) struct SoftCharge<'a, 'b> {
    pub(crate) held: &'b mut Reservation<'a>,
    pub(crate) hit: bool,
}

impl crate::agg::Charge for SoftCharge<'_, '_> {
    fn metered(&self) -> bool {
        self.held.resources().metered()
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        if self.held.try_grow(bytes)? {
            Ok(())
        } else {
            self.hit = true;
            Err(Error::MemoryBudgetExceeded {
                used: self.held.bytes().saturating_add(bytes),
                budget: self.held.bytes(),
            })
        }
    }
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

/// Streams finalized `(key, Vec<AggState>)` groups in metered [`crate::spill::MeteredBatchBuilder`]
/// batches (`ADR-0080`).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct FinishedGroupsIter<'a> {
    groups: std::vec::IntoIter<(Vec<Value>, Vec<AggState>)>,
    types: &'a [DataType],
    pending: Option<Vec<Value>>,
    rc: &'a dyn rizzdb_core::ctx::Resources,
    _held: Reservation<'a>,
}

impl Iterator for FinishedGroupsIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut builder = crate::spill::MeteredBatchBuilder::new(self.types, self.rc);
        while !builder.is_full() {
            if let Err(e) = self.rc.check_cancel() {
                return Some(Err(e));
            }
            let row = if let Some(row) = self.pending.take() {
                row
            } else {
                let Some((key, states)) = self.groups.next() else {
                    self._held.clear();
                    break;
                };
                let mut row = key;
                for s in states {
                    match s.finish() {
                        Ok(v) => row.push(v),
                        Err(e) => return Some(Err(e)),
                    }
                }
                row
            };
            let rb = crate::spill::row_bytes(&row);
            if builder.len() == 0 {
                // Transfer ownership of row 0 out of `_held` before hard reservation so a single
                // wide group near the pool limit never double-counts and trips spurious OOM.
                self._held.shrink(rb);
                match builder.try_reserve(rb) {
                    Ok(true) => {}
                    Ok(false) => {
                        debug_assert!(
                            false,
                            "first row in empty MeteredBatchBuilder must reserve or error"
                        );
                        self.pending = Some(row);
                        break;
                    }
                    Err(e) => return Some(Err(e)),
                }
            } else {
                match builder.try_reserve(rb) {
                    Ok(true) => self._held.shrink(rb),
                    Ok(false) => {
                        self.pending = Some(row);
                        break;
                    }
                    Err(e) => return Some(Err(e)),
                }
            }
            if let Err(e) = builder.push_row(&row) {
                return Some(Err(e));
            }
        }
        builder.finish().map(Ok)
    }
}

enum ActiveAggPart<'a> {
    Groups(FinishedGroupsIter<'a>),
    Sorted(Box<SortedAggIter<'a>>),
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct SpilledAggregateIter<'a> {
    agg: &'a Aggregate,
    pending: Vec<(rizzdb_txn::SpillFile, usize)>,
    current: Option<ActiveAggPart<'a>>,
    rc: &'a dyn rizzdb_core::ctx::Resources,
    storage: &'a dyn Storage,
}

impl<'a> SpilledAggregateIter<'a> {
    fn open_next(&mut self) -> Result<bool> {
        while let Some((sf, depth)) = self.pending.pop() {
            self.rc.check_cancel()?;
            if depth >= crate::spill::MAX_PARTITION_DEPTH {
                let iter = SortedAggIter::new(self.agg, sf, self.rc, self.storage)?;
                self.current = Some(ActiveAggPart::Sorted(Box::new(iter)));
                return Ok(true);
            }
            match self.try_fold_partition(&sf)? {
                Some(iter) => {
                    drop(sf);
                    self.current = Some(ActiveAggPart::Groups(iter));
                    return Ok(true);
                }
                None => {
                    // Partition still exceeded budget: re-partition with next seed.
                    let seed = depth as u64;
                    let mut parts = crate::spill::create_partition_files(
                        self.storage,
                        crate::spill::SPILL_PARTITIONS,
                    )
                    .expect("spill support checked");
                    let mut reader = sf.into_reader()?;
                    while let Some(row) = reader.next_row()? {
                        self.rc.check_cancel()?;
                        let p = crate::spill::partition_of(
                            &row[..self.agg.groups],
                            seed,
                            crate::spill::SPILL_PARTITIONS,
                        );
                        parts[p].append_row(&row)?;
                    }
                    let mut sub = Vec::new();
                    for mut pfile in parts {
                        pfile.finish_write()?;
                        if !pfile.is_empty() {
                            sub.push((pfile, depth + 1));
                        }
                    }
                    if sub.len() == 1 {
                        // Pure key skew (all rows hashed to one bucket): jump directly to
                        // external sort-aggregation on the next pop.
                        sub[0].1 = crate::spill::MAX_PARTITION_DEPTH;
                    }
                    sub.reverse();
                    self.pending.extend(sub);
                }
            }
        }
        Ok(false)
    }

    fn try_fold_partition(
        &self,
        sf: &rizzdb_txn::SpillFile,
    ) -> Result<Option<FinishedGroupsIter<'a>>> {
        let mut held = Reservation::new(self.rc);
        let metered = self.rc.metered();
        let mut index: FxMap<Vec<SqlSetKey>, usize> = FxMap::new();
        let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
        let mut reader = sf.reader()?;
        let mut rows_seen = 0u64;
        let mut max_row_bytes = 0usize;
        while let Some(row) = reader.next_row()? {
            if rows_seen.is_multiple_of(256) {
                self.rc.check_cancel()?;
            }
            rows_seen += 1;
            max_row_bytes = max_row_bytes.max(crate::spill::row_bytes(&row));
            let key: Vec<Value> = row[..self.agg.groups].to_vec();
            let set: Vec<SqlSetKey> = key.iter().cloned().map(SqlSetKey).collect();
            let gid = match index.get(&set) {
                Some(g) => *g,
                None => {
                    if metered {
                        let kb: usize = key.iter().map(value_bytes).sum();
                        let bytes = GROUP_BYTES + kb * 2 + self.agg.aggs.len() * 64;
                        if !held.try_grow(bytes)? {
                            return Ok(None);
                        }
                    }
                    index.insert(set, groups.len());
                    groups.push((key, self.agg.make_agg_states()));
                    groups.len() - 1
                }
            };
            let mut soft = SoftCharge {
                held: &mut held,
                hit: false,
            };
            for (state, ap) in groups[gid].1.iter_mut().zip(&self.agg.args) {
                if let Some(fp) = ap.filter
                    && row[fp] != Value::Bool(true)
                {
                    continue;
                }
                let keys: Vec<Value> = ap.order.iter().map(|&op| row[op].clone()).collect();
                let res = match (ap.arg, ap.delim) {
                    (None, _) => {
                        state.push_star();
                        Ok(())
                    }
                    (Some(a), None) => state.push_ordered(row[a].clone(), keys, &mut soft),
                    (Some(a), Some(d)) => state.push_string_agg_ordered(
                        row[a].clone(),
                        row[d].clone(),
                        keys,
                        &mut soft,
                    ),
                };
                if let Err(e) = res {
                    if soft.hit {
                        return Ok(None);
                    }
                    return Err(e);
                }
            }
            if metered
                && groups.len() > 1
                && self
                    .rc
                    .remaining_bytes()
                    .is_some_and(|rem| rem < max_row_bytes.saturating_add(4096))
            {
                return Ok(None);
            }
        }
        Ok(Some(FinishedGroupsIter {
            groups: groups.into_iter(),
            types: &self.agg.types,
            pending: None,
            rc: self.rc,
            _held: held,
        }))
    }
}

impl Iterator for SpilledAggregateIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.current.is_none() {
                match self.open_next() {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(e) => return Some(Err(e)),
                }
            }
            let next_item = match self.current.as_mut().expect("opened above") {
                ActiveAggPart::Groups(g) => g.next(),
                ActiveAggPart::Sorted(s) => s.next(),
            };
            match next_item {
                Some(item) => return Some(item),
                None => self.current = None,
            }
        }
    }
}

/// External sort-based aggregation over one spilled partition (`O(1)` RAM per group).
///
/// Sorts raw rows by `group_key` for non-distinct aggregates, and sorts `(group_key, arg_val)`
/// separately for each `DISTINCT` aggregate so duplicate values per group are eliminated in
/// streaming `O(1)` memory without any `HashSet`.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct SortedAggIter<'a> {
    agg: &'a Aggregate,
    /// Sorted raw rows stream (for group discovery and all non-distinct aggregates).
    base: std::iter::Peekable<crate::spill::SortedRowIter<'a>>,
    /// One sorted `(group_key..., arg_val[, delim_val][, order_keys...])` stream per `DISTINCT` aggregate index.
    distinct_streams: Vec<(usize, std::iter::Peekable<crate::spill::SortedRowIter<'a>>)>,
    pending: Option<Vec<Value>>,
    rc: &'a dyn rizzdb_core::ctx::Resources,
}

impl<'a> SortedAggIter<'a> {
    fn new(
        agg: &'a Aggregate,
        sf: rizzdb_txn::SpillFile,
        rc: &'a dyn rizzdb_core::ctx::Resources,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        use rizzdb_core::ast::{AggFunc, Order};
        let key_sort: Vec<(usize, Order)> = (0..agg.groups).map(|i| (i, Order::Asc)).collect();

        // 1. Sort base raw rows by `group_key` alone, flushing to disk so subsequent DISTINCT
        //    sorters get the full query memory budget.
        let mut base_sorter = crate::spill::RunSorter::new(key_sort.clone(), rc, storage);
        {
            let mut reader = sf.reader()?;
            let mut seen = 0u64;
            while let Some(row) = reader.next_row()? {
                if seen.is_multiple_of(256) {
                    rc.check_cancel()?;
                }
                seen += 1;
                base_sorter.push(row)?;
            }
        }
        let base = base_sorter.finish_on_disk()?.peekable();

        // 2. For each DISTINCT aggregate, sort `(group_key..., arg_val[, delim_val][, order_keys...])`
        //    one at a time so each sorter has the full budget and holds zero reservation bytes after finish.
        let mut distinct_streams = Vec::new();
        for (agg_idx, (plan_agg, ap)) in agg.aggs.iter().zip(&agg.args).enumerate() {
            if !AggState::is_distinct_plan(plan_agg) {
                continue;
            }
            let Some(arg_col) = ap.arg else {
                continue;
            };
            let keep_null = matches!(plan_agg, PlanAgg::Std(AggFunc::ArrayAggDistinct, ..));
            let mut dsort = key_sort.clone();
            dsort.push((agg.groups, Order::Asc));
            let mut dsorter = crate::spill::RunSorter::new(dsort, rc, storage);
            {
                let mut reader = sf.reader()?;
                let mut seen = 0u64;
                while let Some(row) = reader.next_row()? {
                    if seen.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    seen += 1;
                    if let Some(fp) = ap.filter
                        && row[fp] != Value::Bool(true)
                    {
                        continue;
                    }
                    let val = &row[arg_col];
                    if *val == Value::Null && !keep_null {
                        continue;
                    }
                    let sort_val = if matches!(plan_agg, PlanAgg::StringAgg { .. }) {
                        match val {
                            Value::Text(_) => val.clone(),
                            other => {
                                let text = other.format_text().ok_or_else(|| {
                                    rizzdb_core::Error::InvalidQuery {
                                        message: format!(
                                            "STRING_AGG cannot convert {:?} to Text",
                                            DataType::of_literal(other)
                                        ),
                                    }
                                })?;
                                Value::text(&text)
                            }
                        }
                    } else {
                        val.clone()
                    };
                    let mut drow = Vec::with_capacity(
                        (agg.groups + 1 + usize::from(ap.delim.is_some()) + ap.order.len())
                            .min(4096),
                    );
                    drow.extend_from_slice(&row[..agg.groups]);
                    drow.push(sort_val);
                    if let Some(dp) = ap.delim {
                        drow.push(row[dp].clone());
                    }
                    for &op in &ap.order {
                        drow.push(row[op].clone());
                    }
                    dsorter.push(drow)?;
                }
            }
            distinct_streams.push((agg_idx, dsorter.finish_on_disk()?.peekable()));
        }
        drop(sf);
        Ok(Self {
            agg,
            base,
            distinct_streams,
            pending: None,
            rc,
        })
    }

    fn next_group_row(&mut self) -> Result<Option<Vec<Value>>> {
        let Some(first) = self.base.next() else {
            return Ok(None);
        };
        let first = first?;
        let g = self.agg.groups;
        let key: Vec<Value> = first[..g].to_vec();
        let key_set: Vec<SqlSetKey> = key.iter().cloned().map(SqlSetKey).collect();
        let mut states: Vec<AggState> = self.agg.make_agg_states_non_distinct();
        let mut held = Reservation::new(self.rc);

        // Helper closure to fold non-distinct aggregates from one raw row.
        let mut fold_non_distinct = |row: &[Value], states: &mut [AggState]| -> Result<()> {
            for ((plan_agg, state), ap) in self
                .agg
                .aggs
                .iter()
                .zip(states.iter_mut())
                .zip(&self.agg.args)
            {
                if AggState::is_distinct_plan(plan_agg) {
                    continue;
                }
                if let Some(fp) = ap.filter
                    && row[fp] != Value::Bool(true)
                {
                    continue;
                }
                let keys: Vec<Value> = ap.order.iter().map(|&op| row[op].clone()).collect();
                match (ap.arg, ap.delim) {
                    (None, _) => state.push_star(),
                    (Some(a), None) => state.push_ordered(row[a].clone(), keys, &mut held)?,
                    (Some(a), Some(d)) => {
                        state.push_string_agg_ordered(
                            row[a].clone(),
                            row[d].clone(),
                            keys,
                            &mut held,
                        )?;
                    }
                }
            }
            Ok(())
        };

        fold_non_distinct(&first, &mut states)?;
        while let Some(peeked) = self.base.peek() {
            match peeked {
                Ok(r)
                    if r[..g]
                        .iter()
                        .cloned()
                        .map(SqlSetKey)
                        .eq(key_set.iter().cloned()) =>
                {
                    let row = self.base.next().expect("peeked")?;
                    fold_non_distinct(&row, &mut states)?;
                }
                Ok(_) => break,
                Err(_) => {
                    let _ = self.base.next().expect("peeked")?;
                }
            }
        }

        // Advance each DISTINCT stream for this group, deduplicating consecutive values in O(1).
        for (agg_idx, stream) in &mut self.distinct_streams {
            let is_string_agg = matches!(self.agg.aggs[*agg_idx], PlanAgg::StringAgg { .. });
            let mut last_val: Option<SqlSetKey> = None;
            let mut last_str: Option<String> = None;
            while let Some(peeked) = stream.peek() {
                match peeked {
                    Ok(r)
                        if r[..g]
                            .iter()
                            .cloned()
                            .map(SqlSetKey)
                            .eq(key_set.iter().cloned()) =>
                    {
                        let row = stream.next().expect("peeked")?;
                        let val = row[g].clone();
                        if is_string_agg {
                            let s = match &val {
                                Value::Text(t) => t.to_string(),
                                other => other.format_text().unwrap_or_default(),
                            };
                            if last_str.as_deref() == Some(s.as_str()) {
                                continue;
                            }
                            last_str = Some(s);
                            let delim = row.get(g + 1).cloned().unwrap_or(Value::Null);
                            let keys: Vec<Value> = row.get(g + 2..).unwrap_or(&[]).to_vec();
                            states[*agg_idx]
                                .push_string_agg_ordered(val, delim, keys, &mut held)?;
                        } else {
                            let vk = SqlSetKey(val.clone());
                            if last_val.as_ref() == Some(&vk) {
                                continue;
                            }
                            last_val = Some(vk);
                            let keys: Vec<Value> = row.get(g + 1..).unwrap_or(&[]).to_vec();
                            states[*agg_idx].push_ordered(val, keys, &mut held)?;
                        }
                    }
                    Ok(_) => break,
                    Err(_) => {
                        let _ = stream.next().expect("peeked")?;
                    }
                }
            }
        }

        let mut out = key;
        for s in states {
            out.push(s.finish()?);
        }
        Ok(Some(out))
    }
}

impl Iterator for SortedAggIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut builder = crate::spill::MeteredBatchBuilder::new(&self.agg.types, self.rc);
        while !builder.is_full() {
            if let Err(e) = self.rc.check_cancel() {
                return Some(Err(e));
            }
            let row = if let Some(row) = self.pending.take() {
                row
            } else {
                match self.next_group_row() {
                    Ok(Some(row)) => row,
                    Ok(None) => break,
                    Err(e) => return Some(Err(e)),
                }
            };
            match builder.try_push_row(&row) {
                Ok(true) => {}
                Ok(false) => {
                    self.pending = Some(row);
                    break;
                }
                Err(e) => return Some(Err(e)),
            }
        }
        builder.finish().map(Ok)
    }
}
