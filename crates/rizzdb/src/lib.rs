//! Public embedding facade for RizzDB.
//!
//! Hides internal crates (`rizzdb-lsm`, `rizzdb-sync`, `rizzdb-index`) and `EngineInner`
//! behind an ergonomic SQL + session API:
//!
//! ```
//! use rizzdb::{Database, SqlResult};
//!
//! # fn main() -> rizzdb::Result<()> {
//! let db = Database::in_memory()?;
//! db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL)")?;
//! db.execute("INSERT INTO users VALUES (1, 'Alice'), (2, 'Bob')")?;
//!
//! let rows = db.query("SELECT id, name FROM users ORDER BY id ASC")?;
//! assert_eq!(rows.len(), 2);
//! assert_eq!(rows.row(0).get_i64("id")?, Some(1));
//! assert_eq!(rows.row(0).get_str("name")?, Some("Alice"));
//! db.close()?;
//! # Ok(())
//! # }
//! ```

pub mod metrics;
#[cfg(feature = "testing")]
pub mod testing;

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use rizzdb_log::{SimVfs, StdVfs, Vfs};
use rizzdb_txn::{BackupOptions, Engine, EngineConfig, Maintenance, RowStorage};

/// The profile of a query — counters and exclusive phase times of what a closure did on the
/// calling thread ([`profile::capture`]); `EXPLAIN ANALYZE` prints one.
pub use rizzdb_core::profile;

/// The file system seam (ADR-0011): a database stores its files through a [`vfs::Vfs`]. The
/// default is [`vfs::StdVfs`] over a directory; an embedder may wrap it
/// ([`Database::open_with_vfs`]), for example to act on read-ahead hints
/// ([`vfs::VfsReadFile::will_need`]) for its disk.
pub mod vfs {
    pub use rizzdb_log::{
        LOCK_FILE, ReadOnlyOverlayVfs, StdVfs, SyncHandle, Vfs, VfsFile, VfsLock, VfsReadFile,
        copy_export,
    };
}
pub use metrics::DatabaseMetrics;
pub use rizzdb_core::{DataType, Error, Json, JsonScalarRef, Result, Timestamp, Value};
pub use rizzdb_log::RecoveryReport;
pub use rizzdb_query::{
    Expr, FacetBy, FacetPath, FacetQuery, JsonFacetRange, Order, QueryMemoryPool, ResultSet,
    SqlQueryStats, SqlResult, col, lit,
};
pub use rizzdb_txn::{
    BackupReport, BlockCacheMetrics, BulkLoadMode, BulkLoadPath, BulkLoadReport, Durability,
    EngineMetrics, FacetCounts, FtsStats, Horizons, IndexMetrics, JsonBitmapStats, LsmStats,
    PinAge, PinAges, RetentionStats, ScanStats, ScrubConfig, ScrubMetrics, ScrubReport, Session,
    VerifyFinding, VerifyFindingKind, VerifyOptions, VerifyReport, fts_tokenize,
};

/// Default physical storage layout for newly created tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageKind {
    /// Row-primary LSM table (default).
    #[default]
    Row,
    /// Column-primary LSM table.
    Column,
}

/// Configuration for opening or creating a [`Database`].
#[derive(Clone, Debug)]
pub struct DatabaseConfig {
    /// Physical storage layout for newly created tables.
    pub storage: StorageKind,
    /// Number of background maintenance workers (`0` disables background workers).
    pub workers: usize,
    /// Approximate memory budget in bytes (`None` uses engine default).
    pub memory_budget: Option<u64>,
    /// MVCC row-cache byte budget (`None` uses engine default).
    pub row_cache_bytes: Option<u64>,
    /// WAL segment size in bytes (`None` uses engine default; smaller values keep small embedded
    /// databases compact on disk).
    pub wal_segment_size: Option<u64>,
    /// The bytes the read queries of [`Database`], [`Connection`], [`PreparedStatement`], and
    /// `rizzdb-server` may hold at once, together ([`QueryMemoryPool`]); a query that would
    /// take more fails with `MemoryBudgetExceeded`. `None`: no limit.
    pub query_memory_limit: Option<usize>,
    /// Optional cooperative statement timeout for queries executed through [`Database`],
    /// [`Connection`], [`PreparedStatement`], or `rizzdb-server`. `None`: no timeout.
    pub statement_timeout: Option<Duration>,
    /// Rate-limited background checksum scrubbing configuration (disabled by default).
    pub scrub: ScrubConfig,
    /// Per-transaction write-set spill threshold in bytes (`None` uses the engine default,
    /// `4 MiB`; lower values exercise chunked WAL commits and direct-L0 publishing).
    pub write_set_spill_bytes: Option<usize>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            storage: StorageKind::Row,
            workers: 2,
            memory_budget: None,
            row_cache_bytes: None,
            wal_segment_size: None,
            query_memory_limit: None,
            statement_timeout: None,
            scrub: ScrubConfig::default(),
            write_set_spill_bytes: None,
        }
    }
}

impl DatabaseConfig {
    /// Compact preset for embedded single-process workloads: row-primary storage, 1 background
    /// maintenance worker, and 1 MiB WAL segments.
    pub fn embedded() -> Self {
        Self {
            storage: StorageKind::Row,
            workers: 1,
            memory_budget: None,
            row_cache_bytes: None,
            wal_segment_size: Some(1024 * 1024),
            query_memory_limit: None,
            statement_timeout: None,
            scrub: ScrubConfig::default(),
            write_set_spill_bytes: None,
        }
    }

    fn to_engine_config(&self) -> EngineConfig {
        let mut cfg = EngineConfig {
            row_storage: match self.storage {
                StorageKind::Row => RowStorage::Lsm,
                StorageKind::Column => RowStorage::Column,
            },
            maintenance: if self.workers == 0 {
                Maintenance::Manual
            } else {
                Maintenance::Background {
                    workers: self.workers,
                }
            },
            scrub: self.scrub,
            ..Default::default()
        };
        if let Some(budget) = self.memory_budget {
            cfg.lsm.memory_budget = budget;
        }
        if let Some(rc) = self.row_cache_bytes {
            cfg.lsm.row_cache_bytes = rc;
        }
        if let Some(seg) = self.wal_segment_size {
            cfg.durable.segment_size = seg;
        }
        if let Some(limit) = self.query_memory_limit {
            let limit_u64 = limit as u64;
            let mut shares = if self.memory_budget.is_none() {
                let default_shares = cfg.lsm.memory_shares();
                if cfg.lsm.memory_budget != u64::MAX && limit_u64 > default_shares.query {
                    let extra = limit_u64.saturating_sub(default_shares.query);
                    cfg.lsm.memory_budget = cfg.lsm.memory_budget.saturating_add(extra);
                }
                default_shares.with_query(limit_u64)
            } else {
                let mut s = rizzdb_core::MemoryShares::from_budget_with_query(
                    cfg.lsm.memory_budget,
                    limit_u64,
                );
                if !cfg.lsm.block_cache_enabled() {
                    s.cache = 0;
                }
                s
            };
            if cfg.lsm.memory_budget != u64::MAX {
                debug_assert!(shares.total() <= cfg.lsm.memory_budget);
                if shares.query > cfg.lsm.memory_budget {
                    shares.query = cfg.lsm.memory_budget;
                }
            }
            cfg.memory_shares = Some(shares);
        }
        if let Some(spill) = self.write_set_spill_bytes {
            cfg.write_set_spill_bytes = spill;
        }
        cfg
    }
}

/// An embedded RizzDB database handle.
///
/// Dropping a [`Database`] closes it; call [`Database::close`] to observe any finalization or
/// background maintenance error.
pub struct Database {
    engine: Arc<Engine>,
    /// The read queries' memory pool (`DatabaseConfig::query_memory_limit` or the engine's
    /// default `MemoryClass::Query` share; `ADR-0113`).
    query_pool: Option<Arc<QueryMemoryPool>>,
    /// Cooperative per-statement deadline (`DatabaseConfig::statement_timeout`).
    statement_timeout: Option<Duration>,
    /// Shared sequence session state for top-level `Database::execute`/`Database::query` calls.
    seq_state: Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>,
}

