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
        || !select.unions.is_empty()
        || select
            .from
            .as_ref()
            .is_some_and(|t| t.subquery.is_some() || t.table_func.is_some())
        || select.joins.iter().any(|j| {
            j.table.subquery.is_some()
                || j.table.table_func.is_some()
                || j.on.as_ref().is_some_and(expr_has_subquery)
        })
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
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
}

pub(crate) fn expr_has_subquery(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => true,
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
        self.register_inner(name, name, rename_cols, rs)
    }

    /// Registers a materialized derived table or table function under a fresh internal synthetic
    /// name so its SQL alias never shadows sibling base tables, CTEs, or subqueries in `by_name`.
    fn register_derived(
        &mut self,
        display_name: &str,
        rename_cols: Option<&[String]>,
        rs: ResultSet,
    ) -> Result<String> {
        let synth = format!("__rizzdb_derived_{}", self.next_id);
        self.register_inner(&synth, display_name, rename_cols, rs)?;
        Ok(synth)
    }

    fn register_inner(
        &mut self,
        lookup_name: &str,
        display_name: &str,
        rename_cols: Option<&[String]>,
        rs: ResultSet,
    ) -> Result<()> {
        let meta = rs.columns();
        if meta.len() > rizzdb_sql::MAX_COLUMNS {
            return Err(invalid(format!(
                "query exceeds maximum column limit of {}",
                rizzdb_sql::MAX_COLUMNS
            )));
        }
        if let Some(cols) = rename_cols
            && cols.len() != meta.len()
        {
            return Err(invalid(format!(
                "CTE {display_name:?} specifies {} column names, but query returns {} columns",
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
            name: display_name.to_owned(),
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
        // ADR-0058: unquoted identifiers are already lowercased by the parser while quoted
        // identifiers preserve exact case; match `Catalog::table_by_name` case-sensitively.
        self.by_name.insert(lookup_name.to_owned(), id);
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
        if let Some(&id) = self.by_name.get(name) {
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

    fn live_tables(&self) -> Vec<TableDef> {
        self.inner.live_tables()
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

    fn scan_range_chunks(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        on_chunk: &mut dyn FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    ) -> Result<()> {
        if self.by_id.contains_key(&t) {
            return Ok(());
        }
        self.inner.scan_range_chunks(t, range, limit_hint, on_chunk)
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

    fn fts_rank_scored(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::RoaringBitmap>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner.fts_rank_scored(index, query, within, limit)
    }

    fn fts_rank_scored_with_ties(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::RoaringBitmap>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner
            .fts_rank_scored_with_ties(index, query, within, limit)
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
                    if let Err(e) = crate::budget::check_cancel() {
                        return Some(Err(e));
                    }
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

/// Executes `select` with an additional virtual table `vtable_name` registered alongside `reader`'s
/// real tables (used by keyless DML filter evaluation to carry `RowId`s through full SQL filtering).
pub(super) fn exec_select_with_virtual_table(
    reader: &impl Reader,
    vtable_name: &str,
    vtable_rows: ResultSet,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let mut vreader = VirtualReader::new(reader);
    vreader.register(vtable_name, None, vtable_rows)?;
    exec_in_virtual(&mut vreader, select)
}

fn exec_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let lowered = super::lower_limit_offset(select)?;
    let select = lowered.as_ref().unwrap_or(select);
    if !select_has_subqueries(select) {
        return super::exec_select_core(vreader, select);
    }
    if select.unions.is_empty() {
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
    }
    let saved_names = vreader.by_name.clone();
    let res = (|| {
        // 1. Materialize WITH CTEs in order (later CTEs can reference earlier ones).
        for cte in &select.ctes {
            let rs = exec_in_virtual(vreader, &cte.query)?;
            vreader.register(&cte.name, cte.columns.as_deref(), rs)?;
        }

        // 1b. Execute UNION [ALL] branches if present.
        if !select.unions.is_empty() {
            return exec_union_in_virtual(vreader, select);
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

        // 2b. If any expression subquery references columns from the outer FROM/JOIN scope,
        // evaluate it per outer row and execute the outer projection/order/limit over the result.
        if let Some(ref outer_from) = from
            && let Some(rs) = try_exec_correlated(vreader, select, outer_from, &joins)?
        {
            return Ok(rs);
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

        let (limit, offset) = resolve_limit_offset_in_virtual(vreader, select)?;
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
            limit,
            offset,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };

        super::exec_select_core(vreader, &resolved)
    })();
    vreader.by_name = saved_names;
    res
}

fn resolve_limit_offset_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<(Option<usize>, Option<usize>)> {
    let limit = if let Some(le) = &select.limit_expr {
        let mat = materialize_expr(vreader, le)?;
        super::eval_limit_offset_expr(&mat, &[], "LIMIT")?
    } else {
        select.limit
    };
    let offset = if let Some(oe) = &select.offset_expr {
        let mat = materialize_expr(vreader, oe)?;
        super::eval_limit_offset_expr(&mat, &[], "OFFSET")?
    } else {
        select.offset
    };
    Ok((limit, offset))
}

fn exec_union_in_virtual<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
) -> Result<ResultSet> {
    let first_branch = SelectStmt {
        ctes: Vec::new(),
        distinct: select.distinct,
        items: select.items.clone(),
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: select.filter.clone(),
        group_by: select.group_by.clone(),
        having: select.having.clone(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let metered = crate::budget::metered();
    let mut union_guard = crate::budget::BudgetGuard::new();
    let first_rs = exec_in_virtual(vreader, &first_branch)?;
    if metered {
        union_guard.reserve(crate::budget::result_rows_bytes(&first_rs))?;
    }
    let is_untyped_null_col = |stmt: &SelectStmt, rows: &[Vec<Value>], ci: usize| -> bool {
        matches!(
            stmt.items.get(ci),
            Some(SelectItem::Expr {
                expr: SqlExpr::Literal(Value::Null),
                ..
            })
        ) && (stmt.unions.is_empty()
            || rows
                .iter()
                .all(|row| matches!(row.get(ci), Some(Value::Null) | None)))
    };
    let mut schema = first_rs.columns().to_vec();
    let first_rows = first_rs.to_rows();
    let mut col_untyped: Vec<bool> = (0..schema.len())
        .map(|ci| is_untyped_null_col(&first_branch, &first_rows, ci))
        .collect();
    let mut branches: Vec<(bool, Vec<Vec<Value>>)> = Vec::with_capacity(1 + select.unions.len());
    branches.push((true, first_rows));

    for (all, branch) in &select.unions {
        crate::budget::check_cancel()?;
        let br_rs = exec_in_virtual(vreader, branch)?;
        if br_rs.columns().len() != schema.len() {
            return Err(invalid(format!(
                "each UNION query must have the same number of columns ({} vs {})",
                schema.len(),
                br_rs.columns().len()
            )));
        }
        if metered {
            union_guard.reserve(crate::budget::result_rows_bytes(&br_rs))?;
        }
        let br_cols = br_rs.columns().to_vec();
        let br_rows = br_rs.to_rows();
        for (ci, (dst, (_, src_ty))) in schema.iter_mut().zip(br_cols.iter()).enumerate() {
            let br_untyped = is_untyped_null_col(branch, &br_rows, ci);
            if br_untyped {
                continue;
            }
            if col_untyped[ci] {
                dst.1 = *src_ty;
                col_untyped[ci] = false;
            } else if dst.1 != *src_ty {
                dst.1 = dst.1.common_type(*src_ty).ok_or_else(|| {
                    invalid(format!(
                        "UNION types {:?} and {:?} cannot be matched",
                        dst.1, *src_ty
                    ))
                })?;
            }
        }
        branches.push((*all, br_rows));
    }

    // Coerce values in every branch to the unified column types BEFORE deduplication so
    // `SELECT 1 UNION SELECT 1.0`, `SELECT 1.0 UNION SELECT 1.00`, and `DATE UNION TIMESTAMP`
    // collapse equal values. Propagate coercion errors instead of leaving mismatched values.
    for (_, br_rows) in &mut branches {
        for (row_idx, row) in br_rows.iter_mut().enumerate() {
            if (row_idx & 1023) == 0 {
                crate::budget::check_cancel()?;
            }
            for (val, (_, ty)) in row.iter_mut().zip(&schema) {
                if !matches!(val, Value::Null) && !ty.admits(val) {
                    let coerced = val.clone().coerce_to_type(*ty)?;
                    if !ty.admits(&coerced) {
                        return Err(invalid(format!("UNION value cannot be coerced to {ty:?}")));
                    }
                    *val = coerced;
                }
            }
        }
    }

    // Find the last non-ALL `UNION` boundary: every row at or before that branch must be
    // deduplicated once into a single `GroupTable`, while trailing `UNION ALL` branches append
    // directly (matching SQL left-associative `UNION` / `UNION ALL` precedence in O(total rows)).
    let last_distinct_idx = branches.iter().rposition(|(all, _)| !*all);
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut table = crate::kernels::GroupTable::default();
    for (b_idx, (_, br_rows)) in branches.into_iter().enumerate() {
        let dedup_this = last_distinct_idx.is_some_and(|last| b_idx <= last);
        if dedup_this {
            for (r_idx, row) in br_rows.into_iter().enumerate() {
                if (r_idx & 1023) == 0 {
                    crate::budget::check_cancel()?;
                }
                let h = super::sql_row_hash(&row);
                if table
                    .find(h, |i| super::sql_row_eq(&rows[i], &row))
                    .is_none()
                {
                    let idx = table.insert(h) as usize;
                    debug_assert_eq!(idx, rows.len());
                    rows.push(row);
                }
            }
        } else {
            rows.extend(br_rows);
        }
    }

    if !select.order_by.is_empty() {
        let mut keys: Vec<(usize, crate::Order)> = Vec::with_capacity(select.order_by.len());
        for o in &select.order_by {
            let idx =
                match &o.target {
                    OrderTarget::Ordinal(pos) => {
                        if *pos == 0 || *pos > schema.len() {
                            return Err(invalid(format!(
                                "ORDER BY position {pos} is not in select list"
                            )));
                        }
                        pos - 1
                    }
                    OrderTarget::Col(c) => schema
                        .iter()
                        .position(|(n, _)| *n == c.column)
                        .ok_or_else(|| Error::UnknownColumnName {
                            name: c.column.clone(),
                        })?,
                    _ => {
                        return Err(invalid(
                            "UNION ORDER BY supports column names and ordinal positions",
                        ));
                    }
                };
            keys.push((idx, o.order));
        }
        rows.sort_by(|a, b| {
            for &(idx, order) in &keys {
                let ord = order.cmp_values(&a[idx], &b[idx]);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
    }

    let (limit, offset) = resolve_limit_offset_in_virtual(vreader, select)?;
    let offset = offset.unwrap_or(0);
    if offset > 0 {
        if offset >= rows.len() {
            rows.clear();
        } else {
            rows.drain(..offset);
        }
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }

    Ok(ResultSet::from_rows(schema, rows))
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
        SqlExpr::Func { name, args } => {
            name == "STRING_AGG" || name == "STRING_AGG_DISTINCT" || args.iter().any(expr_has_agg)
        }
        SqlExpr::Cast { expr, .. } | SqlExpr::InSet { expr, .. } => expr_has_agg(expr),
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
    }
}

fn item_has_agg(item: &SelectItem) -> bool {
    match item {
        SelectItem::Agg { .. } => true,
        SelectItem::Expr { expr, .. } => expr_has_agg(expr),
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) | SelectItem::Column { .. } => {
            false
        }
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
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(rewrite_filter_expr(expr, resolve)?),
            data_type: *data_type,
            bound: *bound,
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
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => return None,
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
        || from.table_func.is_some()
        || from.with_ordinality
        || !from.column_aliases.is_empty()
    {
        return None;
    }
    let (inner, renames) = match (select.ctes.as_slice(), &from.subquery) {
        ([], Some(sub)) => (sub.as_ref(), None),
        ([cte], None) if cte.name == from.name => (&cte.query, cte.columns.as_deref()),
        _ => return None,
    };
    if !inner.order_by.is_empty()
        || !inner.unions.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || inner.limit_expr.is_some()
        || inner.offset_expr.is_some()
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
        || super::fts_pushdown::select_has_fts_expr(inner)
        || super::fts_pushdown::select_has_fts_expr(select)
    {
        return None;
    }
    if select.filter.is_some() && (inner.distinct || inner.from.is_none()) {
        return None;
    }
    // A reference of the outer select to the table: unqualified, or by its effective alias/name.
    let of_table = |col: &ColRef| {
        let qual = from.alias.as_deref().unwrap_or(&from.name);
        col.table.as_deref().is_none_or(|t| t == qual)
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
        && (select.order_by.is_empty() || matches!(inner.items.as_slice(), [SelectItem::Wildcard]))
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
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
            SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
            SelectItem::Agg { alias, .. } | SelectItem::Expr { alias, .. } => alias.as_deref(),
        })
        .collect();
    if inner.items.iter().any(|item| {
        matches!(
            item,
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)
        )
    }) || renames.is_some_and(|r| r.len() != own.len())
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
            .filter(|(_, n)| n.is_some_and(|s| s == name));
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
                // Only push ORDER BY when the column is actually exposed by the inner SELECT list.
                let i = one(&named, &col.column)?;
                Some(OrderItem {
                    target: OrderTarget::Ordinal(i + 1),
                    order: o.order,
                })
            })
            .collect::<Option<_>>()?;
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
    // the inner item's own name. Reject ambiguous duplicate output names so materialization
    // reports the ambiguity error instead of silently falling back to an inner column.
    let outputs: Vec<Option<&str>> = columns.iter().map(|(_, n)| Some(n.as_str())).collect();
    query.order_by = select
        .order_by
        .iter()
        .map(|o| {
            let OrderTarget::Col(ref col) = o.target else {
                unreachable!("checked Col above");
            };
            let i = if col.table.is_none() {
                let output_matches = outputs
                    .iter()
                    .filter(|n| n.is_some_and(|s| s.eq_ignore_ascii_case(&col.column)))
                    .count();
                if output_matches > 1 {
                    return None;
                }
                match one(&outputs, &col.column) {
                    Some(out_i) => columns[out_i].0,
                    None => one(&named, &col.column)?,
                }
            } else {
                one(&named, &col.column)?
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
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(rewrite_outer_expr(expr, resolve, allow_aggs)?),
            data_type: *data_type,
            bound: *bound,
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
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            return None;
        }
    })
}

/// Flattens a simple ungrouped, non-distinct, unlimited derived table (or single-use CTE) into its
/// outer `SELECT` — including when the outer query performs `GROUP BY`, aggregation, `HAVING`,
/// `ORDER BY`, `LIMIT`, or `DISTINCT` — eliminating temporary virtual-table materialization.
fn flatten_derived_select(select: &SelectStmt) -> Option<SelectStmt> {
    let from = select.from.as_ref()?;
    if !select.joins.is_empty()
        || from.table_func.is_some()
        || from.with_ordinality
        || !from.column_aliases.is_empty()
    {
        return None;
    }
    let (inner, renames) = match (select.ctes.as_slice(), &from.subquery) {
        ([], Some(sub)) => (sub.as_ref(), None),
        ([cte], None) if cte.name == from.name => (&cte.query, cte.columns.as_deref()),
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
        || inner.limit_expr.is_some()
        || inner.offset_expr.is_some()
        || select.limit_expr.is_some()
        || select.offset_expr.is_some()
        || !inner.unions.is_empty()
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
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) | SelectItem::Agg { .. } => {
                return None;
            }
        };
        let name: &str = match renames {
            Some(r) => r[i].as_str(),
            None => match item {
                SelectItem::Column { col, alias } => alias.as_deref().unwrap_or(&col.column),
                SelectItem::Expr { alias: Some(a), .. } => a.as_str(),
                _ => return None,
            },
        };
        if inner_cols.iter().any(|(prev, _)| *prev == name) {
            return None;
        }
        inner_cols.push((name, expr));
    }

    let of_table = |col: &ColRef| {
        let qual = from.alias.as_deref().unwrap_or(&from.name);
        col.table.as_deref().is_none_or(|t| t == qual)
    };
    let resolve_inner = |col: &ColRef| -> Option<SqlExpr> {
        if !of_table(col) {
            return None;
        }
        inner_cols
            .iter()
            .find(|(n, _)| *n == col.column)
            .map(|(_, e)| e.clone())
    };

    // Collect outer output names for alias resolution in GROUP BY / HAVING / ORDER BY.
    let outer_aliases: Vec<Option<&str>> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
            SelectItem::Agg { alias, .. } | SelectItem::Expr { alias, .. } => alias.as_deref(),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
        })
        .collect();
    let count_outer_alias = |name: &str| {
        outer_aliases
            .iter()
            .filter(|a| a.is_some_and(|s| s == name))
            .count()
    };
    let inner_single_qual = if inner.joins.is_empty() {
        inner
            .from
            .as_ref()
            .map(|f| f.alias.clone().unwrap_or_else(|| f.name.clone()))
    } else {
        None
    };

    // Rewrite outer SELECT items while preserving output names.
    let mut items = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => return None,
            SelectItem::Column { col, alias } => {
                let resolved = resolve_inner(col)?;
                let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                match resolved {
                    SqlExpr::Column(inner_col) => {
                        let keep_alias = if alias.is_some() || inner_col.column != out_name {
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

    // Rewrite GROUP BY: only flatten when every identifier resolves to an exposed inner column.
    // Leaving an outer SELECT alias unexpanded would expose hidden/unprojected base-table columns
    // of the inner FROM/JOIN tables, which take precedence over output aliases in GROUP BY.
    let group_by = select
        .group_by
        .iter()
        .map(|g| rewrite_outer_expr(g, &resolve_inner, false))
        .collect::<Option<Vec<_>>>()?;

    // Rewrite HAVING: likewise bail out to materialization if HAVING references an outer SELECT
    // alias (or collides with one), because renamed base columns in GROUP BY take precedence over
    // output aliases in HAVING.
    let having = match &select.having {
        Some(h) => {
            let resolve_having = |col: &ColRef| -> Option<SqlExpr> {
                if col.table.is_none() && count_outer_alias(&col.column) > 0 {
                    return None;
                }
                resolve_inner(col)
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
                if c.table.is_none() {
                    let alias_hits = count_outer_alias(&c.column);
                    if alias_hits > 1 {
                        return None;
                    }
                    if alias_hits == 1 {
                        OrderTarget::Col(c.clone())
                    } else {
                        match resolve_inner(c)? {
                            SqlExpr::Column(mut inner_col) => {
                                if inner_col.table.is_none()
                                    && count_outer_alias(&inner_col.column) > 0
                                {
                                    inner_col.table = Some(inner_single_qual.clone()?);
                                }
                                OrderTarget::Col(inner_col)
                            }
                            other => OrderTarget::Expr(other),
                        }
                    }
                } else {
                    match resolve_inner(c)? {
                        SqlExpr::Column(mut inner_col) => {
                            if inner_col.table.is_none() && count_outer_alias(&inner_col.column) > 0
                            {
                                inner_col.table = Some(inner_single_qual.clone()?);
                            }
                            OrderTarget::Col(inner_col)
                        }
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
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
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

fn resolve_table_column_aliases(
    tr: &TableRef,
    cols: &[(String, rizzdb_core::DataType)],
) -> Result<Option<Vec<String>>> {
    if tr.column_aliases.is_empty() {
        return Ok(None);
    }
    if tr.column_aliases.len() > cols.len() {
        return Err(invalid(format!(
            "table {:?} has {} columns available but {} columns specified",
            table_ref_qualifier(tr),
            cols.len(),
            tr.column_aliases.len()
        )));
    }
    Ok(Some(
        cols.iter()
            .enumerate()
            .map(|(i, (name, _))| {
                tr.column_aliases
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| name.clone())
            })
            .collect(),
    ))
}

fn materialize_table_ref<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    tr: &TableRef,
) -> Result<TableRef> {
    if let Some((func_name, args)) = &tr.table_func {
        let rs = eval_table_func(vreader, func_name, args, &tr.name, tr.with_ordinality)?;
        let renames = resolve_table_column_aliases(tr, rs.columns())?;
        let exposed = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
        let synth = vreader.register_derived(&exposed, renames.as_deref(), rs)?;
        return Ok(TableRef {
            name: synth,
            alias: Some(exposed),
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        });
    }
    let Some(sub) = &tr.subquery else {
        return Ok(tr.clone());
    };
    let rs = exec_in_virtual(vreader, sub)?;
    let renames = resolve_table_column_aliases(tr, rs.columns())?;
    let exposed = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
    let synth = vreader.register_derived(&exposed, renames.as_deref(), rs)?;
    Ok(TableRef {
        name: synth,
        alias: Some(exposed),
        subquery: None,
        table_func: None,
        with_ordinality: false,
        column_aliases: Vec::new(),
    })
}

fn eval_table_func<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    func_name: &str,
    args: &[SqlExpr],
    col_name: &str,
    with_ordinality: bool,
) -> Result<ResultSet> {
    let make_schema = || {
        let mut s = vec![(col_name.to_owned(), rizzdb_core::DataType::Int64)];
        if with_ordinality {
            s.push(("ordinality".to_owned(), rizzdb_core::DataType::Int64));
        }
        s
    };
    match func_name {
        "GENERATE_SERIES" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("generate_series requires 2 or 3 arguments"));
            }
            let mut eval_arg = |a: &SqlExpr| -> Result<Value> {
                let mat = materialize_expr(vreader, a)?;
                super::expr_eval::eval_sql_expr(
                    &mat,
                    &|c| Err(invalid(format!("unknown column {:?}", c.column))),
                    &|_, _| Err(invalid("aggregate not allowed in generate_series")),
                )
            };
            let v_start = eval_arg(&args[0])?;
            let v_stop = eval_arg(&args[1])?;
            let v_step = if let Some(a2) = args.get(2) {
                eval_arg(a2)?
            } else {
                Value::Int64(1)
            };
            let (Value::Int64(start), Value::Int64(stop), Value::Int64(step)) =
                (v_start, v_stop, v_step)
            else {
                return Ok(ResultSet::from_rows(make_schema(), Vec::new()));
            };
            if step == 0 {
                return Err(invalid("step size cannot equal zero in generate_series"));
            }
            let mut rows = Vec::new();
            let mut cur = start;
            let mut ord = 1i64;
            let max_rows = 1_000_000usize;
            let metered = crate::budget::metered();
            let mut gen_guard = crate::budget::BudgetGuard::new();
            let mut pending_bytes = 0usize;
            while (step > 0 && cur <= stop) || (step < 0 && cur >= stop) {
                if (rows.len() & 1023) == 0 {
                    crate::budget::check_cancel()?;
                    if metered && pending_bytes > 0 {
                        gen_guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                if rows.len() >= max_rows {
                    return Err(invalid("generate_series exceeded row limit"));
                }
                if with_ordinality {
                    rows.push(vec![Value::Int64(cur), Value::Int64(ord)]);
                    ord = ord.saturating_add(1);
                } else {
                    rows.push(vec![Value::Int64(cur)]);
                }
                if metered {
                    pending_bytes =
                        pending_bytes.saturating_add(if with_ordinality { 96 } else { 64 });
                }
                let Some(next) = cur.checked_add(step) else {
                    break;
                };
                cur = next;
            }
            if metered && pending_bytes > 0 {
                gen_guard.reserve(pending_bytes)?;
            }
            Ok(ResultSet::from_rows(make_schema(), rows))
        }
        "PG_PARTITION_ANCESTORS" => Ok(ResultSet::from_rows(make_schema(), Vec::new())),
        other => Err(invalid(format!("unknown table function {other}"))),
    }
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
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(materialize_expr(vreader, expr)?),
            data_type: *data_type,
            bound: *bound,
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
                _ => {
                    return Err(Error::CardinalityViolation {
                        message: "more than one row returned by a subquery used as an expression"
                            .to_owned(),
                    });
                }
            }
        }
        SqlExpr::ArraySubquery(subquery) => {
            let rs = exec_in_virtual(vreader, subquery)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "subquery must return only one column, got {}",
                    rs.columns().len()
                )));
            }
            let mut vals = Vec::with_capacity(rs.row_count());
            for rb in rs.batches() {
                crate::budget::check_cancel()?;
                let col = &rb.columns()[0];
                for i in 0..rb.len() {
                    if (i & 255) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    vals.push(col.get(i));
                }
            }
            SqlExpr::Literal(super::expr_eval::format_pg_array_values(&vals)?)
        }
    })
}

fn table_ref_qualifier(tr: &TableRef) -> String {
    tr.alias.clone().unwrap_or_else(|| {
        tr.name
            .rsplit_once('.')
            .map_or_else(|| tr.name.clone(), |(_, tbl)| tbl.to_owned())
    })
}

fn table_ref_column_names<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    tr: &TableRef,
    local_ctes: &[(String, Vec<String>)],
    cap: usize,
) -> Vec<String> {
    let mut cols = Vec::new();
    if tr.table_func.is_some() {
        cols.push(table_ref_qualifier(tr));
        if tr.with_ordinality {
            cols.push("ordinality".to_owned());
        }
    } else if let Some(sub) = &tr.subquery {
        cols.extend(
            select_output_column_names(vreader, sub, local_ctes)
                .into_iter()
                .take(cap),
        );
    } else if let Some((_, cte_cols)) = local_ctes.iter().rev().find(|(n, _)| *n == tr.name) {
        cols.extend(cte_cols.iter().take(cap).cloned());
    } else if let Ok(tid) = vreader.table_id(&tr.name)
        && let Ok(def) = vreader.table_def(tid)
    {
        for (_, col) in def.live_columns() {
            if cols.len() >= cap {
                break;
            }
            cols.push(col.name.clone());
        }
    }
    for (i, alias) in tr.column_aliases.iter().enumerate() {
        if let Some(dst) = cols.get_mut(i) {
            *dst = alias.clone();
        }
    }
    cols.truncate(cap);
    cols
}

fn collect_scope_schema<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    from: &TableRef,
    joins: &[JoinClause],
) -> Result<Vec<(String, String, rizzdb_core::DataType)>> {
    let mut schema = Vec::new();
    let tid = vreader.table_id(&from.name)?;
    let def = vreader.table_def(tid)?;
    let q = table_ref_qualifier(from);
    for (_, col) in def.live_columns() {
        schema.push((q.clone(), col.name.clone(), col.data_type));
    }
    for jc in joins {
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            let rtid = vreader.table_id(&jc.table.name)?;
            let rdef = vreader.table_def(rtid)?;
            let rq = table_ref_qualifier(&jc.table);
            for (_, col) in rdef.live_columns() {
                if jc.natural && schema.iter().any(|(_, name, _)| *name == col.name) {
                    continue;
                }
                schema.push((rq.clone(), col.name.clone(), col.data_type));
            }
        }
    }
    Ok(schema)
}

