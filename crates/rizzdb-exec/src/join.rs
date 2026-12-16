//! Joins of a `SELECT`'s `FROM` tables (ADR-0079): a left-deep chain, each join a hash join on
//! equality keys with a residual predicate, over each table's single-table plan.
//!
//! - A `WHERE` conjunct runs where its columns first exist. On one table that no `LEFT JOIN`
//!   null-supplies, it runs in that table's plan, so the table keeps its access paths;
//!   otherwise it joins an inner join's `ON` or filters after a join. An `ON` conjunct on the
//!   joined table alone runs in that table's plan.
//! - Only the columns something reads are read and carried.
//! - With only inner joins, the order is chosen at execution from the tables' row estimates:
//!   the smallest table first, then each time the connected table that keeps the fewest rows,
//!   counting a key's distinct values as its table's rows.
//! - The first join picks its sides. A side keyed on the join column (its primary key or an
//!   index's first column) is read by the other side's keys when that side is small (a lookup
//!   join); otherwise the larger side streams and the other is hashed. Every later join hashes
//!   its table, and the joined rows stream through.
//! - `ORDER BY` the first table's columns with a `LIMIT`, every join reading at most one row a
//!   row by key: the first table is read in order a window at a time.
//! - Hashed sides are held against the statement's memory, and each batch polls cancellation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::BuildHasherDefault;

use rizzdb_core::ast::{CmpOp, Order};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::query_memory::columns_bytes;
use rizzdb_core::{
    Column, ColumnId, ColumnVec, DataType, Error, IndexKind, Result, ResultBatch, SqlSetKey,
    TableDef, TableId, Value,
};
use rizzdb_sql::{
    BindScope, BoundFrom, BoundOrderItem, BoundOrderTarget, BoundProjection, BoundSelect,
    ColumnBinding, JoinKind, ScopeId, SlotId, TypeCoercer, TypedExpr,
};

use crate::expr::Env;
use crate::kernels::FxHasher;
use crate::select::{self, SelectPlan, walk};
use crate::storage::Storage;
use crate::vector::{CompiledExpr, compile_typed_expr, eval_column, filter_batch};

/// A side of at most this many rows passes its keys to the other side's read.
const KEY_LOOKUP_MAX_KEYS: usize = 1024;

/// The rows a table without an estimate is assumed to hold.
const ASSUMED_ROWS: f64 = (1u64 << 20) as f64;

/// The share of a table's rows each conjunct on it alone is assumed to keep.
const CONJUNCT_SELECTIVITY: f64 = 0.1;

/// Probe pairs a joined batch holds at most (one probe row's matches may pass it).
const CHUNK_PAIRS: usize = 4096;

type Fx = BuildHasherDefault<FxHasher>;

/// No build row: a `LEFT JOIN`'s `NULL` side.
const NONE: usize = usize::MAX;

fn column(slot: usize, data_type: DataType) -> TypedExpr {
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

/// The depth-0 slots `e` reads, added to `out`.
fn slots(e: &TypedExpr, out: &mut Vec<usize>) {
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
        {
            out.push(b.slot.0);
        }
    });
}

/// `e` with every depth-0 slot `s` read as `f(s)`.
fn map_slots(e: &TypedExpr, f: &dyn Fn(usize) -> usize) -> TypedExpr {
    let mut e = e.clone();
    map_in_place(&mut e, f);
    e
}

fn map_in_place(e: &mut TypedExpr, f: &dyn Fn(usize) -> usize) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        b.slot = SlotId(f(b.slot.0));
    }
    e.for_each_child_mut(|c| map_in_place(c, f));
}

/// The equality `a = b` of two columns of one type: their slots.
fn column_eq(e: &TypedExpr) -> Option<(usize, usize)> {
    if let TypedExpr::Cmp {
        op: CmpOp::Eq,
        lhs,
        rhs,
    } = e
        && let (TypedExpr::Column(a), TypedExpr::Column(b)) = (&**lhs, &**rhs)
        && a.depth == 0
        && b.depth == 0
        && a.data_type == b.data_type
    {
        return Some((a.slot.0, b.slot.0));
    }
    None
}

/// One input of the `FROM` clause: a table or a derived table.
#[derive(Clone, Debug)]
struct Leaf {
    from: BoundFrom,
    /// The table, when the input is one.
    table: Option<(TableId, std::sync::Arc<TableDef>)>,
    /// The table column of each slot (its live columns), when the input is a table.
    cols: Vec<ColumnId>,
    names: Vec<String>,
    types: Vec<DataType>,
    /// Conjuncts over the table's slots that run in its plan.
    pushed: Vec<TypedExpr>,
    /// The slots carried out of the plan, ascending.
    carried: Vec<usize>,
    /// The table's rows through `pushed`, carrying `carried`.
    plan: Option<SelectPlan>,
    /// The same in the order of the window's keys, when the window applies.
    ordered: Option<SelectPlan>,
}

impl Leaf {
    /// The input `from` and its qualifier, or `None` when it is not a table or derived table.
    fn new(from: &BoundFrom) -> Option<(Self, String)> {
        let (table, cols, names, types, qualifier) = match from {
            BoundFrom::Table {
                table_id,
                def,
                qualifier,
            } => {
                let mut cols = Vec::new();
                let mut names = Vec::new();
                let mut types = Vec::new();
                for (c, d) in def.live_columns() {
                    cols.push(c);
                    names.push(d.name.clone());
                    types.push(d.data_type);
                }
                (
                    Some((*table_id, def.clone())),
                    cols,
                    names,
                    types,
                    qualifier,
                )
            }
            BoundFrom::Subquery {
                columns, qualifier, ..
            }
            | BoundFrom::TableFunc {
                columns, qualifier, ..
            } => {
                let (names, types) = columns.iter().cloned().unzip();
                (None, Vec::new(), names, types, qualifier)
            }
            _ => return None,
        };
        let leaf = Self {
            from: from.clone(),
            table,
            cols,
            names,
            types,
            pushed: Vec::new(),
            carried: Vec::new(),
            plan: None,
            ordered: None,
        };
        Some((leaf, qualifier.clone()))
    }

