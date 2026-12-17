//! A transaction's index read paths (one root per query, ADR-0008).

use std::collections::BTreeMap;

use rizzdb_core::{Batch, ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, Value};

use crate::table::{Projection, TableReader};
use crate::txn::{Txn, WriteOp, overlay};
use rizzdb_index::rep::LiveRoot;
use rizzdb_sync::sync::Ordering;

use super::IndexRoot;

/// Counts rows per code of `position` (its value or band), in code order (zero
/// counts never appear).
fn facets(rows: &[(RowId, Row)], position: &rizzdb_core::BitmapColumn) -> Vec<(Value, usize)> {
    let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
    for (_, row) in rows {
        let value = &row.values()[position.column.index()]; // slot: conformed or own rows
        *counts.entry(position.code_of(value)).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// The first of `wanted` (ascending) missing from `found` (ascending, a subsequence).
fn first_missing(wanted: &[RowId], found: impl Iterator<Item = RowId>) -> Option<RowId> {
    let mut found = found.peekable();
    for id in wanted {
        if found.next_if_eq(id).is_none() {
            return Some(*id);
        }
    }
    None
}

/// Two-way merge of committed and own rows by `RowId` (they never share an id).
fn merge_by_id(
    committed: Vec<(RowId, Row)>,
    own: impl Iterator<Item = (RowId, Row)>,
) -> Vec<(RowId, Row)> {
    let mut own = own.peekable();
    let mut out = Vec::with_capacity(committed.len());
    for (id, row) in committed {
        while let Some(o) = own.next_if(|(o, _)| *o < id) {
            out.push(o);
        }
        out.push((id, row));
    }
    out.extend(own);
    out
}

/// Merges own rows (their values pushed) into a committed batch by `RowId`.
pub(crate) fn merge_batch(
    committed: Batch,
    own: &[(RowId, &Row)],
    table: &rizzdb_core::TableDef,
    columns: &[ColumnId],
) -> Batch {
    if own.is_empty() {
        return committed;
    }
    let n = committed.len() + own.len();
    // Dictionary columns stay dictionary columns, so committed codes are copied.
    let mut out: Vec<rizzdb_core::Column> = columns
        .iter()
        .zip(&committed.columns)
        .map(|(c, src)| match src.data() {
            rizzdb_core::ColumnVec::Dict(d) => rizzdb_core::Column::typed(
                rizzdb_core::DataType::Text,
                rizzdb_core::ColumnVec::Dict(rizzdb_core::Dict::new(d.dict.clone())),
                Vec::with_capacity(n),
            ),
            _ => rizzdb_core::Column::with_capacity(table.columns[c.index()].data_type, n),
        })
        .collect();
    let mut row_ids = Vec::with_capacity(n);
    let mut own = own.iter().peekable();
    let push_own = |out: &mut Vec<rizzdb_core::Column>, row: &Row| {
        for (col, c) in out.iter_mut().zip(columns) {
            col.push(row.slot(table, *c));
        }
    };
    for (i, id) in committed.row_ids.iter().enumerate() {
        while let Some((o, row)) = own.next_if(|(o, _)| o < id) {
            push_own(&mut out, row);
            row_ids.push(*o);
        }
        for (col, src) in out.iter_mut().zip(&committed.columns) {
            col.push_from(src, i);
        }
        row_ids.push(*id);
    }
    for (o, row) in own {
        push_own(&mut out, row);
        row_ids.push(*o);
    }
    Batch {
        row_ids,
        columns: out,
    }
}

/// Why an index of these reads has a first bitmap position: every read resolves it through
/// `Txn::index_query`, which refuses an ordered index.
const BITMAP: &str = "a bitmap index: index_query refuses an ordered index";

/// Index read paths of [`Txn`] (one root per query).
impl Txn<'_> {
    /// Resolves and validates an index query: index in the snapshot's catalog, then the value
    /// type (`Null` is a mismatch). The scan references perform the same checks.
    fn index_query(&self, i: IndexId, value: Option<&Value>) -> Result<IndexDef> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        let def = store.catalog.index_def(ver, i)?.clone();
        // The bitmap reads refuse an ordered index (its reads are `index_range`).
        if def.is_ordered() || def.is_fulltext() || def.is_json_bitmap() {
            return Err(Error::Unsupported {
                message: format!("index {:?} is not a scalar bitmap index", def.name),
            });
        }
        if let Some(value) = value {
            let table = store.catalog.table_def(ver, def.table)?;
            // A banded position is read by band number (`Int64`, 0..=len).
            let admitted = match &def.bitmap_positions().first().expect(BITMAP).bands {
                Some(b) => matches!(value, Value::Int64(n)
                    if usize::try_from(*n).is_ok_and(|n| n <= b.len())),
                None => table.columns[def.bitmap_column().expect(BITMAP).column.index()]
                    .data_type
                    .admits(value),
            };
            if !admitted {
                return Err(Error::TypeMismatch {
                    column: def.bitmap_column().expect(BITMAP).column,
                });
            }
        }
        Ok(def)
    }

    /// Loads one root covering `read_ts` (ADR-0008: atomic capture; bitmaps and D of the same
    /// commit). The forced path: while the index is being rebuilt after a failure, waits up to
    /// `EngineConfig::reattach_wait` for the re-attach, else `NotCovered` at once; `Closed`
    /// when the engine closes during the wait.
    pub(crate) fn index_capture(&self, def: &IndexDef, wait: bool) -> Result<LiveRoot<IndexRoot>> {
        let ts = self.snapshot.read_ts;
        // Staged indexes have virtual IndexIds and no engine-level IndexShared yet.
        if self.is_staged_index(def.id) {
            return Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage: None,
            });
        }
        // ADR-0030 decision 7: a dropped index (committed or staged in this txn) is `NotCovered`.
        if self
            .catalog_view()
            .catalog
            .index_dropped(self.effective_catalog_version(), def.id)
        {
            return Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage: None,
            });
        }
        let shared = self.engine.index_state(def.id).ok_or(Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage: None,
        })?;
        let closed = || self.engine.close.is_closed();
        let covered = if wait {
            shared.rep.covered_or_wait(
                &self.engine.locks,
                ts,
                self.engine.clock(),
                self.engine.config.reattach_wait,
                &closed,
            )
        } else {
            shared.rep.covered(&self.engine.locks, ts)
        };
        // A forced query waiting for a re-attach at the close returns `Closed` (no
        // task re-attaches it any more).
        if wait && covered.is_err() && closed() {
            return Err(Error::Closed);
        }
        covered.map_err(|coverage| Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage,
        })
    }

    /// Committed rows holding `value` at `read_ts`, ascending, without the rows this
    /// transaction wrote: candidates outside the dirty set
    /// are exact; dirty ones are rechecked against the authority.
    fn committed_matches(
        &self,
        def: &IndexDef,
        captured: &IndexRoot,
        value: &Value,
        authority: &dyn TableReader,
    ) -> Result<Vec<RowId>> {
        let Some(bits) = captured.position(0).bitmaps.get(value) else {
            self.count_index_scan(0, 0, 0);
            return Ok(Vec::new());
        };
        // Candidates in bitmap order (ascending); the dirty ones are rechecked with one
        // `multi_get` of the indexed column.
        let mut candidates = Vec::with_capacity(usize::try_from(bits.len()).unwrap_or(0));
        let mut dirty = Vec::new();
        for seq in bits.iter() {
            let id = RowId::new(seq);
            if self.writes.contains_key(&(def.table, id)) {
                continue; // the own write wins
            }
            let is_dirty = captured.position(0).dirty.contains(seq);
            if is_dirty {
                dirty.push(id);
            }
            candidates.push((id, is_dirty));
        }
        let matching = self.dirty_matches(authority, def, &dirty, value)?;
        let rechecked = dirty.len();
        let false_positives = rechecked - matching.len();
        let ids: Vec<RowId> = candidates
            .into_iter()
            .filter(|(id, is_dirty)| !is_dirty || matching.binary_search(id).is_ok())
            .map(|(id, _)| id)
            .collect();
        self.count_index_scan(
            usize::try_from(bits.len()).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(ids)
    }

    /// Of the dirty candidates `ids` (ascending), those whose committed row holds `value` in
    /// the indexed column at `read_ts`: one `multi_get` of that column, conformed to
    /// the snapshot's definition (`Row::slot`).
    fn dirty_matches(
        &self,
        authority: &dyn TableReader,
        def: &IndexDef,
        ids: &[RowId],
        value: &Value,
    ) -> Result<Vec<RowId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let table = self.table_def_unguarded(def.table)?;
        let fetched = authority.multi_get(
            self.snapshot.read_ts,
            ids,
            Projection::Columns {
                def: &table,
                columns: &[def.bitmap_column().expect(BITMAP).column],
            },
        )?;
        let batch = fetched.into_batch().expect("a projected read");
        // Compared by code (band) at the position.
        let position = def.bitmap_positions().first().expect(BITMAP);
        Ok(batch
            .row_ids
            .iter()
            .enumerate()
            .filter(|(j, _)| position.code_of(&batch.columns[0].get(*j)) == *value)
            .map(|(_, id)| *id)
            .collect())
    }

    pub(crate) fn count_index_scan(
        &self,
        candidates: usize,
        rechecked: usize,
        false_positives: usize,
    ) {
        let stats = &self.engine.reps.index_stats;
        stats.index_scans.fetch_add(1, Ordering::Relaxed);
        stats.candidates.fetch_add(candidates, Ordering::Relaxed);
        stats.rechecked.fetch_add(rechecked, Ordering::Relaxed);
        stats
            .false_positives
            .fetch_add(false_positives, Ordering::Relaxed);
    }

    /// The transaction's own inserted and updated rows of `def`'s table whose code at its
    /// position is `value` (or the band of a banded position), in `RowId` order.
    fn own_matches(&self, def: &IndexDef, value: &Value) -> Vec<(RowId, &Row)> {
        let table = def.table;
        let position = def.bitmap_positions().first().expect(BITMAP);
        let column = position.column.index();
        self.writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
            .filter_map(|((_, id), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)
                    // slot: own rows have the snapshot's slot count
                    if position.code_of(&row.values()[column]) == *value =>
                {
                    Some((*id, row))
                }
                _ => None,
            })
            .collect()
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR-0008); `NotCovered` if the index cannot answer this snapshot.
    /// `wait`: a forced query waits for a re-attach after a failure (`reattach_wait`); the
    /// automatic planner does not.
    pub(crate) fn index_lookup_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        wait: bool,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def, wait)?;
        let ts = self.snapshot.read_ts;
        let authority = self.reader_of(def.table);
        let conform = self.conformer(def.table)?;
        let ids = self.committed_matches(&def, &captured, value, &*authority)?;
        // One `multi_get` of the exact ids; each must be visible.
        let fetched = authority.multi_get(ts, &ids, Projection::Rows)?.into_rows();
        if let Some(missing) = first_missing(&ids, fetched.iter().map(|(id, _, _)| *id)) {
            return Err(self.missing_index_row(missing).expect_err("never a row"));
        }
        let committed: Vec<(RowId, Row)> = fetched
            .into_iter()
            .map(|(id, _, row)| (id, conform.row(row)))
            .collect();
        let own = self.own_matches(&def, value);
        Ok(merge_by_id(
            committed,
            own.into_iter().map(|(id, r)| (id, r.clone())),
        ))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this
    /// order): values come from the table's store (no projection fetch source); no row is
    /// cloned.
    pub(crate) fn index_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
        wait: bool,
    ) -> Result<Batch> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def, wait)?;
        let table = self.table_def(def.table)?;
        let authority = self.reader_of(def.table);
        let ids = self.committed_matches(&def, &captured, value, &*authority)?;
        // No columns: the exact ids are the answer.
        let committed = self.fetch_from_store(&*authority, &table, &ids, columns)?;
        debug_assert_eq!(committed.row_ids, ids);
        let own = self.own_matches(&def, value);
        Ok(merge_batch(committed, &own, &table, columns))
    }

    /// Values of `ids` (visible at `read_ts`) from the authority, typed.
    pub(crate) fn fetch_from_store(
        &self,
        authority: &dyn TableReader,
        table: &rizzdb_core::TableDef,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if columns.is_empty() {
            return Ok(Batch {
                row_ids: ids.to_vec(),
                columns: Vec::new(),
            });
        }
        self.engine
            .reps
            .index_stats
            .store_fetches
            .fetch_add(1, Ordering::Relaxed);
        // Projected `multi_get`s of at most a work batch each (the storage may decode only
        // `columns`), polling cancellation and charging the query's memory pool between them.
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut out: Option<Batch> = None;
        for part in ids.chunks(self.engine.work_batch().max(1)) {
            budget.grow(0)?;
            let batch = authority
                .multi_get(
                    self.snapshot.read_ts,
                    part,
                    Projection::Columns {
                        def: table,
                        columns,
                    },
                )?
                .into_batch()
                .expect("a projected read");
            if let Some(missing) = first_missing(part, batch.row_ids.iter().copied()) {
                return Err(self.missing_index_row(missing).expect_err("never a row"));
            }
            match &mut out {
                None => out = Some(batch),
                Some(dst) => {
                    budget.grow(rizzdb_core::query_memory::batch_bytes(&batch))?;
                    let n = batch.row_ids.len();
                    dst.row_ids.extend_from_slice(&batch.row_ids);
                    for (col, src) in dst.columns.iter_mut().zip(&batch.columns) {
                        col.append(src, 0..n);
                    }
                }
            }
        }
        Ok(out.unwrap_or_else(|| Batch {
            row_ids: Vec::new(),
            columns: columns
                .iter()
                .map(|c| rizzdb_core::Column::empty(table.columns[c.index()].data_type))
                .collect(),
        }))
    }

    /// Fetches the visible rows among `ids` at the transaction's snapshot with its write set
    /// overlaid, projected to `columns`, in ascending `RowId` order. Missing/deleted rows are
    /// skipped.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownTable` or storage read errors.
    pub fn fetch_rows_columns(
        &self,
        table: rizzdb_core::TableId,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.guarded(Some(table), || {
            let def = self.table_def_unguarded(table)?;
            if ids.is_empty() {
                return Ok(Batch {
                    row_ids: Vec::new(),
                    columns: columns
                        .iter()
                        .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                        .collect(),
                });
            }
            let mut sorted: Vec<RowId> = ids.to_vec();
            sorted.sort_unstable();
            sorted.dedup();
            let mut committed_ids = Vec::with_capacity(sorted.len());
            let mut own: Vec<(RowId, &Row)> = Vec::new();
            for id in sorted {
                match self.writes.get(&(table, id)) {
                    Some(
                        crate::txn::WriteOp::Insert(row)
                        | crate::txn::WriteOp::Update(row, _)
                        | crate::txn::WriteOp::Patch(row, ..),
                    ) => own.push((id, row)),
                    Some(crate::txn::WriteOp::Delete(..) | crate::txn::WriteOp::Cancelled) => {}
                    None => committed_ids.push(id),
                }
            }
            let committed = if committed_ids.is_empty() {
                Batch {
                    row_ids: Vec::new(),
                    columns: columns
                        .iter()
                        .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                        .collect(),
                }
            } else {
                self.reader_of(table)
                    .multi_get(
                        self.snapshot.read_ts,
                        &committed_ids,
                        Projection::Columns { def: &def, columns },
                    )?
                    .into_batch()
                    .expect("a projected read")
            };
            Ok(merge_batch(committed, &own, &def, columns))
        })
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the bitmap index: cardinalities for clean rows,
    /// rechecks for dirty ones, then the transaction's own writes.
    pub(crate) fn facet_counts_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let captured = self.index_capture(&def, true)?;
        let ts = self.snapshot.read_ts;
        let authority = self.reader_of(def.table);
        let table = self.table_def_unguarded(def.table)?;
        let mut counts: BTreeMap<Value, i64> = BTreeMap::new();
        let (mut candidates, mut rechecked, mut false_positives) = (0u64, 0, 0);
        for (value, bits) in captured.position(0).bitmaps.iter() {
            candidates += bits.len();
            let mut n = i64::try_from(bits.len() - bits.and_len(&captured.position(0).dirty))
                .expect("fits");
            // The dirty candidates (ascending) rechecked with one `multi_get`.
            let dirty: Vec<RowId> = bits
                .iter_and(&captured.position(0).dirty)
                .map(RowId::new)
                .collect();
            let matching = self.dirty_matches(&*authority, &def, &dirty, value)?.len();
            rechecked += dirty.len();
            false_positives += dirty.len() - matching;
            n += i64::try_from(matching).expect("fits");
            *counts.entry(value.clone()).or_default() += n;
        }
        // The committed versions the write set replaces, with one `multi_get` (write-set
        // order is ascending `RowId`).
        let own: Vec<(RowId, &WriteOp)> = self
            .writes
            .range((def.table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == def.table)
            .map(|((_, id), op)| (*id, op))
            .collect();
        let own_ids: Vec<RowId> = own.iter().map(|(id, _)| *id).collect();
        let replaced = authority
            .multi_get(
                ts,
                &own_ids,
                Projection::Columns {
                    def: &table,
                    columns: &[def.bitmap_column().expect(BITMAP).column],
                },
            )?
            .into_batch()
            .expect("a projected read");
        // Count by code (band) at the position.
        let position = def.bitmap_positions().first().expect(BITMAP);
        for j in 0..replaced.row_ids.len() {
            *counts
                .entry(position.code_of(&replaced.columns[0].get(j)))
                .or_default() -= 1;
        }
        for (_, op) in own {
            if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) = op {
                // slot: own rows have the snapshot's slot count
                let value = position.code_of(&row.values()[position.column.index()]);
                *counts.entry(value).or_default() += 1;
            }
        }
        self.count_index_scan(
            usize::try_from(candidates).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(counts
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(v, n)| (v, usize::try_from(n).expect("positive")))
            .collect())
    }

    /// The index lookup computed from the row store: the reference and fallback path.
    pub(crate) fn lookup_by_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let position = def.bitmap_positions().first().expect(BITMAP).clone();
        let column = position.column.index();
        // Filter by code (band) at the position.
        let committed: Vec<(RowId, Row)> = self
            .scan_committed(&*self.reader_of(def.table), def.table)?
            .into_iter()
            .filter(|(_, row)| position.code_of(&row.values()[column]) == *value) // slot: conformed
            .collect();
        Ok(overlay(committed, &self.writes, def.table, |row| {
            // slot: own rows have the snapshot's slot count
            position.code_of(&row.values()[column]) == *value
        }))
    }

    /// The facet counts computed from the row store: the reference and fallback path.
    pub(crate) fn facets_by_scan_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let committed = self.scan_committed(&*self.reader_of(def.table), def.table)?;
        let rows = overlay(committed, &self.writes, def.table, |_| true);
        Ok(facets(&rows, def.bitmap_positions().first().expect(BITMAP)))
    }
}
