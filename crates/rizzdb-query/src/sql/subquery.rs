//! CTE (`WITH ... AS (...)`) and subquery materialization (`FROM (SELECT ...)`,
//! `JOIN (SELECT ...)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and scalar
//! subqueries `(SELECT ...)`).

use std::collections::BTreeMap;

use rizzdb_core::{
    Batch, ColumnDef, ColumnId, Error, IndexDef, IndexId, KeyRange, Result, Row, RowId, TableDef,
    TableId, TableStorage, Value, ValueRange,
};

use crate::ResultSet;
use crate::reader::{Batches, Reader};

use super::parser::{
    ColRef, JoinClause, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr, TableRef,
};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

/// Returns `true` if `select` contains any CTE, derived table, or expression subquery.
pub(crate) fn select_has_subqueries(select: &SelectStmt) -> bool {
    !select.ctes.is_empty()
        || select.from.as_ref().is_some_and(|t| t.subquery.is_some())
        || select
            .joins
            .iter()
            .any(|j| j.table.subquery.is_some() || j.on.as_ref().is_some_and(expr_has_subquery))
        || select.filter.as_ref().is_some_and(expr_has_subquery)
        || select.group_by.iter().any(expr_has_subquery)
        || select.having.as_ref().is_some_and(expr_has_subquery)
        || select.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => expr_has_subquery(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_has_subquery(e),
            _ => false,
        })
}

pub(crate) fn expr_has_subquery(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::InSubquery { .. } | SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) => true,
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_has_subquery),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_subquery(a) || expr_has_subquery(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_subquery(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_subquery)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_expr.as_deref().is_some_and(expr_has_subquery)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_subquery),
    }
}

struct VirtualTable {
    def: TableDef,
    batches: Vec<Batch>,
    row_count: usize,
    _budget: crate::budget::BudgetGuard,
}

impl VirtualTable {
    fn to_rows(&self) -> Vec<(RowId, Row)> {
        let mut out = Vec::with_capacity(self.row_count);
        for b in &self.batches {
            for (row_id, vals) in b.rows() {
                out.push((row_id, Row::new(vals)));
            }
        }
        out
    }
}

/// Overlay [`Reader`] that exposes materialized CTEs and derived tables as virtual tables while
/// delegating all real table/index reads to `inner`.
struct VirtualReader<'a, R: Reader> {
    inner: &'a R,
    by_name: BTreeMap<String, TableId>,
    by_id: BTreeMap<TableId, VirtualTable>,
    next_id: u32,
}

impl<'a, R: Reader> VirtualReader<'a, R> {
    fn new(inner: &'a R) -> Self {
        Self {
            inner,
            by_name: BTreeMap::new(),
            by_id: BTreeMap::new(),
            next_id: u32::MAX,
        }
    }

