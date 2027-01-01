//! Table schemas, constraints, evolution, indexes, views, sequences, and rows.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

pub mod catalog_expr;
mod comment;
mod object_name;
mod objects;
#[cfg(test)]
mod tests;

use alloc::borrow::Cow;
use alloc::collections::{BTreeMap, BTreeSet};

use crate::error::{Error, Result};
use crate::ids::{ColumnId, IndexId, TableId, Timestamp};
use crate::key::Key;
use crate::value::Value;

pub use crate::types::DataType;
pub use catalog_expr::{
    CatalogDeparseCtx, CatalogExpr, ExprContext, IndexArithOp, IndexExpr, IndexKey,
    MAX_CATALOG_EXPR_DEPTH, MAX_CATALOG_EXPR_NODES, MAX_INDEX_EXPR_DEPTH, MAX_INDEX_EXPR_NODES,
};
pub use comment::{CommentTarget, MAX_COMMENT_BYTES, validate_comment_text};
pub use object_name::{ObjectName, ParsedObjectName};
pub use objects::{
    BitmapColumn, ENUM_SORT_STEP, EnumDef, EnumLabel, EnumPlacement, IdentityKind, IndexDef,
    IndexKind, MAX_BITMAP_COLUMNS, MAX_ENUM_LABEL_BYTES, MAX_ENUM_LABELS, MAX_INDEX_COLUMNS, Row,
    SequenceDef, ViewDef, ViewDep,
};

/// The most columns a primary key can have (docs/internals/storage-and-wal.md).
pub const MAX_KEY_COLUMNS: usize = 16;

/// Maximum byte length of a single persisted column default or `CHECK` expression.
pub const MAX_CONSTRAINT_EXPR_BYTES: usize = 16 * 1024;

/// Maximum combined byte length of all persisted constraint and default payloads on one table.
pub const MAX_TABLE_CONSTRAINT_EXPR_BYTES: usize = 64 * 1024;

fn total_constraint_expr_bytes(def: &TableDef) -> usize {
    let mut total = 0usize;
    for expr in def.constraints.default_exprs.values() {
        total = total.saturating_add(expr.estimated_bytes());
    }
    for default in def.evolution.defaults.values() {
        total = total.saturating_add(default.evolved_default_bytes());
    }
    for ck in &def.constraints.checks {
        total = total.saturating_add(ck.expr.estimated_bytes());
    }
    total
}

fn check_total_constraint_expr_bytes(def: &TableDef) -> Result<()> {
    if total_constraint_expr_bytes(def) > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "table constraint expressions exceed maximum total length (64 KiB)".to_owned(),
        });
    }
    Ok(())
}

fn check_evolved_default_len(def: &TableDef, default: &Value) -> Result<()> {
    let len = default.evolved_default_bytes();
    if len > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "column default value exceeds maximum length (16 KiB)".to_owned(),
        });
    }
    if total_constraint_expr_bytes(def).saturating_add(len) > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            kind: crate::SchemaErrorKind::InvalidDefinition,
            message: "table constraint expressions exceed maximum total length (64 KiB)".to_owned(),
        });
    }
    Ok(())
}

/// A column definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    /// Column name, unique within the table.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
    /// Whether the column accepts NULL.
    pub nullable: bool,
}

/// A persisted ID-bound SQL `CHECK` constraint on a table (`docs/internals/mvcc-and-transactions.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckConstraint {
    /// Optional explicit constraint name (`CONSTRAINT name CHECK (...)`).
    pub name: Option<String>,
    /// ID-bound boolean expression IR evaluated on every inserted or updated row.
    pub expr: CatalogExpr,
    /// Whether existing rows have been validated against this constraint (`pg_constraint.convalidated`).
    /// `false` when added with `NOT VALID` until `VALIDATE CONSTRAINT` succeeds.
    pub validated: bool,
}

impl CheckConstraint {
    /// Creates a validated `CHECK` constraint.
    #[must_use]
    pub fn new(name: Option<String>, expr: CatalogExpr) -> Self {
        Self {
            name,
            expr,
            validated: true,
        }
    }
}

/// Referential action taken on `ON DELETE` or `ON UPDATE` for a `FOREIGN KEY` constraint
/// (docs/internals/mvcc-and-transactions.md).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ForeignKeyAction {
    /// Reject parent delete/update while any child row references the parent key (`RESTRICT`;
    /// SQLSTATE `23001` in PostgreSQL 19).
    #[default]
    Restrict,
    /// Propagate parent delete (delete matching child rows) or parent key update (update child FK
    /// columns).
    Cascade,
    /// Set referencing child FK columns to `NULL` on parent delete or parent key update.
    SetNull,
    /// SQL default `NO ACTION`: reject parent delete/update while any child row references the
    /// parent key (SQLSTATE `23503`).
    NoAction,
    /// Set referencing child FK columns to their column defaults (or `NULL` if none) on parent
    /// delete or parent key update (`docs/internals/mvcc-and-transactions.md`).
    SetDefault,
}

impl ForeignKeyAction {
    /// Encodes the action as a stable catalog tag byte.
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Restrict => 0,
            Self::Cascade => 1,
            Self::SetNull => 2,
            Self::NoAction => 3,
            Self::SetDefault => 4,
        }
    }

    /// Decodes a catalog tag byte into a [`ForeignKeyAction`].
    pub fn from_u8(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Restrict),
            1 => Some(Self::Cascade),
            2 => Some(Self::SetNull),
            3 => Some(Self::NoAction),
            4 => Some(Self::SetDefault),
            _ => None,
        }
    }
}

/// A persisted `FOREIGN KEY` constraint stored on the referencing (child) table (docs/internals/mvcc-and-transactions.md).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyConstraint {
    /// Optional explicit constraint name (`CONSTRAINT <name> ...`).
    pub name: Option<String>,
    /// Referencing columns on the child table, in order.
    pub columns: Vec<ColumnId>,
    /// Referenced parent table ID (may equal the child table's own ID for self-references).
    pub parent_table: TableId,
    /// Referenced columns on the parent table, in 1-to-1 correspondence with `columns`.
    pub parent_columns: Vec<ColumnId>,
    /// Action taken when a referenced parent row is deleted.
    pub on_delete: ForeignKeyAction,
    /// Action taken when a referenced parent key is updated.
    pub on_update: ForeignKeyAction,
    /// Whether existing rows have been validated against this foreign key (`pg_constraint.convalidated`).
    /// `false` when added with `NOT VALID` until `VALIDATE CONSTRAINT` succeeds.
    pub validated: bool,
}

