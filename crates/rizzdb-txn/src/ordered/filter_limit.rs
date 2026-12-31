//! Chunked early-stopping ordered-index scans with predicate and `ORDER BY ... LIMIT` pushdown.

use rizzdb_core::{FxMap, IndexId, Key, Row, RowId, TableDef, TableId, Value};
use rizzdb_index::ordered::OrderedIx;

use super::{decode_ordered_tie_prefix, find_tie_break};

impl crate::Txn<'_> {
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
                            let resolved = self.resolve_row_slots(row, ix.referenced_columns())?;
                            if ix.eval_entry(def, resolved.as_ref(), *id)?.as_ref() != Some(key) {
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
}