    fn register(
        &mut self,
        name: &str,
        rename_cols: Option<&[String]>,
        rs: ResultSet,
    ) -> Result<()> {
        let meta = rs.columns();
        if let Some(cols) = rename_cols
            && cols.len() != meta.len()
        {
            return Err(invalid(format!(
                "CTE {name:?} specifies {} column names, but query returns {} columns",
                cols.len(),
                meta.len()
            )));
        }
        let id = TableId::new(self.next_id);
        self.next_id = self
            .next_id
            .checked_sub(1)
            .ok_or_else(|| invalid("too many virtual tables"))?;

        let columns: Vec<ColumnDef> = meta
            .iter()
            .enumerate()
            .map(|(i, (col_name, dt))| ColumnDef {
                name: rename_cols
                    .map(|c| c[i].clone())
                    .unwrap_or_else(|| col_name.clone()),
                data_type: *dt,
                nullable: true,
            })
            .collect();
        let def = TableDef {
            id,
            name: name.to_owned(),
            columns,
            primary_key: Vec::new(),
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let mut guard = crate::budget::BudgetGuard::new();
        if crate::budget::metered() {
            let bytes: usize = rs
                .batches()
                .iter()
                .map(|b| {
                    b.len() * std::mem::size_of::<RowId>()
                        + crate::budget::columns_bytes(b.columns(), b.len())
                })
                .sum();
            guard.reserve(bytes)?;
        } else {
            crate::budget::check_cancel()?;
        }
        let mut batches = Vec::with_capacity(rs.batches().len());
        let mut next_row_id = 0u64;
        for rb in rs.into_batches() {
            let n = rb.len();
            if n == 0 {
                continue;
            }
            let row_ids = (next_row_id..next_row_id + n as u64)
                .map(RowId::new)
                .collect();
            next_row_id += n as u64;
            batches.push(Batch {
                row_ids,
                columns: rb.into_columns(),
            });
        }
        let row_count = usize::try_from(next_row_id).unwrap_or(usize::MAX);
        self.by_name.insert(name.to_ascii_lowercase(), id);
        self.by_id.insert(
            id,
            VirtualTable {
                def,
                batches,
                row_count,
                _budget: guard,
            },
        );
        Ok(())
    }
}

impl<R: Reader> Reader for VirtualReader<'_, R> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        if let Some(&id) = self.by_name.get(&name.to_ascii_lowercase()) {
            return Ok(id);
        }
        self.inner.table_id(name)
    }

    fn table_def(&self, t: TableId) -> Result<TableDef> {
        if let Some(vt) = self.by_id.get(&t) {
            return Ok(vt.def.clone());
        }
        self.inner.table_def(t)
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        if self.by_id.contains_key(&t) {
            return Vec::new();
        }
        self.inner.indexes_of(t)
    }

    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        if let Some(vt) = self.by_id.get(&t) {
            return Ok(vt.to_rows());
        }
        self.inner.scan(t)
    }

    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        if self.by_id.contains_key(&t) {
            return Ok(None);
        }
        self.inner.get_by_pk(t, key)
    }

    fn get_many_by_pk_projected(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Vec<Option<rizzdb_txn::ProjectedRow>>> {
        if self.by_id.contains_key(&t) {
            return Ok(vec![None; keys.len()]);
        }
        self.inner.get_many_by_pk_projected(t, keys, columns)
    }

    fn get_many_by_pk_batch(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if self.by_id.contains_key(&t) {
            let def = self.table_def(t)?;
            return Ok(Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            });
        }
        self.inner.get_many_by_pk_batch(t, keys, columns)
    }

    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        if self.by_id.contains_key(&t) {
            return Ok(Vec::new());
        }
        self.inner.scan_range(t, range)
    }

    fn supports_index_extremes(&self, t: TableId) -> bool {
        if self.by_id.contains_key(&t) {
            return false;
        }
        self.inner.supports_index_extremes(t)
    }

    fn pk_extreme(&self, t: TableId, range: &KeyRange, max: bool) -> Result<Option<Vec<Value>>> {
        if self.by_id.contains_key(&t) {
            return Ok(None);
        }
        self.inner.pk_extreme(t, range, max)
    }

    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.inner.index_extreme(i, range, reverse)
    }

    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        self.inner.index_range_count(i, range)
    }

    fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        if self.by_id.contains_key(&t) {
            return Ok(None);
        }
        self.inner.scan_range_columns(t, range, columns)
    }

    fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if self.by_id.contains_key(&t) {
            let def = self.table_def(t)?;
            let mut rows = self.scan_range(t, range)?;
            rows.sort_by_key(|(id, _)| *id);
            let mut out: Vec<rizzdb_core::Column> = columns
                .iter()
                .map(|c| {
                    rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, rows.len())
                })
                .collect();
            let mut row_ids = Vec::with_capacity(rows.len());
            for (id, row) in &rows {
                row_ids.push(*id);
                for (col, c) in out.iter_mut().zip(columns) {
                    col.push(row.slot(&def, *c));
                }
            }
            return Ok(Batch {
                row_ids,
                columns: out,
            });
        }
        self.inner.scan_range_keep_columns(t, range, keep, columns)
    }

    fn scan_range_filter_limit(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        predicate_columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        if self.by_id.contains_key(&t) {
            let rows = self.scan_range(t, range)?;
            return Ok(rows.into_iter().filter(|(_, row)| predicate(row)).collect());
        }
        self.inner.scan_range_filter_limit(
            t,
            range,
            desc,
            limit,
            tie,
            prefilter,
            predicate_columns,
            predicate,
        )
    }

    fn scan_range_filter_limit_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        prefilter_exact: bool,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Batch> {
        if self.by_id.contains_key(&t) {
            let def = self.table_def(t)?;
            let mut rows = self
                .scan_range(t, range)?
                .into_iter()
                .filter(|(_, row)| predicate(row))
                .collect::<Vec<_>>();
            rows.sort_by_key(|(id, _)| *id);
            let mut out: Vec<rizzdb_core::Column> = columns
                .iter()
                .map(|c| {
                    rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, rows.len())
                })
                .collect();
            let mut row_ids = Vec::with_capacity(rows.len());
            for (id, row) in rows {
                row_ids.push(id);
                for (dst, c) in out.iter_mut().zip(columns) {
                    dst.push(row.slot(&def, *c));
                }
            }
            return Ok(Batch {
                row_ids,
                columns: out,
            });
        }
        self.inner.scan_range_filter_limit_columns(
            t,
            range,
            desc,
            limit,
            tie,
            prefilter,
            prefilter_exact,
            predicate_columns,
            columns,
            predicate,
        )
    }

    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.index_range_keep(i, range, keep)
    }

    fn ordered_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        self.inner.ordered_range_estimate(i, range)
    }

    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        // A virtual table's rows are known exactly (used for a join's probe-side choice).
        if let Some(vt) = self.by_id.get(&t) {
            return u64::try_from(vt.row_count).ok();
        }
        self.inner.table_rows_estimate(t)
    }

    fn index_range_keep_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[rizzdb_core::ColumnId],
    ) -> Result<rizzdb_core::Batch> {
        self.inner
            .index_range_keep_columns(t, i, range, keep, columns)
    }

    fn index_range_filter_limit(
        &self,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        predicate_columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.index_range_filter_limit(
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            predicate_columns,
            predicate,
        )
    }

    fn index_range_filter_limit_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        prefilter_exact: bool,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Batch> {
        self.inner.index_range_filter_limit_columns(
            t,
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            prefilter_exact,
            predicate_columns,
            columns,
            predicate,
        )
    }

    fn index_readable(&self, i: IndexId) -> bool {
        self.inner.index_readable(i)
    }

    fn bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.inner.bitmap_scan(s, columns)
    }

    fn try_bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.inner.try_bitmap_scan(s, columns)
    }

    fn bitmap_estimate(&self, s: &rizzdb_txn::BitmapScan) -> Option<rizzdb_txn::Estimate> {
        self.inner.bitmap_estimate(s)
    }

    fn facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.inner.facet_counts_filtered(r)
    }

    fn try_facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.inner.try_facet_counts_filtered(r)
    }

    fn facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner.facet_candidates(r, columns)
    }

    fn fts_search(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::RoaringBitmap>,
        limit: usize,
    ) -> Result<rizzdb_txn::FtsHits> {
        self.inner.fts_search(index, query, within, limit)
    }

    fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[rizzdb_txn::JsonBitmapPred<'_>],
    ) -> Result<rizzdb_txn::Candidates> {
        self.inner.json_bitmap_eval(index, preds)
    }

    fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&rizzdb_txn::Candidates>,
        base_not: Option<&rizzdb_txn::Candidates>,
        ranges: &[(String, rizzdb_core::DataType, rizzdb_core::ValueRange)],
        selections: &[(String, Vec<rizzdb_core::Value>)],
        counts: &[String],
    ) -> Result<rizzdb_txn::JsonFacetResult> {
        self.inner
            .json_bitmap_facet_counts(index, base, base_not, ranges, selections, counts)
    }

    fn fts_rank(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::RoaringBitmap>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        self.inner.fts_rank(index, query, within, limit)
    }

    fn fetch_rows_columns(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        if let Some(vt) = self.by_id.get(&t) {
            let set: std::collections::BTreeSet<RowId> = ids.iter().copied().collect();
            let mut out = Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(vt.def.columns[c.index()].data_type))
                    .collect(),
            };
            if set.is_empty() {
                return Ok(out);
            }
            for b in &vt.batches {
                let keep: Vec<usize> = b
                    .row_ids
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| set.contains(id).then_some(i))
                    .collect();
                if keep.is_empty() {
                    continue;
                }
                let n = keep.len();
                out.row_ids.extend(keep.iter().map(|&i| b.row_ids[i]));
                for (dst, c) in out.columns.iter_mut().zip(columns) {
                    let gathered = b.columns[c.index()].gather(&keep);
                    dst.append(&gathered, 0..n);
                }
            }
            return Ok(out);
        }
        self.inner.fetch_rows_columns(t, ids, columns)
    }

    fn try_facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner.try_facet_candidates(r, columns)
    }

    fn facet_candidates_estimate(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Option<rizzdb_txn::Estimate> {
        self.inner.facet_candidates_estimate(r)
    }

    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        if let Some(vt) = self.by_id.get(&t) {
            return Ok(Box::new(vt.batches.iter().map(|b| {
                Ok(Batch {
                    row_ids: b.row_ids.clone(),
                    columns: columns
                        .iter()
                        .map(|c| b.columns[c.index()].clone())
                        .collect(),
                })
            })));
        }
        self.inner.rows(t, columns)
    }

    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        if self.by_id.contains_key(&t) {
            return self.table_columns_filtered(t, columns, filter, &[]);
        }
        self.inner.table_columns(t, columns, filter)
    }

    fn table_columns_filtered<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
    ) -> Result<Batches<'r>> {
        if let Some(vt) = self.by_id.get(&t) {
            if filter.is_empty() && text_filters.is_empty() {
                return self.rows(t, columns);
            }
            return Ok(Box::new(vt.batches.iter().filter_map(move |b| {
                let n = b.row_ids.len();
                let mut keep = Vec::new();
                for row in 0..n {
                    let ok = filter
                        .iter()
                        .all(|f| f.matches(&b.columns[f.column.index()].get(row)))
                        && text_filters
                            .iter()
                            .all(|f| f.matches(&b.columns[f.column.index()].get(row)));
                    if ok {
                        keep.push(row);
                    }
                }
                if keep.is_empty() {
                    return None;
                }
                if keep.len() == n {
                    return Some(Ok(Batch {
                        row_ids: b.row_ids.clone(),
                        columns: columns
                            .iter()
                            .map(|c| b.columns[c.index()].clone())
                            .collect(),
                    }));
                }
                Some(Ok(Batch {
                    row_ids: keep.iter().map(|&i| b.row_ids[i]).collect(),
                    columns: columns
                        .iter()
                        .map(|c| b.columns[c.index()].gather(&keep))
                        .collect(),
                }))
            })));
        }
        self.inner
            .table_columns_filtered(t, columns, filter, text_filters)
    }
}