fn select_output_column_names<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    select: &SelectStmt,
    local_ctes: &[(String, Vec<String>)],
) -> Vec<String> {
    let mut ctes = local_ctes.to_vec();
    for cte in &select.ctes {
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &ctes));
        ctes.push((cte.name.clone(), cols));
    }
    let cap = rizzdb_sql::MAX_COLUMNS + 1;
    let mut out = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        if out.len() >= cap {
            break;
        }
        match item {
            SelectItem::Wildcard => {
                let mut expand_tr = |tr: &TableRef| {
                    if out.len() >= cap {
                        return;
                    }
                    let rem = cap - out.len();
                    out.extend(table_ref_column_names(vreader, tr, &ctes, rem));
                };
                if let Some(f) = &select.from {
                    expand_tr(f);
                }
                for j in &select.joins {
                    expand_tr(&j.table);
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut expand_tr = |tr: &TableRef| {
                    if out.len() >= cap || table_ref_qualifier(tr) != *qual {
                        return;
                    }
                    let rem = cap - out.len();
                    out.extend(table_ref_column_names(vreader, tr, &ctes, rem));
                };
                if let Some(f) = &select.from {
                    expand_tr(f);
                }
                for j in &select.joins {
                    expand_tr(&j.table);
                }
            }
            SelectItem::Column { col, alias } => {
                out.push(alias.clone().unwrap_or_else(|| col.column.clone()));
            }
            SelectItem::Agg { func, alias, .. } => {
                out.push(
                    alias
                        .clone()
                        .unwrap_or_else(|| func.name().to_ascii_lowercase()),
                );
            }
            SelectItem::Expr { expr, alias } => {
                if let Some(a) = alias {
                    out.push(a.clone());
                } else if let SqlExpr::Column(c) = expr {
                    out.push(c.column.clone());
                } else {
                    out.push(format!("col_{i}"));
                }
            }
        }
    }
    out
}

