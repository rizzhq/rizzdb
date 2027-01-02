//! The catalog history and the table registry as one immutable snapshot.
//!
//! The engine publishes the current [`CatalogSnapshot`] through a root cell
//! (`LockClass::Catalog`, rank `ROOT`, O(1) holds). Only DDL (in a drained commit section) and
//! engine construction replace it, as a whole: DDL clones the catalog vectors and shares every
//! existing `Arc<Table>`. The orders are the protocol:
//!
//! - DDL writer (drained commit section): the section's copy and the cell take the next
//!   snapshot → `schema_changed`, the commit stream and the history → `visible_ts` (Release);
//! - reader (`Txn::begin`): `visible_ts` (Acquire) → the snapshot, kept for the transaction's
//!   life. A reader that saw `visible_ts ≥ T` loads a snapshot with every DDL at or below `T`;
//!   a newer snapshot is harmless (entries carry `commit_ts` and the catalog version, and
//!   lookups go by version).

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    CatalogVersion, Error, IndexDef, IndexId, Result, Row, TableDef, TableId, Timestamp,
};
use rizzdb_log::CommitRecord;
#[cfg(all(test, loom))]
use rizzdb_log::RowMutation;
use rizzdb_log::recovery::OwnedPrev;

use crate::authority::{Applied, Prev};
use crate::table::Table;
use rizzdb_sync::cell::RootCell;
use rizzdb_sync::locks::LockStats;
use rizzdb_sync::sync::{AtomicU64, Ordering};

/// One DDL step.
#[derive(Clone, Debug)]
pub(crate) struct CatalogEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    /// Shared: every reader of the definition holds it without copying it.
    pub def: Arc<TableDef>,
}

/// One `create_index` step.
#[derive(Clone, Debug)]
pub(crate) struct IndexEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub def: IndexDef,
}

/// A lifecycle change to an existing index or table (docs/internals/indexes-and-segments.md).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lifecycle {
    /// An ordered index became readable.
    IndexReady(IndexId),
    /// An ordered index build permanently failed; its tree is detached while its definition stays
    /// until dropped.
    IndexFailed(IndexId, Arc<str>),
    /// An index (either kind) was dropped.
    DropIndex(IndexId),
    /// A table was dropped.
    DropTable(TableId),
    /// A user-defined `ENUM` type was dropped (`docs/internals/sql-and-types.md`).
    DropEnum(rizzdb_core::EnumTypeId),
}

/// One `IndexReady`, `IndexFailed`, `DropIndex`, `DropTable`, or `DropEnum` step.
#[derive(Clone, Debug)]
pub(crate) struct LifecycleEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub change: Lifecycle,
}

pub use rizzdb_store::stats::{GcStats, PruneStep};

/// One `CREATE [OR REPLACE] VIEW` (`Some`) or `DROP VIEW` (`None`) step.
#[derive(Clone, Debug)]
pub(crate) struct ViewEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    /// Structured view name `(schema, name)`.
    pub key: rizzdb_core::ObjectName,
    /// `Some(def)` on create/replace; `None` on drop.
    pub def: Option<Arc<rizzdb_core::ViewDef>>,
}

/// One schema create or drop step in the catalog history.
#[derive(Clone, Debug)]
pub(crate) struct SchemaEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    /// Exact-case schema name.
    pub key: Arc<str>,
    /// `true` on `CREATE SCHEMA`; `false` on `DROP SCHEMA`.
    pub live: bool,
}

/// One sequence create, alter/advance, or drop step in the catalog history.
#[derive(Clone, Debug)]
pub(crate) struct SequenceEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    /// Stable monotonic sequence identifier (`SequenceId`).
    pub id: rizzdb_core::SequenceId,
    /// Structured sequence name `(schema, name)`.
    pub key: rizzdb_core::ObjectName,
    /// `Some(def)` on create/alter/advance; `None` on drop.
    pub def: Option<Arc<rizzdb_core::SequenceDef>>,
    /// `true` when produced by a non-transactional `nextval`/`setval` advance (so unrelated
    /// transactional DDL commits do not raise a spurious catalog-version conflict).
    pub value_only: bool,
}

/// One user-defined `ENUM` create or alter step in the catalog history (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug)]
pub(crate) struct EnumEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    /// Immutable snapshot of the enum definition at `version`.
    pub def: Arc<rizzdb_core::EnumDef>,
}

/// One `COMMENT ON` step in the catalog history (`docs/internals/mvcc-and-transactions.md`).
#[derive(Clone, Debug)]
pub(crate) struct CommentEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub target: rizzdb_core::CommentTarget,
    pub comment: Option<Arc<str>>,
}

/// Capability token proving that a [`TableId`] refers to a committed engine table
/// (never a transaction-private staged `TableId` carrying [`TableId::STAGED_ID_BIT`]).
///
/// Global engine structures (`EngineInner::table`, `RowLockTable`, `ConflictTable`) accept
/// `CommittedTableId` so uncommitted speculative DDL tables cannot alias committed tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CommittedTableId(TableId);

impl CommittedTableId {
    /// Committed table 0 (convenience constant for tests).
    #[cfg(test)]
    pub(crate) const ZERO: Self = Self(TableId::ZERO);

    /// Wraps `id` if it belongs to the committed table namespace (neither staged nor
    /// [`rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL`]).
    #[inline]
    pub(crate) const fn try_new(id: TableId) -> Option<Self> {
        if id.is_staged()
            || id.get() == rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL.get()
        {
            None
        } else {
            Some(Self(id))
        }
    }

    /// Asserts that `id` is a committed table ID and wraps it.
    #[inline]
    pub(crate) fn assert_committed(id: TableId) -> Self {
        Self::try_new(id).expect("staged TableId escaped into committed engine structure")
    }

    /// Unwraps the underlying committed [`TableId`].
    #[inline]
    pub(crate) const fn raw(self) -> TableId {
        self.0
    }
}

/// One DML constraint/FK fence installed on a table at `version` (`ADR-0017`, `ADR-0060`).
///
/// Concurrent DML transactions (including `DELETE`s) whose snapshot catalog version predates
/// `version` must abort with `Error::SchemaChanged`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DmlFenceEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub table: TableId,
}

/// The catalog history: every DDL step with its commit timestamp and catalog version.
#[derive(Clone, Debug, Default)]
pub(crate) struct Catalog {
    /// Table DDL, ascending catalog version (versions are shared with `indexes`, `views`,
    /// `schemas`, `sequences`, `enums`, `comments`, `dml_fences`, and `lifecycle`).
    pub tables: Vec<CatalogEntry>,
    /// Index DDL, ascending catalog version.
    pub indexes: Vec<IndexEntry>,
    /// View DDL, ascending catalog version.
    pub views: Vec<ViewEntry>,
    /// Schema DDL, ascending catalog version.
    pub schemas: Vec<SchemaEntry>,
    /// Sequence DDL and durable advances, ascending catalog version.
    pub sequences: Vec<SequenceEntry>,
    /// User-defined `ENUM` DDL, ascending catalog version (`docs/internals/sql-and-types.md`).
    pub enums: Vec<EnumEntry>,
    /// Object comments (`COMMENT ON`), ascending catalog version (`docs/internals/mvcc-and-transactions.md`).
    pub comments: Vec<CommentEntry>,
    /// Constraint/FK DML fences installed on tables, ascending catalog version (`ADR-0017`).
    pub dml_fences: Vec<DmlFenceEntry>,
    /// Readiness, failures and drops, ascending catalog version.
    pub lifecycle: Vec<LifecycleEntry>,
}

/// The catalog and every table as one snapshot: immutable once
/// published, replaced as a whole by DDL. Tables are never dropped, so a table's `Arc<Table>`
/// is the same in every snapshot that has it.
#[derive(Clone, Debug, Default)]
pub(crate) struct CatalogSnapshot {
    pub catalog: Catalog,
    pub tables: BTreeMap<TableId, Arc<Table>>,
}

