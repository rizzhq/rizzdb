//! Ordered secondary indexes on the write path (ADR-0029 decisions 4–5; the ordered core,
//! without the engine): the key encoding of an index's entries
//! (`OrderedIx`), a transaction's index bookkeeping, the uniqueness probe's inputs, and the
//! deltas and tuples a commit carries (`IndexDelta`, `replay_deltas`).

use rizzdb_core::FxMap;
use std::collections::BTreeMap;

use rizzdb_core::{
    ColumnId, IndexColumn, IndexDef, IndexExpr, IndexId, IndexKey, IndexKind, Key, Result, Row,
    RowId, TableDef, TableId, Value,
};

pub use rizzdb_core::IndexDelta;

/// An ordered index of a written table, as the write path encodes it (`ADR-0029`, `docs/internals/indexes-and-segments.md`).
#[derive(Clone, Debug)]
pub struct OrderedIx {
    /// The index.
    pub id: IndexId,
    /// Whether it is unique.
    pub unique: bool,
    keys: Vec<IndexKey>,
    predicate: Option<IndexExpr>,
    referenced_columns: Vec<ColumnId>,
    plain_full_columns: Option<Vec<ColumnId>>,
    cols: Vec<IndexColumn>,
    table_col_types: Vec<rizzdb_core::DataType>,
}

impl OrderedIx {
    /// Index `def` over `table`.
    ///
    /// # Panics
    ///
    /// Panics for a non-ordered index.
    pub fn new(def: &IndexDef, table: &TableDef) -> Self {
        let IndexKind::Ordered {
            keys,
            unique,
            predicate,
            ..
        } = &def.kind
        else {
            panic!("engine bug: index {} is not ordered", def.id)
        };
        let referenced_columns = def.referenced_columns();
        let plain_full_columns = def.plain_full_ordered_columns();
        let table_col_types = table.columns.iter().map(|c| c.data_type).collect();
        Self {
            id: def.id,
            unique: *unique,
            keys: keys.clone(),
            predicate: predicate.clone(),
            referenced_columns,
            plain_full_columns,
            cols: def.ordered_index_columns(table),
            table_col_types,
        }
    }

