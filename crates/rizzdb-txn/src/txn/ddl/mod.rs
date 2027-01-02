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

use rizzdb_core::{FxMap, FxSet};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, ConflictTarget, Error, IndexDef, IndexId, IndexKind, Key,
    Result, Row, RowId, SchemaChange, TableConstraints, TableDef, TableDefInput, TableId,
    TableStorage, Timestamp, Value,
};
use rizzdb_index::ordered::OrderedIx;
use rizzdb_log::{CatalogChange, CatalogRecord, CommitRecord, Record};

use crate::catalog::{CatalogEntry, CatalogSnapshot, IndexEntry, Lifecycle, LifecycleEntry};
#[cfg(feature = "testing")]
use crate::open::lsm_unsupported;
use crate::table::Table;
use crate::{EngineInner, RepId, RowStorage};
use rizzdb_sync::sync::Ordering;

use super::{CommitTrace, Txn, UndoEntry, WriteOp, prune_then_check_liveness};

mod alter;
mod comment;
mod commit;
mod commit_chunked;
mod enums;
mod objects;
mod table;

/// Maximum number of DDL operations buffered inside a single explicit transaction, bounding
/// `StagedCatalog` overlay clones and ephemeral authorities before commit.
pub(super) const MAX_STAGED_DDL_OPS: usize = 256;

/// Transaction-private catalog overlay populated lazily on the first DDL statement inside a
/// [`Txn`] (`ADR-0060`).
#[derive(Debug)]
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
    /// Number of committed sequences at `base_version` (IDs `>= base_sequence_count` were created
    /// in this transaction).
    pub(crate) base_sequence_count: u32,
    /// Next virtual `TableId` to allocate.
    pub(crate) next_table_id: u32,
    /// Next virtual `IndexId` to allocate.
    pub(crate) next_index_id: u32,
    /// Next virtual `SequenceId` to allocate.
    pub(crate) next_sequence_id: u32,
    /// Next virtual `EnumTypeId` to allocate (`docs/internals/sql-and-types.md`).
    pub(crate) next_enum_id: u32,
    /// Ordered sequence of staged atomic `CatalogChange` ops to commit in one WAL record.
    pub(crate) ops: Vec<CatalogChange>,
    /// Tables created inside this transaction (initially empty at `cat_ts`).
    pub(crate) created_tables: BTreeSet<TableId>,
    /// Existing committed tables receiving a staged `CREATE UNIQUE INDEX` (FCW rejects commits if
    /// any concurrent write mutated one of these tables after `read_ts`).
    pub(crate) unique_index_tables: BTreeSet<TableId>,
    /// Committed non-NULL unique-index tuples scanned when staging `CREATE UNIQUE INDEX` on an
    /// existing table, keyed by `(index_id, encoded_prefix) -> committed owner RowId`.
    pub(crate) staged_unique_existing: FxMap<(IndexId, Key), RowId>,
    /// Cumulative estimated heap bytes retained across all entries in `staged_unique_existing`.
    pub(crate) staged_unique_bytes: usize,
    /// Engine `MemoryManager` (`TxnSpill`) reservation tracking `staged_unique_existing` bytes
    /// (`ADR-0088`, `ADR-0113`); releases automatically on savepoint undo, commit, or rollback.
    pub(crate) staged_unique_guard: rizzdb_core::MemoryGuard,
    /// Optional build-failure error recorded atomically when an online unique-index build
    /// auto-drops on `UniqueViolation` (`docs/internals/indexes-and-segments.md` decision 5).
    pub(crate) drop_index_failure: Option<(IndexId, Error)>,
    /// Uncommitted `nextval`/`setval` advances on sequences staged within this transaction.
    pub(crate) staged_seq_overrides: std::sync::Arc<
        std::sync::Mutex<
            std::collections::BTreeMap<rizzdb_core::ObjectName, rizzdb_core::SequenceDef>,
        >,
    >,
    /// Sequences that explicitly executed `ALTER SEQUENCE ... RESTART` within this transaction
    /// (their `(last_value, is_called)` is authoritative and must not be rebased onto prior
    /// committed `nextval`/`setval` advances).
    pub(crate) staged_seq_restarted: BTreeSet<rizzdb_core::SequenceId>,
    /// Latest committed `CatalogVersion` observed when seeding a non-restarted `AlterSequence`
    /// from the live committed catalog; commit-time rebase checks for concurrent `value_only`
    /// advances strictly after this version.
    pub(crate) staged_seq_seeded_ver: BTreeMap<rizzdb_core::SequenceId, CatalogVersion>,
    /// Existing sequences whose transaction-local `nextval`/`setval` override was absorbed into a
    /// subsequent non-restarting `AlterSequence` (explicit `ALTER SEQUENCE` or implicit metadata
    /// remap on `ALTER TABLE RENAME`/rewrite); must still trigger `WriteConflict` if a concurrent
    /// session also advanced the sequence before commit.
    pub(crate) staged_seq_locally_advanced: BTreeSet<rizzdb_core::SequenceId>,
    /// External FK parent tables resolved at the exact step each `VALIDATE CONSTRAINT` op ran
    /// (immune to subsequent `RENAME CONSTRAINT` / `RENAME TABLE` / `RENAME COLUMN` in the same
    /// transaction).
    pub(crate) validated_fk_parents: Vec<TableId>,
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

    /// Single-authority removal of a transaction-local `staged_seq_overrides` entry (on
    /// subsequent `ALTER SEQUENCE`, `ALTER SEQUENCE ... RESTART`, `DROP SEQUENCE`, or `DROP
    /// TABLE`). Preserves savepoint undo and records the sequence ID in
    /// `staged_seq_locally_advanced` whenever an existing committed sequence was locally
    /// advanced so commit-time conflict validation never loses track of duplicate `nextval`s.
    pub(super) fn remove_seq_override(
        &mut self,
        name: &rizzdb_core::ObjectName,
        mark: Option<&mut DdlUndoMark>,
    ) -> Option<rizzdb_core::SequenceDef> {
        let prev = self
            .staged_seq_overrides
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(name))?;
        let newly_advanced =
            !prev.id.is_staged() && self.staged_seq_locally_advanced.insert(prev.id);
        if let Some(m) = mark {
            if newly_advanced {
                m.added_locally_advanced_seq.push(prev.id);
            }
            m.removed_seq_overrides.push((name.clone(), prev.clone()));
        }
        Some(prev)
    }
}

