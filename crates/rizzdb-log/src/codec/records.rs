//! WAL record, catalog schema/index/constraint, and chunked-transaction frame codecs.

use rizzdb_core::{
    CatalogVersion, CheckConstraint, ColumnDef, ColumnId, ColumnTypeBound, DataType, IndexDef,
    IndexId, IndexKind, MAX_KEY_COLUMNS, RowId, SchemaChange, TableConstraints, TableDef, TableId,
    TableStorage, Timestamp, TxnId, Value,
};

use crate::record::{
    CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation, TxnAbortRecord,
    TxnChunkRecord, TxnCommitRecord,
};

use super::primitives::{Reader, Writer, get_row, get_value, put_row, put_value};
use super::{
    CATALOG_KIND_VERSION_2, CATALOG_KIND_VERSION_3, CATALOG_KIND_VERSION_4, CATALOG_KIND_VERSION_5,
    CATALOG_KIND_VERSION_6, CATALOG_KIND_VERSION_7, CATALOG_KIND_VERSION_8, CATALOG_KIND_VERSION_9,
    CATALOG_KIND_VERSION_10, CATALOG_KIND_VERSION_11, CodecError, DecodeResult, FORMAT_VERSION,
    KIND_CATALOG, KIND_CATALOG_AND_COMMIT, KIND_COMMIT, KIND_TXN_ABORT, KIND_TXN_CHUNK,
    KIND_TXN_COMMIT, KIND_VERSION, MIXED_KIND_VERSION_1, is_known_kind_version,
};

#[inline]
fn require_cat_ver(op: &'static str, min_version: u8, kind_version: u8) -> DecodeResult<()> {
    if kind_version < min_version {
        return Err(CodecError::CatalogVersionRequired { op, min_version });
    }
    Ok(())
}

#[inline]
fn check_frame_header(r: &mut Reader<'_>) -> DecodeResult<(u8, u8)> {
    let version = r.u8()?;
    if version != FORMAT_VERSION {
        return Err(CodecError::UnsupportedVersion {
            what: "format version",
            version: u32::from(version),
        });
    }
    let kind = r.u8()?;
    let kind_version = r.u8()?;
    if !is_known_kind_version(kind, kind_version) {
        return Err(CodecError::UnsupportedKindVersion { kind, kind_version });
    }
    Ok((kind, kind_version))
}

/// Encodes a row id: its sequence, 8 bytes (ADR-0025 decision 5).
pub fn put_row_id(w: &mut Writer, id: RowId) {
    w.u64(id.sequence);
}

/// Decodes a row id ([`put_row_id`]).
pub fn get_row_id(r: &mut Reader<'_>) -> DecodeResult<RowId> {
    Ok(RowId::new(r.u64()?))
}

/// The data-type tag of `Decimal`, after which [`put_data_type`] writes precision and scale.
pub const DECIMAL_TYPE_TAG: u8 = 5;

/// Encodes a data type (catalog records and persisted index files): a tag (0 `Int64`,
/// 1 `Float64`, 2 `Bool`, 3 `Text`, 4 `Json`, 5 `Decimal` followed by `precision: u8` and
/// `scale: u8`, 6 `Date`, 7 `Timestamp`, 8 `Bytes`, 9 `Int16`, 10 `Int32`, 11 `Float32`;
/// ADR-0026 decision 7).
pub fn put_data_type(w: &mut Writer, t: DataType) {
    match t {
        DataType::Int64 => w.u8(0),
        DataType::Float64 => w.u8(1),
        DataType::Bool => w.u8(2),
        DataType::Text => w.u8(3),
        DataType::Json => w.u8(4),
        DataType::Decimal { precision, scale } => {
            w.u8(DECIMAL_TYPE_TAG);
            w.u8(precision);
            w.u8(scale);
        }
        DataType::Date => w.u8(6),
        DataType::Timestamp => w.u8(7),
        DataType::Bytes => w.u8(8),
        DataType::Int16 => w.u8(9),
        DataType::Int32 => w.u8(10),
        DataType::Float32 => w.u8(11),
        DataType::Array(elem) => {
            w.u8(12);
            put_data_type(w, elem.to_data_type());
        }
        DataType::Uuid => w.u8(13),
        DataType::Timestamptz => w.u8(14),
        DataType::Interval => w.u8(15),
        DataType::Time => w.u8(16),
    }
}