impl Catalog {
    pub fn catalog_version_at(&self, ts: Timestamp) -> CatalogVersion {
        let tables = self
            .tables
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let indexes = self
            .indexes
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let views = self
            .views
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let schemas = self
            .schemas
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let sequences = self
            .sequences
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let enums = self
            .enums
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let comments = self
            .comments
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let lifecycle = self
            .lifecycle
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        tables
            .chain(indexes)
            .chain(views)
            .chain(schemas)
            .chain(sequences)
            .chain(enums)
            .chain(comments)
            .chain(lifecycle)
            .max()
            .unwrap_or(CatalogVersion::ZERO)
    }

    pub fn latest_catalog_version(&self) -> CatalogVersion {
        let t = self.tables.last().map(|e| e.version);
        let i = self.indexes.last().map(|e| e.version);
        let v = self.views.last().map(|e| e.version);
        let sc = self.schemas.last().map(|e| e.version);
        let sq = self.sequences.last().map(|e| e.version);
        let en = self.enums.last().map(|e| e.version);
        let cm = self.comments.last().map(|e| e.version);
        let l = self.lifecycle.last().map(|e| e.version);
        t.max(i)
            .max(v)
            .max(sc)
            .max(sq)
            .max(en)
            .max(cm)
            .max(l)
            .unwrap_or(CatalogVersion::ZERO)
    }

    /// Returns `true` when every catalog entry with `version > base` is a value-only sequence
    /// advance (`nextval` / `setval`), meaning no structural DDL committed after `base`.
    pub fn only_sequence_advances_since(&self, base: CatalogVersion) -> bool {
        let structural_after = |v: Option<CatalogVersion>| v.is_some_and(|ver| ver > base);
        if structural_after(self.tables.last().map(|e| e.version))
            || structural_after(self.indexes.last().map(|e| e.version))
            || structural_after(self.views.last().map(|e| e.version))
            || structural_after(self.schemas.last().map(|e| e.version))
            || structural_after(self.enums.last().map(|e| e.version))
            || structural_after(self.comments.last().map(|e| e.version))
            || structural_after(self.lifecycle.last().map(|e| e.version))
        {
            return false;
        }
        self.sequences
            .iter()
            .rev()
            .take_while(|e| e.version > base)
            .all(|e| e.value_only)
    }

    /// Returns `true` if sequence `id` received a committed value-only advance (`nextval` /
    /// `setval`) strictly after catalog version `since`.
    pub fn sequence_had_value_only_advance_since(
        &self,
        id: rizzdb_core::SequenceId,
        since: CatalogVersion,
    ) -> bool {
        self.sequences
            .iter()
            .rev()
            .take_while(|e| e.version > since)
            .any(|e| e.id == id && e.value_only)
    }

    /// Records a user-defined `ENUM` create or alter step (`docs/internals/sql-and-types.md`).
    pub fn add_enum(&mut self, entry: EnumEntry) {
        self.enums.push(entry);
    }

    /// Whether enum `id` is dropped at or below `version`.
    pub fn enum_dropped(&self, version: CatalogVersion, id: rizzdb_core::EnumTypeId) -> bool {
        self.happened(version, &Lifecycle::DropEnum(id)).is_some()
    }

