//! Transaction catalog, sequence, and row-conformer accessors (split out of `txn/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{
    Error, IndexDef, ObjectName, ParsedObjectName, Result, Row, RowId, TableId, Timestamp,
};

use super::{ResolvedCatalogObject, Txn};
use crate::EngineInner;

impl<'e> Txn<'e> {
    /// Whether the transaction has buffered or spilled writes (its reads are overlaid).
    pub fn has_writes(&self) -> bool {
        self.has_any_writes()
    }

    /// Resolves a bare index name within `schema` in the transaction's effective catalog.
    pub fn index(&self, schema: &str, name: &str) -> Option<rizzdb_core::IndexId> {
        self.catalog_view()
            .catalog
            .index_by_name(self.effective_catalog_version(), schema, name)
    }

    /// Resolves a qualified or unqualified index name schema-first across `search_path`.
    pub fn resolve_index(
        &self,
        name: &ParsedObjectName,
        search_path: &[String],
    ) -> Option<rizzdb_core::IndexId> {
        if let Some(sch) = name.schema.as_deref() {
            return self.index(sch, &name.name);
        }
        for entry in search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.schema_exists(sch) {
                continue;
            }
            if let Some(id) = self.index(sch, &name.name) {
                return Some(id);
            }
        }
        None
    }

    /// The table's definition in the transaction's effective catalog.
    pub(crate) fn table_def_unguarded(&self, t: TableId) -> Result<Arc<rizzdb_core::TableDef>> {
        self.catalog_view()
            .catalog
            .table_def_shared(self.effective_catalog_version(), t)
            .cloned()
    }

    /// The table's indexes in the transaction's effective catalog (not dropped there), in id order.
    pub fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        self.catalog_view()
            .catalog
            .indexes_of(self.effective_catalog_version(), t)
            .into_iter()
            .cloned()
            .collect()
    }

    /// The table's unique ordered indexes in the transaction's effective catalog that are neither
    /// dropped nor durably failed (`IndexFailed`), in id order.
    pub fn active_unique_indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        self.catalog_view()
            .catalog
            .ordered_indexes_of(self.effective_catalog_version(), t)
            .into_iter()
            .filter(|ix| ix.is_unique())
            .cloned()
            .collect()
    }

    /// Like [`Self::active_unique_indexes_of`], additionally requiring each index build to have
    /// reached `IndexReady` in this transaction's catalog snapshot (or be a staged unique index),
    /// so foreign-key DDL cannot bind to an unready unique index that may fail and auto-drop.
    pub fn ready_unique_indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        self.active_unique_indexes_of(t)
            .into_iter()
            .filter(|ix| {
                (!self.is_staged_index(ix.id) && store.catalog.index_ready(ver, ix.id).is_some())
                    || self
                        .state
                        .staged_ddl
                        .as_ref()
                        .is_some_and(|s| s.is_staged_unique_index(ix.id))
            })
            .collect()
    }

    /// All live (not dropped) tables in the transaction's effective catalog, in `TableId` order.
    pub fn live_tables(&self) -> Vec<rizzdb_core::TableDef> {
        self.catalog_view()
            .catalog
            .live_tables(self.effective_catalog_version())
            .into_iter()
            .cloned()
            .collect()
    }

    /// Resolves a live persisted SQL view by structured name in the transaction's effective catalog.
    pub fn view(&self, name: &ObjectName) -> Option<Arc<rizzdb_core::ViewDef>> {
        self.catalog_view()
            .catalog
            .view_by_name(self.effective_catalog_version(), name)
            .cloned()
    }

    /// All live (not dropped) persisted SQL views in the transaction's effective catalog.
    pub fn live_views(&self) -> Vec<Arc<rizzdb_core::ViewDef>> {
        self.catalog_view()
            .catalog
            .live_views(self.effective_catalog_version())
    }

    /// Whether schema `name` (exact-case; `"public"` is always present) exists in the transaction's
    /// effective catalog.
    pub fn schema_exists(&self, name: &str) -> bool {
        self.catalog_view()
            .catalog
            .schema_exists(self.effective_catalog_version(), name)
    }

    /// All live user-created schema names (excluding implicit `"public"`) in the transaction's
    /// effective catalog.
    pub fn live_schemas(&self) -> Vec<String> {
        self.catalog_view()
            .catalog
            .live_schemas(self.effective_catalog_version())
    }

    /// Returns the live `ENUM` type definition for `id` in the transaction's effective catalog
    /// (`docs/internals/sql-and-types.md`).
    pub fn enum_def(&self, id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.catalog_view()
            .catalog
            .enum_def(self.effective_catalog_version(), id)
            .cloned()
    }

    /// Resolves a live `ENUM` type by structured name in the transaction's effective catalog
    /// (`docs/internals/sql-and-types.md`).
    pub fn enum_by_name(&self, name: &ObjectName) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.catalog_view()
            .catalog
            .enum_by_name(self.effective_catalog_version(), name)
            .cloned()
    }

    /// All live (not dropped) persisted `ENUM` types in the transaction's effective catalog,
    /// ordered by [`rizzdb_core::EnumTypeId`] (`docs/internals/sql-and-types.md`).
    pub fn live_enums(&self) -> Vec<Arc<rizzdb_core::EnumDef>> {
        self.catalog_view()
            .catalog
            .live_enums(self.effective_catalog_version())
    }

    /// Resolves a qualified or unqualified `ENUM` type name schema-first across `search_path`
    /// (`docs/internals/sql-and-types.md`).
    pub fn resolve_enum(
        &self,
        name: &ParsedObjectName,
        search_path: &[String],
    ) -> Option<Arc<rizzdb_core::EnumDef>> {
        if let Some(sch) = name.schema.as_deref() {
            let key = ObjectName::new(sch, &name.name);
            return self.enum_by_name(&key);
        }
        for entry in search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.schema_exists(sch) {
                continue;
            }
            let key = ObjectName::new(sch, &name.name);
            if let Some(def) = self.enum_by_name(&key) {
                return Some(def);
            }
        }
        None
    }

    /// Resolves a live persisted SQL sequence by structured name in the transaction's effective
    /// catalog, reflecting any uncommitted advances in this transaction.
    pub fn sequence_def(&self, name: &ObjectName) -> Option<Arc<rizzdb_core::SequenceDef>> {
        let base = self
            .catalog_view()
            .catalog
            .sequence_by_name(self.effective_catalog_version(), name)
            .cloned()?;
        if let Some(s) = self.state.staged_ddl.as_deref()
            && let Ok(guard) = s.staged_seq_overrides.lock()
            && let Some(def) = guard.get(name)
        {
            return Some(Arc::new(def.clone()));
        }
        Some(base)
    }

    /// Resolves a live persisted SQL sequence by its stable [`rizzdb_core::SequenceId`] in the
    /// transaction's effective catalog, reflecting any uncommitted advances in this transaction.
    pub fn sequence_by_id(
        &self,
        id: rizzdb_core::SequenceId,
    ) -> Option<Arc<rizzdb_core::SequenceDef>> {
        let base = self
            .catalog_view()
            .catalog
            .sequence_by_id(self.effective_catalog_version(), id)
            .cloned()?;
        if let Some(s) = self.state.staged_ddl.as_deref()
            && let Ok(guard) = s.staged_seq_overrides.lock()
            && let Some(def) = guard.get(&base.name)
        {
            return Some(Arc::new(def.clone()));
        }
        Some(base)
    }

    /// Resolves `bare` within a single `schema` across tables, views, and sequences (shared
    /// per-schema namespace).
    pub fn resolve_catalog_object_in_schema(
        &self,
        schema: &str,
        bare: &str,
    ) -> Option<ResolvedCatalogObject> {
        let key = ObjectName::new(schema, bare);
        if let Ok(id) = self.table(&key) {
            return Some(ResolvedCatalogObject::Table {
                id,
                schema: schema.to_owned(),
            });
        }
        if let Some(def) = self.view(&key) {
            return Some(ResolvedCatalogObject::View {
                def,
                schema: schema.to_owned(),
            });
        }
        if let Some(seq) = self.sequence_def(&key) {
            return Some(ResolvedCatalogObject::Sequence {
                name: seq.name.clone(),
                schema: schema.to_owned(),
            });
        }
        None
    }

    /// Resolves a qualified or unqualified catalog object name schema-first across `search_path`
    /// (expanding `"$user"` to `"rizzdb"` and skipping non-existent schemas). Tables, views, and
    /// sequences are checked together per schema so an object in an earlier schema shadows
    /// objects of any kind in later schemas.
    pub fn resolve_catalog_object(
        &self,
        name: &ParsedObjectName,
        search_path: &[String],
    ) -> Option<ResolvedCatalogObject> {
        if let Some(sch) = name.schema.as_deref() {
            return self.resolve_catalog_object_in_schema(sch, &name.name);
        }
        for entry in search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.schema_exists(sch) {
                continue;
            }
            if let Some(obj) = self.resolve_catalog_object_in_schema(sch, &name.name) {
                return Some(obj);
            }
        }
        None
    }

    /// All live (not dropped) persisted SQL sequences in the transaction's effective catalog.
    pub fn live_sequences(&self) -> Vec<Arc<rizzdb_core::SequenceDef>> {
        let mut seqs = self
            .catalog_view()
            .catalog
            .live_sequences(self.effective_catalog_version());
        if let Some(s) = self.state.staged_ddl.as_deref()
            && let Ok(guard) = s.staged_seq_overrides.lock()
            && !guard.is_empty()
        {
            for seq in &mut seqs {
                if let Some(updated) = guard.get(&seq.name) {
                    *seq = Arc::new(updated.clone());
                }
            }
        }
        seqs
    }

    /// Advances sequence `name` (`nextval`). For uncommitted sequences staged in this transaction,
    /// advances in the transaction's overlay; for committed sequences, commits durably outside
    /// this transaction so rolled-back transactions keep the sequence advanced (PostgreSQL
    /// non-transactional `nextval` semantics).
    pub fn advance_sequence(&self, name: &ObjectName) -> Result<i64> {
        self.enter()?;
        self.mutate_sequence(name, rizzdb_core::SequenceDef::advance)
    }

    /// Sets sequence `name` to `(value, is_called)` (`setval`). Uses the same transactional /
    /// non-transactional split as [`Self::advance_sequence`].
    pub fn set_sequence_value(
        &self,
        name: &ObjectName,
        value: i64,
        is_called: bool,
    ) -> Result<i64> {
        self.enter()?;
        self.mutate_sequence(name, |def| def.set_value(value, is_called))
    }

    fn mutate_sequence(
        &self,
        name: &ObjectName,
        mutate: impl FnOnce(&mut rizzdb_core::SequenceDef) -> Result<i64>,
    ) -> Result<i64> {
        if self.kind() == crate::TxnKind::ReadOnly || self.is_sequence_read_only() {
            return Err(Error::ReadOnlyTransaction);
        }
        if let Some(s) = self.state.staged_ddl.as_deref() {
            let staged_touched = s.ops.iter().any(|op| match op {
                rizzdb_log::CatalogChange::CreateSequence(d)
                | rizzdb_log::CatalogChange::AlterSequence(d) => d.name == *name,
                rizzdb_log::CatalogChange::DropSequence { name: n, .. } => n == name,
                _ => false,
            });
            if staged_touched {
                let mut guard = s
                    .staged_seq_overrides
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut def = if let Some(d) = guard.get(name) {
                    d.clone()
                } else {
                    let cur = s
                        .overlay
                        .catalog
                        .sequence_by_name(s.version, name)
                        .ok_or_else(|| Error::UnknownTableName {
                            name: name.display_sql(),
                        })?;
                    (**cur).clone()
                };
                let val = mutate(&mut def)?;
                guard.insert(name.clone(), def);
                return Ok(val);
            }
        }
        // Validate visibility in current snapshot before advancing live sequence.
        if self.sequence_def(name).is_none() {
            return Err(Error::UnknownTableName {
                name: name.display_sql(),
            });
        }
        self.engine.mutate_sequence_durable(name, mutate)
    }

    /// Returns a `'static + Send + Sync` handle capable of executing `nextval` and `setval`
    /// against this transaction's effective catalog (handling both committed sequences
    /// non-transactionally and uncommitted sequences staged in this transaction).
    pub fn sequence_accessor(&self) -> SequenceAccessor {
        let staged = self.state.staged_ddl.as_deref().map(|s| {
            let mut staged_defs = std::collections::BTreeMap::new();
            let mut staged_drops = std::collections::BTreeSet::new();
            for op in &s.ops {
                match op {
                    rizzdb_log::CatalogChange::CreateSequence(d)
                    | rizzdb_log::CatalogChange::AlterSequence(d) => {
                        staged_drops.remove(&d.name);
                        staged_defs.insert(d.name.clone(), d.clone());
                    }
                    rizzdb_log::CatalogChange::DropSequence { name, .. } => {
                        staged_defs.remove(name);
                        staged_drops.insert(name.clone());
                    }
                    _ => {}
                }
            }
            StagedSeqAccessor {
                staged_defs,
                staged_drops,
                overrides: std::sync::Arc::clone(&s.staged_seq_overrides),
            }
        });
        SequenceAccessor {
            engine: self.engine.tasks.weak.clone(),
            visible_sequences: self
                .live_sequences()
                .into_iter()
                .map(|s| s.name.clone())
                .collect(),
            staged,
            read_only: self.is_sequence_read_only(),
        }
    }

    /// Whether any live table in the transaction's effective catalog passes `f`, without
    /// copying the definitions.
    pub fn any_live_table(&self, f: impl FnMut(&rizzdb_core::TableDef) -> bool) -> bool {
        self.catalog_view()
            .catalog
            .any_live_table(self.effective_catalog_version(), f)
    }

    /// Resolves a table name in the transaction's effective catalog.
    pub(super) fn table_unguarded(&self, name: &ObjectName) -> Result<TableId> {
        self.catalog_view()
            .catalog
            .table_by_name(self.effective_catalog_version(), name)
    }
}