    /// Whether this ordered index has a partial `WHERE` predicate (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn is_partial(&self) -> bool {
        self.predicate.is_some()
    }

    /// Whether this ordered index has at least one expression key (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn has_expressions(&self) -> bool {
        self.keys.iter().any(IndexKey::is_expr)
    }

    /// The index's key elements, in index order.
    #[must_use]
    pub fn keys(&self) -> &[IndexKey] {
        &self.keys
    }

    /// The index's optional partial predicate.
    #[must_use]
    pub fn predicate(&self) -> Option<&IndexExpr> {
        self.predicate.as_ref()
    }

    /// Unique sorted list of every column read by this index (plain keys, key expressions, and
    /// any partial predicate).
    #[must_use]
    pub fn referenced_columns(&self) -> &[ColumnId] {
        &self.referenced_columns
    }

    /// Plain key columns in index order if this index is non-partial and has no expression keys.
    #[must_use]
    pub fn plain_full_columns(&self) -> Option<&[ColumnId]> {
        self.plain_full_columns.as_deref()
    }

    /// Evaluates the index's partial predicate (first) and key tuple over a conformed row slice
    /// indexed by `ColumnId::index()` (`docs/internals/indexes-and-segments.md`). Returns `Ok(None)` when excluded by a partial
    /// predicate.
    pub fn eval_slice(&self, row: &[Value]) -> Result<Option<Vec<Value>>> {
        rizzdb_funcs::index_eval::eval_index_tuple_with_types(
            &self.keys,
            self.predicate.as_ref(),
            row,
            &self.table_col_types,
        )
    }

    /// Evaluates the index's partial predicate (first) and key tuple for `row` (`docs/internals/indexes-and-segments.md`).
    /// Returns `Ok(None)` when excluded by a partial predicate.
    pub fn eval_tuple(&self, def: &TableDef, row: &Row) -> Result<Option<Vec<Value>>> {
        if let Some(cols) = &self.plain_full_columns {
            return Ok(Some(
                cols.iter().map(|c| row.slot(def, *c).clone()).collect(),
            ));
        }
        let values = row.values();
        if values.len() == def.columns.len() {
            self.eval_slice(values)
        } else {
            let conformed: Vec<Value> = (0..def.columns.len())
                .map(|i| row.slot(def, ColumnId::new(i as u16)).clone())
                .collect();
            self.eval_slice(&conformed)
        }
    }

    /// Evaluates `row` and returns `(prefix_key, has_null)` if included by any partial predicate,
    /// or `Ok(None)` when excluded (`docs/internals/indexes-and-segments.md`).
    pub fn eval_prefix(&self, def: &TableDef, row: &Row) -> Result<Option<(Key, bool)>> {
        let Some(tuple) = self.eval_tuple(def, row)? else {
            return Ok(None);
        };
        let null = tuple.iter().any(|v| matches!(v, Value::Null));
        let key = Key::encode_index_prefix(&self.cols, &tuple)?;
        Ok(Some((key, null)))
    }

    /// Evaluates `row` and returns `(entry_key, prefix_key, has_null)` if included by any partial
    /// predicate, or `Ok(None)` when excluded (`docs/internals/indexes-and-segments.md`).
    pub fn eval_entry_and_prefix(
        &self,
        def: &TableDef,
        row: &Row,
        id: RowId,
    ) -> Result<Option<(Key, Key, bool)>> {
        let Some(tuple) = self.eval_tuple(def, row)? else {
            return Ok(None);
        };
        let null = tuple.iter().any(|v| matches!(v, Value::Null));
        let prefix = Key::encode_index_prefix(&self.cols, &tuple)?;
        let entry = Key::encode_index(&self.cols, &tuple, id)?;
        Ok(Some((entry, prefix, null)))
    }

    /// The index's columns as its entries encode them.
    pub fn cols(&self) -> &[IndexColumn] {
        &self.cols
    }

    /// The tuple and row of entry `key`; `None` unless it is one of this index's entries.
    pub fn decode(&self, key: &Key) -> Option<(Vec<Value>, RowId)> {
        key.decode_index(&self.cols)
    }

    /// Decodes entry `key` for `index`, failing closed with [`rizzdb_core::Error::StorageCorrupted`]
    /// if `key` is not a valid encoded entry of this index.
    pub fn decode_checked(&self, index: IndexId, key: &Key) -> Result<(Vec<Value>, RowId)> {
        self.decode(key).ok_or_else(|| {
            rizzdb_core::Error::storage_corrupted(
                format!("index {index}"),
                0,
                "an undecodable ordered-index entry".to_owned(),
            )
        })
    }

    /// The entry of a row with `tuple` and row id `id`.
    pub fn entry_of(&self, tuple: &[Value], id: RowId) -> Key {
        Key::encode_index(&self.cols, tuple, id).expect("a checked row encodes")
    }

    /// Evaluates `row` and encodes its entry for row id `id`, or `Ok(None)` when excluded by a
    /// partial predicate (`docs/internals/indexes-and-segments.md`).
    pub fn eval_entry(&self, def: &TableDef, row: &Row, id: RowId) -> Result<Option<Key>> {
        let Some(tuple) = self.eval_tuple(def, row)? else {
            return Ok(None);
        };
        Key::encode_index(&self.cols, &tuple, id).map(Some)
    }

    /// Whether entries of this ordered index carry a post-tuple, pre-`RowId` lossless trailer
    /// (`INTERVAL` or `INTERVAL[]`; `docs/internals/sql-and-types.md`).
    #[inline]
    pub fn has_lossless_trailer(&self) -> bool {
        Key::cols_have_lossless_trailer(&self.cols)
    }

    /// Whether any column of this ordered index is variable-length (`PhysicalType::Text` or
    /// `PhysicalType::Array`).
    ///
    /// Fixed-width ordered indexes (up to 16 columns × 24 bytes + markers + 8-byte suffix)
    /// are always well below [`rizzdb_core::MAX_ENCODED_KEY_BYTES`].
    #[inline]
    pub fn has_variable_key_column(&self) -> bool {
        self.cols.iter().any(|c| {
            matches!(
                c.data_type.physical(),
                rizzdb_core::PhysicalType::Text | rizzdb_core::PhysicalType::Array
            )
        })
    }

    /// Evaluates predicate and expressions (skipping excluded rows) and rejects any included row
    /// whose encoded entry would exceed [`rizzdb_core::MAX_ENCODED_KEY_BYTES`] (`docs/internals/storage-and-wal.md`,
    /// `docs/internals/indexes-and-segments.md`).
    pub fn check_row_key_len(&self, def: &TableDef, row: &Row) -> Result<()> {
        if !self.has_variable_key_column() && !self.is_partial() && !self.has_expressions() {
            return Ok(());
        }
        let Some(tuple) = self.eval_tuple(def, row)? else {
            return Ok(());
        };
        if self.has_variable_key_column() {
            Key::check_index_entry_len(&self.cols, &tuple)?;
        }
        Ok(())
    }
}

