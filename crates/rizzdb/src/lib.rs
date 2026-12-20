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
use rizzdb_txn::{
    BackupOptions, Engine, EngineConfig, Maintenance, OwnedTxn, RowStorage, TxnSavepoint,
};

/// The profile of a query — counters and exclusive phase times of what a closure did on the
/// calling thread ([`profile::capture`]); `EXPLAIN ANALYZE` prints one.
pub use rizzdb_core::profile;

/// The file system seam (ADR-0011): a database stores its files through a [`vfs::Vfs`]. The
/// default is [`vfs::StdVfs`] over a directory; an embedder may wrap it
/// ([`Database::open_with_vfs`]), for example to act on read-ahead hints
/// ([`vfs::VfsReadFile::will_need`]) for its disk.
pub mod vfs {
    pub use rizzdb_log::{
        LOCK_FILE, StdVfs, SyncHandle, Vfs, VfsFile, VfsLock, VfsReadFile, copy_export,
    };
}
pub use metrics::DatabaseMetrics;
pub use rizzdb_core::{DataType, Error, Json, JsonScalarRef, Result, Timestamp, Value};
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
            cfg.memory_shares = Some(cfg.lsm.memory_shares().with_query(limit as u64));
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
    /// The read queries' memory pool (`DatabaseConfig::query_memory_limit`).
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
        Self {
            engine: Arc::new(engine),
            query_pool: config
                .query_memory_limit
                .map(|limit| QueryMemoryPool::with_manager(limit, memory)),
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
            &new_statement(self.query_pool.as_ref(), effective),
        )
    }

    /// Executes a SQL `SELECT` and returns named/typed [`QueryRows`].
    pub fn query(&self, sql: &str) -> Result<QueryRows> {
        let ro = self.engine.begin_read_only();
        let rs = self
            .statement()
            .run(&ro, || rizzdb_query::execute_sql_query(&ro, sql))?;
        Ok(QueryRows::from_result_set(rs))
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
        Ok((QueryRows::from_result_set(rs), stats))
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
        Ok((rows.total, QueryRows::from_result_set(rows.rows)))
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
        Ok((rows.total, QueryRows::from_result_set(rows.rows)))
    }

    /// Prepares a SQL statement with optional positional parameters (`$1`, `$2`, ...) for
    /// repeated execution without re-parsing.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        Ok(PreparedStatement {
            engine: Arc::downgrade(&self.engine),
            query_pool: self.query_pool.clone(),
            statement_timeout: self.statement_timeout,
            inner: rizzdb_query::prepare_sql(sql)?,
        })
    }

    /// Opens a new owned [`Connection`] (session) for multi-statement transactions.
    pub fn connect(&self) -> Connection {
        Connection {
            engine: Arc::downgrade(&self.engine),
            query_pool: self.query_pool.clone(),
            statement_timeout: self.statement_timeout,
            txn: None,
            savepoints: Vec::new(),
            seq_state: Arc::new(std::sync::Mutex::new(
                rizzdb_query::SessionSeqState::default(),
            )),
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
            // Re-read the table definition inside the write transaction to avoid any schema
            // TOCTOU race across concurrent ALTER TABLE commits.
            let mut tx = self.engine.begin();
            let def = tx.table_def(table_id)?;
            let compiled = rizzdb_query::CompiledTableConstraints::compile(&def)?;
            let has_checks = !def.constraints.checks.is_empty();
            let has_fks = !def.constraints.foreign_keys.is_empty();
            let has_self_ref_fk = def
                .constraints
                .foreign_keys
                .iter()
                .any(|fk| fk.parent_table == table_id);
            let live_slots: Vec<usize> = def.live_columns().map(|(c, _)| c.index()).collect();
            let total_slots = def.columns.len();
            let all_live = live_slots.len() == total_slots
                && live_slots.iter().enumerate().all(|(i, &s)| i == s);
            let mut count = 0usize;
            let mut deferred_rows: Vec<rizzdb_core::Row> = Vec::new();
            for vals in rows {
                let mut full = if all_live {
                    vals
                } else {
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
                    full
                };
                def.apply_type_bounds(&mut full)?;
                let row = rizzdb_core::Row::new(full);
                def.check_row(&row)?;
                if has_checks {
                    compiled.check_row(&def, &row, tx.statement().get())?;
                }
                if has_fks && !has_self_ref_fk {
                    rizzdb_query::check_row_foreign_keys(&mut tx, &def, &row)?;
                } else if has_self_ref_fk {
                    deferred_rows.push(row.clone());
                }
                tx.insert(table_id, row)?;
                count += 1;
            }
            for row in &deferred_rows {
                rizzdb_query::check_row_foreign_keys(&mut tx, &def, row)?;
            }
            if count > 0 {
                tx.commit()?;
            }
            return Ok(BulkLoadReport {
                rows: count,
                path: BulkLoadPath::SingleTxnAtomic,
            });
        }

        let compiled = rizzdb_query::CompiledTableConstraints::compile(&def)?;
        let statement = rizzdb_query::Statement::new();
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
                rows.into_iter().map(|v| Ok(rizzdb_core::Row::new(v))),
                mode,
            )
        } else {
            let map_row = |vals: Vec<Value>| -> Result<rizzdb_core::Row> {
                let mut full = if all_live {
                    vals
                } else {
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
                    full
                };
                def.apply_type_bounds(&mut full)?;
                let row = rizzdb_core::Row::new(full);
                def.check_row(&row)?;
                if has_checks {
                    compiled.check_row(&def, &row, &statement)?;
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
        let mut tx = self.engine.begin();
        tx.set_durability(durability);
        let table_id = tx.table(table)?;
        let def = tx.table_def(table_id)?;
        let compiled = rizzdb_query::CompiledTableConstraints::compile(&def)?;
        let statement = rizzdb_query::Statement::new();
        let has_checks = !def.constraints.checks.is_empty();
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let has_bounds = !def.constraints.type_bounds.is_empty();
        let live_slots: Vec<usize> = def.live_columns().map(|(c, _)| c.index()).collect();
        let total_slots = def.columns.len();
        let all_live =
            live_slots.len() == total_slots && live_slots.iter().enumerate().all(|(i, &s)| i == s);
        let count = if !has_checks && !has_fks {
            if all_live && !has_bounds {
                tx.insert_batch(table_id, rows.into_iter().map(rizzdb_core::Row::new))?
            } else {
                let mut mapped = Vec::new();
                for vals in rows {
                    let mut full = if all_live {
                        vals
                    } else {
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
                        full
                    };
                    def.apply_type_bounds(&mut full)?;
                    mapped.push(rizzdb_core::Row::new(full));
                }
                tx.insert_batch(table_id, mapped)?
            }
        } else {
            let has_self_ref_fk = def
                .constraints
                .foreign_keys
                .iter()
                .any(|fk| fk.parent_table == table_id);
            let mut count = 0usize;
            let mut deferred_rows: Vec<rizzdb_core::Row> = Vec::new();
            for vals in rows {
                let mut full = if all_live {
                    vals
                } else {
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
                    full
                };
                def.apply_type_bounds(&mut full)?;
                let row = rizzdb_core::Row::new(full);
                def.check_row(&row)?;
                if has_checks {
                    compiled.check_row(&def, &row, &statement)?;
                }
                if has_fks && !has_self_ref_fk {
                    rizzdb_query::check_row_foreign_keys(&mut tx, &def, &row)?;
                } else if has_self_ref_fk {
                    deferred_rows.push(row.clone());
                }
                tx.insert(table_id, row)?;
                count += 1;
            }
            for row in &deferred_rows {
                rizzdb_query::check_row_foreign_keys(&mut tx, &def, row)?;
            }
            count
        };
        if count > 0 {
            tx.commit()?;
        }
        Ok(count)
    }

    /// Searches a live engine-managed `FULLTEXT` index by name, returning up to `limit`
    /// BM25-ranked visible rows at a consistent MVCC snapshot.
    pub fn fts_search(&self, index_name: &str, query: &str, limit: usize) -> Result<FtsRows> {
        let hits = self.engine.fts_search(index_name, query, limit)?;
        let live: Vec<(usize, (String, DataType))> = hits
            .table_def
            .live_columns()
            .map(|(cid, col)| (cid.index(), (col.name.clone(), col.data_type)))
            .collect();
        let columns: Vec<(String, DataType)> = live.iter().map(|(_, meta)| meta.clone()).collect();
        let mut scores = Vec::with_capacity(hits.rows.len());
        let mut raw_rows = Vec::with_capacity(hits.rows.len());
        for (score, row) in hits.rows {
            scores.push(score);
            let vals = row.values();
            let projected = live
                .iter()
                .map(|&(slot, _)| vals.get(slot).cloned().unwrap_or(Value::Null))
                .collect();
            raw_rows.push(projected);
        }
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
        Ok(QueryRows::from_result_set(rs))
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
        Ok((QueryRows::from_result_set(rs), stats))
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
        new_statement(self.query_pool.as_ref(), self.statement_timeout)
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
        let ro = engine.session().begin_read_only()?;
        let rs = self
            .statement()
            .run(&ro, || self.inner.query(&ro, params))?;
        Ok(QueryRows::from_result_set(rs))
    }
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
    txn: Option<OwnedTxn>,
    savepoints: Vec<(String, TxnSavepoint)>,
    seq_state: Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>,
}

impl Connection {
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

    /// Whether an explicit transaction is currently open on this connection.
    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    /// Begins an explicit read-write transaction.
    pub fn begin(&mut self) -> Result<()> {
        if self.txn.is_some() {
            return Err(Error::InvalidQuery {
                message: "a transaction is already active on this connection".to_owned(),
            });
        }
        let engine = self.engine()?;
        self.txn = Some(engine.session().begin()?);
        self.savepoints.clear();
        Ok(())
    }

    /// Commits the active explicit transaction.
    pub fn commit(&mut self) -> Result<()> {
        let _ = self.commit_ts()?;
        Ok(())
    }

    /// Commits the active explicit transaction and returns its commit timestamp (`None` if the
    /// transaction had an empty write set).
    pub fn commit_ts(&mut self) -> Result<Option<Timestamp>> {
        self.savepoints.clear();
        let Some(tx) = self.txn.take() else {
            return Err(Error::NoActiveTransaction);
        };
        tx.commit()
    }

    /// Rolls back the active explicit transaction (releasing its snapshot pin).
    pub fn rollback(&mut self) -> Result<()> {
        self.savepoints.clear();
        let Some(tx) = self.txn.take() else {
            return Err(Error::NoActiveTransaction);
        };
        drop(tx);
        Ok(())
    }

    /// Establishes a named savepoint inside the active explicit transaction.
    ///
    /// Names are matched exactly (SQL `SAVEPOINT` folds unquoted identifiers to ASCII lowercase
    /// at parse time while preserving the case of double-quoted identifiers).
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        let Some(tx) = self.txn.as_mut() else {
            return Err(Error::NoActiveTransaction);
        };
        let sp = tx.savepoint();
        self.savepoints.push((name.to_owned(), sp));
        Ok(())
    }

    /// Releases the most recent savepoint named `name` (exact-case match) and any savepoints
    /// established after it while keeping their writes in the active transaction.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let Some(tx) = self.txn.as_mut() else {
            return Err(Error::NoActiveTransaction);
        };
        let Some(idx) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
            return Err(Error::InvalidSavepoint {
                name: name.to_owned(),
            });
        };
        let (_, sp) = self.savepoints.drain(idx..).next().expect("idx < len");
        tx.release_savepoint(sp);
        Ok(())
    }

    /// Rolls back writes made after the most recent savepoint named `name` (exact-case match),
    /// keeping the savepoint itself active for subsequent rollbacks (matching PostgreSQL semantics).
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let Some(tx) = self.txn.as_mut() else {
            return Err(Error::NoActiveTransaction);
        };
        let Some(idx) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
            return Err(Error::InvalidSavepoint {
                name: name.to_owned(),
            });
        };
        self.savepoints.truncate(idx + 1);
        let (saved_name, sp) = self.savepoints.pop().expect("idx < len");
        tx.rollback_to(sp);
        self.savepoints.push((saved_name, tx.savepoint()));
        Ok(())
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
        Ok(QueryRows::from_result_set(rs))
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
            inner: rizzdb_query::prepare_sql(sql)?,
        })
    }

    /// Executes a SQL statement on this connection.
    ///
    /// Supports SQL transaction control (`BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`,
    /// `ROLLBACK TO SAVEPOINT`). If an explicit transaction is active, `SELECT`, DML, and catalog
    /// DDL (`CREATE`/`DROP`/`ALTER`) run transactionally inside it (rolled back on `ROLLBACK` or
    /// `ROLLBACK TO SAVEPOINT`); otherwise each statement auto-commits. Maintenance statements
    /// (`CHECKPOINT`, `COMPACT`) are rejected inside an explicit transaction.
    pub fn execute(&mut self, sql: &str) -> Result<SqlResult> {
        let engine = self.engine()?;
        let stripped = strip_leading_sql_comments(sql);
        let first_word = stripped.split_whitespace().next().unwrap_or("");
        let first_word = first_word.trim_end_matches(';');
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
        let statement = self.statement();
        if let Some(tx) = self.txn.as_mut() {
            let _entered = statement.enter(tx)?;
            let res = rizzdb_query::execute_sql_in_txn(tx, sql)?;
            statement.finish()?;
            Ok(res)
        } else {
            rizzdb_query::execute_sql_with(&engine, sql, &statement)
        }
    }

    /// Executes a [`PreparedStatement`] with `params` on this connection (inside the active
    /// explicit transaction if one is open, else auto-committing).
    pub fn execute_prepared(
        &mut self,
        stmt: &PreparedStatement,
        params: &[Value],
    ) -> Result<SqlResult> {
        let engine = self.engine()?;
        let statement = self.statement();
        if let Some(tx) = self.txn.as_mut() {
            let _entered = statement.enter(tx)?;
            let res = stmt.inner.execute_in_txn(tx, params)?;
            statement.finish()?;
            Ok(res)
        } else {
            stmt.inner.execute_with(&engine, params, &statement)
        }
    }

    /// Executes a row-returning SQL statement (`SELECT`, `EXPLAIN`, or DML with `RETURNING`) on
    /// this connection and returns [`QueryRows`]. Non-row-returning statements are rejected before
    /// execution so mutations cannot silently commit.
    pub fn query(&mut self, sql: &str) -> Result<QueryRows> {
        let prepared = rizzdb_query::prepare_sql(sql)?;
        if !prepared.returns_rows() {
            return Err(Error::InvalidQuery {
                message: "query() expects a SELECT statement".to_owned(),
            });
        }
        let engine = self.engine()?;
        let statement = self.statement();
        let res = if let Some(tx) = self.txn.as_mut() {
            let _entered = statement.enter(tx)?;
            let res = prepared.execute_in_txn(tx, &[])?;
            statement.finish()?;
            res
        } else {
            prepared.execute_with(&engine, &[], &statement)?
        };
        match res {
            SqlResult::Query(rs) => Ok(QueryRows::from_result_set(rs)),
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
            SqlResult::Query(rs) => Ok(QueryRows::from_result_set(rs)),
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

/// Strips leading ASCII whitespace, `-- ...` line comments, and `/* ... */` (including nested)
/// block comments from `sql` so control-command detection handles commented statements cleanly.
fn strip_leading_sql_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            match rest.find('\n') {
                Some(idx) => sql = &rest[idx + 1..],
                None => return "",
            }
        } else if let Some(rest) = sql.strip_prefix("/*") {
            let bytes = rest.as_bytes();
            let mut i = 0;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return sql;
            }
            sql = &rest[i..];
        } else {
            return sql;
        }
    }
}

/// A statement charging `pool` and cancelled after `timeout`, as configured (ADR-0080).
#[allow(clippy::disallowed_methods)] // wall-clock deadline sits at public facade boundary
fn new_statement(
    pool: Option<&Arc<QueryMemoryPool>>,
    timeout: Option<Duration>,
) -> Arc<rizzdb_query::Statement> {
    new_statement_with_seq(pool, timeout, None)
}

#[allow(clippy::disallowed_methods)] // wall-clock deadline sits at public facade boundary
fn new_statement_with_seq(
    pool: Option<&Arc<QueryMemoryPool>>,
    timeout: Option<Duration>,
    seq_state: Option<Arc<std::sync::Mutex<rizzdb_query::SessionSeqState>>>,
) -> Arc<rizzdb_query::Statement> {
    let deadline = timeout.map(|d| std::time::Instant::now() + d);
    let mut stmt = rizzdb_query::Statement::new()
        .metered(pool)
        .with_deadline(deadline);
    if let Some(seq) = seq_state {
        stmt = stmt.with_seq_state(seq);
    }
    Arc::new(stmt)
}
