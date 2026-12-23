//! Table schemas and rows.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::bands::Bands;
use crate::error::{Error, Result};
use crate::ids::{ColumnId, IndexId, TableId, Timestamp};
use crate::key::Key;
use crate::value::Value;

pub use crate::types::DataType;

/// The most columns a primary key can have (ADR-0025 decision 3).
pub const MAX_KEY_COLUMNS: usize = 16;

/// Maximum byte length of a single persisted column default or `CHECK` expression.
pub const MAX_CONSTRAINT_EXPR_BYTES: usize = 16 * 1024;

/// Maximum combined byte length of all persisted constraint and default payloads on one table.
pub const MAX_TABLE_CONSTRAINT_EXPR_BYTES: usize = 64 * 1024;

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

/// A persisted SQL `CHECK` constraint on a table (ADR-0056).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckConstraint {
    /// Optional explicit constraint name (`CONSTRAINT name CHECK (...)`).
    pub name: Option<String>,
    /// SQL boolean expression text evaluated on every inserted or updated row.
    pub expr: String,
}

/// Referential action taken on `ON DELETE` or `ON UPDATE` for a `FOREIGN KEY` constraint
/// (ADR-0056).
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
}

impl ForeignKeyAction {
    /// Encodes the action as a stable catalog tag byte.
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Restrict => 0,
            Self::Cascade => 1,
            Self::SetNull => 2,
            Self::NoAction => 3,
        }
    }

    /// Decodes a catalog tag byte into a [`ForeignKeyAction`].
    pub fn from_u8(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Restrict),
            1 => Some(Self::Cascade),
            2 => Some(Self::SetNull),
            3 => Some(Self::NoAction),
            _ => None,
        }
    }
}

/// A persisted `FOREIGN KEY` constraint stored on the referencing (child) table (ADR-0056).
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

/// Persisted PostgreSQL-compatible character-length modifier (ADR-0056 amendment).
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
                                message: format!(
                                    "value too long for type character varying({max})"
                                ),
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
                                message: format!("value too long for type character({max})"),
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
                        message: format!("value too long for type character varying({max})"),
                    })
                } else {
                    Ok(())
                }
            }
            (Self::Char(max), Value::Text(s)) => {
                if s.chars().count() > max as usize {
                    Err(Error::StringDataRightTruncation {
                        message: format!("value too long for type character({max})"),
                    })
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }
}

/// Persisted SQL table defaults, type bounds, and constraints (ADR-0056).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableConstraints {
    /// Per-column SQL `DEFAULT <expr>` text keyed by [`ColumnId`].
    pub default_exprs: BTreeMap<ColumnId, String>,
    /// Table-level and column-level `CHECK (...)` constraints.
    pub checks: Vec<CheckConstraint>,
    /// Table-level and column-level `FOREIGN KEY (...) REFERENCES ...` constraints.
    pub foreign_keys: Vec<ForeignKeyConstraint>,
    /// Per-column persisted range or length bounds (`SMALLINT`, `INT`, `VARCHAR(n)`, `CHAR(n)`).
    pub type_bounds: BTreeMap<ColumnId, ColumnTypeBound>,
}

impl TableConstraints {
    /// Whether this table defines neither SQL default expressions, type bounds, nor constraints.
    pub fn is_empty(&self) -> bool {
        self.default_exprs.is_empty()
            && self.checks.is_empty()
            && self.foreign_keys.is_empty()
            && self.type_bounds.is_empty()
    }
}

/// A table definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDef {
    /// Table identifier.
    pub id: TableId,
    /// Table name.
    pub name: String,
    /// Column slots in order; a [`ColumnId`] indexes this list. The list is append-only
    /// (ADR-0020): a later definition of the table never removes or reorders a slot.
    pub columns: Vec<ColumnDef>,
    /// The primary key: 0..=16 ([`MAX_KEY_COLUMNS`]) distinct live NOT NULL columns of key
    /// types ([`DataType::is_key_type`], ADR-0025), in key order. Empty for a table without a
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
    /// Persisted SQL column default expressions and `CHECK` constraints (ADR-0056).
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
    /// `ADD COLUMN` with a default and a persisted [`ColumnTypeBound`] (ADR-0056 amendment).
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
    /// (`DROP TABLE parent CASCADE` / `DROP SCHEMA s CASCADE`; `ADR-0099`).
    DropForeignKeysReferencing {
        /// Referenced parent table whose incoming FKs are removed.
        parent_table: TableId,
    },
    /// Clears the `DEFAULT` expression on `column` (`DROP SEQUENCE ... CASCADE`; `ADR-0099`).
    DropColumnDefault {
        /// Column whose default is cleared.
        column: ColumnId,
    },
}

impl SchemaChange {
    /// Whether the change alters the table's shape (`ADD` or `DROP`; a rename or metadata-only
    /// constraint/default change does not, ADR-0020).
    pub fn changes_shape(&self) -> bool {
        !matches!(
            self,
            SchemaChange::RenameColumn { .. }
                | SchemaChange::DropForeignKeysReferencing { .. }
                | SchemaChange::DropColumnDefault { .. }
        )
    }
}

/// The storage kind of a table's authority (ADR-0013, ADR-0014). Recorded in the table's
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
        let invalid = |message: String| Err(Error::InvalidSchema { message });
        let mut next = self.clone();
        let live = |c: ColumnId| c.index() < self.columns.len() && !self.is_dropped(c);
        let name_free = |name: &str, except: Option<ColumnId>| {
            !name.is_empty()
                && self
                    .live_columns()
                    .all(|(c, d)| Some(c) == except || d.name != name)
        };
        match change {
            SchemaChange::AddColumn { column, default } => {
                if !name_free(&column.name, None) {
                    return invalid(format!("column name {:?} empty or taken", column.name));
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
                if !name_free(&column.name, None) {
                    return invalid(format!("column name {:?} empty or taken", column.name));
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
                if !name_free(name, Some(*column)) {
                    return invalid(format!("column name {name:?} empty or taken"));
                }
                let old_name = next.columns[column.index()].name.clone();
                let live_cols: Vec<(&str, DataType)> = self
                    .live_columns()
                    .map(|(_, c)| (c.name.as_str(), c.data_type))
                    .collect();
                next.columns[column.index()].name.clone_from(name);
                for ck in &mut next.constraints.checks {
                    ck.expr = rewrite_check_column_ident(
                        &ck.expr, &self.name, &live_cols, &old_name, name,
                    )?;
                }
                check_total_constraint_expr_bytes(&next)?;
            }
            SchemaChange::DropColumn { column } => {
                if !live(*column) {
                    return invalid(format!("no live column {column}"));
                }
                if self.is_key_column(*column) {
                    return invalid("a primary key column cannot be dropped".into());
                }
                let col_name = &self.columns[column.index()].name;
                let live_cols: Vec<(&str, DataType)> = self
                    .live_columns()
                    .map(|(_, c)| (c.name.as_str(), c.data_type))
                    .collect();
                if self.constraints.checks.iter().any(|ck| {
                    check_expr_references_column(&ck.expr, &self.name, &live_cols, col_name)
                }) {
                    return invalid(format!(
                        "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                    ));
                }
                next.evolution.dropped.insert(*column, ts);
                next.constraints.default_exprs.remove(column);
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
                return invalid("duplicate column name");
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
            if expr.trim().is_empty() {
                return invalid("empty column default expression");
            }
            if expr.len() > MAX_CONSTRAINT_EXPR_BYTES {
                return invalid("column default expression exceeds maximum length (16 KiB)");
            }
            total_expr_bytes = total_expr_bytes.saturating_add(expr.len());
        }
        for (&col, default) in &self.evolution.defaults {
            if col.index() >= self.columns.len() {
                return invalid("evolved default references invalid column");
            }
            let len = evolved_default_bytes(default);
            if len > MAX_CONSTRAINT_EXPR_BYTES {
                return invalid("column default value exceeds maximum length (16 KiB)");
            }
            total_expr_bytes = total_expr_bytes.saturating_add(len);
        }
        for ck in &self.constraints.checks {
            if ck.expr.trim().is_empty() {
                return invalid("empty CHECK constraint expression");
            }
            if ck.expr.len() > MAX_CONSTRAINT_EXPR_BYTES {
                return invalid("CHECK constraint expression exceeds maximum length (16 KiB)");
            }
            total_expr_bytes = total_expr_bytes.saturating_add(ck.expr.len());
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
                    return invalid("duplicate column in foreign key");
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
                let taken = std::mem::replace(slot, Value::Null);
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
    /// Table name.
    pub name: String,
    /// Columns in order.
    pub columns: Vec<ColumnDef>,
    /// Primary-key columns, in key order (0..=16; empty for a table without a primary key).
    pub primary_key: Vec<ColumnId>,
}

/// What kind of index an [`IndexDef`] defines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexKind {
    /// A bitmap index (ADR-0008) over 1 to [`MAX_BITMAP_COLUMNS`] distinct live `NOT NULL`
    /// columns, its *positions* (ADR-0033 decision 1): an unbanded position's column is of an
    /// index type ([`DataType::is_index_type`]), a banded one's of a bandable type
    /// ([`DataType::is_bandable`]).
    Bitmap {
        /// The positions, in index order.
        columns: Vec<BitmapColumn>,
    },
    /// An ordered index (ADR-0029): 1 to 16 distinct live columns of an ordered-index type
    /// ([`DataType::is_ordered_index_type`]), nullable allowed, in index order.
    Ordered {
        /// The indexed columns, in index order.
        columns: Vec<ColumnId>,
        /// Per-column descending flags (`desc.len() == columns.len()`, `true` = `DESC`).
        desc: Vec<bool>,
        /// Whether the index enforces uniqueness of its non-NULL tuples.
        unique: bool,
    },
    /// An inverted roaring-bitmap full-text index over 1 to 16 distinct live `Text` or `Json`
    /// columns (`columns[0]` receives 2× title boost in BM25; `columns[1..]` form the body;
    /// `ADR-0049` tokenizes leaf string values of `Json` columns).
    Fulltext {
        /// The indexed `Text` or `Json` columns (`columns[0]` is primary/title-boosted).
        columns: Vec<ColumnId>,
    },
    /// Dynamic JSON path roaring-bitmap index over a single live `Json` column (`ADR-0049`),
    /// mapping `(dot_path, typed_scalar_value)` pairs to document bitmaps.
    JsonBitmap {
        /// The indexed `Json` column.
        column: ColumnId,
    },
}

/// Most columns of an ordered index (as of a composite primary key, ADR-0025).
pub const MAX_INDEX_COLUMNS: usize = MAX_KEY_COLUMNS;

/// Most columns (positions) of a bitmap index (ADR-0033 decision 1).
pub const MAX_BITMAP_COLUMNS: usize = 16;

/// One position of a bitmap index: a column, and the bands its value is mapped to (`None`: the
/// value itself).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapColumn {
    /// The indexed column.
    pub column: ColumnId,
    /// The bands of a banded position.
    pub bands: Option<Bands>,
}

impl BitmapColumn {
    /// An unbanded position on `column`.
    pub fn plain(column: ColumnId) -> Self {
        Self {
            column,
            bands: None,
        }
    }

    /// The code a row's value `v` of this position's column has at the position: the value,
    /// or its band (`Value::Int64`) for a banded position.
    pub fn code_of(&self, v: &Value) -> Value {
        match &self.bands {
            None => v.clone(),
            Some(b) => b.band_value(v),
        }
    }
}

/// An index of a table: a bitmap index (ADR-0008), an ordered index (ADR-0029), a full-text
/// index, or a dynamic JSON path bitmap index (`ADR-0049`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDef {
    /// Index identifier (all index kinds share one id space; ids are never reused).
    pub id: IndexId,
    /// Name, unique among indexes.
    pub name: String,
    /// Indexed table.
    pub table: TableId,
    /// The kind and its columns.
    pub kind: IndexKind,
}

/// Explicit catalog dependency recorded for a persisted SQL view (`ADR-0099`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ViewDep {
    /// Dependency on a table (`column_id = None` for whole-table, `Some(cid)` for a column).
    Table {
        /// Referenced table ID.
        table_id: TableId,
        /// Referenced column ID, when the view reads a specific column.
        column_id: Option<ColumnId>,
    },
    /// Dependency on another persisted view by canonical object key.
    View {
        /// Canonical view key.
        name: String,
    },
    /// Dependency on a persisted sequence by canonical object key.
    Sequence {
        /// Canonical sequence key.
        name: String,
    },
}

/// Definition of a persisted SQL view (`CREATE [OR REPLACE] VIEW`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewDef {
    /// View name (case-preserved; matched ASCII case-insensitively).
    pub name: String,
    /// Defining `SELECT` query SQL text (with `SELECT *` / `t.*` expanded at view creation,
    /// `ADR-0099`).
    pub sql: String,
    /// Output column names and types validated at creation/replacement time.
    pub columns: Vec<(String, DataType)>,
    /// Explicit ID-based catalog dependencies (`ADR-0099`).
    pub deps: Vec<ViewDep>,
}