/// A superseded committed version's entry of one ordered index (`docs/internals/indexes-and-segments.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldEntry {
    /// The index.
    pub index: IndexId,
    /// `Some((entry_key, sort_prefix, has_null))` when the committed version satisfied the index
    /// predicate, or `None` when excluded by a partial predicate.
    pub(crate) entry: Option<(Key, Key, bool)>,
}

impl OldEntry {
    /// Approximate heap bytes retained by this old-entry record.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        self.entry.as_ref().map_or(32, |(e, p, _)| {
            64usize
                .saturating_add(e.as_bytes().len())
                .saturating_add(p.as_bytes().len())
        })
    }

    /// The entry key if the committed version produced an entry.
    fn key(&self) -> Option<&Key> {
        self.entry.as_ref().map(|(e, _, _)| e)
    }

    /// The entry's sort-key tuple prefix if the committed version produced a non-NULL entry.
    fn non_null_prefix(&self) -> Option<Key> {
        self.entry
            .as_ref()
            .filter(|(_, _, null)| !null)
            .map(|(_, p, _)| p.clone())
    }
}

/// What a write's index check found, applied to the bookkeeping once the write is buffered.
#[derive(Debug, Default)]
pub struct IndexWrite {
    /// The committed version's entries (first touch of a committed row only).
    pub old: Option<Vec<OldEntry>>,
    /// Per unique index probed, whether the index was complete when the probe ran.
    pub probes: Vec<(IndexId, bool)>,
    /// The after-image's non-NULL unique tuples (empty for a delete).
    pub tuples: Vec<(IndexId, Key)>,
}

/// A unique-index tuple a write takes (ADR-0029 decision 4): checked against the
/// recent-change table at commit.
#[derive(Clone, Debug)]
pub struct Taken {
    /// The table.
    pub table: TableId,
    /// The row that takes it.
    pub row: RowId,
    /// The unique index.
    pub index: IndexId,
    /// The tuple's key prefix.
    pub prefix: Key,
}

/// Reversible per-row ordered-index mutation for transaction savepoint rollback.
#[derive(Clone, Debug)]
struct IndexUndo {
    table: TableId,
    id: RowId,
    /// `Some(prev)` when `self.old` was modified for `(table, id)` (`None` means `self.old` was
    /// untouched by this mutation).
    old: Option<Option<Vec<OldEntry>>>,
    prev_tuples: Option<Vec<(IndexId, Key)>>,
    prev_probes: Option<Vec<(IndexId, bool)>>,
}

/// A transaction's ordered-index bookkeeping (empty for transactions that write no table with
/// ordered indexes).
#[derive(Clone, Debug, Default)]
pub struct TxnIndexes {
    old: BTreeMap<(TableId, RowId), Vec<OldEntry>>,
    own: FxMap<(TableId, IndexId, Key), RowId>,
    tuples_of: FxMap<(TableId, RowId), Vec<(IndexId, Key)>>,
    probes: FxMap<(TableId, RowId), Vec<(IndexId, bool)>>,
    undo: Vec<IndexUndo>,
}

