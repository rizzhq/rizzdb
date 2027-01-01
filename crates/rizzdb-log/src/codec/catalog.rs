//! WAL catalog-change, constraint, and sequence codecs (`ADR-0002`, `docs/internals/mvcc-and-transactions.md`).

use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnId, ColumnTypeBound, IndexId, SchemaChange, SequenceId,
    TableConstraints, TableId, TableStorage,
};

use crate::record::CatalogChange;

use super::comment::{check_fk_action_version, get_set_comment, put_set_comment};
use super::index_expr::{get_catalog_expr, put_catalog_expr};
use super::primitives::{Reader, Writer, get_object_name, get_value, put_object_name, put_value};
use super::records::{
    get_data_type, get_index_def_versioned, get_table_def, put_data_type, put_index_def,
    put_table_def, require_cat_ver, storage_tag,
};
use super::{
    CATALOG_KIND_VERSION_2, CATALOG_KIND_VERSION_3, CATALOG_KIND_VERSION_4, CATALOG_KIND_VERSION_5,
    CATALOG_KIND_VERSION_6, CATALOG_KIND_VERSION_7, CATALOG_KIND_VERSION_8, CATALOG_KIND_VERSION_9,
    CATALOG_KIND_VERSION_10, CATALOG_KIND_VERSION_11, CATALOG_KIND_VERSION_12,
    CATALOG_KIND_VERSION_13, CATALOG_KIND_VERSION_14, CATALOG_KIND_VERSION_15, CodecError,
    DecodeResult,
};

fn index_has_expr_or_pred(def: &rizzdb_core::IndexDef) -> bool {
    def.is_partial() || def.has_expressions()
}

pub(super) fn catalog_change_has_expr_or_partial_index(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateIndex(def) => index_has_expr_or_pred(def),
        CatalogChange::CreateTableWithIndexes { indexes, .. } => {
            indexes.iter().any(index_has_expr_or_pred)
        }
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_expr_or_partial_index),
        _ => false,
    }
}

fn has_enum_type(dt: rizzdb_core::DataType) -> bool {
    dt.enum_type_id().is_some()
}

pub(super) fn catalog_change_has_enums(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateEnum(_)
        | CatalogChange::AlterEnum(_)
        | CatalogChange::DropEnum { .. } => true,
        CatalogChange::CreateTable(def) => def.columns.iter().any(|c| has_enum_type(c.data_type)),
        CatalogChange::CreateTableWithIndexes { table, .. } => {
            table.columns.iter().any(|c| has_enum_type(c.data_type))
        }
        CatalogChange::AlterTable {
            change:
                SchemaChange::AddColumn { column, .. } | SchemaChange::AddColumnBounded { column, .. },
            ..
        } => has_enum_type(column.data_type),
        CatalogChange::CreateView(def) => {
            def.deps
                .iter()
                .any(|d| matches!(d, rizzdb_core::ViewDep::Enum { .. }))
                || def.columns.iter().any(|(_, dt)| has_enum_type(*dt))
        }
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_enums),
        _ => false,
    }
}

pub(super) fn catalog_change_has_v12_alter(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateTable(def) => def.constraints.has_unvalidated(),
        CatalogChange::CreateTableWithIndexes { table, .. } => table.constraints.has_unvalidated(),
        CatalogChange::RenameIndex { .. } => true,
        CatalogChange::AlterTable {
            change:
                SchemaChange::RenameTable { .. }
                | SchemaChange::SetColumnDefault { .. }
                | SchemaChange::AddCheck { .. }
                | SchemaChange::AddForeignKey { .. }
                | SchemaChange::DropCheck { .. }
                | SchemaChange::DropForeignKey { .. }
                | SchemaChange::RenameConstraint { .. }
                | SchemaChange::ValidateConstraint { .. },
            ..
        } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_v12_alter),
        _ => false,
    }
}

pub(super) fn catalog_change_has_v11_deps(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateView(def) => !def.deps.is_empty(),
        CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
            def.owned_by_id.is_some()
        }
        CatalogChange::AlterTable {
            change:
                SchemaChange::DropForeignKeysReferencing { .. } | SchemaChange::DropColumnDefault { .. },
            ..
        } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_v11_deps),
        _ => false,
    }
}

pub(super) fn catalog_change_has_schemas_or_sequences(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateSchema { .. }
        | CatalogChange::DropSchema { .. }
        | CatalogChange::CreateSequence(_)
        | CatalogChange::AlterSequence(_)
        | CatalogChange::DropSequence { .. } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_schemas_or_sequences),
        _ => false,
    }
}

pub(super) fn catalog_change_has_views(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateView(_) | CatalogChange::DropView { .. } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_views),
        _ => false,
    }
}

