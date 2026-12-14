//! FTS and JSON pushdown as scans under the typed operators (`ADR-0071`).
//!
//! A pushdown reads one table through an index (full-text match sets and BM25 scores, a
//! `JsonBitmap`, shredded JSON subcolumns) and yields batches of the statement's columns plus
//! one computed column per pushed expression (a match flag, a score, an extracted path). The
//! statement is rewritten to read those computed columns by name, and runs over a
//! [`VirtualReader`] that serves the pushdown as the table: filtering, projection, aggregation,
//! ordering and paging are the typed operators' own.

use std::collections::BTreeSet;

use rizzdb_core::{Batch, Column, ColumnDef, ColumnId, DataType, Error, Result, TableDef};

use rizzdb_core::Value;
use rizzdb_sql::{
    BoundFrom, BoundOrderTarget, BoundSelect, ColumnBinding, ExprType, ScopeEntry, SlotId,
    TypedExpr,
};

use super::subquery::virtual_reader::{LazySource, VirtualReader};
use crate::ResultSet;
use crate::reader::{Batches, Reader};

/// The statement a pushdown leaves to run over its table: bound, its computed columns read as
/// input slots after the table's live columns.
pub(super) enum PushedStmt {
    Bound(BoundSelect),
}

/// A pushdown ready to run: the virtual table's definition and rows, and the statement
/// rewritten over them.
pub(super) struct Pushed<'a, R: Reader> {
    /// The scanned table's definition, with the computed columns appended.
    pub(super) def: TableDef,
    pub(super) source: Box<dyn LazySource<R> + 'a>,
    pub(super) stmt: PushedStmt,
    /// The pushdown's line in `EXPLAIN ANALYZE`.
    pub(super) plan_line: String,
    /// The source yields the statement's rows themselves, in its order and within its
    /// `LIMIT`: only its projection is left (`ORDER BY` and `LIMIT` hold already).
    pub(super) rows_final: bool,
}

/// Runs the bound statement `b` through an FTS or JSON pushdown when it has one (`None`
/// otherwise).
pub(super) fn exec_bound<R: Reader>(reader: &R, b: &BoundSelect) -> Result<Option<ResultSet>> {
    if super::fts_pushdown::bound_has_fts(b) {
        let name = match &b.from {
            Some(BoundFrom::Table { def, .. }) if b.joins.is_empty() => def.name.clone(),
            // The planner reports what the statement lacks.
            _ => return super::fts_pushdown::pushdown(reader, b).map(|_| None),
        };
        let Some(pushed) = super::fts_pushdown::pushdown(reader, b)? else {
            return Ok(None);
        };
        return run(reader, &name, pushed).map(Some);
    }
    let Some(BoundFrom::Table { def, .. }) = &b.from else {
        return Ok(None);
    };
    if !b.joins.is_empty() || !super::json_pushdown::bound_has_json_extract(b) {
        return Ok(None);
    }
    let name = def.name.clone();
    let Some(pushed) = super::json_pushdown::pushdown(reader, b)? else {
        return Ok(None);
    };
    run(reader, &name, pushed).map(Some)
}

/// Runs `pushed` with its table registered as `name`.
fn run<R: Reader>(reader: &R, name: &str, pushed: Pushed<'_, R>) -> Result<ResultSet> {
    super::record_analyze_plan(pushed.plan_line.clone());
    if pushed.rows_final
        && let Some(rs) = project_final(reader, &pushed)?
    {
        super::record_last_plan(pushed.plan_line);
        return Ok(rs);
    }
    let plan_line = pushed.plan_line;
    let mut vr = VirtualReader::new(reader);
    vr.register_lazy(name, pushed.def, pushed.source)?;
    let rs = match pushed.stmt {
        PushedStmt::Bound(mut b) => {
            let id = vr.table_id(name)?;
            let vdef = vr.table_def(id)?;
            if let Some(BoundFrom::Table { table_id, def, .. }) = &mut b.from {
                *table_id = id;
                *def = vdef;
            }
            super::exec_bound_unpushed(&vr, &b)?
        }
    };
    super::record_last_plan(plan_line);
    Ok(rs)
}