impl TxnIndexes {
    /// Remaps every staged [`TableId`] and [`IndexId`] stored inside `self` to its dense committed
    /// ID at the start of `commit_with_ddl` (`ADR-0060`).
    pub fn remap_staged_ids(&mut self, base_table_count: u32, base_index_count: u32) -> Option<()> {
        let map_t = |t: TableId| t.remap_staged(base_table_count);
        let map_i = |i: IndexId| i.remap_staged(base_index_count);

        let mut new_old = BTreeMap::new();
        for ((t, r), mut entries) in std::mem::take(&mut self.old) {
            for e in &mut entries {
                e.index = map_i(e.index)?;
            }
            new_old.insert((map_t(t)?, r), entries);
        }
        self.old = new_old;

        let mut new_own = FxMap::with_capacity(self.own.len());
        for ((t, i, k), r) in std::mem::take(&mut self.own) {
            new_own.insert((map_t(t)?, map_i(i)?, k), r);
        }
        self.own = new_own;

        let mut new_tuples = FxMap::with_capacity(self.tuples_of.len());
        for ((t, r), mut pairs) in std::mem::take(&mut self.tuples_of) {
            for (i, _) in &mut pairs {
                *i = map_i(*i)?;
            }
            new_tuples.insert((map_t(t)?, r), pairs);
        }
        self.tuples_of = new_tuples;

        let mut new_probes = FxMap::with_capacity(self.probes.len());
        for ((t, r), mut pairs) in std::mem::take(&mut self.probes) {
            for (i, _) in &mut pairs {
                *i = map_i(*i)?;
            }
            new_probes.insert((map_t(t)?, r), pairs);
        }
        self.probes = new_probes;

        for u in &mut self.undo {
            u.table = map_t(u.table)?;
            if let Some(Some(entries)) = &mut u.old {
                for e in entries {
                    e.index = map_i(e.index)?;
                }
            }
            if let Some(pairs) = &mut u.prev_tuples {
                for (i, _) in pairs {
                    *i = map_i(*i)?;
                }
            }
            if let Some(pairs) = &mut u.prev_probes {
                for (i, _) in pairs {
                    *i = map_i(*i)?;
                }
            }
        }
        Some(())
    }

    /// The own row other than `except` holding unique tuple `prefix` of `index`.
    pub fn own_holder(
        &self,
        table: TableId,
        index: IndexId,
        prefix: &Key,
        except: Option<RowId>,
    ) -> Option<RowId> {
        self.own
            .get(&(table, index, prefix.clone()))
            .copied()
            .filter(|r| Some(*r) != except)
    }

    /// Current length of the index undo log, used as a savepoint mark.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Discards all accumulated undo entries once no savepoint remains active.
    pub fn clear_undo(&mut self) {
        self.undo.clear();
        if self.undo.capacity() > 4096 {
            self.undo.shrink_to(4096);
        }
    }

    /// Approximate heap bytes currently held by this transaction's buffered index state.
    pub fn approx_bytes(&self) -> usize {
        self.old
            .len()
            .saturating_mul(128)
            .saturating_add(self.own.len().saturating_mul(96))
            .saturating_add(self.tuples_of.len().saturating_mul(96))
            .saturating_add(self.probes.len().saturating_mul(64))
            .saturating_add(self.undo.len().saturating_mul(128))
    }

    /// Applies a buffered write's check: old entries at first touch (never overwritten), the
    /// row's own tuples replaced, its probes replaced.
    pub fn record(&mut self, table: TableId, id: RowId, w: IndexWrite) {
        self.record_with_undo(table, id, w, false);
    }

