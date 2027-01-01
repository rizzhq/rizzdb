//! WAL record, catalog schema/index/constraint, and chunked-transaction frame codecs.

use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, IndexDef, IndexId, IndexKind, MAX_KEY_COLUMNS,
    RowId, TableDef, TableId, TableStorage, Timestamp, TxnId, Value,
};

use crate::record::{
    CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation, TxnAbortRecord,
    TxnChunkRecord, TxnCommitRecord,
};

use super::catalog::{
    catalog_change_has_enums, catalog_change_has_expr_or_partial_index,
    catalog_change_has_schemas_or_sequences, catalog_change_has_type_bounds,
    catalog_change_has_v11_deps, catalog_change_has_v12_alter, catalog_change_has_views,
    get_single_catalog_change, put_single_catalog_change,
};
use super::index_expr::{get_index_expr, get_index_key, put_index_expr, put_index_key};
use super::primitives::{Reader, Writer, get_row, get_value, put_row, put_value};
use super::{
    CATALOG_KIND_VERSION_2, CATALOG_KIND_VERSION_3, CATALOG_KIND_VERSION_4, CATALOG_KIND_VERSION_5,
    CATALOG_KIND_VERSION_6, CATALOG_KIND_VERSION_7, CATALOG_KIND_VERSION_8, CATALOG_KIND_VERSION_9,
    CATALOG_KIND_VERSION_10, CATALOG_KIND_VERSION_11, CATALOG_KIND_VERSION_12,
    CATALOG_KIND_VERSION_13, CATALOG_KIND_VERSION_14, CATALOG_KIND_VERSION_15, CodecError,
    DecodeResult, FORMAT_VERSION, KIND_CATALOG, KIND_CATALOG_AND_COMMIT, KIND_COMMIT,
    KIND_TXN_ABORT, KIND_TXN_CHUNK, KIND_TXN_COMMIT, KIND_VERSION, MIXED_KIND_VERSION_1,
    MIXED_KIND_VERSION_2, is_known_kind_version,
};

#[inline]
pub(super) fn require_cat_ver(
    op: &'static str,
    min_version: u8,
    kind_version: u8,
) -> DecodeResult<()> {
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

/// Encodes a row id: its sequence, 8 bytes (docs/internals/storage-and-wal.md).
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
/// `scale: u8`, 6 `Date`, 7 `Timestamp`, 8 `Bytes`, 9 `Int16`, 10 `Int32`, 11 `Float32`,
/// 12 `Array`, 13 `Uuid`, 14 `Timestamptz`, 15 `Interval`, 16 `Time`, 17 `Enum` + `u32`;
/// docs/internals/sql-and-types.md docs/internals/sql-and-types.md).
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
        DataType::Enum(id) => {
            w.u8(17);
            w.u32(id.get());
        }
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
        17 => DataType::Enum(
            rizzdb_core::EnumTypeId::try_new(r.u32()?)
                .ok_or(CodecError::Corrupt("enum type id out of range"))?,
        ),
        t => {
            return Err(CodecError::InvalidTag {
                what: "data type tag",
                tag: t,
            });
        }
    })
}

/// The catalog record's tag of a storage kind.
pub(super) fn storage_tag(storage: TableStorage) -> u8 {
    match storage {
        TableStorage::Reference => 1,
        TableStorage::Lsm => 2,
        TableStorage::Column => 3,
    }
}