impl ForeignKeyConstraint {
    /// Sentinel `parent_table` used before `Engine::create_table_with_options` assigns the new
    /// table's [`TableId`] for self-referencing foreign keys.
    pub const SELF_TABLE_SENTINEL: TableId = TableId::new(u32::MAX);
}

/// Maximum declared character length for `VARCHAR(n)` / `CHARACTER VARYING(n)` (matches PostgreSQL).
pub const MAX_VARCHAR_LEN: u32 = 10_485_760;

/// Maximum declared fixed width for blank-padded `CHAR(n)` / `CHARACTER(n)` / `BPCHAR(n)`.
pub const MAX_CHAR_LEN: u32 = 65_536;

/// Persisted PostgreSQL-compatible character-length modifier (docs/internals/mvcc-and-transactions.md amendment).
///
/// Underlying storage stays [`DataType::Text`], while every write path and explicit `CAST`
/// enforces the declared bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnTypeBound {
    /// `VARCHAR(n)` / `CHARACTER VARYING(n)`: at most `n` Unicode scalar values (SQLSTATE `22001`).
    Varchar(u32),
    /// `CHAR(n)` / `CHARACTER(n)` / `BPCHAR(n)`: fixed `n` Unicode scalar values, blank-padded (SQLSTATE `22001`).
    Char(u32),
}

impl ColumnTypeBound {
    /// Whether this bound is structurally valid (bounded positive length for `Varchar`/`Char`).
    pub const fn is_valid(self) -> bool {
        match self {
            Self::Varchar(n) => n >= 1 && n <= MAX_VARCHAR_LEN,
            Self::Char(n) => n >= 1 && n <= MAX_CHAR_LEN,
        }
    }

    /// Whether this bound applies to `data_type`.
    pub const fn compatible_with(self, data_type: DataType) -> bool {
        matches!(
            (self, data_type),
            (Self::Varchar(_) | Self::Char(_), DataType::Text)
        )
    }

    /// Encodes the bound kind as a stable catalog tag byte.
    pub const fn tag(self) -> u8 {
        match self {
            Self::Varchar(_) => 3,
            Self::Char(_) => 4,
        }
    }

    /// Enforces this bound on SQL assignment (`INSERT`, `UPDATE`, `COPY`, `DEFAULT`, `ADD COLUMN`).
    ///
    /// Matches PostgreSQL rules: `VARCHAR(n)` / `CHAR(n)` trim trailing ASCII spaces beyond `n`
    /// and reject any non-space excess with [`Error::StringDataRightTruncation`] (`22001`);
    /// `CHAR(n)` right-pads shorter strings with ASCII spaces to `n` characters.
    pub fn enforce_assignment(self, value: Value) -> Result<Value> {
        let Value::Null = value else {
            return match (self, value) {
                (Self::Varchar(max), Value::Text(s)) => {
                    let limit = max as usize;
                    if let Some((cut, _)) = s.char_indices().nth(limit) {
                        if s[cut..].bytes().all(|b| b == b' ') {
                            Ok(Value::text(&s[..cut]))
                        } else {
                            Err(Error::StringDataRightTruncation {
                                kind: crate::CharTypeKind::Varchar,
                                max_len: max,
                            })
                        }
                    } else {
                        Ok(Value::Text(s))
                    }
                }
                (Self::Char(max), Value::Text(s)) => {
                    if max > MAX_CHAR_LEN {
                        return Err(Error::InvalidParameterValue {
                            message: format!(
                                "length for type character cannot exceed {MAX_CHAR_LEN} (got {max})"
                            ),
                        });
                    }
                    let limit = max as usize;
                    let mut count = 0usize;
                    let mut cut = None;
                    for (idx, _) in s.char_indices() {
                        if count == limit {
                            cut = Some(idx);
                            break;
                        }
                        count += 1;
                    }
                    if let Some(byte_cut) = cut {
                        if s[byte_cut..].bytes().all(|b| b == b' ') {
                            Ok(Value::text(&s[..byte_cut]))
                        } else {
                            Err(Error::StringDataRightTruncation {
                                kind: crate::CharTypeKind::Char,
                                max_len: max,
                            })
                        }
                    } else if count < limit {
                        let pad = limit - count;
                        let mut out = String::with_capacity(s.len().saturating_add(pad));
                        out.push_str(&s);
                        for _ in 0..pad {
                            out.push(' ');
                        }
                        Ok(Value::text(&out))
                    } else {
                        Ok(Value::Text(s))
                    }
                }
                (_, other) => Ok(other),
            };
        };
        Ok(Value::Null)
    }

    /// Enforces this bound on an explicit SQL `CAST` (`x::varchar(n)`, `x::char(n)`).
    ///
    /// Matches PostgreSQL rules: explicit `VARCHAR(n)` / `CHAR(n)` casts silently truncate to `n`
    /// characters (and `CHAR(n)` right-pads shorter values with spaces).
    pub fn enforce_cast(self, value: Value) -> Result<Value> {
        let Value::Null = value else {
            return match (self, value) {
                (Self::Varchar(max), Value::Text(s)) => {
                    let limit = max as usize;
                    if let Some((cut, _)) = s.char_indices().nth(limit) {
                        Ok(Value::text(&s[..cut]))
                    } else {
                        Ok(Value::Text(s))
                    }
                }
                (Self::Char(max), Value::Text(s)) => {
                    if max > MAX_CHAR_LEN {
                        return Err(Error::InvalidParameterValue {
                            message: format!(
                                "length for type character cannot exceed {MAX_CHAR_LEN} (got {max})"
                            ),
                        });
                    }
                    let limit = max as usize;
                    let mut count = 0usize;
                    let mut cut = None;
                    for (idx, _) in s.char_indices() {
                        if count == limit {
                            cut = Some(idx);
                            break;
                        }
                        count += 1;
                    }
                    if let Some(byte_cut) = cut {
                        Ok(Value::text(&s[..byte_cut]))
                    } else if count < limit {
                        let pad = limit - count;
                        let mut out = String::with_capacity(s.len().saturating_add(pad));
                        out.push_str(&s);
                        for _ in 0..pad {
                            out.push(' ');
                        }
                        Ok(Value::text(&out))
                    } else {
                        Ok(Value::Text(s))
                    }
                }
                (_, other) => Ok(other),
            };
        };
        Ok(Value::Null)
    }

