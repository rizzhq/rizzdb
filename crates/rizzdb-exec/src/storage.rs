//! The engine's narrow view of storage (ADR-0079): definitions, estimates and the reads of one
//! physical scan's access paths. The transaction implements it; virtual tables will implement
//! the scan part.

use std::sync::Arc;

use rizzdb_core::{
    Batch, CatalogVersion, ColumnId, IndexDef, IndexId, KeyRange, Result, TableDef, TableId, Value,
    ValueRange,
};
use rizzdb_txn::Txn;
pub use rizzdb_txn::{BitmapScan, Estimate, FacetSelect, IndexKeep};

/// Batches of a read, pulled one at a time; dropping the iterator stops the read.
pub type Batches<'a> = Box<dyn Iterator<Item = Result<Batch>> + 'a>;

/// What the engine reads through.
pub trait Storage {
    /// The definition of table `t` in the snapshot.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, or the snapshot's error.
    fn table_def(&self, t: TableId) -> Result<Arc<TableDef>>;

    /// The indexes of table `t` in the snapshot.
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef>;

    /// Whether index `i` can serve reads (built and not dropped).
    fn index_readable(&self, i: IndexId) -> bool;

    /// About how many rows table `t` holds.
    fn table_rows_estimate(&self, t: TableId) -> Option<u64>;

    /// About how many entries of ordered index `i` fall in `range`.
    fn index_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64>;

    /// About how many rows bitmap scan `s` returns and the table holds; `None` when an index
    /// of it does not cover the snapshot now.
    fn bitmap_estimate(&self, s: &BitmapScan) -> Option<Estimate>;

    /// The rows bitmap scan `s` selects, without waiting for an index to cover the snapshot.
    ///
    /// # Errors
    ///
    /// `NotCovered` when an index of it does not cover the snapshot; the read's error.
    fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch>;

    /// The catalog version plans of this snapshot may be cached under; `None` while the
    /// snapshot holds uncommitted DDL.
    fn plan_catalog_version(&self) -> Option<CatalogVersion>;

    /// Every row of `t`, the given columns in order; a row passes `ranges` (one per column,
    /// already part of the predicate) when the storage can tell, and may pass anyway.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn scan<'a>(
        &'a self,
        t: TableId,
        columns: &'a [ColumnId],
        ranges: &'a [ValueRange],
    ) -> Result<Batches<'a>>;

    /// The rows of `t` whose single-column primary key is one of `keys`, in `keys` order,
    /// absent keys skipped.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn pk_points(&self, t: TableId, keys: &[Value], columns: &[ColumnId]) -> Result<Batch>;

    /// The rows of `t` whose primary key falls in `range` that `keep` keeps, in `RowId`
    /// order.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn pk_range<'a>(
        &'a self,
        t: TableId,
        range: &KeyRange,
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>>;

    /// The rows of the table of ordered index `i` whose entries fall in `ranges` that `keep`
    /// keeps (counted per range), in `RowId` order.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn index_ranges<'a>(
        &'a self,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>>;
}

impl Storage for Txn<'_> {
    fn table_def(&self, t: TableId) -> Result<Arc<TableDef>> {
        Txn::table_def(self, t)
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        Txn::indexes_of(self, t)
    }

    fn index_readable(&self, i: IndexId) -> bool {
        Txn::index_readable(self, i)
    }

    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        Txn::table_rows_estimate(self, t)
    }

    fn index_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        Txn::ordered_range_estimate(self, i, range)
    }

    fn bitmap_estimate(&self, s: &BitmapScan) -> Option<Estimate> {
        Txn::bitmap_estimate(self, s)
    }

    fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        Txn::try_bitmap_scan(self, s, columns)
    }

    fn plan_catalog_version(&self) -> Option<CatalogVersion> {
        Txn::plan_catalog_version(self)
    }

    fn scan<'a>(
        &'a self,
        t: TableId,
        columns: &'a [ColumnId],
        ranges: &'a [ValueRange],
    ) -> Result<Batches<'a>> {
        Ok(Box::new(Txn::table_columns(self, t, columns, ranges)?))
    }

    fn pk_points(&self, t: TableId, keys: &[Value], columns: &[ColumnId]) -> Result<Batch> {
        Txn::get_many_by_pk_batch(self, t, keys, columns)
    }

    fn pk_range<'a>(
        &'a self,
        t: TableId,
        range: &KeyRange,
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>> {
        Ok(Box::new(Txn::scan_range_cursor(
            self, t, range, keep, columns,
        )?))
    }

    fn index_ranges<'a>(
        &'a self,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>> {
        Ok(Box::new(Txn::index_ranges_cursor(
            self, i, ranges, keep, false, columns,
        )?))
    }
}