    fn width(&self) -> usize {
        self.types.len()
    }

    fn schema(&self) -> Vec<(String, DataType)> {
        self.names
            .iter()
            .cloned()
            .zip(self.types.iter().copied())
            .collect()
    }

    /// Whether `slot` is the input table's one-column primary key.
    fn primary_key(&self, slot: usize) -> bool {
        self.table
            .as_ref()
            .is_some_and(|(_, def)| def.primary_key == [self.cols[slot]])
    }

    /// The single-table plan of the carried slots through the pushed conjuncts, in `order`
    /// (slots); `s` lends the statement's other fields.
    fn plan_of(&self, s: &BoundSelect, order: &[(usize, Order)]) -> Option<SelectPlan> {
        let mut q = s.clone();
        q.from = Some(self.from.clone());
        q.joins.clear();
        q.filter = rizzdb_sql::combine_typed_conjuncts(self.pushed.clone());
        q.group_by.clear();
        q.having = None;
        q.distinct = false;
        q.wildcard = false;
        q.unions.clear();
        q.ctes.clear();
        q.outer_refs.clear();
        (q.limit, q.offset, q.limit_expr, q.offset_expr) = (None, None, None, None);
        q.projections = self
            .carried
            .iter()
            .map(|&s| BoundProjection {
                name: String::new(),
                expr: column(s, self.types[s]),
                data_type: self.types[s],
            })
            .collect();
        q.order_by = order
            .iter()
            .map(|&(s, o)| BoundOrderItem {
                target: BoundOrderTarget::OutputSlot(SlotId(self.carried_pos(s))),
                order: o,
            })
            .collect();
        if !order.is_empty() {
            // The window's limit comes at each read.
            q.limit = Some(1);
        }
        q.output_schema = q
            .projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        select::plan_rows(&q, &q.output_schema)
    }

