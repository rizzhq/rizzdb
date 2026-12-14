//! Joins planned from the bound statement (`ADR-0068`): a left-deep chain over the `FROM`
//! clause's tables, each join a hash join on equality keys with a residual bound expression.
//!
//! - A `WHERE` conjunct runs where its columns first exist. On one table that no `LEFT JOIN`
//!   null-supplies, it runs in that table's scan, lowered to the planner's filter where it can
//!   be, so the scan keeps its index and key-range paths. Otherwise it becomes part of an inner
//!   join's `ON` or a filter after a join. An `ON` conjunct on the joined table alone runs in
//!   that table's scan.
//! - Only the columns something reads are scanned and carried.
//! - The first join picks its sides. A side keyed on the join column (by its primary key or an
//!   index) is read by the other side's keys when that side is small. Otherwise the larger side
//!   streams and the other is hashed. Every later join hashes its table, and the joined rows
//!   stream through.
//! - Build sides are charged to the query pool, and every streamed batch polls cancellation.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

use rizzdb_core::ast::InList;
use rizzdb_core::{
    Column, ColumnId, ColumnVec, DataType, Error, IndexKind, Result, ResultBatch, SqlSetKey,
    TableDef, TableId, Value,
};
use rizzdb_sql::{
    BindMode, BindScope, BoundFrom, BoundOrderTarget, BoundSelect, ColumnBinding, ScopeId, SlotId,
    TypedExpr,
};

use super::parser::SelectStmt;
use super::vec_expr::{CompiledExpr, compile_typed_expr, eval_column, filter_batch};
use crate::ast::{BoundExpr, BoundQuery};
use crate::kernels::FxHasher;
use crate::reader::Reader;
use crate::{CmpOp, JoinKind, ResultSet};

/// A side of at most this many rows passes its keys to the other side's scan.
const KEY_LOOKUP_MAX_KEYS: usize = 1024;

type Fx = BuildHasherDefault<FxHasher>;

/// No build row: a `LEFT JOIN`'s `NULL` side.
const NONE: usize = usize::MAX;

pub(super) fn column(slot: usize, data_type: DataType) -> TypedExpr {
    TypedExpr::Column(ColumnBinding {
        scope: ScopeId(0),
        slot: SlotId(slot),
        depth: 0,
        data_type,
    })
}

fn conjuncts(e: TypedExpr, out: &mut Vec<TypedExpr>) {
    match e {
        TypedExpr::And(a, b) => {
            conjuncts(*a, out);
            conjuncts(*b, out);
        }
        other => out.push(other),
    }
}

fn and_all(mut parts: Vec<TypedExpr>) -> Option<TypedExpr> {
    let mut acc = parts.pop()?;
    while let Some(p) = parts.pop() {
        acc = TypedExpr::And(Box::new(p), Box::new(acc));
    }
    Some(acc)
}

/// Adds the depth-0 slots `e` reads to `out`; `false` when a row alone cannot compute it (a
/// subquery, outer reference, parameter, aggregate or unresolved name).
pub(super) fn slots(e: &TypedExpr, out: &mut Vec<usize>) -> bool {
    match e {
        TypedExpr::Column(b) => {
            out.push(b.slot.0);
            b.depth == 0
        }
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::Param { .. }
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Agg { .. } => false,
        _ => {
            let mut ok = true;
            e.for_each_child(|c| ok &= slots(c, out));
            ok
        }
    }
}

/// `e` with every slot `s` read as `f(s)`.
pub(super) fn map_slots(e: &TypedExpr, f: &dyn Fn(usize) -> usize) -> TypedExpr {
    fn go(e: &mut TypedExpr, f: &dyn Fn(usize) -> usize) {
        if let TypedExpr::Column(b) = e {
            b.slot = SlotId(f(b.slot.0));
            return;
        }
        e.for_each_child_mut(|c| go(c, f));
    }
    let mut e = e.clone();
    go(&mut e, f);
    e
}

/// `e` as a planner operand: a column of the table or a constant.
fn lower_operand(e: &TypedExpr, cols: &[ColumnId]) -> Option<BoundExpr> {
    match e {
        TypedExpr::Column(b) => Some(BoundExpr::Column(cols[b.slot.0], b.data_type)),
        TypedExpr::Literal(v, _) => Some(BoundExpr::Literal(v.clone())),
        _ => None,
    }
}

/// `e` as a planner predicate over the table's columns (`cols` by slot), when it is one the
/// planner evaluates the same way: comparisons of one type, `IS NULL`, `LIKE` and their
/// `AND` / `OR` / `NOT`.
fn lower_pred(e: &TypedExpr, cols: &[ColumnId]) -> Option<BoundExpr> {
    Some(match e {
        TypedExpr::Cmp { op, lhs, rhs } => {
            let (l, r) = (lower_operand(lhs, cols)?, lower_operand(rhs, cols)?);
            match (l.data_type(), r.data_type()) {
                (Some(a), Some(b)) if a == b => {}
                _ => return None,
            }
            BoundExpr::Cmp(*op, Box::new(l), Box::new(r))
        }
        TypedExpr::And(a, b) => BoundExpr::And(
            Box::new(lower_pred(a, cols)?),
            Box::new(lower_pred(b, cols)?),
        ),
        TypedExpr::Or(a, b) => BoundExpr::Or(
            Box::new(lower_pred(a, cols)?),
            Box::new(lower_pred(b, cols)?),
        ),
        TypedExpr::Not(a) => BoundExpr::Not(Box::new(lower_pred(a, cols)?)),
        TypedExpr::IsNull(a) => BoundExpr::IsNull(Box::new(lower_operand(a, cols)?)),
        TypedExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let (x, p) = (lower_operand(expr, cols)?, lower_operand(pattern, cols)?);
            if x.data_type() != Some(DataType::Text) || p.data_type() != Some(DataType::Text) {
                return None;
            }
            BoundExpr::Like {
                expr: Box::new(x),
                pattern: Box::new(p),
                negated: *negated,
            }
        }
        _ => return None,
    })
}

/// One table of the `FROM` clause.
struct Leaf {
    table: TableId,
    def: std::sync::Arc<TableDef>,
    /// The table column of each slot (its live columns).
    cols: Vec<ColumnId>,
    types: Vec<DataType>,
    /// Conjuncts over the slots that run in the scan.
    pushed: Vec<TypedExpr>,
    /// The slots carried out of the scan, ascending.
    carried: Vec<usize>,
    rows: Option<u64>,
}

impl Leaf {
    fn new(reader: &impl Reader, table: TableId, def: &std::sync::Arc<TableDef>) -> Self {
        let (cols, types) = def.live_columns().map(|(c, d)| (c, d.data_type)).unzip();
        Self {
            table,
            def: def.clone(),
            cols,
            types,
            pushed: Vec::new(),
            carried: Vec::new(),
            rows: reader.table_rows_estimate(table),
        }
    }

    fn schema(&self) -> Vec<(String, DataType)> {
        self.cols
            .iter()
            .zip(&self.types)
            .map(|(c, t)| (self.def.columns[c.index()].name.clone(), *t))
            .collect()
    }

    /// Whether reads by values of `slot` are key reads: it is the one-column primary key or
    /// leads an index.
    fn keyed(&self, reader: &impl Reader, slot: usize) -> bool {
        let col = self.cols[slot];
        self.def.primary_key == [col]
            || reader
                .indexes_of(self.table)
                .iter()
                .any(|ix| match &ix.kind {
                    IndexKind::Ordered { columns, .. } => columns.first() == Some(&col),
                    IndexKind::Bitmap { columns } => {
                        matches!(columns.as_slice(), [c] if c.column == col && c.bands.is_none())
                    }
                    _ => false,
                })
    }

