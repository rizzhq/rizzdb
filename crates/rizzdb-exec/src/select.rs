//! A `SELECT` over at most one base table: its plan (source with an access path, filter,
//! projection, distinct, sort, offset and limit) and the pipeline that runs it (ADR-0078).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::ast::{CmpOp, Order};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{
    Batch, Column, ColumnId, DataType, Error, KeyRange, Result, ResultBatch, SqlSetKey, TableDef,
    TableId, Value,
};
use rizzdb_sql::{BoundFrom, BoundOrderTarget, BoundSelect, TypedExpr};

use crate::expr::{Env, eval_row, expect_bool_condition};
use crate::storage::{Batches, Storage};

/// Rows handed out per output batch of a blocking operator.
const OUT_BATCH_ROWS: usize = 1024;

/// A planned single-table `SELECT`.
#[derive(Clone, Debug)]
pub(crate) struct SelectPlan {
    source: Source,
    filter: Option<TypedExpr>,
    /// The select list, then the `ORDER BY` expressions not in it.
    outputs: Vec<TypedExpr>,
    /// Output types of `outputs`.
    types: Vec<DataType>,
    visible: usize,
    sort: Vec<(usize, Order)>,
    distinct: bool,
    offset: Count,
    limit: Option<Count>,
}

#[derive(Clone, Debug)]
enum Count {
    Const(usize),
    Expr(TypedExpr),
}

#[derive(Clone, Debug)]
enum Source {
    /// One empty row (`SELECT` without `FROM`).
    OneRow,
    Table(Box<TableSource>),
}

#[derive(Clone, Debug)]
struct TableSource {
    table: TableId,
    def: Arc<TableDef>,
    /// The table's live columns, slot `i` reading `slots[i]`.
    slots: Vec<ColumnId>,
    /// The slots the plan reads.
    read: Vec<usize>,
    /// Their columns.
    columns: Vec<ColumnId>,
    path: Path,
}

/// How the scan reaches its rows; the filter is applied to every row it hands out.
#[derive(Clone, Debug)]
enum Path {
    Full,
    /// Primary-key points: the single key column equals each expression.
    PkPoints(Vec<TypedExpr>),
    /// A primary-key range on a key prefix of equalities and one bounded column after it.
    PkRange {
        eq: Vec<TypedExpr>,
        lower: Option<(TypedExpr, bool)>,
        upper: Option<(TypedExpr, bool)>,
    },
}

/// Plans `s`, or `None` when its shape is outside this slice.
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<SelectPlan> {
    if !s.joins.is_empty()
        || !s.ctes.is_empty()
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.unions.is_empty()
        || !s.outer_refs.is_empty()
    {
        return None;
    }
    let mut outputs: Vec<TypedExpr> = s.projections.iter().map(|p| p.expr.clone()).collect();
    let visible = outputs.len();
    let mut sort = Vec::new();
    for o in &s.order_by {
        let pos = match &o.target {
            BoundOrderTarget::OutputSlot(slot) => slot.0,
            BoundOrderTarget::Expr(e) => {
                outputs.push(e.clone());
                outputs.len() - 1
            }
        };
        sort.push((pos, o.order));
    }
    let all = outputs.iter().chain(s.filter.iter());
    let mut exprs: Vec<&TypedExpr> = all.collect();
    exprs.extend(s.limit_expr.iter().chain(s.offset_expr.iter()));
    if !exprs.iter().all(|e| covered(e)) {
        return None;
    }
    let source = match &s.from {
        None => Source::OneRow,
        Some(BoundFrom::Table { table_id, def, .. }) => {
            let slots: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
            let mut read = Vec::new();
            for e in outputs.iter().chain(s.filter.iter()) {
                collect_slots(e, &mut read);
            }
            read.sort_unstable();
            read.dedup();
            let path = choose_path(def, &slots, s.filter.as_ref());
            let columns = read.iter().map(|s| slots[*s]).collect();
            Source::Table(Box::new(TableSource {
                table: *table_id,
                def: def.clone(),
                slots,
                read,
                columns,
                path,
            }))
        }
        Some(_) => return None,
    };
    let mut types: Vec<DataType> = columns.iter().map(|(_, t)| *t).collect();
    types.extend(outputs[visible..].iter().map(expr_type));
    let count = |c: Option<usize>, e: &Option<TypedExpr>| match (c, e) {
        (_, Some(e)) => Some(Count::Expr(e.clone())),
        (Some(n), None) => Some(Count::Const(n)),
        (None, None) => None,
    };
    Some(SelectPlan {
        source,
        filter: s.filter.clone(),
        outputs,
        types,
        visible,
        sort,
        distinct: s.distinct,
        offset: count(s.offset, &s.offset_expr).unwrap_or(Count::Const(0)),
        limit: count(s.limit, &s.limit_expr),
    })
}

