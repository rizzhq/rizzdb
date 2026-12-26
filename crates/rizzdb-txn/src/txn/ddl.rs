//! Transactional DDL staging overlay and atomic commit (`ADR-0060`).
//!
//! Catalog DDL executed inside an explicit [`Txn`] mutates only a transaction-private
//! [`StagedCatalog`] overlay using deterministic virtual IDs and empty [`EphemeralTable`]
//! authorities for tables created within the transaction. No WAL record, disk file, or published
//! catalog change happens until [`Txn::commit`], so `ROLLBACK` and `ROLLBACK TO SAVEPOINT` unwind
//! interleaved DDL and DML cleanly.
//!
//! At commit inside one drained `CommitSection`, First-Committer-Wins (FCW) verifies that no
//! concurrent DDL committed since `BEGIN` (`latest_catalog_version == base_version`), guaranteeing
//! that every virtual `TableId`/`IndexId` equals its committed ID. Pure-DDL transactions commit in
//! one `CatalogChange::Batch` WAL v7 frame; mixed DDL+DML transactions commit in one
//! `KIND_CATALOG_AND_COMMIT` WAL frame and raise `visible_ts` atomically past both records.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, ConflictTarget, Error, IndexDef, IndexId, IndexKind, Key,
    Result, Row, RowId, SchemaChange, TableConstraints, TableDef, TableDefInput, TableId,
    TableStorage, Timestamp, Value,
};
use rizzdb_index::ordered::OrderedIx;
use rizzdb_log::recovery::OwnedPrev;
use rizzdb_log::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};

use crate::catalog::{CatalogEntry, CatalogSnapshot, IndexEntry, Lifecycle, LifecycleEntry};
#[cfg(feature = "testing")]
use crate::open::lsm_unsupported;
use crate::table::Table;
use crate::{EngineInner, RepId, RowStorage};
use rizzdb_sync::sync::Ordering;

use super::{CommitTrace, Txn, UndoEntry, WriteOp, prune_then_check_liveness};

/// Maximum number of DDL operations buffered inside a single explicit transaction, bounding
/// `StagedCatalog` overlay clones and ephemeral authorities before commit.
const MAX_STAGED_DDL_OPS: usize = 256;

/// Transaction-private catalog overlay populated lazily on the first DDL statement inside a
/// [`Txn`] (`ADR-0060`).
#[derive(Debug)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct StagedCatalog {
    /// Working catalog snapshot reflecting the transaction's snapshot plus staged DDL ops.
    pub(crate) overlay: CatalogSnapshot,
    /// Virtual catalog version inside this transaction (increments on each staged DDL op).
    pub(crate) version: CatalogVersion,
    /// Committed catalog version observed at `Txn::begin` (checked by FCW at commit).
    pub(crate) base_version: CatalogVersion,
    /// Number of committed tables at `base_version` (IDs `>= base_table_count` were created in
    /// this transaction).
    pub(crate) base_table_count: u32,
    /// Number of committed indexes at `base_version` (IDs `>= base_index_count` were created in
    /// this transaction).
    pub(crate) base_index_count: u32,
    /// Next virtual `TableId` to allocate.
    pub(crate) next_table_id: u32,
    /// Next virtual `IndexId` to allocate.
    pub(crate) next_index_id: u32,
    /// Ordered sequence of staged atomic `CatalogChange` ops to commit in one WAL record.
    pub(crate) ops: Vec<CatalogChange>,
    /// Tables created inside this transaction (initially empty at `cat_ts`).
    pub(crate) created_tables: BTreeSet<TableId>,
    /// Existing committed tables receiving a staged `CREATE UNIQUE INDEX` (FCW rejects commits if
    /// any concurrent write mutated one of these tables after `read_ts`).
    pub(crate) unique_index_tables: BTreeSet<TableId>,
    /// Committed non-NULL unique-index tuples scanned when staging `CREATE UNIQUE INDEX` on an
    /// existing table, keyed by `(index_id, encoded_prefix) -> committed owner RowId`.
    pub(crate) staged_unique_existing: HashMap<(IndexId, Key), RowId>,
    /// Cumulative estimated heap bytes retained across all entries in `staged_unique_existing`.
    pub(crate) staged_unique_bytes: usize,
    /// Engine `MemoryManager` (`TxnSpill`) reservation tracking `staged_unique_existing` bytes
    /// (`ADR-0088`, `ADR-0113`); releases automatically on savepoint undo, commit, or rollback.
    pub(crate) staged_unique_guard: rizzdb_core::MemoryGuard,
    /// Optional build-failure error recorded atomically when an online unique-index build
    /// auto-drops on `UniqueViolation` (`ADR-0030` decision 5).
    pub(crate) drop_index_failure: Option<(IndexId, Error)>,
    /// Uncommitted `nextval`/`setval` advances on sequences staged within this transaction.
    pub(crate) staged_seq_overrides: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, rizzdb_core::SequenceDef>>,
    >,
}

impl StagedCatalog {
    /// Whether `index` is a unique ordered index staged in this transaction (already validated
    /// over visible rows and guaranteed to publish atomically as ready on commit).
    pub(crate) fn is_staged_unique_index(&self, index: IndexId) -> bool {
        self.ops.iter().any(|op| match op {
            CatalogChange::CreateIndex(d) => d.id == index && d.is_unique(),
            CatalogChange::CreateTableWithIndexes { indexes, .. } => {
                indexes.iter().any(|d| d.id == index && d.is_unique())
            }
            _ => false,
        })
    }

    pub(crate) fn check_op_limit(&self) -> Result<()> {
        if self.ops.len() >= MAX_STAGED_DDL_OPS {
            return Err(Error::TransactionTooLarge {
                size: self.ops.len().saturating_add(1),
            });
        }
        Ok(())
    }
}

/// Reversible truncation mark for one staged DDL mutation in `Txn::undo`.
#[derive(Debug)]
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct DdlUndoMark {
    tables_len: usize,
    indexes_len: usize,
    views_len: usize,
    schemas_len: usize,
    sequences_len: usize,
    lifecycle_len: usize,
    ops_len: usize,
    version: CatalogVersion,
    next_table_id: u32,
    next_index_id: u32,
    added_created_tables: Vec<TableId>,
    added_unique_table: Option<TableId>,
    added_unique_index: Option<IndexId>,
    /// Ephemeral indexes attached to a newly created table's ephemeral authority (detached on undo).
    attached_ephemeral_index: Option<(TableId, IndexId)>,
    /// Transaction-local staged sequence overrides specifically removed by this DDL op (restored on undo).
    removed_seq_overrides: Vec<(String, rizzdb_core::SequenceDef)>,
}

impl<'e> Txn<'e> {
    /// Whether this transaction has any staged uncommitted DDL operations.
    pub fn has_staged_ddl(&self) -> bool {
        self.state
            .staged_ddl
            .as_ref()
            .is_some_and(|s| !s.ops.is_empty())
    }

    /// Whether this transaction has any buffered or spilled DML writes or staged DDL operations.
    pub fn has_changes(&self) -> bool {
        self.has_any_writes() || self.has_staged_ddl()
    }

    /// Whether `index` was staged inside this transaction (virtual `IndexId` not yet published to
    /// the engine's live index registries).
    pub(crate) fn is_staged_index(&self, index: IndexId) -> bool {
        self.state
            .staged_ddl
            .as_ref()
            .is_some_and(|s| index.get() >= s.base_index_count)
    }

    /// Looks up a committed owner row recorded when staging `CREATE UNIQUE INDEX` on an existing
    /// table inside this transaction.
    pub(crate) fn staged_unique_owner(&self, index: IndexId, prefix: &Key) -> Option<RowId> {
        self.state
            .staged_ddl
            .as_ref()?
            .staged_unique_existing
            .get(&(index, prefix.clone()))
            .copied()
    }

    /// Ensures any spilled DML writes are either materialized back into `self.state.writes`/`self.state.own_keys`
    /// (when no savepoints are active and the total size fits in `MAX_RECORD`) or rejected with
    /// `Error::TransactionTooLarge` before inspecting `self.state.writes` or staging DDL (`ADR-0060`,
    /// `ADR-0081`). Never silently drops spilled rows.
    fn prepare_for_staged_ddl(&mut self) -> Result<()> {
        if !self.state.overlay.is_spilled() {
            return Ok(());
        }
        let max_bytes = rizzdb_log::wal::MAX_RECORD;
        if !self.state.savepoints.is_empty() || self.state.total_write_bytes > max_bytes as u64 {
            return Err(Error::TransactionTooLarge {
                size: usize::try_from(self.state.total_write_bytes).unwrap_or(usize::MAX),
            });
        }
        if self.state.spill_consumer.is_none() {
            self.state.spill_consumer = Some(
                self.engine
                    .lsm_env
                    .memory
                    .register_consumer(rizzdb_core::MemoryClass::TxnSpill),
            );
        }
        let prev_guard = self.state.write_mem_guard.bytes();
        let aux_bytes = (self.state.key_refs.len().saturating_mul(64))
            .saturating_add(self.state.indexes.approx_bytes()) as u64;
        let target = prev_guard.max(self.state.total_write_bytes.saturating_add(aux_bytes));
        if !self.state.write_mem_guard.try_resize(target) {
            let delta = target.saturating_sub(self.state.write_mem_guard.bytes());
            return Err(self.state.write_mem_guard.budget_exceeded_error(delta));
        }
        match self
            .state
            .overlay
            .materialize_into_mem(&mut self.state.own_keys, max_bytes)
        {
            Ok(Some(materialized_bytes)) => {
                self.state.writes_bytes = materialized_bytes;
                self.state.total_write_bytes = materialized_bytes as u64;
                let actual = (materialized_bytes as u64).saturating_add(aux_bytes);
                if !self.state.write_mem_guard.try_resize(actual) {
                    // Spill files have already been merged and removed; account any small residual
                    // overhead delta without leaving the transaction half-materialized.
                    // mem-mandatory: post-materialize staged DDL accounting delta after spill files removed
                    self.state.write_mem_guard.resize_mandatory(actual);
                }
            }
            Ok(None) => {
                self.state.write_mem_guard.shrink(
                    self.state
                        .write_mem_guard
                        .bytes()
                        .saturating_sub(prev_guard),
                );
            }
            Err(e) => {
                self.state.write_mem_guard.shrink(
                    self.state
                        .write_mem_guard
                        .bytes()
                        .saturating_sub(prev_guard),
                );
                return Err(e);
            }
        }
        Ok(())
    }