    /// Like [`TxnIndexes::record`], appending a reversible undo entry when `record_undo` is true.
    pub fn record_with_undo(
        &mut self,
        table: TableId,
        id: RowId,
        w: IndexWrite,
        record_undo: bool,
    ) {
        // Fast path for tables with no ordered indexes: nothing incoming and nothing stored.
        if w.old.is_none()
            && w.tuples.is_empty()
            && w.probes.is_empty()
            && !self.tuples_of.contains_key(&(table, id))
            && !self.probes.contains_key(&(table, id))
        {
            return;
        }
        let old_changed = if let Some(old) = w.old {
            use std::collections::btree_map::Entry;
            match self.old.entry((table, id)) {
                Entry::Vacant(e) => {
                    e.insert(old);
                    Some(None)
                }
                Entry::Occupied(mut e) => {
                    let mut missing: Vec<OldEntry> = old
                        .into_iter()
                        .filter(|cand| !e.get().iter().any(|ex| ex.index == cand.index))
                        .collect();
                    if missing.is_empty() {
                        None
                    } else {
                        let prev = e.get().clone();
                        e.get_mut().append(&mut missing);
                        Some(Some(prev))
                    }
                }
            }
        } else {
            None
        };
        let prev_tuples = self.tuples_of.remove(&(table, id));
        if let Some(prev) = &prev_tuples {
            for (index, key) in prev {
                self.own.remove(&(table, *index, key.clone()));
            }
        }
        for (index, key) in &w.tuples {
            self.own.insert((table, *index, key.clone()), id);
        }
        if !w.tuples.is_empty() {
            self.tuples_of.insert((table, id), w.tuples);
        }
        let prev_probes = if w.probes.is_empty() {
            self.probes.remove(&(table, id))
        } else {
            self.probes.insert((table, id), w.probes)
        };
        if record_undo {
            self.undo.push(IndexUndo {
                table,
                id,
                old: old_changed,
                prev_tuples,
                prev_probes,
            });
        }
    }

    /// Like [`TxnIndexes::record_with_undo`], but replaces `tuples_of`/`own` and `probes` only
    /// for indexes listed in `touched`, preserving buffered state for untouched secondary indexes
    /// on partial-column `WriteOp::Patch` updates.
    pub fn record_subset_with_undo(
        &mut self,
        table: TableId,
        id: RowId,
        touched: &[IndexId],
        w: IndexWrite,
        record_undo: bool,
    ) {
        if touched.is_empty() && w.old.is_none() && w.tuples.is_empty() && w.probes.is_empty() {
            return;
        }
        let old_changed = if let Some(old) = w.old {
            use std::collections::btree_map::Entry;
            match self.old.entry((table, id)) {
                Entry::Vacant(e) => {
                    e.insert(old);
                    Some(None)
                }
                Entry::Occupied(mut e) => {
                    let mut missing: Vec<OldEntry> = old
                        .into_iter()
                        .filter(|cand| !e.get().iter().any(|ex| ex.index == cand.index))
                        .collect();
                    if missing.is_empty() {
                        None
                    } else {
                        let prev = e.get().clone();
                        e.get_mut().append(&mut missing);
                        Some(Some(prev))
                    }
                }
            }
        } else {
            None
        };
        let prev_tuples = self.tuples_of.get(&(table, id)).cloned();
        let mut next_tuples = prev_tuples.clone().unwrap_or_default();
        next_tuples.retain(|(index, key)| {
            if touched.contains(index) {
                self.own.remove(&(table, *index, key.clone()));
                false
            } else {
                true
            }
        });
        for (index, key) in w.tuples {
            self.own.insert((table, index, key.clone()), id);
            next_tuples.push((index, key));
        }
        if next_tuples.is_empty() {
            self.tuples_of.remove(&(table, id));
        } else {
            self.tuples_of.insert((table, id), next_tuples);
        }
        let prev_probes = self.probes.get(&(table, id)).cloned();
        let mut next_probes = prev_probes.clone().unwrap_or_default();
        next_probes.retain(|(index, _)| !touched.contains(index));
        next_probes.extend(w.probes);
        if next_probes.is_empty() {
            self.probes.remove(&(table, id));
        } else {
            self.probes.insert((table, id), next_probes);
        }
        if record_undo {
            self.undo.push(IndexUndo {
                table,
                id,
                old: old_changed,
                prev_tuples,
                prev_probes,
            });
        }
    }

