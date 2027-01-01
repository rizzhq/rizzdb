//! WAL record types (ADR-0002, docs/internals/mvcc-and-transactions.md).

use rizzdb_core::{
    CatalogVersion, ColumnId, IndexDef, Row, RowId, TableDef, TableId, Timestamp, TxnId, Value,
};

/// One WAL record: a committed transaction or a DDL statement.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "WAL Record is transient per-frame decode/encode; Commit is the hot inline variant"
)]
pub enum Record {
    /// Row mutations of one transaction.
    Commit(CommitRecord),
    /// One DDL statement.
    Catalog(CatalogRecord),
}

impl Record {
    /// The record's commit timestamp.
    pub fn commit_ts(&self) -> Timestamp {
        match self {
            Record::Commit(c) => c.commit_ts,
            Record::Catalog(c) => c.commit_ts,
        }
    }

    /// Names the record for error messages: commit timestamp and kind (with the transaction id
    /// and mutation count of a commit, or the DDL statement and its object).
    pub fn describe(&self) -> String {
        match self {
            Record::Commit(c) => format!(
                "commit record at commit_ts {} (txn {}, {} mutations)",
                c.commit_ts,
                c.txn_id,
                c.mutations.len()
            ),
            Record::Catalog(c) => {
                let change = match &c.change {
                    CatalogChange::CreateTable(d) => format!("create table {} {:?}", d.id, d.name),
                    CatalogChange::CreateTableWithIndexes { table, indexes } => format!(
                        "create table {} {:?} with {} index(es)",
                        table.id,
                        table.name,
                        indexes.len()
                    ),
                    CatalogChange::CreateIndex(d) => {
                        format!("create index {} {:?} on table {}", d.id, d.name, d.table)
                    }
                    CatalogChange::AlterTable { table, change } => {
                        format!("alter table {table}: {change:?}")
                    }
                    CatalogChange::DropIndex { index } => format!("drop index {index}"),
                    CatalogChange::DropTable { table } => format!("drop table {table}"),
                    CatalogChange::IndexReady { index } => format!("index {index} ready"),
                    CatalogChange::IndexFailed { index, reason } => {
                        format!("index {index} failed: {reason}")
                    }
                    CatalogChange::CreateView(v) => format!("create view {:?}", v.name),
                    CatalogChange::DropView { name } => format!("drop view {name:?}"),
                    CatalogChange::CreateSchema { name } => format!("create schema {name:?}"),
                    CatalogChange::DropSchema { name } => format!("drop schema {name:?}"),
                    CatalogChange::CreateSequence(s) => format!("create sequence {:?}", s.name),
                    CatalogChange::AlterSequence(s) => format!("alter sequence {:?}", s.name),
                    CatalogChange::DropSequence { name, .. } => format!("drop sequence {name:?}"),
                    CatalogChange::RenameIndex { index, name } => {
                        format!("rename index {index} to {name:?}")
                    }
                    CatalogChange::CreateEnum(e) => format!("create enum {} {:?}", e.id, e.name),
                    CatalogChange::AlterEnum(e) => format!("alter enum {} {:?}", e.id, e.name),
                    CatalogChange::DropEnum { id, name } => format!("drop enum {id} {name:?}"),
                    CatalogChange::SetComment { target, .. } => format!("set comment {target:?}"),
                    CatalogChange::Batch(ops) => {
                        format!("catalog batch ({} op(s))", ops.len())
                    }
                };
                format!("catalog record at commit_ts {} ({change})", c.commit_ts)
            }
        }
    }
}

/// A committed transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRecord {
    /// Commit timestamp.
    pub commit_ts: Timestamp,
    /// Transaction id.
    pub txn_id: TxnId,
    /// Catalog version current at `commit_ts`.
    pub catalog_version: CatalogVersion,
    /// Non-empty, sorted by `(table, row_id)`, at most one per row.
    pub mutations: Vec<RowMutation>,
}