impl Database {
    /// Creates a new database in an empty directory at `path` with the default configuration.
    ///
    /// ```
    /// use rizzdb::Database;
    ///
    /// # fn main() -> rizzdb::Result<()> {
    /// let dir = std::env::temp_dir().join(format!("rizzdb-doctest-{}", std::process::id()));
    /// let _ = std::fs::remove_dir_all(&dir);
    /// {
    ///     let db = Database::create(&dir)?;
    ///     db.execute("CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL)")?;
    ///     db.execute("INSERT INTO items VALUES (1, 'widget')")?;
    ///     db.close()?;
    /// }
    /// let reopened = Database::open(&dir)?;
    /// let rows = reopened.query("SELECT name FROM items WHERE id = 1")?;
    /// assert_eq!(rows.row(0).get_str("name")?, Some("widget"));
    /// reopened.close()?;
    /// let _ = std::fs::remove_dir_all(&dir);
    /// # Ok(())
    /// # }
    /// ```
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        Self::create_with(path, DatabaseConfig::default())
    }

    /// Creates a new database at `path` with `config`.
    pub fn create_with(path: impl AsRef<Path>, config: DatabaseConfig) -> Result<Self> {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(path)?);
        let engine = Engine::create(vfs, config.to_engine_config())?;
        Ok(Self::with_engine(engine, &config))
    }

    /// Opens an existing database at `path` with the default configuration.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, DatabaseConfig::default())
    }

    /// Opens an existing database at `path` with `config`.
    pub fn open_with(path: impl AsRef<Path>, config: DatabaseConfig) -> Result<Self> {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(path)?);
        let engine = Engine::open(vfs, config.to_engine_config())?;
        Ok(Self::with_engine(engine, &config))
    }

    /// Creates a new database in the empty directory `vfs` with `config`.
    pub fn create_with_vfs(vfs: Arc<dyn Vfs>, config: DatabaseConfig) -> Result<Self> {
        let engine = Engine::create(vfs, config.to_engine_config())?;
        Ok(Self::with_engine(engine, &config))
    }

    /// Opens the existing database in `vfs` with `config` (a wrapper of [`StdVfs`], say).
    pub fn open_with_vfs(vfs: Arc<dyn Vfs>, config: DatabaseConfig) -> Result<Self> {
        let engine = Engine::open(vfs, config.to_engine_config())?;
        Ok(Self::with_engine(engine, &config))
    }

    /// Opens the database at `path`, or creates it if the directory is empty.
    pub fn open_or_create(path: impl AsRef<Path>, config: DatabaseConfig) -> Result<Self> {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(path)?);
        let engine = match Engine::open(vfs.clone(), config.to_engine_config()) {
            Ok(e) => e,
            Err(Error::NotADatabase) => Engine::create(vfs, config.to_engine_config())?,
            Err(e) => return Err(e),
        };
        Ok(Self::with_engine(engine, &config))
    }

    /// Creates an ephemeral in-memory database (backed by `SimVfs`).
    pub fn in_memory() -> Result<Self> {
        Self::in_memory_with(DatabaseConfig::default())
    }

    /// Creates an ephemeral in-memory database with `config`.
    pub fn in_memory_with(config: DatabaseConfig) -> Result<Self> {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(1));
        let engine = Engine::create(vfs, config.to_engine_config())?;
        Ok(Self::with_engine(engine, &config))
    }

    fn with_engine(engine: Engine, config: &DatabaseConfig) -> Self {
        let memory = engine.memory_manager();
        let query_share = memory.share(rizzdb_core::MemoryClass::Query);
        let query_pool = match config.query_memory_limit {
            Some(limit) => {
                let effective = if query_share == u64::MAX {
                    limit
                } else {
                    limit.min(usize::try_from(query_share).unwrap_or(usize::MAX))
                };
                Some(QueryMemoryPool::with_manager(effective, memory))
            }
            None if query_share != u64::MAX => Some(QueryMemoryPool::from_manager(memory)),
            None => None,
        };
        Self {
            engine: Arc::new(engine),
            query_pool,
            statement_timeout: config.statement_timeout,
            seq_state: Arc::new(std::sync::Mutex::new(
                rizzdb_query::SessionSeqState::default(),
            )),
        }
    }

    /// A statement under the query memory pool and the statement timeout, if configured.
    fn statement(&self) -> Arc<rizzdb_query::Statement> {
        new_statement_with_seq(
            self.query_pool.as_ref(),
            self.statement_timeout,
            Some(Arc::clone(&self.seq_state)),
        )
    }

    /// The configured statement timeout, if any.
    pub fn statement_timeout(&self) -> Option<Duration> {
        self.statement_timeout
    }

    /// The read queries' memory pool, if the database has a limit.
    pub fn query_memory_pool(&self) -> Option<&Arc<QueryMemoryPool>> {
        self.query_pool.as_ref()
    }

    /// Executes any SQL statement (`SELECT`, `EXPLAIN`, `INSERT`, `UPDATE`, `DELETE`, `CREATE`,
    /// `ALTER`, `TRUNCATE`, `DROP`, `CHECKPOINT`, `COMPACT`).
    pub fn execute(&self, sql: &str) -> Result<SqlResult> {
        rizzdb_query::execute_sql_with(&self.engine, sql, &self.statement())
    }

    /// Like [`Database::execute`], with an explicit per-statement cooperative timeout.
    ///
    /// When both `timeout` and `DatabaseConfig::statement_timeout` are set, the shorter deadline
    /// applies.
    pub fn execute_with_timeout(&self, sql: &str, timeout: Option<Duration>) -> Result<SqlResult> {
        let effective = match (timeout, self.statement_timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        rizzdb_query::execute_sql_with(
            &self.engine,
            sql,
            &new_statement_with_seq(
                self.query_pool.as_ref(),
                effective,
                Some(Arc::clone(&self.seq_state)),
            ),
        )
    }

    /// Executes a SQL `SELECT` and returns named/typed [`QueryRows`].
    pub fn query(&self, sql: &str) -> Result<QueryRows> {
        let stmt = self.statement();
        let prepared = rizzdb_query::prepare_sql_with(sql, &stmt)?;
        if !prepared.is_select() {
            return Err(Error::InvalidQuery {
                message: "query() expects a SELECT statement".to_owned(),
            });
        }
        if prepared.is_locking_select() {
            let SqlResult::Query(rs) = prepared.execute_with(&self.engine, &[], &stmt)? else {
                return Err(Error::InvalidQuery {
                    message: "query() expects a SELECT statement".to_owned(),
                });
            };
            return QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref());
        }
        let ro = self.engine.begin_read_only();
        let rs = stmt.run(&ro, || prepared.query(&ro, &[]))?;
        QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())
    }

    /// Executes a read-only SQL `SELECT` query and returns both rows and [`SqlQueryStats`]
    /// (physical scan plan, rows fetched, and ordered-index entries asked).
    pub fn query_with_stats(&self, sql: &str) -> Result<(QueryRows, SqlQueryStats)> {
        let before = rizzdb_txn::thread_ordered_entries_asked();
        let ro = self.engine.begin_read_only();
        let (rs, mut stats) = self
            .statement()
            .run(&ro, || rizzdb_query::execute_sql_query_with_stats(&ro, sql))?;
        let after = rizzdb_txn::thread_ordered_entries_asked();
        stats.ordered_entries_asked = after.wrapping_sub(before);
        Ok((
            QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())?,
            stats,
        ))
    }

    /// Executes a disjunctive [`FacetQuery`] (OR within each selected column, AND across
    /// columns, excluding each counted column's own selection) using RizzDB's automatic
    /// `Bitmap` / `Fetch` / `Scan` planner.
    pub fn facets(&self, query: &FacetQuery) -> Result<(FacetCounts, FacetPath)> {
        let ro = self.engine.begin_read_only();
        self.statement()
            .run(&ro, || rizzdb_query::facets(&ro, query))
    }

    /// The rows a [`FacetQuery`] selects (its filter, selections and full-text match,
    /// [`FacetQuery::matching`]), sorted by `order_by` (empty, with a full-text match: by BM25
    /// relevance), the page `offset..offset + limit` with `columns`, and the total, at one
    /// snapshot.
    pub fn facet_rows(
        &self,
        query: &FacetQuery,
        columns: &[&str],
        order_by: &[(&str, Order)],
        offset: usize,
        limit: usize,
    ) -> Result<(usize, QueryRows)> {
        let ro = self.engine.begin_read_only();
        let rows = self.statement().run(&ro, || {
            rizzdb_query::facet_rows(&ro, query, columns, order_by, offset, limit)
        })?;
        Ok((
            rows.total,
            QueryRows::try_from_result_set_metered(rows.rows, self.query_pool.as_ref())?,
        ))
    }

    /// Like [`Self::facet_rows`], starting strictly after the sort-key tuple `after` (keyset
    /// pagination, no `OFFSET`).
    ///
    /// `after` must be empty (start from the first row) or have the same length and types as
    /// `order_by`. Returns `(total_matching_rows, page_rows)` at one snapshot.
    pub fn facet_rows_after(
        &self,
        query: &FacetQuery,
        columns: &[&str],
        order_by: &[(&str, Order)],
        after: &[Value],
        limit: usize,
    ) -> Result<(usize, QueryRows)> {
        let ro = self.engine.begin_read_only();
        let rows = self.statement().run(&ro, || {
            rizzdb_query::facet_rows_after(&ro, query, columns, order_by, after, limit)
        })?;
        Ok((
            rows.total,
            QueryRows::try_from_result_set_metered(rows.rows, self.query_pool.as_ref())?,
        ))
    }

    /// Prepares a SQL statement with optional positional parameters (`$1`, `$2`, ...) for
    /// repeated execution without re-parsing.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        Ok(PreparedStatement {
            engine: Arc::downgrade(&self.engine),
            query_pool: self.query_pool.clone(),
            statement_timeout: self.statement_timeout,
            seq_state: Arc::clone(&self.seq_state),
            inner: rizzdb_query::prepare_sql_with(sql, &self.statement())?,
        })
    }

    /// Opens a new owned [`Connection`] (session) for multi-statement transactions.
    pub fn connect(&self) -> Connection {
        let engine = Arc::downgrade(&self.engine);
        Connection {
            sql: rizzdb_query::SqlSession::new(
                Weak::clone(&engine),
                rizzdb_query::SessionGucs::default(),
            ),
            engine,
            query_pool: self.query_pool.clone(),
            statement_timeout: self.statement_timeout,
            default_statement_timeout: self.statement_timeout,
            cancel_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Flushes all memtables and derived index representations to disk and reclaims covered WAL
    /// segments.
    pub fn checkpoint(&self) -> Result<()> {
        self.engine.checkpoint_flushing()
    }

    /// Waits up to `timeout` for every secondary index on `table` to finish building and become
    /// readable at the current visible timestamp. Returns `true` if all indexes are ready.
    pub fn wait_indexes_ready(&self, table: &str, timeout: Duration) -> Result<bool> {
        let ro = self.engine.begin_read_only();
        let table_id = ro.table(table)?;
        let indexes = ro.indexes_of(table_id);
        drop(ro);
        // Wait for ordered indexes first because their `IndexReady` commits advance
        // `visible_ts`, which can push a concurrently built bitmap index's lower coverage bound
        // past a snapshot taken before the ordered builds completed.
        for idx in &indexes {
            if !idx.is_ordered() {
                continue;
            }
            match self.engine.wait_index_ready(idx.id, timeout) {
                Ok(_) => continue,
                Err(Error::NotCovered { .. }) => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        for idx in &indexes {
            if idx.is_fulltext() || idx.is_json_bitmap() || idx.is_ordered() {
                continue;
            }
            // Retry with a fresh visible timestamp if a concurrent commit (such as another
            // table's `IndexReady`) advanced `visible_ts` before this bitmap index started
            // building and moved its lower coverage bound past `ts`.
            let mut ready = false;
            for _ in 0..64 {
                let ts = self.engine.visible_ts();
                if self.engine.wait_for_index(idx.id, ts, timeout) {
                    ready = true;
                    break;
                }
                if self.engine.visible_ts() <= ts {
                    break;
                }
            }
            if !ready {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Rewrites every stored run of `table` once, after a checkpoint that flushes its writes
    /// (`Engine::lsm_compact_all`): its row groups take the deep levels' bounds and the data
    /// of dropped columns leaves the files. Runs moved down without a rewrite (an insert-only
    /// table's flushes of increasing keys) keep the smaller row groups of a flush, which a
    /// scan reads one group at a time; a read-mostly database, such as one prepared once and
    /// then served, is compacted this way after loading. The cost is one rewrite of the table.
    ///
    /// # Errors
    ///
    /// An unknown table, `Unsupported` for a table not stored in an LSM tree, the checkpoint's
    /// or a compaction's error.
    pub fn compact_table(&self, table: &str) -> Result<()> {
        let table_id = self.engine.begin_read_only().table(table)?;
        self.engine.checkpoint_flushing()?;
        self.engine.lsm_compact_all(table_id)
    }

    /// Bulk-loads rows (one [`Value`] per live column of `table`, in schema order) into `table`
    /// using [`BulkLoadMode::BestEffort`], returning the number of rows loaded.
    ///
    /// On an empty LSM or column-primary table with no indexes and no active online backup hold,
    /// rows are validated and streamed directly into sorted deep-level runs and installed
    /// atomically through the manifest (no per-row WAL or memtable overhead). Otherwise falls back
    /// to WAL-logged 5,000-row transactions (non-atomic across batches). Callers that require
    /// all-or-nothing atomicity or need to observe which path ran should use
    /// [`Database::bulk_load_with_mode`].
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `ArityMismatch`, `TypeMismatch`, `NullViolation`, `DuplicateKey`, or a
    /// storage/transaction error.
    pub fn bulk_load<I>(&self, table: &str, rows: I) -> Result<usize>
    where
        I: IntoIterator<Item = Vec<Value>>,
    {
        self.bulk_load_with_mode(table, rows, BulkLoadMode::BestEffort)
            .map(|r| r.rows)
    }

    /// Bulk-loads rows into `table` under `mode`, returning both the loaded row count and the
    /// execution path ([`BulkLoadPath::DirectAtomic`], [`BulkLoadPath::SingleTxnAtomic`], or
    /// [`BulkLoadPath::BatchedNonAtomic`]).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `ArityMismatch`, `TypeMismatch`, `NullViolation`, `DuplicateKey`,
    /// `UniqueViolation`, `CheckViolation`, `ForeignKeyViolation`, `Unsupported` /
    /// `WriteConflict` under [`BulkLoadMode::DirectOnly`], or a storage/transaction error.
    pub fn bulk_load_with_mode<I>(
        &self,
        table: &str,
        rows: I,
        mode: BulkLoadMode,
    ) -> Result<BulkLoadReport>
    where
        I: IntoIterator<Item = Vec<Value>>,
    {
        let (table_id, cat_ver, def) = {
            let tx = self.engine.begin_read_only();
            let id = tx.table(table)?;
            let def = tx.table_def(id)?;
            (id, tx.snapshot().catalog_version, def)
        };
        if !def.constraints.foreign_keys.is_empty() {
            if mode == BulkLoadMode::DirectOnly {
                return Err(Error::Unsupported {
                    message:
                        "direct atomic bulk_load is not supported on tables with FOREIGN KEY constraints"
                            .to_owned(),
                });
            }
            let statement = self.statement();
            statement.check_now()?;
            // Re-read the table definition inside the write transaction to avoid any schema
            // TOCTOU race across concurrent ALTER TABLE commits.
            let mut tx = self.engine.begin();
            let def = tx.table_def(table_id)?;
            let count = self.insert_constrained_rows(&mut tx, table_id, &def, rows, &statement)?;
            if count > 0 {
                tx.commit()?;
            }
            return Ok(BulkLoadReport {
                rows: count,
                path: BulkLoadPath::SingleTxnAtomic,
            });
        }

        let compiled = rizzdb_query::CompiledTableConstraints::compile(&def)?;
        let statement = self.statement();
        statement.check_now()?;
        let has_checks = !def.constraints.checks.is_empty();
        let has_bounds = !def.constraints.type_bounds.is_empty();
        let live_slots: Vec<usize> = def.live_columns().map(|(c, _)| c.index()).collect();
        let total_slots = def.columns.len();
        let all_live =
            live_slots.len() == total_slots && live_slots.iter().enumerate().all(|(i, &s)| i == s);

        if all_live && !has_checks && !has_bounds {
            self.engine.bulk_load_try_with_mode_checked(
                table_id,
                Some(cat_ver),
                rows.into_iter().enumerate().map(|(i, v)| {
                    if i.is_multiple_of(256) {
                        statement.check_now()?;
                    }
                    Ok(rizzdb_core::Row::new(v))
                }),
                mode,
            )
        } else {
            let mut idx = 0usize;
            let map_row = |vals: Vec<Value>| -> Result<rizzdb_core::Row> {
                if idx.is_multiple_of(256) {
                    statement.check_now()?;
                }
                idx += 1;
                let mut full = expand_live_row(vals, all_live, &live_slots, total_slots)?;
                def.apply_type_bounds(&mut full)?;
                let row = rizzdb_core::Row::new(full);
                def.check_row(&row)?;
                if has_checks {
                    compiled.check_row(&def, &row, statement.as_ref())?;
                }
                Ok(row)
            };
            self.engine.bulk_load_try_with_mode_checked(
                table_id,
                Some(cat_ver),
                rows.into_iter().map(map_row),
                mode,
            )
        }
    }

    fn insert_constrained_rows<I>(
        &self,
        tx: &mut rizzdb_txn::Txn<'_>,
        table_id: rizzdb_core::TableId,
        def: &rizzdb_core::TableDef,
        rows: I,
        statement: &rizzdb_query::Statement,
    ) -> Result<usize>
    where
        I: IntoIterator<Item = Vec<Value>>,
    {
        let compiled = rizzdb_query::CompiledTableConstraints::compile(def)?;
        let has_checks = !def.constraints.checks.is_empty();
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let has_self_ref_fk = def
            .constraints
            .foreign_keys
            .iter()
            .any(|fk| fk.parent_table == table_id);
        let live_slots: Vec<usize> = def.live_columns().map(|(c, _)| c.index()).collect();
        let total_slots = def.columns.len();
        let all_live =
            live_slots.len() == total_slots && live_slots.iter().enumerate().all(|(i, &s)| i == s);
        let mut count = 0usize;
        let mut deferred_rows: Vec<rizzdb_core::Row> = Vec::new();
        let mut deferred_mem: Vec<rizzdb_query::MemoryReservation> = Vec::new();
        for vals in rows {
            if count.is_multiple_of(256) {
                statement.check_now()?;
            }
            let mut full = expand_live_row(vals, all_live, &live_slots, total_slots)?;
            def.apply_type_bounds(&mut full)?;
            let row = rizzdb_core::Row::new(full);
            def.check_row(&row)?;
            if has_checks {
                compiled.check_row(def, &row, statement)?;
            }
            if has_fks && !has_self_ref_fk {
                rizzdb_query::check_row_foreign_keys(tx, def, &row)?;
            } else if has_self_ref_fk {
                if let Some(pool) = &self.query_pool {
                    deferred_mem.push(pool.reserve(estimate_row_bytes(&row))?);
                }
                deferred_rows.push(row.clone());
            }
            tx.insert(table_id, row)?;
            count += 1;
        }
        for (i, row) in deferred_rows.iter().enumerate() {
            if i.is_multiple_of(256) {
                statement.check_now()?;
            }
            rizzdb_query::check_row_foreign_keys(tx, def, row)?;
        }
        drop(deferred_mem);
        Ok(count)
    }

    /// Inserts multiple rows into `table` in a single atomic `Durability::Sync` transaction,
    /// resolving table metadata and ordered indexes once per batch instead of per-row SQL
    /// statement execution.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `ArityMismatch`, `TypeMismatch`, `NullViolation`, `DuplicateKey`,
    /// `UniqueViolation`, `CheckViolation`, `ForeignKeyViolation`, or a storage/transaction error.
    pub fn insert_rows<I>(&self, table: &str, rows: I) -> Result<usize>
    where
        I: IntoIterator<Item = Vec<Value>>,
    {
        self.insert_rows_with_durability(table, rows, Durability::Sync)
    }

    /// Like [`Database::insert_rows`], with an explicit commit [`Durability`] mode
    /// (`Durability::Sync` waits for `fdatasync`; `Durability::Async` returns once visible and
    /// is synced by the background group-commit drainer or the next checkpoint/close).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `ArityMismatch`, `TypeMismatch`, `NullViolation`, `DuplicateKey`,
    /// `UniqueViolation`, `CheckViolation`, `ForeignKeyViolation`, or a storage/transaction error.
    pub fn insert_rows_with_durability<I>(
        &self,
        table: &str,
        rows: I,
        durability: Durability,
    ) -> Result<usize>
    where
        I: IntoIterator<Item = Vec<Value>>,
    {
        let statement = self.statement();
        statement.check_now()?;
        let mut tx = self.engine.begin();
        tx.set_durability(durability);
        let table_id = tx.table(table)?;
        let def = tx.table_def(table_id)?;
        let has_checks = !def.constraints.checks.is_empty();
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let has_bounds = !def.constraints.type_bounds.is_empty();
        let live_slots: Vec<usize> = def.live_columns().map(|(c, _)| c.index()).collect();
        let total_slots = def.columns.len();
        let all_live =
            live_slots.len() == total_slots && live_slots.iter().enumerate().all(|(i, &s)| i == s);
        let count = if !has_checks && !has_fks {
            if all_live && !has_bounds {
                let mut total = 0usize;
                let mut iter = rows.into_iter();
                let mut chunk = Vec::with_capacity(256);
                loop {
                    statement.check_now()?;
                    chunk.clear();
                    for vals in iter.by_ref().take(256) {
                        chunk.push(rizzdb_core::Row::new(vals));
                    }
                    if chunk.is_empty() {
                        break;
                    }
                    total += tx.insert_batch(table_id, chunk.drain(..))?;
                }
                total
            } else {
                let mut mapped = Vec::new();
                for (i, vals) in rows.into_iter().enumerate() {
                    if i.is_multiple_of(256) {
                        statement.check_now()?;
                    }
                    let mut full = expand_live_row(vals, all_live, &live_slots, total_slots)?;
                    def.apply_type_bounds(&mut full)?;
                    mapped.push(rizzdb_core::Row::new(full));
                }
                tx.insert_batch(table_id, mapped)?
            }
        } else {
            self.insert_constrained_rows(&mut tx, table_id, &def, rows, statement.as_ref())?
        };
        if count > 0 {
            tx.commit()?;
        }
        Ok(count)
    }

    /// Searches a live engine-managed `FULLTEXT` index by name, returning up to `limit`
    /// BM25-ranked visible rows at a consistent MVCC snapshot.
    pub fn fts_search(&self, index_name: &str, query: &str, limit: usize) -> Result<FtsRows> {
        let statement = self.statement();
        statement.check_now()?;
        let hits = self.engine.fts_search(index_name, query, limit)?;
        statement.check_now()?;
        let live: Vec<(usize, (String, DataType))> = hits
            .table_def
            .live_columns()
            .map(|(cid, col)| (cid.index(), (col.name.clone(), col.data_type)))
            .collect();
        let columns: Vec<(String, DataType)> = live.iter().map(|(_, meta)| meta.clone()).collect();
        let mut scores = Vec::with_capacity(hits.rows.len());
        let mut raw_rows = Vec::with_capacity(hits.rows.len());
        let mut est_bytes = 0usize;
        for (score, row) in hits.rows {
            scores.push(score);
            let vals = row.values();
            let projected: Vec<Value> = live
                .iter()
                .map(|&(slot, _)| vals.get(slot).cloned().unwrap_or(Value::Null))
                .collect();
            est_bytes = est_bytes.saturating_add(
                projected
                    .iter()
                    .map(|v| match v {
                        Value::Text(s) => s.len() + 32,
                        Value::Bytes(b) => b.len() + 32,
                        Value::Json(j) => j.as_str().len() + 32,
                        _ => 24,
                    })
                    .sum::<usize>(),
            );
            raw_rows.push(projected);
        }
        let _mem = if let Some(pool) = self.query_pool.as_ref() {
            Some(pool.reserve(est_bytes)?)
        } else {
            None
        };
        Ok(FtsRows {
            total_hits: hits.total_hits,
            used_typo_fallback: hits.used_typo_fallback,
            scores,
            rows: QueryRows {
                columns,
                rows: raw_rows,
            },
        })
    }

    /// Returns live statistics (`doc_count`, `vocab_size`, `memory_bytes`) for a `FULLTEXT` index.
    pub fn fts_stats(&self, index_name: &str) -> Result<FtsStats> {
        self.engine.fts_stats(index_name)
    }

    /// Returns statistics (`doc_count`, `path_count`, `value_count`, `memory_bytes`) for a live
    /// dynamic JSON path bitmap index (`ADR-0049`).
    pub fn json_bitmap_stats(&self, index_name: &str) -> Result<JsonBitmapStats> {
        self.engine.json_bitmap_stats(index_name)
    }

    /// Takes a consistent online backup into an empty directory at `dest`.
    pub fn backup(&self, dest: impl AsRef<Path>) -> Result<BackupReport> {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dest)?);
        self.engine.backup(vfs, BackupOptions::default())
    }

    /// Runs a read-only online consistency check over the manifest, every data/index/blob file's
    /// checksums, retained WAL segments, orphan files, and cross-structure invariants.
    pub fn verify(&self, options: VerifyOptions) -> Result<VerifyReport> {
        self.engine.verify(options)
    }

    /// Runs a strictly read-only offline consistency check against the directory at `path`
    /// without creating, locking, deleting, or syncing any file on disk (`ADR-0101`).
    pub fn verify_offline(
        path: impl AsRef<Path>,
        config: DatabaseConfig,
        options: VerifyOptions,
    ) -> Result<VerifyReport> {
        let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::open_read_only(path)?);
        Engine::verify_offline(vfs, config.to_engine_config(), options)
    }

    /// Runs a strictly read-only offline consistency check against `vfs` (`ADR-0101`).
    pub fn verify_offline_vfs(
        vfs: Arc<dyn Vfs>,
        config: DatabaseConfig,
        options: VerifyOptions,
    ) -> Result<VerifyReport> {
        Engine::verify_offline(vfs, config.to_engine_config(), options)
    }

    /// Returns what recovery found when this database was opened (default for a freshly created
    /// database).
    pub fn recovery_report(&self) -> &RecoveryReport {
        self.engine.recovery_report()
    }

    /// Runs one incremental, rate-limited background checksum scrub step and returns its report.
    pub fn scrub_step(&self) -> Result<ScrubReport> {
        self.engine.scrub_step()
    }

    /// Waits up to `timeout` for background maintenance tasks to go idle.
    pub fn settle(&self, timeout: Duration) -> Result<bool> {
        self.engine.settle(timeout)
    }

    /// The highest commit timestamp visible to new snapshots.
    pub fn visible_ts(&self) -> Timestamp {
        self.engine.visible_ts()
    }

    /// Makes every commit assigned so far durable (ADR-0023 decision 4) and returns `durable_ts`.
    pub fn sync(&self) -> Result<Timestamp> {
        self.engine.sync()
    }

    /// Executes a read-only SQL `SELECT` at historical snapshot timestamp `ts` (pinned while the
    /// query runs; `ts` must be at or above the version horizon and at or below `visible_ts`).
    pub fn query_at(&self, ts: Timestamp, sql: &str) -> Result<QueryRows> {
        let ro = self.engine.read_at(ts)?;
        let rs = self
            .statement()
            .run(&ro, || rizzdb_query::execute_sql_query(&ro, sql))?;
        QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())
    }

    /// Executes a read-only SQL `SELECT` at snapshot timestamp `ts` and returns both rows and
    /// [`SqlQueryStats`] (physical scan plan, rows fetched, and ordered-index entries asked).
    pub fn query_at_with_stats(
        &self,
        ts: Timestamp,
        sql: &str,
    ) -> Result<(QueryRows, SqlQueryStats)> {
        let before = rizzdb_txn::thread_ordered_entries_asked();
        let ro = self.engine.read_at(ts)?;
        let (rs, mut stats) = self
            .statement()
            .run(&ro, || rizzdb_query::execute_sql_query_with_stats(&ro, sql))?;
        let after = rizzdb_txn::thread_ordered_entries_asked();
        stats.ordered_entries_asked = after.wrapping_sub(before);
        Ok((
            QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())?,
            stats,
        ))
    }

    /// Executes a disjunctive [`FacetQuery`] at snapshot timestamp `ts`.
    pub fn facets_at(&self, ts: Timestamp, query: &FacetQuery) -> Result<(FacetCounts, FacetPath)> {
        let ro = self.engine.read_at(ts)?;
        self.statement()
            .run(&ro, || rizzdb_query::facets(&ro, query))
    }

    /// Opens an owned, `Clone + Send + Sync + 'static` low-level [`Session`] handle supporting
    /// `begin`, `begin_read_only`, `read_at`, `sync`, and `metrics`.
    pub fn session(&self) -> Session {
        self.engine.session()
    }

    /// Captures a unified point-in-time [`DatabaseMetrics`] snapshot (timestamps, WAL, GC and
    /// retention, LSM storage, block cache, indexes, and query memory pool).
    pub fn metrics(&self) -> DatabaseMetrics {
        DatabaseMetrics {
            engine: self.engine.metrics(),
            query_memory_used_bytes: self.query_pool.as_ref().map_or(0, |p| p.used() as u64),
            query_memory_limit_bytes: self.query_pool.as_ref().map(|p| p.limit() as u64),
        }
    }

    /// Closes the database cleanly, sealing the WAL, stopping background workers, and releasing
    /// the directory `LOCK`.
    ///
    /// Surviving [`PreparedStatement`] and idle [`Connection`] handles do not block shutdown or
    /// hold `LOCK`; subsequent calls on them fail cleanly with [`Error::Closed`]. If a
    /// [`Connection`] still holds an uncommitted transaction, the engine still shuts down
    /// immediately and `LOCK` releases as soon as that transaction drops (ADR-0039).
    pub fn close(self) -> Result<()> {
        let res = self.engine.close_shared();
        drop(self.engine);
        res
    }

    /// Accessor used by `rizzdb-server` to share the underlying engine across connection threads.
    #[doc(hidden)]
    pub fn engine_arc(&self) -> Arc<Engine> {
        Arc::clone(&self.engine)
    }
}

/// A pre-parsed SQL statement supporting positional `$1, $2, ...` parameters.
///
/// Created via [`Database::prepare`] or [`Connection::prepare`] and safe to reuse across calls
/// (and across threads). Does not prevent [`Database::close`] from shutting down the database;
/// calls after close return [`Error::Closed`].
#[derive(Clone, Debug)]
pub struct PreparedStatement {
    engine: Weak<Engine>,
    query_pool: Option<Arc<QueryMemoryPool>>,
    statement_timeout: Option<Duration>,
    seq_state: Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>,
    inner: rizzdb_query::PreparedSql,
}

impl PreparedStatement {
    fn engine(&self) -> Result<Arc<Engine>> {
        let engine = self.engine.upgrade().ok_or(Error::Closed)?;
        if engine.is_closed() {
            return Err(Error::Closed);
        }
        Ok(engine)
    }

    fn statement(&self) -> Arc<rizzdb_query::Statement> {
        new_statement_with_seq(
            self.query_pool.as_ref(),
            self.statement_timeout,
            Some(Arc::clone(&self.seq_state)),
        )
    }

    /// Number of positional parameters (`$1..=$N`) referenced by this statement.
    pub fn param_count(&self) -> usize {
        self.inner.param_count()
    }

    /// Executes the statement with `params` against the database (DML auto-commits).
    pub fn execute(&self, params: &[Value]) -> Result<SqlResult> {
        let engine = self.engine()?;
        self.inner.execute_with(&engine, params, &self.statement())
    }

    /// Executes a prepared `SELECT` with `params` and returns [`QueryRows`].
    pub fn query(&self, params: &[Value]) -> Result<QueryRows> {
        let engine = self.engine()?;
        if !self.inner.is_select() {
            return Err(Error::InvalidQuery {
                message: "PreparedSql::query accepts SELECT statements only".to_owned(),
            });
        }
        if self.inner.is_locking_select() {
            let SqlResult::Query(rs) =
                self.inner
                    .execute_with(&engine, params, &self.statement())?
            else {
                return Err(Error::InvalidQuery {
                    message: "PreparedSql::query accepts SELECT statements only".to_owned(),
                });
            };
            return QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref());
        }
        let ro = engine.session().begin_read_only()?;
        let rs = self
            .statement()
            .run(&ro, || self.inner.query(&ro, params))?;
        QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())
    }
}