pub(super) fn catalog_change_has_type_bounds(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateTable(d) => !d.constraints.type_bounds.is_empty(),
        CatalogChange::CreateTableWithIndexes { table, .. } => {
            !table.constraints.type_bounds.is_empty()
        }
        CatalogChange::AlterTable {
            change: SchemaChange::AddColumnBounded { .. },
            ..
        } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_type_bounds),
        _ => false,
    }
}

fn put_column_type_bound(w: &mut Writer, bound: ColumnTypeBound) {
    w.u8(bound.tag());
    match bound {
        ColumnTypeBound::Varchar(n) | ColumnTypeBound::Char(n) => w.u32(n),
    }
}

fn get_column_type_bound(r: &mut Reader<'_>) -> DecodeResult<ColumnTypeBound> {
    match r.u8()? {
        3 => {
            let n = r.u32()?;
            if n == 0 {
                return Err(CodecError::Corrupt(
                    "varchar type bound length must be >= 1",
                ));
            }
            Ok(ColumnTypeBound::Varchar(n))
        }
        4 => {
            let n = r.u32()?;
            if n == 0 {
                return Err(CodecError::Corrupt("char type bound length must be >= 1"));
            }
            Ok(ColumnTypeBound::Char(n))
        }
        t => Err(CodecError::InvalidTag {
            what: "column type bound tag",
            tag: t,
        }),
    }
}