impl CommitRecord {
    /// Appends `(table, blob_file_id)` for every out-of-row blob referenced by this commit's
    /// mutations (`ADR-0089`).
    pub fn collect_blob_ids(&self, out: &mut Vec<(TableId, u64)>) {
        for m in &self.mutations {
            if let MutationOp::Put(row) = &m.op {
                for fid in row.blob_file_ids() {
                    out.push((m.table, fid));
                }
            }
        }
    }
}

/// One mutation chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081).
///
/// Appended during commit preparation outside the commit lock; carries no commit timestamp and
/// lies outside the WAL's dense-timestamp rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnChunkRecord {
    /// Transaction id matching the final [`TxnCommitRecord`].
    pub txn_id: TxnId,
    /// Zero-based chunk sequence number (`0..chunk_count`).
    pub chunk_no: u32,
    /// Non-empty mutations in commit-payload encoding.
    pub mutations: Vec<RowMutation>,
}

/// Final timestamped commit frame of a chunked transaction (`KIND_TXN_COMMIT`, ADR-0081).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnCommitRecord {
    /// Commit timestamp.
    pub commit_ts: Timestamp,
    /// Transaction id matching its preceding [`TxnChunkRecord`]s.
    pub txn_id: TxnId,
    /// Catalog version current at `commit_ts`.
    pub catalog_version: CatalogVersion,
    /// Number of preceding [`TxnChunkRecord`] frames (`chunk_no = 0..chunk_count`).
    pub chunk_count: u32,
    /// Running CRC32C over the chunks' payload CRCs in `chunk_no` order.
    pub chunks_crc: u32,
    /// Optional trailing mutations (may be empty if all mutations were written in chunks).
    pub mutations: Vec<RowMutation>,
}

/// Optional abort marker for an uncommitted chunked transaction (`KIND_TXN_ABORT`, ADR-0081).
///
/// Carries no commit timestamp and lets WAL readers discard the transaction's buffered chunks
/// early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnAbortRecord {
    /// Transaction id whose preceding chunks are aborted.
    pub txn_id: TxnId,
}

/// The net effect of a transaction on one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowMutation {
    /// Table of the row.
    pub table: TableId,
    /// The row.
    pub row_id: RowId,
    /// Full after-image, partial-column update or delete.
    pub op: MutationOp,
}

/// What happened to a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MutationOp {
    /// Insert or update: the full after-image.
    Put(Row),
    /// Delete.
    Delete,
    /// An update of some slots of a live row (docs/internals/storage-and-wal.md). The after-image is the
    /// version committed at `base_ts` (the one the patch supersedes), conformed to the
    /// definition at the record's catalog version, with `slots` replaced; replay checks that
    /// the live version is that one.
    Patch {
        /// The commit timestamp of the superseded version (`0 < base_ts < commit_ts`).
        base_ts: Timestamp,
        /// The changed slots and their new values: non-empty, strictly ascending by column,
        /// no key column.
        slots: Vec<(ColumnId, Value)>,
    },
}

/// A DDL statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRecord {
    /// Commit timestamp.
    pub commit_ts: Timestamp,
    /// The catalog version this change produces.
    pub catalog_version: CatalogVersion,
    /// The change.
    pub change: CatalogChange,
}