    fn carried_pos(&self, slot: usize) -> usize {
        self.carried
            .binary_search(&slot)
            .expect("a read slot is carried")
    }

    /// Whether the planner evaluates every pushed conjunct (so its order and limit apply to the
    /// filtered rows).
    fn all_lowered(&self) -> bool {
        self.pushed
            .iter()
            .all(|c| lower_pred(c, &self.cols).is_some())
    }

    /// The scan, with `extra` added to the planner's filter, ordered by `order` (slots) and
    /// limited to `limit` rows (both need [`Leaf::all_lowered`]). `None` when a conjunct does
    /// not compile.
    fn scan(
        &self,
        reader: &impl Reader,
        extra: Option<BoundExpr>,
        order: &[(usize, rizzdb_core::ast::Order)],
        limit: Option<usize>,
    ) -> Result<Option<LeafScan>> {
        let mut lowered = Vec::new();
        let mut rest = Vec::new();
        for c in &self.pushed {
            match lower_pred(c, &self.cols) {
                Some(b) => lowered.push(b),
                None => rest.push(c),
            }
        }
        lowered.extend(extra);
        let mut scanned = self.carried.clone();
        for c in &rest {
            slots(c, &mut scanned);
        }
        scanned.sort_unstable();
        scanned.dedup();
        let pos = |s: usize| scanned.binary_search(&s).expect("scanned");
        let filter = match and_all(rest.iter().map(|c| map_slots(c, &pos)).collect()) {
            Some(e) => match compile_typed_expr(&e) {
                Some(c) => Some(c),
                None => return Ok(None),
            },
            None => None,
        };
        let keep = (scanned.len() != self.carried.len())
            .then(|| self.carried.iter().map(|&s| pos(s)).collect());
        let output = scanned
            .iter()
            .map(|&s| {
                (
                    self.def.columns[self.cols[s].index()].name.clone(),
                    self.types[s],
                )
            })
            .collect();
        let query = BoundQuery {
            filter: crate::rewrite::combine_conjuncts(lowered).map(crate::rewrite::simplify_expr),
            select: scanned.iter().map(|&s| self.cols[s]).collect(),
            group_by: Vec::new(),
            aggs: Vec::new(),
            order_by: order.iter().map(|&(s, o)| (pos(s), o)).collect(),
            limit,
            output,
        };
        let plan = crate::plan::plan_bound(reader, self.table, self.def.clone(), query, None)?;
        Ok(Some(LeafScan { plan, filter, keep }))
    }

    /// `slot IN (keys)` for the planner, from the distinct non-`NULL` values of `cols`
    /// (`None`: there is none).
    fn key_list(&self, slot: usize, cols: &[&Column]) -> Option<BoundExpr> {
        let mut seen = std::collections::HashSet::new();
        let mut values = Vec::new();
        for col in cols {
            for i in 0..col.len() {
                let v = col.get(i);
                if v != Value::Null && seen.insert(SqlSetKey(v.clone())) {
                    values.push(v);
                }
            }
        }
        (!values.is_empty()).then(|| {
            BoundExpr::InList(Arc::new(InList::new(
                self.cols[slot],
                self.types[slot],
                values,
            )))
        })
    }

    fn carried_types(&self) -> Vec<DataType> {
        self.carried.iter().map(|&s| self.types[s]).collect()
    }
}

/// A table's planned scan: its batches carry the leaf's carried slots.
struct LeafScan {
    plan: crate::plan::Plan,
    /// The pushed conjuncts the planner does not evaluate.
    filter: Option<CompiledExpr>,
    /// The carried columns among the scanned ones (`None`: all of them).
    keep: Option<Vec<usize>>,
}

impl LeafScan {
    fn stream(
        &self,
        reader: &impl Reader,
        sink: &mut dyn FnMut(ResultBatch) -> Result<()>,
    ) -> Result<()> {
        let mut each = |rb: ResultBatch| -> Result<()> {
            crate::budget::check_cancel()?;
            let rb = match &self.filter {
                Some(f) => match filter_batch(rb, f)? {
                    Some(b) => b,
                    None => return Ok(()),
                },
                None => rb,
            };
            if rb.is_empty() {
                return Ok(());
            }
            let rb = match &self.keep {
                Some(k) => ResultBatch::new(k.iter().map(|&i| rb.columns()[i].clone()).collect()),
                None => rb,
            };
            sink(rb)
        };
        if self.plan.query.order_by.is_empty() {
            return crate::exec::run_each(reader, &self.plan, each);
        }
        // An ordered scan sorts before its first batch.
        let ctx = crate::ExecCtx::current();
        for rb in crate::run_with_ctx(reader, &self.plan, &ctx)?.into_batches() {
            each(rb)?;
        }
        Ok(())
    }

    /// Every batch, charged to `guard`.
    fn collect(
        &self,
        reader: &impl Reader,
        guard: &mut crate::budget::BudgetGuard,
    ) -> Result<Vec<ResultBatch>> {
        let mut out = Vec::new();
        self.stream(reader, &mut |rb| {
            guard.reserve(crate::budget::columns_bytes(rb.columns(), rb.len()))?;
            out.push(rb);
            Ok(())
        })?;
        Ok(out)
    }
}

/// `batches` as one set of columns of `types`.
fn concat(batches: Vec<ResultBatch>, types: &[DataType]) -> (Vec<Column>, usize) {
    let mut it = batches.into_iter();
    let Some(first) = it.next() else {
        return (types.iter().map(|t| Column::empty(*t)).collect(), 0);
    };
    let mut cols = first.into_columns();
    for rb in it {
        for (c, src) in cols.iter_mut().zip(rb.columns()) {
            c.append(src, 0..src.len());
        }
    }
    let len = cols[0].len();
    (cols, len)
}

/// The `i64` of row `i` of an `i64`-backed column (`None` for `NULL`).
fn i64_at(col: &Column, i: usize) -> Option<i64> {
    if !col.validity()[i] {
        return None;
    }
    match col.data() {
        ColumnVec::Int64(v) => Some(v[i]),
        _ => match col.get(i).physical() {
            rizzdb_core::Physical::I64(x) => Some(x),
            _ => None,
        },
    }
}

/// Build rows grouped by key: group `g`'s rows are `rows[start[g]..start[g + 1]]`.
struct Groups<K> {
    map: HashMap<K, u32, Fx>,
    start: Vec<usize>,
    rows: Vec<usize>,
}

impl<K: std::hash::Hash + Eq> Groups<K> {
    /// Groups the rows `0..len` by `key` (`None`: the row has no key).
    fn new(len: usize, mut key: impl FnMut(usize) -> Option<K>) -> Result<Self> {
        let mut map: HashMap<K, u32, Fx> = HashMap::with_capacity_and_hasher(len, Fx::default());
        let mut group = vec![u32::MAX; len];
        let mut counts: Vec<usize> = Vec::new();
        for (i, g) in group.iter_mut().enumerate() {
            if i & 0xfff == 0 {
                crate::budget::check_cancel()?;
            }
            if let Some(k) = key(i) {
                let next = u32::try_from(counts.len()).expect("fewer groups than rows");
                let id = *map.entry(k).or_insert(next);
                if id == next {
                    counts.push(0);
                }
                counts[id as usize] += 1;
                *g = id;
            }
        }
        let mut start = Vec::with_capacity(counts.len() + 1);
        let mut at = 0;
        for c in &counts {
            start.push(at);
            at += c;
        }
        start.push(at);
        let mut fill = start.clone();
        let mut rows = vec![0usize; at];
        for (i, &g) in group.iter().enumerate() {
            if g != u32::MAX {
                rows[fill[g as usize]] = i;
                fill[g as usize] += 1;
            }
        }
        Ok(Self { map, start, rows })
    }