    fn ensure_staged_ddl(&mut self) -> Result<&mut StagedCatalog> {
        self.prepare_for_staged_ddl()?;
        if self.state.staged_ddl.is_none() {
            let base_version = self.snapshot.catalog_version;
            let mut overlay = (*self.catalog).clone();
            // `self.catalog` may contain concurrent DDL entries newer than `base_version`
            // (loaded after `pin.ts()`). Truncate to `<= base_version` so staged entries preserve
            // snapshot isolation, ascending catalog versions, and deterministic virtual IDs.
            let t_end = overlay
                .catalog
                .tables
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.tables.truncate(t_end);
            let i_end = overlay
                .catalog
                .indexes
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.indexes.truncate(i_end);
            let l_end = overlay
                .catalog
                .lifecycle
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.lifecycle.truncate(l_end);
            let v_end = overlay
                .catalog
                .views
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.views.truncate(v_end);
            let s_end = overlay
                .catalog
                .schemas
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.schemas.truncate(s_end);
            let q_end = overlay
                .catalog
                .sequences
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.sequences.truncate(q_end);
            let base_table_count = overlay
                .catalog
                .tables
                .iter()
                .map(|e| e.def.id.get().saturating_add(1))
                .max()
                .unwrap_or(0);
            let base_index_count = overlay
                .catalog
                .indexes
                .iter()
                .map(|e| e.def.id.get().saturating_add(1))
                .max()
                .unwrap_or(0);
            overlay.tables.retain(|id, _| id.get() < base_table_count);
            self.state.staged_ddl = Some(Box::new(StagedCatalog {
                overlay,
                version: base_version,
                base_version,
                base_table_count,
                base_index_count,
                next_table_id: base_table_count,
                next_index_id: base_index_count,
                ops: Vec::new(),
                created_tables: BTreeSet::new(),
                unique_index_tables: BTreeSet::new(),
                staged_unique_existing: HashMap::new(),
                staged_unique_bytes: 0,
                staged_unique_guard: rizzdb_core::MemoryGuard::empty(
                    Arc::clone(&self.engine.lsm_env.memory),
                    rizzdb_core::MemoryClass::TxnSpill,
                ),
                drop_index_failure: None,
                // lock: leaf (held only to update uncommitted transaction-local sequence value overrides)
                staged_seq_overrides: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                )),
            }));
        }
        Ok(self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("initialized above"))
    }

    fn check_staged_ddl_op_limit(&self) -> Result<()> {
        if let Some(s) = self.state.staged_ddl.as_deref() {
            s.check_op_limit()?;
        }
        Ok(())
    }

    fn capture_ddl_mark(&self) -> DdlUndoMark {
        let s = self
            .state
            .staged_ddl
            .as_deref()
            .expect("capture_ddl_mark requires initialized staged_ddl");
        DdlUndoMark {
            tables_len: s.overlay.catalog.tables.len(),
            indexes_len: s.overlay.catalog.indexes.len(),
            views_len: s.overlay.catalog.views.len(),
            schemas_len: s.overlay.catalog.schemas.len(),
            sequences_len: s.overlay.catalog.sequences.len(),
            lifecycle_len: s.overlay.catalog.lifecycle.len(),
            ops_len: s.ops.len(),
            version: s.version,
            next_table_id: s.next_table_id,
            next_index_id: s.next_index_id,
            added_created_tables: Vec::new(),
            added_unique_table: None,
            added_unique_index: None,
            attached_ephemeral_index: None,
            removed_seq_overrides: Vec::new(),
        }
    }

    pub(super) fn rollback_ddl_to(&mut self, mark: DdlUndoMark) {
        let Some(s) = self.state.staged_ddl.as_deref_mut() else {
            return;
        };
        if let Some((t, idx)) = mark.attached_ephemeral_index
            && let Some(tbl) = s.overlay.tables.get(&t)
        {
            tbl.sink.index_dropped(idx, self.snapshot.read_ts);
        }
        s.overlay.catalog.tables.truncate(mark.tables_len);
        s.overlay.catalog.indexes.truncate(mark.indexes_len);
        s.overlay.catalog.views.truncate(mark.views_len);
        s.overlay.catalog.schemas.truncate(mark.schemas_len);
        s.overlay.catalog.sequences.truncate(mark.sequences_len);
        s.overlay.catalog.lifecycle.truncate(mark.lifecycle_len);
        if mark.ops_len < s.ops.len() {
            let mut guard = s
                .staged_seq_overrides
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for op in &s.ops[mark.ops_len..] {
                if let CatalogChange::CreateSequence(d) | CatalogChange::AlterSequence(d) = op {
                    guard.remove(&d.name.to_ascii_lowercase());
                }
            }
        }
        s.ops.truncate(mark.ops_len);
        s.version = mark.version;
        let prev_next_table = mark.next_table_id;
        s.next_table_id = prev_next_table;
        s.next_index_id = mark.next_index_id;
        s.overlay.tables.retain(|id, _| id.get() < prev_next_table);
        for t in mark.added_created_tables {
            s.created_tables.remove(&t);
        }
        if let Some(t) = mark.added_unique_table {
            s.unique_index_tables.remove(&t);
        }
        if let Some(idx) = mark.added_unique_index {
            s.staged_unique_existing.retain(|(i, _), _| *i != idx);
            s.staged_unique_bytes = s
                .staged_unique_existing
                .keys()
                .map(|(_, k)| k.as_bytes().len().saturating_add(64))
                .sum();
            let _ = s
                .staged_unique_guard
                .try_resize(s.staged_unique_bytes as u64);
        }
        if !mark.removed_seq_overrides.is_empty() {
            let mut guard = s
                .staged_seq_overrides
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (k, v) in mark.removed_seq_overrides {
                guard.insert(k, v);
            }
        }
        if s.ops.is_empty() {
            self.state.staged_ddl = None;
        }
    }

    /// Stages `CREATE TABLE` (with optional inline `UNIQUE` ordered indexes) inside this
    /// transaction (`ADR-0060`). Visible immediately to subsequent statements in this transaction
    /// and rolled back completely on `ROLLBACK` or `ROLLBACK TO SAVEPOINT`.
    pub fn create_table_with_unique_indexes(
        &mut self,
        input: TableDefInput,
        storage_override: Option<TableStorage>,
        mut constraints: TableConstraints,
        unique_indexes: Vec<(String, Vec<ColumnId>)>,
        if_not_exists: bool,
    ) -> Result<Option<TableId>> {
        self.writable()?;
        self.enter()?;
        let storage = if let Some(explicit) = storage_override {
            explicit
        } else if self.engine.config.row_storage == RowStorage::Column
            || self
                .engine
                .config
                .column_primary_tables
                .contains(&input.name)
        {
            TableStorage::Column
        } else if self.engine.config.row_storage == RowStorage::Lsm {
            TableStorage::Lsm
        } else {
            TableStorage::Reference
        };
        let (def, index_defs) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let next_tid = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .tables
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0)
                },
                |s| s.next_table_id,
            );
            let id = TableId::new(next_tid);
            for fk in &mut constraints.foreign_keys {
                if fk.parent_table == rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL {
                    fk.parent_table = id;
                }
            }
            let base_idx = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .indexes
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0) as usize
                },
                |s| s.next_index_id as usize,
            );
            let has_pk = !input.primary_key.is_empty();
            let pk_offset = usize::from(has_pk);
            let primary_key_index = if has_pk {
                Some(IndexId::new(u32::try_from(base_idx).map_err(|_| {
                    Error::InvalidSchema {
                        message: "too many indexes".to_owned(),
                    }
                })?))
            } else {
                None
            };
            let def = TableDef {
                id,
                name: input.name,
                columns: input.columns,
                primary_key: input.primary_key,
                primary_key_index,
                storage,
                evolution: Default::default(),
                constraints,
            };
            def.validate()?;
            let (target_schema, _) = rizzdb_core::split_schema_name(&def.name);
            if !store.catalog.schema_exists(ver, target_schema) {
                return Err(Error::InvalidQuery {
                    message: format!("schema \"{target_schema}\" does not exist"),
                });
            }
            if store.catalog.table_by_name(ver, &def.name).is_ok()
                || store.catalog.view_by_name(ver, &def.name).is_some()
                || store.catalog.sequence_by_name(ver, &def.name).is_some()
            {
                if if_not_exists {
                    return Ok(None);
                }
                return Err(Error::TableExists { name: def.name });
            }
            #[cfg(feature = "testing")]
            if def.storage.is_lsm() && self.engine.config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            #[cfg(not(feature = "testing"))]
            if !def.storage.is_lsm() {
                return Err(crate::open::reference_unsupported(&def.name));
            }
            if pk_offset + unique_indexes.len() > usize::from(u16::MAX) {
                return Err(Error::InvalidSchema {
                    message: format!(
                        "table {:?} exceeds maximum of {} ordered indexes",
                        def.name,
                        u16::MAX
                    ),
                });
            }
            let mut index_defs: Vec<IndexDef> = Vec::with_capacity(1 + unique_indexes.len());
            let mut seen_names = BTreeSet::new();
            let name_taken = |cand: &str| {
                store.catalog.indexes.iter().any(|e| {
                    e.version <= ver
                        && e.def.name == cand
                        && !store.catalog.index_dropped(ver, e.def.id)
                })
            };
            if let Some(pk_id) = primary_key_index {
                let mut pk_name = format!("{}_pkey", def.name);
                if name_taken(&pk_name) || unique_indexes.iter().any(|(n, _)| n == &pk_name) {
                    let mut suffix = 1u64;
                    loop {
                        let cand = format!("{}_pkey{suffix}", def.name);
                        if !name_taken(&cand) && !unique_indexes.iter().any(|(n, _)| n == &cand) {
                            pk_name = cand;
                            break;
                        }
                        suffix += 1;
                    }
                }
                let pk_def = IndexDef {
                    id: pk_id,
                    name: pk_name.clone(),
                    table: id,
                    kind: IndexKind::Ordered {
                        columns: def.primary_key.clone(),
                        desc: vec![false; def.primary_key.len()],
                        unique: true,
                    },
                };
                pk_def.validate(&def)?;
                seen_names.insert(pk_name);
                index_defs.push(pk_def);
            }
            for (offset, (idx_name, cols)) in unique_indexes.into_iter().enumerate() {
                let idx_id =
                    IndexId::new(u32::try_from(base_idx + pk_offset + offset).map_err(|_| {
                        Error::InvalidSchema {
                            message: "too many indexes".to_owned(),
                        }
                    })?);
                let desc = vec![false; cols.len()];
                let idx_def = IndexDef {
                    id: idx_id,
                    name: idx_name,
                    table: id,
                    kind: IndexKind::Ordered {
                        columns: cols,
                        desc,
                        unique: true,
                    },
                };
                idx_def.validate(&def)?;
                if !seen_names.insert(idx_def.name.clone()) || name_taken(&idx_def.name) {
                    return Err(Error::TableExists { name: idx_def.name });
                }
                index_defs.push(idx_def);
            }
            // Validate foreign keys against the transaction's effective catalog (so tables
            // created earlier in the same transaction can be referenced).
            for fk in &def.constraints.foreign_keys {
                let mut target_sorted = fk.parent_columns.clone();
                target_sorted.sort();
                if fk.parent_table == id {
                    let mut pk_sorted = def.primary_key.clone();
                    pk_sorted.sort();
                    let matches_pk = def.has_primary_key() && pk_sorted == target_sorted;
                    let matches_unique = !matches_pk
                        && index_defs.iter().any(|ix| {
                            let mut cols = ix.columns().to_vec();
                            cols.sort();
                            cols == target_sorted
                        });
                    if !matches_pk && !matches_unique {
                        return Err(Error::InvalidSchema {
                            message: format!(
                                "foreign key on {:?} requires a primary key or unique index on referenced columns",
                                def.name
                            ),
                        });
                    }
                    continue;
                }
                let parent_def = store.catalog.table_def(ver, fk.parent_table)?;
                let mut pk_sorted = parent_def.primary_key.clone();
                pk_sorted.sort();
                let matches_pk = parent_def.has_primary_key() && pk_sorted == target_sorted;
                let matches_ready_unique = !matches_pk
                    && store
                        .catalog
                        .ordered_indexes_of(ver, fk.parent_table)
                        .into_iter()
                        .any(|ix| {
                            let is_staged_unique = self
                                .state
                                .staged_ddl
                                .as_ref()
                                .is_some_and(|s| s.is_staged_unique_index(ix.id));
                            if !ix.is_unique()
                                || (store.catalog.index_ready(ver, ix.id).is_none()
                                    && !is_staged_unique)
                            {
                                return false;
                            }
                            let mut cols = ix.columns().to_vec();
                            cols.sort();
                            cols == target_sorted
                        });
                if !matches_pk && !matches_ready_unique {
                    return Err(Error::InvalidSchema {
                        message: format!(
                            "foreign key on {:?} requires a primary key or ready unique index on referenced table {:?}",
                            def.name, parent_def.name
                        ),
                    });
                }
            }
            (def, index_defs)
        };

        let id = def.id;
        let ephemeral = Arc::new(Table::new(
            id,
            Arc::new(crate::table::EphemeralTable::new(
                &def,
                self.snapshot.read_ts,
            )),
            None,
        ));
        for idx_def in &index_defs {
            ephemeral
                .sink
                .index_added(idx_def, &def, self.snapshot.read_ts)?;
            ephemeral.sink.index_backfilled(idx_def.id);
            ephemeral.sink.set_index_complete(idx_def.id);
        }

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.next_table_id = id.get() + 1;
        s.next_index_id += u32::try_from(index_defs.len()).expect("index count fits u32");
        s.created_tables.insert(id);
        s.overlay.add_table(
            CatalogEntry {
                commit_ts: read_ts,
                version: next_ver,
                def: std::sync::Arc::new(def.clone()),
            },
            ephemeral,
        );
        for idx_def in &index_defs {
            s.overlay.catalog.add_index(IndexEntry {
                commit_ts: read_ts,
                version: next_ver,
                def: idx_def.clone(),
            });
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::IndexReady(idx_def.id),
            });
        }
        let change = if index_defs.is_empty() {
            CatalogChange::CreateTable(def)
        } else {
            CatalogChange::CreateTableWithIndexes {
                table: def,
                indexes: index_defs,
            }
        };
        s.ops.push(change);
        if let Some(m) = mark.as_mut() {
            m.added_created_tables.push(id);
            self.state.undo.push(UndoEntry::Ddl(mark.expect("some")));
        }
        Ok(Some(id))
    }

    /// Stages `CREATE [UNIQUE] INDEX` (ordered, bitmap, fulltext, or JSON-bitmap) inside this
    /// transaction (`ADR-0060`).
    ///
    /// For `UNIQUE` ordered indexes, validates all visible rows (committed + own writes)
    /// immediately and records committed unique tuples so subsequent writes in the same
    /// transaction enforce uniqueness before commit.
    pub fn create_index_def(
        &mut self,
        name: &str,
        table: TableId,
        kind: IndexKind,
        if_not_exists: bool,
    ) -> Result<Option<IndexId>> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let (table_def, idx_def, is_created_in_txn) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let table_def = store.catalog.table_def(ver, table)?.clone();
            let name_taken = store.catalog.indexes.iter().any(|e| {
                e.version <= ver
                    && e.def.name == name
                    && !store.catalog.index_dropped(ver, e.def.id)
            });
            if name_taken && if_not_exists {
                return Ok(None);
            }
            let next_idx = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .indexes
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0)
                },
                |s| s.next_index_id,
            );
            let idx_def = IndexDef {
                id: IndexId::new(next_idx),
                name: name.to_owned(),
                table,
                kind,
            };
            idx_def.validate(&table_def)?;
            if name_taken {
                return Err(Error::TableExists {
                    name: name.to_owned(),
                });
            }
            if idx_def.is_ordered() {
                let staged_ordered: usize = self.state.staged_ddl.as_ref().map_or(0, |s| {
                    s.ops
                        .iter()
                        .map(|op| match op {
                            CatalogChange::CreateIndex(d) if d.table == table && d.is_ordered() => {
                                1
                            }
                            CatalogChange::CreateTableWithIndexes { table: t, indexes }
                                if t.id == table =>
                            {
                                indexes.iter().filter(|d| d.is_ordered()).count()
                            }
                            _ => 0,
                        })
                        .sum()
                });
                let committed_ordered = store.catalog.ordered_indexes_of(ver, table).len();
                let attached_trees = store
                    .tables
                    .get(&table)
                    .and_then(|h| h.storage())
                    .map_or(0, |lsm| lsm.index_tree_count());
                if committed_ordered.saturating_add(staged_ordered) >= usize::from(u16::MAX)
                    || attached_trees.saturating_add(staged_ordered) >= usize::from(u16::MAX)
                {
                    return Err(Error::InvalidSchema {
                        message: format!(
                            "table {:?} already has the maximum number of ordered indexes ({})",
                            table_def.name,
                            u16::MAX
                        ),
                    });
                }
            }
            let is_created = self
                .state
                .staged_ddl
                .as_ref()
                .is_some_and(|s| s.created_tables.contains(&table));
            (table_def, idx_def, is_created)
        };

        // For ordered indexes, validate key length bounds (and uniqueness when unique) over all
        // visible rows (committed snapshot overlaid with uncommitted writes in this transaction)
        // by streaming only the indexed columns in bounded chunks rather than materializing the
        // full table in memory.
        let mut committed_unique_tuples: Vec<(Key, RowId)> = Vec::new();
        let mut scan_guard = rizzdb_core::MemoryGuard::empty(
            Arc::clone(&self.engine.lsm_env.memory),
            rizzdb_core::MemoryClass::TxnSpill,
        );
        let mut retained_unique_bytes: usize = 0;
        if idx_def.is_ordered() {
            let ix = OrderedIx::new(&idx_def, &table_def);
            if idx_def.is_unique() || ix.has_variable_key_column() {
                self.check_cancel()?;
                let unique_budget = usize::try_from(
                    self.engine
                        .config
                        .lsm
                        .write_buffer_bytes()
                        .min(64 * 1024 * 1024),
                )
                .unwrap_or(64 * 1024 * 1024);
                self.check_staged_ddl_op_limit()?;
                let mut unique_used: usize = self
                    .state
                    .staged_ddl
                    .as_deref()
                    .map_or(0, |s| s.staged_unique_bytes);
                let mut seen: HashSet<Key> = HashSet::new();

                if !is_created_in_txn {
                    let mut unique_cols: Vec<ColumnId> = Vec::with_capacity(ix.columns().len());
                    let mut pos_to_col: Vec<usize> = Vec::with_capacity(ix.columns().len());
                    for &c in ix.columns() {
                        if let Some(pos) = unique_cols.iter().position(|&u| u == c) {
                            pos_to_col.push(pos);
                        } else {
                            pos_to_col.push(unique_cols.len());
                            unique_cols.push(c);
                        }
                    }
                    let reader = self.reader_of(table);
                    let mut cursor = reader.scan(
                        self.snapshot.read_ts,
                        crate::table::ScanRequest::columns(
                            crate::RowIdRange::all(),
                            &table_def,
                            &unique_cols,
                            &[],
                        ),
                    )?;
                    let batch_size = self.engine.work_batch().max(1_024);
                    let mut tuple: Vec<Value> = Vec::with_capacity(ix.columns().len());
                    loop {
                        self.check_cancel()?;
                        let chunk = cursor.next_chunk(batch_size)?;
                        let batch = chunk
                            .fetched
                            .into_batch()
                            .expect("a projected scan returns a batch");
                        for (j, &rid) in batch.row_ids.iter().enumerate() {
                            if (j & 0xFF) == 0 {
                                self.check_cancel()?;
                            }
                            if self
                                .state
                                .overlay
                                .unspilled_writes()
                                .contains_key(&(table, rid))
                            {
                                continue;
                            }
                            tuple.clear();
                            for &col_idx in &pos_to_col {
                                tuple.push(batch.columns[col_idx].get(j));
                            }
                            if ix.has_variable_key_column() {
                                Key::check_index_entry_len(ix.cols(), &tuple)?;
                            }
                            if !idx_def.is_unique()
                                || tuple.iter().any(|v| matches!(v, Value::Null))
                            {
                                continue;
                            }
                            let prefix = Key::encode_index_prefix(ix.cols(), &tuple)
                                .expect("a checked row encodes");
                            let entry_bytes = prefix.as_bytes().len().saturating_mul(2) + 128;
                            unique_used = unique_used.saturating_add(entry_bytes);
                            if unique_used > unique_budget {
                                return Err(Error::MemoryBudgetExceeded {
                                    used: unique_used,
                                    budget: unique_budget,
                                });
                            }
                            if !scan_guard.try_grow(entry_bytes as u64) {
                                return Err(scan_guard.budget_exceeded_error(entry_bytes as u64));
                            }
                            if !seen.insert(prefix.clone()) {
                                return Err(Error::UniqueViolation {
                                    table,
                                    index: idx_def.id,
                                });
                            }
                            retained_unique_bytes = retained_unique_bytes
                                .saturating_add(prefix.as_bytes().len().saturating_add(64));
                            committed_unique_tuples.push((prefix, rid));
                        }
                        if !chunk.more {
                            break;
                        }
                    }
                }

                for (idx, ((_, _), op)) in self
                    .state
                    .overlay
                    .unspilled_writes()
                    .range((table, RowId::new(0))..)
                    .take_while(|((wt, _), _)| *wt == table)
                    .enumerate()
                {
                    if (idx & 0xFF) == 0 {
                        self.check_cancel()?;
                    }
                    let row = match op {
                        WriteOp::Insert(row)
                        | WriteOp::Update(row, _)
                        | WriteOp::Patch(row, ..) => row,
                        WriteOp::Delete(..) | WriteOp::Cancelled => continue,
                    };
                    let resolved = crate::blobs::resolve_row_slots(
                        row,
                        ix.columns(),
                        self.engine.blob_reader.as_ref(),
                    )?;
                    ix.check_row_key_len(&table_def, &resolved)?;
                    if !idx_def.is_unique() {
                        continue;
                    }
                    let (prefix, null) = ix.prefix(&table_def, &resolved);
                    if null {
                        continue;
                    }
                    let entry_bytes = prefix.as_bytes().len() + 64;
                    unique_used = unique_used.saturating_add(entry_bytes);
                    if unique_used > unique_budget {
                        return Err(Error::MemoryBudgetExceeded {
                            used: unique_used,
                            budget: unique_budget,
                        });
                    }
                    if !scan_guard.try_grow(entry_bytes as u64) {
                        return Err(scan_guard.budget_exceeded_error(entry_bytes as u64));
                    }
                    if !seen.insert(prefix) {
                        return Err(Error::UniqueViolation {
                            table,
                            index: idx_def.id,
                        });
                    }
                }
                // Drop `seen` and shrink `scan_guard` to only the retained `committed_unique_tuples`
                // bytes before transferring ownership to `StagedCatalog::staged_unique_guard`.
                drop(seen);
                let _ = scan_guard.try_resize(retained_unique_bytes as u64);
            }
        }

        // Collect own-write rows and committed pre-images for any rows already buffered on `table`
        // so `self.state.indexes` tracks their unique tuples and `OldEntry` tombstones across future
        // writes, savepoints, and commit (`ADR-0060`). Resolve out-of-row blobs across *all* unique
        // ordered indexes on `table` (existing + new) because `record_with_undo` below replaces the
        // full per-row tuple list for every unique index on `table`.
        let own_rows_for_index: Vec<(RowId, Row)> = if idx_def.is_ordered() && idx_def.is_unique() {
            let mut resolve_cols: Vec<ColumnId> =
                OrderedIx::new(&idx_def, &table_def).columns().to_vec();
            for existing in self.ordered_of(table)?.iter().filter(|ix| ix.unique) {
                for &col in existing.columns() {
                    if !resolve_cols.contains(&col) {
                        resolve_cols.push(col);
                    }
                }
            }
            let mut out = Vec::new();
            for ((_, rid), op) in self
                .state
                .overlay
                .unspilled_writes()
                .range((table, RowId::new(0))..)
                .take_while(|((wt, _), _)| *wt == table)
            {
                let row = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => row,
                    WriteOp::Delete(..) | WriteOp::Cancelled => continue,
                };
                let resolved = crate::blobs::resolve_row_slots(
                    row,
                    &resolve_cols,
                    self.engine.blob_reader.as_ref(),
                )?;
                out.push((*rid, resolved.into_owned()));
            }
            out
        } else {
            Vec::new()
        };
        let committed_old_for_index: Vec<(RowId, Vec<rizzdb_index::ordered::OldEntry>)> =
            if idx_def.is_ordered() && !is_created_in_txn {
                let ix = OrderedIx::new(&idx_def, &table_def);
                let ix_cols: Vec<ColumnId> = ix.columns().to_vec();
                let authority = self.catalog_view().table(table).clone();
                let mut entries = Vec::new();
                for ((_, rid), op) in self
                    .state
                    .overlay
                    .unspilled_writes()
                    .range((table, RowId::new(0))..)
                    .take_while(|((wt, _), _)| *wt == table)
                {
                    if matches!(op, WriteOp::Insert(_))
                        || self.state.indexes.has_old_for(table, *rid, ix.id)
                    {
                        continue;
                    }
                    if let Some(base_row) = authority.reader.get(self.snapshot.read_ts, *rid)? {
                        let conformed = table_def.conform(&base_row);
                        let resolved = crate::blobs::resolve_row_slots(
                            &conformed,
                            &ix_cols,
                            self.engine.blob_reader.as_ref(),
                        )?;
                        let old = rizzdb_index::ordered::old_entries(
                            std::slice::from_ref(&ix),
                            &table_def,
                            &resolved,
                            *rid,
                        );
                        if !old.is_empty() {
                            entries.push((*rid, old));
                        }
                    }
                }
                entries
            } else {
                Vec::new()
            };

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");

        let mut attached_ephemeral = None;
        if is_created_in_txn && idx_def.is_ordered() {
            let ephemeral = s.overlay.table(table);
            ephemeral.sink.index_added(&idx_def, &table_def, read_ts)?;
            ephemeral.sink.index_backfilled(idx_def.id);
            ephemeral.sink.set_index_complete(idx_def.id);
            attached_ephemeral = Some((table, idx_def.id));
        }

        let next_ver = s.version.next();
        s.version = next_ver;
        s.next_index_id = idx_def.id.get() + 1;
        s.overlay.catalog.add_index(IndexEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: idx_def.clone(),
        });
        s.ops.push(CatalogChange::CreateIndex(idx_def.clone()));
        if is_created_in_txn && idx_def.is_ordered() {
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::IndexReady(idx_def.id),
            });
            s.ops.push(CatalogChange::IndexReady { index: idx_def.id });
        }
        let mut added_unique_table = None;
        let mut added_unique_index = None;
        if !is_created_in_txn && idx_def.is_ordered() {
            let ix = OrderedIx::new(&idx_def, &table_def);
            if idx_def.is_unique() || ix.has_variable_key_column() {
                if s.unique_index_tables.insert(table) {
                    added_unique_table = Some(table);
                }
                if idx_def.is_unique() && !committed_unique_tuples.is_empty() {
                    added_unique_index = Some(idx_def.id);
                    for (prefix, owner) in committed_unique_tuples {
                        let entry_bytes = prefix.as_bytes().len().saturating_add(64);
                        if s.staged_unique_existing
                            .insert((idx_def.id, prefix), owner)
                            .is_none()
                        {
                            s.staged_unique_bytes =
                                s.staged_unique_bytes.saturating_add(entry_bytes);
                        }
                    }
                    s.staged_unique_guard.absorb(scan_guard);
                    let _ = s
                        .staged_unique_guard
                        .try_resize(s.staged_unique_bytes as u64);
                } else {
                    drop(scan_guard);
                }
            }
        }
        if let Some(m) = mark.as_mut() {
            m.added_unique_table = added_unique_table;
            m.added_unique_index = added_unique_index;
            m.attached_ephemeral_index = attached_ephemeral;
            self.state.undo.push(UndoEntry::Ddl(mark.expect("some")));
        }

        // Refresh `self.state.indexes` for any uncommitted rows already in `self.state.writes` on `table` so
        // uniqueness checks for subsequent writes in this transaction see them.
        if !own_rows_for_index.is_empty() && idx_def.is_unique() {
            let ixs = self.ordered_of(table)?;
            for (rid, row) in own_rows_for_index {
                let mut w = rizzdb_index::ordered::IndexWrite::default();
                for ix in ixs.iter().filter(|ix| ix.unique) {
                    let (prefix, null) = ix.prefix(&table_def, &row);
                    if !null {
                        w.tuples.push((ix.id, prefix));
                        if let Some(flag) = self.state.indexes.probe_flag(table, rid, ix.id) {
                            w.probes.push((ix.id, flag));
                        } else if is_created_in_txn {
                            w.probes.push((ix.id, true));
                        }
                    }
                }
                self.state.indexes.record_with_undo(
                    table,
                    rid,
                    w,
                    !self.state.savepoints.is_empty(),
                );
            }
        }
        // Record committed pre-images for all buffered updates/patches/deletes on `table` so
        // `TxnIndexes::deltas` emits tombstones and `tuples.freed` for the newly created index.
        for (rid, old) in committed_old_for_index {
            self.state
                .indexes
                .merge_old_entries_with_undo(table, rid, old, record_undo);
        }
        Ok(Some(idx_def.id))
    }

    /// Stages `DROP INDEX` inside this transaction (`ADR-0060`).
    pub fn drop_index(&mut self, index: IndexId) -> Result<()> {
        self.drop_index_with_failure(index, None)
    }

    /// Stages `DROP INDEX` with an optional online unique-build failure reason recorded atomically
    /// when the build auto-drops (`ADR-0030` decision 5).
    pub(crate) fn drop_index_with_failure(
        &mut self,
        index: IndexId,
        auto_failure: Option<Error>,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let def = store.catalog.index_def(ver, index)?;
            if store.catalog.index_dropped(ver, index) {
                return Err(Error::UnknownIndex { index });
            }
            if let Ok(table_def) = store.catalog.table_def(ver, def.table)
                && table_def.primary_key_index == Some(index)
            {
                return Err(Error::InvalidSchema {
                    message: format!(
                        "cannot drop primary key index {:?} of table {:?}",
                        def.name, table_def.name
                    ),
                });
            }
            if def.is_unique()
                && let Some((table, constraint)) =
                    crate::ddl::unique_index_has_fk_dependent(&store.catalog, ver, def)
            {
                return Err(Error::ForeignKeyViolation { table, constraint });
            }
        }
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay.catalog.add_lifecycle(LifecycleEntry {
            commit_ts: read_ts,
            version: next_ver,
            change: Lifecycle::DropIndex(index),
        });
        s.ops.push(CatalogChange::DropIndex { index });
        if let Some(err) = auto_failure {
            s.drop_index_failure = Some((index, err));
        }
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Stages `DROP TABLE` (along with all its live indexes) inside this transaction (`ADR-0060`).
    /// Any uncommitted writes buffered for `table` in this transaction are discarded with undo
    /// entries so `ROLLBACK TO SAVEPOINT` restores them completely.
    /// Direct live views depending on `table` (or specifically on `(table, column)` when `column`
    /// is `Some`), via persisted [`rizzdb_core::ViewDep`] edges (`ADR-0099`).
    pub fn dependent_views_for_table(
        &self,
        table: TableId,
        column: Option<ColumnId>,
    ) -> Vec<String> {
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps.iter().any(|d| match d {
                    rizzdb_core::ViewDep::Table {
                        table_id,
                        column_id,
                    } if *table_id == table => match column {
                        None => true,
                        Some(cid) => *column_id == Some(cid),
                    },
                    _ => false,
                })
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Direct live views depending on `view_name` via [`rizzdb_core::ViewDep::View`].
    pub fn dependent_views_for_view(&self, view_name: &str) -> Vec<String> {
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps.iter().any(|d| {
                    matches!(
                        d,
                        rizzdb_core::ViewDep::View { name }
                            if name.eq_ignore_ascii_case(view_name)
                    )
                })
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Direct live views depending on `seq_name` via [`rizzdb_core::ViewDep::Sequence`].
    pub fn dependent_views_for_sequence(&self, seq_name: &str) -> Vec<String> {
        let canonical = {
            let (sch, bare) = rizzdb_core::parse_qualified_ident(seq_name);
            match sch {
                Some(s) => rizzdb_core::make_schema_key(&s, &bare),
                None => bare,
            }
        };
        let (seq_sch, seq_bare) = rizzdb_core::split_schema_name(&canonical);
        self.live_views()
            .into_iter()
            .filter(|v| {
                v.deps.iter().any(|d| {
                    if let rizzdb_core::ViewDep::Sequence { name } = d {
                        let (dsch, dbare) = rizzdb_core::parse_qualified_ident(name);
                        let dep_canon = match dsch {
                            Some(s) => rizzdb_core::make_schema_key(&s, &dbare),
                            None => dbare,
                        };
                        dep_canon.eq_ignore_ascii_case(&canonical)
                            || (seq_sch.eq_ignore_ascii_case("public")
                                && dep_canon.eq_ignore_ascii_case(seq_bare))
                    } else {
                        false
                    }
                })
            })
            .map(|v| v.name.clone())
            .collect()
    }

    /// Computes the transitive closure of live views depending on `seeds` (including `seeds`
    /// themselves, ordered so dependents follow their targets).
    pub fn transitive_dependent_views(&self, seeds: Vec<String>) -> Vec<String> {
        let all_views = self.live_views();
        let mut out: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for s in seeds {
            let key = s.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(s);
            }
        }
        let mut idx = 0usize;
        while idx < out.len() {
            let cur = out[idx].clone();
            idx += 1;
            for v in &all_views {
                let vkey = v.name.to_ascii_lowercase();
                if seen.contains(&vkey) {
                    continue;
                }
                if v.deps.iter().any(|d| {
                    matches!(
                        d,
                        rizzdb_core::ViewDep::View { name }
                            if name.eq_ignore_ascii_case(&cur)
                    )
                }) {
                    seen.insert(vkey);
                    out.push(v.name.clone());
                }
            }
        }
        out
    }

    /// Stages `DROP TABLE` (`RESTRICT`) inside this transaction (`ADR-0060`).
    pub fn drop_table(&mut self, table: TableId) -> Result<()> {
        self.drop_table_with_options(table, false)
    }

    /// Stages `DROP TABLE [CASCADE | RESTRICT]` inside this transaction (`ADR-0060`, `ADR-0099`).
    ///
    /// With `cascade == false`, refuses if any live view or external foreign-key constraint
    /// depends on `table`. With `cascade == true`, atomically drops all transitive dependent views
    /// and removes incoming foreign-key constraints from child tables before dropping `table`.
    pub fn drop_table_with_options(&mut self, table: TableId, cascade: bool) -> Result<()> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.drop_table_inner(table, cascade) {
            Ok(()) => {
                self.release_savepoint(sp);
                Ok(())
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    fn drop_table_inner(&mut self, table: TableId, cascade: bool) -> Result<()> {
        self.writable()?;
        self.enter()?;
        // Read-only dependency check before any mutation.
        let (table_name, dep_views, fk_children, live_indexes, owned_sequences, seq_default_refs) = {
            let (table_name, fk_children, live_indexes) = {
                let store = self.catalog_view();
                let ver = self.effective_catalog_version();
                let def = store.catalog.table_def(ver, table)?;
                let table_name = def.name.clone();
                let mut fk_children: Vec<(TableId, String, String)> = Vec::new();
                for other in store.catalog.live_tables(ver) {
                    if other.id == table {
                        continue;
                    }
                    if let Some(fk) = other
                        .constraints
                        .foreign_keys
                        .iter()
                        .find(|fk| fk.parent_table == table)
                    {
                        let cname = fk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_fkey", other.name));
                        fk_children.push((other.id, other.name.clone(), cname));
                    }
                }
                let live_indexes = store.catalog.live_indexes_of(ver, table);
                (table_name, fk_children, live_indexes)
            };
            let owned_sequences: Vec<String> = self
                .live_sequences()
                .into_iter()
                .filter(|seq| seq.is_owned_by_table(table, &table_name))
                .map(|seq| seq.name.clone())
                .collect();
            let mut seed_views = self.dependent_views_for_table(table, None);
            for sq in &owned_sequences {
                seed_views.extend(self.dependent_views_for_sequence(sq));
            }
            let dep_views = self.transitive_dependent_views(seed_views);
            let mut seq_default_refs: Vec<(TableId, ColumnId, String, String)> = Vec::new();
            if !owned_sequences.is_empty() {
                for other in self.live_tables() {
                    if other.id == table {
                        continue;
                    }
                    for (cid, col) in other.live_columns() {
                        if let Some(expr) = other.constraints.default_exprs.get(&cid)
                            && owned_sequences
                                .iter()
                                .any(|sq| default_expr_references_sequence(expr, sq))
                        {
                            seq_default_refs.push((
                                other.id,
                                cid,
                                other.name.clone(),
                                col.name.clone(),
                            ));
                        }
                    }
                }
            }
            (
                table_name,
                dep_views,
                fk_children,
                live_indexes,
                owned_sequences,
                seq_default_refs,
            )
        };
        if !cascade {
            if let Some(vname) = dep_views.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop table \"{table_name}\" because view \"{vname}\" depends on it; use DROP TABLE ... CASCADE"
                    ),
                });
            }
            if let Some((_, child_name, constraint)) = fk_children.first() {
                return Err(Error::ForeignKeyViolation {
                    table: child_name.clone(),
                    constraint: constraint.clone(),
                });
            }
            if let Some((_, _, other_tbl, other_col)) = seq_default_refs.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop table \"{table_name}\" because default value for column \"{other_col}\" of table \"{other_tbl}\" depends on its owned sequence; use DROP TABLE ... CASCADE"
                    ),
                });
            }
        }

        // Cascade dependent views, incoming FK constraints, and owned-sequence defaults
        // atomically.
        if cascade {
            for vname in dep_views.into_iter().rev() {
                let _ = self.drop_view(&vname, true)?;
            }
            for (child_id, _, _) in fk_children {
                let _ = self.stage_alter_table(
                    child_id,
                    SchemaChange::DropForeignKeysReferencing {
                        parent_table: table,
                    },
                )?;
            }
            for (other_tid, other_cid, _, _) in seq_default_refs {
                let _ = self.stage_alter_table(
                    other_tid,
                    SchemaChange::DropColumnDefault { column: other_cid },
                )?;
            }
        }

        // Discard any uncommitted writes / own_keys / indexes for the dropped table via
        // undo-logged removals so `ROLLBACK TO SAVEPOINT` restores them cleanly.
        let table_rows: Vec<(RowId, Option<Key>)> = {
            let def = self.def_of(table)?.clone();
            self.state
                .overlay
                .unspilled_writes()
                .range((table, RowId::new(0))..)
                .take_while(|((wt, _), _)| *wt == table)
                .map(|((_, rid), op)| {
                    let key = match op {
                        WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => {
                            def.key_of(r)
                        }
                        WriteOp::Delete(..) | WriteOp::Cancelled => None,
                    };
                    (*rid, key)
                })
                .collect()
        };
        for (rid, key) in table_rows {
            self.remove_write_and_own_key(table, rid, key.as_ref())?;
            self.state
                .indexes
                .forget_with_undo(table, rid, !self.state.savepoints.is_empty());
        }

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        for idx_id in live_indexes {
            s.overlay.catalog.add_lifecycle(LifecycleEntry {
                commit_ts: read_ts,
                version: next_ver,
                change: Lifecycle::DropIndex(idx_id),
            });
            s.ops.push(CatalogChange::DropIndex { index: idx_id });
        }
        for seq_name in owned_sequences {
            let key_lower = seq_name.to_ascii_lowercase();
            s.overlay
                .catalog
                .add_sequence(crate::catalog::SequenceEntry {
                    commit_ts: read_ts,
                    version: next_ver,
                    key: Arc::from(key_lower.as_str()),
                    def: None,
                    value_only: false,
                });
            if let Ok(mut guard) = s.staged_seq_overrides.lock()
                && let Some(prev) = guard.remove(&key_lower)
                && let Some(m) = mark.as_mut()
            {
                m.removed_seq_overrides.push((key_lower, prev));
            }
            s.ops.push(CatalogChange::DropSequence { name: seq_name });
        }
        s.overlay.catalog.add_lifecycle(LifecycleEntry {
            commit_ts: read_ts,
            version: next_ver,
            change: Lifecycle::DropTable(table),
        });
        s.ops.push(CatalogChange::DropTable { table });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Stages `CREATE [OR REPLACE] VIEW` inside this transaction (`ADR-0060`).
    pub fn create_view(&mut self, def: rizzdb_core::ViewDef, or_replace: bool) -> Result<()> {
        self.writable()?;
        self.enter()?;
        if def.name.is_empty() || def.sql.trim().is_empty() {
            return Err(Error::InvalidQuery {
                message: "view name and SQL definition must be non-empty".to_owned(),
            });
        }
        let (schema, _) = rizzdb_core::split_schema_name(&def.name);
        if !self.schema_exists(schema) {
            return Err(Error::InvalidQuery {
                message: format!("schema \"{schema}\" does not exist"),
            });
        }
        if self.table_unguarded(&def.name).is_ok() || self.sequence_def(&def.name).is_some() {
            return Err(Error::TableExists {
                name: def.name.clone(),
            });
        }
        if !or_replace && self.view(&def.name).is_some() {
            return Err(Error::TableExists {
                name: def.name.clone(),
            });
        }
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay.catalog.add_view(crate::catalog::ViewEntry {
            commit_ts: read_ts,
            version: next_ver,
            key: Arc::from(def.name.to_ascii_lowercase()),
            def: Some(Arc::new(def.clone())),
        });
        s.ops.push(CatalogChange::CreateView(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Stages `DROP VIEW [IF EXISTS]` inside this transaction (`ADR-0060`).
    /// Returns `true` if a view was dropped, `false` if `if_exists` was set and no view existed.
    pub fn drop_view(&mut self, name: &str, if_exists: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        if self.view(name).is_none() {
            if self.table_unguarded(name).is_ok() {
                return Err(Error::InvalidQuery {
                    message: format!("\"{name}\" is not a view"),
                });
            }
            if if_exists {
                return Ok(false);
            }
            return Err(Error::UnknownTableName {
                name: name.to_owned(),
            });
        }
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay.catalog.add_view(crate::catalog::ViewEntry {
            commit_ts: read_ts,
            version: next_ver,
            key: Arc::from(name.to_ascii_lowercase()),
            def: None,
        });
        s.ops.push(CatalogChange::DropView {
            name: name.to_owned(),
        });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(true)
    }

    /// Stages `CREATE SCHEMA [IF NOT EXISTS]` inside this transaction.
    pub fn create_schema(&mut self, name: &str, if_not_exists: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let lower = name.to_ascii_lowercase();
        if lower.is_empty() {
            return Err(Error::InvalidQuery {
                message: "schema name must be non-empty".to_owned(),
            });
        }
        if lower.starts_with("pg_") || lower == "information_schema" {
            return Err(Error::InvalidQuery {
                message: format!("unacceptable schema name \"{name}\": reserved prefix"),
            });
        }
        if self.schema_exists(&lower) {
            if if_not_exists {
                return Ok(false);
            }
            return Err(Error::InvalidQuery {
                message: format!("schema \"{name}\" already exists"),
            });
        }
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay.catalog.add_schema(crate::catalog::SchemaEntry {
            commit_ts: read_ts,
            version: next_ver,
            key: Arc::from(lower.as_str()),
            live: true,
        });
        s.ops.push(CatalogChange::CreateSchema { name: lower });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(true)
    }

    /// Stages `DROP SCHEMA [IF EXISTS] <name> [CASCADE | RESTRICT]` inside this transaction
    /// (`ADR-0099`).
    pub fn drop_schema(&mut self, name: &str, if_exists: bool, cascade: bool) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "public" | "pg_catalog" | "information_schema"
        ) || lower.starts_with("pg_")
        {
            return Err(Error::InvalidQuery {
                message: format!("cannot drop system schema \"{name}\""),
            });
        }
        if !self.schema_exists(&lower) {
            if if_exists {
                return Ok(false);
            }
            return Err(Error::InvalidQuery {
                message: format!("schema \"{name}\" does not exist"),
            });
        }
        let tables_in_schema: Vec<TableId> = self
            .live_tables()
            .into_iter()
            .filter(|t| {
                rizzdb_core::split_schema_name(&t.name)
                    .0
                    .eq_ignore_ascii_case(&lower)
            })
            .map(|t| t.id)
            .collect();
        let views_in_schema: Vec<String> = self
            .live_views()
            .into_iter()
            .filter(|v| {
                rizzdb_core::split_schema_name(&v.name)
                    .0
                    .eq_ignore_ascii_case(&lower)
            })
            .map(|v| v.name.clone())
            .collect();
        let seqs_in_schema: Vec<String> = self
            .live_sequences()
            .into_iter()
            .filter(|sq| {
                rizzdb_core::split_schema_name(&sq.name)
                    .0
                    .eq_ignore_ascii_case(&lower)
            })
            .map(|sq| sq.name.clone())
            .collect();
        if !cascade
            && (!tables_in_schema.is_empty()
                || !views_in_schema.is_empty()
                || !seqs_in_schema.is_empty())
        {
            return Err(Error::DependentObjectsStillExist {
                message: format!(
                    "cannot drop schema \"{name}\" because other objects depend on it; use DROP SCHEMA ... CASCADE"
                ),
            });
        }
        let sp = self.savepoint();
        let res = (|| -> Result<bool> {
            // Collect all views in this schema plus cross-schema views depending on any
            // view, table, or sequence in this schema.
            let mut seed_views = views_in_schema;
            for &tid in &tables_in_schema {
                seed_views.extend(self.dependent_views_for_table(tid, None));
            }
            for sq in &seqs_in_schema {
                seed_views.extend(self.dependent_views_for_sequence(sq));
            }
            let all_dep_views = self.transitive_dependent_views(seed_views);
            for v in all_dep_views.into_iter().rev() {
                let _ = self.drop_view(&v, true)?;
            }
            // Drop every table in the schema with CASCADE so incoming FKs from other schemas are
            // removed atomically.
            for tid in tables_in_schema {
                self.drop_table_with_options(tid, true)?;
            }
            for sq in seqs_in_schema {
                let _ = self.drop_sequence_with_options(&sq, true, true)?;
            }
            let record_undo = !self.state.savepoints.is_empty();
            let read_ts = self.snapshot.read_ts;
            self.check_staged_ddl_op_limit()?;
            let _ = self.ensure_staged_ddl()?;
            let mark = record_undo.then(|| self.capture_ddl_mark());
            let s = self
                .state
                .staged_ddl
                .as_deref_mut()
                .expect("staged initialized");
            let next_ver = s.version.next();
            s.version = next_ver;
            s.overlay.catalog.add_schema(crate::catalog::SchemaEntry {
                commit_ts: read_ts,
                version: next_ver,
                key: Arc::from(lower.as_str()),
                live: false,
            });
            s.ops.push(CatalogChange::DropSchema { name: lower });
            if let Some(m) = mark {
                self.state.undo.push(UndoEntry::Ddl(m));
            }
            Ok(true)
        })();
        match res {
            Ok(dropped) => {
                self.release_savepoint(sp);
                Ok(dropped)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    /// Stages `CREATE SEQUENCE [IF NOT EXISTS]` inside this transaction.
    pub fn create_sequence(
        &mut self,
        def: rizzdb_core::SequenceDef,
        if_not_exists: bool,
    ) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        def.validate()?;
        let (schema, _) = rizzdb_core::split_schema_name(&def.name);
        if !self.schema_exists(schema) {
            return Err(Error::InvalidQuery {
                message: format!("schema \"{schema}\" does not exist"),
            });
        }
        if self.sequence_def(&def.name).is_some()
            || self.table_unguarded(&def.name).is_ok()
            || self.view(&def.name).is_some()
        {
            if if_not_exists {
                return Ok(false);
            }
            return Err(Error::TableExists {
                name: def.name.clone(),
            });
        }
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay
            .catalog
            .add_sequence(crate::catalog::SequenceEntry {
                commit_ts: read_ts,
                version: next_ver,
                key: Arc::from(def.name.to_ascii_lowercase()),
                def: Some(Arc::new(def.clone())),
                value_only: false,
            });
        s.ops.push(CatalogChange::CreateSequence(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(true)
    }

    /// Stages `ALTER SEQUENCE` inside this transaction.
    pub fn alter_sequence(&mut self, def: rizzdb_core::SequenceDef) -> Result<()> {
        self.writable()?;
        self.enter()?;
        def.validate()?;
        if self.sequence_def(&def.name).is_none() {
            return Err(Error::UnknownTableName {
                name: def.name.clone(),
            });
        }
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        let key_lower = def.name.to_ascii_lowercase();
        if let Ok(mut guard) = s.staged_seq_overrides.lock()
            && let Some(prev) = guard.remove(&key_lower)
            && let Some(m) = mark.as_mut()
        {
            m.removed_seq_overrides.push((key_lower.clone(), prev));
        }
        s.overlay
            .catalog
            .add_sequence(crate::catalog::SequenceEntry {
                commit_ts: read_ts,
                version: next_ver,
                key: Arc::from(key_lower),
                def: Some(Arc::new(def.clone())),
                value_only: false,
            });
        s.ops.push(CatalogChange::AlterSequence(def));
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Stages `DROP SEQUENCE [IF EXISTS]` (`RESTRICT`) inside this transaction.
    pub fn drop_sequence(&mut self, name: &str, if_exists: bool) -> Result<bool> {
        self.drop_sequence_with_options(name, if_exists, false)
    }

    /// Stages `DROP SEQUENCE [IF EXISTS] ... [CASCADE | RESTRICT]` inside this transaction
    /// (`ADR-0099`).
    ///
    /// Internal sequences backing a live `GENERATED ... AS IDENTITY` column cannot be dropped
    /// directly even with `CASCADE`. For `SERIAL`/standalone sequences, `RESTRICT` fails with
    /// `2BP01` if any live table column owns the sequence or references it in its `DEFAULT`
    /// expression, or if any live view depends on it; `CASCADE` clears referencing column defaults
    /// and drops transitive dependent views atomically.
    pub fn drop_sequence_with_options(
        &mut self,
        name: &str,
        if_exists: bool,
        cascade: bool,
    ) -> Result<bool> {
        self.writable()?;
        self.enter()?;
        let Some(seq_def) = self.sequence_def(name) else {
            if self.table_unguarded(name).is_ok() || self.view(name).is_some() {
                return Err(Error::InvalidQuery {
                    message: format!("\"{name}\" is not a sequence"),
                });
            }
            if if_exists {
                return Ok(false);
            }
            return Err(Error::UnknownTableName {
                name: name.to_owned(),
            });
        };
        let canonical = seq_def.name.clone();
        // Read-only check: identity ownership, SERIAL ownership, column DEFAULT refs, and views.
        let live_tables = self.live_tables();
        let mut owned_live_col: Option<(String, String)> = None;
        let mut default_refs: Vec<(TableId, ColumnId, String, String)> = Vec::new();
        for t in &live_tables {
            for (cid, col) in t.live_columns() {
                if seq_def.is_owned_by(t.id, cid, &t.name, &col.name) {
                    if seq_def.identity.is_some() {
                        return Err(Error::DependentObjectsStillExist {
                            message: format!(
                                "cannot drop sequence \"{canonical}\" because column \"{}\" of table \"{}\" requires it",
                                col.name, t.name
                            ),
                        });
                    }
                    owned_live_col = Some((t.name.clone(), col.name.clone()));
                }
                if let Some(expr) = t.constraints.default_exprs.get(&cid)
                    && default_expr_references_sequence(expr, &canonical)
                {
                    default_refs.push((t.id, cid, t.name.clone(), col.name.clone()));
                }
            }
        }
        let dep_views =
            self.transitive_dependent_views(self.dependent_views_for_sequence(&canonical));
        if !cascade {
            if let Some((tname, cname)) = &owned_live_col {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop sequence \"{canonical}\" because column \"{cname}\" of table \"{tname}\" depends on it; use DROP SEQUENCE ... CASCADE"
                    ),
                });
            }
            if let Some((_, _, tname, cname)) = default_refs.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop sequence \"{canonical}\" because default value for column \"{cname}\" of table \"{tname}\" depends on it; use DROP SEQUENCE ... CASCADE"
                    ),
                });
            }
            if let Some(vname) = dep_views.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop sequence \"{canonical}\" because view \"{vname}\" depends on it; use DROP SEQUENCE ... CASCADE"
                    ),
                });
            }
        }
        let sp = self.savepoint();
        let res = (|| -> Result<bool> {
            if cascade {
                for vname in dep_views.into_iter().rev() {
                    let _ = self.drop_view(&vname, true)?;
                }
                for (tid, cid, _, _) in default_refs {
                    let _ = self
                        .stage_alter_table(tid, SchemaChange::DropColumnDefault { column: cid })?;
                }
            }
            self.drop_sequence_raw(&canonical)?;
            Ok(true)
        })();
        match res {
            Ok(dropped) => {
                self.release_savepoint(sp);
                Ok(dropped)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    /// Unconditionally stages dropping an existing sequence (used by `drop_sequence_with_options`
    /// after dependency handling and by `drop_column` when dropping an owning column).
    fn drop_sequence_raw(&mut self, name: &str) -> Result<()> {
        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        let key_lower = name.to_ascii_lowercase();
        if let Ok(mut guard) = s.staged_seq_overrides.lock()
            && let Some(prev) = guard.remove(&key_lower)
            && let Some(m) = mark.as_mut()
        {
            m.removed_seq_overrides.push((key_lower.clone(), prev));
        }
        s.overlay
            .catalog
            .add_sequence(crate::catalog::SequenceEntry {
                commit_ts: read_ts,
                version: next_ver,
                key: Arc::from(key_lower),
                def: None,
                value_only: false,
            });
        s.ops.push(CatalogChange::DropSequence {
            name: name.to_owned(),
        });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(())
    }

    /// Resets every sequence owned by `table_name` back to `(start_value, is_called = false)`
    /// for `TRUNCATE ... RESTART IDENTITY`.
    pub fn restart_owned_sequences(&mut self, table_name: &str) -> Result<()> {
        if let Ok(tid) = self.table(table_name) {
            return self.restart_owned_sequences_for_table(tid);
        }
        let owned: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| {
                seq.owned_by
                    .as_ref()
                    .is_some_and(|(tbl, _)| tbl.eq_ignore_ascii_case(table_name))
            })
            .map(|seq| {
                let mut reset = (*seq).clone();
                reset.last_value = reset.start_value;
                reset.is_called = false;
                reset
            })
            .collect();
        for seq in owned {
            self.alter_sequence(seq)?;
        }
        Ok(())
    }

    /// Resets every sequence owned by `table` back to `(start_value, is_called = false)`
    /// for `TRUNCATE ... RESTART IDENTITY` (`ADR-0099`).
    pub fn restart_owned_sequences_for_table(&mut self, table: TableId) -> Result<()> {
        let table_name = self.table_def(table)?.name.clone();
        let owned: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by_table(table, &table_name))
            .map(|seq| {
                let mut reset = (*seq).clone();
                reset.last_value = reset.start_value;
                reset.is_called = false;
                reset
            })
            .collect();
        for seq in owned {
            self.alter_sequence(seq)?;
        }
        Ok(())
    }

    /// Stages metadata-level `TRUNCATE TABLE` (`RESTRICT`) inside this transaction (`ADR-0060`):
    /// atomically drops `table` and its live indexes, creates an empty replacement table with
    /// compacted live columns, and remaps dependent view/sequence IDs (`ADR-0099`). Returns the
    /// replacement [`TableId`].
    pub fn truncate_table(&mut self, table: TableId) -> Result<TableId> {
        let pairs = self.truncate_tables(&[table], false)?;
        Ok(pairs[0].1)
    }

    /// Stages metadata-level `TRUNCATE TABLE ... [CASCADE | RESTRICT]` inside this transaction
    /// (`ADR-0060`, `ADR-0099`).
    ///
    /// With `cascade == false`, refuses with `ForeignKeyViolation` if any live table outside
    /// `targets` holds an FK referencing any table in `targets`. With `cascade == true`, computes
    /// the full transitive FK closure and atomically truncates every table in the closure,
    /// remapping closure-internal FKs, persisted `ViewDef.deps`, and `SequenceDef.owned_by_id` to
    /// the replacement `(TableId, ColumnId)` pairs.
    ///
    /// Returns `(old_table_id, new_table_id)` pairs for every truncated table in the closure.
    pub fn truncate_tables(
        &mut self,
        targets: &[TableId],
        cascade: bool,
    ) -> Result<Vec<(TableId, TableId)>> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.truncate_tables_inner(targets, cascade) {
            Ok(pairs) => {
                self.release_savepoint(sp);
                Ok(pairs)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    fn truncate_tables_inner(
        &mut self,
        targets: &[TableId],
        cascade: bool,
    ) -> Result<Vec<(TableId, TableId)>> {
        self.writable()?;
        self.enter()?;
        // mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
        struct TruncatePlan {
            old_table: TableId,
            old_name: String,
            old_indexes: Vec<IndexDef>,
            new_def: TableDef,
            new_indexes: Vec<IndexDef>,
            slot_map: HashMap<ColumnId, ColumnId>,
        }

        let (plans, next_table_after, next_index_after) = {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let all_live = store.catalog.live_tables(ver);

            // Deduplicate targets and verify all exist.
            let mut closure: Vec<TableId> = Vec::new();
            let mut closure_set: std::collections::HashSet<TableId> =
                std::collections::HashSet::new();
            for &t in targets {
                let _ = store.catalog.table_def(ver, t)?;
                if closure_set.insert(t) {
                    closure.push(t);
                }
            }
            if cascade {
                // Transitive FK closure: add every live table holding an FK to any table in `closure`.
                let mut i = 0usize;
                while i < closure.len() {
                    let parent = closure[i];
                    i += 1;
                    for other in &all_live {
                        if !closure_set.contains(&other.id)
                            && other
                                .constraints
                                .foreign_keys
                                .iter()
                                .any(|fk| fk.parent_table == parent)
                        {
                            closure_set.insert(other.id);
                            closure.push(other.id);
                        }
                    }
                }
            } else {
                for other in &all_live {
                    if closure_set.contains(&other.id) {
                        continue;
                    }
                    if let Some(fk) = other
                        .constraints
                        .foreign_keys
                        .iter()
                        .find(|fk| closure_set.contains(&fk.parent_table))
                    {
                        return Err(Error::ForeignKeyViolation {
                            table: other.name.clone(),
                            constraint: fk
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("{}_fkey", other.name)),
                        });
                    }
                }
            }

            // Pre-allocate replacement TableIds and column slot maps for every table in closure
            // so FKs between truncated tables can remap both ends atomically.
            let mut next_tid = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .tables
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0)
                },
                |s| s.next_table_id,
            );
            let mut next_idx = self.state.staged_ddl.as_ref().map_or_else(
                || {
                    store
                        .catalog
                        .indexes
                        .iter()
                        .take_while(|e| e.version <= ver)
                        .map(|e| e.def.id.get().saturating_add(1))
                        .max()
                        .unwrap_or(0) as usize
                },
                |s| s.next_index_id as usize,
            );

            let mut old_defs: Vec<TableDef> = Vec::with_capacity(closure.len());
            let mut new_tids: HashMap<TableId, TableId> = HashMap::with_capacity(closure.len());
            let mut slot_maps: HashMap<TableId, HashMap<ColumnId, ColumnId>> =
                HashMap::with_capacity(closure.len());
            let mut new_cols_by_table: HashMap<TableId, Vec<ColumnDef>> =
                HashMap::with_capacity(closure.len());

            for &old_tid in &closure {
                let old_def = store.catalog.table_def(ver, old_tid)?.clone();
                let mut slot_map: HashMap<ColumnId, ColumnId> = HashMap::new();
                let mut new_columns: Vec<ColumnDef> = Vec::new();
                for (old_cid, col_def) in old_def.live_columns() {
                    let new_cid =
                        ColumnId::new(u16::try_from(new_columns.len()).map_err(|_| {
                            Error::InvalidSchema {
                                message: "too many columns".to_owned(),
                            }
                        })?);
                    slot_map.insert(old_cid, new_cid);
                    new_columns.push(col_def.clone());
                }
                let new_table_id = TableId::new(next_tid);
                next_tid = next_tid
                    .checked_add(1)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "too many tables".to_owned(),
                    })?;
                new_tids.insert(old_tid, new_table_id);
                slot_maps.insert(old_tid, slot_map);
                new_cols_by_table.insert(old_tid, new_columns);
                old_defs.push(old_def);
            }

            let mut plans: Vec<TruncatePlan> = Vec::with_capacity(old_defs.len());
            for old_def in old_defs {
                let old_tid = old_def.id;
                let new_table_id = new_tids[&old_tid];
                let slot_map = &slot_maps[&old_tid];
                let remap = |c: ColumnId| -> ColumnId {
                    *slot_map
                        .get(&c)
                        .expect("live table key/index references live column")
                };
                let old_idx_ids = store.catalog.live_indexes_of(ver, old_tid);
                let old_idx_defs: Vec<IndexDef> = old_idx_ids
                    .iter()
                    .map(|&id| {
                        store
                            .catalog
                            .index_def(ver, id)
                            .expect("live index exists")
                            .clone()
                    })
                    .collect();
                let new_pk: Vec<ColumnId> = old_def.primary_key.iter().map(|&c| remap(c)).collect();
                let mut new_default_exprs = std::collections::BTreeMap::new();
                for (&old_cid, expr_sql) in &old_def.constraints.default_exprs {
                    if let Some(&new_cid) = slot_map.get(&old_cid) {
                        new_default_exprs.insert(new_cid, expr_sql.clone());
                    }
                }
                for (&old_cid, default_val) in &old_def.evolution.defaults {
                    if *default_val != Value::Null
                        && let Some(&new_cid) = slot_map.get(&old_cid)
                    {
                        new_default_exprs
                            .entry(new_cid)
                            .or_insert_with(|| default_val.to_sql_literal());
                    }
                }
                let new_foreign_keys = old_def
                    .constraints
                    .foreign_keys
                    .iter()
                    .map(|fk| {
                        let columns = fk.columns.iter().map(|&c| remap(c)).collect();
                        let (parent_table, parent_columns) = if let Some(&new_parent) =
                            new_tids.get(&fk.parent_table)
                        {
                            let pmap = &slot_maps[&fk.parent_table];
                            (
                                new_parent,
                                fk.parent_columns
                                    .iter()
                                    .map(|&c| {
                                        *pmap.get(&c).expect("FK parent column is a live column")
                                    })
                                    .collect(),
                            )
                        } else {
                            (fk.parent_table, fk.parent_columns.clone())
                        };
                        rizzdb_core::ForeignKeyConstraint {
                            name: fk.name.clone(),
                            columns,
                            parent_table,
                            parent_columns,
                            on_delete: fk.on_delete,
                            on_update: fk.on_update,
                        }
                    })
                    .collect();
                let mut new_type_bounds = std::collections::BTreeMap::new();
                for (&old_cid, &bound) in &old_def.constraints.type_bounds {
                    if let Some(&new_cid) = slot_map.get(&old_cid) {
                        new_type_bounds.insert(new_cid, bound);
                    }
                }
                let new_constraints = TableConstraints {
                    default_exprs: new_default_exprs,
                    checks: old_def.constraints.checks.clone(),
                    foreign_keys: new_foreign_keys,
                    type_bounds: new_type_bounds,
                };
                let live_old_idxs: Vec<&IndexDef> = old_idx_defs
                    .iter()
                    .filter(|idx| store.catalog.index_failed(ver, idx.id).is_none())
                    .collect();
                let ordered_old_idxs: Vec<&IndexDef> =
                    if let Some(old_pk_id) = old_def.primary_key_index {
                        let mut v = Vec::with_capacity(live_old_idxs.len());
                        if let Some(&pk_ix) = live_old_idxs.iter().find(|ix| ix.id == old_pk_id) {
                            v.push(pk_ix);
                        }
                        v.extend(live_old_idxs.into_iter().filter(|ix| ix.id != old_pk_id));
                        v
                    } else {
                        live_old_idxs
                    };
                let base_idx = next_idx;
                let new_pk_index_id = if new_pk.is_empty() {
                    None
                } else {
                    Some(IndexId::new(u32::try_from(base_idx).map_err(|_| {
                        Error::InvalidSchema {
                            message: "too many indexes".to_owned(),
                        }
                    })?))
                };
                let new_columns = new_cols_by_table.remove(&old_tid).expect("columns built");
                let new_def = TableDef {
                    id: new_table_id,
                    name: old_def.name.clone(),
                    columns: new_columns,
                    primary_key: new_pk,
                    primary_key_index: new_pk_index_id,
                    storage: old_def.storage,
                    evolution: Default::default(),
                    constraints: new_constraints,
                };
                new_def.validate()?;

                let mut new_idx_defs: Vec<IndexDef> = Vec::with_capacity(ordered_old_idxs.len());
                for old_idx in ordered_old_idxs {
                    let offset = new_idx_defs.len();
                    let new_idx_id =
                        IndexId::new(u32::try_from(base_idx + offset).map_err(|_| {
                            Error::InvalidSchema {
                                message: "too many indexes".to_owned(),
                            }
                        })?);
                    let kind = match &old_idx.kind {
                        IndexKind::Bitmap { columns } => IndexKind::Bitmap {
                            columns: columns
                                .iter()
                                .map(|bc| rizzdb_core::BitmapColumn {
                                    column: remap(bc.column),
                                    bands: bc.bands.clone(),
                                })
                                .collect(),
                        },
                        IndexKind::Ordered {
                            columns,
                            desc,
                            unique,
                        } => IndexKind::Ordered {
                            columns: columns.iter().map(|&c| remap(c)).collect(),
                            desc: desc.clone(),
                            unique: *unique,
                        },
                        IndexKind::Fulltext { columns } => IndexKind::Fulltext {
                            columns: columns.iter().map(|&c| remap(c)).collect(),
                        },
                        IndexKind::JsonBitmap { column } => IndexKind::JsonBitmap {
                            column: remap(*column),
                        },
                    };
                    let new_idx = IndexDef {
                        id: new_idx_id,
                        name: old_idx.name.clone(),
                        table: new_table_id,
                        kind,
                    };
                    new_idx.validate(&new_def)?;
                    new_idx_defs.push(new_idx);
                }
                next_idx += new_idx_defs.len();
                plans.push(TruncatePlan {
                    old_table: old_tid,
                    old_name: old_def.name.clone(),
                    old_indexes: old_idx_defs,
                    new_def,
                    new_indexes: new_idx_defs,
                    slot_map: slot_map.clone(),
                });
            }
            (
                plans,
                next_tid,
                u32::try_from(next_idx).map_err(|_| Error::InvalidSchema {
                    message: "too many indexes".to_owned(),
                })?,
            )
        };

        // Discard any uncommitted writes / own_keys / indexes buffered for each truncated table.
        for plan in &plans {
            let old_tid = plan.old_table;
            let table_rows: Vec<(RowId, Option<Key>)> = {
                let def = self.def_of(old_tid)?.clone();
                self.state
                    .overlay
                    .unspilled_writes()
                    .range((old_tid, RowId::new(0))..)
                    .take_while(|((wt, _), _)| *wt == old_tid)
                    .map(|((_, rid), op)| {
                        let key = match op {
                            WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => {
                                def.key_of(r)
                            }
                            WriteOp::Delete(..) | WriteOp::Cancelled => None,
                        };
                        (*rid, key)
                    })
                    .collect()
            };
            for (rid, key) in table_rows {
                self.remove_write_and_own_key(old_tid, rid, key.as_ref())?;
                self.state.indexes.forget_with_undo(
                    old_tid,
                    rid,
                    !self.state.savepoints.is_empty(),
                );
            }
        }

        // Build ephemeral tables before staging catalog ops.
        let mut ephemerals: Vec<Arc<Table>> = Vec::with_capacity(plans.len());
        for plan in &plans {
            let ephemeral = Arc::new(Table::new(
                plan.new_def.id,
                Arc::new(crate::table::EphemeralTable::new(
                    &plan.new_def,
                    self.snapshot.read_ts,
                )),
                None,
            ));
            for idx_def in &plan.new_indexes {
                if idx_def.is_ordered() {
                    ephemeral
                        .sink
                        .index_added(idx_def, &plan.new_def, self.snapshot.read_ts)?;
                    ephemeral.sink.index_backfilled(idx_def.id);
                    ephemeral.sink.set_index_complete(idx_def.id);
                }
            }
            ephemerals.push(ephemeral);
        }

        let pairs: Vec<(TableId, TableId)> =
            plans.iter().map(|p| (p.old_table, p.new_def.id)).collect();
        let remap_lookup: HashMap<TableId, (TableId, HashMap<ColumnId, ColumnId>, String)> = plans
            .iter()
            .map(|p| {
                (
                    p.old_table,
                    (p.new_def.id, p.slot_map.clone(), p.old_name.clone()),
                )
            })
            .collect();

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mut mark = record_undo.then(|| self.capture_ddl_mark());
        {
            let s = self
                .state
                .staged_ddl
                .as_deref_mut()
                .expect("staged initialized");
            let next_ver = s.version.next();
            s.version = next_ver;
            s.next_table_id = next_table_after;
            s.next_index_id = next_index_after;

            // Drop all old indexes and old tables first.
            for plan in &plans {
                for old_idx in &plan.old_indexes {
                    s.overlay.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        change: Lifecycle::DropIndex(old_idx.id),
                    });
                    s.ops.push(CatalogChange::DropIndex { index: old_idx.id });
                }
                s.overlay.catalog.add_lifecycle(LifecycleEntry {
                    commit_ts: read_ts,
                    version: next_ver,
                    change: Lifecycle::DropTable(plan.old_table),
                });
                s.ops.push(CatalogChange::DropTable {
                    table: plan.old_table,
                });
            }

            // Create all replacement tables and indexes.
            for (plan, ephemeral) in plans.into_iter().zip(ephemerals) {
                let new_table_id = plan.new_def.id;
                s.created_tables.insert(new_table_id);
                if let Some(m) = mark.as_mut() {
                    m.added_created_tables.push(new_table_id);
                }
                s.overlay.add_table(
                    CatalogEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        def: std::sync::Arc::new(plan.new_def.clone()),
                    },
                    ephemeral,
                );
                let mut new_indexes_iter = plan.new_indexes.into_iter();
                if plan.new_def.primary_key_index.is_some() {
                    let pk_idx = new_indexes_iter
                        .next()
                        .expect("keyed table remaps its primary key index first");
                    let pk_idx_id = pk_idx.id;
                    s.overlay.catalog.add_index(IndexEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        def: pk_idx.clone(),
                    });
                    s.overlay.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        change: Lifecycle::IndexReady(pk_idx_id),
                    });
                    s.ops.push(CatalogChange::CreateTableWithIndexes {
                        table: plan.new_def,
                        indexes: vec![pk_idx],
                    });
                } else {
                    s.ops.push(CatalogChange::CreateTable(plan.new_def));
                }
                for new_idx in new_indexes_iter {
                    let new_idx_id = new_idx.id;
                    let is_ordered = new_idx.is_ordered();
                    s.overlay.catalog.add_index(IndexEntry {
                        commit_ts: read_ts,
                        version: next_ver,
                        def: new_idx.clone(),
                    });
                    s.ops.push(CatalogChange::CreateIndex(new_idx));
                    if is_ordered {
                        s.overlay.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: read_ts,
                            version: next_ver,
                            change: Lifecycle::IndexReady(new_idx_id),
                        });
                        s.ops.push(CatalogChange::IndexReady { index: new_idx_id });
                    }
                }
            }
        }
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }

        // Remap persisted ViewDef.deps referencing any truncated (old_tid, old_cid) to
        // (new_tid, new_cid) so view dependency tracking survives TRUNCATE (ADR-0099).
        let views_to_remap: Vec<rizzdb_core::ViewDef> = self
            .live_views()
            .into_iter()
            .filter_map(|v| {
                let mut changed = false;
                let mut updated = (*v).clone();
                for dep in &mut updated.deps {
                    if let rizzdb_core::ViewDep::Table {
                        table_id,
                        column_id,
                    } = dep
                        && let Some((new_tid, smap, _)) = remap_lookup.get(table_id)
                    {
                        *table_id = *new_tid;
                        if let Some(cid) = column_id
                            && let Some(&new_cid) = smap.get(cid)
                        {
                            *cid = new_cid;
                        }
                        changed = true;
                    }
                }
                changed.then_some(updated)
            })
            .collect();
        for updated_view in views_to_remap {
            self.create_view(updated_view, true)?;
        }

        // Remap persisted SequenceDef.owned_by_id referencing any truncated (old_tid, old_cid)
        // to (new_tid, new_cid) (ADR-0099).
        let seqs_to_remap: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter_map(|seq| {
                if let Some((old_tid, old_cid)) = seq.owned_by_id
                    && let Some((new_tid, smap, _)) = remap_lookup.get(&old_tid)
                {
                    let mut updated = (*seq).clone();
                    updated.owned_by_id = smap.get(&old_cid).map(|&new_cid| (*new_tid, new_cid));
                    return Some(updated);
                }
                None
            })
            .collect();
        for updated_seq in seqs_to_remap {
            self.alter_sequence(updated_seq)?;
        }

        Ok(pairs)
    }

    /// Stages `ALTER TABLE ... ADD COLUMN` inside this transaction (`ADR-0060`), conforming any
    /// buffered uncommitted writes on `table` to the new column list (with undo entries for
    /// savepoint rollback).
    pub fn add_column(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
    ) -> Result<ColumnId> {
        self.add_column_with_bound(table, column, default, None)
    }

    /// Stages `ALTER TABLE ADD COLUMN` with an optional persisted [`rizzdb_core::ColumnTypeBound`]
    /// inside this transaction (`ADR-0056` amendment, `ADR-0060`).
    pub fn add_column_with_bound(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
        type_bound: Option<rizzdb_core::ColumnTypeBound>,
    ) -> Result<ColumnId> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.add_column_inner(table, column, default, type_bound) {
            Ok(cid) => {
                self.release_savepoint(sp);
                Ok(cid)
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    fn add_column_inner(
        &mut self,
        table: TableId,
        column: ColumnDef,
        default: Value,
        type_bound: Option<rizzdb_core::ColumnTypeBound>,
    ) -> Result<ColumnId> {
        crate::blobs::check_value_size(&default)?;
        if !column.nullable && default == Value::Null {
            let mut has_rows = false;
            self.scan_chunks(table, |rows| {
                if !rows.is_empty() {
                    has_rows = true;
                    return Ok(false);
                }
                Ok(true)
            })?;
            if has_rows {
                let col_idx = self
                    .catalog_view()
                    .catalog
                    .table_def(self.effective_catalog_version(), table)?
                    .columns
                    .len();
                return Err(Error::NullViolation {
                    column: ColumnId::new(u16::try_from(col_idx).unwrap_or(u16::MAX)),
                });
            }
        }
        let change = match type_bound {
            Some(type_bound) => SchemaChange::AddColumnBounded {
                column,
                default,
                type_bound,
            },
            None => SchemaChange::AddColumn { column, default },
        };
        let def = self.stage_alter_table(table, change)?;
        let new_cid = ColumnId::new(u16::try_from(def.columns.len() - 1).expect("col fits u16"));
        let normalized_default = def.default_of(new_cid).clone();
        let default_is_blob = crate::blobs::blob_payload(
            &normalized_default,
            self.engine.config.inline_value_threshold,
        )
        .is_some();
        let ordered_ixs = if default_is_blob {
            self.ordered_of(table)?
        } else {
            Vec::new()
        };
        let raw_rows: Vec<(RowId, WriteOp)> = self
            .state
            .overlay
            .unspilled_writes()
            .range((table, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == table)
            .filter_map(|((_, rid), op)| match op {
                WriteOp::Insert(_) | WriteOp::Update(..) | WriteOp::Patch(..) => {
                    Some((*rid, op.clone()))
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => None,
            })
            .collect();
        let mut patch_to_update: Vec<(RowId, Vec<IndexId>, rizzdb_index::ordered::IndexWrite)> =
            Vec::new();
        let mut rows: Vec<(RowId, WriteOp)> = Vec::with_capacity(raw_rows.len());
        for (rid, op) in raw_rows {
            let next_op = match op {
                WriteOp::Insert(row) => {
                    let mut vals = row.values().to_vec();
                    vals.push(normalized_default.clone());
                    let next_row = Row::with_blobs(vals, row.blobs().to_vec());
                    let (next_row, _) = self.externalize_row(&def, next_row)?;
                    WriteOp::Insert(next_row)
                }
                WriteOp::Update(row, prev_len) => {
                    let mut vals = row.values().to_vec();
                    vals.push(normalized_default.clone());
                    let next_row = Row::with_blobs(vals, row.blobs().to_vec());
                    let (next_row, _) = self.externalize_row(&def, next_row)?;
                    WriteOp::Update(next_row, prev_len)
                }
                WriteOp::Patch(row, changed, prev_len, base_ts) => {
                    let mut vals = row.values().to_vec();
                    vals.push(normalized_default.clone());
                    let next_row = Row::with_blobs(vals, row.blobs().to_vec());
                    let (next_row, ext_slots) = self.externalize_row(&def, next_row)?;
                    if !ext_slots.is_empty() {
                        let missing_old_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| !self.state.indexes.has_old_for(table, rid, ix.id))
                            .cloned()
                            .collect();
                        let missing_unique_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| {
                                ix.unique && !self.state.indexes.has_tuple_for(table, rid, ix.id)
                            })
                            .cloned()
                            .collect();
                        if !missing_old_ixs.is_empty() || !missing_unique_ixs.is_empty() {
                            let ix_cols: Vec<ColumnId> = missing_old_ixs
                                .iter()
                                .chain(&missing_unique_ixs)
                                .flat_map(|ix| ix.columns().iter().copied())
                                .collect();
                            let resolved = crate::blobs::resolve_row_slots(
                                &next_row,
                                &ix_cols,
                                self.engine.blob_reader.as_ref(),
                            )?;
                            let old = if missing_old_ixs.is_empty() {
                                None
                            } else {
                                Some(rizzdb_index::ordered::old_entries(
                                    &missing_old_ixs,
                                    &def,
                                    &resolved,
                                    rid,
                                ))
                            };
                            let mut tuples = Vec::new();
                            for ix in &missing_unique_ixs {
                                let (prefix, null) = ix.prefix(&def, &resolved);
                                if !null {
                                    tuples.push((ix.id, prefix));
                                }
                            }
                            let touched_ids: Vec<IndexId> =
                                missing_unique_ixs.iter().map(|ix| ix.id).collect();
                            patch_to_update.push((
                                rid,
                                touched_ids,
                                rizzdb_index::ordered::IndexWrite {
                                    old,
                                    tuples,
                                    probes: Vec::new(),
                                },
                            ));
                        }
                        WriteOp::Update(next_row, prev_len)
                    } else {
                        WriteOp::Patch(next_row, changed, prev_len, base_ts)
                    }
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => continue,
            };
            rows.push((rid, next_op));
        }
        let record_undo = !self.state.savepoints.is_empty();
        for (rid, missing_ids, w) in patch_to_update {
            self.state
                .indexes
                .record_subset_with_undo(table, rid, &missing_ids, w, record_undo);
        }
        for (rid, next_op) in rows {
            self.insert_write(table, rid, next_op)?;
        }
        Ok(new_cid)
    }

    /// Stages `ALTER TABLE ... RENAME COLUMN` inside this transaction (`ADR-0060`, `ADR-0099`).
    ///
    /// Rejects renaming a column referenced by a persisted view (`2BP01`) and updates any sequence
    /// owned by `(table, column)` so display ownership (`owned_by`) stays synchronized while
    /// preserving `owned_by_id`.
    pub fn rename_column(&mut self, table: TableId, column: ColumnId, name: &str) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let (table_name, old_col_name) = {
            let def = self.table_def_unguarded(table)?;
            let col_name = def
                .columns
                .get(column.index())
                .map(|c| c.name.clone())
                .unwrap_or_default();
            (def.name.clone(), col_name)
        };
        let dep_views = self.dependent_views_for_table(table, Some(column));
        if let Some(vname) = dep_views.first() {
            return Err(Error::DependentObjectsStillExist {
                message: format!(
                    "cannot rename column \"{old_col_name}\" of table \"{table_name}\" because view \"{vname}\" depends on it"
                ),
            });
        }
        let owned_seqs: Vec<rizzdb_core::SequenceDef> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by(table, column, &table_name, &old_col_name))
            .map(|seq| {
                let mut updated = (*seq).clone();
                updated.owned_by = Some((table_name.clone(), name.to_owned()));
                updated.owned_by_id = Some((table, column));
                updated
            })
            .collect();
        let sp = self.savepoint();
        let res = (|| -> Result<()> {
            let change = SchemaChange::RenameColumn {
                column,
                name: name.to_owned(),
            };
            let _ = self.stage_alter_table(table, change)?;
            for seq in owned_seqs {
                self.alter_sequence(seq)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.release_savepoint(sp);
                Ok(())
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    /// Stages `ALTER TABLE ... DROP COLUMN` (`RESTRICT`) inside this transaction (`ADR-0060`).
    pub fn drop_column(&mut self, table: TableId, column: ColumnId) -> Result<()> {
        self.drop_column_with_options(table, column, false)
    }

    /// Stages `ALTER TABLE ... DROP COLUMN ... [CASCADE | RESTRICT]` inside this transaction
    /// (`ADR-0060`, `ADR-0099`), conforming any buffered uncommitted writes on `table` so dropped
    /// slots hold `Value::Null` and are removed from `Patch` slot lists (with undo entries for
    /// savepoint rollback).
    ///
    /// With `cascade == false`, refuses with `2BP01` if any live view references `(table, column)`.
    /// With `cascade == true`, drops all transitive dependent views atomically. Sequences owned by
    /// the dropped column (`SERIAL` or `IDENTITY`) are always cascade-dropped with the column.
    pub fn drop_column_with_options(
        &mut self,
        table: TableId,
        column: ColumnId,
        cascade: bool,
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        self.prepare_for_staged_ddl()?;
        let sp = self.savepoint();
        match self.drop_column_inner(table, column, cascade) {
            Ok(()) => {
                self.release_savepoint(sp);
                Ok(())
            }
            Err(e) => {
                self.rollback_to(sp);
                Err(e)
            }
        }
    }

    fn drop_column_inner(&mut self, table: TableId, column: ColumnId, cascade: bool) -> Result<()> {
        let (table_name, col_name) = {
            let def = self.table_def_unguarded(table)?;
            let cname = def
                .columns
                .get(column.index())
                .map(|c| c.name.clone())
                .unwrap_or_default();
            (def.name.clone(), cname)
        };
        let owned_seqs: Vec<String> = self
            .live_sequences()
            .into_iter()
            .filter(|seq| seq.is_owned_by(table, column, &table_name, &col_name))
            .map(|seq| seq.name.clone())
            .collect();
        let mut seed_views = self.dependent_views_for_table(table, Some(column));
        for sq in &owned_seqs {
            seed_views.extend(self.dependent_views_for_sequence(sq));
        }
        let dep_views = self.transitive_dependent_views(seed_views);
        let mut seq_default_refs: Vec<(TableId, ColumnId, String, String)> = Vec::new();
        if !owned_seqs.is_empty() {
            for t in self.live_tables() {
                for (cid, col) in t.live_columns() {
                    if t.id == table && cid == column {
                        continue;
                    }
                    if let Some(expr) = t.constraints.default_exprs.get(&cid)
                        && owned_seqs
                            .iter()
                            .any(|sq| default_expr_references_sequence(expr, sq))
                    {
                        seq_default_refs.push((t.id, cid, t.name.clone(), col.name.clone()));
                    }
                }
            }
        }
        if !cascade {
            if let Some(vname) = dep_views.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop column \"{col_name}\" of table \"{table_name}\" because view \"{vname}\" depends on it; use ALTER TABLE ... DROP COLUMN ... CASCADE"
                    ),
                });
            }
            if let Some((_, _, other_tbl, other_col)) = seq_default_refs.first() {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop column \"{col_name}\" of table \"{table_name}\" because default value for column \"{other_col}\" of table \"{other_tbl}\" depends on its owned sequence; use ALTER TABLE ... DROP COLUMN ... CASCADE"
                    ),
                });
            }
        }
        let _ = self.stage_alter_table(table, SchemaChange::DropColumn { column })?;
        if cascade {
            for vname in dep_views.into_iter().rev() {
                let _ = self.drop_view(&vname, true)?;
            }
            for (other_tid, other_cid, _, _) in seq_default_refs {
                let _ = self.stage_alter_table(
                    other_tid,
                    SchemaChange::DropColumnDefault { column: other_cid },
                )?;
            }
        }
        // Drop sequences owned by the dropped column (PostgreSQL always drops owned sequences
        // when their owning column is dropped).
        for sq in owned_seqs {
            self.drop_sequence_raw(&sq)?;
        }
        let table_def = self.table_def_unguarded(table)?;
        let ordered_ixs = self.ordered_of(table)?;
        let mut patch_to_update: Vec<(RowId, Vec<IndexId>, rizzdb_index::ordered::IndexWrite)> =
            Vec::new();
        let drop_slot = u16::try_from(column.index()).expect("column fits u16");
        let strip_dropped = |row: &Row, vals: Vec<Value>| -> Row {
            if !row.has_blobs() {
                return Row::new(vals);
            }
            let kept: Vec<_> = row
                .blobs()
                .iter()
                .copied()
                .filter(|(slot, _, _)| *slot != drop_slot)
                .collect();
            Row::with_blobs(vals, kept)
        };
        let mut rows: Vec<(RowId, WriteOp)> = Vec::new();
        for ((_, rid), op) in self
            .state
            .overlay
            .unspilled_writes()
            .range((table, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == table)
        {
            let next_op = match op {
                WriteOp::Insert(row) => {
                    let mut vals = row.values().to_vec();
                    if let Some(slot) = vals.get_mut(column.index()) {
                        *slot = Value::Null;
                    }
                    WriteOp::Insert(strip_dropped(row, vals))
                }
                WriteOp::Update(row, prev_len) => {
                    let mut vals = row.values().to_vec();
                    if let Some(slot) = vals.get_mut(column.index()) {
                        *slot = Value::Null;
                    }
                    WriteOp::Update(strip_dropped(row, vals), *prev_len)
                }
                WriteOp::Patch(row, changed, prev_len, base_ts) => {
                    let mut vals = row.values().to_vec();
                    if let Some(slot) = vals.get_mut(column.index()) {
                        *slot = Value::Null;
                    }
                    let next_row = strip_dropped(row, vals);
                    let next_changed: Vec<ColumnId> =
                        changed.iter().copied().filter(|c| *c != column).collect();
                    if next_changed.is_empty() {
                        let missing_old_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| !self.state.indexes.has_old_for(table, *rid, ix.id))
                            .cloned()
                            .collect();
                        let missing_unique_ixs: Vec<OrderedIx> = ordered_ixs
                            .iter()
                            .filter(|ix| {
                                ix.unique && !self.state.indexes.has_tuple_for(table, *rid, ix.id)
                            })
                            .cloned()
                            .collect();
                        if !missing_old_ixs.is_empty() || !missing_unique_ixs.is_empty() {
                            // None of `missing_old_ixs`'s columns were modified by the `Patch`, so
                            // `next_row` holds their exact committed values.
                            let ix_cols: Vec<ColumnId> = missing_old_ixs
                                .iter()
                                .chain(&missing_unique_ixs)
                                .flat_map(|ix| ix.columns().iter().copied())
                                .collect();
                            let resolved = crate::blobs::resolve_row_slots(
                                &next_row,
                                &ix_cols,
                                self.engine.blob_reader.as_ref(),
                            )?;
                            let old = if missing_old_ixs.is_empty() {
                                None
                            } else {
                                Some(rizzdb_index::ordered::old_entries(
                                    &missing_old_ixs,
                                    &table_def,
                                    &resolved,
                                    *rid,
                                ))
                            };
                            let mut tuples = Vec::new();
                            for ix in &missing_unique_ixs {
                                let (prefix, null) = ix.prefix(&table_def, &resolved);
                                if !null {
                                    tuples.push((ix.id, prefix));
                                }
                            }
                            let touched_ids: Vec<IndexId> =
                                missing_unique_ixs.iter().map(|ix| ix.id).collect();
                            patch_to_update.push((
                                *rid,
                                touched_ids,
                                rizzdb_index::ordered::IndexWrite {
                                    old,
                                    tuples,
                                    probes: Vec::new(),
                                },
                            ));
                        }
                        WriteOp::Update(next_row, *prev_len)
                    } else {
                        WriteOp::Patch(next_row, next_changed, *prev_len, *base_ts)
                    }
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => continue,
            };
            rows.push((*rid, next_op));
        }
        let record_undo = !self.state.savepoints.is_empty();
        for (rid, missing_ids, w) in patch_to_update {
            self.state
                .indexes
                .record_subset_with_undo(table, rid, &missing_ids, w, record_undo);
        }
        for (rid, next_op) in rows {
            self.insert_write(table, rid, next_op)?;
        }
        Ok(())
    }

    fn stage_alter_table(&mut self, table: TableId, change: SchemaChange) -> Result<TableDef> {
        self.writable()?;
        self.enter()?;
        let next_def =
            {
                let store = self.catalog_view();
                let ver = self.effective_catalog_version();
                let current = store.catalog.table_def(ver, table)?;
                if let SchemaChange::DropColumn { column } = &change {
                    if current.is_key_column(*column) {
                        return Err(Error::InvalidSchema {
                            message: format!(
                                "cannot drop primary-key column {} of table {:?}",
                                column.index(),
                                current.name
                            ),
                        });
                    }
                    let indexed = store.catalog.indexes.iter().any(|e| {
                        e.version <= ver
                            && e.def.table == table
                            && e.def.columns().contains(column)
                            && !store.catalog.index_dropped(ver, e.def.id)
                    });
                    if indexed {
                        return Err(Error::ColumnInUse {
                            table,
                            column: *column,
                        });
                    }
                    if let Some(fk) = current.constraints.foreign_keys.iter().find(|fk| {
                        fk.columns.contains(column)
                            || (fk.parent_table == table && fk.parent_columns.contains(column))
                    }) {
                        return Err(Error::ForeignKeyViolation {
                            table: current.name.clone(),
                            constraint: fk
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("{}_fkey", current.name)),
                        });
                    }
                    for other in store.catalog.live_tables(ver) {
                        if other.id == table {
                            continue;
                        }
                        if let Some(fk) = other.constraints.foreign_keys.iter().find(|fk| {
                            fk.parent_table == table && fk.parent_columns.contains(column)
                        }) {
                            return Err(Error::ForeignKeyViolation {
                                table: other.name.clone(),
                                constraint: fk
                                    .name
                                    .clone()
                                    .unwrap_or_else(|| format!("{}_fkey", other.name)),
                            });
                        }
                    }
                }
                let next_ver = ver.next();
                current.evolve(&change, self.snapshot.read_ts, next_ver.get())?
            };

        let record_undo = !self.state.savepoints.is_empty();
        let read_ts = self.snapshot.read_ts;
        self.check_staged_ddl_op_limit()?;
        let _ = self.ensure_staged_ddl()?;
        let mark = record_undo.then(|| self.capture_ddl_mark());
        let s = self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("staged initialized");
        let next_ver = s.version.next();
        s.version = next_ver;
        s.overlay.catalog.add_table(CatalogEntry {
            commit_ts: read_ts,
            version: next_ver,
            def: std::sync::Arc::new(next_def.clone()),
        });
        s.ops.push(CatalogChange::AlterTable { table, change });
        if let Some(m) = mark {
            self.state.undo.push(UndoEntry::Ddl(m));
        }
        Ok(next_def)
    }

    /// Commits a transaction containing staged DDL (with or without buffered DML writes) inside a
    /// single drained `CommitSection` (`ADR-0060`).
    pub(super) fn commit_with_ddl(mut self) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        if let Err(e) = self.engine.close.check() {
            return (Err(e), None);
        }
        if let Err(e) = self.enter() {
            return (Err(e), None);
        }
        if self.state.overlay.is_spilled() {
            return (
                Err(Error::TransactionTooLarge {
                    size: usize::try_from(self.state.total_write_bytes).unwrap_or(usize::MAX),
                }),
                None,
            );
        }
        if let Err(e) = self.finish_staged_blobs() {
            return (Err(e), None);
        }
        let staged = self
            .state
            .staged_ddl
            .as_deref()
            .expect("commit_with_ddl requires staged_ddl");
        let engine = &*self.engine;

        // Admit existing written tables before acquiring the drained section.
        let existing_written_ids: BTreeSet<TableId> = self
            .state
            .overlay
            .unspilled_writes()
            .keys()
            .map(|(t, _)| *t)
            .filter(|t| t.get() < staged.base_table_count)
            .collect();
        for &t in &existing_written_ids {
            let table = self.catalog.table(t).clone();
            if let Err(e) = table
                .sink
                .admit_write()
                .and_then(|()| engine.admit_storage(&table))
            {
                return (Err(e), None);
            }
        }
        if let Err(e) = self.enter() {
            return (Err(e), None);
        }

        // Prepare DML payloads against the post-DDL staged catalog overlay before locking.
        let dml_prep = if self.state.overlay.mem_is_empty() {
            None
        } else {
            match self.prepare_dml_for_ddl_commit() {
                Ok(p) => Some(p),
                Err(e) => return (Err(e), None),
            }
        };

        let mut section = match crate::commit_fence::CommitFence::enter_ddl(engine) {
            Ok(s) => s,
            Err(e) => return (Err(e), None),
        };
        let trace = CommitTrace {
            assigned: Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire)),
            visible: Timestamp::new(engine.commit.visible_ts.load(Ordering::Acquire)),
        };

        // Prune conflicts and verify transaction liveness inside the drained section.
        let (taken_len, freed_len) = dml_prep
            .as_ref()
            .map_or((0, 0), |p| (p.tuples.taken.len(), p.tuples.freed.len()));
        let recorded = crate::conflict::ConflictTable::entries_of(
            self.state.overlay.mem_len(),
            taken_len,
            freed_len,
            self.state.key_refs.len(),
        );
        let budget = super::commit::pressure_scaled_prune_budget(engine, recorded);
        let live_res = prune_then_check_liveness(
            &mut section.conflicts,
            &engine.snapshots.conflict_horizon,
            budget,
            || self.enter(),
        );
        engine
            .lsm_env
            .counters
            .set_conflict_bytes(section.conflicts.heap_bytes());
        if let Err(e) = live_res {
            return (Err(e), Some(trace));
        }

        // FCW 1: Reject if any concurrent structural DDL committed since `BEGIN` (SQLSTATE 40001).
        // Value-only non-transactional sequence advances (`nextval`/`setval`) do not invalidate
        // unrelated staged DDL.
        let latest_ver = section.catalog.catalog.latest_catalog_version();
        if latest_ver != staged.base_version
            && !section
                .catalog
                .catalog
                .only_sequence_advances_since(staged.base_version)
        {
            let conflict_table = staged
                .ops
                .iter()
                .find_map(|op| match op {
                    CatalogChange::CreateTable(d)
                    | CatalogChange::CreateTableWithIndexes { table: d, .. } => Some(d.id),
                    CatalogChange::CreateIndex(d) => Some(d.table),
                    CatalogChange::DropTable { table }
                    | CatalogChange::AlterTable { table, .. } => Some(*table),
                    _ => None,
                })
                .unwrap_or(TableId::new(0));
            return (
                Err(Error::WriteConflict {
                    table: conflict_table,
                    target: ConflictTarget::Row(RowId::new(0)),
                }),
                Some(trace),
            );
        }

        // FCW 2: Reject if any existing table receiving a staged `CREATE UNIQUE INDEX` was mutated
        // concurrently after `read_ts`.
        for &t in &staged.unique_index_tables {
            if section.catalog.last_mutation(t) > self.snapshot.read_ts
                || section
                    .conflicts
                    .table_bulk_loaded_after(t, self.snapshot.read_ts)
            {
                return (
                    Err(Error::WriteConflict {
                        table: t,
                        target: ConflictTarget::Row(RowId::new(0)),
                    }),
                    Some(trace),
                );
            }
        }

        // FCW 2b: a dropped table (`DROP TABLE`/`TRUNCATE`) or a table receiving a `NOT NULL`
        // column without a `DEFAULT` (validated empty at `read_ts`) must have had no commit after
        // `read_ts` (first committer wins, ADR-0017).
        for op in &staged.ops {
            let needs_unmutated = match op {
                CatalogChange::DropTable { table: t } => Some(*t),
                CatalogChange::AlterTable {
                    table: t,
                    change:
                        SchemaChange::AddColumn { column, default }
                        | SchemaChange::AddColumnBounded {
                            column, default, ..
                        },
                } if !column.nullable && *default == Value::Null => Some(*t),
                _ => None,
            };
            if let Some(t) = needs_unmutated
                && t.get() < staged.base_table_count
                && (section.catalog.last_mutation(t) > self.snapshot.read_ts
                    || section
                        .conflicts
                        .table_bulk_loaded_after(t, self.snapshot.read_ts))
            {
                return (
                    Err(Error::WriteConflict {
                        table: t,
                        target: ConflictTarget::Row(RowId::new(0)),
                    }),
                    Some(trace),
                );
            }
        }

        // FCW 3: Validate buffered DML writes, `staged_unique_building`, `index_complete`
        // (ADR-0030 decision 4), and `key_refs` against `section.conflicts`.
        if !section.staged_unique_building.is_empty() {
            for &(t, _) in self.state.overlay.unspilled_writes().keys() {
                if section.staged_unique_building.contains_key(&t) {
                    return (Err(Error::SchemaChanged { table: t }), Some(trace));
                }
            }
        }
        if let Some(prep) = &dml_prep {
            if let Err(e) =
                self.validate_dml_conflicts(&section.conflicts, &prep.keys, &prep.tuples)
            {
                return (Err(e), Some(trace));
            }
            for t in &prep.tuples.taken {
                let is_pk = section
                    .catalog
                    .catalog
                    .table_def(latest_ver, t.table)
                    .ok()
                    .and_then(|d| d.primary_key_index)
                    == Some(t.index);
                if !is_pk
                    && t.table.get() < staged.base_table_count
                    && t.index.get() < staged.base_index_count
                    && section.catalog.table(t.table).sink.index_complete(t.index)
                    && !self.state.indexes.probed_complete(t.table, t.row, t.index)
                {
                    return (Err(Error::SchemaChanged { table: t.table }), Some(trace));
                }
            }
        }

        // Fold any uncommitted `nextval`/`setval` advances on staged sequences into `commit_ops`.
        let mut commit_ops = staged.ops.clone();
        if let Ok(overrides) = staged.staged_seq_overrides.lock() {
            for (key, updated_def) in overrides.iter() {
                for op in commit_ops.iter_mut().rev() {
                    match op {
                        CatalogChange::CreateSequence(d) | CatalogChange::AlterSequence(d)
                            if d.name.eq_ignore_ascii_case(key) =>
                        {
                            *d = updated_def.clone();
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        // Build the atomic `CatalogRecord` (all staged ops at one `cat_ts` and `cat_version`).
        let cat_ts = section.durable.meta().visible_ts.next();
        let cat_version = latest_ver.next();
        let keep_batch = commit_ops.len() > 1
            || matches!(
                commit_ops.as_slice(),
                [CatalogChange::CreateIndex(def)] if def.is_ordered() && def.is_unique()
            );
        let change = if keep_batch {
            CatalogChange::Batch(commit_ops.clone())
        } else {
            commit_ops[0].clone()
        };
        let cat_rec = CatalogRecord {
            commit_ts: cat_ts,
            catalog_version: cat_version,
            change,
        };
        let cat_record = Record::Catalog(cat_rec.clone());

        let (commit_record, final_ts) = if let Some(prep) = dml_prep {
            let commit_ts = cat_ts.next();
            let commit_rec = CommitRecord {
                commit_ts,
                txn_id: self.txn_id,
                catalog_version: cat_version,
                mutations: prep.mutations,
            };
            // Single CRC32C WAL frame carrying BOTH `cat_rec` and `commit_rec` (`ADR-0060`).
            match crate::commit_fence::CommitFence::durable_commit_pair(
                engine,
                &mut section,
                &cat_rec,
                &commit_rec,
            ) {
                Ok(()) => {
                    if let Some(staged) = self.state.staged_blobs.as_mut() {
                        staged.mark_handed_off();
                        engine.blobs.record_committed(staged.entries_at(commit_ts));
                    }
                }
                Err(Error::CommitOutcomeUnknown) => {
                    if let Some(staged) = self.state.staged_blobs.as_mut() {
                        staged.mark_handed_off();
                    }
                    return (Err(Error::CommitOutcomeUnknown), Some(trace));
                }
                Err(e) => return (Err(e), Some(trace)),
            }
            (
                Some((
                    commit_rec,
                    prep.keys,
                    prep.prevs,
                    prep.images,
                    prep.deltas,
                    prep.tuples,
                    prep.bitmap_deltas,
                    prep.jbm_deltas,
                    prep.fts_deltas,
                )),
                commit_ts,
            )
        } else {
            if let Err(e) = crate::commit_fence::CommitFence::durable_commit(
                engine,
                &mut section,
                &cat_record,
                "transactional_ddl",
            ) {
                return (Err(e), Some(trace));
            }
            (None, cat_ts)
        };

        // From here on, the WAL frame is durable: any unwind must poison the engine.
        let _poison = engine.poison_on_unwind();
        section.push_history(&cat_record);

        let mut next_snap = (*section.catalog).clone();
        let mut created_lsm_tables: Vec<TableId> = Vec::new();
        let mut pending_bitmap_builds: Vec<(
            IndexDef,
            TableDef,
            Arc<crate::bitmap_segments::LiveBitmapIndex>,
        )> = Vec::new();
        let mut pending_empty_bitmaps: Vec<(
            IndexDef,
            Arc<crate::bitmap_segments::LiveBitmapIndex>,
        )> = Vec::new();
        let mut dropped_indexes: Vec<IndexDef> = Vec::new();
        let mut pending_ordered_builds: Vec<(IndexDef, TableDef)> = Vec::new();
        let mut pending_empty_fts: Vec<(IndexDef, Arc<crate::fts::LiveFts>)> = Vec::new();
        let mut pending_fts_builds: Vec<(
            IndexDef,
            TableDef,
            Vec<ColumnId>,
            Arc<crate::fts::LiveFts>,
        )> = Vec::new();
        let mut pending_empty_jbms: Vec<(IndexDef, Arc<crate::json_bitmap::LiveJsonBitmap>)> =
            Vec::new();
        let mut pending_jbm_builds: Vec<(
            IndexDef,
            TableDef,
            ColumnId,
            Arc<crate::json_bitmap::LiveJsonBitmap>,
        )> = Vec::new();
        let mut altered_existing_tables = false;

        // Collect all table definitions as they evolve across the batch ops.
        for op in cat_rec.change.ops() {
            match op {
                CatalogChange::CreateTable(def) => {
                    let next_seq = max_written_seq(self.state.overlay.unspilled_writes(), def.id);
                    let table = EngineInner::new_authority(
                        &engine.config,
                        &engine.locks,
                        &engine.lsm_env,
                        def,
                        cat_ts,
                        next_seq,
                        None,
                    )
                    .expect("validated table storage kind");
                    if let Some(storage) = table.storage() {
                        storage.start_storage();
                        created_lsm_tables.push(def.id);
                    }
                    next_snap.add_table(
                        CatalogEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            def: std::sync::Arc::new(def.clone()),
                        },
                        table,
                    );
                }
                CatalogChange::CreateTableWithIndexes {
                    table: def,
                    indexes,
                } => {
                    let next_seq = max_written_seq(self.state.overlay.unspilled_writes(), def.id);
                    let table = EngineInner::new_authority(
                        &engine.config,
                        &engine.locks,
                        &engine.lsm_env,
                        def,
                        cat_ts,
                        next_seq,
                        None,
                    )
                    .expect("validated table storage kind");
                    if let Some(storage) = table.storage() {
                        storage.start_storage();
                        created_lsm_tables.push(def.id);
                    }
                    for idx_def in indexes {
                        if let Err(e) = table.sink.index_added(idx_def, def, cat_ts) {
                            engine.close.poison();
                            return (Err(e), Some(trace));
                        }
                        table.sink.index_backfilled(idx_def.id);
                        table.sink.set_index_complete(idx_def.id);
                    }
                    next_snap.add_table(
                        CatalogEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            def: std::sync::Arc::new(def.clone()),
                        },
                        table,
                    );
                    for idx_def in indexes {
                        next_snap.catalog.add_index(IndexEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            def: idx_def.clone(),
                        });
                        next_snap.catalog.add_lifecycle(LifecycleEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            change: Lifecycle::IndexReady(idx_def.id),
                        });
                    }
                }
                CatalogChange::CreateIndex(idx_def) => {
                    let table_def = next_snap
                        .catalog
                        .table_def(cat_version, idx_def.table)
                        .expect("validated table exists")
                        .clone();
                    let table_handle = next_snap.table(idx_def.table).clone();
                    let is_created = staged.created_tables.contains(&idx_def.table);
                    match &idx_def.kind {
                        IndexKind::Ordered { .. } => {
                            if let Err(e) =
                                table_handle.sink.index_added(idx_def, &table_def, cat_ts)
                            {
                                engine.close.poison();
                                return (Err(e), Some(trace));
                            }
                            if is_created {
                                table_handle.sink.index_backfilled(idx_def.id);
                                table_handle.sink.set_index_complete(idx_def.id);
                            } else {
                                pending_ordered_builds.push((idx_def.clone(), table_def));
                            }
                        }
                        IndexKind::Bitmap { .. } => {
                            let positions =
                                rizzdb_index::segment::bitmap::PositionHeader::positions_of(
                                    idx_def, &table_def,
                                );
                            let has_table_writes = self.state.overlay.has_table(idx_def.table);
                            let live = engine.bitmap_segments.register_building(
                                idx_def.clone(),
                                positions,
                                final_ts,
                            );
                            if is_created && !has_table_writes {
                                pending_empty_bitmaps.push((idx_def.clone(), live));
                            } else {
                                pending_bitmap_builds.push((idx_def.clone(), table_def, live));
                            }
                        }
                        IndexKind::Fulltext { columns } => {
                            let has_table_writes = self.state.overlay.has_table(idx_def.table);
                            let live = engine.fts.register_building(
                                idx_def.clone(),
                                columns.clone(),
                                final_ts,
                            );
                            if is_created && !has_table_writes {
                                pending_empty_fts.push((idx_def.clone(), live));
                            } else {
                                pending_fts_builds.push((
                                    idx_def.clone(),
                                    table_def,
                                    columns.clone(),
                                    live,
                                ));
                            }
                        }
                        IndexKind::JsonBitmap { column } => {
                            let has_table_writes = self.state.overlay.has_table(idx_def.table);
                            let live = engine.json_bitmaps.register_building(
                                idx_def.clone(),
                                *column,
                                final_ts,
                            );
                            if is_created && !has_table_writes {
                                pending_empty_jbms.push((idx_def.clone(), live));
                            } else {
                                pending_jbm_builds.push((
                                    idx_def.clone(),
                                    table_def,
                                    *column,
                                    live,
                                ));
                            }
                        }
                    }
                    next_snap.catalog.add_index(IndexEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        def: idx_def.clone(),
                    });
                }
                CatalogChange::IndexReady { index } => {
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::IndexReady(*index),
                    });
                }
                CatalogChange::DropIndex { index } => {
                    let old_def = next_snap
                        .catalog
                        .index_def(cat_version, *index)
                        .expect("validated index exists")
                        .clone();
                    if old_def.is_ordered() {
                        next_snap
                            .table(old_def.table)
                            .sink
                            .index_dropped(old_def.id, cat_ts);
                    }
                    // Mark `st.dropped = true` inside `CommitSection` before any manifest `Remove`
                    // so concurrent flushes/builds cannot resurrect this dropped index (`ADR-0107`).
                    for store in engine.derived_stores() {
                        store.mark_dropped(old_def.id);
                    }
                    dropped_indexes.push(old_def);
                    // Cancel any earlier pending build created in this same batch if dropped later.
                    pending_ordered_builds.retain(|(d, _)| d.id != *index);
                    pending_fts_builds.retain(|(d, ..)| d.id != *index);
                    pending_empty_fts.retain(|(d, _)| d.id != *index);
                    pending_jbm_builds.retain(|(d, ..)| d.id != *index);
                    pending_empty_jbms.retain(|(d, _)| d.id != *index);
                    pending_bitmap_builds.retain(|(d, ..)| d.id != *index);
                    pending_empty_bitmaps.retain(|(d, _)| d.id != *index);
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::DropIndex(*index),
                    });
                }
                CatalogChange::DropTable { table } => {
                    created_lsm_tables.retain(|t| *t != *table);
                    for idx_entry in &next_snap.catalog.indexes {
                        if idx_entry.def.table == *table {
                            for store in engine.derived_stores() {
                                store.mark_dropped(idx_entry.def.id);
                            }
                        }
                    }
                    next_snap.catalog.add_lifecycle(LifecycleEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        change: Lifecycle::DropTable(*table),
                    });
                }
                CatalogChange::AlterTable { table, change } => {
                    let current = next_snap
                        .catalog
                        .table_def(cat_version, *table)
                        .expect("validated table exists")
                        .clone();
                    let evolved = current
                        .evolve(change, cat_ts, cat_version.get())
                        .expect("validated schema change");
                    next_snap
                        .table(*table)
                        .sink
                        .schema_changed(&evolved, cat_ts);
                    if table.get() < staged.base_table_count {
                        altered_existing_tables = true;
                    }
                    next_snap.catalog.add_table(CatalogEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        def: std::sync::Arc::new(evolved),
                    });
                }
                CatalogChange::CreateView(def) => {
                    next_snap.catalog.add_view(crate::catalog::ViewEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(def.name.to_ascii_lowercase()),
                        def: Some(std::sync::Arc::new(def.clone())),
                    });
                }
                CatalogChange::DropView { name } => {
                    next_snap.catalog.add_view(crate::catalog::ViewEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.to_ascii_lowercase()),
                        def: None,
                    });
                }
                CatalogChange::CreateSchema { name } => {
                    next_snap.catalog.add_schema(crate::catalog::SchemaEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.to_ascii_lowercase()),
                        live: true,
                    });
                }
                CatalogChange::DropSchema { name } => {
                    next_snap.catalog.add_schema(crate::catalog::SchemaEntry {
                        commit_ts: cat_ts,
                        version: cat_version,
                        key: std::sync::Arc::from(name.to_ascii_lowercase()),
                        live: false,
                    });
                }
                CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                    next_snap
                        .catalog
                        .add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            key: std::sync::Arc::from(def.name.to_ascii_lowercase()),
                            def: Some(std::sync::Arc::new(def.clone())),
                            value_only: false,
                        });
                }
                CatalogChange::DropSequence { name } => {
                    next_snap
                        .catalog
                        .add_sequence(crate::catalog::SequenceEntry {
                            commit_ts: cat_ts,
                            version: cat_version,
                            key: std::sync::Arc::from(name.to_ascii_lowercase()),
                            def: None,
                            value_only: false,
                        });
                }
                _ => {}
            }
        }

        // Swap the catalog snapshot, retire dropped reps, register new bitmap reps, apply mixed
        // DML mutations if present, and publish `visible_ts` atomically to `final_ts` in ONE
        // `Release` store so no reader ever observes DDL without its paired DML.
        let previous = crate::catalog::swap_for_ddl(
            &engine.locks,
            &engine.catalog,
            &mut section.catalog,
            next_snap,
        );
        let retired_build_jobs = engine.builds.apply_ddl_drops(
            dropped_indexes.iter().map(|idx| idx.id),
            staged.drop_index_failure.as_ref(),
        );
        section.publish(&cat_record, &[]);

        let mut mutated_lsm_tables: Vec<crate::table::LsmStorage> = Vec::new();
        let mut bitmap_needs_maint = false;
        let mut retired_bitmap_snaps = Vec::new();
        let mut retired_jbm_snaps = Vec::new();
        let mut retired_fts_snaps = Vec::new();
        let had_dml = commit_record.is_some();
        if let Some((
            commit_rec,
            _keys,
            prevs,
            images,
            deltas,
            tuples,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        )) = commit_record
        {
            let commit_ts = commit_rec.commit_ts;
            let written_ids: Vec<TableId> = {
                let mut ids: Vec<TableId> = commit_rec.mutations.iter().map(|m| m.table).collect();
                ids.dedup();
                ids
            };
            let real_tables: Vec<Arc<Table>> = written_ids
                .iter()
                .map(|t| section.catalog.table(*t).clone())
                .collect();
            crate::catalog::apply_commit(&real_tables, &commit_rec, &prevs, &images, &deltas);
            let (r, m) = engine
                .bitmap_segments
                .apply_prepared(commit_ts, bitmap_deltas);
            retired_bitmap_snaps = r;
            bitmap_needs_maint |= m;
            let (rj, mj) = engine.json_bitmaps.apply_prepared(commit_ts, jbm_deltas);
            retired_jbm_snaps = rj;
            bitmap_needs_maint |= mj;
            let (rf, mf) = engine.fts.apply_prepared(commit_ts, fts_deltas);
            retired_fts_snaps = rf;
            bitmap_needs_maint |= mf;
            section.conflicts.record_with_refs(
                commit_ts,
                self.state.overlay.unspilled_writes().keys().copied(),
                tuples
                    .taken
                    .into_iter()
                    .map(|t| (t.table, t.index, t.prefix)),
                tuples.freed,
                self.state.key_refs.iter().cloned(),
            );
            if !self.state.key_ref_overflow.is_empty() {
                let mut overflow = crate::conflict::ChunkedCommitConflict::new(commit_ts);
                for &(t, idx) in &self.state.key_ref_overflow {
                    overflow.ref_indexes.insert((t, idx));
                }
                overflow.finalize_bytes();
                section.conflicts.record_chunked(overflow);
            }
            engine
                .lsm_env
                .counters
                .set_conflict_bytes(section.conflicts.heap_bytes());
            let commit_wal = Record::Commit(commit_rec);
            section.publish(&commit_wal, &images);
            if engine.tasks.executor.is_some() {
                for t in &real_tables {
                    if let Some(s) = t.storage() {
                        mutated_lsm_tables.push(s.clone());
                    }
                }
            }
        }

        engine
            .commit
            .visible_ts
            .store(final_ts.get(), Ordering::Release);

        // Pin `final_ts` while still holding `CommitSection` if any FTS/JsonBitmap/Bitmap backfill runs.
        let build_pin = (!pending_fts_builds.is_empty()
            || !pending_jbm_builds.is_empty()
            || !pending_bitmap_builds.is_empty())
        .then(|| {
            crate::registry::SnapshotRegistry::pin_current(
                &engine.snapshots.registry,
                &engine.commit.visible_ts,
                crate::registry::PinKind::Maintenance(crate::registry::MaintenancePurpose::Build),
                &*engine.config.clock,
            )
        });

        // Unfence any unique indexes or tables dropped in this batch, and unconditionally fence
        // every staged `CREATE UNIQUE INDEX` on an existing table inside `CommitSection` until it
        // reaches `IndexReady` or is dropped/failed — even when `workers == 0` or if the process
        // crashes and reopens before backfill completes (`ADR-0060`).
        for old_idx in &dropped_indexes {
            if old_idx.is_unique() {
                section.unfence_unique_build(old_idx.table, old_idx.id);
            }
        }
        let mut had_dropped_tables = false;
        for op in &staged.ops {
            if let CatalogChange::DropTable { table } = op {
                section.unfence_table_unique_builds(*table);
                had_dropped_tables = true;
            }
        }
        for (idx, _) in &pending_ordered_builds {
            if idx.is_unique() {
                section.fence_unique_build(idx.table, idx.id);
            }
        }
        let can_help_ordered = !engine.tasks.background.load(Ordering::Acquire)
            || engine
                .tasks
                .executor
                .as_deref()
                .is_some_and(|e| e.concurrent_workers() > 0);
        drop(section);
        drop(previous);
        drop(retired_bitmap_snaps);
        drop(retired_jbm_snaps);
        drop(retired_fts_snaps);
        // Release this transaction's own snapshot pin before reaping dropped tables so
        // `reap_dropped_tables()` sees the updated version horizon immediately (mirroring
        // `Txn::commit_traced`). FTS/JBM/Bitmap backfills hold `build_pin` at `final_ts`, and
        // ordered builds hold their own maintenance pins.
        self.release_row_locks();
        drop(self.pin);

        #[cfg(feature = "testing")]
        if !dropped_indexes.is_empty() {
            let hook = engine
                .hooks
                .drop_index_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }

        // Clean up dropped index tasks, builds, reps, sidecars, and dropped tables outside section.
        for job in retired_build_jobs {
            engine.retire_build_job(job);
        }
        for old_idx in &dropped_indexes {
            for store in engine.derived_stores() {
                store.remove_index(old_idx.id, Some(engine.vfs.as_ref()));
            }
            engine.remove_rep(RepId::Index(old_idx.id));
            engine.end_dropped_build(old_idx.id);
        }
        if !dropped_indexes.is_empty() || had_dropped_tables {
            engine.lsm_env.progress.bump();
        }
        if had_dropped_tables {
            engine.reap_dropped_tables();
        }
        if !dropped_indexes.is_empty() || had_dropped_tables || had_dml {
            engine.reconcile_memory_budget();
        }
        for tid in created_lsm_tables {
            engine.spawn_storage_task(tid);
        }
        if altered_existing_tables {
            engine.wake_storage_news();
        }
        if !mutated_lsm_tables.is_empty() {
            engine.wake_after_commit(&mutated_lsm_tables);
        }
        if bitmap_needs_maint {
            engine.wake_bitmap_indexes();
        }

        // Register ALL pending ordered builds before waiting on any of them so no build is
        // orphaned even if an earlier FTS/JsonBitmap/Bitmap/ordered step hits a transient error.
        for (idx_def, table_def) in &pending_ordered_builds {
            engine.register_build(idx_def, table_def, cat_ts);
        }

        for (_idx_def, live) in pending_empty_bitmaps {
            engine.finish_empty_seg_build(&engine.bitmap_segments, final_ts, &live);
        }
        // Complete ALL Bitmap / FTS / JsonBitmap builds synchronously while `build_pin` holds `final_ts`.
        for (_idx_def, table_def, live) in pending_bitmap_builds {
            let _ = engine.finish_staged_seg_build(
                &engine.bitmap_segments,
                &table_def,
                final_ts,
                &live,
            );
        }
        for (_idx_def, live) in pending_empty_jbms {
            engine.finish_empty_seg_build(&engine.json_bitmaps, final_ts, &live);
        }
        for (_idx_def, live) in pending_empty_fts {
            engine.finish_empty_seg_build(&engine.fts, final_ts, &live);
        }
        for (_idx_def, table_def, _columns, live) in pending_fts_builds {
            let _ = engine.finish_staged_seg_build(&engine.fts, &table_def, final_ts, &live);
        }
        for (_idx_def, table_def, _column, live) in pending_jbm_builds {
            let _ =
                engine.finish_staged_seg_build(&engine.json_bitmaps, &table_def, final_ts, &live);
        }
        drop(build_pin);

        // Wait synchronously for ordered builds when this thread or a worker pool can advance
        // them (avoiding deadlock under single-threaded deterministic test executors). Because
        // the transaction has already durably committed and published `final_ts`, never turn a
        // post-commit wait error (e.g. concurrent `Engine::close()`) into a definite commit error.
        if can_help_ordered {
            for (idx_def, _) in &pending_ordered_builds {
                loop {
                    match engine.wait_index_ready(idx_def.id, Duration::from_millis(50)) {
                        Ok(_) => break,
                        Err(Error::NotCovered { .. }) => continue,
                        Err(_) => break,
                    }
                }
            }
        }

        // `self.pin` drops here, after all index builds have completed.
        (Ok(Some(final_ts)), Some(trace))
    }

    fn prepare_dml_for_ddl_commit(&self) -> Result<PreparedDdlDml> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        let writes = self.state.overlay.unspilled_writes();
        let keys: Vec<Option<Key>> = writes
            .iter()
            .map(|((t, _), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    let def = store.catalog.table_def(ver, *t).expect("validated table");
                    def.key_of(row)
                }
                WriteOp::Delete(key, _) => key.clone(),
                WriteOp::Cancelled => None,
            })
            .collect();
        let mutations: Vec<RowMutation> = writes
            .iter()
            .map(|((t, id), op)| RowMutation {
                table: *t,
                row_id: *id,
                op: match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) => MutationOp::Put(row.clone()),
                    WriteOp::Patch(row, changed, _, base_ts) => MutationOp::Patch {
                        base_ts: *base_ts,
                        slots: changed
                            .iter()
                            .map(|c| (*c, row.get(*c).cloned().unwrap_or(Value::Null)))
                            .collect(),
                    },
                    WriteOp::Delete(..) => MutationOp::Delete,
                    WriteOp::Cancelled => {
                        unreachable!("Cancelled writes do not occur with staged DDL")
                    }
                },
            })
            .collect();
        let prevs = writes
            .values()
            .zip(&keys)
            .map(|(op, key)| {
                op.prev_len().map(|len| OwnedPrev {
                    len,
                    key: key.clone(),
                    ts: Timestamp::ZERO,
                    row: None,
                })
            })
            .collect();
        let images = writes
            .values()
            .map(|op| match op {
                WriteOp::Patch(row, ..) => Some(row.clone()),
                _ => None,
            })
            .collect();
        let mut tuples = rizzdb_index::ordered::WriteIndexes::default();
        let mut ordered: BTreeMap<TableId, Vec<OrderedIx>> = BTreeMap::new();
        let mut deltas = Vec::with_capacity(writes.len());
        let skip_tombstones = self.engine.config.test_skip_index_tombstones();
        for ((t, id), op) in writes {
            let def = store.catalog.table_def(ver, *t)?;
            if !ordered.contains_key(t) {
                ordered.insert(
                    *t,
                    crate::ordered::secondary_ordered_of_table(&store.catalog, ver, def),
                );
            }
            let ixs = &ordered[t];
            deltas.push(super::commit::row_ordered_index_deltas(
                *t,
                *id,
                op,
                def,
                ixs,
                &self.state.indexes,
                Some(self.engine.blob_reader.as_ref()),
                Some(&mut tuples),
                skip_tombstones,
            )?);
        }
        let resolved_derived = crate::blobs::resolve_write_ops_for_cols(
            writes,
            |tid| {
                let mut cols = Vec::new();
                for live in self.engine.bitmap_segments.indexes_of_table(tid) {
                    cols.extend(live.def.bitmap_positions().iter().map(|p| p.column));
                }
                for ix in self.engine.json_bitmaps.indexes_of(tid) {
                    cols.push(ix.spec);
                }
                for ix in self.engine.fts.indexes_of(tid) {
                    cols.extend(ix.spec.iter().copied());
                }
                cols.sort();
                cols.dedup();
                cols
            },
            self.engine.blob_reader.as_ref(),
        )?;
        let derived_writes = resolved_derived.as_ref().unwrap_or(writes);
        let bitmap_deltas = self.engine.bitmap_segments.prepare_for_writes(
            derived_writes,
            self.snapshot.read_ts,
            |tid| {
                // Only existing tables have live bitmap indexes; newly created tables' indexes
                // are built from the authority at `final_ts`.
                self.table_def_unguarded(tid)
            },
            |tid| Ok(self.reader_of(tid)),
        )?;
        let jbm_deltas = self.engine.json_bitmaps.prepare_for_writes(
            derived_writes,
            self.snapshot.read_ts,
            |tid| self.table_def_unguarded(tid),
            |tid| Ok(self.reader_of(tid)),
        )?;
        let fts_deltas = self.engine.fts.prepare_for_writes(
            derived_writes,
            self.snapshot.read_ts,
            |tid| self.table_def_unguarded(tid),
            |tid| Ok(self.reader_of(tid)),
        )?;
        Ok(PreparedDdlDml {
            keys,
            mutations,
            prevs,
            images,
            deltas,
            tuples,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        })
    }

    fn validate_dml_conflicts(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        keys: &[Option<Key>],
        tuples: &rizzdb_index::ordered::WriteIndexes,
    ) -> Result<()> {
        if let Some((table, target)) = self.find_conflict(conflicts, keys, self.snapshot.read_ts) {
            return Err(Error::WriteConflict { table, target });
        }
        let is_pk = |table: TableId, index: IndexId| -> bool {
            self.def_of(table).ok().and_then(|d| d.primary_key_index) == Some(index)
        };
        if let Some(t) = tuples.taken.iter().find(|t| {
            !is_pk(t.table, t.index)
                && conflicts.index_changed_after(t.table, t.index, &t.prefix, self.snapshot.read_ts)
        }) {
            return Err(Error::WriteConflict {
                table: t.table,
                target: ConflictTarget::IndexKey {
                    index: t.index,
                    key: t.prefix.clone(),
                },
            });
        }
        for (table, index, key) in &self.state.key_refs {
            if conflicts.index_freed_after(*table, *index, key, self.snapshot.read_ts) {
                let target = if is_pk(*table, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: key.clone(),
                    }
                };
                return Err(Error::WriteConflict {
                    table: *table,
                    target,
                });
            }
        }
        for &(table, index) in &self.state.key_ref_overflow {
            if conflicts.any_index_freed_after(table, index, self.snapshot.read_ts) {
                return Err(Error::WriteConflict {
                    table,
                    target: ConflictTarget::Row(RowId::new(0)),
                });
            }
        }
        for (t, index, key) in &tuples.freed {
            if conflicts.index_referenced_after(*t, *index, key, self.snapshot.read_ts) {
                let target = if is_pk(*t, *index) {
                    ConflictTarget::Key(key.clone())
                } else {
                    ConflictTarget::IndexKey {
                        index: *index,
                        key: key.clone(),
                    }
                };
                return Err(Error::WriteConflict { table: *t, target });
            }
        }
        Ok(())
    }
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct PreparedDdlDml {
    keys: Vec<Option<Key>>,
    mutations: Vec<RowMutation>,
    prevs: Vec<Option<OwnedPrev>>,
    images: Vec<Option<Row>>,
    deltas: Vec<Vec<crate::authority::IndexDelta>>,
    tuples: rizzdb_index::ordered::WriteIndexes,
    bitmap_deltas: crate::bitmap_segments::PreparedBitmapCommit,
    jbm_deltas: crate::json_bitmap::PreparedJsonCommit,
    fts_deltas: crate::fts::PreparedFtsCommit,
}

