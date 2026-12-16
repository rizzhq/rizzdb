//! Grouped and ungrouped aggregation (ADR-0079): the input rows (keys and arguments, computed
//! by a plan of the `FROM` and `WHERE` alone) folded into one row per group,
//! `[groups..., aggs...]`, which the select list, `HAVING`, sort and limit then read.

use rizzdb_core::profile::{self, Counter, Phase};
use std::collections::HashMap;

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
use crate::select::{self, SelectPlan, walk};
use crate::storage::Storage;

/// Bytes counted per group besides its key and states.
const GROUP_BYTES: usize = 96;

/// The aggregation a plan's rows come from.
#[derive(Clone, Debug)]
pub(crate) struct Aggregate {
    /// The input rows: the group keys, then the arguments.
    input: SelectPlan,
    groups: usize,
    aggs: Vec<PlanAgg>,
    /// The input position of each aggregate's argument and `STRING_AGG` delimiter.
    args: Vec<(Option<usize>, Option<usize>)>,
    /// Types of the aggregate row.
    types: Vec<DataType>,
    /// The column kernels' form of the aggregation, when every aggregate is one they fold.
    kernel: Option<BoundQuery>,
    /// The input positions as the kernels name them.
    positions: Vec<ColumnId>,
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

/// The aggregation of `s` and the plan's view of it: the select list and `ORDER BY`
/// expressions and the `HAVING` predicate over the aggregate row.
pub(crate) fn plan(s: &BoundSelect) -> Option<(Aggregate, Vec<TypedExpr>, Option<TypedExpr>)> {
    let ap = AggregatePlan::from_bound(s).ok()?;
    let mut inputs = ap.groups.clone();
    let mut args = Vec::with_capacity(ap.aggs.len());
    let push = |e: &TypedExpr, inputs: &mut Vec<TypedExpr>| {
        inputs.push(e.clone());
        Some(inputs.len() - 1)
    };
    for a in &ap.aggs {
        args.push(match a {
            PlanAgg::Std(_, None) => (None, None),
            PlanAgg::Std(_, Some(e)) => (push(e, &mut inputs), None),
            PlanAgg::StringAgg { expr, delim, .. } => {
                (push(expr, &mut inputs), push(delim, &mut inputs))
            }
        });
    }
    // A plan reads at least one output: `COUNT(*)` alone reads a constant.
    if inputs.is_empty() {
        inputs.push(TypedExpr::Literal(Value::Null, ExprType::Null));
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
    let mut outputs: Vec<TypedExpr> = ap.items.into_iter().map(|(_, e)| e).collect();
    for o in &ap.order_by {
        if let rizzdb_sql::BoundOrderTarget::Expr(e) = &o.target {
            outputs.push(e.clone());
        }
    }
    let types: Vec<DataType> = ap
        .groups
        .iter()
        .map(|g| g.describe_data_type().unwrap_or(DataType::Int64))
        .chain(ap.aggs.iter().map(PlanAgg::data_type))
        .collect();
    let kernel = kernel_query(&columns, ap.groups.len(), &ap.aggs, &args, &types);
    let aggregate = Aggregate {
        input,
        groups: ap.groups.len(),
        aggs: ap.aggs,
        args,
        types,
        kernel,
        positions: (0..columns.len())
            .map_while(|i| u16::try_from(i).ok().map(ColumnId::new))
            .collect(),
    };
    Some((aggregate, outputs, ap.having))
}

/// The aggregation as the column kernels take it: keys and arguments at their input
/// positions, `None` for a `STRING_AGG`, a `Json` key, or a result type the kernels name
/// differently.
fn kernel_query(
    inputs: &[(String, DataType)],
    groups: usize,
    aggs: &[PlanAgg],
    args: &[(Option<usize>, Option<usize>)],
    types: &[DataType],
) -> Option<BoundQuery> {
    let col = |i: usize| u16::try_from(i).ok().map(ColumnId::new);
    if inputs[..groups].iter().any(|(_, t)| *t == DataType::Json) {
        return None;
    }
    let mut bound = Vec::with_capacity(aggs.len());
    for ((a, (arg, _)), ty) in aggs.iter().zip(args).zip(&types[groups..]) {
        let PlanAgg::Std(func, _) = a else {
            return None;
        };
        let agg = match arg {
            None => BoundAgg {
                func: *func,
                column: None,
                input: DataType::Int64,
            },
            Some(i) => {
                let input = inputs[*i].1;
                if func.output_type(input) != Some(*ty) {
                    return None;
                }
                BoundAgg {
                    func: *func,
                    column: Some(col(*i)?),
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
            .map(|(a, (arg, _))| {
                let arg = arg.map_or_else(|| "*".to_owned(), |i| input[i].clone());
                match a {
                    PlanAgg::Std(f, _) => format!("{}({arg})", format!("{f:?}").to_uppercase()),
                    PlanAgg::StringAgg { .. } => format!("STRING_AGG({arg})"),
                }
            })
            .collect();
        if let Some((t, ends)) = self.extremes(env, storage)? {
            let indexes = storage.indexes_of(t);
            let items: Vec<String> = ends
                .iter()
                .zip(&self.aggs)
                .zip(&self.args)
                .map(|((e, a), (arg, _))| {
                    let f = match a {
                        PlanAgg::Std(rizzdb_core::ast::AggFunc::Max, _) => "max",
                        _ => "min",
                    };
                    let col = arg.map_or_else(String::new, |i| input[i].clone());
                    format!("{f}({col}) <- {}", e.source(&indexes))
                })
                .collect();
            out.push(format!(
                "IndexExtremes {} [{}]",
                storage.table_def(t)?.name,
                items.join(", ")
            ));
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
    }

    /// The aggregate rows and the memory they hold: by the column kernels where they fold
    /// every aggregate (an overflow there, which they report where a row fold might widen,
    /// folds again row by row), else by rows in the order their groups first appear.
    pub(crate) fn fold<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<(Vec<ResultBatch>, Reservation<'a>)> {
        if let Some((t, ends)) = self.extremes(&env, storage)? {
            let row = self.read_extremes(t, &ends, env, storage)?;
            return Ok((vec![row], Reservation::new(env.rc)));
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
            return Ok((vec![ResultBatch::new(cols)], Reservation::new(env.rc)));
        }
        if let Some(q) = &self.kernel {
            match self.fold_kernel(q, env, storage) {
                Err(Error::NumericOverflow) => {}
                done => return done,
            }
        }
        self.fold_rows(env, storage)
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
        for (a, (arg, _)) in self.aggs.iter().zip(&self.args) {
            let max = match a {
                PlanAgg::Std(AggFunc::Min, Some(_)) => false,
                PlanAgg::Std(AggFunc::Max, Some(_)) => true,
                _ => return Ok(None),
            };
            let Some(pos) = arg else {
                return Ok(None);
            };
            wanted.push((*pos, max));
        }
        self.input.extremes(&wanted, env, storage)
    }

    /// The one row of the aggregation the ends `ends` of table `t` answer.
    fn read_extremes(
        &self,
        t: rizzdb_core::TableId,
        ends: &[crate::access::Extreme],
        env: Env<'_>,
        storage: &dyn Storage,
    ) -> Result<ResultBatch> {
        let _t = profile::timer(Phase::Aggregate);
        let mut cols = Vec::with_capacity(ends.len());
        for (end, ty) in ends.iter().zip(&self.types) {
            env.rc.check_cancel()?;
            let v = end.read(t, storage)?;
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
        let star = |a: &PlanAgg| matches!(a, PlanAgg::Std(rizzdb_core::ast::AggFunc::Count, None));
        self.groups == 0 && !self.aggs.is_empty() && self.aggs.iter().all(star)
    }

    fn count_only(&self, env: Env<'_>, storage: &dyn Storage) -> Result<Option<u64>> {
        if !self.counts_rows() {
            return Ok(None);
        }
        self.input.count_in_index(&env, storage)
    }

    fn fold_kernel<'a>(
        &'a self,
        q: &BoundQuery,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<(Vec<ResultBatch>, Reservation<'a>)> {
        let mem = Meter::new(env.rc);
        let layout = Layout(&self.positions);
        let mut agg = Aggregator::new(q, &mem);
        // The row positions a batch is folded with, rebuilt only when a batch's length differs
        // from the last one's.
        let mut row_ids: Vec<RowId> = Vec::new();
        for batch in self.input.rows(env, storage)? {
            let batch = batch?;
            let len = batch.len();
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
            mem.check()?;
        }
        let (out, _) = agg.finish()?;
        let mut held = Reservation::new(env.rc);
        if let Some(b) = &out
            && env.rc.metered()
        {
            held.grow(columns_bytes(b.columns(), b.len()))?;
        }
        Ok((out.into_iter().collect(), held))
    }

    fn fold_rows<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<(Vec<ResultBatch>, Reservation<'a>)> {
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let mut index: HashMap<Vec<SqlSetKey>, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
        for batch in self.input.rows(env, storage)? {
            let batch = batch?;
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
                            held.grow(GROUP_BYTES + kb * 2 + self.aggs.len() * 64)?;
                        }
                        index.insert(set, groups.len());
                        groups.push((key, self.aggs.iter().map(AggState::for_plan).collect()));
                        groups.len() - 1
                    }
                };
                for (state, (a, d)) in groups[gid].1.iter_mut().zip(&self.args) {
                    match (a, d) {
                        (None, _) => state.push_star(),
                        (Some(a), None) => state.push(cols[*a].get(i), &mut held)?,
                        (Some(a), Some(d)) => {
                            state.push_string_agg(cols[*a].get(i), cols[*d].get(i), &mut held)?;
                        }
                    }
                }
            }
            env.rc.check_cancel()?;
        }
        if groups.is_empty() && self.groups == 0 {
            groups.push((
                Vec::new(),
                self.aggs.iter().map(AggState::for_plan).collect(),
            ));
        }
        let mut out = Vec::new();
        let mut rest = groups.into_iter().peekable();
        while rest.peek().is_some() {
            let mut cols: Vec<Column> = self
                .types
                .iter()
                .map(|t| Column::with_capacity(*t, select::OUT_BATCH_ROWS))
                .collect();
            for (key, states) in rest.by_ref().take(select::OUT_BATCH_ROWS) {
                let mut row = key;
                for s in states {
                    row.push(s.finish()?);
                }
                for (c, v) in cols.iter_mut().zip(&row) {
                    c.try_push(v)
                        .map_err(|message| Error::InvalidQuery { message })?;
                }
            }
            out.push(ResultBatch::new(cols));
        }
        Ok((out, held))
    }
}