fn estimate_row_bytes(row: &rizzdb_core::Row) -> usize {
    let mut total = std::mem::size_of::<rizzdb_core::Row>() + std::mem::size_of_val(row.values());
    for v in row.values() {
        match v {
            Value::Text(s) => total = total.saturating_add(s.len()),
            Value::Json(j) => total = total.saturating_add(j.as_str().len()),
            Value::Bytes(b) => total = total.saturating_add(b.len()),
            _ => {}
        }
    }
    total
}

/// An owned client session supporting explicit `BEGIN` / `COMMIT` / `ROLLBACK` transactions.
///
/// Dropping a [`Connection`] while a transaction is active automatically rolls it back and
/// releases its snapshot pin. An idle [`Connection`] does not prevent [`Database::close`] from
/// shutting down the database or releasing `LOCK`; subsequent calls return [`Error::Closed`].
pub struct Connection {
    engine: Weak<Engine>,
    query_pool: Option<Arc<QueryMemoryPool>>,
    statement_timeout: Option<Duration>,
    default_statement_timeout: Option<Duration>,
    sql: rizzdb_query::SqlSession,
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
}

impl Connection {
    fn engine(&self) -> Result<Arc<Engine>> {
        self.sql.engine()
    }

    /// Returns a cloneable cooperative cancellation flag for this connection (`ADR-0112`).
    /// Setting it to `true` from another thread aborts any in-flight statement on this connection
    /// with [`Error::QueryCancelled`].
    pub fn cancel_handle(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    /// Current `search_path` GUC on this connection.
    pub fn search_path(&self) -> &str {
        self.sql.gucs().search_path()
    }

    /// Sets a session or transaction-local (`local = true`) GUC parameter (`ADR-0112`).
    pub fn set_guc(&mut self, param: &str, value: Option<&str>, local: bool) -> Result<()> {
        let action = if local {
            rizzdb_query::GucAction::Local
        } else {
            rizzdb_query::GucAction::Set
        };
        if param.eq_ignore_ascii_case("statement_timeout") {
            let parsed = match value {
                None => self.default_statement_timeout,
                Some(v) => {
                    let s = v.trim();
                    let ms: u64 = if let Some(n) = s.strip_suffix("ms") {
                        n.trim().parse().map_err(|_| Error::InvalidValue {
                            message: format!("invalid statement_timeout {v:?}"),
                        })?
                    } else if let Some(n) = s.strip_suffix('s') {
                        let secs: u64 = n.trim().parse().map_err(|_| Error::InvalidValue {
                            message: format!("invalid statement_timeout {v:?}"),
                        })?;
                        secs.saturating_mul(1_000)
                    } else {
                        s.parse().map_err(|_| Error::InvalidValue {
                            message: format!("invalid statement_timeout {v:?}"),
                        })?
                    };
                    (ms > 0).then(|| Duration::from_millis(ms))
                }
            };
            if !local || self.sql.is_explicit_block() {
                self.statement_timeout = parsed;
            }
            return Ok(());
        }
        if local && !self.sql.is_explicit_block() {
            // PostgreSQL treats SET LOCAL outside a transaction block as a validated no-op.
            let mut scratch = self.sql.gucs().clone();
            let _ = scratch.set_param_with_action(param, value, action)?;
            return Ok(());
        }
        let _ = self
            .sql
            .gucs_mut()
            .set_param_with_action(param, value, action)?;
        Ok(())
    }

    /// Resets one GUC parameter (or all parameters when `param` is `None`).
    pub fn reset_guc(&mut self, param: Option<&str>) -> Result<()> {
        match param {
            None => {
                let _ = self.sql.gucs_mut().reset_all();
                self.statement_timeout = self.default_statement_timeout;
                Ok(())
            }
            Some(p) => self.set_guc(p, None, false),
        }
    }

    /// Returns the current formatted value of GUC `param`.
    pub fn show_guc(&self, param: &str) -> Result<String> {
        self.sql.gucs().show_param(param, self.statement_timeout)
    }

    fn statement(&self) -> Arc<rizzdb_query::Statement> {
        let mut stmt = rizzdb_query::Statement::new()
            .metered(self.query_pool.as_ref())
            .with_cancel_flag(Arc::clone(&self.cancel_flag))
            .with_search_path(rizzdb_query::parse_search_path(
                self.sql.gucs().search_path(),
            ))
            .with_seq_state(Arc::clone(self.sql.seq_state()));
        #[allow(clippy::disallowed_methods)]
        if let Some(d) = self.statement_timeout {
            stmt = stmt.with_deadline(Some(std::time::Instant::now() + d));
        }
        Arc::new(stmt)
    }

    /// Whether an explicit transaction is currently open on this connection.
    pub fn in_transaction(&self) -> bool {
        self.sql.in_transaction()
    }

    /// Begins an explicit read-write transaction.
    pub fn begin(&mut self) -> Result<()> {
        self.sql.begin_explicit_strict()
    }

    /// Commits the active explicit transaction.
    pub fn commit(&mut self) -> Result<()> {
        let _ = self.commit_ts()?;
        Ok(())
    }

    /// Commits the active explicit transaction and returns its commit timestamp (`None` if the
    /// transaction had an empty write set).
    pub fn commit_ts(&mut self) -> Result<Option<Timestamp>> {
        self.sql.commit_explicit_strict()
    }

    /// Rolls back the active explicit transaction (releasing its snapshot pin).
    pub fn rollback(&mut self) -> Result<()> {
        self.sql.rollback_explicit_strict()
    }

    /// Establishes a named savepoint inside the active explicit transaction.
    ///
    /// Names are matched exactly (SQL `SAVEPOINT` folds unquoted identifiers to ASCII lowercase
    /// at parse time while preserving the case of double-quoted identifiers).
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.sql.savepoint(name)
    }

