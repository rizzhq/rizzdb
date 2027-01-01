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

use std::collections::VecDeque;

use rizzdb_core::ast::{CmpOp, Order};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::query_memory::columns_bytes;
use rizzdb_core::{
    Column, ColumnId, ColumnVec, DataType, Error, FoldSet, IndexKind, Result, ResultBatch,
    SqlSetKey, TableDef, TableId, Value,
};
use rizzdb_sql::{
    BindScope, BoundFrom, BoundOrderItem, BoundOrderTarget, BoundProjection, BoundSelect,
    ColumnBinding, JoinKind, ScopeId, SlotId, TypeCoercer, TypedExpr,
};

use crate::expr::Env;
use crate::select::{self, SelectPlan, walk};
use crate::storage::Storage;
use crate::vector::{CompiledExpr, compile_typed_expr, eval_column, filter_batch};

mod plan;
mod spill;

pub(crate) use plan::*;
pub(crate) use spill::*;

/// A side of at most this many rows passes its keys to the other side's read.
pub(super) const KEY_LOOKUP_MAX_KEYS: usize = 1024;

/// The rows a table without an estimate is assumed to hold.
pub(super) const ASSUMED_ROWS: f64 = (1u64 << 20) as f64;

/// The share of a table's rows each conjunct on it alone is assumed to keep.
pub(super) const CONJUNCT_SELECTIVITY: f64 = 0.1;

/// Probe pairs a joined batch holds at most (one probe row's matches may pass it).
pub(super) const CHUNK_PAIRS: usize = 4096;

/// No build row: a `LEFT JOIN`'s `NULL` side.
pub(super) const NONE: usize = usize::MAX;

pub(super) fn column(slot: usize, data_type: DataType) -> TypedExpr {
    TypedExpr::Column(ColumnBinding {
        scope: ScopeId(0),
        slot: SlotId(slot),
        depth: 0,
        data_type,
    })
}

pub(super) fn conjuncts(e: TypedExpr, out: &mut Vec<TypedExpr>) {
    let mut stack = vec![e];
    while let Some(mut cur) = stack.pop() {
        if let TypedExpr::And(a, b) = &mut cur {
            let right = std::mem::replace(
                b.as_mut(),
                TypedExpr::Literal(Value::Null, rizzdb_sql::ExprType::Null),
            );
            let left = std::mem::replace(
                a.as_mut(),
                TypedExpr::Literal(Value::Null, rizzdb_sql::ExprType::Null),
            );
            stack.push(right);
            stack.push(left);
        } else {
            out.push(cur);
        }
    }
}

/// The depth-0 slots `e` reads, added to `out`.
pub(super) fn slots(e: &TypedExpr, out: &mut Vec<usize>) {
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
        {
            out.push(b.slot.0);
        }
    });
}

/// `e` with every depth-0 slot `s` read as `f(s)`.
pub(super) fn map_slots(e: &TypedExpr, f: &dyn Fn(usize) -> usize) -> TypedExpr {
    let mut e = e.clone();
    map_in_place(&mut e, f);
    e
}

pub(super) fn map_in_place(e: &mut TypedExpr, f: &dyn Fn(usize) -> usize) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        b.slot = SlotId(f(b.slot.0));
    }
    e.for_each_child_mut(|c| map_in_place(c, f));
}

/// One side of an equi-join key, over a batch's carried columns.
#[derive(Clone)]
pub(super) enum JoinKey {
    Slot(usize),
    Expr(CompiledExpr),
}

/// Build-side equi-join key before mapping bare column slots through `Leaf::carried_pos`.
#[derive(Clone)]
pub(super) enum BuildKey {
    /// Raw leaf slot (used for primary-key / index lookup checks).
    Slot(usize),
    /// Compiled expression already mapped to the build leaf's carried column positions.
    Expr(CompiledExpr),
}

impl BuildKey {
    pub(super) fn to_join_key(&self, leaf: &Leaf) -> JoinKey {
        match self {
            Self::Slot(s) => JoinKey::Slot(leaf.carried_pos(*s)),
            Self::Expr(e) => JoinKey::Expr(e.clone()),
        }
    }
}

pub(super) enum KeyCol<'a> {
    Borrow(&'a Column),
    Owned(Column),
}