/// Materializes all CTEs, derived tables, and expression subqueries in `select` against `reader`
/// and executes the resulting query.
pub(crate) fn exec_select_with_subqueries(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let mut vreader = VirtualReader::new(reader);
    exec_in_virtual(&mut vreader, select)
}

fn exec_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<ResultSet> {
    if !select_has_subqueries(select) {
        return super::exec_select_core(vreader, select);
    }
    if let Some(through) = pass_through(select) {
        let rs = exec_in_virtual(vreader, &through.query)?;
        return Ok(match &through.columns {
            None => rs,
            Some(columns) => projected(rs, columns),
        });
    }
    if let Some(flattened) = flatten_derived_select(select) {
        return exec_in_virtual(vreader, &flattened);
    }
    let saved_names = vreader.by_name.clone();
    let res = (|| {
        // 1. Materialize WITH CTEs in order (later CTEs can reference earlier ones).
        for cte in &select.ctes {
            let rs = exec_in_virtual(vreader, &cte.query)?;
            vreader.register(&cte.name, cte.columns.as_deref(), rs)?;
        }

        // 2. Materialize derived tables in FROM and JOINs.
        let from = match &select.from {
            Some(tr) => Some(materialize_table_ref(vreader, tr)?),
            None => None,
        };
        let mut joins = Vec::with_capacity(select.joins.len());
        for jc in &select.joins {
            let table = materialize_table_ref(vreader, &jc.table)?;
            let on = jc
                .on
                .as_ref()
                .map(|e| materialize_expr(vreader, e))
                .transpose()?;
            joins.push(JoinClause {
                kind: jc.kind,
                natural: jc.natural,
                table,
                on,
            });
        }

        // 3. Materialize expression subqueries in SELECT items, WHERE, and HAVING.
        let mut items = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Expr { expr, alias } => items.push(SelectItem::Expr {
                    expr: materialize_expr(vreader, expr)?,
                    alias: alias.clone(),
                }),
                other => items.push(other.clone()),
            }
        }
        let filter = select
            .filter
            .as_ref()
            .map(|e| materialize_expr(vreader, e))
            .transpose()?;
        let having = select
            .having
            .as_ref()
            .map(|e| materialize_expr(vreader, e))
            .transpose()?;

        let mut order_by = Vec::with_capacity(select.order_by.len());
        for o in &select.order_by {
            let target = match &o.target {
                OrderTarget::Expr(e) => OrderTarget::Expr(materialize_expr(vreader, e)?),
                other => other.clone(),
            };
            order_by.push(OrderItem {
                target,
                order: o.order,
            });
        }

        let group_by = select
            .group_by
            .iter()
            .map(|g| materialize_expr(vreader, g))
            .collect::<Result<Vec<_>>>()?;

        let resolved = SelectStmt {
            ctes: Vec::new(),
            distinct: select.distinct,
            items,
            from,
            joins,
            filter,
            group_by,
            having,
            order_by,
            limit: select.limit,
            offset: select.offset,
        };

        super::exec_select_core(vreader, &resolved)
    })();
    vreader.by_name = saved_names;
    res
}