/// Decodes a data type ([`put_data_type`]).
///
/// # Errors
///
/// An unknown tag, or a decimal outside `1 ≤ precision ≤ 38`, `scale ≤ precision`.
pub fn get_data_type(r: &mut Reader<'_>) -> DecodeResult<DataType> {
    Ok(match r.u8()? {
        0 => DataType::Int64,
        1 => DataType::Float64,
        2 => DataType::Bool,
        3 => DataType::Text,
        4 => DataType::Json,
        DECIMAL_TYPE_TAG => {
            let precision = r.u8()?;
            DataType::decimal(precision, r.u8()?).map_err(|_| CodecError::InvalidDecimal)?
        }
        6 => DataType::Date,
        7 => DataType::Timestamp,
        8 => DataType::Bytes,
        9 => DataType::Int16,
        10 => DataType::Int32,
        11 => DataType::Float32,
        12 => {
            let elem = get_data_type(r)?;
            DataType::array_of(elem).ok_or(CodecError::UnsupportedArrayElement(elem))?
        }
        13 => DataType::Uuid,
        14 => DataType::Timestamptz,
        15 => DataType::Interval,
        16 => DataType::Time,
        t => {
            return Err(CodecError::InvalidTag {
                what: "data type tag",
                tag: t,
            });
        }
    })
}

/// The catalog record's tag of a storage kind.
fn storage_tag(storage: TableStorage) -> u8 {
    match storage {
        TableStorage::Reference => 1,
        TableStorage::Lsm => 2,
        TableStorage::Column => 3,
    }
}

/// Decodes a patch's body (after its tag 2, ADR-0027): `base_ts: u64`, `count: u32 ≥ 1`, then
/// per slot `column: u16` and a value. Total: a zero count, a `base_ts` of 0 or not below the
/// record's `commit_ts`, and unsorted or repeated slots are decode errors.
fn get_patch(r: &mut Reader<'_>, commit_ts: Timestamp) -> DecodeResult<MutationOp> {
    let base_ts = Timestamp::new(r.u64()?);
    if base_ts == Timestamp::ZERO || base_ts >= commit_ts {
        return Err(CodecError::InvalidPatchBaseTs { base_ts, commit_ts });
    }
    let n = r.count(3)?;
    if n == 0 {
        return Err(CodecError::Corrupt("patch without slots"));
    }
    let mut slots: Vec<(ColumnId, Value)> = Vec::with_capacity(n);
    for _ in 0..n {
        let c = ColumnId::new(r.u16()?);
        if slots.last().is_some_and(|(last, _)| *last >= c) {
            return Err(CodecError::UnsortedColumn {
                what: "patch slots",
                column: c,
            });
        }
        slots.push((c, get_value(r)?));
    }
    Ok(MutationOp::Patch { base_ts, slots })
}

/// Encodes a table definition (without its storage kind, which only a version 2 catalog
/// record carries). Per ADR-0025, the primary key is `key_count: u8` (1–16), then the
/// key column ids (`u16` each).
///
/// # Panics
///
/// Panics for a key of more than 255 columns (a validated definition has at most 16).
pub fn put_table_def(w: &mut Writer, def: &TableDef) {
    w.u32(def.id.get());
    w.str(&def.name);
    w.len(def.columns.len());
    for c in &def.columns {
        w.str(&c.name);
        put_data_type(w, c.data_type);
        w.u8(u8::from(c.nullable));
    }
    w.u8(u8::try_from(def.primary_key.len()).expect("a validated key has at most 16 columns"));
    for c in &def.primary_key {
        w.u16(c.get());
    }
    match def.primary_key_index {
        None => w.u8(0),
        Some(idx) => {
            w.u8(1);
            w.u32(idx.get());
        }
    }
}

