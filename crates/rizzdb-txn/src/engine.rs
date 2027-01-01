//! Public [`Engine`] handle wrapping [`EngineInner`] with drop-on-close semantics.

use rizzdb_core::{Result, Timestamp};
use rizzdb_log::{Durable, Vfs};
use rizzdb_sync::sync::{AtomicBool, Ordering};

#[cfg(doc)]
use crate::LsmConfig;
use crate::config::EngineConfig;
use crate::events::Event;
use crate::{EngineInner, RepId, Session, checked_vfs, locks, lsm, open, recovery, storage};

/// A handle to the transactional engine. Background tasks hold a weak reference to the shared
/// state; closing the handle ([`Engine::close`], or dropping it) closes the engine (docs/internals/mvcc-and-transactions.md
/// decision 3, docs/internals/storage-and-wal.md), while [`Session`]s and their transactions may keep the
/// shared state alive.
pub struct Engine {
    pub(crate) inner: std::sync::Arc<EngineInner>,
    /// `Engine::close` or `Engine::close_shared` ran: the drop closes nothing.
    closed: AtomicBool,
}

impl Drop for Engine {
    /// The close without [`Engine::close`]: the same steps, and its result goes to the event
    /// sink as [`Event::Closed`] instead of to a caller.
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let error = self.inner.shut_down().err();
        self.inner.config.events.event(&Event::Closed { error });
    }
}

impl std::ops::Deref for Engine {
    type Target = EngineInner;
    fn deref(&self) -> &EngineInner {
        &self.inner
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl Engine {
    /// Returns whether the engine's row-lock table has zero active locks or waiters (Shuttle tests).
    #[cfg(all(test, shuttle))]
    pub(crate) fn inner_row_locks_is_empty(&self) -> bool {
        self.inner.row_locks.is_empty()
    }

    /// Wraps the inner state (which keeps a weak reference to itself for the tasks it spawns)
    /// and spawns one maintenance task per existing representation.
    fn start(
        mut inner: EngineInner,
        dir_lock: Box<dyn rizzdb_log::VfsLock>,
        initial_names: Option<&[String]>,
    ) -> Result<Self> {
        inner.dir_lock = Some(dir_lock);
        let inner = std::sync::Arc::new_cyclic(|weak: &std::sync::Weak<EngineInner>| {
            inner.tasks.weak = weak.clone();
            inner
        });
        // An LSM flush makes its memtable's `freeze_ts` durable before it installs.
        let weak = std::sync::Arc::downgrade(&inner);
        let hook: lsm::DurableHook = std::sync::Arc::new(move |ts: Timestamp| {
            let Some(engine) = weak.upgrade() else {
                return Ok(());
            };
            if engine.durable_ts() >= ts {
                return Ok(());
            }
            engine.sync().map(|_| ())
        });
        let fresh = inner.lsm_env.durable.set(hook).is_ok();
        assert!(fresh, "an LSM environment serves one engine");
        inner.reconcile_memory_budget();
        let _ = initial_names;
        for store in inner.derived_stores() {
            for id in store.all_index_ids() {
                inner.add_rep(RepId::Index(id));
            }
        }
        for rep in inner.rep_ids() {
            inner.spawn_task(rep);
        }
        inner.spawn_wal_spare_task();
        inner.spawn_gc_task();
        inner.spawn_scrub_task();
        // After recovery's re-persist: one storage task per LSM table.
        for storage in inner.storage_tables() {
            inner.spawn_storage_task(storage.table());
        }
        // Start builds for ordered indexes recovery left neither ready nor dropped.
        inner.start_index_builds();
        Ok(Self {
            inner,
            closed: AtomicBool::new(false),
        })
    }

    /// Closes the engine (docs/internals/storage-and-wal.md): (1) stops new work and waits for every step in
    /// flight (the storage gate's barrier); (2) runs each compaction job in memory to its
    /// install (one job per tree, not the backlog); (3) stops the tasks and shuts an owned pool
    /// down, holding no engine lock; (4) seals the WAL in the commit section: every assigned
    /// commit is durable and the last frames lie in a segment that is not the last one.
    /// Afterwards no task runs and no compaction job is in memory (I4). Sessions and
    /// transactions alive after it get `Closed` at `begin*` and at commit; the directory lock
    /// is released with the last of them. Dropping the engine without `close` runs the same
    /// steps and sends the result to the event sink.
    ///
    /// # Errors
    ///
    /// The first of: a compaction job's error from step 2, the seal's error from step 4
    /// (`Poisoned` for a poisoned engine, which is not sealed), and the first unresolved
    /// background failure ([`EngineInner::background_errors`]). The engine is closed in every
    /// case; a next open recovers as after a crash where the seal failed.
    pub fn close(self) -> Result<()> {
        self.close_shared()
    }

    /// Idempotently closes the engine through a shared reference (used by facade handles such as
    /// `Database::close` when `Engine` is wrapped in an `Arc`). Subsequent calls return `Ok(())`.
    ///
    /// # Errors
    ///
    /// Same as [`Engine::close`].
    pub fn close_shared(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.shut_down()
    }

    /// Stops background tasks and marks the engine closed without finishing compaction jobs,
    /// sealing the WAL, or flushing derived index deltas to `.seg` files.
    ///
    /// Use before `drop(engine)` and `SimVfs::crash*()` in crash tests so `Drop` does not convert
    /// an active engine state into a clean-shutdown image.
    #[cfg(feature = "testing")]
    pub fn abort_without_shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inner.close();
        self.inner.stop_tasks();
        if self.inner.tasks.owned_executor
            && let Some(executor) = &self.inner.tasks.executor
        {
            executor.shutdown();
        }
    }

    /// Whether the engine has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.inner.close.is_closed()
    }