    fn get<Q>(&self, k: &Q) -> &[usize]
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        match self.map.get(k) {
            Some(&g) => &self.rows[self.start[g as usize]..self.start[g as usize + 1]],
            None => &[],
        }
    }

    fn bytes(&self) -> usize {
        let w = std::mem::size_of::<usize>();
        self.map.len() * (std::mem::size_of::<K>() + 8) + (self.start.len() + self.rows.len()) * w
    }
}

/// The build rows by key (`NULL` keys are left out).
enum KeyTable {
    /// No key: every row matches.
    All(Vec<usize>),
    /// One key of an `i64`-backed type.
    I64(Groups<i64>),
    /// One `i64` key with one row a value and the values close together: the row of `lo + i`
    /// at `rows[i]` ([`NONE`] for none).
    Dense {
        lo: i64,
        rows: Vec<usize>,
    },
    Values(Groups<Vec<SqlSetKey>>),
}

impl KeyTable {
    fn new(keys: &[&Column], len: usize) -> Result<Self> {
        if keys.is_empty() {
            return Ok(Self::All((0..len).collect()));
        }
        if let [key] = keys
            && key.data_type().physical() == rizzdb_core::PhysicalType::I64
        {
            let groups = Groups::new(len, |i| i64_at(key, i))?;
            return Ok(Self::dense(&groups).unwrap_or(Self::I64(groups)));
        }
        Ok(Self::Values(Groups::new(len, |i| {
            let mut key = Vec::with_capacity(keys.len());
            for col in keys {
                let v = col.get(i);
                if v == Value::Null {
                    return None;
                }
                key.push(SqlSetKey(v));
            }
            Some(key)
        })?))
    }

    fn dense(groups: &Groups<i64>) -> Option<Self> {
        let lo = *groups.map.keys().min()?;
        let hi = *groups.map.keys().max()?;
        let span = usize::try_from(i128::from(hi) - i128::from(lo)).ok()?;
        if span >= groups.map.len().saturating_mul(4) || groups.rows.len() != groups.map.len() {
            return None;
        }
        let mut rows = vec![NONE; span + 1];
        for (k, &g) in &groups.map {
            rows[usize::try_from(i128::from(*k) - i128::from(lo)).ok()?] =
                groups.rows[groups.start[g as usize]];
        }
        Some(Self::Dense { lo, rows })
    }

    /// Bytes beyond the build columns.
    fn bytes(&self) -> usize {
        match self {
            Self::All(r) | Self::Dense { rows: r, .. } => r.len() * std::mem::size_of::<usize>(),
            Self::I64(g) => g.bytes(),
            Self::Values(g) => g.bytes(),
        }
    }

    /// The build rows of `i64` key `k`.
    fn get_i64<'a>(&'a self, k: i64, one: &'a mut [usize; 1]) -> &'a [usize] {
        match self {
            Self::I64(g) => g.get(&k),
            Self::Dense { lo, rows } => {
                let row = k
                    .checked_sub(*lo)
                    .and_then(|d| usize::try_from(d).ok())
                    .and_then(|d| rows.get(d).copied())
                    .unwrap_or(NONE);
                if row == NONE {
                    &[]
                } else {
                    one[0] = row;
                    &one[..]
                }
            }
            Self::All(rows) => rows,
            Self::Values(_) => unreachable!("an i64 key table"),
        }
    }

    /// The build rows matching probe row `i` of `keys`.
    fn get<'a>(&'a self, keys: &[&Column], i: usize, one: &'a mut [usize; 1]) -> &'a [usize] {
        match self {
            Self::All(rows) => rows,
            Self::I64(_) | Self::Dense { .. } => match i64_at(keys[0], i) {
                Some(k) => self.get_i64(k, one),
                None => &[],
            },
            Self::Values(g) => {
                let mut key = Vec::with_capacity(keys.len());
                for col in keys {
                    let v = col.get(i);
                    if v == Value::Null {
                        return &[];
                    }
                    key.push(SqlSetKey(v));
                }
                g.get(&key)
            }
        }
    }
}

/// Looks up the build rows of each probe row of `keys`.
struct Prober<'a> {
    table: &'a KeyTable,
    keys: Vec<&'a Column>,
    /// The probe key's values when it is one valid-checked `Int64` column of an `i64` table.
    ints: Option<(&'a [i64], &'a [bool])>,
    one: [usize; 1],
}

impl<'a> Prober<'a> {
    fn new(table: &'a KeyTable, keys: Vec<&'a Column>) -> Self {
        let ints = match (table, keys.as_slice()) {
            (KeyTable::I64(_) | KeyTable::Dense { .. }, [k]) => match k.data() {
                ColumnVec::Int64(v) => Some((v.as_slice(), k.validity())),
                _ => None,
            },
            _ => None,
        };
        Self {
            table,
            keys,
            ints,
            one: [0],
        }
    }

    fn rows(&mut self, i: usize) -> &[usize] {
        match self.ints {
            Some((v, valid)) => {
                if valid[i] {
                    self.table.get_i64(v[i], &mut self.one)
                } else {
                    &[]
                }
            }
            None => self.table.get(&self.keys, i, &mut self.one),
        }
    }
}

/// A hashed side.
struct Build {
    cols: Vec<Column>,
    len: usize,
    table: KeyTable,
}

impl Build {
    fn new(
        cols: Vec<Column>,
        len: usize,
        keys: &[usize],
        guard: &mut crate::budget::BudgetGuard,
    ) -> Result<Self> {
        let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::JoinBuild);
        rizzdb_core::profile::count(rizzdb_core::profile::Counter::JoinBuildRows, len as u64);
        let key_cols: Vec<&Column> = keys.iter().map(|&k| &cols[k]).collect();
        let table = KeyTable::new(&key_cols, len)?;
        guard.reserve(table.bytes())?;
        Ok(Self { cols, len, table })
    }
}

/// One join of the chain.
struct Step {
    kind: JoinKind,
    /// The key columns of a probe batch.
    probe_keys: Vec<usize>,
    /// The key slots of the joined table.
    build_keys: Vec<usize>,
    /// The rest of `ON`, over `[outer..., joined table...]`.
    residual: Option<CompiledExpr>,
    /// `WHERE` conjuncts that run after this join.
    after: Option<CompiledExpr>,
}

/// A step's hashed side.
struct Hashed {
    build: Build,
    /// The build side is the first table and the probe side the second (an inner join whose
    /// second table streams).
    swapped: bool,
}

/// Probe pairs a joined batch holds at most (one probe row's matches may pass it).
const CHUNK_PAIRS: usize = 4096;

fn gather(col: &Column, rows: &[usize]) -> Column {
    if !rows.contains(&NONE) {
        return col.gather(rows);
    }
    let mut out = Column::with_capacity(col.data_type(), rows.len());
    for &r in rows {
        if r == NONE {
            out.push(&Value::Null);
        } else {
            out.push_from(col, r);
        }
    }
    out
}

/// The joined columns of the pairs `(probe row, build row)`.
fn pair_columns(h: &Hashed, batch: &ResultBatch, pi: &[usize], bi: &[usize]) -> Vec<Column> {
    let whole = pi.len() == batch.len() && pi.iter().enumerate().all(|(i, &p)| i == p);
    let probe = batch
        .columns()
        .iter()
        .map(|c| if whole { c.clone() } else { gather(c, pi) });
    let build = h.build.cols.iter().map(|c| gather(c, bi));
    if h.swapped {
        build.chain(probe).collect()
    } else {
        probe.chain(build).collect()
    }
}