pub(super) fn put_single_catalog_change(w: &mut Writer, change: &CatalogChange, kind_version: u8) {
    match change {
        CatalogChange::CreateTable(def) => {
            w.u8(0);
            put_table_def(w, def);
            if kind_version >= CATALOG_KIND_VERSION_12 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, true, true);
            } else if kind_version >= CATALOG_KIND_VERSION_8 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, true, false);
            } else if kind_version >= CATALOG_KIND_VERSION_4 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, false, false);
            } else if kind_version >= CATALOG_KIND_VERSION_3 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, false, false, false);
            } else if kind_version >= CATALOG_KIND_VERSION_2 {
                w.u8(storage_tag(def.storage));
            }
        }
        CatalogChange::CreateTableWithIndexes { table, indexes } => {
            w.u8(11);
            put_table_def(w, table);
            w.u8(storage_tag(table.storage));
            put_table_constraints(
                w,
                &table.constraints,
                true,
                kind_version >= CATALOG_KIND_VERSION_8,
                kind_version >= CATALOG_KIND_VERSION_12,
            );
            w.len(indexes.len());
            for idx in indexes {
                put_index_def(w, idx);
            }
        }
        CatalogChange::CreateIndex(def) => {
            w.u8(2);
            put_index_def(w, def);
        }
        CatalogChange::AlterTable { table, change } => match change {
            SchemaChange::AddColumn { column, default } => {
                w.u8(3);
                w.u32(table.get());
                w.str(&column.name);
                put_data_type(w, column.data_type);
                w.u8(u8::from(column.nullable));
                put_value(w, default);
            }
            SchemaChange::AddColumnBounded {
                column,
                default,
                type_bound,
            } => {
                w.u8(13);
                w.u32(table.get());
                w.str(&column.name);
                put_data_type(w, column.data_type);
                w.u8(u8::from(column.nullable));
                put_value(w, default);
                put_column_type_bound(w, *type_bound);
            }
            SchemaChange::RenameColumn { column, name } => {
                w.u8(4);
                w.u32(table.get());
                w.u16(column.get());
                w.str(name);
            }
            SchemaChange::DropColumn { column } => {
                w.u8(5);
                w.u32(table.get());
                w.u16(column.get());
            }
            SchemaChange::DropForeignKeysReferencing { parent_table } => {
                w.u8(22);
                w.u32(table.get());
                w.u32(parent_table.get());
            }
            SchemaChange::DropColumnDefault { column } => {
                w.u8(23);
                w.u32(table.get());
                w.u16(column.get());
            }
            SchemaChange::RenameTable { name } => {
                w.u8(24);
                w.u32(table.get());
                w.str(name);
            }
            SchemaChange::SetColumnDefault { column, expr } => {
                w.u8(25);
                w.u32(table.get());
                w.u16(column.get());
                put_catalog_expr(w, expr);
            }
            SchemaChange::AddCheck { check } => {
                w.u8(26);
                w.u32(table.get());
                match &check.name {
                    None => w.u8(0),
                    Some(name) => {
                        w.u8(1);
                        w.str(name);
                    }
                }
                put_catalog_expr(w, &check.expr);
                w.u8(u8::from(check.validated));
            }
            SchemaChange::AddForeignKey { fk } => {
                w.u8(27);
                w.u32(table.get());
                match &fk.name {
                    None => w.u8(0),
                    Some(name) => {
                        w.u8(1);
                        w.str(name);
                    }
                }
                w.u32(fk.parent_table.get());
                w.u8(fk.on_delete.to_u8());
                w.u8(fk.on_update.to_u8());
                w.len(fk.columns.len());
                for &col in &fk.columns {
                    w.u16(col.get());
                }
                w.len(fk.parent_columns.len());
                for &pcol in &fk.parent_columns {
                    w.u16(pcol.get());
                }
                w.u8(u8::from(fk.validated));
            }
            SchemaChange::DropCheck { name } => {
                w.u8(28);
                w.u32(table.get());
                w.str(name);
            }
            SchemaChange::DropForeignKey { name } => {
                w.u8(29);
                w.u32(table.get());
                w.str(name);
            }
            SchemaChange::RenameConstraint { old_name, new_name } => {
                w.u8(30);
                w.u32(table.get());
                w.str(old_name);
                w.str(new_name);
            }
            SchemaChange::ValidateConstraint { name } => {
                w.u8(31);
                w.u32(table.get());
                w.str(name);
            }
        },
        CatalogChange::DropIndex { index } => {
            w.u8(6);
            w.u32(index.get());
        }
        CatalogChange::IndexReady { index } => {
            w.u8(8);
            w.u32(index.get());
        }
        CatalogChange::DropTable { table } => {
            w.u8(9);
            w.u32(table.get());
        }
        CatalogChange::IndexFailed { index, reason } => {
            w.u8(10);
            w.u32(index.get());
            w.str(reason);
        }
        CatalogChange::CreateView(def) => {
            w.u8(14);
            put_object_name(w, &def.name);
            w.str(&def.sql);
            w.len(def.columns.len());
            for (col_name, dt) in &def.columns {
                w.str(col_name);
                put_data_type(w, *dt);
            }
            if kind_version >= CATALOG_KIND_VERSION_11 {
                w.len(def.deps.len());
                for dep in &def.deps {
                    match dep {
                        rizzdb_core::ViewDep::Table {
                            table_id,
                            column_id,
                        } => {
                            w.u8(0);
                            w.u32(table_id.get());
                            match column_id {
                                Some(cid) => {
                                    w.u8(1);
                                    w.u16(cid.get());
                                }
                                None => w.u8(0),
                            }
                        }
                        rizzdb_core::ViewDep::View { name } => {
                            w.u8(1);
                            put_object_name(w, name);
                        }
                        rizzdb_core::ViewDep::Sequence { id } => {
                            w.u8(2);
                            w.u32(id.get());
                        }
                        rizzdb_core::ViewDep::Enum { id } => {
                            w.u8(3);
                            w.u32(id.get());
                        }
                    }
                }
            }
        }
        CatalogChange::DropView { name } => {
            w.u8(15);
            put_object_name(w, name);
        }
        CatalogChange::CreateSchema { name } => {
            w.u8(16);
            w.str(name);
        }
        CatalogChange::DropSchema { name } => {
            w.u8(17);
            w.str(name);
        }
        CatalogChange::CreateSequence(def) => {
            w.u8(18);
            put_sequence_def(w, def, kind_version >= CATALOG_KIND_VERSION_11);
        }
        CatalogChange::AlterSequence(def) => {
            w.u8(19);
            put_sequence_def(w, def, kind_version >= CATALOG_KIND_VERSION_11);
        }
        CatalogChange::DropSequence { id, name } => {
            w.u8(20);
            w.u32(id.get());
            put_object_name(w, name);
        }
        CatalogChange::RenameIndex { index, name } => {
            w.u8(32);
            w.u32(index.get());
            w.str(name);
        }
        CatalogChange::CreateEnum(def) => {
            w.u8(33);
            put_enum_def(w, def);
        }
        CatalogChange::AlterEnum(def) => {
            w.u8(34);
            put_enum_def(w, def);
        }
        CatalogChange::DropEnum { id, name } => {
            w.u8(35);
            w.u32(id.get());
            put_object_name(w, name);
        }
        CatalogChange::SetComment { target, comment } => {
            w.u8(36);
            put_set_comment(w, target, comment.as_deref());
        }
        CatalogChange::Batch(_) => {
            unreachable!("nested CatalogChange::Batch is not encodable")
        }
    }
}

fn put_enum_def(w: &mut Writer, def: &rizzdb_core::EnumDef) {
    w.u32(def.id.get());
    put_object_name(w, &def.name);
    w.len(def.labels.len());
    for lbl in &def.labels {
        w.str(&lbl.name);
        w.i64(lbl.sort_order);
    }
}

