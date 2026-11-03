//! Shared test helpers: the engine as a `HistoryTarget`.

#![allow(dead_code, clippy::unwrap_used)]

use nexdb_core::query::Query;
use nexdb_core::{
    ColumnId, Error, IndexId, KeyRange, ProjectionId, Row, RowId, Snapshot, TableDefInput, TableId,
    Timestamp, Value, ValueRange,
};
use nexdb_model::history::{HistoryTarget, OpResult};
use nexdb_txn::testing::ShadowValidator;
use nexdb_txn::{Engine, Txn};

/// Drives an engine with Phase 0 histories.
pub struct EngineTarget<'e> {
    pub engine: &'e Engine,
    /// Projection scans answered by the column path.
    pub column_scans: usize,
    /// Projection scans whose snapshot was permanently below coverage (row-store fallback).
    pub fallback_scans: usize,
    /// Index lookups and facet counts answered by the index path.
    pub index_scans: usize,
    /// Index queries whose snapshot was permanently below coverage (scan fallback).
    pub index_fallbacks: usize,
    /// Runs `Op::Query` (set by the query crate's tests, which can depend on `nexdb-query`).
    pub query_hook: Option<QueryHook<'e>>,
    /// Checks every committed record against the full row-level rules (Phase 10 spec).
    pub validator: ShadowValidator,
}

/// Runs a logical query in a transaction.
pub type QueryHook<'e> = Box<dyn FnMut(&Txn<'e>, &Query) -> OpResult + 'e>;

impl<'e> EngineTarget<'e> {
    pub fn new(engine: &'e Engine) -> Self {
        Self {
            engine,
            column_scans: 0,
            fallback_scans: 0,
            index_scans: 0,
            index_fallbacks: 0,
            query_hook: None,
            validator: ShadowValidator::attach(engine).unwrap(),
        }
    }

    /// Whether the index path can answer at `ts` (waiting for maintenance); counts the outcome.
    fn index_covers(&mut self, ts: Timestamp) -> bool {
        let covered =
            self.engine
                .wait_for_index(ITEMS_INDEX, ts, std::time::Duration::from_secs(5));
        if covered {
            self.index_scans += 1;
        } else {
            self.index_fallbacks += 1;
        }
        covered
    }
}

/// The projection histories use.
pub const ITEMS_PROJECTION: ProjectionId = ProjectionId::ZERO;

/// The index on `items.category` histories use.
pub const ITEMS_INDEX: IndexId = IndexId::ZERO;

impl<'e> HistoryTarget for EngineTarget<'e> {
    type Txn = Txn<'e>;
    fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error> {
        self.engine.create_table(def)
    }
    fn begin(&mut self) -> Txn<'e> {
        self.engine.begin()
    }
    fn begin_read_only(&mut self) -> Txn<'e> {
        self.engine.begin_read_only()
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
        let result = txn.commit();
        self.validator.drain();
        result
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
    fn create_items_index(&mut self) {
        self.engine
            .create_index("items_category", TableId::ZERO, ColumnId::new(1))
            .unwrap();
    }
    fn index_lookup(
        &mut self,
        txn: &Txn<'e>,
        category: &Value,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        if self.index_covers(txn.snapshot().read_ts) {
            let rows = txn.index_lookup(ITEMS_INDEX, category)?;
            // The batch form agrees (Phase 7c): all four columns, from a covering projection
            // of all of them if there is one, else the row store.
            let all = [
                ColumnId::ZERO,
                ColumnId::new(1),
                ColumnId::new(2),
                ColumnId::new(3),
            ];
            let batch = txn.index_scan(ITEMS_INDEX, category, &all)?;
            let expected: Vec<_> = rows
                .iter()
                .map(|(id, r)| (*id, r.values().to_vec()))
                .collect();
            assert_eq!(batch.rows(), expected, "index_scan");
            Ok(rows)
        } else {
            txn.lookup_by_scan(ITEMS_INDEX, category)
        }
    }
    fn facet_counts(&mut self, txn: &Txn<'e>) -> Result<Vec<(Value, usize)>, Error> {
        if self.index_covers(txn.snapshot().read_ts) {
            txn.facet_counts(ITEMS_INDEX)
        } else {
            txn.facets_by_scan(ITEMS_INDEX)
        }
    }
    fn query(&mut self, txn: &Txn<'e>, query: &Query) -> OpResult {
        let hook = self
            .query_hook
            .as_mut()
            .expect("Op::Query needs a query hook (nexdb-query tests)");
        hook(txn, query)
    }
    fn rebuild_index(&mut self) {
        self.engine.rebuild_index(ITEMS_INDEX);
    }
}