fn expr_type(e: &TypedExpr) -> DataType {
    e.data_type().unwrap_or(DataType::Text)
}

/// Whether the evaluator runs `e` here: no aggregate, subquery, correlated or unresolved
/// column, and only functions of `funcs` (not the full-text and JSON-path ones, which are
/// access paths, nor those reading the system catalog).
fn covered(e: &TypedExpr) -> bool {
    let mut ok = true;
    walk(e, |n| match n {
        TypedExpr::Agg { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::UnresolvedColumn(_) => ok = false,
        TypedExpr::Column(b) if b.depth != 0 => ok = false,
        TypedExpr::Func { name, .. } if name != "COALESCE" && !crate::funcs::is_scalar(name) => {
            ok = false;
        }
        _ => {}
    });
    ok
}

/// Calls `f` on `e` and every expression below it, subquery bodies aside; iterative, so a
/// deep tree cannot overflow the stack.
fn walk<'e>(e: &'e TypedExpr, mut f: impl FnMut(&'e TypedExpr)) {
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        f(n);
        n.for_each_child(|c| stack.push(c));
    }
}

fn collect_slots(e: &TypedExpr, out: &mut Vec<usize>) {
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
        {
            out.push(b.slot.0);
        }
    });
}

/// The conjuncts of `filter`.
fn conjuncts(filter: &TypedExpr) -> Vec<&TypedExpr> {
    let mut out = Vec::new();
    let mut stack = vec![filter];
    while let Some(e) = stack.pop() {
        match e {
            TypedExpr::And(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            other => out.push(other),
        }
    }
    out
}

/// A comparison of a table column with a constant or parameter: `(slot, op, value)`, with
/// the operator as seen from the column.
fn column_cmp(e: &TypedExpr) -> Option<(usize, CmpOp, &TypedExpr)> {
    let TypedExpr::Cmp { op, lhs, rhs } = e else {
        return None;
    };
    let is_value = |e: &TypedExpr| matches!(e, TypedExpr::Literal(..) | TypedExpr::Param { .. });
    match (&**lhs, &**rhs) {
        (TypedExpr::Column(b), v) if b.depth == 0 && is_value(v) => Some((b.slot.0, *op, v)),
        (v, TypedExpr::Column(b)) if b.depth == 0 && is_value(v) => {
            Some((b.slot.0, op.flipped(), v))
        }
        _ => None,
    }
}

/// The access path for `filter` over the table: primary-key points or a key range where
/// the conjuncts bound the key, else a full scan.
fn choose_path(def: &TableDef, slots: &[ColumnId], filter: Option<&TypedExpr>) -> Path {
    let Some(filter) = filter else {
        return Path::Full;
    };
    if def.primary_key.is_empty() {
        return Path::Full;
    }
    let cmps: Vec<(usize, CmpOp, &TypedExpr)> = conjuncts(filter)
        .into_iter()
        .filter_map(column_cmp)
        .collect();
    let slot_of = |c: ColumnId| slots.iter().position(|s| *s == c);
    let mut eq = Vec::new();
    let mut bound_col = None;
    for key_col in &def.primary_key {
        let Some(slot) = slot_of(*key_col) else {
            return Path::Full;
        };
        match cmps
            .iter()
            .find(|(s, op, _)| *s == slot && *op == CmpOp::Eq)
        {
            Some((_, _, v)) => eq.push((*v).clone()),
            None => {
                bound_col = Some(slot);
                break;
            }
        }
    }
    if eq.len() == def.primary_key.len() && eq.len() == 1 {
        return Path::PkPoints(eq);
    }
    let mut lower = None;
    let mut upper = None;
    if let Some(slot) = bound_col {
        for (s, op, v) in &cmps {
            if *s != slot {
                continue;
            }
            let v = (*v).clone();
            match op {
                CmpOp::Gt => lower = Some((v, false)),
                CmpOp::Ge => lower = Some((v, true)),
                CmpOp::Lt => upper = Some((v, false)),
                CmpOp::Le => upper = Some((v, true)),
                _ => {}
            }
        }
    }
    if eq.is_empty() && lower.is_none() && upper.is_none() {
        return Path::Full;
    }
    Path::PkRange { eq, lower, upper }
}

impl SelectPlan {
    pub(crate) fn reads_clock(&self) -> bool {
        let mut clock = false;
        for e in self.outputs.iter().chain(self.filter.iter()) {
            walk(e, |n| {
                if let TypedExpr::Func { name, .. } = n
                    && matches!(name.as_str(), "NOW" | "CURRENT_TIMESTAMP" | "CURRENT_DATE")
                {
                    clock = true;
                }
            });
        }
        clock
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        self.sort.is_empty() && (self.limit.is_some() || !matches!(self.offset, Count::Const(0)))
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        match &self.source {
            Source::Table(t) => Some(t.table),
            Source::OneRow => None,
        }
        .into_iter()
    }

    /// The output batches, pulled one at a time.
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let offset = self.count(&self.offset, &env, "OFFSET")?.unwrap_or(0);
        let limit = match &self.limit {
            Some(c) => self.count(c, &env, "LIMIT")?,
            None => None,
        };
        let input = self.open(&env, storage)?;
        let rows = Rows {
            plan: self,
            env,
            input,
            pending: Vec::new(),
            seen: HashSet::new(),
            held: Reservation::new(env.rc),
        };
        if self.sort.is_empty() {
            return Ok(Box::new(Emit {
                rows: Box::new(rows),
                skip: offset,
                left: limit,
                types: &self.types[..self.visible],
            }));
        }
        let sorted = Sorted::new(rows, self)?;
        Ok(Box::new(Emit {
            rows: Box::new(sorted),
            skip: offset,
            left: limit,
            types: &self.types[..self.visible],
        }))
    }

    fn count(&self, c: &Count, env: &Env<'_>, clause: &str) -> Result<Option<usize>> {
        match c {
            Count::Const(n) => Ok(Some(*n)),
            Count::Expr(e) => match eval_row(e, &[], &[], env)? {
                Value::Null => Ok(None),
                Value::Int64(n) => usize::try_from(n)
                    .map(Some)
                    .map_err(|_| Error::InvalidQuery {
                        message: format!("{clause} must not be negative (got {n})"),
                    }),
                other => Err(Error::InvalidQuery {
                    message: format!("{clause} expression must evaluate to Int64, got {other:?}"),
                }),
            },
        }
    }

    /// The source's batches of input rows.
    fn open<'a>(&'a self, env: &Env<'a>, storage: &'a dyn Storage) -> Result<Input<'a>> {
        let Source::Table(t) = &self.source else {
            return Ok(Input::OneRow(true));
        };
        let columns: &'a [ColumnId] = &t.columns;
        let batches: Batches<'a> = match key_read(t, env)? {
            None => storage.scan(t.table, columns, &[])?,
            Some(KeyRead::Nothing) => Box::new(std::iter::empty()),
            Some(KeyRead::Points(keys)) => {
                Box::new(std::iter::once(storage.pk_points(t.table, &keys, columns)))
            }
            Some(KeyRead::Range(range)) => storage.pk_range(t.table, &range, columns)?,
        };
        Ok(Input::Table {
            batches,
            width: t.slots.len(),
            read: &t.read,
        })
    }
}

