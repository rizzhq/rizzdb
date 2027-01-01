//! Primary-key range scans, filter-limit pushdown, and cursors with write-set overlay.

use rizzdb_core::{Batch, ColumnId, Error, Key, KeyRange, Result, Row, RowId, TableId, Value};

use super::super::{Conformer, Txn, WriteOp};
use super::{decode_pk_tie_prefix, require_pk};
use crate::table::TableReader;

impl<'e> Txn<'e> {
    /// The overlaid rows with key in `range`, in key order (docs/internals/storage-and-wal.md: `range` is a
    /// range of encoded keys of this table, built with [`KeyRange::from_values`] or
    /// [`KeyRange::prefix`], which check its bounds).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || self.scan_range_unguarded(t, range))
    }

    /// Streams the overlaid rows with key in `range` in ascending primary-key order in bounded
    /// chunks, invoking `on_chunk` per batch and stopping early as soon as `on_chunk` returns
    /// `Ok(false)` or `Err(_)`.
    ///
    /// Unlike [`Self::scan_range`], this never materializes the entire key range in memory at once
    /// and merges any uncommitted writes to `t` on the fly in primary-key order. When `limit_hint`
    /// is `Some(n)`, the initial storage fetch is capped at `n` rows so `LIMIT`/`OFFSET` queries
    /// avoid reading excess unprojected rows.
    pub fn scan_range_chunks<F>(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        mut on_chunk: F,
    ) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        self.guarded(Some(t), || {
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
            let pk_id = require_pk(def)?;
            if range.is_empty() {
                return Ok(());
            }
            let conform = Conformer::of(def);
            let has_own = self.state.overlay.has_table(t);
            let mut own_budget = rizzdb_core::ReadBudget::new(self.statement());
            let mut own_puts: Vec<(Key, RowId, Row)> = Vec::new();
            if has_own {
                let mut iter = self.state.overlay.table_iter(t)?;
                let mut seen = 0usize;
                while let Some((id, op)) = iter.next_entry()? {
                    seen += 1;
                    if seen & 255 == 0 {
                        self.check_cancel()?;
                    }
                    if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) =
                        op.into_owned()
                        && let Some(k) = def.key_of(&row)
                        && range.contains(&k)
                    {
                        let entry_bytes = k
                            .as_bytes()
                            .len()
                            .saturating_add(rizzdb_core::query_memory::row_entry_bytes(&row))
                            .saturating_add(24);
                        own_budget.grow(entry_bytes)?;
                        own_puts.push((k, id, row));
                    }
                }
            }
            if !own_puts.is_empty() {
                own_puts.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            }
            let work_batch = self.engine.work_batch().max(1);
            let max_chunk = work_batch.min(256);
            let mut ask = match limit_hint {
                Some(hint) => hint.clamp(1, max_chunk),
                None => 64usize.min(max_chunk),
            };
            let reader = &*store.table(t).reader;
            let ix_range = range.to_index_range();
            let stmt = self.statement();
            let mut cursor = reader.index_range(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                crate::table::Projection::Rows,
                Some(&stmt),
            )?;
            let mut own_pos = 0usize;
            loop {
                self.check_cancel()?;
                let chunk = cursor.next_chunk(ask)?;
                self.pin.check_live()?;
                let raw_rows = chunk.fetched.into_rows();
                let out = if !has_own {
                    let mut rows = Vec::with_capacity(raw_rows.len());
                    for (id, _, raw) in raw_rows {
                        rows.push((id, self.resolve_row(conform.row(raw))?));
                    }
                    rows
                } else {
                    let mut merged = Vec::with_capacity(raw_rows.len());
                    for (id, _, raw) in raw_rows {
                        if self.state.overlay.contains(t, id)? {
                            continue;
                        }
                        let row = self.resolve_row(conform.row(raw))?;
                        if let Some(ckey) = def.key_of(&row) {
                            while own_pos < own_puts.len() && own_puts[own_pos].0 <= ckey {
                                let (_, oid, ref orow) = own_puts[own_pos];
                                merged.push((oid, self.resolve_row(orow.clone())?));
                                own_pos += 1;
                            }
                        }
                        merged.push((id, row));
                    }
                    merged
                };
                if !out.is_empty() && !on_chunk(out)? {
                    return Ok(());
                }
                if !chunk.more {
                    break;
                }
                ask = ask.saturating_mul(2).min(max_chunk);
            }
            drop(cursor);
            while own_pos < own_puts.len() {
                self.check_cancel()?;
                self.pin.check_live()?;
                let end = (own_pos + max_chunk).min(own_puts.len());
                let mut part: Vec<(RowId, Row)> = Vec::with_capacity((end - own_pos).min(256));
                for (_, oid, orow) in &own_puts[own_pos..end] {
                    part.push((*oid, self.resolve_row(orow.clone())?));
                }
                own_pos = end;
                if !on_chunk(part)? {
                    return Ok(());
                }
            }
            Ok(())
        })
    }

    /// The smallest (`!max`) or largest (`max`) visible primary-key tuple of table `t` in
    /// `range`, with the transaction's write set overlaid, without reading rows from the row
    /// store.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or a storage read/corruption error.
    pub fn pk_extreme(
        &self,
        t: TableId,
        range: &KeyRange,
        max: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let pk_id = require_pk(&def)?;
            if range.is_empty() {
                return Ok(None);
            }
            let ix_range = range.to_index_range();
            let batch = self.engine.work_batch();
            let mut cursor: Option<Key> = None;
            let mut ask = 1usize;
            let mut best: Option<Key> = None;
            loop {
                self.check_cancel()?;
                let limit = ask.min(batch);
                let dir = if max {
                    crate::table::ScanDir::Reverse
                } else {
                    crate::table::ScanDir::Forward
                };
                let chunk = authority.reader.index_entries(
                    self.snapshot.read_ts,
                    pk_id,
                    &ix_range,
                    cursor.as_ref(),
                    dir,
                    limit,
                )?;
                let mut found_committed = None;
                for (key, id) in chunk.entries {
                    if !self.has_write(t, id)? {
                        found_committed = Some(Key::from_bytes(key.index_prefix()));
                        break;
                    }
                }
                if let Some(key) = found_committed {
                    best = Some(key);
                    break;
                }
                if !chunk.more {
                    break;
                }
                cursor = chunk.last;
                ask = ask.saturating_mul(2).min(batch);
            }
            let mut consider_op = |op: &WriteOp| {
                let row = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => row,
                    WriteOp::Delete(..) | WriteOp::Cancelled => return,
                };
                let Some(key) = def.key_of(row) else {
                    return;
                };
                if !range.contains(&key) {
                    return;
                }
                let better = match &best {
                    None => true,
                    Some(cur) => {
                        if max {
                            key > *cur
                        } else {
                            key < *cur
                        }
                    }
                };
                if better {
                    best = Some(key);
                }
            };
            let mut iter = self.state.overlay.table_iter(t)?;
            while let Some((_, op)) = iter.next_entry()? {
                consider_op(&op);
            }
            let Some(key) = best else {
                return Ok(None);
            };
            key.decode(&def)
                .ok_or_else(|| {
                    Error::storage_corrupted(
                        format!("table {t}"),
                        0,
                        "an undecodable primary key in the key tree".to_owned(),
                    )
                })
                .map(Some)
        })
    }

    /// The first `limit` rows of table `t` whose `RowId` is in `allowed`, in primary-key order
    /// (`desc`: reversed), without reading rows. Primary keys are unique, so no tie expansion is
    /// required.
    ///
    /// Returns `Ok(None)` if this transaction has writes on `t` or after `max_entries` key-tree
    /// entries are walked without reaching `limit`.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or storage read errors.
    pub fn key_entries_within(
        &self,
        t: TableId,
        desc: bool,
        limit: usize,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_entries: usize,
    ) -> Result<Option<Vec<RowId>>> {
        self.key_entries_within_range(t, &KeyRange::all(), desc, limit, allowed, max_entries)
    }

    /// Like [`Self::key_entries_within`], bounded to encoded primary keys in `range`.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or storage read errors.
    pub fn key_entries_within_range(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_entries: usize,
    ) -> Result<Option<Vec<RowId>>> {
        if self.has_writes_for_table(t) {
            return Ok(None);
        }
        if limit == 0 || allowed.is_empty() || range.is_empty() {
            return Ok(Some(Vec::new()));
        }
        self.guarded(Some(t), || {
            let def = self.def_of(t)?;
            let pk_id = require_pk(def)?;
            let ix_range = range.to_index_range();
            let authority = self.reader_of(t);
            let mut cursor: Option<Key> = None;
            let mut chunk_size = limit.saturating_mul(8).clamp(256, 8192);
            let mut out: Vec<RowId> = Vec::with_capacity(limit.min(1024));
            let mut walked = 0usize;
            loop {
                self.check_cancel()?;
                let dir = if desc {
                    crate::table::ScanDir::Reverse
                } else {
                    crate::table::ScanDir::Forward
                };
                let chunk = authority.index_entries(
                    self.snapshot.read_ts,
                    pk_id,
                    &ix_range,
                    cursor.as_ref(),
                    dir,
                    chunk_size,
                )?;
                let read = chunk.entries.len();
                // When `chunk.more` is true the authority walked `chunk_size` keys (including
                // tombstones and invisible versions), so count them against `max_entries`.
                walked = walked.saturating_add(if chunk.more {
                    chunk_size.max(read)
                } else {
                    read
                });
                for (_, id) in &chunk.entries {
                    if allowed.contains(id.sequence) {
                        out.push(*id);
                        if out.len() == limit {
                            return Ok(Some(out));
                        }
                    }
                }
                if !chunk.more {
                    return Ok(Some(out));
                }
                if walked >= max_entries {
                    return Ok(None);
                }
                let Some(last) = chunk.last else {
                    return Ok(Some(out));
                };
                cursor = Some(last);
                chunk_size = chunk_size.saturating_mul(2).min(8192);
            }
        })
    }

    /// Reads up to `limit` visible primary-key entries of table `t` in `range` in ascending
    /// (`!rev`) or descending (`rev`) key order, with the transaction's write set overlaid.
    #[allow(clippy::type_complexity)]
    fn key_read_unguarded(
        &self,
        t: TableId,
        def: &rizzdb_core::TableDef,
        authority: &dyn TableReader,
        range: &KeyRange,
        rev: bool,
        limit: Option<usize>,
    ) -> Result<Vec<(Key, RowId, Option<Row>)>> {
        let pk_id = require_pk(def)?;
        if range.is_empty() || limit == Some(0) {
            return Ok(Vec::new());
        }
        let ix_range = range.to_index_range();
        let dir = if rev {
            crate::table::ScanDir::Reverse
        } else {
            crate::table::ScanDir::Forward
        };
        // The entries kept count against the query's memory pool while they are read.
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut committed = self.read_committed_index_entries(
            t,
            authority,
            pk_id,
            &ix_range,
            dir,
            limit,
            false,
            &mut budget,
            |key| Key::from_bytes(key.index_prefix()),
        )?;
        let before_own = committed.len();
        if self.state.overlay.has_table(t) {
            let mut iter = self.state.overlay.table_iter(t)?;
            let mut seen = 0usize;
            while let Some((id, op)) = iter.next_entry()? {
                seen += 1;
                if seen & 255 == 0 {
                    self.check_cancel()?;
                }
                if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) =
                    op.into_owned()
                    && let Some(key) = def.key_of(&row)
                    && range.contains(&key)
                {
                    let start = committed.len();
                    committed.push((key, id, Some(row)));
                    budget.grow(crate::chunked::key_entries_bytes(&committed[start..]))?;
                }
            }
        }
        if committed.len() != before_own {
            if rev {
                committed.sort_by(|a, b| b.0.cmp(&a.0));
            } else {
                committed.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        if let Some(n) = limit {
            committed.truncate(n);
        }
        Ok(committed)
    }

    /// Reads the primary-key entries in `range` selected by `keep`, with write-set overlay.
    #[allow(clippy::type_complexity)]
    fn key_keep_read_unguarded(
        &self,
        t: TableId,
        def: &rizzdb_core::TableDef,
        authority: &dyn TableReader,
        range: &KeyRange,
        keep: &crate::IndexKeep,
    ) -> Result<Vec<(Key, RowId, Option<Row>)>> {
        use crate::IndexKeep;
        let ties = |key: &Key, tie: &std::ops::Range<usize>| decode_pk_tie_prefix(t, def, key, tie);
        match keep {
            IndexKeep::All => self.key_read_unguarded(t, def, authority, range, false, None),
            IndexKeep::First { n: 0, .. } | IndexKeep::Last { n: 0, .. } => Ok(Vec::new()),
            IndexKeep::First { n, tie } => {
                if tie.start == 0 && tie.end == def.primary_key.len() {
                    return self.key_read_unguarded(t, def, authority, range, false, Some(*n));
                }
                let mut limit = n.saturating_add(1);
                loop {
                    self.check_cancel()?;
                    let mut read =
                        self.key_read_unguarded(t, def, authority, range, false, Some(limit))?;
                    if read.len() <= *n {
                        return Ok(read);
                    }
                    let at = ties(&read[*n - 1].0, tie)?;
                    let mut to = *n;
                    while to < read.len() && ties(&read[to].0, tie)? == at {
                        to += 1;
                    }
                    if to < read.len() || read.len() < limit {
                        read.truncate(to);
                        return Ok(read);
                    }
                    limit = limit.saturating_mul(2);
                }
            }
            IndexKeep::Last { n, tie } => {
                if tie.start == 0 && tie.end == def.primary_key.len() {
                    let mut read =
                        self.key_read_unguarded(t, def, authority, range, true, Some(*n))?;
                    read.reverse();
                    return Ok(read);
                }
                let mut limit = n.saturating_add(1);
                loop {
                    self.check_cancel()?;
                    let mut read =
                        self.key_read_unguarded(t, def, authority, range, true, Some(limit))?;
                    if read.len() <= *n {
                        read.reverse();
                        return Ok(read);
                    }
                    let at = ties(&read[*n - 1].0, tie)?;
                    let mut to = *n;
                    while to < read.len() && ties(&read[to].0, tie)? == at {
                        to += 1;
                    }
                    if to < read.len() || read.len() < limit {
                        read.truncate(to);
                        read.reverse();
                        return Ok(read);
                    }
                    limit = limit.saturating_mul(2);
                }
            }
        }
    }

    /// Reads the primary-key range entries selected by `keep` from the key tree and fetches only
    /// those rows' `columns`, returned as a batch in ascending `RowId` order with write-set
    /// overlay.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `SnapshotTooOld`, or a storage read error.
    pub fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &crate::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.scan_range_cursor(t, range, keep, columns)?
            .collect_batch()
    }

    /// [`Txn::scan_range_keep_columns`] as a [`crate::RowCursor`]: the kept entries are read
    /// now, their rows a bounded batch at a time, in `RowId` order.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `SnapshotTooOld`, `MemoryBudgetExceeded`,
    /// `Cancelled`, or a storage read error.
    pub fn scan_range_cursor<'t>(
        &'t self,
        t: TableId,
        range: &KeyRange,
        keep: &crate::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<crate::RowCursor<'t>> {
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            crate::chunked::column_positions(&def, columns, &[])?;
            let (ids, own) = if matches!(keep, crate::IndexKeep::All) && !self.wrote_table(t) {
                // No own entry to merge: the row ids alone, without the keys.
                (
                    self.key_range_ids_unguarded(&def, &*authority.reader, range)?,
                    Vec::new(),
                )
            } else {
                let read =
                    self.key_keep_read_unguarded(t, &def, &*authority.reader, range, keep)?;
                let mut budget = rizzdb_core::ReadBudget::new(self.statement());
                budget.grow(crate::chunked::key_entries_bytes(&read))?;
                crate::row_cursor::split_entries(read)
            };
            crate::RowCursor::open(self, t, def, columns, ids, own)
        })
    }

    /// Whether this transaction wrote a row of table `t`.
    fn wrote_table(&self, t: TableId) -> bool {
        self.has_writes_for_table(t)
    }

    /// The committed row ids of a primary-key range at the snapshot, in key order, read in
    /// work-batch chunks that poll cancellation and are charged to the query memory pool.
    fn key_range_ids_unguarded(
        &self,
        def: &rizzdb_core::TableDef,
        authority: &dyn TableReader,
        range: &KeyRange,
    ) -> Result<Vec<RowId>> {
        let pk_id = require_pk(def)?;
        let mut ids = Vec::new();
        if range.is_empty() {
            return Ok(ids);
        }
        let ix_range = range.to_index_range();
        let stmt = self.statement();
        let mut budget = rizzdb_core::ReadBudget::new(stmt.clone());
        let mut cursor = authority.index_range(
            self.snapshot.read_ts,
            pk_id,
            &ix_range,
            crate::table::Projection::Columns { def, columns: &[] },
            Some(&stmt),
        )?;
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(self.engine.work_batch())?;
            let crate::table::Fetched::Columns(b) = chunk.fetched else {
                unreachable!("a columns projection gives columns")
            };
            budget.grow(b.row_ids.len() * std::mem::size_of::<RowId>())?;
            ids.extend_from_slice(&b.row_ids);
            if !chunk.more {
                return Ok(ids);
            }
        }
    }

    /// Chunked early-stopping primary-key range scan with a row predicate and `ORDER BY … LIMIT`
    /// pushdown.
    ///
    /// Walks the key tree in ascending (`!desc`) or descending (`desc`) order in bounded chunks,
    /// applies an optional bitmap `prefilter`, evaluates `predicate` on `predicate_columns` first
    /// when named, fetches whole rows only for passing entries, and stops once `limit` matching
    /// rows and any trailing entries sharing the `tie` prefix at the cut have been collected.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or a storage read error.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_range_filter_limit(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&crate::BitmapScan>,
        predicate_columns: &[ColumnId],
        predicate: impl FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        if limit == 0 || range.is_empty() {
            return Ok(Vec::new());
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let full_pk = tie.start == 0 && tie.end == def.primary_key.len();
            self.range_filter_limit_rows(
                t,
                &def,
                &*authority.reader,
                range,
                desc,
                limit,
                full_pk,
                None,
                prefilter,
                predicate_columns,
                predicate,
                |cur_range, chunk_size| {
                    self.key_read_unguarded(
                        t,
                        &def,
                        &*authority.reader,
                        cur_range,
                        desc,
                        Some(chunk_size),
                    )
                },
                |key| decode_pk_tie_prefix(t, &def, key, tie),
            )
        })
    }

    /// Projected counterpart of [`Txn::scan_range_filter_limit`]: returns a `RowId`-ordered
    /// [`Batch`] containing only `output_columns`, skips row-store predicate fetches for clean
    /// committed bitmap hits when `prefilter_exact` is `true` (`ADR-0008`), and bounds remaining
    /// predicate fetches to sub-batches sized to `limit`.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or a storage read error.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_range_filter_limit_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<crate::Prefilter<'_>>,
        prefilter_exact: bool,
        predicate_columns: &[ColumnId],
        output_columns: &[ColumnId],
        predicate: impl FnMut(&Row) -> bool,
    ) -> Result<Batch> {
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let full_pk = tie.start == 0 && tie.end == def.primary_key.len();
            Ok(self
                .range_filter_limit_columns(
                    t,
                    &def,
                    &*authority.reader,
                    range,
                    desc,
                    limit,
                    full_pk,
                    prefilter,
                    prefilter_exact,
                    None,
                    predicate_columns,
                    output_columns,
                    predicate,
                    |cur_range, chunk_size| {
                        self.key_read_unguarded(
                            t,
                            &def,
                            &*authority.reader,
                            cur_range,
                            desc,
                            Some(chunk_size),
                        )
                    },
                    |key| decode_pk_tie_prefix(t, &def, key, tie),
                )?
                .expect("unbounded range filter limit never hits walk cap"))
        })
    }

    /// [`Txn::scan_range`] as one batch of `columns`, in the storage's key order: `None` when
    /// the transaction has writes to `t` (their overlay is on rows) or `t` is not
    /// column-primary: read [`Txn::scan_range`].
    /// The storage reads only those columns, typed where it holds them so.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`; a storage read error.
    pub fn scan_range_batch(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        if self.state.overlay.has_table(t) {
            return Ok(None);
        }
        let def = self
            .catalog_view()
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
        if def.storage == rizzdb_core::TableStorage::Reference {
            return Ok(None);
        }
        self.scan_range_columns(t, range, columns).map(Some)
    }

    /// **Measurement only:** [`Txn::scan_range`]'s committed rows projected to `columns` (the
    /// storage may
    /// decode only those slots of a stored row), in the storage's key order, as one batch.
    /// It measures the share of the row-image decode in a key range read (decision 6).
    ///
    /// # Errors
    ///
    /// `Unsupported` if the transaction has writes to `t` (no overlay is applied);
    /// `UnknownTable`, `UnknownColumnName`; a storage read error.
    #[doc(hidden)]
    pub fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if self.state.overlay.has_table(t) {
            return Err(Error::Unsupported {
                message: "scan_range_columns in a transaction that wrote the table".to_owned(),
            });
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let pk_id = require_pk(&def)?;
            crate::chunked::column_positions(&def, columns, &[])?;
            let mut out = Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            if range.is_empty() {
                return Ok(out);
            }
            let ix_range = range.to_index_range();
            let stmt = self.statement();
            let mut cursor = authority.reader.index_range(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                crate::table::Projection::Columns { def: &def, columns },
                Some(&stmt),
            )?;
            let mut budget = rizzdb_core::ReadBudget::new(stmt);
            loop {
                self.check_cancel()?;
                let chunk = cursor.next_chunk(self.engine.work_batch())?;
                if let crate::table::Fetched::Columns(b) = chunk.fetched {
                    if out.row_ids.is_empty() && !chunk.more {
                        return Ok(b);
                    }
                    budget.grow(rizzdb_core::query_memory::batch_bytes(&b))?;
                    let n = b.row_ids.len();
                    out.row_ids.extend_from_slice(&b.row_ids);
                    for (col, src) in out.columns.iter_mut().zip(&b.columns) {
                        col.append(src, 0..n);
                    }
                }
                if !chunk.more {
                    return Ok(out);
                }
            }
        })
    }

    /// At most `max` (≥ 1) committed rows of `t` with key in `range`, projected to `columns`, in
    /// key order (the storage decodes only those slots where it can), and whether rows may
    /// follow, read again after the last row's key: `None` when the transaction wrote `t`,
    /// whose own writes this read does not merge.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `Unsupported` for a keyless table, or a storage
    /// read error.
    pub fn key_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
        max: usize,
    ) -> Result<Option<(Batch, bool)>> {
        if self.wrote_table(t) {
            return Ok(None);
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let pk_id = require_pk(&def)?;
            crate::chunked::column_positions(&def, columns, &[])?;
            if range.is_empty() {
                let columns = columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect();
                return Ok(Some((
                    Batch {
                        row_ids: Vec::new(),
                        columns,
                    },
                    false,
                )));
            }
            let ix_range = range.to_index_range();
            let stmt = self.statement();
            let mut cursor = authority.reader.index_range(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                crate::table::Projection::Columns { def: &def, columns },
                Some(&stmt),
            )?;
            self.check_cancel()?;
            let chunk = cursor.next_chunk(max.max(1))?;
            self.pin.check_live()?;
            let batch = match chunk.fetched {
                crate::table::Fetched::Columns(b) => b,
                crate::table::Fetched::Rows(_) => {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "a column projection read rows".to_owned(),
                    });
                }
            };
            Ok(Some((batch, chunk.more)))
        })
    }
}