/// Splits an internal object key (`"users"` or `"analytics.events"`) into `(schema, name)`.
/// Unqualified keys live in the `"public"` schema.
#[must_use]
pub fn split_schema_name(raw: &str) -> (&str, &str) {
    match raw.split_once('.') {
        Some((schema, obj)) if !schema.is_empty() && !obj.is_empty() => (schema, obj),
        _ => ("public", raw),
    }
}

/// Builds an internal object key from `(schema, name)`: `"public"` uses bare `name`, while any
/// user schema stores `"schema.name"`.
#[must_use]
pub fn make_schema_key(schema: &str, name: &str) -> String {
    if schema.is_empty() || schema.eq_ignore_ascii_case("public") {
        name.to_owned()
    } else {
        format!("{}.{name}", schema.to_ascii_lowercase())
    }
}

/// Strips optional PostgreSQL double-quoting from a single identifier segment.
fn unquote_ident_part(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].replace("\"\"", "\"")
    } else {
        t.to_owned()
    }
}

/// Splits an optionally double-quoted `schema.name` or `name` reference into
/// `(Option<schema>, name)`.
#[must_use]
pub fn parse_qualified_ident(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if bytes[i] == b'.' && !in_quotes {
            let sch = unquote_ident_part(&trimmed[..i]);
            let obj = unquote_ident_part(&trimmed[i + 1..]);
            if !sch.is_empty() && !obj.is_empty() {
                return (Some(sch), obj);
            }
        }
        i += 1;
    }
    (None, unquote_ident_part(trimmed))
}

/// PostgreSQL identity column generation mode (`GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdentityKind {
    /// `GENERATED ALWAYS AS IDENTITY` (`pg_attribute.attidentity = 'a'`).
    Always,
    /// `GENERATED BY DEFAULT AS IDENTITY` (`pg_attribute.attidentity = 'd'`).
    ByDefault,
}

impl IdentityKind {
    /// Encodes as a stable catalog tag byte (`1 = Always`, `2 = ByDefault`).
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Always => 1,
            Self::ByDefault => 2,
        }
    }

    /// Decodes from a catalog tag byte.
    #[must_use]
    pub const fn from_u8(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Always),
            2 => Some(Self::ByDefault),
            _ => None,
        }
    }

    /// PostgreSQL `pg_attribute.attidentity` single-character code.
    #[must_use]
    pub const fn pg_code(self) -> &'static str {
        match self {
            Self::Always => "a",
            Self::ByDefault => "d",
        }
    }
}

/// Definition and persisted current state of a SQL `SEQUENCE` object (`CREATE SEQUENCE`,
/// `SERIAL`/`BIGSERIAL`/`SMALLSERIAL`, and `GENERATED ... AS IDENTITY`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceDef {
    /// Canonical object key (`"seq"` in `public`, or `"schema.seq"` in a user schema).
    pub name: String,
    /// Backing integer type (`Int16`, `Int32`, or `Int64`; default `Int64`).
    pub data_type: DataType,
    /// Step per `nextval` call (non-zero; positive ascending, negative descending).
    pub increment: i64,
    /// Inclusive lower bound.
    pub min_value: i64,
    /// Inclusive upper bound.
    pub max_value: i64,
    /// Start value used on creation and `RESTART` / `TRUNCATE ... RESTART IDENTITY`.
    pub start_value: i64,
    /// Preallocation batch size (`>= 1`).
    pub cache: i64,
    /// Whether the sequence wraps around upon reaching `max_value`/`min_value`.
    pub cycle: bool,
    /// Current persisted value (`start_value` before first `nextval` when `!is_called`).
    pub last_value: i64,
    /// `false` until the first `nextval` or `setval(seq, v, true)`; `true` afterwards.
    pub is_called: bool,
    /// Optional owning `(table_key, column_name)` for display / legacy compatibility.
    pub owned_by: Option<(String, String)>,
    /// Stable ID-based owner `(TableId, ColumnId)` (`ADR-0099`); survives `RENAME COLUMN` and is
    /// remapped on `TRUNCATE`.
    pub owned_by_id: Option<(TableId, ColumnId)>,
    /// Optional `GENERATED ... AS IDENTITY` kind when backing an identity column.
    pub identity: Option<IdentityKind>,
}

impl SequenceDef {
    /// Returns whether this sequence is owned by `(table_id, col_id)`, preferring stable IDs and
    /// falling back to `(table_name, col_name)` only for legacy v10 records lacking `owned_by_id`.
    #[must_use]
    pub fn is_owned_by(
        &self,
        table_id: TableId,
        col_id: ColumnId,
        table_name: &str,
        col_name: &str,
    ) -> bool {
        if let Some((tid, cid)) = self.owned_by_id {
            tid == table_id && cid == col_id
        } else {
            self.owned_by.as_ref().is_some_and(|(t, c)| {
                t.eq_ignore_ascii_case(table_name) && c.eq_ignore_ascii_case(col_name)
            })
        }
    }

    /// Returns whether this sequence is owned by any column of `table_id` (or legacy `table_name`).
    #[must_use]
    pub fn is_owned_by_table(&self, table_id: TableId, table_name: &str) -> bool {
        if let Some((tid, _)) = self.owned_by_id {
            tid == table_id
        } else {
            self.owned_by
                .as_ref()
                .is_some_and(|(t, _)| t.eq_ignore_ascii_case(table_name))
        }
    }

    /// Returns the inclusive `(min, max)` integer bounds for a sequence's backing integer type.
    pub fn type_limits(data_type: DataType) -> Result<(i64, i64)> {
        match data_type {
            DataType::Int16 => Ok((i64::from(i16::MIN), i64::from(i16::MAX))),
            DataType::Int32 => Ok((i64::from(i32::MIN), i64::from(i32::MAX))),
            DataType::Int64 => Ok((i64::MIN, i64::MAX)),
            other => Err(Error::InvalidQuery {
                message: format!(
                    "sequence type must be smallint, integer, or bigint (got {other:?})"
                ),
            }),
        }
    }

    /// Default PostgreSQL `(min_value, max_value)` for `data_type` and `increment` direction.
    pub fn default_bounds(data_type: DataType, increment: i64) -> Result<(i64, i64)> {
        let (type_min, type_max) = Self::type_limits(data_type)?;
        if increment >= 0 {
            Ok((1, type_max))
        } else {
            Ok((type_min, -1))
        }
    }

    /// Builds a default ascending sequence for `data_type` (`SERIAL`/`IDENTITY` or bare
    /// `CREATE SEQUENCE`).
    pub fn new_default(
        name: String,
        data_type: DataType,
        owned_by: Option<(String, String)>,
        identity: Option<IdentityKind>,
    ) -> Result<Self> {
        let (min_value, max_value) = Self::default_bounds(data_type, 1)?;
        Ok(Self {
            name,
            data_type,
            increment: 1,
            min_value,
            max_value,
            start_value: 1,
            cache: 1,
            cycle: false,
            last_value: 1,
            is_called: false,
            owned_by,
            owned_by_id: None,
            identity,
        })
    }

