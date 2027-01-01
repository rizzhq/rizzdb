//! Binary codec for catalog WAL v15 comments and `SET DEFAULT` gating (`docs/internals/mvcc-and-transactions.md`).

use rizzdb_core::{
    ColumnId, CommentTarget, EnumTypeId, ForeignKeyAction, IndexId, SchemaChange, TableDef, TableId,
};

use super::error::CodecError;
use super::primitives::{Reader, Writer};
use super::{CATALOG_KIND_VERSION_15, DecodeResult};
use crate::record::CatalogChange;

/// Whether `change` requires [`CATALOG_KIND_VERSION_15`] (either `SetComment` or any FK action
/// using `ForeignKeyAction::SetDefault`).
pub(super) fn catalog_change_has_v15(change: &CatalogChange) -> bool {
    change.ops().iter().any(|op| match op {
        CatalogChange::SetComment { .. } => true,
        CatalogChange::CreateTable(def) => table_has_set_default(def),
        CatalogChange::CreateTableWithIndexes { table, .. } => table_has_set_default(table),
        CatalogChange::AlterTable {
            change: SchemaChange::AddForeignKey { fk },
            ..
        } => {
            matches!(fk.on_delete, ForeignKeyAction::SetDefault)
                || matches!(fk.on_update, ForeignKeyAction::SetDefault)
        }
        _ => false,
    })
}

fn table_has_set_default(def: &TableDef) -> bool {
    def.constraints.foreign_keys.iter().any(|fk| {
        matches!(fk.on_delete, ForeignKeyAction::SetDefault)
            || matches!(fk.on_update, ForeignKeyAction::SetDefault)
    })
}

/// Rejects `ForeignKeyAction::SetDefault` when decoded inside a `< v15` catalog record.
pub(super) fn check_fk_action_version(
    action: ForeignKeyAction,
    kind_version: u8,
) -> DecodeResult<()> {
    if matches!(action, ForeignKeyAction::SetDefault) {
        super::records::require_cat_ver(
            "ForeignKeyAction::SetDefault",
            CATALOG_KIND_VERSION_15,
            kind_version,
        )?;
    }
    Ok(())
}

/// Encodes `CatalogChange::SetComment` payload (after change tag `36`).
pub(super) fn put_set_comment(w: &mut Writer, target: &CommentTarget, comment: Option<&str>) {
    put_comment_target(w, target);
    match comment {
        None => w.u8(0),
        Some(text) => {
            w.u8(1);
            w.str(text);
        }
    }
}

/// Decodes `CatalogChange::SetComment` payload (after change tag `36`).
pub(super) fn get_set_comment(r: &mut Reader<'_>) -> DecodeResult<CatalogChange> {
    let target = get_comment_target(r)?;
    let comment = match r.u8()? {
        0 => None,
        1 => Some(r.str()?),
        tag => {
            return Err(CodecError::InvalidTag {
                what: "comment option tag",
                tag,
            });
        }
    };
    Ok(CatalogChange::SetComment { target, comment })
}

fn put_comment_target(w: &mut Writer, target: &CommentTarget) {
    match target {
        CommentTarget::Table(id) => {
            w.u8(0);
            w.u32(id.get());
        }
        CommentTarget::Column { table, column } => {
            w.u8(1);
            w.u32(table.get());
            w.u16(column.get());
        }
        CommentTarget::Index(id) => {
            w.u8(2);
            w.u32(id.get());
        }
        CommentTarget::View(name) => {
            w.u8(3);
            super::primitives::put_object_name(w, name);
        }
        CommentTarget::ViewColumn { view, column } => {
            w.u8(4);
            super::primitives::put_object_name(w, view);
            w.str(column);
        }
        CommentTarget::Schema(name) => {
            w.u8(5);
            w.str(name);
        }
        CommentTarget::Enum(id) => {
            w.u8(6);
            w.u32(id.get());
        }
        CommentTarget::Constraint { table, name } => {
            w.u8(7);
            w.u32(table.get());
            w.str(name);
        }
    }
}

fn get_comment_target(r: &mut Reader<'_>) -> DecodeResult<CommentTarget> {
    match r.u8()? {
        0 => Ok(CommentTarget::Table(TableId::new(r.u32()?))),
        1 => Ok(CommentTarget::Column {
            table: TableId::new(r.u32()?),
            column: ColumnId::new(r.u16()?),
        }),
        2 => Ok(CommentTarget::Index(IndexId::new(r.u32()?))),
        3 => Ok(CommentTarget::View(super::primitives::get_object_name(r)?)),
        4 => Ok(CommentTarget::ViewColumn {
            view: super::primitives::get_object_name(r)?,
            column: r.str()?,
        }),
        5 => Ok(CommentTarget::Schema(r.str()?)),
        6 => Ok(CommentTarget::Enum(
            EnumTypeId::try_new(r.u32()?)
                .ok_or(CodecError::Corrupt("enum type id out of range"))?,
        )),
        7 => Ok(CommentTarget::Constraint {
            table: TableId::new(r.u32()?),
            name: r.str()?,
        }),
        tag => Err(CodecError::InvalidTag {
            what: "comment target tag",
            tag,
        }),
    }
}
