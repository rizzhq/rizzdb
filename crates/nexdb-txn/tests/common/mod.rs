//! Shared test helpers: the engine as a `HistoryTarget`.

#![allow(dead_code, clippy::unwrap_used)]

use nexdb_core::{
    ColumnId, Error, KeyRange, ProjectionId, Row, RowId, Snapshot, TableDefInput, TableId,
    Timestamp, Value, ValueRange,
};
use nexdb_model::history::HistoryTarget;
use nexdb_txn::{Engine, Txn};

/// Drives an engine with Phase 0 histories.
pub struct EngineTarget<'e> {
    pub engine: &'e Engine,
    /// Projection scans answered by the column path.
    pub column_scans: usize,
    /// Projection scans whose snapshot was permanently below coverage (row-store fallback).
    pub fallback_scans: usize,
}

impl<'e> EngineTarget<'e> {
    pub fn new(engine: &'e Engine) -> Self {
        Self {
            engine,
            column_scans: 0,
            fallback_scans: 0,
        }
    }
}

/// The projection histories use.
pub const ITEMS_PROJECTION: ProjectionId = ProjectionId::ZERO;

impl<'e> HistoryTarget for EngineTarget<'e> {
    type Txn = Txn<'e>;
    fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error> {
        self.engine.create_table(def)
    }
    fn begin(&mut self) -> Txn<'e> {
        self.engine.begin()
    }
    fn snapshot(&self, txn: &Txn<'e>) -> Snapshot {
        txn.snapshot()
    }
    fn insert(&mut self, txn: &mut Txn<'e>, table: TableId, row: Row) -> Result<RowId, Error> {
        txn.insert(table, row)
    }
    fn update(
        &mut self,
        txn: &mut Txn<'e>,
        table: TableId,
        id: RowId,
        row: Row,
    ) -> Result<(), Error> {
        txn.update(table, id, row)
    }
    fn delete(&mut self, txn: &mut Txn<'e>, table: TableId, id: RowId) -> Result<(), Error> {
        txn.delete(table, id)
    }
    fn get_by_pk(
        &self,
        txn: &Txn<'e>,
        table: TableId,
        key: &Value,
    ) -> Result<Option<(RowId, Row)>, Error> {
        txn.get_by_pk(table, key)
    }
    fn scan(&self, txn: &Txn<'e>, table: TableId) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan(table)
    }
    fn scan_range(
        &self,
        txn: &Txn<'e>,
        table: TableId,
        range: &KeyRange,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan_range(table, range)
    }
    fn commit(&mut self, txn: Txn<'e>) -> Result<Option<Timestamp>, Error> {
        txn.commit()
    }
    fn abort(&mut self, txn: Txn<'e>) {
        txn.abort();
    }
    fn gc(&mut self) {
        self.engine.gc();
    }
    fn create_items_projection(&mut self) {
        let columns = vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)];
        self.engine
            .create_projection("items_p", TableId::ZERO, columns)
            .unwrap();
    }
    fn scan_projection(
        &mut self,
        txn: &Txn<'e>,
        filter: Option<&ValueRange>,
    ) -> Result<Vec<(RowId, Vec<Value>)>, Error> {
        let ts = txn.snapshot().read_ts;
        let batch = if self.engine.wait_for_coverage(
            ITEMS_PROJECTION,
            ts,
            std::time::Duration::from_secs(5),
        ) {
            self.column_scans += 1;
            txn.scan_projection(ITEMS_PROJECTION, filter)?
        } else {
            self.fallback_scans += 1;
            txn.scan_projected(ITEMS_PROJECTION, filter)?
        };
        Ok(batch.rows())
    }
    fn pump(&mut self, steps: u32) {
        for _ in 0..steps {
            self.engine.maintain();
        }
    }
    fn compact(&mut self) {
        self.engine.compact(ITEMS_PROJECTION);
    }
}