/// Conforms committed rows to a snapshot's definition ([`Txn::conformer`]); `None`
/// for a table without schema changes (rows already conform).
pub(crate) struct Conformer(Option<rizzdb_core::TableDef>);

impl Conformer {
    /// The conformer of `def` (a snapshot's definition).
    pub(crate) fn of(def: &rizzdb_core::TableDef) -> Self {
        Self((def.evolution != rizzdb_core::Evolution::default()).then(|| def.clone()))
    }

    /// Conforms the rows of a chunk in place (no copy of a conforming row).
    pub(crate) fn in_place(&self, rows: &mut [(RowId, Timestamp, Row)]) {
        let Some(def) = &self.0 else { return };
        for (_, _, row) in rows {
            if let std::borrow::Cow::Owned(r) = def.conform(row) {
                *row = r;
            }
        }
    }

    /// `row` as the snapshot reads it.
    pub(crate) fn row(&self, row: Row) -> Row {
        match &self.0 {
            Some(def) => match def.conform(&row) {
                std::borrow::Cow::Borrowed(_) => row,
                std::borrow::Cow::Owned(r) => r,
            },
            None => row,
        }
    }

    /// [`Conformer::row`] of an optional row.
    pub(crate) fn opt(&self, row: Option<Row>) -> Option<Row> {
        row.map(|r| self.row(r))
    }