/// Decodes a table definition (structure only; validation is the caller's).
pub fn get_table_def(r: &mut Reader<'_>) -> DecodeResult<TableDef> {
    let id = TableId::new(r.u32()?);
    let name = r.str()?;
    let n = r.count(6)?;
    let mut columns = Vec::with_capacity(n);
    for _ in 0..n {
        let name = r.str()?;
        let data_type = get_data_type(r)?;
        columns.push(ColumnDef {
            name,
            data_type,
            nullable: r.bool()?,
        });
    }
    let key_count = usize::from(r.u8()?);
    if key_count > MAX_KEY_COLUMNS {
        return Err(CodecError::InvalidField {
            what: "primary key column count",
            value: key_count as u64,
        });
    }
    let primary_key = (0..key_count)
        .map(|_| r.u16().map(ColumnId::new))
        .collect::<DecodeResult<_>>()?;
    let primary_key_index = match r.u8()? {
        0 => None,
        1 => Some(IndexId::new(r.u32()?)),
        tag => {
            return Err(CodecError::InvalidTag {
                what: "primary_key_index tag",
                tag,
            });
        }
    };
    Ok(TableDef {
        id,
        name,
        columns,
        primary_key,
        primary_key_index,
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    })
}

/// Encodes an index definition.
pub fn put_index_def(w: &mut Writer, def: &IndexDef) {
    w.u32(def.id.get());
    w.str(&def.name);
    w.u32(def.table.get());
    // Payload format 4+: the kind tag, then the kind's columns.
    match &def.kind {
        IndexKind::Bitmap { columns } => {
            // Payload format 5+: `count u8`, then per position `column u16 |
            // band_count u8 (0: unbanded) | band_count × value`.
            w.u8(1);
            w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            for p in columns {
                w.u16(p.column.get());
                let bounds = p.bands.as_ref().map_or(&[][..], rizzdb_core::Bands::bounds);
                w.u8(u8::try_from(bounds.len()).expect("at most 255 bounds"));
                for b in bounds {
                    put_value(w, b);
                }
            }
        }
        IndexKind::Ordered {
            columns,
            desc,
            unique,
        } => {
            let mut desc_mask = 0u16;
            for (i, &d) in desc.iter().enumerate() {
                if d && i < 16 {
                    desc_mask |= 1u16 << i;
                }
            }
            if desc_mask == 0 {
                w.u8(2);
                w.u8(u8::from(*unique));
                w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            } else {
                w.u8(4);
                w.u8(u8::from(*unique));
                w.u16(desc_mask);
                w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            }
            for c in columns {
                w.u16(c.get());
            }
        }
        IndexKind::Fulltext { columns } => {
            w.u8(3);
            w.u8(u8::try_from(columns.len()).expect("a validated index has at most 16 columns"));
            for c in columns {
                w.u16(c.get());
            }
        }
        IndexKind::JsonBitmap { column } => {
            w.u8(5);
            w.u16(column.get());
        }
    }
}

