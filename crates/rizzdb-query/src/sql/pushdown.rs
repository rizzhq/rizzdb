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

use super::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlExpr};
use super::subquery::virtual_reader::{LazySource, VirtualReader};
use crate::ResultSet;
use crate::reader::{Batches, Reader};

/// A pushdown ready to run: the virtual table's definition and rows, and the statement
/// rewritten over them.
pub(super) struct Pushed<'a, R: Reader> {
    /// The scanned table's definition, with the computed columns appended.
    pub(super) def: TableDef,
    pub(super) source: Box<dyn LazySource<R> + 'a>,
    pub(super) select: SelectStmt,
    /// The pushdown's line in `EXPLAIN ANALYZE`.
    pub(super) plan_line: String,
    /// The source yields the statement's rows themselves, in its order and within its
    /// `LIMIT`: only its projection is left (`ORDER BY` and `LIMIT` hold already).
    pub(super) rows_final: bool,
}

/// Runs `select` through an FTS or JSON pushdown when it has one (`None` otherwise).
pub(super) fn exec_select<R: Reader>(reader: &R, select: &SelectStmt) -> Result<Option<ResultSet>> {
    let Some(from) = select.from.as_ref() else {
        return Ok(None);
    };
    if !select.joins.is_empty() || from.subquery.is_some() {
        return Ok(None);
    }
    let pushed = if super::fts_pushdown::select_has_fts_expr(select) {
        super::fts_pushdown::pushdown(reader, select)?
    } else if super::json_pushdown::select_has_json_extract(select) {
        super::json_pushdown::pushdown(reader, select)?
    } else {
        None
    };
    let Some(pushed) = pushed else {
        return Ok(None);
    };
    super::record_analyze_plan(pushed.plan_line.clone());
    if pushed.rows_final
        && let Some(rs) = project_final(reader, &pushed)?
    {
        super::record_last_plan(pushed.plan_line);
        return Ok(Some(rs));
    }
    let mut vr = VirtualReader::new(reader);
    vr.register_lazy(&from.name, pushed.def, pushed.source)?;
    let rs = super::exec_select_typed(&vr, &pushed.select)?;
    super::record_last_plan(pushed.plan_line);
    Ok(Some(rs))
}

/// The result of a pushdown whose rows are final (`Pushed::rows_final`) when the statement left
/// over them projects plain columns only: the rows are read and projected, with no statement to
/// bind, plan or order again. `None` for any other statement.
fn project_final<R: Reader>(reader: &R, pushed: &Pushed<'_, R>) -> Result<Option<ResultSet>> {
    let s = &pushed.select;
    if s.filter.is_some()
        || s.distinct
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.unions.is_empty()
        || !s.ctes.is_empty()
        || s.offset.is_some_and(|o| o > 0)
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
    {
        return Ok(None);
    }
    let def = &pushed.def;
    let qualifier = s.from.as_ref().map(|f| f.qualifier());
    let mut meta = Vec::with_capacity(s.items.len());
    let mut cids = Vec::with_capacity(s.items.len());
    for (i, item) in s.items.iter().enumerate() {
        let SelectItem::Column { col, .. } = item else {
            return Ok(None);
        };
        if col.table.is_some() && col.table != qualifier {
            return Ok(None);
        }
        let Some(cid) = def.live_column_named(&col.column) else {
            return Ok(None);
        };
        meta.push((
            super::expr_eval::select_item_name(item, i),
            def.columns[cid.index()].data_type,
        ));
        cids.push(cid);
    }
    let mut read = cids.clone();
    read.sort_unstable();
    read.dedup();
    let at: Vec<usize> = cids
        .iter()
        .map(|c| read.binary_search(c).expect("read holds every column"))
        .collect();
    let limit = s.limit.unwrap_or(usize::MAX);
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

fn is_computed(col: &ColRef) -> bool {
    col.column.starts_with('\u{1}')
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

/// A reference to computed column `i` of the table named `qualifier`.
pub(super) fn computed_ref(qualifier: &str, i: usize) -> SqlExpr {
    SqlExpr::Column(ColRef {
        table: Some(qualifier.to_owned()),
        column: computed_name(i),
    })
}

/// `select` over the pushdown's table: `subst` replaces each pushed expression (by a computed
/// column or a constant), wildcards list the table's live columns, and `filter` is the part of
/// `WHERE` the pushdown left.
pub(super) fn rewrite_select(
    select: &SelectStmt,
    def: &TableDef,
    qualifier: &str,
    filter: Option<&SqlExpr>,
    subst: &mut dyn FnMut(&SqlExpr) -> Result<Option<SqlExpr>>,
) -> Result<SelectStmt> {
    let mut out = select.clone();
    let mut items = Vec::with_capacity(select.items.len());
    for (i, item) in select.items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => items.extend(live_columns(def, qualifier)),
            SelectItem::QualifiedWildcard(q) if q == qualifier => {
                items.extend(live_columns(def, qualifier));
            }
            SelectItem::Expr { expr, alias } => match rewrite_expr(expr, subst)? {
                // A pushed call alone is a column of the scan, under the call's output name.
                SqlExpr::Column(ref col) if is_computed(col) => items.push(SelectItem::Column {
                    col: col.clone(),
                    alias: Some(super::expr_eval::select_item_name(item, i)),
                }),
                expr => items.push(SelectItem::Expr {
                    expr,
                    alias: alias.clone(),
                }),
            },
            other => items.push(other.clone()),
        }
    }
    out.items = items;
    out.filter = filter.map(|f| rewrite_expr(f, subst)).transpose()?;
    for g in &mut out.group_by {
        *g = rewrite_expr(g, subst)?;
    }
    if let Some(h) = &out.having {
        out.having = Some(rewrite_expr(h, subst)?);
    }
    for o in &mut out.order_by {
        if let OrderTarget::Expr(e) = &o.target {
            o.target = match rewrite_expr(e, subst)? {
                SqlExpr::Column(ref col) if is_computed(col) => OrderTarget::Col(col.clone()),
                e => OrderTarget::Expr(e),
            };
        }
    }
    Ok(out)
}

