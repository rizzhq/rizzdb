//! Opening the engine (Phase 19 split of `lib.rs`): [`EngineInner::from_parts`] and the
//! construction of table authorities, new or from their manifest components.

use nexdb_core::{Error, Result, TableDef, TableId, Timestamp};
use nexdb_log::components::TableFileReader;
use nexdb_log::files::corrupted;
use nexdb_log::manifest::{FullStateEntry, TableComponent};
use nexdb_log::{CatalogChange, CatalogHistory, Checkpointer, Durable, Vfs};

use crate::catalog::{
    CatalogEntry, CatalogSnapshot, IndexEntry, Lifecycle, LifecycleEntry, ProjectionEntry,
};
use crate::lsm::LsmAuthority;
use crate::reference::RefAuthority;
use crate::sync::{Arc, AtomicBool, AtomicU64, RwLock};
use crate::table::TableStorage;
use crate::{
    CaptureProbeCell, CommitSection, EngineConfig, EngineInner, ProjectionStats, RepId,
    RetentionCounters, RowStorage, SnapshotRegistry, Table, anatomy, columnar, conflict, index,
    loaded, locks, lsm, persist, projection, synchronous, testing,
};

/// Phase 15: a manifest component that does not match the catalog's storage of its table.
pub(crate) fn component_mismatch(def: &TableDef, kind: &str) -> Error {
    Error::CheckpointCorrupted {
        file: "manifest".to_owned(),
        reason: format!(
            "table {} of storage {:?} has {kind} component",
            def.name, def.storage
        ),
    }
}

/// `Unsupported` for an LSM table (row- or column-primary) opened or created under
/// `RowStorage::Reference`.
pub(crate) fn lsm_unsupported(name: &str) -> Error {
    Error::Unsupported {
        message: format!("table {name} is stored as an LSM tree"),
    }
}