    /// Validates all PostgreSQL sequence invariants (`increment != 0`, bounds within type range,
    /// `min_value <= start_value <= max_value`, `cache >= 1`).
    pub fn validate(&self) -> Result<()> {
        let (type_min, type_max) = Self::type_limits(self.data_type)?;
        if self.increment == 0 {
            return Err(Error::InvalidQuery {
                message: "INCREMENT must not be zero".to_owned(),
            });
        }
        if self.min_value < type_min || self.min_value > type_max {
            return Err(Error::InvalidQuery {
                message: format!(
                    "MINVALUE ({}) is out of range for sequence type {:?}",
                    self.min_value, self.data_type
                ),
            });
        }
        if self.max_value < type_min || self.max_value > type_max {
            return Err(Error::InvalidQuery {
                message: format!(
                    "MAXVALUE ({}) is out of range for sequence type {:?}",
                    self.max_value, self.data_type
                ),
            });
        }
        if self.min_value >= self.max_value {
            return Err(Error::InvalidQuery {
                message: format!(
                    "MINVALUE ({}) must be less than MAXVALUE ({})",
                    self.min_value, self.max_value
                ),
            });
        }
        if self.start_value < self.min_value {
            return Err(Error::InvalidQuery {
                message: format!(
                    "START value ({}) cannot be less than MINVALUE ({})",
                    self.start_value, self.min_value
                ),
            });
        }
        if self.start_value > self.max_value {
            return Err(Error::InvalidQuery {
                message: format!(
                    "START value ({}) cannot be greater than MAXVALUE ({})",
                    self.start_value, self.max_value
                ),
            });
        }
        if self.cache < 1 {
            return Err(Error::InvalidQuery {
                message: format!("CACHE ({}) must be greater than zero", self.cache),
            });
        }
        Ok(())
    }

    /// Advances the sequence by one step (`nextval`), updating `last_value` and `is_called`.
    pub fn advance(&mut self) -> Result<i64> {
        if !self.is_called {
            self.is_called = true;
            return Ok(self.last_value);
        }
        let next = self.last_value.checked_add(self.increment);
        let candidate = if self.increment > 0 {
            match next {
                Some(v) if v <= self.max_value => v,
                _ if self.cycle => self.min_value,
                _ => {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "nextval: reached maximum value of sequence {:?} ({})",
                            self.name, self.max_value
                        ),
                    });
                }
            }
        } else {
            match next {
                Some(v) if v >= self.min_value => v,
                _ if self.cycle => self.max_value,
                _ => {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "nextval: reached minimum value of sequence {:?} ({})",
                            self.name, self.min_value
                        ),
                    });
                }
            }
        };
        self.last_value = candidate;
        Ok(candidate)
    }

    /// Sets the sequence's current value (`setval`), validating `[min_value, max_value]`.
    pub fn set_value(&mut self, value: i64, is_called: bool) -> Result<i64> {
        if value < self.min_value || value > self.max_value {
            return Err(Error::InvalidQuery {
                message: format!(
                    "setval: value {} is out of bounds for sequence {:?} ({}..{})",
                    value, self.name, self.min_value, self.max_value
                ),
            });
        }
        self.last_value = value;
        self.is_called = is_called;
        Ok(value)
    }
}

impl IndexDef {
    /// A bitmap index on `column`.
    pub fn bitmap(id: IndexId, name: &str, table: TableId, column: ColumnId) -> Self {
        Self {
            id,
            name: name.to_owned(),
            table,
            kind: IndexKind::Bitmap {
                columns: vec![BitmapColumn::plain(column)],
            },
        }
    }

    /// A dynamic JSON path bitmap index on `column` (`ADR-0049`).
    pub fn json_bitmap(id: IndexId, name: &str, table: TableId, column: ColumnId) -> Self {
        Self {
            id,
            name: name.to_owned(),
            table,
            kind: IndexKind::JsonBitmap { column },
        }
    }

    /// The indexed columns, in index order (a bitmap index's positions' columns).
    pub fn columns(&self) -> Vec<ColumnId> {
        match &self.kind {
            IndexKind::Bitmap { columns } => columns.iter().map(|p| p.column).collect(),
            IndexKind::Ordered { columns, .. } | IndexKind::Fulltext { columns } => columns.clone(),
            IndexKind::JsonBitmap { column } => vec![*column],
        }
    }

    /// Whether this index is the catalog-owned primary-key ordered unique index of `table`
    /// (`ADR-0090`).
    #[must_use]
    pub fn is_primary_key_of(&self, table: &TableDef) -> bool {
        table.primary_key_index == Some(self.id)
    }

    /// An ordered index's columns, borrowed (empty for other index kinds).
    pub fn ordered_columns(&self) -> &[ColumnId] {
        match &self.kind {
            IndexKind::Ordered { columns, .. } => columns,
            IndexKind::Bitmap { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => &[],
        }
    }

    /// An ordered index's per-column `DESC` flags, borrowed (empty for other index kinds).
    pub fn ordered_desc(&self) -> &[bool] {
        match &self.kind {
            IndexKind::Ordered { desc, .. } => desc,
            IndexKind::Bitmap { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => &[],
        }
    }

    /// An ordered index's [`crate::IndexColumn`] descriptors for `table` (including per-column
    /// `DESC` ordering); empty for other index kinds.
    pub fn ordered_index_columns(&self, table: &TableDef) -> Vec<crate::IndexColumn> {
        match &self.kind {
            IndexKind::Ordered { columns, desc, .. } => columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    crate::IndexColumn::of_ordered(table, *c, desc.get(i).copied().unwrap_or(false))
                })
                .collect(),
            IndexKind::Bitmap { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => Vec::new(),
        }
    }

    /// A bitmap index's positions, borrowed (empty for other index kinds).
    pub fn bitmap_positions(&self) -> &[BitmapColumn] {
        match &self.kind {
            IndexKind::Bitmap { columns } => columns,
            IndexKind::Ordered { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => &[],
        }
    }

    /// A fulltext index's columns, borrowed (empty for other index kinds).
    pub fn fulltext_columns(&self) -> &[ColumnId] {
        match &self.kind {
            IndexKind::Fulltext { columns } => columns,
            IndexKind::Bitmap { .. } | IndexKind::Ordered { .. } | IndexKind::JsonBitmap { .. } => {
                &[]
            }
        }
    }

    /// The indexed `Json` column for a dynamic JSON path bitmap index (`None` for other kinds).
    pub fn json_bitmap_column(&self) -> Option<ColumnId> {
        match &self.kind {
            IndexKind::JsonBitmap { column } => Some(*column),
            IndexKind::Bitmap { .. } | IndexKind::Ordered { .. } | IndexKind::Fulltext { .. } => {
                None
            }
        }
    }

    /// Whether this is a single-column unbanded bitmap index.
    pub fn is_plain_bitmap(&self) -> bool {
        matches!(&self.kind, IndexKind::Bitmap { columns } if columns.len() == 1 && columns[0].bands.is_none())
    }

    /// Whether this is an ordered index.
    pub fn is_ordered(&self) -> bool {
        matches!(self.kind, IndexKind::Ordered { .. })
    }

    /// Whether this is a full-text search index.
    pub fn is_fulltext(&self) -> bool {
        matches!(self.kind, IndexKind::Fulltext { .. })
    }

    /// Whether this is a dynamic JSON path bitmap index (`ADR-0049`).
    pub fn is_json_bitmap(&self) -> bool {
        matches!(self.kind, IndexKind::JsonBitmap { .. })
    }

    /// Whether this is a unique ordered index.
    pub fn is_unique(&self) -> bool {
        matches!(self.kind, IndexKind::Ordered { unique: true, .. })
    }

    /// A bitmap index's first position (the position of a one-position index); `None` for an
    /// ordered index. Bitmap code paths receive bitmap indexes only (the engine's entry points
    /// refuse an ordered index before they reach them).
    pub fn bitmap_column(&self) -> Option<&BitmapColumn> {
        self.bitmap_positions().first()
    }

    /// Checks the index against its table.
    ///
    /// A bitmap index needs 1 to 16 distinct live `NOT NULL` columns, each of an index type,
    /// or of a bandable type with bands it admits when banded. An ordered index needs 1 to 16
    /// distinct live columns of an ordered-index type, not equal to the primary key; a unique
    /// one may not include every primary-key column (it would be unique by construction: the key
    /// tree enforces it).
    pub fn validate(&self, table: &TableDef) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::InvalidSchema {
                message: message.to_owned(),
            })
        };
        if self.name.is_empty() {
            return invalid("empty index name");
        }
        let live = |c: ColumnId| -> Result<&ColumnDef> {
            let Some(col) = table.columns.get(c.index()) else {
                return Err(Error::InvalidSchema {
                    message: "index column out of range".to_owned(),
                });
            };
            if table.is_dropped(c) {
                return Err(Error::InvalidSchema {
                    message: "index column is dropped".to_owned(),
                });
            }
            Ok(col)
        };
        match &self.kind {
            IndexKind::Bitmap { columns } => {
                if columns.is_empty() || columns.len() > MAX_BITMAP_COLUMNS {
                    return invalid("a bitmap index has 1 to 16 columns");
                }
                let mut seen = std::collections::BTreeSet::new();
                for p in columns {
                    if !seen.insert(p.column) {
                        return invalid("a bitmap index column is repeated");
                    }
                    let col = live(p.column)?;
                    if col.nullable {
                        return invalid("indexed column must be NOT NULL");
                    }
                    match &p.bands {
                        None if !col.data_type.is_index_type() => {
                            return invalid(
                                "indexed column must be of an index type (Int64, Bool, Text, Decimal, Date, Timestamp)",
                            );
                        }
                        Some(bands) if !bands.admits(col.data_type) => {
                            return invalid(
                                "a banded column must be Int64, Decimal, Date or Timestamp, with ascending bounds of its type",
                            );
                        }
                        _ => {}
                    }
                }
            }
            IndexKind::Ordered {
                columns,
                desc,
                unique,
            } => {
                if columns.is_empty() || columns.len() > MAX_INDEX_COLUMNS {
                    return invalid("an ordered index has 1 to 16 columns");
                }
                if desc.len() != columns.len() {
                    return invalid("an ordered index desc length must match its columns");
                }
                let mut seen = std::collections::BTreeSet::new();
                for c in columns {
                    if !seen.insert(*c) {
                        return invalid("an ordered index column is repeated");
                    }
                    if !live(*c)?.data_type.is_ordered_index_type() {
                        return invalid("an ordered index column must be of a key type or Float64");
                    }
                }
                if self.is_primary_key_of(table) {
                    if !*unique || *columns != table.primary_key || desc.iter().any(|&d| d) {
                        return invalid(
                            "primary key index must be an ascending unique index on the table's primary key columns",
                        );
                    }
                    for &c in columns {
                        let col = live(c)?;
                        if col.nullable || !col.data_type.is_key_type() {
                            return invalid("primary key index columns must be NOT NULL key types");
                        }
                    }
                } else {
                    if table.has_primary_key()
                        && *columns == table.primary_key
                        && desc.iter().all(|&d| !d)
                    {
                        return invalid("an ordered index on exactly the primary key");
                    }
                    if table.has_primary_key()
                        && *unique
                        && table.primary_key.iter().all(|k| columns.contains(k))
                    {
                        return invalid(
                            "a unique index including every primary-key column is unique by construction",
                        );
                    }
                }
            }
            IndexKind::Fulltext { columns } => {
                if columns.is_empty() || columns.len() > MAX_INDEX_COLUMNS {
                    return invalid("a fulltext index has 1 to 16 columns");
                }
                let mut seen = std::collections::BTreeSet::new();
                for c in columns {
                    if !seen.insert(*c) {
                        return invalid("a fulltext index column is repeated");
                    }
                    if !matches!(live(*c)?.data_type, DataType::Text | DataType::Json) {
                        return invalid("a fulltext index column must be of type Text or Json");
                    }
                }
            }
            IndexKind::JsonBitmap { column } => {
                if live(*column)?.data_type != DataType::Json {
                    return invalid("a JSON bitmap index column must be of type Json");
                }
            }
        }
        Ok(())
    }
}