/// Keeps the pairs whose residual is true.
fn keep_residual(
    step: &Step,
    h: &Hashed,
    batch: &ResultBatch,
    pi: &mut Vec<usize>,
    bi: &mut Vec<usize>,
) -> Result<()> {
    let Some(res) = &step.residual else {
        return Ok(());
    };
    if pi.is_empty() {
        return Ok(());
    }
    let cand = ResultBatch::new(pair_columns(h, batch, pi, bi));
    let mask = eval_column(res, &cand)?;
    let ColumnVec::Bool(bits) = mask.data() else {
        return Err(Error::InvalidQuery {
            message: format!(
                "JOIN ON condition must be boolean, found {:?}",
                mask.data_type()
            ),
        });
    };
    let valid = mask.validity();
    let mut k = 0;
    for j in 0..pi.len() {
        if valid[j] && bits[j] {
            pi[k] = pi[j];
            bi[k] = bi[j];
            k += 1;
        }
    }
    pi.truncate(k);
    bi.truncate(k);
    Ok(())
}

/// Joins one probe batch, handing the joined rows to `out` in chunks of about
/// [`CHUNK_PAIRS`].
fn probe(
    step: &Step,
    h: &Hashed,
    batch: &ResultBatch,
    out: &mut dyn FnMut(ResultBatch) -> Result<()>,
) -> Result<()> {
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::JoinProbe);
    let n = batch.len();
    rizzdb_core::profile::count(rizzdb_core::profile::Counter::JoinProbeRows, n as u64);
    let keys: Vec<&Column> = step
        .probe_keys
        .iter()
        .map(|&p| &batch.columns()[p])
        .collect();
    let mut prober = Prober::new(&h.build.table, keys);
    let mut pi: Vec<usize> = Vec::new();
    let mut bi: Vec<usize> = Vec::new();
    let mut start = 0;
    let emit = |cols: Vec<Column>, out: &mut dyn FnMut(ResultBatch) -> Result<()>| {
        let b = ResultBatch::new(cols);
        if b.is_empty() { Ok(()) } else { out(b) }
    };
    if matches!(step.kind, JoinKind::Semi | JoinKind::Anti) {
        let want = step.kind == JoinKind::Semi;
        let mut rows: Vec<usize> = Vec::new();
        if step.residual.is_none() {
            for i in 0..n {
                if prober.rows(i).is_empty() != want {
                    rows.push(i);
                }
            }
        } else {
            let mut hit = vec![false; n];
            for i in 0..n {
                for &r in prober.rows(i) {
                    pi.push(i);
                    bi.push(r);
                }
                if pi.len() >= CHUNK_PAIRS || i + 1 == n {
                    crate::budget::check_cancel()?;
                    keep_residual(step, h, batch, &mut pi, &mut bi)?;
                    for &p in &pi {
                        hit[p] = true;
                    }
                    pi.clear();
                    bi.clear();
                }
            }
            rows.extend((0..n).filter(|&i| hit[i] == want));
        }
        if rows.len() == n {
            return out(batch.clone());
        }
        return emit(
            batch.columns().iter().map(|c| c.gather(&rows)).collect(),
            out,
        );
    }
    for i in 0..n {
        for &r in prober.rows(i) {
            pi.push(i);
            bi.push(r);
        }
        if pi.len() < CHUNK_PAIRS && i + 1 < n {
            continue;
        }
        crate::budget::check_cancel()?;
        keep_residual(step, h, batch, &mut pi, &mut bi)?;
        if step.kind == JoinKind::Left {
            // Each probe row of the chunk: its kept pairs, else itself with NULLs.
            let mut lo = Vec::with_capacity(pi.len());
            let mut ro = Vec::with_capacity(pi.len());
            let mut p = 0;
            for row in start..=i {
                let at = lo.len();
                while p < pi.len() && pi[p] == row {
                    lo.push(row);
                    ro.push(bi[p]);
                    p += 1;
                }
                if lo.len() == at {
                    lo.push(row);
                    ro.push(NONE);
                }
            }
            pi = lo;
            bi = ro;
        }
        if !pi.is_empty() {
            emit(pair_columns(h, batch, &pi, &bi), out)?;
        }
        pi.clear();
        bi.clear();
        start = i + 1;
    }
    Ok(())
}

/// Where the first rows come from.
enum Source {
    Scan(Box<LeafScan>),
    Batches(Vec<ResultBatch>),
    /// An inner or semi join with an empty build side: no row.
    Empty,
}

/// One join as bound, before planning.
struct Join {
    kind: JoinKind,
    /// The namespace width before it: the joined table's `ON` slots start here.
    width: usize,
    on: Vec<TypedExpr>,
    after: Vec<TypedExpr>,
}

/// How a planned tree reads its tables.
enum Mode {
    /// Each join's table is hashed; the first rows stream through.
    Hashed { source: Source, hashed: Vec<Hashed> },
    /// `ORDER BY` the first table's columns with a `LIMIT`, every join yielding at most one row
    /// a row: the first table is read in order a window at a time, and each join reads its
    /// table by the window's keys. The window doubles until it yields `want` rows or the
    /// table ends.
    Window {
        order: Vec<(usize, rizzdb_core::ast::Order)>,
        want: usize,
    },
}

/// A planned join of a statement's `FROM` clause, producing its `outputs`.
pub(super) struct JoinTree {
    leaves: Vec<Leaf>,
    steps: Vec<Step>,
    mode: Mode,
    outputs: Vec<CompiledExpr>,
    names: Vec<String>,
    _guard: crate::budget::BudgetGuard,
}

/// `leaf`'s rows (with `extra` in its filter) hashed on `keys`.
fn build_leaf(
    reader: &impl Reader,
    leaf: &Leaf,
    keys: &[usize],
    extra: Option<BoundExpr>,
    guard: &mut crate::budget::BudgetGuard,
) -> Result<Option<Build>> {
    let Some(scan) = leaf.scan(reader, extra, &[], None)? else {
        return Ok(None);
    };
    let (cols, len) = concat(scan.collect(reader, guard)?, &leaf.carried_types());
    let pos: Vec<usize> = keys.iter().map(|&k| leaf.carried_pos(k)).collect();
    Build::new(cols, len, &pos, guard).map(Some)
}

/// `leaf`'s rows whose key is among `keys` (none when it holds no key value), hashed.
fn build_by_keys(
    reader: &impl Reader,
    leaf: &Leaf,
    build_keys: &[usize],
    keys: &[&Column],
    guard: &mut crate::budget::BudgetGuard,
) -> Result<Option<Build>> {
    match leaf.key_list(build_keys[0], keys) {
        Some(list) => build_leaf(reader, leaf, build_keys, Some(list), guard),
        None => {
            let (cols, len) = concat(Vec::new(), &leaf.carried_types());
            let pos: Vec<usize> = build_keys.iter().map(|&k| leaf.carried_pos(k)).collect();
            Build::new(cols, len, &pos, guard).map(Some)
        }
    }
}

fn is_semi(kind: JoinKind) -> bool {
    matches!(kind, JoinKind::Semi | JoinKind::Anti)
}

/// How the first join reads its sides.
#[derive(PartialEq)]
enum First {
    /// The first table streams; the second is hashed.
    Normal,
    /// The second table streams; the first is hashed (inner joins).
    Swapped,
    /// The first table is read first, and its keys select the second table's rows.
    DriveLeft,
    /// The second table is read first, and its keys select the first table's rows (inner
    /// joins).
    DriveRight,
}

impl JoinTree {
    /// Plans `bound`'s `FROM` clause and `WHERE` with each batch producing `outputs` (over the
    /// statement's input slots). `None` when a side is not a table or an expression reads
    /// something other than the joined row.
    pub(super) fn plan(
        reader: &impl Reader,
        bound: &BoundSelect,
        outputs: &[TypedExpr],
    ) -> Result<Option<Self>> {
        Self::plan_ordered(reader, bound, outputs, None)
    }

