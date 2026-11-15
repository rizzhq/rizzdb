//! The catalog history and the per-table authorities (Phase 2 spec, "Catalog history";
//! Phase 8 spec, "Catalog and tables").

use std::collections::BTreeMap;
use std::sync::Arc;

use nexdb_core::{
    CatalogVersion, Error, IndexDef, IndexId, ProjectionDef, ProjectionId, Result, TableDef,
    TableId, Timestamp,
};
use nexdb_log::CommitRecord;
#[cfg(all(test, loom))]
use nexdb_log::RowMutation;
use nexdb_log::recovery::OwnedPrev;

use crate::authority::{Applied, Prev};
use crate::locks::{LockClass, LockStats};
use crate::sync::{AtomicU64, Ordering, RwLock};
use crate::table::Table;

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

/// One GC step of an authority (Phase 10 spec, "Authority trait changes").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneStep {
    /// What the step reclaimed.
    pub stats: GcStats,
    /// Change-list entries at or below the horizon remain (step again).
    pub more: bool,
}

/// The catalog history: every DDL step with its commit timestamp and catalog version
/// (Phase 2 spec, "Catalog history"), unchanged from P0.
#[derive(Debug, Default)]
pub(crate) struct Catalog {
    /// Table DDL, ascending catalog version (versions are shared with `projections` and
    /// `indexes`).
    pub tables: Vec<CatalogEntry>,
    /// Projection DDL, ascending catalog version.
    pub projections: Vec<ProjectionEntry>,
    /// Index DDL, ascending catalog version.
    pub indexes: Vec<IndexEntry>,
}

/// The catalog and every table, behind the engine's store lock (Phase 8 spec,
/// "Catalog and tables"). Readers hold the lock only to resolve the catalog and clone a
/// table handle; tables synchronize internally. Lock order: commit mutex, store lock,
/// authority lock.
#[derive(Default)]
pub(crate) struct Store {
    pub catalog: Catalog,
    pub tables: BTreeMap<TableId, Arc<Table>>,
    /// Per table, the timestamp of the last commit that mutated it (Phase 14 spec, "Types and
    /// interfaces"): stored (Relaxed) by [`Store::apply_commit`] in the commit section for every
    /// commit, whatever the representations' lifecycles, and read by the checkpoint capture in
    /// the commit section, so exact there. A checkpoint raises a persisted representation only
    /// when its table's value is at or below the entry's `replay_from` (review finding 14-1).
    /// Generalizes the full-state authorities' `last_mutation_ts` (13a) to every authority kind.
    pub last_mutation: BTreeMap<TableId, std::sync::atomic::AtomicU64>,
}

impl Catalog {
    pub fn catalog_version_at(&self, ts: Timestamp) -> CatalogVersion {
        let tables = self
            .tables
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
        let t = self.tables.last().map(|e| e.version);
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
        self.projections.push(entry);
    }

    /// Table `table`'s newest definition at or below `version` (Phase 16: a table has one
    /// entry per definition).
    pub fn table_def(&self, version: CatalogVersion, table: TableId) -> Result<&TableDef> {
        let n = self.tables.partition_point(|e| e.version <= version);
        self.tables[..n]
            .iter()
            .rev()
            .map(|e| &e.def)
            .find(|d| d.id == table)
            .ok_or(Error::UnknownTable { table })
    }

    /// The table named `name` at `version` (table names never change).
    pub fn table_by_name(&self, version: CatalogVersion, name: &str) -> Result<TableId> {
        self.tables
            .iter()
            .take_while(|e| e.version <= version)
            .find(|e| e.def.name == name)
            .map(|e| e.def.id)
            .ok_or_else(|| Error::UnknownTableName {
                name: name.to_owned(),
            })
    }

    /// The number of tables (Phase 16: entries are per definition, ids are dense).
    pub fn table_count(&self) -> usize {
        self.tables
            .iter()
            .map(|e| e.def.id.get() as usize + 1)
            .max()
            .unwrap_or(0)
    }

    /// Table `table`'s newest definition.
    #[cfg(all(test, loom))]
    pub fn latest_table_def(&self, table: TableId) -> Result<&TableDef> {
        self.table_def(CatalogVersion::new(u64::MAX), table)
    }

