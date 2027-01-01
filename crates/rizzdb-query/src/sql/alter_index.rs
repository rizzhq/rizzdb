//! Index recompilation helper for `ALTER TABLE ... ALTER COLUMN TYPE` (`docs/internals/indexes-and-segments.md`).

use rizzdb_core::{ColumnId, FxMap, IndexId, IndexKey, IndexKind, Result, TableDef};
use rizzdb_sql::CatalogLookup as _;
use rizzdb_txn::Txn;

use crate::reader::ReaderCatalog;

/// Re-compiles any expression or partial ordered secondary index on `table_id` referencing `cid`
/// against `preview_def` so type mismatches fail atomically and inferred result types stay exact
/// (`docs/internals/indexes-and-segments.md`).
pub(super) fn recompile_indexes_for_type_change(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    def: &TableDef,
    preview_def: &TableDef,
    cid: ColumnId,
    slot_map: &FxMap<ColumnId, ColumnId>,
) -> Result<FxMap<IndexId, IndexKind>> {
    let cat = ReaderCatalog(txn);
    let enum_lookup = |id: rizzdb_core::EnumTypeId| cat.enum_def(id);
    let remap: Vec<Option<ColumnId>> = (0..def.columns.len())
        .map(|i| {
            let old_c = ColumnId::new(u16::try_from(i).expect("columns fit in u16"));
            slot_map.get(&old_c).copied()
        })
        .collect();
    let mut recompiled: FxMap<IndexId, IndexKind> = FxMap::new();
    for old_idx in txn.indexes_of(table_id) {
        if def.primary_key_index == Some(old_idx.id) {
            continue;
        }
        let IndexKind::Ordered {
            keys,
            desc,
            unique,
            predicate,
        } = &old_idx.kind
        else {
            continue;
        };
        if !old_idx.referenced_columns().contains(&cid)
            || (!old_idx.is_partial() && !old_idx.has_expressions())
        {
            continue;
        }
        let mut new_keys = Vec::with_capacity(keys.len());
        for k in keys {
            match k {
                IndexKey::Column(c) => {
                    let mapped = *slot_map.get(c).expect("index column is live");
                    new_keys.push(IndexKey::Column(mapped));
                }
                IndexKey::Expr { expr, data_type } => {
                    if !expr.referenced_columns().contains(&cid) {
                        new_keys.push(IndexKey::Expr {
                            expr: expr.remap_columns(&remap).expect("index expr columns live"),
                            data_type: *data_type,
                        });
                    } else {
                        let sql = expr.format_sql_with_enums(def, &enum_lookup);
                        new_keys.push(rizzdb_sql::index_bind::bind_parsed_index_key(
                            &cat,
                            preview_def,
                            &rizzdb_sql::ParsedIndexKey::Expr(sql),
                        )?);
                    }
                }
            }
        }
        let new_pred = match predicate {
            Some(p) => {
                if !p.referenced_columns().contains(&cid) {
                    Some(p.remap_columns(&remap).expect("predicate columns live"))
                } else {
                    let sql = p.format_sql_with_enums(def, &enum_lookup);
                    Some(rizzdb_sql::index_bind::bind_index_predicate_sql(
                        &cat,
                        preview_def,
                        &sql,
                    )?)
                }
            }
            None => None,
        };
        recompiled.insert(
            old_idx.id,
            IndexKind::Ordered {
                keys: new_keys,
                desc: desc.clone(),
                unique: *unique,
                predicate: new_pred,
            },
        );
    }
    Ok(recompiled)
}

/// Drops all non-PK secondary indexes on `table_id` whose referenced columns include `cid`
/// (used by `ALTER TABLE ... DROP COLUMN ... CASCADE`; `docs/internals/indexes-and-segments.md`).
pub(super) fn drop_column_dependent_indexes(
    txn: &mut Txn<'_>,
    table_id: rizzdb_core::TableId,
    cid: ColumnId,
) -> Result<()> {
    let pk_idx = txn.table_def(table_id)?.primary_key_index;
    let dep_ixs: Vec<IndexId> = txn
        .indexes_of(table_id)
        .into_iter()
        .filter(|ix| pk_idx != Some(ix.id) && ix.referenced_columns().contains(&cid))
        .map(|ix| ix.id)
        .collect();
    for ix_id in dep_ixs {
        txn.drop_index(ix_id)?;
    }
    Ok(())
}
