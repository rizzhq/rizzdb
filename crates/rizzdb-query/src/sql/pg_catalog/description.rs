//! Single-authority `pg_description` synthesis and PostgreSQL system-catalog OID lookup
//! (`docs/internals/mvcc-and-transactions.md`).

use rizzdb_core::{CommentTarget, DataType, FxMap, IndexDef, TableDef, TableId, Value};

use crate::reader::Reader;

use super::funcs::attnum_of;
use super::{
    check_con_oid, fk_con_oid, namespace_oid, pk_con_oid, sec_index_oid, table_oid, uniq_con_oid,
    view_oid,
};

/// PostgreSQL `pg_class` system catalog OID (`'pg_catalog.pg_class'::regclass`).
pub(super) const OID_CLASS_PG_CLASS: i64 = 1259;
/// PostgreSQL `pg_type` system catalog OID (`'pg_catalog.pg_type'::regclass`).
pub(super) const OID_CLASS_PG_TYPE: i64 = 1247;
/// PostgreSQL `pg_constraint` system catalog OID (`'pg_catalog.pg_constraint'::regclass`).
pub(super) const OID_CLASS_PG_CONSTRAINT: i64 = 2606;
/// PostgreSQL `pg_namespace` system catalog OID (`'pg_catalog.pg_namespace'::regclass`).
pub(super) const OID_CLASS_PG_NAMESPACE: i64 = 2615;

/// Standard PostgreSQL system catalog relation OIDs (matches `pg_class.dat`).
const SYSTEM_CATALOG_OIDS: &[(&str, i64)] = &[
    ("pg_class", OID_CLASS_PG_CLASS),
    ("pg_type", OID_CLASS_PG_TYPE),
    ("pg_attribute", 1249),
    ("pg_proc", 1255),
    ("pg_constraint", OID_CLASS_PG_CONSTRAINT),
    ("pg_index", 2610),
    ("pg_namespace", OID_CLASS_PG_NAMESPACE),
    ("pg_description", 2609),
    ("pg_attrdef", 2604),
    ("pg_sequence", 2224),
    ("pg_enum", 3501),
    ("pg_database", 1262),
    ("pg_tablespace", 1213),
    ("pg_am", 2601),
    ("pg_collation", 3456),
    ("pg_trigger", 2620),
    ("pg_authid", 1260),
    ("pg_roles", 1260),
];

/// Resolves a PostgreSQL system catalog relation name (bare, case-insensitive) to its OID.
pub(super) fn system_catalog_oid(relname: &str) -> Option<i64> {
    let bare = relname
        .strip_prefix("pg_catalog.")
        .or_else(|| {
            relname
                .split_once('.')
                .filter(|(s, _)| s.eq_ignore_ascii_case("pg_catalog"))
                .map(|(_, b)| b)
        })
        .unwrap_or(relname);
    SYSTEM_CATALOG_OIDS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(bare))
        .map(|(_, oid)| *oid)
}

/// Resolves a bare, exact-lowercase PostgreSQL system catalog `relname` to its OID (matches
/// PostgreSQL `obj_description(oid, catalog)` lookup `relname = $2 AND relnamespace = 11`).
pub(super) fn system_catalog_relname_oid(relname: &str) -> Option<i64> {
    SYSTEM_CATALOG_OIDS
        .iter()
        .find(|(name, _)| *name == relname)
        .map(|(_, oid)| *oid)
}

/// Formats a PostgreSQL system catalog OID back to its bare relation name.
pub(super) fn system_catalog_name(oid: i64) -> Option<&'static str> {
    SYSTEM_CATALOG_OIDS
        .iter()
        .find(|(_, id)| *id == oid)
        .map(|(name, _)| *name)
}

/// Resolves the stored `PRIMARY KEY` catalog key for `def` (aligned with
/// `CommentTarget::Constraint` and `txn::rename_index`; distinct from bare display
/// `CatalogReader::pk_constraint_name`).
pub(in crate::sql) fn pk_constraint_name_for(def: &TableDef, indexes: &[IndexDef]) -> String {
    if let Some(pk_id) = def.primary_key_index
        && let Some(ix) = indexes.iter().find(|ix| ix.id == pk_id)
    {
        return ix.name.clone();
    }
    format!("{}_pkey", def.name)
}

