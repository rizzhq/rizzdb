//! The engine's narrow view of storage (ADR-0079): definitions, estimates and the reads of one
//! physical scan's access paths. The transaction implements it; virtual tables will implement
//! the scan part.

use std::sync::Arc;

use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{
    Batch, CatalogVersion, ColumnId, Error, IndexDef, IndexId, KeyRange, Result, RowId, TableDef,
    TableId, Value, ValueRange,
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
        // decimal scales); the temporal types stay with the row read (ADR-0026).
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

    /// The rows of `t` whose single-column primary key is one of `keys`, in `keys` order,
    /// absent keys skipped.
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

    /// The rows of `t` whose primary key falls in `range` that `keep` keeps: in key order when
    /// it keeps all, else in `RowId` order.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn pk_range<'a>(
        &'a self,
        t: TableId,
        range: &KeyRange,
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>>;

    /// The rows of the table of ordered index `i` whose entries fall in `ranges` that `keep`
    /// keeps (counted per range), in `RowId` order.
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

    /// The rows of `t` that `cut` reads in the order of the primary key (`index: None`) or of
    /// ordered index `index`, in `range`, keeping those `predicate` holds for until `cut.n` are
    /// kept and the entries tied with the last on `cut.tie` are seen; in `RowId` order, `columns`
    /// of each. `predicate` sees `predicate_columns` of a row (the other slots `NULL`). With
    /// `cut.prefilter`, only the rows its bitmap scan selects are read; with `cut.exact`, those
    /// rows pass without `predicate`.
    ///
    /// # Errors
    ///
    /// The read's error.
    #[allow(clippy::too_many_arguments)]
    fn ordered_filter_limit(
        &self,
        t: TableId,
        index: Option<IndexId>,
        range: &KeyRange,
        cut: &Cut<'_>,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&rizzdb_core::Row) -> bool,
    ) -> Result<Batch>;

    /// Whether the primary key's and ordered indexes' ends of `t` can be read
    /// ([`Storage::pk_extreme`], [`Storage::index_extreme`]).
    fn reads_extremes(&self, t: TableId) -> bool;

    /// The smallest (`!max`) or largest (`max`) visible primary-key tuple of `t` in `range`,
    /// without reading rows; `None` when the range holds no row.
    ///
    /// # Errors
    ///
    /// The read's error.
    fn pk_extreme(&self, t: TableId, range: &KeyRange, max: bool) -> Result<Option<Vec<Value>>>;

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

    fn pk_range<'a>(
        &'a self,
        t: TableId,
        range: &KeyRange,
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>> {
        // Rows without columns (a count) have no order to keep: the cursor reads keys only.
        if matches!(keep, IndexKeep::All) && !columns.is_empty() {
            let def = Txn::table_def(self, t)?;
            let mut read = columns.to_vec();
            let mut key_at = Vec::with_capacity(def.primary_key.len());
            for k in &def.primary_key {
                key_at.push(match read.iter().position(|c| c == k) {
                    Some(p) => p,
                    None => {
                        read.push(*k);
                        read.len() - 1
                    }
                });
            }
            let rows = KeyOrder {
                txn: self,
                def,
                range: Some(range.clone()),
                ask: KEY_ORDER_FIRST_ROWS,
                columns,
                read,
                key_at,
                projected: true,
            };
            return Ok(Box::new(Profiled {
                inner: Box::new(rows),
                phase: Phase::Scan,
                fetched: true,
            }));
        }
        let read = profile::timed(Phase::Scan, || {
            Txn::scan_range_cursor(self, t, range, keep, columns)
        })?;
        Ok(Box::new(Profiled {
            inner: Box::new(read),
            phase: Phase::Scan,
            fetched: true,
        }))
    }

    fn index_ranges<'a>(
        &'a self,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &IndexKeep,
        columns: &'a [ColumnId],
    ) -> Result<Batches<'a>> {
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

    fn ordered_filter_limit(
        &self,
        t: TableId,
        index: Option<IndexId>,
        range: &KeyRange,
        cut: &Cut<'_>,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&rizzdb_core::Row) -> bool,
    ) -> Result<Batch> {
        let phase = if index.is_some() {
            Phase::OrderedRead
        } else {
            Phase::Scan
        };
        let batch = profile::timed(phase, || match index {
            Some(i) => Txn::index_range_filter_limit_columns(
                self,
                i,
                range,
                cut.reverse,
                cut.n,
                &cut.tie,
                cut.prefilter,
                cut.exact,
                predicate_columns,
                columns,
                predicate,
            ),
            None => Txn::scan_range_filter_limit_columns(
                self,
                t,
                range,
                cut.reverse,
                cut.n,
                &cut.tie,
                cut.prefilter,
                cut.exact,
                predicate_columns,
                columns,
                predicate,
            ),
        })?;
        profile::count(Counter::RowsFetched, batch.row_ids.len() as u64);
        profile::count(Counter::ScanRows, batch.row_ids.len() as u64);
        Ok(batch)
    }

    fn reads_extremes(&self, _t: TableId) -> bool {
        true
    }

    fn pk_extreme(&self, t: TableId, range: &KeyRange, max: bool) -> Result<Option<Vec<Value>>> {
        profile::timed(Phase::PointRead, || Txn::pk_extreme(self, t, range, max))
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

/// The rows of `t` among `ids` (ascending), fetched a batch at a time; `held` stays reserved
/// while the read lasts.
pub(crate) fn rows_by_ids<'a>(
    storage: &'a dyn Storage,
    t: TableId,
    columns: &'a [ColumnId],
    ids: Vec<RowId>,
    held: Option<Reservation<'a>>,
) -> Batches<'a> {
    let mut at = 0;
    Box::new(std::iter::from_fn(move || {
        let _held = &held;
        if at >= ids.len() {
            return None;
        }
        let end = ids.len().min(at + FETCH_ROWS);
        let chunk = &ids[at..end];
        at = end;
        Some(storage.rows_by_id(t, chunk, columns))
    }))
}

