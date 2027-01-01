//! Shared test helpers: the engine as a `HistoryTarget`.

#![allow(dead_code, clippy::unwrap_used)]

use rizzdb_core::{
    ColumnId, Error, IndexId, KeyRange, Row, RowId, Snapshot, TableDefInput, TableId, Timestamp,
    Value,
};
use rizzdb_model::Query;
use rizzdb_model::history::{
    FacetAnswer, FacetCond, FacetTable, HistoryTarget, IndexBounds, OpResult,
};
use rizzdb_txn::testing::ShadowValidator;
use rizzdb_txn::{Durability, Engine, Txn};

/// Drives an engine with model histories.
pub struct EngineTarget<'e> {
    pub engine: &'e Engine,
    /// Index lookups and facet counts answered by the index path.
    pub index_scans: usize,
    /// Index queries whose snapshot was permanently below coverage (scan fallback).
    pub index_fallbacks: usize,
    /// Runs `Op::Query` (set by the query crate's tests, which can depend on `rizzdb-query`).
    pub query_hook: Option<QueryHook<'e>>,
    /// Checks every committed record against the full row-level rules.
    pub validator: ShadowValidator,
    /// Random storage work after commits (with LSM tables every history freezes,
    /// flushes and compacts between its operations): `maintain_storage()`
    /// with this probability, from a deterministic sequence. 0 disables it.
    pub storage_ratio: f64,
    storage_rng: u64,
    /// `maintain_storage()` calls that did work.
    pub storage_steps: usize,
    /// The probability that a commit is `Durability::Async` (from its own
    /// deterministic sequence; 0, the default, keeps every commit `Sync`).
    pub async_ratio: f64,
    async_rng: u64,
    /// The highest acknowledged `Sync` commit (it must survive every crash).
    pub sync_acked: Option<Timestamp>,
    /// Each history slot's latest ordered index, and its table.
    pub ordered_slots: std::collections::BTreeMap<u8, (IndexId, TableId)>,
    /// Acknowledged `Async` commits.
    pub async_commits: usize,
    /// The bitmap indexes on `lines(sku)` and `lines(day)`, once created.
    pub lines_indexes: Option<[IndexId; 2]>,
    /// The latest `lines` facet index, its create commit, and whether it is
    /// dropped.
    pub lines_facet: Option<(IndexId, Timestamp, bool)>,
    /// Facet ops answered by the engine's filtered counts or bitmap scan.
    pub facet_reads: usize,
    /// Facet ops whose snapshot an involved index did not cover (answered from the
    /// scan, as `facets_by_scan` does for `Facets`).
    pub facet_fallbacks: usize,
    /// Fallbacks on the `lines` facet index, kept
    /// apart so a test can require none (a fallback answers from the model's own banding).
    pub facet_index_fallbacks: usize,
    /// Engine-answered `lines` counts over both indexes
    /// while exactly one of them had a non-empty dirty set (one index rechecks, the other
    /// does not).
    pub lines_one_dirty: usize,
    /// `RebuildIndex` ops that also rebuilt `lines(sku)`.
    pub lines_rebuilds: usize,
    /// Engine-answered `lines` facet ops after a `lines(sku)` rebuild.
    pub lines_reads_after_rebuild: usize,
    /// Latest `items` FTS index (`Some((id, dropped))`).
    pub items_fts: Option<(IndexId, bool)>,
    /// `fts_search` queries answered by the engine.
    pub fts_searches: usize,
    /// Latest `items` JSON bitmap index (`Some((id, created, dropped))`).
    pub items_json_bitmap: Option<(IndexId, Timestamp, bool)>,
    /// `json_bitmap_eval` queries answered by the index.
    pub json_bitmap_reads: usize,
    /// `json_bitmap_eval` queries that fell back on `NotCovered` while live.
    pub json_bitmap_fallbacks: usize,
    /// `Engine::bulk_load` calls completed.
    pub bulk_loads: usize,
    /// Dynamic `IndexId` of `items_category` created by `create_items_index`.
    pub items_index: Option<IndexId>,
}