    /// Merges committed pre-image [`OldEntry`] records for newly staged ordered indexes into
    /// `(table, id)` without altering existing tuples or probes, appending a reversible undo
    /// entry when `record_undo` is true.
    pub fn merge_old_entries_with_undo(
        &mut self,
        table: TableId,
        id: RowId,
        entries: Vec<OldEntry>,
        record_undo: bool,
    ) {
        if entries.is_empty() {
            return;
        }
        use std::collections::btree_map::Entry;
        let old_changed = match self.old.entry((table, id)) {
            Entry::Vacant(e) => {
                e.insert(entries);
                Some(None)
            }
            Entry::Occupied(mut e) => {
                let mut missing: Vec<OldEntry> = entries
                    .into_iter()
                    .filter(|cand| !e.get().iter().any(|ex| ex.index == cand.index))
                    .collect();
                if missing.is_empty() {
                    return;
                }
                let prev = e.get().clone();
                e.get_mut().append(&mut missing);
                Some(Some(prev))
            }
        };
        if record_undo {
            self.undo.push(IndexUndo {
                table,
                id,
                old: old_changed,
                prev_tuples: self.tuples_of.get(&(table, id)).cloned(),
                prev_probes: self.probes.get(&(table, id)).cloned(),
            });
        }
    }

    /// Whether the committed version's old entries have been recorded for `(table, id)`.
    pub fn has_old(&self, table: TableId, id: RowId) -> bool {
        self.old.contains_key(&(table, id))
    }

    /// Whether the committed version's old entry has been recorded for `(table, id)` on `index`.
    pub fn has_old_for(&self, table: TableId, id: RowId, index: IndexId) -> bool {
        self.old
            .get(&(table, id))
            .is_some_and(|entries| entries.iter().any(|e| e.index == index))
    }

    /// Whether `(table, id)` already holds a buffered unique-index tuple for `index`.
    pub fn has_tuple_for(&self, table: TableId, id: RowId, index: IndexId) -> bool {
        self.tuples_of
            .get(&(table, id))
            .is_some_and(|entries| entries.iter().any(|(i, _)| *i == index))
    }

    /// Forgets a write dropped from the write set (the delete of an own insert): its tuples
    /// and probes. An own insert has no old entries.
    pub fn forget(&mut self, table: TableId, id: RowId) {
        self.forget_with_undo(table, id, false);
    }

    /// Like [`TxnIndexes::forget`], appending a reversible undo entry when `record_undo` is true.
    pub fn forget_with_undo(&mut self, table: TableId, id: RowId, record_undo: bool) {
        let prev_old = self.old.remove(&(table, id));
        let prev_tuples = self.tuples_of.remove(&(table, id));
        if let Some(prev) = &prev_tuples {
            for (index, key) in prev {
                self.own.remove(&(table, *index, key.clone()));
            }
        }
        let prev_probes = self.probes.remove(&(table, id));
        if record_undo && (prev_old.is_some() || prev_tuples.is_some() || prev_probes.is_some()) {
            self.undo.push(IndexUndo {
                table,
                id,
                old: prev_old.map(Some),
                prev_tuples,
                prev_probes,
            });
        }
    }

    /// Replays and discards undo entries back to `mark` in reverse order.
    pub fn rollback_to(&mut self, mark: usize) {
        while self.undo.len() > mark {
            let entry = self.undo.pop().expect("len > mark");
            if let Some(prev_old) = entry.old {
                match prev_old {
                    Some(old) => {
                        self.old.insert((entry.table, entry.id), old);
                    }
                    None => {
                        self.old.remove(&(entry.table, entry.id));
                    }
                }
            }
            if let Some(cur_tuples) = self.tuples_of.remove(&(entry.table, entry.id)) {
                for (index, key) in cur_tuples {
                    if self.own.get(&(entry.table, index, key.clone())) == Some(&entry.id) {
                        self.own.remove(&(entry.table, index, key));
                    }
                }
            }
            if let Some(prev_tuples) = entry.prev_tuples {
                for (index, key) in &prev_tuples {
                    self.own
                        .insert((entry.table, *index, key.clone()), entry.id);
                }
                self.tuples_of.insert((entry.table, entry.id), prev_tuples);
            }
            match entry.prev_probes {
                Some(probes) => {
                    self.probes.insert((entry.table, entry.id), probes);
                }
                None => {
                    self.probes.remove(&(entry.table, entry.id));
                }
            }
        }
    }

