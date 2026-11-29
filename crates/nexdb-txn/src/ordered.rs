//! Ordered secondary indexes on the write path (Phase 23, ADR 0029 decisions 4–5): a
//! transaction's index bookkeeping, the uniqueness probe's inputs, and the deltas and tuples a
//! commit carries.
//!
//! - **Old entries** are recorded once per row, at its first touch, from the committed version
//!   `overlaid_with_prev` read (review round 2, finding 1): later writes of the row see the
//!   transaction's own image, which is never an old entry.
//! - **Own tuples** map each unique-index tuple the write set holds to its row, so the
//!   own-row uniqueness check is a hash lookup (review round 1, finding 10).
//! - **Probes** record, per written row and unique index, whether the uniqueness probe ran
//!   with the index complete (ADR 0030 decision 4).

use std::collections::{BTreeMap, HashMap};

use nexdb_core::{
    CatalogVersion, ColumnId, IndexColumn, IndexDef, IndexId, IndexKind, Key, Row, RowId, TableDef,
    TableId, Value,
};

use crate::catalog::Catalog;

/// One write's change to one ordered index (ADR 0029 decision 5): the entry key the
/// superseded version held (`None` for an insert) and the one the after-image holds (`None`
/// for a delete). Never both equal: an unchanged tuple has no delta.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDelta {
    /// The index.
    pub index: nexdb_core::IndexId,
    /// The superseded entry (a tombstone is written for it).
    pub old: Option<Key>,
    /// The new entry (a put is written for it).
    pub new: Option<Key>,
}

/// An ordered index of a written table, as the write path encodes it.
#[derive(Clone, Debug)]
pub struct OrderedIx {
    /// The index.
    pub id: IndexId,
    /// Whether it is unique.
    pub unique: bool,
    columns: Vec<ColumnId>,
    cols: Vec<IndexColumn>,
}

impl OrderedIx {
    /// Index `def` over `table`.
    ///
    /// # Panics
    ///
    /// Panics for a bitmap index.
    pub fn new(def: &IndexDef, table: &TableDef) -> Self {
        let IndexKind::Ordered { columns, unique } = &def.kind else {
            panic!("engine bug: index {} is not ordered", def.id)
        };
        Self {
            id: def.id,
            unique: *unique,
            columns: columns.clone(),
            cols: columns.iter().map(|c| IndexColumn::of(table, *c)).collect(),
        }
    }

    /// The tuple `row` holds (`def`: the table's definition `row` is conformed to).
    fn tuple(&self, def: &TableDef, row: &Row) -> Vec<Value> {
        self.columns
            .iter()
            .map(|c| row.slot(def, *c).clone())
            .collect()
    }

    /// The tuple's prefix, and whether it has a NULL component (never a duplicate).
    pub fn prefix(&self, def: &TableDef, row: &Row) -> (Key, bool) {
        let tuple = self.tuple(def, row);
        let null = tuple.iter().any(|v| matches!(v, Value::Null));
        let key = Key::encode_index_prefix(&self.cols, &tuple).expect("a checked row encodes");
        (key, null)
    }

    /// The index's columns as its entries encode them.
    pub fn cols(&self) -> &[IndexColumn] {
        &self.cols
    }

    /// The tuple and row of entry `key`; `None` unless it is one of this index's entries.
    pub fn decode(&self, key: &Key) -> Option<(Vec<Value>, RowId)> {
        key.decode_index(&self.cols)
    }

    /// The entry of `row` for row id `id`.
    pub fn entry(&self, def: &TableDef, row: &Row, id: RowId) -> Key {
        Key::encode_index(&self.cols, &self.tuple(def, row), id).expect("a checked row encodes")
    }
}

/// A superseded committed version's entry of one ordered index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldEntry {
    /// The index.
    pub index: IndexId,
    /// The entry key the version held.
    pub entry: Key,
    /// Whether its tuple has a NULL component.
    pub null: bool,
}

