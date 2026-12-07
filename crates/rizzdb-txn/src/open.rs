//! Opening the engine (Phase 19 split of `lib.rs`): [`EngineInner::from_parts`] and the
//! construction of table authorities, new or from their manifest components.

use rizzdb_core::{Error, Result, TableDef, TableId, Timestamp};
use rizzdb_log::components::TableFileReader;
use rizzdb_log::files::corrupted;
use rizzdb_log::manifest::{FullStateEntry, TableComponent};
use rizzdb_log::{CatalogChange, CatalogHistory, Checkpointer, Durable, Vfs};

use crate::catalog::{CatalogEntry, CatalogSnapshot, IndexEntry, Lifecycle, LifecycleEntry};
use crate::lsm::LsmAuthority;
use crate::reference::RefAuthority;
#[cfg(feature = "testing")]
use crate::{CaptureProbeCell, testing};
use crate::{
    CommitSection, EngineConfig, EngineInner, RepId, RetentionCounters, RowStorage,
    SnapshotRegistry, Table, anatomy, conflict, index, locks, lsm,
};
use rizzdb_base::sync::{Arc, AtomicBool, AtomicU64, RwLock};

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
        mut checkpointer: Checkpointer,
        history: std::sync::Arc<CatalogHistory>,
        tables: std::collections::BTreeMap<TableId, std::sync::Arc<Table>>,
        locks: std::sync::Arc<locks::LockStats>,
        mut config: EngineConfig,
        vfs: std::sync::Arc<dyn Vfs>,
        lsm_env: std::sync::Arc<lsm::LsmEnv>,
        recovered: rizzdb_index::recovery::Recovered,
    ) -> Self {
        let rizzdb_index::recovery::Recovered {
            states,
            attach,
            last_mutation,
        } = recovered;
        // Phase 26 (ADR-0036 decision 3): the manifest's volume rule.
        checkpointer.set_roll_min(config.lsm.manifest_roll_min);
        let mut authorities = tables;
        let meta = durable.meta().clone();
        // Phase 20: the WAL was synced through the recovered (or created) state.
        debug_assert_eq!(durable.synced_through(), meta.visible_ts);
        let sync_point = durable.sync_point().ok();
        let wal_spare = durable.wal_spare_maker();
        let recovery = durable.recovery_report().clone();
        let wal_appended = durable.appended_counter();
        let wal_segments = durable.wal_segment_list();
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
                // Phase 23 (ADR-0030): readiness and drops. The representation of a dropped
                // index is never built (`DurableMeta::bitmap_indexes`).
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
                CatalogChange::DropTable { table } => store.catalog.add_lifecycle(LifecycleEntry {
                    commit_ts: r.commit_ts,
                    version: r.catalog_version,
                    change: Lifecycle::DropTable(*table),
                }),
                // Phase 25b: the format of a history with a projection's change (payload 5) is
                // refused at its manifest (v6), and payload 6 has no such change.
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
        for storage in store.tables.values().filter_map(|t| t.storage()) {
            storage.start_storage();
        }
        // The first catalog snapshot: the engine's cell and the commit section share it.
        let catalog = Arc::new(store);
        let visible = meta.visible_ts.get();
        let next_txn = meta.next_txn_id.get();
        // The shared states recovery created (the loaded writers hold them), and new ones for
        // representations created in the replayed tail (or every one after `create`).
        let rizzdb_index::recovery::RepStates {
            indexes: mut recovered_indexes,
            sync_stats,
            index_stats,
        } = states;
        let indexes = meta
            .bitmap_indexes()
            .map(|(_, (def, _))| {
                let shared = recovered_indexes.remove(&def.id).unwrap_or_else(|| {
                    let table = &meta.tables[&def.table].def;
                    Arc::new(index::IndexShared::of(def.clone(), table))
                });
                (def.id, shared)
            })
            .collect();
        let inject_rep_panic = config.test_inject_rep_panic();
        // Phase 14 recovery step 7 (P4, ADR-0016 note): every loaded writer is attached before
        // anything can commit, in the Phase 11 attach order (root → `Attached` → `applied =
        // visible_ts`), with its `RepPersist` describing its entry in the current manifest
        // (`replay_wal = 0`, the current epoch); no subscription, no catch-up.
        let mut sync = rizzdb_index::sync_rep::SyncReps::new(inject_rep_panic);
        for (mut writer, persisted) in attach {
            let control = writer.control();
            control.persist.set(rizzdb_index::persist::PersistState {
                epoch: control.epoch(),
                ..persisted
            });
            writer.attach(&locks, &mut sync.retired, meta.visible_ts);
            sync.insert(writer);
        }
        drop(sync.take_retired());
        // Phase 30b (ADR-0042 decision 1): who runs the tasks.
        let (executor, owned_executor): (Option<std::sync::Arc<dyn crate::Executor>>, bool) =
            match std::mem::replace(&mut config.maintenance, crate::Maintenance::Manual) {
                crate::Maintenance::Background { workers } => (
                    Some(crate::WorkerPool::with_clock(
                        workers,
                        config.clock.clone(),
                        config.maintenance_tick,
                    )),
                    true,
                ),
                crate::Maintenance::Manual => (None, false),
                crate::Maintenance::Executor(x) => (Some(x), false),
            };
        let background = AtomicBool::new(executor.is_some());
        let maintenance = meta
            .bitmap_indexes()
            .map(|(i, _)| (RepId::Index(*i), std::sync::Arc::default()))
            .collect();
        Self {
            config,
            tasks: crate::Tasks {
                executor,
                owned_executor,
                weak: std::sync::Weak::new(),
                tasks: std::sync::Mutex::new(Some(std::collections::BTreeMap::new())),
                background,
                storage_tasks: std::sync::Arc::new(std::sync::Mutex::new(Some(
                    std::collections::BTreeMap::new(),
                ))),
                _clock_wake: clock_wake,
                checkpoint_woken: AtomicBool::new(false),
                spares_seen: AtomicU64::new(0),
                gc_task: rizzdb_base::sync::Mutex::new(crate::retention::GcTaskState::default()),
                errors: rizzdb_base::sync::Mutex::new(crate::events::ErrorMap::default()),
                coverage_clock_wake: None,
                settle: crate::settle::SettleState::default(),
            },
            reps: crate::Representations {
                maintenance: std::sync::Mutex::new(maintenance),
                indexes: RwLock::new(indexes),
                index_stats,
                sync_stats,
            },
            commit: crate::CommitPipeline {
                anatomy: anatomy::AnatomyStats::default(),
                commit_times: anatomy::CommitTimes::default(),
                maintenance_waiting: std::sync::atomic::AtomicUsize::new(0),
                priority_gate: (std::sync::Mutex::new(()), std::sync::Condvar::new()),
                bulk_gate: std::sync::RwLock::new(()),
                section: std::sync::Mutex::new(CommitSection {
                    durable,
                    conflicts: conflict::ConflictTable::default(),
                    subscriptions: Vec::new(),
                    sync,
                    history,
                    queue: std::collections::VecDeque::new(),
                    catalog: catalog.clone(),
                }),
                visible_ts: AtomicU64::new(visible),
                assigned_ts: AtomicU64::new(visible),
                durable_ts: AtomicU64::new(visible),
                lowest_pending_sync: AtomicU64::new(crate::pipeline::NO_PENDING_SYNC),
                leader: crate::pipeline::DurabilityLeader::new(sync_point),
                wal_spare,
                wal_appended,
                wal_segments,
            },
            checkpoint: crate::Checkpoints {
                checkpoint_run: std::sync::Mutex::new(()),
                manifest: std::sync::Mutex::new(checkpointer),
                checkpoint_wal_mark: std::sync::atomic::AtomicU64::new(0),
                #[cfg(feature = "testing")]
                capture_steps: std::sync::atomic::AtomicU64::new(0),
            },
            vfs,
            #[cfg(feature = "testing")]
            hooks: crate::Hooks {
                checkpoint_hook: std::sync::Mutex::new(None),
                checkpoint_step_probe: std::sync::Mutex::new(None),
                index_read_probe: std::sync::Mutex::new(None),
                build_hook: std::sync::Mutex::new(None),
                create_index_hook: std::sync::Mutex::new(None),
                drop_index_hook: std::sync::Mutex::new(None),
                backup_hook: std::sync::Mutex::new(None),
                capture_probe: CaptureProbeCell::default(),
            },
            poisoned: AtomicBool::new(false),
            snapshots: crate::Snapshots {
                conflict_horizon: AtomicU64::new(0),
                version_horizon: AtomicU64::new(0),
                registry: SnapshotRegistry::with_locks(locks.clone()),
                gc: std::sync::Mutex::new(()),
                retention: RetentionCounters::default(),
                next_txn_id: AtomicU64::new(next_txn),
            },
            catalog: rizzdb_base::cell::RootCell::new(locks::LockClass::Catalog, catalog),
            locks,
            recovery,
            lsm_env,
            builds: crate::IndexBuilds {
                builds: std::sync::Mutex::default(),
                build_failures: std::sync::Mutex::default(),
            },
            fts: crate::fts::FtsStore::new(),
            json_bitmaps: crate::json_bitmap::JsonBitmapStore::new(),
            close: crate::close::CloseState::default(),
            dir_lock: None,
        }
    }

    /// Constructs the authority of a table (the only place that names an authority type),
    /// by the storage kind its definition records: an LSM authority for
    /// [`TableStorage::Lsm`](rizzdb_core::TableStorage), else the columnar test authority if
    /// `config.test.columnar_tables` names the table (only with the `testing` feature), else
    /// the reference authority. `component` is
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
                .with_batch(config.test_work_batch()),
            );
            let storage = a.clone();
            return Ok(std::sync::Arc::new(with_read_faults(
                config,
                &name,
                Table::new(id, a, Some(storage)),
            )));
        }
        #[cfg(feature = "testing")]
        if config.test.columnar_tables.contains(&def.name) {
            let table = Table::new(
                id,
                std::sync::Arc::new(
                    crate::columnar::AppendOnlyColumnar::new(def, created_at, next_sequence, locks)
                        .with_batch(config.test_work_batch())
                        .with_component(component),
                ),
                None,
            );
            return Ok(std::sync::Arc::new(with_read_faults(config, &name, table)));
        }
        let table = Table::new(
            id,
            std::sync::Arc::new(
                with_apply_checks(
                    config,
                    RefAuthority::new(def, created_at, next_sequence, locks)
                        .with_batch(config.test_work_batch()),
                )
                .with_component(component),
            ),
            None,
        );
        Ok(std::sync::Arc::new(with_read_faults(config, &name, table)))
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
                    .with_batch(config.test_work_batch()),
                );
                let storage = a.clone();
                return Ok(std::sync::Arc::new(with_read_faults(
                    config,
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
        let load = |load_row: &dyn Fn(rizzdb_core::RowId, Timestamp, rizzdb_core::Row) -> bool| {
            load_component_rows(&entry, def, created_at, vfs, names, load_row)
        };
        #[cfg(feature = "testing")]
        if config.test.columnar_tables.contains(&def.name) {
            let a = crate::columnar::AppendOnlyColumnar::new(d, created_at, entry.next_sequence, l)
                .with_batch(config.test_work_batch())
                .with_component(Some(component.clone()))
                .opened_at(at);
            load(&|id, ts, row| a.load_row(id, ts, row))?;
            let table = Table::new(def.id, std::sync::Arc::new(a), None);
            return Ok(std::sync::Arc::new(with_read_faults(
                config, &def.name, table,
            )));
        }
        let a = with_apply_checks(
            config,
            RefAuthority::new(d, created_at, entry.next_sequence, l)
                .with_batch(config.test_work_batch()),
        )
        .with_component(Some(component.clone()))
        .opened_at(at);
        load(&|id, ts, row| a.load_row(id, ts, row))?;
        let table = Table::new(def.id, std::sync::Arc::new(a), None);
        Ok(std::sync::Arc::new(with_read_faults(
            config, &def.name, table,
        )))
    }
}

/// `table`, wrapped in the read-fault injector of `TestHooks::read_faults` if that names it
/// (only with the `testing` feature; Phase 29a).
#[inline]
fn with_read_faults(config: &EngineConfig, name: &str, table: Table) -> Table {
    #[cfg(feature = "testing")]
    return testing::ReadFaults::wrap(config.test.read_faults.as_ref(), name, table);
    #[cfg(not(feature = "testing"))]
    {
        let _ = (config, name);
        table
    }
}

/// The reference authority with its apply checks off under `TestHooks::break_uniqueness`
/// (only with the `testing` feature; Phase 29a).
#[inline]
fn with_apply_checks(config: &EngineConfig, a: RefAuthority) -> RefAuthority {
    #[cfg(feature = "testing")]
    return a.with_apply_checks(!config.test_break_uniqueness());
    #[cfg(not(feature = "testing"))]
    {
        let _ = config;
        a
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
    load_row: &dyn Fn(rizzdb_core::RowId, Timestamp, rizzdb_core::Row) -> bool,
) -> Result<()> {
    let duplicate = |file: &str, id: rizzdb_core::RowId| {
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
