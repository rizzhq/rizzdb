//! Index, view, sequence definitions, qualified identifier helpers, and [`Row`] representation.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;

use crate::bands::Bands;
use crate::error::{Error, Result};
use crate::ids::{ColumnId, EnumTypeId, IndexId, TableId};
use crate::types::DataType;
use crate::value::{EnumVal, Value};

use super::{ColumnDef, MAX_KEY_COLUMNS, TableDef};

/// What kind of index an [`IndexDef`] defines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexKind {
    /// A bitmap index (ADR-0008) over 1 to [`MAX_BITMAP_COLUMNS`] distinct live `NOT NULL`
    /// columns, its *positions* (docs/internals/indexes-and-segments.md): an unbanded position's column is of an
    /// index type ([`DataType::is_index_type`]), a banded one's of a bandable type
    /// ([`DataType::is_bandable`]).
    Bitmap {
        /// The positions, in index order.
        columns: Vec<BitmapColumn>,
    },
    /// An ordered index (`ADR-0029`, `docs/internals/indexes-and-segments.md`): 1 to 16 key elements (plain live columns or
    /// compiled `IMMUTABLE` expressions of an ordered-index type), nullable allowed, in index
    /// order, with an optional `IMMUTABLE` partial-index predicate.
    Ordered {
        /// The indexed key elements (plain columns or compiled expressions), in index order.
        keys: Vec<super::IndexKey>,
        /// Per-key descending flags (`desc.len() == keys.len()`, `true` = `DESC`).
        desc: Vec<bool>,
        /// Whether the index enforces uniqueness of its non-NULL tuples (among rows matching
        /// `predicate`).
        unique: bool,
        /// Optional partial-index `WHERE` predicate (`None` = full-table index).
        predicate: Option<super::IndexExpr>,
    },
    /// An inverted roaring-bitmap full-text index over 1 to 16 distinct live `Text` or `Json`
    /// columns (`columns[0]` receives 2× title boost in BM25; `columns[1..]` form the body;
    /// `docs/internals/indexes-and-segments.md` tokenizes leaf string values of `Json` columns).
    Fulltext {
        /// The indexed `Text` or `Json` columns (`columns[0]` is primary/title-boosted).
        columns: Vec<ColumnId>,
    },
    /// Dynamic JSON path roaring-bitmap index over a single live `Json` column (`docs/internals/indexes-and-segments.md`),
    /// mapping `(dot_path, typed_scalar_value)` pairs to document bitmaps.
    JsonBitmap {
        /// The indexed `Json` column.
        column: ColumnId,
    },
}

/// Most columns of an ordered index (as of a composite primary key, docs/internals/storage-and-wal.md).
pub const MAX_INDEX_COLUMNS: usize = MAX_KEY_COLUMNS;

/// Most columns (positions) of a bitmap index (docs/internals/indexes-and-segments.md).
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
/// index, or a dynamic JSON path bitmap index (`docs/internals/indexes-and-segments.md`).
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

/// Explicit catalog dependency recorded for a persisted SQL view (`docs/internals/mvcc-and-transactions.md`, `docs/internals/sql-and-types.md`).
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
    /// Dependency on a persisted user-defined `ENUM` type (`docs/internals/sql-and-types.md`).
    Enum {
        /// Referenced enum type ID.
        id: EnumTypeId,
    },
}

/// Definition of a persisted SQL view (`CREATE [OR REPLACE] VIEW`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewDef {
    /// View name (case-preserved; matched ASCII case-insensitively).
    pub name: String,
    /// Defining `SELECT` query SQL text (with `SELECT *` / `t.*` expanded at view creation,
    /// `docs/internals/mvcc-and-transactions.md`).
    pub sql: String,
    /// Output column names and types validated at creation/replacement time.
    pub columns: Vec<(String, DataType)>,
    /// Explicit ID-based catalog dependencies (`docs/internals/mvcc-and-transactions.md`).
    pub deps: Vec<ViewDep>,
}

