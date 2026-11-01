//! Transactions for NexDB (ADR 0003, 0005, 0006): the multi-version row store, the serialized
//! commit section on top of the durable layer, snapshot pins and version GC.
//!
//! Locks (Phase 2 spec, "Locks"): `commit` → `store`; the registry lock is a leaf. Every public
//! operation takes the store lock at most once.

pub mod registry;
pub mod repr;
mod store;
mod sync;
mod txn;

pub use registry::{SnapshotPin, SnapshotRegistry};
pub use repr::Representation;
pub use store::GcStats;
pub use txn::{ReadTxn, Txn};

use nexdb_core::{
    CatalogVersion, ColumnId, Error, ProjectionDef, ProjectionId, Result, TableDef, TableDefInput,
    TableId, Timestamp, TxnId,
};
use nexdb_log::{CatalogChange, CatalogRecord, Durable, DurableConfig, Record, Vfs};

use crate::store::{CatalogEntry, ProjectionEntry, VersionStore, apply_and_publish};
use crate::sync::{Arc, AtomicBool, AtomicU64, Ordering, RwLock, read, write};

/// Engine configuration.
#[derive(Clone, Debug, Default)]
pub struct EngineConfig {
    /// Durable layer configuration.
    pub durable: DurableConfig,
}

pub(crate) struct CommitSection {
    pub durable: Durable,
}

/// The transactional engine.
pub struct Engine {
    /// The commit section; a plain std mutex (not modelled by loom).
    pub(crate) commit: std::sync::Mutex<CommitSection>,
    pub(crate) poisoned: AtomicBool,
    pub(crate) visible_ts: AtomicU64,
    pub(crate) store: RwLock<VersionStore>,
    registry: Arc<SnapshotRegistry>,
    next_txn_id: AtomicU64,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("visible_ts", &self.visible_ts())
            .finish_non_exhaustive()
    }
}

impl Engine {
    fn from_durable(durable: Durable) -> Self {
        let state = durable.state();
        let mut store = VersionStore::default();
        // Catalog versions follow DDL order: sort all DDL by commit timestamp.
        let mut ddl: Vec<(Timestamp, Option<TableId>, Option<ProjectionId>)> = state
            .tables
            .values()
            .map(|t| (t.created_at, Some(t.def.id), None))
            .collect();
        ddl.extend(
            state
                .projections
                .values()
                .map(|(p, ts)| (*ts, None, Some(p.id))),
        );
        ddl.sort();
        let version_of = |ts: Timestamp| {
            CatalogVersion::new(
                ddl.iter()
                    .position(|(t, _, _)| *t == ts)
                    .expect("DDL timestamp") as u64
                    + 1,
            )
        };
        for (def, created_at) in state.projections.values() {
            store.add_projection(ProjectionEntry {
                commit_ts: *created_at,
                version: version_of(*created_at),
                def: def.clone(),
            });
        }
        for table in state.tables.values() {
            let version = version_of(table.created_at);
            store.add_table(
                CatalogEntry {
                    commit_ts: table.created_at,
                    version,
                    def: table.def.clone(),
                },
                table.next_sequence,
            );
            for (id, (ts, row)) in &table.rows {
                store.restore_row(table.def.id, *id, *ts, row.clone());
            }
        }
        let visible = state.visible_ts.get();
        debug_assert_eq!(
            state.catalog_version,
            CatalogVersion::new(ddl.len() as u64),
            "P0 catalog versions count DDL records"
        );
        // Only the latest versions exist after recovery (ADR 0006).
        store.lower = state.visible_ts;
        store.applied_through = state.visible_ts;
        let next_txn = state.next_txn_id.get();
        Self {
            commit: std::sync::Mutex::new(CommitSection { durable }),
            poisoned: AtomicBool::new(false),
            visible_ts: AtomicU64::new(visible),
            store: RwLock::new(store),
            registry: SnapshotRegistry::new(),
            next_txn_id: AtomicU64::new(next_txn),
        }
    }

    /// Creates a database in an empty directory.
    pub fn create(vfs: std::sync::Arc<dyn Vfs>, config: EngineConfig) -> Result<Self> {
        Ok(Self::from_durable(Durable::create(vfs, config.durable)?))
    }

    /// Opens and recovers a database.
    pub fn open(vfs: std::sync::Arc<dyn Vfs>, config: EngineConfig) -> Result<Self> {
        Ok(Self::from_durable(Durable::open(vfs, config.durable)?))
    }

    /// The last published commit timestamp.
    pub fn visible_ts(&self) -> Timestamp {
        Timestamp::new(self.visible_ts.load(Ordering::Acquire))
    }