fn get_enum_def(r: &mut Reader<'_>) -> DecodeResult<rizzdb_core::EnumDef> {
    let id = rizzdb_core::EnumTypeId::try_new(r.u32()?)
        .ok_or(CodecError::Corrupt("enum type id out of range"))?;
    let name = get_object_name(r)?;
    let n_labels = r.count(12)?;
    let mut labels = Vec::with_capacity(n_labels);
    for _ in 0..n_labels {
        let lbl_name = r.str()?;
        let sort_order = r.i64()?;
        labels.push(rizzdb_core::EnumLabel {
            name: lbl_name,
            sort_order,
        });
    }
    let def = rizzdb_core::EnumDef { id, name, labels };
    def.validate()
        .map_err(|_| CodecError::Corrupt("invalid EnumDef in catalog record"))?;
    Ok(def)
}

fn put_sequence_def(w: &mut Writer, def: &rizzdb_core::SequenceDef, include_owned_by_id: bool) {
    w.u32(def.id.get());
    put_object_name(w, &def.name);
    put_data_type(w, def.data_type);
    w.i64(def.increment);
    w.i64(def.min_value);
    w.i64(def.max_value);
    w.i64(def.start_value);
    w.i64(def.cache);
    w.u8(u8::from(def.cycle));
    w.i64(def.last_value);
    w.u8(u8::from(def.is_called));
    match &def.owned_by {
        Some((tbl, col)) => {
            w.u8(1);
            put_object_name(w, tbl);
            w.str(col);
        }
        None => w.u8(0),
    }
    w.u8(def.identity.map_or(0, rizzdb_core::IdentityKind::to_u8));
    if include_owned_by_id {
        match def.owned_by_id {
            Some((tid, cid)) => {
                w.u8(1);
                w.u32(tid.get());
                w.u16(cid.get());
            }
            None => w.u8(0),
        }
    }
}

fn get_sequence_def(
    r: &mut Reader<'_>,
    include_owned_by_id: bool,
) -> DecodeResult<rizzdb_core::SequenceDef> {
    let id = SequenceId::new(r.u32()?);
    let name = get_object_name(r)?;
    let data_type = get_data_type(r)?;
    let increment = r.i64()?;
    let min_value = r.i64()?;
    let max_value = r.i64()?;
    let start_value = r.i64()?;
    let cache = r.i64()?;
    let cycle = match r.u8()? {
        0 => false,
        1 => true,
        other => {
            return Err(CodecError::InvalidTag {
                what: "sequence cycle flag",
                tag: other,
            });
        }
    };
    let last_value = r.i64()?;
    let is_called = match r.u8()? {
        0 => false,
        1 => true,
        other => {
            return Err(CodecError::InvalidTag {
                what: "sequence is_called flag",
                tag: other,
            });
        }
    };
    let owned_by = match r.u8()? {
        0 => None,
        1 => Some((get_object_name(r)?, r.str()?)),
        other => {
            return Err(CodecError::InvalidTag {
                what: "sequence owned_by flag",
                tag: other,
            });
        }
    };
    let identity = match r.u8()? {
        0 => None,
        tag => Some(
            rizzdb_core::IdentityKind::from_u8(tag).ok_or(CodecError::InvalidTag {
                what: "sequence identity tag",
                tag,
            })?,
        ),
    };
    let owned_by_id = if include_owned_by_id {
        match r.u8()? {
            0 => None,
            1 => {
                let tid = TableId::new(r.u32()?);
                let cid = ColumnId::new(r.u16()?);
                Some((tid, cid))
            }
            other => {
                return Err(CodecError::InvalidTag {
                    what: "sequence owned_by_id flag",
                    tag: other,
                });
            }
        }
    } else {
        None
    };
    Ok(rizzdb_core::SequenceDef {
        id,
        name,
        data_type,
        increment,
        min_value,
        max_value,
        start_value,
        cache,
        cycle,
        last_value,
        is_called,
        owned_by,
        owned_by_id,
        identity,
    })
}

