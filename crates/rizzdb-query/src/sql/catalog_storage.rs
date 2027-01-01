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

    fn jsonb_path_stats(
        &self,
        t: TableId,
        col: ColumnId,
    ) -> Option<std::sync::Arc<rizzdb_core::JsonbPathStats>> {
        if CatalogView::is_view(t) {
            return None;
        }
        self.txn.jsonb_path_stats(t, col)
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
        CatalogView::from_table_id(t).is_none() && self.txn.scan_filters_rows(t)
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
        if CatalogView::is_view(t) {
            return Err(rizzdb_core::Error::Unsupported {
                message: "cannot lock rows in system catalog view".to_owned(),
            });
        }
        self.txn.lock_row(t, id, mode, wait)
    }

    fn is_read_only(&self) -> bool {
        self.txn.is_read_only()
    }

    fn create_spill_file(&self) -> Option<rizzdb_txn::SpillFile> {
        self.txn.create_spill_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::{
        ColumnDef, DataType, Error, Json, JsonPathProj, LockMode, LockOutcome, LockWait, Row,
        TableDefInput,
    };
    use rizzdb_exec::storage::ScanFilters;
    use rizzdb_txn::{Engine, EngineConfig, Txn};

    #[allow(clippy::too_many_arguments, clippy::unwrap_used)]
    fn verify_storage_contract(
        label: &str,
        storage: &dyn Storage,
        table: TableId,
        pk_index: IndexId,
        row_ids: &[RowId],
        read_only: bool,
    ) {
        let def = storage.table_def(table).unwrap();
        assert_eq!(def.id, table, "{label}: table_def id");
        let indexes = storage.indexes_of(table);
        assert!(
            indexes.iter().any(|ix| ix.id == pk_index),
            "{label}: indexes_of must include PK"
        );
        assert!(storage.index_readable(pk_index), "{label}: pk readable");
        assert!(
            storage.plan_catalog_version().is_some(),
            "{label}: plan_catalog_version"
        );
        assert!(
            storage.scan_filters_rows(table),
            "{label}: user table scan_filters_rows"
        );
        assert_eq!(
            storage.is_read_only(),
            read_only,
            "{label}: is_read_only mismatch"
        );

        let cols = [ColumnId::ZERO, ColumnId::new(1)];
        let filters = ScanFilters::default();
        let scanned: Vec<Batch> = storage
            .scan(table, &cols, &filters)
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let total_rows: usize = scanned.iter().map(Batch::len).sum();
        assert_eq!(total_rows, 3, "{label}: scan row count");

        // pk_points contract: reversed + duplicate + absent keys return distinct visible rows
        // in ascending RowId order.
        let keys = [
            Value::Int64(30),
            Value::Int64(999),
            Value::Int64(10),
            Value::Int64(30),
        ];
        let pts = storage.pk_points(table, &keys, &cols).unwrap();
        assert_eq!(pts.len(), 2, "{label}: pk_points distinct count");
        assert!(
            pts.row_ids.windows(2).all(|w| w[0] < w[1]),
            "{label}: pk_points must return ascending RowId order"
        );
        assert_eq!(pts.row_ids, vec![row_ids[0], row_ids[2]]);

        let hit = storage
            .pk_point(table, &Value::Int64(20), &cols)
            .unwrap()
            .unwrap();
        assert_eq!(hit, vec![Value::Int64(20), Value::text("b")]);
        assert_eq!(
            storage.pk_point(table, &Value::Int64(999), &cols).unwrap(),
            None
        );

        let full = [KeyRange::all()];
        let idx_batches: Vec<Batch> = storage
            .index_ranges(pk_index, &full, &IndexKeep::All, &cols)
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            idx_batches.iter().map(Batch::len).sum::<usize>(),
            3,
            "{label}: index_ranges row count"
        );
        assert_eq!(
            storage
                .index_range_count(pk_index, &KeyRange::all())
                .unwrap(),
            3,
            "{label}: index_range_count"
        );

        let by_id = storage
            .rows_by_id(table, &[row_ids[0], row_ids[2]], &cols)
            .unwrap();
        assert_eq!(by_id.row_ids, vec![row_ids[0], row_ids[2]]);

        let jprojs = [JsonPathProj {
            column: ColumnId::new(2),
            path: "n".to_owned(),
            target_type: DataType::Int64,
        }];
        let by_id_json = storage
            .rows_by_id_with_json(table, &[row_ids[0]], &cols, &jprojs)
            .unwrap();
        assert_eq!(by_id_json.len(), 1);
        assert_eq!(by_id_json.columns.len(), cols.len() + 1);
        assert_eq!(by_id_json.columns[2].get(0), Value::Int64(100));

        if storage.reads_extremes(table) {
            assert_eq!(
                storage
                    .index_extreme(pk_index, &KeyRange::all(), false)
                    .unwrap(),
                Some(vec![Value::Int64(10)])
            );
            assert_eq!(
                storage
                    .index_extreme(pk_index, &KeyRange::all(), true)
                    .unwrap(),
                Some(vec![Value::Int64(30)])
            );
        }
        if let Some(cnt) = storage.table_row_count(table).unwrap() {
            assert_eq!(cnt, 3, "{label}: table_row_count");
        }
        let _ = storage.table_rows_estimate(table);

        if read_only {
            assert!(
                matches!(
                    storage.lock_row(table, row_ids[0], LockMode::Exclusive, LockWait::NoWait),
                    Err(Error::ReadOnlyTransaction)
                ),
                "{label}: read_only lock_row must fail ReadOnlyTransaction"
            );
        } else {
            let outcome = storage
                .lock_row(table, row_ids[0], LockMode::Exclusive, LockWait::NoWait)
                .unwrap();
            assert_eq!(outcome, LockOutcome::Acquired, "{label}: lock_row user row");
        }
    }

    #[allow(clippy::unwrap_used)]
    fn verify_reader_contract(
        label: &str,
        reader: &dyn Reader,
        table: TableId,
        pk_index: IndexId,
        row_ids: &[RowId],
    ) {
        assert_eq!(
            reader
                .table_id(&rizzdb_core::ParsedObjectName::unqualified("items"))
                .unwrap(),
            table,
            "{label}: table_id"
        );
        assert_eq!(
            reader.table_def(table).unwrap().id,
            table,
            "{label}: table_def"
        );
        assert!(
            reader.live_tables().iter().any(|t| t.id == table),
            "{label}: live_tables"
        );
        assert!(
            reader.indexes_of(table).iter().any(|ix| ix.id == pk_index),
            "{label}: indexes_of"
        );
        assert!(reader.schema_exists("public"), "{label}: schema_exists");
        assert!(
            matches!(
                reader.resolve_relation(&rizzdb_core::ParsedObjectName::unqualified("items")).unwrap(),
                rizzdb_sql::ResolvedRelation::Table { id, .. } if id == table
            ),
            "{label}: resolve_relation"
        );

        let all = reader.scan(table).unwrap();
        assert_eq!(all.len(), 3, "{label}: scan len");
        let (got_id, got_row) = reader
            .get_by_pk(table, &[Value::Int64(20)])
            .unwrap()
            .unwrap();
        assert_eq!(got_id, row_ids[1]);
        assert_eq!(got_row.values()[1], Value::text("b"));

        let cols = [ColumnId::ZERO, ColumnId::new(1)];
        let proj = reader
            .get_by_pk_projected(table, &[Value::Int64(10)], &cols)
            .unwrap()
            .unwrap();
        assert_eq!(proj.0, row_ids[0]);
        assert_eq!(proj.1, vec![Value::Int64(10), Value::text("a")]);

        let many = reader
            .get_many_by_pk_projected(table, &[Value::Int64(30), Value::Int64(999)], &cols)
            .unwrap();
        assert_eq!(many.len(), 2);
        assert!(many[0].is_some());
        assert!(many[1].is_none());

        let batch = reader
            .get_many_by_pk_batch(table, &[Value::Int64(30), Value::Int64(10)], &cols)
            .unwrap();
        assert_eq!(batch.len(), 2);

        let range_rows = reader.scan_range(table, &KeyRange::all()).unwrap();
        assert_eq!(range_rows.len(), 3, "{label}: scan_range");
        assert_eq!(
            reader
                .index_range_count(pk_index, &KeyRange::all())
                .unwrap(),
            3,
            "{label}: index_range_count"
        );
        if reader.supports_index_extremes(table) {
            assert_eq!(
                reader
                    .index_extreme(pk_index, &KeyRange::all(), false)
                    .unwrap(),
                Some(vec![Value::Int64(10)])
            );
        }
        let fetched = reader
            .fetch_rows_columns(table, &[row_ids[0], row_ids[1]], &cols)
            .unwrap();
        assert_eq!(fetched.len(), 2, "{label}: fetch_rows_columns");
        let streamed: usize = reader
            .rows(table, &cols)
            .unwrap()
            .map(|b| b.unwrap().len())
            .sum();
        assert_eq!(streamed, 3, "{label}: rows stream");
        let tc_streamed: usize = reader
            .table_columns(table, &cols, &[])
            .unwrap()
            .map(|b| b.unwrap().len())
            .sum();
        assert_eq!(tc_streamed, 3, "{label}: table_columns stream");
    }

    #[test]
    fn storage_and_reader_conformance_txn_and_catalog_wrappers() {
        for storage in [rizzdb_txn::RowStorage::Lsm, rizzdb_txn::RowStorage::Column] {
            let vfs = Arc::new(rizzdb_log::SimVfs::new(505));
            let engine = Engine::create(
                vfs,
                EngineConfig {
                    maintenance: rizzdb_txn::Maintenance::Manual,
                    row_storage: storage,
                    ..EngineConfig::default()
                },
            )
            .unwrap();
            let (table, _) = engine
                .create_table(TableDefInput {
                    name: rizzdb_core::ObjectName::in_public("items"),
                    columns: vec![
                        ColumnDef {
                            name: "id".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "name".to_owned(),
                            data_type: DataType::Text,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "doc".to_owned(),
                            data_type: DataType::Json,
                            nullable: true,
                        },
                    ],
                    primary_key: vec![ColumnId::ZERO],
                })
                .unwrap();
            let pk_index = engine
                .begin_read_only()
                .table_def(table)
                .unwrap()
                .primary_key_index
                .unwrap();

            let mut wtx = engine.begin();
            let r1 = wtx
                .insert(
                    table,
                    Row::new(vec![
                        Value::Int64(10),
                        Value::text("a"),
                        Value::Json(Json::parse(r#"{"n":100}"#).unwrap()),
                    ]),
                )
                .unwrap();
            let r2 = wtx
                .insert(
                    table,
                    Row::new(vec![
                        Value::Int64(20),
                        Value::text("b"),
                        Value::Json(Json::parse(r#"{"n":200}"#).unwrap()),
                    ]),
                )
                .unwrap();
            let r3 = wtx
                .insert(
                    table,
                    Row::new(vec![
                        Value::Int64(30),
                        Value::text("c"),
                        Value::Json(Json::parse(r#"{"n":300}"#).unwrap()),
                    ]),
                )
                .unwrap();
            wtx.commit().unwrap();
            let row_ids = [r1, r2, r3];

            // 1. Storage conformance on Txn and CatalogStorage (read-write + read-only).
            {
                let tx: Txn<'_> = engine.begin();
                verify_storage_contract(
                    &format!("Txn({storage:?})"),
                    &tx,
                    table,
                    pk_index,
                    &row_ids,
                    false,
                );
                let cat = CatalogStorage::new(&tx, &tx);
                verify_storage_contract(
                    &format!("CatalogStorage({storage:?})"),
                    &cat,
                    table,
                    pk_index,
                    &row_ids,
                    false,
                );

                // Virtual pg_catalog view checks: lock_row must fail Unsupported without acquiring
                // a phantom lock.
                let pg_class = cat
                    .views
                    .table_id(&rizzdb_core::ParsedObjectName::qualified(
                        "pg_catalog",
                        "pg_class",
                    ))
                    .unwrap();
                assert!(CatalogView::is_view(pg_class));
                assert!(cat.indexes_of(pg_class).is_empty());
                assert!(!cat.scan_filters_rows(pg_class));
                assert!(!cat.reads_extremes(pg_class));
                assert_eq!(cat.table_row_count(pg_class).unwrap(), None);
                assert!(matches!(
                    cat.lock_row(
                        pg_class,
                        RowId::new(0),
                        LockMode::Exclusive,
                        LockWait::NoWait
                    ),
                    Err(Error::Unsupported { .. })
                ));
                let pg_scan: Vec<Batch> = cat
                    .scan(pg_class, &[ColumnId::new(1)], &ScanFilters::default())
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                assert!(
                    pg_scan.iter().map(Batch::len).sum::<usize>() > 0,
                    "pg_class scan must return system/user relations"
                );
                tx.abort();
            }
            {
                let ro = engine.begin_read_only();
                verify_storage_contract("Txn(ro)", &ro, table, pk_index, &row_ids, true);
                let cat_ro = CatalogStorage::new(&ro, &ro);
                verify_storage_contract(
                    "CatalogStorage(ro)",
                    &cat_ro,
                    table,
                    pk_index,
                    &row_ids,
                    true,
                );
                ro.abort();
            }

            // 2. Reader conformance on Txn and CatalogReader (including facet_candidate_ids forwarding).
            let (bm_ix, _) = engine
                .create_bitmap_index(
                    "items_name_bm",
                    table,
                    &[rizzdb_core::BitmapColumn::plain(ColumnId::new(1))],
                )
                .unwrap();
            for _ in 0..16 {
                engine.maintain();
            }
            {
                let ro = engine.begin_read_only();
                verify_reader_contract(
                    &format!("Txn({storage:?})"),
                    &ro,
                    table,
                    pk_index,
                    &row_ids,
                );
                let cat_reader = CatalogReader::new(&ro);
                verify_reader_contract(
                    &format!("CatalogReader({storage:?})"),
                    &cat_reader,
                    table,
                    pk_index,
                    &row_ids,
                );
                let req = rizzdb_txn::FacetRequest {
                    table,
                    rows: None,
                    rows_not: None,
                    filters: vec![rizzdb_txn::FacetSelect::new(
                        bm_ix,
                        0,
                        vec![Value::text("b")],
                    )],
                    selections: Vec::new(),
                    counts: Vec::new(),
                };
                let txn_ids = Reader::facet_candidate_ids(&ro, &req, true).unwrap();
                let cat_ids = Reader::facet_candidate_ids(&cat_reader, &req, true).unwrap();
                assert_eq!(txn_ids, Some(vec![row_ids[1]]));
                assert_eq!(
                    cat_ids, txn_ids,
                    "CatalogReader must forward facet_candidate_ids"
                );

                let pg_class = cat_reader
                    .table_id(&rizzdb_core::ParsedObjectName::qualified(
                        "pg_catalog",
                        "pg_class",
                    ))
                    .unwrap();
                assert!(matches!(
                    cat_reader.resolve_relation(&rizzdb_core::ParsedObjectName::qualified("pg_catalog", "pg_class")).unwrap(),
                    rizzdb_sql::ResolvedRelation::Table { id, .. } if id == pg_class
                ));
                ro.abort();
            }
        }
    }
}
