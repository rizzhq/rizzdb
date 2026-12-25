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

/// One side of an equi-join key, over a batch's carried columns.
#[derive(Clone)]
enum JoinKey {
    Slot(usize),
    Expr(CompiledExpr),
}

/// Build-side equi-join key before mapping bare column slots through `Leaf::carried_pos`.
#[derive(Clone)]
enum BuildKey {
    /// Raw leaf slot (used for primary-key / index lookup checks).
    Slot(usize),
    /// Compiled expression already mapped to the build leaf's carried column positions.
    Expr(CompiledExpr),
}

impl BuildKey {
    fn to_join_key(&self, leaf: &Leaf) -> JoinKey {
        match self {
            Self::Slot(s) => JoinKey::Slot(leaf.carried_pos(*s)),
            Self::Expr(e) => JoinKey::Expr(e.clone()),
        }
    }
}

enum KeyCol<'a> {
    Borrow(&'a Column),
    Owned(Column),
}

impl KeyCol<'_> {
    fn as_ref(&self) -> &Column {
        match self {
            Self::Borrow(c) => c,
            Self::Owned(c) => c,
        }
    }
}

fn eval_join_keys<'a>(
    keys: &[JoinKey],
    batch: &'a ResultBatch,
    env: &Env<'_>,
) -> Result<Vec<KeyCol<'a>>> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        match k {
            JoinKey::Slot(p) => out.push(KeyCol::Borrow(&batch.columns()[*p])),
            JoinKey::Expr(e) => out.push(KeyCol::Owned(eval_column(e, batch, env)?)),
        }
    }
    Ok(out)
}

fn equi_key_types_compat(lhs: &TypedExpr, rhs: &TypedExpr) -> bool {
    let (Some(lt), Some(rt)) = (lhs.data_type(), rhs.data_type()) else {
        return false;
    };
    (lt == rt || (lt.is_integer() && rt.is_integer()))
        && select::covered(lhs)
        && select::covered(rhs)
}

/// If `e` is an equality `lhs = rhs` whose sides each reference a single distinct leaf, returns
/// those two leaf indices for join-order edge discovery.
fn expr_eq_leaves(e: &TypedExpr, owner: &[(usize, usize)]) -> Option<(usize, usize)> {
    let TypedExpr::Cmp {
        op: CmpOp::Eq,
        lhs,
        rhs,
    } = e
    else {
        return None;
    };
    if !equi_key_types_compat(lhs, rhs) {
        return None;
    }
    let single_leaf = |expr: &TypedExpr| -> Option<usize> {
        let mut s = Vec::new();
        slots(expr, &mut s);
        let first = owner[*s.first()?].0;
        s.iter().all(|&x| owner[x].0 == first).then_some(first)
    };
    let (la, lb) = (single_leaf(lhs)?, single_leaf(rhs)?);
    (la != lb).then_some((la, lb))
}

/// If `e` is an equality `lhs = rhs` where one side depends only on `leaf` and the other side
/// depends only on already-placed leaves `!= leaf`, returns `Some((probe_expr, build_expr))`.
fn equi_join_pair<'a>(
    e: &'a TypedExpr,
    owner: &[(usize, usize)],
    placed: &[bool],
    leaf: usize,
) -> Option<(&'a TypedExpr, &'a TypedExpr)> {
    let TypedExpr::Cmp {
        op: CmpOp::Eq,
        lhs,
        rhs,
    } = e
    else {
        return None;
    };
    if !equi_key_types_compat(lhs, rhs) {
        return None;
    }
    let (mut ls, mut rs) = (Vec::new(), Vec::new());
    slots(lhs, &mut ls);
    slots(rhs, &mut rs);
    if ls.is_empty() || rs.is_empty() {
        return None;
    }
    let only_leaf = |s: &[usize]| s.iter().all(|&x| owner[x].0 == leaf);
    let only_probe = |s: &[usize]| {
        s.iter().all(|&x| {
            let l = owner[x].0;
            l != leaf && placed[l]
        })
    };
    if only_probe(&ls) && only_leaf(&rs) {
        Some((lhs, rhs))
    } else if only_leaf(&ls) && only_probe(&rs) {
        Some((rhs, lhs))
    } else {
        None
    }
}

/// One input of the `FROM` clause: a table or a derived table.
#[derive(Clone, Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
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
            }
            | BoundFrom::CteRef {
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
        if matches!(
            def.columns[col.index()].data_type,
            DataType::Float32 | DataType::Float64
        ) {
            return false;
        }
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

    /// Like [`Self::collect`], returning `Ok(None)` without latching `MemoryBudgetExceeded` if
    /// the query budget is exceeded (allowing the join to spill; `ADR-0080`).
    fn try_collect(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        keys: Option<(usize, Vec<Value>)>,
        held: &mut Reservation<'_>,
    ) -> Result<Option<Vec<ResultBatch>>> {
        let rows = match keys {
            Some((slot, values)) => self.plan().rows_keyed(env, storage, slot, values)?,
            None => self.plan().rows(env, storage)?,
        };
        let mut out = Vec::new();
        let mut max_batch_bytes = 0usize;
        for rb in rows {
            let rb = rb?;
            let bytes = columns_bytes(rb.columns(), rb.len());
            max_batch_bytes = max_batch_bytes.max(bytes);
            if !held.try_grow(bytes)? {
                return Ok(None);
            }
            out.push(rb);
            if env.rc.remaining_bytes().is_some_and(|rem| {
                rem < max_batch_bytes
                    .max(env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            }) {
                return Ok(None);
            }
        }
        Ok(Some(out))
    }
}

/// The leaf's rows up to `cap`, held against `held`, and the rest of its rows when there are
/// more; returns `Ok(None)` without latching on budget refusal when `soft` is true.
fn collect_upto<'a>(
    leaf: &'a Leaf,
    env: Env<'a>,
    storage: &'a dyn Storage,
    cap: usize,
    held: &mut Reservation<'_>,
    soft: bool,
) -> Result<Option<(Vec<ResultBatch>, Option<select::Rows<'a>>)>> {
    let mut rows = leaf.plan().rows(env, storage)?;
    let (mut out, mut len) = (Vec::new(), 0);
    let mut max_batch_bytes = 0usize;
    while len <= cap {
        let Some(rb) = rows.next() else {
            return Ok(Some((out, None)));
        };
        let rb = rb?;
        let bytes = columns_bytes(rb.columns(), rb.len());
        max_batch_bytes = max_batch_bytes.max(bytes);
        if soft {
            if !held.try_grow(bytes)? {
                return Ok(None);
            }
        } else {
            held.grow(bytes)?;
        }
        len += rb.len();
        out.push(rb);
        if soft
            && env.rc.remaining_bytes().is_some_and(|rem| {
                rem < max_batch_bytes
                    .max(env.rc.scan_batch_headroom())
                    .saturating_add(8192)
            })
        {
            return Ok(None);
        }
    }
    Ok(Some((out, Some(rows))))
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

/// The `i64` of row `i` of an integer or `i64`-backed column (`None` for `NULL`).
fn i64_at(col: &Column, i: usize) -> Option<i64> {
    if !col.validity()[i] {
        return None;
    }
    match col.data() {
        ColumnVec::Int16(v) => Some(i64::from(v[i])),
        ColumnVec::Int32(v) => Some(i64::from(v[i])),
        ColumnVec::Int64(v) => Some(v[i]),
        _ => match col.get(i).physical() {
            rizzdb_core::Physical::I16(x) => Some(i64::from(x)),
            rizzdb_core::Physical::I32(x) => Some(i64::from(x)),
            rizzdb_core::Physical::I64(x) => Some(x),
            _ => None,
        },
    }
}

/// Build rows grouped by key: group `g`'s rows are `rows[start[g]..start[g + 1]]`.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct Groups<K> {
    map: HashMap<K, u32, Fx>,
    start: rizzdb_core::TrackedVec<usize>,
    rows: rizzdb_core::TrackedVec<usize>,
}

impl<K: std::hash::Hash + Eq> Groups<K> {
    /// Groups the rows `0..len` by `key` (`None`: the row has no key).
    fn new(env: &Env<'_>, len: usize, mut key: impl FnMut(usize) -> Option<K>) -> Result<Self> {
        let res = env.rc.tracked_resources();
        let mut map: HashMap<K, u32, Fx> = HashMap::with_capacity_and_hasher(len, Fx::default());
        let mut group = rizzdb_core::TrackedVec::new_query(res.clone());
        group.try_resize(len, u32::MAX)?;
        let mut counts: rizzdb_core::TrackedVec<usize> =
            rizzdb_core::TrackedVec::new_query(res.clone());
        for (i, g) in group.iter_mut().enumerate() {
            if i & 0xfff == 0 {
                env.rc.check_cancel()?;
            }
            if let Some(k) = key(i) {
                let next = u32::try_from(counts.len()).expect("fewer groups than rows");
                let id = *map.entry(k).or_insert(next);
                if id == next {
                    counts.try_push(0)?;
                }
                counts[id as usize] += 1;
                *g = id;
            }
        }
        let mut start = rizzdb_core::TrackedVec::try_with_capacity_query(
            counts.len().saturating_add(1),
            res.clone(),
        )?;
        let mut at = 0;
        for c in &counts {
            start.try_push(at)?;
            at += c;
        }
        start.try_push(at)?;
        drop(counts);
        let mut fill = start.try_clone()?;
        let mut rows = rizzdb_core::TrackedVec::new_query(res);
        rows.try_resize(at, 0usize)?;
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
        // `start` and `rows` are `TrackedVec<usize>` and already accounted to `env.rc`.
        self.map.len() * (std::mem::size_of::<K>() + 8)
    }
}