fn inner_scope_tables<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
) -> (Vec<String>, Vec<String>) {
    let mut local_ctes: Vec<(String, Vec<String>)> = Vec::new();
    for cte in &sub.ctes {
        let cols = cte
            .columns
            .as_ref()
            .filter(|c| !c.is_empty())
            .cloned()
            .unwrap_or_else(|| select_output_column_names(vreader, &cte.query, &local_ctes));
        local_ctes.push((cte.name.clone(), cols));
    }
    let mut quals = Vec::new();
    let mut col_names = Vec::new();
    let cap = rizzdb_sql::MAX_COLUMNS + 1;
    let mut add_tr = |tr: &TableRef| {
        quals.push(table_ref_qualifier(tr));
        col_names.extend(table_ref_column_names(vreader, tr, &local_ctes, cap));
    };
    if let Some(f) = &sub.from {
        add_tr(f);
    }
    for j in &sub.joins {
        add_tr(&j.table);
    }
    (quals, col_names)
}

fn extend_inner_scope<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    parent_quals: &[String],
    parent_cols: &[String],
) -> (Vec<String>, Vec<String>) {
    let (sub_q, sub_c) = inner_scope_tables(vreader, sub);
    let mut quals = Vec::with_capacity(parent_quals.len() + sub_q.len());
    quals.extend_from_slice(parent_quals);
    quals.extend(sub_q);
    let mut cols = Vec::with_capacity(parent_cols.len() + sub_c.len());
    cols.extend_from_slice(parent_cols);
    cols.extend(sub_c);
    (quals, cols)
}

fn col_is_outer(
    col: &ColRef,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
) -> Option<usize> {
    if let Some(t) = &col.table {
        if inner_quals.iter().any(|iq| iq == t) {
            return None;
        }
        return outer_schema
            .iter()
            .position(|(q, n, _)| q == t && *n == col.column);
    }
    if inner_cols.contains(&col.column) {
        return None;
    }
    let matches: Vec<usize> = outer_schema
        .iter()
        .enumerate()
        .filter(|(_, (_, n, _))| *n == col.column)
        .map(|(i, _)| i)
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn expr_refs_outer<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
) -> bool {
    match expr {
        SqlExpr::Column(c) => col_is_outer(c, outer_schema, inner_quals, inner_cols).is_some(),
        SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| expr_refs_outer(vreader, a, outer_schema, inner_quals, inner_cols)),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_refs_outer(vreader, a, outer_schema, inner_quals, inner_cols)
                || expr_refs_outer(vreader, b, outer_schema, inner_quals, inner_cols)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            expr_refs_outer(vreader, a, outer_schema, inner_quals, inner_cols)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            expr_refs_outer(vreader, expr, outer_schema, inner_quals, inner_cols)
                || expr_refs_outer(vreader, pattern, outer_schema, inner_quals, inner_cols)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_refs_outer(vreader, e, outer_schema, inner_quals, inner_cols))
                || branches.iter().any(|(w, t)| {
                    expr_refs_outer(vreader, w, outer_schema, inner_quals, inner_cols)
                        || expr_refs_outer(vreader, t, outer_schema, inner_quals, inner_cols)
                })
                || else_expr.as_deref().is_some_and(|e| {
                    expr_refs_outer(vreader, e, outer_schema, inner_quals, inner_cols)
                })
        }
        SqlExpr::Func { args, .. } => args
            .iter()
            .any(|a| expr_refs_outer(vreader, a, outer_schema, inner_quals, inner_cols)),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            if expr_refs_outer(vreader, expr, outer_schema, inner_quals, inner_cols) {
                return true;
            }
            select_refs_outer(vreader, subquery, outer_schema, inner_quals, inner_cols)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => {
            select_refs_outer(vreader, subquery, outer_schema, inner_quals, inner_cols)
        }
    }
}

fn select_alias_cols(sub: &SelectStmt, inner_cols: &[String]) -> Vec<String> {
    let mut cols = inner_cols.to_vec();
    for item in &sub.items {
        let alias = match item {
            SelectItem::Column { alias, .. }
            | SelectItem::Agg { alias, .. }
            | SelectItem::Expr { alias, .. } => alias.as_deref(),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
        };
        if let Some(a) = alias
            && !cols.iter().any(|c| c == a)
        {
            cols.push(a.to_owned());
        }
    }
    cols
}

fn select_refs_outer<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
) -> bool {
    let (inner_quals, inner_cols) = extend_inner_scope(vreader, sub, parent_quals, parent_cols);
    let alias_cols = select_alias_cols(sub, &inner_cols);
    let tr_refs_outer = |tr: &TableRef| -> bool {
        tr.table_func.as_ref().is_some_and(|(_, args)| {
            args.iter()
                .any(|a| expr_refs_outer(vreader, a, outer_schema, &inner_quals, &inner_cols))
        }) || tr.subquery.as_ref().is_some_and(|derived| {
            select_refs_outer(vreader, derived, outer_schema, parent_quals, parent_cols)
        })
    };
    sub.ctes
        .iter()
        .any(|cte| select_refs_outer(vreader, &cte.query, outer_schema, parent_quals, parent_cols))
        || sub.items.iter().any(|it| match it {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => false,
            SelectItem::Column { col, .. } => {
                col_is_outer(col, outer_schema, &inner_quals, &inner_cols).is_some()
            }
            SelectItem::Agg { col, .. } => col.as_ref().is_some_and(|c| {
                col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some()
            }),
            SelectItem::Expr { expr, .. } => {
                expr_refs_outer(vreader, expr, outer_schema, &inner_quals, &inner_cols)
            }
        })
        || sub
            .filter
            .as_ref()
            .is_some_and(|f| expr_refs_outer(vreader, f, outer_schema, &inner_quals, &inner_cols))
        || sub
            .having
            .as_ref()
            .is_some_and(|h| expr_refs_outer(vreader, h, outer_schema, &inner_quals, &alias_cols))
        || sub.group_by.iter().any(|g| match g {
            SqlExpr::Column(c) if c.table.is_none() => {
                col_is_outer(c, outer_schema, &inner_quals, &alias_cols).is_some()
            }
            other => expr_refs_outer(vreader, other, outer_schema, &inner_quals, &inner_cols),
        })
        || sub.order_by.iter().any(|o| match &o.target {
            OrderTarget::Ordinal(_) => false,
            OrderTarget::Col(c) => {
                col_is_outer(c, outer_schema, &inner_quals, &alias_cols).is_some()
            }
            OrderTarget::Agg { col, .. } => col.as_ref().is_some_and(|c| {
                col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some()
            }),
            OrderTarget::Expr(e) => {
                expr_refs_outer(vreader, e, outer_schema, &inner_quals, &inner_cols)
            }
        })
        || sub
            .limit_expr
            .as_ref()
            .is_some_and(|e| expr_refs_outer(vreader, e, outer_schema, &inner_quals, &inner_cols))
        || sub
            .offset_expr
            .as_ref()
            .is_some_and(|e| expr_refs_outer(vreader, e, outer_schema, &inner_quals, &inner_cols))
        || sub.from.as_ref().is_some_and(tr_refs_outer)
        || sub.joins.iter().any(|j| {
            tr_refs_outer(&j.table)
                || j.on.as_ref().is_some_and(|o| {
                    expr_refs_outer(vreader, o, outer_schema, &inner_quals, &inner_cols)
                })
        })
        || sub
            .unions
            .iter()
            .any(|(_, b)| select_refs_outer(vreader, b, outer_schema, parent_quals, parent_cols))
}