/// A primary-key range read in key order, the transaction's own writes merged: one chunk
/// per pull, the next resuming after the last key read.
struct KeyOrder<'a> {
    txn: &'a Txn<'a>,
    def: Arc<TableDef>,
    /// What is left to read; `None` once done.
    range: Option<KeyRange>,
    /// Rows asked of the next chunk, doubling up to the storage's chunk cap.
    ask: usize,
    columns: &'a [ColumnId],
    /// `columns`, then the key columns not among them.
    read: Vec<ColumnId>,
    /// The position in `read` of each key column.
    key_at: Vec<usize>,
    /// Whether chunks are still read as projected columns (the transaction has not written
    /// the table), not as whole rows with its writes merged.
    projected: bool,
}

impl Iterator for KeyOrder<'_> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Result<Batch>> {
        let range = self.range.take()?;
        if self.projected {
            match self
                .txn
                .key_range_columns(self.def.id, &range, &self.read, self.ask)
            {
                Err(e) => return Some(Err(e)),
                Ok(Some((mut batch, more))) => {
                    self.ask = next_ask(self.ask, &batch);
                    let n = batch.row_ids.len();
                    if more && n > 0 {
                        let key: Vec<Value> = self
                            .key_at
                            .iter()
                            .map(|p| batch.columns[*p].get(n - 1))
                            .collect();
                        match rizzdb_core::Key::encode(&self.def, &key) {
                            Ok(key) => {
                                self.range = Some(KeyRange {
                                    lower: std::ops::Bound::Excluded(key),
                                    upper: range.upper,
                                });
                            }
                            Err(e) => return Some(Err(e)),
                        }
                    } else if more {
                        // A chunk ended before its first row: read on from the same place.
                        self.range = Some(range);
                    }
                    batch.columns.truncate(self.columns.len());
                    return Some(Ok(batch));
                }
                Ok(None) => self.projected = false,
            }
        }
        let mut rows = Vec::new();
        let read = self
            .txn
            .scan_range_chunks(self.def.id, &range, Some(self.ask), |chunk| {
                rows = chunk;
                Ok(false)
            });
        if let Err(e) = read {
            return Some(Err(e));
        }
        let last = rows.last()?;
        let Some(key) = self.def.key_of(&last.1) else {
            return Some(Err(rizzdb_core::Error::InvalidQuery {
                message: "a row of a primary-key range has no key".to_owned(),
            }));
        };
        self.range = Some(KeyRange {
            lower: std::ops::Bound::Excluded(key),
            upper: range.upper,
        });
        let mut columns: Vec<rizzdb_core::Column> = self
            .columns
            .iter()
            .map(|c| {
                rizzdb_core::Column::with_capacity(
                    self.def.columns[c.index()].data_type,
                    rows.len(),
                )
            })
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, row) in &rows {
            row_ids.push(*id);
            for (col, c) in columns.iter_mut().zip(self.columns) {
                col.push(&row.values()[c.index()]);
            }
        }
        let batch = Batch { row_ids, columns };
        self.ask = next_ask(self.ask, &batch);
        Some(Ok(batch))
    }
}