pub(super) fn get_single_catalog_change(
    r: &mut Reader<'_>,
    kind_version: u8,
    allow_batch: bool,
) -> DecodeResult<CatalogChange> {
    match r.u8()? {
        0 => {
            let mut def = get_table_def(r)?;
            if def.primary_key.is_empty() {
                require_cat_ver(
                    "primary key of 0 columns",
                    CATALOG_KIND_VERSION_5,
                    kind_version,
                )?;
            }
            if kind_version >= CATALOG_KIND_VERSION_2 {
                def.storage = match r.u8()? {
                    1 => TableStorage::Reference,
                    2 => TableStorage::Lsm,
                    3 => TableStorage::Column,
                    t => {
                        return Err(CodecError::InvalidTag {
                            what: "storage kind",
                            tag: t,
                        });
                    }
                };
            }
            if kind_version >= CATALOG_KIND_VERSION_3 {
                def.constraints = get_table_constraints(
                    r,
                    kind_version >= CATALOG_KIND_VERSION_4,
                    kind_version >= CATALOG_KIND_VERSION_8,
                    kind_version >= CATALOG_KIND_VERSION_12,
                    kind_version,
                )?;
            }
            Ok(CatalogChange::CreateTable(def))
        }
        2 => Ok(CatalogChange::CreateIndex(get_index_def_versioned(
            r,
            kind_version >= CATALOG_KIND_VERSION_14,
        )?)),
        // ALTER TABLE (structure only; `validate_meta` checks the change).
        3 => {
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            let data_type = get_data_type(r)?;
            let nullable = r.bool()?;
            let default = get_value(r)?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::AddColumn {
                    column: ColumnDef {
                        name,
                        data_type,
                        nullable,
                    },
                    default,
                },
            })
        }
        4 => Ok(CatalogChange::AlterTable {
            table: TableId::new(r.u32()?),
            change: SchemaChange::RenameColumn {
                column: ColumnId::new(r.u16()?),
                name: r.str()?,
            },
        }),
        5 => Ok(CatalogChange::AlterTable {
            table: TableId::new(r.u32()?),
            change: SchemaChange::DropColumn {
                column: ColumnId::new(r.u16()?),
            },
        }),
        // Drops, readiness, and permanent build failure (docs/internals/indexes-and-segments.md; structure only;
        // `validate_meta` checks them).
        6 => Ok(CatalogChange::DropIndex {
            index: IndexId::new(r.u32()?),
        }),
        8 => Ok(CatalogChange::IndexReady {
            index: IndexId::new(r.u32()?),
        }),
        9 => Ok(CatalogChange::DropTable {
            table: TableId::new(r.u32()?),
        }),
        10 => Ok(CatalogChange::IndexFailed {
            index: IndexId::new(r.u32()?),
            reason: r.str()?,
        }),
        11 => {
            require_cat_ver(
                "CreateTableWithIndexes",
                CATALOG_KIND_VERSION_6,
                kind_version,
            )?;
            let mut table = get_table_def(r)?;
            table.storage = match r.u8()? {
                1 => TableStorage::Reference,
                2 => TableStorage::Lsm,
                3 => TableStorage::Column,
                t => {
                    return Err(CodecError::InvalidTag {
                        what: "storage kind",
                        tag: t,
                    });
                }
            };
            table.constraints = get_table_constraints(
                r,
                true,
                kind_version >= CATALOG_KIND_VERSION_8,
                kind_version >= CATALOG_KIND_VERSION_12,
                kind_version,
            )?;
            let n_idx = r.count(12)?;
            if n_idx == 0 {
                return Err(CodecError::Corrupt(
                    "CreateTableWithIndexes must include at least one index",
                ));
            }
            let mut indexes = Vec::with_capacity(n_idx);
            for _ in 0..n_idx {
                indexes.push(get_index_def_versioned(
                    r,
                    kind_version >= CATALOG_KIND_VERSION_14,
                )?);
            }
            Ok(CatalogChange::CreateTableWithIndexes { table, indexes })
        }
        12 => {
            if !allow_batch {
                return Err(CodecError::Corrupt(
                    "nested CatalogChange::Batch is not allowed",
                ));
            }
            require_cat_ver("CatalogChange::Batch", CATALOG_KIND_VERSION_7, kind_version)?;
            // Smallest valid sub-op (`DropIndex`/`DropTable`/`IndexReady`) is 5 bytes.
            let n_ops = r.count(5)?;
            if n_ops == 0 {
                return Err(CodecError::Corrupt(
                    "CatalogChange::Batch must include at least one op",
                ));
            }
            let mut ops = Vec::with_capacity(n_ops);
            for _ in 0..n_ops {
                ops.push(get_single_catalog_change(r, kind_version, false)?);
            }
            Ok(CatalogChange::Batch(ops))
        }
        13 => {
            require_cat_ver("AddColumnBounded", CATALOG_KIND_VERSION_8, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            let data_type = get_data_type(r)?;
            let nullable = r.bool()?;
            let default = get_value(r)?;
            let type_bound = get_column_type_bound(r)?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::AddColumnBounded {
                    column: ColumnDef {
                        name,
                        data_type,
                        nullable,
                    },
                    default,
                    type_bound,
                },
            })
        }
        14 => {
            require_cat_ver("CreateView", CATALOG_KIND_VERSION_9, kind_version)?;
            let name = get_object_name(r)?;
            let sql = r.str()?;
            let n_cols = r.count(5)?;
            let mut columns = Vec::with_capacity(n_cols);
            for _ in 0..n_cols {
                let col_name = r.str()?;
                let dt = get_data_type(r)?;
                columns.push((col_name, dt));
            }
            let deps = if kind_version >= CATALOG_KIND_VERSION_11 {
                let n_deps = r.count(5)?;
                let mut deps = Vec::with_capacity(n_deps);
                for _ in 0..n_deps {
                    match r.u8()? {
                        0 => {
                            let table_id = TableId::new(r.u32()?);
                            let column_id = match r.u8()? {
                                0 => None,
                                1 => Some(ColumnId::new(r.u16()?)),
                                other => {
                                    return Err(CodecError::InvalidTag {
                                        what: "view dep column_id flag",
                                        tag: other,
                                    });
                                }
                            };
                            deps.push(rizzdb_core::ViewDep::Table {
                                table_id,
                                column_id,
                            });
                        }
                        1 => deps.push(rizzdb_core::ViewDep::View {
                            name: get_object_name(r)?,
                        }),
                        2 => deps.push(rizzdb_core::ViewDep::Sequence {
                            id: SequenceId::new(r.u32()?),
                        }),
                        3 => {
                            require_cat_ver(
                                "ViewDep::Enum",
                                CATALOG_KIND_VERSION_13,
                                kind_version,
                            )?;
                            deps.push(rizzdb_core::ViewDep::Enum {
                                id: rizzdb_core::EnumTypeId::try_new(r.u32()?)
                                    .ok_or(CodecError::Corrupt("enum type id out of range"))?,
                            });
                        }
                        other => {
                            return Err(CodecError::InvalidTag {
                                what: "view dep tag",
                                tag: other,
                            });
                        }
                    }
                }
                deps
            } else {
                Vec::new()
            };
            Ok(CatalogChange::CreateView(rizzdb_core::ViewDef {
                name,
                sql,
                columns,
                deps,
            }))
        }
        15 => {
            require_cat_ver("DropView", CATALOG_KIND_VERSION_9, kind_version)?;
            let name = get_object_name(r)?;
            Ok(CatalogChange::DropView { name })
        }
        16 => {
            require_cat_ver("CreateSchema", CATALOG_KIND_VERSION_10, kind_version)?;
            let name = r.str()?;
            Ok(CatalogChange::CreateSchema { name })
        }
        17 => {
            require_cat_ver("DropSchema", CATALOG_KIND_VERSION_10, kind_version)?;
            let name = r.str()?;
            Ok(CatalogChange::DropSchema { name })
        }
        18 => {
            require_cat_ver("CreateSequence", CATALOG_KIND_VERSION_10, kind_version)?;
            Ok(CatalogChange::CreateSequence(get_sequence_def(
                r,
                kind_version >= CATALOG_KIND_VERSION_11,
            )?))
        }
        19 => {
            require_cat_ver("AlterSequence", CATALOG_KIND_VERSION_10, kind_version)?;
            Ok(CatalogChange::AlterSequence(get_sequence_def(
                r,
                kind_version >= CATALOG_KIND_VERSION_11,
            )?))
        }
        20 => {
            require_cat_ver("DropSequence", CATALOG_KIND_VERSION_10, kind_version)?;
            let id = SequenceId::new(r.u32()?);
            let name = get_object_name(r)?;
            Ok(CatalogChange::DropSequence { id, name })
        }
        22 => {
            require_cat_ver(
                "DropForeignKeysReferencing",
                CATALOG_KIND_VERSION_11,
                kind_version,
            )?;
            let table = TableId::new(r.u32()?);
            let parent_table = TableId::new(r.u32()?);
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::DropForeignKeysReferencing { parent_table },
            })
        }
        23 => {
            require_cat_ver("DropColumnDefault", CATALOG_KIND_VERSION_11, kind_version)?;
            let table = TableId::new(r.u32()?);
            let column = ColumnId::new(r.u16()?);
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::DropColumnDefault { column },
            })
        }
        24 => {
            require_cat_ver("RenameTable", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::RenameTable { name },
            })
        }
        25 => {
            require_cat_ver("SetColumnDefault", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let column = ColumnId::new(r.u16()?);
            let expr = get_catalog_expr(r)?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::SetColumnDefault { column, expr },
            })
        }
        26 => {
            require_cat_ver("AddCheck", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = match r.u8()? {
                0 => None,
                1 => Some(r.str()?),
                t => {
                    return Err(CodecError::InvalidTag {
                        what: "check constraint name tag",
                        tag: t,
                    });
                }
            };
            let expr = get_catalog_expr(r)?;
            let validated = r.bool()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::AddCheck {
                    check: CheckConstraint {
                        name,
                        expr,
                        validated,
                    },
                },
            })
        }
        27 => {
            require_cat_ver("AddForeignKey", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = match r.u8()? {
                0 => None,
                1 => Some(r.str()?),
                t => {
                    return Err(CodecError::InvalidTag {
                        what: "foreign key name tag",
                        tag: t,
                    });
                }
            };
            let parent_table = TableId::new(r.u32()?);
            let on_delete_tag = r.u8()?;
            let on_delete = rizzdb_core::ForeignKeyAction::from_u8(on_delete_tag).ok_or(
                CodecError::InvalidTag {
                    what: "foreign key on_delete tag",
                    tag: on_delete_tag,
                },
            )?;
            check_fk_action_version(on_delete, kind_version)?;
            let on_update_tag = r.u8()?;
            let on_update = rizzdb_core::ForeignKeyAction::from_u8(on_update_tag).ok_or(
                CodecError::InvalidTag {
                    what: "foreign key on_update tag",
                    tag: on_update_tag,
                },
            )?;
            check_fk_action_version(on_update, kind_version)?;
            let n_cols = r.count(2)?;
            let mut columns = Vec::with_capacity(n_cols);
            for _ in 0..n_cols {
                columns.push(ColumnId::new(r.u16()?));
            }
            let n_pcols = r.count(2)?;
            let mut parent_columns = Vec::with_capacity(n_pcols);
            for _ in 0..n_pcols {
                parent_columns.push(ColumnId::new(r.u16()?));
            }
            let validated = r.bool()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::AddForeignKey {
                    fk: rizzdb_core::ForeignKeyConstraint {
                        name,
                        columns,
                        parent_table,
                        parent_columns,
                        on_delete,
                        on_update,
                        validated,
                    },
                },
            })
        }
        28 => {
            require_cat_ver("DropCheck", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::DropCheck { name },
            })
        }
        29 => {
            require_cat_ver("DropForeignKey", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::DropForeignKey { name },
            })
        }
        30 => {
            require_cat_ver("RenameConstraint", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let old_name = r.str()?;
            let new_name = r.str()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::RenameConstraint { old_name, new_name },
            })
        }
        31 => {
            require_cat_ver("ValidateConstraint", CATALOG_KIND_VERSION_12, kind_version)?;
            let table = TableId::new(r.u32()?);
            let name = r.str()?;
            Ok(CatalogChange::AlterTable {
                table,
                change: SchemaChange::ValidateConstraint { name },
            })
        }
        32 => {
            require_cat_ver("RenameIndex", CATALOG_KIND_VERSION_12, kind_version)?;
            let index = IndexId::new(r.u32()?);
            let name = r.str()?;
            Ok(CatalogChange::RenameIndex { index, name })
        }
        33 => {
            require_cat_ver("CreateEnum", CATALOG_KIND_VERSION_13, kind_version)?;
            Ok(CatalogChange::CreateEnum(get_enum_def(r)?))
        }
        34 => {
            require_cat_ver("AlterEnum", CATALOG_KIND_VERSION_13, kind_version)?;
            Ok(CatalogChange::AlterEnum(get_enum_def(r)?))
        }
        35 => {
            require_cat_ver("DropEnum", CATALOG_KIND_VERSION_13, kind_version)?;
            let id = rizzdb_core::EnumTypeId::try_new(r.u32()?)
                .ok_or(CodecError::Corrupt("enum type id out of range"))?;
            let name = get_object_name(r)?;
            Ok(CatalogChange::DropEnum { id, name })
        }
        36 => {
            require_cat_ver("SetComment", CATALOG_KIND_VERSION_15, kind_version)?;
            get_set_comment(r)
        }
        // Per ADR-0035 decision 5, a column projection's create (1) and drop (7)
        // are no longer catalog changes.
        t @ (1 | 7) => Err(CodecError::InvalidTag {
            what: "catalog change tag (removed column projection, ADR-0035)",
            tag: t,
        }),
        t => Err(CodecError::InvalidTag {
            what: "catalog change tag",
            tag: t,
        }),
    }
}