    /// [`JoinTree::plan`] for a statement ordered by `window.0` with `window.1` rows wanted:
    /// a window plan ([`Mode::Window`]) when it qualifies, whose output is in that order.
    pub(super) fn plan_ordered(
        reader: &impl Reader,
        bound: &BoundSelect,
        outputs: &[TypedExpr],
        window: Option<(&[(TypedExpr, rizzdb_core::ast::Order)], usize)>,
    ) -> Result<Option<Self>> {
        let Some(shape) = Shape::new(reader, bound, outputs, window)? else {
            return Ok(None);
        };
        if super::ANALYZE_PLANS.with(|p| p.borrow().is_some()) {
            let text = shape.explain(reader)?;
            super::ANALYZE_PLANS.with(|p| {
                if let Some(plans) = p.borrow_mut().as_mut() {
                    plans.push(text);
                }
            });
        }
        Self::build(reader, shape)
    }
}

/// A join tree as placed: each conjunct where it runs and each join's keys, before any table
/// is read.
struct Shape {
    leaves: Vec<Leaf>,
    steps: Vec<Step>,
    keys: Vec<Vec<(usize, usize)>>,
    /// `table.column = table.column` of each join's keys.
    key_text: Vec<Vec<String>>,
    outputs: Vec<CompiledExpr>,
    /// The window plan's first-table order and wanted rows, when it qualifies.
    window: Option<(Vec<(usize, rizzdb_core::ast::Order)>, usize)>,
}

impl Shape {
    fn new(
        reader: &impl Reader,
        bound: &BoundSelect,
        outputs: &[TypedExpr],
        window: Option<(&[(TypedExpr, rizzdb_core::ast::Order)], usize)>,
    ) -> Result<Option<Self>> {
        let Some(BoundFrom::Table {
            table_id,
            def,
            qualifier,
        }) = &bound.from
        else {
            return Ok(None);
        };
        let mut leaves = vec![Leaf::new(reader, *table_id, def)];
        let mut ns = BindScope::new(ScopeId(0));
        ns.push_item(Some(qualifier.clone()), &leaves[0].schema())?;
        // The leaf and its slot of each namespace slot.
        let mut owner: Vec<(usize, usize)> = (0..leaves[0].cols.len()).map(|s| (0, s)).collect();
        let mut offset = vec![0usize];
        let mut joins = Vec::with_capacity(bound.joins.len());
        for bj in &bound.joins {
            let BoundFrom::Table {
                table_id,
                def,
                qualifier,
            } = &bj.right
            else {
                return Ok(None);
            };
            let leaf = Leaf::new(reader, *table_id, def);
            let width = owner.len();
            let joined = ns.push_join(Some(qualifier.clone()), &leaf.schema(), bj.natural)?;
            let mut on = Vec::new();
            for &(l, r) in &joined.natural_pairs {
                let (ll, ls) = owner[l];
                on.push(rizzdb_sql::TypeCoercer::coerce_expr(TypedExpr::Cmp {
                    op: CmpOp::Eq,
                    lhs: Box::new(column(l, leaves[ll].types[ls])),
                    rhs: Box::new(column(r, leaf.types[r - width])),
                }));
            }
            ns.close_join(bj.kind, &joined);
            if let Some(e) = &bj.on {
                conjuncts(e.clone(), &mut on);
            }
            let k = leaves.len();
            if is_semi(bj.kind) {
                offset.push(NONE);
            } else {
                offset.push(width);
                owner.extend((0..leaf.cols.len()).map(|s| (k, s)));
            }
            joins.push(Join {
                kind: bj.kind,
                width,
                on,
                after: Vec::new(),
            });
            leaves.push(leaf);
        }
        if joins.is_empty() {
            return Ok(None);
        }
        // `WHERE`: each conjunct where its columns first exist.
        let mut parts = Vec::new();
        if let Some(f) = &bound.filter {
            conjuncts(f.clone(), &mut parts);
        }
        for c in parts {
            let mut s = Vec::new();
            if !slots(&c, &mut s) {
                return Ok(None);
            }
            let mut ls: Vec<usize> = s.iter().map(|&x| owner[x].0).collect();
            ls.sort_unstable();
            ls.dedup();
            match ls.as_slice() {
                [] => leaves[0].pushed.push(c),
                [l] if *l == 0 || joins[l - 1].kind == JoinKind::Inner => {
                    let off = offset[*l];
                    leaves[*l].pushed.push(map_slots(&c, &|x| x - off));
                }
                [.., last] => {
                    let j = &mut joins[last - 1];
                    if j.kind == JoinKind::Inner {
                        j.on.push(c);
                    } else {
                        j.after.push(c);
                    }
                }
            }
        }
        // `ON`: equality keys, conjuncts on the joined table, and the residual.
        let mut keys: Vec<Vec<(usize, usize)>> = Vec::with_capacity(joins.len());
        let mut residuals: Vec<Vec<TypedExpr>> = Vec::with_capacity(joins.len());
        for (j, join) in joins.iter_mut().enumerate() {
            let w = join.width;
            let mut kj = Vec::new();
            let mut rj = Vec::new();
            for c in std::mem::take(&mut join.on) {
                let mut s = Vec::new();
                if !slots(&c, &mut s) {
                    return Ok(None);
                }
                if let TypedExpr::Cmp {
                    op: CmpOp::Eq,
                    lhs,
                    rhs,
                } = &c
                    && let (TypedExpr::Column(a), TypedExpr::Column(b)) = (&**lhs, &**rhs)
                    && a.data_type == b.data_type
                    && ((a.slot.0 < w) != (b.slot.0 < w))
                {
                    let (l, r) = if a.slot.0 < w { (a, b) } else { (b, a) };
                    kj.push((l.slot.0, r.slot.0 - w));
                    continue;
                }
                if !s.is_empty() && s.iter().all(|&x| x >= w) {
                    leaves[j + 1].pushed.push(map_slots(&c, &|x| x - w));
                    continue;
                }
                rj.push(c);
            }
            keys.push(kj);
            residuals.push(rj);
        }
        // The carried slots.
        let mut read = Vec::new();
        for e in outputs {
            if !slots(e, &mut read) {
                return Ok(None);
            }
        }
        for join in &joins {
            for e in &join.after {
                slots(e, &mut read);
            }
        }
        // The first table's slot of each window order key.
        let mut window_order = None;
        if let Some((keys, _)) = window {
            let order: Option<Vec<_>> = keys
                .iter()
                .map(|(e, o)| match e {
                    TypedExpr::Column(b) if b.depth == 0 && owner[b.slot.0].0 == 0 => {
                        Some((owner[b.slot.0].1, *o))
                    }
                    _ => None,
                })
                .collect();
            if let Some(order) = order {
                read.extend(order.iter().map(|&(s, _)| s));
                window_order = Some(order);
            }
        }
        for &s in &read {
            let (l, ls) = owner[s];
            leaves[l].carried.push(ls);
        }
        for (j, join) in joins.iter().enumerate() {
            let mut on_read: Vec<usize> = keys[j].iter().map(|&(l, _)| l).collect();
            on_read.extend(keys[j].iter().map(|&(_, r)| r + join.width));
            for e in &residuals[j] {
                slots(e, &mut on_read);
            }
            for s in on_read {
                if s < join.width {
                    let (l, ls) = owner[s];
                    leaves[l].carried.push(ls);
                } else {
                    leaves[j + 1].carried.push(s - join.width);
                }
            }
        }
        for leaf in &mut leaves {
            if leaf.carried.is_empty() {
                leaf.carried.push(0);
            }
            leaf.carried.sort_unstable();
            leaf.carried.dedup();
        }
        // The position of each leaf's first carried column in the joined batches.
        let mut base = vec![NONE; leaves.len()];
        let mut at = 0;
        for (l, leaf) in leaves.iter().enumerate() {
            if l == 0 || !is_semi(joins[l - 1].kind) {
                base[l] = at;
                at += leaf.carried.len();
            }
        }
        let pos = |s: usize| {
            let (l, ls) = owner[s];
            base[l] + leaves[l].carried_pos(ls)
        };
        let compile = |e: TypedExpr| compile_typed_expr(&e);
        let Some(outputs) = outputs
            .iter()
            .map(|e| compile(map_slots(e, &pos)))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let mut afters: Vec<Option<CompiledExpr>> = Vec::with_capacity(joins.len());
        let mut compiled_res: Vec<Option<CompiledExpr>> = Vec::with_capacity(joins.len());
        for (j, join) in joins.iter().enumerate() {
            let after = match and_all(join.after.iter().map(|e| map_slots(e, &pos)).collect()) {
                Some(e) => match compile(e) {
                    Some(c) => Some(c),
                    None => return Ok(None),
                },
                None => None,
            };
            afters.push(after);
            let w = join.width;
            let left_len: usize = (0..=j)
                .filter(|&l| base[l] != NONE)
                .map(|l| leaves[l].carried.len())
                .sum();
            let right = &leaves[j + 1];
            let on_pos = |s: usize| {
                if s < w {
                    pos(s)
                } else {
                    left_len + right.carried_pos(s - w)
                }
            };
            let res = match and_all(residuals[j].iter().map(|e| map_slots(e, &on_pos)).collect()) {
                Some(e) => match compile(e) {
                    Some(c) => Some(c),
                    None => return Ok(None),
                },
                None => None,
            };
            compiled_res.push(res);
        }

        let steps: Vec<Step> = joins
            .iter()
            .enumerate()
            .map(|(j, join)| Step {
                kind: join.kind,
                probe_keys: keys[j].iter().map(|&(l, _)| pos(l)).collect(),
                build_keys: keys[j].iter().map(|&(_, r)| r).collect(),
                residual: compiled_res[j].take(),
                after: afters[j].take(),
            })
            .collect();
        let name = |l: usize, ls: usize| {
            let leaf: &Leaf = &leaves[l];
            format!(
                "{}.{}",
                leaf.def.name,
                leaf.def.columns[leaf.cols[ls].index()].name
            )
        };
        let key_text = (0..joins.len())
            .map(|j| {
                keys[j]
                    .iter()
                    .map(|&(l, r)| {
                        let (ll, ls) = owner[l];
                        format!("{} = {}", name(ll, ls), name(j + 1, r))
                    })
                    .collect()
            })
            .collect();
        // A window plan: every join reads at most one row a probe row by key.
        let window = match (window_order, window) {
            (Some(order), Some((_, want)))
                if leaves[0].all_lowered()
                    && steps.iter().enumerate().all(|(j, st)| {
                        let leaf = &leaves[j + 1];
                        match st.build_keys.as_slice() {
                            [r] => match st.kind {
                                JoinKind::Inner | JoinKind::Left => {
                                    leaf.def.primary_key == [leaf.cols[*r]]
                                }
                                JoinKind::Semi | JoinKind::Anti => leaf.keyed(reader, *r),
                            },
                            _ => false,
                        }
                    }) =>
            {
                Some((order, want))
            }
            _ => None,
        };
        Ok(Some(Self {
            leaves,
            steps,
            keys,
            key_text,
            outputs,
            window,
        }))
    }