/// Reversible truncation mark for one staged DDL mutation in `Txn::undo`.
#[derive(Debug)]
pub(crate) struct DdlUndoMark {
    tables_len: usize,
    indexes_len: usize,
    views_len: usize,
    schemas_len: usize,
    sequences_len: usize,
    enums_len: usize,
    comments_len: usize,
    dml_fences_len: usize,
    lifecycle_len: usize,
    ops_len: usize,
    validated_fk_parents_len: usize,
    version: CatalogVersion,
    next_table_id: u32,
    next_index_id: u32,
    next_sequence_id: u32,
    next_enum_id: u32,
    added_created_tables: Vec<TableId>,
    added_unique_table: Option<TableId>,
    added_unique_index: Option<IndexId>,
    /// Ephemeral indexes attached to a newly created table's ephemeral authority (detached on undo).
    attached_ephemeral_index: Option<(TableId, IndexId)>,
    /// Transaction-local staged sequence overrides specifically removed by this DDL op (restored on undo).
    removed_seq_overrides: Vec<(rizzdb_core::ObjectName, rizzdb_core::SequenceDef)>,
    /// Sequence newly added to `staged_seq_restarted` by this DDL op (removed on undo).
    added_restarted_seq: Option<rizzdb_core::SequenceId>,
    /// Previous `staged_seq_seeded_ver` entry overwritten by this DDL op (restored on undo).
    prev_seq_seeded_ver: Option<(rizzdb_core::SequenceId, Option<CatalogVersion>)>,
    /// Sequences newly added to `staged_seq_locally_advanced` by this DDL op (removed on undo).
    added_locally_advanced_seq: Vec<rizzdb_core::SequenceId>,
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

    /// Whether `index` was staged inside this transaction (either carrying `IndexId::STAGED_ID_BIT`
    /// prior to commit remapping, or `>= base_index_count` after remapping in `commit_with_ddl`).
    pub(crate) fn is_staged_index(&self, index: IndexId) -> bool {
        index.is_staged()
            || self
                .state
                .staged_ddl
                .as_ref()
                .is_some_and(|s| index.get() >= s.base_index_count)
    }

