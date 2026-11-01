//! The multi-version row store with its key index and catalog history (Phase 2 spec,
//! "Version store", "Catalog history").

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{
    CatalogVersion, Error, IndexDef, IndexId, KeyRange, ProjectionDef, ProjectionId, Result, Row,
    RowId, SnapshotInterval, TableDef, TableId, Timestamp, Value,
};
use nexdb_log::{CatalogChange, CommitRecord, MutationOp, Record};

use crate::sync::{AtomicU64, Ordering, RwLock, write};

/// One DDL step.
#[derive(Clone, Debug)]
pub(crate) struct CatalogEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub def: TableDef,
}

/// One `create_projection` step.
#[derive(Clone, Debug)]
pub(crate) struct ProjectionEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub def: ProjectionDef,
}

/// One `create_index` step.
#[derive(Clone, Debug)]
pub(crate) struct IndexEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub def: IndexDef,
}

#[derive(Clone, Debug)]
pub(crate) struct Version {
    pub commit_ts: Timestamp,
    /// `None` is a tombstone.
    pub row: Option<Row>,
}

#[derive(Debug)]
pub(crate) struct TableVersions {
    /// Next `RowId` sequence; `fetch_add` under a read lock.
    pub next_sequence: AtomicU64,
    /// Version chains, strictly ascending `commit_ts`.
    pub rows: BTreeMap<RowId, Vec<Version>>,
    /// Every row that ever held a key and is not reclaimed yet.
    pub keys: BTreeMap<Value, BTreeSet<RowId>>,
}

/// Results of one GC pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    /// The horizon used.
    pub horizon: Timestamp,
    /// Versions removed.
    pub versions_removed: usize,
    /// Rows removed entirely.
    pub rows_removed: usize,
}

/// Version chains, key index and catalog history.
#[derive(Debug, Default)]
pub(crate) struct VersionStore {
    /// Table DDL, ascending catalog version (versions are shared with `projections` and
    /// `indexes`).
    pub catalog: Vec<CatalogEntry>,
    /// Projection DDL, ascending catalog version.
    pub projections: Vec<ProjectionEntry>,
    /// Index DDL, ascending catalog version.
    pub indexes: Vec<IndexEntry>,
    /// Coverage lower bound: the highest horizon GC applied (or `visible_ts` after recovery).
    pub lower: Timestamp,
    /// Coverage upper bound: the last applied commit.
    pub applied_through: Timestamp,
    pub tables: BTreeMap<TableId, TableVersions>,
}

/// The visible version of a chain at `ts`, `None` if absent or a tombstone.
fn visible_in(chain: &[Version], ts: Timestamp) -> Option<&Row> {
    chain.iter().rev().find(|v| v.commit_ts <= ts)?.row.as_ref()
}

impl VersionStore {
    pub fn catalog_version_at(&self, ts: Timestamp) -> CatalogVersion {
        let tables = self
            .catalog
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let projections = self
            .projections
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let indexes = self
            .indexes
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        tables
            .chain(projections)
            .chain(indexes)
            .max()
            .unwrap_or(CatalogVersion::ZERO)
    }

    pub fn latest_catalog_version(&self) -> CatalogVersion {
        let t = self.catalog.last().map(|e| e.version);
        let p = self.projections.last().map(|e| e.version);
        let i = self.indexes.last().map(|e| e.version);
        t.max(p).max(i).unwrap_or(CatalogVersion::ZERO)
    }

    pub fn index_def(&self, version: CatalogVersion, index: IndexId) -> Result<&IndexDef> {
        self.indexes
            .iter()
            .take_while(|e| e.version <= version)
            .map(|e| &e.def)
            .find(|d| d.id == index)
            .ok_or(Error::UnknownIndex { index })
    }

    pub fn index_by_name(&self, version: CatalogVersion, name: &str) -> Option<IndexId> {
        self.indexes
            .iter()
            .take_while(|e| e.version <= version)
            .find(|e| e.def.name == name)
            .map(|e| e.def.id)
    }

    /// Adds an index definition created at `commit_ts`.
    pub fn add_index(&mut self, entry: IndexEntry) {
        self.applied_through = self.applied_through.max(entry.commit_ts);
        self.indexes.push(entry);
    }