    /// Adds a table definition created at `entry.commit_ts`.
    ///
    /// `ColumnId` is an index into an append-only slot list (ADR 0020): a later definition of
    /// the same table only appends slots, never removes or reorders one (asserted in debug
    /// builds).
    pub fn add_table(&mut self, entry: CatalogEntry) {
        if let Some(previous) = self.tables.iter().rev().find(|e| e.def.id == entry.def.id) {
            debug_assert!(
                columns_extend(&previous.def, &entry.def),
                "table {}: a catalog append removed or reordered a column slot",
                entry.def.id
            );
        }
        self.tables.push(entry);
    }
}

/// Whether `next` keeps every column slot of `previous` in place (same type and nullability;
/// names may change) and the same primary key (ADR 0020).
pub(crate) fn columns_extend(previous: &TableDef, next: &TableDef) -> bool {
    next.columns.len() >= previous.columns.len()
        && previous
            .columns
            .iter()
            .zip(&next.columns)
            .all(|(a, b)| a.data_type == b.data_type && a.nullable == b.nullable)
        && previous.primary_key == next.primary_key
}

impl Store {
    /// A table that exists in the catalog.
    ///
    /// # Panics
    ///
    /// If the table has no storage (callers resolve it in the catalog first).
    pub fn table(&self, table: TableId) -> &Arc<Table> {
        self.tables
            .get(&table)
            .unwrap_or_else(|| panic!("table {table} has no storage"))
    }

    /// Adds a table and its storage (one store write hold, before publication).
    pub fn add_table(&mut self, entry: CatalogEntry, table: Arc<Table>) {
        debug_assert_eq!(table.id, entry.def.id, "the table's own entry");
        self.tables.insert(entry.def.id, table);
        self.last_mutation
            .insert(entry.def.id, std::sync::atomic::AtomicU64::new(0));
        self.catalog.add_table(entry);
    }

    /// The timestamp of the last commit that mutated `table` (0 if none since the engine
    /// started, or none replayed by its recovery).
    pub fn last_mutation(&self, table: TableId) -> Timestamp {
        Timestamp::new(
            self.last_mutation
                .get(&table)
                .map_or(0, |t| t.load(std::sync::atomic::Ordering::Relaxed)),
        )
    }