fn put_table_constraints(
    w: &mut Writer,
    c: &TableConstraints,
    include_fks: bool,
    include_type_bounds: bool,
    include_v12_validation: bool,
) {
    w.len(c.default_exprs.len());
    for (col, expr) in &c.default_exprs {
        w.u16(col.get());
        put_catalog_expr(w, expr);
    }
    w.len(c.checks.len());
    for ck in &c.checks {
        match &ck.name {
            None => w.u8(0),
            Some(name) => {
                w.u8(1);
                w.str(name);
            }
        }
        put_catalog_expr(w, &ck.expr);
    }
    if include_fks {
        w.len(c.foreign_keys.len());
        for fk in &c.foreign_keys {
            match &fk.name {
                None => w.u8(0),
                Some(name) => {
                    w.u8(1);
                    w.str(name);
                }
            }
            w.u32(fk.parent_table.get());
            w.u8(fk.on_delete.to_u8());
            w.u8(fk.on_update.to_u8());
            w.len(fk.columns.len());
            for &col in &fk.columns {
                w.u16(col.get());
            }
            w.len(fk.parent_columns.len());
            for &pcol in &fk.parent_columns {
                w.u16(pcol.get());
            }
        }
    }
    if include_type_bounds {
        w.len(c.type_bounds.len());
        for (&col, &bound) in &c.type_bounds {
            w.u16(col.get());
            put_column_type_bound(w, bound);
        }
    }
    if include_v12_validation {
        for ck in &c.checks {
            w.u8(u8::from(ck.validated));
        }
        for fk in &c.foreign_keys {
            w.u8(u8::from(fk.validated));
        }
    }
}

