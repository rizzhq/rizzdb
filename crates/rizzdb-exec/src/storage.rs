//! The engine's narrow view of storage (ADR-0079): definitions, estimates and the reads of one
//! physical scan's access paths. The transaction implements it; virtual tables will implement
//! the scan part.

use std::sync::Arc;

use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{
    Batch, CatalogVersion, ColumnId, DataType, Error, IndexDef, IndexId, KeyRange, Result, RowId,
    TableDef, TableId, Value, ValueRange,
};
pub use rizzdb_txn::{BitmapScan, Estimate, FacetSelect, IndexKeep};
use rizzdb_txn::{Candidates, JsonBitmapPred, Txn};

/// A row's id and the values of the columns read.
type IdRow = (RowId, Vec<Value>);

/// The values of `columns` of the row of `t` whose primary key is `key`, when every one of
/// `columns` is a key column whose value in `key` is already of the column's type: found
/// through the key index without reading the row, with the row's id. `None` when the read
/// needs the row.
fn key_only_point(
    txn: &Txn<'_>,
    t: TableId,
    key: &[Value],
    columns: &[ColumnId],
) -> Result<Option<Option<IdRow>>> {
    let def = Txn::table_def(txn, t)?;
    if key.len() != def.primary_key.len() {
        return Ok(None);
    }
    let mut values = Vec::with_capacity(columns.len());
    for c in columns {
        let Some(pos) = def.primary_key.iter().position(|k| k == c) else {
            return Ok(None);
        };
        let v = &key[pos];
        // Only values that equal their key encoding exactly (no float signed zeros or
        // decimal scales); the temporal types stay with the row read (docs/internals/sql-and-types.md).
        let exact = matches!(v, Value::Bool(_) | Value::Int64(_) | Value::Text(_));
        if !exact || !def.columns[c.index()].data_type.admits(v) {
            return Ok(None);
        }
        values.push(v.clone());
    }
    Ok(Some(Txn::row_id_by_pk(txn, t, key)?.map(|id| (id, values))))
}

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

    /// Native `JSONB` path-level planner statistics for `(t, col)` populated by `ANALYZE` (`docs/internals/query-execution.md`).
    fn jsonb_path_stats(
        &self,
        _t: TableId,
        _col: ColumnId,
    ) -> Option<Arc<rizzdb_core::JsonbPathStats>> {
        None
    }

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

    /// Every row of `t`, the given columns in order, that passes `filters` (conjuncts of the
    /// predicate): each of them when [`Storage::scan_filters_rows`] holds for `t`, else when
    /// the storage can tell (a row may pass anyway).
    ///
    /// # Errors
    ///
    /// The read's error.
    fn scan<'a>(
        &'a self,
        t: TableId,
        columns: &'a [ColumnId],
        filters: &'a ScanFilters,
    ) -> Result<Batches<'a>>;

    /// Whether [`Storage::scan`] of `t` keeps only the rows that pass its filters.
    fn scan_filters_rows(&self, t: TableId) -> bool;

    /// The distinct visible rows of `t` whose single-column primary key is one of `keys`, in
    /// `RowId` order, absent keys skipped.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn pk_points(&self, t: TableId, keys: &[Value], columns: &[ColumnId]) -> Result<Batch>;

    /// The values of `columns` of the row of `t` whose primary key is `key`, if it is visible.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn pk_point(
        &self,
        t: TableId,
        key: &Value,
        columns: &[ColumnId],
    ) -> Result<Option<Vec<Value>>> {
        let batch = self.pk_points(t, std::slice::from_ref(key), columns)?;
        Ok((!batch.row_ids.is_empty()).then(|| batch.columns.iter().map(|c| c.get(0)).collect()))
    }

    /// The rows of the table of ordered index `i` whose entries fall in `ranges` that `keep`
    /// keeps (counted per range). Full primary-key range scans (`IndexKeep::All` with non-empty
    /// `columns`) may stream in index order while other reads stream in `RowId` order; callers
    /// requiring a specific output order sort explicitly.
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

    /// The visible rows of `t` among `ids`, in `RowId` order (missing ones skipped).
    ///
    /// # Errors
    ///
    /// The read's error.
    fn rows_by_id(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch>;

    /// Like [`Storage::rows_by_id`], also projecting typed JSON paths (`json_projs`) appended
    /// after `columns`. Columnar storages gather shredded JSON subcolumns directly without
    /// reconstructing full JSON documents.
    ///
    /// # Errors
    ///
    /// The read's error or a JSON path evaluation error.
    fn rows_by_id_with_json(
        &self,
        t: TableId,
        ids: &[RowId],
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        if json_projs.is_empty() {
            return self.rows_by_id(t, ids, columns);
        }
        let (fetch, sources) = json_proj_fetch_columns(columns, json_projs);
        let batch = self.rows_by_id(t, ids, &fetch)?;
        Ok(project_json(batch, columns.len(), json_projs, &sources))
    }

    /// Like [`Storage::bitmap_scan`], also projecting typed JSON paths (`json_projs`) appended
    /// after `columns` via shredded columnar `multi_get`.
    ///
    /// # Errors
    ///
    /// The read's error or a JSON path evaluation error.
    fn bitmap_scan_with_json(
        &self,
        s: &BitmapScan,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        if json_projs.is_empty() {
            return self.bitmap_scan(s, columns);
        }
        let (fetch, sources) = json_proj_fetch_columns(columns, json_projs);
        let batch = self.bitmap_scan(s, &fetch)?;
        Ok(project_json(batch, columns.len(), json_projs, &sources))
    }

    /// The rows of `t` that `cut` reads in the order of ordered index `index` (including a
    /// table's primary-key ordered unique index), in `range`, keeping those `predicate` holds for
    /// until `cut.n` are kept and the entries tied with the last on `cut.tie` are seen; in
    /// `RowId` order, `columns` of each. `predicate` sees `predicate_columns` of a row (the other
    /// slots `NULL`). With `cut.prefilter`, only the rows its bitmap scan selects are read; with
    /// `cut.exact`, those rows pass without `predicate`.
    ///
    /// # Errors
    ///
    /// The read's error.
    #[allow(clippy::too_many_arguments)]
    fn ordered_filter_limit(
        &self,
        t: TableId,
        index: IndexId,
        range: &KeyRange,
        cut: &Cut<'_>,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&rizzdb_core::Row) -> bool,
    ) -> Result<Option<Batch>>;

    /// Whether the ordered indexes' ends of `t` can be read ([`Storage::index_extreme`]).
    fn reads_extremes(&self, t: TableId) -> bool;

    /// The first (`!reverse`) or last (`reverse`) visible tuple of ordered index `i` in
    /// `range`, without reading rows; `None` when the range holds no entry.
    ///
    /// # Errors
    ///
    /// `NotCovered` when the index stopped covering the snapshot, or the read's error.
    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>>;

    /// The first (`!reverse`) or last (`reverse`) visible tuple of ordered index `i` in `range`
    /// whose row sequence is in `allowed`. Returns `Ok(None)` if `max_walk` is exceeded or
    /// unsupported so the caller can fall back to fetching `allowed`.
    ///
    /// # Errors
    ///
    /// As [`Storage::index_extreme`].
    fn index_extreme_within(
        &self,
        _i: IndexId,
        _range: &KeyRange,
        _reverse: bool,
        _allowed: &Candidates,
        _max_walk: usize,
    ) -> Result<Option<Option<Vec<Value>>>> {
        Ok(None)
    }

    /// How many visible entries of ordered index `i` fall in `range`, without reading rows.
    ///
    /// # Errors
    ///
    /// `NotCovered` when the index stopped covering the snapshot, or the read's error.
    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64>;

    /// The rows (sequences) JSON-path bitmap index `i` holds for each of `preds`.
    ///
    /// # Errors
    ///
    /// `NotCovered` when the index does not cover the snapshot; the read's error.
    fn json_bitmap(&self, i: IndexId, preds: &[JsonBitmapPred<'_>]) -> Result<Candidates>;

    /// The rows of the bitmap scan `s`, as a set; `None` when its indexes do not cover the
    /// snapshot.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn bitmap_rows(&self, s: &BitmapScan) -> Result<Option<Candidates>>;

    /// Exact visible row count of `t` without scanning rows when a covered index can answer it;
    /// `None` otherwise.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn table_row_count(&self, _t: TableId) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Exact MVCC-visible scalar bitmap facet counts for `r`; `None` when an involved index does
    /// not cover the snapshot.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn facet_counts(
        &self,
        _r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::FacetCounts>> {
        Ok(None)
    }

    /// Exact SQL `GROUP BY` counts for JSON path `path` (typed as `target`) over JSON-path bitmap
    /// index `i`; `None` when the index does not cover the snapshot or cannot guarantee exact SQL
    /// formatting.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn json_sql_group_counts(
        &self,
        _i: IndexId,
        _base: Option<&Candidates>,
        _ranges: &[(String, DataType, ValueRange)],
        _selections: &[(String, Vec<Value>)],
        _path: &str,
        _target: DataType,
    ) -> Result<Option<Vec<(Value, usize)>>> {
        Ok(None)
    }

    /// The rows (sequences) the full-text `query` matches in index `index`, among `within`.
    ///
    /// # Errors
    ///
    /// An unknown or non-full-text index; the read's error.
    fn fts_matched(
        &self,
        index: &str,
        query: &str,
        within: Option<&Candidates>,
    ) -> Result<Candidates>;

    /// Up to `limit` rows the full-text `query` matches in index `index` among `within`, by
    /// descending BM25 score with their scores; with `ties`, every row tied with the last.
    ///
    /// # Errors
    ///
    /// As [`Storage::fts_matched`].
    fn fts_ranked(
        &self,
        index: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        ties: bool,
    ) -> Result<Vec<(RowId, f32)>>;

    /// Acquires a row lock on `(t, id)` in `mode` with wait policy `wait` (`ADR-0082`).
    ///
    /// # Errors
    ///
    /// `ReadOnlyTransaction` (`25006`), `LockNotAvailable` (`55P03`), `DeadlockDetected`
    /// (`40P01`), `WriteConflict` (`40001`), or `QueryCancelled`.
    fn lock_row(
        &self,
        t: TableId,
        id: RowId,
        mode: rizzdb_core::LockMode,
        wait: rizzdb_core::LockWait,
    ) -> Result<rizzdb_core::LockOutcome> {
        let _ = (t, id, mode, wait);
        Err(rizzdb_core::Error::ReadOnlyTransaction)
    }

    /// Whether the underlying transaction is read-only (`ADR-0082`: a locking `SELECT` in a
    /// read-only transaction fails with `25006` even when zero rows match).
    fn is_read_only(&self) -> bool {
        true
    }

    /// Creates a private VFS-backed temporary spill file (`query-spill-*.tmp`, `ADR-0080`),
    /// deleted automatically when dropped. Returns `None` for mock/in-memory storage without
    /// spill support.
    fn create_spill_file(&self) -> Option<rizzdb_txn::SpillFile> {
        None
    }
}

/// The conjuncts a table scan applies: value ranges of columns, and `LIKE` tests of text
/// columns.
#[derive(Clone, Debug, Default)]
pub struct ScanFilters {
    /// One range per column.
    pub ranges: Vec<ValueRange>,
    /// `LIKE` / `NOT LIKE` tests.
    pub text: Vec<rizzdb_core::TextFilter>,
    /// Scalar JSON-path tests, which shredded subcolumns answer without the documents.
    pub json: Vec<rizzdb_core::JsonPathFilter>,
    /// Scalar JSON-path reads, the columns a scan's batches carry after its columns.
    pub projs: Vec<rizzdb_core::JsonPathProj>,
}

/// `batch`, read as its first `keep` columns and the JSON columns at `sources`, as those
/// columns and then each of `projs` read from its source column.
#[must_use]
pub fn project_json(
    mut batch: Batch,
    keep: usize,
    projs: &[rizzdb_core::JsonPathProj],
    sources: &[usize],
) -> Batch {
    let n = batch.row_ids.len();
    let computed: Vec<rizzdb_core::Column> = projs
        .iter()
        .zip(sources)
        .map(|(p, &s)| {
            let mut col = rizzdb_core::Column::with_capacity(p.target_type, n);
            for i in 0..n {
                col.push(&p.eval(&batch.columns[s].get(i)).unwrap_or(Value::Null));
            }
            col
        })
        .collect();
    batch.columns.truncate(keep);
    batch.columns.extend(computed);
    batch
}

/// How an ordered read with a filter stops: after `n` kept rows and the entries tied with the
/// last on the tuple positions `tie`, walking the order backwards when `reverse`.
#[derive(Clone, Debug)]
pub struct Cut<'a> {
    /// Whether the order is walked backwards.
    pub reverse: bool,
    /// How many kept rows end the read.
    pub n: usize,
    /// The key tuple positions whose ties with the last kept row are also read.
    pub tie: std::ops::Range<usize>,
    /// A bitmap scan whose rows are the only ones read.
    pub prefilter: Option<rizzdb_txn::Prefilter<'a>>,
    /// Whether every row of `prefilter` satisfies the filter.
    pub exact: bool,
    /// Optional cap on index entries walked before aborting (`Ok(None)`) so the caller can fall
    /// back to scanning `prefilter` directly.
    pub max_walk: Option<usize>,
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
        Txn::table_rows_estimate_with_memtables(self, t)
    }

    fn jsonb_path_stats(
        &self,
        t: TableId,
        col: ColumnId,
    ) -> Option<Arc<rizzdb_core::JsonbPathStats>> {
        Txn::jsonb_path_stats(self, t, col)
    }

    fn index_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        Txn::ordered_range_estimate(self, i, range)
    }

    fn bitmap_estimate(&self, s: &BitmapScan) -> Option<Estimate> {
        Txn::bitmap_estimate(self, s)
    }

    fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        let batch = profile::timed(Phase::Scan, || Txn::try_bitmap_scan(self, s, columns))?;
        profile::count(Counter::RowsFetched, batch.row_ids.len() as u64);
        profile::count(Counter::ScanRows, batch.row_ids.len() as u64);
        Ok(batch)
    }

    fn bitmap_scan_with_json(
        &self,
        s: &BitmapScan,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        let batch = profile::timed(Phase::Scan, || {
            Txn::try_bitmap_scan_with_json(self, s, columns, json_projs)
        })?;
        profile::count(Counter::RowsFetched, batch.row_ids.len() as u64);
        profile::count(Counter::ScanRows, batch.row_ids.len() as u64);
        Ok(batch)
    }

    fn plan_catalog_version(&self) -> Option<CatalogVersion> {
        Txn::plan_catalog_version(self)
    }

    fn scan<'a>(
        &'a self,
        t: TableId,
        columns: &'a [ColumnId],
        filters: &'a ScanFilters,
    ) -> Result<Batches<'a>> {
        let read = profile::timed(Phase::Scan, || {
            if filters.json.is_empty() && filters.projs.is_empty() {
                Txn::table_columns_filtered(self, t, columns, &filters.ranges, &filters.text)
            } else {
                Txn::table_columns_json(
                    self,
                    t,
                    columns,
                    &filters.ranges,
                    &filters.text,
                    &filters.json,
                    &filters.projs,
                )
            }
        })?;
        Ok(Box::new(Profiled {
            inner: Box::new(read),
            phase: Phase::Scan,
            fetched: false,
        }))
    }

    fn scan_filters_rows(&self, _t: TableId) -> bool {
        true
    }

    fn pk_points(&self, t: TableId, keys: &[Value], columns: &[ColumnId]) -> Result<Batch> {
        profile::count(Counter::PointReads, keys.len() as u64);
        let _t = profile::timer(Phase::PointRead);
        let [key] = keys else {
            let batch = Txn::get_many_by_pk_batch(self, t, keys, columns)?;
            profile::count(Counter::RowsFetched, batch.row_ids.len() as u64);
            return Ok(batch);
        };
        // One key: a point read, without the batched read's sorting and merging.
        let def = Txn::table_def(self, t)?;
        let key = std::slice::from_ref(key);
        let row = match key_only_point(self, t, key, columns)? {
            Some(found) => found,
            None => Txn::get_by_pk_projected(self, t, key, columns)?,
        };
        let mut out: Vec<rizzdb_core::Column> = columns
            .iter()
            .map(|c| rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, 1))
            .collect();
        let mut row_ids = Vec::new();
        if let Some((id, values)) = row {
            profile::count(Counter::RowsFetched, 1);
            row_ids.push(id);
            for (col, v) in out.iter_mut().zip(&values) {
                col.push(v);
            }
        }
        Ok(Batch {
            row_ids,
            columns: out,
        })
    }

    fn pk_point(
        &self,
        t: TableId,
        key: &Value,
        columns: &[ColumnId],
    ) -> Result<Option<Vec<Value>>> {
        profile::count(Counter::PointReads, 1);
        let _t = profile::timer(Phase::PointRead);
        let key = std::slice::from_ref(key);
        let found = match key_only_point(self, t, key, columns)? {
            Some(found) => found,
            None => Txn::get_by_pk_projected(self, t, key, columns)?,
        };
        if found.is_some() {
            profile::count(Counter::RowsFetched, 1);
        }
        Ok(found.map(|(_, values)| values))
    }

    fn index_ranges<'a>(
        &'a self,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>> {
        if matches!(keep, IndexKeep::All) && !columns.is_empty() && self.is_primary_key_index(i) {
            let rows = OrderedOrder {
                txn: self,
                index: i,
                ranges: ranges.iter().cloned().collect(),
                ask: ORDERED_FIRST_ROWS,
                columns,
            };
            return Ok(Box::new(Profiled {
                inner: Box::new(rows),
                phase: Phase::OrderedRead,
                fetched: true,
            }));
        }
        let read = profile::timed(Phase::OrderedRead, || {
            Txn::index_ranges_cursor(self, i, ranges, keep, false, columns)
        })?;
        Ok(Box::new(Profiled {
            inner: Box::new(read),
            phase: Phase::OrderedRead,
            fetched: true,
        }))
    }

    fn rows_by_id(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        let batch = profile::timed(Phase::Scan, || {
            Txn::fetch_rows_columns(self, t, ids, columns)
        })?;
        profile::count(Counter::RowsFetched, batch.row_ids.len() as u64);
        profile::count(Counter::ScanRows, batch.row_ids.len() as u64);
        Ok(batch)
    }

    fn rows_by_id_with_json(
        &self,
        t: TableId,
        ids: &[RowId],
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        let batch = profile::timed(Phase::Scan, || {
            Txn::fetch_rows_columns_with_json(self, t, ids, columns, json_projs)
        })?;
        profile::count(Counter::RowsFetched, batch.row_ids.len() as u64);
        profile::count(Counter::ScanRows, batch.row_ids.len() as u64);
        Ok(batch)
    }

    fn ordered_filter_limit(
        &self,
        _t: TableId,
        index: IndexId,
        range: &KeyRange,
        cut: &Cut<'_>,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&rizzdb_core::Row) -> bool,
    ) -> Result<Option<Batch>> {
        let batch = profile::timed(Phase::OrderedRead, || {
            Txn::index_range_filter_limit_columns_bounded(
                self,
                index,
                range,
                cut.reverse,
                cut.n,
                &cut.tie,
                cut.prefilter,
                cut.exact,
                cut.max_walk,
                predicate_columns,
                columns,
                predicate,
            )
        })?;
        if let Some(ref b) = batch {
            profile::count(Counter::RowsFetched, b.row_ids.len() as u64);
            profile::count(Counter::ScanRows, b.row_ids.len() as u64);
        }
        Ok(batch)
    }

    fn reads_extremes(&self, _t: TableId) -> bool {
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

    fn index_extreme_within(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
        allowed: &Candidates,
        max_walk: usize,
    ) -> Result<Option<Option<Vec<Value>>>> {
        profile::timed(Phase::OrderedRead, || {
            Txn::index_extreme_within(self, i, range, reverse, allowed, max_walk)
        })
    }

    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        profile::timed(Phase::OrderedRead, || {
            Txn::index_range_count(self, i, range)
        })
    }

    fn json_bitmap(&self, i: IndexId, preds: &[JsonBitmapPred<'_>]) -> Result<Candidates> {
        Txn::json_bitmap_eval(self, i, preds)
    }

    fn bitmap_rows(&self, s: &BitmapScan) -> Result<Option<Candidates>> {
        let r = rizzdb_txn::FacetRequest {
            table: s.table,
            rows: None,
            rows_not: None,
            filters: s.conds.clone(),
            selections: Vec::new(),
            counts: Vec::new(),
        };
        profile::timed(Phase::FacetCandidates, || {
            Txn::try_facet_matched_rows(self, &r)
        })
    }

    fn table_row_count(&self, t: TableId) -> Result<Option<u64>> {
        profile::timed(Phase::FacetCandidates, || {
            Txn::try_table_live_count(self, t)
        })
    }

    fn facet_counts(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::FacetCounts>> {
        profile::timed(
            Phase::FacetCandidates,
            || match Txn::try_facet_counts_filtered(self, r) {
                Ok(fc) => Ok(Some(fc)),
                Err(rizzdb_core::Error::NotCovered(_)) => Ok(None),
                Err(e) => Err(e),
            },
        )
    }

    fn json_sql_group_counts(
        &self,
        i: IndexId,
        base: Option<&Candidates>,
        ranges: &[(String, DataType, ValueRange)],
        selections: &[(String, Vec<Value>)],
        path: &str,
        target: DataType,
    ) -> Result<Option<Vec<(Value, usize)>>> {
        profile::timed(Phase::FacetCandidates, || {
            Txn::json_bitmap_sql_group_counts(self, i, base, None, ranges, selections, path, target)
        })
    }

    fn fts_matched(
        &self,
        index: &str,
        query: &str,
        within: Option<&Candidates>,
    ) -> Result<Candidates> {
        Ok(Txn::fts_search(self, index, query, within, 0)?.matched)
    }

    fn fts_ranked(
        &self,
        index: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        ties: bool,
    ) -> Result<Vec<(RowId, f32)>> {
        if ties {
            Txn::fts_rank_scored_with_ties(self, index, query, within, limit)
        } else {
            Txn::fts_rank_scored(self, index, query, within, limit)
        }
    }

    fn lock_row(
        &self,
        t: TableId,
        id: RowId,
        mode: rizzdb_core::LockMode,
        wait: rizzdb_core::LockWait,
    ) -> Result<rizzdb_core::LockOutcome> {
        Txn::lock_row(self, t, id, mode, wait)
    }

    fn is_read_only(&self) -> bool {
        self.kind() == rizzdb_txn::TxnKind::ReadOnly
    }

    fn create_spill_file(&self) -> Option<rizzdb_txn::SpillFile> {
        Some(Txn::create_spill_file(self))
    }
}

/// A read whose batches count in the profile: the time pulling each in `phase`, its rows as
/// scanned, and as fetched too when `fetched` (a keyed read, not a whole-table scan).
struct Profiled<'a> {
    inner: Batches<'a>,
    phase: Phase,
    fetched: bool,
}