    /// Whether a commit failure poisoned the engine.
    pub fn poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire) || self.commit.is_poisoned()
    }

    /// Begins a transaction at the current snapshot.
    pub fn begin(&self) -> Txn<'_> {
        let pin = SnapshotRegistry::pin_current(&self.registry, &self.visible_ts);
        let txn_id = TxnId::new(self.next_txn_id.fetch_add(1, Ordering::Relaxed));
        Txn::new(self, pin, txn_id)
    }

    /// A read-only view at a historical timestamp, pinned while it lives.
    pub fn read_at(&self, ts: Timestamp) -> Result<ReadTxn<'_>> {
        let pin = SnapshotRegistry::pin_at(&self.registry, ts, &self.visible_ts)?;
        Ok(ReadTxn::new(Txn::new(self, pin, TxnId::ZERO)))
    }

    /// The current GC horizon (lowest pin, or `visible_ts`).
    pub fn horizon(&self) -> Timestamp {
        self.registry.horizon(&self.visible_ts)
    }

    /// The row store's coverage for a table.
    pub fn coverage(&self, table: TableId) -> Option<nexdb_core::SnapshotInterval> {
        Representation::coverage(&*read(&self.store), table)
    }

    /// Number of pinned snapshots.
    pub fn pin_count(&self) -> usize {
        self.registry.pin_count()
    }

    /// Creates a table (auto-commit DDL).
    pub fn create_table(&self, input: TableDefInput) -> Result<(TableId, Timestamp)> {
        let Ok(mut section) = self.commit.lock() else {
            return Err(Error::Poisoned);
        };
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        // One store read for the id, version and name check (the commit lock keeps them stable).
        let (def, version) = {
            let store = read(&self.store);
            let id = TableId::new(u32::try_from(store.tables.len()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many tables".to_owned(),
                }
            })?);
            let def = TableDef {
                id,
                name: input.name,
                columns: input.columns,
                primary_key: input.primary_key,
            };
            def.validate()?;
            if store.catalog.iter().any(|e| e.def.name == def.name) {
                return Err(Error::TableExists { name: def.name });
            }
            (def, store.latest_catalog_version().next())
        };
        let id = def.id;
        let commit_ts = section.durable.state().visible_ts.next();
        let record = CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateTable(def.clone()),
        };
        match section.durable.commit(Record::Catalog(record)) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated create_table: {e}"),
        }
        apply_and_publish(&self.store, &self.visible_ts, commit_ts, |store| {
            store.add_table(
                CatalogEntry {
                    commit_ts,
                    version,
                    def,
                },
                0,
            );
        });
        Ok((id, commit_ts))
    }

    /// Creates a column projection of a table (auto-commit DDL, ADR 0007/0012).
    pub fn create_projection(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(ProjectionId, Timestamp)> {
        let Ok(mut section) = self.commit.lock() else {
            return Err(Error::Poisoned);
        };
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version) = {
            let store = read(&self.store);
            let latest = store.latest_catalog_version();
            let table_def = store.table_def(latest, table)?;
            let id = ProjectionId::new(u32::try_from(store.projections.len()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many projections".to_owned(),
                }
            })?);
            let def = ProjectionDef {
                id,
                name: name.to_owned(),
                table,
                columns,
            };
            def.validate(table_def)?;
            if store.projections.iter().any(|e| e.def.name == def.name) {
                return Err(Error::TableExists { name: def.name });
            }
            (def, latest.next())
        };
        let commit_ts = section.durable.state().visible_ts.next();
        let record = CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateProjection(def.clone()),
        };
        match section.durable.commit(Record::Catalog(record)) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => {
                panic!("engine bug: durable layer rejected a validated create_projection: {e}")
            }
        }
        let id = def.id;
        apply_and_publish(&self.store, &self.visible_ts, commit_ts, |store| {
            store.add_projection(ProjectionEntry {
                commit_ts,
                version,
                def,
            });
        });
        Ok((id, commit_ts))
    }

    /// Reclaims versions below the GC horizon.
    pub fn gc(&self) -> GcStats {
        let horizon = self.registry.horizon(&self.visible_ts);
        write(&self.store).gc(horizon)
    }

    /// Writes a checkpoint of the committed state.
    pub fn checkpoint(&self) -> Result<()> {
        let Ok(mut section) = self.commit.lock() else {
            return Err(Error::Poisoned);
        };
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        section.durable.checkpoint()
    }

    /// Number of keys in a table's key index (tests and measurements).
    pub fn key_index_len(&self, table: TableId) -> usize {
        read(&self.store)
            .tables
            .get(&table)
            .map_or(0, |t| t.keys.len())
    }

    /// The latest committed version of every live row with its commit timestamp.
    pub fn latest_versions(
        &self,
        table: TableId,
    ) -> Vec<(nexdb_core::RowId, Timestamp, nexdb_core::Row)> {
        let store = read(&self.store);
        let at = store.applied_through;
        store.tables.get(&table).map_or_else(Vec::new, |t| {
            t.rows
                .iter()
                .filter_map(|(id, chain)| {
                    let v = chain.iter().rev().find(|v| v.commit_ts <= at)?;
                    v.row.clone().map(|row| (*id, v.commit_ts, row))
                })
                .collect()
        })
    }

    /// Number of versions held for a table (tests and measurements).
    pub fn version_count(&self, table: TableId) -> usize {
        read(&self.store)
            .tables
            .get(&table)
            .map_or(0, |t| t.rows.values().map(Vec::len).sum())
    }
}