    /// Next transaction-local staged `TableId` raw value (`STAGED_ID_BIT | local_offset`).
    #[inline]
    pub(super) fn next_staged_table_id(&self) -> u32 {
        self.state
            .staged_ddl
            .as_ref()
            .map_or(TableId::STAGED_ID_BIT, |s| s.next_table_id)
    }

    /// Next transaction-local staged `IndexId` raw value (`STAGED_ID_BIT | local_offset`).
    #[inline]
    pub(super) fn next_staged_index_id(&self) -> u32 {
        self.state
            .staged_ddl
            .as_ref()
            .map_or(IndexId::STAGED_ID_BIT, |s| s.next_index_id)
    }

    /// Maps a staged `TableId` produced inside this transaction to the dense committed `TableId`
    /// it will receive upon commit (`base_table_count + local_offset`), returning committed IDs
    /// unchanged.
    #[inline]
    pub(crate) fn resolve_committed_table_id(&self, id: TableId) -> TableId {
        if !id.is_staged() {
            return id;
        }
        let base = self
            .state
            .staged_ddl
            .as_ref()
            .expect("staged TableId requires initialized staged_ddl")
            .base_table_count;
        id.remap_staged(base)
            .expect("staged TableId offset fits committed namespace")
    }

    /// Maps a staged `IndexId` produced inside this transaction to the dense committed `IndexId`
    /// it will receive upon commit (`base_index_count + local_offset`), returning committed IDs
    /// unchanged.
    #[inline]
    pub(crate) fn resolve_committed_index_id(&self, id: IndexId) -> IndexId {
        if !id.is_staged() {
            return id;
        }
        let base = self
            .state
            .staged_ddl
            .as_ref()
            .expect("staged IndexId requires initialized staged_ddl")
            .base_index_count;
        id.remap_staged(base)
            .expect("staged IndexId offset fits committed namespace")
    }