/// Decodes an index definition (structure only).
pub fn get_index_def(r: &mut Reader<'_>) -> DecodeResult<IndexDef> {
    Ok(IndexDef {
        id: IndexId::new(r.u32()?),
        name: r.str()?,
        table: TableId::new(r.u32()?),
        kind: match r.u8()? {
            1 => IndexKind::Bitmap {
                columns: get_bitmap_columns(r)?,
            },
            2 => {
                let unique = r.bool()?;
                let n = r.u8()?;
                let columns = (0..n)
                    .map(|_| r.u16().map(ColumnId::new))
                    .collect::<DecodeResult<Vec<_>>>()?;
                let desc = vec![false; columns.len()];
                IndexKind::Ordered {
                    columns,
                    desc,
                    unique,
                }
            }
            3 => {
                let n = r.u8()?;
                let columns = (0..n)
                    .map(|_| r.u16().map(ColumnId::new))
                    .collect::<DecodeResult<Vec<_>>>()?;
                IndexKind::Fulltext { columns }
            }
            4 => {
                let unique = r.bool()?;
                let desc_mask = r.u16()?;
                let n = r.u8()?;
                if usize::from(n) > rizzdb_core::MAX_INDEX_COLUMNS {
                    return Err(CodecError::InvalidField {
                        what: "ordered index column count",
                        value: u64::from(n),
                    });
                }
                let allowed = if n == 16 {
                    u16::MAX
                } else {
                    (1u16 << n).saturating_sub(1)
                };
                if desc_mask == 0 || (desc_mask & !allowed) != 0 {
                    return Err(CodecError::InvalidField {
                        what: "ordered index desc mask",
                        value: u64::from(desc_mask),
                    });
                }
                let columns = (0..n)
                    .map(|_| r.u16().map(ColumnId::new))
                    .collect::<DecodeResult<Vec<_>>>()?;
                let desc = (0..usize::from(n))
                    .map(|i| (desc_mask & (1u16 << i)) != 0)
                    .collect();
                IndexKind::Ordered {
                    columns,
                    desc,
                    unique,
                }
            }
            5 => IndexKind::JsonBitmap {
                column: ColumnId::new(r.u16()?),
            },
            t => {
                return Err(CodecError::InvalidTag {
                    what: "index kind",
                    tag: t,
                });
            }
        },
    })
}

/// The positions of a bitmap `CreateIndex` (structure only: 1 to 16 positions, value tags, and
/// bounds by [`rizzdb_core::Bands::from_decoded`]'s type-free rules; the catalog checks
/// columns, types and the bounds' type).
fn get_bitmap_columns(r: &mut Reader<'_>) -> DecodeResult<Vec<rizzdb_core::BitmapColumn>> {
    let n = r.u8()?;
    if n == 0 || usize::from(n) > rizzdb_core::MAX_BITMAP_COLUMNS {
        return Err(CodecError::InvalidField {
            what: "bitmap index column count",
            value: u64::from(n),
        });
    }
    (0..n)
        .map(|_| {
            let column = ColumnId::new(r.u16()?);
            let band_count = r.u8()?;
            let bands = if band_count == 0 {
                None
            } else {
                let bounds = (0..band_count)
                    .map(|_| get_value(r))
                    .collect::<DecodeResult<Vec<_>>>()?;
                // Type-free rules here; the catalog checks the column type.
                Some(
                    rizzdb_core::Bands::from_decoded(bounds)
                        .map_err(|_| CodecError::InvalidBandBounds { column })?,
                )
            };
            Ok(rizzdb_core::BitmapColumn { column, bands })
        })
        .collect()
}

fn put_mutations(w: &mut Writer, mutations: &[RowMutation]) {
    w.len(mutations.len());
    for m in mutations {
        w.u32(m.table.get());
        put_row_id(w, m.row_id);
        match &m.op {
            MutationOp::Put(row) => {
                w.u8(0);
                put_row(w, row);
            }
            MutationOp::Delete => w.u8(1),
            MutationOp::Patch { base_ts, slots } => {
                w.u8(2);
                w.u64(base_ts.get());
                w.len(slots.len());
                for (c, v) in slots {
                    w.u16(c.get());
                    put_value(w, v);
                }
            }
        }
    }
}

