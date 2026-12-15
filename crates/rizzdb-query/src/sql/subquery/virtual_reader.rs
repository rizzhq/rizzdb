//! Virtual reader backing materialized CTEs and derived tables (`ADR-0062`) and the lazy
//! tables of FTS / JSON pushdown scans (`ADR-0071`).

use std::collections::BTreeMap;

use rizzdb_core::{
    Batch, ColumnDef, ColumnId, IndexDef, IndexId, KeyRange, Result, Row, RowId, TableDef, TableId,
    TableStorage, Value, ValueRange,
};

use super::invalid;

use crate::ResultSet;
use crate::reader::{Batches, Reader};

pub(super) struct VirtualTable {
    def: std::sync::Arc<TableDef>,
    batches: std::sync::Arc<Vec<Batch>>,
    row_count: usize,
    /// What the rows hold; a renamed copy shares the rows and the charge.
    _budget: std::rc::Rc<crate::budget::BudgetGuard>,
}

impl VirtualTable {
    fn to_rows(&self) -> Vec<(RowId, Row)> {
        let mut out = Vec::with_capacity(self.row_count);
        for b in self.batches.iter() {
            for (row_id, vals) in b.rows() {
                out.push((row_id, Row::new(vals)));
            }
        }
        out
    }
}

/// The rows of a lazy virtual table, produced on demand by a scan over `R` (`ADR-0071`).
pub(in crate::sql) trait LazySource<R: Reader> {
    /// The table's rows with `columns` (ids of the virtual table's columns), in batches.
    fn open<'r>(&'r self, reader: &'r R, columns: Vec<ColumnId>) -> Result<Batches<'r>>;
}

struct LazyTable<'a, R: Reader> {
    def: std::sync::Arc<TableDef>,
    source: Box<dyn LazySource<R> + 'a>,
}

/// Overlay [`Reader`] that exposes materialized CTEs, derived tables and lazy pushdown scans as
/// virtual tables while delegating all real table/index reads to `inner`. A virtual table has
/// no key and no index: it is read whole, by `rows` / `table_columns`.
///
/// Only the outermost statement wraps its reader: a generic entry point that is itself called
/// with a `VirtualReader` and wraps it again recurses in monomorphization (E0275 on
/// `VirtualReader<VirtualReader<...>>`, an error that names no call chain).
pub(in crate::sql) struct VirtualReader<'a, R: Reader> {
    inner: &'a R,
    pub(super) by_name: BTreeMap<String, TableId>,
    by_id: BTreeMap<TableId, VirtualTable>,
    lazy: BTreeMap<TableId, LazyTable<'a, R>>,
    pub(super) next_id: u32,
}

impl<'a, R: Reader> VirtualReader<'a, R> {
    pub(in crate::sql) fn new(inner: &'a R) -> Self {
        Self {
            inner,
            by_name: BTreeMap::new(),
            by_id: BTreeMap::new(),
            lazy: BTreeMap::new(),
            next_id: u32::MAX,
        }
    }

    /// Registers `source` as the table `name` (shadowing a base table of that name), with the
    /// columns of `def`; `def.id` is replaced by the virtual table's id.
    pub(in crate::sql) fn register_lazy(
        &mut self,
        name: &str,
        mut def: TableDef,
        source: Box<dyn LazySource<R> + 'a>,
    ) -> Result<()> {
        let id = TableId::new(self.next_id);
        self.next_id = self
            .next_id
            .checked_sub(1)
            .ok_or_else(|| invalid("too many virtual tables"))?;
        def.id = id;
        def.primary_key = Vec::new();
        self.by_name.insert(name.to_owned(), id);
        self.lazy.insert(
            id,
            LazyTable {
                def: std::sync::Arc::new(def),
                source,
            },
        );
        Ok(())
    }

    fn is_virtual(&self, t: TableId) -> bool {
        self.by_id.contains_key(&t) || self.lazy.contains_key(&t)
    }

