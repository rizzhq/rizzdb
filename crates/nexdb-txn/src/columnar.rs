//! The append-only columnar **test** authority (Phase 8 spec, "Columnar test authority"): a
//! second [`Authority`] implementation that validates the trait. Selected per table by
//! `EngineConfig::columnar_tables`; test-only and not persisted (recovery must use the same
//! configuration).
//!
//! Rows are stored as typed column chunks (`Dict` for text over an append-only dictionary), a
//! `RowId` vector and a `commit_ts` vector under one lock. It applies inserts only:
//! `supports_updates` is false, so updates and deletes fail at operation time and never reach
//! a commit. Every row has exactly one version, so `prune` reclaims nothing.

use std::collections::BTreeMap;

use nexdb_core::{
    Column, ColumnVec, Dict, KeyRange, Row, RowId, SnapshotInterval, TableDef, Timestamp, Value,
};
use nexdb_log::{MutationOp, RowMutation};

use crate::authority::Authority;
use crate::locks::{LockClass, LockStats};
use crate::store::GcStats;
use crate::sync::{AtomicU64, Ordering, RwLock};

#[derive(Debug)]
struct Chunks {
    lower: Timestamp,
    applied_through: Timestamp,
    /// One column per table column, one slot per row in append order.
    columns: Vec<Column>,
    row_ids: Vec<RowId>,
    commit_ts: Vec<Timestamp>,
    /// Slot of each row: sequences are allocated at insert but committed in any order, so this
    /// gives `scan` its `RowId` order.
    slots: BTreeMap<RowId, usize>,
    /// Key → row (rows are never deleted, so a key has one row forever).
    keys: BTreeMap<Value, RowId>,
}

impl Chunks {
    fn row(&self, slot: usize) -> Row {
        Row::new(self.columns.iter().map(|c| c.get(slot)).collect())
    }

    /// The row in `slot` if committed at or before `ts`.
    fn visible(&self, slot: usize, ts: Timestamp) -> Option<Row> {
        (self.commit_ts[slot] <= ts).then(|| self.row(slot))
    }

    fn push(&mut self, def: &TableDef, id: RowId, commit_ts: Timestamp, row: &Row) {
        debug_assert!(!self.slots.contains_key(&id), "{id:?} appended twice");
        let key = def.key_of(row).clone();
        debug_assert!(!self.keys.contains_key(&key), "key appended twice");
        for (column, value) in self.columns.iter_mut().zip(row.values()) {
            column.push(value);
        }
        self.slots.insert(id, self.row_ids.len());
        self.row_ids.push(id);
        self.commit_ts.push(commit_ts);
        self.keys.insert(key, id);
    }

    fn check_covered(&self, def: &TableDef, ts: Timestamp) {
        if cfg!(debug_assertions) {
            let coverage = self.coverage();
            assert!(
                coverage.contains(ts),
                "read of table {} at {ts} outside coverage {coverage:?}",
                def.id
            );
        }
    }

    fn coverage(&self) -> SnapshotInterval {
        SnapshotInterval {
            lower: self.lower,
            upper: self.applied_through,
        }
    }
}

/// An insert-only columnar [`Authority`] for tests.
#[derive(Debug)]
pub(crate) struct AppendOnlyColumnar {
    def: TableDef,
    /// The engine's lock statistics (ADR 0019).
    locks: std::sync::Arc<LockStats>,
    next_sequence: AtomicU64,
    chunks: RwLock<Chunks>,
}

impl AppendOnlyColumnar {
    /// An empty authority for `def`, created at `created_at`.
    ///
    /// Holds of its lock are recorded in `locks` as [`LockClass::Authority`].
    pub fn new(
        def: TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        locks: std::sync::Arc<LockStats>,
    ) -> Self {
        let columns = def
            .columns
            .iter()
            .map(|c| match c.data_type {
                nexdb_core::DataType::Text => Column {
                    data: ColumnVec::Dict(Dict::new(std::sync::Arc::from(Vec::new()))),
                    validity: Vec::new(),
                },
                t => Column::empty(t),
            })
            .collect();
        Self {
            def,
            locks,
            next_sequence: AtomicU64::new(next_sequence),
            chunks: RwLock::new(Chunks {
                lower: created_at,
                applied_through: created_at,
                columns,
                row_ids: Vec::new(),
                commit_ts: Vec::new(),
                slots: BTreeMap::new(),
                keys: BTreeMap::new(),
            }),
        }
    }
}

impl Authority for AppendOnlyColumnar {
    fn coverage(&self) -> SnapshotInterval {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .coverage()
    }

