//! The reference authority (ADR 0013; Phase 8 spec, "Reference authority"): the P0 version
//! map (version chains, key map, `next_sequence`) behind one `RwLock` per table, with the P0
//! algorithms unchanged. The production authority until Phase 13, the reference afterwards.

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{KeyRange, Row, RowId, SnapshotInterval, TableDef, Timestamp, Value};
use nexdb_log::{MutationOp, RowMutation};

use crate::authority::Authority;
use crate::locks::{LockClass, LockStats};
use crate::store::GcStats;
use crate::sync::{AtomicU64, Ordering, RwLock};

#[derive(Clone, Debug)]
struct Version {
    commit_ts: Timestamp,
    /// `None` is a tombstone.
    row: Option<Row>,
}

#[derive(Debug)]
struct Versions {
    /// Coverage lower bound: the highest horizon pruned (or creation, or `visible_ts` after
    /// recovery).
    lower: Timestamp,
    /// Coverage upper bound: the last applied commit.
    applied_through: Timestamp,
    /// Version chains, strictly ascending `commit_ts`.
    rows: BTreeMap<RowId, Vec<Version>>,
    /// Every row that ever held a key and is not reclaimed yet.
    keys: BTreeMap<Value, BTreeSet<RowId>>,
}

/// The visible version of a chain at `ts`, `None` if absent or a tombstone.
fn visible_in(chain: &[Version], ts: Timestamp) -> Option<&Row> {
    chain.iter().rev().find(|v| v.commit_ts <= ts)?.row.as_ref()
}

impl Versions {
    /// Asserts (debug builds) that a read at `ts` is inside coverage (Phase 3 contract).
    fn check_covered(&self, table: &TableDef, ts: Timestamp) {
        if cfg!(debug_assertions) {
            let coverage = self.coverage();
            assert!(
                coverage.contains(ts),
                "read of table {} at {ts} outside coverage {coverage:?}",
                table.id
            );
        }
    }

    fn coverage(&self) -> SnapshotInterval {
        SnapshotInterval {
            lower: self.lower,
            upper: self.applied_through,
        }
    }

    /// Whether the row has a version committed after `ts`.
    fn changed_after(&self, id: RowId, ts: Timestamp) -> bool {
        self.rows
            .get(&id)
            .is_some_and(|c| c.last().is_some_and(|v| v.commit_ts > ts))
    }
}

/// The P0 version map as an [`Authority`].
#[derive(Debug)]
pub(crate) struct RefAuthority {
    def: TableDef,
    /// The engine's lock statistics (ADR 0019).
    locks: std::sync::Arc<LockStats>,
    /// Next `RowId` sequence; `fetch_add` without the lock.
    next_sequence: AtomicU64,
    versions: RwLock<Versions>,
}

impl RefAuthority {
    /// An empty authority for `def`, created at `created_at`; coverage `[created_at,
    /// created_at]`.
    ///
    /// Holds of its lock are recorded in `locks` as [`LockClass::Authority`].
    pub fn new(
        def: TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        locks: std::sync::Arc<LockStats>,
    ) -> Self {
        Self {
            def,
            locks,
            next_sequence: AtomicU64::new(next_sequence),
            versions: RwLock::new(Versions {
                lower: created_at,
                applied_through: created_at,
                rows: BTreeMap::new(),
                keys: BTreeMap::new(),
            }),
        }
    }
}

impl Authority for RefAuthority {
    fn coverage(&self) -> SnapshotInterval {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .coverage()
    }