impl Iterator for Profiled<'_> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Result<Batch>> {
        let next = profile::timed(self.phase, || self.inner.next());
        if let Some(Ok(b)) = &next {
            let n = b.row_ids.len() as u64;
            profile::count(Counter::ScanRows, n);
            if self.fetched {
                profile::count(Counter::RowsFetched, n);
            }
        }
        next
    }
}

/// Rows fetched per batch of a read by row id.
const FETCH_ROWS: usize = 1_024;

fn json_proj_fetch_columns(
    columns: &[ColumnId],
    json_projs: &[rizzdb_core::JsonPathProj],
) -> (Vec<ColumnId>, Vec<usize>) {
    let mut fetch = columns.to_vec();
    let mut sources = Vec::with_capacity(json_projs.len());
    for jp in json_projs {
        let pos = fetch
            .iter()
            .position(|&c| c == jp.column)
            .unwrap_or_else(|| {
                fetch.push(jp.column);
                fetch.len() - 1
            });
        sources.push(pos);
    }
    (fetch, sources)
}

/// The rows of `t` among `ids` (ascending), fetched a batch at a time; `held` stays reserved
/// while the read lasts.
pub(crate) fn rows_by_ids<'a>(
    storage: &'a dyn Storage,
    t: TableId,
    columns: &'a [ColumnId],
    ids: impl AsRef<[RowId]> + 'a,
    held: Option<Reservation<'a>>,
) -> Batches<'a> {
    rows_by_ids_with_json(storage, t, columns, &[], ids, held)
}