/// Resolves all live `(objoid, classoid, objsubid, description)` tuples visible through `reader`.
///
/// Single authority feeding both `CatalogView::PgDescription` and `CatalogFnSnapshot`
/// (`obj_description` / `col_description`).
pub(super) fn pg_description_entries(
    reader: &(impl Reader + ?Sized),
) -> Vec<(i64, i64, i64, String)> {
    let comments = reader.live_comments();
    if comments.is_empty() {
        return Vec::new();
    }
    let tables = reader.live_tables();
    let views = reader.live_views();
    let schemas = reader.live_schemas();
    let enums = reader.live_enums();
    let by_table: FxMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
    let mut live_indexes: FxMap<rizzdb_core::IndexId, IndexDef> = FxMap::new();
    let mut indexes_by_table: FxMap<TableId, Vec<IndexDef>> = FxMap::new();
    for def in &tables {
        let idxs = reader.indexes_of(def.id);
        for ix in &idxs {
            live_indexes.insert(ix.id, ix.clone());
        }
        indexes_by_table.insert(def.id, idxs);
    }

    let mut out = Vec::with_capacity(comments.len());
    for (target, desc) in comments {
        let resolved = match target {
            CommentTarget::Table(tid) => by_table
                .contains_key(&tid)
                .then(|| (table_oid(tid), OID_CLASS_PG_CLASS, 0)),
            CommentTarget::Column { table, column } => by_table.get(&table).and_then(|def| {
                (!def.is_dropped(column) && column.index() < def.columns.len())
                    .then(|| (table_oid(table), OID_CLASS_PG_CLASS, attnum_of(def, column)))
            }),
            CommentTarget::Index(idx_id) => live_indexes
                .contains_key(&idx_id)
                .then(|| (sec_index_oid(idx_id), OID_CLASS_PG_CLASS, 0)),
            CommentTarget::View(key) => views
                .iter()
                .enumerate()
                .find(|(_, v)| v.name.eq_ignore_ascii_case(&key))
                .map(|(i, _)| (view_oid(i), OID_CLASS_PG_CLASS, 0)),
            CommentTarget::ViewColumn { view, column } => views
                .iter()
                .enumerate()
                .find(|(_, v)| v.name.eq_ignore_ascii_case(&view))
                .and_then(|(i, v)| {
                    v.columns
                        .iter()
                        .position(|(c, _)| c.eq_ignore_ascii_case(&column))
                        .map(|pos| (view_oid(i), OID_CLASS_PG_CLASS, (pos as i64) + 1))
                }),
            CommentTarget::Schema(name) => {
                let live = name.eq_ignore_ascii_case("public")
                    || schemas.iter().any(|s| s.eq_ignore_ascii_case(&name));
                live.then(|| (namespace_oid(&name), OID_CLASS_PG_NAMESPACE, 0))
            }
            CommentTarget::Enum(eid) => enums.iter().any(|e| e.id == eid).then(|| {
                (
                    i64::from(DataType::Enum(eid).pg_oid()),
                    OID_CLASS_PG_TYPE,
                    0,
                )
            }),
            CommentTarget::Constraint { table, name } => by_table.get(&table).and_then(|def| {
                let idxs = indexes_by_table
                    .get(&table)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                constraint_oid_by_name(def, idxs, &name)
                    .map(|oid| (oid, OID_CLASS_PG_CONSTRAINT, 0))
            }),
        };
        if let Some((objoid, classoid, objsubid)) = resolved {
            out.push((objoid, classoid, objsubid, desc));
        }
    }
    out
}

/// Converts [`pg_description_entries`] into `CatalogView::PgDescription` rows.
pub(super) fn pg_description_rows(reader: &(impl Reader + ?Sized)) -> Vec<Vec<Value>> {
    pg_description_entries(reader)
        .into_iter()
        .map(|(objoid, classoid, objsubid, desc)| {
            vec![
                Value::Int64(objoid),
                Value::Int64(classoid),
                Value::Int64(objsubid),
                Value::text(&desc),
            ]
        })
        .collect()
}

/// Matches a stored constraint/index name on `def` against `query` using exact case-sensitive
/// comparison (post-parser identifier folding), accepting either `stored == query` or the
/// schema-stripped bare name when `def` is in a custom schema (`def.name` contains `.`) and
/// `stored` begins with `{sch}.`.
pub(in crate::sql) fn constraint_name_matches_stored(
    def: &TableDef,
    stored: &str,
    query: &str,
) -> bool {
    if stored == query {
        return true;
    }
    if !def.name.contains('.') {
        return false;
    }
    let (sch, _) = rizzdb_core::split_schema_name(&def.name);
    stored
        .split_once('.')
        .is_some_and(|(s, bare)| s.eq_ignore_ascii_case(sch) && bare == query)
}

/// Finds a constraint-eligible unique (and optionally PK) index on `def` matching `name`,
/// preferring exact `ix.name` matches before custom-schema bare-name fallbacks.
pub(in crate::sql) fn find_unique_constraint_index<'a>(
    def: &TableDef,
    indexes: &'a [IndexDef],
    name: &str,
    include_pk: bool,
) -> Option<&'a IndexDef> {
    let eligible = |ix: &&IndexDef| {
        ix.is_constraint_eligible_unique() && (include_pk || !ix.is_primary_key_of(def))
    };
    indexes
        .iter()
        .filter(eligible)
        .find(|ix| ix.name == name)
        .or_else(|| {
            indexes
                .iter()
                .filter(eligible)
                .find(|ix| constraint_name_matches_stored(def, &ix.name, name))
        })
}

fn constraint_oid_by_name(def: &TableDef, indexes: &[IndexDef], name: &str) -> Option<i64> {
    if def.has_primary_key() {
        let pk_name = pk_constraint_name_for(def, indexes);
        if constraint_name_matches_stored(def, &pk_name, name) {
            return Some(pk_con_oid(def.id));
        }
    }
    if let Some(ix) = find_unique_constraint_index(def, indexes, name, false) {
        return Some(uniq_con_oid(ix.id));
    }
    for k in 0..def.constraints.checks.len() {
        if def.effective_check_name(k) == name {
            return Some(check_con_oid(def.id, k));
        }
    }
    for (k, fk) in def.constraints.foreign_keys.iter().enumerate() {
        if def.effective_fk_name(fk) == name || rizzdb_exec::fk_display_name(def, fk) == name {
            return Some(fk_con_oid(def.id, k));
        }
    }
    None
}