/// What a key expression gives for key column `pos` of `def`.
enum KeyValue {
    Value(Value),
    /// `NULL`: no key equals it.
    Null,
    /// A value the column's type does not hold: the comparison decides, so the path falls
    /// back to a full scan.
    Foreign,
}

fn key_value(e: &TypedExpr, def: &TableDef, pos: usize, env: &Env<'_>) -> Result<KeyValue> {
    let col = &def.columns[def.primary_key[pos].index()];
    let v = eval_row(e, &[], &[], env)?;
    if v == Value::Null {
        return Ok(KeyValue::Null);
    }
    if col.data_type.admits(&v) {
        return Ok(KeyValue::Value(v));
    }
    Ok(KeyValue::Foreign)
}

/// The rows a key path reads, `None` for a full scan.
enum KeyRead {
    Points(Vec<Value>),
    Range(KeyRange),
    Nothing,
}

fn key_read(t: &TableSource, env: &Env<'_>) -> Result<Option<KeyRead>> {
    let (eq, lower, upper) = match &t.path {
        Path::Full => return Ok(None),
        Path::PkPoints(keys) => {
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                match key_value(k, &t.def, 0, env)? {
                    KeyValue::Value(v) => out.push(v),
                    KeyValue::Null => {}
                    KeyValue::Foreign => return Ok(None),
                }
            }
            return Ok(Some(KeyRead::Points(out)));
        }
        Path::PkRange { eq, lower, upper } => (eq, lower, upper),
    };
    let mut prefix = Vec::with_capacity(eq.len() + 1);
    for (pos, e) in eq.iter().enumerate() {
        match key_value(e, &t.def, pos, env)? {
            KeyValue::Value(v) => prefix.push(v),
            KeyValue::Null => return Ok(Some(KeyRead::Nothing)),
            KeyValue::Foreign => return Ok(None),
        }
    }
    let mut bounds = [Bound::Unbounded, Bound::Unbounded];
    for (i, b) in [lower, upper].into_iter().enumerate() {
        let Some((e, incl)) = b else {
            if !prefix.is_empty() {
                bounds[i] = Bound::Included(prefix.clone());
            }
            continue;
        };
        let v = match key_value(e, &t.def, eq.len(), env)? {
            KeyValue::Value(v) => v,
            KeyValue::Null => return Ok(Some(KeyRead::Nothing)),
            KeyValue::Foreign => return Ok(None),
        };
        let mut p = prefix.clone();
        p.push(v);
        bounds[i] = if *incl {
            Bound::Included(p)
        } else {
            Bound::Excluded(p)
        };
    }
    let range = KeyRange::from_values(&t.def, as_slices(&bounds[0]), as_slices(&bounds[1]))?;
    Ok(Some(if range.is_empty() {
        KeyRead::Nothing
    } else {
        KeyRead::Range(range)
    }))
}