    /// Deduplicates repeated undo entries for the same `(table, id)` in `self.undo[start..]`,
    /// keeping the earliest pre-image per row (preserving any first `old` transition) and pruning
    /// no-op entries whose pre-image and current state are both empty (e.g., deleted own-inserts).
    pub fn compact_undo_from(&mut self, start: usize) {
        if start >= self.undo.len() {
            return;
        }
        let tail = self.undo.split_off(start);
        let mut seen: FxMap<(TableId, RowId), usize> = FxMap::new();
        for entry in tail {
            let key = (entry.table, entry.id);
            if let Some(&pos) = seen.get(&key) {
                if self.undo[pos].old.is_none() && entry.old.is_some() {
                    self.undo[pos].old = entry.old;
                }
            } else {
                seen.insert(key, self.undo.len());
                self.undo.push(entry);
            }
        }
        let mut write = start;
        for read in start..self.undo.len() {
            let e = &self.undo[read];
            let key = (e.table, e.id);
            let old_empty = matches!(e.old, None | Some(None));
            let is_noop = old_empty
                && e.prev_tuples.is_none()
                && e.prev_probes.is_none()
                && !self.old.contains_key(&key)
                && !self.tuples_of.contains_key(&key)
                && !self.probes.contains_key(&key);
            if !is_noop {
                if write != read {
                    self.undo.swap(write, read);
                }
                write += 1;
            }
        }
        self.undo.truncate(write);
    }

    /// Whether the probe of `(table, row)`'s write on `index` ran with the index complete
    /// (`false` if none ran).
    pub fn probed_complete(&self, table: TableId, row: RowId, index: IndexId) -> bool {
        self.probe_flag(table, row, index).unwrap_or(false)
    }

    /// Returns all `(table, index)` pairs for which at least one buffered write took a
    /// secondary unique-index tuple without a complete probe (`docs/internals/indexes-and-segments.md` decision 4).
    pub fn unprobed_unique_indexes(&self) -> std::collections::BTreeSet<(TableId, IndexId)> {
        let mut out = std::collections::BTreeSet::new();
        for (&(table, _row), probes) in &self.probes {
            for &(index, complete) in probes {
                if !complete {
                    out.insert((table, index));
                }
            }
        }
        out
    }

    /// The recorded probe of `(table, row)`'s write on `index`, if one ran.
    pub fn probe_flag(&self, table: TableId, row: RowId, index: IndexId) -> Option<bool> {
        self.probes
            .get(&(table, row))
            .and_then(|p| p.iter().find(|(i, _)| *i == index))
            .map(|(_, complete)| *complete)
    }

    /// The deltas, taken and freed tuples of write `(table, id)` whose after-image is `after`
    /// (`None`: a delete), over the table's ordered indexes `ixs` (`def`: the table's
    /// definition at the snapshot).
    pub fn deltas(
        &self,
        ixs: &[OrderedIx],
        def: &TableDef,
        id: RowId,
        after: Option<&Row>,
        out: &mut WriteIndexes,
    ) -> Result<Vec<IndexDelta>> {
        let old = self.old.get(&(def.id, id));
        let mut deltas = Vec::new();
        for ix in ixs {
            let old = old.and_then(|o| o.iter().find(|e| e.index == ix.id));
            let old_key = old.and_then(OldEntry::key);
            let new = match after {
                Some(row) => ix.eval_entry_and_prefix(def, row, id)?,
                None => None,
            };
            if old_key == new.as_ref().map(|(e, _, _)| e) {
                continue;
            }
            if ix.unique {
                let old_prefix = old.and_then(OldEntry::non_null_prefix);
                let new_prefix = new
                    .as_ref()
                    .filter(|(_, _, null)| !null)
                    .map(|(_, p, _)| p.clone());
                if old_prefix != new_prefix {
                    if let Some(p) = &old_prefix {
                        out.freed.push((def.id, ix.id, p.clone()));
                    }
                    if let Some(p) = new_prefix {
                        out.taken.push(Taken {
                            table: def.id,
                            row: id,
                            index: ix.id,
                            prefix: p,
                        });
                    }
                }
            }
            deltas.push(IndexDelta {
                index: ix.id,
                old: old_key.cloned(),
                new: new.map(|(e, _, _)| e),
            });
        }
        Ok(deltas)
    }
}