    /// Raises `table`'s last-mutation timestamp to `ts` (monotone, `fetch_max`: code review of
    /// item 5a, M1): commits in the commit section, and the engine start after recovery (the
    /// last replayed mutation), which can never lower what a commit stored.
    pub fn set_last_mutation(&self, table: TableId, ts: Timestamp) {
        if let Some(t) = self.last_mutation.get(&table) {
            t.fetch_max(ts.get(), std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Commit step 5: applies a commit to every table, an empty slice for tables it does not
    /// touch (ADR 0013; Phase 21 item 4a makes the apply touched-only, ADR 0024). `prevs[i]` is the
    /// version mutation `i` supersedes (`Applied::prev`).
    pub fn apply_commit(&self, record: &CommitRecord, prevs: &[Option<OwnedPrev>]) {
        debug_assert_eq!(record.mutations.len(), prevs.len(), "one prev per mutation");
        let mut by_table: BTreeMap<TableId, Vec<Applied<'_>>> = BTreeMap::new();
        for (m, p) in record.mutations.iter().zip(prevs) {
            by_table.entry(m.table).or_default().push(Applied {
                mutation: m,
                prev: p.as_ref().map(|p| Prev {
                    len: p.len,
                    key: &p.key,
                }),
            });
        }
        debug_assert!(
            by_table.keys().all(|t| self.tables.contains_key(t)),
            "commit to an unknown table"
        );
        for (id, table) in &self.tables {
            let mutations = by_table.get(id).map_or(&[][..], Vec::as_slice);
            table.sink.apply(record.commit_ts, mutations);
        }
        for table in by_table.keys() {
            self.set_last_mutation(*table, record.commit_ts);
        }
    }

    /// **Tests:** [`Store::apply_commit`] with each mutation's `prev` read from its authority
    /// at `applied_through` (what `Txn::prepare` computes from the transaction's reads).
    #[cfg(all(test, loom))]
    pub fn apply_test_commit(&self, record: &CommitRecord) {
        let prevs: Vec<Option<OwnedPrev>> = record
            .mutations
            .iter()
            .map(|m| {
                let table = &self.tables[&m.table];
                let row = table
                    .reader
                    .get(table.sink.applied_through(), m.row_id)
                    .expect("the reference authority never fails a read")?;
                let def = self
                    .catalog
                    .latest_table_def(m.table)
                    .expect("table in the catalog");
                Some(OwnedPrev {
                    len: u32::try_from(nexdb_log::codec::row_len(&row)).expect("row fits"),
                    key: def.key_of(&row).clone(),
                })
            })
            .collect();
        self.apply_commit(record, &prevs);
    }

    /// Advances every table over a DDL commit (no mutations).
    pub fn apply_ddl(&self, commit_ts: Timestamp) {
        for table in self.tables.values() {
            table.sink.apply(commit_ts, &[]);
        }
    }
}

/// Commit steps 5–6: apply under the store's read lock (authorities synchronize internally),
/// run `before_publish` (the commit-stream push, Phase 4), then publish `visible_ts`. Readers
/// only see versions with `commit_ts <= visible_ts`, so they never observe part of a
/// transaction, on one table or across tables, and any snapshot that can observe the commit
/// finds its record already queued.
pub(crate) fn apply_and_publish(
    locks: &LockStats,
    store: &RwLock<Store>,
    visible: &AtomicU64,
    commit_ts: Timestamp,
    apply: impl FnOnce(&Store),
    before_publish: impl FnOnce(),
) {
    apply(&locks.read(store, LockClass::Store));
    before_publish();
    visible.store(commit_ts.get(), Ordering::Release);
}

/// [`apply_and_publish`] for DDL. Every authority is advanced to `commit_ts` under the store's
/// **read** lock, like a data commit (the caller's commit mutex excludes other commits, so no
/// authority write-lock wait happens under the store write lock); then `change` updates the
/// catalog (and adds a new table's authority) under a short write hold. The new catalog
/// entries carry `commit_ts`, so a snapshot below it does not resolve them, and the commit is
/// visible only after `visible_ts` is published.
pub(crate) fn apply_ddl_and_publish(
    locks: &LockStats,
    store: &RwLock<Store>,
    visible: &AtomicU64,
    commit_ts: Timestamp,
    change: impl FnOnce(&mut Store),
    before_publish: impl FnOnce(),
) {
    locks.read(store, LockClass::Store).apply_ddl(commit_ts);
    change(&mut locks.write(store, LockClass::Store));
    before_publish();
    visible.store(commit_ts.get(), Ordering::Release);
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use nexdb_core::{ColumnDef, ColumnId, DataType};

    fn def(columns: &[(&str, DataType)]) -> TableDef {
        TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: columns
                .iter()
                .map(|(name, data_type)| ColumnDef {
                    name: (*name).to_owned(),
                    data_type: *data_type,
                    nullable: false,
                })
                .collect(),
            primary_key: ColumnId::ZERO,
            storage: Default::default(),
            evolution: Default::default(),
        }
    }

    fn entry(ts: u64, def: TableDef) -> CatalogEntry {
        CatalogEntry {
            commit_ts: Timestamp::new(ts),
            version: CatalogVersion::new(ts),
            def,
        }
    }

    /// ADR 0020: appending slots (and renaming) keeps every `ColumnId`.
    #[test]
    fn column_slots_may_be_appended_and_renamed() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(1, def(&[("k", DataType::Int64)])));
        catalog.add_table(entry(
            2,
            def(&[("key", DataType::Int64), ("v", DataType::Text)]),
        ));
        assert_eq!(catalog.tables.len(), 2);
    }