    fn allocate_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn supports_updates(&self) -> bool {
        false
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[&RowMutation]) {
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        debug_assert!(commit_ts > c.applied_through, "commits apply in order");
        c.applied_through = commit_ts;
        for m in mutations {
            match &m.op {
                MutationOp::Put(row) => c.push(&self.def, m.row_id, commit_ts, row),
                MutationOp::Delete => {
                    unreachable!("engine bug: a delete reached the append-only authority")
                }
            }
        }
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Option<Row> {
        let c = self.locks.read(&self.chunks, LockClass::Authority);
        c.check_covered(&self.def, ts);
        c.visible(*c.slots.get(&id)?, ts)
    }

    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)> {
        let c = self.locks.read(&self.chunks, LockClass::Authority);
        c.check_covered(&self.def, ts);
        let id = *c.keys.get(key)?;
        c.visible(c.slots[&id], ts).map(|row| (id, row))
    }

    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)> {
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        c.check_covered(&self.def, ts);
        let rows: Vec<(RowId, Row)> = c
            .slots
            .iter()
            .filter_map(|(id, slot)| c.visible(*slot, ts).map(|row| (*id, row)))
            .collect();
        let n = c.slots.len();
        c.work(n);
        rows
    }

    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)> {
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        c.check_covered(&self.def, ts);
        let rows: Vec<(RowId, Row)> = c
            .keys
            .range::<Value, _>(range.bounds())
            .filter_map(|(_, id)| c.visible(c.slots[id], ts).map(|row| (*id, row)))
            .collect();
        c.work(rows.len());
        rows
    }

    fn prune(&self, horizon: Timestamp) -> GcStats {
        // No old versions; only the coverage lower bound follows the horizon, as in the
        // reference authority.
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        c.lower = c.lower.max(horizon);
        GcStats {
            horizon,
            ..GcStats::default()
        }
    }

    fn retained_at(
        &self,
        _horizon: Timestamp,
    ) -> (Timestamp, Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>) {
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let rows: Vec<_> = c
            .slots
            .iter()
            .map(|(id, slot)| (*id, vec![(c.commit_ts[*slot], Some(c.row(*slot)))]))
            .collect();
        c.work(rows.len()); // keep-set rows (ADR 0019)
        (c.applied_through, rows)
    }

    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row) {
        self.locks
            .write(&self.chunks, LockClass::Authority)
            .push(&self.def, id, commit_ts, &row);
    }

    fn finish_recovery(&self, visible_ts: Timestamp) {
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        c.lower = visible_ts;
        c.applied_through = visible_ts;
    }

    fn latest(&self) -> Vec<(RowId, Timestamp, Row)> {
        let c = self.locks.read(&self.chunks, LockClass::Authority);
        c.slots
            .iter()
            .map(|(id, slot)| (*id, c.commit_ts[*slot], c.row(*slot)))
            .collect()
    }

    fn version_count(&self) -> usize {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .row_ids
            .len()
    }

    fn key_count(&self) -> usize {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .keys
            .len()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use nexdb_core::{ColumnDef, ColumnId, DataType, PartitionId, TableId};

    fn def() -> TableDef {
        let col = |name: &str, data_type, nullable| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        };
        TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![
                col("k", DataType::Int64, false),
                col("s", DataType::Text, true),
                col("f", DataType::Float64, true),
            ],
            primary_key: ColumnId::ZERO,
        }
    }

    fn put(k: i64, seq: u64, s: Option<&str>) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(PartitionId::ZERO, seq),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(k),
                s.map_or(Value::Null, Value::text),
                Value::float(0.5),
            ])),
        }
    }

    /// Rows come back in `RowId` order although committed out of sequence order, visible only
    /// from their commit, with text and NULLs rebuilt from the columns.
    #[test]
    fn reads_follow_commit_ts_and_row_id_order() {
        let a = AppendOnlyColumnar::new(def(), Timestamp::new(1), 0, std::sync::Arc::default());
        let (late, early) = (put(1, 1, Some("x")), put(2, 0, None));
        a.apply(Timestamp::new(2), &[&late]);
        a.apply(Timestamp::new(3), &[]);
        a.apply(Timestamp::new(4), &[&early, &put(3, 2, Some("x"))]);
        let ids = |rows: Vec<(RowId, Row)>| {
            rows.into_iter()
                .map(|(id, _)| id.sequence)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(a.scan(Timestamp::new(3))), vec![1]);
        assert_eq!(ids(a.scan(Timestamp::new(4))), vec![0, 1, 2]);
        let range = KeyRange {
            lower: std::ops::Bound::Included(Value::Int64(2)),
            upper: std::ops::Bound::Unbounded,
        };
        assert_eq!(ids(a.scan_key_range(Timestamp::new(4), &range)), vec![0, 2]);
        assert_eq!(a.get_by_key(Timestamp::new(3), &Value::Int64(2)), None);
        let (_, row) = a.get_by_key(Timestamp::new(4), &Value::Int64(2)).unwrap();
        assert_eq!(row.values()[1], Value::Null);
        assert_eq!(
            a.get(Timestamp::new(2), RowId::new(PartitionId::ZERO, 1)),
            match &late.op {
                MutationOp::Put(r) => Some(r.clone()),
                MutationOp::Delete => None,
            }
        );
        assert_eq!(a.coverage().upper, Timestamp::new(4));
        assert_eq!(a.prune(Timestamp::new(3)).versions_removed, 0);
        assert_eq!(a.coverage().lower, Timestamp::new(3));
        assert_eq!((a.version_count(), a.key_count()), (3, 3));
        assert!(!a.supports_updates());
    }
}