    /// Returns the newest live definition of enum `id` at or below `version`, if live.
    pub fn enum_def(
        &self,
        version: CatalogVersion,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<&Arc<rizzdb_core::EnumDef>> {
        if self.enum_dropped(version, id) {
            return None;
        }
        let n = self.enums.partition_point(|e| e.version <= version);
        self.enums[..n]
            .iter()
            .rev()
            .find(|e| e.def.id == id)
            .map(|e| &e.def)
    }

    /// Returns the live enum with structured name `name` at `version`.
    pub fn enum_by_name(
        &self,
        version: CatalogVersion,
        name: &rizzdb_core::ObjectName,
    ) -> Option<&Arc<rizzdb_core::EnumDef>> {
        let n = self.enums.partition_point(|e| e.version <= version);
        let mut latest_by_id: BTreeMap<rizzdb_core::EnumTypeId, &Arc<rizzdb_core::EnumDef>> =
            BTreeMap::new();
        for e in &self.enums[..n] {
            latest_by_id.insert(e.def.id, &e.def);
        }
        latest_by_id.into_iter().find_map(|(id, def)| {
            (!self.enum_dropped(version, id) && def.name == *name).then_some(def)
        })
    }

    /// Returns all live enums at `version`, ordered by `EnumTypeId`.
    pub fn live_enums(&self, version: CatalogVersion) -> Vec<Arc<rizzdb_core::EnumDef>> {
        let n = self.enums.partition_point(|e| e.version <= version);
        let mut latest: BTreeMap<rizzdb_core::EnumTypeId, &Arc<rizzdb_core::EnumDef>> =
            BTreeMap::new();
        for e in &self.enums[..n] {
            latest.insert(e.def.id, &e.def);
        }
        latest
            .into_iter()
            .filter(|&(id, _)| !self.enum_dropped(version, id))
            .map(|(_, def)| Arc::clone(def))
            .collect()
    }

    /// Records a view creation, replacement, or drop.
    pub fn add_view(&mut self, entry: ViewEntry) {
        self.views.push(entry);
    }

    /// Returns the live view named `name` at `version`, if any.
    pub fn view_by_name(
        &self,
        version: CatalogVersion,
        name: &rizzdb_core::ObjectName,
    ) -> Option<&Arc<rizzdb_core::ViewDef>> {
        self.views
            .iter()
            .take_while(|e| e.version <= version)
            .filter(|e| e.key == *name)
            .last()
            .and_then(|e| e.def.as_ref())
    }

    /// Returns all live views at `version`, ordered by structured view name.
    pub fn live_views(&self, version: CatalogVersion) -> Vec<Arc<rizzdb_core::ViewDef>> {
        let mut live: BTreeMap<&rizzdb_core::ObjectName, &Arc<rizzdb_core::ViewDef>> =
            BTreeMap::new();
        for e in self.views.iter().take_while(|e| e.version <= version) {
            match &e.def {
                Some(def) => {
                    live.insert(&e.key, def);
                }
                None => {
                    live.remove(&e.key);
                }
            }
        }
        live.into_values().cloned().collect()
    }

    /// Records a schema creation or drop.
    pub fn add_schema(&mut self, entry: SchemaEntry) {
        self.schemas.push(entry);
    }

    /// Whether user schema `name` (exact-case) is live at `version`.
    /// Note: `"public"` is always implicitly live.
    pub fn schema_exists(&self, version: CatalogVersion, name: &str) -> bool {
        if name == "public" {
            return true;
        }
        self.schemas
            .iter()
            .take_while(|e| e.version <= version)
            .filter(|e| e.key.as_ref() == name)
            .last()
            .is_some_and(|e| e.live)
    }

    /// Returns all live user-created schema names (exact-case, excluding implicit `"public"`)
    /// at `version`, in lexicographical order.
    pub fn live_schemas(&self, version: CatalogVersion) -> Vec<String> {
        let mut live: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for e in self.schemas.iter().take_while(|e| e.version <= version) {
            if e.live {
                live.insert(e.key.as_ref());
            } else {
                live.remove(e.key.as_ref());
            }
        }
        live.into_iter().map(str::to_owned).collect()
    }

    /// Records a sequence creation, alteration/advance, or drop.
    pub fn add_sequence(&mut self, entry: SequenceEntry) {
        self.sequences.push(entry);
    }

    /// Returns the live sequence named `name` at `version`, if any.
    pub fn sequence_by_name(
        &self,
        version: CatalogVersion,
        name: &rizzdb_core::ObjectName,
    ) -> Option<&Arc<rizzdb_core::SequenceDef>> {
        self.sequences
            .iter()
            .take_while(|e| e.version <= version)
            .filter(|e| e.key == *name)
            .last()
            .and_then(|e| e.def.as_ref())
    }

    /// Returns the live sequence with stable [`rizzdb_core::SequenceId`] `id` at `version`, if any.
    pub fn sequence_by_id(
        &self,
        version: CatalogVersion,
        id: rizzdb_core::SequenceId,
    ) -> Option<&Arc<rizzdb_core::SequenceDef>> {
        let n = self.sequences.partition_point(|e| e.version <= version);
        self.sequences[..n]
            .iter()
            .rev()
            .find(|e| e.id == id)
            .and_then(|e| e.def.as_ref())
    }

    /// Returns all live sequences at `version`, ordered by structured sequence name.
    pub fn live_sequences(&self, version: CatalogVersion) -> Vec<Arc<rizzdb_core::SequenceDef>> {
        let mut live: BTreeMap<&rizzdb_core::ObjectName, &Arc<rizzdb_core::SequenceDef>> =
            BTreeMap::new();
        for e in self.sequences.iter().take_while(|e| e.version <= version) {
            match &e.def {
                Some(def) => {
                    live.insert(&e.key, def);
                }
                None => {
                    live.remove(&e.key);
                }
            }
        }
        live.into_values().cloned().collect()
    }

    /// Records a readiness, failure or drop.
    pub fn add_lifecycle(&mut self, entry: LifecycleEntry) {
        self.lifecycle.push(entry);
    }

    /// Records a DML constraint/FK fence on `entry.table` at `entry.version` (`ADR-0017`).
    pub fn add_dml_fence(&mut self, entry: DmlFenceEntry) {
        self.dml_fences.push(entry);
    }

    /// Highest catalog version `<= up_to` at which a constraint/FK DML fence was installed on
    /// `table` (`CatalogVersion::ZERO` when none exists).
    pub fn table_dml_fence_version(&self, up_to: CatalogVersion, table: TableId) -> CatalogVersion {
        let end = self.dml_fences.partition_point(|e| e.version <= up_to);
        self.dml_fences[..end]
            .iter()
            .rev()
            .find(|e| e.table == table)
            .map_or(CatalogVersion::ZERO, |e| e.version)
    }

    /// Remaps every staged [`TableId`], [`IndexId`], and [`rizzdb_core::SequenceId`] stored inside
    /// `self` to its dense committed ID at the start of `commit_with_ddl` (`ADR-0060`).
    pub fn remap_staged_ids(
        &mut self,
        base_table_count: u32,
        base_index_count: u32,
        base_sequence_count: u32,
    ) -> Option<()> {
        for entry in &mut self.tables {
            let needs_seq_remap = entry.def.constraints.default_exprs.values().any(|e| {
                let mut seqs = std::collections::BTreeSet::new();
                e.collect_sequences(&mut seqs);
                seqs.iter().any(|s| s.is_staged())
            }) || entry.def.constraints.checks.iter().any(|ck| {
                let mut seqs = std::collections::BTreeSet::new();
                ck.expr.collect_sequences(&mut seqs);
                seqs.iter().any(|s| s.is_staged())
            });
            if entry.def.id.is_staged()
                || entry.def.primary_key_index.is_some_and(IndexId::is_staged)
                || entry
                    .def
                    .constraints
                    .foreign_keys
                    .iter()
                    .any(|fk| fk.parent_table.is_staged())
                || needs_seq_remap
            {
                let mut def = (*entry.def).clone();
                def.remap_staged_ids(base_table_count, base_index_count, base_sequence_count)?;
                entry.def = Arc::new(def);
            }
        }
        for entry in &mut self.indexes {
            entry
                .def
                .remap_staged_ids(base_table_count, base_index_count)?;
        }
        for entry in &mut self.views {
            if let Some(def) = &mut entry.def
                && def.deps.iter().any(|dep| {
                    matches!(
                        dep,
                        rizzdb_core::ViewDep::Table { table_id, .. } if table_id.is_staged()
                    ) || matches!(
                        dep,
                        rizzdb_core::ViewDep::Sequence { id } if id.is_staged()
                    )
                })
            {
                let mut cloned = (**def).clone();
                cloned.remap_staged_ids(base_table_count, base_sequence_count)?;
                *def = Arc::new(cloned);
            }
        }
        for entry in &mut self.sequences {
            entry.id = entry.id.remap_staged(base_sequence_count)?;
            if let Some(def) = &mut entry.def
                && (def.id.is_staged() || def.owned_by_id.is_some_and(|(t, _)| t.is_staged()))
            {
                let mut cloned = (**def).clone();
                cloned.remap_staged_ids(base_table_count, base_sequence_count)?;
                *def = Arc::new(cloned);
            }
        }
        for entry in &mut self.comments {
            entry
                .target
                .remap_staged_ids(base_table_count, base_index_count)?;
        }
        for entry in &mut self.dml_fences {
            entry.table = entry.table.remap_staged(base_table_count)?;
        }
        for entry in &mut self.lifecycle {
            match &mut entry.change {
                Lifecycle::IndexReady(idx)
                | Lifecycle::IndexFailed(idx, _)
                | Lifecycle::DropIndex(idx) => {
                    *idx = idx.remap_staged(base_index_count)?;
                }
                Lifecycle::DropTable(t) => {
                    *t = t.remap_staged(base_table_count)?;
                }
                Lifecycle::DropEnum(_) => {}
            }
        }
        Some(())
    }

    /// Whether `change` happened at or below `version`.
    fn happened(&self, version: CatalogVersion, change: &Lifecycle) -> Option<&LifecycleEntry> {
        self.lifecycle
            .iter()
            .take_while(|e| e.version <= version)
            .find(|e| &e.change == change)
    }

    /// Table `table`'s ordered indexes at `version` that are neither dropped nor durably failed
    /// there, in id order.
    pub fn ordered_indexes_of(&self, version: CatalogVersion, table: TableId) -> Vec<&IndexDef> {
        let mut latest = std::collections::BTreeMap::new();
        for e in self.indexes.iter().take_while(|e| e.version <= version) {
            if e.def.table == table
                && e.def.is_ordered()
                && !self.index_dropped(version, e.def.id)
                && self.index_failed(version, e.def.id).is_none()
            {
                latest.insert(e.def.id, &e.def);
            }
        }
        latest.into_values().collect()
    }

    /// Table `table`'s live (not dropped) indexes at `version` (newest definition per
    /// [`IndexId`]), in id order.
    pub fn indexes_of(&self, version: CatalogVersion, table: TableId) -> Vec<&IndexDef> {
        let mut latest = std::collections::BTreeMap::new();
        for e in self.indexes.iter().take_while(|e| e.version <= version) {
            if e.def.table == table && !self.index_dropped(version, e.def.id) {
                latest.insert(e.def.id, &e.def);
            }
        }
        latest.into_values().collect()
    }

    /// The catalog version of table `table`'s last `CreateIndex`, `IndexFailed` or `DropIndex` of
    /// an ordered index at or below `version` (`ZERO` if none; ADR-0029 decision 5).
    /// A write whose snapshot's value is below the latest one is refused (`SchemaChanged`).
    pub fn index_version(&self, version: CatalogVersion, table: TableId) -> CatalogVersion {
        let ordered_of_table = |i: IndexId| {
            self.indexes
                .iter()
                .any(|e| e.def.id == i && e.def.table == table && e.def.is_ordered())
        };
        let mut first_seen = std::collections::BTreeSet::new();
        let created = self
            .indexes
            .iter()
            .take_while(|e| e.version <= version)
            .filter(|e| e.def.table == table && e.def.is_ordered() && first_seen.insert(e.def.id))
            .map(|e| e.version);
        let detached = self
            .lifecycle
            .iter()
            .take_while(|e| e.version <= version)
            .filter(|e| {
                matches!(
                    e.change,
                    Lifecycle::DropIndex(i) | Lifecycle::IndexFailed(i, _) if ordered_of_table(i)
                )
            })
            .map(|e| e.version);
        created
            .chain(detached)
            .max()
            .unwrap_or(CatalogVersion::ZERO)
    }

    /// Whether index `index` is dropped at or below `version`.
    pub fn index_dropped(&self, version: CatalogVersion, index: IndexId) -> bool {
        self.happened(version, &Lifecycle::DropIndex(index))
            .is_some()
    }

    /// The commit timestamp and reason at which ordered index `index` permanently failed, if it
    /// did at or below `version` (docs/internals/indexes-and-segments.md).
    pub fn index_failed(
        &self,
        version: CatalogVersion,
        index: IndexId,
    ) -> Option<(Timestamp, &str)> {
        self.lifecycle
            .iter()
            .take_while(|e| e.version <= version)
            .find_map(|e| match &e.change {
                Lifecycle::IndexFailed(i, reason) if *i == index => {
                    Some((e.commit_ts, reason.as_ref()))
                }
                _ => None,
            })
    }

    /// The commit timestamp at which ordered index `index` became readable, if it did at or
    /// below `version`.
    pub fn index_ready(&self, version: CatalogVersion, index: IndexId) -> Option<Timestamp> {
        self.happened(version, &Lifecycle::IndexReady(index))
            .map(|e| e.commit_ts)
    }

    pub fn index_def(&self, version: CatalogVersion, index: IndexId) -> Result<&IndexDef> {
        let n = self.indexes.partition_point(|e| e.version <= version);
        self.indexes[..n]
            .iter()
            .rev()
            .map(|e| &e.def)
            .find(|d| d.id == index)
            .ok_or(Error::UnknownIndex { index })
    }

    pub fn index_by_name(
        &self,
        version: CatalogVersion,
        schema: &str,
        name: &str,
    ) -> Option<IndexId> {
        let n = self.indexes.partition_point(|e| e.version <= version);
        self.indexes[..n]
            .iter()
            .rev()
            .find(|e| {
                e.def.name == name
                    && !self.index_dropped(version, e.def.id)
                    && self
                        .index_def(version, e.def.id)
                        .is_ok_and(|cur| cur.name == name)
                    && self
                        .table_def(version, e.def.table)
                        .is_ok_and(|t| t.name.schema() == schema)
            })
            .map(|e| e.def.id)
    }

    /// Adds an index definition created at `commit_ts`.
    pub fn add_index(&mut self, entry: IndexEntry) {
        self.indexes.push(entry);
    }

    /// Whether table `table` is dropped at or below `version`.
    pub fn table_dropped(&self, version: CatalogVersion, table: TableId) -> bool {
        self.happened(version, &Lifecycle::DropTable(table))
            .is_some()
    }

    /// All live (not dropped) indexes belonging to `table` at `version`.
    pub fn live_indexes_of(&self, version: CatalogVersion, table: TableId) -> Vec<IndexId> {
        let mut seen = std::collections::BTreeSet::new();
        for e in self.indexes.iter().take_while(|e| e.version <= version) {
            if e.def.table == table && !self.index_dropped(version, e.def.id) {
                seen.insert(e.def.id);
            }
        }
        seen.into_iter().collect()
    }

    /// Table `table`'s newest definition at or below `version` (a table has one
    /// entry per definition). Returns `UnknownTable` if the table is dropped at `version`.
    pub fn table_def(&self, version: CatalogVersion, table: TableId) -> Result<&TableDef> {
        self.table_def_shared(version, table).map(|d| &**d)
    }

    /// [`Catalog::table_def`] as the shared definition.
    pub fn table_def_shared(
        &self,
        version: CatalogVersion,
        table: TableId,
    ) -> Result<&Arc<TableDef>> {
        if self.table_dropped(version, table) {
            return Err(Error::UnknownTable { table });
        }
        let n = self.tables.partition_point(|e| e.version <= version);
        self.tables[..n]
            .iter()
            .rev()
            .map(|e| &e.def)
            .find(|d| d.id == table)
            .ok_or(Error::UnknownTable { table })
    }

    /// Returns `true` if `table` is live at `to_ver` and neither its `TableDef` nor any index
    /// belonging to `table` changed in `(from_ver, to_ver]`. Unrelated DDL on other tables, views,
    /// schemas, or sequences returns `true`.
    pub fn table_schema_unchanged_since(
        &self,
        from_ver: CatalogVersion,
        to_ver: CatalogVersion,
        table: TableId,
    ) -> bool {
        if self.table_dropped(to_ver, table) {
            return false;
        }
        if from_ver == to_ver {
            return self.table_def(to_ver, table).is_ok();
        }
        if to_ver < from_ver {
            return false;
        }
        // Any TableDef evolution (ADD/DROP/RENAME COLUMN, constraint change) on `table` in
        // `(from_ver, to_ver]`.
        let t_lo = self.tables.partition_point(|e| e.version <= from_ver);
        let t_hi = self.tables.partition_point(|e| e.version <= to_ver);
        if self.tables[t_lo..t_hi].iter().any(|e| e.def.id == table) {
            return false;
        }
        // Any newly created index on `table` in `(from_ver, to_ver]`.
        let i_lo = self.indexes.partition_point(|e| e.version <= from_ver);
        let i_hi = self.indexes.partition_point(|e| e.version <= to_ver);
        if self.indexes[i_lo..i_hi]
            .iter()
            .any(|e| e.def.table == table)
        {
            return false;
        }
        // Any index lifecycle event on an index of `table` in `(from_ver, to_ver]` (`DropTable`
        // at or below `to_ver` is already rejected by `table_dropped(to_ver, table)` above).
        let l_lo = self.lifecycle.partition_point(|e| e.version <= from_ver);
        let l_hi = self.lifecycle.partition_point(|e| e.version <= to_ver);
        for lc in &self.lifecycle[l_lo..l_hi] {
            match lc.change {
                Lifecycle::IndexReady(idx)
                | Lifecycle::IndexFailed(idx, _)
                | Lifecycle::DropIndex(idx)
                    if self.indexes[..i_hi]
                        .iter()
                        .any(|e| e.def.id == idx && e.def.table == table) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        self.table_def(to_ver, table).is_ok()
    }

    /// The live table named `name` at `version` (ignores tables dropped at or below `version` and
    /// stale pre-rename entries).
    pub fn table_by_name(
        &self,
        version: CatalogVersion,
        name: &rizzdb_core::ObjectName,
    ) -> Result<TableId> {
        let n = self.tables.partition_point(|e| e.version <= version);
        self.tables[..n]
            .iter()
            .rev()
            .find(|e| {
                e.def.name == *name
                    && !self.table_dropped(version, e.def.id)
                    && self
                        .table_def(version, e.def.id)
                        .is_ok_and(|cur| cur.name == *name)
            })
            .map(|e| e.def.id)
            .ok_or_else(|| Error::UnknownTableName {
                name: name.display_sql(),
            })
    }

    /// All live (not dropped) tables' newest definitions at or below `version`, in `TableId` order.
    pub fn live_tables(&self, version: CatalogVersion) -> Vec<&TableDef> {
        let n = self.tables.partition_point(|e| e.version <= version);
        let mut latest = std::collections::BTreeMap::new();
        for e in &self.tables[..n] {
            if !self.table_dropped(version, e.def.id) {
                latest.insert(e.def.id, &*e.def);
            }
        }
        latest.into_values().collect()
    }

    /// Whether any live (not dropped) table at or below `version` satisfies `pred` without
    /// cloning [`TableDef`]s.
    pub fn any_live_table(
        &self,
        version: CatalogVersion,
        mut pred: impl FnMut(&TableDef) -> bool,
    ) -> bool {
        let n = self.tables.partition_point(|e| e.version <= version);
        if n == 0 {
            return false;
        }
        let mut seen = rizzdb_core::FxSet::default();
        for e in self.tables[..n].iter().rev() {
            if !seen.insert(e.def.id) {
                continue;
            }
            if !self.table_dropped(version, e.def.id) && pred(&e.def) {
                return true;
            }
        }
        false
    }

    /// Table `table`'s newest definition.
    #[cfg(all(test, loom))]
    pub fn latest_table_def(&self, table: TableId) -> Result<&TableDef> {
        self.table_def(CatalogVersion::new(u64::MAX), table)
    }

    /// Adds a table definition created at `entry.commit_ts`.
    ///
    /// `ColumnId` is an index into an append-only slot list (ADR-0020): a later definition of
    /// the same table only appends slots, never removes or reorders one (asserted in debug
    /// builds).
    pub fn add_table(&mut self, entry: CatalogEntry) {
        if let Some(previous) = self.tables.iter().rev().find(|e| e.def.id == entry.def.id) {
            debug_assert!(
                columns_extend(&previous.def, &entry.def),
                "table {}: a catalog append removed or reordered a column slot",
                entry.def.id
            );
        }
        self.tables.push(entry);
    }
}

/// Whether `next` keeps every column slot of `previous` in place (same type and nullability;
/// names may change) and the same primary key (ADR-0020).
pub(crate) fn columns_extend(previous: &TableDef, next: &TableDef) -> bool {
    next.columns.len() >= previous.columns.len()
        && previous
            .columns
            .iter()
            .zip(&next.columns)
            .all(|(a, b)| a.data_type == b.data_type && a.nullable == b.nullable)
        && previous.primary_key == next.primary_key
}

impl CatalogSnapshot {
    /// A table that exists in the catalog.
    ///
    /// # Panics
    ///
    /// If the table has no storage (callers resolve it in the catalog first).
    #[inline]
    pub fn table(&self, table: TableId) -> &Arc<Table> {
        self.tables
            .get(&table)
            .unwrap_or_else(|| panic!("table {table} has no storage"))
    }

    /// Adds a table and its storage (building the next snapshot, before publication).
    pub fn add_table(&mut self, entry: CatalogEntry, table: Arc<Table>) {
        debug_assert_eq!(table.id, entry.def.id, "the table's own entry");
        self.tables.insert(entry.def.id, table);
        self.catalog.add_table(entry);
    }

    /// The timestamp of the last commit that mutated `table` (0 if none since the engine
    /// started, or none replayed by its recovery).
    pub fn last_mutation(&self, table: TableId) -> Timestamp {
        self.tables
            .get(&table)
            .map_or(Timestamp::ZERO, |t| t.last_mutation())
    }

    /// **Tests:** [`apply_commit`] to the record's tables, with each mutation's `prev` read from
    /// its table at `applied_through` (what `Txn::prepare` computes from the transaction's
    /// reads).
    #[cfg(all(test, loom))]
    pub fn apply_test_commit(&self, record: &CommitRecord) {
        let prevs: Vec<Option<OwnedPrev>> = record
            .mutations
            .iter()
            .map(|m| {
                let table = &self.tables[&m.table];
                let row = table
                    .reader
                    .get(table.sink.applied_through(), m.row_id)
                    .expect("the reference authority never fails a read")?;
                let def = self
                    .catalog
                    .latest_table_def(m.table)
                    .expect("table in the catalog");
                Some(OwnedPrev {
                    len: u32::try_from(rizzdb_log::codec::row_len(&row)).expect("row fits"),
                    key: def.key_of(&row),
                    ts: Timestamp::ZERO,
                    row: None,
                })
            })
            .collect();
        let mut ids: Vec<TableId> = record.mutations.iter().map(|m| m.table).collect();
        ids.dedup();
        let tables: Vec<Arc<Table>> = ids.iter().map(|t| self.tables[t].clone()).collect();
        apply_commit(
            &tables,
            record,
            &prevs,
            &vec![None; prevs.len()],
            &vec![Vec::new(); prevs.len()],
        );
    }
}

/// Commit step 5, touched-only (docs/internals/storage-and-wal.md): the
/// record's mutations, in write-set order (sorted by `(TableId, RowId)`), are applied run by
/// run to `tables` (the tables the commit touches, in `TableId` order): exactly one
/// `ApplySink::apply` per table, none for any other table. Each touched table's
/// last-mutation timestamp is raised. `prevs[i]` is the version mutation `i` supersedes and
/// `images[i]` its after-image if it is a patch (resolved in `prepare` or replay). A
/// run whose table differs from the next handle is an engine bug (an unwind, which poisons).
pub(crate) fn apply_commit(
    tables: &[Arc<Table>],
    record: &CommitRecord,
    prevs: &[Option<OwnedPrev>],
    images: &[Option<Row>],
    deltas: &[Vec<crate::authority::IndexDelta>],
) {
    debug_assert_eq!(record.mutations.len(), prevs.len(), "one prev per mutation");
    debug_assert_eq!(
        record.mutations.len(),
        deltas.len(),
        "one delta list per mutation"
    );
    debug_assert_eq!(
        record.mutations.len(),
        images.len(),
        "one image per mutation"
    );
    debug_assert!(
        record
            .mutations
            .windows(2)
            .all(|w| (w[0].table, w[0].row_id) < (w[1].table, w[1].row_id)),
        "mutations in write-set order"
    );
    let mut handles = tables.iter();
    let mut applied: Vec<Applied<'_>> = Vec::new();
    let mut at = 0;
    for run in record.mutations.chunk_by(|a, b| a.table == b.table) {
        let table = handles.next();
        assert!(
            table.is_some_and(|t| t.id == run[0].table),
            "engine bug: the commit's mutations of table {} have no table handle",
            run[0].table
        );
        let Some(table) = table else { unreachable!() };
        applied.clear();
        applied.extend(
            run.iter()
                .zip(&prevs[at..at + run.len()])
                .zip(&images[at..at + run.len()])
                .zip(&deltas[at..at + run.len()])
                .map(|(((m, p), image), index)| {
                    let prev = p.as_ref().map(|p| Prev {
                        len: p.len,
                        key: p.key.as_ref(),
                    });
                    Applied::new(m, image.as_ref(), prev).with_index(index)
                }),
        );
        at += run.len();
        table.sink.apply(record.commit_ts, &applied);
        table.note_mutation(record.commit_ts);
    }
    assert!(
        handles.next().is_none(),
        "engine bug: a table handle without mutations"
    );
}

/// Commit steps 5–6 (the publish step, ADR-0023 decision 2.4): `apply` the commit to the
/// tables of the section's snapshot (they synchronize internally), run `before_publish` (the
/// synchronous representations and the commit-stream push), then publish `visible_ts`.
/// Readers only see versions with `commit_ts <= visible_ts`, so they never observe part of a
/// transaction, on one table or across tables, and any snapshot that can observe the commit
/// finds its record already queued.
pub(crate) fn publish(
    visible: &AtomicU64,
    commit_ts: Timestamp,
    apply: impl FnOnce(),
    before_publish: impl FnOnce(),
) {
    apply();
    before_publish();
    visible.store(commit_ts.get(), Ordering::Release);
}

/// The first step of a DDL publish, in a drained commit section: the section's copy and the
/// cell take `next`. DDL applies no table (docs/internals/storage-and-wal.md
/// decision 3). The caller then runs `schema_changed`,
/// the commit stream and the history, and publishes `visible_ts` last. A reader that loads
/// the cell before the swap gets the old snapshot, which does not have the DDL; one that loads
/// it after resolves the new entries only at a snapshot at or above `commit_ts` (they carry
/// it). Returns the previous snapshot, which the caller drops after the section is released.
#[must_use]
pub(crate) fn swap_for_ddl(
    locks: &LockStats,
    cell: &RootCell<CatalogSnapshot>,
    section_catalog: &mut rizzdb_sync::sync::Arc<CatalogSnapshot>,
    next: CatalogSnapshot,
) -> rizzdb_sync::sync::Arc<CatalogSnapshot> {
    let next = rizzdb_sync::sync::Arc::new(next);
    *section_catalog = next.clone();
    cell.swap(locks, next)
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::{ColumnDef, ColumnId, DataType};

    fn def(columns: &[(&str, DataType)]) -> TableDef {
        TableDef {
            id: TableId::ZERO,
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: columns
                .iter()
                .map(|(name, data_type)| ColumnDef {
                    name: (*name).to_owned(),
                    data_type: *data_type,
                    nullable: false,
                })
                .collect(),
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    fn entry(ts: u64, def: TableDef) -> CatalogEntry {
        CatalogEntry {
            commit_ts: Timestamp::new(ts),
            version: CatalogVersion::new(ts),
            def: Arc::new(def),
        }
    }

    /// Lifecycle entries count in the catalog versions and answer "ready / dropped at
    /// `version`".
    #[test]
    fn lifecycle_entries_are_versioned() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(
            1,
            def(&[("k", DataType::Int64), ("v", DataType::Int64)]),
        ));
        catalog.add_index(IndexEntry {
            commit_ts: Timestamp::new(2),
            version: CatalogVersion::new(2),
            def: IndexDef::bitmap(IndexId::ZERO, "i", TableId::ZERO, ColumnId::new(1)),
        });
        let at = |ts: u64, v: u64, change| LifecycleEntry {
            commit_ts: Timestamp::new(ts),
            version: CatalogVersion::new(v),
            change,
        };
        catalog.add_lifecycle(at(4, 3, Lifecycle::IndexReady(IndexId::ZERO)));
        catalog.add_lifecycle(at(6, 4, Lifecycle::DropIndex(IndexId::ZERO)));
        assert_eq!(catalog.latest_catalog_version(), CatalogVersion::new(4));
        assert_eq!(
            catalog.catalog_version_at(Timestamp::new(5)),
            CatalogVersion::new(3)
        );
        let v = CatalogVersion::new;
        assert_eq!(catalog.index_ready(v(2), IndexId::ZERO), None);
        assert_eq!(
            catalog.index_ready(v(3), IndexId::ZERO),
            Some(Timestamp::new(4))
        );
        assert!(!catalog.index_dropped(v(3), IndexId::ZERO));
        assert!(catalog.index_dropped(v(4), IndexId::ZERO));
        // The definition stays (ids are never reused).
        assert!(catalog.index_def(v(4), IndexId::ZERO).is_ok());
    }

    /// ADR-0020: appending slots (and renaming) keeps every `ColumnId`.
    #[test]
    fn column_slots_may_be_appended_and_renamed() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(1, def(&[("k", DataType::Int64)])));
        catalog.add_table(entry(
            2,
            def(&[("key", DataType::Int64), ("v", DataType::Text)]),
        ));
        assert_eq!(catalog.tables.len(), 2);
    }

    /// ADR-0020: no catalog append may reorder column slots.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "removed or reordered a column slot")]
    fn reordering_column_slots_panics_in_debug_builds() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(
            1,
            def(&[("k", DataType::Int64), ("v", DataType::Text)]),
        ));
        catalog.add_table(entry(
            2,
            def(&[
                ("k", DataType::Int64),
                ("w", DataType::Bool),
                ("v", DataType::Text),
            ]),
        ));
    }

    /// ADR-0020: no catalog append may remove a column slot.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "removed or reordered a column slot")]
    fn removing_column_slots_panics_in_debug_builds() {
        let mut catalog = Catalog::default();
        catalog.add_table(entry(
            1,
            def(&[("k", DataType::Int64), ("v", DataType::Text)]),
        ));
        catalog.add_table(entry(2, def(&[("k", DataType::Int64)])));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::reference::RefAuthority;
    use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, RowId, TxnId, Value};
    use rizzdb_log::{MutationOp, Record};
    use rizzdb_sync::locks::LockClass;

    fn one_column(t: u32) -> TableDef {
        TableDef {
            id: TableId::new(t),
            name: rizzdb_core::ObjectName::in_public(format!("t{t}")),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    /// A reference table created at `created_at`.
    fn table(def: &TableDef, created_at: u64) -> Arc<Table> {
        Arc::new(Table::new(
            def.id,
            Arc::new(RefAuthority::new(
                def.clone(),
                Timestamp::new(created_at),
                0,
                Arc::default(),
            )),
            None,
        ))
    }

    /// A snapshot with `n` one-column tables created at 1.
    fn snapshot_with_tables(n: u32) -> CatalogSnapshot {
        let mut snapshot = CatalogSnapshot::default();
        for t in 0..n {
            let def = one_column(t);
            let table = table(&def, 1);
            snapshot.add_table(
                CatalogEntry {
                    commit_ts: Timestamp::new(1),
                    version: CatalogVersion::new(u64::from(t) + 1),
                    def: def.into(),
                },
                table,
            );
        }
        snapshot
    }

    /// A snapshot with `n` one-column tables created at 0; each of `with_row` holds row
    /// `100`, committed at 1 (`visible_ts = 1`).
    fn snapshot_with_rows(n: u32, with_row: &[u32]) -> CatalogSnapshot {
        let mut snapshot = CatalogSnapshot::default();
        for t in 0..n {
            let def = one_column(t);
            let table = table(&def, 0);
            snapshot.add_table(
                CatalogEntry {
                    commit_ts: Timestamp::ZERO,
                    version: CatalogVersion::new(u64::from(t) + 1),
                    def: def.into(),
                },
                table,
            );
        }
        snapshot.apply_test_commit(&CommitRecord {
            commit_ts: Timestamp::new(1),
            txn_id: TxnId::new(0),
            catalog_version: CatalogVersion::new(u64::from(n)),
            mutations: with_row
                .iter()
                .map(|t| RowMutation {
                    table: TableId::new(*t),
                    row_id: RowId::new(100),
                    op: MutationOp::Put(Row::new(vec![Value::Int64(100)])),
                })
                .collect(),
        });
        snapshot
    }

    /// The engine's catalog cell holding `snapshot`.
    fn cell(snapshot: CatalogSnapshot) -> rizzdb_sync::sync::Arc<RootCell<CatalogSnapshot>> {
        rizzdb_sync::sync::Arc::new(RootCell::new(
            LockClass::Catalog,
            rizzdb_sync::sync::Arc::new(snapshot),
        ))
    }

    /// A commit at 2 putting rows `0..rows` into each of `tables`.
    fn commit_2(tables: &[u32], rows: u64) -> CommitRecord {
        CommitRecord {
            commit_ts: Timestamp::new(2),
            txn_id: TxnId::new(1),
            catalog_version: CatalogVersion::new(1),
            mutations: tables
                .iter()
                .flat_map(|t| {
                    (0..rows).map(move |i| RowMutation {
                        table: TableId::new(*t),
                        row_id: RowId::new(i),
                        op: MutationOp::Put(Row::new(vec![Value::Int64(i as i64)])),
                    })
                })
                .collect(),
        }
    }

    /// The reader side of the engine: one snapshot load resolves the table; row work
    /// runs on the loaded snapshot, holding no catalog lock.
    fn rows_at(snapshot: &CatalogSnapshot, table: u32, ts: Timestamp) -> usize {
        let table = snapshot.table(TableId::new(table)).clone();
        crate::table::read_all(&*table.reader, ts, rizzdb_sync::locks::WORK_BOUND)
            .expect("the reference authority never fails a read")
            .len()
    }

    /// The writer side: the publish step on the section's snapshot.
    fn publish_2(
        cell: &RootCell<CatalogSnapshot>,
        visible: &AtomicU64,
        record: &CommitRecord,
        before_publish: impl FnOnce(),
    ) {
        let section = cell.load(&LockStats::default());
        publish(
            visible,
            record.commit_ts,
            || section.apply_test_commit(record),
            before_publish,
        );
    }

    /// (c) A reader that pinned `T` (loaded `visible_ts`) never observes a version with
    /// `commit_ts > T`, using the engine's own publish code.
    #[test]
    fn loom_reader_never_sees_unpublished_versions() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let cell = cell(snapshot_with_tables(1));
            let visible = rizzdb_sync::sync::Arc::new(AtomicU64::new(1));
            let (c1, v1) = (cell.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                publish_2(&c1, &v1, &commit_2(&[0], 2), || ());
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let rows = rows_at(&cell.load(&LockStats::default()), 0, read_ts);
            let expected = if read_ts == Timestamp::new(2) { 2 } else { 0 };
            assert_eq!(
                rows, expected,
                "snapshot {read_ts} must see exactly the commits <= it"
            );
            writer.join().unwrap();
        });
    }

    /// Atomic multi-table visibility: a reader never sees one
    /// table's part of a commit without the other's, although each table applies it under its
    /// own lock; a third table the commit does not touch is read concurrently, is never applied
    /// and is exact at every snapshot.
    #[test]
    fn loom_two_table_commit_is_atomic_for_readers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            // Every table holds a row committed at 1: the untouched table's row is read at every
            // snapshot.
            let cell = cell(snapshot_with_rows(3, &[0, 1, 2]));
            let visible = rizzdb_sync::sync::Arc::new(AtomicU64::new(1));
            let (c1, v1) = (cell.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                publish_2(&c1, &v1, &commit_2(&[0, 1], 1), || ());
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let snapshot = cell.load(&LockStats::default());
            let first = rows_at(&snapshot, 0, read_ts);
            let untouched = rows_at(&snapshot, 2, read_ts);
            let second = rows_at(&snapshot, 1, read_ts);
            let expected = 1 + usize::from(read_ts == Timestamp::new(2));
            assert_eq!(
                (first, second, untouched),
                (expected, expected, 1),
                "snapshot {read_ts} sees both tables' parts of commit 2 or neither"
            );
            writer.join().unwrap();
            assert_eq!(
                snapshot.table(TableId::new(1)).sink.applied_through(),
                Timestamp::new(2),
                "both touched tables applied the commit"
            );
            assert_eq!(
                snapshot.table(TableId::new(2)).sink.applied_through(),
                Timestamp::new(1),
                "the untouched table was not applied"
            );
        });
    }

    /// DDL on the catalog root cell: the section's copy and the cell take
    /// the next snapshot before `visible_ts` is published. A reader that loads `visible_ts`,
    /// then the snapshot, resolves the new table iff its snapshot is at or above the DDL, and
    /// reads every table it reaches at its snapshot (no table is applied by the DDL).
    #[test]
    fn loom_ddl_is_atomic_for_readers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            // Table 0 holds a row committed at 1, read at every snapshot.
            let cell = cell(snapshot_with_rows(1, &[0]));
            let visible = rizzdb_sync::sync::Arc::new(AtomicU64::new(1));
            let (c1, v1) = (cell.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let locks = LockStats::default();
                let mut section = c1.load(&locks);
                let def = one_column(1);
                let mut next = (*section).clone();
                next.add_table(
                    CatalogEntry {
                        commit_ts: Timestamp::new(2),
                        version: CatalogVersion::new(2),
                        def: def.clone().into(),
                    },
                    table(&def, 2),
                );
                let previous = swap_for_ddl(&locks, &c1, &mut section, next);
                v1.store(2, Ordering::Release);
                drop(previous);
            });
            let read_ts = Timestamp::new(visible.load(Ordering::Acquire));
            let snapshot = cell.load(&LockStats::default());
            let version = snapshot.catalog.catalog_version_at(read_ts);
            let found = snapshot
                .catalog
                .table_by_name(version, &rizzdb_core::ObjectName::in_public("t1"))
                .ok();
            assert_eq!(
                found.is_some(),
                read_ts == Timestamp::new(2),
                "snapshot {read_ts} resolves the new table iff it sees the DDL"
            );
            assert_eq!(
                rows_at(&snapshot, 0, read_ts),
                1,
                "the old table reads its row at snapshot {read_ts}"
            );
            if let Some(t) = found {
                assert_eq!(
                    rows_at(&snapshot, t.get(), read_ts),
                    0,
                    "the new table is empty"
                );
            }
            writer.join().unwrap();
            assert_eq!(
                cell.load(&LockStats::default())
                    .table(TableId::ZERO)
                    .sink
                    .applied_through(),
                Timestamp::new(1),
                "DDL applies no table (docs/internals/storage-and-wal.md; the row's commit is 1)"
            );
        });
    }

    /// Chunked reads are a snapshot: a scan at pinned `T = 2` in chunks of one
    /// row, against the publish of `T + 1` (updating and deleting the rows) and a GC step at
    /// `T`, returns exactly the rows of `T`.
    #[test]
    fn loom_chunked_scan_is_a_snapshot() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let snapshot = snapshot_with_tables(1);
            snapshot.apply_test_commit(&commit_2(&[0], 2));
            let cell = cell(snapshot);
            let visible = rizzdb_sync::sync::Arc::new(AtomicU64::new(2));
            let table = cell
                .load(&LockStats::default())
                .table(TableId::ZERO)
                .clone();
            let (c1, v1) = (cell.clone(), visible.clone());
            let writer = loom::thread::spawn(move || {
                let record = CommitRecord {
                    commit_ts: Timestamp::new(3),
                    txn_id: TxnId::new(2),
                    catalog_version: CatalogVersion::new(1),
                    mutations: vec![
                        RowMutation {
                            table: TableId::ZERO,
                            row_id: RowId::new(0),
                            op: MutationOp::Put(Row::new(vec![Value::Int64(9)])),
                        },
                        RowMutation {
                            table: TableId::ZERO,
                            row_id: RowId::new(1),
                            op: MutationOp::Delete,
                        },
                    ],
                };
                publish_2(&c1, &v1, &record, || ());
            });
            let gc_table = table.clone();
            let gc = loom::thread::spawn(move || {
                gc_table.gc.prune(Timestamp::new(2), usize::MAX);
            });
            let rows = crate::table::read_all(&*table.reader, Timestamp::new(2), 1)
                .expect("the reference authority never fails a read");
            let expected: Vec<(RowId, Row)> = (0..2)
                .map(|i| (RowId::new(i), Row::new(vec![Value::Int64(i as i64)])))
                .collect();
            assert_eq!(rows, expected, "the chunked scan is the snapshot at 2");
            writer.join().unwrap();
            gc.join().unwrap();
        });
    }

    /// A reader that observes `visible_ts = k` finds record `k` already queued on every
    /// subscription (pushed inside the commit section, before publication).
    #[test]
    fn loom_published_commits_are_already_queued() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let visible = rizzdb_sync::sync::Arc::new(AtomicU64::new(1));
            let sub = std::sync::Arc::new(rizzdb_sync::stream::Subscription::new(4));
            let (v1, sub1) = (visible.clone(), sub.clone());
            let writer = loom::thread::spawn(move || {
                let record = Record::Commit(CommitRecord {
                    commit_ts: Timestamp::new(2),
                    txn_id: TxnId::new(1),
                    catalog_version: CatalogVersion::new(0),
                    mutations: Vec::new(),
                });
                publish(
                    &v1,
                    Timestamp::new(2),
                    || (),
                    || {
                        sub1.push(std::sync::Arc::new(
                            rizzdb_sync::stream::Published::without_patches(record),
                        ));
                    },
                );
            });
            if visible.load(Ordering::Acquire) == 2 {
                assert_eq!(sub.len(), 1, "record 2 is queued before visible_ts = 2");
            }
            writer.join().unwrap();
        });
    }
}

