//! Shared test helpers: the engine as a `HistoryTarget`.

#![allow(dead_code, clippy::unwrap_used)]

use nexdb_core::{Error, KeyRange, Row, RowId, Snapshot, TableDefInput, TableId, Timestamp, Value};
use nexdb_model::history::HistoryTarget;
use nexdb_txn::{Engine, Txn};

/// Drives an engine with Phase 0 histories.
pub struct EngineTarget<'e> {
    pub engine: &'e Engine,
}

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
}