/// A select that only passes the rows of its one CTE or derived table through (its columns
/// by name, an order, a limit and an offset) as one query: the inner one with the outer's
/// order, limit and offset, and the output columns to take of its result.
struct PassThrough {
    query: SelectStmt,
    /// `(position in the query's result, output name)`; `None`: the result as it is.
    columns: Option<Vec<(usize, String)>>,
}

/// Returns `true` if `expr` contains any aggregate call (`COUNT`, `SUM`, `MIN`, `MAX`, `AVG`).
fn expr_has_agg(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Agg { .. } => true,
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_agg(a) || expr_has_agg(b),
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => expr_has_agg(a),
        SqlExpr::Like { expr, pattern, .. } => expr_has_agg(expr) || expr_has_agg(pattern),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_agg)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_agg(w) || expr_has_agg(t))
                || else_expr.as_deref().is_some_and(expr_has_agg)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_agg),
        SqlExpr::Cast { expr, .. } | SqlExpr::InSet { expr, .. } => expr_has_agg(expr),
        SqlExpr::InSubquery { .. } | SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) => false,
    }
}

fn item_has_agg(item: &SelectItem) -> bool {
    match item {
        SelectItem::Agg { .. } => true,
        SelectItem::Expr { expr, .. } => expr_has_agg(expr),
        SelectItem::Wildcard | SelectItem::Column { .. } => false,
    }
}

/// Rewrites every [`SqlExpr::Column`] inside `expr` via `resolve`, returning `None` if any
/// column cannot be resolved or if `expr` contains subqueries or aggregates.
fn rewrite_filter_expr(
    expr: &SqlExpr,
    resolve: &impl Fn(&ColRef) -> Option<SqlExpr>,
) -> Option<SqlExpr> {
    Some(match expr {
        SqlExpr::Column(c) => resolve(c)?,
        SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(rewrite_filter_expr(a, resolve)?),
            Box::new(rewrite_filter_expr(b, resolve)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(rewrite_filter_expr(a, resolve)?)),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(rewrite_filter_expr(a, resolve)?)),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rewrite_filter_expr(a, resolve)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            pattern: Box::new(rewrite_filter_expr(pattern, resolve)?),
            negated: *negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: match operand {
                Some(e) => Some(Box::new(rewrite_filter_expr(e, resolve)?)),
                None => None,
            },
            branches: branches
                .iter()
                .map(|(w, t)| {
                    Some((
                        rewrite_filter_expr(w, resolve)?,
                        rewrite_filter_expr(t, resolve)?,
                    ))
                })
                .collect::<Option<Vec<_>>>()?,
            else_expr: match else_expr {
                Some(e) => Some(Box::new(rewrite_filter_expr(e, resolve)?)),
                None => None,
            },
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_filter_expr(a, resolve))
                .collect::<Option<Vec<_>>>()?,
        },
        SqlExpr::Cast { expr, data_type } => SqlExpr::Cast {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            data_type: *data_type,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::Agg { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_) => return None,
    })
}

