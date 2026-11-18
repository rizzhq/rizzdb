//! What the query layer reads through (Phase 6 spec, "`Reader` trait"): catalog and the three
//! access paths of a transaction, each with the transaction's write-set overlay applied.

use nexdb_core::{
    Batch, Column, ColumnId, IndexDef, IndexId, KeyRange, ProjectionDef, ProjectionId, Result, Row,
    RowId, TableDef, TableId, Value, ValueRange,
};

/// A stream of batches ([`Reader::table_columns`], [`Reader::rows`]).
pub type Batches<'r> = Box<dyn Iterator<Item = Result<Batch>> + 'r>;
use nexdb_txn::Txn;

/// A snapshot to query: a read-write or read-only transaction (one type, ADR 0017).
pub trait Reader {
    /// Resolves a table name.
    fn table_id(&self, name: &str) -> Result<TableId>;
    /// The table's definition.
    fn table_def(&self, t: TableId) -> Result<TableDef>;
    /// The table's projections.
    fn projections_of(&self, t: TableId) -> Vec<ProjectionDef>;
    /// The table's indexes.
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef>;
    /// All rows, in `RowId` order.
    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>>;
    /// The row with this primary key (one value per key column, ADR 0025).
    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>>;
    /// Rows with key in `range`, in key order.
    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>>;
    /// A projection scan through the column path.
    fn scan_projection(&self, p: ProjectionId, filter: Option<&ValueRange>) -> Result<Batch>;
    /// A projection scan of some projected columns, in this order (Phase 7b spec).
    fn scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch>;
    /// [`Reader::scan_projection_columns`] for the automatic planner: `NotCovered` at once,
    /// without the bounded wait a forced query makes for a projection being rebuilt (Phase 11).
    fn try_scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        self.scan_projection_columns(p, columns, filter)
    }
    /// An index lookup.
    fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>>;
    /// Phase 23 (ADR 0029): rows with their tuple of ordered index `i` in `range`, in index
    /// order, at most `limit` (`Txn::index_range`). Default: `Unsupported`.
    fn index_range(
        &self,
        i: IndexId,
        range: &KeyRange,
        limit: Option<usize>,
    ) -> Result<Vec<(RowId, Row)>> {
        let _ = (range, limit);
        Err(nexdb_core::Error::Unsupported {
            message: format!("this reader has no ordered index {i}"),
        })
    }
    /// Phase 23 item 9: the rows of ordered index `i` in `range` that `keep` selects, in index
    /// order (`Txn::index_range_keep`). Default: `Unsupported`.
    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &nexdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        let _ = (range, keep);
        Err(nexdb_core::Error::Unsupported {
            message: format!("this reader has no ordered index {i}"),
        })
    }
    /// Phase 23 item 9: whether ordered index `i` is readable at the snapshot (the planner
    /// chooses only such indexes). Default: `false`.
    fn index_readable(&self, i: IndexId) -> bool {
        let _ = i;
        false
    }
    /// An index lookup as a batch of some table columns, in this order (Phase 7c spec).
    fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch>;
    /// Phase 15: the table-columns scan (`Txn::scan_table_columns`).
    fn scan_table_columns(
        &self,
        t: TableId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch>;
    /// [`Reader::index_scan`] for the automatic planner: `NotCovered` at once, without the
    /// bounded wait a forced query makes for an index being rebuilt (Phase 11).
    fn try_index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
        self.index_scan(i, value, columns)
    }
    /// Phase 24: [`nexdb_txn::Txn::bitmap_scan`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::bitmap_scan`.
    fn bitmap_scan(&self, s: &nexdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        let _ = (s, columns);
        Err(unsupported("bitmap_scan"))
    }
    /// Phase 24: [`Reader::bitmap_scan`] without the re-attach wait. Default: `bitmap_scan`.
    ///
    /// # Errors
    ///
    /// As `Txn::try_bitmap_scan`.
    fn try_bitmap_scan(&self, s: &nexdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.bitmap_scan(s, columns)
    }
    /// Phase 24 (review of items 9–10, M1): whether projection `p` covers the snapshot now,
    /// without waiting ([`nexdb_txn::Txn::projection_covers`], the test a bitmap scan makes
    /// before fetching from a projection). Default: `false`.
    fn projection_covers(&self, p: ProjectionId) -> bool {
        let _ = p;
        false
    }
    /// Phase 24: [`nexdb_txn::Txn::bitmap_estimate`]. Default: `None` (no estimate).
    fn bitmap_estimate(&self, s: &nexdb_txn::BitmapScan) -> Option<nexdb_txn::Estimate> {
        let _ = s;
        None
    }
    /// Phase 24: [`nexdb_txn::Txn::facet_counts_filtered`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::facet_counts_filtered`.
    fn facet_counts_filtered(&self, r: &nexdb_txn::FacetRequest) -> Result<nexdb_txn::FacetCounts> {
        let _ = r;
        Err(unsupported("facet_counts_filtered"))
    }
    /// Phase 24: [`Reader::facet_counts_filtered`] without the re-attach wait. Default:
    /// `facet_counts_filtered`.
    ///
    /// # Errors
    ///
    /// As `Txn::try_facet_counts_filtered`.
    fn try_facet_counts_filtered(
        &self,
        r: &nexdb_txn::FacetRequest,
    ) -> Result<nexdb_txn::FacetCounts> {
        self.facet_counts_filtered(r)
    }
    /// Phase 24: [`nexdb_txn::Txn::facet_candidates`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::facet_candidates`.
    fn facet_candidates(&self, r: &nexdb_txn::FacetRequest, columns: &[ColumnId]) -> Result<Batch> {
        let _ = (r, columns);
        Err(unsupported("facet_candidates"))
    }
    /// Phase 24: [`Reader::facet_candidates`] without the re-attach wait (the automatic
    /// `Fetch` path). Default: `facet_candidates`.
    ///
    /// # Errors
    ///
    /// As `Txn::try_facet_candidates`.
    fn try_facet_candidates(
        &self,
        r: &nexdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.facet_candidates(r, columns)
    }
    /// Phase 24: [`nexdb_txn::Txn::facet_candidates_estimate`]. Default: `None`.
    fn facet_candidates_estimate(
        &self,
        r: &nexdb_txn::FacetRequest,
    ) -> Option<nexdb_txn::Estimate> {
        let _ = r;
        None
    }
    /// Phase 21: [`Reader::scan_table_columns`] as a stream of batches in `RowId` order
    /// (`Txn::table_columns`). Default: the one collected batch.
    ///
    /// # Errors
    ///
    /// As [`Reader::scan_table_columns`].
    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: Option<&'r ValueRange>,
    ) -> Result<Batches<'r>> {
        Ok(Box::new(std::iter::once(
            self.scan_table_columns(t, columns, filter),
        )))
    }
    /// Phase 21: the row path's rows (`Reader::scan`) as a stream of batches of `columns`
    /// (table columns, in this order), `RowId` order (`Txn::rows_columns`). Default:
    /// [`Reader::scan`] as one batch.
    ///
    /// # Errors
    ///
    /// As [`Reader::scan`].
    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        let def = self.table_def(t)?;
        let rows = self.scan(t)?;
        Ok(Box::new(std::iter::once(Ok(rows_batch(
            &def, &rows, columns,
        )))))
    }
}