    /// The rows of the lazy table `lt` with `columns`, keeping those `filter` and
    /// `text_filters` accept.
    fn lazy_rows<'r>(
        &'r self,
        lt: &'r LazyTable<'a, R>,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
    ) -> Result<Batches<'r>> {
        if filter.is_empty() && text_filters.is_empty() {
            return lt.source.open(self.inner, columns.to_vec());
        }
        let mut read: Vec<ColumnId> = columns.to_vec();
        for c in filter
            .iter()
            .map(|f| f.column)
            .chain(text_filters.iter().map(|f| f.column))
        {
            if !read.contains(&c) {
                read.push(c);
            }
        }
        let pos = |c: ColumnId| read.iter().position(|r| *r == c).unwrap_or(0);
        let filter_at: Vec<(usize, &ValueRange)> =
            filter.iter().map(|f| (pos(f.column), f)).collect();
        let text_at: Vec<(usize, &rizzdb_core::TextFilter)> =
            text_filters.iter().map(|f| (pos(f.column), f)).collect();
        let width = columns.len();
        let batches = lt.source.open(self.inner, read.clone())?;
        Ok(Box::new(batches.filter_map(move |b| {
            let b = match b {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            let mut keep = Vec::new();
            for row in 0..b.row_ids.len() {
                let ok = filter_at
                    .iter()
                    .all(|(i, f)| f.matches(&b.columns[*i].get(row)))
                    && text_at
                        .iter()
                        .all(|(i, f)| f.matches(&b.columns[*i].get(row)));
                if ok {
                    keep.push(row);
                }
            }
            if keep.is_empty() {
                return None;
            }
            Some(Ok(Batch {
                row_ids: keep.iter().map(|&i| b.row_ids[i]).collect(),
                columns: b.columns[..width].iter().map(|c| c.gather(&keep)).collect(),
            }))
        })))
    }

    pub(super) fn register(
        &mut self,
        name: &str,
        rename_cols: Option<&[String]>,
        rs: ResultSet,
    ) -> Result<()> {
        self.register_inner(name, name, rename_cols, rs)
    }

    /// Drops virtual tables allocated after `saved_next_id` and restores `next_id`, reclaiming
    /// per-iteration CTE / derived-table memory and budget guards on scope exit.
    pub(super) fn prune_since(&mut self, saved_next_id: u32) {
        let low = self.next_id;
        if low < saved_next_id {
            self.by_id
                .retain(|id, _| id.get() > saved_next_id || id.get() <= low);
            self.next_id = saved_next_id;
        }
    }

    /// Registers the materialized table `id` again, under a fresh internal synthetic name and with
    /// its columns named `names` (an item's column alias list); the rows are shared. Returns the
    /// new table's id.
    pub(super) fn renamed(&mut self, id: TableId, names: &[String]) -> Result<TableId> {
        let Some(vt) = self.by_id.get(&id) else {
            return Err(invalid(
                "internal error: only a materialized table can be renamed",
            ));
        };
        if names.len() != vt.def.columns.len() {
            return Err(invalid(format!(
                "table {:?} has {} columns available but {} columns specified",
                vt.def.name,
                vt.def.columns.len(),
                names.len()
            )));
        }
        let mut def = (*vt.def).clone();
        let copy = VirtualTable {
            def: std::sync::Arc::new(def.clone()),
            batches: std::sync::Arc::clone(&vt.batches),
            row_count: vt.row_count,
            _budget: std::rc::Rc::clone(&vt._budget),
        };
        let new_id = TableId::new(self.next_id);
        self.next_id = self
            .next_id
            .checked_sub(1)
            .ok_or_else(|| invalid("too many virtual tables"))?;
        def.id = new_id;
        for (c, n) in def.columns.iter_mut().zip(names) {
            c.name.clone_from(n);
        }
        let synth = format!("__rizzdb_derived_{}", new_id.get());
        self.by_name.insert(synth, new_id);
        self.by_id.insert(
            new_id,
            VirtualTable {
                def: std::sync::Arc::new(def),
                ..copy
            },
        );
        Ok(new_id)
    }

    /// Registers a materialized derived table or table function under a fresh internal synthetic
    /// name so its SQL alias never shadows sibling base tables, CTEs, or subqueries in `by_name`.
    pub(super) fn register_derived(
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
        rizzdb_sql::Limit::Columns.check(meta.len(), || "query".into())?;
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
            let meta_bytes = def.columns.iter().map(|c| c.name.len() + 48).sum::<usize>();
            let row_bytes: usize = rs
                .batches()
                .iter()
                .map(|b| {
                    b.len() * std::mem::size_of::<RowId>()
                        + crate::budget::columns_bytes(b.columns(), b.len())
                })
                .sum();
            guard.reserve(meta_bytes.saturating_add(row_bytes))?;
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
                def: std::sync::Arc::new(def),
                batches: std::sync::Arc::new(batches),
                row_count,
                _budget: std::rc::Rc::new(guard),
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

    fn table_def(&self, t: TableId) -> Result<std::sync::Arc<TableDef>> {
        if let Some(vt) = self.by_id.get(&t) {
            return Ok(vt.def.clone());
        }
        if let Some(lt) = self.lazy.get(&t) {
            return Ok(lt.def.clone());
        }
        self.inner.table_def(t)
    }

    fn live_tables(&self) -> Vec<TableDef> {
        self.inner.live_tables()
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        if self.is_virtual(t) {
            return Vec::new();
        }
        self.inner.indexes_of(t)
    }

    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        if let Some(vt) = self.by_id.get(&t) {
            return Ok(vt.to_rows());
        }
        if let Some(lt) = self.lazy.get(&t) {
            let columns: Vec<ColumnId> = (0..lt.def.columns.len())
                .filter_map(|i| u16::try_from(i).ok().map(ColumnId::new))
                .collect();
            let mut out = Vec::new();
            for b in lt.source.open(self.inner, columns)? {
                for (row_id, vals) in b?.rows() {
                    out.push((row_id, Row::new(vals)));
                }
            }
            return Ok(out);
        }
        self.inner.scan(t)
    }

    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        if self.is_virtual(t) {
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
        if self.is_virtual(t) {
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
        if self.is_virtual(t) {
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
        if self.is_virtual(t) {
            return Ok(Vec::new());
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range(t, range)
    }

    fn scan_range_chunks(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        on_chunk: &mut dyn FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    ) -> Result<()> {
        if self.is_virtual(t) {
            return Ok(());
        }
        self.inner.scan_range_chunks(t, range, limit_hint, on_chunk)
    }

    fn supports_index_extremes(&self, t: TableId) -> bool {
        if self.is_virtual(t) {
            return false;
        }
        self.inner.supports_index_extremes(t)
    }

    fn pk_extreme(&self, t: TableId, range: &KeyRange, max: bool) -> Result<Option<Vec<Value>>> {
        if self.is_virtual(t) {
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
        if self.is_virtual(t) {
            return Ok(None);
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range_columns(t, range, columns)
    }

    fn scan_range_stream<'r>(
        &'r self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &'r [ColumnId],
    ) -> Result<crate::reader::Batches<'r>> {
        if self.is_virtual(t) {
            // whole-read: a virtual table's rows, already in memory.
            let batch = self.scan_range_keep_columns(t, range, keep, columns)?;
            return Ok(Box::new(std::iter::once(Ok(batch))));
        }
        self.inner.scan_range_stream(t, range, keep, columns)
    }

    fn index_ranges_stream<'r>(
        &'r self,
        t: TableId,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &rizzdb_txn::IndexKeep,
        shared_limit: bool,
        columns: &'r [ColumnId],
    ) -> Result<crate::reader::Batches<'r>> {
        self.inner
            .index_ranges_stream(t, i, ranges, keep, shared_limit, columns)
    }

    fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if self.is_virtual(t) {
            let def = self.table_def(t)?;
            // whole-read: a virtual table's rows, already in memory.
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
        // whole-read: forwards the trait call to the wrapped reader.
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
        if self.is_virtual(t) {
            // whole-read: a virtual table's rows, already in memory.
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
        if self.is_virtual(t) {
            let def = self.table_def(t)?;
            let mut rows = self
                // whole-read: a virtual table's rows, already in memory.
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
            // whole-read: forwards the trait call to the wrapped reader.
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
        within: Option<&rizzdb_txn::Candidates>,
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
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner.fts_rank_scored(index, query, within, limit)
    }

    fn fts_rank_scored_with_ties(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner
            .fts_rank_scored_with_ties(index, query, within, limit)
    }

    fn fts_rank(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        self.inner.fts_rank(index, query, within, limit)
    }

    fn fetch_rows_columns(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        if self.lazy.contains_key(&t) {
            return Err(invalid("a pushdown scan is read whole, not by row id"));
        }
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
            for b in vt.batches.iter() {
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
        // whole-read: forwards the trait call to the wrapped reader.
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
        if let Some(lt) = self.lazy.get(&t) {
            return self.lazy_rows(lt, columns, &[], &[]);
        }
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
        if self.is_virtual(t) {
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
        if let Some(lt) = self.lazy.get(&t) {
            return self.lazy_rows(lt, columns, filter, text_filters);
        }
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