/// Decodes a patch's body (after its tag 2, docs/internals/storage-and-wal.md): `base_ts: u64`, `count: u32 ≥ 1`, then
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
/// record carries). Per docs/internals/storage-and-wal.md, the primary key is `key_count: u8` (1–16), then the
/// key column ids (`u16` each).
///
/// # Panics
///
/// Panics for a key of more than 255 columns (a validated definition has at most 16).
pub fn put_table_def(w: &mut Writer, def: &TableDef) {
    w.u32(def.id.get());
    super::primitives::put_object_name(w, &def.name);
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
    let name = super::primitives::get_object_name(r)?;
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
            keys,
            desc,
            unique,
            predicate,
        } => {
            let mut desc_mask = 0u16;
            for (i, &d) in desc.iter().enumerate() {
                if d && i < 16 {
                    desc_mask |= 1u16 << i;
                }
            }
            if predicate.is_none() && keys.iter().all(|k| !k.is_expr()) {
                if desc_mask == 0 {
                    w.u8(2);
                    w.u8(u8::from(*unique));
                    w.u8(
                        u8::try_from(keys.len()).expect("a validated index has at most 16 columns")
                    );
                } else {
                    w.u8(4);
                    w.u8(u8::from(*unique));
                    w.u16(desc_mask);
                    w.u8(
                        u8::try_from(keys.len()).expect("a validated index has at most 16 columns")
                    );
                }
                for key in keys {
                    if let Some(c) = key.as_column() {
                        w.u16(c.get());
                    }
                }
            } else {
                // Tag 6 (`CATALOG_KIND_VERSION_14`, `docs/internals/indexes-and-segments.md`): partial and/or expression ordered
                // index.
                w.u8(6);
                w.u8(u8::from(*unique));
                w.u16(desc_mask);
                w.u8(u8::try_from(keys.len()).expect("a validated index has at most 16 columns"));
                for key in keys {
                    put_index_key(w, key);
                }
                match predicate {
                    None => w.u8(0),
                    Some(pred) => {
                        w.u8(1);
                        put_index_expr(w, pred);
                    }
                }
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

/// Decodes an index definition (structure only), permitting all supported index tags.
pub fn get_index_def(r: &mut Reader<'_>) -> DecodeResult<IndexDef> {
    get_index_def_versioned(r, true)
}

/// Decodes an index definition with explicit gating for v14 tag 6 (`docs/internals/indexes-and-segments.md`).
pub(super) fn get_index_def_versioned(
    r: &mut Reader<'_>,
    allow_v14: bool,
) -> DecodeResult<IndexDef> {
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
                IndexKind::ordered_plain(columns, desc, unique)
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
                IndexKind::ordered_plain(columns, desc, unique)
            }
            5 => IndexKind::JsonBitmap {
                column: ColumnId::new(r.u16()?),
            },
            6 => {
                if !allow_v14 {
                    return Err(CodecError::CatalogVersionRequired {
                        op: "partial/expression ordered index",
                        min_version: CATALOG_KIND_VERSION_14,
                    });
                }
                let unique = r.bool()?;
                let desc_mask = r.u16()?;
                let n = r.u8()?;
                if n == 0 || usize::from(n) > rizzdb_core::MAX_INDEX_COLUMNS {
                    return Err(CodecError::InvalidField {
                        what: "ordered index key count",
                        value: u64::from(n),
                    });
                }
                let allowed = if n == 16 {
                    u16::MAX
                } else {
                    (1u16 << n).saturating_sub(1)
                };
                if (desc_mask & !allowed) != 0 {
                    return Err(CodecError::InvalidField {
                        what: "ordered index desc mask",
                        value: u64::from(desc_mask),
                    });
                }
                let keys = (0..n)
                    .map(|_| get_index_key(r))
                    .collect::<DecodeResult<Vec<_>>>()?;
                let desc = (0..usize::from(n))
                    .map(|i| (desc_mask & (1u16 << i)) != 0)
                    .collect();
                let predicate = if r.bool()? {
                    Some(get_index_expr(r)?)
                } else {
                    None
                };
                IndexKind::Ordered {
                    keys,
                    desc,
                    unique,
                    predicate,
                }
            }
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
            let has_v15 = super::comment::catalog_change_has_v15(&c.change);
            let has_v14_index = catalog_change_has_expr_or_partial_index(&c.change);
            let has_enums = catalog_change_has_enums(&c.change);
            let has_v12_alter = catalog_change_has_v12_alter(&c.change);
            let has_v11_deps = catalog_change_has_v11_deps(&c.change);
            let has_schemas_or_seqs = catalog_change_has_schemas_or_sequences(&c.change);
            let kind_version = if has_v15 {
                CATALOG_KIND_VERSION_15
            } else if has_v14_index {
                CATALOG_KIND_VERSION_14
            } else if has_enums {
                CATALOG_KIND_VERSION_13
            } else if has_v12_alter {
                CATALOG_KIND_VERSION_12
            } else if has_v11_deps {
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
    /// An atomic mixed transactional DDL + chunked-DML pair committed in one CRC32C WAL frame
    /// (`KIND_CATALOG_AND_COMMIT` v2): `cat` at `commit_ts = T`, followed by chunked
    /// `TxnCommitRecord` at `commit_ts = T + 1` referencing preceding `KIND_TXN_CHUNK` frames.
    PairChunked(CatalogRecord, TxnCommitRecord),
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
            WalFrame::Pair(cat, _) | WalFrame::PairChunked(cat, _) => Some(cat.commit_ts),
            WalFrame::TxnCommit(tc) => Some(tc.commit_ts),
            WalFrame::TxnChunk(_) | WalFrame::TxnAbort(_) => None,
        }
    }

    /// Last commit timestamp carried by this frame (`commit.commit_ts` for [`WalFrame::Pair`] /
    /// [`WalFrame::PairChunked`], `None` for non-timestamped chunk/abort frames).
    pub fn last_ts(&self) -> Option<Timestamp> {
        match self {
            WalFrame::Single(r) => Some(r.commit_ts()),
            WalFrame::Pair(_, commit) => Some(commit.commit_ts),
            WalFrame::PairChunked(_, tc) => Some(tc.commit_ts),
            WalFrame::TxnCommit(tc) => Some(tc.commit_ts),
            WalFrame::TxnChunk(_) | WalFrame::TxnAbort(_) => None,
        }
    }
}

