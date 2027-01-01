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
//!   with the index complete (docs/internals/indexes-and-segments.md).

use rizzdb_core::{CatalogVersion, IndexId, Key, Row, RowId, TableDef, TableId, Value};

use crate::catalog::Catalog;
use rizzdb_index::ordered::OrderedIx;

mod probe;

mod filter_limit;
mod range;
mod read_merge;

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
pub(super) const MAX_WALK_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// About the bytes one chunk of `n` `RowId`s adds to a read buffer.
pub(super) fn chunk_ids_bytes(n: usize) -> usize {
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
            let not_covered =
                || rizzdb_core::Error::not_covered(table, self.snapshot.read_ts, None);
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
                            let resolved = self.resolve_row_slots(row, ix.referenced_columns())?;
                            if let Some(key) = ix.eval_entry(table_def, resolved.as_ref(), id)?
                                && range.contains(&key)
                            {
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
        .ok_or_else(|| {
            rizzdb_core::Error::storage_corrupted(
                format!("index {index}"),
                0,
                format!(
                    "ordered-index tie range {:?} out of bounds for tuple len {}",
                    tie,
                    tuple.len()
                ),
            )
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
