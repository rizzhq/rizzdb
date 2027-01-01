//! Ordered-index committed read + transaction write-set overlay merging.

use rizzdb_core::{FxMap, IndexId, Key, Row, RowId, TableId};
use rizzdb_index::ordered::OrderedIx;

use super::{chunk_ids_bytes, record_ordered_entries_asked};

impl crate::Txn<'_> {
    /// Reads the `RowId`s of ordered index `i` in `range` (with the transaction's write set
    /// overlaid) in `RowId` order without retaining encoded `Key` payloads across chunks.
    pub(super) fn index_read_row_ids(
        &self,
        i: IndexId,
        range: &rizzdb_core::KeyRange,
    ) -> rizzdb_core::Result<Vec<RowId>> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, i)?;
        let table = def.table;
        let dropped = self.is_ordered_index_dropped(i);
        let not_covered = || rizzdb_core::Error::not_covered(table, self.snapshot.read_ts, None);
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
                    let resolved = self.resolve_row_slots(row, ix.referenced_columns())?;
                    if let Some(key) = ix.eval_entry(table_def, resolved.as_ref(), id)?
                        && range.contains(&key)
                    {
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
    pub(super) fn for_each_table_write(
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
        let not_covered = || rizzdb_core::Error::not_covered(table, self.snapshot.read_ts, None);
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
    pub(super) fn index_read(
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
    pub(super) fn index_read_rev(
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
        // docs/internals/indexes-and-segments.md: ready at the snapshot and not dropped in the latest catalog
        // (an older snapshot still lists a dropped index).
        let dropped = self.is_ordered_index_dropped(i);
        let not_covered = || rizzdb_core::Error::not_covered(table, self.snapshot.read_ts, None);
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
                    let resolved = self.resolve_row_slots(row, ix.referenced_columns())?;
                    if let Some(key) = ix.eval_entry(table_def, resolved.as_ref(), id)?
                        && range.contains(&key)
                    {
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
    pub(super) fn index_rows(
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
                    let resolved = self.resolve_row_slots(row, ix.referenced_columns())?;
                    if ix.eval_entry(table_def, resolved.as_ref(), *id)?.as_ref() != Some(key) {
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
    pub(super) fn debug_recheck_index_entries(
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
            let resolved = self.resolve_row_slots(row, ix.referenced_columns())?;
            if ix.eval_entry(table_def, resolved.as_ref(), *id)?.as_ref() != Some(key) {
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