    pub fn projection_def(
        &self,
        version: CatalogVersion,
        projection: ProjectionId,
    ) -> Result<&ProjectionDef> {
        self.projections
            .iter()
            .take_while(|e| e.version <= version)
            .map(|e| &e.def)
            .find(|d| d.id == projection)
            .ok_or(Error::UnknownProjection { projection })
    }

    pub fn projection_by_name(&self, version: CatalogVersion, name: &str) -> Option<ProjectionId> {
        self.projections
            .iter()
            .take_while(|e| e.version <= version)
            .find(|e| e.def.name == name)
            .map(|e| e.def.id)
    }

    /// Adds a projection definition created at `commit_ts`.
    pub fn add_projection(&mut self, entry: ProjectionEntry) {
        self.applied_through = self.applied_through.max(entry.commit_ts);
        self.projections.push(entry);
    }

    pub fn table_def(&self, version: CatalogVersion, table: TableId) -> Result<&TableDef> {
        self.catalog
            .iter()
            .take_while(|e| e.version <= version)
            .map(|e| &e.def)
            .find(|d| d.id == table)
            .ok_or(Error::UnknownTable { table })
    }

    pub fn table_by_name(&self, version: CatalogVersion, name: &str) -> Result<TableId> {
        self.catalog
            .iter()
            .take_while(|e| e.version <= version)
            .find(|e| e.def.name == name)
            .map(|e| e.def.id)
            .ok_or_else(|| Error::UnknownTableName {
                name: name.to_owned(),
            })
    }

    pub fn table(&self, table: TableId) -> &TableVersions {
        &self.tables[&table]
    }

    /// Asserts (debug builds) that a read at `ts` is inside coverage (Phase 3 contract).
    fn check_covered(&self, table: TableId, ts: Timestamp) {
        if cfg!(debug_assertions) {
            let coverage = crate::repr::Representation::coverage(self, table);
            assert!(
                coverage.is_some_and(|c| c.contains(ts)),
                "read of table {table} at {ts} outside coverage {coverage:?}"
            );
        }
    }

    /// Committed live rows at `ts`.
    pub fn committed_at(&self, table: TableId, ts: Timestamp) -> BTreeMap<RowId, Row> {
        self.check_covered(table, ts);
        self.table(table)
            .rows
            .iter()
            .filter_map(|(id, chain)| visible_in(chain, ts).map(|r| (*id, r.clone())))
            .collect()
    }

    /// Each row's retained versions at `horizon` (the version visible at `horizon`, then all
    /// newer ones, ADR 0006), oldest first, with commit timestamps; `None` is a tombstone. Rows
    /// without any are skipped.
    pub fn retained_at(
        &self,
        table: TableId,
        horizon: Timestamp,
    ) -> impl Iterator<Item = (RowId, Vec<(Timestamp, Option<&Row>)>)> {
        self.table(table)
            .rows
            .iter()
            .filter_map(move |(id, chain)| {
                let start = chain
                    .iter()
                    .rposition(|v| v.commit_ts <= horizon)
                    .unwrap_or(0);
                let versions: Vec<(Timestamp, Option<&Row>)> = chain[start..]
                    .iter()
                    .map(|v| (v.commit_ts, v.row.as_ref()))
                    .collect();
                (!versions.is_empty()).then_some((*id, versions))
            })
    }

    /// The committed row visible at `ts`.
    pub fn visible(&self, table: TableId, id: RowId, ts: Timestamp) -> Option<&Row> {
        self.check_covered(table, ts);
        visible_in(self.table(table).rows.get(&id)?, ts)
    }

    /// Committed rows visible at `ts` with key in a non-empty `range`, in key order.
    pub fn scan_key_range(
        &self,
        table: TableId,
        range: &KeyRange,
        ts: Timestamp,
    ) -> Vec<(RowId, Row)> {
        self.check_covered(table, ts);
        let t = self.table(table);
        t.keys
            .range::<Value, _>(range.bounds())
            .filter_map(|(_, ids)| {
                ids.iter()
                    .find_map(|id| visible_in(&t.rows[id], ts).map(|row| (*id, row.clone())))
            })
            .collect()
    }