fn as_slices(b: &Bound<Vec<Value>>) -> Bound<&[Value]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

enum Input<'a> {
    OneRow(bool),
    Table {
        batches: Batches<'a>,
        width: usize,
        read: &'a [usize],
    },
}

impl Input<'_> {
    /// The next batch of input rows, each `width` wide with unread slots `NULL`.
    fn next_rows(&mut self) -> Option<Result<Vec<Vec<Value>>>> {
        match self {
            Input::OneRow(left) => std::mem::take(left).then(|| Ok(vec![Vec::new()])),
            Input::Table {
                batches,
                width,
                read,
            } => {
                let batch: Batch = match batches.next()? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                let n = batch.row_ids.len();
                let mut rows = vec![vec![Value::Null; *width]; n];
                for (col, slot) in batch.columns.iter().zip(read.iter()) {
                    for (i, row) in rows.iter_mut().enumerate() {
                        row[*slot] = col.get(i);
                    }
                }
                Some(Ok(rows))
            }
        }
    }
}

/// Filtered and projected rows, distinct when the plan asks, in input order.
struct Rows<'a> {
    plan: &'a SelectPlan,
    env: Env<'a>,
    input: Input<'a>,
    pending: Vec<Vec<Value>>,
    seen: HashSet<Vec<SqlSetKey>>,
    held: Reservation<'a>,
}

trait RowSource {
    /// The next batch of output rows (`outputs` wide); `None` at the end.
    fn next_batch(&mut self) -> Option<Result<Vec<Vec<Value>>>>;
}