#[cfg(all(test, not(loom)))]
mod schema_stability_tests {
    use std::sync::Arc;

    use rizzdb_core::{
        CatalogVersion, ColumnDef, ColumnId, DataType, IndexDef, IndexId, SequenceDef, TableDef,
        TableId, Timestamp, ViewDef,
    };

    use super::{
        Catalog, CatalogEntry, IndexEntry, Lifecycle, LifecycleEntry, SchemaEntry, SequenceEntry,
        ViewEntry,
    };

    fn make_table(id: TableId, name: &str) -> Arc<TableDef> {
        Arc::new(TableDef {
            id,
            name: rizzdb_core::ObjectName::in_public(name),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        })
    }

    #[test]
    fn table_schema_unchanged_since_handles_target_and_unrelated_ddl() {
        let mut cat = Catalog::default();
        let t1 = TableId::new(1);
        let t2 = TableId::new(2);
        let v1 = CatalogVersion::new(1);
        cat.tables.push(CatalogEntry {
            commit_ts: Timestamp::new(1),
            version: v1,
            def: make_table(t1, "t1"),
        });

        // Same version: live table -> true, missing table -> false.
        assert!(cat.table_schema_unchanged_since(v1, v1, t1));
        assert!(!cat.table_schema_unchanged_since(v1, v1, t2));
        // Inverted version range -> false.
        assert!(!cat.table_schema_unchanged_since(CatalogVersion::new(2), v1, t1));

        // Unrelated table, schema, view, sequence DDL leave t1 unchanged.
        let v2 = CatalogVersion::new(2);
        cat.tables.push(CatalogEntry {
            commit_ts: Timestamp::new(2),
            version: v2,
            def: make_table(t2, "t2"),
        });
        let v3 = CatalogVersion::new(3);
        cat.schemas.push(SchemaEntry {
            commit_ts: Timestamp::new(3),
            version: v3,
            key: Arc::from("other"),
            live: true,
        });
        let v4 = CatalogVersion::new(4);
        cat.views.push(ViewEntry {
            commit_ts: Timestamp::new(4),
            version: v4,
            key: rizzdb_core::ObjectName::in_public("v"),
            def: Some(Arc::new(ViewDef {
                name: rizzdb_core::ObjectName::in_public("v"),
                sql: "SELECT 1".to_owned(),
                columns: Vec::new(),
                deps: Vec::new(),
            })),
        });
        let v5 = CatalogVersion::new(5);
        cat.sequences.push(SequenceEntry {
            commit_ts: Timestamp::new(5),
            version: v5,
            id: rizzdb_core::SequenceId::ZERO,
            key: rizzdb_core::ObjectName::in_public("seq"),
            def: Some(Arc::new(SequenceDef {
                id: rizzdb_core::SequenceId::ZERO,
                name: rizzdb_core::ObjectName::in_public("seq"),
                data_type: DataType::Int64,
                increment: 1,
                min_value: 1,
                max_value: i64::MAX,
                start_value: 1,
                cache: 1,
                cycle: false,
                last_value: 1,
                is_called: false,
                owned_by: None,
                owned_by_id: None,
                identity: None,
            })),
            value_only: false,
        });
        let v6 = CatalogVersion::new(6);
        cat.lifecycle.push(LifecycleEntry {
            commit_ts: Timestamp::new(6),
            version: v6,
            change: Lifecycle::DropTable(t2),
        });
        assert!(cat.table_schema_unchanged_since(v1, v6, t1));
        assert!(!cat.table_schema_unchanged_since(v2, v6, t2));

        // Creating an index on t1 invalidates (v1, v7], while (v7, v7] is unchanged.
        let v7 = CatalogVersion::new(7);
        let idx1 = IndexId::new(10);
        cat.indexes.push(IndexEntry {
            commit_ts: Timestamp::new(7),
            version: v7,
            def: IndexDef::bitmap(idx1, "idx_t1", t1, ColumnId::ZERO),
        });
        assert!(!cat.table_schema_unchanged_since(v1, v7, t1));
        assert!(cat.table_schema_unchanged_since(v7, v7, t1));

        // IndexReady / IndexFailed / DropIndex on t1's index invalidate t1.
        let v8 = CatalogVersion::new(8);
        cat.lifecycle.push(LifecycleEntry {
            commit_ts: Timestamp::new(8),
            version: v8,
            change: Lifecycle::IndexReady(idx1),
        });
        assert!(!cat.table_schema_unchanged_since(v7, v8, t1));

        let v9 = CatalogVersion::new(9);
        cat.lifecycle.push(LifecycleEntry {
            commit_ts: Timestamp::new(9),
            version: v9,
            change: Lifecycle::IndexFailed(idx1, Arc::from("dup")),
        });
        assert!(!cat.table_schema_unchanged_since(v8, v9, t1));

        let v10 = CatalogVersion::new(10);
        cat.lifecycle.push(LifecycleEntry {
            commit_ts: Timestamp::new(10),
            version: v10,
            change: Lifecycle::DropIndex(idx1),
        });
        assert!(!cat.table_schema_unchanged_since(v9, v10, t1));

        // AlterTable (new TableDef version) invalidates t1.
        let v11 = CatalogVersion::new(11);
        cat.tables.push(CatalogEntry {
            commit_ts: Timestamp::new(11),
            version: v11,
            def: make_table(t1, "t1"),
        });
        assert!(!cat.table_schema_unchanged_since(v10, v11, t1));

        // DropTable invalidates t1.
        let v12 = CatalogVersion::new(12);
        cat.lifecycle.push(LifecycleEntry {
            commit_ts: Timestamp::new(12),
            version: v12,
            change: Lifecycle::DropTable(t1),
        });
        assert!(!cat.table_schema_unchanged_since(v11, v12, t1));
        assert!(!cat.table_schema_unchanged_since(v12, v12, t1));
    }