/// Encodes a `(CatalogRecord, CommitRecord)` pair into a single atomic WAL frame payload
/// (`KIND_CATALOG_AND_COMMIT` v1, `ADR-0060`).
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

/// Encodes an atomic `(CatalogRecord, TxnCommitRecord)` pair into a single WAL frame payload
/// (`KIND_CATALOG_AND_COMMIT` v2, `ADR-0060`, `ADR-0081`).
pub fn encode_catalog_and_txn_commit(cat: &CatalogRecord, commit: &TxnCommitRecord) -> Vec<u8> {
    let cat_bytes = encode_record(&Record::Catalog(cat.clone()));
    let commit_bytes = encode_txn_commit(commit);
    let mut w = Writer::default();
    w.u8(FORMAT_VERSION);
    w.u8(KIND_CATALOG_AND_COMMIT);
    w.u8(MIXED_KIND_VERSION_2);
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
    let (_, kind_version) = check_frame_header(&mut r)?;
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
    match kind_version {
        MIXED_KIND_VERSION_1 => {
            let Record::Commit(commit) = decode_record(commit_slice)? else {
                return Err(CodecError::Corrupt(
                    "mixed frame second payload must be a commit record",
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
        MIXED_KIND_VERSION_2 => {
            let WalFrame::TxnCommit(tc) = decode_wal_frame(commit_slice)? else {
                return Err(CodecError::Corrupt(
                    "mixed v2 frame second payload must be a chunked commit record",
                ));
            };
            if tc.commit_ts != expected_commit_ts {
                return Err(CodecError::Corrupt(
                    "mixed v2 frame commit ts does not follow catalog ts",
                ));
            }
            if tc.catalog_version != cat.catalog_version {
                return Err(CodecError::Corrupt(
                    "mixed v2 frame commit catalog_version differs from catalog",
                ));
            }
            Ok(WalFrame::PairChunked(cat, tc))
        }
        _ => Err(CodecError::Corrupt("unknown mixed frame kind version")),
    }
}