/// Like [`rows_by_ids`], also fetching shredded JSON path projections (`json_projs`).
pub(crate) fn rows_by_ids_with_json<'a>(
    storage: &'a dyn Storage,
    t: TableId,
    columns: &'a [ColumnId],
    json_projs: &'a [rizzdb_core::JsonPathProj],
    ids: impl AsRef<[RowId]> + 'a,
    held: Option<Reservation<'a>>,
) -> Batches<'a> {
    let mut at = 0;
    Box::new(std::iter::from_fn(move || {
        let _held = &held;
        let slice = ids.as_ref();
        if at >= slice.len() {
            return None;
        }
        let end = slice.len().min(at + FETCH_ROWS);
        let chunk = &slice[at..end];
        at = end;
        if json_projs.is_empty() {
            Some(storage.rows_by_id(t, chunk, columns))
        } else {
            Some(storage.rows_by_id_with_json(t, chunk, columns, json_projs))
        }
    }))
}

/// An ordered-index range read in index order, with the transaction's own writes merged: one
/// bounded chunk per pull, the next resuming after the last encoded entry key read (docs/internals/query-execution.md).
struct OrderedOrder<'a> {
    txn: &'a Txn<'a>,
    index: IndexId,
    /// Remaining ranges to read, front first.
    ranges: std::collections::VecDeque<KeyRange>,
    /// Rows asked of the next chunk, doubling up to the byte-capped chunk cap.
    ask: usize,
    columns: &'a [ColumnId],
}