/// A row: values in table column order, with an optional out-of-row blob reference sidecar
/// (`ADR-0089`, `None` for all inline rows and all rows returned past storage read boundaries).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Row {
    values: Arc<[Value]>,
    blobs: Option<Arc<[(u16, crate::BlobKind, crate::BlobRef)]>>,
}

impl Row {
    /// Creates an inline row from values in column order.
    pub fn new(values: Vec<Value>) -> Self {
        Self {
            values: Arc::from(values),
            blobs: None,
        }
    }

    /// Creates a row with out-of-row blob references (`ADR-0089`). For every `(slot, _, _)` in
    /// `blobs`, `values[slot]` should be `Value::Null`.
    pub fn with_blobs(
        values: Vec<Value>,
        mut blobs: Vec<(u16, crate::BlobKind, crate::BlobRef)>,
    ) -> Self {
        let blobs = if blobs.is_empty() {
            None
        } else {
            blobs.sort_unstable_by_key(|(slot, _, _)| *slot);
            Some(Arc::from(blobs))
        };
        Self {
            values: Arc::from(values),
            blobs,
        }
    }

    /// Returns the inline values.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Out-of-row blob references carried by this row, sorted by slot index (empty for resolved or
    /// inline rows).
    pub fn blobs(&self) -> &[(u16, crate::BlobKind, crate::BlobRef)] {
        self.blobs.as_deref().unwrap_or(&[])
    }

    /// Whether this row carries any unresolved out-of-row blob references.
    #[must_use]
    pub fn has_blobs(&self) -> bool {
        self.blobs.is_some()
    }

    /// The out-of-row reference at `slot`, if any.
    #[must_use]
    pub fn blob_at(&self, slot: usize) -> Option<(crate::BlobKind, crate::BlobRef)> {
        let blobs = self.blobs.as_deref()?;
        let s = u16::try_from(slot).ok()?;
        blobs
            .binary_search_by_key(&s, |(idx, _, _)| *idx)
            .ok()
            .map(|pos| (blobs[pos].1, blobs[pos].2))
    }

    /// Distinct `.blb` file ids referenced by this row.
    pub fn blob_file_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.blobs().iter().map(|(_, _, bref)| bref.file_id)
    }

    /// Returns one column's inline value, if the column exists.
    pub fn get(&self, column: ColumnId) -> Option<&Value> {
        self.values.get(column.index())
    }

    /// Slot `index` of a stored row, or `default` if the row is too short (a row stored before
    /// the slot's `ADD`; `default` is the slot's [`TableDef::default_of`]).
    pub fn get_or<'a>(&'a self, index: usize, default: &'a Value) -> &'a Value {
        self.values.get(index).unwrap_or(default)
    }

    /// Slot `c` of a row stored under `def` or an older definition of the same table: the stored
    /// value, the slot's default if the row is short, `Null` if `def` drops the slot.
    pub fn slot<'a>(&'a self, def: &'a TableDef, c: ColumnId) -> &'a Value {
        static NULL: Value = Value::Null;
        if def.is_dropped(c) {
            return &NULL;
        }
        self.values
            .get(c.index())
            .unwrap_or_else(|| def.default_of(c))
    }

    /// Resolves slot `c` under `def`, reading an out-of-row blob through `reader` if present.
    ///
    /// # Errors
    ///
    /// Blob read or corruption errors from `reader`.
    pub fn resolve_slot(
        &self,
        def: &TableDef,
        c: ColumnId,
        reader: &dyn crate::BlobReader,
    ) -> Result<Value> {
        if def.is_dropped(c) {
            return Ok(Value::Null);
        }
        if let Some((kind, bref)) = self.blob_at(c.index()) {
            return reader.read_blob(kind, bref);
        }
        Ok(self
            .values
            .get(c.index())
            .unwrap_or_else(|| def.default_of(c))
            .clone())
    }

    /// Materializes every out-of-row blob in this row (cloning cheaply if already resolved).
    ///
    /// # Errors
    ///
    /// Blob read or corruption errors from `reader`.
    pub fn resolve_all(&self, reader: &dyn crate::BlobReader) -> Result<Self> {
        let Some(blobs) = self.blobs.as_deref() else {
            return Ok(self.clone());
        };
        let mut values = self.values.to_vec();
        for &(slot, kind, bref) in blobs {
            let idx = usize::from(slot);
            if idx < values.len() {
                values[idx] = reader.read_blob(kind, bref)?;
            }
        }
        Ok(Self::new(values))
    }

    /// Estimated materialized heap bytes of `columns` of this row, counting out-of-row
    /// [`crate::BlobRef::len`] for projected blob slots so wide-row scans stay byte-bounded (`ADR-0089`).
    #[must_use]
    pub fn projected_bytes(&self, columns: &[ColumnId]) -> usize {
        let mut total = 16usize;
        for &c in columns {
            let idx = c.index();
            if let Some((_, bref)) = self.blob_at(idx) {
                total = total.saturating_add(
                    (bref.len as usize)
                        .saturating_add(crate::query_memory::VALUE_OVERHEAD)
                        .saturating_add(std::mem::size_of::<Value>()),
                );
            } else if let Some(v) = self.values.get(idx) {
                total = total.saturating_add(crate::query_memory::value_bytes(v));
            }
        }
        total
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CheckTokKind {
    Ident(String),
    QuotedIdent(String),
    StringLit,
    LParen,
    Dot,
    DoubleColon,
    Other,
}

struct CheckTok {
    kind: CheckTokKind,
    start: usize,
    end: usize,
}

fn scan_check_tokens(sql: &str) -> Vec<CheckTok> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // `--` line comment
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // `/* ... */` nested block comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        let kind = match b {
            b'(' => {
                i += 1;
                CheckTokKind::LParen
            }
            b'.' => {
                i += 1;
                CheckTokKind::Dot
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                i += 2;
                CheckTokKind::DoubleColon
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += sql[i..].chars().next().map_or(1, char::len_utf8);
                    }
                }
                CheckTokKind::StringLit
            }
            b'"' => {
                i += 1;
                let mut name = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            name.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        let ch = sql[i..].chars().next().expect("valid utf8");
                        name.push(ch);
                        i += ch.len_utf8();
                    }
                }
                CheckTokKind::QuotedIdent(name)
            }
            b'0'..=b'9' => {
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if matches!(bytes.get(i), Some(b'e' | b'E')) {
                    i += 1;
                    if matches!(bytes.get(i), Some(b'+' | b'-')) {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                CheckTokKind::Other
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                CheckTokKind::Ident(sql[start..i].to_owned())
            }
            _ => {
                i += sql[i..].chars().next().map_or(1, char::len_utf8);
                CheckTokKind::Other
            }
        };
        out.push(CheckTok {
            kind,
            start,
            end: i,
        });
    }
    out
}

