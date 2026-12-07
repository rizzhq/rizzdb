//! Ordered secondary indexes on the write path (Phase 23, ADR-0029 decisions 4–5; Phase 29c:
//! the ordered core, without the engine): the key encoding of an index's entries
//! (`OrderedIx`), a transaction's index bookkeeping, the uniqueness probe's inputs, and the
//! deltas and tuples a commit carries (`IndexDelta`, `replay_deltas`).

use std::collections::{BTreeMap, HashMap};

use rizzdb_core::{
    ColumnId, IndexColumn, IndexDef, IndexId, IndexKind, Key, Row, RowId, TableDef, TableId, Value,
};

/// One write's change to one ordered index (ADR-0029 decision 5): the entry key the
/// superseded version held (`None` for an insert) and the one the after-image holds (`None`
/// for a delete). Never both equal: an unchanged tuple has no delta.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDelta {
    /// The index.
    pub index: rizzdb_core::IndexId,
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
        let IndexKind::Ordered {
            columns, unique, ..
        } = &def.kind
        else {
            panic!("engine bug: index {} is not ordered", def.id)
        };
        Self {
            id: def.id,
            unique: *unique,
            columns: columns.clone(),
            cols: def.ordered_index_columns(table),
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

    /// The table's columns the index is over, in the tuple's order.
    pub fn columns(&self) -> &[ColumnId] {
        &self.columns
    }

    /// The entry of a row with `tuple` (its values of [`OrderedIx::columns`]) and row id `id`.
    pub fn entry_of(&self, tuple: &[Value], id: RowId) -> Key {
        Key::encode_index(&self.cols, tuple, id).expect("a checked row encodes")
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
    pub(crate) entry: Key,
    /// Whether its tuple has a NULL component.
    pub(crate) null: bool,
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

    /// Whether the committed version's old entries have been recorded for `(table, id)`.
    pub fn has_old(&self, table: TableId, id: RowId) -> bool {
        self.old.contains_key(&(table, id))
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
