//! Ordered-index range scans, cursors, keep reads, and unique lookups.

use rizzdb_core::{IndexId, Key, Row, RowId, Value};
use rizzdb_index::ordered::{IndexKeep, OrderedIx};

use super::{
    IndexEntries, MAX_WALK_ENTRY_BYTES, decode_ordered_tie_prefix, record_ordered_entries_asked,
};

impl crate::Txn<'_> {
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
            let not_covered =
                || rizzdb_core::Error::not_covered(table, self.snapshot.read_ts, None);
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
                    let prefix = tuple.get(..tie).ok_or_else(|| {
                        rizzdb_core::Error::storage_corrupted(
                            format!("index {i}"),
                            0,
                            format!(
                                "decoded index tuple length {} < tie prefix length {tie}",
                                tuple.len()
                            ),
                        )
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
    /// `NotCovered` unless the index is ready at the snapshot and not dropped since (docs/internals/indexes-and-segments.md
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
}