    /// Remaps every transaction-local staged `TableId`, `IndexId`, and `SequenceId`
    /// (`STAGED_ID_BIT | k`) to its dense committed ID (`base_count + k`) across all transaction
    /// and overlay structures at the start of `commit_with_ddl` (before `prepare_dml_payload()`).
    pub(super) fn remap_staged_ids_to_committed(&mut self) -> Result<()> {
        let (base_t, base_i, base_s) = {
            let staged = self
                .state
                .staged_ddl
                .as_deref()
                .expect("remap_staged_ids_to_committed requires staged_ddl");
            (
                staged.base_table_count,
                staged.base_index_count,
                staged.base_sequence_count,
            )
        };
        let overflow = || Error::InvalidSchema {
            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
            message: "committed table, index, or sequence identifier space exhausted".to_owned(),
        };

        // 1. Remap `StagedCatalog` structures.
        {
            let staged = self
                .state
                .staged_ddl
                .as_deref_mut()
                .expect("staged_ddl checked above");
            for op in &mut staged.ops {
                op.remap_staged_ids(base_t, base_i, base_s)
                    .ok_or_else(overflow)?;
            }
            staged
                .overlay
                .catalog
                .remap_staged_ids(base_t, base_i, base_s)
                .ok_or_else(overflow)?;

            let mut new_tables = BTreeMap::new();
            for (t, tbl) in std::mem::take(&mut staged.overlay.tables) {
                new_tables.insert(t.remap_staged(base_t).ok_or_else(overflow)?, tbl);
            }
            staged.overlay.tables = new_tables;

            let mut new_created = BTreeSet::new();
            for t in std::mem::take(&mut staged.created_tables) {
                new_created.insert(t.remap_staged(base_t).ok_or_else(overflow)?);
            }
            staged.created_tables = new_created;

            let mut new_unique_tables = BTreeSet::new();
            for t in std::mem::take(&mut staged.unique_index_tables) {
                new_unique_tables.insert(t.remap_staged(base_t).ok_or_else(overflow)?);
            }
            staged.unique_index_tables = new_unique_tables;

            let mut new_unique_existing = FxMap::with_capacity(staged.staged_unique_existing.len());
            for ((idx, key), row) in std::mem::take(&mut staged.staged_unique_existing) {
                new_unique_existing
                    .insert((idx.remap_staged(base_i).ok_or_else(overflow)?, key), row);
            }
            staged.staged_unique_existing = new_unique_existing;

            if let Some((idx, _)) = &mut staged.drop_index_failure {
                *idx = idx.remap_staged(base_i).ok_or_else(overflow)?;
            }
            if let Ok(mut overrides) = staged.staged_seq_overrides.lock() {
                for def in overrides.values_mut() {
                    def.remap_staged_ids(base_t, base_s).ok_or_else(overflow)?;
                }
            }
            let mut new_restarted = BTreeSet::new();
            for sid in std::mem::take(&mut staged.staged_seq_restarted) {
                new_restarted.insert(sid.remap_staged(base_s).ok_or_else(overflow)?);
            }
            staged.staged_seq_restarted = new_restarted;
            let mut new_seeded = BTreeMap::new();
            for (sid, ver) in std::mem::take(&mut staged.staged_seq_seeded_ver) {
                new_seeded.insert(sid.remap_staged(base_s).ok_or_else(overflow)?, ver);
            }
            staged.staged_seq_seeded_ver = new_seeded;
            let mut new_locally_adv = BTreeSet::new();
            for sid in std::mem::take(&mut staged.staged_seq_locally_advanced) {
                new_locally_adv.insert(sid.remap_staged(base_s).ok_or_else(overflow)?);
            }
            staged.staged_seq_locally_advanced = new_locally_adv;
            for t in &mut staged.validated_fk_parents {
                *t = t.remap_staged(base_t).ok_or_else(overflow)?;
            }
        }

        // 2. Remap `TxnMutableState` DML & blob structures (in-memory and spilled).
        self.state
            .overlay
            .remap_staged_tables(base_t)
            .ok_or_else(overflow)?;

        let mut new_preimages = BTreeMap::new();
        for ((t, r), row) in std::mem::take(&mut self.state.delete_preimages) {
            new_preimages.insert((t.remap_staged(base_t).ok_or_else(overflow)?, r), row);
        }
        self.state.delete_preimages = new_preimages;

        let mut new_own_keys = FxMap::with_capacity(self.state.own_keys.len());
        for (t, keys) in std::mem::take(&mut self.state.own_keys) {
            new_own_keys.insert(t.remap_staged(base_t).ok_or_else(overflow)?, keys);
        }
        self.state.own_keys = new_own_keys;

        self.state
            .indexes
            .remap_staged_ids(base_t, base_i)
            .ok_or_else(overflow)?;

        let mut new_key_refs = BTreeSet::new();
        for (t, i, k) in std::mem::take(&mut self.state.key_refs) {
            new_key_refs.insert((
                t.remap_staged(base_t).ok_or_else(overflow)?,
                i.remap_staged(base_i).ok_or_else(overflow)?,
                k,
            ));
        }
        self.state.key_refs = new_key_refs;

        let mut new_ref_counts = FxMap::with_capacity(self.state.key_ref_counts.len());
        for ((t, i), cnt) in std::mem::take(&mut self.state.key_ref_counts) {
            new_ref_counts.insert(
                (
                    t.remap_staged(base_t).ok_or_else(overflow)?,
                    i.remap_staged(base_i).ok_or_else(overflow)?,
                ),
                cnt,
            );
        }
        self.state.key_ref_counts = new_ref_counts;

        let mut new_ref_overflow = BTreeSet::new();
        for (t, i) in std::mem::take(&mut self.state.key_ref_overflow) {
            new_ref_overflow.insert((
                t.remap_staged(base_t).ok_or_else(overflow)?,
                i.remap_staged(base_i).ok_or_else(overflow)?,
            ));
        }
        self.state.key_ref_overflow = new_ref_overflow;

        if let Some(blobs) = self.state.staged_blobs.as_mut() {
            blobs.remap_staged_tables(base_t).ok_or_else(overflow)?;
        }

        Ok(())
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

    /// Discards all uncommitted writes (in-memory and spilled), `own_keys`, and `indexes`
    /// buffered for `table` in bounded batches via undo-logged removals so `ROLLBACK TO
    /// SAVEPOINT` restores them cleanly (`ADR-0060`, `ADR-0081`).
    pub(super) fn discard_uncommitted_table_writes(&mut self, table: TableId) -> Result<()> {
        if !self.state.overlay.has_table(table) {
            return Ok(());
        }
        const BATCH: usize = 1024;
        let def = self.def_of(table)?.clone();
        let record_undo = !self.state.savepoints.is_empty();
        let mut cursor = RowId::new(0);
        loop {
            let mut batch: Vec<(RowId, Option<Key>)> = Vec::with_capacity(BATCH.min(64));
            {
                let mut iter = self.state.overlay.table_iter_from(table, cursor)?;
                while batch.len() < BATCH {
                    let Some((rid, op)) = iter.next_entry()? else {
                        break;
                    };
                    let key = match op.as_ref() {
                        WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => {
                            def.key_of(r)
                        }
                        WriteOp::Delete(..) | WriteOp::Cancelled => None,
                    };
                    batch.push((rid, key));
                }
            }
            if batch.is_empty() {
                break;
            }
            let last_rid = batch.last().expect("non-empty batch").0;
            for (rid, key) in batch {
                self.remove_write_and_own_key(table, rid, key.as_ref())?;
                self.state.indexes.forget_with_undo(table, rid, record_undo);
            }
            match last_rid.sequence.checked_add(1) {
                Some(next_seq) => cursor = RowId::new(next_seq),
                None => break,
            }
        }
        Ok(())
    }

    pub(super) fn ensure_staged_ddl(&mut self) -> Result<&mut StagedCatalog> {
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
            let e_end = overlay
                .catalog
                .enums
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.enums.truncate(e_end);
            let c_end = overlay
                .catalog
                .comments
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.comments.truncate(c_end);
            let f_end = overlay
                .catalog
                .dml_fences
                .partition_point(|e| e.version <= base_version);
            overlay.catalog.dml_fences.truncate(f_end);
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
            let base_sequence_count = overlay
                .catalog
                .sequences
                .iter()
                .map(|e| e.id.get().saturating_add(1))
                .max()
                .unwrap_or(0);
            let base_enum_count = overlay
                .catalog
                .enums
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
                base_sequence_count,
                next_table_id: TableId::STAGED_ID_BIT,
                next_index_id: IndexId::STAGED_ID_BIT,
                next_sequence_id: rizzdb_core::SequenceId::STAGED_ID_BIT,
                next_enum_id: base_enum_count,
                ops: Vec::new(),
                created_tables: BTreeSet::new(),
                unique_index_tables: BTreeSet::new(),
                staged_unique_existing: FxMap::new(),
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
                staged_seq_restarted: BTreeSet::new(),
                staged_seq_seeded_ver: BTreeMap::new(),
                staged_seq_locally_advanced: BTreeSet::new(),
                validated_fk_parents: Vec::new(),
            }));
        }
        Ok(self
            .state
            .staged_ddl
            .as_deref_mut()
            .expect("initialized above"))
    }

    pub(super) fn check_staged_ddl_op_limit(&self) -> Result<()> {
        if let Some(s) = self.state.staged_ddl.as_deref() {
            s.check_op_limit()?;
        }
        Ok(())
    }

    pub(super) fn capture_ddl_mark(&self) -> DdlUndoMark {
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
            enums_len: s.overlay.catalog.enums.len(),
            comments_len: s.overlay.catalog.comments.len(),
            dml_fences_len: s.overlay.catalog.dml_fences.len(),
            lifecycle_len: s.overlay.catalog.lifecycle.len(),
            ops_len: s.ops.len(),
            validated_fk_parents_len: s.validated_fk_parents.len(),
            version: s.version,
            next_table_id: s.next_table_id,
            next_index_id: s.next_index_id,
            next_sequence_id: s.next_sequence_id,
            next_enum_id: s.next_enum_id,
            added_created_tables: Vec::new(),
            added_unique_table: None,
            added_unique_index: None,
            attached_ephemeral_index: None,
            removed_seq_overrides: Vec::new(),
            added_restarted_seq: None,
            prev_seq_seeded_ver: None,
            added_locally_advanced_seq: Vec::new(),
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
        s.overlay.catalog.enums.truncate(mark.enums_len);
        s.overlay.catalog.comments.truncate(mark.comments_len);
        s.overlay.catalog.dml_fences.truncate(mark.dml_fences_len);
        s.overlay.catalog.lifecycle.truncate(mark.lifecycle_len);
        if mark.ops_len < s.ops.len() {
            let mut guard = s
                .staged_seq_overrides
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for op in &s.ops[mark.ops_len..] {
                if let CatalogChange::CreateSequence(d) | CatalogChange::AlterSequence(d) = op {
                    guard.remove(&d.name);
                }
            }
        }
        s.ops.truncate(mark.ops_len);
        s.validated_fk_parents
            .truncate(mark.validated_fk_parents_len);
        s.version = mark.version;
        let prev_next_table = mark.next_table_id;
        let prev_next_index = mark.next_index_id;
        s.next_table_id = prev_next_table;
        s.next_index_id = prev_next_index;
        s.next_sequence_id = mark.next_sequence_id;
        s.next_enum_id = mark.next_enum_id;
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
        if let Some(sid) = mark.added_restarted_seq {
            s.staged_seq_restarted.remove(&sid);
        }
        for sid in mark.added_locally_advanced_seq {
            s.staged_seq_locally_advanced.remove(&sid);
        }
        if let Some((sid, prev_ver)) = mark.prev_seq_seeded_ver {
            match prev_ver {
                Some(v) => {
                    s.staged_seq_seeded_ver.insert(sid, v);
                }
                None => {
                    s.staged_seq_seeded_ver.remove(&sid);
                }
            }
        }
        if s.ops.is_empty() {
            self.state.staged_ddl = None;
        }
        // Defense in depth: strip any staged entries >= rolled-back cursors from key_ref_overflow.
        self.state.key_ref_overflow.retain(|(t, idx)| {
            (!t.is_staged() || t.get() < prev_next_table)
                && (!idx.is_staged() || idx.get() < prev_next_index)
        });
    }
}

