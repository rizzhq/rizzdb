//! What the query layer reads through (Phase 6 spec, "`Reader` trait"): catalog and the three
//! access paths of a transaction, each with the transaction's write-set overlay applied.

use nexdb_core::{
    Batch, ColumnId, IndexDef, IndexId, KeyRange, ProjectionDef, ProjectionId, Result, Row, RowId,
    TableDef, TableId, Value, ValueRange,
};
use nexdb_txn::{ReadTxn, Txn};

/// A snapshot to query: a read-write or read-only transaction.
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
    /// An index lookup.
    fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>>;
    /// An index lookup as a batch of some table columns, in this order (Phase 7c spec).
    fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch>;
}

macro_rules! impl_reader {
    ($t:ty) => {
        impl Reader for $t {
            fn table_id(&self, name: &str) -> Result<TableId> {
                self.table(name)
            }
            fn table_def(&self, t: TableId) -> Result<TableDef> {
                <$t>::table_def(self, t)
            }
            fn projections_of(&self, t: TableId) -> Vec<ProjectionDef> {
                <$t>::projections_of(self, t)
            }
            fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
                <$t>::indexes_of(self, t)
            }
            fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
                <$t>::scan(self, t)
            }
            fn get_by_pk(&self, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>> {
                <$t>::get_by_pk(self, t, key)
            }
            fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
                <$t>::scan_range(self, t, range)
            }
            fn scan_projection(
                &self,
                p: ProjectionId,
                filter: Option<&ValueRange>,
            ) -> Result<Batch> {
                <$t>::scan_projection(self, p, filter)
            }
            fn scan_projection_columns(
                &self,
                p: ProjectionId,
                columns: &[ColumnId],
                filter: Option<&ValueRange>,
            ) -> Result<Batch> {
                <$t>::scan_projection_columns(self, p, columns, filter)
            }
            fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
                <$t>::index_lookup(self, i, value)
            }
            fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
                <$t>::index_scan(self, i, value, columns)
            }
        }
    };
}

impl_reader!(Txn<'_>);
impl_reader!(ReadTxn<'_>);