    /// Whether reads by values of `slot` are key reads: it is the one-column primary key or
    /// leads an index.
    fn keyed(&self, storage: &dyn Storage, slot: usize) -> bool {
        let Some((table, def)) = &self.table else {
            return false;
        };
        let col = self.cols[slot];
        def.primary_key == [col]
            || storage.indexes_of(*table).iter().any(|ix| match &ix.kind {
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

    fn carried_types(&self) -> Vec<DataType> {
        self.carried.iter().map(|&s| self.types[s]).collect()
    }

    /// The estimated rows of the table and of its plan.
    fn rows(&self, storage: &dyn Storage) -> (Option<u64>, f64) {
        let rows = self
            .table
            .as_ref()
            .and_then(|(t, _)| storage.table_rows_estimate(*t));
        let all = rows.map_or(ASSUMED_ROWS, |r| r as f64);
        let kept = all * CONJUNCT_SELECTIVITY.powi(self.pushed.len().min(4) as i32);
        (rows, kept.max(1.0))
    }

    fn plan(&self) -> &SelectPlan {
        self.plan.as_ref().expect("a leaf is planned")
    }

    /// Every row of the leaf's plan (`keys`: read by the values of `slot`), held against
    /// `held`.
    fn collect(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        keys: Option<(usize, Vec<Value>)>,
        held: &mut Reservation<'_>,
    ) -> Result<Vec<ResultBatch>> {
        let rows = match keys {
            Some((slot, values)) => self.plan().rows_keyed(env, storage, slot, values)?,
            None => self.plan().rows(env, storage)?,
        };
        let mut out = Vec::new();
        for rb in rows {
            let rb = rb?;
            held.grow(columns_bytes(rb.columns(), rb.len()))?;
            out.push(rb);
        }
        Ok(out)
    }
}

/// The leaf's rows up to `cap`, held against `held`, and the rest of its rows when there are
/// more.
fn collect_upto<'a>(
    leaf: &'a Leaf,
    env: Env<'a>,
    storage: &'a dyn Storage,
    cap: usize,
    held: &mut Reservation<'_>,
) -> Result<(Vec<ResultBatch>, Option<select::Rows<'a>>)> {
    let mut rows = leaf.plan().rows(env, storage)?;
    let (mut out, mut len) = (Vec::new(), 0);
    while len <= cap {
        let Some(rb) = rows.next() else {
            return Ok((out, None));
        };
        let rb = rb?;
        held.grow(columns_bytes(rb.columns(), rb.len()))?;
        len += rb.len();
        out.push(rb);
    }
    Ok((out, Some(rows)))
}

/// The distinct non-`NULL` values of `cols`.
fn key_values(cols: &[&Column]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut values = Vec::new();
    for col in cols {
        for i in 0..col.len() {
            let v = col.get(i);
            if v != Value::Null && seen.insert(SqlSetKey(v.clone())) {
                values.push(v);
            }
        }
    }
    values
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
    let len = cols.first().map_or(0, Column::len);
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
    fn new(env: &Env<'_>, len: usize, mut key: impl FnMut(usize) -> Option<K>) -> Result<Self> {
        let mut map: HashMap<K, u32, Fx> = HashMap::with_capacity_and_hasher(len, Fx::default());
        let mut group = vec![u32::MAX; len];
        let mut counts: Vec<usize> = Vec::new();
        for (i, g) in group.iter_mut().enumerate() {
            if i & 0xfff == 0 {
                env.rc.check_cancel()?;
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
    fn new(env: &Env<'_>, keys: &[&Column], len: usize) -> Result<Self> {
        if keys.is_empty() {
            return Ok(Self::All((0..len).collect()));
        }
        if let [key] = keys
            && key.data_type().physical() == rizzdb_core::PhysicalType::I64
        {
            let groups = Groups::new(env, len, |i| i64_at(key, i))?;
            return Ok(Self::dense(&groups).unwrap_or(Self::I64(groups)));
        }
        Ok(Self::Values(Groups::new(env, len, |i| {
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
    /// The probe key's values when it is one `Int64` column of an `i64` table.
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
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[usize],
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let _t = profile::timer(Phase::JoinBuild);
        profile::count(Counter::JoinBuildRows, len as u64);
        let key_cols: Vec<&Column> = keys.iter().map(|&k| &cols[k]).collect();
        let table = KeyTable::new(env, &key_cols, len)?;
        held.grow(table.bytes())?;
        Ok(Self { cols, len, table })
    }
}

/// One join of the chain, as it runs.
struct Step {
    kind: JoinKind,
    /// The key columns of a probe batch.
    probe_keys: Vec<usize>,
    /// The key slots of the joined table.
    build_keys: Vec<usize>,
    /// The rest of `ON`, over the joined batch.
    residual: Option<CompiledExpr>,
    /// `WHERE` conjuncts that run after this join, over the joined batch.
    after: Option<CompiledExpr>,
}

/// A step's hashed side.
struct Hashed {
    build: Build,
    /// The build side is the first table and the probe side the second (an inner join whose
    /// second table streams).
    swapped: bool,
}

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
    env: &Env<'_>,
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
    let mask = eval_column(res, &cand, env)?;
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
    env: &Env<'_>,
    step: &Step,
    h: &Hashed,
    batch: &ResultBatch,
    out: &mut dyn FnMut(ResultBatch) -> Result<()>,
) -> Result<()> {
    let mut start = 0;
    while start < batch.len() {
        if let Some(b) = probe_chunk(env, step, h, batch, &mut start)? {
            out(b)?;
        }
    }
    Ok(())
}

/// Joins `batch`'s probe rows from `*start` until about [`CHUNK_PAIRS`] pairs or the batch's
/// end, moving `*start` past them: one bounded chunk of the joined rows (`None` when none is
/// kept), so a join's output streams whatever its fan-out.
fn probe_chunk(
    env: &Env<'_>,
    step: &Step,
    h: &Hashed,
    batch: &ResultBatch,
    start: &mut usize,
) -> Result<Option<ResultBatch>> {
    let _t = profile::timer(Phase::JoinProbe);
    let n = batch.len();
    let keys: Vec<&Column> = step
        .probe_keys
        .iter()
        .map(|&p| &batch.columns()[p])
        .collect();
    let mut prober = Prober::new(&h.build.table, keys);
    let mut pi: Vec<usize> = Vec::new();
    let mut bi: Vec<usize> = Vec::new();
    let begin = *start;
    let mut i = begin;
    loop {
        for &r in prober.rows(i) {
            pi.push(i);
            bi.push(r);
        }
        if pi.len() < CHUNK_PAIRS && i + 1 < n {
            i += 1;
            continue;
        }
        break;
    }
    profile::count(Counter::JoinProbeRows, (i + 1 - begin) as u64);
    *start = i + 1;
    let start = begin;
    {
        env.rc.check_cancel()?;
        keep_residual(env, step, h, batch, &mut pi, &mut bi)?;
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
        } else if matches!(step.kind, JoinKind::Semi | JoinKind::Anti) {
            // Each probe row once, by whether it kept a pair; the hashed side adds no column.
            let keep = step.kind == JoinKind::Semi;
            let mut lo = Vec::new();
            let mut p = 0;
            for row in start..=i {
                let mut hit = false;
                while p < pi.len() && pi[p] == row {
                    hit = true;
                    p += 1;
                }
                if hit == keep {
                    lo.push(row);
                }
            }
            bi = vec![NONE; lo.len()];
            pi = lo;
        }
        if !pi.is_empty() {
            let b = ResultBatch::new(pair_columns(h, batch, &pi, &bi));
            if !b.is_empty() {
                return Ok(Some(b));
            }
        }
    }
    Ok(None)
}

/// One join as bound: its kind and the conjuncts it runs (statement slots).
#[derive(Clone, Debug)]
struct Join {
    kind: JoinKind,
    /// `ON`, and the inner join's `WHERE` conjuncts that first have their columns here.
    on: Vec<TypedExpr>,
    /// `WHERE` conjuncts that run after this outer join.
    after: Vec<TypedExpr>,
}

/// A planned join of a statement's `FROM` tables, producing the columns of `read`.
#[derive(Clone, Debug)]
pub(crate) struct JoinPlan {
    leaves: Vec<Leaf>,
    /// The leaf and its slot of each statement slot.
    owner: Vec<(usize, usize)>,
    /// The join that adds each leaf after the first, in the statement's order.
    joins: Vec<Join>,
    /// Whether every join is inner, so the order is free.
    free: bool,
    /// The statement slots the output carries, ascending.
    read: Vec<usize>,
    /// The first table's order (its slots) and the rows the window wants.
    window: Option<(Vec<(usize, Order)>, usize)>,
}

impl JoinPlan {
    /// Plans `s`'s `FROM` and `WHERE`, producing the statement slots `read` (ascending);
    /// `window` is the statement's order (statement slots) and wanted rows when it sorts
    /// plain columns with a constant limit. `None` when a joined input is not a table or a
    /// join is a semi-join.
    pub(crate) fn new(
        s: &BoundSelect,
        read: &[usize],
        window: Option<(Vec<(usize, Order)>, usize)>,
    ) -> Option<Self> {
        let (first, qualifier) = Leaf::new(s.from.as_ref()?)?;
        let mut ns = BindScope::new(ScopeId(0));
        ns.push_item(Some(qualifier), first.schema()).ok()?;
        // Plan slots: each input's slots in a range of their own, semi-joined ones included.
        let mut owner: Vec<(usize, usize)> = (0..first.width()).map(|s| (0, s)).collect();
        // The plan slot of each statement slot.
        let mut stmt: Vec<usize> = (0..first.width()).collect();
        let mut leaves = vec![first];
        let mut joins = Vec::with_capacity(s.joins.len());
        for bj in &s.joins {
            let (leaf, qualifier) = Leaf::new(&bj.right)?;
            let width = stmt.len();
            let base = owner.len();
            let joined = ns
                .push_join(Some(qualifier), leaf.schema(), bj.natural)
                .ok()?;
            let at = |x: usize| if x < width { stmt[x] } else { base + x - width };
            let mut on = Vec::new();
            for &(l, r) in &joined.natural_pairs {
                let (ll, ls) = owner[stmt[l]];
                on.push(TypeCoercer::coerce_expr(TypedExpr::Cmp {
                    op: CmpOp::Eq,
                    lhs: Box::new(column(stmt[l], leaves[ll].types[ls])),
                    rhs: Box::new(column(at(r), leaf.types[r - width])),
                }));
            }
            ns.close_join(bj.kind, &joined);
            if let Some(e) = &bj.on {
                let mut parts = Vec::new();
                conjuncts(e.clone(), &mut parts);
                on.extend(parts.iter().map(|c| map_slots(c, &at)));
            }
            let k = leaves.len();
            owner.extend((0..leaf.width()).map(|s| (k, s)));
            if !matches!(bj.kind, JoinKind::Semi | JoinKind::Anti) {
                stmt.extend(base..base + leaf.width());
            }
            joins.push(Join {
                kind: bj.kind,
                on,
                after: Vec::new(),
            });
            leaves.push(leaf);
        }
        if joins.is_empty() {
            return None;
        }
        let mut bases = Vec::with_capacity(leaves.len());
        let mut at = 0;
        for leaf in &leaves {
            bases.push(at);
            at += leaf.width();
        }
        let read: Vec<usize> = read.iter().map(|&x| stmt[x]).collect();
        let window = window.map(|(order, want)| {
            (
                order.iter().map(|&(x, o)| (stmt[x], o)).collect::<Vec<_>>(),
                want,
            )
        });
        let leaf_set = |e: &TypedExpr| {
            let mut s = Vec::new();
            slots(e, &mut s);
            let mut ls: Vec<usize> = s.iter().map(|&x| owner[x].0).collect();
            ls.sort_unstable();
            ls.dedup();
            ls
        };
        let local = |l: usize, e: &TypedExpr| map_slots(e, &|x| x - bases[l]);
        // `WHERE`: each conjunct where its columns first exist.
        let mut parts = Vec::new();
        if let Some(f) = &s.filter {
            conjuncts(f.clone(), &mut parts);
        }
        for c in parts {
            let c = map_slots(&c, &|x| stmt[x]);
            match leaf_set(&c).as_slice() {
                [] => leaves[0].pushed.push(c),
                [l] if *l == 0 || joins[l - 1].kind == JoinKind::Inner => {
                    let c = local(*l, &c);
                    leaves[*l].pushed.push(c);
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
        // `ON`: a conjunct on the joined table alone runs in its plan.
        for (j, join) in joins.iter_mut().enumerate() {
            let mut kept = Vec::new();
            for c in std::mem::take(&mut join.on) {
                if leaf_set(&c).as_slice() == [j + 1] {
                    let c = local(j + 1, &c);
                    leaves[j + 1].pushed.push(c);
                } else {
                    kept.push(c);
                }
            }
            join.on = kept;
        }
        // The carried slots: what the output and every conjunct between tables read.
        let mut carried: Vec<usize> = read.clone();
        for join in &joins {
            for e in join.on.iter().chain(&join.after) {
                slots(e, &mut carried);
            }
        }
        let window = window.filter(|(order, _)| order.iter().all(|&(s, _)| owner[s].0 == 0));
        if let Some((order, _)) = &window {
            carried.extend(order.iter().map(|&(s, _)| s));
        }
        for &s in &carried {
            let (l, ls) = owner[s];
            leaves[l].carried.push(ls);
        }
        for leaf in &mut leaves {
            if leaf.carried.is_empty() {
                leaf.carried.push(0);
            }
            leaf.carried.sort_unstable();
            leaf.carried.dedup();
        }
        for leaf in &mut leaves {
            leaf.plan = Some(leaf.plan_of(s, &[])?);
        }
        let window = match window {
            Some((order, want)) => {
                let local: Vec<(usize, Order)> =
                    order.iter().map(|&(s, o)| (owner[s].1, o)).collect();
                leaves[0].ordered = leaves[0].plan_of(s, &local);
                leaves[0].ordered.is_some().then_some((local, want))
            }
            None => None,
        };
        // Every conjunct between tables must compile.
        for join in &joins {
            for e in join.on.iter().chain(&join.after) {
                compile(e, None).ok()?;
            }
        }
        let free = joins.iter().all(|j| j.kind == JoinKind::Inner);
        Some(Self {
            leaves,
            owner,
            joins,
            free,
            read,
            window,
        })
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        self.leaves.iter().flat_map(|l| l.plan().tables())
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        for l in &mut self.leaves {
            if let Some(p) = &mut l.plan {
                p.number_scans(next);
            }
        }
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.joins
            .iter()
            .flat_map(|j| j.on.iter().chain(&j.after))
            .any(|e| crate::select::calls_expr(e, names))
            || self.leaves.iter().any(|l| l.plan().calls(names))
    }

    /// The order the leaves join in: the statement's unless every join is inner (and no
    /// window applies), else the smallest estimated table first, then each time the
    /// connected table that keeps the fewest estimated rows.
    fn order(&self, storage: &dyn Storage) -> Vec<usize> {
        let n = self.leaves.len();
        if !self.free || self.window.is_some() || n < 3 {
            return (0..n).collect();
        }
        let est: Vec<(Option<u64>, f64)> = self.leaves.iter().map(|l| l.rows(storage)).collect();
        let distinct = |l: usize| est[l].0.map_or(ASSUMED_ROWS, |r| r as f64).max(1.0);
        // The equality keys between two leaves.
        let mut edges: Vec<(usize, usize)> = Vec::new();
        for e in self.joins.iter().flat_map(|j| &j.on) {
            if let Some((a, b)) = column_eq(e) {
                let (la, lb) = (self.owner[a].0, self.owner[b].0);
                if la != lb {
                    edges.push((la, lb));
                }
            }
        }
        let mut order = Vec::with_capacity(n);
        let mut placed = vec![false; n];
        let first = (0..n)
            .min_by(|&a, &b| est[a].1.total_cmp(&est[b].1))
            .unwrap_or(0);
        order.push(first);
        placed[first] = true;
        let mut rows = est[first].1;
        while order.len() < n {
            let mut best: Option<(bool, f64, usize)> = None;
            for l in (0..n).filter(|&l| !placed[l]) {
                let link = edges
                    .iter()
                    .filter_map(|&(a, b)| {
                        if b == l && placed[a] {
                            Some(a)
                        } else if a == l && placed[b] {
                            Some(b)
                        } else {
                            None
                        }
                    })
                    .map(|p| distinct(p).max(distinct(l)))
                    .max_by(f64::total_cmp);
                let out = match link {
                    Some(d) => rows * est[l].1 / d,
                    None => rows * est[l].1,
                };
                let key = (link.is_some(), out, l);
                let better = match best {
                    None => true,
                    Some((c, o, _)) => (key.0 && !c) || (key.0 == c && out < o),
                };
                if better {
                    best = Some(key);
                }
            }
            let (_, out, l) = best.expect("a leaf is left");
            order.push(l);
            placed[l] = true;
            rows = out.max(1.0);
        }
        order
    }

    /// The steps of the join in `order`, and each leaf's first column in the joined batches.
    fn steps(&self, order: &[usize], params: &[Value]) -> Result<(Vec<Step>, Vec<usize>)> {
        let mut base = vec![0usize; self.leaves.len()];
        let mut at = 0;
        for &l in order {
            base[l] = at;
            at += self.leaves[l].carried.len();
        }
        let pos = |s: usize| {
            let (l, ls) = self.owner[s];
            base[l] + self.leaves[l].carried_pos(ls)
        };
        // Each join's conjuncts: in the statement's order its own; in a chosen order each
        // conjunct joins the step that first has its tables.
        let fixed = order.iter().enumerate().all(|(i, &l)| i == l);
        let mut placed = vec![false; self.leaves.len()];
        placed[order[0]] = true;
        let pool: Vec<&TypedExpr> = self.joins.iter().flat_map(|j| &j.on).collect();
        let mut used = vec![false; pool.len()];
        let mut steps = Vec::with_capacity(order.len() - 1);
        for &l in &order[1..] {
            placed[l] = true;
            let (kind, on, after): (JoinKind, Vec<&TypedExpr>, Vec<&TypedExpr>) = if fixed {
                let j = &self.joins[l - 1];
                (j.kind, j.on.iter().collect(), j.after.iter().collect())
            } else {
                let mut on = Vec::new();
                for (k, e) in pool.iter().enumerate() {
                    let mut s = Vec::new();
                    slots(e, &mut s);
                    if !used[k] && s.iter().all(|&x| placed[self.owner[x].0]) {
                        used[k] = true;
                        on.push(*e);
                    }
                }
                (JoinKind::Inner, on, Vec::new())
            };
            let mut probe_keys = Vec::new();
            let mut build_keys = Vec::new();
            let mut residual = Vec::new();
            for e in on {
                if let Some((a, b)) = column_eq(e) {
                    let (la, lb) = (self.owner[a].0, self.owner[b].0);
                    if (la == l) != (lb == l) {
                        let (p, r) = if lb == l { (a, b) } else { (b, a) };
                        probe_keys.push(pos(p));
                        build_keys.push(self.owner[r].1);
                        continue;
                    }
                }
                residual.push(map_slots(e, &pos));
            }
            let after: Vec<TypedExpr> = after.iter().map(|e| map_slots(e, &pos)).collect();
            steps.push(Step {
                kind,
                probe_keys,
                build_keys,
                residual: compile_all(residual, params)?,
                after: compile_all(after, params)?,
            });
        }
        Ok((steps, base))
    }

    /// The joined rows, as batches of the `read` columns.
    /// The name `EXPLAIN` gives statement slot `s`.
    pub(crate) fn slot_name(&self, s: usize) -> String {
        self.owner
            .get(s)
            .and_then(|&(l, ls)| self.leaves[l].names.get(ls).cloned())
            .unwrap_or_else(|| format!("${s}"))
    }

    /// Pushes the `EXPLAIN` lines of the join, in the statement's order of its inputs, to
    /// `out` (ADR-0086).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        self.explain_upto(self.leaves.len() - 1, env, storage, out)
    }

    /// The lines of the inputs up to leaf `last`, joined.
    fn explain_upto(
        &self,
        last: usize,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        if last == 0 {
            return self.explain_leaf(0, env, storage, out);
        }
        let join = &self.joins[last - 1];
        let name = |s: usize| self.slot_name(s);
        let on: Vec<String> = join
            .on
            .iter()
            .map(|e| crate::explain::expr(e, &name))
            .collect();
        out.push(format!("Join {:?} on=[{}]", join.kind, on.join(", ")));
        out.nest(|out| {
            for e in &join.after {
                out.push(format!("Filter {}", crate::explain::expr(e, &name)));
            }
            self.explain_upto(last - 1, env, storage, out)?;
            self.explain_leaf(last, env, storage, out)
        })
    }

    fn explain_leaf(
        &self,
        l: usize,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let leaf = &self.leaves[l];
        match &leaf.plan {
            Some(p) => p.explain(env, storage, None, out),
            None => {
                out.push(format!("Input [{}]", leaf.names.join(", ")));
                Ok(())
            }
        }
    }

    pub(crate) fn open<'a>(&'a self, env: Env<'a>, storage: &'a dyn Storage) -> Result<Joined<'a>> {
        let order = self.order(storage);
        let (mut steps, base) = self.steps(&order, env.params)?;
        let mut held = Reservation::new(env.rc);
        let mut out_pos: Vec<usize> = Vec::with_capacity(self.read.len());
        for &s in &self.read {
            let (l, ls) = self.owner[s];
            out_pos.push(base[l] + self.leaves[l].carried_pos(ls));
        }
        let mut joined = Joined {
            plan: self,
            env,
            storage,
            order,
            hashed: Vec::new(),
            source: SourceRows::Empty,
            buf: VecDeque::new(),
            pending: Vec::new(),
            out_pos,
            window: None,
            steps: Vec::new(),
            held: Reservation::new(env.rc),
        };
        if let Some((order, want)) = &self.window
            && self.window_keys(&steps)
        {
            joined.window = Some((order.as_slice(), *want));
            joined.steps = steps;
            joined.fill_window()?;
            return Ok(joined);
        }
        let leaves: Vec<&Leaf> = joined.order.iter().map(|&l| &self.leaves[l]).collect();
        let (source, build0, swapped) =
            first_join(env, storage, &leaves, &mut steps[0], &mut held)?;
        let empty = |kind: JoinKind, b: &Build| {
            b.len == 0 && matches!(kind, JoinKind::Inner | JoinKind::Semi)
        };
        let mut source = if empty(steps[0].kind, &build0) {
            SourceRows::Empty
        } else {
            source
        };
        let mut hashed = Vec::with_capacity(steps.len());
        hashed.push(Hashed {
            build: build0,
            swapped,
        });
        for (j, st) in steps.iter().enumerate().skip(1) {
            let build = build_leaf(env, storage, leaves[j + 1], &st.build_keys, None, &mut held)?;
            if empty(st.kind, &build) {
                source = SourceRows::Empty;
            }
            hashed.push(Hashed {
                build,
                swapped: false,
            });
        }
        joined.hashed = hashed;
        joined.source = source;
        joined.steps = steps;
        joined.held = held;
        Ok(joined)
    }

    /// Whether every join of the window plan reads at most one row a probe row by key.
    fn window_keys(&self, steps: &[Step]) -> bool {
        steps.iter().enumerate().all(|(j, st)| {
            let leaf = &self.leaves[j + 1];
            match st.build_keys.as_slice() {
                [r] => leaf.primary_key(*r),
                _ => false,
            }
        })
    }
}

/// `exprs` and-ed and compiled with `params` bound.
fn compile_all(exprs: Vec<TypedExpr>, params: &[Value]) -> Result<Option<CompiledExpr>> {
    match rizzdb_sql::combine_typed_conjuncts(exprs) {
        Some(e) => compile(&e, Some(params)).map(Some),
        None => Ok(None),
    }
}

/// `e` compiled with `params` bound (`None`: each parameter `NULL`).
fn compile(e: &TypedExpr, params: Option<&[Value]>) -> Result<CompiledExpr> {
    let mut e = e.clone();
    select::bind_params(&mut e, params)?;
    compile_typed_expr(&e).ok_or_else(|| Error::InvalidQuery {
        message: "expression outside the evaluator".into(),
    })
}

/// `leaf`'s rows (read by `keys` of build slot `keys_of[0]` when given) hashed on `keys_of`.
fn build_leaf(
    env: Env<'_>,
    storage: &dyn Storage,
    leaf: &Leaf,
    keys_of: &[usize],
    keys: Option<&[&Column]>,
    held: &mut Reservation<'_>,
) -> Result<Build> {
    let pos: Vec<usize> = keys_of.iter().map(|&k| leaf.carried_pos(k)).collect();
    let batches = match keys {
        Some(cols) => {
            let values = key_values(cols);
            if values.is_empty() {
                Vec::new()
            } else {
                leaf.collect(env, storage, Some((keys_of[0], values)), held)?
            }
        }
        None => leaf.collect(env, storage, None, held)?,
    };
    let (cols, len) = concat(batches, &leaf.carried_types());
    Build::new(&env, cols, len, &pos, held)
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

/// The first join's streamed rows and hashed side, and whether the sides are swapped.
fn first_join<'a>(
    env: Env<'a>,
    storage: &'a dyn Storage,
    leaves: &[&'a Leaf],
    step: &mut Step,
    held: &mut Reservation<'_>,
) -> Result<(SourceRows<'a>, Build, bool)> {
    let kind = step.kind;
    let (leaf0, leaf1) = (leaves[0], leaves[1]);
    let right_keys = step.build_keys.clone();
    // The first leaf's slot of each probe key.
    let left_keys: Vec<usize> = step.probe_keys.iter().map(|&p| leaf0.carried[p]).collect();
    let (rows0, rows1) = (leaf0.rows(storage).0, leaf1.rows(storage).0);
    let small = |leaf: &Leaf, rows: Option<u64>| {
        !leaf.pushed.is_empty() || rows.is_some_and(|r| r <= KEY_LOOKUP_MAX_KEYS as u64)
    };
    let first = match (left_keys.as_slice(), right_keys.as_slice()) {
        ([l], [r]) => {
            let (lk, rk) = (leaf0.keyed(storage, *l), leaf1.keyed(storage, *r));
            let (lf, rf) = (!leaf0.pushed.is_empty(), !leaf1.pushed.is_empty());
            // A derived table has no estimate: its first rows tell whether it is small.
            let small0 = small(leaf0, rows0) || leaf0.table.is_none();
            if rk && (!lk || (!rf && lf)) && small0 {
                First::DriveLeft
            } else if kind == JoinKind::Inner && lk && (!rk || (!lf && rf)) && small(leaf1, rows1) {
                First::DriveRight
            } else {
                First::Normal
            }
        }
        _ => First::Normal,
    };
    let larger = matches!((rows1, rows0), (Some(x), Some(y)) if x > y);
    let first = if first == First::Normal && kind == JoinKind::Inner && larger {
        First::Swapped
    } else {
        first
    };
    let probe_left = step.probe_keys.clone();
    let probe_right: Vec<usize> = right_keys.iter().map(|&r| leaf1.carried_pos(r)).collect();
    let stream = |leaf: &'a Leaf| -> Result<SourceRows<'a>> {
        Ok(SourceRows::Rows(Box::new(leaf.plan().rows(env, storage)?)))
    };
    let (source, build, swapped) = match first {
        First::Normal => {
            let b = build_leaf(env, storage, leaf1, &right_keys, None, held)?;
            (stream(leaf0)?, b, false)
        }
        First::Swapped => {
            let b = build_leaf(env, storage, leaf0, &left_keys, None, held)?;
            (stream(leaf1)?, b, true)
        }
        First::DriveLeft if leaf0.table.is_none() => {
            match collect_upto(leaf0, env, storage, KEY_LOOKUP_MAX_KEYS, held)? {
                (buf, None) => {
                    let key_cols: Vec<&Column> =
                        buf.iter().map(|b| &b.columns()[probe_left[0]]).collect();
                    let b = build_leaf(env, storage, leaf1, &right_keys, Some(&key_cols), held)?;
                    (SourceRows::Batches(buf.into_iter()), b, false)
                }
                (buf, Some(rest)) => {
                    let b = build_leaf(env, storage, leaf1, &right_keys, None, held)?;
                    (
                        SourceRows::Prefixed(buf.into_iter(), Box::new(rest)),
                        b,
                        false,
                    )
                }
            }
        }
        First::DriveLeft => {
            let buf = leaf0.collect(env, storage, None, held)?;
            let rows: usize = buf.iter().map(ResultBatch::len).sum();
            if rows <= KEY_LOOKUP_MAX_KEYS {
                let key_cols: Vec<&Column> =
                    buf.iter().map(|b| &b.columns()[probe_left[0]]).collect();
                let b = build_leaf(env, storage, leaf1, &right_keys, Some(&key_cols), held)?;
                (SourceRows::Batches(buf.into_iter()), b, false)
            } else if kind == JoinKind::Inner && rows1.is_some_and(|r| r > rows as u64) {
                let (cols, len) = concat(buf, &leaf0.carried_types());
                let b = Build::new(&env, cols, len, &probe_left, held)?;
                (stream(leaf1)?, b, true)
            } else {
                let b = build_leaf(env, storage, leaf1, &right_keys, None, held)?;
                (SourceRows::Batches(buf.into_iter()), b, false)
            }
        }
        First::DriveRight => {
            let b = build_leaf(env, storage, leaf1, &right_keys, None, held)?;
            if b.len <= KEY_LOOKUP_MAX_KEYS {
                let values = key_values(&[&b.cols[probe_right[0]]]);
                if values.is_empty() {
                    // An inner join: no key, no row.
                    (SourceRows::Empty, b, false)
                } else {
                    let rows = leaf0
                        .plan()
                        .rows_keyed(env, storage, left_keys[0], values)?;
                    (SourceRows::Rows(Box::new(rows)), b, false)
                }
            } else {
                (stream(leaf0)?, b, false)
            }
        }
    };
    if swapped {
        step.probe_keys = probe_right;
    }
    Ok((source, build, swapped))
}

/// Where the first rows come from.
enum SourceRows<'a> {
    Rows(Box<select::Rows<'a>>),
    Batches(std::vec::IntoIter<ResultBatch>),
    /// Rows already read, then the rest.
    Prefixed(std::vec::IntoIter<ResultBatch>, Box<select::Rows<'a>>),
    /// An inner join with an empty hashed side: no row.
    Empty,
}

/// A batch some joins in: its rows from `start` still go through step `step` on.
struct Pending {
    step: usize,
    batch: ResultBatch,
    start: usize,
}

/// The joined rows of a [`JoinPlan`], as batches of its `read` columns.
pub(crate) struct Joined<'a> {
    plan: &'a JoinPlan,
    env: Env<'a>,
    storage: &'a dyn Storage,
    /// The leaves in join order.
    order: Vec<usize>,
    steps: Vec<Step>,
    hashed: Vec<Hashed>,
    source: SourceRows<'a>,
    /// Joined batches not handed out yet (a window plan's).
    buf: VecDeque<ResultBatch>,
    /// The batches being joined, one a step: each step's rows from `start` are still to probe.
    pending: Vec<Pending>,
    /// The joined batch column of each `read` slot.
    out_pos: Vec<usize>,
    window: Option<(&'a [(usize, Order)], usize)>,
    held: Reservation<'a>,
}

impl Iterator for Joined<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(b) = self.buf.pop_front() {
            return Some(Ok(self.project(b)));
        }
        match self.advance() {
            Ok(Some(b)) => Some(Ok(self.project(b))),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

impl Joined<'_> {
    /// `batch`'s `read` columns (one `NULL` column of its rows when none is read).
    fn project(&self, batch: ResultBatch) -> ResultBatch {
        let n = batch.len();
        if self.out_pos.is_empty() {
            let mut c = Column::with_capacity(DataType::Bool, n);
            for _ in 0..n {
                c.push_null();
            }
            return ResultBatch::new(vec![c]);
        }
        let mut input = batch.into_columns();
        let mut cols = Vec::with_capacity(self.out_pos.len());
        for (i, &p) in self.out_pos.iter().enumerate() {
            cols.push(if self.out_pos[i + 1..].contains(&p) {
                input[p].clone()
            } else {
                std::mem::replace(&mut input[p], Column::empty(DataType::Bool))
            });
        }
        ResultBatch::new(cols)
    }

    /// The next joined batch: the deepest pending chunk is joined on one step at a time, so
    /// at most one bounded chunk a join is held besides the hashed sides.
    fn advance(&mut self) -> Result<Option<ResultBatch>> {
        loop {
            let Some(top) = self.pending.last_mut() else {
                let batch = match &mut self.source {
                    SourceRows::Rows(rows) => match rows.next() {
                        Some(b) => b?,
                        None => return Ok(None),
                    },
                    SourceRows::Batches(it) => match it.next() {
                        Some(b) => b,
                        None => return Ok(None),
                    },
                    SourceRows::Prefixed(first, rest) => match first.next() {
                        Some(b) => b,
                        None => match rest.next() {
                            Some(b) => b?,
                            None => return Ok(None),
                        },
                    },
                    SourceRows::Empty => return Ok(None),
                };
                self.env.rc.check_cancel()?;
                self.pending.push(Pending {
                    step: 0,
                    batch,
                    start: 0,
                });
                continue;
            };
            let j = top.step;
            if j == self.steps.len() {
                let done = self.pending.pop().expect("a pending batch");
                return Ok(Some(done.batch));
            }
            if top.start >= top.batch.len() {
                self.pending.pop();
                continue;
            }
            let step = &self.steps[j];
            let Some(b) =
                probe_chunk(&self.env, step, &self.hashed[j], &top.batch, &mut top.start)?
            else {
                continue;
            };
            let b = match &step.after {
                Some(f) => match filter_batch(b, f, &self.env)? {
                    Some(b) if !b.is_empty() => b,
                    _ => continue,
                },
                None => b,
            };
            self.pending.push(Pending {
                step: j + 1,
                batch: b,
                start: 0,
            });
        }
    }

    /// The window plan: the first table read in order a window at a time, each join reading
    /// its table by the window's keys, the window doubling until it yields the wanted rows
    /// or the table ends.
    fn fill_window(&mut self) -> Result<()> {
        let Some((_, want)) = self.window else {
            return Ok(());
        };
        let (env, storage) = (self.env, self.storage);
        let leaves = &self.plan.leaves;
        let first = leaves[0]
            .ordered
            .as_ref()
            .expect("a window plan is ordered");
        let mut window = want.max(1);
        loop {
            let mut held = Reservation::new(env.rc);
            let mut read_batches = Vec::new();
            for rb in first.run_limited(env, storage, window)? {
                let rb = rb?;
                held.grow(columns_bytes(rb.columns(), rb.len()))?;
                read_batches.push(rb);
            }
            let read: usize = read_batches.iter().map(ResultBatch::len).sum();
            if read == 0 {
                return Ok(());
            }
            let (cols, _) = concat(read_batches, &leaves[0].carried_types());
            let mut batches = vec![ResultBatch::new(cols)];
            for (j, step) in self.steps.iter().enumerate() {
                let keys: Vec<&Column> = batches
                    .iter()
                    .map(|b| &b.columns()[step.probe_keys[0]])
                    .collect();
                let build = build_leaf(
                    env,
                    storage,
                    &leaves[j + 1],
                    &step.build_keys,
                    Some(&keys),
                    &mut held,
                )?;
                let h = Hashed {
                    build,
                    swapped: false,
                };
                let mut next = Vec::new();
                for b in &batches {
                    probe(&env, step, &h, b, &mut |out| {
                        let out = match &step.after {
                            Some(f) => match filter_batch(out, f, &env)? {
                                Some(b) if !b.is_empty() => b,
                                _ => return Ok(()),
                            },
                            None => out,
                        };
                        held.grow(columns_bytes(out.columns(), out.len()))?;
                        next.push(out);
                        Ok(())
                    })?;
                }
                batches = next;
            }
            let rows: usize = batches.iter().map(ResultBatch::len).sum();
            if rows >= want || read < window {
                self.buf.extend(batches);
                self.held = held;
                return Ok(());
            }
            window = window.saturating_mul(2);
        }
    }
}