    /// The plan text: the joins, left-deep, over each table's scan.
    fn explain(&self, reader: &impl Reader) -> Result<String> {
        fn indent(out: &mut String, depth: usize, text: &str) {
            for line in text.lines() {
                out.push_str(&"  ".repeat(depth));
                out.push_str(line);
                out.push('\n');
            }
        }
        let leaf_text = |l: usize| -> Result<String> {
            let leaf = &self.leaves[l];
            let scan = match &self.window {
                Some((order, want)) if l == 0 => leaf.scan(reader, None, order, Some(*want))?,
                _ => leaf.scan(reader, None, &[], None)?,
            };
            Ok(scan.map_or_else(|| format!("Scan {}", leaf.def.name), |s| s.plan.to_string()))
        };
        let mut out = String::new();
        let n = self.steps.len();
        for (depth, j) in (0..n).rev().enumerate() {
            let st = &self.steps[j];
            let mut line = format!("Join {} on=[{}]", st.kind, self.key_text[j].join(", "));
            if st.residual.is_some() {
                line.push_str(" +residual");
            }
            if st.after.is_some() {
                line.push_str(" +filter");
            }
            if self.window.is_some() {
                line.push_str(" by=key");
            }
            indent(&mut out, depth, &line);
            indent(&mut out, depth + 1, &leaf_text(j + 1)?);
        }
        indent(&mut out, n, &leaf_text(0)?);
        Ok(out.trim_end().to_owned())
    }
}