fn is_check_sql_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALL"
            | "ALTER"
            | "ANALYZE"
            | "AND"
            | "ANTI"
            | "ANY"
            | "ARRAY"
            | "AS"
            | "ASC"
            | "ASYMMETRIC"
            | "BEGIN"
            | "BETWEEN"
            | "BIGINT"
            | "BOOL"
            | "BOOLEAN"
            | "BOTH"
            | "BY"
            | "BYTEA"
            | "CASE"
            | "CAST"
            | "CHAR"
            | "CHECK"
            | "COALESCE"
            | "COLLATE"
            | "COMMIT"
            | "CONFLICT"
            | "CONSTRAINT"
            | "COPY"
            | "CREATE"
            | "CROSS"
            | "CURRENT_DATE"
            | "CURRENT_SCHEMA"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "DATE"
            | "DECIMAL"
            | "DEFAULT"
            | "DELETE"
            | "DESC"
            | "DISTINCT"
            | "DO"
            | "DOUBLE"
            | "DROP"
            | "ELSE"
            | "END"
            | "ESCAPE"
            | "EXCEPT"
            | "EXCLUDED"
            | "EXISTS"
            | "EXPLAIN"
            | "EXTRACT"
            | "FALSE"
            | "FETCH"
            | "FILTER"
            | "FIRST"
            | "FLOAT"
            | "FOR"
            | "FOREIGN"
            | "FROM"
            | "FULL"
            | "GRANT"
            | "GREATEST"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INDEX"
            | "INNER"
            | "INSERT"
            | "INT"
            | "INTEGER"
            | "INTERSECT"
            | "INTERVAL"
            | "INTO"
            | "IS"
            | "JOIN"
            | "JSON"
            | "JSONB"
            | "KEY"
            | "LAST"
            | "LATERAL"
            | "LEADING"
            | "LEAST"
            | "LEFT"
            | "LIKE"
            | "LIMIT"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
            | "NATURAL"
            | "NEXT"
            | "NOT"
            | "NOTHING"
            | "NULL"
            | "NULLIF"
            | "NULLS"
            | "NUMERIC"
            | "OF"
            | "OFFSET"
            | "ON"
            | "ONLY"
            | "OPERATOR"
            | "OR"
            | "ORDER"
            | "OUTER"
            | "OVER"
            | "OVERLAY"
            | "PARTITION"
            | "POSITION"
            | "PRIMARY"
            | "REAL"
            | "REFERENCES"
            | "RELEASE"
            | "RETURNING"
            | "REVOKE"
            | "RIGHT"
            | "ROLLBACK"
            | "ROW"
            | "ROWS"
            | "SAVEPOINT"
            | "SELECT"
            | "SEMI"
            | "SESSION_USER"
            | "SET"
            | "SIMILAR"
            | "SMALLINT"
            | "SOME"
            | "SUBSTRING"
            | "SYMMETRIC"
            | "TABLE"
            | "TEXT"
            | "THEN"
            | "TIME"
            | "TIMESTAMP"
            | "TO"
            | "TRAILING"
            | "TRIM"
            | "TRUE"
            | "TRUNCATE"
            | "UNION"
            | "UNIQUE"
            | "UNKNOWN"
            | "UPDATE"
            | "USER"
            | "USING"
            | "UUID"
            | "VALUES"
            | "VARCHAR"
            | "VARIADIC"
            | "WHEN"
            | "WHERE"
            | "WINDOW"
            | "WITH"
    )
}

fn format_check_ident(name: &str) -> String {
    let simple = !name.is_empty()
        && matches!(name.as_bytes()[0], b'a'..=b'z' | b'_')
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
        && !is_check_sql_keyword(name);
    if simple {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Keywords that `rizzdb-sql` cannot parse as a bare (unqualified, unquoted) column identifier
/// inside a `CHECK` expression. Non-reserved SQL keywords like `key`, `date`, `time`, `text`,
/// `json`, `position`, `user`, `row`, `filter`, `first`, `last`, etc. ARE valid bare column names
/// and must be rewritten/detected when they match a live column of the table.
fn is_reserved_non_column_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALL"
            | "AND"
            | "ANY"
            | "AS"
            | "ASC"
            | "BETWEEN"
            | "BOTH"
            | "BY"
            | "CASE"
            | "CAST"
            | "COLLATE"
            | "CURRENT_DATE"
            | "CURRENT_SCHEMA"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "DESC"
            | "DISTINCT"
            | "ELSE"
            | "END"
            | "ESCAPE"
            | "EXCEPT"
            | "EXISTS"
            | "FALSE"
            | "FOR"
            | "FROM"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INTERSECT"
            | "IS"
            | "LEADING"
            | "LIKE"
            | "LIMIT"
            | "NOT"
            | "NULL"
            | "NULLS"
            | "OFFSET"
            | "OR"
            | "ORDER"
            | "SELECT"
            | "SESSION_USER"
            | "SIMILAR"
            | "SOME"
            | "THEN"
            | "TO"
            | "TRAILING"
            | "TRUE"
            | "UNION"
            | "UNKNOWN"
            | "WHEN"
            | "WHERE"
    )
}

fn check_tok_ident(tok: &CheckTok) -> Option<(&str, bool)> {
    match &tok.kind {
        CheckTokKind::Ident(s) => Some((s.as_str(), false)),
        CheckTokKind::QuotedIdent(s) => Some((s.as_str(), true)),
        _ => None,
    }
}

fn check_tok_matches_name(tok: &CheckTok, name: &str) -> bool {
    match check_tok_ident(tok) {
        Some((s, true)) => s == name,
        Some((s, false)) => s.to_ascii_lowercase() == name,
        None => false,
    }
}

fn check_column_token_spans(
    expr: &str,
    table_name: &str,
    live_cols: &[(&str, DataType)],
    target_col: &str,
) -> Vec<(usize, usize)> {
    let toks = scan_check_tokens(expr);
    let mut spans = Vec::new();
    let mut in_type_spec = false;
    let mut idx = 0usize;

    while idx < toks.len() {
        let tok = &toks[idx];
        let prev = idx.checked_sub(1).map(|p| &toks[p].kind);
        let prev2 = idx.checked_sub(2).map(|p| &toks[p].kind);

        // Track type names immediately following `::` or `CAST(... AS <type>)` (including
        // multi-word SQL types such as `DOUBLE PRECISION`, `CHARACTER VARYING`,
        // `TIMESTAMP WITHOUT TIME ZONE`, and schema-qualified `pg_catalog.<type>`).
        if matches!(prev, Some(CheckTokKind::DoubleColon))
            || matches!(prev, Some(CheckTokKind::Ident(w)) if w.eq_ignore_ascii_case("AS"))
        {
            in_type_spec = true;
        } else if in_type_spec {
            let is_type_cont = matches!(tok.kind, CheckTokKind::Dot)
                || matches!(prev, Some(CheckTokKind::Dot))
                || matches!(
                    &tok.kind,
                    CheckTokKind::Ident(w)
                        if matches!(
                            w.to_ascii_uppercase().as_str(),
                            "PRECISION" | "VARYING" | "WITH" | "WITHOUT" | "TIME" | "ZONE"
                        )
                );
            if !is_type_cont {
                in_type_spec = false;
            }
        }
        if in_type_spec {
            idx += 1;
            continue;
        }

        if check_tok_ident(tok).is_none() {
            idx += 1;
            continue;
        }

        // Consume a full dot-separated identifier chain: `seg[0] . seg[1] . ... . seg[k-1]`.
        let mut chain_indices = vec![idx];
        let mut cur = idx;
        while matches!(toks.get(cur + 1).map(|t| &t.kind), Some(CheckTokKind::Dot))
            && toks.get(cur + 2).and_then(check_tok_ident).is_some()
        {
            cur += 2;
            chain_indices.push(cur);
        }
        let next_after_chain = toks.get(cur + 1).map(|n| &n.kind);

        match chain_indices.as_slice() {
            &[t0_idx] => {
                let t0 = &toks[t0_idx];
                let (ident, quoted) = check_tok_ident(t0).expect("ident");
                let is_call = matches!(next_after_chain, Some(CheckTokKind::LParen));
                let is_typed_lit =
                    !quoted && matches!(next_after_chain, Some(CheckTokKind::StringLit));
                let is_extract_field = matches!(prev2, Some(CheckTokKind::Ident(w)) if w.eq_ignore_ascii_case("EXTRACT"))
                    && matches!(prev, Some(CheckTokKind::LParen))
                    && matches!(next_after_chain, Some(CheckTokKind::Ident(w)) if w.eq_ignore_ascii_case("FROM"));
                let is_reserved = !quoted && is_reserved_non_column_keyword(ident);
                if !is_call
                    && !is_typed_lit
                    && !is_extract_field
                    && !is_reserved
                    && check_tok_matches_name(t0, target_col)
                {
                    spans.push((t0.start, t0.end));
                }
            }
            &[t0_idx, t1_idx] => {
                // Skip schema-qualified function calls (`pg_catalog.foo(...)`).
                if !matches!(next_after_chain, Some(CheckTokKind::LParen)) {
                    let t0 = &toks[t0_idx];
                    let t1 = &toks[t1_idx];
                    let t0_is_table = check_tok_matches_name(t0, table_name);
                    let t1_is_live_col = live_cols
                        .iter()
                        .any(|(name, _)| check_tok_matches_name(t1, name));
                    let t0_is_json_col = live_cols.iter().any(|(name, dt)| {
                        *dt == DataType::Json && check_tok_matches_name(t0, name)
                    });
                    // Table-qualified `t.col` takes precedence when `t == table_name` and `col`
                    // is a live column; otherwise a JSON column `doc.field` resolves `doc` as the
                    // column and `field` as the JSON key.
                    let col_tok = if t0_is_table && t1_is_live_col {
                        Some(t1)
                    } else if t0_is_json_col {
                        Some(t0)
                    } else if t0_is_table {
                        Some(t1)
                    } else {
                        None
                    };
                    if let Some(ct) = col_tok
                        && check_tok_matches_name(ct, target_col)
                    {
                        spans.push((ct.start, ct.end));
                    }
                }
            }
            chain
                if chain.len() >= 3 && !matches!(next_after_chain, Some(CheckTokKind::LParen)) =>
            {
                // 3+-part dot-path matching `rizzdb-sql`:
                // - `schema.table.col[.json_key...]` (t0 in public/pg_catalog/information_schema
                //   and t1 == table_name -> t2 is column)
                // - `table.json_col.field...` (t0 == table_name -> t1 is column)
                // - `json_col.a.b...` (t0 is JSON column -> t0 is column)
                // Trailing segments are JSON field keys and never table column references.
                let t0 = &toks[chain[0]];
                let t1 = &toks[chain[1]];
                let t2 = &toks[chain[2]];
                let t0_is_schema = check_tok_ident(t0).is_some_and(|(s, _)| {
                    s.eq_ignore_ascii_case("public")
                        || s.eq_ignore_ascii_case("pg_catalog")
                        || s.eq_ignore_ascii_case("information_schema")
                });
                let col_tok = if t0_is_schema && check_tok_matches_name(t1, table_name) {
                    Some(t2)
                } else if check_tok_matches_name(t0, table_name) {
                    Some(t1)
                } else if live_cols
                    .iter()
                    .any(|(name, dt)| *dt == DataType::Json && check_tok_matches_name(t0, name))
                {
                    Some(t0)
                } else {
                    None
                };
                if let Some(ct) = col_tok
                    && check_tok_matches_name(ct, target_col)
                {
                    spans.push((ct.start, ct.end));
                }
            }
            _ => {}
        }

        idx = cur + 1;
    }
    spans
}