fn max_written_seq(writes: &BTreeMap<(TableId, RowId), WriteOp>, table: TableId) -> u64 {
    writes
        .range((table, RowId::new(0))..)
        .take_while(|((wt, _), _)| *wt == table)
        .last()
        .map_or(0, |((_, id), _)| id.sequence.saturating_add(1))
}

/// Returns `true` when a column `DEFAULT` SQL expression invokes `nextval(...)` naming
/// `canonical_seq_name` (either directly or as an unqualified bare name in `public`).
fn default_expr_references_sequence(expr: &str, canonical_seq_name: &str) -> bool {
    let lower = expr.to_ascii_lowercase();
    let (seq_sch, seq_bare) = rizzdb_core::split_schema_name(canonical_seq_name);
    let mut rest = lower.as_str();
    let mut offset = 0usize;
    while let Some(pos) = rest.find("nextval") {
        let after_kw = offset + pos + "nextval".len();
        let tail = expr[after_kw..].trim_start();
        if let Some(after_paren) = tail.strip_prefix('(') {
            let arg = after_paren.trim_start();
            if let Some(after_quote) = arg.strip_prefix('\'') {
                let mut lit = String::new();
                let mut chars = after_quote.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            lit.push('\'');
                        } else {
                            break;
                        }
                    } else {
                        lit.push(c);
                    }
                }
                let (lit_sch, lit_bare) = rizzdb_core::parse_qualified_ident(&lit);
                let lit_canon = match lit_sch {
                    Some(s) => rizzdb_core::make_schema_key(&s, &lit_bare),
                    None => lit_bare,
                };
                if lit_canon.eq_ignore_ascii_case(canonical_seq_name)
                    || (seq_sch.eq_ignore_ascii_case("public")
                        && lit_canon.eq_ignore_ascii_case(seq_bare))
                {
                    return true;
                }
            }
        }
        offset = after_kw;
        rest = &lower[offset..];
    }
    false
}