fn expr_has_correlated<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
) -> bool {
    match expr {
        SqlExpr::ScalarSubquery(sub)
        | SqlExpr::ArraySubquery(sub)
        | SqlExpr::Exists { subquery: sub, .. } => {
            select_refs_outer(vreader, sub, outer_schema, &[], &[])
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_has_correlated(vreader, expr, outer_schema)
                || select_refs_outer(vreader, subquery, outer_schema, &[], &[])
        }
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| expr_has_correlated(vreader, a, outer_schema)),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_has_correlated(vreader, a, outer_schema)
                || expr_has_correlated(vreader, b, outer_schema)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_correlated(vreader, a, outer_schema),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_correlated(vreader, expr, outer_schema)
                || expr_has_correlated(vreader, pattern, outer_schema)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_has_correlated(vreader, e, outer_schema))
                || branches.iter().any(|(w, t)| {
                    expr_has_correlated(vreader, w, outer_schema)
                        || expr_has_correlated(vreader, t, outer_schema)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_has_correlated(vreader, e, outer_schema))
        }
        SqlExpr::Func { args, .. } => args
            .iter()
            .any(|a| expr_has_correlated(vreader, a, outer_schema)),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
    }
}

fn subst_outer_in_expr<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    inner_quals: &[String],
    inner_cols: &[String],
) -> SqlExpr {
    match expr {
        SqlExpr::Column(c) => {
            if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols) {
                SqlExpr::Literal(outer_row[idx].clone())
            } else {
                expr.clone()
            }
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg.as_deref().map(|a| {
                Box::new(subst_outer_in_expr(
                    vreader,
                    a,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                ))
            }),
        },
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(subst_outer_in_expr(
                vreader,
                a,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            Box::new(subst_outer_in_expr(
                vreader,
                b,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(subst_outer_in_expr(
                vreader,
                a,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            Box::new(subst_outer_in_expr(
                vreader,
                b,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(subst_outer_in_expr(
                vreader,
                a,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            Box::new(subst_outer_in_expr(
                vreader,
                b,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(subst_outer_in_expr(
            vreader,
            a,
            outer_schema,
            outer_row,
            inner_quals,
            inner_cols,
        ))),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(subst_outer_in_expr(
            vreader,
            a,
            outer_schema,
            outer_row,
            inner_quals,
            inner_cols,
        ))),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(subst_outer_in_expr(
                vreader,
                expr,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            pattern: Box::new(subst_outer_in_expr(
                vreader,
                pattern,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            negated: *negated,
        },
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(subst_outer_in_expr(
                vreader,
                a,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            Box::new(subst_outer_in_expr(
                vreader,
                b,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
        ),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(subst_outer_in_expr(
            vreader,
            a,
            outer_schema,
            outer_row,
            inner_quals,
            inner_cols,
        ))),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand.as_deref().map(|e| {
                Box::new(subst_outer_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                ))
            }),
            branches: branches
                .iter()
                .map(|(w, t)| {
                    (
                        subst_outer_in_expr(
                            vreader,
                            w,
                            outer_schema,
                            outer_row,
                            inner_quals,
                            inner_cols,
                        ),
                        subst_outer_in_expr(
                            vreader,
                            t,
                            outer_schema,
                            outer_row,
                            inner_quals,
                            inner_cols,
                        ),
                    )
                })
                .collect(),
            else_expr: else_expr.as_deref().map(|e| {
                Box::new(subst_outer_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                ))
            }),
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| {
                    subst_outer_in_expr(
                        vreader,
                        a,
                        outer_schema,
                        outer_row,
                        inner_quals,
                        inner_cols,
                    )
                })
                .collect(),
        },
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(subst_outer_in_expr(
                vreader,
                expr,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            data_type: *data_type,
            bound: *bound,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(subst_outer_in_expr(
                vreader,
                expr,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => SqlExpr::InSubquery {
            expr: Box::new(subst_outer_in_expr(
                vreader,
                expr,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            subquery: Box::new(subst_outer_in_select(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            negated: *negated,
        },
        SqlExpr::Exists { subquery, negated } => SqlExpr::Exists {
            subquery: Box::new(subst_outer_in_select(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )),
            negated: *negated,
        },
        SqlExpr::ScalarSubquery(subquery) => {
            SqlExpr::ScalarSubquery(Box::new(subst_outer_in_select(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )))
        }
        SqlExpr::ArraySubquery(subquery) => {
            SqlExpr::ArraySubquery(Box::new(subst_outer_in_select(
                vreader,
                subquery,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            )))
        }
    }
}

fn subst_outer_in_select<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    parent_quals: &[String],
    parent_cols: &[String],
) -> SelectStmt {
    let (inner_quals_vec, inner_cols_vec) =
        extend_inner_scope(vreader, sub, parent_quals, parent_cols);
    let inner_quals: &[String] = &inner_quals_vec;
    let inner_cols: &[String] = &inner_cols_vec;
    let ctes = sub
        .ctes
        .iter()
        .map(|cte| super::parser::CteDef {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            query: subst_outer_in_select(
                vreader,
                &cte.query,
                outer_schema,
                outer_row,
                parent_quals,
                parent_cols,
            ),
        })
        .collect();
    let items = sub
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Wildcard => SelectItem::Wildcard,
            SelectItem::QualifiedWildcard(q) => SelectItem::QualifiedWildcard(q.clone()),
            SelectItem::Column { col, alias } => {
                if let Some(idx) = col_is_outer(col, outer_schema, inner_quals, inner_cols) {
                    SelectItem::Expr {
                        expr: SqlExpr::Literal(outer_row[idx].clone()),
                        alias: alias.clone().or_else(|| Some(col.column.clone())),
                    }
                } else {
                    SelectItem::Column {
                        col: col.clone(),
                        alias: alias.clone(),
                    }
                }
            }
            SelectItem::Agg { func, col, alias } => {
                if let Some(c) = col
                    && let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols)
                {
                    SelectItem::Expr {
                        expr: SqlExpr::Agg {
                            func: *func,
                            arg: Some(Box::new(SqlExpr::Literal(outer_row[idx].clone()))),
                        },
                        alias: alias
                            .clone()
                            .or_else(|| Some(func.output_name(Some(&c.column)))),
                    }
                } else {
                    SelectItem::Agg {
                        func: *func,
                        col: col.clone(),
                        alias: alias.clone(),
                    }
                }
            }
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: subst_outer_in_expr(
                    vreader,
                    expr,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                ),
                alias: alias.clone(),
            },
        })
        .collect();
    let subst_tr = |tr: &TableRef| TableRef {
        name: tr.name.clone(),
        alias: tr.alias.clone(),
        subquery: tr.subquery.as_ref().map(|derived| {
            Box::new(subst_outer_in_select(
                vreader,
                derived,
                outer_schema,
                outer_row,
                parent_quals,
                parent_cols,
            ))
        }),
        table_func: tr.table_func.as_ref().map(|(f, args)| {
            (
                f.clone(),
                args.iter()
                    .map(|a| {
                        subst_outer_in_expr(
                            vreader,
                            a,
                            outer_schema,
                            outer_row,
                            inner_quals,
                            inner_cols,
                        )
                    })
                    .collect(),
            )
        }),
        with_ordinality: tr.with_ordinality,
        column_aliases: tr.column_aliases.clone(),
    };
    let joins = sub
        .joins
        .iter()
        .map(|j| JoinClause {
            kind: j.kind,
            natural: j.natural,
            table: subst_tr(&j.table),
            on: j.on.as_ref().map(|o| {
                subst_outer_in_expr(vreader, o, outer_schema, outer_row, inner_quals, inner_cols)
            }),
        })
        .collect();
    let alias_cols = select_alias_cols(sub, inner_cols);
    let order_by = sub
        .order_by
        .iter()
        .map(|o| {
            let target = match &o.target {
                OrderTarget::Ordinal(n) => OrderTarget::Ordinal(*n),
                OrderTarget::Col(c) => {
                    if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, &alias_cols) {
                        OrderTarget::Expr(SqlExpr::Literal(outer_row[idx].clone()))
                    } else {
                        OrderTarget::Col(c.clone())
                    }
                }
                OrderTarget::Agg { func, col } => {
                    if let Some(c) = col
                        && let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols)
                    {
                        OrderTarget::Expr(SqlExpr::Agg {
                            func: *func,
                            arg: Some(Box::new(SqlExpr::Literal(outer_row[idx].clone()))),
                        })
                    } else {
                        OrderTarget::Agg {
                            func: *func,
                            col: col.clone(),
                        }
                    }
                }
                OrderTarget::Expr(e) => OrderTarget::Expr(subst_outer_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                )),
            };
            OrderItem {
                target,
                order: o.order,
            }
        })
        .collect();
    SelectStmt {
        ctes,
        distinct: sub.distinct,
        items,
        from: sub.from.as_ref().map(subst_tr),
        joins,
        filter: sub.filter.as_ref().map(|f| {
            subst_outer_in_expr(vreader, f, outer_schema, outer_row, inner_quals, inner_cols)
        }),
        group_by: sub
            .group_by
            .iter()
            .map(|g| match g {
                SqlExpr::Column(c) if c.table.is_none() => {
                    if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, &alias_cols) {
                        SqlExpr::Literal(outer_row[idx].clone())
                    } else {
                        SqlExpr::Column(c.clone())
                    }
                }
                other => subst_outer_in_expr(
                    vreader,
                    other,
                    outer_schema,
                    outer_row,
                    inner_quals,
                    inner_cols,
                ),
            })
            .collect(),
        having: sub.having.as_ref().map(|h| {
            subst_outer_in_expr(
                vreader,
                h,
                outer_schema,
                outer_row,
                inner_quals,
                &alias_cols,
            )
        }),
        order_by,
        limit: sub.limit,
        offset: sub.offset,
        limit_expr: sub.limit_expr.as_ref().map(|e| {
            Box::new(subst_outer_in_expr(
                vreader,
                e,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            ))
        }),
        offset_expr: sub.offset_expr.as_ref().map(|e| {
            Box::new(subst_outer_in_expr(
                vreader,
                e,
                outer_schema,
                outer_row,
                inner_quals,
                inner_cols,
            ))
        }),
        unions: sub
            .unions
            .iter()
            .map(|(all, b)| {
                (
                    *all,
                    subst_outer_in_select(
                        vreader,
                        b,
                        outer_schema,
                        outer_row,
                        parent_quals,
                        parent_cols,
                    ),
                )
            })
            .collect(),
    }
}

struct CorrelatedNode {
    expr: SqlExpr,
    default_dt: rizzdb_core::DataType,
}

fn split_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::And(a, b) => {
            split_and_conjuncts(a, out);
            split_and_conjuncts(b, out);
        }
        other => out.push(other),
    }
}

fn combine_and_exprs(mut exprs: Vec<SqlExpr>) -> Option<SqlExpr> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| SqlExpr::And(Box::new(acc), Box::new(e))))
}

fn expect_bool_or_null(v: Value, ctx: &str) -> Result<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(b)),
        Value::Null => Ok(None),
        other => Err(invalid(format!("{ctx} requires Bool, got {other:?}"))),
    }
}

fn agg_arg_outer_inner_refs(
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
) -> (bool, bool) {
    match expr {
        SqlExpr::Column(c) => {
            if col_is_outer(c, outer_schema, inner_quals, inner_cols).is_some() {
                (true, false)
            } else {
                (false, true)
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            let (oa, ia) = agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols);
            let (ob, ib) = agg_arg_outer_inner_refs(b, outer_schema, inner_quals, inner_cols);
            (oa || ob, ia || ib)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. }
        | SqlExpr::InSubquery { expr: a, .. } => {
            agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            let (oe, ie) = agg_arg_outer_inner_refs(expr, outer_schema, inner_quals, inner_cols);
            let (op, ip) = agg_arg_outer_inner_refs(pattern, outer_schema, inner_quals, inner_cols);
            (oe || op, ie || ip)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let (mut ho, mut hi) = (false, false);
            if let Some(op) = operand {
                let (o, i) = agg_arg_outer_inner_refs(op, outer_schema, inner_quals, inner_cols);
                ho |= o;
                hi |= i;
            }
            for (w, t) in branches {
                let (ow, iw) = agg_arg_outer_inner_refs(w, outer_schema, inner_quals, inner_cols);
                let (ot, it) = agg_arg_outer_inner_refs(t, outer_schema, inner_quals, inner_cols);
                ho |= ow || ot;
                hi |= iw || it;
            }
            if let Some(el) = else_expr {
                let (o, i) = agg_arg_outer_inner_refs(el, outer_schema, inner_quals, inner_cols);
                ho |= o;
                hi |= i;
            }
            (ho, hi)
        }
        SqlExpr::Func { args, .. } => {
            let (mut ho, mut hi) = (false, false);
            for a in args {
                let (o, i) = agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols);
                ho |= o;
                hi |= i;
            }
            (ho, hi)
        }
        SqlExpr::Agg { arg, .. } => arg.as_deref().map_or((false, false), |a| {
            agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols)
        }),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => (false, false),
    }
}