    /// Releases the most recent savepoint named `name` (exact-case match) and any savepoints
    /// established after it while keeping their writes in the active transaction.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.sql.release_savepoint(name)
    }

    /// Rolls back writes made after the most recent savepoint named `name` (exact-case match),
    /// keeping the savepoint itself active for subsequent rollbacks (matching PostgreSQL semantics).
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        self.sql.rollback_to_savepoint(name)
    }

    /// Makes every commit assigned so far durable (ADR-0023 decision 4) via this connection's
    /// [`Session::sync`] and returns `durable_ts`.
    pub fn sync(&self) -> Result<Timestamp> {
        self.engine()?.session().sync()
    }

    /// Executes a read-only SQL `SELECT` at historical snapshot timestamp `ts` via this
    /// connection's [`Session::read_at`].
    pub fn read_at(&self, ts: Timestamp, sql: &str) -> Result<QueryRows> {
        let engine = self.engine()?;
        let ro = engine.session().read_at(ts)?;
        let rs = self
            .statement()
            .run(&ro, || rizzdb_query::execute_sql_query(&ro, sql))?;
        QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())
    }

    /// The highest commit timestamp visible to new snapshots.
    pub fn visible_ts(&self) -> Timestamp {
        self.engine
            .upgrade()
            .map_or(Timestamp::ZERO, |e| e.visible_ts())
    }

    /// Captures a unified point-in-time [`DatabaseMetrics`] snapshot via this connection's
    /// session.
    pub fn metrics(&self) -> DatabaseMetrics {
        let Some(engine) = self.engine.upgrade() else {
            return DatabaseMetrics::default();
        };
        DatabaseMetrics {
            engine: engine.metrics(),
            query_memory_used_bytes: self.query_pool.as_ref().map_or(0, |p| p.used() as u64),
            query_memory_limit_bytes: self.query_pool.as_ref().map(|p| p.limit() as u64),
        }
    }

    /// Prepares a SQL statement with optional `$1, $2, ...` positional parameters.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        let _ = self.engine()?;
        Ok(PreparedStatement {
            engine: Weak::clone(&self.engine),
            query_pool: self.query_pool.clone(),
            statement_timeout: self.statement_timeout,
            seq_state: Arc::clone(self.sql.seq_state()),
            inner: rizzdb_query::prepare_sql_with(sql, &self.statement())?,
        })
    }

    #[allow(clippy::disallowed_methods)] // wall-clock deadline computed once at public facade boundary
    fn run_prepared_sql(
        &mut self,
        prepared: &rizzdb_query::PreparedSql,
        params: &[Value],
    ) -> Result<SqlResult> {
        let pool = self.query_pool.clone();
        let cancel_flag = Arc::clone(&self.cancel_flag);
        let deadline = self
            .statement_timeout
            .map(|d| std::time::Instant::now() + d);
        let (res, _stmt) =
            self.sql
                .execute_prepared(prepared, params, false, |gucs, seq_state| {
                    Arc::new(
                        rizzdb_query::Statement::new()
                            .metered(pool.as_ref())
                            .with_deadline(deadline)
                            .with_cancel_flag(Arc::clone(&cancel_flag))
                            .with_search_path(rizzdb_query::parse_search_path(gucs.search_path()))
                            .with_seq_state(Arc::clone(seq_state)),
                    )
                })?;
        Ok(res)
    }

    /// Executes a SQL statement on this connection.
    ///
    /// Supports SQL transaction control (`BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`,
    /// `ROLLBACK TO SAVEPOINT`) and session GUC commands (`SET`, `SET LOCAL`, `RESET`, `SHOW`,
    /// `DISCARD`). If an explicit transaction is active, `SELECT`, DML, and catalog
    /// DDL (`CREATE`/`DROP`/`ALTER`) run transactionally inside it (rolled back on `ROLLBACK` or
    /// `ROLLBACK TO SAVEPOINT`); otherwise each statement auto-commits. Maintenance statements
    /// (`CHECKPOINT`, `COMPACT`) are rejected inside an explicit transaction.
    pub fn execute(&mut self, sql: &str) -> Result<SqlResult> {
        let _ = self.engine()?;
        let first_word = rizzdb_query::peek_leading_sql_keyword(sql);
        if first_word.eq_ignore_ascii_case("SET")
            || first_word.eq_ignore_ascii_case("RESET")
            || first_word.eq_ignore_ascii_case("SHOW")
            || first_word.eq_ignore_ascii_case("DISCARD")
        {
            self.sql.check_not_aborted(false)?;
            return self.execute_guc_sql(sql);
        }
        if first_word.eq_ignore_ascii_case("BEGIN")
            || first_word.eq_ignore_ascii_case("START")
            || first_word.eq_ignore_ascii_case("COMMIT")
            || first_word.eq_ignore_ascii_case("END")
            || first_word.eq_ignore_ascii_case("ROLLBACK")
            || first_word.eq_ignore_ascii_case("ABORT")
            || first_word.eq_ignore_ascii_case("SAVEPOINT")
            || first_word.eq_ignore_ascii_case("RELEASE")
        {
            match rizzdb_query::parse(sql)?.kind() {
                rizzdb_query::StatementKind::Begin => {
                    self.begin()?;
                    return Ok(SqlResult::Ddl);
                }
                rizzdb_query::StatementKind::Commit => {
                    self.commit()?;
                    return Ok(SqlResult::Ddl);
                }
                rizzdb_query::StatementKind::Rollback => {
                    self.rollback()?;
                    return Ok(SqlResult::Ddl);
                }
                rizzdb_query::StatementKind::Savepoint(name) => {
                    self.savepoint(&name)?;
                    return Ok(SqlResult::Ddl);
                }
                rizzdb_query::StatementKind::ReleaseSavepoint(name) => {
                    self.release_savepoint(&name)?;
                    return Ok(SqlResult::Ddl);
                }
                rizzdb_query::StatementKind::RollbackToSavepoint(name) => {
                    self.rollback_to_savepoint(&name)?;
                    return Ok(SqlResult::Ddl);
                }
                _ => {}
            }
        }
        let prepared = rizzdb_query::prepare_sql_with(sql, &self.statement())?;
        self.run_prepared_sql(&prepared, &[])
    }

    fn execute_guc_sql(&mut self, sql: &str) -> Result<SqlResult> {
        let trimmed = rizzdb_query::strip_leading_sql_comments(sql)
            .trim()
            .trim_end_matches(';')
            .trim();
        let mut parts = trimmed.split_whitespace();
        let kw = parts.next().unwrap_or("");
        if kw.eq_ignore_ascii_case("SHOW") {
            let what = trimmed[kw.len()..].trim();
            if what.eq_ignore_ascii_case("ALL") {
                let rows = self
                    .sql
                    .gucs()
                    .show_all(self.statement_timeout)
                    .into_iter()
                    .map(|(n, v, d)| vec![Value::text(n), Value::text(&v), Value::text(d)])
                    .collect();
                let rs = ResultSet::from_rows(
                    vec![
                        ("name".to_owned(), DataType::Text),
                        ("setting".to_owned(), DataType::Text),
                        ("description".to_owned(), DataType::Text),
                    ],
                    rows,
                );
                return Ok(SqlResult::Query(rs));
            }
            let what_words: Vec<String> = what
                .split_whitespace()
                .map(str::to_ascii_uppercase)
                .collect();
            let canonical = if what_words == ["TIME", "ZONE"] {
                "TimeZone"
            } else if what_words == ["TRANSACTION", "ISOLATION", "LEVEL"] {
                "transaction_isolation"
            } else {
                what
            };
            let val = self.show_guc(canonical)?;
            let rs = ResultSet::from_rows(
                vec![(canonical.to_ascii_lowercase(), DataType::Text)],
                vec![vec![Value::text(&val)]],
            );
            return Ok(SqlResult::Query(rs));
        }
        if kw.eq_ignore_ascii_case("RESET") {
            let what = trimmed[kw.len()..].trim();
            let what_words: Vec<String> = what
                .split_whitespace()
                .map(str::to_ascii_uppercase)
                .collect();
            if what.eq_ignore_ascii_case("ALL") {
                self.reset_guc(None)?;
            } else if what_words == ["TIME", "ZONE"] {
                self.reset_guc(Some("TimeZone"))?;
            } else {
                self.reset_guc(Some(what))?;
            }
            return Ok(SqlResult::Ddl);
        }
        if kw.eq_ignore_ascii_case("DISCARD") {
            let what = trimmed[kw.len()..].trim();
            if what.eq_ignore_ascii_case("ALL") {
                if self.in_transaction() {
                    return Err(Error::InvalidQuery {
                        message: "DISCARD ALL cannot run inside a transaction block".to_owned(),
                    });
                }
                let _ = self.sql.gucs_mut().reset_all();
                self.statement_timeout = self.default_statement_timeout;
                self.sql.reset_seq_state();
            } else if what.eq_ignore_ascii_case("SEQUENCES") {
                self.sql.reset_seq_state();
            } else if !what.eq_ignore_ascii_case("PLANS") && !what.eq_ignore_ascii_case("TEMP") {
                return Err(Error::InvalidQuery {
                    message: format!("unsupported DISCARD target {what:?}"),
                });
            }
            return Ok(SqlResult::Ddl);
        }
        // SET [SESSION | LOCAL] <param> (= | TO) <value | DEFAULT>
        // Also accept SET TRANSACTION <modes>, SET SESSION CHARACTERISTICS AS TRANSACTION <modes>,
        // SET [SESSION | LOCAL] TIME ZONE <value>, and SET [SESSION | LOCAL] NAMES <value>.
        let mut rest = trimmed[kw.len()..].trim();
        let words_upper: Vec<String> = rest
            .split_whitespace()
            .take(5)
            .map(str::to_ascii_uppercase)
            .collect();
        if words_upper.first().map(String::as_str) == Some("TRANSACTION") {
            let modes = rest["TRANSACTION".len()..].trim();
            rizzdb_query::validate_transaction_modes(modes)?;
            return Ok(SqlResult::Ddl);
        }
        if words_upper.get(0..4)
            == Some(
                &[
                    "SESSION".to_owned(),
                    "CHARACTERISTICS".to_owned(),
                    "AS".to_owned(),
                    "TRANSACTION".to_owned(),
                ][..],
            )
        {
            let mut rem = rest;
            for tok in ["SESSION", "CHARACTERISTICS", "AS", "TRANSACTION"] {
                rem = rem[tok.len()..].trim();
            }
            rizzdb_query::validate_transaction_modes(rem)?;
            return Ok(SqlResult::Ddl);
        }
        let mut local = false;
        if let Some(after) = rest.get(..5).filter(|s| s.eq_ignore_ascii_case("LOCAL"))
            && rest
                .as_bytes()
                .get(after.len())
                .is_some_and(u8::is_ascii_whitespace)
        {
            local = true;
            rest = rest[5..].trim();
        } else if let Some(after) = rest.get(..7).filter(|s| s.eq_ignore_ascii_case("SESSION"))
            && rest
                .as_bytes()
                .get(after.len())
                .is_some_and(u8::is_ascii_whitespace)
        {
            rest = rest[7..].trim();
        }
        let sub_words: Vec<String> = rest
            .split_whitespace()
            .take(3)
            .map(str::to_ascii_uppercase)
            .collect();
        if sub_words.get(0..2) == Some(&["TIME".to_owned(), "ZONE".to_owned()][..]) {
            let rem = rest["TIME".len()..].trim();
            let raw_val = rem["ZONE".len()..].trim();
            let val = if raw_val.eq_ignore_ascii_case("DEFAULT")
                || raw_val.eq_ignore_ascii_case("LOCAL")
            {
                None
            } else {
                Some(raw_val.trim_matches('\''))
            };
            self.set_guc("TimeZone", val, local)?;
            return Ok(SqlResult::Ddl);
        }
        if sub_words.first().map(String::as_str) == Some("NAMES") {
            let raw_val = rest["NAMES".len()..].trim();
            let val = if raw_val.eq_ignore_ascii_case("DEFAULT") {
                None
            } else {
                Some(raw_val.trim_matches('\''))
            };
            self.set_guc("client_encoding", val, local)?;
            return Ok(SqlResult::Ddl);
        }
        let (param, raw_val) = if let Some(eq) = rest.find('=') {
            (rest[..eq].trim(), rest[eq + 1..].trim())
        } else {
            let mut split = rest.splitn(3, char::is_whitespace);
            let p = split.next().unwrap_or("").trim();
            let mid = split.next().unwrap_or("").trim();
            let val = split.next().unwrap_or("").trim();
            if mid.eq_ignore_ascii_case("TO") {
                (p, val)
            } else {
                return Err(Error::InvalidQuery {
                    message: format!("syntax error in SET command: {sql:?}"),
                });
            }
        };
        let val = if raw_val.eq_ignore_ascii_case("DEFAULT") {
            None
        } else {
            Some(raw_val.trim_matches('\''))
        };
        self.set_guc(param, val, local)?;
        Ok(SqlResult::Ddl)
    }

    /// Executes a [`PreparedStatement`] with `params` on this connection (inside the active
    /// explicit transaction if one is open, else auto-committing).
    pub fn execute_prepared(
        &mut self,
        stmt: &PreparedStatement,
        params: &[Value],
    ) -> Result<SqlResult> {
        let _ = self.engine()?;
        self.run_prepared_sql(&stmt.inner, params)
    }

    /// Executes a row-returning SQL statement (`SELECT`, `EXPLAIN`, or DML with `RETURNING`) on
    /// this connection and returns [`QueryRows`]. Non-row-returning statements are rejected before
    /// execution so mutations cannot silently commit.
    pub fn query(&mut self, sql: &str) -> Result<QueryRows> {
        let prepared = rizzdb_query::prepare_sql_with(sql, &self.statement())?;
        if !prepared.returns_rows() {
            return Err(Error::InvalidQuery {
                message: "query() expects a SELECT statement".to_owned(),
            });
        }
        let _ = self.engine()?;
        let res = self.run_prepared_sql(&prepared, &[])?;
        match res {
            SqlResult::Query(rs) => {
                QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())
            }
            SqlResult::Explain(plan) => Ok(QueryRows {
                columns: vec![("QUERY PLAN".to_owned(), DataType::Text)],
                rows: plan.lines().map(|line| vec![Value::text(line)]).collect(),
            }),
            _ => Err(Error::InvalidQuery {
                message: "query() expects a SELECT statement".to_owned(),
            }),
        }
    }

    /// Executes a prepared row-returning statement (`SELECT`, `EXPLAIN`, or DML with `RETURNING`)
    /// with `params` on this connection and returns [`QueryRows`]. Non-row-returning statements
    /// are rejected before execution so mutations cannot silently commit.
    pub fn query_prepared(
        &mut self,
        stmt: &PreparedStatement,
        params: &[Value],
    ) -> Result<QueryRows> {
        if !stmt.inner.returns_rows() {
            return Err(Error::InvalidQuery {
                message: "query_prepared() expects a SELECT statement".to_owned(),
            });
        }
        match self.execute_prepared(stmt, params)? {
            SqlResult::Query(rs) => {
                QueryRows::try_from_result_set_metered(rs, self.query_pool.as_ref())
            }
            SqlResult::Explain(plan) => Ok(QueryRows {
                columns: vec![("QUERY PLAN".to_owned(), DataType::Text)],
                rows: plan.lines().map(|line| vec![Value::text(line)]).collect(),
            }),
            _ => Err(Error::InvalidQuery {
                message: "query_prepared() expects a SELECT statement".to_owned(),
            }),
        }
    }
}