impl JoinTree {
    /// Reads `shape`'s hashed sides (or none, for a window plan).
    fn build(reader: &impl Reader, shape: Shape) -> Result<Option<Self>> {
        let Shape {
            leaves,
            steps,
            keys,
            outputs,
            window,
            ..
        } = shape;
        let guard = crate::budget::BudgetGuard::new();
        if let Some((order, want)) = window {
            return Ok(Some(Self {
                leaves,
                steps,
                mode: Mode::Window { order, want },
                outputs,
                names: Vec::new(),
                _guard: guard,
            }));
        }
        let mut guard = guard;
        let mut steps = steps;

        // The first join.
        let kind0 = steps[0].kind;
        let k0 = &keys[0];
        let (leaf0, leaf1) = (&leaves[0], &leaves[1]);
        let small = |leaf: &Leaf| {
            !leaf.pushed.is_empty() || leaf.rows.is_some_and(|r| r <= KEY_LOOKUP_MAX_KEYS as u64)
        };
        let first = match k0.as_slice() {
            [(l, r)] => {
                let (lk, rk) = (leaf0.keyed(reader, *l), leaf1.keyed(reader, *r));
                let (lf, rf) = (!leaf0.pushed.is_empty(), !leaf1.pushed.is_empty());
                if rk && (!lk || (!rf && lf)) && small(leaf0) {
                    First::DriveLeft
                } else if kind0 == JoinKind::Inner && lk && (!rk || (!lf && rf)) && small(leaf1) {
                    First::DriveRight
                } else {
                    First::Normal
                }
            }
            _ => First::Normal,
        };
        let larger = |a: &Leaf, b: &Leaf| match (a.rows, b.rows) {
            (Some(x), Some(y)) => x > y,
            _ => false,
        };
        let first = if first == First::Normal && kind0 == JoinKind::Inner && larger(leaf1, leaf0) {
            First::Swapped
        } else {
            first
        };
        let left_keys: Vec<usize> = k0.iter().map(|&(l, _)| l).collect();
        let right_keys: Vec<usize> = k0.iter().map(|&(_, r)| r).collect();
        let probe_left: Vec<usize> = left_keys.iter().map(|&l| leaf0.carried_pos(l)).collect();
        let probe_right: Vec<usize> = right_keys.iter().map(|&r| leaf1.carried_pos(r)).collect();
        let scan = |l: usize, extra| -> Result<Option<LeafScan>> {
            leaves[l].scan(reader, extra, &[], None)
        };
        let (source, build0, swapped) = match first {
            First::Normal => {
                let Some(b) = build_leaf(reader, leaf1, &right_keys, None, &mut guard)? else {
                    return Ok(None);
                };
                let Some(s) = scan(0, None)? else {
                    return Ok(None);
                };
                (Source::Scan(Box::new(s)), b, false)
            }
            First::Swapped => {
                let Some(b) = build_leaf(reader, leaf0, &left_keys, None, &mut guard)? else {
                    return Ok(None);
                };
                let Some(s) = scan(1, None)? else {
                    return Ok(None);
                };
                (Source::Scan(Box::new(s)), b, true)
            }
            First::DriveLeft => {
                let Some(s) = scan(0, None)? else {
                    return Ok(None);
                };
                let buf = s.collect(reader, &mut guard)?;
                let rows: usize = buf.iter().map(ResultBatch::len).sum();
                if rows <= KEY_LOOKUP_MAX_KEYS {
                    let key_cols: Vec<&Column> =
                        buf.iter().map(|b| &b.columns()[probe_left[0]]).collect();
                    let Some(b) = build_by_keys(reader, leaf1, &right_keys, &key_cols, &mut guard)?
                    else {
                        return Ok(None);
                    };
                    (Source::Batches(buf), b, false)
                } else if kind0 == JoinKind::Inner && leaf1.rows.is_some_and(|r| r > rows as u64) {
                    let (cols, len) = concat(buf, &leaf0.carried_types());
                    let b = Build::new(cols, len, &probe_left, &mut guard)?;
                    let Some(s) = scan(1, None)? else {
                        return Ok(None);
                    };
                    (Source::Scan(Box::new(s)), b, true)
                } else {
                    let Some(b) = build_leaf(reader, leaf1, &right_keys, None, &mut guard)? else {
                        return Ok(None);
                    };
                    (Source::Batches(buf), b, false)
                }
            }
            First::DriveRight => {
                let Some(b) = build_leaf(reader, leaf1, &right_keys, None, &mut guard)? else {
                    return Ok(None);
                };
                if b.len <= KEY_LOOKUP_MAX_KEYS {
                    let key = &b.cols[leaf1.carried_pos(right_keys[0])];
                    match leaf0.key_list(left_keys[0], &[key]) {
                        Some(list) => match scan(0, Some(list))? {
                            Some(s) => (Source::Scan(Box::new(s)), b, false),
                            None => return Ok(None),
                        },
                        // An inner join: no key, no row.
                        None => (Source::Empty, b, false),
                    }
                } else {
                    let Some(s) = scan(0, None)? else {
                        return Ok(None);
                    };
                    (Source::Scan(Box::new(s)), b, false)
                }
            }
        };
        if swapped {
            steps[0].probe_keys = probe_right;
        }
        let empty = |kind: JoinKind, b: &Build| {
            b.len == 0 && matches!(kind, JoinKind::Inner | JoinKind::Semi)
        };
        let mut source = if empty(kind0, &build0) {
            Source::Empty
        } else {
            source
        };
        let mut hashed = Vec::with_capacity(steps.len());
        hashed.push(Hashed {
            build: build0,
            swapped,
        });
        for (j, st) in steps.iter().enumerate().skip(1) {
            let Some(build) = build_leaf(reader, &leaves[j + 1], &st.build_keys, None, &mut guard)?
            else {
                return Ok(None);
            };
            if empty(st.kind, &build) {
                source = Source::Empty;
            }
            hashed.push(Hashed {
                build,
                swapped: false,
            });
        }
        Ok(Some(Self {
            leaves,
            steps,
            mode: Mode::Hashed { source, hashed },
            outputs,
            names: Vec::new(),
            _guard: guard,
        }))
    }

    /// The type of each output.
    pub(super) fn output_types(&self) -> Vec<DataType> {
        self.outputs.iter().map(CompiledExpr::data_type).collect()
    }

    /// Whether the output is already in the statement's order ([`Mode::Window`]).
    pub(super) fn ordered(&self) -> bool {
        matches!(self.mode, Mode::Window { .. })
    }

    /// The outputs of a joined batch. With no outputs, one column of its rows' count.
    fn emit(
        &self,
        batch: &ResultBatch,
        sink: &mut dyn FnMut(ResultBatch) -> Result<()>,
    ) -> Result<()> {
        if self.outputs.is_empty() {
            return sink(ResultBatch::new(vec![batch.columns()[0].clone()]));
        }
        let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::FilterProject);
        let cols = self
            .outputs
            .iter()
            .map(|e| eval_column(e, batch))
            .collect::<Result<Vec<_>>>()?;
        sink(ResultBatch::new(cols))
    }

    /// Runs `batch` through the joins from `j` on.
    fn run(
        &self,
        hashed: &[Hashed],
        j: usize,
        batch: &ResultBatch,
        sink: &mut dyn FnMut(ResultBatch) -> Result<()>,
    ) -> Result<()> {
        let Some(step) = self.steps.get(j) else {
            return self.emit(batch, sink);
        };
        probe(step, &hashed[j], batch, &mut |b| {
            let b = match &step.after {
                Some(f) => match filter_batch(b, f)? {
                    Some(b) if !b.is_empty() => b,
                    _ => return Ok(()),
                },
                None => b,
            };
            self.run(hashed, j + 1, &b, sink)
        })
    }

    /// Streams the outputs of the joined rows a batch at a time.
    pub(super) fn stream(
        &self,
        reader: &impl Reader,
        sink: &mut dyn FnMut(ResultBatch) -> Result<()>,
    ) -> Result<()> {
        match &self.mode {
            Mode::Hashed { source, hashed } => {
                let mut each = |batch: ResultBatch| -> Result<()> {
                    crate::budget::check_cancel()?;
                    self.run(hashed, 0, &batch, sink)
                };
                match source {
                    Source::Scan(s) => s.stream(reader, &mut each),
                    Source::Batches(bs) => {
                        for b in bs {
                            each(b.clone())?;
                        }
                        Ok(())
                    }
                    Source::Empty => Ok(()),
                }
            }
            Mode::Window { order, want } => self.stream_window(reader, order, *want, sink),
        }
    }

    fn stream_window(
        &self,
        reader: &impl Reader,
        order: &[(usize, rizzdb_core::ast::Order)],
        want: usize,
        sink: &mut dyn FnMut(ResultBatch) -> Result<()>,
    ) -> Result<()> {
        let mut window = want.max(1);
        loop {
            let mut guard = crate::budget::BudgetGuard::new();
            let Some(scan) = self.leaves[0].scan(reader, None, order, Some(window))? else {
                return Err(Error::InvalidQuery {
                    message: "join window scan did not plan".to_owned(),
                });
            };
            let first = scan.collect(reader, &mut guard)?;
            let read: usize = first.iter().map(ResultBatch::len).sum();
            if read == 0 {
                return Ok(());
            }
            let (cols, _) = concat(first, &self.leaves[0].carried_types());
            let mut batches = vec![ResultBatch::new(cols)];
            for (j, step) in self.steps.iter().enumerate() {
                let keys: Vec<&Column> = batches
                    .iter()
                    .map(|b| &b.columns()[step.probe_keys[0]])
                    .collect();
                let leaf = &self.leaves[j + 1];
                let Some(build) = build_by_keys(reader, leaf, &step.build_keys, &keys, &mut guard)?
                else {
                    return Err(Error::InvalidQuery {
                        message: "join window scan did not plan".to_owned(),
                    });
                };
                let h = Hashed {
                    build,
                    swapped: false,
                };
                let mut next = Vec::new();
                for b in &batches {
                    probe(step, &h, b, &mut |out| {
                        let out = match &step.after {
                            Some(f) => match filter_batch(out, f)? {
                                Some(b) if !b.is_empty() => b,
                                _ => return Ok(()),
                            },
                            None => out,
                        };
                        guard.reserve(crate::budget::columns_bytes(out.columns(), out.len()))?;
                        next.push(out);
                        Ok(())
                    })?;
                }
                batches = next;
            }
            let rows: usize = batches.iter().map(ResultBatch::len).sum();
            if rows >= want || read < window {
                for b in &batches {
                    self.emit(b, sink)?;
                }
                return Ok(());
            }
            window = window.saturating_mul(2);
        }
    }
}