fn outer_agg_unsupported() -> Error {
    Error::Unsupported {
        message:
            "aggregate function over outer query columns in correlated subquery is not supported"
                .to_owned(),
    }
}

fn validate_correlated_outer_aggs_in_expr<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
) -> Result<()> {
    match expr {
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                let (has_outer, has_inner) =
                    agg_arg_outer_inner_refs(a, outer_schema, inner_quals, inner_cols);
                if has_outer && !has_inner {
                    return Err(outer_agg_unsupported());
                }
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    a,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                )?;
            }
            Ok(())
        }
        SqlExpr::Func { name, args } => {
            if matches!(name.as_str(), "STRING_AGG" | "STRING_AGG_DISTINCT")
                && let Some(first) = args.first()
            {
                let (has_outer, has_inner) =
                    agg_arg_outer_inner_refs(first, outer_schema, inner_quals, inner_cols);
                if has_outer && !has_inner {
                    return Err(outer_agg_unsupported());
                }
            }
            for a in args {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    a,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                )?;
            }
            Ok(())
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            validate_correlated_outer_aggs_in_expr(
                vreader,
                a,
                outer_schema,
                inner_quals,
                inner_cols,
            )?;
            validate_correlated_outer_aggs_in_expr(
                vreader,
                b,
                outer_schema,
                inner_quals,
                inner_cols,
            )
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => validate_correlated_outer_aggs_in_expr(
            vreader,
            a,
            outer_schema,
            inner_quals,
            inner_cols,
        ),
        SqlExpr::Like { expr, pattern, .. } => {
            validate_correlated_outer_aggs_in_expr(
                vreader,
                expr,
                outer_schema,
                inner_quals,
                inner_cols,
            )?;
            validate_correlated_outer_aggs_in_expr(
                vreader,
                pattern,
                outer_schema,
                inner_quals,
                inner_cols,
            )
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    op,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                )?;
            }
            for (w, t) in branches {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    w,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                )?;
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    t,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                )?;
            }
            if let Some(el) = else_expr {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    el,
                    outer_schema,
                    inner_quals,
                    inner_cols,
                )?;
            }
            Ok(())
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            validate_correlated_outer_aggs_in_expr(
                vreader,
                expr,
                outer_schema,
                inner_quals,
                inner_cols,
            )?;
            validate_correlated_outer_aggs_in_select(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
            )
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => validate_correlated_outer_aggs_in_select(
            vreader,
            subquery,
            outer_schema,
            inner_quals,
            inner_cols,
        ),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => Ok(()),
    }
}

fn validate_correlated_outer_aggs_in_select<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
) -> Result<()> {
    let (inner_quals, inner_cols) = extend_inner_scope(vreader, sub, parent_quals, parent_cols);
    let alias_cols = select_alias_cols(sub, &inner_cols);
    for cte in &sub.ctes {
        validate_correlated_outer_aggs_in_select(
            vreader,
            &cte.query,
            outer_schema,
            parent_quals,
            parent_cols,
        )?;
    }
    for it in &sub.items {
        match it {
            SelectItem::Agg { col: Some(c), .. }
                if col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some() =>
            {
                return Err(outer_agg_unsupported());
            }
            SelectItem::Expr { expr, .. } => {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    expr,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                )?;
            }
            _ => {}
        }
    }
    let check_tr = |tr: &TableRef| -> Result<()> {
        if let Some(derived) = &tr.subquery {
            validate_correlated_outer_aggs_in_select(
                vreader,
                derived,
                outer_schema,
                parent_quals,
                parent_cols,
            )?;
        }
        if let Some((_, args)) = &tr.table_func {
            for a in args {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    a,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                )?;
            }
        }
        Ok(())
    };
    if let Some(from) = &sub.from {
        check_tr(from)?;
    }
    for j in &sub.joins {
        check_tr(&j.table)?;
        if let Some(on) = &j.on {
            validate_correlated_outer_aggs_in_expr(
                vreader,
                on,
                outer_schema,
                &inner_quals,
                &inner_cols,
            )?;
        }
    }
    if let Some(f) = &sub.filter {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            f,
            outer_schema,
            &inner_quals,
            &inner_cols,
        )?;
    }
    for g in &sub.group_by {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            g,
            outer_schema,
            &inner_quals,
            &inner_cols,
        )?;
    }
    if let Some(h) = &sub.having {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            h,
            outer_schema,
            &inner_quals,
            &alias_cols,
        )?;
    }
    for o in &sub.order_by {
        match &o.target {
            OrderTarget::Agg { col: Some(c), .. }
                if col_is_outer(c, outer_schema, &inner_quals, &inner_cols).is_some() =>
            {
                return Err(outer_agg_unsupported());
            }
            OrderTarget::Expr(e) => {
                validate_correlated_outer_aggs_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                )?;
            }
            _ => {}
        }
    }
    if let Some(le) = &sub.limit_expr {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            le,
            outer_schema,
            &inner_quals,
            &inner_cols,
        )?;
    }
    if let Some(oe) = &sub.offset_expr {
        validate_correlated_outer_aggs_in_expr(
            vreader,
            oe,
            outer_schema,
            &inner_quals,
            &inner_cols,
        )?;
    }
    for (_, branch) in &sub.unions {
        validate_correlated_outer_aggs_in_select(
            vreader,
            branch,
            outer_schema,
            parent_quals,
            parent_cols,
        )?;
    }
    Ok(())
}

/// Validates any correlated subqueries nested inside an outer-query expression `expr` (outer
/// aggregates themselves are valid; only aggregates *inside* a correlated subquery that reference
/// solely outer columns are rejected).
fn validate_outer_expr_correlated_aggs<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
) -> Result<()> {
    match expr {
        SqlExpr::ScalarSubquery(sub)
        | SqlExpr::ArraySubquery(sub)
        | SqlExpr::Exists { subquery: sub, .. } => {
            validate_correlated_outer_aggs_in_select(vreader, sub, outer_schema, &[], &[])
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            validate_outer_expr_correlated_aggs(vreader, expr, outer_schema)?;
            validate_correlated_outer_aggs_in_select(vreader, subquery, outer_schema, &[], &[])
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            validate_outer_expr_correlated_aggs(vreader, a, outer_schema)?;
            validate_outer_expr_correlated_aggs(vreader, b, outer_schema)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_outer_expr_correlated_aggs(vreader, a, outer_schema)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_outer_expr_correlated_aggs(vreader, expr, outer_schema)?;
            validate_outer_expr_correlated_aggs(vreader, pattern, outer_schema)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_outer_expr_correlated_aggs(vreader, op, outer_schema)?;
            }
            for (w, t) in branches {
                validate_outer_expr_correlated_aggs(vreader, w, outer_schema)?;
                validate_outer_expr_correlated_aggs(vreader, t, outer_schema)?;
            }
            if let Some(el) = else_expr {
                validate_outer_expr_correlated_aggs(vreader, el, outer_schema)?;
            }
            Ok(())
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                validate_outer_expr_correlated_aggs(vreader, a, outer_schema)?;
            }
            Ok(())
        }
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                validate_outer_expr_correlated_aggs(vreader, a, outer_schema)?;
            }
            Ok(())
        }
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => Ok(()),
    }
}