/// Result of [`Database::fts_search`]: BM25-ranked visible rows plus total hit count.
#[derive(Clone, Debug)]
pub struct FtsRows {
    /// Exact total matching documents in the inverted roaring bitmap.
    pub total_hits: u64,
    /// Whether edit-distance-1 typo tolerance was used for any query token.
    pub used_typo_fallback: bool,
    /// BM25 score for each returned row (same length & order as `rows`).
    pub scores: Vec<f32>,
    /// Returned rows in descending BM25 score order.
    pub rows: QueryRows,
}

/// Materialized query result with column schema and named/typed row accessors.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryRows {
    columns: Vec<(String, DataType)>,
    rows: Vec<Vec<Value>>,
}

impl QueryRows {
    /// Builds [`QueryRows`] from a columnar [`ResultSet`].
    pub fn from_result_set(rs: ResultSet) -> Self {
        let _t = profile::timer(profile::Phase::Materialize);
        Self {
            columns: rs.columns().to_vec(),
            rows: rs.to_rows(),
        }
    }

    /// Builds [`QueryRows`] from a columnar [`ResultSet`] while metering the peak overlap of the
    /// columnar result and the materialized `Vec<Vec<Value>>` table against `pool` (`ADR-0113`).
    fn try_from_result_set_metered(
        rs: ResultSet,
        pool: Option<&Arc<QueryMemoryPool>>,
    ) -> Result<Self> {
        let _guard = if let Some(pool) = pool {
            let mat_bytes = rs.row_count().saturating_mul(
                std::mem::size_of::<Vec<Value>>().saturating_add(
                    rs.columns()
                        .len()
                        .saturating_mul(std::mem::size_of::<Value>()),
                ),
            );
            let peak_bytes = rizzdb_query::estimate_result_set_bytes(&rs).saturating_add(mat_bytes);
            Some(pool.reserve(peak_bytes)?)
        } else {
            None
        };
        Ok(Self::from_result_set(rs))
    }

