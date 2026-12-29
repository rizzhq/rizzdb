//! Ordered secondary indexes on the write path (ADR-0029 decisions 4–5): a
//! transaction's index bookkeeping, the uniqueness probe's inputs, and the deltas and tuples a
//! commit carries.
//!
//! - **Old entries** are recorded once per row, at its first touch, from the committed version
//!   `overlaid_with_prev` read (review round 2, finding 1): later writes of the row see the
//!   transaction's own image, which is never an old entry.
//! - **Own tuples** map each unique-index tuple the write set holds to its row, so the
//!   own-row uniqueness check is a hash lookup (review round 1, finding 10).
//! - **Probes** record, per written row and unique index, whether the uniqueness probe ran
//!   with the index complete (ADR-0030 decision 4).

use rizzdb_core::FxMap;

use rizzdb_core::{CatalogVersion, IndexId, Key, Row, RowId, TableDef, TableId, Value};

use crate::catalog::Catalog;
use rizzdb_index::ordered::{IndexKeep, OrderedIx};

mod probe;

/// Entries of an ordered index: each entry's tuple and row.
pub type IndexEntries = Vec<(Vec<Value>, RowId)>;

// thread-local: diagnostic counters of index entries asked for; they never change a result.
thread_local! {
    static THREAD_ORDERED_ENTRIES_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Whether reads on this thread leave the entries-asked counters alone.
    static ENTRIES_UNRECORDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with its ordered-index reads left out of the entries-asked counters (a read that is
/// not the measured statement's, such as the old-versus-new differential's).
pub fn ordered_entries_unrecorded<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENTRIES_UNRECORDED.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(ENTRIES_UNRECORDED.with(|c| c.replace(true)));
    f()
}

/// Monotonic count of ordered-index entries asked by reads on the current thread, for per-query
/// diffing without cross-thread leakage.
pub fn thread_ordered_entries_asked() -> usize {
    THREAD_ORDERED_ENTRIES_ASKED.with(std::cell::Cell::get)
}

/// The most bytes of entries an [`Txn::index_entries_within_range`] walk keeps before it gives
/// up for the caller's fallback plan (its tie group past the cut can be a whole range).
const MAX_WALK_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// About the bytes one chunk of `n` `RowId`s adds to a read buffer.
fn chunk_ids_bytes(n: usize) -> usize {
    n.saturating_mul(std::mem::size_of::<RowId>())
}

fn record_ordered_entries_asked(stats: &crate::index::IndexStats, max: usize) {
    if ENTRIES_UNRECORDED.with(std::cell::Cell::get) {
        return;
    }
    stats
        .ordered_entries_asked
        .fetch_add(max, std::sync::atomic::Ordering::Relaxed);
    THREAD_ORDERED_ENTRIES_ASKED.with(|c| c.set(c.get().wrapping_add(max)));
}

/// The table's ordered indexes at `version` that are not dropped there (id order), with their
/// columns as `def` (the table at `version`) encodes them.
pub(crate) fn ordered_of_table(
    catalog: &Catalog,
    version: CatalogVersion,
    def: &TableDef,
) -> Vec<OrderedIx> {
    catalog
        .ordered_indexes_of(version, def.id)
        .into_iter()
        .map(|i| OrderedIx::new(i, def))
        .collect()
}

/// Secondary ordered indexes of `def` at `version` (excluding `def.primary_key_index`).
///
/// Primary-key uniqueness, spillable own-write tracking, and immutable PK deltas are handled
/// directly from `WriteOp` + `Txn::own_keys` so PK-only tables avoid `TxnIndexes` overhead and
/// stay bounded under `ADR-0081`.
pub(crate) fn secondary_ordered_of_table(
    catalog: &Catalog,
    version: CatalogVersion,
    def: &TableDef,
) -> Vec<OrderedIx> {
    catalog
        .ordered_indexes_of(version, def.id)
        .into_iter()
        .filter(|i| def.primary_key_index != Some(i.id))
        .map(|i| OrderedIx::new(i, def))
        .collect()
}

impl crate::Txn<'_> {
    /// Whether ordered index `i` has been dropped at this snapshot (or concurrently for a
    /// secondary ordered index). A table's primary-key index stays attached to the old table
    /// authority for the lifetime of any snapshot that sees the table (`ADR-0090`).
    pub(crate) fn is_ordered_index_dropped(&self, i: IndexId) -> bool {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        if cat.index_dropped(version, i) {
            return true;
        }
        if self.is_staged_index(i) {
            return false;
        }
        if let Ok(idef) = cat.index_def(version, i)
            && cat
                .table_def(version, idef.table)
                .ok()
                .and_then(|t| t.primary_key_index)
                == Some(i)
        {
            return false;
        }
        let latest = self.engine.catalog_snapshot();
        latest
            .catalog
            .index_dropped(latest.catalog.latest_catalog_version(), i)
    }

    /// Whether ordered index `i` is readable at this snapshot (ready at it and not dropped
    /// since; the planner's choice, which `NotCovered` would otherwise undo).
    pub fn index_readable(&self, i: IndexId) -> bool {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        if cat.index_ready(version, i).is_none() {
            return false;
        }
        !self.is_ordered_index_dropped(i)
    }

    /// The rows of ordered index `i` in `range` that `keep` selects, in index
    /// order, at the snapshot with the write set overlaid (as [`crate::Txn::index_range`]).
    /// Only the kept entries' rows are read; their number is the read's rows fetched.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    pub fn index_range_keep(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        keep: &IndexKeep,
    ) -> rizzdb_core::Result<Vec<(RowId, Row)>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let read = self.index_keep_read(i, range, keep)?;
            self.index_rows(i, table, read)
        })
    }

    /// [`crate::Txn::index_range_keep`] as a batch of `columns` (table columns, in
    /// this order), in `RowId` order: the committed rows by one projected `multi_get`
    /// (`Projection::Columns`, the storage decodes only `columns`; none for `COUNT(*)`), the
    /// write set's images merged in. Reading only the projected columns avoids materializing
    /// wide unused columns on large ordered-index scans.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    pub fn index_range_keep_columns(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        keep: &IndexKeep,
        columns: &[rizzdb_core::ColumnId],
    ) -> rizzdb_core::Result<rizzdb_core::Batch> {
        if columns.is_empty() && matches!(keep, IndexKeep::All) {
            let table = self.ordered_index_table(i)?;
            return self.guarded(Some(table), || {
                Ok(rizzdb_core::Batch {
                    row_ids: self.index_read_row_ids(i, range)?,
                    columns: Vec::new(),
                })
            });
        }
        self.index_ranges_cursor(i, std::slice::from_ref(range), keep, false, columns)?
            .collect_batch()
    }

    /// The rows of the entries of ordered index `i` in `ranges` that `keep` keeps, as a
    /// [`crate::RowCursor`]: the entries are read now (range by range, each overlaid with the
    /// write set), their rows a bounded batch at a time, in `RowId` order. With
    /// `shared_limit`, a `First`/`Last` keep counts across the ranges: each range keeps what
    /// the earlier ones left of `n`, and none is read once `n` entries are kept.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`]; `MemoryBudgetExceeded`, `Cancelled`.
    pub fn index_ranges_cursor<'t>(
        &'t self,
        i: IndexId,
        ranges: &[rizzdb_core::KeyRange],
        keep: &IndexKeep,
        shared_limit: bool,
        columns: &[rizzdb_core::ColumnId],
    ) -> rizzdb_core::Result<crate::RowCursor<'t>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let def = self.def_of(table)?.clone();
            crate::chunked::column_positions(&def, columns, &[])?;
            let limit = match keep {
                IndexKeep::First { n, .. } | IndexKeep::Last { n, .. } => Some(*n),
                IndexKeep::All => None,
            };
            let mut read = Vec::new();
            let mut budget = rizzdb_core::ReadBudget::new(self.statement());
            for range in ranges {
                self.check_cancel()?;
                if range.is_empty() {
                    continue;
                }
                let range_keep = match (keep, limit) {
                    (IndexKeep::First { tie, .. }, Some(n)) if shared_limit => {
                        if read.len() >= n {
                            break;
                        }
                        IndexKeep::First {
                            n: n - read.len(),
                            tie: tie.clone(),
                        }
                    }
                    (IndexKeep::Last { tie, .. }, Some(n)) if shared_limit => {
                        if read.len() >= n {
                            break;
                        }
                        IndexKeep::Last {
                            n: n - read.len(),
                            tie: tie.clone(),
                        }
                    }
                    _ => keep.clone(),
                };
                let part = self.index_keep_read(i, range, &range_keep)?;
                #[cfg(debug_assertions)]
                self.debug_recheck_index_entries(i, table, &part)?;
                budget.grow(crate::chunked::key_entries_bytes(&part))?;
                read.extend(part);
            }
            // The keys are dropped; the cursor holds the entries' bytes instead.
            let (ids, own) = crate::row_cursor::split_entries(read);
            drop(budget);
            crate::RowCursor::open(self, table, def, columns, ids, own)
        })
    }

    /// Whether ordered index `i` is its table's primary-key ordered unique index (`ADR-0090`).
    #[inline]
    pub fn is_primary_key_index(&self, i: IndexId) -> bool {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        cat.index_def(version, i)
            .ok()
            .and_then(|idef| cat.table_def(version, idef.table).ok())
            .and_then(|t| t.primary_key_index)
            == Some(i)
    }

    /// Reads one chunk of at most `max` rows of ordered index `i` in `range`, in index order,
    /// projected to `columns` with the transaction's write set overlaid. Returns the batch and
    /// `Some(last_key)` when more entries may remain in `range` (resume with
    /// `KeyRange { lower: Bound::Excluded(last_key), upper: range.upper }`).
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`]; `Cancelled`, `MemoryBudgetExceeded`.
    pub fn index_range_chunk_columns(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        columns: &[rizzdb_core::ColumnId],
        max: usize,
    ) -> rizzdb_core::Result<(rizzdb_core::Batch, Option<Key>)> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let version = self.effective_catalog_version();
            let store = self.catalog_view();
            let cat = &store.catalog;
            let _ = cat.index_def(version, i)?;
            let dropped = self.is_ordered_index_dropped(i);
            let not_covered = || rizzdb_core::Error::NotCovered {
                table,
                requested: self.snapshot.read_ts,
                coverage: None,
            };
            if cat.index_ready(version, i).is_none() || dropped {
                return Err(not_covered());
            }
            let def = cat.table_def(version, table)?;
            crate::chunked::column_positions(def, columns, &[])?;
            let empty_batch = || rizzdb_core::Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            if range.is_empty() {
                return Ok((empty_batch(), None));
            }
            let max = max.max(1);
            let authority = &*store.table(table).reader;
            if !self.has_writes_for_table(table) {
                self.check_cancel()?;
                let stmt = self.statement();
                let mut cursor = match authority.index_range(
                    self.snapshot.read_ts,
                    i,
                    range,
                    crate::table::Projection::Columns { def, columns },
                    Some(&stmt),
                ) {
                    Err(rizzdb_core::Error::UnknownIndex { .. }) => return Err(not_covered()),
                    r => r?,
                };
                let chunk = match cursor.next_chunk(max) {
                    Err(rizzdb_core::Error::UnknownIndex { .. }) => return Err(not_covered()),
                    r => r?,
                };
                self.pin.check_live()?;
                let batch = match chunk.fetched {
                    crate::table::Fetched::Columns(b) => b,
                    crate::table::Fetched::Rows(_) => {
                        return Err(rizzdb_core::Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: "a column projection read rows".to_owned(),
                        });
                    }
                };
                record_ordered_entries_asked(&self.engine.reps.index_stats, max);
                rizzdb_core::profile::count(
                    rizzdb_core::profile::Counter::OrderedEntries,
                    batch.row_ids.len() as u64,
                );
                return Ok((batch, chunk.examined_key));
            }
            let (_, entries) = self.index_read(i, range, Some(max))?;
            if entries.is_empty() {
                return Ok((empty_batch(), None));
            }
            let resume = (entries.len() >= max).then(|| entries[entries.len() - 1].0.clone());
            let mut own: Vec<(RowId, &Row)> = entries
                .iter()
                .filter_map(|(_, id, row)| row.as_ref().map(|r| (*id, r)))
                .collect();
            own.sort_unstable_by_key(|(id, _)| *id);
            let mut committed_ids: Vec<RowId> = entries
                .iter()
                .filter(|(_, _, own)| own.is_none())
                .map(|(_, id, _)| *id)
                .collect();
            committed_ids.sort_unstable();
            let mut merge_budget = rizzdb_core::ReadBudget::new(self.statement());
            let committed = self.fetch_from_store_budgeted(
                authority,
                def,
                &committed_ids,
                columns,
                &mut merge_budget,
            )?;
            let merged = crate::index::merge_batch(
                committed,
                &own,
                def,
                columns,
                self.engine.blob_reader.as_ref(),
                &mut merge_budget,
            )?;
            let in_index_order = merged.row_ids.len() == entries.len()
                && merged
                    .row_ids
                    .iter()
                    .zip(&entries)
                    .all(|(m, (_, id, _))| m == id);
            let batch =
                if in_index_order {
                    merged
                } else {
                    merge_budget.grow(entries.len().saturating_mul(
                        std::mem::size_of::<usize>() + std::mem::size_of::<RowId>(),
                    ))?;
                    let mut positions = Vec::with_capacity(entries.len());
                    let mut row_ids = Vec::with_capacity(entries.len());
                    for (step, (_, id, _)) in entries.iter().enumerate() {
                        if (step & 0xff) == 0 {
                            self.check_cancel()?;
                        }
                        let pos = match merged.row_ids.binary_search(id) {
                            Ok(pos) => pos,
                            Err(_) => {
                                self.missing_index_row(*id)?;
                                unreachable!("missing_index_row always returns Err");
                            }
                        };
                        positions.push(pos);
                        row_ids.push(*id);
                    }
                    let out_cols: Vec<rizzdb_core::Column> = merged
                        .columns
                        .iter()
                        .map(|col| col.gather(&positions))
                        .collect();
                    rizzdb_core::Batch {
                        row_ids,
                        columns: out_cols,
                    }
                };
            Ok((batch, resume))
        })
    }

    /// Counts visible entries of ordered index `i` in `range` at the transaction's snapshot with
    /// its write set overlaid, without reading rows or materializing entry vectors.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    pub fn index_range_count(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
    ) -> rizzdb_core::Result<u64> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let version = self.effective_catalog_version();
            let cat = &self.catalog_view().catalog;
            let def = cat.index_def(version, i)?;
            let dropped = self.is_ordered_index_dropped(i);
            let not_covered = || rizzdb_core::Error::NotCovered {
                table,
                requested: self.snapshot.read_ts,
                coverage: None,
            };
            if cat.index_ready(version, i).is_none() || dropped {
                return Err(not_covered());
            }
            if range.is_empty() {
                return Ok(0);
            }
            let table_def = self.def_of(table)?;
            let mut shadowed: Option<rizzdb_core::FxSet<RowId>> = None;
            let mut own_in_range = 0u64;
            let mut budget = rizzdb_core::ReadBudget::new(self.statement());
            if self.has_writes_for_table(table) {
                let ix = OrderedIx::new(def, table_def);
                let mut set = rizzdb_core::FxSet::new();
                self.for_each_table_write(table, |id, op| {
                    if !matches!(op, crate::txn::WriteOp::Cancelled) && set.insert(id) {
                        budget.grow(std::mem::size_of::<RowId>() * 2)?;
                    }
                    match op {
                        crate::txn::WriteOp::Insert(row)
                        | crate::txn::WriteOp::Update(row, _)
                        | crate::txn::WriteOp::Patch(row, ..) => {
                            let resolved = self.resolve_row_slots(row, ix.columns())?;
                            let key = ix.entry(table_def, resolved.as_ref(), id);
                            if range.contains(&key) {
                                own_in_range += 1;
                            }
                        }
                        crate::txn::WriteOp::Delete(..) | crate::txn::WriteOp::Cancelled => {}
                    }
                    Ok(())
                })?;
                shadowed = Some(set);
            }
            let reader = self.reader_of(table);
            let committed = match reader.index_entries_count(
                self.snapshot.read_ts,
                i,
                range,
                shadowed.as_ref(),
                self.statement().get(),
            ) {
                Err(rizzdb_core::Error::UnknownIndex { .. }) => return Err(not_covered()),
                r => r?,
            };
            let total = committed + own_in_range;
            rizzdb_core::profile::count(rizzdb_core::profile::Counter::OrderedEntries, total);
            Ok(total)
        })
    }

    /// The first (`!reverse`) or last (`reverse`) visible entry tuple of ordered index `i` in
    /// `range`, decoded directly from the index without reading the row store.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range_keep`], plus `StorageCorrupted` if the entry cannot be
    /// decoded.
    pub fn index_extreme(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        reverse: bool,
    ) -> rizzdb_core::Result<Option<Vec<Value>>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let (ix, entries) = if reverse {
                self.index_read_rev(i, range, Some(1))?
            } else {
                self.index_read(i, range, Some(1))?
            };
            #[cfg(debug_assertions)]
            if !entries.is_empty() {
                self.debug_recheck_index_entries(i, table, &entries)?;
            }
            let Some((key, _, _)) = entries.into_iter().next() else {
                return Ok(None);
            };
            ix.decode_checked(i, &key).map(|(tuple, _)| Some(tuple))
        })
    }

    /// The first (`!reverse`) or last (`reverse`) visible entry tuple of ordered index `i` in
    /// `range` whose row sequence is in `allowed`, without reading rows.
    ///
    /// Returns `Ok(Some(Some(tuple)))` on match, `Ok(Some(None))` when `range` holds no entry in
    /// `allowed`, and `Ok(None)` if `max_walk` entries were inspected without finding a match so
    /// the caller can fall back to scanning `allowed`.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_extreme`].
    pub fn index_extreme_within(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        reverse: bool,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_walk: usize,
    ) -> rizzdb_core::Result<Option<Option<Vec<Value>>>> {
        if range.is_empty() || allowed.is_empty() {
            return Ok(Some(None));
        }
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let mut cur_range = range.clone();
            let mut chunk = 64usize;
            let mut walked = 0usize;
            loop {
                self.check_cancel()?;
                let (ix, entries) = if reverse {
                    self.index_read_rev(i, &cur_range, Some(chunk))?
                } else {
                    self.index_read(i, &cur_range, Some(chunk))?
                };
                let fetched = entries.len();
                if fetched == 0 {
                    return Ok(Some(None));
                }
                for (key, id, _) in &entries {
                    walked += 1;
                    if allowed.contains(id.sequence) {
                        let (tuple, _) = ix.decode_checked(i, key)?;
                        return Ok(Some(Some(tuple)));
                    }
                    if walked >= max_walk {
                        return Ok(None);
                    }
                }
                if fetched < chunk {
                    return Ok(Some(None));
                }
                let last_key = entries[fetched - 1].0.clone();
                if reverse {
                    cur_range.upper = std::ops::Bound::Excluded(last_key);
                } else {
                    cur_range.lower = std::ops::Bound::Excluded(last_key);
                }
                chunk = chunk.saturating_mul(2).min(8192);
            }
        })
    }

    /// About how many entries of ordered index `i` lie in `range` (committed runs' metadata,
    /// no I/O; the write set and memtables not counted), for the planner's cost model; `None`
    /// when the index is not readable or its storage cannot tell.
    pub fn ordered_range_estimate(&self, i: IndexId, range: &rizzdb_core::KeyRange) -> Option<u64> {
        if !self.index_readable(i) {
            return None;
        }
        let table = self.ordered_index_table(i).ok()?;
        self.reader_of(table)
            .estimate(crate::table::EstimateRequest::IndexEntries { index: i, range })
    }

    /// About how many committed rows table `t` holds (its row tree's run metadata), for the
    /// planner's cost model; `None` when its storage cannot tell.
    pub fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        self.reader_of(t)
            .estimate(crate::table::EstimateRequest::RunRows)
    }

    /// [`Self::table_rows_estimate`] with the rows not yet flushed: the memtables' row versions
    /// (an over-estimate of their rows), so a table not yet flushed is not taken for empty.
    pub fn table_rows_estimate_with_memtables(&self, t: TableId) -> Option<u64> {
        let reader = self.reader_of(t);
        reader
            .estimate(crate::table::EstimateRequest::RunRows)
            .map(|n| {
                n.saturating_add(
                    reader
                        .estimate(crate::table::EstimateRequest::MemtableRows)
                        .unwrap_or(0),
                )
            })
    }

    /// The entries of ordered index `i` in `range` that `keep` selects, in index order, with
    /// the write set overlaid (own rows carry their image).
    fn index_keep_read(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        keep: &IndexKeep,
    ) -> rizzdb_core::Result<Vec<(Key, RowId, Option<Row>)>> {
        {
            let ties = |ix: &OrderedIx, key: &Key, tie: &std::ops::Range<usize>| {
                decode_ordered_tie_prefix(i, ix, key, tie)
            };
            let read = match keep {
                IndexKeep::All => self.index_read(i, range, None)?.1,
                IndexKeep::First { n: 0, .. } | IndexKeep::Last { n: 0, .. } => Vec::new(),
                IndexKeep::Last { n, tie } => {
                    // Read `n + 1` entries backwards from the upper bound, doubling
                    // while the entry past the cut ties (mirror of `IndexKeep::First`).
                    let mut limit = n.saturating_add(1);
                    loop {
                        self.check_cancel()?;
                        let (ix, mut read) = self.index_read_rev(i, range, Some(limit))?;
                        if read.len() <= *n {
                            read.reverse();
                            break read;
                        }
                        let at = ties(&ix, &read[*n - 1].0, tie)?;
                        let mut to = *n;
                        while to < read.len() && ties(&ix, &read[to].0, tie)? == at {
                            to += 1;
                        }
                        if to < read.len() || read.len() < limit {
                            read.truncate(to);
                            read.reverse();
                            break read;
                        }
                        limit = limit.saturating_mul(2);
                    }
                }
                IndexKeep::First { n, tie } => {
                    // Read `n + 1` entries, doubling while the entry after the cut ties.
                    let mut limit = n.saturating_add(1);
                    loop {
                        self.check_cancel()?;
                        let (ix, mut read) = self.index_read(i, range, Some(limit))?;
                        if read.len() <= *n {
                            break read;
                        }
                        let at = ties(&ix, &read[*n - 1].0, tie)?;
                        let mut to = *n;
                        while to < read.len() && ties(&ix, &read[to].0, tie)? == at {
                            to += 1;
                        }
                        if to < read.len() || read.len() < limit {
                            read.truncate(to);
                            break read;
                        }
                        limit = limit.saturating_mul(2);
                    }
                }
            };
            Ok(read)
        }
    }

    /// Chunked early-stopping ordered-index scan with a row predicate and `ORDER BY … LIMIT`
    /// pushdown.
    ///
    /// Reads index entries in ascending (`!desc`) or descending (`desc`) order in bounded chunks
    /// (keeping peak memory O(chunk)), fetches each chunk's rows via `multi_get`, keeps rows
    /// matching `predicate`, and stops as soon as `limit` matching rows have been collected and
    /// any trailing entries sharing the `tie` prefix at the cut have been inspected.
    /// `predicate_columns`: every column `predicate` reads, or none (the predicate then sees
    /// whole rows only). With them, a row that fails is rejected from those columns alone
    /// (the other slots of the row it is shown are NULL).
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    #[allow(clippy::too_many_arguments)]
    pub fn index_range_filter_limit(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&crate::BitmapScan>,
        predicate_columns: &[rizzdb_core::ColumnId],
        predicate: impl FnMut(&Row) -> bool,
    ) -> rizzdb_core::Result<Vec<(RowId, Row)>> {
        let table = self.ordered_index_table(i)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.guarded(Some(table), || {
            let def = self.def_of(table)?.clone();
            let ix_def = self
                .catalog_view()
                .catalog
                .index_def(self.effective_catalog_version(), i)?;
            let ix = OrderedIx::new(ix_def, &def);
            let authority = self.reader_of(table);
            self.range_filter_limit_rows(
                table,
                &def,
                &*authority,
                range,
                desc,
                limit,
                false,
                Some((i, &ix)),
                prefilter,
                predicate_columns,
                predicate,
                |cur_range, chunk_size| {
                    let (_, entries) = if desc {
                        self.index_read_rev(i, cur_range, Some(chunk_size))?
                    } else {
                        self.index_read(i, cur_range, Some(chunk_size))?
                    };
                    Ok(entries)
                },
                |key| decode_ordered_tie_prefix(i, &ix, key, tie),
            )
        })
    }

    /// Shared chunked range-scan + filter + limit + tie-group collector for both primary-key
    /// scans (`txn/read.rs`) and secondary ordered-index scans (`ordered.rs`).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn range_filter_limit_rows(
        &self,
        table: TableId,
        def: &TableDef,
        authority: &dyn crate::table::TableReader,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        full_unique_key: bool,
        ordered_index_for_verify: Option<(IndexId, &OrderedIx)>,
        prefilter: Option<&crate::BitmapScan>,
        predicate_columns: &[rizzdb_core::ColumnId],
        mut predicate: impl FnMut(&Row) -> bool,
        mut read_chunk: impl FnMut(
            &rizzdb_core::KeyRange,
            usize,
        ) -> rizzdb_core::Result<Vec<(Key, RowId, Option<Row>)>>,
        ties: impl Fn(&Key) -> rizzdb_core::Result<Vec<Value>>,
    ) -> rizzdb_core::Result<Vec<(RowId, Row)>> {
        let allowed = prefilter
            .map(|s| self.bitmap_prefilter(s))
            .transpose()?
            .flatten();
        if let Some((ref c, _)) = allowed
            && c.is_empty()
            && !self.has_writes_for_table(table)
        {
            return Ok(Vec::new());
        }
        let conform = crate::txn::Conformer::of(def);
        let batch_size = self.engine.work_batch().max(1);
        let mut cur_range = range.clone();
        let max_chunk = if allowed.is_some() { 8192 } else { 2048 };
        let mut chunk_size = if allowed.is_some() {
            limit.saturating_mul(16).clamp(256, 2048)
        } else {
            limit.saturating_mul(4).clamp(64, 1024)
        };
        let mut out: Vec<(RowId, Row)> = Vec::with_capacity(limit.min(1024));
        let mut out_budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut cutoff_tie: Option<Vec<Value>> = None;
        loop {
            self.check_cancel()?;
            let mut entries = read_chunk(&cur_range, chunk_size)?;
            let fetched_count = entries.len();
            if fetched_count == 0 {
                break;
            }
            let last_key = entries[fetched_count - 1].0.clone();
            let mut done_after_chunk = false;
            if let Some(ref at) = cutoff_tie
                && let Some(pos) = find_tie_break(&entries, at, &ties)?
            {
                entries.truncate(pos);
                done_after_chunk = true;
            }
            if let Some((ref c, _)) = allowed {
                entries.retain(|(_, id, own)| own.is_some() || c.contains(id.sequence));
            }
            // With the predicate's columns named, a chunk's committed rows are read in two
            // steps: those columns, then the whole rows of the entries that pass, and of
            // those only up to the limit and its ties.
            if !predicate_columns.is_empty() && !entries.is_empty() {
                let mut ids: Vec<RowId> = entries
                    .iter()
                    .filter(|(_, _, own)| own.is_none())
                    .map(|(_, id, _)| *id)
                    .collect();
                ids.sort_unstable();
                let mut pass: rizzdb_core::FxSet<RowId> =
                    rizzdb_core::FxSet::with_capacity(ids.len());
                if !ids.is_empty() {
                    let batch = self.fetch_from_store(authority, def, &ids, predicate_columns)?;
                    let mut values = vec![Value::Null; def.columns.len()];
                    for r in 0..batch.row_ids.len() {
                        for (column, c) in batch.columns.iter().zip(predicate_columns) {
                            values[c.index()] = column.get(r);
                        }
                        if predicate(&Row::new(values.clone())) {
                            pass.insert(batch.row_ids[r]);
                        }
                    }
                }
                let mut kept = Vec::with_capacity(entries.len());
                for (k, id, own) in entries {
                    let matched = match &own {
                        Some(row) => {
                            let resolved = self.resolve_row_slots(row, predicate_columns)?;
                            predicate(resolved.as_ref())
                        }
                        None => pass.contains(&id),
                    };
                    if matched {
                        kept.push((k, id, own));
                    }
                }
                entries = kept;
                let need = limit.saturating_sub(out.len());
                if cutoff_tie.is_none() && need > 0 && entries.len() > need {
                    if full_unique_key {
                        entries.truncate(need);
                        done_after_chunk = true;
                    } else {
                        let at = ties(&entries[need - 1].0)?;
                        if let Some(end) = find_tie_break(&entries[need..], &at, &ties)? {
                            entries.truncate(need + end);
                            done_after_chunk = true;
                        }
                    }
                }
            }
            if !entries.is_empty() {
                if ordered_index_for_verify.is_some() {
                    #[cfg(feature = "testing")]
                    self.engine.run_index_read_probe();
                }
                let mut chunk_budget = rizzdb_core::ReadBudget::new(self.statement());
                let mut ids: Vec<RowId> = entries
                    .iter()
                    .filter(|(_, _, own)| own.is_none())
                    .map(|(_, id, _)| *id)
                    .collect();
                chunk_budget.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                ids.sort_unstable();
                let mut fetched: FxMap<RowId, Row> = FxMap::new();
                let stmt = self.statement();
                for chunk_ids in ids.chunks(batch_size) {
                    self.check_cancel()?;
                    for (id, _, row) in authority
                        .multi_get(
                            self.snapshot.read_ts,
                            chunk_ids,
                            crate::table::Projection::Rows,
                            crate::table::ReadCache::Fill,
                            Some(&stmt),
                        )?
                        .into_rows()
                    {
                        let conformed = conform.row(row);
                        chunk_budget.grow(
                            rizzdb_core::query_memory::row_entry_bytes(&conformed)
                                .saturating_add(32),
                        )?;
                        fetched.insert(id, conformed);
                    }
                }
                if cfg!(debug_assertions)
                    && let Some((ix_id, ix)) = ordered_index_for_verify
                {
                    for (key, id, _) in entries.iter().filter(|(_, _, own)| own.is_none()) {
                        if let Some(row) = fetched.get(id) {
                            let resolved = self.resolve_row_slots(row, ix.columns())?;
                            if ix.entry(def, resolved.as_ref(), *id) != *key {
                                self.pin.check_live()?;
                                panic!(
                                    "engine bug: an entry of ordered index {ix_id:?} names row \
                                     {id:?}, whose row at {} has another entry",
                                    self.snapshot.read_ts
                                );
                            }
                        }
                    }
                }
                for (key, id, own) in entries {
                    self.check_cancel()?;
                    if let Some(ref at) = cutoff_tie
                        && ties(&key)? != *at
                    {
                        return Ok(out);
                    }
                    let row = match own {
                        Some(row) => self.resolve_row_budgeted(row, &mut chunk_budget)?,
                        None => match fetched.remove(&id) {
                            Some(row) => self.resolve_row_budgeted(row, &mut chunk_budget)?,
                            None => self.missing_index_row(id)?,
                        },
                    };
                    if predicate(&row) {
                        out_budget.grow(rizzdb_core::query_memory::row_entry_bytes(&row))?;
                        out.push((id, row));
                        if cutoff_tie.is_none() && out.len() == limit {
                            if full_unique_key {
                                return Ok(out);
                            }
                            cutoff_tie = Some(ties(&key)?);
                        }
                    }
                }
            }
            if done_after_chunk || fetched_count < chunk_size {
                break;
            }
            if desc {
                cur_range.upper = std::ops::Bound::Excluded(last_key);
            } else {
                cur_range.lower = std::ops::Bound::Excluded(last_key);
            }
            chunk_size = chunk_size.saturating_mul(2).min(max_chunk);
        }
        Ok(out)
    }

    /// Filters a chunk of `(Key, RowId, own_row)` entries against `predicate` in bounded
    /// sub-batches, skipping row-store fetches for clean committed rows when `dirty_if_exact` is
    /// `Some(dirty)` (bitmap prefilter covers the entire residual predicate; `ADR-0008`).
    /// Appends passing entries (up to `limit` plus any ties on `ties(key)`) into `accepted`,
    /// charging each accepted entry to `budget`, updates `cutoff_tie`, and returns `true` once the
    /// scan can stop early.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn filter_limit_accept_chunk(
        &self,
        authority: &dyn crate::table::TableReader,
        def: &TableDef,
        entries: Vec<(Key, RowId, Option<Row>)>,
        dirty_if_exact: Option<&rizzdb_index::pbitmap::Candidates>,
        predicate_columns: &[rizzdb_core::ColumnId],
        predicate: &mut impl FnMut(&Row) -> bool,
        limit: usize,
        full_unique_key: bool,
        ties: impl Fn(&Key) -> rizzdb_core::Result<Vec<Value>>,
        cutoff_tie: &mut Option<Vec<Value>>,
        accepted: &mut Vec<(Key, RowId, Option<Row>)>,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> rizzdb_core::Result<bool> {
        if entries.is_empty() {
            return Ok(false);
        }
        let charge_entry = |entry: &(Key, RowId, Option<Row>),
                            budget: &mut rizzdb_core::ReadBudget|
         -> rizzdb_core::Result<()> {
            budget.grow(crate::chunked::key_entries_bytes(std::slice::from_ref(
                entry,
            )))
        };
        let mut iter = entries.into_iter().peekable();
        let mut sub_size = limit
            .saturating_sub(accepted.len())
            .saturating_mul(2)
            .clamp(32, 256);
        let mut sub: Vec<(Key, RowId, Option<Row>)> = Vec::new();
        while iter.peek().is_some() {
            self.check_cancel()?;
            if let Some(dirty) = dirty_if_exact
                && dirty.is_empty()
            {
                for (step, (key, id, own)) in iter.enumerate() {
                    if (step & 0x3ff) == 0 {
                        self.check_cancel()?;
                    }
                    if let Some(ref at) = *cutoff_tie
                        && ties(&key)? != *at
                    {
                        return Ok(true);
                    }
                    let ok = match &own {
                        Some(row) => {
                            let resolved = self.resolve_row_slots(row, predicate_columns)?;
                            predicate(resolved.as_ref())
                        }
                        None => true,
                    };
                    if ok {
                        let reach_limit = cutoff_tie.is_none() && accepted.len() + 1 == limit;
                        if reach_limit && !full_unique_key {
                            *cutoff_tie = Some(ties(&key)?);
                        }
                        let entry = (key, id, own);
                        charge_entry(&entry, budget)?;
                        accepted.push(entry);
                        if reach_limit && full_unique_key {
                            return Ok(true);
                        }
                    }
                }
                return Ok(false);
            }

            sub.clear();
            let take = if cutoff_tie.is_some() {
                usize::MAX
            } else {
                sub_size
            };
            for item in iter.by_ref().take(take) {
                sub.push(item);
            }
            let mut ids: Vec<RowId> = sub
                .iter()
                .filter(|(_, id, own)| {
                    own.is_none() && dirty_if_exact.is_none_or(|dirty| dirty.contains(id.sequence))
                })
                .map(|(_, id, _)| *id)
                .collect();
            let mut pass: rizzdb_core::FxSet<RowId> = rizzdb_core::FxSet::new();
            if !ids.is_empty() {
                if predicate_columns.is_empty() {
                    let empty = Row::new(vec![Value::Null; def.columns.len()]);
                    if predicate(&empty) {
                        pass.extend(ids.iter().copied());
                    }
                } else {
                    ids.sort_unstable();
                    let batch = self.fetch_from_store(authority, def, &ids, predicate_columns)?;
                    pass.reserve(batch.row_ids.len());
                    let mut values = vec![Value::Null; def.columns.len()];
                    for r in 0..batch.row_ids.len() {
                        for (column, c) in batch.columns.iter().zip(predicate_columns) {
                            values[c.index()] = column.get(r);
                        }
                        if predicate(&Row::new(values.clone())) {
                            pass.insert(batch.row_ids[r]);
                        }
                    }
                }
            }
            let before_accepted = accepted.len();
            for (key, id, own) in sub.drain(..) {
                if let Some(ref at) = *cutoff_tie
                    && ties(&key)? != *at
                {
                    return Ok(true);
                }
                let ok = match &own {
                    Some(row) => {
                        let resolved = self.resolve_row_slots(row, predicate_columns)?;
                        predicate(resolved.as_ref())
                    }
                    None if dirty_if_exact.is_some_and(|dirty| !dirty.contains(id.sequence)) => {
                        true
                    }
                    None => pass.contains(&id),
                };
                if ok {
                    let reach_limit = cutoff_tie.is_none() && accepted.len() + 1 == limit;
                    if reach_limit && !full_unique_key {
                        *cutoff_tie = Some(ties(&key)?);
                    }
                    let entry = (key, id, own);
                    charge_entry(&entry, budget)?;
                    accepted.push(entry);
                    if reach_limit && full_unique_key {
                        return Ok(true);
                    }
                }
            }
            let gained = accepted.len() - before_accepted;
            let rem = limit.saturating_sub(accepted.len());
            if cutoff_tie.is_none() && rem > 0 {
                sub_size = if gained * 2 < sub_size {
                    sub_size.saturating_mul(2).min(1024)
                } else {
                    rem.saturating_mul(2).clamp(32, 256)
                };
            }
        }
        Ok(false)
    }

    /// Projected counterpart of [`crate::Txn::index_range_filter_limit`]: returns a `RowId`-ordered
    /// [`rizzdb_core::Batch`] containing only `output_columns`, skips row-store predicate fetches
    /// for clean committed bitmap hits when `prefilter_exact` is `true` (`ADR-0008`), and bounds
    /// remaining predicate fetches to sub-batches sized to `limit`.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    #[allow(clippy::too_many_arguments)]
    pub fn index_range_filter_limit_columns(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<crate::Prefilter<'_>>,
        prefilter_exact: bool,
        predicate_columns: &[rizzdb_core::ColumnId],
        output_columns: &[rizzdb_core::ColumnId],
        predicate: impl FnMut(&Row) -> bool,
    ) -> rizzdb_core::Result<rizzdb_core::Batch> {
        Ok(self
            .index_range_filter_limit_columns_bounded(
                i,
                range,
                desc,
                limit,
                tie,
                prefilter,
                prefilter_exact,
                None,
                predicate_columns,
                output_columns,
                predicate,
            )?
            .expect("unbounded filter limit never hits walk cap"))
    }

    /// Like [`Self::index_range_filter_limit_columns`], aborting and returning `Ok(None)` when
    /// `max_walk` index entries have been examined without reaching `limit` or the end of `range`,
    /// so the caller can fall back to scanning `prefilter` directly into a bounded Top-N sort.
    #[allow(clippy::too_many_arguments)]
    pub fn index_range_filter_limit_columns_bounded(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<crate::Prefilter<'_>>,
        prefilter_exact: bool,
        max_walk: Option<usize>,
        predicate_columns: &[rizzdb_core::ColumnId],
        output_columns: &[rizzdb_core::ColumnId],
        predicate: impl FnMut(&Row) -> bool,
    ) -> rizzdb_core::Result<Option<rizzdb_core::Batch>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let def = self.def_of(table)?.clone();
            let ix_def = self
                .catalog_view()
                .catalog
                .index_def(self.effective_catalog_version(), i)?;
            let ix = OrderedIx::new(ix_def, &def);
            let authority = self.reader_of(table);
            self.range_filter_limit_columns(
                table,
                &def,
                &*authority,
                range,
                desc,
                limit,
                false,
                prefilter,
                prefilter_exact,
                max_walk,
                predicate_columns,
                output_columns,
                predicate,
                |cur_range, chunk_size| {
                    let (_, entries) = if desc {
                        self.index_read_rev(i, cur_range, Some(chunk_size))?
                    } else {
                        self.index_read(i, cur_range, Some(chunk_size))?
                    };
                    Ok(entries)
                },
                |key| decode_ordered_tie_prefix(i, &ix, key, tie),
            )
        })
    }

    /// Shared chunked projected range-scan + filter + limit + tie-group collector for both
    /// primary-key scans (`txn/read.rs`) and secondary ordered-index scans (`ordered.rs`).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn range_filter_limit_columns(
        &self,
        table: TableId,
        def: &TableDef,
        authority: &dyn crate::table::TableReader,
        range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        full_unique_key: bool,
        prefilter: Option<crate::Prefilter<'_>>,
        prefilter_exact: bool,
        max_walk: Option<usize>,
        predicate_columns: &[rizzdb_core::ColumnId],
        output_columns: &[rizzdb_core::ColumnId],
        mut predicate: impl FnMut(&Row) -> bool,
        mut read_chunk: impl FnMut(
            &rizzdb_core::KeyRange,
            usize,
        ) -> rizzdb_core::Result<Vec<(Key, RowId, Option<Row>)>>,
        ties: impl Fn(&Key) -> rizzdb_core::Result<Vec<Value>>,
    ) -> rizzdb_core::Result<Option<rizzdb_core::Batch>> {
        let empty_batch = || rizzdb_core::Batch {
            row_ids: Vec::new(),
            columns: output_columns
                .iter()
                .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                .collect(),
        };
        if limit == 0 || range.is_empty() {
            return Ok(Some(empty_batch()));
        }
        let rows_includes_own = matches!(prefilter, Some(crate::Prefilter::Rows(_)));
        let allowed = prefilter
            .map(|p| self.prefilter_rows(p))
            .transpose()?
            .flatten();
        if let Some((ref c, _, _)) = allowed
            && c.is_empty()
            && (rows_includes_own || !self.has_writes_for_table(table))
        {
            return Ok(Some(empty_batch()));
        }
        let dirty_if_exact = if prefilter_exact {
            allowed.as_ref().and_then(|(_, d, _)| d.as_ref())
        } else {
            None
        };
        let mut cur_range = range.clone();
        let max_chunk = if allowed.is_some() { 8192 } else { 2048 };
        let mut chunk_size = if allowed.is_some() {
            limit.saturating_mul(16).clamp(256, 2048)
        } else {
            limit.saturating_mul(4).clamp(64, 1024)
        };
        let mut accepted: Vec<(Key, RowId, Option<Row>)> = Vec::with_capacity(limit.min(1024));
        let mut accepted_budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut cutoff_tie: Option<Vec<Value>> = None;
        let mut total_walked = 0usize;
        loop {
            self.check_cancel()?;
            let mut entries = read_chunk(&cur_range, chunk_size)?;
            let fetched_count = entries.len();
            if fetched_count == 0 {
                break;
            }
            total_walked = total_walked.saturating_add(fetched_count);
            let last_key = entries[fetched_count - 1].0.clone();
            let mut done_after_chunk = false;
            if let Some(ref at) = cutoff_tie
                && let Some(pos) = find_tie_break(&entries, at, &ties)?
            {
                entries.truncate(pos);
                done_after_chunk = true;
            }
            if let Some((ref c, _, _)) = allowed {
                entries.retain(|(_, id, own)| {
                    (!rows_includes_own && own.is_some()) || c.contains(id.sequence)
                });
            }
            if self.filter_limit_accept_chunk(
                authority,
                def,
                entries,
                dirty_if_exact,
                predicate_columns,
                &mut predicate,
                limit,
                full_unique_key,
                &ties,
                &mut cutoff_tie,
                &mut accepted,
                &mut accepted_budget,
            )? {
                done_after_chunk = true;
            }
            if done_after_chunk || fetched_count < chunk_size {
                break;
            }
            if max_walk.is_some_and(|cap| total_walked >= cap) {
                return Ok(None);
            }
            if desc {
                cur_range.upper = std::ops::Bound::Excluded(last_key);
            } else {
                cur_range.lower = std::ops::Bound::Excluded(last_key);
            }
            chunk_size = chunk_size.saturating_mul(2).min(max_chunk);
        }
        if accepted.is_empty() {
            return Ok(Some(empty_batch()));
        }
        if output_columns.is_empty() {
            let mut row_ids: Vec<RowId> = accepted.into_iter().map(|(_, id, _)| id).collect();
            row_ids.sort_unstable();
            return Ok(Some(rizzdb_core::Batch {
                row_ids,
                columns: Vec::new(),
            }));
        }
        let mut own: Vec<(RowId, &Row)> = accepted
            .iter()
            .filter_map(|(_, id, row)| row.as_ref().map(|r| (*id, r)))
            .collect();
        own.sort_unstable_by_key(|(id, _)| *id);
        let mut ids: Vec<RowId> = accepted
            .iter()
            .filter(|(_, _, row)| row.is_none())
            .map(|(_, id, _)| *id)
            .collect();
        ids.sort_unstable();
        let mut merge_budget = rizzdb_core::ReadBudget::new(self.statement());
        let committed = self.fetch_from_store_budgeted(
            authority,
            def,
            &ids,
            output_columns,
            &mut merge_budget,
        )?;
        Ok(Some(crate::index::merge_batch(
            committed,
            &own,
            def,
            output_columns,
            self.engine.blob_reader.as_ref(),
            &mut merge_budget,
        )?))
    }

    /// The first `limit` entries of ordered index `i` whose row is in
    /// `allowed`, in index order (`desc`: reversed), and every later one that shares their last
    /// entry's first `tie` tuple values: each entry's tuple and row, no row read. The caller
    /// orders within the ties itself.
    ///
    /// `None` if this transaction has writes on the table (`allowed` holds committed rows), or
    /// after `max_entries` entries walked without an end (the caller then reads the rows of
    /// `allowed` instead: a walk pays only while the allowed rows are dense in index order).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    pub fn index_entries_within(
        &self,
        i: IndexId,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_entries: usize,
    ) -> rizzdb_core::Result<Option<IndexEntries>> {
        self.index_entries_within_range(
            i,
            &rizzdb_core::KeyRange::all(),
            desc,
            limit,
            tie,
            allowed,
            max_entries,
        )
    }

    /// The first `limit` entries of ordered index `i` inside `initial_range` whose row is in
    /// `allowed`, in index order (`desc`: reversed), and every later one that shares their last
    /// entry's first `tie` tuple values: each entry's tuple and row, no row read.
    ///
    /// Returns `Ok(None)` if this transaction has writes on the table or after `max_entries`
    /// entries walked without finishing.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    #[allow(clippy::too_many_arguments)]
    pub fn index_entries_within_range(
        &self,
        i: IndexId,
        initial_range: &rizzdb_core::KeyRange,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_entries: usize,
    ) -> rizzdb_core::Result<Option<IndexEntries>> {
        let table = self.ordered_index_table(i)?;
        if self.has_writes_for_table(table) {
            return Ok(None);
        }
        if limit == 0 || allowed.is_empty() || initial_range.is_empty() {
            return Ok(Some(Vec::new()));
        }
        self.guarded(Some(table), || {
            let mut range = initial_range.clone();
            let mut chunk = limit.saturating_mul(6).clamp(64, 8192);
            let mut out: Vec<(Vec<Value>, RowId)> = Vec::with_capacity(limit.min(1024));
            let mut cut: Option<Vec<Value>> = None;
            let mut walked = 0usize;
            // The entries kept (the tie group past the cut included) are charged to the query's
            // memory pool; past the pool's room or `MAX_WALK_ENTRY_BYTES` the walk gives up
            // (`None`) and the caller falls back to a plan that does not hold them.
            let mut budget = rizzdb_core::ReadBudget::new(self.statement());
            loop {
                self.check_cancel()?;
                let (ix, entries) = if desc {
                    self.index_read_rev(i, &range, Some(chunk))?
                } else {
                    self.index_read(i, &range, Some(chunk))?
                };
                let read = entries.len();
                walked += read;
                for (key, id, _) in &entries {
                    let within = allowed.contains(id.sequence);
                    if cut.is_none() && !within {
                        continue;
                    }
                    let (tuple, _) = ix.decode_checked(i, key)?;
                    if within
                        && !budget.try_grow(
                            rizzdb_core::query_memory::values_bytes(&tuple).saturating_add(16),
                            MAX_WALK_ENTRY_BYTES,
                        )?
                    {
                        return Ok(None);
                    }
                    let prefix =
                        tuple
                            .get(..tie)
                            .ok_or_else(|| rizzdb_core::Error::StorageCorrupted {
                                file: format!("index {i}"),
                                offset: 0,
                                reason: format!(
                                    "decoded index tuple length {} < tie prefix length {tie}",
                                    tuple.len()
                                ),
                            })?;
                    match &cut {
                        Some(at) if prefix != at.as_slice() => return Ok(Some(out)),
                        Some(_) if !within => {}
                        Some(_) => out.push((tuple, *id)),
                        None => {
                            if out.len() + 1 == limit {
                                cut = Some(prefix.to_vec());
                            }
                            out.push((tuple, *id));
                        }
                    }
                }
                let Some((last, _, _)) = entries.into_iter().next_back() else {
                    return Ok(Some(out));
                };
                if read < chunk {
                    return Ok(Some(out));
                }
                if walked >= max_entries {
                    return Ok(None);
                }
                if desc {
                    range.upper = std::ops::Bound::Excluded(last);
                } else {
                    range.lower = std::ops::Bound::Excluded(last);
                }
                chunk = chunk.saturating_mul(2).min(8192);
            }
        })
    }

    /// Rows with their tuple of ordered index `i` in `range`, in index order (tuple, then
    /// `RowId`), at most `limit`, at the snapshot with the write set overlaid (ADR-0029).
    /// `NotCovered` unless the index is ready at the snapshot and not dropped since (ADR-0030
    /// decision 7).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownIndex`; `Unsupported` for a bitmap index; `NotCovered`; the storage's read
    /// errors.
    pub fn index_range(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        limit: Option<usize>,
    ) -> rizzdb_core::Result<Vec<(RowId, Row)>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let (_, read) = self.index_read(i, range, limit)?;
            self.index_rows(i, table, read)
        })
    }

    /// The entries of [`crate::Txn::index_range`] without rows: each entry's tuple and `RowId`.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    pub fn index_entries(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        limit: Option<usize>,
    ) -> rizzdb_core::Result<Vec<(Vec<Value>, RowId)>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let (ix, read) = self.index_read(i, range, limit)?;
            let mut budget = rizzdb_core::ReadBudget::new(self.statement());
            let mut out = Vec::with_capacity(read.len());
            for (key, id, _) in read {
                self.check_cancel()?;
                let (tuple, _) = ix.decode_checked(i, &key)?;
                budget.grow(
                    rizzdb_core::query_memory::values_bytes(&tuple)
                        .saturating_add(std::mem::size_of::<(Vec<Value>, RowId)>()),
                )?;
                out.push((tuple, id));
            }
            Ok(out)
        })
    }

    /// The row of unique index `i` holding the full, non-NULL tuple `tuple`, at the snapshot
    /// with the write set overlaid.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`]; `Unsupported` for an index that is not unique; the encoding's
    /// errors for a tuple of the wrong arity or types, or with a NULL.
    pub fn get_by_unique(
        &self,
        i: IndexId,
        tuple: &[Value],
    ) -> rizzdb_core::Result<Option<(RowId, Row)>> {
        let table = self.ordered_index_table(i)?;
        let def = self
            .catalog_view()
            .catalog
            .index_def(self.effective_catalog_version(), i)?;
        if !def.is_unique() {
            return Err(rizzdb_core::Error::Unsupported {
                message: format!("get_by_unique on index {:?}, which is not unique", def.name),
            });
        }
        let ix = OrderedIx::new(def, self.def_of(table)?);
        let range = rizzdb_core::KeyRange::index(
            ix.cols(),
            tuple,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
        )?;
        Ok(self.index_range(i, &range, Some(1))?.into_iter().next())
    }

    /// The table of ordered index `i` at the snapshot.
    fn ordered_index_table(&self, i: IndexId) -> rizzdb_core::Result<TableId> {
        let def = self
            .catalog_view()
            .catalog
            .index_def(self.effective_catalog_version(), i)?;
        if !def.is_ordered() {
            return Err(rizzdb_core::Error::Unsupported {
                message: format!(
                    "index {:?} is a bitmap index, not an ordered index",
                    def.name
                ),
            });
        }
        Ok(def.table)
    }

    /// Reads the `RowId`s of ordered index `i` in `range` (with the transaction's write set
    /// overlaid) in `RowId` order without retaining encoded `Key` payloads across chunks.
    fn index_read_row_ids(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
    ) -> rizzdb_core::Result<Vec<RowId>> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, i)?;
        let table = def.table;
        let dropped = self.is_ordered_index_dropped(i);
        let not_covered = || rizzdb_core::Error::NotCovered {
            table,
            requested: self.snapshot.read_ts,
            coverage: None,
        };
        if cat.index_ready(version, i).is_none() || dropped {
            return Err(not_covered());
        }
        let table_def = self.def_of(table)?;
        let ix = OrderedIx::new(def, table_def);
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let reader = self.reader_of(table);
        let batch = self.engine.work_batch();
        let mut row_ids: Vec<RowId> = Vec::new();
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut after: Option<Key> = None;
        loop {
            self.check_cancel()?;
            let asked_bytes = chunk_ids_bytes(batch);
            budget.grow(asked_bytes)?;
            let chunk = match reader.index_entries(
                self.snapshot.read_ts,
                i,
                range,
                after.as_ref(),
                crate::table::ScanDir::Forward,
                batch,
            ) {
                Err(rizzdb_core::Error::UnknownIndex { .. }) => return Err(not_covered()),
                r => r?,
            };
            record_ordered_entries_asked(&self.engine.reps.index_stats, batch);
            rizzdb_core::profile::count(
                rizzdb_core::profile::Counter::OrderedEntries,
                chunk.entries.len() as u64,
            );
            let before = row_ids.len();
            for (_, id) in chunk.entries {
                if !self.has_write(table, id)? {
                    row_ids.push(id);
                }
            }
            let kept_bytes = chunk_ids_bytes(row_ids.len() - before);
            if asked_bytes > kept_bytes {
                budget.shrink(asked_bytes - kept_bytes);
            }
            if !chunk.more {
                break;
            }
            after = chunk.last;
        }
        self.for_each_table_write(table, |id, op| {
            self.check_cancel()?;
            match op {
                crate::txn::WriteOp::Insert(row)
                | crate::txn::WriteOp::Update(row, _)
                | crate::txn::WriteOp::Patch(row, ..) => {
                    let resolved = self.resolve_row_slots(row, ix.columns())?;
                    let key = ix.entry(table_def, resolved.as_ref(), id);
                    if range.contains(&key) {
                        budget.grow(std::mem::size_of::<RowId>())?;
                        row_ids.push(id);
                    }
                }
                crate::txn::WriteOp::Delete(..) | crate::txn::WriteOp::Cancelled => {}
            }
            Ok(())
        })?;
        row_ids.sort_unstable();
        Ok(row_ids)
    }

    /// Visits every uncommitted write operation of this transaction on `table` (merging any
    /// spilled write-set file with the in-memory write map, ADR-0081).
    fn for_each_table_write(
        &self,
        table: TableId,
        mut visit: impl FnMut(RowId, &crate::txn::WriteOp) -> rizzdb_core::Result<()>,
    ) -> rizzdb_core::Result<()> {
        let mut iter = self.state.overlay.table_iter(table)?;
        while let Some((id, op)) = iter.next_entry()? {
            visit(id, &op)?;
        }
        Ok(())
    }

    /// Reads up to `limit` unshadowed committed entries of ordered index `index_id` in `range`
    /// along `dir`, applying `map_key` to each returned storage key and accounting bytes to
    /// `budget`. When `record_ordered_stats` is `true`, updates ordered-index entry counters and
    /// translates concurrent `UnknownIndex` detachment into `NotCovered`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn read_committed_index_entries(
        &self,
        table: TableId,
        authority: &dyn crate::table::TableReader,
        index_id: IndexId,
        range: &rizzdb_core::KeyRange,
        dir: crate::table::ScanDir,
        limit: Option<usize>,
        record_ordered_stats: bool,
        budget: &mut rizzdb_core::ReadBudget,
        mut map_key: impl FnMut(Key) -> Key,
    ) -> rizzdb_core::Result<Vec<(Key, RowId, Option<Row>)>> {
        let not_covered = || rizzdb_core::Error::NotCovered {
            table,
            requested: self.snapshot.read_ts,
            coverage: None,
        };
        let batch = self.engine.work_batch();
        let mut committed: Vec<(Key, RowId, Option<Row>)> = Vec::new();
        let mut cursor: Option<Key> = None;
        // A limited read asks for the entries it still needs, not a whole work batch. The
        // storage's `max` bounds the keys walked, not the visible entries (tombstones and
        // invisible versions count), so after a chunk that came back short the ask doubles, up
        // to the batch (else each chunk of a churned prefix re-seeks every level for one key).
        // After a full chunk the ask returns to the need (a full chunk walked no dead key, so
        // the doubling has nothing left to amortize).
        let mut ask = 0usize;
        loop {
            self.check_cancel()?;
            let need = limit.map_or(batch, |n| n.saturating_sub(committed.len()).clamp(1, batch));
            let max = need.max(ask).min(batch);
            let chunk = match authority.index_entries(
                self.snapshot.read_ts,
                index_id,
                range,
                cursor.as_ref(),
                dir,
                max,
            ) {
                Err(rizzdb_core::Error::UnknownIndex { .. }) if record_ordered_stats => {
                    return Err(not_covered());
                }
                r => r?,
            };
            if record_ordered_stats {
                record_ordered_entries_asked(&self.engine.reps.index_stats, max);
                rizzdb_core::profile::count(
                    rizzdb_core::profile::Counter::OrderedEntries,
                    chunk.entries.len() as u64,
                );
            }
            ask = if chunk.entries.len() < max {
                max.saturating_mul(2)
            } else {
                0
            };
            let kept_before = committed.len();
            for (key, id) in chunk.entries {
                if !self.has_write(table, id)? {
                    committed.push((map_key(key), id, None));
                }
            }
            budget.grow(crate::chunked::key_entries_bytes(&committed[kept_before..]))?;
            // Own rows only add entries, so the first `limit` unshadowed committed entries suffice.
            if !chunk.more || limit.is_some_and(|n| committed.len() >= n) {
                break;
            }
            cursor = chunk.last;
        }
        Ok(committed)
    }

    /// The overlaid entries of `range`, at most `limit`, with the own rows' images: committed
    /// entries of rows this transaction did not write, merged in entry order with the own
    /// rows whose entry is in the range.
    #[allow(clippy::type_complexity)]
    fn index_read(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        limit: Option<usize>,
    ) -> rizzdb_core::Result<(OrderedIx, Vec<(Key, RowId, Option<Row>)>)> {
        self.index_read_dir(i, range, crate::table::ScanDir::Forward, limit)
    }

    /// Reverse mirror of [`Self::index_read`], returning up to `limit` overlaid entries
    /// in **descending** key order.
    #[allow(clippy::type_complexity)]
    fn index_read_rev(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        limit: Option<usize>,
    ) -> rizzdb_core::Result<(OrderedIx, Vec<(Key, RowId, Option<Row>)>)> {
        self.index_read_dir(i, range, crate::table::ScanDir::Reverse, limit)
    }

    #[allow(clippy::type_complexity)]
    fn index_read_dir(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
        dir: crate::table::ScanDir,
        limit: Option<usize>,
    ) -> rizzdb_core::Result<(OrderedIx, Vec<(Key, RowId, Option<Row>)>)> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, i)?;
        let table = def.table;
        // ADR-0030 decision 7: ready at the snapshot and not dropped in the latest catalog
        // (an older snapshot still lists a dropped index).
        let dropped = self.is_ordered_index_dropped(i);
        let not_covered = || rizzdb_core::Error::NotCovered {
            table,
            requested: self.snapshot.read_ts,
            coverage: None,
        };
        if cat.index_ready(version, i).is_none() || dropped {
            return Err(not_covered());
        }
        let table_def = self.def_of(table)?;
        let ix = OrderedIx::new(def, table_def);
        if range.is_empty() || limit == Some(0) {
            return Ok((ix, Vec::new()));
        }
        let reader = self.reader_of(table);
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut committed = self.read_committed_index_entries(
            table,
            &*reader,
            i,
            range,
            dir,
            limit,
            true,
            &mut budget,
            |k| k,
        )?;
        let before_own = committed.len();
        self.for_each_table_write(table, |id, op| {
            self.check_cancel()?;
            match op {
                crate::txn::WriteOp::Insert(row)
                | crate::txn::WriteOp::Update(row, _)
                | crate::txn::WriteOp::Patch(row, ..) => {
                    let resolved = self.resolve_row_slots(row, ix.columns())?;
                    let key = ix.entry(table_def, resolved.as_ref(), id);
                    if range.contains(&key) {
                        let start = committed.len();
                        committed.push((key, id, Some(row.clone())));
                        budget.grow(crate::chunked::key_entries_bytes(&committed[start..]))?;
                    }
                }
                crate::txn::WriteOp::Delete(..) | crate::txn::WriteOp::Cancelled => {}
            }
            Ok(())
        })?;
        if committed.len() != before_own {
            match dir {
                crate::table::ScanDir::Forward => committed.sort_by(|a, b| a.0.cmp(&b.0)),
                crate::table::ScanDir::Reverse => committed.sort_by(|a, b| b.0.cmp(&a.0)),
            }
        }
        if let Some(n) = limit {
            committed.truncate(n);
        }
        Ok((ix, committed))
    }

    /// The rows of an overlaid read of index `i`, in its order: own images as they are,
    /// committed rows by one sorted `multi_get`, conformed to the snapshot's definition. Debug
    /// builds recheck each committed row: its entry, recomputed from the row, must be the entry
    /// read (an index that names a row whose tuple moved is an engine bug). No cost in release
    /// builds.
    fn index_rows(
        &self,
        i: IndexId,
        table: TableId,
        read: Vec<(Key, RowId, Option<Row>)>,
    ) -> rizzdb_core::Result<Vec<(RowId, Row)>> {
        #[cfg(feature = "testing")]
        self.engine.run_index_read_probe();
        let stmt = self.statement();
        let mut budget = rizzdb_core::ReadBudget::new(stmt.clone());
        let mut ids: Vec<RowId> = read
            .iter()
            .filter(|(_, _, own)| own.is_none())
            .map(|(_, id, _)| *id)
            .collect();
        budget.grow(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
        ids.sort_unstable();
        let conform = self.conformer(table)?;
        let reader = self.reader_of(table);
        let batch = self.engine.work_batch();
        let mut fetched: FxMap<RowId, Row> = FxMap::new();
        for chunk_ids in ids.chunks(batch.max(1)) {
            self.check_cancel()?;
            for (id, _, row) in reader
                .multi_get(
                    self.snapshot.read_ts,
                    chunk_ids,
                    crate::table::Projection::Rows,
                    crate::table::ReadCache::Fill,
                    Some(&stmt),
                )?
                .into_rows()
            {
                let conformed = conform.row(row);
                budget.grow(
                    rizzdb_core::query_memory::row_entry_bytes(&conformed).saturating_add(32),
                )?;
                fetched.insert(id, conformed);
            }
        }
        if cfg!(debug_assertions) {
            let def = self
                .catalog_view()
                .catalog
                .index_def(self.effective_catalog_version(), i)?;
            let table_def = self.def_of(table)?;
            let ix = OrderedIx::new(def, table_def);
            for (key, id, _) in read.iter().filter(|(_, _, own)| own.is_none()) {
                if let Some(row) = fetched.get(id) {
                    let resolved = self.resolve_row_slots(row, ix.columns())?;
                    if ix.entry(table_def, resolved.as_ref(), *id) != *key {
                        // A pin excluded since the entry read may have read reshaped data: the
                        // contract is `SnapshotTooOld` (batch C review, finding 3).
                        self.pin.check_live()?;
                        panic!(
                            "engine bug: an entry of ordered index {i:?} names row {id:?}, whose \
                             row at {} has another entry",
                            self.snapshot.read_ts
                        );
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(read.len());
        for (_, id, own) in read {
            self.check_cancel()?;
            let resolved = match own {
                Some(row) => self.resolve_row_budgeted(row, &mut budget)?,
                None => match fetched.get(&id) {
                    Some(row) => self.resolve_row_budgeted(row.clone(), &mut budget)?,
                    None => self.missing_index_row(id)?,
                },
            };
            budget.grow(std::mem::size_of::<(RowId, Row)>())?;
            out.push((id, resolved));
        }
        Ok(out)
    }

    #[cfg(debug_assertions)]
    fn debug_recheck_index_entries(
        &self,
        i: IndexId,
        table: TableId,
        read: &[(Key, RowId, Option<Row>)],
    ) -> rizzdb_core::Result<()> {
        let mut ids: Vec<RowId> = read
            .iter()
            .filter(|(_, _, own)| own.is_none())
            .map(|(_, id, _)| *id)
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        ids.sort_unstable();
        let conform = self.conformer(table)?;
        let def = self
            .catalog_view()
            .catalog
            .index_def(self.effective_catalog_version(), i)?;
        let table_def = self.def_of(table)?;
        let ix = OrderedIx::new(def, table_def);
        let fetched: FxMap<RowId, Row> = self
            .reader_of(table)
            .multi_get(
                self.snapshot.read_ts,
                &ids,
                crate::table::Projection::Rows,
                crate::table::ReadCache::Fill,
                None,
            )?
            .into_rows()
            .into_iter()
            .map(|(id, _, row)| (id, conform.row(row)))
            .collect();
        for (key, id, _) in read.iter().filter(|(_, _, own)| own.is_none()) {
            let Some(row) = fetched.get(id) else {
                let _ = self.missing_index_row(*id)?;
                continue;
            };
            let resolved = self.resolve_row_slots(row, ix.columns())?;
            if ix.entry(table_def, resolved.as_ref(), *id) != *key {
                self.pin.check_live()?;
                panic!(
                    "engine bug: an entry of ordered index {i:?} names row {id:?}, whose \
                     row at {} has another entry",
                    self.snapshot.read_ts
                );
            }
        }
        Ok(())
    }
}

fn decode_ordered_tie_prefix(
    index: IndexId,
    ix: &OrderedIx,
    key: &Key,
    tie: &std::ops::Range<usize>,
) -> rizzdb_core::Result<Vec<Value>> {
    let (tuple, _) = ix.decode_checked(index, key)?;
    tuple
        .get(tie.clone())
        .map(<[Value]>::to_vec)
        .ok_or_else(|| rizzdb_core::Error::StorageCorrupted {
            file: format!("index {index}"),
            offset: 0,
            reason: format!(
                "ordered-index tie range {:?} out of bounds for tuple len {}",
                tie,
                tuple.len()
            ),
        })
}

pub(crate) fn find_tie_break(
    entries: &[(Key, RowId, Option<Row>)],
    at: &[Value],
    ties: impl Fn(&Key) -> rizzdb_core::Result<Vec<Value>>,
) -> rizzdb_core::Result<Option<usize>> {
    for (idx, (k, _, _)) in entries.iter().enumerate() {
        if ties(k)? != at {
            return Ok(Some(idx));
        }
    }
    Ok(None)
}