/// Lazily evaluates an outer-row expression containing correlated subqueries with full SQL
/// short-circuiting for `CASE`, `AND`, `OR`, and `COALESCE` so untaken branches never execute
/// failing or multi-row correlated subqueries.
fn eval_corr_expr_lazy<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    outer_row: &[Value],
    observed_dt: &mut Option<rizzdb_core::DataType>,
) -> Result<Value> {
    let resolve_outer = |c: &ColRef| -> Result<Value> {
        let idx = if let Some(t) = &c.table {
            outer_schema
                .iter()
                .position(|(q, n, _)| q == t && *n == c.column)
        } else {
            let m: Vec<usize> = outer_schema
                .iter()
                .enumerate()
                .filter(|(_, (_, n, _))| *n == c.column)
                .map(|(i, _)| i)
                .collect();
            match m.as_slice() {
                [one] => Some(*one),
                [] => None,
                _ => return Err(invalid(format!("ambiguous column {:?}", c.column))),
            }
        };
        let Some(idx) = idx else {
            return Err(Error::UnknownColumnName {
                name: match &c.table {
                    Some(t) => format!("{t}.{}", c.column),
                    None => c.column.clone(),
                },
            });
        };
        Ok(outer_row[idx].clone())
    };
    let no_agg = |_: crate::AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };

    if !expr_has_subquery(expr) {
        return super::expr_eval::eval_sql_expr(expr, &resolve_outer, &no_agg);
    }

    match expr {
        SqlExpr::ScalarSubquery(sub) => {
            validate_correlated_outer_aggs_in_select(vreader, sub, outer_schema, &[], &[])?;
            let bound = subst_outer_in_select(vreader, sub, outer_schema, outer_row, &[], &[]);
            let rs = exec_in_virtual(vreader, &bound)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "scalar subquery must return 1 column, got {}",
                    rs.columns().len()
                )));
            }
            if observed_dt.is_none() {
                *observed_dt = Some(rs.columns()[0].1);
            }
            let sub_rows = rs.to_rows();
            match sub_rows.len() {
                0 => Ok(Value::Null),
                1 => Ok(sub_rows
                    .into_iter()
                    .next()
                    .expect("single row")
                    .into_iter()
                    .next()
                    .expect("single col")),
                _ => Err(Error::CardinalityViolation {
                    message: "more than one row returned by a subquery used as an expression"
                        .to_owned(),
                }),
            }
        }
        SqlExpr::ArraySubquery(sub) => {
            validate_correlated_outer_aggs_in_select(vreader, sub, outer_schema, &[], &[])?;
            let bound = subst_outer_in_select(vreader, sub, outer_schema, outer_row, &[], &[]);
            let rs = exec_in_virtual(vreader, &bound)?;
            if rs.columns().len() != 1 {
                return Err(invalid(format!(
                    "subquery must return only one column, got {}",
                    rs.columns().len()
                )));
            }
            *observed_dt = Some(rizzdb_core::DataType::Text);
            let mut vals = Vec::with_capacity(rs.row_count());
            for rb in rs.batches() {
                crate::budget::check_cancel()?;
                let col = &rb.columns()[0];
                for i in 0..rb.len() {
                    if (i & 255) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    vals.push(col.get(i));
                }
            }
            super::expr_eval::format_pg_array_values(&vals)
        }
        SqlExpr::Exists { subquery, negated } => {
            validate_correlated_outer_aggs_in_select(vreader, subquery, outer_schema, &[], &[])?;
            let mut bound =
                subst_outer_in_select(vreader, subquery, outer_schema, outer_row, &[], &[]);
            if bound.limit.is_none()
                && bound.offset.is_none()
                && bound.limit_expr.is_none()
                && bound.offset_expr.is_none()
            {
                bound.limit = Some(1);
            }
            let rs = exec_in_virtual(vreader, &bound)?;
            *observed_dt = Some(rizzdb_core::DataType::Bool);
            Ok(Value::Bool(!rs.to_rows().is_empty() ^ *negated))
        }
        SqlExpr::InSubquery {
            expr: lhs,
            subquery,
            negated,
        } => {
            let mut ign = None;
            let lhs_val = eval_corr_expr_lazy(vreader, lhs, outer_schema, outer_row, &mut ign)?;
            validate_correlated_outer_aggs_in_select(vreader, subquery, outer_schema, &[], &[])?;
            let bound = subst_outer_in_select(vreader, subquery, outer_schema, outer_row, &[], &[]);
            let rs = exec_in_virtual(vreader, &bound)?;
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
            *observed_dt = Some(rizzdb_core::DataType::Bool);
            set.eval(&lhs_val, *negated)
        }
        SqlExpr::And(a, b) => {
            let mut ign = None;
            let va = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?,
                "AND",
            )?;
            if va == Some(false) {
                return Ok(Value::Bool(false));
            }
            let vb = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?,
                "AND",
            )?;
            Ok(match (va, vb) {
                (Some(true), Some(true)) => Value::Bool(true),
                (_, Some(false)) => Value::Bool(false),
                _ => Value::Null,
            })
        }
        SqlExpr::Or(a, b) => {
            let mut ign = None;
            let va = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?,
                "OR",
            )?;
            if va == Some(true) {
                return Ok(Value::Bool(true));
            }
            let vb = expect_bool_or_null(
                eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?,
                "OR",
            )?;
            Ok(match (va, vb) {
                (Some(false), Some(false)) => Value::Bool(false),
                (_, Some(true)) => Value::Bool(true),
                _ => Value::Null,
            })
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut ign = None;
            if let Some(op) = operand {
                let op_val = eval_corr_expr_lazy(vreader, op, outer_schema, outer_row, &mut ign)?;
                for (w, t) in branches {
                    let w_val = eval_corr_expr_lazy(vreader, w, outer_schema, outer_row, &mut ign)?;
                    if op_val.sql_cmp_mixed(&w_val)? == Some(std::cmp::Ordering::Equal) {
                        return eval_corr_expr_lazy(
                            vreader,
                            t,
                            outer_schema,
                            outer_row,
                            observed_dt,
                        );
                    }
                }
            } else {
                for (w, t) in branches {
                    let w_val = eval_corr_expr_lazy(vreader, w, outer_schema, outer_row, &mut ign)?;
                    if super::expr_eval::expect_bool_condition(w_val, "CASE WHEN")? {
                        return eval_corr_expr_lazy(
                            vreader,
                            t,
                            outer_schema,
                            outer_row,
                            observed_dt,
                        );
                    }
                }
            }
            if let Some(el) = else_expr {
                eval_corr_expr_lazy(vreader, el, outer_schema, outer_row, observed_dt)
            } else {
                Ok(Value::Null)
            }
        }
        SqlExpr::Func { name, args } if name == "COALESCE" => {
            for a in args {
                let v = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, observed_dt)?;
                if v != Value::Null {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        SqlExpr::Cmp(op, a, b) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let vb = eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Cmp(
                *op,
                Box::new(SqlExpr::Literal(va)),
                Box::new(SqlExpr::Literal(vb)),
            );
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::BinOp(op, a, b) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let vb = eval_corr_expr_lazy(vreader, b, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::BinOp(
                *op,
                Box::new(SqlExpr::Literal(va)),
                Box::new(SqlExpr::Literal(vb)),
            );
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Not(a) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Not(Box::new(SqlExpr::Literal(va)));
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::IsNull(a) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            Ok(Value::Bool(va == Value::Null))
        }
        SqlExpr::Neg(a) => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Neg(Box::new(SqlExpr::Literal(va)));
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, expr, outer_schema, outer_row, &mut ign)?;
            let vp = eval_corr_expr_lazy(vreader, pattern, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Like {
                expr: Box::new(SqlExpr::Literal(va)),
                pattern: Box::new(SqlExpr::Literal(vp)),
                negated: *negated,
            };
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, expr, outer_schema, outer_row, &mut ign)?;
            let shallow = SqlExpr::Cast {
                expr: Box::new(SqlExpr::Literal(va)),
                data_type: *data_type,
                bound: *bound,
            };
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let mut ign = None;
            let va = eval_corr_expr_lazy(vreader, expr, outer_schema, outer_row, &mut ign)?;
            values.eval(&va, *negated)
        }
        SqlExpr::Func { name, args } => {
            let mut ign = None;
            let mut lit_args = Vec::with_capacity(args.len());
            if name.eq_ignore_ascii_case("PG_CAST_ARRAY")
                || name.eq_ignore_ascii_case("PG_CAST_ARRAY_NUMERIC")
            {
                if let Some((first, rest)) = args.split_first() {
                    let va =
                        eval_corr_expr_lazy(vreader, first, outer_schema, outer_row, &mut ign)?;
                    lit_args.push(SqlExpr::Literal(va));
                    lit_args.extend(rest.iter().cloned());
                }
            } else {
                for a in args {
                    let va = eval_corr_expr_lazy(vreader, a, outer_schema, outer_row, &mut ign)?;
                    lit_args.push(SqlExpr::Literal(va));
                }
            }
            let shallow = SqlExpr::Func {
                name: name.clone(),
                args: lit_args,
            };
            super::expr_eval::eval_sql_expr(&shallow, &resolve_outer, &no_agg)
        }
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) | SqlExpr::Agg { .. } => {
            super::expr_eval::eval_sql_expr(expr, &resolve_outer, &no_agg)
        }
    }
}