/// `rows` (in `RowId` order) as a batch of `columns` of `def`, as `Row::slot` reads them.
pub(crate) fn rows_batch(def: &TableDef, rows: &[(RowId, Row)], columns: &[ColumnId]) -> Batch {
    let mut out: Vec<Column> = columns
        .iter()
        .map(|c| Column::with_capacity(def.columns[c.index()].data_type, rows.len()))
        .collect();
    let mut row_ids = Vec::with_capacity(rows.len());
    for (id, row) in rows {
        row_ids.push(*id);
        for (col, c) in out.iter_mut().zip(columns) {
            col.push(row.slot(def, *c));
        }
    }
    Batch {
        row_ids,
        columns: out,
    }
}

impl Reader for Txn<'_> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        self.table(name)
    }
    fn table_def(&self, t: TableId) -> Result<TableDef> {
        Txn::table_def(self, t)
    }
    fn projections_of(&self, t: TableId) -> Vec<ProjectionDef> {
        Txn::projections_of(self, t)
    }
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        Txn::indexes_of(self, t)
    }
    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        Txn::scan(self, t)
    }
    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        Txn::get_by_pk(self, t, key)
    }
    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        Txn::scan_range(self, t, range)
    }
    fn scan_projection(&self, p: ProjectionId, filter: Option<&ValueRange>) -> Result<Batch> {
        Txn::scan_projection(self, p, filter)
    }
    fn scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        Txn::scan_projection_columns(self, p, columns, filter)
    }
    fn try_scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        Txn::try_scan_projection_columns(self, p, columns, filter)
    }
    fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        Txn::index_lookup(self, i, value)
    }
    fn index_range(
        &self,
        i: IndexId,
        range: &KeyRange,
        limit: Option<usize>,
    ) -> Result<Vec<(RowId, Row)>> {
        Txn::index_range(self, i, range, limit)
    }
    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &nexdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        Txn::index_range_keep(self, i, range, keep)
    }
    fn index_readable(&self, i: IndexId) -> bool {
        Txn::index_readable(self, i)
    }
    fn scan_table_columns(
        &self,
        t: TableId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        Txn::scan_table_columns(self, t, columns, filter)
    }
    fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
        Txn::index_scan(self, i, value, columns)
    }
    fn try_index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
        Txn::try_index_scan(self, i, value, columns)
    }
    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: Option<&'r ValueRange>,
    ) -> Result<Batches<'r>> {
        Ok(Box::new(Txn::table_columns(self, t, columns, filter)?))
    }
    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        Ok(Box::new(Txn::rows_columns(self, t, columns)?))
    }
    fn bitmap_scan(&self, s: &nexdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        Txn::bitmap_scan(self, s, columns)
    }
    fn try_bitmap_scan(&self, s: &nexdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        Txn::try_bitmap_scan(self, s, columns)
    }
    fn bitmap_estimate(&self, s: &nexdb_txn::BitmapScan) -> Option<nexdb_txn::Estimate> {
        Txn::bitmap_estimate(self, s)
    }
    fn projection_covers(&self, p: ProjectionId) -> bool {
        Txn::projection_covers(self, p)
    }
    fn facet_counts_filtered(&self, r: &nexdb_txn::FacetRequest) -> Result<nexdb_txn::FacetCounts> {
        Txn::facet_counts_filtered(self, r)
    }
    fn try_facet_counts_filtered(
        &self,
        r: &nexdb_txn::FacetRequest,
    ) -> Result<nexdb_txn::FacetCounts> {
        Txn::try_facet_counts_filtered(self, r)
    }
    fn facet_candidates(&self, r: &nexdb_txn::FacetRequest, columns: &[ColumnId]) -> Result<Batch> {
        Txn::facet_candidates(self, r, columns)
    }
    fn try_facet_candidates(
        &self,
        r: &nexdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        Txn::try_facet_candidates(self, r, columns)
    }
    fn facet_candidates_estimate(
        &self,
        r: &nexdb_txn::FacetRequest,
    ) -> Option<nexdb_txn::Estimate> {
        Txn::facet_candidates_estimate(self, r)
    }
}

/// The error of a [`Reader`] default for a read the reader does not offer.
fn unsupported(read: &str) -> nexdb_core::Error {
    nexdb_core::Error::Unsupported {
        message: format!("this reader has no {read}"),
    }
}