/// Encodes a record payload (without framing) in [`FORMAT_VERSION`].
pub fn encode_record(record: &Record) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    match record {
        Record::Commit(c) => {
            w.u8(KIND_COMMIT);
            w.u8(KIND_VERSION);
            w.u64(c.commit_ts.get());
            w.u64(c.txn_id.get());
            w.u64(c.catalog_version.get());
            put_mutations(&mut w, &c.mutations);
        }
        Record::Catalog(c) => {
            w.u8(KIND_CATALOG);
            let has_views = catalog_change_has_views(&c.change);
            let has_type_bounds = catalog_change_has_type_bounds(&c.change);
            let is_batch = matches!(&c.change, CatalogChange::Batch(_));
            let with_indexes = matches!(&c.change, CatalogChange::CreateTableWithIndexes { .. });
            let keyless = matches!(
                &c.change,
                CatalogChange::CreateTable(d) if !d.has_primary_key()
            );
            let has_fks = matches!(
                &c.change,
                CatalogChange::CreateTable(d) if !d.constraints.foreign_keys.is_empty()
            );
            let has_constraints =
                matches!(&c.change, CatalogChange::CreateTable(d) if !d.constraints.is_empty());
            let lsm = matches!(&c.change, CatalogChange::CreateTable(d) if d.storage.is_lsm());
            let has_v11_deps = catalog_change_has_v11_deps(&c.change);
            let has_schemas_or_seqs = catalog_change_has_schemas_or_sequences(&c.change);
            let kind_version = if has_v11_deps {
                CATALOG_KIND_VERSION_11
            } else if has_schemas_or_seqs {
                CATALOG_KIND_VERSION_10
            } else if has_views {
                CATALOG_KIND_VERSION_9
            } else if has_type_bounds {
                CATALOG_KIND_VERSION_8
            } else if is_batch {
                CATALOG_KIND_VERSION_7
            } else if with_indexes {
                CATALOG_KIND_VERSION_6
            } else if keyless {
                CATALOG_KIND_VERSION_5
            } else if has_fks {
                CATALOG_KIND_VERSION_4
            } else if has_constraints {
                CATALOG_KIND_VERSION_3
            } else if lsm {
                CATALOG_KIND_VERSION_2
            } else {
                KIND_VERSION
            };
            w.u8(kind_version);
            w.u64(c.commit_ts.get());
            w.u64(c.catalog_version.get());
            match &c.change {
                CatalogChange::Batch(ops) => {
                    w.u8(12);
                    w.len(ops.len());
                    for op in ops {
                        put_single_catalog_change(&mut w, op, kind_version);
                    }
                }
                single => put_single_catalog_change(&mut w, single, kind_version),
            }
        }
    }
    w.into_bytes()
}

fn catalog_change_has_v11_deps(change: &CatalogChange) -> bool {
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

fn catalog_change_has_schemas_or_sequences(change: &CatalogChange) -> bool {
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

fn catalog_change_has_views(change: &CatalogChange) -> bool {
    match change {
        CatalogChange::CreateView(_) | CatalogChange::DropView { .. } => true,
        CatalogChange::Batch(ops) => ops.iter().any(catalog_change_has_views),
        _ => false,
    }
}

fn catalog_change_has_type_bounds(change: &CatalogChange) -> bool {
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

fn put_single_catalog_change(w: &mut Writer, change: &CatalogChange, kind_version: u8) {
    match change {
        CatalogChange::CreateTable(def) => {
            w.u8(0);
            put_table_def(w, def);
            if kind_version >= CATALOG_KIND_VERSION_8 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, true);
            } else if kind_version >= CATALOG_KIND_VERSION_4 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, true, false);
            } else if kind_version >= CATALOG_KIND_VERSION_3 {
                w.u8(storage_tag(def.storage));
                put_table_constraints(w, &def.constraints, false, false);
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
            w.str(&def.name);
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
                            w.str(name);
                        }
                        rizzdb_core::ViewDep::Sequence { name } => {
                            w.u8(2);
                            w.str(name);
                        }
                    }
                }
            }
        }
        CatalogChange::DropView { name } => {
            w.u8(15);
            w.str(name);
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
        CatalogChange::DropSequence { name } => {
            w.u8(20);
            w.str(name);
        }
        CatalogChange::Batch(_) => {
            unreachable!("nested CatalogChange::Batch is not encodable")
        }
    }
}