fn try_exec_correlated<R: Reader>(
    vreader: &mut VirtualReader<'_, R>,
    select: &SelectStmt,
    outer_from: &TableRef,
    outer_joins: &[JoinClause],
) -> Result<Option<ResultSet>> {
    let outer_schema = collect_scope_schema(vreader, outer_from, outer_joins)?;
    let filter_corr = select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_correlated(vreader, f, &outer_schema));
    let items_corr = select.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_has_correlated(vreader, expr, &outer_schema),
        _ => false,
    });
    let group_corr = select
        .group_by
        .iter()
        .any(|g| expr_has_correlated(vreader, g, &outer_schema));
    let having_corr = select
        .having
        .as_ref()
        .is_some_and(|h| expr_has_correlated(vreader, h, &outer_schema));
    let order_corr = select.order_by.iter().any(|o| match &o.target {
        OrderTarget::Expr(e) => expr_has_correlated(vreader, e, &outer_schema),
        _ => false,
    });
    if !filter_corr && !items_corr && !group_corr && !having_corr && !order_corr {
        return Ok(None);
    }

    // Reject correlated subqueries containing outer-level aggregates (whose argument references
    // outer columns and zero inner columns) up front before scanning outer rows.
    if let Some(ref f) = select.filter {
        validate_outer_expr_correlated_aggs(vreader, f, &outer_schema)?;
    }
    for it in &select.items {
        if let SelectItem::Expr { expr, .. } = it {
            validate_outer_expr_correlated_aggs(vreader, expr, &outer_schema)?;
        }
    }
    for g in &select.group_by {
        validate_outer_expr_correlated_aggs(vreader, g, &outer_schema)?;
    }
    if let Some(ref h) = select.having {
        validate_outer_expr_correlated_aggs(vreader, h, &outer_schema)?;
    }
    for o in &select.order_by {
        if let OrderTarget::Expr(e) = &o.target {
            validate_outer_expr_correlated_aggs(vreader, e, &outer_schema)?;
        }
    }

    // 1. Split WHERE into pushable uncorrelated AND conjuncts (run in base scan) and correlated
    //    conjuncts (evaluated lazily per outer row BEFORE SELECT/GROUP BY/HAVING/ORDER BY).
    let (base_filter, corr_filter) = if let Some(ref f) = select.filter {
        let mut parts = Vec::new();
        split_and_conjuncts(f, &mut parts);
        let mut uncorr = Vec::new();
        let mut corr = Vec::new();
        for p in parts {
            if expr_has_correlated(vreader, p, &outer_schema) {
                corr.push(p.clone());
            } else {
                uncorr.push(materialize_expr(vreader, p)?);
            }
        }
        (combine_and_exprs(uncorr), combine_and_exprs(corr))
    } else {
        (None, None)
    };
    let base_select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: vec![SelectItem::Wildcard],
        from: Some(outer_from.clone()),
        joins: outer_joins.to_vec(),
        filter: base_filter,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let raw_base_rows = super::exec_select_core(vreader, &base_select)?.to_rows();

    // 1b. Apply correlated WHERE filter FIRST so filtered-out rows never execute SELECT/ORDER BY
    //     correlated subqueries (preventing false CardinalityViolation / DivisionByZero errors).
    let base_rows = if let Some(ref cf) = corr_filter {
        let mut kept = Vec::with_capacity(raw_base_rows.len());
        for row in raw_base_rows {
            crate::budget::check_cancel()?;
            let mut ign = None;
            let cond = eval_corr_expr_lazy(vreader, cf, &outer_schema, &row, &mut ign)?;
            if super::expr_eval::expect_bool_condition(cond, "WHERE")? {
                kept.push(row);
            }
        }
        kept
    } else {
        raw_base_rows
    };

    // 2. Extract correlated subqueries from surviving clauses and rewrite outer expressions to
    //    synthetic columns `__col_i` (outer columns) and `__corr_k` (correlated subquery outputs).
    let mut corr_nodes: Vec<CorrelatedNode> = Vec::new();
    let resolve_outer_col = |c: &ColRef| -> Result<String> {
        let idx = if let Some(t) = &c.table {
            outer_schema
                .iter()
                .position(|(q, n, _)| q == t && *n == c.column)
        } else {
            let m: Vec<usize> = outer_schema
                .iter()
                .enumerate()
                .filter(|(_, (_, n, _))| *n == c.column)
                .map(|(i, _)| i)
                .collect();
            if m.len() == 1 { Some(m[0]) } else { None }
        };
        let Some(idx) = idx else {
            return Err(Error::UnknownColumnName {
                name: match &c.table {
                    Some(t) => format!("{t}.{}", c.column),
                    None => c.column.clone(),
                },
            });
        };
        Ok(format!("__col_{idx}"))
    };

    fn lookup_schema_col_dt(
        c: &ColRef,
        schema: &[(String, String, rizzdb_core::DataType)],
    ) -> Option<rizzdb_core::DataType> {
        let mut hit = None;
        for (q, name, dt) in schema {
            if name == &c.column && c.table.as_deref().is_none_or(|t| t == q) {
                if hit.is_some() {
                    return None;
                }
                hit = Some(*dt);
            }
        }
        hit
    }

    fn infer_select_scalar_dt<R: Reader>(
        vreader: &VirtualReader<'_, R>,
        sub: &SelectStmt,
        outer_schema: &[(String, String, rizzdb_core::DataType)],
        depth: usize,
    ) -> Option<rizzdb_core::DataType> {
        if depth >= 8 {
            return None;
        }
        let mut inner_schema: Vec<(String, String, rizzdb_core::DataType)> = Vec::new();
        let mut add_table = |tr: &TableRef| {
            if tr.subquery.is_none()
                && tr.table_func.is_none()
                && let Ok(tid) = vreader.table_id(&tr.name)
                && let Ok(def) = vreader.table_def(tid)
            {
                let qual = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
                for (_, col) in def.live_columns() {
                    inner_schema.push((qual.clone(), col.name.clone(), col.data_type));
                }
            }
        };
        if let Some(f) = &sub.from {
            add_table(f);
        }
        for j in &sub.joins {
            add_table(&j.table);
        }
        let col_dt = |c: &ColRef| {
            lookup_schema_col_dt(c, &inner_schema).or_else(|| lookup_schema_col_dt(c, outer_schema))
        };
        let subq_dt =
            |nested: &SelectStmt| infer_select_scalar_dt(vreader, nested, &inner_schema, depth + 1);
        match sub.items.as_slice() {
            [SelectItem::Column { col, .. }] => col_dt(col),
            [SelectItem::Agg { func, col, .. }] => super::expr_eval::infer_expr_static_dt(
                &SqlExpr::Agg {
                    func: *func,
                    arg: col.clone().map(|c| Box::new(SqlExpr::Column(c))),
                },
                &col_dt,
                &subq_dt,
            ),
            [SelectItem::Expr { expr, .. }] => {
                super::expr_eval::infer_expr_static_dt(expr, &col_dt, &subq_dt)
            }
            [SelectItem::Wildcard] if inner_schema.len() == 1 => Some(inner_schema[0].2),
            _ => None,
        }
    }

    fn infer_corr_default_dt<R: Reader>(
        vreader: &VirtualReader<'_, R>,
        expr: &SqlExpr,
        outer_schema: &[(String, String, rizzdb_core::DataType)],
    ) -> rizzdb_core::DataType {
        let col_dt = |c: &ColRef| lookup_schema_col_dt(c, outer_schema);
        let subq_dt = |sub: &SelectStmt| infer_select_scalar_dt(vreader, sub, outer_schema, 0);
        super::expr_eval::infer_expr_static_dt(expr, &col_dt, &subq_dt)
            .unwrap_or(rizzdb_core::DataType::Text)
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_corr<R: Reader>(
        vreader: &mut VirtualReader<'_, R>,
        expr: &SqlExpr,
        outer_schema: &[(String, String, rizzdb_core::DataType)],
        resolve_col: &dyn Fn(&ColRef) -> Result<String>,
        corr_nodes: &mut Vec<CorrelatedNode>,
    ) -> Result<SqlExpr> {
        Ok(match expr {
            SqlExpr::Column(c) => SqlExpr::Column(ColRef {
                table: None,
                column: resolve_col(c)?,
            }),
            SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
            SqlExpr::ScalarSubquery(sub) => {
                if select_refs_outer(vreader, sub, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    let default_dt = infer_corr_default_dt(vreader, expr, outer_schema);
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    materialize_expr(vreader, expr)?
                }
            }
            SqlExpr::ArraySubquery(sub) => {
                if select_refs_outer(vreader, sub, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt: rizzdb_core::DataType::Text,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    materialize_expr(vreader, expr)?
                }
            }
            SqlExpr::Exists { subquery, .. } => {
                if select_refs_outer(vreader, subquery, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt: rizzdb_core::DataType::Bool,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    materialize_expr(vreader, expr)?
                }
            }
            SqlExpr::InSubquery {
                expr: lhs,
                subquery,
                negated,
            } => {
                if select_refs_outer(vreader, subquery, outer_schema, &[], &[]) {
                    let k = corr_nodes.len();
                    corr_nodes.push(CorrelatedNode {
                        expr: expr.clone(),
                        default_dt: rizzdb_core::DataType::Bool,
                    });
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__corr_{k}"),
                    })
                } else {
                    // Uncorrelated RHS subquery: materialize RHS once, but rewrite outer columns
                    // in LHS to `__col_i`!
                    let mat = materialize_expr(
                        vreader,
                        &SqlExpr::InSubquery {
                            expr: Box::new(SqlExpr::Literal(Value::Null)),
                            subquery: subquery.clone(),
                            negated: *negated,
                        },
                    )?;
                    let SqlExpr::InSet {
                        values, negated, ..
                    } = mat
                    else {
                        unreachable!("materialize_expr(InSubquery) returns InSet");
                    };
                    let new_lhs =
                        extract_corr(vreader, lhs, outer_schema, resolve_col, corr_nodes)?;
                    SqlExpr::InSet {
                        expr: Box::new(new_lhs),
                        values,
                        negated,
                    }
                }
            }
            SqlExpr::Case { .. }
                if !expr_has_agg(expr) && expr_has_correlated(vreader, expr, outer_schema) =>
            {
                // Evaluate CASE lazily per row so untaken branches never run correlated subqueries.
                let k = corr_nodes.len();
                let default_dt = infer_corr_default_dt(vreader, expr, outer_schema);
                corr_nodes.push(CorrelatedNode {
                    expr: expr.clone(),
                    default_dt,
                });
                SqlExpr::Column(ColRef {
                    table: None,
                    column: format!("__corr_{k}"),
                })
            }
            SqlExpr::And(..) | SqlExpr::Or(..)
                if !expr_has_agg(expr) && expr_has_correlated(vreader, expr, outer_schema) =>
            {
                let k = corr_nodes.len();
                corr_nodes.push(CorrelatedNode {
                    expr: expr.clone(),
                    default_dt: rizzdb_core::DataType::Bool,
                });
                SqlExpr::Column(ColRef {
                    table: None,
                    column: format!("__corr_{k}"),
                })
            }
            SqlExpr::Func { name, .. }
                if name == "COALESCE"
                    && !expr_has_agg(expr)
                    && expr_has_correlated(vreader, expr, outer_schema) =>
            {
                let k = corr_nodes.len();
                let default_dt = infer_corr_default_dt(vreader, expr, outer_schema);
                corr_nodes.push(CorrelatedNode {
                    expr: expr.clone(),
                    default_dt,
                });
                SqlExpr::Column(ColRef {
                    table: None,
                    column: format!("__corr_{k}"),
                })
            }
            SqlExpr::Agg { func, arg } => SqlExpr::Agg {
                func: *func,
                arg: arg
                    .as_deref()
                    .map(|a| {
                        extract_corr(vreader, a, outer_schema, resolve_col, corr_nodes)
                            .map(Box::new)
                    })
                    .transpose()?,
            },
            SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
                *op,
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::And(a, b) => SqlExpr::And(
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::Or(a, b) => SqlExpr::Or(
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::Not(a) => SqlExpr::Not(Box::new(extract_corr(
                vreader,
                a,
                outer_schema,
                resolve_col,
                corr_nodes,
            )?)),
            SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(extract_corr(
                vreader,
                a,
                outer_schema,
                resolve_col,
                corr_nodes,
            )?)),
            SqlExpr::Like {
                expr,
                pattern,
                negated,
            } => SqlExpr::Like {
                expr: Box::new(extract_corr(
                    vreader,
                    expr,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                pattern: Box::new(extract_corr(
                    vreader,
                    pattern,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                negated: *negated,
            },
            SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
                *op,
                Box::new(extract_corr(
                    vreader,
                    a,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                Box::new(extract_corr(
                    vreader,
                    b,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
            ),
            SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(extract_corr(
                vreader,
                a,
                outer_schema,
                resolve_col,
                corr_nodes,
            )?)),
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => SqlExpr::Case {
                operand: operand
                    .as_deref()
                    .map(|e| {
                        extract_corr(vreader, e, outer_schema, resolve_col, corr_nodes)
                            .map(Box::new)
                    })
                    .transpose()?,
                branches: branches
                    .iter()
                    .map(|(w, t)| {
                        Ok((
                            extract_corr(vreader, w, outer_schema, resolve_col, corr_nodes)?,
                            extract_corr(vreader, t, outer_schema, resolve_col, corr_nodes)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
                else_expr: else_expr
                    .as_deref()
                    .map(|e| {
                        extract_corr(vreader, e, outer_schema, resolve_col, corr_nodes)
                            .map(Box::new)
                    })
                    .transpose()?,
            },
            SqlExpr::Func { name, args } => SqlExpr::Func {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| extract_corr(vreader, a, outer_schema, resolve_col, corr_nodes))
                    .collect::<Result<Vec<_>>>()?,
            },
            SqlExpr::Cast {
                expr,
                data_type,
                bound,
            } => SqlExpr::Cast {
                expr: Box::new(extract_corr(
                    vreader,
                    expr,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                data_type: *data_type,
                bound: *bound,
            },
            SqlExpr::InSet {
                expr,
                values,
                negated,
            } => SqlExpr::InSet {
                expr: Box::new(extract_corr(
                    vreader,
                    expr,
                    outer_schema,
                    resolve_col,
                    corr_nodes,
                )?),
                values: std::sync::Arc::clone(values),
                negated: *negated,
            },
        })
    }

    let mut new_items = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                if new_items.len().saturating_add(outer_schema.len()) > rizzdb_sql::MAX_COLUMNS {
                    return Err(invalid(format!(
                        "SELECT projection exceeds maximum column limit ({})",
                        rizzdb_sql::MAX_COLUMNS
                    )));
                }
                for (i, (_, cname, _)) in outer_schema.iter().enumerate() {
                    new_items.push(SelectItem::Column {
                        col: ColRef {
                            table: None,
                            column: format!("__col_{i}"),
                        },
                        alias: Some(cname.clone()),
                    });
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for (i, (q, cname, _)) in outer_schema.iter().enumerate() {
                    if q == qual {
                        found = true;
                        if new_items.len() >= rizzdb_sql::MAX_COLUMNS {
                            return Err(invalid(format!(
                                "SELECT projection exceeds maximum column limit ({})",
                                rizzdb_sql::MAX_COLUMNS
                            )));
                        }
                        new_items.push(SelectItem::Column {
                            col: ColRef {
                                table: None,
                                column: format!("__col_{i}"),
                            },
                            alias: Some(cname.clone()),
                        });
                    }
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
            }
            SelectItem::Column { col, alias } => {
                let synth = resolve_outer_col(col)?;
                new_items.push(SelectItem::Column {
                    col: ColRef {
                        table: None,
                        column: synth,
                    },
                    alias: alias.clone().or_else(|| Some(col.column.clone())),
                });
            }
            SelectItem::Agg { func, col, alias } => {
                let synth_col = col
                    .as_ref()
                    .map(|c| {
                        Ok::<_, Error>(ColRef {
                            table: None,
                            column: resolve_outer_col(c)?,
                        })
                    })
                    .transpose()?;
                new_items.push(SelectItem::Agg {
                    func: *func,
                    col: synth_col,
                    alias: alias.clone(),
                });
            }
            SelectItem::Expr { expr, alias } => {
                let rewritten = extract_corr(
                    vreader,
                    expr,
                    &outer_schema,
                    &resolve_outer_col,
                    &mut corr_nodes,
                )?;
                new_items.push(SelectItem::Expr {
                    expr: rewritten,
                    alias: alias.clone(),
                });
            }
        }
    }
    let mut new_group_by = select
        .group_by
        .iter()
        .map(|g| {
            extract_corr(
                vreader,
                g,
                &outer_schema,
                &resolve_outer_col,
                &mut corr_nodes,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let new_having = select
        .having
        .as_ref()
        .map(|h| {
            extract_corr(
                vreader,
                h,
                &outer_schema,
                &resolve_outer_col,
                &mut corr_nodes,
            )
        })
        .transpose()?;
    let mut new_order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        let target = match &o.target {
            OrderTarget::Ordinal(n) => OrderTarget::Ordinal(*n),
            OrderTarget::Col(c) => {
                // Unqualified ORDER BY names match an explicit SELECT alias before outer columns.
                let matches_explicit_alias = c.table.is_none()
                    && select.items.iter().any(|it| match it {
                        SelectItem::Column { alias: Some(a), .. }
                        | SelectItem::Agg { alias: Some(a), .. }
                        | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                        _ => false,
                    });
                if matches_explicit_alias {
                    OrderTarget::Col(c.clone())
                } else if let Ok(synth) = resolve_outer_col(c) {
                    OrderTarget::Col(ColRef {
                        table: None,
                        column: synth,
                    })
                } else {
                    OrderTarget::Col(c.clone())
                }
            }
            OrderTarget::Agg { func, col } => OrderTarget::Agg {
                func: *func,
                col: col
                    .as_ref()
                    .map(|c| {
                        Ok::<_, Error>(ColRef {
                            table: None,
                            column: resolve_outer_col(c)?,
                        })
                    })
                    .transpose()?,
            },
            OrderTarget::Expr(e) => OrderTarget::Expr(extract_corr(
                vreader,
                e,
                &outer_schema,
                &resolve_outer_col,
                &mut corr_nodes,
            )?),
        };
        new_order_by.push(OrderItem {
            target,
            order: o.order,
        });
    }
    if !new_group_by.is_empty() && !corr_nodes.is_empty() {
        let mut needed_corr_cols: Vec<String> = Vec::new();
        for item in &new_items {
            if let SelectItem::Expr { expr, .. } = item {
                collect_non_agg_corr_cols(expr, &mut needed_corr_cols);
            }
        }
        if let Some(h) = &new_having {
            collect_non_agg_corr_cols(h, &mut needed_corr_cols);
        }
        for o in &new_order_by {
            if let OrderTarget::Expr(e) = &o.target {
                collect_non_agg_corr_cols(e, &mut needed_corr_cols);
            }
        }
        for name in needed_corr_cols {
            if let Some(k) = name
                .strip_prefix("__corr_")
                .and_then(|s| s.parse::<usize>().ok())
                && let Some(node) = corr_nodes.get(k)
            {
                let mut outer_refs: Vec<usize> = Vec::new();
                collect_outer_refs_in_expr(
                    vreader,
                    &node.expr,
                    &outer_schema,
                    &[],
                    &[],
                    &mut outer_refs,
                );
                for oi in outer_refs {
                    let expected = SqlExpr::Column(ColRef {
                        table: None,
                        column: format!("__col_{oi}"),
                    });
                    if !new_group_by.contains(&expected) {
                        return Err(invalid(format!(
                            "column {:?} must appear in GROUP BY",
                            outer_schema[oi].1
                        )));
                    }
                }
            }
            let col_expr = SqlExpr::Column(ColRef {
                table: None,
                column: name,
            });
            if !new_group_by.contains(&col_expr) {
                new_group_by.push(col_expr);
            }
        }
    }

    // 3. Evaluate each correlated node once per surviving outer row.
    let metered = crate::budget::metered();
    let mut corr_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;
    let mut corr_types: Vec<Option<rizzdb_core::DataType>> = vec![None; corr_nodes.len()];
    let mut enriched_rows: Vec<Vec<Value>> = Vec::with_capacity(base_rows.len());
    for (row_idx, mut row) in base_rows.into_iter().enumerate() {
        crate::budget::check_cancel()?;
        let base_len = outer_schema.len();
        for (k, node) in corr_nodes.iter().enumerate() {
            let val = eval_corr_expr_lazy(
                vreader,
                &node.expr,
                &outer_schema,
                &row[..base_len],
                &mut corr_types[k],
            )?;
            row.push(val);
        }
        if metered {
            let rb: usize = row.iter().map(crate::budget::value_bytes).sum();
            pending_bytes = pending_bytes.saturating_add(rb);
            if pending_bytes >= 65_536 || (row_idx & 63) == 63 {
                corr_guard.reserve(pending_bytes)?;
                pending_bytes = 0;
            }
        }
        enriched_rows.push(row);
    }
    if metered && pending_bytes > 0 {
        corr_guard.reserve(pending_bytes)?;
    }

    // 4. Reconcile column types across ALL enriched rows before building the virtual table so
    //    mixed-scale Decimals / cross-numeric values widen safely and incompatible types error.
    let mut meta: Vec<(String, rizzdb_core::DataType)> = outer_schema
        .iter()
        .enumerate()
        .map(|(i, (_, _, dt))| (format!("__col_{i}"), *dt))
        .collect();
    for (k, node) in corr_nodes.iter().enumerate() {
        let dt = corr_types[k].unwrap_or(node.default_dt);
        meta.push((format!("__corr_{k}"), dt));
    }
    super::expr_eval::reconcile_result_columns(&mut meta, &mut enriched_rows)?;
    let vname = format!("__corr_base_{}", vreader.next_id);
    vreader.register(&vname, None, ResultSet::from_rows(meta, enriched_rows))?;

    let (limit, offset) = resolve_limit_offset_in_virtual(vreader, select)?;
    let final_select = SelectStmt {
        ctes: Vec::new(),
        distinct: select.distinct,
        items: new_items,
        from: Some(TableRef {
            name: vname,
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: None,
        group_by: new_group_by,
        having: new_having,
        order_by: new_order_by,
        limit,
        offset,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    Ok(Some(super::exec_select_core(vreader, &final_select)?))
}

fn collect_outer_refs_in_expr<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    expr: &SqlExpr,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    inner_quals: &[String],
    inner_cols: &[String],
    out: &mut Vec<usize>,
) {
    match expr {
        SqlExpr::Column(c) => {
            if let Some(idx) = col_is_outer(c, outer_schema, inner_quals, inner_cols)
                && !out.contains(&idx)
            {
                out.push(idx);
            }
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => {}
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_outer_refs_in_expr(vreader, a, outer_schema, inner_quals, inner_cols, out);
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_outer_refs_in_expr(vreader, a, outer_schema, inner_quals, inner_cols, out);
            collect_outer_refs_in_expr(vreader, b, outer_schema, inner_quals, inner_cols, out);
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            collect_outer_refs_in_expr(vreader, a, outer_schema, inner_quals, inner_cols, out);
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_outer_refs_in_expr(vreader, expr, outer_schema, inner_quals, inner_cols, out);
            collect_outer_refs_in_expr(
                vreader,
                pattern,
                outer_schema,
                inner_quals,
                inner_cols,
                out,
            );
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_outer_refs_in_expr(vreader, op, outer_schema, inner_quals, inner_cols, out);
            }
            for (w, t) in branches {
                collect_outer_refs_in_expr(vreader, w, outer_schema, inner_quals, inner_cols, out);
                collect_outer_refs_in_expr(vreader, t, outer_schema, inner_quals, inner_cols, out);
            }
            if let Some(el) = else_expr {
                collect_outer_refs_in_expr(vreader, el, outer_schema, inner_quals, inner_cols, out);
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_outer_refs_in_expr(vreader, a, outer_schema, inner_quals, inner_cols, out);
            }
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            collect_outer_refs_in_expr(vreader, expr, outer_schema, inner_quals, inner_cols, out);
            collect_outer_refs_in_select(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
                out,
            );
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => {
            collect_outer_refs_in_select(
                vreader,
                subquery,
                outer_schema,
                inner_quals,
                inner_cols,
                out,
            );
        }
    }
}

fn collect_outer_refs_in_select<R: Reader>(
    vreader: &VirtualReader<'_, R>,
    sub: &SelectStmt,
    outer_schema: &[(String, String, rizzdb_core::DataType)],
    parent_quals: &[String],
    parent_cols: &[String],
    out: &mut Vec<usize>,
) {
    let (inner_quals, inner_cols) = extend_inner_scope(vreader, sub, parent_quals, parent_cols);
    let alias_cols = select_alias_cols(sub, &inner_cols);
    for cte in &sub.ctes {
        collect_outer_refs_in_select(
            vreader,
            &cte.query,
            outer_schema,
            parent_quals,
            parent_cols,
            out,
        );
    }
    for it in &sub.items {
        match it {
            SelectItem::Column { col, .. } | SelectItem::Agg { col: Some(col), .. } => {
                if let Some(idx) = col_is_outer(col, outer_schema, &inner_quals, &inner_cols)
                    && !out.contains(&idx)
                {
                    out.push(idx);
                }
            }
            SelectItem::Expr { expr, .. } => {
                collect_outer_refs_in_expr(
                    vreader,
                    expr,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    out,
                );
            }
            _ => {}
        }
    }
    let visit_tr = |tr: &TableRef, out: &mut Vec<usize>| {
        if let Some(derived) = &tr.subquery {
            collect_outer_refs_in_select(
                vreader,
                derived,
                outer_schema,
                parent_quals,
                parent_cols,
                out,
            );
        }
        if let Some((_, args)) = &tr.table_func {
            for a in args {
                collect_outer_refs_in_expr(
                    vreader,
                    a,
                    outer_schema,
                    &inner_quals,
                    &inner_cols,
                    out,
                );
            }
        }
    };
    if let Some(from) = &sub.from {
        visit_tr(from, out);
    }
    for j in &sub.joins {
        visit_tr(&j.table, out);
        if let Some(on) = &j.on {
            collect_outer_refs_in_expr(vreader, on, outer_schema, &inner_quals, &inner_cols, out);
        }
    }
    if let Some(f) = &sub.filter {
        collect_outer_refs_in_expr(vreader, f, outer_schema, &inner_quals, &inner_cols, out);
    }
    for g in &sub.group_by {
        collect_outer_refs_in_expr(vreader, g, outer_schema, &inner_quals, &inner_cols, out);
    }
    if let Some(h) = &sub.having {
        collect_outer_refs_in_expr(vreader, h, outer_schema, &inner_quals, &alias_cols, out);
    }
    for o in &sub.order_by {
        match &o.target {
            OrderTarget::Col(c) | OrderTarget::Agg { col: Some(c), .. } => {
                if let Some(idx) = col_is_outer(c, outer_schema, &inner_quals, &alias_cols)
                    && !out.contains(&idx)
                {
                    out.push(idx);
                }
            }
            OrderTarget::Expr(e) => {
                collect_outer_refs_in_expr(
                    vreader,
                    e,
                    outer_schema,
                    &inner_quals,
                    &alias_cols,
                    out,
                );
            }
            _ => {}
        }
    }
    if let Some(le) = &sub.limit_expr {
        collect_outer_refs_in_expr(vreader, le, outer_schema, &inner_quals, &inner_cols, out);
    }
    if let Some(oe) = &sub.offset_expr {
        collect_outer_refs_in_expr(vreader, oe, outer_schema, &inner_quals, &inner_cols, out);
    }
    for (_, branch) in &sub.unions {
        collect_outer_refs_in_select(
            vreader,
            branch,
            outer_schema,
            parent_quals,
            parent_cols,
            out,
        );
    }
}

fn collect_non_agg_corr_cols(expr: &SqlExpr, out: &mut Vec<String>) {
    match expr {
        SqlExpr::Column(c) => {
            if c.table.is_none() && c.column.starts_with("__corr_") && !out.contains(&c.column) {
                out.push(c.column.clone());
            }
        }
        SqlExpr::Agg { .. }
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_non_agg_corr_cols(a, out);
            collect_non_agg_corr_cols(b, out);
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => collect_non_agg_corr_cols(a, out),
        SqlExpr::Like { expr, pattern, .. } => {
            collect_non_agg_corr_cols(expr, out);
            collect_non_agg_corr_cols(pattern, out);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_non_agg_corr_cols(op, out);
            }
            for (w, t) in branches {
                collect_non_agg_corr_cols(w, out);
                collect_non_agg_corr_cols(t, out);
            }
            if let Some(el) = else_expr {
                collect_non_agg_corr_cols(el, out);
            }
        }
        SqlExpr::Func { name, args } => {
            if !name.eq_ignore_ascii_case("STRING_AGG")
                && !name.eq_ignore_ascii_case("STRING_AGG_DISTINCT")
            {
                for a in args {
                    collect_non_agg_corr_cols(a, out);
                }
            }
        }
    }
}