/// A catalog change.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CatalogChange {
    /// Create a table.
    CreateTable(TableDef),
    /// Create a table together with one or more initially-ready ordered indexes atomically
    /// (change tag 11, catalog record version 6; docs/internals/mvcc-and-transactions.md amendment).
    CreateTableWithIndexes {
        /// The table definition.
        table: TableDef,
        /// Attached ordered indexes created ready on the empty table.
        indexes: Vec<IndexDef>,
    },
    /// Create an index: a bitmap index (ADR-0008) or an ordered index (ADR-0029).
    CreateIndex(IndexDef),
    /// Drop an index of either kind (change tag 6; docs/internals/indexes-and-segments.md).
    DropIndex {
        /// The index.
        index: rizzdb_core::IndexId,
    },
    /// Drop a table (change tag 9).
    DropTable {
        /// The table.
        table: TableId,
    },
    /// An ordered index becomes readable (change tag 8; docs/internals/indexes-and-segments.md).
    IndexReady {
        /// The index.
        index: rizzdb_core::IndexId,
    },
    /// An ordered index build failed permanently (change tag 10; docs/internals/indexes-and-segments.md).
    IndexFailed {
        /// The index.
        index: rizzdb_core::IndexId,
        /// Why the build failed.
        reason: String,
    },
    /// `ADD`, `RENAME` or `DROP COLUMN` of a table (change tags 3–5; ADR-0020).
    AlterTable {
        /// The table.
        table: TableId,
        /// The change.
        change: rizzdb_core::SchemaChange,
    },
    /// Create or replace a persisted SQL view (change tag 14, catalog record version 9).
    CreateView(rizzdb_core::ViewDef),
    /// Drop a persisted SQL view by name (change tag 15, catalog record version 9).
    DropView {
        /// The structured view name.
        name: rizzdb_core::ObjectName,
    },
    /// Create a persisted SQL schema (change tag 16, catalog record version 10).
    CreateSchema {
        /// The schema name (exact case as parsed/quoted).
        name: String,
    },
    /// Drop a persisted SQL schema (change tag 17, catalog record version 10).
    DropSchema {
        /// The schema name (exact case as parsed/quoted).
        name: String,
    },
    /// Create a persisted SQL sequence (change tag 18, catalog record version 10).
    CreateSequence(rizzdb_core::SequenceDef),
    /// Replace/advance a persisted SQL sequence definition and state (change tag 19, catalog
    /// record version 10).
    AlterSequence(rizzdb_core::SequenceDef),
    /// Drop a persisted SQL sequence (change tag 20, catalog record version 10).
    DropSequence {
        /// The dropped sequence ID (never reused).
        id: rizzdb_core::SequenceId,
        /// The structured sequence name at drop time.
        name: rizzdb_core::ObjectName,
    },
    /// Rename an index (change tag 32, catalog record version 12; `ALTER TABLE ... RENAME CONSTRAINT`).
    RenameIndex {
        /// The index to rename.
        index: rizzdb_core::IndexId,
        /// The new index/constraint name.
        name: String,
    },
    /// Create a persisted user-defined `ENUM` type (change tag 33, catalog record version 13; `docs/internals/sql-and-types.md`).
    CreateEnum(rizzdb_core::EnumDef),
    /// Replace a persisted user-defined `ENUM` type definition (`ADD VALUE`, `RENAME VALUE`, `RENAME TO`;
    /// change tag 34, catalog record version 13; `docs/internals/sql-and-types.md`).
    AlterEnum(rizzdb_core::EnumDef),
    /// Drop a persisted user-defined `ENUM` type (change tag 35, catalog record version 13; `docs/internals/sql-and-types.md`).
    DropEnum {
        /// The dropped enum type ID (never reused).
        id: rizzdb_core::EnumTypeId,
        /// The structured enum type name at drop time.
        name: rizzdb_core::ObjectName,
    },
    /// Set or clear a persisted object comment (`COMMENT ON`; change tag 36, catalog record
    /// version 15; `docs/internals/mvcc-and-transactions.md`).
    SetComment {
        /// Target object identity.
        target: rizzdb_core::CommentTarget,
        /// Comment text, or `None` to delete the comment.
        comment: Option<String>,
    },
    /// An ordered, non-empty sequence of atomic catalog changes committed together in one WAL
    /// frame at one `commit_ts` and one `catalog_version` (change tag 12, catalog record version
    /// 7; docs/internals/mvcc-and-transactions.md amendment). Nested `Batch` variants are forbidden.
    Batch(Vec<CatalogChange>),
}