    /// Validates that an already-normalized stored value satisfies this bound (called from
    /// [`TableDef::check_row`] so raw write APIs cannot bypass persisted bounds).
    pub fn check_stored(self, value: &Value) -> Result<()> {
        match (self, value) {
            (_, Value::Null) => Ok(()),
            (Self::Varchar(max), Value::Text(s)) => {
                if s.chars().count() > max as usize {
                    Err(Error::StringDataRightTruncation {
                        kind: crate::CharTypeKind::Varchar,
                        max_len: max,
                    })
                } else {
                    Ok(())
                }
            }
            (Self::Char(max), Value::Text(s)) => {
                if s.chars().count() > max as usize {
                    Err(Error::StringDataRightTruncation {
                        kind: crate::CharTypeKind::Char,
                        max_len: max,
                    })
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }
}

/// Persisted SQL table defaults, type bounds, and constraints (docs/internals/mvcc-and-transactions.md).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableConstraints {
    /// Per-column ID-bound SQL `DEFAULT <expr>` IR keyed by [`ColumnId`].
    pub default_exprs: BTreeMap<ColumnId, CatalogExpr>,
    /// Table-level and column-level `CHECK (...)` constraints.
    pub checks: Vec<CheckConstraint>,
    /// Table-level and column-level `FOREIGN KEY (...) REFERENCES ...` constraints.
    pub foreign_keys: Vec<ForeignKeyConstraint>,
    /// Per-column persisted range or length bounds (`SMALLINT`, `INT`, `VARCHAR(n)`, `CHAR(n)`).
    pub type_bounds: BTreeMap<ColumnId, ColumnTypeBound>,
    /// Columns whose `DEFAULT` was explicitly dropped via `ALTER TABLE ... DROP DEFAULT`
    /// (suppresses fallback to historical `ADD COLUMN` backfill values in `evolution.defaults`).
    pub dropped_defaults: BTreeSet<ColumnId>,
}

impl TableConstraints {
    /// Whether this table defines neither SQL default expressions, type bounds, nor constraints.
    pub fn is_empty(&self) -> bool {
        self.default_exprs.is_empty()
            && self.checks.is_empty()
            && self.foreign_keys.is_empty()
            && self.type_bounds.is_empty()
            && self.dropped_defaults.is_empty()
    }

    /// Whether any `CHECK` or `FOREIGN KEY` constraint is marked `NOT VALID` (`validated == false`).
    #[must_use]
    pub fn has_unvalidated(&self) -> bool {
        self.checks.iter().any(|c| !c.validated) || self.foreign_keys.iter().any(|fk| !fk.validated)
    }
}

/// A table definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDef {
    /// Table identifier.
    pub id: TableId,
    /// Canonical table identity `(schema, name)`.
    pub name: ObjectName,
    /// Column slots in order; a [`ColumnId`] indexes this list. The list is append-only
    /// (ADR-0020): a later definition of the table never removes or reorders a slot.
    pub columns: Vec<ColumnDef>,
    /// The primary key: 0..=16 ([`MAX_KEY_COLUMNS`]) distinct live NOT NULL columns of key
    /// types ([`DataType::is_key_type`], docs/internals/storage-and-wal.md), in key order. Empty for a table without a
    /// primary key. No key column can be dropped ([`TableDef::evolve`]).
    pub primary_key: Vec<ColumnId>,
    /// Catalog-owned ordered unique index backing [`Self::primary_key`] (`ADR-0090`).
    /// Always `Some(_)` iff `!primary_key.is_empty()`.
    pub primary_key_index: Option<IndexId>,
    /// How the table's authority stores its rows: chosen at creation and recorded in its
    /// `CreateTable` record, never changed.
    pub storage: TableStorage,
    /// The schema changes since creation (empty for a created table; ADR-0020).
    pub evolution: Evolution,
    /// Persisted SQL column default expressions and `CHECK` constraints (docs/internals/mvcc-and-transactions.md).
    pub constraints: TableConstraints,
}

/// Schema changes of a table since its creation (ADR-0020). A slot added after creation has a
/// default (what rows stored before the `ADD` read there); a dropped slot keeps its place, reads
/// `Null` and is invisible to names and `SELECT *`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evolution {
    /// The default of every slot added after creation (`Null` only for nullable slots).
    pub defaults: BTreeMap<ColumnId, Value>,
    /// The commit timestamp of every dropped slot's drop.
    pub dropped: BTreeMap<ColumnId, Timestamp>,
    /// The catalog version of the newest `ADD` or `DROP` (0: none): a writer whose snapshot's
    /// catalog version is below it fails with `SchemaChanged`.
    pub shape_version: u64,
}

/// One DDL change of a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaChange {
    /// `ADD COLUMN` with a default.
    AddColumn {
        /// The new slot's definition.
        column: ColumnDef,
        /// What rows stored before the change read in the slot.
        default: Value,
    },
    /// `ADD COLUMN` with a default and a persisted [`ColumnTypeBound`] (docs/internals/mvcc-and-transactions.md amendment).
    AddColumnBounded {
        /// The new slot's definition.
        column: ColumnDef,
        /// What rows stored before the change read in the slot.
        default: Value,
        /// Persisted range or length bound enforced on writes to the new column.
        type_bound: ColumnTypeBound,
    },
    /// `RENAME COLUMN`.
    RenameColumn {
        /// The slot.
        column: ColumnId,
        /// Its new name.
        name: String,
    },
    /// `DROP COLUMN`.
    DropColumn {
        /// The slot.
        column: ColumnId,
    },
    /// Drops every foreign-key constraint on this table referencing `parent_table`
    /// (`DROP TABLE parent CASCADE` / `DROP SCHEMA s CASCADE`; `docs/internals/mvcc-and-transactions.md`).
    DropForeignKeysReferencing {
        /// Referenced parent table whose incoming FKs are removed.
        parent_table: TableId,
    },
    /// Clears the `DEFAULT` expression on `column` (`DROP SEQUENCE ... CASCADE` / `ALTER COLUMN DROP DEFAULT`; `docs/internals/mvcc-and-transactions.md`, `docs/internals/mvcc-and-transactions.md`).
    DropColumnDefault {
        /// Column whose default is cleared.
        column: ColumnId,
    },
    /// `ALTER TABLE ... RENAME TO new_name` (docs/internals/mvcc-and-transactions.md amendment).
    RenameTable {
        /// New qualified/canonical table name in the same schema.
        name: String,
    },
    /// `ALTER TABLE ... ALTER COLUMN col SET DEFAULT expr` (docs/internals/mvcc-and-transactions.md amendment).
    SetColumnDefault {
        /// Target column slot.
        column: ColumnId,
        /// Persisted ID-bound default expression IR.
        expr: CatalogExpr,
    },
    /// `ALTER TABLE ... ADD [CONSTRAINT name] CHECK (...) [NOT VALID]` (docs/internals/mvcc-and-transactions.md amendment).
    AddCheck {
        /// New `CHECK` constraint definition.
        check: CheckConstraint,
    },
    /// `ALTER TABLE ... ADD [CONSTRAINT name] FOREIGN KEY (...) [NOT VALID]` (docs/internals/mvcc-and-transactions.md amendment).
    AddForeignKey {
        /// New `FOREIGN KEY` constraint definition.
        fk: ForeignKeyConstraint,
    },
    /// `ALTER TABLE ... DROP CONSTRAINT name` for a `CHECK` constraint (docs/internals/mvcc-and-transactions.md amendment).
    DropCheck {
        /// Effective constraint name to drop (case-insensitive match).
        name: String,
    },
    /// `ALTER TABLE ... DROP CONSTRAINT name` for a `FOREIGN KEY` constraint (docs/internals/mvcc-and-transactions.md amendment).
    DropForeignKey {
        /// Effective constraint name to drop (case-insensitive match).
        name: String,
    },
    /// `ALTER TABLE ... RENAME CONSTRAINT old_name TO new_name` for `CHECK`/`FOREIGN KEY` (docs/internals/mvcc-and-transactions.md amendment).
    RenameConstraint {
        /// Current constraint name (case-insensitive match).
        old_name: String,
        /// New constraint name.
        new_name: String,
    },
    /// `ALTER TABLE ... VALIDATE CONSTRAINT name` (marks a `NOT VALID` `CHECK`/`FK` validated; docs/internals/mvcc-and-transactions.md amendment).
    ValidateConstraint {
        /// Constraint name to mark validated (case-insensitive match).
        name: String,
    },
}