impl ViewDef {
    /// Remaps any staged [`TableId`] inside `deps` (`ViewDep::Table`) to its dense committed ID.
    pub fn remap_staged_ids(&mut self, base_table_count: u32) -> Option<()> {
        for dep in &mut self.deps {
            if let ViewDep::Table { table_id, .. } = dep {
                *table_id = table_id.remap_staged(base_table_count)?;
            }
        }
        Some(())
    }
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
    /// Stable ID-based owner `(TableId, ColumnId)` (`docs/internals/mvcc-and-transactions.md`); survives `RENAME COLUMN` and is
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

    /// Remaps any staged owning [`TableId`] in `owned_by_id` to its dense committed ID.
    pub fn remap_staged_ids(&mut self, base_table_count: u32) -> Option<()> {
        if let Some((tid, _)) = &mut self.owned_by_id {
            *tid = tid.remap_staged(base_table_count)?;
        }
        Some(())
    }

    /// Returns the inclusive `(min, max)` integer bounds for a sequence's backing integer type.
    pub fn type_limits(data_type: DataType) -> Result<(i64, i64)> {
        match data_type {
            DataType::Int16 => Ok((i64::from(i16::MIN), i64::from(i16::MAX))),
            DataType::Int32 => Ok((i64::from(i32::MIN), i64::from(i32::MAX))),
            DataType::Int64 => Ok((i64::MIN, i64::MAX)),
            other => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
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
                kind: crate::QueryErrorKind::Syntax,
                message: "INCREMENT must not be zero".to_owned(),
            });
        }
        if self.min_value < type_min || self.min_value > type_max {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "MINVALUE ({}) is out of range for sequence type {:?}",
                    self.min_value, self.data_type
                ),
            });
        }
        if self.max_value < type_min || self.max_value > type_max {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "MAXVALUE ({}) is out of range for sequence type {:?}",
                    self.max_value, self.data_type
                ),
            });
        }
        if self.min_value >= self.max_value {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "MINVALUE ({}) must be less than MAXVALUE ({})",
                    self.min_value, self.max_value
                ),
            });
        }
        if self.start_value < self.min_value {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "START value ({}) cannot be less than MINVALUE ({})",
                    self.start_value, self.min_value
                ),
            });
        }
        if self.start_value > self.max_value {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!(
                    "START value ({}) cannot be greater than MAXVALUE ({})",
                    self.start_value, self.max_value
                ),
            });
        }
        if self.cache < 1 {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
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
                        kind: crate::QueryErrorKind::Syntax,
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
                        kind: crate::QueryErrorKind::Syntax,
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
                kind: crate::QueryErrorKind::Syntax,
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

impl IndexKind {
    /// Constructs a plain (full-table, column-only) ordered index kind (`ADR-0029`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn ordered_plain(columns: Vec<ColumnId>, desc: Vec<bool>, unique: bool) -> Self {
        Self::Ordered {
            keys: columns.into_iter().map(super::IndexKey::Column).collect(),
            desc,
            unique,
            predicate: None,
        }
    }
}

impl IndexDef {
    /// Remaps any staged [`IndexId`] or [`TableId`] inside `self` to its dense committed ID.
    pub fn remap_staged_ids(&mut self, base_table_count: u32, base_index_count: u32) -> Option<()> {
        self.id = self.id.remap_staged(base_index_count)?;
        self.table = self.table.remap_staged(base_table_count)?;
        Some(())
    }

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

    /// A dynamic JSON path bitmap index on `column` (`docs/internals/indexes-and-segments.md`).
    pub fn json_bitmap(id: IndexId, name: &str, table: TableId, column: ColumnId) -> Self {
        Self {
            id,
            name: name.to_owned(),
            table,
            kind: IndexKind::JsonBitmap { column },
        }
    }

    /// The plain indexed columns, in index order. For an ordered index with expression keys, only
    /// plain [`super::IndexKey::Column`] entries are returned; callers needing every column read
    /// by keys, expressions, and partial predicates must use [`Self::referenced_columns`].
    pub fn columns(&self) -> Vec<ColumnId> {
        match &self.kind {
            IndexKind::Bitmap { columns } => columns.iter().map(|p| p.column).collect(),
            IndexKind::Ordered { keys, .. } => {
                keys.iter().filter_map(super::IndexKey::as_column).collect()
            }
            IndexKind::Fulltext { columns } => columns.clone(),
            IndexKind::JsonBitmap { column } => vec![*column],
        }
    }