/// `select` as a [`PassThrough`], when it is one: the inner query filters, orders and limits
/// its own rows (a grouped aggregate pushes an outer `WHERE` into its `HAVING` and keeps the
/// first rows of its groups; an ungrouped inner select pushes an outer `WHERE` over plain
/// columns into its `WHERE`) and no materialized table is built. `None` leaves the statement
/// to columnar materialization.
fn pass_through(select: &SelectStmt) -> Option<PassThrough> {
    let from = select.from.as_ref()?;
    if !select.joins.is_empty()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || select.distinct
    {
        return None;
    }
    let (inner, renames) = match (select.ctes.as_slice(), &from.subquery) {
        ([], Some(sub)) => (sub.as_ref(), None),
        ([cte], None) if cte.name.eq_ignore_ascii_case(&from.name) => {
            (&cte.query, cte.columns.as_deref())
        }
        _ => return None,
    };
    if !inner.order_by.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || super::fts_pushdown::select_has_fts_expr(inner)
        || super::fts_pushdown::select_has_fts_expr(select)
    {
        return None;
    }
    if select.filter.is_some() && (inner.distinct || inner.from.is_none()) {
        return None;
    }
    // A reference of the outer select to the table: unqualified, or by its name or alias.
    let of_table = |col: &ColRef| {
        col.table.as_ref().is_none_or(|t| {
            t.eq_ignore_ascii_case(&from.name)
                || from
                    .alias
                    .as_ref()
                    .is_some_and(|a| t.eq_ignore_ascii_case(a))
        })
    };
    if !select.order_by.iter().all(|o| match &o.target {
        OrderTarget::Col(c) => of_table(c),
        _ => false,
    }) {
        return None;
    }
    let mut query = inner.clone();
    query.limit = select.limit;
    query.offset = select.offset;
    if select.filter.is_none()
        && matches!(select.items.as_slice(), [SelectItem::Wildcard])
        && renames.is_none()
    {
        // Every column under its own name: the order's names are the inner output's.
        query.order_by = select
            .order_by
            .iter()
            .map(|o| {
                let OrderTarget::Col(ref col) = o.target else {
                    unreachable!("checked Col above");
                };
                OrderItem {
                    target: OrderTarget::Col(ColRef {
                        table: None,
                        column: col.column.clone(),
                    }),
                    order: o.order,
                }
            })
            .collect();
        return Some(PassThrough {
            query,
            columns: None,
        });
    }
    // Per inner item its own output name, where the item states one.
    let own: Vec<Option<&str>> = inner
        .items
        .iter()
        .map(|item| match item {
            SelectItem::Wildcard => None,
            SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
            SelectItem::Agg { alias, .. } | SelectItem::Expr { alias, .. } => alias.as_deref(),
        })
        .collect();
    if inner
        .items
        .iter()
        .any(|item| matches!(item, SelectItem::Wildcard))
        || renames.is_some_and(|r| r.len() != own.len())
    {
        return None;
    }
    // The table's column names: the rename list's, else the items' own.
    let named: Vec<Option<&str>> = match renames {
        Some(r) => r.iter().map(|n| Some(n.as_str())).collect(),
        None => own.clone(),
    };
    let one = |names: &[Option<&str>], name: &str| -> Option<usize> {
        let mut at = names
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_some_and(|s| s.eq_ignore_ascii_case(name)));
        let (i, _) = at.next()?;
        at.next().is_none().then_some(i)
    };
    if let Some(outer_filter) = &select.filter {
        let inner_grouped = !inner.group_by.is_empty()
            || inner.having.is_some()
            || inner.items.iter().any(item_has_agg);
        let rewritten = rewrite_filter_expr(outer_filter, &|col| {
            if !of_table(col) {
                return None;
            }
            let i = one(&named, &col.column)?;
            match &inner.items[i] {
                SelectItem::Column { col: inner_col, .. } => {
                    Some(SqlExpr::Column(inner_col.clone()))
                }
                SelectItem::Agg { func, col: arg, .. } if inner_grouped => Some(SqlExpr::Agg {
                    func: *func,
                    arg: arg.clone().map(|c| Box::new(SqlExpr::Column(c))),
                }),
                SelectItem::Expr { expr, .. } if inner_grouped && !expr_has_subquery(expr) => {
                    Some(expr.clone())
                }
                _ => None,
            }
        })?;
        let target = if inner_grouped {
            &mut query.having
        } else {
            &mut query.filter
        };
        *target = Some(match target.take() {
            None => rewritten,
            Some(prev) => SqlExpr::And(Box::new(prev), Box::new(rewritten)),
        });
    }
    if matches!(select.items.as_slice(), [SelectItem::Wildcard]) && renames.is_none() {
        query.order_by = select
            .order_by
            .iter()
            .map(|o| {
                let OrderTarget::Col(ref col) = o.target else {
                    unreachable!("checked Col above");
                };
                OrderItem {
                    target: OrderTarget::Col(ColRef {
                        table: None,
                        column: col.column.clone(),
                    }),
                    order: o.order,
                }
            })
            .collect();
        return Some(PassThrough {
            query,
            columns: None,
        });
    }
    let columns: Vec<(usize, String)> = match select.items.as_slice() {
        [SelectItem::Wildcard] => named
            .iter()
            .enumerate()
            .map(|(i, n)| Some((i, (*n)?.to_owned())))
            .collect::<Option<_>>()?,
        items => items
            .iter()
            .map(|item| {
                let SelectItem::Column { col, alias } = item else {
                    return None;
                };
                if !of_table(col) {
                    return None;
                }
                let i = one(&named, &col.column)?;
                Some((i, alias.clone().unwrap_or_else(|| col.column.clone())))
            })
            .collect::<Option<_>>()?,
    };
    // An order key names one output column of the outer select (or an inner column): rewrite to
    // the inner item's own name.
    let outputs: Vec<Option<&str>> = columns.iter().map(|(_, n)| Some(n.as_str())).collect();
    query.order_by = select
        .order_by
        .iter()
        .map(|o| {
            let OrderTarget::Col(ref col) = o.target else {
                unreachable!("checked Col above");
            };
            let i = match one(&outputs, &col.column) {
                Some(out_i) => columns[out_i].0,
                None => one(&named, &col.column)?,
            };
            let name = own[i]?;
            one(&own, name)?;
            Some(OrderItem {
                target: OrderTarget::Col(ColRef {
                    table: None,
                    column: name.to_owned(),
                }),
                order: o.order,
            })
        })
        .collect::<Option<_>>()?;
    Some(PassThrough {
        query,
        columns: Some(columns),
    })
}