    /// Output column names and types.
    pub fn columns(&self) -> &[(String, DataType)] {
        &self.columns
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether there are zero rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Borrows row `index` with named/typed accessors.
    pub fn row(&self, index: usize) -> NamedRow<'_> {
        NamedRow {
            columns: &self.columns,
            values: &self.rows[index],
        }
    }

    /// Iterates over all rows with named/typed accessors.
    pub fn iter(&self) -> impl Iterator<Item = NamedRow<'_>> {
        self.rows.iter().map(|values| NamedRow {
            columns: &self.columns,
            values,
        })
    }

    /// Raw rows as `Vec<Vec<Value>>`.
    pub fn into_raw(self) -> Vec<Vec<Value>> {
        self.rows
    }
}

/// A borrowed row with named and typed column accessors.
#[derive(Clone, Copy, Debug)]
pub struct NamedRow<'a> {
    columns: &'a [(String, DataType)],
    values: &'a [Value],
}

impl<'a> NamedRow<'a> {
    /// Looks up a column value by name.
    pub fn get(&self, name: &str) -> Result<&'a Value> {
        let pos = self
            .columns
            .iter()
            .position(|(n, _)| n == name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: name.to_owned(),
            })?;
        Ok(&self.values[pos])
    }

    /// Looks up a column value by 0-based position.
    pub fn at(&self, index: usize) -> Option<&'a Value> {
        self.values.get(index)
    }

    /// Reads an integer column (`SMALLINT`, `INT`, `BIGINT`) by name (`Ok(None)` for SQL `NULL`).
    pub fn get_i64(&self, name: &str) -> Result<Option<i64>> {
        match self.get(name)? {
            Value::Null => Ok(None),
            v if v.as_i64().is_some() => Ok(v.as_i64()),
            other => Err(Error::InvalidQuery {
                message: format!("column {name:?} is not an integer: {other:?}"),
            }),
        }
    }

    /// Reads a floating-point column (`REAL`, `DOUBLE PRECISION`) by name (`Ok(None)` for SQL `NULL`).
    pub fn get_f64(&self, name: &str) -> Result<Option<f64>> {
        match self.get(name)? {
            Value::Null => Ok(None),
            Value::Float32(f) => Ok(Some(f64::from(f.get()))),
            Value::Float64(f) => Ok(Some(f.get())),
            other => Err(Error::InvalidQuery {
                message: format!("column {name:?} is not a float: {other:?}"),
            }),
        }
    }

    /// Reads a `Bool` column by name (`Ok(None)` for SQL `NULL`).
    pub fn get_bool(&self, name: &str) -> Result<Option<bool>> {
        match self.get(name)? {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(*b)),
            other => Err(Error::InvalidQuery {
                message: format!("column {name:?} is not Bool: {other:?}"),
            }),
        }
    }

    /// Reads a `Text` column by name (`Ok(None)` for SQL `NULL`).
    pub fn get_str(&self, name: &str) -> Result<Option<&'a str>> {
        match self.get(name)? {
            Value::Null => Ok(None),
            Value::Text(s) => Ok(Some(s.as_ref())),
            other => Err(Error::InvalidQuery {
                message: format!("column {name:?} is not Text: {other:?}"),
            }),
        }
    }

    /// Reads a `Bytes` (`BLOB` / `BYTEA`) column by name (`Ok(None)` for SQL `NULL`).
    pub fn get_bytes(&self, name: &str) -> Result<Option<&'a [u8]>> {
        match self.get(name)? {
            Value::Null => Ok(None),
            Value::Bytes(b) => Ok(Some(b.as_ref())),
            other => Err(Error::InvalidQuery {
                message: format!("column {name:?} is not Bytes: {other:?}"),
            }),
        }
    }

    /// Reads a `Json` column by name as its canonical JSON string (`Ok(None)` for SQL `NULL`).
    pub fn get_json(&self, name: &str) -> Result<Option<&'a str>> {
        match self.get(name)? {
            Value::Null => Ok(None),
            Value::Json(j) => Ok(Some(j.as_str())),
            other => Err(Error::InvalidQuery {
                message: format!("column {name:?} is not Json: {other:?}"),
            }),
        }
    }
}