fn check_expr_references_column(
    expr: &str,
    table_name: &str,
    live_cols: &[(&str, DataType)],
    col_name: &str,
) -> bool {
    !check_column_token_spans(expr, table_name, live_cols, col_name).is_empty()
}

fn evolved_default_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int16(_) => 2,
        Value::Int32(_) | Value::Float32(_) => 4,
        Value::Int64(_) | Value::Float64(_) => 8,
        Value::Text(s) => s.len(),
        Value::Json(j) => j.as_str().len(),
        Value::Bytes(b) => b.len(),
        Value::Array(a) => a.byte_len(),
        _ => 16,
    }
}

fn total_constraint_expr_bytes(def: &TableDef) -> usize {
    let mut total = 0usize;
    for expr in def.constraints.default_exprs.values() {
        total = total.saturating_add(expr.len());
    }
    for default in def.evolution.defaults.values() {
        total = total.saturating_add(evolved_default_bytes(default));
    }
    for ck in &def.constraints.checks {
        total = total.saturating_add(ck.expr.len());
    }
    total
}

fn check_total_constraint_expr_bytes(def: &TableDef) -> Result<()> {
    if total_constraint_expr_bytes(def) > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            message: "table constraint expressions exceed maximum total length (64 KiB)".to_owned(),
        });
    }
    Ok(())
}

fn check_evolved_default_len(def: &TableDef, default: &Value) -> Result<()> {
    let len = evolved_default_bytes(default);
    if len > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            message: "column default value exceeds maximum length (16 KiB)".to_owned(),
        });
    }
    if total_constraint_expr_bytes(def).saturating_add(len) > MAX_TABLE_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            message: "table constraint expressions exceed maximum total length (64 KiB)".to_owned(),
        });
    }
    Ok(())
}