    /// Unique sorted list of every [`ColumnId`] read by this index — including plain keys,
    /// expression key subtrees, and any partial-index predicate (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn referenced_columns(&self) -> Vec<ColumnId> {
        match &self.kind {
            IndexKind::Ordered {
                keys, predicate, ..
            } => {
                let mut set = alloc::collections::BTreeSet::new();
                for key in keys {
                    key.collect_columns(&mut set);
                }
                if let Some(pred) = predicate {
                    pred.collect_columns(&mut set);
                }
                set.into_iter().collect()
            }
            _ => {
                let mut set = alloc::collections::BTreeSet::new();
                for c in self.columns() {
                    set.insert(c);
                }
                set.into_iter().collect()
            }
        }
    }

    /// Whether this index is the catalog-owned primary-key ordered unique index of `table`
    /// (`ADR-0090`).
    #[must_use]
    pub fn is_primary_key_of(&self, table: &TableDef) -> bool {
        table.primary_key_index == Some(self.id)
    }

    /// An ordered index's key elements, borrowed (empty for other index kinds; `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn ordered_keys(&self) -> &[super::IndexKey] {
        match &self.kind {
            IndexKind::Ordered { keys, .. } => keys,
            IndexKind::Bitmap { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => &[],
        }
    }

    /// An ordered index's partial predicate, if any (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn predicate(&self) -> Option<&super::IndexExpr> {
        match &self.kind {
            IndexKind::Ordered { predicate, .. } => predicate.as_ref(),
            IndexKind::Bitmap { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => None,
        }
    }

    /// Whether this is a partial ordered index (`WHERE` predicate present; `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn is_partial(&self) -> bool {
        self.predicate().is_some()
    }

    /// Whether this ordered index has at least one expression key (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn has_expressions(&self) -> bool {
        self.ordered_keys().iter().any(super::IndexKey::is_expr)
    }

    /// Plain key columns of an ordered index if **all** keys are plain columns (regardless of
    /// whether a partial predicate is present). Returns `None` for non-ordered or expression
    /// indexes.
    #[must_use]
    pub fn plain_ordered_columns(&self) -> Option<Vec<ColumnId>> {
        let IndexKind::Ordered { keys, .. } = &self.kind else {
            return None;
        };
        keys.iter().map(super::IndexKey::as_column).collect()
    }

    /// Plain key columns of an ordered index if it is **both** non-partial and has no expression
    /// keys (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn plain_full_ordered_columns(&self) -> Option<Vec<ColumnId>> {
        if self.is_partial() {
            return None;
        }
        self.plain_ordered_columns()
    }

    /// Whether this index is a non-partial, column-only `UNIQUE` ordered index eligible to back
    /// `pg_constraint` `UNIQUE` entries and `FOREIGN KEY` references (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub fn is_constraint_eligible_unique(&self) -> bool {
        matches!(
            &self.kind,
            IndexKind::Ordered {
                unique: true,
                predicate: None,
                keys,
                ..
            } if keys.iter().all(|k| !k.is_expr())
        )
    }

    /// An ordered index's per-key `DESC` flags, borrowed (empty for other index kinds).
    pub fn ordered_desc(&self) -> &[bool] {
        match &self.kind {
            IndexKind::Ordered { desc, .. } => desc,
            IndexKind::Bitmap { .. }
            | IndexKind::Fulltext { .. }
            | IndexKind::JsonBitmap { .. } => &[],
        }
    }

    /// An ordered index's [`crate::IndexColumn`] descriptors for `table` (including per-key
    /// `DESC` ordering and nullable markers for expression keys); empty for other index kinds.
    pub fn ordered_index_columns(&self, table: &TableDef) -> Vec<crate::IndexColumn> {
        match &self.kind {
            IndexKind::Ordered { keys, desc, .. } => keys
                .iter()
                .enumerate()
                .map(|(i, k)| {
                    let is_desc = desc.get(i).copied().unwrap_or(false);
                    match k {
                        super::IndexKey::Column(c) => {
                            crate::IndexColumn::of_ordered(table, *c, is_desc)
                        }
                        super::IndexKey::Expr { data_type, .. } => crate::IndexColumn {
                            data_type: *data_type,
                            nullable: true,
                            desc: is_desc,
                        },
                    }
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

    /// Whether this is a dynamic JSON path bitmap index (`docs/internals/indexes-and-segments.md`).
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
    /// keys of an ordered-index type (plain columns must not repeat; expressions and predicates
    /// must reference live columns). Full-table plain-column indexes may not duplicate the primary
    /// key.
    pub fn validate(&self, table: &TableDef) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: message.to_owned(),
            })
        };
        if self.name.is_empty() {
            return invalid("empty index name");
        }
        let live = |c: ColumnId| -> Result<&ColumnDef> {
            let Some(col) = table.columns.get(c.index()) else {
                return Err(Error::InvalidSchema {
                    kind: crate::SchemaErrorKind::InvalidDefinition,
                    message: "index column out of range".to_owned(),
                });
            };
            if table.is_dropped(c) {
                return Err(Error::InvalidSchema {
                    kind: crate::SchemaErrorKind::InvalidDefinition,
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
                let mut seen = alloc::collections::BTreeSet::new();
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
                keys,
                desc,
                unique,
                predicate,
            } => {
                if keys.is_empty() || keys.len() > MAX_INDEX_COLUMNS {
                    return invalid("an ordered index has 1 to 16 columns");
                }
                if desc.len() != keys.len() {
                    return invalid("an ordered index desc length must match its columns");
                }
                let mut seen_plain = alloc::collections::BTreeSet::new();
                for key in keys {
                    match key {
                        super::IndexKey::Column(c) => {
                            if !seen_plain.insert(*c) {
                                return invalid("an ordered index column is repeated");
                            }
                            if !live(*c)?.data_type.is_ordered_index_type() {
                                return invalid(
                                    "an ordered index column must be of a key type or Float64",
                                );
                            }
                        }
                        super::IndexKey::Expr { expr, data_type } => {
                            expr.validate(table)?;
                            if !data_type.is_ordered_index_type() {
                                return invalid(
                                    "an ordered index expression must return a key type or Float64",
                                );
                            }
                        }
                    }
                }
                if let Some(pred) = predicate {
                    pred.validate(table)?;
                }
                let plain_full = self.plain_full_ordered_columns();
                if self.is_primary_key_of(table) {
                    let Some(plain_cols) = plain_full else {
                        return invalid(
                            "primary key index cannot be partial or contain expression keys",
                        );
                    };
                    if !*unique || plain_cols != table.primary_key || desc.iter().any(|&d| d) {
                        return invalid(
                            "primary key index must be an ascending unique index on the table's primary key columns",
                        );
                    }
                    for c in plain_cols {
                        let col = live(c)?;
                        if col.nullable || !col.data_type.is_key_type() {
                            return invalid("primary key index columns must be NOT NULL key types");
                        }
                    }
                } else if let Some(plain_cols) = plain_full
                    && table.has_primary_key()
                    && plain_cols == table.primary_key
                    && desc.iter().all(|&d| !d)
                {
                    return invalid("an ordered index on exactly the primary key");
                }
            }
            IndexKind::Fulltext { columns } => {
                if columns.is_empty() || columns.len() > MAX_INDEX_COLUMNS {
                    return invalid("a fulltext index has 1 to 16 columns");
                }
                let mut seen = alloc::collections::BTreeSet::new();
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
        debug_assert!(
            self.blob_at(c.index()).is_none(),
            "Row::slot called on unresolved out-of-row blob slot {} (table '{}')",
            c.index(),
            def.name
        );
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
                        .saturating_add(core::mem::size_of::<Value>()),
                );
            } else if let Some(v) = self.values.get(idx) {
                total = total.saturating_add(crate::query_memory::value_bytes(v));
            }
        }
        total
    }
}