fn put_sequence_def(w: &mut Writer, def: &rizzdb_core::SequenceDef, include_owned_by_id: bool) {
    w.str(&def.name);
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
            w.str(tbl);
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
    let name = r.str()?;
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
        1 => Some((r.str()?, r.str()?)),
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

fn get_single_catalog_change(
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
                )?;
            }
            Ok(CatalogChange::CreateTable(def))
        }
        2 => Ok(CatalogChange::CreateIndex(get_index_def(r)?)),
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
        // Drops, readiness, and permanent build failure (ADR-0030; structure only;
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
            table.constraints =
                get_table_constraints(r, true, kind_version >= CATALOG_KIND_VERSION_8)?;
            let n_idx = r.count(12)?;
            if n_idx == 0 {
                return Err(CodecError::Corrupt(
                    "CreateTableWithIndexes must include at least one index",
                ));
            }
            let mut indexes = Vec::with_capacity(n_idx);
            for _ in 0..n_idx {
                indexes.push(get_index_def(r)?);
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
            let name = r.str()?;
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
                        1 => deps.push(rizzdb_core::ViewDep::View { name: r.str()? }),
                        2 => deps.push(rizzdb_core::ViewDep::Sequence { name: r.str()? }),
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
            let name = r.str()?;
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
            let name = r.str()?;
            Ok(CatalogChange::DropSequence { name })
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
) {
    w.len(c.default_exprs.len());
    for (col, expr) in &c.default_exprs {
        w.u16(col.get());
        w.str(expr);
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
        w.str(&ck.expr);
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
}

fn get_table_constraints(
    r: &mut Reader<'_>,
    include_fks: bool,
    include_type_bounds: bool,
) -> DecodeResult<TableConstraints> {
    let n_defaults = r.count(6)?;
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
        let expr = r.str()?;
        default_exprs.insert(col, expr);
    }
    let n_checks = r.count(5)?;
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
        let expr = r.str()?;
        checks.push(CheckConstraint { name, expr });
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
            let on_update_tag = r.u8()?;
            let on_update = rizzdb_core::ForeignKeyAction::from_u8(on_update_tag).ok_or(
                CodecError::InvalidTag {
                    what: "foreign key on_update tag",
                    tag: on_update_tag,
                },
            )?;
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
    Ok(TableConstraints {
        default_exprs,
        checks,
        foreign_keys,
        type_bounds,
    })
}

/// Decodes a record payload of format [`FORMAT_VERSION`]; the whole input must be consumed. A
/// payload of another format byte is an error (the WAL reader refuses one first), and
/// so is an unknown `kind_version`. Catalog change tags 1 and 7 (removed column projections'
/// create and drop) are invalid (ADR-0035 decision 5).
pub fn decode_record(data: &[u8]) -> DecodeResult<Record> {
    let mut r = Reader::new(data);
    let (kind, kind_version) = check_frame_header(&mut r)?;
    let record = match kind {
        KIND_COMMIT => {
            let commit_ts = Timestamp::new(r.u64()?);
            let txn_id = TxnId::new(r.u64()?);
            let catalog_version = CatalogVersion::new(r.u64()?);
            let n = r.count(13)?;
            let mut mutations = Vec::with_capacity(n);
            for _ in 0..n {
                let table = TableId::new(r.u32()?);
                let row_id = get_row_id(&mut r)?;
                let op = match r.u8()? {
                    0 => MutationOp::Put(get_row(&mut r)?),
                    1 => MutationOp::Delete,
                    2 => get_patch(&mut r, commit_ts)?,
                    t => {
                        return Err(CodecError::InvalidTag {
                            what: "mutation tag",
                            tag: t,
                        });
                    }
                };
                mutations.push(RowMutation { table, row_id, op });
            }
            Record::Commit(CommitRecord {
                commit_ts,
                txn_id,
                catalog_version,
                mutations,
            })
        }
        KIND_CATALOG => {
            let commit_ts = Timestamp::new(r.u64()?);
            let catalog_version = CatalogVersion::new(r.u64()?);
            let change = get_single_catalog_change(&mut r, kind_version, true)?;
            Record::Catalog(CatalogRecord {
                commit_ts,
                catalog_version,
                change,
            })
        }
        k => {
            return Err(CodecError::InvalidTag {
                what: "record kind",
                tag: k,
            });
        }
    };
    r.finish()?;
    Ok(record)
}