impl OldEntry {
    /// The entry's tuple prefix.
    fn prefix(&self) -> Key {
        Key::from_bytes(self.entry.index_prefix())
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

/// A unique-index tuple a write takes (ADR 0029 decision 4): checked against the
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

/// A transaction's ordered-index bookkeeping (empty for transactions that write no table with
/// ordered indexes).
#[derive(Debug, Default)]
pub struct TxnIndexes {
    old: BTreeMap<(TableId, RowId), Vec<OldEntry>>,
    own: HashMap<(TableId, IndexId, Key), RowId>,
    tuples_of: HashMap<(TableId, RowId), Vec<(IndexId, Key)>>,
    probes: HashMap<(TableId, RowId), Vec<(IndexId, bool)>>,
}

impl TxnIndexes {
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

    /// Applies a buffered write's check: old entries at first touch (never overwritten), the
    /// row's own tuples replaced, its probes replaced.
    pub fn record(&mut self, table: TableId, id: RowId, w: IndexWrite) {
        if let Some(old) = w.old {
            self.old.entry((table, id)).or_insert(old);
        }
        for (index, key) in self.tuples_of.remove(&(table, id)).unwrap_or_default() {
            self.own.remove(&(table, index, key));
        }
        for (index, key) in &w.tuples {
            self.own.insert((table, *index, key.clone()), id);
        }
        if !w.tuples.is_empty() {
            self.tuples_of.insert((table, id), w.tuples);
        }
        if w.probes.is_empty() {
            self.probes.remove(&(table, id));
        } else {
            self.probes.insert((table, id), w.probes);
        }
    }

    /// Forgets a write dropped from the write set (the delete of an own insert): its tuples
    /// and probes. An own insert has no old entries.
    pub fn forget(&mut self, table: TableId, id: RowId) {
        self.record(table, id, IndexWrite::default());
        self.old.remove(&(table, id));
    }

    /// Whether the probe of `(table, row)`'s write on `index` ran with the index complete
    /// (`false` if none ran).
    pub fn probed_complete(&self, table: TableId, row: RowId, index: IndexId) -> bool {
        self.probe_flag(table, row, index).unwrap_or(false)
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
    ) -> Vec<IndexDelta> {
        let old = self.old.get(&(def.id, id));
        let mut deltas = Vec::new();
        for ix in ixs {
            let old = old.and_then(|o| o.iter().find(|e| e.index == ix.id));
            let new = after.map(|row| (ix.entry(def, row, id), ix.prefix(def, row)));
            if old.map(|o| &o.entry) == new.as_ref().map(|(e, _)| e) {
                continue;
            }
            if ix.unique {
                let old_prefix = old.filter(|o| !o.null).map(OldEntry::prefix);
                let new_prefix = new
                    .as_ref()
                    .filter(|(_, (_, null))| !null)
                    .map(|(_, (p, _))| p.clone());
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
                old: old.map(|o| o.entry.clone()),
                new: new.map(|(e, _)| e),
            });
        }
        deltas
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
pub fn old_entries(ixs: &[OrderedIx], def: &TableDef, row: &Row, id: RowId) -> Vec<OldEntry> {
    ixs.iter()
        .map(|ix| OldEntry {
            index: ix.id,
            entry: ix.entry(def, row, id),
            null: ix.prefix(def, row).1,
        })
        .collect()
}

/// Replay's deltas (ADR 0029 decision 5): from the superseded version `before` and the
/// after-image `after` over the indexes `ixs` live at the record's timestamp. Equal to the live
/// commit's, because a commit's index set is the one current at its timestamp (the
/// `index_version` rule).
pub fn replay_deltas(
    ixs: &[OrderedIx],
    def: &TableDef,
    id: RowId,
    before: Option<&Row>,
    after: Option<&Row>,
) -> Vec<IndexDelta> {
    ixs.iter()
        .filter_map(|ix| {
            let old = before.map(|row| ix.entry(def, row, id));
            let new = after.map(|row| ix.entry(def, row, id));
            (old != new).then_some(IndexDelta {
                index: ix.id,
                old,
                new,
            })
        })
        .collect()
}

/// Phase 23 item 9 (the planner's `ORDER BY … LIMIT` pushdown, spec "Planner" 3): which
/// entries of an index read are kept. `tie` is the range of the index's columns the
/// `ORDER BY` names: the entries at the cut whose values there equal the `n`-th's are kept
/// too (the executor orders ties by its own rule).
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

/// The table's ordered indexes at `version` that are not dropped there (id order), with their
/// columns as `def` (the table at `version`) encodes them (Phase 29c, B14: the engine's, as it
/// names the catalog; formerly `OrderedIx::of_table`).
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

impl crate::Txn<'_> {
    /// Phase 23 item 9: whether ordered index `i` is readable at this snapshot (ready at it and
    /// not dropped since; the planner's choice, which `NotCovered` would otherwise undo).
    pub fn index_readable(&self, i: IndexId) -> bool {
        let version = self.snapshot.catalog_version;
        let latest = self.engine.catalog_snapshot();
        self.catalog.catalog.index_ready(version, i).is_some()
            && !latest
                .catalog
                .index_dropped(latest.catalog.latest_catalog_version(), i)
    }

    /// Phase 23 item 9: the rows of ordered index `i` in `range` that `keep` selects, in index
    /// order, at the snapshot with the write set overlaid (as [`crate::Txn::index_range`]).
    /// Only the kept entries' rows are read; their number is the read's rows fetched.
    ///
    /// # Errors
    ///
    /// As [`crate::Txn::index_range`].
    pub fn index_range_keep(
        &self,
        i: IndexId,
        range: &nexdb_core::KeyRange,
        keep: &IndexKeep,
    ) -> nexdb_core::Result<Vec<(RowId, Row)>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let ties = |ix: &OrderedIx, key: &Key, tie: &std::ops::Range<usize>| {
                ix.decode(key)
                    .map(|(tuple, _)| tuple[tie.clone()].to_vec())
                    .unwrap_or_default()
            };
            let read = match keep {
                IndexKeep::All => self.index_read(i, range, None)?.1,
                IndexKeep::First { n: 0, .. } | IndexKeep::Last { n: 0, .. } => Vec::new(),
                IndexKeep::Last { n, tie } => {
                    let (ix, mut read) = self.index_read(i, range, None)?;
                    if read.len() > *n {
                        let cut = read.len() - n;
                        let at = ties(&ix, &read[cut].0, tie);
                        let mut from = cut;
                        while from > 0 && ties(&ix, &read[from - 1].0, tie) == at {
                            from -= 1;
                        }
                        read.drain(..from);
                    }
                    read
                }
                IndexKeep::First { n, tie } => {
                    // Read `n + 1` entries, doubling while the entry after the cut ties.
                    let mut limit = n.saturating_add(1);
                    loop {
                        let (ix, mut read) = self.index_read(i, range, Some(limit))?;
                        if read.len() <= *n {
                            break read;
                        }
                        let at = ties(&ix, &read[*n - 1].0, tie);
                        let mut to = *n;
                        while to < read.len() && ties(&ix, &read[to].0, tie) == at {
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
            self.index_rows(i, table, read)
        })
    }

    /// Phase 23 (ADR 0029): rows with their tuple of ordered index `i` in `range`, in index
    /// order (tuple, then `RowId`), at most `limit`, at the snapshot with the write set
    /// overlaid. `NotCovered` unless the index is ready at the snapshot and not dropped since
    /// (ADR 0030 decision 7).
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
        range: &nexdb_core::KeyRange,
        limit: Option<usize>,
    ) -> nexdb_core::Result<Vec<(RowId, Row)>> {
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
        range: &nexdb_core::KeyRange,
        limit: Option<usize>,
    ) -> nexdb_core::Result<Vec<(Vec<Value>, RowId)>> {
        let table = self.ordered_index_table(i)?;
        self.guarded(Some(table), || {
            let (ix, read) = self.index_read(i, range, limit)?;
            read.into_iter()
                .map(|(key, id, _)| match ix.decode(&key) {
                    Some((tuple, _)) => Ok((tuple, id)),
                    // Review of items 1–5, L3: a stored entry that is not one of the index's
                    // is corruption, not a panic.
                    None => Err(nexdb_core::Error::StorageCorrupted {
                        file: format!("table {table}"),
                        offset: 0,
                        reason: format!("index {i}: entry {key:?} is not one of its entries"),
                    }),
                })
                .collect()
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
    ) -> nexdb_core::Result<Option<(RowId, Row)>> {
        let table = self.ordered_index_table(i)?;
        let def = self
            .catalog
            .catalog
            .index_def(self.snapshot.catalog_version, i)?;
        if !def.is_unique() {
            return Err(nexdb_core::Error::Unsupported {
                message: format!("get_by_unique on index {:?}, which is not unique", def.name),
            });
        }
        let ix = OrderedIx::new(def, self.def_of(table)?);
        let range = nexdb_core::KeyRange::index(
            ix.cols(),
            tuple,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
        )?;
        Ok(self.index_range(i, &range, Some(1))?.into_iter().next())
    }

    /// The table of ordered index `i` at the snapshot.
    fn ordered_index_table(&self, i: IndexId) -> nexdb_core::Result<TableId> {
        let def = self
            .catalog
            .catalog
            .index_def(self.snapshot.catalog_version, i)?;
        if !def.is_ordered() {
            return Err(nexdb_core::Error::Unsupported {
                message: format!(
                    "index {:?} is a bitmap index, not an ordered index",
                    def.name
                ),
            });
        }
        Ok(def.table)
    }

    /// The overlaid entries of `range`, at most `limit`, with the own rows' images: committed
    /// entries of rows this transaction did not write, merged in entry order with the own
    /// rows whose entry is in the range.
    #[allow(clippy::type_complexity)]
    fn index_read(
        &self,
        i: IndexId,
        range: &nexdb_core::KeyRange,
        limit: Option<usize>,
    ) -> nexdb_core::Result<(OrderedIx, Vec<(Key, RowId, Option<Row>)>)> {
        let version = self.snapshot.catalog_version;
        let def = self.catalog.catalog.index_def(version, i)?;
        let table = def.table;
        // ADR 0030 decision 7 (review round 1, finding 5): ready at the snapshot and not
        // dropped in the latest catalog (an older snapshot still lists a dropped index).
        let latest = self.engine.catalog_snapshot();
        let dropped = latest
            .catalog
            .index_dropped(latest.catalog.latest_catalog_version(), i);
        let not_covered = || nexdb_core::Error::NotCovered {
            table,
            requested: self.snapshot.read_ts,
            coverage: None,
        };
        if self.catalog.catalog.index_ready(version, i).is_none() || dropped {
            return Err(not_covered());
        }
        let table_def = self.def_of(table)?;
        let ix = OrderedIx::new(def, table_def);
        if range.is_empty() || limit == Some(0) {
            return Ok((ix, Vec::new()));
        }
        let reader = self.reader_of(table);
        let batch = self.engine.work_batch();
        let mut committed: Vec<(Key, RowId, Option<Row>)> = Vec::new();
        let mut after: Option<Key> = None;
        // Item 13 (found by the `lsm-reads` index kinds): a limited read asks for the entries
        // it still needs, not a whole work batch. The storage's `max` bounds the keys walked,
        // not the visible entries (tombstones and invisible versions count), so after a chunk
        // that came back short the ask doubles, up to the batch (review of items 12–13, M2:
        // else each chunk of a churned prefix re-seeks every level for one key). Phase 24
        // item 1 (Phase 23 review, L1): after a full chunk the ask returns to the need (a full
        // chunk walked no dead key, so the doubling has nothing left to amortize).
        let mut ask = 0;
        loop {
            let need = limit.map_or(batch, |n| n.saturating_sub(committed.len()).clamp(1, batch));
            let max = need.max(ask).min(batch);
            // Review of items 1–5, L6: a drop between the check above and this read detaches
            // the index from the storage, which is the same `NotCovered`.
            let chunk =
                match reader.index_entries(self.snapshot.read_ts, i, range, after.as_ref(), max) {
                    Err(nexdb_core::Error::UnknownIndex { .. }) => return Err(not_covered()),
                    r => r?,
                };
            self.engine
                .index_stats
                .ordered_entries_asked
                .fetch_add(max, std::sync::atomic::Ordering::Relaxed);
            ask = if chunk.entries.len() < max {
                max.saturating_mul(2)
            } else {
                0
            };
            committed.extend(
                chunk
                    .entries
                    .into_iter()
                    .filter(|(_, id)| !self.writes.contains_key(&(table, *id)))
                    .map(|(key, id)| (key, id, None)),
            );
            // Own rows only add entries, so the first `limit` committed ones suffice.
            if !chunk.more || limit.is_some_and(|n| committed.len() >= n) {
                break;
            }
            after = chunk.last;
        }
        let own = self
            .writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
            .filter_map(|((_, id), op)| match op {
                crate::txn::WriteOp::Insert(row)
                | crate::txn::WriteOp::Update(row, _)
                | crate::txn::WriteOp::Patch(row, ..) => {
                    let key = ix.entry(table_def, row, *id);
                    range.contains(&key).then(|| (key, *id, Some(row.clone())))
                }
                crate::txn::WriteOp::Delete(..) => None,
            });
        let mut all: Vec<(Key, RowId, Option<Row>)> = committed.into_iter().chain(own).collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(n) = limit {
            all.truncate(n);
        }
        Ok((ix, all))
    }

    /// The rows of an overlaid read of index `i`, in its order: own images as they are,
    /// committed rows by one sorted `multi_get` (Phase 21), conformed to the snapshot's
    /// definition. Debug builds recheck each committed row: its entry, recomputed from the
    /// row, must be the entry read (Phase 30a item 15; an index that names a row whose tuple
    /// moved is an engine bug). No cost in release builds.
    fn index_rows(
        &self,
        i: IndexId,
        table: TableId,
        read: Vec<(Key, RowId, Option<Row>)>,
    ) -> nexdb_core::Result<Vec<(RowId, Row)>> {
        #[cfg(feature = "testing")]
        self.engine.run_index_read_probe();
        let mut ids: Vec<RowId> = read
            .iter()
            .filter(|(_, _, own)| own.is_none())
            .map(|(_, id, _)| *id)
            .collect();
        ids.sort_unstable();
        let conform = self.conformer(table)?;
        let fetched: HashMap<RowId, Row> = self
            .reader_of(table)
            .multi_get(self.snapshot.read_ts, &ids, crate::table::Projection::Rows)?
            .into_rows()
            .into_iter()
            .map(|(id, _, row)| (id, conform.row(row)))
            .collect();
        if cfg!(debug_assertions) {
            let def = self
                .catalog
                .catalog
                .index_def(self.snapshot.catalog_version, i)?;
            let table_def = self.def_of(table)?;
            let ix = OrderedIx::new(def, table_def);
            for (key, id, _) in read.iter().filter(|(_, _, own)| own.is_none()) {
                if let Some(row) = fetched.get(id)
                    && ix.entry(table_def, row, *id) != *key
                {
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
        read.into_iter()
            .map(|(_, id, own)| match own {
                Some(row) => Ok((id, row)),
                None => match fetched.get(&id) {
                    Some(row) => Ok((id, row.clone())),
                    None => self.missing_index_row(id).map(|row| (id, row)),
                },
            })
            .collect()
    }
}

#[cfg(feature = "testing")]
impl crate::EngineInner {
    /// **Test only** (Phase 30a item 15): sets a probe that the next ordered-index read runs
    /// once, between its entry read and its row fetch, with no engine lock held (the probe may
    /// run GC and the storage task's steps, standing in for them running concurrently).
    #[doc(hidden)]
    pub fn set_index_read_probe(&self, probe: Option<crate::CheckpointHook>) {
        *self
            .index_read_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }

    /// Takes and runs the index-read probe, if set.
    fn run_index_read_probe(&self) {
        let probe = self
            .index_read_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(probe) = probe {
            probe(self);
        }
    }
}