/// A uniform draw in [0, 1) from a splitmix64 counter.
fn splitmix(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    #[allow(clippy::cast_precision_loss)]
    let u = (z >> 11) as f64 / (1u64 << 53) as f64;
    u
}

/// Runs a logical query in a transaction.
pub type QueryHook<'e> = Box<dyn FnMut(&Txn<'e>, &Query) -> OpResult + 'e>;

impl<'e> EngineTarget<'e> {
    fn items_index(&self) -> IndexId {
        self.items_index.unwrap_or(ITEMS_INDEX)
    }

    /// The encoded columns of `slot`'s index at the snapshot.
    fn slot_columns(&self, txn: &Txn<'e>, slot: u8) -> Vec<rizzdb_core::IndexColumn> {
        let (_, table) = self.ordered_slots[&slot];
        let def = txn.table_def(table).expect("the slot's table");
        rizzdb_model::history::ordered_slot(slot)
            .1
            .iter()
            .map(|c| rizzdb_core::IndexColumn::of(&def, *c))
            .collect()
    }

    pub fn new(engine: &'e Engine) -> Self {
        Self {
            engine,
            index_scans: 0,
            index_fallbacks: 0,
            query_hook: None,
            validator: ShadowValidator::attach(engine).unwrap(),
            storage_ratio: 0.1,
            storage_rng: 0x9e37_79b9_7f4a_7c15,
            storage_steps: 0,
            async_ratio: 0.0,
            async_rng: 0x2545_f491_4f6c_dd1d,
            sync_acked: None,
            async_commits: 0,
            ordered_slots: std::collections::BTreeMap::new(),
            lines_indexes: None,
            lines_facet: None,
            facet_reads: 0,
            facet_fallbacks: 0,
            facet_index_fallbacks: 0,
            lines_one_dirty: 0,
            lines_rebuilds: 0,
            lines_reads_after_rebuild: 0,
            items_fts: None,
            fts_searches: 0,
            items_json_bitmap: None,
            json_bitmap_reads: 0,
            json_bitmap_fallbacks: 0,
            bulk_loads: 0,
            items_index: None,
        }
    }

    /// The bitmap indexes of `facet`'s positions.
    fn facet_indexes(&self, facet: FacetTable) -> Vec<IndexId> {
        match facet {
            FacetTable::Items => vec![self.items_index()],
            FacetTable::Lines => self.lines_indexes.expect("the lines indexes").to_vec(),
            FacetTable::LinesFacet => vec![self.lines_facet.expect("a facet index").0; 5],
        }
    }

    /// The index position of `facet`'s position `p`.
    fn facet_at(&self, facet: FacetTable, p: u8) -> rizzdb_txn::IndexColumn {
        let index = self.facet_indexes(facet)[usize::from(p)];
        match facet {
            FacetTable::LinesFacet => rizzdb_txn::IndexColumn::new(index, p),
            _ => index.into(),
        }
    }

    /// Whether every index of `positions` covers `ts` (waiting for maintenance).
    /// The facet index answers by itself (`UnknownIndex` before its creation,
    /// `NotCovered` once dropped, as the model predicts); while it is live and the snapshot is
    /// not older than its creation, this waits for it as for the others.
    fn facet_covers(&self, facet: FacetTable, positions: &[u8], ts: Timestamp) -> bool {
        if facet == FacetTable::LinesFacet {
            let (id, created, dropped) = self.lines_facet.expect("a facet index");
            return dropped
                || ts < created
                || self
                    .engine
                    .wait_for_index(id, ts, std::time::Duration::from_secs(5));
        }
        let indexes = self.facet_indexes(facet);
        positions.iter().all(|p| {
            self.engine.wait_for_index(
                indexes[usize::from(*p)],
                ts,
                std::time::Duration::from_secs(5),
            )
        })
    }

    fn facet_select(&self, facet: FacetTable, (p, values): &FacetCond) -> rizzdb_txn::FacetSelect {
        let at = self.facet_at(facet, *p);
        rizzdb_txn::FacetSelect::new(at.index, at.position, values.clone())
    }