    /// Rows that ever held `key` (not reclaimed).
    pub fn key_rows(&self, table: TableId, key: &Value) -> impl Iterator<Item = RowId> + '_ {
        self.table(table)
            .keys
            .get(key)
            .into_iter()
            .flatten()
            .copied()
    }

    /// Whether the row has a version committed after `ts`.
    pub fn changed_after(&self, table: TableId, id: RowId, ts: Timestamp) -> bool {
        self.table(table)
            .rows
            .get(&id)
            .is_some_and(|c| c.last().is_some_and(|v| v.commit_ts > ts))
    }

    /// Whether any row holding `key` has a version committed after `ts`.
    pub fn key_changed_after(&self, table: TableId, key: &Value, ts: Timestamp) -> bool {
        self.key_rows(table, key)
            .any(|id| self.changed_after(table, id, ts))
    }

    /// Adds a table created at `commit_ts`.
    pub fn add_table(&mut self, entry: CatalogEntry, next_sequence: u64) {
        self.applied_through = self.applied_through.max(entry.commit_ts);
        self.tables.insert(
            entry.def.id,
            TableVersions {
                next_sequence: AtomicU64::new(next_sequence),
                rows: BTreeMap::new(),
                keys: BTreeMap::new(),
            },
        );
        self.catalog.push(entry);
    }

    /// Adds a row version during recovery (one version per live row).
    pub fn restore_row(&mut self, table: TableId, id: RowId, commit_ts: Timestamp, row: Row) {
        let key = self.table_key(table, &row);
        let t = self.tables.get_mut(&table).expect("restored table exists");
        t.keys.entry(key).or_default().insert(id);
        t.rows.insert(
            id,
            vec![Version {
                commit_ts,
                row: Some(row),
            }],
        );
    }

    fn table_key(&self, table: TableId, row: &Row) -> Value {
        let def = &self
            .catalog
            .iter()
            .find(|e| e.def.id == table)
            .expect("table in catalog")
            .def;
        def.key_of(row).clone()
    }

    /// Appends one version per mutation (commit step 5).
    pub fn apply_commit(&mut self, record: &CommitRecord) {
        debug_assert!(
            record.commit_ts > self.applied_through,
            "commits apply in order"
        );
        self.applied_through = record.commit_ts;
        for m in &record.mutations {
            let key = match &m.op {
                MutationOp::Put(row) => Some(self.table_key(m.table, row)),
                MutationOp::Delete => None,
            };
            let t = self.tables.get_mut(&m.table).expect("validated table");
            if let Some(key) = key {
                t.keys.entry(key).or_default().insert(m.row_id);
            }
            let row = match &m.op {
                MutationOp::Put(row) => Some(row.clone()),
                MutationOp::Delete => None,
            };
            t.rows.entry(m.row_id).or_default().push(Version {
                commit_ts: record.commit_ts,
                row,
            });
        }
    }

    /// Reclaims versions no snapshot at or above `horizon` can see (ADR 0006).
    pub fn gc(&mut self, horizon: Timestamp) -> GcStats {
        self.lower = self.lower.max(horizon);
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        let defs: BTreeMap<TableId, TableDef> = self
            .catalog
            .iter()
            .map(|e| (e.def.id, e.def.clone()))
            .collect();
        for (id, table) in &mut self.tables {
            let def = &defs[id];
            let mut emptied = Vec::new();
            for (row_id, chain) in &mut table.rows {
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
                        .map(|r| def.key_of(r).clone());
                    stats.versions_removed += first_kept;
                    chain.drain(..first_kept);
                    if chain.is_empty() {
                        emptied.push((*row_id, key));
                    }
                }
            }
            for (row_id, key) in emptied {
                table.rows.remove(&row_id);
                stats.rows_removed += 1;
                if let Some(key) = key
                    && let Some(set) = table.keys.get_mut(&key)
                {
                    set.remove(&row_id);
                    if set.is_empty() {
                        table.keys.remove(&key);
                    }
                }
            }
        }
        stats
    }
}

impl crate::repr::Representation for VersionStore {
    fn coverage(&self, table: TableId) -> Option<SnapshotInterval> {
        let created = self.catalog.iter().find(|e| e.def.id == table)?.commit_ts;
        Some(SnapshotInterval {
            lower: self.lower.max(created),
            upper: self.applied_through,
        })
    }

    fn apply(&mut self, record: &Record) {
        match record {
            Record::Commit(c) => self.apply_commit(c),
            Record::Catalog(c) => match &c.change {
                CatalogChange::CreateTable(def) => self.add_table(
                    CatalogEntry {
                        commit_ts: c.commit_ts,
                        version: c.catalog_version,
                        def: def.clone(),
                    },
                    0,
                ),
                CatalogChange::CreateProjection(def) => self.add_projection(ProjectionEntry {
                    commit_ts: c.commit_ts,
                    version: c.catalog_version,
                    def: def.clone(),
                }),
                CatalogChange::CreateIndex(def) => self.add_index(IndexEntry {
                    commit_ts: c.commit_ts,
                    version: c.catalog_version,
                    def: def.clone(),
                }),
                _ => unreachable!("no other DDL exists in P0"),
            },
        }
    }

