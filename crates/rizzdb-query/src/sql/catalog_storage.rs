//! The system catalog views as scan sources of the new engine (ADR-0079): a [`Storage`] that
//! answers the views' table ids with their rows and forwards every other read to the
//! transaction.

use std::sync::Arc;

use rizzdb_core::{
    Batch, CatalogVersion, ColumnId, IndexDef, IndexId, KeyRange, Result, RowId, TableDef, TableId,
    Value,
};
use rizzdb_exec::storage::{Batches, BitmapScan, Estimate, IndexKeep, Storage};
use rizzdb_txn::{Candidates, JsonBitmapPred};

use super::pg_catalog::{CatalogReader, CatalogView};
use crate::Reader;

/// The transaction's reads, with the catalog views as full-scan-only tables (no keys, no
/// indexes).
pub(super) struct CatalogStorage<'a, R: Reader> {
    views: CatalogReader<'a, R>,
    txn: &'a dyn Storage,
}

impl<'a, R: Reader> CatalogStorage<'a, R> {
    pub(super) fn new(reader: &'a R, txn: &'a dyn Storage) -> Self {
        Self {
            views: CatalogReader::new(reader),
            txn,
        }
    }
}

impl<R: Reader> Storage for CatalogStorage<'_, R> {
    fn table_def(&self, t: TableId) -> Result<Arc<TableDef>> {
        self.views.table_def(t)
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        if CatalogView::is_view(t) {
            return Vec::new();
        }
        self.txn.indexes_of(t)
    }

    fn index_readable(&self, i: IndexId) -> bool {
        self.txn.index_readable(i)
    }

    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        if CatalogView::is_view(t) {
            return None;
        }
        self.txn.table_rows_estimate(t)
    }

    fn index_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        self.txn.index_range_estimate(i, range)
    }

    fn bitmap_estimate(&self, s: &BitmapScan) -> Option<Estimate> {
        self.txn.bitmap_estimate(s)
    }

    fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.txn.bitmap_scan(s, columns)
    }

    fn bitmap_scan_with_json(
        &self,
        s: &BitmapScan,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        self.txn.bitmap_scan_with_json(s, columns, json_projs)
    }

    fn plan_catalog_version(&self) -> Option<CatalogVersion> {
        Storage::plan_catalog_version(self.txn)
    }

    fn scan<'b>(
        &'b self,
        t: TableId,
        columns: &'b [ColumnId],
        filters: &'b rizzdb_exec::storage::ScanFilters,
    ) -> Result<Batches<'b>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            // The scan's JSON-path reads come after the columns, read from their JSON columns.
            let mut fetch = columns.to_vec();
            let sources: Vec<usize> = filters
                .projs
                .iter()
                .map(|p| {
                    fetch
                        .iter()
                        .position(|c| *c == p.column)
                        .unwrap_or_else(|| {
                            fetch.push(p.column);
                            fetch.len() - 1
                        })
                })
                .collect();
            let batch = self.views.materialize_batch(view, &fetch)?;
            let batch =
                rizzdb_exec::storage::project_json(batch, columns.len(), &filters.projs, &sources);
            return Ok(Box::new(std::iter::once(Ok(batch))));
        }
        self.txn.scan(t, columns, filters)
    }

    fn scan_filters_rows(&self, t: TableId) -> bool {
        CatalogView::from_table_id(t).is_none()
    }

    fn pk_points(&self, t: TableId, keys: &[Value], columns: &[ColumnId]) -> Result<Batch> {
        self.txn.pk_points(t, keys, columns)
    }

    fn pk_point(
        &self,
        t: TableId,
        key: &Value,
        columns: &[ColumnId],
    ) -> Result<Option<Vec<Value>>> {
        self.txn.pk_point(t, key, columns)
    }

    fn index_ranges<'b>(
        &'b self,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &IndexKeep,
        columns: &'b [ColumnId],
    ) -> Result<Batches<'b>> {
        self.txn.index_ranges(i, ranges, keep, columns)
    }

    fn rows_by_id(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        self.txn.rows_by_id(t, ids, columns)
    }

    fn rows_by_id_with_json(
        &self,
        t: TableId,
        ids: &[RowId],
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        self.txn.rows_by_id_with_json(t, ids, columns, json_projs)
    }

    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        self.txn.index_range_count(i, range)
    }

    fn ordered_filter_limit(
        &self,
        t: TableId,
        index: IndexId,
        range: &KeyRange,
        cut: &rizzdb_exec::storage::Cut<'_>,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&rizzdb_core::Row) -> bool,
    ) -> Result<Option<Batch>> {
        self.txn
            .ordered_filter_limit(t, index, range, cut, predicate_columns, columns, predicate)
    }

    fn reads_extremes(&self, t: TableId) -> bool {
        !CatalogView::is_view(t) && self.txn.reads_extremes(t)
    }

    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.txn.index_extreme(i, range, reverse)
    }

    fn index_extreme_within(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
        allowed: &Candidates,
        max_walk: usize,
    ) -> Result<Option<Option<Vec<Value>>>> {
        self.txn
            .index_extreme_within(i, range, reverse, allowed, max_walk)
    }

    fn json_bitmap(&self, i: IndexId, preds: &[JsonBitmapPred<'_>]) -> Result<Candidates> {
        self.txn.json_bitmap(i, preds)
    }

    fn bitmap_rows(&self, s: &rizzdb_exec::storage::BitmapScan) -> Result<Option<Candidates>> {
        self.txn.bitmap_rows(s)
    }

    fn table_row_count(&self, t: TableId) -> Result<Option<u64>> {
        if CatalogView::is_view(t) {
            return Ok(None);
        }
        self.txn.table_row_count(t)
    }

    fn facet_counts(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::FacetCounts>> {
        if CatalogView::is_view(r.table) {
            return Ok(None);
        }
        self.txn.facet_counts(r)
    }

    fn json_sql_group_counts(
        &self,
        i: IndexId,
        base: Option<&Candidates>,
        ranges: &[(String, rizzdb_core::DataType, rizzdb_core::ValueRange)],
        selections: &[(String, Vec<Value>)],
        path: &str,
        target: rizzdb_core::DataType,
    ) -> Result<Option<Vec<(Value, usize)>>> {
        self.txn
            .json_sql_group_counts(i, base, ranges, selections, path, target)
    }

    fn fts_matched(
        &self,
        index: &str,
        query: &str,
        within: Option<&Candidates>,
    ) -> Result<Candidates> {
        self.txn.fts_matched(index, query, within)
    }

    fn fts_ranked(
        &self,
        index: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        ties: bool,
    ) -> Result<Vec<(RowId, f32)>> {
        self.txn.fts_ranked(index, query, within, limit, ties)
    }

    fn lock_row(
        &self,
        t: TableId,
        id: RowId,
        mode: rizzdb_core::LockMode,
        wait: rizzdb_core::LockWait,
    ) -> Result<rizzdb_core::LockOutcome> {
        self.txn.lock_row(t, id, mode, wait)
    }

    fn is_read_only(&self) -> bool {
        self.txn.is_read_only()
    }

    fn create_spill_file(&self) -> Option<rizzdb_txn::SpillFile> {
        self.txn.create_spill_file()
    }
}