/// Folds transaction-local `staged_seq_overrides` into `commit_ops` and rebases non-restarted
/// `AlterSequence` ops onto any committed non-transactional `nextval`/`setval` advances that
/// landed after the sequence was staged (`commit.rs` and `commit_chunked.rs` single authority).
pub(super) fn finalize_staged_sequence_ops(
    staged: &StagedCatalog,
    catalog: &crate::catalog::Catalog,
    commit_ops: &mut [CatalogChange],
) -> Result<()> {
    let mut local_override_ids: BTreeSet<rizzdb_core::SequenceId> = BTreeSet::new();
    if let Ok(overrides) = staged.staged_seq_overrides.lock() {
        for (key, updated_def) in overrides.iter() {
            local_override_ids.insert(updated_def.id);
            for op in commit_ops.iter_mut().rev() {
                match op {
                    CatalogChange::CreateSequence(d) | CatalogChange::AlterSequence(d)
                        if d.name == *key =>
                    {
                        *d = updated_def.clone();
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    let latest_ver = catalog.latest_catalog_version();
    if latest_ver == staged.base_version {
        return Ok(());
    }
    // Unconditional conflict check: if this transaction locally advanced an existing committed
    // sequence (via `staged_seq_overrides`, even if later absorbed by `ALTER`, `RESTART`,
    // `TRUNCATE RESTART IDENTITY`, `DROP SEQUENCE`, or `DROP TABLE`) AND a concurrent session
    // also committed a `value_only` advance since this sequence was staged, abort with 40001 so
    // both transactions never commit having observed duplicate `nextval` outputs.
    for sid in local_override_ids
        .iter()
        .chain(staged.staged_seq_locally_advanced.iter())
    {
        let since = staged
            .staged_seq_seeded_ver
            .get(sid)
            .copied()
            .unwrap_or(staged.base_version);
        if catalog.sequence_had_value_only_advance_since(*sid, since) {
            return Err(Error::WriteConflict {
                table: TableId::new(0),
                target: rizzdb_core::ConflictTarget::Row(RowId::new(0)),
            });
        }
    }
    for op in commit_ops.iter_mut() {
        let CatalogChange::AlterSequence(def) = op else {
            continue;
        };
        if staged.staged_seq_restarted.contains(&def.id) {
            continue;
        }
        let since = staged
            .staged_seq_seeded_ver
            .get(&def.id)
            .copied()
            .unwrap_or(staged.base_version);
        if !catalog.sequence_had_value_only_advance_since(def.id, since) {
            continue;
        }
        if let Some(live) = catalog.sequence_by_id(latest_ver, def.id) {
            def.last_value = live.last_value;
            def.is_called = live.is_called;
            if def.validate().is_err() {
                return Err(Error::WriteConflict {
                    table: TableId::new(0),
                    target: rizzdb_core::ConflictTarget::Row(RowId::new(0)),
                });
            }
        }
    }
    Ok(())
}