/// Exhaustive MVCC conflict contract for one or more [`CatalogChange`] operations (`ADR-0017`,
/// `ADR-0060`). Every variant of [`CatalogChange`] is explicitly classified with zero `_ =>`
/// wildcards so adding a new DDL variant requires defining its concurrency contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogConflictContract {
    /// Tables that must receive a DML constraint/FK fence (`Catalog::table_dml_fence_version`)
    /// so any concurrent DML transaction (including `DELETE`s) whose snapshot predates this DDL
    /// aborts with `SchemaChanged`.
    pub fences_dml_on: Vec<TableId>,
    /// Existing tables that must have had no concurrent DML mutation or bulk load after `read_ts`
    /// (FCW `WriteConflict`).
    pub requires_unmutated: Vec<TableId>,
    /// Existing tables that must have had no concurrent FK child key-existence reference after
    /// `read_ts` (`ConflictTable::any_index_referenced_after`, FCW `WriteConflict`).
    pub requires_no_index_refs: Vec<TableId>,
    /// `(table, constraint_name)` pairs from `ValidateConstraint` whose named constraint must be
    /// inspected on the table's definition so any referenced FK parent table is added to both
    /// `fences_dml_on` and `requires_unmutated`.
    pub validates_constraints: Vec<(TableId, String)>,
}

impl CatalogConflictContract {
    fn extend(&mut self, other: Self) {
        self.fences_dml_on.extend(other.fences_dml_on);
        self.requires_unmutated.extend(other.requires_unmutated);
        self.requires_no_index_refs
            .extend(other.requires_no_index_refs);
        self.validates_constraints
            .extend(other.validates_constraints);
    }
}

impl CatalogChange {
    /// Returns the slice of atomic catalog operations carried by this change (the batch's inner
    /// slice for [`CatalogChange::Batch`], or a 1-element slice of `self` otherwise).
    pub fn ops(&self) -> &[CatalogChange] {
        match self {
            CatalogChange::Batch(ops) => ops.as_slice(),
            other => std::slice::from_ref(other),
        }
    }

    /// Returns the exhaustive MVCC conflict contract for `self` (zero `_ =>` wildcards).
    #[must_use]
    pub fn conflict_contract(&self) -> CatalogConflictContract {
        let mut out = CatalogConflictContract::default();
        match self {
            CatalogChange::CreateTable(def)
            | CatalogChange::CreateTableWithIndexes { table: def, .. } => {
                for fk in &def.constraints.foreign_keys {
                    if fk.parent_table != rizzdb_core::ForeignKeyConstraint::SELF_TABLE_SENTINEL
                        && fk.parent_table != def.id
                    {
                        out.fences_dml_on.push(fk.parent_table);
                    }
                }
            }
            CatalogChange::CreateIndex(def) => {
                if def.is_unique() {
                    out.requires_unmutated.push(def.table);
                }
            }
            CatalogChange::DropTable { table } => {
                out.requires_unmutated.push(*table);
                out.requires_no_index_refs.push(*table);
            }
            CatalogChange::AlterTable { table, change } => {
                let c = change.conflict_contract(*table);
                if c.fences_concurrent_dml_on_table {
                    out.fences_dml_on.push(*table);
                }
                if let Some(parent) = c.fences_concurrent_dml_on_fk_parent {
                    out.fences_dml_on.push(parent);
                }
                if c.requires_table_unmutated_since_read_ts {
                    out.requires_unmutated.push(*table);
                }
                if let Some(parent) = c.requires_fk_parent_unmutated {
                    out.requires_unmutated.push(parent);
                }
                if c.validates_constraint_by_name
                    && let rizzdb_core::SchemaChange::ValidateConstraint { name } = change
                {
                    out.validates_constraints.push((*table, name.clone()));
                }
            }
            CatalogChange::DropIndex { .. }
            | CatalogChange::IndexReady { .. }
            | CatalogChange::IndexFailed { .. }
            | CatalogChange::RenameIndex { .. }
            | CatalogChange::CreateView(_)
            | CatalogChange::DropView { .. }
            | CatalogChange::CreateSchema { .. }
            | CatalogChange::DropSchema { .. }
            | CatalogChange::CreateSequence(_)
            | CatalogChange::AlterSequence(_)
            | CatalogChange::DropSequence { .. }
            | CatalogChange::CreateEnum(_)
            | CatalogChange::AlterEnum(_)
            | CatalogChange::DropEnum { .. }
            | CatalogChange::SetComment { .. } => {}
            CatalogChange::Batch(ops) => {
                for op in ops {
                    out.extend(op.conflict_contract());
                }
            }
        }
        out
    }