fn get_mutations(
    r: &mut Reader<'_>,
    commit_ts: Option<Timestamp>,
) -> DecodeResult<Vec<RowMutation>> {
    let n = r.count(13)?;
    let mut mutations = Vec::with_capacity(n);
    for _ in 0..n {
        let table = TableId::new(r.u32()?);
        let row_id = get_row_id(r)?;
        let op = match r.u8()? {
            0 => MutationOp::Put(get_row(r)?),
            1 => MutationOp::Delete,
            2 => get_patch(r, commit_ts.unwrap_or(Timestamp::new(u64::MAX)))?,
            t => {
                return Err(CodecError::InvalidTag {
                    what: "mutation tag",
                    tag: t,
                });
            }
        };
        mutations.push(RowMutation { table, row_id, op });
    }
    Ok(mutations)
}

/// Decoded contents of one WAL frame payload (`ADR-0060`, `ADR-0081`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalFrame {
    /// A single `Commit` or `Catalog` WAL record.
    Single(Record),
    /// An atomic mixed transactional DDL + DML pair committed in one CRC32C WAL frame:
    /// `cat` at `commit_ts = T`, followed by `commit` at `commit_ts = T + 1` with
    /// `commit.catalog_version == cat.catalog_version`.
    Pair(CatalogRecord, CommitRecord),
    /// One mutation chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081).
    TxnChunk(TxnChunkRecord),
    /// Final timestamped commit frame of a chunked transaction (`KIND_TXN_COMMIT`, ADR-0081).
    TxnCommit(TxnCommitRecord),
    /// Optional abort marker for an uncommitted chunked transaction (`KIND_TXN_ABORT`, ADR-0081).
    TxnAbort(TxnAbortRecord),
}

impl WalFrame {
    /// First commit timestamp carried by this frame (`None` for non-timestamped chunk/abort frames).
    pub fn first_ts(&self) -> Option<Timestamp> {
        match self {
            WalFrame::Single(r) => Some(r.commit_ts()),
            WalFrame::Pair(cat, _) => Some(cat.commit_ts),
            WalFrame::TxnCommit(tc) => Some(tc.commit_ts),
            WalFrame::TxnChunk(_) | WalFrame::TxnAbort(_) => None,
        }
    }
}

/// Encodes a `(CatalogRecord, CommitRecord)` pair into a single atomic WAL frame payload
/// (`KIND_CATALOG_AND_COMMIT`, `ADR-0060`).
pub fn encode_catalog_and_commit(cat: &CatalogRecord, commit: &CommitRecord) -> Vec<u8> {
    let cat_bytes = encode_record(&Record::Catalog(cat.clone()));
    let commit_bytes = encode_record(&Record::Commit(commit.clone()));
    let mut w = Writer::default();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_CATALOG_AND_COMMIT);
    w.u8(MIXED_KIND_VERSION_1);
    w.u64(cat.commit_ts.get());
    w.len(cat_bytes.len());
    w.raw(&cat_bytes);
    w.len(commit_bytes.len());
    w.raw(&commit_bytes);
    w.into_bytes()
}

/// Encodes one chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081).
pub fn encode_txn_chunk(chunk: &TxnChunkRecord) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_TXN_CHUNK);
    w.u8(KIND_VERSION);
    w.u64(chunk.txn_id.get());
    w.u32(chunk.chunk_no);
    put_mutations(&mut w, &chunk.mutations);
    w.into_bytes()
}

/// Encodes the final commit frame of a chunked transaction (`KIND_TXN_COMMIT`, ADR-0081).
pub fn encode_txn_commit(commit: &TxnCommitRecord) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_TXN_COMMIT);
    w.u8(KIND_VERSION);
    w.u64(commit.commit_ts.get());
    w.u64(commit.txn_id.get());
    w.u64(commit.catalog_version.get());
    w.u32(commit.chunk_count);
    w.u32(commit.chunks_crc);
    put_mutations(&mut w, &commit.mutations);
    w.into_bytes()
}

/// Encodes an abort marker for an uncommitted chunked transaction (`KIND_TXN_ABORT`, ADR-0081).
pub fn encode_txn_abort(abort: &TxnAbortRecord) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_TXN_ABORT);
    w.u8(KIND_VERSION);
    w.u64(abort.txn_id.get());
    w.into_bytes()
}