/// Initial gap between consecutive enum label sort keys (`1 << 40`; `docs/internals/sql-and-types.md`).
///
/// Gives 40 consecutive `ADD VALUE BEFORE`/`AFTER` bisections between any two adjacent labels
/// without rewriting stored rows or indexes, while leaving ~2^23 positive and negative initial
/// slots before approaching `i64` limits.
pub const ENUM_SORT_STEP: i64 = 1_i64 << 40;

/// Maximum UTF-8 byte length of an enum label (matches PostgreSQL `NAMEDATALEN - 1 = 63`).
pub const MAX_ENUM_LABEL_BYTES: usize = 63;

/// Maximum number of labels allowed in a single enum type.
pub const MAX_ENUM_LABELS: usize = 65_536;

/// One label in a user-defined `ENUM` type (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumLabel {
    /// Case-sensitive UTF-8 label text (`<= 63` bytes, no NUL bytes).
    pub name: String,
    /// Immutable definition-order sort key stored physically as `i64`.
    pub sort_order: i64,
}

/// Insertion position for `ALTER TYPE ... ADD VALUE` (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnumPlacement {
    /// Append after the current last label (default).
    End,
    /// Insert immediately before the named existing label.
    Before(String),
    /// Insert immediately after the named existing label.
    After(String),
}

