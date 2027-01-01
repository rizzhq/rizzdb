//! LSM control: explicit freezes, flushes and compactions of an
//! LSM table, its status, cache statistics and test hooks.

use rizzdb_core::{Error, Result, TableId};

use crate::table::{LsmHooks, LsmStorage};
use crate::{EngineInner, LsmStatus};

/// [`Error::NotAnLsmTable`] for a table that is not an LSM table (`ADR-0125`).
fn not_lsm(table: TableId) -> Error {
    Error::NotAnLsmTable { table }
}

/// Every explicit freeze, flush and compaction below is a storage entry point (`crate::close`):
/// `Closed` after the engine's close, and one in flight at the close finishes
/// before the WAL is sealed.
impl EngineInner {
    /// The background storage of `table`, if it is an LSM table.
    fn lsm_storage(&self, table: TableId) -> Result<LsmStorage> {
        self.storage_of(table).ok_or_else(|| not_lsm(table))
    }

    /// Runs `f` on the LSM hooks of `table`, if it is an LSM table.
    fn with_lsm_probe<R>(&self, table: TableId, f: impl FnOnce(LsmHooks<'_>) -> R) -> Result<R> {
        let ct = crate::catalog::CommittedTableId::try_new(table).ok_or_else(|| not_lsm(table))?;
        let t = self.table(ct).ok_or_else(|| not_lsm(table))?;
        let probe = t.lsm().ok_or_else(|| not_lsm(table))?;
        Ok(f(probe))
    }

    /// **Test only** (the storage task drives the same steps):
    /// a drained commit-section step that freezes `table`'s active memtable at the section's
    /// `visible_ts` if it is non-empty. Returns whether it froze.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; `Poisoned`.
    #[doc(hidden)]
    pub fn lsm_freeze(&self, table: TableId) -> Result<bool> {
        let _gate = self.close.enter()?;
        let lsm = self.lsm_storage(table)?;
        let Some(section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        Ok(lsm.freeze_at(self.drained_visible_ts(&section)))
    }

    /// **Test only:** flushes `table`'s oldest frozen memtable to completion and installs it
    /// (durably if the table has a manifest entry, else in memory). Returns whether there was
    /// one.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; the flush's errors.
    #[doc(hidden)]
    pub fn lsm_flush(&self, table: TableId) -> Result<bool> {
        let _gate = self.close.enter()?;
        self.with_lsm_probe(table, |l| l.flush_oldest(&self.checkpoint.manifest))?
    }

    /// **Test only:** runs one compaction of `table` (row tree first, else key tree) to
    /// completion. Returns whether one was installed.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; the compaction's errors.
    #[doc(hidden)]
    pub fn lsm_compact(&self, table: TableId) -> Result<bool> {
        let _gate = self.close.enter()?;
        self.with_lsm_probe(table, |lsm| {
            for tree in lsm.trees() {
                if lsm.compact(tree, &self.checkpoint.manifest)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })?
    }

    /// **Test only:** one step of a compaction of `table`, of the first
    /// tree in list order that has one (picking one if none is in progress). Returns whether
    /// that tree has a compaction job in memory after it.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; the step's errors.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn lsm_compact_step(&self, table: TableId) -> Result<bool> {
        let _gate = self.close.enter()?;
        let lsm = self.lsm_storage(table)?;
        for tree in lsm.trees() {
            if lsm.compact_step(tree, &self.checkpoint.manifest, false)?
                != crate::lsm::CompactStep::Nothing
            {
                return Ok(lsm.compaction_in_progress(tree));
            }
        }
        Ok(false)
    }

    /// Rewrites every run of an LSM table's row tree once (no trivial moves), so the
    /// data of dropped columns leaves them once no snapshot predates the drop (spec "Data
    /// removal"). Make the drop durable and the memtables flushed first (`checkpoint_flushing`).
    ///
    /// # Errors
    ///
    /// `Unsupported` for a non-LSM table or one with uninstalled runs; a compaction's error.
    pub fn lsm_compact_all(&self, table: TableId) -> Result<()> {
        self.lsm_compact_all_cancellable(table, None)
    }

    /// Like [`Self::lsm_compact_all`], but checks `cancel` cooperatively between compaction steps
    /// (`ADR-0110`).
    pub fn lsm_compact_all_cancellable(
        &self,
        table: TableId,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(Error::query_cancelled(
                rizzdb_core::CancelKind::UserRequest,
                "compaction cancelled",
            ));
        }
        let _gate = self.close.enter()?;
        let storage = self.lsm_storage(table)?;
        let Some(cancel) = cancel else {
            return storage.compact_all(&self.checkpoint.manifest);
        };
        for tree in storage.compaction_trees() {
            loop {
                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(Error::query_cancelled(
                        rizzdb_core::CancelKind::UserRequest,
                        "compaction cancelled",
                    ));
                }
                match storage.compact_step(tree, &self.checkpoint.manifest, false)? {
                    rizzdb_store::lsm::CompactStep::Nothing => break,
                    rizzdb_store::lsm::CompactStep::Busy
                    | rizzdb_store::lsm::CompactStep::Stepped
                    | rizzdb_store::lsm::CompactStep::Finished(_) => {}
                }
            }
        }
        Ok(())
    }