impl Iterator for OrderedOrder<'_> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Result<Batch>> {
        loop {
            let range = self.ranges.pop_front()?;
            match self
                .txn
                .index_range_chunk_columns(self.index, &range, self.columns, self.ask)
            {
                Err(e) => {
                    self.ranges.clear();
                    return Some(Err(e));
                }
                Ok((batch, resume)) => {
                    self.ask = next_ask(self.ask, &batch);
                    if let Some(key) = resume {
                        self.ranges.push_front(KeyRange {
                            lower: std::ops::Bound::Excluded(key),
                            upper: range.upper,
                        });
                    }
                    if !batch.row_ids.is_empty() {
                        return Some(Ok(batch));
                    }
                }
            }
        }
    }
}

/// About the bytes of one ordered-index chunk: a range of wide rows streams in batches of this
/// size, not of [`ORDERED_MAX_ROWS`] rows each (docs/internals/query-execution.md).
const ORDERED_BATCH_BYTES: usize = 256 * 1024;

/// The most rows of one ordered-index chunk.
const ORDERED_MAX_ROWS: usize = 1024;

/// The rows of an ordered-index read's first chunk, read before the rows' width is known: few, so
/// a range of wide rows holds a few rows, not a full chunk, before it is sized.
const ORDERED_FIRST_ROWS: usize = 4;