fn get_table_constraints(
    r: &mut Reader<'_>,
    include_fks: bool,
    include_type_bounds: bool,
    include_v12_validation: bool,
    kind_version: u8,
) -> DecodeResult<TableConstraints> {
    let n_defaults = r.count(3)?;
    let mut default_exprs = std::collections::BTreeMap::new();
    let mut prev_col: Option<ColumnId> = None;
    for _ in 0..n_defaults {
        let col = ColumnId::new(r.u16()?);
        if prev_col.is_some_and(|p| col <= p) {
            return Err(CodecError::UnsortedColumn {
                what: "default_exprs column ids",
                column: col,
            });
        }
        prev_col = Some(col);
        let expr = get_catalog_expr(r)?;
        default_exprs.insert(col, expr);
    }
    let n_checks = r.count(2)?;
    let mut checks = Vec::with_capacity(n_checks);
    for _ in 0..n_checks {
        let name = match r.u8()? {
            0 => None,
            1 => Some(r.str()?),
            t => {
                return Err(CodecError::InvalidTag {
                    what: "check constraint name tag",
                    tag: t,
                });
            }
        };
        let expr = get_catalog_expr(r)?;
        checks.push(CheckConstraint {
            name,
            expr,
            validated: true,
        });
    }
    let mut foreign_keys = Vec::new();
    if include_fks {
        let n_fks = r.count(15)?;
        foreign_keys.reserve(n_fks);
        for _ in 0..n_fks {
            let name = match r.u8()? {
                0 => None,
                1 => Some(r.str()?),
                t => {
                    return Err(CodecError::InvalidTag {
                        what: "foreign key name tag",
                        tag: t,
                    });
                }
            };
            let parent_table = TableId::new(r.u32()?);
            let on_delete_tag = r.u8()?;
            let on_delete = rizzdb_core::ForeignKeyAction::from_u8(on_delete_tag).ok_or(
                CodecError::InvalidTag {
                    what: "foreign key on_delete tag",
                    tag: on_delete_tag,
                },
            )?;
            check_fk_action_version(on_delete, kind_version)?;
            let on_update_tag = r.u8()?;
            let on_update = rizzdb_core::ForeignKeyAction::from_u8(on_update_tag).ok_or(
                CodecError::InvalidTag {
                    what: "foreign key on_update tag",
                    tag: on_update_tag,
                },
            )?;
            check_fk_action_version(on_update, kind_version)?;
            let n_cols = r.count(2)?;
            let mut columns = Vec::with_capacity(n_cols);
            for _ in 0..n_cols {
                columns.push(ColumnId::new(r.u16()?));
            }
            let n_pcols = r.count(2)?;
            let mut parent_columns = Vec::with_capacity(n_pcols);
            for _ in 0..n_pcols {
                parent_columns.push(ColumnId::new(r.u16()?));
            }
            foreign_keys.push(rizzdb_core::ForeignKeyConstraint {
                name,
                columns,
                parent_table,
                parent_columns,
                on_delete,
                on_update,
                validated: true,
            });
        }
    }
    let mut type_bounds = std::collections::BTreeMap::new();
    if include_type_bounds {
        let n_bounds = r.count(3)?;
        let mut prev_bcol: Option<ColumnId> = None;
        for _ in 0..n_bounds {
            let col = ColumnId::new(r.u16()?);
            if prev_bcol.is_some_and(|p| col <= p) {
                return Err(CodecError::UnsortedColumn {
                    what: "type_bounds column ids",
                    column: col,
                });
            }
            prev_bcol = Some(col);
            let bound = get_column_type_bound(r)?;
            type_bounds.insert(col, bound);
        }
    }
    if include_v12_validation {
        for ck in &mut checks {
            ck.validated = r.bool()?;
        }
        for fk in &mut foreign_keys {
            fk.validated = r.bool()?;
        }
    }
    Ok(TableConstraints {
        default_exprs,
        checks,
        foreign_keys,
        type_bounds,
        dropped_defaults: std::collections::BTreeSet::new(),
    })
}