/// Rewrites every [`SqlExpr::Column`] inside `expr` via `resolve`, including inside aggregate
/// arguments, returning `None` if any column cannot be resolved or if `expr` contains subqueries.
fn rewrite_outer_expr(
    expr: &SqlExpr,
    resolve: &impl Fn(&ColRef) -> Option<SqlExpr>,
    allow_aggs: bool,
) -> Option<SqlExpr> {
    Some(match expr {
        SqlExpr::Column(c) => resolve(c)?,
        SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Agg { func, arg } => {
            if !allow_aggs {
                return None;
            }
            SqlExpr::Agg {
                func: *func,
                arg: match arg {
                    Some(a) => Some(Box::new(rewrite_outer_expr(a, resolve, false)?)),
                    None => None,
                },
            }
        }
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?),
            Box::new(rewrite_outer_expr(b, resolve, allow_aggs)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?)),
        SqlExpr::IsNull(a) => {
            SqlExpr::IsNull(Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?))
        }
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rewrite_outer_expr(a, resolve, allow_aggs)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            pattern: Box::new(rewrite_outer_expr(pattern, resolve, allow_aggs)?),
            negated: *negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: match operand {
                Some(e) => Some(Box::new(rewrite_outer_expr(e, resolve, allow_aggs)?)),
                None => None,
            },
            branches: branches
                .iter()
                .map(|(w, t)| {
                    Some((
                        rewrite_outer_expr(w, resolve, allow_aggs)?,
                        rewrite_outer_expr(t, resolve, allow_aggs)?,
                    ))
                })
                .collect::<Option<Vec<_>>>()?,
            else_expr: match else_expr {
                Some(e) => Some(Box::new(rewrite_outer_expr(e, resolve, allow_aggs)?)),
                None => None,
            },
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_outer_expr(a, resolve, allow_aggs))
                .collect::<Option<Vec<_>>>()?,
        },
        SqlExpr::Cast { expr, data_type } => SqlExpr::Cast {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            data_type: *data_type,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::InSubquery { .. } | SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) => {
            return None;
        }
    })
}