/// Definition of a persisted user-defined `ENUM` type (`CREATE TYPE ... AS ENUM (...)`; `docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumDef {
    /// Monotonic, never-reused type identifier.
    pub id: EnumTypeId,
    /// Canonical object key (`"status"` in `public`, or `"schema.status"` in a user schema).
    pub name: String,
    /// Labels kept strictly sorted by ascending `sort_order`.
    pub labels: Vec<EnumLabel>,
}

fn validate_enum_label_text(label: &str) -> Result<()> {
    if label.len() > MAX_ENUM_LABEL_BYTES {
        return Err(Error::InvalidValue {
            message: format!(
                "invalid enum label {:?}: must be at most {MAX_ENUM_LABEL_BYTES} bytes",
                label
            ),
        });
    }
    if label.as_bytes().contains(&0) {
        return Err(Error::InvalidEncoding {
            message: "invalid byte sequence for encoding \"UTF8\" in enum label: 0x00".to_owned(),
        });
    }
    Ok(())
}

impl EnumDef {
    /// Creates a new [`EnumDef`] assigning initial gap-spaced `sort_order` keys (`(i + 1) * ENUM_SORT_STEP`).
    pub fn new(id: EnumTypeId, name: String, label_names: &[&str]) -> Result<Self> {
        if name.trim().is_empty() {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: "enum type name must not be empty".to_owned(),
            });
        }
        if label_names.len() > MAX_ENUM_LABELS {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "enum type '{}' has {} labels (maximum {MAX_ENUM_LABELS})",
                    name,
                    label_names.len()
                ),
            });
        }
        let mut labels = Vec::with_capacity(label_names.len());
        let mut seen = alloc::collections::BTreeSet::new();
        for (idx, &raw) in label_names.iter().enumerate() {
            validate_enum_label_text(raw)?;
            if !seen.insert(raw) {
                return Err(Error::InvalidSchema {
                    kind: crate::SchemaErrorKind::DuplicateObject,
                    message: format!("enum label \"{raw}\" used more than once"),
                });
            }
            let sort_order = ((idx as i64) + 1)
                .checked_mul(ENUM_SORT_STEP)
                .ok_or_else(|| Error::InvalidValue {
                    message: "enum sort_order overflow".to_owned(),
                })?;
            labels.push(EnumLabel {
                name: raw.to_owned(),
                sort_order,
            });
        }
        Ok(Self { id, name, labels })
    }

    /// Validates catalog invariants on a decoded [`EnumDef`].
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: "enum type name must not be empty".to_owned(),
            });
        }
        if self.labels.len() > MAX_ENUM_LABELS {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "enum type '{}' exceeds maximum label count ({MAX_ENUM_LABELS})",
                    self.name
                ),
            });
        }
        let mut seen = alloc::collections::BTreeSet::new();
        let mut prev_order: Option<i64> = None;
        for lbl in &self.labels {
            validate_enum_label_text(&lbl.name)?;
            if !seen.insert(lbl.name.as_str()) {
                return Err(Error::InvalidSchema {
                    kind: crate::SchemaErrorKind::InvalidDefinition,
                    message: format!("duplicate enum label \"{}\" in '{}'", lbl.name, self.name),
                });
            }
            if let Some(prev) = prev_order
                && lbl.sort_order <= prev
            {
                return Err(Error::InvalidSchema {
                    kind: crate::SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "enum '{}' labels are not strictly sorted by sort_order",
                        self.name
                    ),
                });
            }
            prev_order = Some(lbl.sort_order);
        }
        Ok(())
    }

    /// Schema portion of [`Self::name`] (`"public"` when unqualified).
    #[must_use]
    pub fn schema_name(&self) -> &str {
        split_schema_name(&self.name).0
    }

    /// Unqualified type name portion of [`Self::name`].
    #[must_use]
    pub fn local_name(&self) -> &str {
        split_schema_name(&self.name).1
    }

    /// Looks up the label text for `sort_order` in `O(log n)` time.
    #[must_use]
    pub fn label_of(&self, sort_order: i64) -> Option<&str> {
        self.labels
            .binary_search_by_key(&sort_order, |l| l.sort_order)
            .ok()
            .map(|idx| self.labels[idx].name.as_str())
    }

    /// Looks up the `sort_order` of an exact (case-sensitive) label.
    #[must_use]
    pub fn sort_order_of(&self, label: &str) -> Option<i64> {
        self.labels
            .iter()
            .find(|l| l.name == label)
            .map(|l| l.sort_order)
    }

    /// Unconditionally schema-qualified SQL type name (e.g. `public.mood`, `app."My Mood"`),
    /// matching PostgreSQL's `FORMAT_TYPE_FORCE_QUALIFY` so deparsed SQL re-binds cleanly
    /// regardless of session `search_path`.
    #[must_use]
    pub fn qualified_sql_name(&self) -> String {
        crate::sql_ident::quote_qualified_ident_if_needed(self.schema_name(), self.local_name())
    }

    /// Parses a label text literal into [`Value::Enum`], returning `22P02` (`InvalidValue`) if
    /// the label is not defined on this enum.
    pub fn parse_value(&self, label: &str) -> Result<Value> {
        let sort_order = self
            .sort_order_of(label)
            .ok_or_else(|| Error::InvalidValue {
                message: format!(
                    "invalid input value for enum {}: \"{label}\"",
                    self.local_name()
                ),
            })?;
        Ok(Value::Enum(EnumVal::new(self.id, sort_order)))
    }

    /// First label value in definition order (`enum_first`), or `None` if the enum has no labels.
    #[must_use]
    pub fn first_value(&self) -> Option<Value> {
        self.labels
            .first()
            .map(|l| Value::Enum(EnumVal::new(self.id, l.sort_order)))
    }

    /// Last label value in definition order (`enum_last`), or `None` if the enum has no labels.
    #[must_use]
    pub fn last_value(&self) -> Option<Value> {
        self.labels
            .last()
            .map(|l| Value::Enum(EnumVal::new(self.id, l.sort_order)))
    }

    /// All label values in definition order (`enum_range(NULL::e)`).
    #[must_use]
    pub fn all_values(&self) -> Vec<Value> {
        self.labels
            .iter()
            .map(|l| Value::Enum(EnumVal::new(self.id, l.sort_order)))
            .collect()
    }

    /// PostgreSQL `pg_enum.enumsortorder` (`float4`) projection of `sort_order`.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    #[must_use]
    pub fn pg_sort_order(sort_order: i64) -> f32 {
        (sort_order as f64 / ENUM_SORT_STEP as f64) as f32
    }

    /// Returns `(updated_def, added)` after `ALTER TYPE ... ADD VALUE [IF NOT EXISTS] label [BEFORE|AFTER]`.
    ///
    /// Existing labels retain their exact `sort_order` keys (`docs/internals/sql-and-types.md`), so no stored rows or
    /// indexes need rewriting.
    pub fn add_value(
        &self,
        label: &str,
        placement: EnumPlacement,
        if_not_exists: bool,
    ) -> Result<(Self, bool)> {
        validate_enum_label_text(label)?;
        if self.sort_order_of(label).is_some() {
            if if_not_exists {
                return Ok((self.clone(), false));
            }
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::DuplicateObject,
                message: format!("enum label \"{label}\" already exists"),
            });
        }
        if self.labels.len() >= MAX_ENUM_LABELS {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: format!(
                    "enum type '{}' exceeds maximum label count ({MAX_ENUM_LABELS})",
                    self.name
                ),
            });
        }

        let (insert_idx, sort_order) = match placement {
            EnumPlacement::End => {
                let order = match self.labels.last() {
                    None => ENUM_SORT_STEP,
                    Some(last) => last.sort_order.checked_add(ENUM_SORT_STEP).ok_or_else(|| {
                        Error::InvalidValue {
                            message: format!(
                                "cannot add label \"{label}\" to enum '{}': sort_order exhausted",
                                self.name
                            ),
                        }
                    })?,
                };
                (self.labels.len(), order)
            }
            EnumPlacement::Before(ref neighbor) => {
                let pos = self
                    .labels
                    .iter()
                    .position(|l| l.name == *neighbor)
                    .ok_or_else(|| Error::InvalidParameterValue {
                        message: format!("\"{neighbor}\" is not an existing enum label"),
                    })?;
                let order = if pos == 0 {
                    self.labels[0]
                        .sort_order
                        .checked_sub(ENUM_SORT_STEP)
                        .ok_or_else(|| Error::InvalidValue {
                            message: format!(
                                "cannot add label \"{label}\" before \"{neighbor}\": sort_order exhausted"
                            ),
                        })?
                } else {
                    let lo = self.labels[pos - 1].sort_order;
                    let hi = self.labels[pos].sort_order;
                    let gap = hi.saturating_sub(lo);
                    if gap <= 1 {
                        return Err(Error::InvalidValue {
                            message: format!(
                                "cannot insert enum label \"{label}\" between \"{}\" and \"{neighbor}\": no sort_order space left",
                                self.labels[pos - 1].name
                            ),
                        });
                    }
                    lo + gap / 2
                };
                (pos, order)
            }
            EnumPlacement::After(ref neighbor) => {
                let pos = self
                    .labels
                    .iter()
                    .position(|l| l.name == *neighbor)
                    .ok_or_else(|| Error::InvalidParameterValue {
                        message: format!("\"{neighbor}\" is not an existing enum label"),
                    })?;
                let order = if pos + 1 == self.labels.len() {
                    self.labels[pos]
                        .sort_order
                        .checked_add(ENUM_SORT_STEP)
                        .ok_or_else(|| Error::InvalidValue {
                            message: format!(
                                "cannot add label \"{label}\" after \"{neighbor}\": sort_order exhausted"
                            ),
                        })?
                } else {
                    let lo = self.labels[pos].sort_order;
                    let hi = self.labels[pos + 1].sort_order;
                    let gap = hi.saturating_sub(lo);
                    if gap <= 1 {
                        return Err(Error::InvalidValue {
                            message: format!(
                                "cannot insert enum label \"{label}\" between \"{neighbor}\" and \"{}\": no sort_order space left",
                                self.labels[pos + 1].name
                            ),
                        });
                    }
                    lo + gap / 2
                };
                (pos + 1, order)
            }
        };

        let mut updated = self.clone();
        updated.labels.insert(
            insert_idx,
            EnumLabel {
                name: label.to_owned(),
                sort_order,
            },
        );
        Ok((updated, true))
    }

    /// Returns an updated [`EnumDef`] after `ALTER TYPE ... RENAME VALUE old_label TO new_label`.
    ///
    /// Preserves the label's `sort_order` so stored rows and indexes remain valid (`docs/internals/sql-and-types.md`).
    pub fn rename_value(&self, old_label: &str, new_label: &str) -> Result<Self> {
        validate_enum_label_text(new_label)?;
        let pos = self
            .labels
            .iter()
            .position(|l| l.name == old_label)
            .ok_or_else(|| Error::InvalidParameterValue {
                message: format!("\"{old_label}\" is not an existing enum label"),
            })?;
        if old_label == new_label {
            return Ok(self.clone());
        }
        if self.sort_order_of(new_label).is_some() {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::DuplicateObject,
                message: format!("enum label \"{new_label}\" already exists"),
            });
        }
        let mut updated = self.clone();
        updated.labels[pos].name = new_label.to_owned();
        Ok(updated)
    }

    /// Returns an updated [`EnumDef`] with a new canonical object key (`ALTER TYPE ... RENAME TO`).
    pub fn renamed(&self, new_name: String) -> Result<Self> {
        if new_name.trim().is_empty() {
            return Err(Error::InvalidSchema {
                kind: crate::SchemaErrorKind::InvalidDefinition,
                message: "enum type name must not be empty".to_owned(),
            });
        }
        let mut updated = self.clone();
        updated.name = new_name;
        Ok(updated)
    }
}