/// The result of a pushdown whose rows are final (`Pushed::rows_final`) when the statement left
/// over them projects plain columns only: the rows are read and projected, with no statement to
/// bind, plan or order again. `None` for any other statement.
fn project_final<R: Reader>(reader: &R, pushed: &Pushed<'_, R>) -> Result<Option<ResultSet>> {
    let PushedStmt::Bound(b) = &pushed.stmt;
    if b.filter.is_some()
        || b.distinct
        || !b.group_by.is_empty()
        || b.having.is_some()
        || !b.unions.is_empty()
        || !b.ctes.is_empty()
        || b.offset.is_some_and(|o| o > 0)
        || b.limit_expr.is_some()
        || b.offset_expr.is_some()
        || b.is_aggregate()
    {
        return Ok(None);
    }
    let mut meta = Vec::with_capacity(b.projections.len());
    let mut cids = Vec::with_capacity(b.projections.len());
    for p in &b.projections {
        let TypedExpr::Column(c) = &p.expr else {
            return Ok(None);
        };
        if c.depth != 0 {
            return Ok(None);
        }
        let Some((cid, def)) = pushed.def.live_columns().nth(c.slot.0) else {
            return Ok(None);
        };
        meta.push((p.name.clone(), def.data_type));
        cids.push(cid);
    }
    read_final(reader, pushed, meta, &cids, b.limit)
}

/// Reads columns `cids` of `pushed`'s rows (at most `limit`) as a result with columns `meta`.
fn read_final<R: Reader>(
    reader: &R,
    pushed: &Pushed<'_, R>,
    meta: Vec<(String, DataType)>,
    cids: &[ColumnId],
    limit: Option<usize>,
) -> Result<Option<ResultSet>> {
    let mut read = cids.to_vec();
    read.sort_unstable();
    read.dedup();
    let at: Vec<usize> = cids
        .iter()
        .map(|c| read.binary_search(c).expect("read holds every column"))
        .collect();
    let limit = limit.unwrap_or(usize::MAX);
    let mut rows: Vec<Vec<rizzdb_core::Value>> = Vec::new();
    for batch in pushed.source.open(reader, read)? {
        let batch = batch?;
        for r in 0..batch.row_ids.len() {
            if rows.len() >= limit {
                break;
            }
            let row: Vec<_> = at.iter().map(|&k| batch.columns[k].get(r)).collect();
            crate::budget::charge_checked(crate::budget::row_values_bytes(&row))?;
            rows.push(row);
        }
    }
    Ok(Some(ResultSet::from_rows(meta, rows)))
}

/// The name of computed column `i` (unreachable from SQL text: identifiers hold no control
/// characters).
pub(super) fn computed_name(i: usize) -> String {
    format!("\u{1}{i}")
}

/// `def` with `computed` appended as nullable columns.
pub(super) fn overlay_def(def: &TableDef, computed: &[DataType]) -> TableDef {
    let mut def = def.clone();
    for (i, &data_type) in computed.iter().enumerate() {
        def.columns.push(ColumnDef {
            name: computed_name(i),
            data_type,
            nullable: true,
        });
    }
    def
}

/// A reference to computed column `i` of `b`'s table `def`: the input slot after the table's
/// live columns.
pub(super) fn computed_column(
    b: &BoundSelect,
    def: &TableDef,
    i: usize,
    data_type: DataType,
) -> TypedExpr {
    TypedExpr::Column(ColumnBinding {
        scope: b.input_scope.scope_id,
        slot: SlotId(def.live_columns().count() + i),
        depth: 0,
        data_type,
    })
}

/// The constant `v` of type `data_type`.
pub(super) fn literal(v: Value, data_type: DataType) -> TypedExpr {
    TypedExpr::Literal(v, ExprType::Known(data_type))
}

/// `b` over the pushdown's table: `subst` replaces each pushed expression (by a computed column
/// or a constant), the input scope gains the computed columns, and `filter` is the part of
/// `WHERE` the pushdown left.
pub(super) fn rewrite_bound(
    b: &BoundSelect,
    def: &TableDef,
    computed: &[DataType],
    filter: Option<&TypedExpr>,
    subst: &mut dyn FnMut(&TypedExpr) -> Result<Option<TypedExpr>>,
) -> Result<BoundSelect> {
    let live = def.live_columns().count();
    if b.input_scope.entries.len() != live {
        return Err(Error::InvalidQuery {
            message: "internal error: a pushdown's input scope is not its table".into(),
        });
    }
    let qualifier = match &b.from {
        Some(BoundFrom::Table { qualifier, .. }) => Some(qualifier.clone()),
        _ => None,
    };
    let mut out = b.clone();
    for p in &mut out.projections {
        rewrite_typed(&mut p.expr, subst)?;
    }
    out.filter = filter.cloned();
    if let Some(f) = &mut out.filter {
        rewrite_typed(f, subst)?;
    }
    for g in &mut out.group_by {
        rewrite_typed(g, subst)?;
    }
    if let Some(h) = &mut out.having {
        rewrite_typed(h, subst)?;
    }
    for o in &mut out.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            rewrite_typed(e, subst)?;
        }
    }
    for (i, &data_type) in computed.iter().enumerate() {
        out.input_scope.entries.push(ScopeEntry {
            qualifier: qualifier.clone(),
            name: computed_name(i),
            binding: ColumnBinding {
                scope: b.input_scope.scope_id,
                slot: SlotId(live + i),
                depth: 0,
                data_type,
            },
            // scope: a computed column of the scanned table, never a join's.
            natural_shadow: false,
        });
    }
    Ok(out)
}