/// Complete MVCC conflict and physical-shape contract for one [`SchemaChange`] variant
/// (exhaustive — zero `_ =>` wildcards).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchemaConflictContract {
    /// Whether this change alters the table's physical column layout (row slot count/offsets;
    /// used by row decoders, WAL replay, and `ADR-0020` puts-only `shape_version` checks).
    pub changes_physical_shape: bool,
    /// Whether concurrent DML transactions writing to the altered table (including `DELETE`s)
    /// whose snapshot predates this change must abort with `SchemaChanged`.
    pub fences_concurrent_dml_on_table: bool,
    /// Optional referenced FK parent table whose concurrent DML transactions (including `DELETE`s)
    /// with snapshots predating this change must abort with `SchemaChanged`.
    pub fences_concurrent_dml_on_fk_parent: Option<TableId>,
    /// Whether committing this change requires the altered table to have had no concurrent DML
    /// mutation or bulk load after `read_ts` (FCW `WriteConflict`).
    pub requires_table_unmutated_since_read_ts: bool,
    /// Optional referenced FK parent table that must have had no concurrent DML mutation or bulk
    /// load after `read_ts` when committing this change (FCW `WriteConflict`).
    pub requires_fk_parent_unmutated: Option<TableId>,
    /// Whether this change validates a `NOT VALID` constraint by name (`ValidateConstraint`), so
    /// the caller must also inspect the named constraint on the table and include any referenced
    /// FK parent table in both DML fences and unmutated-table FCW checks.
    pub validates_constraint_by_name: bool,
}

impl SchemaChange {
    /// Returns the exhaustive MVCC conflict and physical-shape contract for `self` applied to
    /// `table` (zero `_ =>` wildcards: adding a new [`SchemaChange`] variant requires explicitly
    /// classifying its conflict semantics here).
    #[must_use]
    pub fn conflict_contract(&self, table: TableId) -> SchemaConflictContract {
        match self {
            SchemaChange::AddColumn { column, default }
            | SchemaChange::AddColumnBounded {
                column, default, ..
            } => SchemaConflictContract {
                changes_physical_shape: true,
                requires_table_unmutated_since_read_ts: !column.nullable && *default == Value::Null,
                ..SchemaConflictContract::default()
            },
            SchemaChange::DropColumn { .. } => SchemaConflictContract {
                changes_physical_shape: true,
                ..SchemaConflictContract::default()
            },
            SchemaChange::AddCheck { check } => SchemaConflictContract {
                fences_concurrent_dml_on_table: true,
                requires_table_unmutated_since_read_ts: check.validated,
                ..SchemaConflictContract::default()
            },
            SchemaChange::AddForeignKey { fk } => {
                let external_parent = (fk.parent_table
                    != ForeignKeyConstraint::SELF_TABLE_SENTINEL
                    && fk.parent_table != table)
                    .then_some(fk.parent_table);
                SchemaConflictContract {
                    fences_concurrent_dml_on_table: true,
                    fences_concurrent_dml_on_fk_parent: external_parent,
                    requires_table_unmutated_since_read_ts: fk.validated,
                    requires_fk_parent_unmutated: fk.validated.then_some(external_parent).flatten(),
                    ..SchemaConflictContract::default()
                }
            }
            SchemaChange::ValidateConstraint { .. } => SchemaConflictContract {
                fences_concurrent_dml_on_table: true,
                requires_table_unmutated_since_read_ts: true,
                validates_constraint_by_name: true,
                ..SchemaConflictContract::default()
            },
            SchemaChange::RenameColumn { .. }
            | SchemaChange::DropForeignKeysReferencing { .. }
            | SchemaChange::DropColumnDefault { .. }
            | SchemaChange::RenameTable { .. }
            | SchemaChange::SetColumnDefault { .. }
            | SchemaChange::DropCheck { .. }
            | SchemaChange::DropForeignKey { .. }
            | SchemaChange::RenameConstraint { .. } => SchemaConflictContract::default(),
        }
    }

    /// Whether the change alters the table's physical shape (`ADD` or `DROP COLUMN`; ADR-0020).
    #[must_use]
    pub fn changes_shape(&self) -> bool {
        self.conflict_contract(TableId::ZERO).changes_physical_shape
    }