impl JoinTree {
    /// Plans `select`'s joined rows producing its items, named as its items are. `None` when
    /// it does not plan as a join tree.
    pub(super) fn prepare(reader: &impl Reader, select: &SelectStmt) -> Result<Self> {
        let bound = rizzdb_sql::bind_and_coerce_select(
            &super::ReaderCatalog(reader),
            select,
            BindMode::Strict,
            &mut [],
        )?;
        let outputs: Vec<TypedExpr> = bound.projections.iter().map(|p| p.expr.clone()).collect();
        Ok(Self::plan(reader, &bound, &outputs)?
            .ok_or_else(unsupported)?
            .named(bound.projections.iter().map(|p| p.name.clone()).collect()))
    }

    pub(super) fn named(mut self, names: Vec<String>) -> Self {
        self.names = names;
        self
    }

    pub(super) fn schema(&self) -> Vec<(String, DataType)> {
        self.output_types()
            .into_iter()
            .enumerate()
            .map(|(i, t)| (self.names.get(i).cloned().unwrap_or_default(), t))
            .collect()
    }
}

/// Runs a `SELECT` over joined tables on a join tree. `None` when it does not bind or does not
/// plan as one.
/// A statement's bound select, when it is a plain join of tables (the binder's error when it
/// does not bind).
fn bind_join(reader: &impl Reader, select: &SelectStmt) -> Result<Option<BoundSelect>> {
    let bound = rizzdb_sql::bind_and_coerce_select(
        &super::ReaderCatalog(reader),
        select,
        BindMode::Strict,
        &mut [],
    )?;
    Ok(
        (!bound.joins.is_empty() && bound.unions.is_empty() && bound.ctes.is_empty())
            .then_some(bound),
    )
}

/// What a non-aggregate join statement computes: its projections, then the `ORDER BY`
/// expressions that are not projections.
struct Outputs {
    exprs: Vec<TypedExpr>,
    /// The number of projections.
    n: usize,
    /// The output of each `ORDER BY` key.
    order_at: Vec<usize>,
    order_keys: Vec<(TypedExpr, rizzdb_core::ast::Order)>,
    /// The rows an `ORDER BY ... LIMIT` wants (offset included).
    want: Option<usize>,
}

impl Outputs {
    fn new(select: &SelectStmt, bound: &BoundSelect) -> Self {
        let mut exprs: Vec<TypedExpr> = bound.projections.iter().map(|p| p.expr.clone()).collect();
        let n = exprs.len();
        let mut order_at = Vec::with_capacity(bound.order_by.len());
        for o in &bound.order_by {
            order_at.push(match &o.target {
                BoundOrderTarget::OutputSlot(s) => s.0,
                BoundOrderTarget::Expr(e) => {
                    exprs.push(e.clone());
                    exprs.len() - 1
                }
            });
        }
        let order_keys = bound
            .order_by
            .iter()
            .zip(&order_at)
            .map(|(o, &at)| (exprs[at].clone(), o.order))
            .collect::<Vec<_>>();
        // `ORDER BY ... LIMIT` may read the first table in order a window at a time.
        let want = match select.limit {
            Some(limit) if !order_keys.is_empty() && !select.distinct => {
                Some(select.offset.unwrap_or(0).saturating_add(limit))
            }
            _ => None,
        };
        Self {
            exprs,
            n,
            order_at,
            order_keys,
            want,
        }
    }

    fn window(&self) -> Option<(&[(TypedExpr, rizzdb_core::ast::Order)], usize)> {
        self.want.map(|w| (self.order_keys.as_slice(), w))
    }
}

/// The plan text of a join statement (`None`: it is not one).
pub(super) fn explain_select(reader: &impl Reader, select: &SelectStmt) -> Result<Option<String>> {
    let Some(bound) = bind_join(reader, select)? else {
        return Ok(None);
    };
    let shape = if rizzdb_sql::grouping::select_is_aggregate(select) {
        let plan = rizzdb_sql::grouping::AggregatePlan::from_bound(&bound)?;
        let (inputs, _) = super::vec_agg::join_aggregate_inputs(&plan);
        Shape::new(reader, &bound, &inputs, None)?
    } else {
        let o = Outputs::new(select, &bound);
        Shape::new(reader, &bound, &o.exprs, o.window())?
    };
    shape.map(|s| s.explain(reader)).transpose()
}

/// The error of a join statement that does not plan as a join tree.
fn unsupported() -> Error {
    Error::InvalidQuery {
        message: "unsupported join: a joined input is not a table, or an expression reads \
                  something other than the joined row"
            .to_owned(),
    }
}

/// Runs a `SELECT` whose `FROM` clause joins tables.
pub(super) fn exec_select(reader: &impl Reader, select: &SelectStmt) -> Result<ResultSet> {
    exec_join(reader, select)?.ok_or_else(unsupported)
}

fn exec_join(reader: &impl Reader, select: &SelectStmt) -> Result<Option<ResultSet>> {
    let Some(bound) = bind_join(reader, select)? else {
        return Ok(None);
    };
    if rizzdb_sql::grouping::select_is_aggregate(select) {
        return super::vec_agg::exec_join_aggregate(reader, select, &bound);
    }
    let o = Outputs::new(select, &bound);
    let (outputs, n, order_at) = (&o.exprs, o.n, &o.order_at);
    let offset = select.offset.unwrap_or(0);
    let window = o.window();
    let Some(tree) = JoinTree::plan_ordered(reader, &bound, outputs, window)? else {
        return Ok(None);
    };
    let types = tree.output_types();
    let mut meta: Vec<(String, DataType)> = bound
        .projections
        .iter()
        .zip(&types)
        .map(|(p, t)| (p.name.clone(), *t))
        .collect();
    if (order_at.is_empty() || tree.ordered()) && !select.distinct {
        let mut skip = offset;
        let mut rem = select.limit;
        let mut out = Vec::new();
        tree.stream(reader, &mut |rb| {
            if rem == Some(0) {
                return Ok(());
            }
            let len = rb.len();
            if skip >= len {
                skip -= len;
                return Ok(());
            }
            let take = rem.map_or(len - skip, |r| r.min(len - skip));
            if let Some(r) = &mut rem {
                *r -= take;
            }
            let rb = if skip == 0 && take == len && rb.columns().len() == n {
                rb
            } else {
                let rows: Vec<usize> = (skip..skip + take).collect();
                ResultBatch::new(rb.columns()[..n].iter().map(|c| c.gather(&rows)).collect())
            };
            skip = 0;
            crate::budget::charge_result(&rb);
            crate::budget::check()?;
            out.push(rb);
            Ok(())
        })?;
        return Ok(Some(ResultSet::new(meta, out)));
    }
    let metered = crate::budget::metered();
    let mut rows = Vec::new();
    let mut keys = Vec::new();
    tree.stream(reader, &mut |rb| {
        let cols = rb.columns();
        for i in 0..rb.len() {
            let row: Vec<Value> = cols[..n].iter().map(|c| c.get(i)).collect();
            if !order_at.is_empty() {
                keys.push(order_at.iter().map(|&k| cols[k].get(i)).collect::<Vec<_>>());
            }
            rows.push(row);
        }
        if metered {
            crate::budget::charge_checked(crate::budget::columns_bytes(cols, rb.len()) * 2)?;
        }
        Ok(())
    })?;
    super::expr_eval::validate_distinct_order_by(select, &meta)?;
    super::expr_eval::apply_post_ops_with_keys(
        &mut rows,
        (!order_at.is_empty()).then_some(keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        offset,
        select.limit,
    )?;
    super::expr_eval::rows_to_result_set(meta, rows).map(Some)
}