    /// Whether to run storage work now (splitmix64 of a counter: deterministic per history).
    fn storage_roll(&mut self) -> bool {
        if self.storage_ratio <= 0.0 {
            return false;
        }
        splitmix(&mut self.storage_rng) < self.storage_ratio
    }

    /// Whether the index path can answer at `ts` (waiting for maintenance); counts the outcome.
    fn index_covers(&mut self, ts: Timestamp) -> bool {
        let covered =
            self.engine
                .wait_for_index(self.items_index(), ts, std::time::Duration::from_secs(5));
        if covered {
            self.index_scans += 1;
        } else {
            self.index_fallbacks += 1;
        }
        covered
    }
}

/// The index on `items.category` single-table histories use (after `items_pkey` at `IndexId(0)`).
pub const ITEMS_INDEX: IndexId = IndexId::new(1);
/// The name of the history's bitmap index on `items(id)` (`HistoryConfig::id_index`).
pub const ITEMS_ID_INDEX: &str = "items_id";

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
    fn update_columns(
        &mut self,
        txn: &mut Txn<'e>,
        table: TableId,
        id: RowId,
        columns: &[(ColumnId, Value)],
    ) -> Result<(), Error> {
        txn.update_columns(table, id, columns)
    }
    fn delete(&mut self, txn: &mut Txn<'e>, table: TableId, id: RowId) -> Result<(), Error> {
        txn.delete(table, id)
    }
    fn get_by_pk(
        &self,
        txn: &Txn<'e>,
        table: TableId,
        key: &[Value],
    ) -> Result<Option<(RowId, Row)>, Error> {
        txn.get_by_pk(table, key)
    }
    /// `Txn::scan`, checked against the whole-row batch stream (`Txn::rows`):
    /// both results are equal, or every differing one is
    /// `SnapshotTooOld` of a pin that is no longer live (an exclusion between the two reads).
    fn scan(&self, txn: &Txn<'e>, table: TableId) -> Result<Vec<(RowId, Row)>, Error> {
        let rows = txn.scan(table);
        let streamed: Result<Vec<(RowId, Row)>, Error> = txn.rows(table).and_then(|s| {
            let mut out = Vec::new();
            for batch in s {
                out.extend(batch?.rows().into_iter().map(|(id, v)| (id, Row::new(v))));
            }
            Ok(out)
        });
        match (&rows, &streamed) {
            (Ok(a), Ok(b)) => assert_eq!(b, a, "the row stream equals the scan"),
            (a, b) if a == b => {} // the same error
            (Err(Error::Io(a)), Err(Error::Io(b)))
                if a.file == b.file && a.message == b.message => {} // same VFS fault via cached vs freshly opened handle
            _ => {
                // A guarded read reports whether the pin is still live.
                let live = !matches!(txn.table_def(table), Err(Error::SnapshotTooOld { .. }));
                for r in [&rows, &streamed] {
                    assert!(
                        match r {
                            Ok(_) => true,
                            Err(Error::SnapshotTooOld { .. }) => !live,
                            Err(_) => false,
                        },
                        "the row stream differs from the scan: {streamed:?} vs {rows:?}"
                    );
                }
            }
        }
        rows
    }
    fn scan_range(
        &self,
        txn: &Txn<'e>,
        table: TableId,
        range: &KeyRange,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan_range(table, range)
    }
    fn get_many(
        &self,
        txn: &Txn<'e>,
        table: TableId,
        ids: &[RowId],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        txn.get_many(table, ids)
    }
    fn get_many_columns(
        &self,
        txn: &Txn<'e>,
        table: TableId,
        ids: &[RowId],
        columns: &[rizzdb_core::ColumnId],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let batch = txn.get_many_columns(table, ids, columns)?;
        Ok(batch
            .row_ids
            .iter()
            .enumerate()
            .map(|(j, id)| {
                let values = batch.columns.iter().map(|c| c.get(j)).collect();
                (*id, Row::new(values))
            })
            .collect())
    }
    fn commit(&mut self, mut txn: Txn<'e>) -> Result<Option<Timestamp>, Error> {
        let durability =
            if self.async_ratio > 0.0 && splitmix(&mut self.async_rng) < self.async_ratio {
                Durability::Async
            } else {
                Durability::Sync
            };
        txn.set_durability(durability);
        let result = txn.commit();
        if let Ok(Some(ts)) = result {
            match durability {
                Durability::Sync => self.sync_acked = Some(ts),
                Durability::Async => self.async_commits += 1,
            }
        }
        self.validator.drain();
        if self.storage_roll() && self.engine.maintain_storage() {
            self.storage_steps += 1;
        }
        result
    }
    fn abort(&mut self, txn: Txn<'e>) {
        txn.abort();
    }
    fn gc(&mut self) {
        self.engine.gc();
    }
    fn table_def(&self, txn: &Txn<'e>, table: TableId) -> Option<rizzdb_core::TableDef> {
        txn.table_def(table)
            .ok()
            .map(std::sync::Arc::unwrap_or_clone)
    }
    fn latest_table_def(&self, table: TableId) -> Option<rizzdb_core::TableDef> {
        self.engine
            .begin_read_only()
            .table_def(table)
            .ok()
            .map(std::sync::Arc::unwrap_or_clone)
    }
    fn resolve_table(&self, txn: &Txn<'e>, name: &str) -> Result<TableId, Error> {
        txn.table(&rizzdb_core::ObjectName::in_public(name))
    }
    fn drop_table(&mut self, table: TableId) -> Result<Timestamp, Error> {
        let ts = self.engine.drop_table(table)?;
        self.validator.drain();
        Ok(ts)
    }
    fn truncate_table(&mut self, table: TableId) -> Result<(TableId, Timestamp), Error> {
        let (new_id, _approx, ts) = self.engine.truncate_table(table)?;
        self.validator.drain();
        Ok((new_id, ts))
    }
    fn bulk_load(&mut self, table: TableId, rows: Vec<Row>) -> Result<usize, Error> {
        let count = self.engine.bulk_load(table, rows)?;
        self.validator.drain();
        self.bulk_loads += 1;
        if self.storage_roll() && self.engine.maintain_storage() {
            self.storage_steps += 1;
        }
        Ok(count)
    }
    fn alter_table(
        &mut self,
        table: TableId,
        change: &rizzdb_core::SchemaChange,
    ) -> Result<Timestamp, Error> {
        use rizzdb_core::SchemaChange;
        match change {
            SchemaChange::AddColumn { column, default } => self
                .engine
                .add_column(table, column.clone(), default.clone())
                .map(|(_, ts)| ts),
            SchemaChange::AddColumnBounded {
                column,
                default,
                type_bound,
            } => self
                .engine
                .add_column_with_bound(table, column.clone(), default.clone(), Some(*type_bound))
                .map(|(_, ts)| ts),
            SchemaChange::RenameColumn { column, name } => {
                self.engine.rename_column(table, *column, name)
            }
            SchemaChange::DropColumn { column } => self.engine.drop_column(table, *column),
            SchemaChange::DropForeignKeysReferencing { .. }
            | SchemaChange::DropColumnDefault { .. }
            | SchemaChange::RenameTable { .. }
            | SchemaChange::SetColumnDefault { .. }
            | SchemaChange::AddCheck { .. }
            | SchemaChange::AddForeignKey { .. }
            | SchemaChange::DropCheck { .. }
            | SchemaChange::DropForeignKey { .. }
            | SchemaChange::RenameConstraint { .. }
            | SchemaChange::ValidateConstraint { .. } => {
                unreachable!("cascade/migration schema changes are only staged via Txn DDL")
            }
        }
    }
    fn pump(&mut self, steps: u32) {
        for _ in 0..steps {
            self.engine.maintain();
        }
    }
    fn create_ordered(
        &mut self,
        slot: u8,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(), Error> {
        let (id, _) = self.engine.create_ordered_index(
            &format!("ordered_s{slot}"),
            table,
            columns,
            unique,
        )?;
        self.ordered_slots.insert(slot, (id, table));
        self.engine
            .wait_index_ready(id, std::time::Duration::from_secs(60))
            .map(|_| ())
    }
    fn drop_ordered(&mut self, slot: u8) -> Result<(), Error> {
        self.engine
            .drop_index(self.ordered_slots[&slot].0)
            .map(|_| ())
    }
    fn index_range(
        &self,
        txn: &Txn<'e>,
        slot: u8,
        bounds: &IndexBounds<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let range = bounds.key_range(&self.slot_columns(txn, slot))?;
        txn.index_range(self.ordered_slots[&slot].0, &range, limit)
    }
    fn index_entries(
        &self,
        txn: &Txn<'e>,
        slot: u8,
        bounds: &IndexBounds<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<(Vec<Value>, RowId)>, Error> {
        let range = bounds.key_range(&self.slot_columns(txn, slot))?;
        txn.index_entries(self.ordered_slots[&slot].0, &range, limit)
    }
    fn get_by_unique(
        &self,
        txn: &Txn<'e>,
        slot: u8,
        tuple: &[Value],
    ) -> Result<Option<(RowId, Row)>, Error> {
        txn.get_by_unique(self.ordered_slots[&slot].0, tuple)
    }
    fn create_items_index(&mut self) {
        let (id, _) = self
            .engine
            .create_index("items_category", TableId::ZERO, ColumnId::new(1))
            .unwrap();
        self.items_index = Some(id);
    }
    fn create_id_index(&mut self, items: TableId) -> Result<(), Error> {
        self.engine
            .create_index(ITEMS_ID_INDEX, items, ColumnId::ZERO)
            .map(|_| ())
    }
    fn index_lookup(
        &mut self,
        txn: &Txn<'e>,
        category: &Value,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let idx = self.items_index();
        if self.index_covers(txn.snapshot().read_ts) {
            let rows = txn.index_lookup(idx, category)?;
            // The batch form agrees: every slot of the snapshot's definition
            // (four before any `ADD COLUMN`), from the table's store.
            let slots = txn.table_def(TableId::ZERO)?.columns.len();
            let all: Vec<ColumnId> = (0..slots)
                .map(|c| ColumnId::new(u16::try_from(c).unwrap()))
                .collect();
            let batch = txn.index_scan(idx, category, &all)?;
            let expected: Vec<_> = rows
                .iter()
                .map(|(id, r)| (*id, r.values().to_vec()))
                .collect();
            assert_eq!(batch.rows(), expected, "index_scan");
            Ok(rows)
        } else {
            txn.lookup_by_scan(idx, category)
        }
    }
    fn facet_counts(&mut self, txn: &Txn<'e>) -> Result<Vec<(Value, usize)>, Error> {
        let idx = self.items_index();
        if self.index_covers(txn.snapshot().read_ts) {
            txn.facet_counts(idx)
        } else {
            txn.facets_by_scan(idx)
        }
    }
    fn query(&mut self, txn: &Txn<'e>, query: &Query) -> OpResult {
        let hook = self
            .query_hook
            .as_mut()
            .expect("Op::Query needs a query hook (rizzdb-query tests)");
        hook(txn, query)
    }
    fn rebuild_index(&mut self) {
        self.engine.rebuild_index(self.items_index());
        // One `lines` index is rebuilt too.
        if let Some([sku, _]) = self.lines_indexes {
            self.engine.rebuild_index(sku);
            self.lines_rebuilds += 1;
        }
    }
    fn create_lines_indexes(&mut self, lines: TableId) {
        let sku = self
            .engine
            .create_index("lines_sku", lines, ColumnId::new(2));
        let day = self
            .engine
            .create_index("lines_day", lines, ColumnId::new(5));
        self.lines_indexes = Some([sku.unwrap().0, day.unwrap().0]);
    }
    fn create_facet(&mut self, lines: TableId) -> Result<(), Error> {
        let positions: Vec<rizzdb_core::BitmapColumn> = FacetTable::LinesFacet
            .columns()
            .iter()
            .enumerate()
            .map(|(p, c)| rizzdb_core::BitmapColumn {
                column: ColumnId::new(u16::try_from(*c).unwrap()),
                bands: rizzdb_model::history::facet_bounds(u8::try_from(p).unwrap()).map(|b| {
                    let ty = match &b[0] {
                        Value::Int64(_) => rizzdb_core::DataType::Int64,
                        Value::Decimal(_) => rizzdb_core::DataType::decimal(12, 2).unwrap(),
                        Value::Date(_) => rizzdb_core::DataType::Date,
                        _ => rizzdb_core::DataType::Timestamp,
                    };
                    rizzdb_core::Bands::new(ty, b).unwrap()
                }),
            })
            .collect();
        let (id, ts) = self
            .engine
            .create_bitmap_index("lines_facet", lines, &positions)?;
        assert!(self.engine.wait_for_index(
            id,
            self.engine.visible_ts(),
            std::time::Duration::from_secs(60)
        ));
        self.lines_facet = Some((id, ts, false));
        Ok(())
    }
    fn drop_facet(&mut self) -> Result<(), Error> {
        let (id, ts, _) = self.lines_facet.expect("a facet index");
        self.engine.drop_index(id)?;
        self.lines_facet = Some((id, ts, true));
        Ok(())
    }
    fn facet_counts_filtered(
        &mut self,
        txn: &Txn<'e>,
        table: TableId,
        facet: FacetTable,
        filters: &[FacetCond],
        selections: &[FacetCond],
        counts: &[u8],
    ) -> Result<FacetAnswer, Error> {
        let positions: Vec<u8> = filters
            .iter()
            .chain(selections)
            .map(|(p, _)| *p)
            .chain(counts.iter().copied())
            .collect();
        if !self.facet_covers(facet, &positions, txn.snapshot().read_ts) {
            self.facet_fallbacks += 1;
            self.facet_index_fallbacks += usize::from(facet == FacetTable::LinesFacet);
            let rows = txn.scan(table)?;
            return Ok(rizzdb_model::history::facet_counts_of(
                &rows, facet, filters, selections, counts,
            ));
        }
        self.facet_reads += 1;
        if facet == FacetTable::Lines {
            self.lines_reads_after_rebuild += usize::from(self.lines_rebuilds > 0);
            if positions.contains(&0) && positions.contains(&1) {
                let dirty = self
                    .facet_indexes(facet)
                    .iter()
                    .map(|i| self.engine.index_dirty_len(*i).unwrap_or(0) > 0)
                    .collect::<Vec<_>>();
                self.lines_one_dirty += usize::from(dirty[0] != dirty[1]);
            }
        }
        let request = rizzdb_txn::FacetRequest {
            rows: None,
            rows_not: None,
            table,
            filters: filters
                .iter()
                .map(|c| self.facet_select(facet, c))
                .collect(),
            selections: selections
                .iter()
                .map(|c| self.facet_select(facet, c))
                .collect(),
            counts: counts.iter().map(|p| self.facet_at(facet, *p)).collect(),
        };
        let got = txn.facet_counts_filtered(&request)?;
        Ok((got.matched, got.columns))
    }
    fn bitmap_query(
        &mut self,
        txn: &Txn<'e>,
        table: TableId,
        facet: FacetTable,
        conds: &[FacetCond],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let positions: Vec<u8> = conds.iter().map(|(p, _)| *p).collect();
        let slot = |p: u8| facet.columns()[usize::from(p)];
        if !self.facet_covers(facet, &positions, txn.snapshot().read_ts) {
            self.facet_fallbacks += 1;
            self.facet_index_fallbacks += usize::from(facet == FacetTable::LinesFacet);
            return Ok(txn
                .scan(table)?
                .into_iter()
                .filter(|(_, row)| {
                    conds
                        .iter()
                        .all(|(p, vs)| vs.contains(&facet.code(*p, &row.values()[slot(*p)])))
                })
                .collect());
        }
        self.facet_reads += 1;
        let scan = rizzdb_txn::BitmapScan {
            table,
            conds: conds.iter().map(|c| self.facet_select(facet, c)).collect(),
        };
        // Every slot of the snapshot's definition, as the index lookup's batch form reads.
        let slots = txn.table_def(table)?.columns.len();
        let all: Vec<ColumnId> = (0..slots)
            .map(|c| ColumnId::new(u16::try_from(c).unwrap()))
            .collect();
        let batch = txn.bitmap_scan(&scan, &all)?;
        Ok((0..batch.row_ids.len())
            .map(|j| {
                (
                    batch.row_ids[j],
                    Row::new(batch.columns.iter().map(|c| c.get(j)).collect()),
                )
            })
            .collect())
    }
    fn create_fts(&mut self, items: TableId) -> Result<(), Error> {
        let (id, _) = self.engine.create_fulltext_index(
            rizzdb_model::history::ITEMS_FTS,
            items,
            vec![ColumnId::new(1), ColumnId::new(3)],
        )?;
        self.validator.drain();
        self.items_fts = Some((id, false));
        Ok(())
    }
    fn drop_fts(&mut self) -> Result<(), Error> {
        let (id, _) = self.items_fts.expect("an FTS index");
        self.engine.drop_index(id)?;
        self.validator.drain();
        self.items_fts = Some((id, true));
        Ok(())
    }
    fn fts_search(
        &mut self,
        txn: &Txn<'e>,
        _items: TableId,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RowId>, Error> {
        let hits = txn.fts_search(rizzdb_model::history::ITEMS_FTS, query, None, limit)?;
        let ids: Vec<RowId> = hits.matched.iter().map(RowId::new).collect();
        assert_eq!(hits.total_hits, ids.len() as u64, "fts total_hits");
        assert_eq!(hits.ids.len(), ids.len().min(limit), "fts top-k ids len");
        assert_eq!(hits.rows.len(), hits.ids.len(), "fts top-k rows len");
        self.fts_searches += 1;
        Ok(ids)
    }
    fn create_json_bitmap(&mut self, items: TableId) -> Result<(), Error> {
        let (id, ts) = self.engine.create_json_bitmap_index(
            rizzdb_model::history::ITEMS_JBM,
            items,
            ColumnId::new(3),
        )?;
        self.validator.drain();
        self.items_json_bitmap = Some((id, ts, false));
        Ok(())
    }
    fn drop_json_bitmap(&mut self) -> Result<(), Error> {
        let (id, ts, _) = self.items_json_bitmap.expect("a json bitmap index");
        self.engine.drop_index(id)?;
        self.validator.drain();
        self.items_json_bitmap = Some((id, ts, true));
        Ok(())
    }
    fn json_bitmap_query(
        &mut self,
        txn: &Txn<'e>,
        items: TableId,
        path: &str,
        values: &[Value],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let (id, created, dropped) = self.items_json_bitmap.expect("a json bitmap index");
        match txn.json_bitmap_eval(id, &[rizzdb_txn::JsonBitmapPred::Values { path, values }]) {
            Ok(cands) => {
                self.json_bitmap_reads += 1;
                let ids: Vec<RowId> = cands.iter().map(RowId::new).collect();
                txn.get_many(items, &ids)
            }
            Err(Error::NotCovered(_)) if !dropped && txn.snapshot().read_ts >= created => {
                self.json_bitmap_fallbacks += 1;
                Ok(txn
                    .scan(items)?
                    .into_iter()
                    .filter(|(_, row)| {
                        row.values().get(3).is_some_and(|v| {
                            rizzdb_model::history::json_values_match_row(v, path, values)
                        })
                    })
                    .collect())
            }
            Err(e) => Err(e),
        }
    }
}

/// Column blocks of at most 16 entries or 256 bytes, so the small tables of the
/// crash and campaign tests write column runs of several blocks (no effect on entries runs).
/// Sets `max_group_entries` to 16 (the deep target, its lowest
/// valid value), so a row with more than 16 versions in one run continues across groups and
/// continuations run end to end in the model and crash tests.
pub fn small_column_blocks(cfg: &mut rizzdb_txn::EngineConfig) {
    cfg.lsm.group_entries = [16, 16];
    cfg.lsm.group_bytes = [256, 256];
    cfg.lsm.max_group_entries = 16;
}

pub mod si_checker;