    /// Remaps any staged [`TableId`] or [`crate::SequenceId`] embedded in `self` to its dense
    /// committed ID.
    pub fn remap_staged_ids(
        &mut self,
        base_table_count: u32,
        base_sequence_count: u32,
    ) -> Option<()> {
        match self {
            SchemaChange::DropForeignKeysReferencing { parent_table } => {
                *parent_table = parent_table.remap_staged(base_table_count)?;
            }
            SchemaChange::AddForeignKey { fk } => {
                fk.parent_table = fk.parent_table.remap_staged(base_table_count)?;
            }
            SchemaChange::SetColumnDefault { expr, .. } => {
                expr.remap_staged_ids(base_sequence_count)?;
            }
            SchemaChange::AddCheck { check } => {
                check.expr.remap_staged_ids(base_sequence_count)?;
            }
            SchemaChange::AddColumn { .. }
            | SchemaChange::AddColumnBounded { .. }
            | SchemaChange::RenameColumn { .. }
            | SchemaChange::DropColumn { .. }
            | SchemaChange::DropColumnDefault { .. }
            | SchemaChange::RenameTable { .. }
            | SchemaChange::DropCheck { .. }
            | SchemaChange::DropForeignKey { .. }
            | SchemaChange::RenameConstraint { .. }
            | SchemaChange::ValidateConstraint { .. } => {}
        }
        Some(())
    }
}

/// The storage kind of a table's authority (docs/internals/mvcc-and-transactions.md, ADR-0014). Recorded in the table's
/// `CreateTable` record (`kind_version` 2 for [`TableStorage::Lsm`]; a version 1 record means
/// [`TableStorage::Reference`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TableStorage {
    /// The reference authority (full-state files).
    #[default]
    Reference,
    /// The LSM row store (runs named in the manifest).
    Lsm,
    /// A column-primary table: an LSM table whose row-tree runs store their blocks column-wise
    /// (ADR-0015; catalog storage tag 3).
    Column,
}

impl TableStorage {
    /// Whether the table is an LSM table (row-primary or column-primary).
    pub fn is_lsm(self) -> bool {
        matches!(self, TableStorage::Lsm | TableStorage::Column)
    }
}

impl TableDef {
    /// Remaps any staged [`TableId`], [`IndexId`], or [`crate::SequenceId`] inside `self` (its
    /// own ID, `primary_key_index`, foreign-key `parent_table` references, and `SequenceRef`s
    /// inside `default_exprs` and `checks`) to dense committed IDs.
    pub fn remap_staged_ids(
        &mut self,
        base_table_count: u32,
        base_index_count: u32,
        base_sequence_count: u32,
    ) -> Option<()> {
        self.id = self.id.remap_staged(base_table_count)?;
        if let Some(pk) = &mut self.primary_key_index {
            *pk = pk.remap_staged(base_index_count)?;
        }
        for fk in &mut self.constraints.foreign_keys {
            fk.parent_table = fk.parent_table.remap_staged(base_table_count)?;
        }
        for expr in self.constraints.default_exprs.values_mut() {
            expr.remap_staged_ids(base_sequence_count)?;
        }
        for ck in &mut self.constraints.checks {
            ck.expr.remap_staged_ids(base_sequence_count)?;
        }
        Some(())
    }

    /// Whether slot `c` is dropped.
    pub fn is_dropped(&self, c: ColumnId) -> bool {
        self.evolution.dropped.contains_key(&c)
    }

    /// Whether slot `c` accepts `Null`: a nullable column or a dropped slot.
    pub fn accepts_null(&self, c: ColumnId) -> bool {
        self.is_dropped(c) || self.columns.get(c.index()).is_some_and(|d| d.nullable)
    }

    /// The live slots in slot order (name binding, `SELECT *`).
    pub fn live_columns(&self) -> impl Iterator<Item = (ColumnId, &ColumnDef)> {
        self.columns.iter().enumerate().filter_map(|(i, d)| {
            let c = ColumnId::new(u16::try_from(i).ok()?);
            (!self.is_dropped(c)).then_some((c, d))
        })
    }

    /// The live slot named `name`.
    pub fn live_column_named(&self, name: &str) -> Option<ColumnId> {
        self.live_columns()
            .find(|(_, d)| d.name == name)
            .map(|(c, _)| c)
    }

    /// The value a row without slot `c` holds there: its default, else `Null`.
    pub fn default_of(&self, c: ColumnId) -> &Value {
        static NULL: Value = Value::Null;
        self.evolution.defaults.get(&c).unwrap_or(&NULL)
    }

    /// Fallback literal default for new `INSERT`s when `constraints.default_exprs` has no entry
    /// for `c`. Returns `Value::Null` when `c`'s default was explicitly dropped via `ALTER TABLE
    /// ... DROP DEFAULT`, while preserving `default_of(c)` for historical row conformation.
    pub fn insert_default_fallback(&self, c: ColumnId) -> &Value {
        static NULL: Value = Value::Null;
        if self.constraints.dropped_defaults.contains(&c) {
            &NULL
        } else {
            self.default_of(c)
        }
    }

    /// Effective PostgreSQL constraint name for `self.constraints.checks[idx]`.
    #[must_use]
    pub fn effective_check_name(&self, idx: usize) -> String {
        if let Some(name) = self.constraints.checks[idx].name.as_ref() {
            return name.clone();
        }
        format!("{}_check_{}", self.name.name(), idx + 1)
    }

    /// Effective PostgreSQL constraint name for `fk`.
    #[must_use]
    pub fn effective_fk_name(&self, fk: &ForeignKeyConstraint) -> String {
        if let Some(name) = fk.name.as_ref() {
            return name.clone();
        }
        let mut s = String::from(self.name.name());
        for &cid in &fk.columns {
            if let Some(col) = self.columns.get(cid.index()) {
                s.push('_');
                s.push_str(&col.name);
            }
        }
        s.push_str("_fkey");
        s
    }