    /// ADR 0020: no catalog append may reorder column slots.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "removed or reordered a column slot")]
    fn reordering_column_slots_panics_in_debug_builds() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(
            1,
            def(&[("k", DataType::Int64), ("v", DataType::Text)]),
        ));
        catalog.add_table(entry(
            2,
            def(&[
                ("k", DataType::Int64),
                ("w", DataType::Bool),
                ("v", DataType::Text),
            ]),
        ));
    }

    /// ADR 0020: no catalog append may remove a column slot.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "removed or reordered a column slot")]
    fn removing_column_slots_panics_in_debug_builds() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(
            1,
            def(&[("k", DataType::Int64), ("v", DataType::Text)]),
        ));
        catalog.add_table(entry(2, def(&[("k", DataType::Int64)])));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::reference::RefAuthority;
    use crate::sync::read;
    use nexdb_core::{ColumnDef, ColumnId, DataType, PartitionId, Row, RowId, TxnId, Value};
    use nexdb_log::{MutationOp, Record};

    /// A store with `n` one-column tables created at 1, each with a reference authority.
    fn store_with_tables(n: u32) -> Store {
        let mut store = Store::default();
        for t in 0..n {
            let def = TableDef {
                id: TableId::new(t),
                name: format!("t{t}"),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                }],
                primary_key: ColumnId::ZERO,
                storage: Default::default(),
                evolution: Default::default(),
            };
            let authority = Arc::new(Table::new(
                def.id,
                Arc::new(RefAuthority::new(
                    def.clone(),
                    Timestamp::new(1),
                    0,
                    Arc::default(),
                )),
                None,
            ));
            store.add_table(
                CatalogEntry {
                    commit_ts: Timestamp::new(1),
                    version: CatalogVersion::new(u64::from(t) + 1),
                    def,
                },
                authority,
            );
        }
        store
    }

    /// A commit at 2 putting rows `0..rows` into each of `tables`.
    fn commit_2(tables: &[u32], rows: u64) -> CommitRecord {
        CommitRecord {
            commit_ts: Timestamp::new(2),
            txn_id: TxnId::new(1),
            catalog_version: CatalogVersion::new(1),
            mutations: tables
                .iter()
                .flat_map(|t| {
                    (0..rows).map(move |i| RowMutation {
                        table: TableId::new(*t),
                        row_id: RowId::new(PartitionId::ZERO, i),
                        op: MutationOp::Put(Row::new(vec![Value::Int64(i as i64)])),
                    })
                })
                .collect(),
        }
    }

    /// The reader side of the engine (Phase 8): the store lock only resolves the authority,
    /// row work runs after it is released.
    fn rows_at(store: &RwLock<Store>, table: u32, ts: Timestamp) -> usize {
        let table = read(store).table(TableId::new(table)).clone();
        crate::table::read_all(&*table.reader, ts, crate::locks::WORK_BOUND)
            .expect("the reference authority never fails a read")
            .len()
    }

    /// (c) A reader that pinned `T` (loaded `visible_ts`) never observes a version with
    /// `commit_ts > T`, using the engine's own apply-and-publish code.
    #[test]
    fn loom_reader_never_sees_unpublished_versions() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let store = crate::sync::Arc::new(RwLock::new(store_with_tables(1)));
            let visible = crate::sync::Arc::new(AtomicU64::new(1));
            let (s1, v1) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = commit_2(&[0], 2);
                apply_and_publish(
                    &LockStats::default(),
                    &s1,
                    &v1,
                    Timestamp::new(2),
                    |s| s.apply_test_commit(&record),
                    || (),
                );
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let rows = rows_at(&store, 0, read_ts);
            let expected = if read_ts == Timestamp::new(2) { 2 } else { 0 };
            assert_eq!(
                rows, expected,
                "snapshot {read_ts} must see exactly the commits <= it"
            );
            writer.join().unwrap();
        });
    }

    /// Atomic multi-table visibility (Phase 8 spec): a reader never sees one table's part of a
    /// commit without the other's, although each authority applies it under its own lock.
    #[test]
    fn loom_two_table_commit_is_atomic_for_readers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let store = crate::sync::Arc::new(RwLock::new(store_with_tables(2)));
            let visible = crate::sync::Arc::new(AtomicU64::new(1));
            let (s1, v1) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = commit_2(&[0, 1], 1);
                apply_and_publish(
                    &LockStats::default(),
                    &s1,
                    &v1,
                    Timestamp::new(2),
                    |s| s.apply_test_commit(&record),
                    || (),
                );
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let first = rows_at(&store, 0, read_ts);
            let second = rows_at(&store, 1, read_ts);
            let expected = usize::from(read_ts == Timestamp::new(2));
            assert_eq!(
                (first, second),
                (expected, expected),
                "snapshot {read_ts} sees both tables' parts of commit 2 or neither"
            );
            writer.join().unwrap();
            assert_eq!(
                read(&store).table(TableId::new(1)).sink.applied_through(),
                Timestamp::new(2),
                "every authority applied the commit"
            );
        });
    }

    /// DDL (review finding 3): the authorities are advanced under a store read hold and the
    /// catalog changes in a later write hold. A reader at its snapshot resolves the new table
    /// iff it observed the DDL's `visible_ts`, and every authority it reaches covers its
    /// snapshot.
    #[test]
    fn loom_ddl_is_atomic_for_readers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let store = crate::sync::Arc::new(RwLock::new(store_with_tables(1)));
            let visible = crate::sync::Arc::new(AtomicU64::new(1));
            let (s1, v1) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let def = TableDef {
                    id: TableId::new(1),
                    name: "t1".to_owned(),
                    columns: vec![ColumnDef {
                        name: "k".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    }],
                    primary_key: ColumnId::ZERO,
                    storage: Default::default(),
                    evolution: Default::default(),
                };
                let authority = Arc::new(Table::new(
                    def.id,
                    Arc::new(RefAuthority::new(
                        def.clone(),
                        Timestamp::new(2),
                        0,
                        Arc::default(),
                    )),
                    None,
                ));
                apply_ddl_and_publish(
                    &LockStats::default(),
                    &s1,
                    &v1,
                    Timestamp::new(2),
                    |s| {
                        s.add_table(
                            CatalogEntry {
                                commit_ts: Timestamp::new(2),
                                version: CatalogVersion::new(2),
                                def,
                            },
                            authority,
                        );
                    },
                    || (),
                );
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let (found, authorities) = {
                let store = read(&store);
                let version = store.catalog.catalog_version_at(read_ts);
                let found = store.catalog.table_by_name(version, "t1").ok();
                let authorities: Vec<_> = [Some(TableId::new(0)), found]
                    .into_iter()
                    .flatten()
                    .map(|t| store.table(t).clone())
                    .collect();
                (found, authorities)
            };
            assert_eq!(
                found.is_some(),
                read_ts == Timestamp::new(2),
                "snapshot {read_ts} resolves the new table iff it sees the DDL"
            );
            for authority in authorities {
                assert!(
                    authority.sink.applied_through() >= read_ts,
                    "every resolved authority covers snapshot {read_ts}"
                );
            }
            writer.join().unwrap();
            assert_eq!(
                read(&store).table(TableId::ZERO).sink.applied_through(),
                Timestamp::new(2),
                "the DDL reached every authority"
            );
        });
    }

    /// Chunked reads are a snapshot (Phase 10 spec): a scan at pinned `T = 2` in chunks of one
    /// row, against `apply_and_publish` of `T + 1` (updating and deleting the rows) and a GC
    /// step at `T`, returns exactly the rows of `T`.
    #[test]
    fn loom_chunked_scan_is_a_snapshot() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let store = store_with_tables(1);
            store.apply_test_commit(&commit_2(&[0], 2));
            let store = crate::sync::Arc::new(RwLock::new(store));
            let visible = crate::sync::Arc::new(AtomicU64::new(2));
            let authority = read(&store).table(TableId::ZERO).clone();
            let (s1, v1) = (store.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = CommitRecord {
                    commit_ts: Timestamp::new(3),
                    txn_id: TxnId::new(2),
                    catalog_version: CatalogVersion::new(1),
                    mutations: vec![
                        RowMutation {
                            table: TableId::ZERO,
                            row_id: RowId::new(PartitionId::ZERO, 0),
                            op: MutationOp::Put(Row::new(vec![Value::Int64(9)])),
                        },
                        RowMutation {
                            table: TableId::ZERO,
                            row_id: RowId::new(PartitionId::ZERO, 1),
                            op: MutationOp::Delete,
                        },
                    ],
                };
                apply_and_publish(
                    &LockStats::default(),
                    &s1,
                    &v1,
                    Timestamp::new(3),
                    |s| s.apply_test_commit(&record),
                    || (),
                );
            });
            let gc_authority = authority.clone();
            let gc = loom::thread::spawn(move || {
                gc_authority.gc.prune(Timestamp::new(2), usize::MAX);
            });
            let rows = crate::table::read_all(&*authority.reader, Timestamp::new(2), 1)
                .expect("the reference authority never fails a read");
            let expected: Vec<(RowId, Row)> = (0..2)
                .map(|i| {
                    (
                        RowId::new(PartitionId::ZERO, i),
                        Row::new(vec![Value::Int64(i as i64)]),
                    )
                })
                .collect();
            assert_eq!(rows, expected, "the chunked scan is the snapshot at 2");
            writer.join().unwrap();
            gc.join().unwrap();
        });
    }

    /// A reader that observes `visible_ts = k` finds record `k` already queued on every
    /// subscription (Phase 4: push inside the commit section, before publication).
    #[test]
    fn loom_published_commits_are_already_queued() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let store = crate::sync::Arc::new(RwLock::new(Store::default()));
            let visible = crate::sync::Arc::new(AtomicU64::new(1));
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
                    &LockStats::default(),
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
