//! [`CatalogReader`] overlay implementing [`Reader`] for virtual catalog views.

use rizzdb_core::{
    Batch, Column, ColumnId, DataType, IndexDef, IndexId, KeyRange, Result, Row, RowId, TableDef,
    TableId, Value, ValueRange,
};

use crate::reader::{Batches, Reader};

use super::CatalogView;

/// Overlay [`Reader`] that exposes virtual `pg_catalog.*` and `information_schema.*` views over
/// the wrapped reader's live MVCC snapshot (docs/internals/sql-and-types.md).
pub(in crate::sql) struct CatalogReader<'a, R: Reader> {
    pub(super) inner: &'a R,
}

impl<'a, R: Reader> CatalogReader<'a, R> {
    pub(in crate::sql) fn new(inner: &'a R) -> Self {
        Self { inner }
    }

    pub(super) fn pk_constraint_name(&self, def: &TableDef) -> String {
        if let Some(pk_id) = def.primary_key_index
            && let Some(ix) = self
                .inner
                .indexes_of(def.id)
                .into_iter()
                .find(|ix| ix.id == pk_id)
        {
            return ix.name;
        }
        format!("{}_pkey", def.name.name())
    }
}

impl<R: Reader> Reader for CatalogReader<'_, R> {
    fn as_txn(&self) -> Option<&rizzdb_txn::Txn<'_>> {
        self.inner.as_txn()
    }
    fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
        match self.resolve_relation(name)? {
            rizzdb_sql::ResolvedRelation::Table { id, .. } => Ok(id),
            rizzdb_sql::ResolvedRelation::View { .. } => {
                Err(rizzdb_core::Error::UnknownTableName {
                    name: name.display_sql(),
                })
            }
        }
    }

    fn table_def(&self, t: TableId) -> Result<std::sync::Arc<TableDef>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            return Ok(std::sync::Arc::new(view.table_def()));
        }
        self.inner.table_def(t)
    }

    fn live_tables(&self) -> Vec<TableDef> {
        self.inner.live_tables()
    }

    fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.inner.enum_def(id)
    }

    fn resolve_enum(
        &self,
        name: &rizzdb_core::ParsedObjectName,
        search_path: &[String],
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.inner.resolve_enum(name, search_path)
    }

    fn live_enums(&self) -> Vec<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.inner.live_enums()
    }

    fn live_comments(&self) -> std::collections::BTreeMap<rizzdb_core::CommentTarget, String> {
        self.inner.live_comments()
    }

    fn resolve_relation(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Result<rizzdb_sql::ResolvedRelation> {
        let map_obj =
            |obj: rizzdb_txn::ResolvedCatalogObject| -> Result<rizzdb_sql::ResolvedRelation> {
                match obj {
                    rizzdb_txn::ResolvedCatalogObject::Table { id, schema } => {
                        Ok(rizzdb_sql::ResolvedRelation::Table { id, schema })
                    }
                    rizzdb_txn::ResolvedCatalogObject::View { def, schema } => {
                        Ok(rizzdb_sql::ResolvedRelation::View { def, schema })
                    }
                    rizzdb_txn::ResolvedCatalogObject::Sequence { .. } => {
                        Err(rizzdb_core::Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "cannot query sequence {:?} as a table",
                                name.display_sql()
                            ),
                        })
                    }
                }
            };
        if name.schema.is_some() {
            if let Some(view) = CatalogView::from_name(name) {
                return Ok(rizzdb_sql::ResolvedRelation::Table {
                    id: view.table_id(),
                    schema: view.schema_name().to_owned(),
                });
            }
            if let Some(txn) = self.inner.as_txn() {
                if let Some(obj) = txn.resolve_catalog_object(name, &[]) {
                    return map_obj(obj);
                }
                return Err(rizzdb_core::Error::UnknownTableName {
                    name: name.display_sql(),
                });
            }
            if let Ok(id) = self.inner.table_id(name) {
                let def = self.inner.table_def(id)?;
                return Ok(rizzdb_sql::ResolvedRelation::Table {
                    id,
                    schema: def.name.schema().to_owned(),
                });
            }
            if let Some(def) = self.inner.view_def(name) {
                let schema = def.name.schema().to_owned();
                return Ok(rizzdb_sql::ResolvedRelation::View { def, schema });
            }
            return Err(rizzdb_core::Error::UnknownTableName {
                name: name.display_sql(),
            });
        }
        let shared = self.inner.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if sch == "pg_catalog" {
                if let Some(view) = CatalogView::from_name(name) {
                    return Ok(rizzdb_sql::ResolvedRelation::Table {
                        id: view.table_id(),
                        schema: view.schema_name().to_owned(),
                    });
                }
                continue;
            }
            if !self.inner.schema_exists(sch) {
                continue;
            }
            if let Some(txn) = self.inner.as_txn() {
                if let Some(obj) = txn.resolve_catalog_object_in_schema(sch, &name.name) {
                    return map_obj(obj);
                }
                continue;
            }
            let qual = rizzdb_core::ParsedObjectName::qualified(sch, &name.name);
            if let Ok(id) = self.inner.table_id(&qual) {
                return Ok(rizzdb_sql::ResolvedRelation::Table {
                    id,
                    schema: sch.to_owned(),
                });
            }
            if let Some(def) = self.inner.view_def(&qual) {
                return Ok(rizzdb_sql::ResolvedRelation::View {
                    def,
                    schema: sch.to_owned(),
                });
            }
        }
        if let Some(view) = CatalogView::from_name(name) {
            return Ok(rizzdb_sql::ResolvedRelation::Table {
                id: view.table_id(),
                schema: view.schema_name().to_owned(),
            });
        }
        Err(rizzdb_core::Error::UnknownTableName {
            name: name.display_sql(),
        })
    }

    fn resolve_sequence(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        let txn = self.inner.as_txn()?;
        let shared = self.inner.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        if name.schema.is_some() {
            if let Some(rizzdb_txn::ResolvedCatalogObject::Sequence { name: seq_name, .. }) =
                txn.resolve_catalog_object(name, &[])
            {
                return txn.sequence_def(&seq_name);
            }
            return None;
        }
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.inner.schema_exists(sch) {
                continue;
            }
            if let Some(rizzdb_txn::ResolvedCatalogObject::Sequence { name: seq_name, .. }) =
                txn.resolve_catalog_object_in_schema(sch, &name.name)
            {
                return txn.sequence_def(&seq_name);
            }
        }
        None
    }

    fn view_def(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::ViewDef>> {
        if name.schema.is_some() {
            return self.inner.view_def(name);
        }
        let shared = self.inner.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.inner.schema_exists(sch) {
                continue;
            }
            let qual = rizzdb_core::ParsedObjectName::qualified(sch, &name.name);
            if let Some(v) = self.inner.view_def(&qual) {
                return Some(v);
            }
        }
        None
    }

    fn live_views(&self) -> Vec<std::sync::Arc<rizzdb_core::ViewDef>> {
        self.inner.live_views()
    }

    fn schema_exists(&self, name: &str) -> bool {
        self.inner.schema_exists(name)
    }

    fn live_schemas(&self) -> Vec<String> {
        self.inner.live_schemas()
    }

    fn sequence_def(
        &self,
        name: &rizzdb_core::ObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.inner.sequence_def(name)
    }

    fn sequence_by_id(
        &self,
        id: rizzdb_core::SequenceId,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.inner.sequence_by_id(id)
    }

    fn live_sequences(&self) -> Vec<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.inner.live_sequences()
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        if CatalogView::from_table_id(t).is_some() {
            return Vec::new();
        }
        self.inner.indexes_of(t)
    }

    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let rows = self
                .materialize_rows(view)?
                .into_iter()
                .enumerate()
                .map(|(i, vals)| (RowId::new(i as u64), Row::new(vals)))
                .collect();
            return Ok(rows);
        }
        self.inner.scan(t)
    }

    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        self.inner.get_by_pk(t, key)
    }

    fn get_by_pk_projected(
        &self,
        t: TableId,
        key: &[Value],
        columns: &[ColumnId],
    ) -> Result<Option<(RowId, Vec<Value>)>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        self.inner.get_by_pk_projected(t, key, columns)
    }

    fn get_many_by_pk_projected(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Vec<Option<rizzdb_txn::ProjectedRow>>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(vec![None; keys.len()]);
        }
        self.inner.get_many_by_pk_projected(t, keys, columns)
    }

    fn get_many_by_pk_batch(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let schema = view.schema_cols();
            return Ok(Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| Column::empty(schema[c.index()].1))
                    .collect(),
            });
        }
        self.inner.get_many_by_pk_batch(t, keys, columns)
    }

    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(Vec::new());
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range(t, range)
    }

    fn scan_range_chunks(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        on_chunk: &mut dyn FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    ) -> Result<()> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(());
        }
        self.inner.scan_range_chunks(t, range, limit_hint, on_chunk)
    }

    fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range_columns(t, range, columns)
    }

    fn supports_index_extremes(&self, t: TableId) -> bool {
        if CatalogView::from_table_id(t).is_some() {
            return false;
        }
        self.inner.supports_index_extremes(t)
    }

    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.inner.index_extreme(i, range, reverse)
    }

    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        self.inner.index_range_count(i, range)
    }

    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.index_range_keep(i, range, keep)
    }

    fn ordered_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        self.inner.ordered_range_estimate(i, range)
    }

    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        if CatalogView::from_table_id(t).is_some() {
            return Some(16);
        }
        self.inner.table_rows_estimate(t)
    }

    fn index_range_keep_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner
            // whole-read: forwards the trait call to the wrapped reader.
            .index_range_keep_columns(t, i, range, keep, columns)
    }

    fn index_range_filter_limit(
        &self,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        predicate_columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.index_range_filter_limit(
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            predicate_columns,
            predicate,
        )
    }

    fn index_range_filter_limit_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        prefilter_exact: bool,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Batch> {
        self.inner.index_range_filter_limit_columns(
            t,
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            prefilter_exact,
            predicate_columns,
            columns,
            predicate,
        )
    }

    fn index_readable(&self, i: IndexId) -> bool {
        self.inner.index_readable(i)
    }

    fn bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.inner.bitmap_scan(s, columns)
    }

    fn try_bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.inner.try_bitmap_scan(s, columns)
    }

    fn bitmap_estimate(&self, s: &rizzdb_txn::BitmapScan) -> Option<rizzdb_txn::Estimate> {
        self.inner.bitmap_estimate(s)
    }

    fn facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.inner.facet_counts_filtered(r)
    }

    fn try_facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.inner.try_facet_counts_filtered(r)
    }

    fn facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner.facet_candidates(r, columns)
    }

    fn try_facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner.try_facet_candidates(r, columns)
    }

    fn facet_candidates_estimate(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Option<rizzdb_txn::Estimate> {
        self.inner.facet_candidates_estimate(r)
    }

    fn fts_search(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<rizzdb_txn::FtsHits> {
        self.inner.fts_search(index, query, within, limit)
    }

    fn fts_rank(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        self.inner.fts_rank(index, query, within, limit)
    }

    fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[rizzdb_txn::JsonBitmapPred<'_>],
    ) -> Result<rizzdb_txn::Candidates> {
        self.inner.json_bitmap_eval(index, preds)
    }

    fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&rizzdb_txn::Candidates>,
        base_not: Option<&rizzdb_txn::Candidates>,
        ranges: &[(String, DataType, ValueRange)],
        selections: &[(String, Vec<Value>)],
        counts: &[String],
    ) -> Result<rizzdb_txn::JsonFacetResult> {
        self.inner
            .json_bitmap_facet_counts(index, base, base_not, ranges, selections, counts)
    }

    fn fetch_rows_columns(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let full = self.materialize_batch(view, columns)?;
            let set: std::collections::BTreeSet<RowId> = ids.iter().copied().collect();
            let keep: Vec<usize> = full
                .row_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| set.contains(id).then_some(i))
                .collect();
            return Ok(Batch {
                row_ids: keep.iter().map(|&i| full.row_ids[i]).collect(),
                columns: full.columns.iter().map(|c| c.gather(&keep)).collect(),
            });
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.fetch_rows_columns(t, ids, columns)
    }

    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let batch = self.materialize_batch(view, columns)?;
            return if batch.is_empty() {
                Ok(Box::new(std::iter::empty()))
            } else {
                Ok(Box::new(std::iter::once(Ok(batch))))
            };
        }
        self.inner.rows(t, columns)
    }

    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        if CatalogView::from_table_id(t).is_some() {
            return self.rows(t, columns);
        }
        self.inner.table_columns(t, columns, filter)
    }

    fn table_columns_filtered<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
    ) -> Result<Batches<'r>> {
        if CatalogView::from_table_id(t).is_some() {
            return self.rows(t, columns);
        }
        self.inner
            .table_columns_filtered(t, columns, filter, text_filters)
    }

    fn table_columns_json<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
        json_filters: &'r [rizzdb_core::JsonPathFilter],
        json_projs: &'r [rizzdb_core::JsonPathProj],
    ) -> Result<Batches<'r>> {
        if CatalogView::from_table_id(t).is_some() {
            return self.rows(t, columns);
        }
        self.inner
            .table_columns_json(t, columns, filter, text_filters, json_filters, json_projs)
    }

    fn scan_range_stream<'r>(
        &'r self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &'r [ColumnId],
    ) -> Result<crate::reader::Batches<'r>> {
        self.inner.scan_range_stream(t, range, keep, columns)
    }

    fn index_ranges_stream<'r>(
        &'r self,
        t: TableId,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &rizzdb_txn::IndexKeep,
        shared_limit: bool,
        columns: &'r [ColumnId],
    ) -> Result<crate::reader::Batches<'r>> {
        self.inner
            .index_ranges_stream(t, i, ranges, keep, shared_limit, columns)
    }

    fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range_keep_columns(t, range, keep, columns)
    }

    fn try_facet_matched_rows(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::Candidates>> {
        self.inner.try_facet_matched_rows(r)
    }

    fn facet_candidate_ids(
        &self,
        r: &rizzdb_txn::FacetRequest,
        wait: bool,
    ) -> Result<Option<Vec<RowId>>> {
        self.inner.facet_candidate_ids(r, wait)
    }

    fn index_entries_within(
        &self,
        i: IndexId,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        self.inner
            .index_entries_within(i, desc, limit, tie, allowed, max_entries)
    }

    fn index_entries_within_range(
        &self,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        self.inner
            .index_entries_within_range(i, range, desc, limit, tie, allowed, max_entries)
    }

    fn fts_rank_scored(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner.fts_rank_scored(index, query, within, limit)
    }

    fn fts_rank_scored_with_ties(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner
            .fts_rank_scored_with_ties(index, query, within, limit)
    }
}