/// Flattens a simple ungrouped, non-distinct, unlimited derived table (or single-use CTE) into its
/// outer `SELECT` — including when the outer query performs `GROUP BY`, aggregation, `HAVING`,
/// `ORDER BY`, `LIMIT`, or `DISTINCT` — eliminating temporary virtual-table materialization.
fn flatten_derived_select(select: &SelectStmt) -> Option<SelectStmt> {
    let from = select.from.as_ref()?;
    if !select.joins.is_empty() {
        return None;
    }
    let (inner, renames) = match (select.ctes.as_slice(), &from.subquery) {
        ([], Some(sub)) => (sub.as_ref(), None),
        ([cte], None) if cte.name.eq_ignore_ascii_case(&from.name) => {
            (&cte.query, cte.columns.as_deref())
        }
        _ => return None,
    };
    if inner.from.is_none()
        || !inner.ctes.is_empty()
        || !inner.group_by.is_empty()
        || inner.having.is_some()
        || inner.distinct
        || !inner.order_by.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || inner.items.iter().any(item_has_agg)
        || select_has_subqueries(inner)
        || super::fts_pushdown::select_has_fts_expr(inner)
        || super::fts_pushdown::select_has_fts_expr(select)
    {
        return None;
    }
    if renames.is_some_and(|r| r.len() != inner.items.len()) {
        return None;
    }

    // Build unambiguous map: inner output column name -> inner expression.
    let mut inner_cols: Vec<(&str, SqlExpr)> = Vec::with_capacity(inner.items.len());
    for (i, item) in inner.items.iter().enumerate() {
        let expr = match item {
            SelectItem::Column { col, .. } => SqlExpr::Column(col.clone()),
            SelectItem::Expr { expr, .. } => expr.clone(),
            SelectItem::Wildcard | SelectItem::Agg { .. } => return None,
        };
        let name: &str = match renames {
            Some(r) => r[i].as_str(),
            None => match item {
                SelectItem::Column { col, alias } => alias.as_deref().unwrap_or(&col.column),
                SelectItem::Expr { alias: Some(a), .. } => a.as_str(),
                _ => return None,
            },
        };
        if inner_cols
            .iter()
            .any(|(prev, _)| prev.eq_ignore_ascii_case(name))
        {
            return None;
        }
        inner_cols.push((name, expr));
    }

    let of_table = |col: &ColRef| {
        col.table.as_ref().is_none_or(|t| {
            t.eq_ignore_ascii_case(&from.name)
                || from
                    .alias
                    .as_ref()
                    .is_some_and(|a| t.eq_ignore_ascii_case(a))
        })
    };
    let resolve_inner = |col: &ColRef| -> Option<SqlExpr> {
        if !of_table(col) {
            return None;
        }
        inner_cols
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&col.column))
            .map(|(_, e)| e.clone())
    };

    // Collect outer output names for alias resolution in GROUP BY / HAVING / ORDER BY.
    let outer_aliases: Vec<Option<&str>> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
            SelectItem::Agg { alias, .. } | SelectItem::Expr { alias, .. } => alias.as_deref(),
            SelectItem::Wildcard => None,
        })
        .collect();
    let is_unique_outer_alias = |name: &str| {
        outer_aliases
            .iter()
            .filter(|a| a.is_some_and(|s| s.eq_ignore_ascii_case(name)))
            .count()
            == 1
    };

    // Rewrite outer SELECT items while preserving output names.
    let mut items = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard => return None,
            SelectItem::Column { col, alias } => {
                let resolved = resolve_inner(col)?;
                let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                match resolved {
                    SqlExpr::Column(inner_col) => {
                        let keep_alias = if alias.is_some()
                            || !inner_col.column.eq_ignore_ascii_case(&out_name)
                        {
                            Some(out_name)
                        } else {
                            None
                        };
                        items.push(SelectItem::Column {
                            col: inner_col,
                            alias: keep_alias,
                        });
                    }
                    other => items.push(SelectItem::Expr {
                        expr: other,
                        alias: Some(out_name),
                    }),
                }
            }
            SelectItem::Agg { func, col, alias } => match col {
                None => items.push(SelectItem::Agg {
                    func: *func,
                    col: None,
                    alias: alias.clone(),
                }),
                Some(c) => {
                    let resolved = resolve_inner(c)?;
                    let default_alias = alias
                        .clone()
                        .or_else(|| Some(func.output_name(Some(&c.column))));
                    match resolved {
                        SqlExpr::Column(inner_col) => items.push(SelectItem::Agg {
                            func: *func,
                            col: Some(inner_col),
                            alias: default_alias,
                        }),
                        other => items.push(SelectItem::Expr {
                            expr: SqlExpr::Agg {
                                func: *func,
                                arg: Some(Box::new(other)),
                            },
                            alias: default_alias,
                        }),
                    }
                }
            },
            SelectItem::Expr { expr, alias } => {
                let rewritten = rewrite_outer_expr(expr, &resolve_inner, true)?;
                items.push(SelectItem::Expr {
                    expr: rewritten,
                    alias: alias.clone(),
                });
            }
        }
    }

    // Rewrite outer WHERE and combine with inner WHERE.
    let outer_filter = match &select.filter {
        Some(f) => Some(rewrite_outer_expr(f, &resolve_inner, false)?),
        None => None,
    };
    let filter = match (inner.filter.clone(), outer_filter) {
        (Some(a), Some(b)) => Some(SqlExpr::And(Box::new(a), Box::new(b))),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    // Rewrite GROUP BY: inner columns rewrite to their expressions; unqualified outer aliases not
    // in `inner` stay intact for `expand_group_by_aliases`.
    let resolve_group_or_having = |col: &ColRef| -> Option<SqlExpr> {
        if let Some(e) = resolve_inner(col) {
            return Some(e);
        }
        if col.table.is_none() && is_unique_outer_alias(&col.column) {
            return Some(SqlExpr::Column(col.clone()));
        }
        None
    };
    let group_by = select
        .group_by
        .iter()
        .map(|g| rewrite_outer_expr(g, &resolve_group_or_having, false))
        .collect::<Option<Vec<_>>>()?;

    let having = match &select.having {
        Some(h) => {
            // If an unqualified column in HAVING collides between an outer aggregate alias and an
            // inner column, leave it to materialization so alias precedence stays exact.
            let resolve_having = |col: &ColRef| -> Option<SqlExpr> {
                let in_inner = resolve_inner(col);
                let in_outer = col.table.is_none() && is_unique_outer_alias(&col.column);
                match (in_inner, in_outer) {
                    (Some(_), true) => None,
                    (Some(e), false) => Some(e),
                    (None, true) => Some(SqlExpr::Column(col.clone())),
                    (None, false) => None,
                }
            };
            Some(rewrite_outer_expr(h, &resolve_having, true)?)
        }
        None => None,
    };

    let mut order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        let target = match &o.target {
            OrderTarget::Ordinal(n) => OrderTarget::Ordinal(*n),
            OrderTarget::Col(c) => {
                if c.table.is_none() && is_unique_outer_alias(&c.column) {
                    OrderTarget::Col(c.clone())
                } else {
                    match resolve_inner(c)? {
                        SqlExpr::Column(inner_col) => OrderTarget::Col(inner_col),
                        other => OrderTarget::Expr(other),
                    }
                }
            }
            OrderTarget::Agg { func, col } => match col {
                None => OrderTarget::Agg {
                    func: *func,
                    col: None,
                },
                Some(c) => match resolve_inner(c)? {
                    SqlExpr::Column(inner_col) => OrderTarget::Agg {
                        func: *func,
                        col: Some(inner_col),
                    },
                    other => OrderTarget::Expr(SqlExpr::Agg {
                        func: *func,
                        arg: Some(Box::new(other)),
                    }),
                },
            },
            OrderTarget::Expr(e) => OrderTarget::Expr(rewrite_outer_expr(e, &resolve_inner, true)?),
        };
        order_by.push(OrderItem {
            target,
            order: o.order,
        });
    }

    Some(SelectStmt {
        ctes: Vec::new(),
        distinct: select.distinct,
        items,
        from: inner.from.clone(),
        joins: inner.joins.clone(),
        filter,
        group_by,
        having,
        order_by,
        limit: select.limit,
        offset: select.offset,
    })
}