    /// [`Conformer::row`] of every row.
    pub(crate) fn rows(&self, rows: Vec<(RowId, Row)>) -> Vec<(RowId, Row)> {
        if self.0.is_none() {
            return rows;
        }
        rows.into_iter().map(|(id, r)| (id, self.row(r))).collect()
    }
}

#[derive(Clone)]
struct StagedSeqAccessor {
    staged_defs: std::collections::BTreeMap<ObjectName, rizzdb_core::SequenceDef>,
    staged_drops: std::collections::BTreeSet<ObjectName>,
    overrides: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<ObjectName, rizzdb_core::SequenceDef>>,
    >,
}

/// `'static + Send + Sync` handle for evaluating `nextval` / `setval` from query execution or
/// `DEFAULT` evaluation against a transaction's effective catalog.
#[derive(Clone)]
pub struct SequenceAccessor {
    engine: std::sync::Weak<EngineInner>,
    visible_sequences: std::collections::BTreeSet<ObjectName>,
    staged: Option<StagedSeqAccessor>,
    read_only: bool,
}

impl SequenceAccessor {
    /// Returns whether structured sequence name `name` exists in the transaction's effective
    /// catalog.
    #[must_use]
    pub fn contains(&self, name: &ObjectName) -> bool {
        self.visible_sequences.contains(name)
    }