/// A commit's unique-index tuples.
#[derive(Debug, Default)]
pub struct WriteIndexes {
    /// The tuples the commit takes.
    pub taken: Vec<Taken>,
    /// The tuples it frees: `(table, index, prefix)`.
    pub freed: Vec<(TableId, IndexId, Key)>,
}

/// The old entries of committed version `row` (first touch).
pub fn old_entries(
    ixs: &[OrderedIx],
    def: &TableDef,
    row: &Row,
    id: RowId,
) -> Result<Vec<OldEntry>> {
    let mut out = Vec::with_capacity(ixs.len());
    for ix in ixs {
        let entry = ix.eval_entry_and_prefix(def, row, id)?;
        out.push(OldEntry {
            index: ix.id,
            entry,
        });
    }
    Ok(out)
}

/// Replay's deltas (ADR-0029 decision 5): from the superseded version `before` and the
/// after-image `after` over the indexes `ixs` live at the record's timestamp. Equal to the live
/// commit's, because a commit's index set is the one current at its timestamp (the
/// `index_version` rule).
pub fn replay_deltas(
    ixs: &[OrderedIx],
    def: &TableDef,
    id: RowId,
    before: Option<&Row>,
    after: Option<&Row>,
) -> Result<Vec<IndexDelta>> {
    let mut out = Vec::new();
    for ix in ixs {
        let old = match before {
            Some(row) => ix.eval_entry(def, row, id)?,
            None => None,
        };
        let new = match after {
            Some(row) => ix.eval_entry(def, row, id)?,
            None => None,
        };
        if old != new {
            out.push(IndexDelta {
                index: ix.id,
                old,
                new,
            });
        }
    }
    Ok(out)
}

/// Which entries of an index read are kept (for the planner's `ORDER BY … LIMIT` pushdown).
/// `tie` is the range of the index's columns the `ORDER BY` names: the entries at the cut whose
/// values there equal the `n`-th's are kept too (the executor orders ties by its own rule).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexKeep {
    /// Every entry.
    All,
    /// The first `n` entries and the ties of the `n`-th.
    First {
        /// Entries kept before the ties.
        n: usize,
        /// The index columns the ties compare.
        tie: std::ops::Range<usize>,
    },
    /// The last `n` entries and the ties of the `n`-th from the end.
    Last {
        /// Entries kept before the ties.
        n: usize,
        /// The index columns the ties compare.
        tie: std::ops::Range<usize>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::{
        ColumnDef, DataType, Evolution, IndexKind, TableConstraints, TableId, TableStorage,
    };

    #[test]
    fn decode_checked_fails_closed_on_corrupt_key() {
        let def = TableDef {
            id: TableId::new(1),
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: TableStorage::default(),
            evolution: Evolution::default(),
            constraints: TableConstraints::default(),
        };
        let idx_id = IndexId::new(7);
        let idx_def = IndexDef {
            id: idx_id,
            table: def.id,
            name: "t_k_uniq".to_owned(),
            kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
        };
        let ix = OrderedIx::new(&idx_def, &def);

        // Valid entry round-trips cleanly.
        let valid = ix.entry_of(&[Value::text("alpha")], RowId::new(42));
        let (tuple, rid) = ix
            .decode_checked(idx_id, &valid)
            .expect("valid key decodes");
        assert_eq!(tuple, vec![Value::text("alpha")]);
        assert_eq!(rid, RowId::new(42));

        // Corrupt / truncated key fails closed with StorageCorrupted (never silently None).
        let corrupt = Key::from_bytes(&[0xff, 0xfe]);
        assert!(matches!(
            ix.decode_checked(idx_id, &corrupt),
            Err(rizzdb_core::Error::StorageCorrupted(_))
        ));
    }
}