impl RowSource for Rows<'_> {
    fn next_batch(&mut self) -> Option<Result<Vec<Vec<Value>>>> {
        loop {
            let input = match self.input.next_rows()? {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            };
            match self.project(input) {
                Ok(out) if out.is_empty() => {}
                other => return Some(other),
            }
        }
    }
}

impl Rows<'_> {
    fn project(&mut self, input: Vec<Vec<Value>>) -> Result<Vec<Vec<Value>>> {
        self.pending.clear();
        let plan = self.plan;
        for row in input {
            self.env.rc.check_cancel()?;
            if let Some(f) = &plan.filter
                && !expect_bool_condition(eval_row(f, &row, &[], &self.env)?, "WHERE")?
            {
                continue;
            }
            let out = plan
                .outputs
                .iter()
                .map(|e| eval_row(e, &row, &[], &self.env))
                .collect::<Result<Vec<_>>>()?;
            if plan.distinct {
                let key: Vec<SqlSetKey> = out[..plan.visible]
                    .iter()
                    .map(|v| SqlSetKey(v.clone()))
                    .collect();
                if self.seen.contains(&key) {
                    continue;
                }
                self.held.grow(row_bytes(&out[..plan.visible]))?;
                self.seen.insert(key);
            }
            self.pending.push(out);
        }
        Ok(std::mem::take(&mut self.pending))
    }
}

fn row_bytes(row: &[Value]) -> usize {
    row.iter().map(value_bytes).sum::<usize>() + 24
}

/// Every row of its input, sorted by the plan's keys (a stable sort keeps input order among
/// equal keys).
struct Sorted<'a> {
    rows: std::vec::IntoIter<Vec<Value>>,
    _held: Reservation<'a>,
}

impl<'a> Sorted<'a> {
    fn new(mut input: Rows<'a>, plan: &'a SelectPlan) -> Result<Self> {
        let mut held = Reservation::new(input.env.rc);
        let mut all = Vec::new();
        while let Some(batch) = input.next_batch() {
            for row in batch? {
                held.grow(row_bytes(&row))?;
                all.push(row);
            }
        }
        input.env.rc.check_cancel()?;
        all.sort_by(|a, b| {
            for (pos, order) in &plan.sort {
                let o = cmp_order(&a[*pos], &b[*pos], *order);
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        });
        Ok(Self {
            rows: all.into_iter(),
            _held: held,
        })
    }
}

impl RowSource for Sorted<'_> {
    fn next_batch(&mut self) -> Option<Result<Vec<Vec<Value>>>> {
        let batch: Vec<Vec<Value>> = self.rows.by_ref().take(OUT_BATCH_ROWS).collect();
        (!batch.is_empty()).then_some(Ok(batch))
    }
}

/// The order of two values of one sort key: `NULL` by the key's `NULLS` placement, others
/// by SQL comparison.
pub(crate) fn cmp_order(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) if order.nulls_first() => Ordering::Less,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) if order.nulls_first() => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (x, y) => {
            let ord = x.sql_cmp_mixed(y).ok().flatten().unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
    }
}

/// The visible columns of rows after the offset, up to the limit.
struct Emit<'a> {
    rows: Box<dyn RowSource + 'a>,
    skip: usize,
    left: Option<usize>,
    types: &'a [DataType],
}

impl Iterator for Emit<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.left == Some(0) {
                return None;
            }
            let mut rows = match self.rows.next_batch()? {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            };
            let skipped = self.skip.min(rows.len());
            self.skip -= skipped;
            rows.drain(..skipped);
            if let Some(left) = &mut self.left {
                rows.truncate(*left);
                *left -= rows.len();
            }
            if rows.is_empty() {
                continue;
            }
            let mut cols: Vec<Column> = self
                .types
                .iter()
                .map(|t| Column::with_capacity(*t, rows.len()))
                .collect();
            for row in &rows {
                for (c, v) in cols.iter_mut().zip(row) {
                    if let Err(message) = c.try_push(v) {
                        return Some(Err(Error::InvalidQuery { message }));
                    }
                }
            }
            return Some(Ok(ResultBatch::new(cols)));
        }
    }
}