/// The build rows by key (`NULL` keys are left out).
enum KeyTable {
    /// No key: every row matches.
    All(rizzdb_core::TrackedVec<usize>),
    /// One key of an `i64`-backed type.
    I64(Groups<i64>),
    /// One `i64` key with one row a value and the values close together: the row of `lo + i`
    /// at `rows[i]` ([`NONE`] for none).
    Dense {
        lo: i64,
        rows: rizzdb_core::TrackedVec<usize>,
    },
    Values(Groups<Vec<SqlSetKey>>),
}

impl KeyTable {
    fn new(env: &Env<'_>, keys: &[&Column], len: usize) -> Result<Self> {
        let res = env.rc.tracked_resources();
        if keys.is_empty() {
            let mut all = rizzdb_core::TrackedVec::try_with_capacity_query(len, res)?;
            for i in 0..len {
                all.try_push(i)?;
            }
            return Ok(Self::All(all));
        }
        if let [key] = keys
            && key.data_type().is_integer()
        {
            let groups = Groups::new(env, len, |i| i64_at(key, i))?;
            return Ok(Self::dense(&groups, res)?.unwrap_or(Self::I64(groups)));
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

    fn dense(groups: &Groups<i64>, res: rizzdb_core::ctx::SharedResources) -> Result<Option<Self>> {
        let Some(&lo) = groups.map.keys().min() else {
            return Ok(None);
        };
        let Some(&hi) = groups.map.keys().max() else {
            return Ok(None);
        };
        let Ok(span) = usize::try_from(i128::from(hi) - i128::from(lo)) else {
            return Ok(None);
        };
        if span >= groups.map.len().saturating_mul(4) || groups.rows.len() != groups.map.len() {
            return Ok(None);
        }
        let mut rows = rizzdb_core::TrackedVec::new_query(res);
        match rows.try_resize(span.saturating_add(1), NONE) {
            Ok(()) => {}
            Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) => return Ok(None),
            Err(err) => return Err(err),
        }
        for (k, &g) in &groups.map {
            let Ok(idx) = usize::try_from(i128::from(*k) - i128::from(lo)) else {
                return Ok(None);
            };
            rows[idx] = groups.rows[groups.start[g as usize]];
        }
        Ok(Some(Self::Dense { lo, rows }))
    }

    /// Bytes beyond the build columns and `TrackedVec` buffers already accounted via `env.rc`.
    fn bytes(&self) -> usize {
        match self {
            Self::All(_) | Self::Dense { .. } => 0,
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
            Self::All(rows) => rows.as_slice(),
            Self::Values(_) => unreachable!("an i64 key table"),
        }
    }

    /// The build rows matching probe row `i` of `keys`.
    fn get<'a>(&'a self, keys: &[&Column], i: usize, one: &'a mut [usize; 1]) -> &'a [usize] {
        match self {
            Self::All(rows) => rows.as_slice(),
            Self::I64(_) | Self::Dense { .. } => {
                let k = if keys[0].data_type().is_integer() {
                    i64_at(keys[0], i)
                } else {
                    let v = keys[0].get(i);
                    match v.try_coerce_cmp_literal(DataType::Int64) {
                        Some(Value::Int64(n)) => Some(n),
                        _ => None,
                    }
                };
                match k {
                    Some(k) => self.get_i64(k, one),
                    None => &[],
                }
            }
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
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
            (KeyTable::I64(_) | KeyTable::Dense { .. }, [k])
                if k.data_type() == DataType::Int64 =>
            {
                match k.data() {
                    ColumnVec::Int64(v) => Some((v.as_slice(), k.validity())),
                    _ => None,
                }
            }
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
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct Build {
    cols: Vec<Column>,
    len: usize,
    table: KeyTable,
}

impl Build {
    fn build_table(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
    ) -> Result<(Vec<Column>, KeyTable)> {
        if keys.iter().all(|k| matches!(k, JoinKey::Slot(_))) {
            let key_cols: Vec<&Column> = keys
                .iter()
                .map(|k| match k {
                    JoinKey::Slot(p) => &cols[*p],
                    JoinKey::Expr(_) => unreachable!(),
                })
                .collect();
            let table = KeyTable::new(env, &key_cols, len)?;
            return Ok((cols, table));
        }
        let rb = ResultBatch::new(cols);
        let key_cols = eval_join_keys(keys, &rb, env)?;
        let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
        let table = KeyTable::new(env, &key_refs, len)?;
        drop(key_cols);
        Ok((rb.into_columns(), table))
    }

    fn new(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let _t = profile::timer(Phase::JoinBuild);
        profile::count(Counter::JoinBuildRows, len as u64);
        let (cols, table) = Self::build_table(env, cols, len, keys)?;
        held.grow(table.bytes())?;
        Ok(Self { cols, len, table })
    }

    fn try_new(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
    ) -> Result<Option<Self>> {
        let _t = profile::timer(Phase::JoinBuild);
        profile::count(Counter::JoinBuildRows, len as u64);
        let (cols, table) = match Self::build_table(env, cols, len, keys) {
            Ok(v) => v,
            Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
        if !held.try_grow(table.bytes())? {
            return Ok(None);
        }
        Ok(Some(Self { cols, len, table }))
    }
}

/// One join of the chain, as it runs.
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct Step {
    kind: JoinKind,
    /// The key columns or expressions of a probe batch.
    probe_keys: Vec<JoinKey>,
    /// The key slots or expressions of the joined table.
    build_keys: Vec<BuildKey>,
    /// The rest of `ON`, over the joined batch.
    residual: Option<CompiledExpr>,
    /// `WHERE` conjuncts that run after this join, over the joined batch.
    after: Option<CompiledExpr>,
}

/// A step's hashed side.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct Hashed {
    build: Build,
    /// The build side is the first table and the probe side the second (an inner join whose
    /// second table streams).
    swapped: bool,
    /// Packed bitset of build rows matched by at least one probe row (`Right` and `Full` joins
    /// only; empty for other join kinds).
    matched: Vec<u8>,
}

impl Hashed {
    fn new(
        build: Build,
        swapped: bool,
        kind: JoinKind,
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let matched = if matches!(kind, JoinKind::Right | JoinKind::Full) {
            let bytes = build.len.div_ceil(8);
            held.grow(bytes)?;
            vec![0u8; bytes]
        } else {
            Vec::new()
        };
        Ok(Self {
            build,
            swapped,
            matched,
        })
    }

    fn try_new(
        build: Build,
        swapped: bool,
        kind: JoinKind,
        held: &mut Reservation<'_>,
    ) -> Result<Option<Self>> {
        let matched = if matches!(kind, JoinKind::Right | JoinKind::Full) {
            let bytes = build.len.div_ceil(8);
            if !held.try_grow(bytes)? {
                return Ok(None);
            }
            vec![0u8; bytes]
        } else {
            Vec::new()
        };
        Ok(Some(Self {
            build,
            swapped,
            matched,
        }))
    }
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
    h: &mut Hashed,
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
    h: &mut Hashed,
    batch: &ResultBatch,
    start: &mut usize,
) -> Result<Option<ResultBatch>> {
    let _t = profile::timer(Phase::JoinProbe);
    let n = batch.len();
    let key_cols = eval_join_keys(&step.probe_keys, batch, env)?;
    let keys: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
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
        if matches!(step.kind, JoinKind::Right | JoinKind::Full) {
            for &r in &bi {
                bit_set(&mut h.matched, r);
            }
        }
        if matches!(step.kind, JoinKind::Left | JoinKind::Full) {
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
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct Join {
    kind: JoinKind,
    /// `ON`, and the inner join's `WHERE` conjuncts that first have their columns here.
    on: Vec<TypedExpr>,
    /// `WHERE` conjuncts that run after this outer join.
    after: Vec<TypedExpr>,
}

/// A planned join of a statement's `FROM` tables, producing the columns of `read`.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
        let last_left_nullable = joins
            .iter()
            .rposition(|j| matches!(j.kind, JoinKind::Right | JoinKind::Full));
        let leaf_nullable: Vec<bool> = (0..leaves.len())
            .map(|l| {
                (l > 0 && matches!(joins[l - 1].kind, JoinKind::Left | JoinKind::Full))
                    || last_left_nullable.is_some_and(|k| l <= k)
            })
            .collect();
        // `WHERE`: each conjunct runs where its columns first exist, never pushed below a join
        // that can NULL-supply any of its leaves.
        let mut parts = Vec::new();
        if let Some(f) = &s.filter {
            conjuncts(f.clone(), &mut parts);
        }
        for c in parts {
            let c = map_slots(&c, &|x| stmt[x]);
            match leaf_set(&c).as_slice() {
                [] => match last_left_nullable {
                    None => leaves[0].pushed.push(c),
                    Some(k) => joins[k].after.push(c),
                },
                [l] if !leaf_nullable[*l] => {
                    let c = local(*l, &c);
                    leaves[*l].pushed.push(c);
                }
                [l] => {
                    let target = l
                        .saturating_sub(1)
                        .max(last_left_nullable.filter(|&k| *l <= k).unwrap_or(0));
                    joins[target].after.push(c);
                }
                [.., last] => {
                    let target = last - 1;
                    if let Some(k) = last_left_nullable.filter(|&k| target < k) {
                        joins[k].after.push(c);
                    } else {
                        let j = &mut joins[target];
                        if j.kind == JoinKind::Inner {
                            j.on.push(c);
                        } else {
                            j.after.push(c);
                        }
                    }
                }
            }
        }
        // `ON`: a conjunct on the joined table alone runs in its plan unless this join preserves
        // unmatched right rows (`RIGHT`/`FULL`).
        for (j, join) in joins.iter_mut().enumerate() {
            if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
                continue;
            }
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
        let window = if last_left_nullable.is_some() {
            None
        } else {
            window.filter(|(order, _)| order.iter().all(|&(s, _)| owner[s].0 == 0))
        };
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
        // The equality keys (columns or expressions) between two leaves.
        let mut edges: Vec<(usize, usize)> = Vec::new();
        for e in self.joins.iter().flat_map(|j| &j.on) {
            if let Some((la, lb)) = expr_eq_leaves(e, &self.owner) {
                edges.push((la, lb));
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
                if let Some((p_expr, b_expr)) = equi_join_pair(e, &self.owner, &placed, l) {
                    let unwrap_same_domain = |expr: &TypedExpr| -> Option<usize> {
                        let slot = crate::access::unwrap_lossless_column(expr)?;
                        let target_dt = expr.data_type()?;
                        let (owner_leaf, leaf_slot) = self.owner[slot];
                        let raw_dt = self.leaves[owner_leaf].types[leaf_slot];
                        (raw_dt == target_dt || (raw_dt.is_integer() && target_dt.is_integer()))
                            .then_some(slot)
                    };
                    let pk = match unwrap_same_domain(p_expr) {
                        Some(slot) => JoinKey::Slot(pos(slot)),
                        None => JoinKey::Expr(compile(&map_slots(p_expr, &pos), Some(params))?),
                    };
                    let bk = match unwrap_same_domain(b_expr) {
                        Some(slot) => BuildKey::Slot(self.owner[slot].1),
                        None => {
                            let build_pos = |s: usize| self.leaves[l].carried_pos(self.owner[s].1);
                            BuildKey::Expr(compile(&map_slots(b_expr, &build_pos), Some(params))?)
                        }
                    };
                    probe_keys.push(pk);
                    build_keys.push(bk);
                    continue;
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

    /// The name `EXPLAIN` gives output column `i` of the join (mapped through `self.read`).
    pub(crate) fn output_slot_name(&self, i: usize) -> String {
        self.read
            .get(i)
            .map_or_else(|| format!("${i}"), |&raw| self.slot_name(raw))
    }

    /// Pushes the `EXPLAIN` lines of the join, in the statement's order of its inputs, to
    /// `out` (ADR-0086).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let window_want = self.window.as_ref().and_then(|(_, want)| {
            let order = self.order(storage);
            self.steps(&order, env.params)
                .ok()
                .filter(|(steps, _)| self.window_keys(steps))
                .map(|_| *want)
        });
        self.explain_upto(self.leaves.len() - 1, window_want, env, storage, out)
    }

    /// The lines of the inputs up to leaf `last`, joined.
    fn explain_upto(
        &self,
        last: usize,
        window_want: Option<usize>,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        if last == 0 {
            return self.explain_leaf(0, window_want, env, storage, out);
        }
        let join = &self.joins[last - 1];
        let name = |s: usize| self.slot_name(s);
        let on: Vec<String> = join
            .on
            .iter()
            .map(|e| crate::explain::expr(e, &name))
            .collect();
        let win = match window_want {
            Some(want) if last == self.leaves.len() - 1 => format!(" window={want}"),
            _ => String::new(),
        };
        out.push(format!("Join {:?}{win} on=[{}]", join.kind, on.join(", ")));
        out.nest(|out| {
            for e in &join.after {
                out.push(format!("Filter {}", crate::explain::expr(e, &name)));
            }
            self.explain_upto(last - 1, window_want, env, storage, out)?;
            self.explain_leaf(last, None, env, storage, out)
        })
    }

    fn explain_leaf(
        &self,
        l: usize,
        window_want: Option<usize>,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let leaf = &self.leaves[l];
        let plan = if l == 0 && window_want.is_some() {
            leaf.ordered.as_ref().or(leaf.plan.as_ref())
        } else {
            leaf.plan.as_ref()
        };
        match plan {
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
            probe_types: Vec::new(),
            source: SourceRows::Empty,
            source_done: false,
            flush_step: 0,
            flush_cursor: 0,
            buf: VecDeque::new(),
            pending: Vec::new(),
            out_pos,
            window: None,
            steps: Vec::new(),
            held: Reservation::new(env.rc),
            spilled_stream: None,
        };
        if let Some((order, want)) = &self.window
            && self.window_keys(&steps)
        {
            joined.window = Some((order.as_slice(), *want));
            joined.steps = steps;
            joined.fill_window()?;
            return Ok(joined);
        }
        let can_spill = storage.create_spill_file().is_some();
        let leaves: Vec<&Leaf> = joined.order.iter().map(|&l| &self.leaves[l]).collect();
        let mut step_probe_types: Vec<Vec<DataType>> = Vec::with_capacity(steps.len());
        let mut cur_probe_types = leaves[0].carried_types();
        for j in 0..steps.len() {
            step_probe_types.push(cur_probe_types.clone());
            cur_probe_types.extend(leaves[j + 1].carried_types());
        }
        let orig_probe_keys0 = steps[0].probe_keys.clone();
        let first_res = first_join(env, storage, &leaves, &mut steps[0], &mut held, can_spill)?;
        let mut spill_needed = false;
        let mut hashed = Vec::with_capacity(steps.len());
        let mut source = SourceRows::Empty;
        let empty = |kind: JoinKind, b: &Build| {
            b.len == 0 && matches!(kind, JoinKind::Inner | JoinKind::Semi)
        };
        if let Some((src, build0, swapped)) = first_res {
            source = if empty(steps[0].kind, &build0) {
                SourceRows::Empty
            } else {
                src
            };
            let h0 = if can_spill {
                Hashed::try_new(build0, swapped, steps[0].kind, &mut held)?
            } else {
                Some(Hashed::new(build0, swapped, steps[0].kind, &mut held)?)
            };
            if let Some(h0) = h0 {
                hashed.push(h0);
                for (j, st) in steps.iter().enumerate().skip(1) {
                    let bkeys: Vec<JoinKey> = st
                        .build_keys
                        .iter()
                        .map(|k| k.to_join_key(leaves[j + 1]))
                        .collect();
                    let maybe = if can_spill {
                        try_build_leaf(env, storage, leaves[j + 1], &bkeys, None, &mut held)?
                    } else {
                        Some(build_leaf(
                            env,
                            storage,
                            leaves[j + 1],
                            &bkeys,
                            None,
                            &mut held,
                        )?)
                    };
                    match maybe {
                        Some(build) => {
                            if empty(st.kind, &build) {
                                source = SourceRows::Empty;
                            }
                            let h = if can_spill {
                                Hashed::try_new(build, false, st.kind, &mut held)?
                            } else {
                                Some(Hashed::new(build, false, st.kind, &mut held)?)
                            };
                            match h {
                                Some(h) => hashed.push(h),
                                None => {
                                    spill_needed = true;
                                    break;
                                }
                            }
                        }
                        None => {
                            spill_needed = true;
                            break;
                        }
                    }
                }
            } else {
                spill_needed = true;
            }
        } else {
            spill_needed = true;
        }
        if !spill_needed
            && can_spill
            && !matches!(source, SourceRows::Empty)
            && held.bytes() > 0
            && env.rc.remaining_bytes().is_some_and(|rem| {
                rem < env
                    .rc
                    .scan_batch_headroom()
                    .max(crate::spill::OUT_BATCH_BYTES)
                    .saturating_add(8192)
            })
        {
            spill_needed = true;
        }
        if spill_needed {
            // Release all in-memory build state before building the spilling Grace hash pipeline.
            drop(hashed);
            drop(source);
            drop(held);
            steps[0].probe_keys = orig_probe_keys0;
            let mut probe_types = leaves[0].carried_types();
            let mut stream: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> =
                Box::new(leaves[0].plan().rows(env, storage)?);
            for (j, step) in steps.into_iter().enumerate() {
                let build_leaf_ref = leaves[j + 1];
                let build_types = build_leaf_ref.carried_types();
                let build_key_pos: Vec<JoinKey> = step
                    .build_keys
                    .iter()
                    .map(|k| k.to_join_key(build_leaf_ref))
                    .collect();
                let next_probe_types: Vec<DataType> = probe_types
                    .iter()
                    .copied()
                    .chain(build_types.iter().copied())
                    .collect();
                let step_iter = GraceJoinStep::new(
                    env,
                    storage,
                    stream,
                    probe_types,
                    build_leaf_ref,
                    build_types,
                    build_key_pos,
                    step,
                )?;
                stream = Box::new(step_iter);
                probe_types = next_probe_types;
            }
            joined.spilled_stream = Some(stream);
            return Ok(joined);
        }
        joined.hashed = hashed;
        joined.probe_types = step_probe_types;
        joined.source = source;
        joined.steps = steps;
        joined.held = held;
        Ok(joined)
    }

    /// Whether every join of the window plan reads at most one row a probe row by key.
    fn window_keys(&self, steps: &[Step]) -> bool {
        steps.iter().enumerate().all(|(j, st)| {
            let leaf = &self.leaves[j + 1];
            matches!(st.probe_keys.as_slice(), [JoinKey::Slot(_)])
                && match st.build_keys.as_slice() {
                    [BuildKey::Slot(r)] => leaf.primary_key(*r),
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

/// `leaf`'s rows (optionally read by keyed lookup `(raw_slot, probe_key_cols)`) hashed on `keys_of`.
fn build_leaf(
    env: Env<'_>,
    storage: &dyn Storage,
    leaf: &Leaf,
    keys_of: &[JoinKey],
    lookup: Option<(usize, &[&Column])>,
    held: &mut Reservation<'_>,
) -> Result<Build> {
    let batches = match lookup {
        Some((raw_slot, cols)) => {
            let values = key_values(cols);
            if values.is_empty() {
                Vec::new()
            } else {
                leaf.collect(env, storage, Some((raw_slot, values)), held)?
            }
        }
        None => leaf.collect(env, storage, None, held)?,
    };
    let (cols, len) = concat(batches, &leaf.carried_types());
    Build::new(&env, cols, len, keys_of, held)
}

/// Like [`build_leaf`], returning `Ok(None)` without latching `MemoryBudgetExceeded` if the
/// build side exceeds the query budget (`ADR-0080`).
fn try_build_leaf(
    env: Env<'_>,
    storage: &dyn Storage,
    leaf: &Leaf,
    keys_of: &[JoinKey],
    lookup: Option<(usize, &[&Column])>,
    held: &mut Reservation<'_>,
) -> Result<Option<Build>> {
    let batches = match lookup {
        Some((raw_slot, cols)) => {
            let values = key_values(cols);
            if values.is_empty() {
                Vec::new()
            } else {
                match leaf.try_collect(env, storage, Some((raw_slot, values)), held)? {
                    Some(b) => b,
                    None => return Ok(None),
                }
            }
        }
        None => match leaf.try_collect(env, storage, None, held)? {
            Some(b) => b,
            None => return Ok(None),
        },
    };
    let (cols, len) = concat(batches, &leaf.carried_types());
    Build::try_new(&env, cols, len, keys_of, held)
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

/// The first join's streamed rows and hashed side, and whether the sides are swapped. Returns
/// `Ok(None)` without latching `MemoryBudgetExceeded` when `soft` is true and the build side
/// exceeds the query budget.
fn first_join<'a>(
    env: Env<'a>,
    storage: &'a dyn Storage,
    leaves: &[&'a Leaf],
    step: &mut Step,
    held: &mut Reservation<'_>,
    soft: bool,
) -> Result<Option<(SourceRows<'a>, Build, bool)>> {
    let kind = step.kind;
    let (leaf0, leaf1) = (leaves[0], leaves[1]);
    let probe_left = step.probe_keys.clone();
    let probe_right: Vec<JoinKey> = step
        .build_keys
        .iter()
        .map(|k| k.to_join_key(leaf1))
        .collect();
    let (rows0, rows1) = (leaf0.rows(storage).0, leaf1.rows(storage).0);
    let small = |leaf: &Leaf, rows: Option<u64>| {
        !leaf.pushed.is_empty() || rows.is_some_and(|r| r <= KEY_LOOKUP_MAX_KEYS as u64)
    };
    let (first, drive_slots) = match (step.probe_keys.as_slice(), step.build_keys.as_slice()) {
        ([JoinKey::Slot(p0)], [BuildKey::Slot(r0)]) => {
            let l0 = leaf0.carried[*p0];
            let (lk, rk) = (leaf0.keyed(storage, l0), leaf1.keyed(storage, *r0));
            let (lf, rf) = (!leaf0.pushed.is_empty(), !leaf1.pushed.is_empty());
            // A derived table has no estimate: its first rows tell whether it is small.
            let small0 = small(leaf0, rows0) || leaf0.table.is_none();
            if !matches!(kind, JoinKind::Right | JoinKind::Full)
                && rk
                && (!lk || (!rf && lf))
                && small0
            {
                (First::DriveLeft, Some((*p0, l0, *r0)))
            } else if kind == JoinKind::Inner && lk && (!rk || (!lf && rf)) && small(leaf1, rows1) {
                (First::DriveRight, Some((*p0, l0, *r0)))
            } else {
                (First::Normal, None)
            }
        }
        _ => (First::Normal, None),
    };
    let larger = matches!((rows1, rows0), (Some(x), Some(y)) if x > y);
    let first = if first == First::Normal && kind == JoinKind::Inner && larger {
        First::Swapped
    } else {
        first
    };
    let stream = |leaf: &'a Leaf| -> Result<SourceRows<'a>> {
        Ok(SourceRows::Rows(Box::new(leaf.plan().rows(env, storage)?)))
    };
    let build_one = |leaf: &Leaf,
                     keys_of: &[JoinKey],
                     lookup: Option<(usize, &[&Column])>,
                     held: &mut Reservation<'_>|
     -> Result<Option<Build>> {
        if soft {
            try_build_leaf(env, storage, leaf, keys_of, lookup, held)
        } else {
            build_leaf(env, storage, leaf, keys_of, lookup, held).map(Some)
        }
    };
    let (source, build, swapped) = match first {
        First::Normal => {
            let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                return Ok(None);
            };
            (stream(leaf0)?, b, false)
        }
        First::Swapped => {
            let Some(b) = build_one(leaf0, &probe_left, None, held)? else {
                return Ok(None);
            };
            (stream(leaf1)?, b, true)
        }
        First::DriveLeft if leaf0.table.is_none() => {
            let (p0, _, r0) = drive_slots.expect("DriveLeft has slot keys");
            let Some(collected) =
                collect_upto(leaf0, env, storage, KEY_LOOKUP_MAX_KEYS, held, soft)?
            else {
                return Ok(None);
            };
            match collected {
                (buf, None) => {
                    let key_cols: Vec<&Column> = buf.iter().map(|b| &b.columns()[p0]).collect();
                    let Some(b) = build_one(leaf1, &probe_right, Some((r0, &key_cols)), held)?
                    else {
                        return Ok(None);
                    };
                    (SourceRows::Batches(buf.into_iter()), b, false)
                }
                (buf, Some(rest)) => {
                    let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                        return Ok(None);
                    };
                    (
                        SourceRows::Prefixed(buf.into_iter(), Box::new(rest)),
                        b,
                        false,
                    )
                }
            }
        }
        First::DriveLeft => {
            let (p0, _, r0) = drive_slots.expect("DriveLeft has slot keys");
            let buf = if soft {
                let Some(b) = leaf0.try_collect(env, storage, None, held)? else {
                    return Ok(None);
                };
                b
            } else {
                leaf0.collect(env, storage, None, held)?
            };
            let rows: usize = buf.iter().map(ResultBatch::len).sum();
            if rows <= KEY_LOOKUP_MAX_KEYS {
                let key_cols: Vec<&Column> = buf.iter().map(|b| &b.columns()[p0]).collect();
                let Some(b) = build_one(leaf1, &probe_right, Some((r0, &key_cols)), held)? else {
                    return Ok(None);
                };
                (SourceRows::Batches(buf.into_iter()), b, false)
            } else if kind == JoinKind::Inner && rows1.is_some_and(|r| r > rows as u64) {
                let (cols, len) = concat(buf, &leaf0.carried_types());
                let b = if soft {
                    let Some(b) = Build::try_new(&env, cols, len, &probe_left, held)? else {
                        return Ok(None);
                    };
                    b
                } else {
                    Build::new(&env, cols, len, &probe_left, held)?
                };
                (stream(leaf1)?, b, true)
            } else {
                let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                    return Ok(None);
                };
                (SourceRows::Batches(buf.into_iter()), b, false)
            }
        }
        First::DriveRight => {
            let (_, l0, r0) = drive_slots.expect("DriveRight has slot keys");
            let r_pos = leaf1.carried_pos(r0);
            let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                return Ok(None);
            };
            if b.len <= KEY_LOOKUP_MAX_KEYS {
                let values = key_values(&[&b.cols[r_pos]]);
                if values.is_empty() {
                    // An inner join: no key, no row.
                    (SourceRows::Empty, b, false)
                } else {
                    let rows = leaf0.plan().rows_keyed(env, storage, l0, values)?;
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
    Ok(Some((source, build, swapped)))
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
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct Joined<'a> {
    plan: &'a JoinPlan,
    env: Env<'a>,
    storage: &'a dyn Storage,
    /// The leaves in join order.
    order: Vec<usize>,
    steps: Vec<Step>,
    hashed: Vec<Hashed>,
    /// Probe batch column types entering each step (for NULL-padding unmatched build rows).
    probe_types: Vec<Vec<DataType>>,
    source: SourceRows<'a>,
    source_done: bool,
    /// Next step whose unmatched build rows (`RIGHT`/`FULL`) should be flushed after `source` ends.
    flush_step: usize,
    /// Next build row index within `hashed[flush_step]` to inspect during unmatched build flush.
    flush_cursor: usize,
    /// Joined batches not handed out yet (a window plan's).
    buf: VecDeque<ResultBatch>,
    /// The batches being joined, one a step: each step's rows from `start` are still to probe.
    pending: Vec<Pending>,
    /// The joined batch column of each `read` slot.
    out_pos: Vec<usize>,
    window: Option<(&'a [(usize, Order)], usize)>,
    held: Reservation<'a>,
    /// Streaming Grace hash-join pipeline when any step's build side spilled to disk (`ADR-0080`).
    spilled_stream: Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>,
}

impl Iterator for Joined<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(sp) = &mut self.spilled_stream {
            return match sp.next()? {
                Ok(b) => Some(Ok(self.project(b))),
                Err(e) => Some(Err(e)),
            };
        }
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
                if !self.source_done {
                    let next_batch = match &mut self.source {
                        SourceRows::Rows(rows) => rows.next().transpose()?,
                        SourceRows::Batches(it) => it.next(),
                        SourceRows::Prefixed(first, rest) => match first.next() {
                            Some(b) => Some(b),
                            None => rest.next().transpose()?,
                        },
                        SourceRows::Empty => None,
                    };
                    if let Some(batch) = next_batch {
                        self.env.rc.check_cancel()?;
                        self.pending.push(Pending {
                            step: 0,
                            batch,
                            start: 0,
                        });
                        continue;
                    }
                    self.source_done = true;
                }
                loop {
                    if self.flush_step >= self.steps.len() {
                        return Ok(None);
                    }
                    let j = self.flush_step;
                    if !matches!(self.steps[j].kind, JoinKind::Right | JoinKind::Full) {
                        self.flush_step += 1;
                        self.flush_cursor = 0;
                        continue;
                    }
                    self.env.rc.check_cancel()?;
                    let Some(b) = unmatched_build_chunk(
                        &self.hashed[j],
                        &self.probe_types[j],
                        &mut self.flush_cursor,
                    ) else {
                        self.flush_step += 1;
                        self.flush_cursor = 0;
                        continue;
                    };
                    let Some(b) = apply_after(&self.env, &self.steps[j], b)? else {
                        continue;
                    };
                    self.pending.push(Pending {
                        step: j + 1,
                        batch: b,
                        start: 0,
                    });
                    break;
                }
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
            let Some(b) = probe_chunk(
                &self.env,
                step,
                &mut self.hashed[j],
                &top.batch,
                &mut top.start,
            )?
            else {
                continue;
            };
            let Some(b) = apply_after(&self.env, step, b)? else {
                continue;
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
                let JoinKey::Slot(p0) = step.probe_keys[0] else {
                    unreachable!("window_keys requires slot probe key");
                };
                let BuildKey::Slot(b0) = step.build_keys[0] else {
                    unreachable!("window_keys requires slot build key");
                };
                let keys: Vec<&Column> = batches.iter().map(|b| &b.columns()[p0]).collect();
                let build_keys: Vec<JoinKey> = step
                    .build_keys
                    .iter()
                    .map(|k| k.to_join_key(&leaves[j + 1]))
                    .collect();
                let build = build_leaf(
                    env,
                    storage,
                    &leaves[j + 1],
                    &build_keys,
                    Some((b0, &keys)),
                    &mut held,
                )?;
                let mut h = Hashed::new(build, false, step.kind, &mut held)?;
                let mut next = Vec::new();
                for b in &batches {
                    probe(&env, step, &mut h, b, &mut |out| {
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

// ---------------------------------------------------------------------------
// Spilling Grace / partitioned hash join (`ADR-0080`)
// ---------------------------------------------------------------------------

fn apply_after(env: &Env<'_>, step: &Step, b: ResultBatch) -> Result<Option<ResultBatch>> {
    match &step.after {
        Some(f) => match filter_batch(b, f, env)? {
            Some(b) if !b.is_empty() => Ok(Some(b)),
            _ => Ok(None),
        },
        None => Ok(Some(b)),
    }
}

fn null_build_batch(probe: ResultBatch, build_types: &[DataType]) -> ResultBatch {
    let n = probe.len();
    let mut cols = probe.into_columns();
    cols.reserve(build_types.len());
    for &dt in build_types {
        let mut c = Column::with_capacity(dt, n);
        for _ in 0..n {
            c.push_null();
        }
        cols.push(c);
    }
    ResultBatch::new(cols)
}

fn null_probe_batch(probe_types: &[DataType], build: ResultBatch) -> ResultBatch {
    let n = build.len();
    let mut cols = Vec::with_capacity(probe_types.len() + build.columns().len());
    for &dt in probe_types {
        let mut c = Column::with_capacity(dt, n);
        for _ in 0..n {
            c.push_null();
        }
        cols.push(c);
    }
    cols.extend(build.into_columns());
    ResultBatch::new(cols)
}

/// Emits up to [`CHUNK_PAIRS`] unmatched build rows from `h` starting at `*cursor`, paired with
/// NULL probe columns (`RIGHT` and `FULL` joins).
fn unmatched_build_chunk(
    h: &Hashed,
    probe_types: &[DataType],
    cursor: &mut usize,
) -> Option<ResultBatch> {
    let mut bi = Vec::new();
    while *cursor < h.build.len && bi.len() < CHUNK_PAIRS {
        let r = *cursor;
        *cursor += 1;
        if !bit_get(&h.matched, r) {
            bi.push(r);
        }
    }
    if bi.is_empty() {
        return None;
    }
    let n = bi.len();
    let mut cols = Vec::with_capacity(probe_types.len() + h.build.cols.len());
    for &dt in probe_types {
        let mut c = Column::with_capacity(dt, n);
        for _ in 0..n {
            c.push_null();
        }
        cols.push(c);
    }
    for c in &h.build.cols {
        cols.push(c.gather(&bi));
    }
    Some(ResultBatch::new(cols))
}

fn extract_batch_key_non_null(key_cols: &[&Column], row: usize, out: &mut Vec<Value>) -> bool {
    out.clear();
    for col in key_cols {
        let v = col.get(row);
        if v == Value::Null {
            return false;
        }
        out.push(v);
    }
    true
}

fn read_owned_spill_batch(
    reader: &mut rizzdb_txn::OwnedSpillReader,
    types: &[DataType],
    max_rows: usize,
) -> Result<Option<ResultBatch>> {
    let mut cols: Vec<Column> = types
        .iter()
        .map(|t| Column::with_capacity(*t, 16))
        .collect();
    let mut count = 0usize;
    let mut batch_bytes = 0usize;
    while count < max_rows && batch_bytes < crate::spill::OUT_BATCH_BYTES {
        match reader.next_row()? {
            Some(r) => {
                batch_bytes = batch_bytes.saturating_add(crate::spill::row_bytes(&r));
                for (c, v) in cols.iter_mut().zip(&r) {
                    c.push(v);
                }
                count += 1;
            }
            None => break,
        }
    }
    if count == 0 {
        Ok(None)
    } else {
        Ok(Some(ResultBatch::new(cols)))
    }
}

fn read_spill_batch(
    reader: &mut rizzdb_txn::SpillReader,
    types: &[DataType],
    max_rows: usize,
) -> Result<Option<ResultBatch>> {
    let mut cols: Vec<Column> = types
        .iter()
        .map(|t| Column::with_capacity(*t, 16))
        .collect();
    let mut count = 0usize;
    let mut batch_bytes = 0usize;
    while count < max_rows && batch_bytes < crate::spill::OUT_BATCH_BYTES {
        match reader.next_row()? {
            Some(r) => {
                batch_bytes = batch_bytes.saturating_add(crate::spill::row_bytes(&r));
                for (c, v) in cols.iter_mut().zip(&r) {
                    c.push(v);
                }
                count += 1;
            }
            None => break,
        }
    }
    if count == 0 {
        Ok(None)
    } else {
        Ok(Some(ResultBatch::new(cols)))
    }
}

/// One join step in a spilling pipeline: runs in-memory if its build side fits, else runs
/// Grace / recursive hash-partitioned hash join with chunked block-nested-loop fallback for
/// skewed single-key or cross-join partitions (`ADR-0080`).
enum GraceJoinStep<'a> {
    InMemory(Box<InMemoryJoinStep<'a>>),
    Spilled(Box<SpilledJoinState<'a>>),
}

// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct InMemoryJoinStep<'a> {
    env: Env<'a>,
    step: Step,
    probe_types: Vec<DataType>,
    hashed: Hashed,
    _held: Reservation<'a>,
    probe: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    cur_batch: Option<(ResultBatch, usize)>,
    probe_done: bool,
    unmatched_cursor: usize,
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct SpilledJoinState<'a> {
    env: Env<'a>,
    storage: &'a dyn Storage,
    step: Step,
    probe_types: Vec<DataType>,
    build_types: Vec<DataType>,
    build_key_pos: Vec<JoinKey>,
    /// `(build_sf, probe_sf, depth)`:
    /// - `(None, Some(psf), _)`: emit `psf` unmatched (`LEFT`/`FULL`/`ANTI`).
    /// - `(Some(bsf), None, _)`: emit `bsf` unmatched (`RIGHT`/`FULL`).
    /// - `(Some(bsf), Some(psf), depth)`: join both sides.
    pending: Vec<(
        Option<rizzdb_txn::SpillFile>,
        Option<rizzdb_txn::SpillFile>,
        usize,
    )>,
    active: Option<ActiveJoinPart<'a>>,
}

struct HashedJoinPart<'a> {
    hashed: Hashed,
    _held: Reservation<'a>,
    probe: rizzdb_txn::OwnedSpillReader,
    cur_batch: Option<(ResultBatch, usize)>,
    probe_done: bool,
    unmatched_cursor: usize,
}

enum ActiveJoinPart<'a> {
    EmitUnmatched { probe: rizzdb_txn::OwnedSpillReader },
    EmitUnmatchedBuild { build: rizzdb_txn::OwnedSpillReader },
    Hashed(Box<HashedJoinPart<'a>>),
    ChunkedBnl(Box<ChunkedBnlPart<'a>>),
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct ChunkedBnlPart<'a> {
    /// Kept alive until `build_reader` finishes so Drop deletes the file only after reading.
    _build_sf: rizzdb_txn::SpillFile,
    build_reader: rizzdb_txn::SpillReader,
    pending_build_row: Option<Vec<Value>>,
    probe_sf: rizzdb_txn::SpillFile,
    /// Current build chunk hashed in memory (`None` when loading next chunk or in unmatched pass).
    chunk: Option<(Hashed, Reservation<'a>)>,
    /// While `Some(cursor)`, draining unmatched build rows of `chunk` (`RIGHT`/`FULL`).
    chunk_unmatched_cursor: Option<usize>,
    probe_reader: Option<rizzdb_txn::SpillReader>,
    cur_batch: Option<(ResultBatch, usize)>,
    /// 0-based probe row index of row 0 of `cur_batch` in `probe_sf`.
    row_base: usize,
    /// Packed bitset of probe rows that matched at least one build row across chunks (used for
    /// `LEFT`, `FULL`, `SEMI`, and `ANTI`).
    matched: Vec<u8>,
    _matched_held: Reservation<'a>,
    /// True once all build chunks have been probed and we are emitting unmatched
    /// `LEFT`/`FULL`/`ANTI` rows.
    unmatched_pass: bool,
    done: bool,
}

#[inline]
fn bit_get(bits: &[u8], idx: usize) -> bool {
    (bits[idx >> 3] & (1u8 << (idx & 7))) != 0
}

#[inline]
fn bit_set(bits: &mut [u8], idx: usize) {
    bits[idx >> 3] |= 1u8 << (idx & 7);
}

impl<'a> GraceJoinStep<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        env: Env<'a>,
        storage: &'a dyn Storage,
        mut probe_iter: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
        probe_types: Vec<DataType>,
        build_leaf_ref: &'a Leaf,
        build_types: Vec<DataType>,
        build_key_pos: Vec<JoinKey>,
        step: Step,
    ) -> Result<Self> {
        // First try keeping this step's build side in memory (e.g. a small dimension table
        // joined after an earlier large spilled join).
        let mut held = Reservation::new(env.rc);
        if let Some(build) = try_build_leaf(
            env,
            storage,
            build_leaf_ref,
            &build_key_pos,
            None,
            &mut held,
        )? {
            if build.len == 0 && matches!(step.kind, JoinKind::Inner | JoinKind::Semi) {
                let hashed = Hashed::new(build, false, step.kind, &mut held)?;
                return Ok(Self::InMemory(Box::new(InMemoryJoinStep {
                    env,
                    step,
                    probe_types,
                    hashed,
                    _held: held,
                    probe: Box::new(std::iter::empty()),
                    cur_batch: None,
                    probe_done: true,
                    unmatched_cursor: 0,
                })));
            }
            if let Some(hashed) = Hashed::try_new(build, false, step.kind, &mut held)? {
                let enough_headroom = !env.rc.remaining_bytes().is_some_and(|rem| {
                    rem < env
                        .rc
                        .scan_batch_headroom()
                        .max(crate::spill::OUT_BATCH_BYTES)
                        .saturating_add(8192)
                });
                if enough_headroom {
                    return Ok(Self::InMemory(Box::new(InMemoryJoinStep {
                        env,
                        step,
                        probe_types,
                        hashed,
                        _held: held,
                        probe: probe_iter,
                        cur_batch: None,
                        probe_done: false,
                        unmatched_cursor: 0,
                    })));
                }
            }
        }
        drop(held);

        let keep_left = matches!(step.kind, JoinKind::Left | JoinKind::Full | JoinKind::Anti);
        let keep_right = matches!(step.kind, JoinKind::Right | JoinKind::Full);

        // Spill both build and probe sides.
        let mut pending = Vec::new();
        if build_key_pos.is_empty() {
            // Cross join or non-equijoin: single partition directly into chunked BNL.
            let mut bsf = storage
                .create_spill_file()
                .expect("spill support checked by caller");
            for batch in build_leaf_ref.plan().rows(env, storage)? {
                env.rc.check_cancel()?;
                let batch = batch?;
                for i in 0..batch.len() {
                    let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
                    bsf.append_row(&row)?;
                }
            }
            bsf.finish_write()?;

            let mut psf = storage
                .create_spill_file()
                .expect("spill support checked by caller");
            for batch in &mut probe_iter {
                env.rc.check_cancel()?;
                let batch = batch?;
                for i in 0..batch.len() {
                    let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
                    psf.append_row(&row)?;
                }
            }
            psf.finish_write()?;
            if !psf.is_empty() && !bsf.is_empty() {
                pending.push((Some(bsf), Some(psf), crate::spill::MAX_PARTITION_DEPTH));
            } else if !psf.is_empty() {
                if keep_left {
                    pending.push((None, Some(psf), crate::spill::MAX_PARTITION_DEPTH));
                }
            } else if !bsf.is_empty() && keep_right {
                pending.push((Some(bsf), None, crate::spill::MAX_PARTITION_DEPTH));
            }
        } else {
            let pcount = crate::spill::SPILL_PARTITIONS;
            let mut build_parts = crate::spill::create_partition_files(storage, pcount)
                .expect("spill support checked by caller");
            let mut probe_parts = crate::spill::create_partition_files(storage, pcount)
                .expect("spill support checked by caller");
            let mut null_probe = storage
                .create_spill_file()
                .expect("spill support checked by caller")
                .with_buffer_limit(crate::spill::PARTITION_WRITE_BUF);
            let mut null_build = storage
                .create_spill_file()
                .expect("spill support checked by caller")
                .with_buffer_limit(crate::spill::PARTITION_WRITE_BUF);
            let mut key_buf = Vec::with_capacity(build_key_pos.len());

            // 1. Partition build side (NULL-key build rows emit unmatched for RIGHT/FULL only).
            for batch in build_leaf_ref.plan().rows(env, storage)? {
                env.rc.check_cancel()?;
                let batch = batch?;
                let key_cols = eval_join_keys(&build_key_pos, &batch, &env)?;
                let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                for i in 0..batch.len() {
                    let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
                    if !extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                        if keep_right {
                            null_build.append_row(&row)?;
                        }
                        continue;
                    }
                    let p = crate::spill::partition_of(&key_buf, 0, pcount);
                    build_parts[p].append_row(&row)?;
                }
            }
            null_build.finish_write()?;
            for bsf in &mut build_parts {
                bsf.finish_write()?;
            }

            // 2. Partition probe side (NULL-key probe rows emit unmatched for LEFT/FULL/ANTI only).
            for batch in &mut probe_iter {
                env.rc.check_cancel()?;
                let batch = batch?;
                let key_cols = eval_join_keys(&step.probe_keys, &batch, &env)?;
                let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                for i in 0..batch.len() {
                    let row: Vec<Value> = batch.columns().iter().map(|c| c.get(i)).collect();
                    if !extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                        if keep_left {
                            null_probe.append_row(&row)?;
                        }
                        continue;
                    }
                    let p = crate::spill::partition_of(&key_buf, 0, pcount);
                    probe_parts[p].append_row(&row)?;
                }
            }

            null_probe.finish_write()?;
            if !null_probe.is_empty() {
                pending.push((None, Some(null_probe), 1));
            }
            if !null_build.is_empty() {
                pending.push((Some(null_build), None, 1));
            }
            for (bsf, mut psf) in build_parts.into_iter().zip(probe_parts) {
                psf.finish_write()?;
                if psf.is_empty() && bsf.is_empty() {
                    continue;
                }
                if psf.is_empty() {
                    if keep_right {
                        pending.push((Some(bsf), None, 1));
                    }
                    continue;
                }
                if bsf.is_empty() {
                    if keep_left {
                        pending.push((None, Some(psf), 1));
                    }
                    continue;
                }
                pending.push((Some(bsf), Some(psf), 1));
            }
            pending.reverse();
        }

        Ok(Self::Spilled(Box::new(SpilledJoinState {
            env,
            storage,
            step,
            probe_types,
            build_types,
            build_key_pos,
            pending,
            active: None,
        })))
    }
}

impl Iterator for GraceJoinStep<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::InMemory(mem) => {
                let InMemoryJoinStep {
                    env,
                    step,
                    probe_types,
                    hashed,
                    probe,
                    cur_batch,
                    probe_done,
                    unmatched_cursor,
                    ..
                } = mem.as_mut();
                loop {
                    if *probe_done {
                        if !matches!(step.kind, JoinKind::Right | JoinKind::Full) {
                            return None;
                        }
                        if let Err(e) = env.rc.check_cancel() {
                            return Some(Err(e));
                        }
                        let b = unmatched_build_chunk(hashed, probe_types, unmatched_cursor)?;
                        match apply_after(env, step, b) {
                            Ok(Some(kept)) => return Some(Ok(kept)),
                            Ok(None) => continue,
                            Err(e) => return Some(Err(e)),
                        }
                    }
                    if cur_batch.is_none() {
                        match probe.next() {
                            Some(Ok(b)) => *cur_batch = Some((b, 0)),
                            Some(Err(e)) => return Some(Err(e)),
                            None => {
                                *probe_done = true;
                                continue;
                            }
                        }
                    }
                    let (b, start) = cur_batch.as_mut().expect("loaded above");
                    if *start >= b.len() {
                        *cur_batch = None;
                        continue;
                    }
                    match probe_chunk(env, step, hashed, b, start) {
                        Ok(Some(out)) => match apply_after(env, step, out) {
                            Ok(Some(kept)) => return Some(Ok(kept)),
                            Ok(None) => {}
                            Err(e) => return Some(Err(e)),
                        },
                        Ok(None) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
            }
            Self::Spilled(st) => st.next_batch().transpose(),
        }
    }
}

impl<'a> SpilledJoinState<'a> {
    fn try_load_build(
        &self,
        bsf: &rizzdb_txn::SpillFile,
    ) -> Result<Option<(Hashed, Reservation<'a>)>> {
        let mut held = Reservation::new(self.env.rc);
        let mut batches = Vec::new();
        let mut reader = bsf.reader()?;
        while let Some(rb) =
            read_spill_batch(&mut reader, &self.build_types, select::OUT_BATCH_ROWS)?
        {
            self.env.rc.check_cancel()?;
            if !held.try_grow(columns_bytes(rb.columns(), rb.len()))? {
                return Ok(None);
            }
            batches.push(rb);
        }
        let (cols, len) = concat(batches, &self.build_types);
        let Some(build) = Build::try_new(&self.env, cols, len, &self.build_key_pos, &mut held)?
        else {
            return Ok(None);
        };
        let Some(hashed) = Hashed::try_new(build, false, self.step.kind, &mut held)? else {
            return Ok(None);
        };
        Ok(Some((hashed, held)))
    }

    fn open_next_partition(&mut self) -> Result<bool> {
        while let Some((build_opt, probe_opt, depth)) = self.pending.pop() {
            self.env.rc.check_cancel()?;
            let (bsf, psf) = match (build_opt, probe_opt) {
                (None, Some(psf)) => {
                    self.active = Some(ActiveJoinPart::EmitUnmatched {
                        probe: psf.into_reader()?,
                    });
                    return Ok(true);
                }
                (Some(bsf), None) => {
                    self.active = Some(ActiveJoinPart::EmitUnmatchedBuild {
                        build: bsf.into_reader()?,
                    });
                    return Ok(true);
                }
                (None, None) => continue,
                (Some(bsf), Some(psf)) => (bsf, psf),
            };
            if depth < crate::spill::MAX_PARTITION_DEPTH
                && let Some((hashed, held)) = self.try_load_build(&bsf)?
            {
                drop(bsf);
                self.active = Some(ActiveJoinPart::Hashed(Box::new(HashedJoinPart {
                    hashed,
                    _held: held,
                    probe: psf.into_reader()?,
                    cur_batch: None,
                    probe_done: false,
                    unmatched_cursor: 0,
                })));
                return Ok(true);
            }
            if depth < crate::spill::MAX_PARTITION_DEPTH && !self.build_key_pos.is_empty() {
                // Re-partition both sides with the next hash seed.
                let seed = depth as u64;
                let pcount = crate::spill::SPILL_PARTITIONS;
                let mut bparts = crate::spill::create_partition_files(self.storage, pcount)
                    .expect("spill support checked");
                let mut pparts = crate::spill::create_partition_files(self.storage, pcount)
                    .expect("spill support checked");
                let mut key_buf = Vec::with_capacity(self.build_key_pos.len());
                {
                    let mut br = bsf.into_reader()?;
                    while let Some(batch) =
                        read_owned_spill_batch(&mut br, &self.build_types, select::OUT_BATCH_ROWS)?
                    {
                        self.env.rc.check_cancel()?;
                        let key_cols = eval_join_keys(&self.build_key_pos, &batch, &self.env)?;
                        let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                        for i in 0..batch.len() {
                            if extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                                let row: Vec<Value> =
                                    batch.columns().iter().map(|c| c.get(i)).collect();
                                let p = crate::spill::partition_of(&key_buf, seed, pcount);
                                bparts[p].append_row(&row)?;
                            }
                        }
                    }
                }
                for bsub in &mut bparts {
                    bsub.finish_write()?;
                }
                {
                    let mut pr = psf.into_reader()?;
                    while let Some(batch) =
                        read_owned_spill_batch(&mut pr, &self.probe_types, select::OUT_BATCH_ROWS)?
                    {
                        self.env.rc.check_cancel()?;
                        let key_cols = eval_join_keys(&self.step.probe_keys, &batch, &self.env)?;
                        let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
                        for i in 0..batch.len() {
                            if extract_batch_key_non_null(&key_refs, i, &mut key_buf) {
                                let row: Vec<Value> =
                                    batch.columns().iter().map(|c| c.get(i)).collect();
                                let p = crate::spill::partition_of(&key_buf, seed, pcount);
                                pparts[p].append_row(&row)?;
                            }
                        }
                    }
                }
                let keep_left = matches!(
                    self.step.kind,
                    JoinKind::Left | JoinKind::Full | JoinKind::Anti
                );
                let keep_right = matches!(self.step.kind, JoinKind::Right | JoinKind::Full);
                let mut sub = Vec::new();
                let mut non_empty_builds = 0usize;
                for (bsub, mut psub) in bparts.into_iter().zip(pparts) {
                    psub.finish_write()?;
                    if !bsub.is_empty() {
                        non_empty_builds += 1;
                    }
                    if psub.is_empty() && bsub.is_empty() {
                        continue;
                    }
                    if psub.is_empty() {
                        if keep_right {
                            sub.push((Some(bsub), None, depth + 1));
                        }
                        continue;
                    }
                    if bsub.is_empty() {
                        if keep_left {
                            sub.push((None, Some(psub), depth + 1));
                        }
                        continue;
                    }
                    sub.push((Some(bsub), Some(psub), depth + 1));
                }
                if non_empty_builds == 1 {
                    for entry in &mut sub {
                        if entry.0.is_some() && entry.1.is_some() {
                            entry.2 = crate::spill::MAX_PARTITION_DEPTH;
                        }
                    }
                }
                sub.reverse();
                self.pending.extend(sub);
                continue;
            }
            // Skewed single-key or cross-join partition: run chunked block-nested-loop join.
            let build_reader = bsf.reader()?;
            let mut matched_held = Reservation::new(self.env.rc);
            let matched = if matches!(
                self.step.kind,
                JoinKind::Left | JoinKind::Full | JoinKind::Semi | JoinKind::Anti
            ) {
                let n_probe = usize::try_from(psf.row_count()).unwrap_or(usize::MAX);
                let byte_len = n_probe.div_ceil(8);
                matched_held.grow(byte_len)?;
                vec![0u8; byte_len]
            } else {
                Vec::new()
            };
            self.active = Some(ActiveJoinPart::ChunkedBnl(Box::new(ChunkedBnlPart {
                _build_sf: bsf,
                build_reader,
                pending_build_row: None,
                probe_sf: psf,
                chunk: None,
                chunk_unmatched_cursor: None,
                probe_reader: None,
                cur_batch: None,
                row_base: 0,
                matched,
                _matched_held: matched_held,
                unmatched_pass: false,
                done: false,
            })));
            return Ok(true);
        }
        Ok(false)
    }

    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        loop {
            self.env.rc.check_cancel()?;
            if self.active.is_none() && !self.open_next_partition()? {
                return Ok(None);
            }
            let finished = match self.active.as_mut().expect("opened above") {
                ActiveJoinPart::EmitUnmatched { probe } => {
                    match read_owned_spill_batch(probe, &self.probe_types, select::OUT_BATCH_ROWS)?
                    {
                        Some(pb) => {
                            let joined = null_build_batch(pb, &self.build_types);
                            if let Some(kept) = apply_after(&self.env, &self.step, joined)? {
                                return Ok(Some(kept));
                            }
                            false
                        }
                        None => true,
                    }
                }
                ActiveJoinPart::EmitUnmatchedBuild { build } => {
                    match read_owned_spill_batch(build, &self.build_types, select::OUT_BATCH_ROWS)?
                    {
                        Some(bb) => {
                            let joined = null_probe_batch(&self.probe_types, bb);
                            if let Some(kept) = apply_after(&self.env, &self.step, joined)? {
                                return Ok(Some(kept));
                            }
                            false
                        }
                        None => true,
                    }
                }
                ActiveJoinPart::Hashed(part) => {
                    let HashedJoinPart {
                        hashed,
                        probe,
                        cur_batch,
                        probe_done,
                        unmatched_cursor,
                        ..
                    } = part.as_mut();
                    if *probe_done {
                        if !matches!(self.step.kind, JoinKind::Right | JoinKind::Full) {
                            true
                        } else if let Some(out) =
                            unmatched_build_chunk(hashed, &self.probe_types, unmatched_cursor)
                        {
                            if let Some(kept) = apply_after(&self.env, &self.step, out)? {
                                return Ok(Some(kept));
                            }
                            false
                        } else {
                            true
                        }
                    } else {
                        if cur_batch.is_none() {
                            match read_owned_spill_batch(
                                probe,
                                &self.probe_types,
                                select::OUT_BATCH_ROWS,
                            )? {
                                Some(pb) => *cur_batch = Some((pb, 0)),
                                None => {
                                    *probe_done = true;
                                    continue;
                                }
                            }
                        }
                        let (pb, start) = cur_batch.as_mut().expect("loaded above");
                        if *start >= pb.len() {
                            *cur_batch = None;
                            false
                        } else if let Some(out) =
                            probe_chunk(&self.env, &self.step, hashed, pb, start)?
                        {
                            if let Some(kept) = apply_after(&self.env, &self.step, out)? {
                                return Ok(Some(kept));
                            }
                            false
                        } else {
                            false
                        }
                    }
                }
                ActiveJoinPart::ChunkedBnl(bnl) => {
                    match next_bnl_batch(
                        &self.env,
                        &self.step,
                        &self.probe_types,
                        &self.build_types,
                        &self.build_key_pos,
                        bnl,
                    )? {
                        Some(b) => return Ok(Some(b)),
                        None => bnl.done,
                    }
                }
            };
            if finished {
                self.active = None;
            }
        }
    }
}

/// Reads the next memory-bounded build chunk from `bnl.build_reader` into a `Build`, reserving
/// at most half of remaining budget (or at least 1 row) so `KeyTable` and probe buffers fit.
fn load_next_bnl_chunk<'a>(
    env: &Env<'a>,
    kind: JoinKind,
    build_types: &[DataType],
    build_key_pos: &[JoinKey],
    bnl: &mut ChunkedBnlPart<'a>,
) -> Result<bool> {
    bnl.chunk = None;
    bnl.chunk_unmatched_cursor = None;
    let mut held = Reservation::new(env.rc);
    let mut rows = Vec::new();
    let target_cap = env
        .rc
        .remaining_bytes()
        .map_or(4 * 1024 * 1024, |rem| (rem / 2).max(1));
    let mut chunk_bytes = 0usize;
    loop {
        let next = match bnl.pending_build_row.take() {
            Some(r) => Some(r),
            None => bnl.build_reader.next_row()?,
        };
        let Some(row) = next else {
            break;
        };
        env.rc.check_cancel()?;
        // Reserve conservatively (2× row estimate) to leave headroom for `KeyTable` slots.
        let est = crate::spill::row_bytes(&row).saturating_mul(2);
        if !rows.is_empty()
            && (chunk_bytes.saturating_add(est) > target_cap || !held.try_grow(est)?)
        {
            bnl.pending_build_row = Some(row);
            break;
        }
        if rows.is_empty() {
            held.grow(crate::spill::row_bytes(&row))?;
        }
        chunk_bytes = chunk_bytes.saturating_add(est);
        rows.push(row);
        if chunk_bytes >= target_cap {
            break;
        }
    }
    if rows.is_empty() {
        return Ok(false);
    }
    let batch = crate::spill::rows_to_batch(&rows, build_types);
    let len = batch.len();
    let cols = batch.into_columns();
    // Reconcile held reservation to exact column bytes + KeyTable bytes + matched bitset.
    held.clear();
    let col_bytes = columns_bytes(&cols, len);
    held.grow(col_bytes)?;
    let build = Build::new(env, cols, len, build_key_pos, &mut held)?;
    let hashed = Hashed::new(build, false, kind, &mut held)?;
    bnl.chunk = Some((hashed, held));
    bnl.probe_reader = Some(bnl.probe_sf.reader()?);
    bnl.cur_batch = None;
    bnl.row_base = 0;
    Ok(true)
}

fn next_bnl_batch<'a>(
    env: &Env<'a>,
    step: &Step,
    probe_types: &[DataType],
    build_types: &[DataType],
    build_key_pos: &[JoinKey],
    bnl: &mut ChunkedBnlPart<'a>,
) -> Result<Option<ResultBatch>> {
    loop {
        env.rc.check_cancel()?;
        if bnl.done {
            return Ok(None);
        }
        if let Some(cursor) = &mut bnl.chunk_unmatched_cursor {
            let (hashed, _) = bnl.chunk.as_ref().expect("chunk live while flushing");
            if let Some(out) = unmatched_build_chunk(hashed, probe_types, cursor) {
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
                continue;
            }
            bnl.chunk = None;
            bnl.chunk_unmatched_cursor = None;
            bnl.probe_reader = None;
            continue;
        }
        if bnl.unmatched_pass {
            let Some(pr) = bnl.probe_reader.as_mut() else {
                bnl.done = true;
                return Ok(None);
            };
            let Some(pb) = read_spill_batch(pr, probe_types, select::OUT_BATCH_ROWS)? else {
                bnl.done = true;
                return Ok(None);
            };
            let base = bnl.row_base;
            bnl.row_base += pb.len();
            let mut keep_pi = Vec::new();
            for i in 0..pb.len() {
                if !bit_get(&bnl.matched, base + i) {
                    keep_pi.push(i);
                }
            }
            if keep_pi.is_empty() {
                continue;
            }
            let unmatched_probe =
                ResultBatch::new(pb.columns().iter().map(|c| c.gather(&keep_pi)).collect());
            let out = null_build_batch(unmatched_probe, build_types);
            if let Some(kept) = apply_after(env, step, out)? {
                return Ok(Some(kept));
            }
            continue;
        }

        if bnl.chunk.is_none()
            && !load_next_bnl_chunk(env, step.kind, build_types, build_key_pos, bnl)?
        {
            if matches!(step.kind, JoinKind::Left | JoinKind::Full | JoinKind::Anti) {
                bnl.unmatched_pass = true;
                bnl.probe_reader = Some(bnl.probe_sf.reader()?);
                bnl.row_base = 0;
                continue;
            }
            bnl.done = true;
            return Ok(None);
        }

        if bnl.cur_batch.is_none() {
            let pr = bnl.probe_reader.as_mut().expect("opened with chunk");
            match read_spill_batch(pr, probe_types, select::OUT_BATCH_ROWS)? {
                Some(pb) => {
                    bnl.cur_batch = Some((pb, 0));
                }
                None => {
                    // Finished probing this build chunk: flush unmatched build rows if needed,
                    // then advance to next build chunk.
                    if matches!(step.kind, JoinKind::Right | JoinKind::Full) {
                        bnl.chunk_unmatched_cursor = Some(0);
                    } else {
                        bnl.chunk = None;
                        bnl.probe_reader = None;
                    }
                    continue;
                }
            }
        }

        let (hashed, _) = bnl.chunk.as_mut().expect("loaded above");
        let (pb, start) = bnl.cur_batch.as_mut().expect("loaded above");
        if *start >= pb.len() {
            bnl.row_base += pb.len();
            bnl.cur_batch = None;
            continue;
        }

        if step.kind == JoinKind::Inner {
            if let Some(out) = probe_chunk(env, step, hashed, pb, start)?
                && let Some(kept) = apply_after(env, step, out)?
            {
                return Ok(Some(kept));
            }
            continue;
        }

        // `LEFT`, `RIGHT`, `FULL`, `SEMI`, `ANTI` across multiple build chunks: find matching
        // pairs for this sub-range of `pb`, filter by `step.residual`, update probe/build
        // `matched` bitsets, and emit matched pairs (`LEFT`/`RIGHT`/`FULL`) or first-time
        // matching probe rows (`SEMI`).
        let key_cols = eval_join_keys(&step.probe_keys, pb, env)?;
        let keys: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
        let mut prober = Prober::new(&hashed.build.table, keys);
        let mut pi: Vec<usize> = Vec::new();
        let mut bi: Vec<usize> = Vec::new();
        let begin = *start;
        let mut i = begin;
        loop {
            for &r in prober.rows(i) {
                pi.push(i);
                bi.push(r);
            }
            if pi.len() < CHUNK_PAIRS && i + 1 < pb.len() {
                i += 1;
                continue;
            }
            break;
        }
        *start = i + 1;
        keep_residual(env, step, hashed, pb, &mut pi, &mut bi)?;
        if pi.is_empty() {
            continue;
        }
        match step.kind {
            JoinKind::Left => {
                for &p_idx in &pi {
                    bit_set(&mut bnl.matched, bnl.row_base + p_idx);
                }
                let out = ResultBatch::new(pair_columns(hashed, pb, &pi, &bi));
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
            }
            JoinKind::Right => {
                for &b_idx in &bi {
                    bit_set(&mut hashed.matched, b_idx);
                }
                let out = ResultBatch::new(pair_columns(hashed, pb, &pi, &bi));
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
            }
            JoinKind::Full => {
                for &p_idx in &pi {
                    bit_set(&mut bnl.matched, bnl.row_base + p_idx);
                }
                for &b_idx in &bi {
                    bit_set(&mut hashed.matched, b_idx);
                }
                let out = ResultBatch::new(pair_columns(hashed, pb, &pi, &bi));
                if let Some(kept) = apply_after(env, step, out)? {
                    return Ok(Some(kept));
                }
            }
            JoinKind::Semi => {
                let mut emit_pi = Vec::new();
                for &p_idx in &pi {
                    let g_idx = bnl.row_base + p_idx;
                    if !bit_get(&bnl.matched, g_idx) {
                        bit_set(&mut bnl.matched, g_idx);
                        emit_pi.push(p_idx);
                    }
                }
                if !emit_pi.is_empty() {
                    let none_bi = vec![NONE; emit_pi.len()];
                    let out = ResultBatch::new(pair_columns(hashed, pb, &emit_pi, &none_bi));
                    if let Some(kept) = apply_after(env, step, out)? {
                        return Ok(Some(kept));
                    }
                }
            }
            JoinKind::Anti => {
                for &p_idx in &pi {
                    bit_set(&mut bnl.matched, bnl.row_base + p_idx);
                }
            }
            JoinKind::Inner => unreachable!("handled above"),
        }
    }
}
