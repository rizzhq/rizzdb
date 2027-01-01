//! Opening the engine: [`EngineInner::from_parts`] and the
//! construction of table authorities, new or from their manifest components.

use rizzdb_core::{Error, Result, TableDef, TableId, Timestamp};
#[cfg(feature = "testing")]
use rizzdb_log::components::TableFileReader;
#[cfg(feature = "testing")]
use rizzdb_log::files::corrupted;
#[cfg(feature = "testing")]
use rizzdb_log::manifest::FullStateEntry;
use rizzdb_log::manifest::TableComponent;
use rizzdb_log::{CatalogChange, CatalogHistory, Checkpointer, Durable, Vfs};

use crate::catalog::{CatalogEntry, CatalogSnapshot, IndexEntry, Lifecycle, LifecycleEntry};
use crate::lsm::LsmAuthority;
#[cfg(feature = "testing")]
use crate::reference::RefAuthority;
#[cfg(feature = "testing")]
use crate::{CaptureProbeCell, RowStorage, testing};
use crate::{
    CommitSection, EngineConfig, EngineInner, RetentionCounters, SnapshotRegistry, Table, anatomy,
    conflict, locks, lsm,
};
use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64};

/// A manifest component that does not match the catalog's storage of its table.
pub(crate) fn component_mismatch(def: &TableDef, kind: &str) -> Error {
    Error::checkpoint_corrupted(
        "manifest".to_owned(),
        format!(
            "table {} of storage {:?} has {kind} component",
            def.name, def.storage
        ),
    )
}

/// `Unsupported` for an LSM table (row- or column-primary) opened or created under
/// `RowStorage::Reference`.
#[cfg(feature = "testing")]
pub(crate) fn lsm_unsupported(name: &str) -> Error {
    Error::Unsupported {
        message: format!("table {name} is stored as an LSM tree"),
    }
}

/// `Unsupported` for a reference-storage table opened or created in a build without the
/// `testing` feature (docs/internals/storage-and-wal.md).
#[cfg(not(feature = "testing"))]
pub(crate) fn reference_unsupported(name: &str) -> Error {
    Error::Unsupported {
        message: format!("table {name} uses reference storage, which is test-only"),
    }
}

