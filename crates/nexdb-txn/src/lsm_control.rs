//! LSM control (Phase 19 split of `lib.rs`): explicit freezes, flushes and compactions of an
//! LSM table, its status, cache statistics and test hooks.

use nexdb_core::{Error, Result, TableId};

use crate::lsm::LsmAuthority;
use crate::{EngineInner, LsmStatus};

impl EngineInner {
    /// The typed LSM authority of `table`, if it is an LSM table.
    fn lsm_table(&self, table: TableId) -> Result<std::sync::Arc<LsmAuthority>> {
        self.lsm_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&table)
            .cloned()
            .ok_or_else(|| Error::Unsupported {
                message: format!("table {table} is not an LSM table"),
            })
    }

    /// **Test only** (Phase 13b item 5's hooks; item 6's storage task drives the same steps):
    /// a commit-section step that freezes `table`'s active memtable at the last commit if it
    /// is non-empty. Returns whether it froze.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; `Poisoned`.
    #[doc(hidden)]
    pub fn lsm_freeze(&self, table: TableId) -> Result<bool> {
        let lsm = self.lsm_table(table)?;
        let Some(_section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        Ok(lsm.freeze())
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
        self.lsm_table(table)?.flush_oldest(&self.manifest)
    }

    /// **Test only:** runs one compaction of `table` (row tree first, else key tree) to
    /// completion. Returns whether one was installed.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; the compaction's errors.
    #[doc(hidden)]
    pub fn lsm_compact(&self, table: TableId) -> Result<bool> {
        let lsm = self.lsm_table(table)?;
        if lsm.compact(nexdb_lsm::Tree::Rows, &self.manifest)? {
            return Ok(true);
        }
        lsm.compact(nexdb_lsm::Tree::Keys, &self.manifest)
    }

    /// Phase 16: rewrites every run of an LSM table's row tree once (no trivial moves), so the
    /// data of dropped columns leaves them once no snapshot predates the drop (spec "Data
    /// removal"). Make the drop durable and the memtables flushed first (`checkpoint_flushing`).
    ///
    /// # Errors
    ///
    /// `Unsupported` for a non-LSM table or one with uninstalled runs; a compaction's error.
    pub fn lsm_compact_all(&self, table: TableId) -> Result<()> {
        self.lsm_table(table)?.compact_all(&self.manifest)
    }

    /// **Measurement only** (Phase 13b work item 9, exit criterion 11): compacts every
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
        let lsm = self.lsm_table(table)?;
        let rows = lsm.compact_level0(nexdb_lsm::Tree::Rows, &self.manifest)?;
        let keys = lsm.compact_level0(nexdb_lsm::Tree::Keys, &self.manifest)?;
        Ok(rows || keys)
    }

    /// **Measurement only:** the LSM block cache's counters (hits, misses, evictions, held
    /// bytes, Bloom filter probes; Phase 13b exit criterion 9).
    pub fn lsm_cache_stats(&self) -> nexdb_lsm::cache::CacheStats {
        self.lsm_env.cache.stats()
    }

    /// **Test only:** the LSM counters of `table` (`None`: not an LSM table).
    #[doc(hidden)]
    pub fn lsm_status(&self, table: TableId) -> Option<LsmStatus> {
        self.lsm_table(table).ok().map(|l| l.status())
    }

    /// **Test only:** the run files the published root of `table` names.
    #[doc(hidden)]
    pub fn lsm_run_ids(&self, table: TableId) -> Vec<nexdb_log::files::FileId> {
        self.lsm_table(table)
            .map(|l| l.run_ids().into_iter().collect())
            .unwrap_or_default()
    }

    /// **Test only:** a hook run inside `table`'s `installed` between the `Version` build and
    /// the root swap (manifest mutex held).
    #[doc(hidden)]
    pub fn set_lsm_install_hook(
        &self,
        table: TableId,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        self.lsm_table(table)?.set_install_hook(hook);
        Ok(())
    }

    /// **Test only:** a hook run by every flush of `table` after its job finished (its runs
    /// written), before its install takes the manifest mutex.
    #[doc(hidden)]
    pub fn set_lsm_flush_hook(
        &self,
        table: TableId,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        self.lsm_table(table)?.set_flush_hook(hook);
        Ok(())
    }
}