    fn allocate_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn supports_updates(&self) -> bool {
        true
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[&RowMutation]) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        debug_assert!(commit_ts > v.applied_through, "commits apply in order");
        v.applied_through = commit_ts;
        for m in mutations {
            debug_assert_eq!(m.table, self.def.id, "mutation of another table");
            let row = match &m.op {
                MutationOp::Put(row) => {
                    let key = self.def.key_of(row).clone();
                    v.keys.entry(key).or_default().insert(m.row_id);
                    Some(row.clone())
                }
                MutationOp::Delete => None,
            };
            v.rows
                .entry(m.row_id)
                .or_default()
                .push(Version { commit_ts, row });
        }
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Option<Row> {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        visible_in(v.rows.get(&id)?, ts).cloned()
    }

    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)> {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        v.keys
            .get(key)?
            .iter()
            .find_map(|id| visible_in(&v.rows[id], ts).map(|row| (*id, row.clone())))
    }

    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)> {
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        let rows: Vec<(RowId, Row)> = v
            .rows
            .iter()
            .filter_map(|(id, chain)| visible_in(chain, ts).map(|r| (*id, r.clone())))
            .collect();
        let n = v.rows.len();
        v.work(n);
        rows
    }

    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)> {
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        v.check_covered(&self.def, ts);
        let rows: Vec<(RowId, Row)> = v
            .keys
            .range::<Value, _>(range.bounds())
            .filter_map(|(_, ids)| {
                ids.iter()
                    .find_map(|id| visible_in(&v.rows[id], ts).map(|row| (*id, row.clone())))
            })
            .collect();
        v.work(rows.len());
        rows
    }

    fn prune(&self, horizon: Timestamp) -> GcStats {
        let mut guard = self.locks.write(&self.versions, LockClass::Authority);
        let rows_seen = guard.rows.len();
        let v = &mut **guard;
        v.lower = v.lower.max(horizon);
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        let mut emptied = Vec::new();
        for (row_id, chain) in &mut v.rows {
            // The version visible at the horizon, and everything newer, is retained.
            let visible = chain.iter().rposition(|v| v.commit_ts <= horizon);
            let mut first_kept = visible.unwrap_or(0);
            if let Some(i) = visible
                && chain[i].row.is_none()
            {
                first_kept = i + 1; // a tombstone visible at the horizon hides nothing
            }
            if first_kept > 0 {
                let key = chain
                    .iter()
                    .find_map(|v| v.row.as_ref())
                    .map(|r| self.def.key_of(r).clone());
                stats.versions_removed += first_kept;
                chain.drain(..first_kept);
                if chain.is_empty() {
                    emptied.push((*row_id, key));
                }
            }
        }
        for (row_id, key) in emptied {
            v.rows.remove(&row_id);
            stats.rows_removed += 1;
            if let Some(key) = key
                && let Some(set) = v.keys.get_mut(&key)
            {
                set.remove(&row_id);
                if set.is_empty() {
                    v.keys.remove(&key);
                }
            }
        }
        guard.work(rows_seen); // GC rows (ADR 0019)
        stats
    }

    fn retained_at(
        &self,
        horizon: Timestamp,
    ) -> (Timestamp, Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>) {
        let mut v = self.locks.read(&self.versions, LockClass::Authority);
        let rows: Vec<_> = v
            .rows
            .iter()
            .filter_map(|(id, chain)| {
                let start = chain
                    .iter()
                    .rposition(|v| v.commit_ts <= horizon)
                    .unwrap_or(0);
                let versions: Vec<(Timestamp, Option<Row>)> = chain[start..]
                    .iter()
                    .map(|v| (v.commit_ts, v.row.clone()))
                    .collect();
                (!versions.is_empty()).then_some((*id, versions))
            })
            .collect();
        let n = v.rows.len();
        v.work(n); // keep-set rows (ADR 0019)
        (v.applied_through, rows)
    }

    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        let key = self.def.key_of(&row).clone();
        v.keys.entry(key).or_default().insert(id);
        v.rows.insert(
            id,
            vec![Version {
                commit_ts,
                row: Some(row),
            }],
        );
    }

    fn finish_recovery(&self, visible_ts: Timestamp) {
        let mut v = self.locks.write(&self.versions, LockClass::Authority);
        v.lower = visible_ts;
        v.applied_through = visible_ts;
    }

    fn latest(&self) -> Vec<(RowId, Timestamp, Row)> {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        let at = v.applied_through;
        v.rows
            .iter()
            .filter_map(|(id, chain)| {
                let version = chain.iter().rev().find(|v| v.commit_ts <= at)?;
                version.row.clone().map(|row| (*id, version.commit_ts, row))
            })
            .collect()
    }

    fn version_count(&self) -> usize {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .rows
            .values()
            .map(Vec::len)
            .sum()
    }

    fn key_count(&self) -> usize {
        self.locks
            .read(&self.versions, LockClass::Authority)
            .keys
            .len()
    }

    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        Some(
            self.locks
                .read(&self.versions, LockClass::Authority)
                .changed_after(id, ts),
        )
    }

    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> {
        let v = self.locks.read(&self.versions, LockClass::Authority);
        Some(
            v.keys
                .get(key)
                .into_iter()
                .flatten()
                .any(|id| v.changed_after(*id, ts)),
        )
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use nexdb_core::{ColumnDef, ColumnId, DataType, PartitionId, TableId};

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "outside coverage")]
    fn reads_outside_coverage_panic_in_debug_builds() {
        let def = TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: ColumnId::ZERO,
        };
        let a = RefAuthority::new(def, Timestamp::new(1), 0, std::sync::Arc::default());
        a.prune(Timestamp::new(5));
        a.apply(Timestamp::new(9), &[]);
        let _ = a.get(Timestamp::new(3), RowId::new(PartitionId::ZERO, 0));
    }
}