fn rewrite_typed(
    e: &mut TypedExpr,
    subst: &mut dyn FnMut(&TypedExpr) -> Result<Option<TypedExpr>>,
) -> Result<()> {
    if let Some(r) = subst(e)? {
        *e = r;
        return Ok(());
    }
    let mut res = Ok(());
    e.for_each_child_mut(|c| {
        if res.is_ok() {
            res = rewrite_typed(c, subst);
        }
    });
    res
}

/// The live columns of `def` that `b` reads at depth 0 (its computed columns excluded), in
/// column order.
pub(super) fn bound_referenced_columns(b: &BoundSelect, def: &TableDef) -> Vec<ColumnId> {
    let live: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let mut out = BTreeSet::new();
    fn walk(e: &TypedExpr, depth: u16, f: &mut dyn FnMut(&ColumnBinding, u16)) {
        if let TypedExpr::Column(c) = e {
            f(c, depth);
        }
        e.for_each_child(|c| walk(c, depth, f));
    }
    if statement_has_subquery(b) {
        // A subquery may read any column of the table as an outer reference.
        return live;
    }
    let mut col = |c: &ColumnBinding, _: u16| {
        if c.depth == 0
            && c.scope == b.input_scope.scope_id
            && let Some(&id) = live.get(c.slot.0)
        {
            out.insert(id);
        }
    };
    for p in &b.projections {
        walk(&p.expr, 0, &mut col);
    }
    for e in b.filter.iter().chain(&b.group_by).chain(b.having.iter()) {
        walk(e, 0, &mut col);
    }
    for o in &b.order_by {
        if let BoundOrderTarget::Expr(e) = &o.target {
            walk(e, 0, &mut col);
        }
    }
    out.into_iter().collect()
}

/// Whether any clause of `b` holds a subquery.
fn statement_has_subquery(b: &BoundSelect) -> bool {
    fn has(e: &TypedExpr) -> bool {
        if matches!(
            e,
            TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
        ) {
            return true;
        }
        let mut found = false;
        e.for_each_child(|c| found = found || has(c));
        found
    }
    b.projections.iter().any(|p| has(&p.expr))
        || b.filter
            .iter()
            .chain(&b.group_by)
            .chain(b.having.iter())
            .any(has)
        || b.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => has(e),
            BoundOrderTarget::OutputSlot(_) => false,
        })
}

/// Where each of `requested` sits in a batch laid out as `base` then the computed columns
/// (whose ids follow the table's `base_len` columns).
pub(super) fn layout_positions(
    requested: &[ColumnId],
    base: &[ColumnId],
    base_len: usize,
) -> Result<Vec<usize>> {
    requested
        .iter()
        .map(|c| {
            if c.index() >= base_len {
                return Ok(base.len() + c.index() - base_len);
            }
            base.iter()
                .position(|b| b == c)
                .ok_or_else(|| Error::InvalidQuery {
                    message: "internal error: a pushdown scan does not read this column".into(),
                })
        })
        .collect()
}

/// `batches` with only the columns at `positions`, in that order.
pub(super) fn project<'r>(batches: Batches<'r>, positions: Vec<usize>) -> Batches<'r> {
    Box::new(batches.map(move |b| {
        let b = b?;
        let mut src: Vec<Option<Column>> = b.columns.into_iter().map(Some).collect();
        let mut columns = Vec::with_capacity(positions.len());
        for &i in &positions {
            match src[i].take() {
                Some(c) => columns.push(c),
                None => columns
                    .push(columns[positions.iter().position(|&p| p == i).unwrap_or(0)].clone()),
            }
        }
        Ok(Batch {
            row_ids: b.row_ids,
            columns,
        })
    }))
}