/// A statement charging `pool`, cancelled after `timeout`, and sharing `seq_state` (ADR-0080).
#[allow(clippy::disallowed_methods)] // wall-clock deadline sits at public facade boundary
fn new_statement_with_seq(
    pool: Option<&Arc<QueryMemoryPool>>,
    timeout: Option<Duration>,
    seq_state: Option<Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>>,
) -> Arc<rizzdb_query::Statement> {
    let deadline = timeout.map(|d| std::time::Instant::now() + d);
    new_statement_with_deadline_and_seq(pool, deadline, seq_state)
}

fn new_statement_with_deadline_and_seq(
    pool: Option<&Arc<QueryMemoryPool>>,
    deadline: Option<std::time::Instant>,
    seq_state: Option<Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>>,
) -> Arc<rizzdb_query::Statement> {
    let mut stmt = rizzdb_query::Statement::new()
        .metered(pool)
        .with_deadline(deadline);
    if let Some(seq) = seq_state {
        stmt = stmt.with_seq_state(seq);
    }
    Arc::new(stmt)
}

fn expand_live_row(
    vals: Vec<Value>,
    all_live: bool,
    live_slots: &[usize],
    total_slots: usize,
) -> Result<Vec<Value>> {
    if all_live {
        return Ok(vals);
    }
    if vals.len() != live_slots.len() {
        return Err(Error::ArityMismatch {
            expected: live_slots.len(),
            actual: vals.len(),
        });
    }
    let mut full = vec![Value::Null; total_slots];
    for (&slot, v) in live_slots.iter().zip(vals) {
        full[slot] = v;
    }
    Ok(full)
}