    fn prune(&mut self, horizon: Timestamp) {
        self.gc(horizon);
    }
}

/// Commit steps 5–6: apply under the store's write lock, run `before_publish` (the commit-stream
/// push, Phase 4), then publish `visible_ts`. Readers only see versions with
/// `commit_ts <= visible_ts`, so they never observe part of a transaction, and any snapshot that
/// can observe the commit finds its record already queued.
pub(crate) fn apply_and_publish(
    store: &RwLock<VersionStore>,
    visible: &AtomicU64,
    commit_ts: Timestamp,
    apply: impl FnOnce(&mut VersionStore),
    before_publish: impl FnOnce(),
) {
    apply(&mut write(store));
    before_publish();
    visible.store(commit_ts.get(), Ordering::Release);
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "outside coverage")]
    fn reads_outside_coverage_panic_in_debug_builds() {
        let mut store = VersionStore::default();
        store.gc(Timestamp::new(5));
        store.applied_through = Timestamp::new(9);
        let _ = store.visible(
            TableId::ZERO,
            RowId::new(nexdb_core::PartitionId::ZERO, 0),
            Timestamp::new(3),
        );
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::sync::{Arc, read};
    use nexdb_core::{ColumnDef, ColumnId, DataType, PartitionId, TxnId};
    use nexdb_log::RowMutation;

    /// (c) A reader that pinned `T` (loaded `visible_ts`) never observes a version with
    /// `commit_ts > T`, using the engine's own apply-and-publish code.
    #[test]
    fn loom_reader_never_sees_unpublished_versions() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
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
            let mut store = VersionStore::default();
            store.add_table(
                CatalogEntry {
                    commit_ts: Timestamp::new(1),
                    version: CatalogVersion::new(1),
                    def,
                },
                0,
            );
            let store = Arc::new(RwLock::new(store));
            let visible = Arc::new(AtomicU64::new(1));
            let (s1, v1) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = CommitRecord {
                    commit_ts: Timestamp::new(2),
                    txn_id: TxnId::new(1),
                    catalog_version: CatalogVersion::new(1),
                    mutations: (0..2)
                        .map(|i| RowMutation {
                            table: TableId::ZERO,
                            row_id: RowId::new(PartitionId::ZERO, i),
                            op: MutationOp::Put(Row::new(vec![Value::Int64(i as i64)])),
                        })
                        .collect(),
                };
                apply_and_publish(
                    &s1,
                    &v1,
                    Timestamp::new(2),
                    |s| s.apply_commit(&record),
                    || (),
                );
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let rows = read(&store).committed_at(TableId::ZERO, read_ts).len();
            let expected = if read_ts == Timestamp::new(2) { 2 } else { 0 };
            assert_eq!(
                rows, expected,
                "snapshot {read_ts} must see exactly the commits <= it"
            );
            writer.join().unwrap();
        });
    }

    /// A reader that observes `visible_ts = k` finds record `k` already queued on every
    /// subscription (Phase 4: push inside the commit section, before publication).
    #[test]
    fn loom_published_commits_are_already_queued() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let store = Arc::new(RwLock::new(VersionStore::default()));
            let visible = Arc::new(AtomicU64::new(1));
            let sub = std::sync::Arc::new(crate::stream::Subscription::new(4));
            let (s1, v1, sub1) = (store.clone(), visible.clone(), sub.clone());
            let writer = loom::thread::spawn(move || {
                let record = Record::Commit(CommitRecord {
                    commit_ts: Timestamp::new(2),
                    txn_id: TxnId::new(1),
                    catalog_version: CatalogVersion::new(0),
                    mutations: Vec::new(),
                });
                apply_and_publish(
                    &s1,
                    &v1,
                    Timestamp::new(2),
                    |_| (),
                    || {
                        sub1.push(std::sync::Arc::new(record));
                    },
                );
            });
            if visible.load(Ordering::Acquire) == 2 {
                assert_eq!(sub.len(), 1, "record 2 is queued before visible_ts = 2");
            }
            writer.join().unwrap();
        });
    }
}