/// The rows of the second chunk at most: the first chunk only measures the width.
const ORDERED_SECOND_ROWS: usize = 256;

/// The rows to ask of the chunk after `batch`: twice `ask` ([`ORDERED_SECOND_ROWS`] after the
/// first chunk), at most as many as fit in [`ORDERED_BATCH_BYTES`] at `batch`'s row width (at
/// least 1).
fn next_ask(ask: usize, batch: &Batch) -> usize {
    let grown = if ask <= ORDERED_FIRST_ROWS {
        ORDERED_SECOND_ROWS
    } else {
        ask.saturating_mul(2)
    };
    let doubled = grown.min(ORDERED_MAX_ROWS);
    if batch.row_ids.is_empty() {
        return doubled;
    }
    let width = rizzdb_core::query_memory::batch_bytes(batch) / batch.row_ids.len();
    doubled.min(ORDERED_BATCH_BYTES / width.max(1)).max(1)
}

/// What the engine writes through: the reads of [`Storage`] and one transaction's writes
/// (ADR-0079). Uniqueness is the transaction's: a write that would duplicate a key fails.
pub trait Writer: Storage {
    /// The id of the row of `t` whose primary key is `key`, in the transaction's view.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn row_id_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<RowId>>;

    /// The ids of rows of the keyless table `def` equal (in its live columns) to `rows`: one
    /// distinct row per entry, equal rows being interchangeable.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` when a row is no longer in the table; the scan's error.
    fn row_ids_of(
        &self,
        def: &TableDef,
        rows: &[Vec<Value>],
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<Vec<RowId>>;

    /// Whether a table's foreign key references `t`: any of its columns, or with `cols` one of
    /// those.
    fn referenced(&self, t: TableId, cols: Option<&[ColumnId]>) -> bool;

    /// Deletes the rows `ids` of `t`; how many it deleted.
    ///
    /// # Errors
    ///
    /// The write's error.
    fn delete_rows(&mut self, t: TableId, ids: &[RowId]) -> Result<usize>;

    /// The unique ordered indexes of `t` ready for use (`docs/internals/indexes-and-segments.md`).
    fn unique_indexes(&self, t: TableId) -> Vec<rizzdb_core::IndexDef>;

    /// The id of the row of `t` whose key in the unique index `ix` equals `row`'s.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn row_id_by_unique_index(
        &self,
        t: TableId,
        ix: rizzdb_core::IndexId,
        row: &rizzdb_core::Row,
    ) -> Result<Option<RowId>>;