    /// Remaps every staged [`TableId`], [`rizzdb_core::IndexId`], and [`rizzdb_core::SequenceId`]
    /// inside `self` to its dense committed ID (exhaustive — zero `_ =>` wildcards).
    pub fn remap_staged_ids(
        &mut self,
        base_table_count: u32,
        base_index_count: u32,
        base_sequence_count: u32,
    ) -> Option<()> {
        match self {
            CatalogChange::CreateTable(def) => {
                def.remap_staged_ids(base_table_count, base_index_count, base_sequence_count)?;
            }
            CatalogChange::CreateTableWithIndexes { table, indexes } => {
                table.remap_staged_ids(base_table_count, base_index_count, base_sequence_count)?;
                for idx in indexes {
                    idx.remap_staged_ids(base_table_count, base_index_count)?;
                }
            }
            CatalogChange::CreateIndex(idx) => {
                idx.remap_staged_ids(base_table_count, base_index_count)?;
            }
            CatalogChange::DropIndex { index }
            | CatalogChange::IndexReady { index }
            | CatalogChange::IndexFailed { index, .. }
            | CatalogChange::RenameIndex { index, .. } => {
                *index = index.remap_staged(base_index_count)?;
            }
            CatalogChange::DropTable { table } => {
                *table = table.remap_staged(base_table_count)?;
            }
            CatalogChange::AlterTable { table, change } => {
                *table = table.remap_staged(base_table_count)?;
                change.remap_staged_ids(base_table_count, base_sequence_count)?;
            }
            CatalogChange::SetComment { target, .. } => {
                target.remap_staged_ids(base_table_count, base_index_count)?;
            }
            CatalogChange::Batch(ops) => {
                for op in ops {
                    op.remap_staged_ids(base_table_count, base_index_count, base_sequence_count)?;
                }
            }
            CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                def.remap_staged_ids(base_table_count, base_sequence_count)?;
            }
            CatalogChange::DropSequence { id, .. } => {
                *id = id.remap_staged(base_sequence_count)?;
            }
            CatalogChange::CreateView(def) => {
                def.remap_staged_ids(base_table_count, base_sequence_count)?;
            }
            CatalogChange::DropView { .. }
            | CatalogChange::CreateSchema { .. }
            | CatalogChange::DropSchema { .. }
            | CatalogChange::CreateEnum(_)
            | CatalogChange::AlterEnum(_)
            | CatalogChange::DropEnum { .. } => {}
        }
        Some(())
    }

    /// Returns `true` if any [`TableId`], [`rizzdb_core::IndexId`], or
    /// [`rizzdb_core::SequenceId`] inside `self` still carries `STAGED_ID_BIT` (used to enforce
    /// that zero staged IDs ever reach the WAL).
    #[must_use]
    pub fn has_staged_ids(&self) -> bool {
        let expr_has_staged_seq = |expr: &rizzdb_core::CatalogExpr| {
            let mut seqs = std::collections::BTreeSet::new();
            expr.collect_sequences(&mut seqs);
            seqs.into_iter().any(rizzdb_core::SequenceId::is_staged)
        };
        let table_has = |def: &TableDef| {
            def.id.is_staged()
                || def
                    .primary_key_index
                    .is_some_and(rizzdb_core::IndexId::is_staged)
                || def
                    .constraints
                    .foreign_keys
                    .iter()
                    .any(|fk| fk.parent_table.is_staged())
                || def
                    .constraints
                    .default_exprs
                    .values()
                    .any(expr_has_staged_seq)
                || def
                    .constraints
                    .checks
                    .iter()
                    .any(|ck| expr_has_staged_seq(&ck.expr))
        };
        let index_has = |idx: &IndexDef| idx.id.is_staged() || idx.table.is_staged();
        match self {
            CatalogChange::CreateTable(def) => table_has(def),
            CatalogChange::CreateTableWithIndexes { table, indexes } => {
                table_has(table) || indexes.iter().any(index_has)
            }
            CatalogChange::CreateIndex(idx) => index_has(idx),
            CatalogChange::DropIndex { index }
            | CatalogChange::IndexReady { index }
            | CatalogChange::IndexFailed { index, .. }
            | CatalogChange::RenameIndex { index, .. } => index.is_staged(),
            CatalogChange::DropTable { table } => table.is_staged(),
            CatalogChange::AlterTable { table, change } => {
                table.is_staged()
                    || match change {
                        rizzdb_core::SchemaChange::AddForeignKey { fk } => {
                            fk.parent_table.is_staged()
                        }
                        rizzdb_core::SchemaChange::DropForeignKeysReferencing { parent_table } => {
                            parent_table.is_staged()
                        }
                        rizzdb_core::SchemaChange::SetColumnDefault { expr, .. } => {
                            expr_has_staged_seq(expr)
                        }
                        rizzdb_core::SchemaChange::AddCheck { check } => {
                            expr_has_staged_seq(&check.expr)
                        }
                        rizzdb_core::SchemaChange::AddColumn { .. }
                        | rizzdb_core::SchemaChange::AddColumnBounded { .. }
                        | rizzdb_core::SchemaChange::RenameColumn { .. }
                        | rizzdb_core::SchemaChange::DropColumn { .. }
                        | rizzdb_core::SchemaChange::DropColumnDefault { .. }
                        | rizzdb_core::SchemaChange::RenameTable { .. }
                        | rizzdb_core::SchemaChange::DropCheck { .. }
                        | rizzdb_core::SchemaChange::DropForeignKey { .. }
                        | rizzdb_core::SchemaChange::RenameConstraint { .. }
                        | rizzdb_core::SchemaChange::ValidateConstraint { .. } => false,
                    }
            }
            CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                def.id.is_staged() || def.owned_by_id.is_some_and(|(t, _)| t.is_staged())
            }
            CatalogChange::DropSequence { id, .. } => id.is_staged(),
            CatalogChange::CreateView(def) => def.deps.iter().any(|dep| match dep {
                rizzdb_core::ViewDep::Table { table_id, .. } => table_id.is_staged(),
                rizzdb_core::ViewDep::Sequence { id } => id.is_staged(),
                rizzdb_core::ViewDep::View { .. } | rizzdb_core::ViewDep::Enum { .. } => false,
            }),
            CatalogChange::SetComment { target, .. } => match target {
                rizzdb_core::CommentTarget::Table(t)
                | rizzdb_core::CommentTarget::Column { table: t, .. }
                | rizzdb_core::CommentTarget::Constraint { table: t, .. } => t.is_staged(),
                rizzdb_core::CommentTarget::Index(i) => i.is_staged(),
                rizzdb_core::CommentTarget::Schema(_)
                | rizzdb_core::CommentTarget::View(_)
                | rizzdb_core::CommentTarget::ViewColumn { .. }
                | rizzdb_core::CommentTarget::Enum(_) => false,
            },
            CatalogChange::Batch(ops) => ops.iter().any(Self::has_staged_ids),
            CatalogChange::DropView { .. }
            | CatalogChange::CreateSchema { .. }
            | CatalogChange::DropSchema { .. }
            | CatalogChange::CreateEnum(_)
            | CatalogChange::AlterEnum(_)
            | CatalogChange::DropEnum { .. } => false,
        }
    }
}