/// Decodes a `KIND_TXN_CHUNK` payload (used when streaming chunked commits during recovery).
pub fn decode_txn_chunk(data: &[u8]) -> DecodeResult<TxnChunkRecord> {
    match decode_wal_frame(data)? {
        WalFrame::TxnChunk(c) => Ok(c),
        _ => Err(CodecError::Corrupt("expected txn chunk frame")),
    }
}

/// Decodes one WAL frame payload into a single record, catalog+commit pair, or chunked-txn frame.
pub fn decode_wal_frame(data: &[u8]) -> DecodeResult<WalFrame> {
    match data.get(1).copied() {
        Some(KIND_CATALOG_AND_COMMIT) => {}
        Some(KIND_TXN_CHUNK) => {
            let mut r = Reader::new(data);
            let _ = check_frame_header(&mut r)?;
            let txn_id = TxnId::new(r.u64()?);
            let chunk_no = r.u32()?;
            let mutations = get_mutations(&mut r, None)?;
            r.finish()?;
            if mutations.is_empty() {
                return Err(CodecError::Corrupt(
                    "txn chunk must carry at least one mutation",
                ));
            }
            return Ok(WalFrame::TxnChunk(TxnChunkRecord {
                txn_id,
                chunk_no,
                mutations,
            }));
        }
        Some(KIND_TXN_COMMIT) => {
            let mut r = Reader::new(data);
            let _ = check_frame_header(&mut r)?;
            let commit_ts = Timestamp::new(r.u64()?);
            let txn_id = TxnId::new(r.u64()?);
            let catalog_version = CatalogVersion::new(r.u64()?);
            let chunk_count = r.u32()?;
            let chunks_crc = r.u32()?;
            let mutations = get_mutations(&mut r, Some(commit_ts))?;
            r.finish()?;
            if chunk_count == 0 && mutations.is_empty() {
                return Err(CodecError::Corrupt(
                    "chunked commit must carry chunks or mutations",
                ));
            }
            return Ok(WalFrame::TxnCommit(TxnCommitRecord {
                commit_ts,
                txn_id,
                catalog_version,
                chunk_count,
                chunks_crc,
                mutations,
            }));
        }
        Some(KIND_TXN_ABORT) => {
            let mut r = Reader::new(data);
            let _ = check_frame_header(&mut r)?;
            let txn_id = TxnId::new(r.u64()?);
            r.finish()?;
            return Ok(WalFrame::TxnAbort(TxnAbortRecord { txn_id }));
        }
        _ => return decode_record(data).map(WalFrame::Single),
    }
    let mut r = Reader::new(data);
    let _ = check_frame_header(&mut r)?;
    let header_ts = Timestamp::new(r.u64()?);
    let cat_len = r.u32()? as usize;
    let cat_slice = r.bytes(cat_len)?;
    let commit_len = r.u32()? as usize;
    let commit_slice = r.bytes(commit_len)?;
    r.finish()?;
    let Record::Catalog(cat) = decode_record(cat_slice)? else {
        return Err(CodecError::Corrupt(
            "mixed frame first payload must be a catalog record",
        ));
    };
    let Record::Commit(commit) = decode_record(commit_slice)? else {
        return Err(CodecError::Corrupt(
            "mixed frame second payload must be a commit record",
        ));
    };
    if cat.commit_ts != header_ts {
        return Err(CodecError::Corrupt(
            "mixed frame header ts differs from catalog ts",
        ));
    }
    let Some(expected_commit_ts) = cat.commit_ts.checked_next() else {
        return Err(CodecError::Corrupt(
            "mixed frame catalog ts overflows u64::MAX",
        ));
    };
    if commit.commit_ts != expected_commit_ts {
        return Err(CodecError::Corrupt(
            "mixed frame commit ts does not follow catalog ts",
        ));
    }
    if commit.catalog_version != cat.catalog_version {
        return Err(CodecError::Corrupt(
            "mixed frame commit catalog_version differs from catalog",
        ));
    }
    Ok(WalFrame::Pair(cat, commit))
}
