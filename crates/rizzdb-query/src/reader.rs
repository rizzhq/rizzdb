//! What the query layer reads through (`Reader` trait): catalog and the three
//! access paths of a transaction, each with the transaction's write-set overlay applied.

use rizzdb_core::{
    Batch, Column, ColumnId, IndexDef, IndexId, KeyRange, Result, Row, RowId, TableDef, TableId,
    Value, ValueRange,
};

/// A stream of batches ([`Reader::table_columns`], [`Reader::rows`]).
pub type Batches<'r> = Box<dyn Iterator<Item = Result<Batch>> + 'r>;
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_txn::Txn;

/// A snapshot to query: a read-write or read-only transaction (one type, ADR-0017).
pub trait Reader {
    /// The transaction this reader reads, when it reads one directly (the new engine's
    /// storage under the old-versus-new differential).
    fn as_txn(&self) -> Option<&Txn<'_>> {
        None
    }
    /// The statement running on this reader (ADR-0080): its cancellation, memory account and
    /// time; an unmetered one when none was entered.
    fn statement(&self) -> rizzdb_core::ctx::SharedResources {
        self.as_txn().map(Txn::statement).unwrap_or_default()
    }
    /// Resolves a table name.
    fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId>;
    /// The table's definition.
    fn table_def(&self, t: TableId) -> Result<std::sync::Arc<TableDef>>;
    /// The table's indexes.
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef>;
    /// All live (not dropped) user tables in the snapshot, in `TableId` order (docs/internals/sql-and-types.md).
    fn live_tables(&self) -> Vec<TableDef> {
        Vec::new()
    }
    /// Returns the persisted view named `name`, if one exists.
    fn view_def(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::ViewDef>> {
        let _ = name;
        None
    }
    /// Resolves `name` schema-by-schema across both base tables and user views in `search_path`
    /// order so a view in an earlier schema shadows a table in a later schema.
    fn resolve_relation(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Result<rizzdb_sql::ResolvedRelation> {
        match self.table_id(name) {
            Ok(id) => {
                let def = self.table_def(id)?;
                Ok(rizzdb_sql::ResolvedRelation::Table {
                    id,
                    schema: def.name.schema().to_owned(),
                })
            }
            Err(rizzdb_core::Error::UnknownTableName { .. }) => match self.view_def(name) {
                Some(def) => {
                    let schema = def.name.schema().to_owned();
                    Ok(rizzdb_sql::ResolvedRelation::View { def, schema })
                }
                None => Err(rizzdb_core::Error::UnknownTableName {
                    name: name.display_sql(),
                }),
            },
            Err(e) => Err(e),
        }
    }
    /// Resolves `name` (unqualified via `search_path` or schema-qualified) to its live
    /// [`rizzdb_core::SequenceDef`].
    fn resolve_sequence(
        &self,
        _name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        None
    }
    /// All live (not dropped) user views in the snapshot, ordered by structured view name.
    fn live_views(&self) -> Vec<std::sync::Arc<rizzdb_core::ViewDef>> {
        Vec::new()
    }
    /// Whether schema `name` (exact-case; `"public"` is always present) exists.
    fn schema_exists(&self, name: &str) -> bool {
        name == "public"
    }
    /// All live user-created schema names (excluding implicit `"public"`).
    fn live_schemas(&self) -> Vec<String> {
        Vec::new()
    }
    /// Returns the persisted sequence named `name`, if one exists.
    fn sequence_def(
        &self,
        name: &rizzdb_core::ObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        let _ = name;
        None
    }
    /// Returns the live persisted sequence with stable `id`, if one exists.
    fn sequence_by_id(
        &self,
        id: rizzdb_core::SequenceId,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.as_txn().and_then(|t| t.sequence_by_id(id))
    }
    /// All live (not dropped) user sequences in the snapshot, ordered by structured name.
    fn live_sequences(&self) -> Vec<std::sync::Arc<rizzdb_core::SequenceDef>> {
        Vec::new()
    }
    /// Returns a `'static + Send + Sync` handle for `nextval`/`setval`, when backed by a `Txn`.
    fn sequence_accessor(&self) -> Option<rizzdb_txn::SequenceAccessor> {
        self.as_txn().map(Txn::sequence_accessor)
    }
    /// Returns the live `ENUM` definition for `id` in this snapshot (`docs/internals/sql-and-types.md`).
    fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.as_txn().and_then(|t| t.enum_def(id))
    }
    /// Resolves a qualified or unqualified `ENUM` type name across `search_path` (`docs/internals/sql-and-types.md`).
    fn resolve_enum(
        &self,
        name: &rizzdb_core::ParsedObjectName,
        search_path: &[String],
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.as_txn()
            .and_then(|t| t.resolve_enum(name, search_path))
    }
    /// All live persisted `ENUM` definitions in this snapshot (`docs/internals/sql-and-types.md`).
    fn live_enums(&self) -> Vec<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.as_txn().map(Txn::live_enums).unwrap_or_default()
    }
    /// All live persisted object comments in this snapshot (`docs/internals/mvcc-and-transactions.md`).
    fn live_comments(&self) -> std::collections::BTreeMap<rizzdb_core::CommentTarget, String> {
        self.as_txn().map(Txn::live_comments).unwrap_or_default()
    }
    /// All rows, in `RowId` order.
    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>>;
    /// The row with this primary key (one value per key column, docs/internals/storage-and-wal.md).
    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>>;
    /// Projected primary-key point read returning only `columns`.
    fn get_by_pk_projected(
        &self,
        t: TableId,
        key: &[Value],
        columns: &[ColumnId],
    ) -> Result<Option<(RowId, Vec<Value>)>> {
        let def = self.table_def(t)?;
        let Some((id, row)) = self.get_by_pk(t, key)? else {
            return Ok(None);
        };
        let vals = columns.iter().map(|&c| row.slot(&def, c).clone()).collect();
        Ok(Some((id, vals)))
    }
    /// [`Reader::get_by_pk_projected`] for each of `keys` (single-column primary keys), in
    /// their order, with their row ids; a reader may read the rows as one batch.
    fn get_many_by_pk_projected(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Vec<Option<rizzdb_txn::ProjectedRow>>> {
        keys.iter()
            .map(|k| self.get_by_pk_projected(t, std::slice::from_ref(k), columns))
            .collect()
    }
    /// Existing rows of `keys` (single-column primary keys) deduplicated and in ascending
    /// `RowId` order as a columnar [`Batch`] of `columns`.
    fn get_many_by_pk_batch(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let def = self.table_def(t)?;
        let mut rows: Vec<rizzdb_txn::ProjectedRow> = self
            .get_many_by_pk_projected(t, keys, columns)?
            .into_iter()
            .flatten()
            .collect();
        rows.sort_by_key(|(id, _)| *id);
        rows.dedup_by_key(|(id, _)| *id);
        let mut cols: Vec<Column> = columns
            .iter()
            .map(|c| Column::with_capacity(def.columns[c.index()].data_type, rows.len()))
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, values) in rows {
            row_ids.push(id);
            for (col, v) in cols.iter_mut().zip(&values) {
                col.push(v);
            }
        }
        Ok(Batch {
            row_ids,
            columns: cols,
        })
    }
    /// Rows with key in `range`, in key order.
    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>>;
    /// Streams rows with key in `range` in ascending key order in bounded chunks, stopping early
    /// as soon as `on_chunk` returns `Ok(false)` or `Err(_)`.
    fn scan_range_chunks(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        on_chunk: &mut dyn FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    ) -> Result<()> {
        let _ = limit_hint;
        // whole-read: the default for readers without a cursor; Txn overrides it.
        let rows = self.scan_range(t, range)?;
        if !rows.is_empty() {
            let _ = on_chunk(rows)?;
        }
        Ok(())
    }
    /// [`Reader::scan_range`] as one batch of `columns` in key order, where the reader has
    /// one (`Txn::scan_range_batch`); `None`: read the rows. Default: `None`.
    ///
    /// # Errors
    ///
    /// As [`Reader::scan_range`].
    fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        let _ = (t, range, columns);
        Ok(None)
    }
    /// Primary-key range scan returning only the entries selected by `keep`, projected to
    /// `columns` in ascending `RowId` order (`Txn::scan_range_keep_columns`). Default: falls
    /// back to `scan_range` and projects the rows.
    ///
    /// # Errors
    ///
    /// As [`Reader::scan_range`].
    fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let _ = keep;
        let def = self.table_def(t)?;
        // whole-read: the default for readers without a cursor; Txn overrides it.
        let mut rows = self.scan_range(t, range)?;
        rows.sort_by_key(|(id, _)| *id);
        let mut out: Vec<rizzdb_core::Column> = columns
            .iter()
            .map(|c| {
                rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, rows.len())
            })
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, row) in &rows {
            row_ids.push(*id);
            for (col, c) in out.iter_mut().zip(columns) {
                col.push(row.slot(&def, *c));
            }
        }
        Ok(Batch {
            row_ids,
            columns: out,
        })
    }
    /// [`Reader::scan_range_keep_columns`] as batches in ascending `RowId` order, each bounded
    /// where the reader streams (`Txn::scan_range_cursor`). Default: the one batch.
    ///
    /// # Errors
    ///
    /// As [`Reader::scan_range_keep_columns`].
    fn scan_range_stream<'r>(
        &'r self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &'r [ColumnId],
    ) -> Result<Batches<'r>> {
        // whole-read: the default for readers without a cursor; Txn overrides it.
        let batch = self.scan_range_keep_columns(t, range, keep, columns)?;
        Ok(Box::new(std::iter::once(Ok(batch))))
    }
    /// Whether this reader supports answering ungrouped `MIN`/`MAX` queries directly from
    /// ordered-index ends via [`Reader::index_extreme`].
    fn supports_index_extremes(&self, t: TableId) -> bool {
        let _ = t;
        false
    }
    /// First (`!reverse`) or last (`reverse`) visible ordered-index tuple of index `i` in `range`,
    /// without reading row payloads (`Txn::index_extreme`).
    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        let _ = (i, range, reverse);
        Err(unsupported("index_extreme"))
    }
    /// Counts visible entries of ordered index `i` in `range` without reading rows
    /// (`Txn::index_range_count`). Default: counts [`Reader::index_range_keep`] with `All`.
    ///
    /// # Errors
    ///
    /// As [`Reader::index_range_keep`].
    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        Ok(self
            .index_range_keep(i, range, &rizzdb_txn::IndexKeep::All)?
            .len() as u64)
    }
    /// The rows of ordered index `i` in `range` that `keep` selects, in index
    /// order (`Txn::index_range_keep`). Default: `Unsupported`.
    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        let _ = (range, keep);
        Err(rizzdb_core::Error::Unsupported {
            message: format!("this reader has no ordered index {i}"),
        })
    }
    /// Estimate of how many entries of ordered index `i` lie in `range`
    /// (`Txn::ordered_range_estimate`). Default: `None` (no estimate).
    fn ordered_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        let _ = (i, range);
        None
    }
    /// Estimate of how many rows table `t` holds (`Txn::table_rows_estimate`).
    /// Default: `None`.
    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        let _ = t;
        None
    }
    /// [`Reader::index_range_keep`] as a batch of `columns` of table `t`, in
    /// `RowId` order (`Txn::index_range_keep_columns`: the storage decodes only `columns`).
    /// Default: the full rows of `index_range_keep`, projected.
    fn index_range_keep_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let def = self.table_def(t)?;
        let mut rows = self.index_range_keep(i, range, keep)?;
        rows.sort_by_key(|(id, _)| *id);
        let mut out: Vec<rizzdb_core::Column> = columns
            .iter()
            .map(|c| {
                rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, rows.len())
            })
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, row) in &rows {
            row_ids.push(*id);
            for (col, c) in out.iter_mut().zip(columns) {
                col.push(row.slot(&def, *c));
            }
        }
        Ok(Batch {
            row_ids,
            columns: out,
        })
    }
    /// The rows of ordered index `i`'s entries in `ranges` that `keep` keeps (counted across
    /// the ranges with `shared_limit`), as batches in ascending `RowId` order, each bounded
    /// where the reader streams (`Txn::index_ranges_cursor`). Default: the ranges read by
    /// [`Reader::index_range_keep_columns`], gathered under the query's pool into one batch.
    ///
    /// # Errors
    ///
    /// As [`Reader::index_range_keep_columns`].
    fn index_ranges_stream<'r>(
        &'r self,
        t: TableId,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &rizzdb_txn::IndexKeep,
        shared_limit: bool,
        columns: &'r [ColumnId],
    ) -> Result<Batches<'r>> {
        let st = self.statement();
        use rizzdb_txn::IndexKeep;
        let limit = match keep {
            IndexKeep::First { n, .. } | IndexKeep::Last { n, .. } => Some(*n),
            IndexKeep::All => None,
        };
        let mut combined: Option<Batch> = None;
        let mut gathered = crate::budget::BudgetGuard::new(&st);
        let mut total = 0usize;
        for range in ranges {
            st.check_cancel()?;
            if range.is_empty() {
                continue;
            }
            let range_keep = match (keep, limit) {
                (IndexKeep::First { tie, .. }, Some(n)) if shared_limit => {
                    if total >= n {
                        break;
                    }
                    IndexKeep::First {
                        n: n - total,
                        tie: tie.clone(),
                    }
                }
                (IndexKeep::Last { tie, .. }, Some(n)) if shared_limit => {
                    if total >= n {
                        break;
                    }
                    IndexKeep::Last {
                        n: n - total,
                        tie: tie.clone(),
                    }
                }
                _ => keep.clone(),
            };
            // whole-read: the default for readers without a cursor; Txn overrides it.
            let batch = self.index_range_keep_columns(t, i, range, &range_keep, columns)?;
            total += batch.row_ids.len();
            if batch.row_ids.is_empty() {
                continue;
            }
            gathered.reserve(crate::budget::batch_bytes(&batch))?;
            match &mut combined {
                None => combined = Some(batch),
                Some(dst) => {
                    let n = batch.row_ids.len();
                    dst.row_ids.extend_from_slice(&batch.row_ids);
                    for (dc, sc) in dst.columns.iter_mut().zip(&batch.columns) {
                        dc.append(sc, 0..n);
                    }
                }
            }
        }
        Ok(Box::new(combined.map(|b| Ok(by_row_id(b))).into_iter()))
    }
    /// Chunked early-stopping ordered-index scan with a row predicate and `ORDER BY … LIMIT`
    /// pushdown (`Txn::index_range_filter_limit`). Default: falls back to `index_range_keep`
    /// with `IndexKeep::All` and filters in memory. `predicate_columns`: every column the
    /// predicate reads (rows that fail are rejected from those columns alone).
    #[allow(clippy::too_many_arguments)]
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
        let _ = (desc, limit, tie, prefilter, predicate_columns);
        let rows = self.index_range_keep(i, range, &rizzdb_txn::IndexKeep::All)?;
        Ok(rows.into_iter().filter(|(_, row)| predicate(row)).collect())
    }
    /// Projected counterpart of [`Reader::index_range_filter_limit`], returning a `RowId`-ordered
    /// [`Batch`] of `columns` (`Txn::index_range_filter_limit_columns`).
    ///
    /// # Errors
    ///
    /// As [`Reader::index_range_keep`].
    #[allow(clippy::too_many_arguments)]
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
        let _ = prefilter_exact;
        let def = self.table_def(t)?;
        let mut rows = self.index_range_filter_limit(
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            predicate_columns,
            predicate,
        )?;
        rows.sort_by_key(|(id, _)| *id);
        let mut out: Vec<Column> = columns
            .iter()
            .map(|c| Column::with_capacity(def.columns[c.index()].data_type, rows.len()))
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, row) in rows {
            row_ids.push(id);
            for (dst, c) in out.iter_mut().zip(columns) {
                dst.push(row.slot(&def, *c));
            }
        }
        Ok(Batch {
            row_ids,
            columns: out,
        })
    }
    /// Whether ordered index `i` is readable at the snapshot (the planner
    /// chooses only such indexes). Default: `false`.
    fn index_readable(&self, i: IndexId) -> bool {
        let _ = i;
        false
    }
    /// [`rizzdb_txn::Txn::bitmap_scan`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::bitmap_scan`.
    fn bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        let _ = (s, columns);
        Err(unsupported("bitmap_scan"))
    }
    /// [`Reader::bitmap_scan`] without the re-attach wait. Default: `bitmap_scan`.
    ///
    /// # Errors
    ///
    /// As `Txn::try_bitmap_scan`.
    fn try_bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.bitmap_scan(s, columns)
    }
    /// [`rizzdb_txn::Txn::bitmap_estimate`]. Default: `None` (no estimate).
    fn bitmap_estimate(&self, s: &rizzdb_txn::BitmapScan) -> Option<rizzdb_txn::Estimate> {
        let _ = s;
        None
    }
    /// [`rizzdb_txn::Txn::facet_counts_filtered`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::facet_counts_filtered`.
    fn facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        let _ = r;
        Err(unsupported("facet_counts_filtered"))
    }
    /// [`Reader::facet_counts_filtered`] without the re-attach wait. Default:
    /// `facet_counts_filtered`.
    ///
    /// # Errors
    ///
    /// As `Txn::try_facet_counts_filtered`.
    fn try_facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.facet_counts_filtered(r)
    }
    /// [`rizzdb_txn::Txn::facet_candidates`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::facet_candidates`.
    fn facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let _ = (r, columns);
        Err(unsupported("facet_candidates"))
    }
    /// [`Reader::facet_candidates`] without the re-attach wait (the automatic
    /// `Fetch` path). Default: `facet_candidates`.
    ///
    /// # Errors
    ///
    /// As `Txn::try_facet_candidates`.
    fn try_facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.facet_candidates(r, columns)
    }
    /// The rows a facet request matches, as a set, without reading them
    /// (`Txn::try_facet_matched_rows`). Default: `None` (the caller reads the candidates).
    ///
    /// # Errors
    ///
    /// As `Txn::try_facet_matched_rows`.
    fn try_facet_matched_rows(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::Candidates>> {
        let _ = r;
        Ok(None)
    }
    /// Candidate [`RowId`]s for the `Fetch` facet path without materializing row payloads,
    /// allowing bounded chunked fetching. Default: `None` (caller falls back to `facet_candidates`).
    ///
    /// # Errors
    ///
    /// As `Txn::facet_candidate_ids`.
    fn facet_candidate_ids(
        &self,
        r: &rizzdb_txn::FacetRequest,
        wait: bool,
    ) -> Result<Option<Vec<RowId>>> {
        let _ = (r, wait);
        Ok(None)
    }
    /// The first `limit` entries of ordered index `i` whose row is in `allowed`, with
    /// their ties (`Txn::index_entries_within`). Default: `None` (no such walk).
    ///
    /// # Errors
    ///
    /// As `Txn::index_entries_within`.
    fn index_entries_within(
        &self,
        i: IndexId,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        let _ = (i, desc, limit, tie, allowed, max_entries);
        Ok(None)
    }
    /// The first `limit` entries of ordered index `i` inside `range` whose row is in `allowed`,
    /// with their ties (`Txn::index_entries_within_range`). Default: `None`.
    ///
    /// # Errors
    ///
    /// As `Txn::index_entries_within_range`.
    #[allow(clippy::too_many_arguments)]
    fn index_entries_within_range(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        let _ = (i, range, desc, limit, tie, allowed, max_entries);
        Ok(None)
    }
    /// Evaluates dynamic JSON path predicates against a live `IndexKind::JsonBitmap` index
    /// (`docs/internals/indexes-and-segments.md`). Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::json_bitmap_eval`.
    fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[rizzdb_txn::JsonBitmapPred<'_>],
    ) -> Result<rizzdb_txn::Candidates> {
        let _ = (index, preds);
        Err(unsupported("json_bitmap_eval"))
    }
    /// Computes disjunctive JSON path facet counts over a live `IndexKind::JsonBitmap` index
    /// (`docs/internals/indexes-and-segments.md`). Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::json_bitmap_facet_counts`.
    fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&rizzdb_txn::Candidates>,
        base_not: Option<&rizzdb_txn::Candidates>,
        ranges: &[(String, rizzdb_core::DataType, rizzdb_core::ValueRange)],
        selections: &[(String, Vec<rizzdb_core::Value>)],
        counts: &[String],
    ) -> Result<rizzdb_txn::JsonFacetResult> {
        let _ = (index, base, base_not, ranges, selections, counts);
        Err(unsupported("json_bitmap_facet_counts"))
    }
    /// [`rizzdb_txn::Txn::fts_search`]. Default: `Unsupported`.
    ///
    /// # Errors
    ///
    /// As `Txn::fts_search`.
    fn fts_search(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<rizzdb_txn::FtsHits> {
        let _ = (index, query, within, limit);
        Err(unsupported("fts_search"))
    }
    /// Returns up to `limit` BM25-ranked `(RowId, score)` pairs from fulltext index `index`
    /// restricted to `within`, without decoding full row payloads when supported
    /// (`Txn::fts_rank_scored`).
    ///
    /// # Errors
    ///
    /// As [`Reader::fts_search`].
    fn fts_rank_scored(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        let hits = self.fts_search(index, query, within, limit)?;
        Ok(hits
            .ids
            .into_iter()
            .zip(hits.rows.into_iter().map(|(score, _)| score))
            .collect())
    }
    /// Like [`Reader::fts_rank_scored`], retaining every row whose BM25 score equals the
    /// `limit`-th highest score so SQL Top-K pushdown can resolve trailing `ORDER BY` tie-breakers
    /// without scanning lower-scoring matches (`Txn::fts_rank_scored_with_ties`).
    ///
    /// # Errors
    ///
    /// As [`Reader::fts_search`].
    fn fts_rank_scored_with_ties(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.fts_rank_scored(index, query, within, usize::MAX)
            .map(|mut scored| {
                if scored.len() > limit && limit > 0 {
                    let cutoff = scored[limit - 1].1.to_bits();
                    let keep = scored
                        .iter()
                        .take_while(|&&(_, s)| s.to_bits() == cutoff || s > scored[limit - 1].1)
                        .count();
                    scored.truncate(keep);
                } else if limit == 0 {
                    scored.clear();
                }
                scored
            })
    }
    /// Returns up to `limit` BM25-ranked [`RowId`]s from fulltext index `index` restricted to
    /// `within`, without decoding full row payloads when supported (`Txn::fts_rank`).
    ///
    /// # Errors
    ///
    /// As [`Reader::fts_search`].
    fn fts_rank(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        Ok(self.fts_search(index, query, within, limit)?.ids)
    }
    /// Fetches visible rows of table `t` matching `ids`, projected to `columns`, in ascending
    /// `RowId` order (`Txn::fetch_rows_columns`). Missing/deleted rows are omitted.
    ///
    /// # Errors
    ///
    /// As [`Reader::rows`].
    fn fetch_rows_columns(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        let def = self.table_def(t)?;
        if ids.is_empty() {
            return Ok(Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            });
        }
        let mut set: std::collections::BTreeSet<RowId> = ids.iter().copied().collect();
        let mut out = Batch {
            row_ids: Vec::with_capacity(set.len()),
            columns: columns
                .iter()
                .map(|c| Column::with_capacity(def.columns[c.index()].data_type, set.len()))
                .collect(),
        };
        for batch in self.rows(t, columns)? {
            let batch = batch?;
            for (r, id) in batch.row_ids.iter().enumerate() {
                if set.remove(id) {
                    out.row_ids.push(*id);
                    for (dst, src) in out.columns.iter_mut().zip(&batch.columns) {
                        dst.push_from(src, r);
                    }
                    if set.is_empty() {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }
    /// [`rizzdb_txn::Txn::facet_candidates_estimate`]. Default: `None`.
    fn facet_candidates_estimate(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Option<rizzdb_txn::Estimate> {
        let _ = r;
        None
    }
    /// The table-columns scan as a stream of batches in `RowId` order (`Txn::table_columns`).
    ///
    /// # Errors
    ///
    /// As `Txn::table_columns`.
    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>>;
    /// Like [`Reader::table_columns`], additionally pushing `text_filters` (`LIKE` / `NOT LIKE`)
    /// into the storage scan.
    ///
    /// # Errors
    ///
    /// As [`Reader::table_columns`].
    fn table_columns_filtered<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
    ) -> Result<Batches<'r>> {
        let st = self.statement();
        if text_filters.is_empty() {
            return self.table_columns(t, columns, filter);
        }
        let def = self.table_def(t)?;
        let mut rows = Vec::new();
        for (rid, row) in self.scan(t)? {
            let keep = filter.iter().all(|f| f.matches(row.slot(&def, f.column)))
                && text_filters
                    .iter()
                    .all(|f| f.matches(row.slot(&def, f.column)));
            st.check_cancel()?;
            if keep {
                rows.push((rid, row));
            }
        }
        Ok(Box::new(std::iter::once(Ok(rows_batch(
            &def, &rows, columns,
        )))))
    }
    /// Like [`Reader::table_columns_filtered`], additionally pushing typed JSON path filters and
    /// subcolumn projections directly into column-primary storage scans (docs/internals/indexes-and-segments.md).
    ///
    /// # Errors
    ///
    /// As [`Reader::table_columns`].
    fn table_columns_json<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
        json_filters: &'r [rizzdb_core::JsonPathFilter],
        json_projs: &'r [rizzdb_core::JsonPathProj],
    ) -> Result<Batches<'r>> {
        let st = self.statement();
        if json_filters.is_empty() && json_projs.is_empty() {
            return self.table_columns_filtered(t, columns, filter, text_filters);
        }
        let def = self.table_def(t)?;
        let mut rows = Vec::new();
        for (rid, row) in self.scan(t)? {
            let keep = filter.iter().all(|f| f.matches(row.slot(&def, f.column)))
                && text_filters
                    .iter()
                    .all(|f| f.matches(row.slot(&def, f.column)))
                && json_filters
                    .iter()
                    .all(|f| f.matches(row.slot(&def, f.column)));
            st.check_cancel()?;
            if keep {
                rows.push((rid, row));
            }
        }
        let mut batch = rows_batch(&def, &rows, columns);
        for jp in json_projs {
            let mut col = rizzdb_core::Column::with_capacity(jp.target_type, rows.len());
            for (_, row) in &rows {
                let v = jp.eval(row.slot(&def, jp.column))?;
                col.push(&v);
            }
            batch.columns.push(col);
        }
        Ok(Box::new(std::iter::once(Ok(batch))))
    }
    /// The row path's rows (`Reader::scan`) as a stream of batches of `columns`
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
    fn as_txn(&self) -> Option<&Txn<'_>> {
        Some(self)
    }
    fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
        let key = match &name.schema {
            Some(s) => rizzdb_core::ObjectName::new(s, &name.name),
            None => rizzdb_core::ObjectName::in_public(&name.name),
        };
        self.table(&key)
    }
    fn table_def(&self, t: TableId) -> Result<std::sync::Arc<TableDef>> {
        Txn::table_def(self, t)
    }
    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        Txn::indexes_of(self, t)
    }
    fn live_tables(&self) -> Vec<TableDef> {
        Txn::live_tables(self)
    }
    fn view_def(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::ViewDef>> {
        let key = match &name.schema {
            Some(s) => rizzdb_core::ObjectName::new(s, &name.name),
            None => rizzdb_core::ObjectName::in_public(&name.name),
        };
        Txn::view(self, &key)
    }
    fn live_views(&self) -> Vec<std::sync::Arc<rizzdb_core::ViewDef>> {
        Txn::live_views(self)
    }
    fn schema_exists(&self, name: &str) -> bool {
        Txn::schema_exists(self, name)
    }
    fn live_schemas(&self) -> Vec<String> {
        Txn::live_schemas(self)
    }
    fn sequence_def(
        &self,
        name: &rizzdb_core::ObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        Txn::sequence_def(self, name)
    }
    fn sequence_by_id(
        &self,
        id: rizzdb_core::SequenceId,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        Txn::sequence_by_id(self, id)
    }
    fn resolve_sequence(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        if name.schema.is_some() {
            if let Some(rizzdb_txn::ResolvedCatalogObject::Sequence { name: seq_name, .. }) =
                self.resolve_catalog_object(name, &[])
            {
                return Txn::sequence_def(self, &seq_name);
            }
            return None;
        }
        let shared = self.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !Txn::schema_exists(self, sch) {
                continue;
            }
            if let Some(rizzdb_txn::ResolvedCatalogObject::Sequence { name: seq_name, .. }) =
                self.resolve_catalog_object_in_schema(sch, &name.name)
            {
                return Txn::sequence_def(self, &seq_name);
            }
        }
        None
    }
    fn live_sequences(&self) -> Vec<std::sync::Arc<rizzdb_core::SequenceDef>> {
        Txn::live_sequences(self)
    }
    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        let rows = profile::timed(Phase::Scan, || Txn::scan(self, t))?;
        profile::count(Counter::ScanRows, rows.len() as u64);
        Ok(rows)
    }
    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        profile::count(Counter::PointReads, 1);
        profile::timed(Phase::PointRead, || Txn::get_by_pk(self, t, key))
    }
    fn get_by_pk_projected(
        &self,
        t: TableId,
        key: &[Value],
        columns: &[ColumnId],
    ) -> Result<Option<(RowId, Vec<Value>)>> {
        profile::count(Counter::PointReads, 1);
        profile::timed(Phase::PointRead, || {
            Txn::get_by_pk_projected(self, t, key, columns)
        })
    }
    fn get_many_by_pk_projected(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Vec<Option<rizzdb_txn::ProjectedRow>>> {
        profile::count(Counter::PointReads, keys.len() as u64);
        profile::timed(Phase::PointRead, || {
            Txn::get_many_by_pk_projected(self, t, keys, columns)
        })
    }
    fn get_many_by_pk_batch(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        profile::count(Counter::PointReads, keys.len() as u64);
        profile::timed(Phase::PointRead, || {
            Txn::get_many_by_pk_batch(self, t, keys, columns)
        })
    }
    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        let rows = profile::timed(Phase::Scan, || Txn::scan_range(self, t, range))?;
        profile::count(Counter::ScanRows, rows.len() as u64);
        Ok(rows)
    }
    fn scan_range_chunks(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        on_chunk: &mut dyn FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    ) -> Result<()> {
        profile::timed(Phase::Scan, || {
            Txn::scan_range_chunks(self, t, range, limit_hint, |chunk| {
                profile::count(Counter::ScanRows, chunk.len() as u64);
                on_chunk(chunk)
            })
        })
    }
    fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        let batch = profile::timed(Phase::Scan, || {
            Txn::scan_range_batch(self, t, range, columns)
        })?;
        if let Some(b) = &batch {
            profile::count(Counter::ScanRows, b.len() as u64);
        }
        Ok(batch)
    }
    fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let batch = profile::timed(Phase::Scan, || {
            Txn::scan_range_keep_columns(self, t, range, keep, columns)
        })?;
        profile::count(Counter::RowsFetched, batch.len() as u64);
        profile::count(Counter::ScanRows, batch.len() as u64);
        Ok(batch)
    }
    fn scan_range_stream<'r>(
        &'r self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &'r [ColumnId],
    ) -> Result<Batches<'r>> {
        let cursor = profile::timed(Phase::Scan, || {
            Txn::scan_range_cursor(self, t, range, keep, columns)
        })?;
        profile::count(Counter::RowsFetched, cursor.len() as u64);
        profile::count(Counter::ScanRows, cursor.len() as u64);
        Ok(Box::new(cursor))
    }
    fn supports_index_extremes(&self, _t: TableId) -> bool {
        true
    }
    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        profile::timed(Phase::OrderedRead, || {
            Txn::index_extreme(self, i, range, reverse)
        })
    }
    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        profile::timed(Phase::OrderedRead, || {
            Txn::index_range_count(self, i, range)
        })
    }
    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        let rows = profile::timed(Phase::OrderedRead, || {
            Txn::index_range_keep(self, i, range, keep)
        })?;
        profile::count(Counter::RowsFetched, rows.len() as u64);
        Ok(rows)
    }
    fn ordered_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        Txn::ordered_range_estimate(self, i, range)
    }
    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        Txn::table_rows_estimate(self, t)
    }
    fn index_range_keep_columns(
        &self,
        _t: TableId,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let batch = profile::timed(Phase::OrderedRead, || {
            Txn::index_range_keep_columns(self, i, range, keep, columns)
        })?;
        if !columns.is_empty() {
            profile::count(Counter::RowsFetched, batch.len() as u64);
        }
        Ok(batch)
    }
    fn index_ranges_stream<'r>(
        &'r self,
        _t: TableId,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &rizzdb_txn::IndexKeep,
        shared_limit: bool,
        columns: &'r [ColumnId],
    ) -> Result<Batches<'r>> {
        let cursor = profile::timed(Phase::OrderedRead, || {
            Txn::index_ranges_cursor(self, i, ranges, keep, shared_limit, columns)
        })?;
        if !columns.is_empty() {
            profile::count(Counter::RowsFetched, cursor.len() as u64);
        }
        Ok(Box::new(cursor))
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
        let rows = profile::timed(Phase::OrderedRead, || {
            Txn::index_range_filter_limit(
                self,
                i,
                range,
                desc,
                limit,
                tie,
                prefilter,
                predicate_columns,
                predicate,
            )
        })?;
        profile::count(Counter::RowsFetched, rows.len() as u64);
        Ok(rows)
    }
    fn index_range_filter_limit_columns(
        &self,
        _t: TableId,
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
        let batch = profile::timed(Phase::OrderedRead, || {
            Txn::index_range_filter_limit_columns(
                self,
                i,
                range,
                desc,
                limit,
                tie,
                prefilter.map(rizzdb_txn::Prefilter::Bitmap),
                prefilter_exact,
                predicate_columns,
                columns,
                predicate,
            )
        })?;
        if !columns.is_empty() {
            profile::count(Counter::RowsFetched, batch.len() as u64);
        }
        Ok(batch)
    }
    fn index_readable(&self, i: IndexId) -> bool {
        Txn::index_readable(self, i)
    }
    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        let scan = profile::timed(Phase::Scan, || Txn::table_columns(self, t, columns, filter))?;
        Ok(Box::new(ProfiledScan(scan)))
    }
    fn table_columns_filtered<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
    ) -> Result<Batches<'r>> {
        let scan = profile::timed(Phase::Scan, || {
            Txn::table_columns_filtered(self, t, columns, filter, text_filters)
        })?;
        Ok(Box::new(ProfiledScan(scan)))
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
        let scan = profile::timed(Phase::Scan, || {
            Txn::table_columns_json(
                self,
                t,
                columns,
                filter,
                text_filters,
                json_filters,
                json_projs,
            )
        })?;
        Ok(Box::new(ProfiledScan(scan)))
    }
    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        let scan = profile::timed(Phase::Scan, || Txn::rows_columns(self, t, columns))?;
        Ok(Box::new(ProfiledScan(scan)))
    }
    fn bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        let batch = profile::timed(Phase::BitmapScan, || Txn::bitmap_scan(self, s, columns))?;
        profile::count(Counter::RowsFetched, batch.len() as u64);
        Ok(batch)
    }
    fn try_bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        let batch = profile::timed(Phase::BitmapScan, || Txn::try_bitmap_scan(self, s, columns))?;
        profile::count(Counter::RowsFetched, batch.len() as u64);
        Ok(batch)
    }
    fn bitmap_estimate(&self, s: &rizzdb_txn::BitmapScan) -> Option<rizzdb_txn::Estimate> {
        Txn::bitmap_estimate(self, s)
    }
    fn facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        profile::timed(Phase::FacetCount, || Txn::facet_counts_filtered(self, r))
    }
    fn try_facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        profile::timed(Phase::FacetCount, || {
            Txn::try_facet_counts_filtered(self, r)
        })
    }
    fn facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let batch = profile::timed(Phase::FacetCandidates, || {
            Txn::facet_candidates(self, r, columns)
        })?;
        profile::count(Counter::RowsFetched, batch.len() as u64);
        Ok(batch)
    }
    fn try_facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let batch = profile::timed(Phase::FacetCandidates, || {
            Txn::try_facet_candidates(self, r, columns)
        })?;
        profile::count(Counter::RowsFetched, batch.len() as u64);
        Ok(batch)
    }
    fn facet_candidates_estimate(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Option<rizzdb_txn::Estimate> {
        Txn::facet_candidates_estimate(self, r)
    }
    fn try_facet_matched_rows(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::Candidates>> {
        let rows = profile::timed(Phase::FacetCandidates, || {
            Txn::try_facet_matched_rows(self, r)
        })?;
        if let Some(rows) = &rows {
            profile::count(Counter::FacetCandidates, rows.len());
        }
        Ok(rows)
    }
    fn facet_candidate_ids(
        &self,
        r: &rizzdb_txn::FacetRequest,
        wait: bool,
    ) -> Result<Option<Vec<RowId>>> {
        let ids = profile::timed(Phase::FacetCandidates, || {
            Txn::facet_candidate_ids(self, r, wait)
        })?;
        profile::count(Counter::FacetCandidates, ids.len() as u64);
        Ok(Some(ids))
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
        profile::timed(Phase::OrderedRead, || {
            Txn::index_entries_within(self, i, desc, limit, tie, allowed, max_entries)
        })
    }
    fn index_entries_within_range(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        profile::timed(Phase::OrderedRead, || {
            Txn::index_entries_within_range(self, i, range, desc, limit, tie, allowed, max_entries)
        })
    }
    fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[rizzdb_txn::JsonBitmapPred<'_>],
    ) -> Result<rizzdb_txn::Candidates> {
        profile::timed(Phase::FacetCandidates, || {
            Txn::json_bitmap_eval(self, index, preds)
        })
    }
    fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&rizzdb_txn::Candidates>,
        base_not: Option<&rizzdb_txn::Candidates>,
        ranges: &[(String, rizzdb_core::DataType, rizzdb_core::ValueRange)],
        selections: &[(String, Vec<rizzdb_core::Value>)],
        counts: &[String],
    ) -> Result<rizzdb_txn::JsonFacetResult> {
        profile::timed(Phase::FacetCount, || {
            Txn::json_bitmap_facet_counts(self, index, base, base_not, ranges, selections, counts)
        })
    }
    fn fts_search(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<rizzdb_txn::FtsHits> {
        let hits = profile::timed(Phase::FtsMatch, || {
            Txn::fts_search(self, index, query, within, limit)
        })?;
        profile::count(Counter::FtsMatches, hits.total_hits);
        Ok(hits)
    }
    fn fts_rank_scored(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        profile::timed(Phase::FtsMatch, || {
            Txn::fts_rank_scored(self, index, query, within, limit)
        })
    }
    fn fts_rank_scored_with_ties(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        profile::timed(Phase::FtsMatch, || {
            Txn::fts_rank_scored_with_ties(self, index, query, within, limit)
        })
    }
    fn fts_rank(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        profile::timed(Phase::FtsMatch, || {
            Txn::fts_rank(self, index, query, within, limit)
        })
    }
    fn fetch_rows_columns(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        profile::count(Counter::RowsFetched, ids.len() as u64);
        profile::timed(Phase::Fetch, || {
            Txn::fetch_rows_columns(self, t, ids, columns)
        })
    }
}

/// A table scan's batches, each pull timed as [`Phase::Scan`].
struct ProfiledScan<I>(I);

impl<I: Iterator<Item = Result<Batch>>> Iterator for ProfiledScan<I> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Self::Item> {
        let _t = profile::timer(Phase::Scan);
        let next = self.0.next();
        if let Some(Ok(batch)) = &next {
            profile::count(Counter::Batches, 1);
            profile::count(Counter::ScanRows, batch.len() as u64);
        }
        next
    }
}

