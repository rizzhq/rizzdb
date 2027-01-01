//! Persisted catalog object comment targets and bounds (`docs/internals/mvcc-and-transactions.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::ids::{ColumnId, EnumTypeId, IndexId, TableId};
use crate::schema::ObjectName;

/// Maximum byte length of a single persisted object comment (`docs/internals/mvcc-and-transactions.md`).
pub const MAX_COMMENT_BYTES: usize = 64 * 1024;

/// Maximum byte length of a name component inside [`CommentTarget`].
const MAX_TARGET_NAME_BYTES: usize = 1024;

/// Stable identity of a catalog object that may carry a `COMMENT ON` description (`docs/internals/mvcc-and-transactions.md`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CommentTarget {
    /// Table comment (`COMMENT ON TABLE`).
    Table(TableId),
    /// Table column comment (`COMMENT ON COLUMN table.col`).
    Column {
        /// Owning table ID.
        table: TableId,
        /// Owning column ID.
        column: ColumnId,
    },
    /// Secondary index comment (`COMMENT ON INDEX`).
    Index(IndexId),
    /// View comment (`COMMENT ON VIEW`), keyed by canonical [`ObjectName`].
    View(ObjectName),
    /// View column comment (`COMMENT ON COLUMN view.col`).
    ViewColumn {
        /// Canonical view [`ObjectName`].
        view: ObjectName,
        /// Exact view column name.
        column: String,
    },
    /// Schema comment (`COMMENT ON SCHEMA`), keyed by exact schema name.
    Schema(String),
    /// User-defined enum type comment (`COMMENT ON TYPE`).
    Enum(EnumTypeId),
    /// Table constraint comment (`COMMENT ON CONSTRAINT name ON table`), keyed by exact canonical
    /// constraint name.
    Constraint {
        /// Owning table ID.
        table: TableId,
        /// Exact canonical constraint name.
        name: String,
    },
}

impl CommentTarget {
    /// Validates that name components are non-empty and bounded.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Table(_) | Self::Column { .. } | Self::Index(_) | Self::Enum(_) => Ok(()),
            Self::View(name) => {
                check_name(&name.schema)?;
                check_name(&name.name)
            }
            Self::Schema(name) | Self::Constraint { name, .. } => check_name(name),
            Self::ViewColumn { view, column } => {
                check_name(&view.schema)?;
                check_name(&view.name)?;
                check_name(column)
            }
        }
    }

    /// Remaps any staged [`TableId`] or [`IndexId`] inside `self` to its dense committed ID.
    pub fn remap_staged_ids(&mut self, base_table_count: u32, base_index_count: u32) -> Option<()> {
        match self {
            Self::Table(t) | Self::Column { table: t, .. } | Self::Constraint { table: t, .. } => {
                *t = t.remap_staged(base_table_count)?;
            }
            Self::Index(i) => {
                *i = i.remap_staged(base_index_count)?;
            }
            Self::View(_) | Self::ViewColumn { .. } | Self::Schema(_) | Self::Enum(_) => {}
        }
        Some(())
    }
}

/// Validates an optional comment text payload (empty strings must be normalized to `None`).
pub fn validate_comment_text(comment: Option<&str>) -> Result<()> {
    let Some(text) = comment else {
        return Ok(());
    };
    if text.is_empty() {
        return Err(Error::invalid_schema(
            "empty comment must be stored as NULL",
        ));
    }
    if text.len() > MAX_COMMENT_BYTES {
        return Err(Error::invalid_schema(format!(
            "comment length {} exceeds maximum {MAX_COMMENT_BYTES} bytes",
            text.len()
        )));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_TARGET_NAME_BYTES {
        return Err(Error::invalid_schema("invalid comment target name"));
    }
    Ok(())
}