/// About the bytes of one primary-key-order chunk: a range of wide rows streams in batches of
/// this size, not of [`KEY_ORDER_MAX_ROWS`] rows each (ADR-0067).
const KEY_ORDER_BATCH_BYTES: usize = 256 * 1024;

/// The most rows of one primary-key-order chunk.
const KEY_ORDER_MAX_ROWS: usize = 1024;

/// The rows of a primary-key-order read's first chunk, read before the rows' width is known:
/// few, so a range of wide rows holds a few rows, not a full chunk, before it is sized.
const KEY_ORDER_FIRST_ROWS: usize = 4;

/// The rows of the second chunk at most: the first chunk only measures the width.
const KEY_ORDER_SECOND_ROWS: usize = 256;

/// The rows to ask of the chunk after `batch`: twice `ask` ([`KEY_ORDER_SECOND_ROWS`] after
/// the first chunk), at most as many as fit in [`KEY_ORDER_BATCH_BYTES`] at `batch`'s row width
/// (at least 1).
fn next_ask(ask: usize, batch: &Batch) -> usize {
    let grown = if ask <= KEY_ORDER_FIRST_ROWS {
        KEY_ORDER_SECOND_ROWS
    } else {
        ask.saturating_mul(2)
    };
    let doubled = grown.min(KEY_ORDER_MAX_ROWS);
    if batch.row_ids.is_empty() {
        return doubled;
    }
    let width = rizzdb_core::query_memory::batch_bytes(batch) / batch.row_ids.len();
    doubled.min(KEY_ORDER_BATCH_BYTES / width.max(1)).max(1)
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

    /// The unique indexes of `t` ready for use: each one's id and columns.
    fn unique_indexes(&self, t: TableId) -> Vec<(rizzdb_core::IndexId, Vec<ColumnId>)>;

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
        let mut wanted: std::collections::HashMap<&[Value], usize> =
            std::collections::HashMap::with_capacity(rows.len());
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
                message: "a row the statement read is no longer in the table".into(),
            });
        }
        Ok(ids)
    }

    fn parent_deleted(
        &mut self,
        def: &TableDef,
        deleted: &[rizzdb_core::Row],
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()> {
        crate::fk::parent_deleted(self, def, deleted, 0, rc)
    }

    fn parent_updated(
        &mut self,
        def: &TableDef,
        changed: &[(rizzdb_core::Row, rizzdb_core::Row)],
        rc: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()> {
        crate::fk::parent_updated(self, def, changed, 0, rc)
    }

    fn unique_indexes(&self, t: TableId) -> Vec<(rizzdb_core::IndexId, Vec<ColumnId>)> {
        self.active_unique_indexes_of(t)
            .into_iter()
            .map(|ix| (ix.id, ix.columns().to_vec()))
            .collect()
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