impl KeyCol<'_> {
    pub(super) fn as_ref(&self) -> &Column {
        match self {
            Self::Borrow(c) => c,
            Self::Owned(c) => c,
        }
    }
}

pub(super) fn eval_join_keys<'a>(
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

pub(super) fn equi_key_types_compat(lhs: &TypedExpr, rhs: &TypedExpr) -> bool {
    let (Some(lt), Some(rt)) = (lhs.data_type(), rhs.data_type()) else {
        return false;
    };
    (lt == rt || (lt.is_integer() && rt.is_integer()))
        && select::covered(lhs)
        && select::covered(rhs)
}

/// If `e` is an equality `lhs = rhs` whose sides each reference a single distinct leaf, returns
/// those two leaf indices for join-order edge discovery.
pub(super) fn expr_eq_leaves(e: &TypedExpr, owner: &[(usize, usize)]) -> Option<(usize, usize)> {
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
pub(super) fn equi_join_pair<'a>(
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
    if !equi_key_types_compat(lhs, rhs)
        || lhs.is_volatile()
        || rhs.is_volatile()
        || crate::subquery::has_init_plan(lhs)
        || crate::subquery::has_init_plan(rhs)
    {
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
pub(super) struct Leaf {
    pub(super) from: BoundFrom,
    /// The table, when the input is one.
    pub(super) table: Option<(TableId, std::sync::Arc<TableDef>)>,
    /// The table column of each slot (its live columns), when the input is a table.
    pub(super) cols: Vec<ColumnId>,
    pub(super) names: Vec<String>,
    pub(super) types: Vec<DataType>,
    /// Conjuncts over the table's slots that run in its plan.
    pub(super) pushed: Vec<TypedExpr>,
    /// The slots carried out of the plan, ascending.
    pub(super) carried: Vec<usize>,
    /// The table's rows through `pushed`, carrying `carried`.
    pub(super) plan: Option<SelectPlan>,
    /// The same in the order of the window's keys, when the window applies.
    pub(super) ordered: Option<SelectPlan>,
}

impl Leaf {
    /// The input `from` and its qualifier, or `None` when it is not a table or derived table.
    pub(super) fn new(from: &BoundFrom) -> Option<(Self, String)> {
        let (table, cols, names, types, qualifier) = match from {
            BoundFrom::Table {
                table_id,
                def,
                qualifier,
                emit_row_id,
            } => {
                let mut cols = Vec::new();
                let mut names = Vec::new();
                let mut types = Vec::new();
                for (c, d) in def.live_columns() {
                    cols.push(c);
                    names.push(d.name.clone());
                    types.push(d.data_type);
                }
                if *emit_row_id {
                    names.push(String::new());
                    types.push(DataType::Int64);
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

    pub(super) fn width(&self) -> usize {
        self.types.len()
    }

    pub(super) fn schema(&self) -> Vec<(String, DataType)> {
        self.names
            .iter()
            .cloned()
            .zip(self.types.iter().copied())
            .collect()
    }

    /// Whether `slot` is the input table's one-column primary key.
    pub(super) fn primary_key(&self, slot: usize) -> bool {
        slot < self.cols.len()
            && self
                .table
                .as_ref()
                .is_some_and(|(_, def)| def.primary_key == [self.cols[slot]])
    }

    /// The single-table plan of the carried slots through the pushed conjuncts, in `order`
    /// (slots); `s` lends the statement's other fields.
    pub(super) fn plan_of(&self, s: &BoundSelect, order: &[(usize, Order)]) -> Option<SelectPlan> {
        let mut q = s.clone();
        q.from = Some(self.from.clone());
        q.joins.clear();
        q.rebuild_input_scope_from_relations();
        q.filter = rizzdb_sql::combine_typed_conjuncts(self.pushed.clone());
        q.group_by.clear();
        q.having = None;
        q.distinct = false;
        q.distinct_on.clear();
        q.wildcard = false;
        q.unions.clear();
        q.ctes.clear();
        q.outer_refs.clear();
        (
            q.limit,
            q.offset,
            q.limit_expr,
            q.offset_expr,
            q.fetch_with_ties,
        ) = (None, None, None, None, false);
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
    pub(super) fn keyed(&self, storage: &dyn Storage, slot: usize) -> bool {
        if slot >= self.cols.len() {
            return false;
        }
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
                IndexKind::Ordered { .. } => ix
                    .plain_full_ordered_columns()
                    .is_some_and(|cols| cols.first() == Some(&col)),
                IndexKind::Bitmap { columns } => {
                    matches!(columns.as_slice(), [c] if c.column == col && c.bands.is_none())
                }
                _ => false,
            })
    }

    pub(super) fn carried_pos(&self, slot: usize) -> usize {
        self.carried
            .binary_search(&slot)
            .expect("a read slot is carried")
    }

    pub(super) fn carried_types(&self) -> Vec<DataType> {
        self.carried.iter().map(|&s| self.types[s]).collect()
    }

    /// The estimated rows of the table and of its plan (`docs/internals/query-execution.md`: uses native `JSONB`
    /// path-level selectivity when available, falling back to `CONJUNCT_SELECTIVITY` per
    /// unestimated conjunct).
    pub(super) fn rows(&self, storage: &dyn Storage) -> (Option<u64>, f64) {
        let rows = self
            .table
            .as_ref()
            .and_then(|(t, _)| storage.table_rows_estimate(*t));
        let all = rows.map_or(ASSUMED_ROWS, |r| r as f64);
        let mut sel = 1.0_f64;
        let mut fallback = 0usize;
        for c in &self.pushed {
            if let Some((t, _)) = &self.table
                && let Some(s) = crate::jsonb_selectivity::estimate_conjunct_selectivity(
                    c,
                    *t,
                    &|slot| self.cols.get(slot).copied(),
                    storage,
                )
            {
                sel *= s.clamp(0.0, 1.0);
            } else {
                fallback += 1;
            }
        }
        let kept = all * sel * CONJUNCT_SELECTIVITY.powi(fallback.min(4) as i32);
        (rows, kept.max(1.0))
    }

    pub(super) fn plan(&self) -> &SelectPlan {
        self.plan.as_ref().expect("a leaf is planned")
    }

    /// Every row of the leaf's plan (`keys`: read by the values of `slot`), held against
    /// `held`.
    pub(super) fn collect(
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
    pub(super) fn try_collect(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        keys: Option<(usize, Vec<Value>)>,
        held: &mut Reservation<'_>,
    ) -> Result<Option<Vec<ResultBatch>>> {
        let rows = match keys {
            Some((slot, values)) => self.plan().rows_keyed(env.clone(), storage, slot, values)?,
            None => self.plan().rows(env.clone(), storage)?,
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
pub(super) fn collect_upto<'a>(
    leaf: &'a Leaf,
    env: Env<'a>,
    storage: &'a dyn Storage,
    cap: usize,
    held: &mut Reservation<'_>,
    soft: bool,
) -> Result<Option<(Vec<ResultBatch>, Option<select::Rows<'a>>)>> {
    let mut rows = leaf.plan().rows(env.clone(), storage)?;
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
pub(super) fn key_values(cols: &[&Column], seed: (u64, u64)) -> Vec<Value> {
    let mut seen = FoldSet::with_seed(seed);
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
pub(super) fn concat(batches: Vec<ResultBatch>, types: &[DataType]) -> (Vec<Column>, usize) {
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
pub(super) fn i64_at(col: &Column, i: usize) -> Option<i64> {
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
pub(super) struct Groups<K> {
    pub(super) map: rizzdb_core::TrackedHashMap<K, u32>,
    pub(super) start: rizzdb_core::TrackedVec<usize>,
    pub(super) rows: rizzdb_core::TrackedVec<usize>,
    /// Bytes reserved in the owning `Build`'s `Reservation` for per-key heap storage beyond
    /// `map`'s allocator-tracked buckets.
    pub(super) map_bytes: usize,
}

impl<K: std::hash::Hash + Eq> Groups<K> {
    /// Groups the rows `0..len` by `key` (`None`: the row has no key), tracking table buckets via
    /// [`rizzdb_core::TrackedHashMap`] and reserving per-key heap bytes against `held` *before*
    /// storing them.
    pub(super) fn new(
        env: &Env<'_>,
        len: usize,
        held: &mut Reservation<'_>,
        mut extra_key_bytes: impl FnMut(&K) -> usize,
        mut key: impl FnMut(usize) -> Option<K>,
    ) -> Result<Self> {
        let res = env.rc.tracked_resources();
        let mut group = rizzdb_core::TrackedVec::new_query(res.clone());
        group.try_resize(len, u32::MAX)?;
        let mut counts: rizzdb_core::TrackedVec<usize> =
            rizzdb_core::TrackedVec::new_query(res.clone());
        let mut map: rizzdb_core::TrackedHashMap<K, u32> =
            rizzdb_core::TrackedHashMap::new_query(res.clone());
        let mut heap_bytes = 0usize;
        for (i, g) in group.iter_mut().enumerate() {
            if i & 0xfff == 0 {
                env.rc.check_cancel()?;
            }
            if let Some(k) = key(i) {
                if let Some(&existing) = map.get(&k) {
                    counts[existing as usize] += 1;
                    *g = existing;
                    continue;
                }
                let next = u32::try_from(counts.len()).expect("fewer groups than rows");
                let extra = extra_key_bytes(&k);
                if extra > 0 {
                    held.grow(extra)?;
                    heap_bytes = heap_bytes.saturating_add(extra);
                }
                map.try_insert(k, next)?;
                counts.try_push(1)?;
                *g = next;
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
        Ok(Self {
            map,
            start,
            rows,
            map_bytes: heap_bytes,
        })
    }

    pub(super) fn get<Q>(&self, k: &Q) -> &[usize]
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        match self.map.get(k) {
            Some(&g) => &self.rows[self.start[g as usize]..self.start[g as usize + 1]],
            None => &[],
        }
    }
}

/// The build rows by key (`NULL` keys are left out).
pub(super) enum KeyTable {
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
    pub(super) fn new(
        env: &Env<'_>,
        keys: &[&Column],
        len: usize,
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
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
            let groups = Groups::new(env, len, held, |_| 0, |i| i64_at(key, i))?;
            if let Some(dense) = Self::dense(&groups, res)? {
                held.shrink(groups.map_bytes);
                return Ok(dense);
            }
            return Ok(Self::I64(groups));
        }
        Ok(Self::Values(Groups::new(
            env,
            len,
            held,
            |k: &Vec<SqlSetKey>| {
                k.capacity()
                    .saturating_mul(std::mem::size_of::<SqlSetKey>())
                    .saturating_add(
                        k.iter()
                            .map(|v| rizzdb_core::query_memory::value_bytes(&v.0))
                            .sum::<usize>(),
                    )
            },
            |i| {
                let mut key = Vec::with_capacity(keys.len());
                for col in keys {
                    let v = col.get(i);
                    if v == Value::Null {
                        return None;
                    }
                    key.push(SqlSetKey(v));
                }
                Some(key)
            },
        )?))
    }

    pub(super) fn dense(
        groups: &Groups<i64>,
        res: rizzdb_core::ctx::SharedResources,
    ) -> Result<Option<Self>> {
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

    /// The build rows of `i64` key `k`.
    pub(super) fn get_i64<'a>(&'a self, k: i64, one: &'a mut [usize; 1]) -> &'a [usize] {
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
    pub(super) fn get<'a>(
        &'a self,
        keys: &[&Column],
        i: usize,
        one: &'a mut [usize; 1],
    ) -> &'a [usize] {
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
pub(super) struct Prober<'a> {
    pub(super) table: &'a KeyTable,
    pub(super) keys: Vec<&'a Column>,
    /// The probe key's values when it is one `Int64` column of an `i64` table.
    pub(super) ints: Option<(&'a [i64], &'a [bool])>,
    pub(super) one: [usize; 1],
}

impl<'a> Prober<'a> {
    pub(super) fn new(table: &'a KeyTable, keys: Vec<&'a Column>) -> Self {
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

    pub(super) fn rows(&mut self, i: usize) -> &[usize] {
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
pub(super) struct Build {
    pub(super) cols: Vec<Column>,
    pub(super) len: usize,
    pub(super) table: KeyTable,
}

type TableOrCols = std::result::Result<(Vec<Column>, KeyTable), Vec<Column>>;

impl Build {
    pub(super) fn build_table(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
    ) -> Result<(Vec<Column>, KeyTable)> {
        match Self::try_build_table_or_cols(env, cols, len, keys, held, false)? {
            std::result::Result::Ok(v) => Ok(v),
            std::result::Result::Err(_) => unreachable!("soft=false propagates OOM"),
        }
    }

    fn try_build_table_or_cols(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
        soft: bool,
    ) -> Result<TableOrCols> {
        if keys.iter().all(|k| matches!(k, JoinKey::Slot(_))) {
            let key_cols: Vec<&Column> = keys
                .iter()
                .map(|k| match k {
                    JoinKey::Slot(p) => &cols[*p],
                    JoinKey::Expr(_) => unreachable!(),
                })
                .collect();
            return match KeyTable::new(env, &key_cols, len, held) {
                Ok(table) => Ok(std::result::Result::Ok((cols, table))),
                Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) if soft => {
                    Ok(std::result::Result::Err(cols))
                }
                Err(err) => Err(err),
            };
        }
        let rb = ResultBatch::new(cols);
        let key_cols = match eval_join_keys(keys, &rb, env) {
            Ok(kc) => kc,
            Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) if soft => {
                return Ok(std::result::Result::Err(rb.into_columns()));
            }
            Err(err) => return Err(err),
        };
        let key_refs: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
        let table = match KeyTable::new(env, &key_refs, len, held) {
            Ok(t) => t,
            Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) if soft => {
                drop(key_cols);
                return Ok(std::result::Result::Err(rb.into_columns()));
            }
            Err(err) => return Err(err),
        };
        drop(key_cols);
        Ok(std::result::Result::Ok((rb.into_columns(), table)))
    }

    pub(super) fn new(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let _t = profile::timer(Phase::JoinBuild);
        profile::count(Counter::JoinBuildRows, len as u64);
        let (cols, table) = Self::build_table(env, cols, len, keys, held)?;
        Ok(Self { cols, len, table })
    }

    pub(super) fn try_new(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
    ) -> Result<Option<Self>> {
        Ok(Self::try_new_or_cols(env, cols, len, keys, held)?.ok())
    }

    /// Like [`Self::try_new`], returning the original `cols` on `MemoryBudgetExceeded` so a
    /// single-pass hybrid join can spill the already-materialized build side without re-scanning.
    pub(super) fn try_new_or_cols(
        env: &Env<'_>,
        cols: Vec<Column>,
        len: usize,
        keys: &[JoinKey],
        held: &mut Reservation<'_>,
    ) -> Result<std::result::Result<Self, Vec<Column>>> {
        let _t = profile::timer(Phase::JoinBuild);
        profile::count(Counter::JoinBuildRows, len as u64);
        let _spec = rizzdb_core::ctx::SpeculativeGuard::new(env.rc);
        let before = held.bytes();
        match Self::try_build_table_or_cols(env, cols, len, keys, held, true)? {
            std::result::Result::Ok((cols, table)) => {
                Ok(std::result::Result::Ok(Self { cols, len, table }))
            }
            std::result::Result::Err(cols) => {
                held.shrink(held.bytes().saturating_sub(before));
                Ok(std::result::Result::Err(cols))
            }
        }
    }
}

/// One join of the chain, as it runs.
pub(super) struct Step {
    pub(super) kind: JoinKind,
    /// The key columns or expressions of a probe batch.
    pub(super) probe_keys: Vec<JoinKey>,
    /// The key slots or expressions of the joined table.
    pub(super) build_keys: Vec<BuildKey>,
    /// The rest of `ON`, over the joined batch.
    pub(super) residual: Option<CompiledExpr>,
    /// `WHERE` conjuncts that run after this join, over the joined batch.
    pub(super) after: Option<CompiledExpr>,
}

/// A step's hashed side.
pub(super) struct Hashed {
    pub(super) build: Build,
    /// The build side is the first table and the probe side the second (an inner join whose
    /// second table streams).
    pub(super) swapped: bool,
    /// Packed bitset of build rows matched by at least one probe row (`Right` and `Full` joins
    /// only; empty for other join kinds).
    pub(super) matched: Vec<u8>,
}

impl Hashed {
    pub(super) fn new(
        build: Build,
        swapped: bool,
        kind: JoinKind,
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let matched = if matches!(kind, JoinKind::Right | JoinKind::Full) {
            let bytes = build.len.div_ceil(8);
            held.grow(bytes)?;
            // alloc-bounded: pre-reserved via held.grow(bytes)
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

    pub(super) fn try_new(
        build: Build,
        swapped: bool,
        kind: JoinKind,
        held: &mut Reservation<'_>,
    ) -> Result<Option<Self>> {
        Ok(Self::try_new_or_build(build, swapped, kind, held)?.ok())
    }

    /// Like [`Self::try_new`], returning `Err(build)` on budget refusal so the caller can flush
    /// `build.cols` to spill partitions without re-executing the build leaf.
    pub(super) fn try_new_or_build(
        build: Build,
        swapped: bool,
        kind: JoinKind,
        held: &mut Reservation<'_>,
    ) -> Result<std::result::Result<Self, Build>> {
        let matched = if matches!(kind, JoinKind::Right | JoinKind::Full) {
            let bytes = build.len.div_ceil(8);
            if !held.try_grow(bytes)? {
                return Ok(std::result::Result::Err(build));
            }
            // alloc-bounded: pre-reserved via held.try_grow(bytes)
            vec![0u8; bytes]
        } else {
            Vec::new()
        };
        Ok(std::result::Result::Ok(Self {
            build,
            swapped,
            matched,
        }))
    }
}

pub(super) fn gather(col: &Column, rows: &[usize]) -> Column {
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
pub(super) fn pair_columns(
    h: &Hashed,
    batch: &ResultBatch,
    pi: &[usize],
    bi: &[usize],
) -> Vec<Column> {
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

/// Explicit intra-probe-row cursor for bounded hash-join probe emission (`ADR-0080`).
///
/// Tracks progress inside a single probe row's match bucket (`prober.rows(row)[match_off..]`) so
/// high-fanout skewed or `CROSS JOIN` matches always yield `<= CHUNK_PAIRS` (and byte-budgeted)
/// batches while preserving exact `LEFT`/`RIGHT`/`FULL`/`SEMI`/`ANTI` semantics across chunks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ProbeCursor {
    /// Current probe row index within the active batch (`>= batch.len()` once exhausted).
    pub(super) row: usize,
    /// Offset within `prober.rows(row)` for the next match to examine.
    pub(super) match_off: usize,
    /// Whether `row` already kept at least one match in an earlier chunk.
    pub(super) row_matched: bool,
}

/// Computes the maximum number of candidate match pairs to materialize in one probe chunk,
/// bounded by [`CHUNK_PAIRS`], [`crate::spill::OUT_BATCH_BYTES`], and remaining query memory.
pub(super) fn effective_chunk_pairs(env: &Env<'_>, h: &Hashed, batch: &ResultBatch) -> usize {
    if !env.rc.metered() {
        return CHUNK_PAIRS;
    }
    let probe_avg = columns_bytes(batch.columns(), batch.len())
        .checked_div(batch.len())
        .unwrap_or(0);
    let build_avg = columns_bytes(&h.build.cols, h.build.len)
        .checked_div(h.build.len)
        .unwrap_or(0);
    let pair_est = probe_avg
        .saturating_add(build_avg)
        .saturating_add(2 * std::mem::size_of::<usize>())
        .max(64);
    let mut cap = crate::spill::OUT_BATCH_BYTES
        .checked_div(pair_est)
        .unwrap_or(CHUNK_PAIRS)
        .clamp(1, CHUNK_PAIRS);
    if let Some(rem) = env.rc.remaining_bytes() {
        let mem_cap = (rem / 4) / pair_est;
        cap = cap.min(mem_cap.max(1));
    }
    cap.max(1)
}

/// Row-range summary returned by [`collect_probe_pairs`].
#[derive(Clone, Copy, Debug)]
pub(super) struct ProbeChunkSpan {
    /// First probe row examined in this chunk.
    pub(super) begin_row: usize,
    /// Exclusive upper bound of probe rows that finished all their matches in this chunk.
    pub(super) end_complete_row: usize,
    /// When true, `cursor.row` (`== end_complete_row`) still has unexamined matches at `match_off`.
    pub(super) partial_row: bool,
}

/// Collects up to `pair_cap` `(probe_row, build_row)` candidate pairs into `(pi, bi)` starting
/// from `cursor`, charging index vectors against `held` and polling `env.rc.check_cancel()`.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_probe_pairs(
    env: &Env<'_>,
    prober: &mut Prober<'_>,
    n: usize,
    cursor: &mut ProbeCursor,
    pair_cap: usize,
    held: &mut Reservation<'_>,
    pi: &mut Vec<usize>,
    bi: &mut Vec<usize>,
) -> Result<ProbeChunkSpan> {
    let pair_cap = pair_cap.max(1);
    let begin_row = cursor.row;
    let mut i = cursor.row;
    let mut off = cursor.match_off;
    let metered = env.rc.metered();
    let pair_idx_bytes = 2 * std::mem::size_of::<usize>();
    while i < n {
        if ((i - begin_row) & 0xff) == 0 {
            env.rc.check_cancel()?;
        }
        let rows = prober.rows(i);
        let avail = rows.len().saturating_sub(off);
        let room = pair_cap.saturating_sub(pi.len());
        if avail > room {
            if metered && room > 0 {
                held.grow(room.saturating_mul(pair_idx_bytes))?;
            }
            // alloc-bounded: pre-reserved via held.grow (room <= pair_cap)
            pi.reserve(room);
            // alloc-bounded: pre-reserved via held.grow (room <= pair_cap)
            bi.reserve(room);
            for &r in &rows[off..off + room] {
                pi.push(i);
                bi.push(r);
            }
            cursor.row = i;
            cursor.match_off = off + room;
            return Ok(ProbeChunkSpan {
                begin_row,
                end_complete_row: i,
                partial_row: true,
            });
        }
        if avail > 0 {
            if metered {
                held.grow(avail.saturating_mul(pair_idx_bytes))?;
            }
            // alloc-bounded: pre-reserved via held.grow (avail <= rows.len())
            pi.reserve(avail);
            // alloc-bounded: pre-reserved via held.grow (avail <= rows.len())
            bi.reserve(avail);
            for &r in &rows[off..] {
                pi.push(i);
                bi.push(r);
            }
        }
        i += 1;
        off = 0;
        if pi.len() >= pair_cap || (i - begin_row) >= pair_cap || i >= n {
            cursor.row = i;
            cursor.match_off = 0;
            return Ok(ProbeChunkSpan {
                begin_row,
                end_complete_row: i,
                partial_row: false,
            });
        }
    }
    cursor.row = i;
    cursor.match_off = 0;
    Ok(ProbeChunkSpan {
        begin_row,
        end_complete_row: i,
        partial_row: false,
    })
}

/// Keeps only pairs satisfying `step.residual`, metering the temporary candidate batch on a
/// [`Reservation`] before evaluating the residual expression.
pub(super) fn keep_residual(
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
    let mut cand_held = Reservation::new(env.rc);
    if env.rc.metered() {
        cand_held.grow(columns_bytes(cand.columns(), cand.len()))?;
    }
    let mask = eval_column(res, &cand, env)?;
    let ColumnVec::Bool(bits) = mask.data() else {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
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
    drop(cand_held);
    Ok(())
}

/// Joins one probe batch, handing the joined rows to `out` in bounded chunks of at most
/// [`CHUNK_PAIRS`] pairs.
pub(super) fn probe(
    env: &Env<'_>,
    step: &Step,
    h: &mut Hashed,
    batch: &ResultBatch,
    out: &mut dyn FnMut(ResultBatch) -> Result<()>,
) -> Result<()> {
    let mut cursor = ProbeCursor::default();
    while cursor.row < batch.len() {
        if let Some(b) = probe_chunk(env, step, h, batch, &mut cursor)? {
            out(b)?;
        }
    }
    Ok(())
}

/// Joins `batch`'s probe rows from `*cursor` up to `effective_chunk_pairs` (at most
/// [`CHUNK_PAIRS`]) candidate pairs, advancing `*cursor` (including mid-row `match_off` on high
/// fan-out) so a join's output streams with bounded memory whatever its skew or fan-out.
pub(super) fn probe_chunk(
    env: &Env<'_>,
    step: &Step,
    h: &mut Hashed,
    batch: &ResultBatch,
    cursor: &mut ProbeCursor,
) -> Result<Option<ResultBatch>> {
    let _t = profile::timer(Phase::JoinProbe);
    let n = batch.len();
    if cursor.row >= n {
        return Ok(None);
    }
    let key_cols = eval_join_keys(&step.probe_keys, batch, env)?;
    let keys: Vec<&Column> = key_cols.iter().map(KeyCol::as_ref).collect();
    let mut prober = Prober::new(&h.build.table, keys);
    let pair_cap = effective_chunk_pairs(env, h, batch);
    let mut held = Reservation::new(env.rc);
    let metered = env.rc.metered();
    let prev_first_matched = cursor.row_matched;
    let mut pi = Vec::new();
    let mut bi = Vec::new();
    let ProbeChunkSpan {
        begin_row,
        end_complete_row,
        partial_row,
    } = collect_probe_pairs(
        env,
        &mut prober,
        n,
        cursor,
        pair_cap,
        &mut held,
        &mut pi,
        &mut bi,
    )?;
    let completed_rows = end_complete_row.saturating_sub(begin_row);
    if completed_rows > 0 {
        profile::count(Counter::JoinProbeRows, completed_rows as u64);
    }
    env.rc.check_cancel()?;
    keep_residual(env, step, h, batch, &mut pi, &mut bi)?;
    if matches!(step.kind, JoinKind::Right | JoinKind::Full) {
        for &r in &bi {
            bit_set(&mut h.matched, r);
        }
    }
    if matches!(step.kind, JoinKind::Left | JoinKind::Full) {
        // Each completed probe row in `begin_row..end_complete_row`: its kept pairs, else itself
        // with NULLs unless an earlier chunk already emitted a match for `begin_row`.
        let est_out = pi.len().saturating_add(completed_rows);
        if metered {
            held.grow(est_out.saturating_mul(2 * std::mem::size_of::<usize>()))?;
        }
        let mut lo = Vec::with_capacity(est_out.min(CHUNK_PAIRS));
        let mut ro = Vec::with_capacity(est_out.min(CHUNK_PAIRS));
        let mut p = 0;
        for row in begin_row..end_complete_row {
            let at = lo.len();
            while p < pi.len() && pi[p] == row {
                lo.push(row);
                ro.push(bi[p]);
                p += 1;
            }
            let already = row == begin_row && prev_first_matched;
            if lo.len() == at && !already {
                lo.push(row);
                ro.push(NONE);
            }
        }
        if partial_row {
            let row = cursor.row;
            let at = lo.len();
            while p < pi.len() && pi[p] == row {
                lo.push(row);
                ro.push(bi[p]);
                p += 1;
            }
            let already = row == begin_row && prev_first_matched;
            cursor.row_matched = already || lo.len() > at;
        } else {
            cursor.row_matched = false;
        }
        pi = lo;
        bi = ro;
    } else if matches!(step.kind, JoinKind::Semi | JoinKind::Anti) {
        let keep_semi = step.kind == JoinKind::Semi;
        if metered {
            held.grow(
                completed_rows
                    .saturating_add(usize::from(partial_row))
                    .saturating_mul(2 * std::mem::size_of::<usize>()),
            )?;
        }
        let mut lo = Vec::new();
        let mut p = 0;
        for row in begin_row..end_complete_row {
            let mut hit = false;
            while p < pi.len() && pi[p] == row {
                hit = true;
                p += 1;
            }
            let already = row == begin_row && prev_first_matched;
            if keep_semi {
                if hit && !already {
                    lo.push(row);
                }
            } else if !hit && !already {
                lo.push(row);
            }
        }
        if partial_row {
            let row = cursor.row;
            let mut hit = false;
            while p < pi.len() && pi[p] == row {
                hit = true;
                p += 1;
            }
            let already = row == begin_row && prev_first_matched;
            if hit || already {
                if keep_semi && hit && !already {
                    lo.push(row);
                }
                // `row` is already matched: skip the rest of its match bucket immediately.
                cursor.row += 1;
                cursor.match_off = 0;
                cursor.row_matched = false;
                profile::count(Counter::JoinProbeRows, 1);
            } else {
                cursor.row_matched = false;
            }
        } else {
            cursor.row_matched = false;
        }
        bi = vec![NONE; lo.len()];
        pi = lo;
    } else if !partial_row {
        cursor.row_matched = false;
    }
    if !pi.is_empty() {
        let b = ResultBatch::new(pair_columns(h, batch, &pi, &bi));
        if metered {
            held.grow(columns_bytes(b.columns(), b.len()))?;
        }
        if !b.is_empty() {
            return Ok(Some(b));
        }
    }
    Ok(None)
}

/// One join as bound: its kind and the conjuncts it runs (statement slots).
#[derive(Clone, Debug)]
pub(super) struct Join {
    pub(super) kind: JoinKind,
    /// `ON`, and the inner join's `WHERE` conjuncts that first have their columns here.
    pub(super) on: Vec<TypedExpr>,
    /// `WHERE` conjuncts that run after this outer join.
    pub(super) after: Vec<TypedExpr>,
}