    /// Advances sequence `name` (`nextval`).
    pub fn advance(&self, name: &ObjectName) -> Result<i64> {
        self.mutate(name, rizzdb_core::SequenceDef::advance)
    }

    /// Sets sequence `name` to `(value, is_called)` (`setval`).
    pub fn set_value(&self, name: &ObjectName, value: i64, is_called: bool) -> Result<i64> {
        self.mutate(name, |def| def.set_value(value, is_called))
    }

    fn mutate(
        &self,
        name: &ObjectName,
        mutate: impl FnOnce(&mut rizzdb_core::SequenceDef) -> Result<i64>,
    ) -> Result<i64> {
        if self.read_only {
            return Err(Error::ReadOnlyTransaction);
        }
        if let Some(st) = &self.staged {
            if st.staged_drops.contains(name) {
                return Err(Error::UnknownTableName {
                    name: name.display_sql(),
                });
            }
            if let Some(base_def) = st.staged_defs.get(name) {
                let mut guard = st.overrides.lock().unwrap_or_else(|e| e.into_inner());
                let mut def = guard.get(name).cloned().unwrap_or_else(|| base_def.clone());
                let val = mutate(&mut def)?;
                guard.insert(name.clone(), def);
                return Ok(val);
            }
        }
        if !self.visible_sequences.contains(name) {
            return Err(Error::UnknownTableName {
                name: name.display_sql(),
            });
        }
        let engine = self.engine.upgrade().ok_or(Error::Closed)?;
        engine.mutate_sequence_durable(name, mutate)
    }
}