    /// `row` as a row of this definition: missing trailing slots padded with their defaults,
    /// slots beyond `columns.len()` cut, dropped slots `Null`. Borrows when the row already
    /// conforms.
    pub fn conform<'r>(&self, row: &'r Row) -> Cow<'r, Row> {
        let n = self.columns.len();
        let values = row.values();
        let dropped_set = self.evolution.dropped.keys().any(|c| {
            values
                .get(c.index())
                .is_some_and(|v| !matches!(v, Value::Null))
                || row.blob_at(c.index()).is_some()
        });
        let extra_blob = row.blobs().iter().any(|(s, _, _)| usize::from(*s) >= n);
        if values.len() == n && !dropped_set && !extra_blob {
            return Cow::Borrowed(row);
        }
        let out = (0..n)
            .map(|i| {
                let c = ColumnId::new(u16::try_from(i).expect("slot count fits u16"));
                if self.is_dropped(c) {
                    Value::Null
                } else {
                    values
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| self.default_of(c).clone())
                }
            })
            .collect();
        if !row.has_blobs() {
            return Cow::Owned(Row::new(out));
        }
        let kept_blobs: Vec<_> = row
            .blobs()
            .iter()
            .copied()
            .filter(|(s, _, _)| usize::from(*s) < n && !self.is_dropped(ColumnId::new(*s)))
            .collect();
        Cow::Owned(Row::with_blobs(out, kept_blobs))
    }

    /// The definition after `change`, committed at `ts` with catalog version `version`.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` for an unknown or dropped slot, a duplicate or empty name, a default of
    /// the wrong type or `Null` for a NOT NULL column, a drop of a primary-key column, or too
    /// many slots.
    pub fn evolve(&self, change: &SchemaChange, ts: Timestamp, version: u64) -> Result<TableDef> {
        let invalid = |message: String| {
            Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message,
            })
        };
        let mut next = self.clone();
        let live = |c: ColumnId| c.index() < self.columns.len() && !self.is_dropped(c);
        let name_free = |name: &str, except: Option<ColumnId>| {
            !name.is_empty()
                && self
                    .live_columns()
                    .all(|(c, d)| Some(c) == except || d.name != name)
        };
        let dup_col = |message: String| {
            Err(Error::schema_error(
                crate::SchemaErrorKind::DuplicateColumn,
                message,
            ))
        };
        match change {
            SchemaChange::AddColumn { column, default } => {
                if column.name.is_empty() {
                    return invalid(format!("column name {:?} empty or taken", column.name));
                }
                if !name_free(&column.name, None) {
                    return dup_col(format!("column name {:?} empty or taken", column.name));
                }
                if !column.data_type.is_valid() {
                    return invalid(format!("invalid type {:?}", column.data_type));
                }
                match default {
                    Value::Null => {}
                    v if !column.data_type.admits(v) => {
                        return invalid("default of another type".into());
                    }
                    _ => {}
                }
                if self.columns.len() >= usize::from(u16::MAX) {
                    return invalid("too many columns".into());
                }
                check_evolved_default_len(&next, default)?;
                let c = ColumnId::new(u16::try_from(self.columns.len()).expect("checked"));
                next.columns.push(column.clone());
                next.evolution.defaults.insert(c, default.clone());
            }
            SchemaChange::AddColumnBounded {
                column,
                default,
                type_bound,
            } => {
                if column.name.is_empty() {
                    return invalid(format!("column name {:?} empty or taken", column.name));
                }
                if !name_free(&column.name, None) {
                    return dup_col(format!("column name {:?} empty or taken", column.name));
                }
                if !column.data_type.is_valid() {
                    return invalid(format!("invalid type {:?}", column.data_type));
                }
                if !type_bound.is_valid() || !type_bound.compatible_with(column.data_type) {
                    return invalid(format!(
                        "invalid type bound {type_bound:?} for column type {:?}",
                        column.data_type
                    ));
                }
                let normalized_default = match default {
                    Value::Null => Value::Null,
                    v if !column.data_type.admits(v) => {
                        return invalid("default of another type".into());
                    }
                    v => type_bound.enforce_assignment(v.clone())?,
                };
                if self.columns.len() >= usize::from(u16::MAX) {
                    return invalid("too many columns".into());
                }
                check_evolved_default_len(&next, &normalized_default)?;
                let c = ColumnId::new(u16::try_from(self.columns.len()).expect("checked"));
                next.columns.push(column.clone());
                next.evolution.defaults.insert(c, normalized_default);
                next.constraints.type_bounds.insert(c, *type_bound);
            }
            SchemaChange::RenameColumn { column, name } => {
                if !live(*column) {
                    return invalid(format!("no live column {column}"));
                }
                if name.is_empty() {
                    return invalid(format!("column name {name:?} empty or taken"));
                }
                if !name_free(name, Some(*column)) {
                    return dup_col(format!("column name {name:?} empty or taken"));
                }
                // `CheckConstraint.expr` binds columns by durable `ColumnId`, so renaming a
                // column requires zero constraint expression rewriting.
                next.columns[column.index()].name.clone_from(name);
            }
            SchemaChange::DropColumn { column } => {
                if !live(*column) {
                    return invalid(format!("no live column {column}"));
                }
                if self.is_key_column(*column) {
                    return invalid("a primary key column cannot be dropped".into());
                }
                let col_name = &self.columns[column.index()].name;
                if self
                    .constraints
                    .checks
                    .iter()
                    .any(|ck| ck.expr.references_column(*column))
                {
                    return Err(Error::DependentObjectsStillExist {
                        message: format!(
                            "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                        ),
                    });
                }
                next.evolution.dropped.insert(*column, ts);
                next.constraints.default_exprs.remove(column);
                next.constraints.dropped_defaults.remove(column);
                next.constraints.type_bounds.remove(column);
            }
            SchemaChange::DropForeignKeysReferencing { parent_table } => {
                next.constraints
                    .foreign_keys
                    .retain(|fk| fk.parent_table != *parent_table);
            }
            SchemaChange::DropColumnDefault { column } => {
                if !live(*column) {
                    return invalid(format!("no live column {column}"));
                }
                next.constraints.default_exprs.remove(column);
                next.constraints.dropped_defaults.insert(*column);
            }
            SchemaChange::RenameTable { name } => {
                if name.is_empty() {
                    return invalid("empty table name".into());
                }
                next.name.name.clone_from(name);
            }
            SchemaChange::SetColumnDefault { column, expr } => {
                if !live(*column) {
                    return invalid(format!("no live column {column}"));
                }
                expr.validate_in_context(ExprContext::Default, None)?;
                if expr.estimated_bytes() > MAX_CONSTRAINT_EXPR_BYTES {
                    return invalid(
                        "column default expression exceeds maximum length (16 KiB)".into(),
                    );
                }
                next.constraints.dropped_defaults.remove(column);
                next.constraints.default_exprs.insert(*column, expr.clone());
                check_total_constraint_expr_bytes(&next)?;
            }
            SchemaChange::AddCheck { check } => {
                if let Some(cname) = &check.name {
                    if cname.is_empty() {
                        return invalid("empty constraint name".into());
                    }
                    let dup = self
                        .constraints
                        .checks
                        .iter()
                        .enumerate()
                        .any(|(i, _)| self.effective_check_name(i) == *cname)
                        || self
                            .constraints
                            .foreign_keys
                            .iter()
                            .any(|fk| self.effective_fk_name(fk) == *cname);
                    if dup {
                        return Err(Error::schema_error(
                            crate::SchemaErrorKind::DuplicateObject,
                            format!(
                                "constraint {cname:?} for relation {:?} already exists",
                                self.name
                            ),
                        ));
                    }
                }
                check
                    .expr
                    .validate_in_context(ExprContext::Check, Some(self))?;
                if check.expr.estimated_bytes() > MAX_CONSTRAINT_EXPR_BYTES {
                    return invalid(
                        "CHECK constraint expression exceeds maximum length (16 KiB)".into(),
                    );
                }
                next.constraints.checks.push(check.clone());
                check_total_constraint_expr_bytes(&next)?;
            }
            SchemaChange::AddForeignKey { fk } => {
                if fk.columns.is_empty() || fk.columns.len() != fk.parent_columns.len() {
                    return invalid("invalid foreign key column list".into());
                }
                for &cid in &fk.columns {
                    if !live(cid) {
                        return invalid(format!("foreign key references non-live column {cid}"));
                    }
                }
                if let Some(cname) = &fk.name {
                    if cname.is_empty() {
                        return invalid("empty constraint name".into());
                    }
                    let dup = self
                        .constraints
                        .checks
                        .iter()
                        .enumerate()
                        .any(|(i, _)| self.effective_check_name(i) == *cname)
                        || self
                            .constraints
                            .foreign_keys
                            .iter()
                            .any(|f| self.effective_fk_name(f) == *cname);
                    if dup {
                        return Err(Error::schema_error(
                            crate::SchemaErrorKind::DuplicateObject,
                            format!(
                                "constraint {cname:?} for relation {:?} already exists",
                                self.name
                            ),
                        ));
                    }
                }
                next.constraints.foreign_keys.push(fk.clone());
            }
            SchemaChange::DropCheck { name } => {
                let pos = self
                    .constraints
                    .checks
                    .iter()
                    .enumerate()
                    .position(|(i, _)| self.effective_check_name(i) == *name)
                    .ok_or_else(|| {
                        Error::query_error(
                            crate::QueryErrorKind::UndefinedObject,
                            format!(
                                "constraint {name:?} of relation {:?} does not exist",
                                self.name
                            ),
                        )
                    })?;
                next.constraints.checks.remove(pos);
            }
            SchemaChange::DropForeignKey { name } => {
                let pos = self
                    .constraints
                    .foreign_keys
                    .iter()
                    .position(|fk| self.effective_fk_name(fk) == *name)
                    .ok_or_else(|| {
                        Error::query_error(
                            crate::QueryErrorKind::UndefinedObject,
                            format!(
                                "constraint {name:?} of relation {:?} does not exist",
                                self.name
                            ),
                        )
                    })?;
                next.constraints.foreign_keys.remove(pos);
            }
            SchemaChange::RenameConstraint { old_name, new_name } => {
                if new_name.is_empty() {
                    return invalid("empty constraint name".into());
                }
                if old_name != new_name {
                    let dup = self
                        .constraints
                        .checks
                        .iter()
                        .enumerate()
                        .any(|(i, _)| self.effective_check_name(i) == *new_name)
                        || self
                            .constraints
                            .foreign_keys
                            .iter()
                            .any(|fk| self.effective_fk_name(fk) == *new_name);
                    if dup {
                        return Err(Error::schema_error(
                            crate::SchemaErrorKind::DuplicateObject,
                            format!(
                                "constraint {new_name:?} for relation {:?} already exists",
                                self.name
                            ),
                        ));
                    }
                }
                if let Some(pos) = self
                    .constraints
                    .checks
                    .iter()
                    .enumerate()
                    .position(|(i, _)| self.effective_check_name(i) == *old_name)
                {
                    next.constraints.checks[pos].name = Some(new_name.clone());
                } else if let Some(pos) = self
                    .constraints
                    .foreign_keys
                    .iter()
                    .position(|fk| self.effective_fk_name(fk) == *old_name)
                {
                    next.constraints.foreign_keys[pos].name = Some(new_name.clone());
                } else {
                    return Err(Error::query_error(
                        crate::QueryErrorKind::UndefinedObject,
                        format!(
                            "constraint {old_name:?} of relation {:?} does not exist",
                            self.name
                        ),
                    ));
                }
            }
            SchemaChange::ValidateConstraint { name } => {
                if let Some(pos) = self
                    .constraints
                    .checks
                    .iter()
                    .enumerate()
                    .position(|(i, _)| self.effective_check_name(i) == *name)
                {
                    next.constraints.checks[pos].validated = true;
                } else if let Some(pos) = self
                    .constraints
                    .foreign_keys
                    .iter()
                    .position(|fk| self.effective_fk_name(fk) == *name)
                {
                    next.constraints.foreign_keys[pos].validated = true;
                } else {
                    return Err(Error::query_error(
                        crate::QueryErrorKind::UndefinedObject,
                        format!(
                            "constraint {name:?} of relation {:?} does not exist",
                            self.name
                        ),
                    ));
                }
            }
        }
        if change.changes_shape() {
            next.evolution.shape_version = version;
        }
        Ok(next)
    }

    /// Checks the definition's structural rules.
    pub fn validate(&self) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: message.to_owned(),
            })
        };
        if self.name.is_empty() {
            return invalid("empty table name");
        }
        if self.columns.is_empty() {
            return invalid("table has no columns");
        }
        if self.columns.len() > usize::from(u16::MAX) {
            return invalid("too many columns");
        }
        if !self.columns.iter().all(|c| c.data_type.is_valid()) {
            return invalid("invalid column type (a decimal needs 1 ≤ p ≤ 38 and s ≤ p)");
        }
        let mut names = BTreeSet::new();
        for (_, column) in self.live_columns() {
            if column.name.is_empty() {
                return invalid("empty column name");
            }
            if !names.insert(column.name.as_str()) {
                return Err(Error::schema_error(
                    crate::SchemaErrorKind::DuplicateColumn,
                    "duplicate column name",
                ));
            }
        }
        if self.primary_key.len() > MAX_KEY_COLUMNS {
            return invalid("primary key has more than 16 columns");
        }
        if self.primary_key_index.is_some() != !self.primary_key.is_empty() {
            return invalid("primary key index presence must match primary key columns");
        }
        let mut seen = BTreeSet::new();
        for &c in &self.primary_key {
            let Some(pk) = self.columns.get(c.index()) else {
                return invalid("primary key column out of range");
            };
            if !seen.insert(c) {
                return invalid("duplicate primary key column");
            }
            if self.is_dropped(c) {
                return invalid("primary key column is dropped");
            }
            if pk.nullable {
                return invalid("primary key column is nullable");
            }
            if !pk.data_type.is_key_type() {
                return invalid(
                    "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)",
                );
            }
        }
        let mut total_expr_bytes = 0usize;
        for (&col, expr) in &self.constraints.default_exprs {
            if col.index() >= self.columns.len() || self.is_dropped(col) {
                return invalid("default expression references invalid or dropped column");
            }
            expr.validate_in_context(ExprContext::Default, None)?;
            let len = expr.estimated_bytes();
            if len > MAX_CONSTRAINT_EXPR_BYTES {
                return invalid("column default expression exceeds maximum length (16 KiB)");
            }
            total_expr_bytes = total_expr_bytes.saturating_add(len);
        }
        for (&col, default) in &self.evolution.defaults {
            if col.index() >= self.columns.len() {
                return invalid("evolved default references invalid column");
            }
            let len = default.evolved_default_bytes();
            if len > MAX_CONSTRAINT_EXPR_BYTES {
                return invalid("column default value exceeds maximum length (16 KiB)");
            }
            total_expr_bytes = total_expr_bytes.saturating_add(len);
        }
        for ck in &self.constraints.checks {
            ck.expr
                .validate_in_context(ExprContext::Check, Some(self))?;
            let len = ck.expr.estimated_bytes();
            if len > MAX_CONSTRAINT_EXPR_BYTES {
                return invalid("CHECK constraint expression exceeds maximum length (16 KiB)");
            }
            total_expr_bytes = total_expr_bytes.saturating_add(len);
        }
        if total_expr_bytes > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
            return invalid("table constraint expressions exceed maximum total length (64 KiB)");
        }
        for fk in &self.constraints.foreign_keys {
            if fk.columns.is_empty() || fk.columns.len() != fk.parent_columns.len() {
                return invalid(
                    "foreign key column count must be non-empty and match parent columns",
                );
            }
            let mut seen = BTreeSet::new();
            for &col in &fk.columns {
                if col.index() >= self.columns.len() || self.is_dropped(col) {
                    return invalid("foreign key references invalid or dropped column");
                }
                if !seen.insert(col) {
                    return Err(Error::schema_error(
                        crate::SchemaErrorKind::DuplicateColumn,
                        "duplicate column in foreign key",
                    ));
                }
            }
        }
        for (&col, &bound) in &self.constraints.type_bounds {
            if col.index() >= self.columns.len() || self.is_dropped(col) {
                return invalid("type bound references invalid or dropped column");
            }
            if !bound.is_valid() || !bound.compatible_with(self.columns[col.index()].data_type) {
                return invalid("invalid or incompatible column type bound");
            }
        }
        Ok(())
    }

    /// Normalizes and validates every column with a persisted [`ColumnTypeBound`] on assignment
    /// (`INSERT`, `UPDATE`, `COPY`, `DEFAULT`, `insert_rows`, `bulk_load`).
    pub fn apply_type_bounds(&self, values: &mut [Value]) -> Result<()> {
        for (&col, &bound) in &self.constraints.type_bounds {
            if let Some(slot) = values.get_mut(col.index()) {
                let taken = core::mem::replace(slot, Value::Null);
                *slot = bound.enforce_assignment(taken)?;
            }
        }
        Ok(())
    }

    /// Checks a row's arity, types, nullability, and persisted column type bounds against this
    /// table.
    pub fn check_row(&self, row: &Row) -> Result<()> {
        if row.values().len() != self.columns.len() {
            return Err(Error::ArityMismatch {
                expected: self.columns.len(),
                actual: row.values().len(),
            });
        }
        for (i, (value, column)) in row.values().iter().zip(&self.columns).enumerate() {
            let column_id = ColumnId::new(u16::try_from(i).map_err(|_| Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: "too many columns".to_owned(),
            })?);
            if let Some((kind, _)) = row.blob_at(i) {
                if self.is_dropped(column_id)
                    || self.is_key_column(column_id)
                    || !kind.matches_data_type(column.data_type)
                {
                    return Err(Error::TypeMismatch { column: column_id });
                }
                continue;
            }
            if self.is_dropped(column_id) && !matches!(value, Value::Null) {
                return Err(Error::TypeMismatch { column: column_id });
            }
            match value {
                Value::Null if !self.accepts_null(column_id) => {
                    return Err(Error::NullViolation { column: column_id });
                }
                Value::Null => {}
                v if !column.data_type.admits(v) => {
                    return Err(Error::TypeMismatch { column: column_id });
                }
                v => {
                    if let Some(&bound) = self.constraints.type_bounds.get(&column_id) {
                        bound.check_stored(v)?;
                    }
                }
            }
        }
        if self
            .primary_key
            .iter()
            .any(|c| self.columns[c.index()].data_type.physical() == crate::PhysicalType::Text)
        {
            crate::key::check_encoded_key_len(
                crate::Key::encoded_row_key_len(self, row).saturating_add(crate::key::ROW_SUFFIX),
            )?;
        }
        Ok(())
    }

    /// Whether slot `c` is a primary-key column.
    pub fn is_key_column(&self, c: ColumnId) -> bool {
        self.primary_key.contains(&c)
    }

    /// The key columns' types, in key order (the `types` of [`Key::encode_typed`]).
    ///
    /// # Panics
    ///
    /// Panics if a key column is out of range (the definition passed [`TableDef::validate`]).
    pub fn key_types(&self) -> Vec<DataType> {
        self.primary_key
            .iter()
            .map(|c| self.columns[c.index()].data_type)
            .collect()
    }

    /// Whether this table defines a primary key.
    pub fn has_primary_key(&self) -> bool {
        !self.primary_key.is_empty()
    }

    /// The encoded primary key of a row that passed [`TableDef::check_row`] ([`Key::of_row`]),
    /// or `None` if this table has no primary key.
    ///
    /// # Panics
    ///
    /// Panics if the row is shorter than a key column's slot.
    pub fn key_of(&self, row: &Row) -> Option<Key> {
        Key::of_row(self, row)
    }
}

/// A table definition without its identifier, which `create_table` assigns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDefInput {
    /// Canonical table identity `(schema, name)`.
    pub name: ObjectName,
    /// Columns in order.
    pub columns: Vec<ColumnDef>,
    /// Primary-key columns, in key order (0..=16; empty for a table without a primary key).
    pub primary_key: Vec<ColumnId>,
}