fn rewrite_check_column_ident(
    expr: &str,
    table_name: &str,
    live_cols: &[(&str, DataType)],
    old_name: &str,
    new_name: &str,
) -> Result<String> {
    let spans = check_column_token_spans(expr, table_name, live_cols, old_name);
    if spans.is_empty() {
        if expr.len() > MAX_CONSTRAINT_EXPR_BYTES {
            return Err(Error::InvalidSchema {
                message: "CHECK constraint expression exceeds maximum length (16 KiB)".to_owned(),
            });
        }
        return Ok(expr.to_owned());
    }
    let replacement = format_check_ident(new_name);
    let removed: usize = spans.iter().map(|&(start, end)| end - start).sum();
    let Some(new_len) = spans
        .len()
        .checked_mul(replacement.len())
        .and_then(|added| (expr.len() - removed).checked_add(added))
    else {
        return Err(Error::InvalidSchema {
            message: "CHECK constraint expression exceeds maximum length (16 KiB)".to_owned(),
        });
    };
    if new_len > MAX_CONSTRAINT_EXPR_BYTES {
        return Err(Error::InvalidSchema {
            message: "CHECK constraint expression exceeds maximum length (16 KiB)".to_owned(),
        });
    }
    let mut out = String::with_capacity(new_len);
    let mut cursor = 0usize;
    for (start, end) in spans {
        out.push_str(&expr[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&expr[cursor..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range::KeyRange;

    fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
        ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        }
    }

    fn items() -> TableDef {
        TableDef {
            id: TableId::ZERO,
            name: "items".to_owned(),
            columns: vec![
                col("id", DataType::Int64, false),
                col("category", DataType::Text, false),
                col("value", DataType::Float64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    fn schema_error(def: &TableDef) -> String {
        match def.validate() {
            Err(Error::InvalidSchema { message }) => message,
            other => panic!("expected InvalidSchema, got {other:?}"),
        }
    }

    /// Columns of `Decimal`, `Date`, and `Timestamp` are accepted (created or added), as key and
    /// index columns too; `DataType::is_valid` is checked; `check_row` and `ADD` defaults check
    /// values with `DataType::admits`.
    #[test]
    fn new_types_are_columns_keys_and_index_columns() {
        for t in [
            DataType::decimal(12, 2).unwrap(),
            DataType::Date,
            DataType::Timestamp,
        ] {
            let mut d = items();
            d.columns[2].data_type = t;
            assert_eq!(d.validate(), Ok(()), "{t:?}");
            let add = SchemaChange::AddColumn {
                column: col("n", t, true),
                default: Value::Null,
            };
            assert!(items().evolve(&add, Timestamp::new(2), 2).is_ok(), "{t:?}");
            d.columns[2].nullable = false;
            d.primary_key = vec![ColumnId::new(2)];
            assert_eq!(d.validate(), Ok(()), "{t:?} key");
            let index = IndexDef {
                id: IndexId::ZERO,
                name: "i".to_owned(),
                table: d.id,
                kind: IndexKind::Bitmap {
                    columns: vec![BitmapColumn::plain(ColumnId::new(2))],
                },
            };
            assert_eq!(index.validate(&d), Ok(()), "{t:?} index");
        }
        let d = DataType::decimal(4, 2).unwrap();
        let add = |default: Value| SchemaChange::AddColumn {
            column: col("n", d, false),
            default,
        };
        assert!(
            items()
                .evolve(
                    &add(Value::decimal(9_999, 2).unwrap()),
                    Timestamp::new(2),
                    2
                )
                .is_ok()
        );
        for bad in [
            Value::decimal(10_000, 2).unwrap(),
            Value::decimal(5, 3).unwrap(),
        ] {
            assert!(items().evolve(&add(bad), Timestamp::new(2), 2).is_err());
        }
        // `DataType::is_valid` is checked.
        let bad = DataType::Decimal {
            precision: 3,
            scale: 4,
        };
        let mut d = items();
        d.columns[2].data_type = bad;
        assert!(schema_error(&d).contains("invalid column type"));
        let add = SchemaChange::AddColumn {
            column: col("n", bad, true),
            default: Value::Null,
        };
        assert!(matches!(
            items().evolve(&add, Timestamp::new(2), 2),
            Err(Error::InvalidSchema { message }) if message.contains("invalid type")
        ));
        let wrong = SchemaChange::AddColumn {
            column: col("n", DataType::Int64, false),
            default: Value::decimal(1, 0).unwrap(),
        };
        assert!(items().evolve(&wrong, Timestamp::new(2), 2).is_err());
        let row = Row::new(vec![
            Value::date_days(1).unwrap(),
            Value::text("c"),
            Value::Null,
        ]);
        assert_eq!(
            items().check_row(&row),
            Err(Error::TypeMismatch {
                column: ColumnId::ZERO
            })
        );
    }

    #[test]
    fn valid_table() {
        assert_eq!(items().validate(), Ok(()));
        for data_type in [DataType::Text, DataType::Bool] {
            let mut d = items();
            d.columns[0].data_type = data_type;
            assert_eq!(d.validate(), Ok(()), "{data_type:?} primary key");
        }
    }

    #[test]
    fn validate_rules() {
        let mut d = items();
        d.name.clear();
        assert_eq!(schema_error(&d), "empty table name");

        let mut d = items();
        d.columns.clear();
        assert_eq!(schema_error(&d), "table has no columns");

        let mut d = items();
        d.columns[1].name.clear();
        assert_eq!(schema_error(&d), "empty column name");

        let mut d = items();
        d.columns[2].name = "id".to_owned();
        assert_eq!(schema_error(&d), "duplicate column name");

        let mut d = items();
        d.primary_key = vec![ColumnId::new(3)];
        assert_eq!(schema_error(&d), "primary key column out of range");

        let mut d = items();
        d.primary_key = vec![ColumnId::new(2)];
        assert_eq!(schema_error(&d), "primary key column is nullable");

        let mut d = items();
        d.columns[2].nullable = false;
        d.primary_key = vec![ColumnId::new(2)];
        assert_eq!(
            schema_error(&d),
            "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)"
        );

        let mut d = items();
        d.columns[1].data_type = DataType::Json;
        d.primary_key = vec![ColumnId::new(1)];
        assert_eq!(
            schema_error(&d),
            "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)"
        );

        let mut d = items();
        d.columns = (0..=u32::from(u16::MAX))
            .map(|i| col(&format!("c{i}"), DataType::Int64, false))
            .collect();
        assert_eq!(schema_error(&d), "too many columns");
    }

    #[test]
    fn check_row_rules() {
        let d = items();
        let ok = Row::new(vec![Value::Int64(1), Value::text("a"), Value::Null]);
        assert_eq!(d.check_row(&ok), Ok(()));
        assert_eq!(
            d.key_of(&ok),
            Some(Key::encode(&d, &[Value::Int64(1)]).unwrap())
        );
        assert_eq!(
            d.check_row(&Row::new(vec![Value::Int64(1)])),
            Err(Error::ArityMismatch {
                expected: 3,
                actual: 1
            })
        );
        assert_eq!(
            d.check_row(&Row::new(vec![Value::Int64(1), Value::Null, Value::Null])),
            Err(Error::NullViolation {
                column: ColumnId::new(1)
            })
        );
        assert_eq!(
            d.check_row(&Row::new(vec![
                Value::Int64(1),
                Value::text("a"),
                Value::Int64(2)
            ])),
            Err(Error::TypeMismatch {
                column: ColumnId::new(2)
            })
        );
    }

    /// Composite keys of 1–16 distinct live NOT NULL key-type columns, in key order (ADR-0025
    /// decision 3); no key column can be dropped; `key_of`, `key_types`, and the `Key`/`KeyRange`
    /// wrappers (errors name the key column).
    #[test]
    fn composite_primary_keys() {
        let mut d = items();
        d.columns[2].nullable = false;
        d.columns[2].data_type = DataType::decimal(12, 2).unwrap();
        d.primary_key = vec![ColumnId::new(1), ColumnId::new(2), ColumnId::ZERO];
        assert_eq!(d.validate(), Ok(()));
        assert!(d.is_key_column(ColumnId::new(2)) && d.is_key_column(ColumnId::ZERO));
        assert_eq!(
            d.key_types(),
            [
                DataType::Text,
                DataType::decimal(12, 2).unwrap(),
                DataType::Int64
            ]
        );
        let price = Value::decimal(250, 2).unwrap();
        let row = Row::new(vec![Value::Int64(7), Value::text("a"), price.clone()]);
        let values = [Value::text("a"), price.clone(), Value::Int64(7)];
        let key = d.key_of(&row).unwrap();
        assert_eq!(key, Key::encode(&d, &values).unwrap());
        assert_eq!(key, Key::encode_typed(&d.key_types(), &values).unwrap());
        assert_eq!(key.decode(&d), Some(values.to_vec()));
        assert_eq!(key.display(&d), "('a', decimal'2.50', 7)");
        // Errors name the key column, not the component's position.
        assert_eq!(
            Key::encode(&d, &[Value::text("a"), Value::Null, Value::Int64(7)]),
            Err(Error::NullViolation {
                column: ColumnId::new(2)
            })
        );
        assert_eq!(
            Key::encode(&d, &[Value::text("a"), price.clone(), Value::text("x")]),
            Err(Error::TypeMismatch {
                column: ColumnId::ZERO
            })
        );
        assert!(matches!(
            Key::encode(&d, &values[..2]),
            Err(Error::ArityMismatch {
                expected: 3,
                actual: 2
            })
        ));
        let prefix = KeyRange::prefix(&d, &values[..1]).unwrap();
        assert!(prefix.contains(&key));
        assert!(
            !prefix
                .contains(&Key::encode(&d, &[Value::text("b"), price, Value::Int64(0)]).unwrap())
        );
        assert_eq!(
            KeyRange::from_values(
                &d,
                std::ops::Bound::Included(&[Value::Int64(1)][..]),
                std::ops::Bound::Unbounded
            ),
            Err(Error::TypeMismatch {
                column: ColumnId::new(1)
            })
        );
        // Evolve: no key column can be dropped; other columns can.
        for c in [0, 1, 2] {
            let drop = SchemaChange::DropColumn {
                column: ColumnId::new(c),
            };
            assert!(
                matches!(
                    d.evolve(&drop, Timestamp::new(2), 2),
                    Err(Error::InvalidSchema { message }) if message == "a primary key column cannot be dropped"
                ),
                "{c}"
            );
        }
        let add = SchemaChange::AddColumn {
            column: col("x", DataType::Int64, true),
            default: Value::Null,
        };
        let d2 = d.evolve(&add, Timestamp::new(2), 2).unwrap();
        let drop_x = SchemaChange::DropColumn {
            column: ColumnId::new(3),
        };
        assert!(d2.evolve(&drop_x, Timestamp::new(3), 3).is_ok());
        // Sixteen columns are the most.
        let mut wide = items();
        wide.columns = (0..17)
            .map(|i| col(&format!("c{i}"), DataType::Int64, false))
            .collect();
        wide.primary_key = (0..16).map(ColumnId::new).collect();
        assert_eq!(wide.validate(), Ok(()));
        wide.primary_key.push(ColumnId::new(16));
        assert_eq!(schema_error(&wide), "primary key has more than 16 columns");
    }

    #[test]
    fn composite_key_validate_rules() {
        let key = |cols: &[u16]| {
            let mut d = items();
            d.primary_key = cols.iter().copied().map(ColumnId::new).collect();
            d.primary_key_index = (!cols.is_empty()).then_some(IndexId::ZERO);
            d
        };
        let keyless = key(&[]);
        assert_eq!(keyless.validate(), Ok(()));
        assert!(!keyless.has_primary_key());
        assert_eq!(
            keyless.key_of(&Row::new(vec![
                Value::Int64(1),
                Value::text("a"),
                Value::Null
            ])),
            None
        );
        assert!(matches!(
            Key::encode(&keyless, &[]),
            Err(Error::InvalidQuery { .. })
        ));
        assert_eq!(
            schema_error(&key(&[0, 1, 0])),
            "duplicate primary key column"
        );
        assert_eq!(
            schema_error(&key(&[1, 3])),
            "primary key column out of range"
        );
        assert_eq!(
            schema_error(&key(&[0, 2])),
            "primary key column is nullable"
        );
        let mut d = key(&[1, 0]);
        assert_eq!(d.validate(), Ok(()));
        d.evolution
            .dropped
            .insert(ColumnId::ZERO, Timestamp::new(1));
        assert_eq!(schema_error(&d), "primary key column is dropped");
        let mut d = key(&[0, 2]);
        d.columns[2].nullable = false;
        assert_eq!(
            schema_error(&d),
            "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)"
        );
    }

    /// `evolve` builds the next definition (add with default, rename, drop) and `conform` /
    /// `slot` read rows stored under older definitions.
    #[test]
    fn evolve_conform_and_slot() {
        let d = items();
        let add = SchemaChange::AddColumn {
            column: col("n", DataType::Int64, false),
            default: Value::Int64(9),
        };
        let d2 = d.evolve(&add, Timestamp::new(4), 2).unwrap();
        let n = ColumnId::new(3);
        assert_eq!(d2.columns.len(), 4);
        assert_eq!(d2.default_of(n), &Value::Int64(9));
        assert_eq!(d2.evolution.shape_version, 2);
        let old = Row::new(vec![Value::Int64(1), Value::text("a"), Value::float(1.0)]);
        let padded = d2.conform(&old);
        assert_eq!(padded.values()[3], Value::Int64(9));
        assert_eq!(old.slot(&d2, n), &Value::Int64(9));
        assert!(matches!(d.conform(&old), Cow::Borrowed(_)), "no copy");
        // Cut: a definition older than the row.
        let new = Row::new(vec![
            Value::Int64(1),
            Value::text("a"),
            Value::Null,
            Value::Int64(3),
        ]);
        assert_eq!(d.conform(&new).values().len(), 3);
        // Rename keeps the shape; the old name is free again.
        let r = SchemaChange::RenameColumn {
            column: ColumnId::new(1),
            name: "cat".to_owned(),
        };
        let d3 = d2.evolve(&r, Timestamp::new(5), 3).unwrap();
        assert_eq!(d3.evolution.shape_version, 2);
        assert_eq!(d3.live_column_named("cat"), Some(ColumnId::new(1)));
        assert_eq!(d3.live_column_named("category"), None);
        // Drop: the slot reads Null, is not live, accepts Null though NOT NULL.
        let drop = SchemaChange::DropColumn {
            column: ColumnId::new(1),
        };
        let d4 = d3.evolve(&drop, Timestamp::new(6), 4).unwrap();
        assert!(d4.is_dropped(ColumnId::new(1)));
        assert_eq!(new.slot(&d4, ColumnId::new(1)), &Value::Null);
        assert_eq!(d4.conform(&new).values()[1], Value::Null);
        assert_eq!(d4.live_columns().count(), 3);
        let written = Row::new(vec![
            Value::Int64(2),
            Value::Null,
            Value::Null,
            Value::Int64(1),
        ]);
        assert_eq!(d4.check_row(&written), Ok(()));
        assert!(d4.check_row(&new).is_err(), "a dropped slot must be Null");
        // A dropped name can be reused; rejected changes.
        let reuse = SchemaChange::AddColumn {
            column: col("cat", DataType::Text, true),
            default: Value::Null,
        };
        assert!(d4.evolve(&reuse, Timestamp::new(7), 5).is_ok());
        for bad in [
            SchemaChange::DropColumn {
                column: ColumnId::ZERO,
            },
            drop.clone(),
            SchemaChange::RenameColumn {
                column: ColumnId::new(2),
                name: "id".to_owned(),
            },
            SchemaChange::AddColumn {
                column: col("x", DataType::Int64, true),
                default: Value::text("no"),
            },
        ] {
            assert!(d4.evolve(&bad, Timestamp::new(7), 5).is_err(), "{bad:?}");
        }
        // Representations on a dropped slot are rejected.
        let i = IndexDef {
            id: IndexId::new(0),
            name: "i".to_owned(),
            table: TableId::ZERO,
            kind: IndexKind::Bitmap {
                columns: vec![BitmapColumn::plain(ColumnId::new(1))],
            },
        };
        assert!(i.validate(&d4).is_err());
        let o = IndexDef {
            kind: IndexKind::Ordered {
                columns: vec![ColumnId::new(1)],
                desc: vec![false],
                unique: false,
            },
            ..i
        };
        assert!(
            o.validate(&d4).is_err(),
            "an ordered index on a dropped slot"
        );
    }

    /// Ordered-index validation (ADR-0029).
    #[test]
    fn ordered_index_rules() {
        let table = TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![
                col("k", DataType::Int64, false),
                col("f", DataType::Float64, true),
                col("j", DataType::Json, true),
                col("s", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::ZERO, ColumnId::new(3)],
            primary_key_index: Some(IndexId::new(99)),
            storage: TableStorage::default(),
            evolution: Evolution::default(),
            constraints: Default::default(),
        };
        let ordered = |columns: &[u16], unique: bool| IndexDef {
            id: IndexId::ZERO,
            name: "o".to_owned(),
            table: TableId::ZERO,
            kind: IndexKind::Ordered {
                columns: columns.iter().copied().map(ColumnId::new).collect(),
                desc: vec![false; columns.len()],
                unique,
            },
        };
        let message = |d: IndexDef| match d.validate(&table) {
            Err(Error::InvalidSchema { message }) => message,
            other => panic!("expected InvalidSchema, got {other:?}"),
        };
        // Float64 and nullable columns are allowed; Json is not.
        assert!(ordered(&[1], true).validate(&table).is_ok());
        assert!(ordered(&[1, 0], false).validate(&table).is_ok());
        assert!(message(ordered(&[2], false)).contains("key type or Float64"));
        assert!(message(ordered(&[9], false)).contains("out of range"));
        assert!(message(ordered(&[0, 3], false)).contains("exactly the primary key"));
        // Mixed-direction DESC on composite PK columns has a distinct sort order and is allowed.
        assert!(
            IndexDef {
                id: IndexId::ZERO,
                name: "pk_desc".to_owned(),
                table: TableId::ZERO,
                kind: IndexKind::Ordered {
                    columns: vec![ColumnId::ZERO, ColumnId::new(3)],
                    desc: vec![true, false],
                    unique: false,
                },
            }
            .validate(&table)
            .is_ok()
        );
        // Mismatched desc length is rejected.
        assert!(
            message(IndexDef {
                id: IndexId::ZERO,
                name: "bad_desc".to_owned(),
                table: TableId::ZERO,
                kind: IndexKind::Ordered {
                    columns: vec![ColumnId::new(1)],
                    desc: vec![],
                    unique: false,
                },
            })
            .contains("desc length")
        );
        // A unique list that includes every key column, in any order or position.
        assert!(message(ordered(&[3, 1, 0], true)).contains("by construction"));
        assert!(ordered(&[3, 1, 0], false).validate(&table).is_ok());
        assert!(ordered(&[3, 1], true).validate(&table).is_ok());
        assert!(message(ordered(&[1; 17], false)).contains("1 to 16"));
        let def = ordered(&[1, 0], true);
        assert_eq!(def.columns(), [ColumnId::new(1), ColumnId::ZERO]);
        assert!(def.is_ordered() && def.is_unique());
        assert_eq!(def.ordered_columns(), [ColumnId::new(1), ColumnId::ZERO]);
        // An ordered index has no bitmap positions (as a bitmap index has no ordered columns),
        // not a panic.
        assert!(def.bitmap_positions().is_empty());
        assert_eq!(def.bitmap_column(), None);
        let bitmap = IndexDef::bitmap(IndexId::ZERO, "b", TableId::ZERO, ColumnId::ZERO);
        assert_eq!(bitmap.columns(), [ColumnId::ZERO]);
        assert_eq!(
            bitmap.bitmap_column().map(|p| p.column),
            Some(ColumnId::ZERO)
        );
        assert!(!bitmap.is_ordered());
        assert!(bitmap.is_plain_bitmap());
    }

    /// Bitmap-index validation over positions and bands.
    #[test]
    fn bitmap_index_rules() {
        let mut table = TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![
                col("k", DataType::Int64, false),
                col("n", DataType::Int64, false),
                col("s", DataType::Text, false),
                col("p", DataType::decimal(12, 2).unwrap(), false),
                col("d", DataType::Date, false),
                col("ts", DataType::Timestamp, false),
                col("f", DataType::Float64, false),
                col("null", DataType::Int64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::default(),
            evolution: Evolution::default(),
            constraints: Default::default(),
        };
        let int = |v: i64| Value::Int64(v);
        let banded = |c: u16, bounds: Vec<Value>| BitmapColumn {
            column: ColumnId::new(c),
            bands: Some(Bands::new(table.columns[usize::from(c)].data_type, bounds).unwrap()),
        };
        let plain = |c: u16| BitmapColumn::plain(ColumnId::new(c));
        let def = |columns: Vec<BitmapColumn>| IndexDef {
            id: IndexId::ZERO,
            name: "b".to_owned(),
            table: TableId::ZERO,
            kind: IndexKind::Bitmap { columns },
        };
        let message = |d: IndexDef, t: &TableDef| match d.validate(t) {
            Err(Error::InvalidSchema { message }) => message,
            other => panic!("expected InvalidSchema, got {other:?}"),
        };
        let repeated = def(vec![
            plain(1),
            plain(2),
            banded(3, vec![Value::decimal(1_000, 2).unwrap()]),
            banded(4, vec![Value::date_days(10).unwrap()]),
            banded(5, vec![Value::timestamp_micros(0).unwrap()]),
            banded(1, vec![int(1)]),
        ]);
        assert!(message(repeated, &table).contains("repeated"));
        let six = def(vec![
            plain(1),
            plain(2),
            banded(3, vec![Value::decimal(1_000, 2).unwrap()]),
            banded(4, vec![Value::date_days(10).unwrap()]),
            banded(5, vec![Value::timestamp_micros(0).unwrap()]),
            plain(0),
        ]);
        assert_eq!(six.validate(&table), Ok(()));
        assert_eq!(six.columns().len(), 6);
        assert_eq!(six.bitmap_positions()[2].bands.as_ref().unwrap().len(), 1);
        assert!(!six.is_plain_bitmap());
        assert!(message(def(Vec::new()), &table).contains("1 to 16"));
        // 17 positions (the table is widened so they are distinct).
        let mut wide = table.clone();
        for i in 0..17 {
            wide.columns
                .push(col(&format!("w{i}"), DataType::Int64, false));
        }
        let seventeen: Vec<BitmapColumn> = (8..25).map(plain).collect();
        assert!(message(def(seventeen), &wide).contains("1 to 16"));
        assert_eq!(def((8..24).map(plain).collect()).validate(&wide), Ok(()));
        assert!(message(def(vec![plain(7)]), &table).contains("NOT NULL"));
        assert!(message(def(vec![plain(6)]), &table).contains("index type"));
        assert!(message(def(vec![plain(9)]), &table).contains("out of range"));
        // Bands of another type than the column's (a banded Text, an Int64 bound on a Date).
        let text = BitmapColumn {
            column: ColumnId::new(2),
            bands: Some(Bands::new(DataType::Int64, vec![int(1)]).unwrap()),
        };
        assert!(message(def(vec![text]), &table).contains("banded"));
        let date = BitmapColumn {
            column: ColumnId::new(4),
            bands: Some(Bands::new(DataType::Int64, vec![int(1)]).unwrap()),
        };
        assert!(message(def(vec![date]), &table).contains("banded"));
        // A Decimal bound of another scale than the column's.
        let scale = BitmapColumn {
            column: ColumnId::new(3),
            bands: Some(
                Bands::new(
                    DataType::decimal(12, 1).unwrap(),
                    vec![Value::decimal(10, 1).unwrap()],
                )
                .unwrap(),
            ),
        };
        assert!(message(def(vec![scale]), &table).contains("banded"));
        // A dropped column.
        table = table
            .evolve(
                &SchemaChange::DropColumn {
                    column: ColumnId::new(1),
                },
                Timestamp::new(2),
                2,
            )
            .unwrap();
        assert!(message(def(vec![plain(1)]), &table).contains("dropped"));
    }

    #[test]
    fn check_constraint_rewrites_on_rename_and_blocks_drop() {
        let mut table = TableDef {
            id: TableId::ZERO,
            name: "orders".to_owned(),
            columns: vec![
                col("id", DataType::Int64, false),
                col("amount", DataType::Int64, false),
                col("status", DataType::Text, false),
                col("lower", DataType::Text, false),
                col("order", DataType::Int64, false),
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: TableConstraints {
                default_exprs: BTreeMap::new(),
                type_bounds: BTreeMap::new(),
                checks: vec![
                    CheckConstraint {
                        name: Some("ck_amount".to_owned()),
                        expr: "amount > 0 AND orders.amount < 1000".to_owned(),
                    },
                    CheckConstraint {
                        name: Some("ck_status".to_owned()),
                        expr: "status <> 'status' AND status <> 'a''status' -- status\n AND /* status */ \"status\" <> ''".to_owned(),
                    },
                    CheckConstraint {
                        name: Some("ck_lower".to_owned()),
                        expr: "lower(lower) <> 'lower' AND CAST(amount AS INT) > 0 AND amount::INT > 0".to_owned(),
                    },
                    CheckConstraint {
                        name: Some("ck_quoted".to_owned()),
                        expr: "\"order\" >= 0".to_owned(),
                    },
                ],
                foreign_keys: Vec::new(),
            },
        };

        // Dropping a checked column fails atomically inside `evolve`.
        assert!(
            table
                .evolve(
                    &SchemaChange::DropColumn {
                        column: ColumnId::new(1),
                    },
                    Timestamp::new(2),
                    2,
                )
                .is_err()
        );

        // Renaming `amount` -> `total amount` (needs quoting) rewrites bare & table-qualified refs.
        table = table
            .evolve(
                &SchemaChange::RenameColumn {
                    column: ColumnId::new(1),
                    name: "total amount".to_owned(),
                },
                Timestamp::new(3),
                3,
            )
            .unwrap();
        assert_eq!(
            table.constraints.checks[0].expr,
            "\"total amount\" > 0 AND orders.\"total amount\" < 1000"
        );
        assert_eq!(
            table.constraints.checks[2].expr,
            "lower(lower) <> 'lower' AND CAST(\"total amount\" AS INT) > 0 AND \"total amount\"::INT > 0"
        );

        // Renaming `status` -> `state` preserves string literals & comments verbatim.
        table = table
            .evolve(
                &SchemaChange::RenameColumn {
                    column: ColumnId::new(2),
                    name: "state".to_owned(),
                },
                Timestamp::new(4),
                4,
            )
            .unwrap();
        assert_eq!(
            table.constraints.checks[1].expr,
            "state <> 'status' AND state <> 'a''status' -- status\n AND /* status */ state <> ''"
        );

        // Renaming `lower` -> `label` leaves `lower(` function name untouched.
        table = table
            .evolve(
                &SchemaChange::RenameColumn {
                    column: ColumnId::new(3),
                    name: "label".to_owned(),
                },
                Timestamp::new(5),
                5,
            )
            .unwrap();
        assert_eq!(
            table.constraints.checks[2].expr,
            "lower(label) <> 'lower' AND CAST(\"total amount\" AS INT) > 0 AND \"total amount\"::INT > 0"
        );

        // Renaming quoted keyword column `"order"` -> `seq` rewrites `"order"` cleanly.
        table = table
            .evolve(
                &SchemaChange::RenameColumn {
                    column: ColumnId::new(4),
                    name: "seq".to_owned(),
                },
                Timestamp::new(6),
                6,
            )
            .unwrap();
        assert_eq!(table.constraints.checks[3].expr, "seq >= 0");

        // Adding a new column with old name `amount` can be dropped freely while `"total amount"`
        // remains protected by its CHECK constraint.
        table = table
            .evolve(
                &SchemaChange::AddColumn {
                    column: col("amount", DataType::Int64, true),
                    default: Value::Null,
                },
                Timestamp::new(7),
                7,
            )
            .unwrap();
        assert!(
            table
                .evolve(
                    &SchemaChange::DropColumn {
                        column: ColumnId::new(1),
                    },
                    Timestamp::new(8),
                    8,
                )
                .is_err()
        );
        table = table
            .evolve(
                &SchemaChange::DropColumn {
                    column: ColumnId::new(5),
                },
                Timestamp::new(8),
                8,
            )
            .unwrap();
        assert!(table.is_dropped(ColumnId::new(5)));
    }
}