    /// The row `id` of `t`, in the transaction's view.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn row(&self, t: TableId, id: RowId) -> Result<Option<rizzdb_core::Row>>;

    /// Replaces the row `id` of `t` with `row`.
    ///
    /// # Errors
    ///
    /// The write's error (a duplicate key, a violated column invariant).
    fn update_row(&mut self, t: TableId, id: RowId, row: rizzdb_core::Row) -> Result<()>;

    /// Checks the outgoing foreign keys of `row` of `def`.
    ///
    /// # Errors
    ///
    /// `ForeignKeyViolation` for a missing parent key; the read's error.
    fn check_foreign_keys(&mut self, def: &TableDef, row: &rizzdb_core::Row) -> Result<()>;

    /// Applies the `ON DELETE` actions of the keys referencing `def`, whose rows `deleted`
    /// the statement deleted.
    ///
    /// # Errors
    ///
    /// The violation a `RESTRICT` or `NO ACTION` key reports; a cascaded write's error.
    fn parent_deleted(
        &mut self,
        def: &TableDef,
        deleted: &[rizzdb_core::Row],
        catalog_funcs: Option<&crate::expr::CatalogFuncs>,
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()>;

    /// Applies the `ON UPDATE` actions of the keys referencing `def`, whose rows the statement
    /// changed from `.0` to `.1`.
    ///
    /// # Errors
    ///
    /// As [`Self::parent_deleted`].
    fn parent_updated(
        &mut self,
        def: &TableDef,
        changed: &[(rizzdb_core::Row, rizzdb_core::Row)],
        catalog_funcs: Option<&crate::expr::CatalogFuncs>,
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()>;

    /// Inserts `row` (every column, dropped ones `NULL`) into `t`.
    ///
    /// # Errors
    ///
    /// The write's error (a duplicate key, a violated column invariant).
    fn insert_row(&mut self, t: TableId, row: rizzdb_core::Row) -> Result<RowId>;

    /// Updates the columns `changed` of the rows `ids` of `t`: `compute` fills their new
    /// values (in `changed` order) from each stored row; how many it updated.
    ///
    /// # Errors
    ///
    /// `compute`'s error, or the write's.
    fn update_rows(
        &mut self,
        t: TableId,
        ids: &[RowId],
        changed: &[ColumnId],
        compute: &mut dyn FnMut(&rizzdb_core::Row, &mut [Value]) -> Result<()>,
    ) -> Result<usize>;

    /// Creates a bounded-memory `RowId` spill buffer (`ADR-0081`).
    fn id_spill_buffer(&self) -> rizzdb_txn::IdSpillBuffer;

    /// Creates a bounded-memory row spill buffer (`ADR-0081`).
    fn row_spill_buffer(&self) -> rizzdb_txn::RowSpillBuffer;
}

impl Writer for Txn<'_> {
    fn row_id_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<RowId>> {
        Txn::row_id_by_pk(self, t, key)
    }

    fn referenced(&self, t: TableId, cols: Option<&[ColumnId]>) -> bool {
        self.any_live_table(|d| {
            d.constraints.foreign_keys.iter().any(|fk| {
                fk.parent_table == t
                    && cols.is_none_or(|cols| fk.parent_columns.iter().any(|c| cols.contains(c)))
            })
        })
    }

    fn delete_rows(&mut self, t: TableId, ids: &[RowId]) -> Result<usize> {
        Txn::delete_batch(self, t, ids)
    }

    fn insert_row(&mut self, t: TableId, row: rizzdb_core::Row) -> Result<RowId> {
        Txn::insert(self, t, row)
    }

    fn check_foreign_keys(&mut self, def: &TableDef, row: &rizzdb_core::Row) -> Result<()> {
        crate::fk::check_row(self, def, row)
    }

    fn row_ids_of(
        &self,
        def: &TableDef,
        rows: &[Vec<Value>],
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<Vec<RowId>> {
        let mut wanted: rizzdb_core::FoldMap<&[Value], usize> =
            rizzdb_core::FoldMap::with_capacity_and_seed(rows.len(), rc.hash_seed());
        for r in rows {
            *wanted.entry(r.as_slice()).or_default() += 1;
        }
        let live: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        let mut ids = Vec::with_capacity(rows.len());
        self.scan_chunks(def.id, |chunk| {
            for (id, row) in chunk {
                rc.check_cancel()?;
                let vals: Vec<Value> = live.iter().map(|c| row.slot(def, *c).clone()).collect();
                if let Some(n) = wanted.get_mut(vals.as_slice())
                    && *n > 0
                {
                    *n -= 1;
                    ids.push(id);
                }
            }
            Ok(ids.len() < rows.len())
        })?;
        if ids.len() < rows.len() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "a row the statement read is no longer in the table".into(),
            });
        }
        Ok(ids)
    }

    fn parent_deleted(
        &mut self,
        def: &TableDef,
        deleted: &[rizzdb_core::Row],
        catalog_funcs: Option<&crate::expr::CatalogFuncs>,
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()> {
        crate::fk::parent_deleted(self, def, deleted, 0, catalog_funcs, rc)
    }

    fn parent_updated(
        &mut self,
        def: &TableDef,
        changed: &[(rizzdb_core::Row, rizzdb_core::Row)],
        catalog_funcs: Option<&crate::expr::CatalogFuncs>,
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()> {
        crate::fk::parent_updated(self, def, changed, 0, catalog_funcs, rc)
    }

    fn unique_indexes(&self, t: TableId) -> Vec<rizzdb_core::IndexDef> {
        self.active_unique_indexes_of(t)
    }

    fn row_id_by_unique_index(
        &self,
        t: TableId,
        ix: rizzdb_core::IndexId,
        row: &rizzdb_core::Row,
    ) -> Result<Option<RowId>> {
        Txn::row_id_by_unique_index(self, t, ix, row)
    }

    fn row(&self, t: TableId, id: RowId) -> Result<Option<rizzdb_core::Row>> {
        Txn::get(self, t, id)
    }

    fn update_row(&mut self, t: TableId, id: RowId, row: rizzdb_core::Row) -> Result<()> {
        Txn::update(self, t, id, row).map(|_| ())
    }

    fn update_rows(
        &mut self,
        t: TableId,
        ids: &[RowId],
        changed: &[ColumnId],
        compute: &mut dyn FnMut(&rizzdb_core::Row, &mut [Value]) -> Result<()>,
    ) -> Result<usize> {
        Txn::update_batch_with(self, t, ids, changed, compute)
    }

    fn id_spill_buffer(&self) -> rizzdb_txn::IdSpillBuffer {
        Txn::id_spill_buffer(self)
    }

    fn row_spill_buffer(&self) -> rizzdb_txn::RowSpillBuffer {
        Txn::row_spill_buffer(self)
    }
}