    #[test]
    fn indexes_of_deduplicates_renamed_indexes_across_mvcc_versions() {
        let mut cat = Catalog::default();
        let t1 = TableId::new(1);
        let idx0 = IndexId::new(10);
        let idx1 = IndexId::new(11);
        let v1 = CatalogVersion::new(1);
        cat.tables.push(CatalogEntry {
            commit_ts: Timestamp::new(1),
            version: v1,
            def: make_table(t1, "t1"),
        });
        let make_ordered = |name: &str| IndexDef {
            id: idx0,
            name: name.to_owned(),
            table: t1,
            kind: rizzdb_core::IndexKind::Ordered {
                keys: vec![rizzdb_core::IndexKey::Column(ColumnId::ZERO)],
                desc: vec![false],
                unique: true,
                predicate: None,
            },
        };
        cat.indexes.push(IndexEntry {
            commit_ts: Timestamp::new(1),
            version: v1,
            def: make_ordered("a"),
        });
        cat.indexes.push(IndexEntry {
            commit_ts: Timestamp::new(1),
            version: v1,
            def: IndexDef::bitmap(idx1, "idx1", t1, ColumnId::ZERO),
        });

        let v2 = CatalogVersion::new(2);
        cat.indexes.push(IndexEntry {
            commit_ts: Timestamp::new(2),
            version: v2,
            def: make_ordered("b"),
        });

        let v3 = CatalogVersion::new(3);
        cat.indexes.push(IndexEntry {
            commit_ts: Timestamp::new(3),
            version: v3,
            def: make_ordered("c"),
        });

        let v4 = CatalogVersion::new(4);
        cat.lifecycle.push(LifecycleEntry {
            commit_ts: Timestamp::new(4),
            version: v4,
            change: Lifecycle::DropIndex(idx1),
        });

        let names = |v: CatalogVersion| -> Vec<&str> {
            cat.indexes_of(v, t1)
                .into_iter()
                .map(|d| d.name.as_str())
                .collect()
        };
        assert_eq!(names(v1), vec!["a", "idx1"]);
        assert_eq!(names(v2), vec!["b", "idx1"]);
        assert_eq!(names(v3), vec!["c", "idx1"]);
        assert_eq!(names(v4), vec!["c"]);
        assert_eq!(cat.index_by_name(v3, "public", "a"), None);
        assert_eq!(cat.index_by_name(v3, "public", "b"), None);
        assert_eq!(cat.index_by_name(v3, "public", "c"), Some(idx0));
    }
}