fn live_columns<'d>(
    def: &'d TableDef,
    qualifier: &'d str,
) -> impl Iterator<Item = SelectItem> + 'd {
    def.live_columns().map(move |(_, c)| SelectItem::Column {
        col: ColRef {
            table: Some(qualifier.to_owned()),
            column: c.name.clone(),
        },
        alias: None,
    })
}

fn rewrite_expr(
    expr: &SqlExpr,
    subst: &mut dyn FnMut(&SqlExpr) -> Result<Option<SqlExpr>>,
) -> Result<SqlExpr> {
    let mut e = expr.clone();
    rewrite_in_place(&mut e, subst)?;
    Ok(e)
}

fn rewrite_in_place(
    e: &mut SqlExpr,
    subst: &mut dyn FnMut(&SqlExpr) -> Result<Option<SqlExpr>>,
) -> Result<()> {
    if let Some(r) = subst(e)? {
        *e = r;
        return Ok(());
    }
    let mut res = Ok(());
    e.for_each_child_mut(|c| {
        if res.is_ok() {
            res = rewrite_in_place(c, subst);
        }
    });
    res
}

/// The live columns of `def` that `select` names (as `qualifier.c` or `c`), in column order.
pub(super) fn referenced_columns(
    select: &SelectStmt,
    def: &TableDef,
    qualifier: &str,
) -> Vec<ColumnId> {
    let mut out = BTreeSet::new();
    let mut col = |c: &ColRef| {
        if c.table.as_deref().is_none_or(|t| t == qualifier)
            && let Some(id) = def.live_column_named(&c.column)
        {
            out.insert(id);
        }
    };
    fn walk(e: &SqlExpr, col: &mut dyn FnMut(&ColRef)) {
        if let SqlExpr::Column(c) = e {
            col(c);
        }
        e.for_each_child(|c| walk(c, col));
    }
    for item in &select.items {
        match item {
            SelectItem::Column { col: c, .. } | SelectItem::Agg { col: Some(c), .. } => col(c),
            SelectItem::Expr { expr, .. } => walk(expr, &mut col),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) | SelectItem::Agg { .. } => {}
        }
    }
    for e in select
        .filter
        .iter()
        .chain(&select.group_by)
        .chain(select.having.iter())
    {
        walk(e, &mut col);
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Col(c) | OrderTarget::Agg { col: Some(c), .. } => col(c),
            OrderTarget::Expr(e) => walk(e, &mut col),
            OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => {}
        }
    }
    out.into_iter().collect()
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