/// Adapter exposing any [`Reader`] to `rizzdb-sql`'s [`rizzdb_sql::CatalogLookup`] seam.
pub(crate) struct ReaderCatalog<'a, R: Reader + ?Sized>(pub(crate) &'a R);

impl<R: Reader + ?Sized> rizzdb_sql::CatalogLookup for ReaderCatalog<'_, R> {
    fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
        self.0.table_id(name)
    }

    fn table_def(&self, table: TableId) -> Result<std::sync::Arc<TableDef>> {
        self.0.table_def(table)
    }

    fn view_def(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::ViewDef>> {
        self.0.view_def(name)
    }

    fn check_cancel(&self) -> Result<()> {
        self.0.statement().check_cancel()
    }

    fn resolve_relation(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Result<rizzdb_sql::ResolvedRelation> {
        self.0.resolve_relation(name)
    }

    fn resolve_sequence(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.0.resolve_sequence(name)
    }

    fn sequence_def(
        &self,
        id: rizzdb_core::SequenceId,
    ) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.0.sequence_by_id(id)
    }

    fn resolve_enum(
        &self,
        name: &rizzdb_core::ParsedObjectName,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        let shared = self.0.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        self.0.resolve_enum(name, &search_path)
    }

    fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.0.enum_def(id)
    }

    fn time_zone(&self) -> rizzdb_core::TimeZone {
        self.0.statement().get().time_zone().clone()
    }
}

/// The error of a [`Reader`] default for a read the reader does not offer.
fn unsupported(read: &str) -> rizzdb_core::Error {
    rizzdb_core::Error::Unsupported {
        message: format!("this reader has no {read}"),
    }
}

/// A batch in key order put into `RowId` order, as every scan gives its rows (float sums
/// depend on the row order).
fn by_row_id(batch: Batch) -> Batch {
    if batch.row_ids.windows(2).all(|w| w[0] <= w[1]) {
        return batch;
    }
    let mut rows: Vec<usize> = (0..batch.row_ids.len()).collect();
    rows.sort_by_key(|i| batch.row_ids[*i]);
    Batch {
        row_ids: rows.iter().map(|i| batch.row_ids[*i]).collect(),
        columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
    }
}