/// Builds an [`lsm::LsmEnv`] from an [`EngineConfig`].
pub(crate) fn lsm_env(
    vfs: std::sync::Arc<dyn Vfs>,
    retire: rizzdb_log::checkpoint::RetireQueue,
    config: &EngineConfig,
    counters: std::sync::Arc<crate::storage::StorageCounters>,
) -> std::sync::Arc<lsm::LsmEnv> {
    lsm::LsmEnv::with_config(
        vfs,
        retire,
        &lsm::LsmEnvConfig {
            lsm: config.lsm,
            memory_shares: config.memory_shares,
            clock: config.clock.clone(),
            backoff: config.rebuild_backoff,
            run_merge_policy: config.run_merge_policy,
        },
        counters,
    )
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
        last_mutation: std::collections::BTreeMap<TableId, Timestamp>,
        recovered_bitmaps: Vec<crate::bitmap_segments::RecoveredBitmapLive>,
        recovered_json_bitmaps: Vec<crate::json_bitmap::RecoveredJsonBitmapLive>,
        recovered_fts: Vec<crate::fts::RecoveredFtsLive>,
    ) -> Self {
        // The manifest's volume rule (ADR-0036 decision 3).
        checkpointer.set_roll_min(config.lsm.manifest_roll_min);
        let mut authorities = tables;
        let meta = durable.meta().clone();
        // The WAL was synced through the recovered (or created) state.
        debug_assert_eq!(durable.synced_through(), meta.visible_ts);
        let sync_point = durable.sync_point().ok();
        let wal_spare = durable.wal_spare_maker();
        let recovery = durable.recovery_report().clone();
        let wal_appended = durable.appended_counter();
        let wal_segments = durable.wal_segment_list();
        let wal_appender = durable.wal_appender();
        let wal_holds = checkpointer.wal_hold_pool();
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
        let mut transactional_unique_ids: rizzdb_core::FxSet<rizzdb_core::IndexId> =
            rizzdb_core::FxSet::new();
        for r in history.records() {
            let is_batch = matches!(r.change, CatalogChange::Batch(_));
            for op in r.change.ops() {
                match op {
                    CatalogChange::CreateTable(def) => {
                        let entry = CatalogEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            def: std::sync::Arc::new(def.clone()),
                        };
                        if let Some(authority) = authorities.remove(&def.id) {
                            store.add_table(entry, authority);
                        } else {
                            assert!(
                                meta.lifecycle.table_dropped.contains_key(&def.id),
                                "engine bug: live table {} of the history has no authority",
                                def.id
                            );
                            store.catalog.add_table(entry);
                        }
                    }
                    CatalogChange::CreateTableWithIndexes { table, indexes } => {
                        let entry = CatalogEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            def: std::sync::Arc::new(table.clone()),
                        };
                        if let Some(authority) = authorities.remove(&table.id) {
                            store.add_table(entry, authority);
                        } else {
                            assert!(
                                meta.lifecycle.table_dropped.contains_key(&table.id),
                                "engine bug: live table {} of the history has no authority",
                                table.id
                            );
                            store.catalog.add_table(entry);
                        }
                        for idx in indexes {
                            store.catalog.add_index(IndexEntry {
                                commit_ts: r.commit_ts,
                                version: r.catalog_version,
                                def: idx.clone(),
                            });
                            if idx.is_ordered() {
                                store.catalog.add_lifecycle(LifecycleEntry {
                                    commit_ts: r.commit_ts,
                                    version: r.catalog_version,
                                    change: Lifecycle::IndexReady(idx.id),
                                });
                            }
                        }
                    }
                    CatalogChange::CreateIndex(def) => {
                        if is_batch && def.is_ordered() && def.is_unique() {
                            transactional_unique_ids.insert(def.id);
                        }
                        store.catalog.add_index(IndexEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            def: def.clone(),
                        });
                    }
                    // The table's definition from this record on.
                    CatalogChange::AlterTable { table, .. } => {
                        let (def, _) = history
                            .table_at(*table, r.commit_ts)
                            .expect("engine bug: an altered table of the history");
                        store.catalog.add_table(CatalogEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            def: std::sync::Arc::new(def.clone()),
                        });
                    }
                    // Readiness and drops (docs/internals/indexes-and-segments.md). The representation of a dropped index is
                    // never built (`DurableMeta::bitmap_indexes`).
                    CatalogChange::IndexReady { index } => {
                        store.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            change: Lifecycle::IndexReady(*index),
                        })
                    }
                    CatalogChange::IndexFailed { index, reason } => {
                        store.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            change: Lifecycle::IndexFailed(
                                *index,
                                std::sync::Arc::from(reason.as_str()),
                            ),
                        })
                    }
                    CatalogChange::DropIndex { index } => {
                        store.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            change: Lifecycle::DropIndex(*index),
                        })
                    }
                    CatalogChange::DropTable { table } => {
                        store.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            change: Lifecycle::DropTable(*table),
                        });
                        store.tables.remove(table);
                    }
                    CatalogChange::CreateView(def) => {
                        store.catalog.add_view(crate::catalog::ViewEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            key: def.name.clone(),
                            def: Some(std::sync::Arc::new(def.clone())),
                        });
                    }
                    CatalogChange::DropView { name } => {
                        store.catalog.add_view(crate::catalog::ViewEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            key: name.clone(),
                            def: None,
                        });
                    }
                    CatalogChange::CreateSchema { name } => {
                        store.catalog.add_schema(crate::catalog::SchemaEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            key: std::sync::Arc::from(name.as_str()),
                            live: true,
                        });
                    }
                    CatalogChange::DropSchema { name } => {
                        store.catalog.add_schema(crate::catalog::SchemaEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            key: std::sync::Arc::from(name.as_str()),
                            live: false,
                        });
                    }
                    CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                        store.catalog.add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            id: def.id,
                            key: def.name.clone(),
                            def: Some(std::sync::Arc::new(def.clone())),
                            value_only: false,
                        });
                    }
                    CatalogChange::DropSequence { id, name } => {
                        store.catalog.add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            id: *id,
                            key: name.clone(),
                            def: None,
                            value_only: false,
                        });
                    }
                    CatalogChange::RenameIndex { index, name } => {
                        let mut def = store
                            .catalog
                            .index_def(r.catalog_version, *index)
                            .expect("engine bug: renamed index missing from catalog")
                            .clone();
                        def.name.clone_from(name);
                        store.catalog.add_index(IndexEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            def,
                        });
                    }
                    CatalogChange::CreateEnum(def) | CatalogChange::AlterEnum(def) => {
                        store.catalog.add_enum(crate::catalog::EnumEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            def: std::sync::Arc::new(def.clone()),
                        });
                    }
                    CatalogChange::DropEnum { id, .. } => {
                        store.catalog.add_lifecycle(crate::catalog::LifecycleEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            change: crate::catalog::Lifecycle::DropEnum(*id),
                        });
                    }
                    CatalogChange::SetComment { target, comment } => {
                        store.catalog.comments.push(crate::catalog::CommentEntry {
                            commit_ts: r.commit_ts,
                            version: r.catalog_version,
                            target: target.clone(),
                            comment: comment.as_deref().map(std::sync::Arc::from),
                        });
                    }
                    // The format of a history with a projection's change (payload 5) is refused at
                    // its manifest (v6), and payload 6 has no such change.
                    other => {
                        unreachable!("engine bug: catalog change {other:?} has no engine form")
                    }
                }
            }
        }
        debug_assert!(
            authorities.is_empty(),
            "every authority is a table of the history"
        );
        // Recovery step 7: the tables' last-mutation timestamps start at the last replayed
        // commit that mutated them, before any storage task, checkpoint or `RepPersist` exists.
        for (table, ts) in last_mutation {
            if let Some(t) = store.tables.get(&table) {
                t.note_mutation(ts);
            }
        }
        // Recovery's re-persist is done (or the database was just created): durable flush
        // installs may start.
        for storage in store.tables.values().filter_map(|t| t.storage()) {
            storage.start_storage();
        }
        // The first catalog snapshot: the engine's cell and the commit section share it.
        let catalog = Arc::new(store);
        let visible = meta.visible_ts.get();
        let next_txn = meta.next_txn_id.get();
        let sync_stats = std::sync::Arc::new(crate::SyncStats::default());
        let index_stats = std::sync::Arc::new(crate::IndexStats::default());
        if !recovery.derived_rebuilt.is_empty() {
            index_stats.builds.fetch_add(
                recovery.derived_rebuilt.len(),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        // Who runs the tasks (docs/internals/storage-and-wal.md).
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
        let maintenance = std::collections::BTreeMap::new();
        let mut staged_unique_building: rizzdb_core::FxMap<
            TableId,
            rizzdb_core::FxSet<rizzdb_core::IndexId>,
        > = rizzdb_core::FxMap::new();
        {
            let latest = catalog.catalog.latest_catalog_version();
            for entry in &catalog.catalog.indexes {
                let def = &entry.def;
                if def.is_ordered()
                    && def.is_unique()
                    && !catalog.catalog.index_dropped(latest, def.id)
                    && catalog.catalog.index_ready(latest, def.id).is_none()
                    && catalog.catalog.index_failed(latest, def.id).is_none()
                    && (transactional_unique_ids.contains(&def.id)
                        || crate::ddl::unique_index_has_fk_dependent(&catalog.catalog, latest, def)
                            .is_some())
                {
                    staged_unique_building
                        .entry(def.table)
                        .or_default()
                        .insert(def.id);
                }
            }
        }
        let memory_budget = usize::try_from(config.lsm.memory_budget).unwrap_or(usize::MAX);
        let memtable_bytes = config.lsm.memtable_bytes() as u64;
        lsm_env
            .blobs
            .record_manifested(checkpointer.current().blobs.values().copied());
        let blobs = lsm_env.blobs.clone();
        let blob_reader = lsm_env.files.blob_reader();
        let hash_seed = (vfs.random_u64(), vfs.random_u64());
        Self {
            config,
            tasks: crate::Tasks {
                executor,
                owned_executor,
                weak: std::sync::Weak::new(),
                // lock: leaf (background tasks map)
                tasks: std::sync::Mutex::new(Some(std::collections::BTreeMap::new())),
                background,
                // lock: leaf (per-table storage tasks map)
                storage_tasks: std::sync::Arc::new(std::sync::Mutex::new(Some(
                    std::collections::BTreeMap::new(),
                ))),
                _clock_wake: clock_wake,
                checkpoint_woken: AtomicBool::new(false),
                spares_seen: AtomicU64::new(0),
                gc_task: rizzdb_sync::locks::RankedMutex::new(
                    crate::retention::GcTaskState::default(),
                ),
                scrub: crate::verify::ScrubState::default(),
                errors: rizzdb_sync::locks::RankedMutex::new(crate::events::ErrorMap::default()),
                settle: crate::settle::SettleState::default(),
            },
            reps: crate::Representations {
                // lock: leaf (representation maintenance mutex map)
                maintenance: std::sync::Mutex::new(maintenance),
                index_stats,
                sync_stats,
            },
            commit: crate::CommitPipeline {
                anatomy: anatomy::AnatomyStats::default(),
                commit_times: anatomy::CommitTimes::default(),
                maintenance_waiting: std::sync::atomic::AtomicUsize::new(0),
                priority_gate: (
                    rizzdb_sync::locks::RankedEngineMutex::new(()),
                    rizzdb_sync::sync::EngineCondvar::new(),
                ),
                chunked_publish: (
                    rizzdb_sync::locks::RankedEngineMutex::new(false),
                    rizzdb_sync::sync::EngineCondvar::new(),
                ),
                bulk_gate: rizzdb_sync::locks::RankedRwLock::new(()),
                // lock: rank::COMMIT (CommitSection)
                section: rizzdb_sync::sync::EngineMutex::new(CommitSection {
                    durable,
                    conflicts: conflict::ConflictTable::default(),
                    subscriptions: Vec::new(),
                    history,
                    queue: std::collections::VecDeque::new(),
                    catalog: catalog.clone(),
                    staged_unique_building,
                }),
                visible_ts: AtomicU64::new(visible),
                assigned_ts: AtomicU64::new(visible),
                durable_ts: AtomicU64::new(visible),
                lowest_pending_sync: AtomicU64::new(crate::pipeline::NO_PENDING_SYNC),
                leader: crate::pipeline::DurabilityLeader::new(sync_point),
                wal_spare,
                wal_appended,
                wal_segments,
                wal_appender,
                wal_holds,
            },
            checkpoint: crate::Checkpoints {
                checkpoint_run: rizzdb_sync::locks::RankedEngineMutex::new(()),
                manifest: crate::authority::ManifestMutex::new(checkpointer),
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
                verify_hook: std::sync::Mutex::new(None),
                capture_probe: CaptureProbeCell::default(),
            },
            snapshots: crate::Snapshots {
                conflict_horizon: AtomicU64::new(0),
                version_horizon: AtomicU64::new(0),
                registry: SnapshotRegistry::with_locks(locks.clone()),
                gc: rizzdb_sync::locks::RankedEngineMutex::new(()),
                retention: RetentionCounters::default(),
                next_txn_id: AtomicU64::new(next_txn),
            },
            catalog: rizzdb_sync::cell::RootCell::new(locks::LockClass::Catalog, catalog),
            locks,
            recovery,
            lsm_env: {
                let _ = &lsm_env;
                lsm_env.clone()
            },
            builds: crate::IndexBuilds::default(),
            bitmap_segments: {
                let store = crate::bitmap_segments::new_bitmap_store(
                    lsm_env.cache.clone(),
                    lsm_env.files.pool().clone(),
                    lsm_env.memory.clone(),
                    memtable_bytes,
                    lsm_env.memory.slot(rizzdb_core::MemoryClass::IndexDelta),
                );
                store.install_recovered(recovered_bitmaps);
                store
            },
            fts: {
                let cache = std::sync::Arc::new(crate::seg_store::BlockCacheAdapter::new(
                    lsm_env.cache.clone(),
                    lsm_env.files.pool().clone(),
                    lsm_env.memory.clone(),
                ));
                let delta_cap =
                    crate::fts::fts_max_delta_bytes(memtable_bytes, memory_budget as u64);
                let store = crate::fts::FtsStore::new(
                    cache,
                    delta_cap,
                    lsm_env.memory.slot(rizzdb_core::MemoryClass::IndexDelta),
                );
                store.install_recovered(recovered_fts);
                store
            },
            json_bitmaps: {
                let cache = std::sync::Arc::new(crate::seg_store::BlockCacheAdapter::new(
                    lsm_env.cache.clone(),
                    lsm_env.files.pool().clone(),
                    lsm_env.memory.clone(),
                ));
                let delta_cap =
                    crate::json_bitmap::json_max_delta_bytes(memtable_bytes, memory_budget as u64);
                let store = crate::json_bitmap::JsonBitmapStore::new(
                    cache,
                    delta_cap,
                    lsm_env.memory.slot(rizzdb_core::MemoryClass::IndexDelta),
                );
                store.install_recovered(recovered_json_bitmaps);
                store
            },
            blobs,
            blob_reader,
            row_locks: std::sync::Arc::new(crate::lock_table::RowLockTable::new()),
            engine_id: {
                static NEXT_ENGINE_ID: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                NEXT_ENGINE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            hash_seed,
            stmt_nonce: std::sync::atomic::AtomicU64::new(0),
            sql_caches: std::sync::OnceLock::new(),
            jsonb_stats: rizzdb_sync::locks::RankedEngineMutex::new(rizzdb_core::FxMap::default()),
            close: crate::close::CloseState::default(),
            dir_lock: None,
        }
    }

    /// Constructs the authority of a table (the only place that names an authority type),
    /// by the storage kind its definition records: an LSM authority for
    /// [`TableStorage::Lsm`](rizzdb_core::TableStorage) or [`TableStorage::Column`](rizzdb_core::TableStorage),
    /// else the reference authority. `component` is
    /// a full-state authority's installed manifest entry (`None` for a table without one; an
    /// LSM table is created without one).
    ///
    /// # Errors
    ///
    /// `Unsupported` for an LSM table under `RowStorage::Reference` (a table created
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
        let (name, id) = (def.name.display_sql(), def.id);
        let (def, locks) = (def.clone(), locks.clone());
        if def.storage.is_lsm() {
            #[cfg(feature = "testing")]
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
        {
            let table = Table::new(
                id,
                std::sync::Arc::new(
                    with_apply_checks(
                        config,
                        RefAuthority::new(def, created_at, next_sequence, locks)
                            .with_blob_reader(env.files.blob_reader())
                            .with_batch(config.test_work_batch()),
                    )
                    .with_component(component),
                ),
                None,
            );
            Ok(std::sync::Arc::new(with_read_faults(config, &name, table)))
        }
        #[cfg(not(feature = "testing"))]
        {
            let _ = (component, id, def, locks);
            Err(reference_unsupported(&name))
        }
    }

    /// Recovery: the authority of a table whose component is `component`. A full-state entry
    /// (`CreateTable` records with `kind_version` 1: the reference authority, test-only) streams
    /// its rows from its `.tbl` file (`TableFileReader`: file and row checks, `body_crc` before
    /// the authority is returned); coverage `[replay_from, replay_from]`, `next_sequence` from the
    /// entry, `component()` the entry. An LSM entry opens every run it names.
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
        let display_name = def.name.display_sql();
        let entry = match component {
            TableComponent::FullState(e) => *e,
            TableComponent::Lsm(e) => {
                #[cfg(feature = "testing")]
                if config.row_storage == RowStorage::Reference {
                    return Err(lsm_unsupported(&display_name));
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
                    &display_name,
                    Table::new(def.id, a, Some(storage)),
                )));
            }
        };
        if def.storage.is_lsm() {
            // `Unsupported` first under a reference engine, as for an LSM entry.
            #[cfg(feature = "testing")]
            if config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&display_name));
            }
            return Err(component_mismatch(def, "a full-state"));
        }
        #[cfg(feature = "testing")]
        {
            let (d, l) = (def.clone(), locks.clone());
            let at = entry.replay_from;
            let load =
                |load_row: &dyn Fn(rizzdb_core::RowId, Timestamp, rizzdb_core::Row) -> bool| {
                    load_component_rows(&entry, def, created_at, vfs, names, load_row)
                };
            let a = with_apply_checks(
                config,
                RefAuthority::new(d, created_at, entry.next_sequence, l)
                    .with_blob_reader(env.files.blob_reader())
                    .with_batch(config.test_work_batch()),
            )
            .with_component(Some(component.clone()))
            .opened_at(at);
            load(&|id, ts, row| a.load_row(id, ts, row))?;
            let table = Table::new(def.id, std::sync::Arc::new(a), None);
            Ok(std::sync::Arc::new(with_read_faults(
                config,
                &display_name,
                table,
            )))
        }
        #[cfg(not(feature = "testing"))]
        {
            let _ = (entry, vfs, names);
            Err(reference_unsupported(&display_name))
        }
    }
}

/// `table`, wrapped in the read-fault injector of `TestHooks::read_faults` if that names it
/// (only with the `testing` feature).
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
/// (only with the `testing` feature).
#[cfg(feature = "testing")]
#[inline]
fn with_apply_checks(config: &EngineConfig, a: RefAuthority) -> RefAuthority {
    a.with_apply_checks(!config.test_break_uniqueness())
}

/// Streams a full-state component's rows into an authority (`load_row` returns `false` for a
/// duplicate `RowId` or primary key): from its `.tbl` file, whose body CRC is checked before the
/// last row is returned.
#[cfg(feature = "testing")]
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