/// The `columns` (`(position, name)`) of `rs`.
fn projected(rs: ResultSet, columns: &[(usize, String)]) -> ResultSet {
    let schema = columns
        .iter()
        .map(|(i, name)| (name.clone(), rs.columns()[*i].1))
        .collect();
    let batches = rs
        .batches()
        .iter()
        .map(|b| {
            rizzdb_core::ResultBatch::new(
                columns
                    .iter()
                    .map(|(i, _)| b.columns()[*i].clone())
                    .collect(),
            )
        })
        .collect();
    ResultSet::new(schema, batches)
}

fn materialize_table_ref<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    tr: &TableRef,
) -> Result<TableRef> {
    let Some(sub) = &tr.subquery else {
        return Ok(tr.clone());
    };
    let rs = exec_in_virtual(vreader, sub)?;
    vreader.register(&tr.name, None, rs)?;
    Ok(TableRef {
        name: tr.name.clone(),
        alias: tr.alias.clone(),
        subquery: None,
    })
}

fn materialize_expr<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    expr: &SqlExpr,
) -> Result<SqlExpr> {
    Ok(match expr {
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg
                .as_deref()
                .map(|a| materialize_expr(vreader, a).map(Box::new))
                .transpose()?,
        },
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(materialize_expr(vreader, a)?)),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(materialize_expr(vreader, a)?)),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(materialize_expr(vreader, expr)?),
            pattern: Box::new(materialize_expr(vreader, pattern)?),
            negated: *negated,
        },
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(materialize_expr(vreader, a)?),
            Box::new(materialize_expr(vreader, b)?),
        ),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(materialize_expr(vreader, a)?)),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand
                .as_deref()
                .map(|e| materialize_expr(vreader, e).map(Box::new))
                .transpose()?,
            branches: branches
                .iter()
                .map(|(w, t)| Ok((materialize_expr(vreader, w)?, materialize_expr(vreader, t)?)))
                .collect::<Result<Vec<_>>>()?,
            else_expr: else_expr
                .as_deref()
                .map(|e| materialize_expr(vreader, e).map(Box::new))
                .transpose()?,
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| materialize_expr(vreader, a))
                .collect::<Result<Vec<_>>>()?,
        },
        SqlExpr::Cast { expr, data_type } => SqlExpr::Cast {
            expr: Box::new(materialize_expr(vreader, expr)?),
            data_type: *data_type,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(materialize_expr(vreader, expr)?),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let lhs = materialize_expr(vreader, expr)?;
            let rs = exec_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "IN subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            let col_dt = rs.columns()[0].1;
            let mut set = super::parser::InValueSet::new(if rs.row_count() > 0 {
                Some(col_dt)
            } else {
                None
            });
            let metered = crate::budget::metered();
            let mut pending_bytes = 0usize;
            for rb in rs.batches() {
                crate::budget::check_cancel()?;
                let col = &rb.columns()[0];
                for i in 0..rb.len() {
                    if i & 0x3ff == 0 {
                        crate::budget::check_cancel()?;
                    }
                    let val = col.get(i);
                    let approx = if metered {
                        crate::budget::value_bytes(&val) * 2 + 16
                    } else {
                        0
                    };
                    if set.insert(val) && metered {
                        pending_bytes += approx;
                        if pending_bytes >= 64 * 1024 {
                            crate::budget::charge_checked(pending_bytes)?;
                            pending_bytes = 0;
                        }
                    }
                }
            }
            if metered && pending_bytes > 0 {
                crate::budget::charge_checked(pending_bytes)?;
            }
            SqlExpr::InSet {
                expr: Box::new(lhs),
                values: std::sync::Arc::new(set),
                negated: *negated,
            }
        }
        SqlExpr::Exists { subquery, negated } => {
            let mut sub = (**subquery).clone();
            if sub.limit.is_none() && sub.offset.is_none() {
                sub.limit = Some(1);
            }
            let rs = exec_in_virtual(vreader, &sub)?;
            let exists = !rs.to_rows().is_empty();
            SqlExpr::Literal(Value::Bool(exists ^ *negated))
        }
        SqlExpr::ScalarSubquery(subquery) => {
            let rs = exec_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "scalar subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            let rows = rs.to_rows();
            match rows.len() {
                0 => SqlExpr::Literal(Value::Null),
                1 => SqlExpr::Literal(
                    rows.into_iter()
                        .next()
                        .expect("single row")
                        .into_iter()
                        .next()
                        .expect("single column"),
                ),
                _ => return Err(invalid("scalar subquery returned more than one row")),
            }
        }
    })
}