impl EngineInner {
    /// The engine state of a created or recovered database: the durable layer (its meta state
    /// at `visible_ts`), the checkpointer, the catalog history at `visible_ts`, every table's
    /// authority (opened, replayed and ended, or created), the lock statistics they record to.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        durable: Durable,
        checkpointer: Checkpointer,
        history: std::sync::Arc<CatalogHistory>,
        tables: std::collections::BTreeMap<TableId, std::sync::Arc<Table>>,
        locks: std::sync::Arc<locks::LockStats>,
        mut config: EngineConfig,
        vfs: std::sync::Arc<dyn Vfs>,
        lsm_env: std::sync::Arc<lsm::LsmEnv>,
        recovered: loaded::Recovered,
    ) -> Self {
        let loaded::Recovered {
            states,
            attach,
            last_mutation,
        } = recovered;
        let mut authorities = tables;
        let meta = durable.meta().clone();
        // Phase 20: the WAL was synced through the recovered (or created) state.
        debug_assert_eq!(durable.synced_through(), meta.visible_ts);
        let sync_point = durable.sync_point().ok();
        let wal_spare = durable.wal_spare_maker();
        let recovery = durable.recovery_report().clone();
        let wal_appended = durable.appended_counter();
        // The LSM authorities measure the WAL they hold back on this open's counter (work
        // item 9); every open builds its own environment.
        // A reused environment would measure against another open's WAL positions (rule A's
        // bound): an invariant violation, so a hard check in every build (code review of
        // item 9, L3). Every open path builds a fresh environment.
        let fresh = lsm_env.wal.set(wal_appended.clone()).is_ok();
        assert!(fresh, "an LSM environment serves one engine open");
        let progress = lsm_env.progress.clone();
        let clock_wake: std::sync::Arc<dyn Fn() + Send + Sync> =
            std::sync::Arc::new(move || progress.bump());
        config
            .clock
            .on_advance(std::sync::Arc::downgrade(&clock_wake));
        debug_assert_eq!(
            history.version_at(meta.visible_ts),
            meta.catalog_version,
            "the history follows the catalog"
        );
        // The catalog in DDL order, with the versions and timestamps of the history.
        let mut store = CatalogSnapshot::default();
        for r in history.records() {
            match &r.change {
                CatalogChange::CreateTable(def) => {
                    let authority = authorities
                        .remove(&def.id)
                        .expect("engine bug: a table of the history has no authority");
                    let entry = CatalogEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        def: def.clone(),
                    };
                    store.add_table(entry, authority);
                }
                CatalogChange::CreateProjection(def) => {
                    store.catalog.add_projection(ProjectionEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        def: def.clone(),
                    });
                }
                CatalogChange::CreateIndex(def) => store.catalog.add_index(IndexEntry {
                    commit_ts: r.commit_ts,
                    version: r.catalog_version,
                    def: def.clone(),
                }),
                // Phase 16: the table's definition from this record on.
                CatalogChange::AlterTable { table, .. } => {
                    let (def, _) = history
                        .table_at(*table, r.commit_ts)
                        .expect("engine bug: an altered table of the history");
                    store.catalog.add_table(CatalogEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        def: def.clone(),
                    });
                }
                // Phase 23 (ADR 0030): readiness and drops. The representations of a dropped
                // index or projection are never built (`DurableMeta::live_projections`,
                // `bitmap_indexes`).
                CatalogChange::IndexReady { index } => {
                    store.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        change: Lifecycle::IndexReady(*index),
                    })
                }
                CatalogChange::DropIndex { index } => store.catalog.add_lifecycle(LifecycleEntry {
                    commit_ts: r.commit_ts,
                    version: r.catalog_version,
                    change: Lifecycle::DropIndex(*index),
                }),
                CatalogChange::DropProjection { projection } => {
                    store.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        change: Lifecycle::DropProjection(*projection),
                    });
                }
                other => unreachable!("engine bug: catalog change {other:?} has no engine form"),
            }
        }
        debug_assert!(
            authorities.is_empty(),
            "every authority is a table of the history"
        );
        // Phase 14 recovery step 7 (code review of item 5a, M1): the tables' last-mutation
        // timestamps start at the last replayed commit that mutated them, before any storage
        // task, checkpoint or `RepPersist` exists.
        for (table, ts) in last_mutation {
            if let Some(t) = store.tables.get(&table) {
                t.note_mutation(ts);
            }
        }
        // Recovery's re-persist is done (or the database was just created): durable flush
        // installs may start (Phase 13b, review 13b-3.2).
        for storage in store.tables.values().filter_map(|t| t.storage.as_ref()) {
            storage.start_storage();
        }
        // The first catalog snapshot: the engine's cell and the commit section share it.
        let catalog = Arc::new(store);
        let visible = meta.visible_ts.get();
        let next_txn = meta.next_txn_id.get();
        // The shared states recovery created (the loaded writers hold them), and new ones for
        // representations created in the replayed tail (or every one after `create`).
        let loaded::RepStates {
            projections: mut recovered_projections,
            indexes: mut recovered_indexes,
            sync_stats,
            index_stats,
        } = states;
        let mut projections = std::collections::BTreeMap::new();
        // Phase 23: representations only (not dropped; ordered indexes are table trees).
        for (_, (def, _)) in meta.live_projections() {
            let table = &meta.tables[&def.table].def;
            let shared = recovered_projections.remove(&def.id).unwrap_or_else(|| {
                std::sync::Arc::new(projection::ProjectionShared::new(def.clone(), table))
            });
            projections.insert(def.id, shared);
        }
        let indexes = meta
            .bitmap_indexes()
            .map(|(_, (def, _))| {
                let shared = recovered_indexes.remove(&def.id).unwrap_or_else(|| {
                    let table = &meta.tables[&def.table].def;
                    Arc::new(index::IndexShared::new(
                        def.clone(),
                        table.default_of(def.bitmap_column()).clone(),
                    ))
                });
                (def.id, shared)
            })
            .collect();
        let inject_rep_panic = config.test.inject_rep_panic;
        // Phase 14 recovery step 7 (P4, ADR 0016 note): every loaded writer is attached before
        // anything can commit, in the Phase 11 attach order (root → `Attached` → `applied =
        // visible_ts`), with its `RepPersist` describing its entry in the current manifest
        // (`replay_wal = 0`, the current epoch); no subscription, no catch-up.
        let mut sync = synchronous::SyncReps::new(inject_rep_panic);
        for (mut writer, persisted) in attach {
            let control = writer.control();
            control.persist.set(persist::PersistState {
                epoch: control.epoch(),
                ..persisted
            });
            writer.attach(&locks, &mut sync.retired, meta.visible_ts);
            sync.insert(writer);
        }
        drop(sync.take_retired());
        let background = AtomicBool::new(config.executor.is_some());
        let executor = config.executor.take();
        let maintenance = meta
            .live_projections()
            .map(|(p, _)| RepId::Projection(*p))
            .chain(meta.bitmap_indexes().map(|(i, _)| RepId::Index(*i)))
            .map(|rep| (rep, std::sync::Arc::default()))
            .collect();
        Self {
            config,
            executor,
            weak: std::sync::Weak::new(),
            tasks: std::sync::Mutex::new(Some(std::collections::BTreeMap::new())),
            maintenance: std::sync::Mutex::new(maintenance),
            projections: RwLock::new(projections),
            projection_stats: ProjectionStats::default(),
            indexes: RwLock::new(indexes),
            index_stats,
            sync_stats,
            anatomy: anatomy::AnatomyStats::default(),
            commit_times: anatomy::CommitTimes::default(),
            maintenance_waiting: std::sync::atomic::AtomicUsize::new(0),
            priority_gate: (std::sync::Mutex::new(()), std::sync::Condvar::new()),
            background,
            commit: std::sync::Mutex::new(CommitSection {
                durable,
                conflicts: conflict::ConflictTable::default(),
                subscriptions: Vec::new(),
                sync,
                history,
                queue: std::collections::VecDeque::new(),
                catalog: catalog.clone(),
            }),
            checkpoint_run: std::sync::Mutex::new(()),
            manifest: std::sync::Mutex::new(checkpointer),
            vfs,
            checkpoint_hook: std::sync::Mutex::new(None),
            poisoned: AtomicBool::new(false),
            visible_ts: AtomicU64::new(visible),
            assigned_ts: AtomicU64::new(visible),
            durable_ts: AtomicU64::new(visible),
            lowest_pending_sync: AtomicU64::new(crate::pipeline::NO_PENDING_SYNC),
            leader: crate::pipeline::DurabilityLeader::new(sync_point),
            wal_spare,
            conflict_horizon: AtomicU64::new(0),
            version_horizon: AtomicU64::new(0),
            catalog: crate::root::RootCell::new(locks::LockClass::Catalog, catalog),
            registry: SnapshotRegistry::with_locks(locks.clone()),
            gc: std::sync::Mutex::new(()),
            retention: RetentionCounters::default(),
            locks,
            next_txn_id: AtomicU64::new(next_txn),
            recovery,
            lsm_env,
            storage_tasks: std::sync::Mutex::new(Some(std::collections::BTreeMap::new())),
            builds: std::sync::Mutex::default(),
            build_failures: std::sync::Mutex::default(),
            build_hook: std::sync::Mutex::new(None),
            create_index_hook: std::sync::Mutex::new(None),
            wal_appended,
            checkpoint_wal_mark: std::sync::atomic::AtomicU64::new(0),
            capture_steps: std::sync::atomic::AtomicU64::new(0),
            capture_probe: CaptureProbeCell::default(),
            _clock_wake: clock_wake,
        }
    }

    /// Constructs the authority of a table (the only place that names an authority type),
    /// by the storage kind its definition records: an LSM authority for
    /// [`TableStorage::Lsm`](nexdb_core::TableStorage), else the columnar test authority if
    /// `config.test.columnar_tables` names the table, else the reference authority. `component` is
    /// a full-state authority's installed manifest entry (`None` for a table without one; an
    /// LSM table is created without one).
    ///
    /// # Errors
    ///
    /// `Unsupported` for an LSM table under `RowStorage::Reference` (Phase 13b: a table created
    /// in a replayed tail keeps its kind, and the reference configuration cannot open it).
    pub(crate) fn new_authority(
        config: &EngineConfig,
        locks: &std::sync::Arc<locks::LockStats>,
        env: &std::sync::Arc<lsm::LsmEnv>,
        def: &TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        component: Option<TableComponent>,
    ) -> Result<std::sync::Arc<Table>> {
        let (name, id) = (def.name.clone(), def.id);
        let (def, locks) = (def.clone(), locks.clone());
        if def.storage.is_lsm() {
            if config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&name));
            }
            let a = std::sync::Arc::new(
                LsmAuthority::new(
                    def,
                    created_at,
                    next_sequence,
                    &config.lsm,
                    env.clone(),
                    locks,
                )
                .with_batch(config.test.work_batch),
            );
            let storage: std::sync::Arc<dyn TableStorage> = a.clone();
            return Ok(std::sync::Arc::new(testing::ReadFaults::wrap(
                config.test.read_faults.as_ref(),
                &name,
                Table::new(id, a, Some(storage)),
            )));
        }
        let table = if config.test.columnar_tables.contains(&def.name) {
            Table::new(
                id,
                std::sync::Arc::new(
                    columnar::AppendOnlyColumnar::new(def, created_at, next_sequence, locks)
                        .with_batch(config.test.work_batch)
                        .with_component(component),
                ),
                None,
            )
        } else {
            Table::new(
                id,
                std::sync::Arc::new(
                    RefAuthority::new(def, created_at, next_sequence, locks)
                        .with_batch(config.test.work_batch)
                        .with_apply_checks(!config.test.break_uniqueness)
                        .with_component(component),
                ),
                None,
            )
        };
        Ok(std::sync::Arc::new(testing::ReadFaults::wrap(
            config.test.read_faults.as_ref(),
            &name,
            table,
        )))
    }

    /// Recovery (Phase 13a spec, "Authority trait", `open`): the authority of a table whose
    /// component is `component`. A full-state entry (13a's `CreateTable` records have
    /// `kind_version` 1: the reference authority, or the columnar test authority for a table
    /// `config.test.columnar_tables` names) streams its rows from its `.tbl` file
    /// ([`TableFileReader`]: file and row checks, `body_crc` before the authority is returned);
    /// coverage `[replay_from, replay_from]`, `next_sequence` from the entry, `component()` the
    /// entry. An LSM entry (Phase 13b) opens every run it names.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file and the check (a duplicate primary key included);
    /// for an LSM entry `StorageCorrupted` naming the run, and `Unsupported` under
    /// `RowStorage::Reference`; I/O errors.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_authority(
        config: &EngineConfig,
        locks: &std::sync::Arc<locks::LockStats>,
        env: &std::sync::Arc<lsm::LsmEnv>,
        def: &TableDef,
        created_at: Timestamp,
        component: &TableComponent,
        vfs: &dyn Vfs,
        names: &[String],
    ) -> Result<std::sync::Arc<Table>> {
        let entry = match component {
            TableComponent::FullState(e) => *e,
            TableComponent::Lsm(e) => {
                if config.row_storage == RowStorage::Reference {
                    return Err(lsm_unsupported(&def.name));
                }
                if !def.storage.is_lsm() {
                    return Err(component_mismatch(def, "an LSM"));
                }
                let a = std::sync::Arc::new(
                    LsmAuthority::open(
                        def.clone(),
                        created_at,
                        e,
                        &config.lsm,
                        env.clone(),
                        locks.clone(),
                    )?
                    .with_batch(config.test.work_batch),
                );
                let storage: std::sync::Arc<dyn TableStorage> = a.clone();
                return Ok(std::sync::Arc::new(testing::ReadFaults::wrap(
                    config.test.read_faults.as_ref(),
                    &def.name,
                    Table::new(def.id, a, Some(storage)),
                )));
            }
        };
        if def.storage.is_lsm() {
            // `Unsupported` first under a reference engine, as for an LSM entry.
            if config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            return Err(component_mismatch(def, "a full-state"));
        }
        let (d, l) = (def.clone(), locks.clone());
        let at = entry.replay_from;
        let load = |load_row: &dyn Fn(nexdb_core::RowId, Timestamp, nexdb_core::Row) -> bool| {
            load_component_rows(&entry, def, created_at, vfs, names, load_row)
        };
        let table = if config.test.columnar_tables.contains(&def.name) {
            let a = columnar::AppendOnlyColumnar::new(d, created_at, entry.next_sequence, l)
                .with_batch(config.test.work_batch)
                .with_component(Some(component.clone()))
                .opened_at(at);
            load(&|id, ts, row| a.load_row(id, ts, row))?;
            Table::new(def.id, std::sync::Arc::new(a), None)
        } else {
            let a = RefAuthority::new(d, created_at, entry.next_sequence, l)
                .with_batch(config.test.work_batch)
                .with_apply_checks(!config.test.break_uniqueness)
                .with_component(Some(component.clone()))
                .opened_at(at);
            load(&|id, ts, row| a.load_row(id, ts, row))?;
            Table::new(def.id, std::sync::Arc::new(a), None)
        };
        Ok(std::sync::Arc::new(testing::ReadFaults::wrap(
            config.test.read_faults.as_ref(),
            &def.name,
            table,
        )))
    }
}

/// Streams a full-state component's rows into an authority (`load_row` returns `false` for a
/// duplicate `RowId` or primary key): from its `.tbl` file, whose body CRC is checked before the
/// last row is returned.
fn load_component_rows(
    entry: &FullStateEntry,
    def: &TableDef,
    created_at: Timestamp,
    vfs: &dyn Vfs,
    names: &[String],
    load_row: &dyn Fn(nexdb_core::RowId, Timestamp, nexdb_core::Row) -> bool,
) -> Result<()> {
    let duplicate = |file: &str, id: nexdb_core::RowId| {
        corrupted(
            file,
            format!("table {}: duplicate row or primary key at {id:?}", def.id),
        )
    };
    if entry.file.is_none() {
        return Err(corrupted(
            "manifest",
            format!("table {}: full-state entry without a file", def.id),
        ));
    }
    let mut reader = TableFileReader::open(vfs, names, entry, def, created_at)?;
    while let Some((id, ts, row)) = reader.next_row()? {
        if !load_row(id, ts, row) {
            return Err(duplicate(reader.name(), id));
        }
    }
    Ok(())
}
