//! What the query layer reads through (Phase 6 spec, "`Reader` trait"): catalog and the three
//! access paths of a transaction, each with the transaction's write-set overlay applied.

use nexdb_core::{
    Batch, ColumnId, IndexDef, IndexId, KeyRange, ProjectionDef, ProjectionId, Result, Row, RowId,
    TableDef, TableId, Value, ValueRange,
};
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
    /// The row with this primary key.
    fn get_by_pk(&self, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>>;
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
    fn get_by_pk(&self, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>> {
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
}