    /// A handle for owned transactions (docs/internals/mvcc-and-transactions.md): it does not borrow the engine,
    /// and its transactions are `Send + 'static`.
    pub fn session(&self) -> Session {
        Session::new(self.inner.clone())
    }

    /// Creates a database in an empty directory. The directory's lock is taken first
    /// (docs/internals/storage-and-wal.md), before any other file operation. The directory's own entry is durable when
    /// `vfs` created it: `StdVfs::new` syncs the parent of each directory it creates.
    ///
    /// # Errors
    ///
    /// `DatabaseLocked` while another engine holds the directory (in this process or
    /// another); `DatabaseExists` (a directory that holds a database, a manifest of an older
    /// format among them); `DirectoryNotEmpty` naming a file that is not a leftover of an
    /// interrupted `create`, or a sub-directory or link (nothing is removed then);
    /// `UnsupportedFormat` for a manifest of a newer format and `Unsupported` for a newer
    /// binary's manifest; the bootstrap's I/O errors.
    pub fn create(vfs: std::sync::Arc<dyn Vfs>, mut config: EngineConfig) -> Result<Self> {
        let dir_lock = vfs.lock()?;
        config.lsm.validate()?;
        config.resolve_preallocation(vfs.as_ref());
        let counters = std::sync::Arc::<storage::StorageCounters>::default();
        let vfs = checked_vfs::CheckedVfs::wrap(vfs, counters.vfs_counters());
        if config.row_storage.is_lsm() {
            config.durable.segment_size = config.durable.segment_size.min(config.lsm.segment_cap());
        }
        let (durable, checkpointer) = Durable::create(vfs.clone(), config.durable.clone())?;
        let locks = std::sync::Arc::new(locks::LockStats::new(config.lock_stats));
        let env = open::lsm_env(vfs.clone(), checkpointer.retire_queue(), &config, counters);
        Self::start(
            EngineInner::from_parts(
                durable,
                checkpointer,
                std::sync::Arc::default(),
                std::collections::BTreeMap::new(),
                locks,
                config,
                vfs,
                env,
                std::collections::BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            dir_lock,
            None,
        )
    }

    /// Opens and recovers a database: every table's authority is opened from its manifest
    /// component (rows streamed from its file), the WAL is replayed into the authorities
    /// (validated against them at `commit_ts − 1`, with `config.durable.invalid_record`
    /// deciding what a failing record does), and the recovered state is re-persisted through
    /// the engine checkpoint if anything was replayed. The engine keeps no second copy of the
    /// rows.
    ///
    /// # Errors
    ///
    /// - `DatabaseLocked` while another engine holds the directory (the lock is taken before
    ///   any other file operation; docs/internals/storage-and-wal.md);
    /// - `Unsupported` naming the bound for an invalid `config.lsm` group bound
    ///   ([`LsmConfig::validate`]), before recovery reads a file;
    /// - the errors of `rizzdb_log::recovery::{plan, replay, finish}`: among them
    ///   `ManifestMissing` and `NotADatabase`; `UnsupportedFormat` naming the file for a
    ///   manifest, a WAL segment the replay must read or a record payload of another format,
    ///   older or newer (a manifest's and a segment's before recovery writes anything, a
    ///   payload's met during replay, after the pre-replay lease extension); `Unsupported` for
    ///   a newer binary's manifest entries, and for a truncated or torn-tail recovery whose
    ///   current manifest is not durable at the recovered state;
    /// - `CheckpointCorrupted` for a component file that is not what its manifest recorded,
    ///   or for a table whose component kind (full-state or LSM) does not match its storage;
    /// - `StorageCorrupted` naming the run for an LSM component whose run fails its checks;
    /// - `Unsupported` for a table stored as an LSM tree (its component, or its definition)
    ///   when `config.row_storage` is `RowStorage::Reference` (`testing` only); under `RowStorage::Lsm` an
    ///   LSM component is opened;
    /// - the re-persist checkpoint's errors.
    pub fn open(vfs: std::sync::Arc<dyn Vfs>, config: EngineConfig) -> Result<Self> {
        Self::open_cancellable(vfs, config, &|| Ok(()))
    }

    /// Cooperative-cancel variant of [`Self::open`] used by offline verification so WAL planning,
    /// replay, and derived-index rebuilds abort promptly on cancellation.
    pub(crate) fn open_cancellable(
        vfs: std::sync::Arc<dyn Vfs>,
        mut config: EngineConfig,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        check_cancel()?;
        let dir_lock = vfs.lock()?;
        config.lsm.validate()?;
        config.resolve_preallocation(vfs.as_ref());
        let (inner, initial_names) = recovery::open_cancellable(vfs, config, check_cancel)?;
        check_cancel()?;
        Self::start(inner, dir_lock, Some(&initial_names))
    }
}