    /// **Measurement only:** compacts every
    /// level-0 run of both trees of `table` into level 1 whatever the score, until level 0 of
    /// both trees is empty (a compaction in progress is finished first; a stale install is
    /// planned again). Returns whether a compaction was installed.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table, or with uninstalled runs or no
    /// entry while level 0 holds runs; the compactions' errors.
    #[doc(hidden)]
    pub fn lsm_drain_level0(&self, table: TableId) -> Result<bool> {
        let _gate = self.close.enter()?;
        self.with_lsm_probe(table, |lsm| {
            let mut any = false;
            for tree in lsm.trees() {
                any |= lsm.compact_level0(tree, &self.checkpoint.manifest)?;
            }
            Ok(any)
        })?
    }

    /// **Measurement only:** the LSM block cache's counters (hits, misses, evictions, held
    /// bytes, Bloom filter probes).
    pub fn lsm_cache_stats(&self) -> rizzdb_lsm::cache::CacheStats {
        self.lsm_env.cache.stats()
    }

    /// **Measurement only:** the group-size histogram of
    /// `table`'s row tree: `out[k]` groups hold `2^k ≤ entries < 2^(k + 1)` entries (one
    /// group is one block before run format 2). It reads every block of the tree.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; a read error.
    #[doc(hidden)]
    pub fn lsm_group_histogram(&self, table: TableId) -> Result<Vec<u64>> {
        self.with_lsm_probe(table, |l| l.group_histogram())?
    }

    /// **Test only:** the run handles of `table`'s row tree in the published root, level 0
    /// first (the directory's exactness after flushes, compactions and spills).
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table.
    #[doc(hidden)]
    pub fn lsm_row_runs(
        &self,
        table: TableId,
    ) -> Result<Vec<std::sync::Arc<rizzdb_lsm::RunHandle>>> {
        self.with_lsm_probe(table, |l| l.row_runs())
    }

    /// **Test only:** the LSM counters of `table` (`None`: not an LSM table).
    #[doc(hidden)]
    pub fn lsm_status(&self, table: TableId) -> Option<LsmStatus> {
        self.with_lsm_probe(table, |l| l.status()).ok()
    }

    /// **Test only:** the run files the published root of `table` names.
    #[doc(hidden)]
    pub fn lsm_run_ids(&self, table: TableId) -> Vec<rizzdb_log::files::FileId> {
        self.with_lsm_probe(table, |l| l.run_ids().into_iter().collect())
            .unwrap_or_default()
    }

    /// **Test only:** a hook run inside `table`'s `installed` between the `Version` build and
    /// the root swap (manifest mutex held).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_lsm_install_hook(
        &self,
        table: TableId,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        self.with_lsm_probe(table, |l| l.set_install_hook(hook))
    }

    /// **Test only:** a hook run by every flush of `table` after its job finished (its runs
    /// written), before its install takes the manifest mutex.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_lsm_flush_hook(
        &self,
        table: TableId,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        self.with_lsm_probe(table, |l| l.set_flush_hook(hook))
    }
}