#[cfg(test)]
mod facade_guc_parity_tests {
    use super::*;

    #[test]
    fn connection_guc_reset_local_aborted_and_pg_forms_match_pgwire() {
        let cfg = DatabaseConfig {
            statement_timeout: Some(Duration::from_millis(2_500)),
            ..Default::default()
        };
        let db = Database::in_memory_with(cfg).expect("open db");
        let mut conn = db.connect();

        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "2500ms");

        // SET LOCAL outside an explicit transaction is a validated no-op.
        conn.execute("SET LOCAL statement_timeout = '100ms'")
            .unwrap();
        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "2500ms");
        conn.execute("SET LOCAL search_path = 'other'").unwrap();
        assert_eq!(conn.search_path(), "\"$user\", public");

        // Session SET followed by RESET / RESET ALL / DISCARD ALL restores config default.
        conn.execute("SET statement_timeout = '500ms'").unwrap();
        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "500ms");
        conn.execute("RESET statement_timeout").unwrap();
        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "2500ms");

        conn.execute("SET statement_timeout = '0'").unwrap();
        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "0");
        conn.execute("RESET ALL").unwrap();
        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "2500ms");

        conn.execute("SET statement_timeout = '100ms'").unwrap();
        conn.execute("DISCARD ALL").unwrap();
        assert_eq!(conn.show_guc("statement_timeout").unwrap(), "2500ms");

        // Leading SQL comments + PG TIME ZONE / NAMES / TRANSACTION ISOLATION LEVEL forms.
        conn.execute("/* comment */ SET TIME ZONE 'UTC'").unwrap();
        let SqlResult::Query(tz_rs) = conn.execute("-- lead\nSHOW TIME ZONE").unwrap() else {
            panic!("expected query result");
        };
        assert_eq!(
            QueryRows::from_result_set(tz_rs).rows[0][0],
            Value::text("UTC")
        );
        conn.execute("RESET TIME ZONE").unwrap();
        conn.execute("SET NAMES 'UTF8'").unwrap();
        let SqlResult::Query(iso_rs) = conn.execute("SHOW TRANSACTION ISOLATION LEVEL").unwrap()
        else {
            panic!("expected query result");
        };
        assert_eq!(
            QueryRows::from_result_set(iso_rs).rows[0][0],
            Value::text("repeatable read")
        );

        // Unified default_transaction_read_only arm accepts PG aliases and rejects garbage with 22023.
        for alias in ["off", "false", "0", "no", "f", "default"] {
            conn.execute(&format!("SET default_transaction_read_only = '{alias}'"))
                .unwrap();
        }
        let err = conn
            .execute("SET default_transaction_read_only = 'bogus'")
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidParameterValue { .. }),
            "expected InvalidParameterValue (22023), got {err:?}"
        );

        // GUC statements inside an aborted transaction must fail with 25P02.
        conn.begin().unwrap();
        conn.sql.mark_error();
        let aborted_err = conn.execute("SHOW search_path").unwrap_err();
        assert!(
            aborted_err.to_string().contains("aborted"),
            "expected aborted-transaction error (25P02), got {aborted_err:?}"
        );
        conn.rollback().unwrap();
    }
}
