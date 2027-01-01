//! PostgreSQL catalog helper functions (`pg_get_indexdef`, `pg_get_constraintdef`, `CatalogFnSnapshot`).

use rizzdb_core::FxMap;

use rizzdb_core::{ColumnId, ForeignKeyAction, IndexDef, TableDef, TableId, Value};

use crate::reader::Reader;

use super::{
    check_con_oid, fk_action_rule, fk_con_oid, namespace_oid, pk_con_oid, sec_index_oid,
    sequence_oid, table_oid, uniq_con_oid, view_oid,
};

/// Computes the 1-based PostgreSQL `attnum` of live column `cid` inside `def`.
pub(super) fn attnum_of(def: &TableDef, cid: ColumnId) -> i64 {
    def.live_columns()
        .enumerate()
        .find(|(_, (id, _))| *id == cid)
        .map_or(i64::from(cid.get()) + 1, |(pos, _)| (pos as i64) + 1)
}

pub(super) fn int2_array_val(nums: &[i64]) -> Value {
    let vals: Vec<Value> = nums.iter().map(|&n| Value::Int16(n as i16)).collect();
    Value::Array(
        rizzdb_core::ArrayVal::from_1d(rizzdb_core::ArrayElemType::Int16, &vals)
            .expect("valid int2 array"),
    )
}

pub(super) fn int2_vector_val(nums: &[i64]) -> Value {
    if nums.is_empty() {
        return Value::Array(rizzdb_core::ArrayVal::empty(
            rizzdb_core::ArrayElemType::Int16,
        ));
    }
    let vals: Vec<Value> = nums.iter().map(|&n| Value::Int16(n as i16)).collect();
    Value::Array(
        rizzdb_core::ArrayVal::from_values(
            rizzdb_core::ArrayElemType::Int16,
            &[vals.len()],
            &[0],
            &vals,
        )
        .expect("valid int2vector"),
    )
}

pub(super) fn int64_vector_val(nums: &[i64]) -> Value {
    if nums.is_empty() {
        return Value::Array(rizzdb_core::ArrayVal::empty(
            rizzdb_core::ArrayElemType::Int64,
        ));
    }
    let vals: Vec<Value> = nums.iter().map(|&n| Value::Int64(n)).collect();
    Value::Array(
        rizzdb_core::ArrayVal::from_values(
            rizzdb_core::ArrayElemType::Int64,
            &[vals.len()],
            &[0],
            &vals,
        )
        .expect("valid oidvector"),
    )
}

pub(super) fn format_sec_indexdef(
    def: &TableDef,
    ix: &IndexDef,
    enums: rizzdb_core::ctx::EnumLookup<'_>,
) -> String {
    let unique = if ix.is_unique() { "UNIQUE " } else { "" };
    let schema = def.name.schema();
    let bare = def.name.name();
    let bare_ix = &ix.name;
    match &ix.kind {
        rizzdb_core::IndexKind::Ordered {
            keys,
            desc,
            predicate,
            ..
        } => {
            let cols = keys
                .iter()
                .enumerate()
                .map(|(i, k)| {
                    k.format_sql_key_item_with_enums(
                        def,
                        desc.get(i).copied().unwrap_or(false),
                        enums,
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let where_clause = match predicate {
                Some(pred) => format!(" WHERE {}", pred.format_sql_with_enums(def, enums)),
                None => String::new(),
            };
            format!(
                "CREATE {unique}INDEX {} ON {} USING btree ({cols}){where_clause}",
                rizzdb_sql::quote_sql_ident_if_needed(bare_ix),
                rizzdb_sql::quote_qualified_ident_if_needed(schema, bare),
            )
        }
        _ => {
            let cols = ix
                .columns()
                .iter()
                .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&def.columns[cid.index()].name))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "CREATE {unique}INDEX {} ON {} USING btree ({cols})",
                rizzdb_sql::quote_sql_ident_if_needed(bare_ix),
                rizzdb_sql::quote_qualified_ident_if_needed(schema, bare),
            )
        }
    }
}

pub(super) fn format_pk_constraintdef(def: &TableDef) -> String {
    let cols = def
        .primary_key
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("PRIMARY KEY ({cols})")
}

pub(super) fn format_unique_constraintdef(def: &TableDef, ix: &IndexDef) -> String {
    let cols = ix
        .columns()
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("UNIQUE ({cols})")
}

pub(super) fn format_fk_constraintdef(
    child_def: &TableDef,
    parent_def: Option<&TableDef>,
    fk: &rizzdb_core::ForeignKeyConstraint,
) -> String {
    let ccols = fk
        .columns
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&child_def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    let (pname, pcols) = match parent_def {
        Some(pdef) => {
            let target = if pdef.name.is_public() {
                rizzdb_sql::quote_sql_ident_if_needed(pdef.name.name())
            } else {
                rizzdb_sql::quote_qualified_ident_if_needed(pdef.name.schema(), pdef.name.name())
            };
            (
                target,
                fk.parent_columns
                    .iter()
                    .map(|cid| {
                        rizzdb_sql::quote_sql_ident_if_needed(&pdef.columns[cid.index()].name)
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        }
        None => ("unknown".to_owned(), String::new()),
    };
    let mut s = format!("FOREIGN KEY ({ccols}) REFERENCES {pname}({pcols})");
    if fk.on_update != ForeignKeyAction::NoAction {
        s.push_str(&format!(" ON UPDATE {}", fk_action_rule(fk.on_update)));
    }
    if fk.on_delete != ForeignKeyAction::NoAction {
        s.push_str(&format!(" ON DELETE {}", fk_action_rule(fk.on_delete)));
    }
    if !fk.validated {
        s.push_str(" NOT VALID");
    }
    s
}

/// Snapshot-scoped lookup tables for `pg_get_constraintdef`, `pg_get_indexdef`, `::regclass`,
/// `pg_table_is_visible`, `current_schema(s)`, `pg_get_serial_sequence`, and sequence functions
/// (docs/internals/sql-and-types.md).
pub(in crate::sql) struct CatalogFnSnapshot {
    constraint_defs: FxMap<i64, String>,
    index_defs: FxMap<i64, String>,
    index_cols: FxMap<i64, Vec<String>>,
    view_defs: FxMap<i64, String>,
    /// Live user-defined enum types: `(schema, local_name, base_oid, array_oid)`.
    enums: Vec<(String, String, i64, i64)>,
    /// Live user-defined enum definitions keyed by stable `EnumTypeId`.
    enum_defs: FxMap<rizzdb_core::EnumTypeId, std::sync::Arc<rizzdb_core::EnumDef>>,
    /// OID -> structured `(schema, bare_name)` for tables, views, sequences, and indexes.
    rel_schemas: FxMap<i64, rizzdb_core::ObjectName>,
    /// Live user schemas (excluding implicit `public`).
    schemas: Vec<String>,
    /// Session `search_path` list.
    search_path: Vec<String>,
    /// Effective read-only transaction mode of the active statement.
    read_only: bool,
    /// `(table_name, col_name)` -> sequence `ObjectName` for `pg_get_serial_sequence`.
    serial_sequences: FxMap<(rizzdb_core::ObjectName, String), rizzdb_core::ObjectName>,
    /// Live sequence names for name resolution.
    seq_keys: std::collections::BTreeSet<rizzdb_core::ObjectName>,
    /// `'static` handle to advance/set sequences against the transaction.
    seq_accessor: Option<rizzdb_txn::SequenceAccessor>,
    /// Shared per-session `currval`/`lastval` state.
    seq_state: std::sync::Arc<std::sync::Mutex<crate::budget::SessionSeqState>>,
    /// Persisted object comments keyed by `(objoid, classoid, objsubid)` (`docs/internals/mvcc-and-transactions.md`).
    descriptions: FxMap<(i64, i64, i64), String>,
}

impl Default for CatalogFnSnapshot {
    fn default() -> Self {
        Self {
            constraint_defs: FxMap::new(),
            index_defs: FxMap::new(),
            index_cols: FxMap::new(),
            view_defs: FxMap::new(),
            enums: Vec::new(),
            enum_defs: FxMap::new(),
            rel_schemas: FxMap::new(),
            schemas: Vec::new(),
            search_path: vec!["public".to_owned()],
            read_only: false,
            serial_sequences: FxMap::new(),
            seq_keys: std::collections::BTreeSet::new(),
            seq_accessor: None,
            // lock: leaf (held only to read/update per-session currval/lastval map)
            seq_state: std::sync::Arc::new(std::sync::Mutex::new(
                crate::budget::SessionSeqState::default(),
            )),
            descriptions: FxMap::new(),
        }
    }
}

impl CatalogFnSnapshot {
    /// The definitions, schemas, sequences, and session state of the catalog `reader` sees.
    pub(in crate::sql) fn of(reader: &(impl Reader + ?Sized)) -> Self {
        let tables = reader.live_tables();
        let views = reader.live_views();
        let sequences = reader.live_sequences();
        let schemas = reader.live_schemas();
        let by_id: FxMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
        let mut snap = CatalogFnSnapshot {
            schemas,
            seq_accessor: reader.sequence_accessor(),
            ..CatalogFnSnapshot::default()
        };
        let shared = reader.statement();
        snap.read_only = shared.get().is_read_only()
            || reader
                .as_txn()
                .is_some_and(rizzdb_txn::Txn::is_sequence_read_only);
        if let Some(stmt) = crate::Statement::of(&shared) {
            snap.search_path = stmt.search_path().to_vec();
            snap.seq_state = std::sync::Arc::clone(stmt.seq_state());
        }
        let enum_lookup = |id: rizzdb_core::EnumTypeId| reader.enum_def(id);
        let seq_by_id: FxMap<rizzdb_core::SequenceId, std::sync::Arc<rizzdb_core::SequenceDef>> =
            sequences
                .iter()
                .map(|s| (s.id, std::sync::Arc::clone(s)))
                .collect();
        let seq_lookup = |id: rizzdb_core::SequenceId| seq_by_id.get(&id).cloned();
        let deparse_ctx = rizzdb_core::CatalogDeparseCtx::new(&enum_lookup, &seq_lookup);
        for def in &tables {
            let oid = table_oid(def.id);
            snap.rel_schemas.insert(oid, def.name.clone());
            if def.has_primary_key() {
                snap.constraint_defs
                    .insert(pk_con_oid(def.id), format_pk_constraintdef(def));
            }
            for ix in reader.indexes_of(def.id) {
                let ix_oid = sec_index_oid(ix.id);
                snap.rel_schemas.insert(
                    ix_oid,
                    rizzdb_core::ObjectName::new(def.name.schema(), &ix.name),
                );
                snap.index_defs
                    .insert(ix_oid, format_sec_indexdef(def, &ix, &enum_lookup));
                let col_exprs: Vec<String> = match &ix.kind {
                    rizzdb_core::IndexKind::Ordered { keys, .. } => keys
                        .iter()
                        .map(|k| match k {
                            rizzdb_core::IndexKey::Column(cid) => {
                                def.columns[cid.index()].name.clone()
                            }
                            rizzdb_core::IndexKey::Expr { expr, .. } => {
                                expr.format_sql_with_enums(def, &enum_lookup)
                            }
                        })
                        .collect(),
                    _ => ix
                        .columns()
                        .iter()
                        .map(|cid| def.columns[cid.index()].name.clone())
                        .collect(),
                };
                snap.index_cols.insert(ix_oid, col_exprs);
                if ix.is_constraint_eligible_unique() && !ix.is_primary_key_of(def) {
                    snap.constraint_defs
                        .insert(uniq_con_oid(ix.id), format_unique_constraintdef(def, &ix));
                }
            }
            for (k, chk) in def.constraints.checks.iter().enumerate() {
                let rendered = chk.expr.format_sql_with_ctx(Some(def), deparse_ctx);
                let body = if chk.expr.has_outer_parens() {
                    rendered
                } else {
                    format!("({rendered})")
                };
                let def_str = if chk.validated {
                    format!("CHECK {body}")
                } else {
                    format!("CHECK {body} NOT VALID")
                };
                snap.constraint_defs
                    .insert(check_con_oid(def.id, k), def_str);
            }
            for (k, fk) in def.constraints.foreign_keys.iter().enumerate() {
                let pdef = by_id.get(&fk.parent_table).copied();
                snap.constraint_defs.insert(
                    fk_con_oid(def.id, k),
                    format_fk_constraintdef(def, pdef, fk),
                );
            }
        }
        for (i, vdef) in views.iter().enumerate() {
            let oid = view_oid(i);
            snap.rel_schemas.insert(oid, vdef.name.clone());
            snap.view_defs.insert(oid, vdef.sql.clone());
        }
        for edef in reader.live_enums() {
            let base_oid = i64::from(rizzdb_core::DataType::Enum(edef.id).pg_oid());
            let arr_oid = i64::from(
                rizzdb_core::DataType::Array(rizzdb_core::ArrayElemType::Enum(edef.id)).pg_oid(),
            );
            snap.enums.push((
                edef.schema_name().to_owned(),
                edef.local_name().to_owned(),
                base_oid,
                arr_oid,
            ));
            snap.enum_defs.insert(edef.id, edef);
        }
        for seq in &sequences {
            let oid = sequence_oid(&seq.name);
            snap.rel_schemas.insert(oid, seq.name.clone());
            snap.seq_keys.insert(seq.name.clone());
            let resolved_owner = if let Some((tid, cid)) = seq.owned_by_id {
                tables.iter().find(|t| t.id == tid).and_then(|t| {
                    t.live_columns()
                        .find(|(c, _)| *c == cid)
                        .map(|(_, col)| (t.name.clone(), col.name.clone()))
                })
            } else {
                seq.owned_by.clone()
            };
            if let Some((tbl, col)) = resolved_owner {
                snap.serial_sequences.insert((tbl, col), seq.name.clone());
            }
        }
        for (objoid, classoid, objsubid, desc) in super::description::pg_description_entries(reader)
        {
            snap.descriptions.insert((objoid, classoid, objsubid), desc);
        }
        snap
    }

    pub(in crate::sql) fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(in crate::sql) fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.enum_defs.get(&id).cloned()
    }

    pub(in crate::sql) fn constraintdef(&self, oid: i64) -> Option<String> {
        self.constraint_defs.get(&oid).cloned()
    }

    pub(in crate::sql) fn indexdef(&self, oid: i64) -> Option<String> {
        self.index_defs.get(&oid).cloned()
    }

    pub(in crate::sql) fn viewdef(&self, oid: i64) -> Option<String> {
        self.view_defs.get(&oid).cloned()
    }

    pub(in crate::sql) fn indexdef_col(&self, oid: i64, col_no: usize) -> Option<String> {
        self.index_cols
            .get(&oid)?
            .get(col_no.checked_sub(1)?)
            .cloned()
    }

    /// Resolves a PostgreSQL type name (built-in, array `T[]`/`_T`, or live `ENUM`) to its OID.
    pub(in crate::sql) fn regtype_oid(&self, name: &str) -> Option<i64> {
        let trimmed = name.trim();
        let (base_raw, want_array) = match trimmed.strip_suffix("[]") {
            Some(prefix) => (prefix.trim(), true),
            None => (trimmed, false),
        };
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(base_raw);
        let find_enum = |sch: &str, needle: &str| -> Option<i64> {
            // Prefer exact local-name match before `_`-prefixed array lookup so an enum
            // literally named `_status` is never shadowed by `status[]`.
            if let Some((_, _, base_oid, arr_oid)) = self
                .enums
                .iter()
                .find(|(esch, local, _, _)| esch == sch && local == needle)
            {
                return Some(if want_array { *arr_oid } else { *base_oid });
            }
            if !want_array
                && let Some(inner) = needle.strip_prefix('_')
                && let Some((_, _, _, arr_oid)) = self
                    .enums
                    .iter()
                    .find(|(esch, local, _, _)| esch == sch && local == inner)
            {
                return Some(*arr_oid);
            }
            None
        };
        if let Some(sch) = parsed.schema.as_deref() {
            if sch == "pg_catalog" {
                return builtin_regtype_oid_parts(&parsed.name, want_array);
            }
            return find_enum(sch, &parsed.name);
        }
        for sch in self.effective_search_path() {
            if let Some(oid) = find_enum(&sch, &parsed.name) {
                return Some(oid);
            }
        }
        builtin_regtype_oid_parts(&parsed.name, want_array)
    }

    /// Formats a PostgreSQL type OID as its `regtypeout` name.
    pub(in crate::sql) fn regtype(&self, oid: i64) -> Option<String> {
        if let Some(name) = builtin_regtype_name(oid) {
            return Some(name.to_owned());
        }
        for (esch, local, base_oid, arr_oid) in &self.enums {
            if oid == *base_oid || oid == *arr_oid {
                let quoted_local = rizzdb_sql::quote_sql_ident_if_needed(local);
                let visible = self.regtype_oid(&quoted_local) == Some(*base_oid);
                let mut out = if visible {
                    quoted_local
                } else {
                    rizzdb_sql::quote_qualified_ident_if_needed(esch, local)
                };
                if oid == *arr_oid {
                    out.push_str("[]");
                }
                return Some(out);
            }
        }
        None
    }

    pub(in crate::sql) fn obj_description(
        &self,
        oid: i64,
        catalog_name: Option<&str>,
    ) -> Option<String> {
        if let Some(cat) = catalog_name {
            let classoid = super::description::system_catalog_relname_oid(cat)?;
            return self.descriptions.get(&(oid, classoid, 0)).cloned();
        }
        self.descriptions
            .iter()
            .find(|((obj, _, sub), _)| *obj == oid && *sub == 0)
            .map(|(_, d)| d.clone())
    }

    pub(in crate::sql) fn col_description(&self, oid: i64, attnum: i64) -> Option<String> {
        if attnum < 0 {
            return None;
        }
        self.descriptions
            .get(&(oid, super::description::OID_CLASS_PG_CLASS, attnum))
            .cloned()
    }

    pub(in crate::sql) fn regclass(&self, oid: i64) -> Option<String> {
        if let Some(obj) = self.rel_schemas.get(&oid) {
            return Some(if self.is_rel_visible(oid) {
                rizzdb_sql::quote_sql_ident_if_needed(obj.name())
            } else {
                rizzdb_sql::quote_qualified_ident_if_needed(obj.schema(), obj.name())
            });
        }
        super::description::system_catalog_name(oid).map(str::to_owned)
    }

    fn schema_live(&self, schema: &str) -> bool {
        schema == "public"
            || schema == "pg_catalog"
            || schema == "information_schema"
            || self.schemas.iter().any(|s| s == schema)
    }

    /// Effective existing schemas in `search_path` order.
    pub(in crate::sql) fn effective_search_path(&self) -> Vec<String> {
        let mut out = Vec::new();
        for entry in &self.search_path {
            let resolved = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if self.schema_live(resolved) {
                let s = resolved.to_owned();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        out
    }

    pub(in crate::sql) fn current_schema(&self) -> Option<String> {
        self.effective_search_path().into_iter().next()
    }

    pub(in crate::sql) fn current_schemas(&self, include_implicit: bool) -> Vec<String> {
        let mut out = Vec::new();
        if include_implicit {
            out.push("pg_catalog".to_owned());
        }
        for s in self.effective_search_path() {
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    pub(in crate::sql) fn namespace_oid_of(&self, name: &str) -> Option<i64> {
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(name);
        if parsed.schema.is_some() {
            return None;
        }
        if self.schema_live(&parsed.name) {
            Some(namespace_oid(&parsed.name))
        } else {
            None
        }
    }

    /// PostgreSQL `pg_table_is_visible(oid)` semantics: `true` iff the relation's schema is in
    /// the effective `search_path` and no earlier schema in `search_path` has a relation with
    /// the same bare name.
    pub(in crate::sql) fn is_rel_visible(&self, oid: i64) -> bool {
        let Some(rel_obj) = self.rel_schemas.get(&oid) else {
            return true;
        };
        for sch in self.effective_search_path() {
            if sch == rel_obj.schema() {
                return true;
            }
            let shadowed = self
                .rel_schemas
                .values()
                .any(|o| o.schema() == sch && o.name() == rel_obj.name());
            if shadowed {
                return false;
            }
        }
        false
    }

    /// The OID of the relation `name` (optionally schema-qualified or quoted) names.
    pub(in crate::sql) fn regclass_oid(&self, name: &str) -> Option<i64> {
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(name);
        if let Some(sch) = parsed.schema.as_deref() {
            if sch == "pg_catalog" {
                return super::description::system_catalog_oid(&parsed.name);
            }
            let target = rizzdb_core::ObjectName::new(sch, &parsed.name);
            return self
                .rel_schemas
                .iter()
                .find(|(_, o)| **o == target)
                .map(|(k, _)| *k);
        }
        for sch in self.effective_search_path() {
            let target = rizzdb_core::ObjectName::new(&sch, &parsed.name);
            if let Some((oid, _)) = self.rel_schemas.iter().find(|(_, o)| **o == target) {
                return Some(*oid);
            }
        }
        super::description::system_catalog_oid(&parsed.name)
    }

    /// Resolves a sequence OID (from `'seq'::regclass`) directly to its canonical [`rizzdb_core::ObjectName`].
    pub(in crate::sql) fn sequence_key_by_oid(&self, oid: i64) -> Option<rizzdb_core::ObjectName> {
        let obj = self.rel_schemas.get(&oid)?;
        self.seq_keys.contains(obj).then(|| obj.clone())
    }

    /// Resolves a sequence name (qualified or via `search_path`) to its canonical [`rizzdb_core::ObjectName`].
    pub(in crate::sql) fn resolve_sequence_key(
        &self,
        raw: &str,
    ) -> Option<rizzdb_core::ObjectName> {
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(raw);
        if let Some(sch) = parsed.schema {
            let key = rizzdb_core::ObjectName::new(sch, parsed.name);
            return self.seq_keys.contains(&key).then_some(key);
        }
        for sch in self.effective_search_path() {
            let key = rizzdb_core::ObjectName::new(sch, &parsed.name);
            if self.seq_keys.contains(&key) {
                return Some(key);
            }
        }
        None
    }

    /// Implements `pg_get_serial_sequence(table_name, column_name)`.
    pub(in crate::sql) fn serial_sequence(&self, table_raw: &str, col_raw: &str) -> Option<String> {
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(table_raw);
        let col = col_raw.to_owned();
        let try_tbl = |tbl_key: rizzdb_core::ObjectName| -> Option<String> {
            let seq_key = self.serial_sequences.get(&(tbl_key, col.clone()))?;
            Some(rizzdb_sql::quote_qualified_ident_if_needed(
                seq_key.schema(),
                seq_key.name(),
            ))
        };
        if let Some(sch) = parsed.schema {
            return try_tbl(rizzdb_core::ObjectName::new(sch, parsed.name));
        }
        for sch in self.effective_search_path() {
            if let Some(found) = try_tbl(rizzdb_core::ObjectName::new(sch, &parsed.name)) {
                return Some(found);
            }
        }
        None
    }

    pub(in crate::sql) fn seq_accessor(&self) -> Option<&rizzdb_txn::SequenceAccessor> {
        self.seq_accessor.as_ref()
    }

    pub(in crate::sql) fn seq_state(
        &self,
    ) -> &std::sync::Arc<std::sync::Mutex<crate::budget::SessionSeqState>> {
        &self.seq_state
    }
}

/// Normalizes a built-in PostgreSQL type name with an optional parenthesized typmod (e.g.,
/// `varchar(10)`, `numeric(10, 2)`, `timestamp(6) with time zone`, `time(3) without time zone`)
/// into its canonical typmod-free lowercase type name, validating typmod placement, arity, and
/// PostgreSQL bounds (`42704` when malformed or out of range).
fn normalize_builtin_typmod(bare_lower: &str) -> Option<std::borrow::Cow<'_, str>> {
    let Some(open) = bare_lower.find('(') else {
        return Some(std::borrow::Cow::Borrowed(bare_lower));
    };
    let close = bare_lower[open + 1..].find(')').map(|i| open + 1 + i)?;
    let prefix = bare_lower[..open].trim_end();
    let inside = bare_lower[open + 1..close].trim();
    let suffix = bare_lower[close + 1..].trim();
    if suffix.contains('(') || suffix.contains(')') {
        return None;
    }

    // Parse 1 or 2 integer typmod arguments (comma-separated, optional leading sign on scale).
    let mut args = Vec::with_capacity(2);
    for raw in inside.split(',') {
        let tok = raw.trim();
        if tok.is_empty() {
            return None;
        }
        let val = tok.parse::<i64>().ok()?;
        args.push(val);
        if args.len() > 2 {
            return None;
        }
    }

    // Temporal types with trailing `with[out] time zone` place `(p)` directly after `timestamp`
    // or `time` (e.g. `timestamp(6) with time zone`), never after `time zone`.
    if !suffix.is_empty() {
        let norm_suffix: String = suffix.split_whitespace().collect::<Vec<_>>().join(" ");
        let canonical = match (prefix, norm_suffix.as_str()) {
            ("timestamp", "with time zone") => "timestamp with time zone",
            ("timestamp", "without time zone") => "timestamp without time zone",
            ("time", "without time zone") => "time without time zone",
            _ => return None,
        };
        return match args.as_slice() {
            [p] if (0..=6).contains(p) => Some(std::borrow::Cow::Borrowed(canonical)),
            _ => None,
        };
    }

    match prefix {
        "varchar" | "character varying" | "char" | "character" | "bpchar" => {
            match args.as_slice() {
                [len] if (1..=10_485_760).contains(len) => Some(std::borrow::Cow::Borrowed(prefix)),
                _ => None,
            }
        }
        "numeric" | "decimal" => match args.as_slice() {
            [p] if (1..=1000).contains(p) => Some(std::borrow::Cow::Borrowed(prefix)),
            [p, s] if (1..=1000).contains(p) && (-1000..=1000).contains(s) => {
                Some(std::borrow::Cow::Borrowed(prefix))
            }
            _ => None,
        },
        "time" | "timestamp" | "timestamptz" | "interval" => match args.as_slice() {
            [p] if (0..=6).contains(p) => Some(std::borrow::Cow::Borrowed(prefix)),
            _ => None,
        },
        _ => None,
    }
}

/// Resolves a built-in PostgreSQL type name (including `[]`, `_`, typmods, and `pg_catalog.`
/// qualification) to its OID when no catalog snapshot is available.
pub(in crate::sql) fn builtin_regtype_oid(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let (base_raw, want_array) = match trimmed.strip_suffix("[]") {
        Some(prefix) => (prefix.trim(), true),
        None => (trimmed, false),
    };
    let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(base_raw);
    if let Some(sch) = parsed.schema.as_deref()
        && !sch.eq_ignore_ascii_case("pg_catalog")
    {
        return None;
    }
    builtin_regtype_oid_parts(&parsed.name, want_array)
}

/// Resolves a parsed built-in PostgreSQL type `(bare, want_array)` to its OID.
fn builtin_regtype_oid_parts(bare: &str, want_array: bool) -> Option<i64> {
    let lower_owned = bare.trim().to_ascii_lowercase();
    let lower = normalize_builtin_typmod(&lower_owned)?;
    let lower = lower.as_ref();
    if want_array {
        return match lower {
            "bool" | "boolean" => Some(1000),
            "bytea" => Some(1001),
            "name" => Some(1003),
            "int2" | "smallint" => Some(1005),
            "int4" | "int" | "integer" => Some(1007),
            "text" => Some(1009),
            "bpchar" | "char" | "character" => Some(1014),
            "varchar" | "character varying" => Some(1015),
            "int8" | "bigint" => Some(1016),
            "float4" | "real" => Some(1021),
            "float8" | "double precision" => Some(1022),
            "oid" => Some(1028),
            "json" => Some(199),
            "timestamp" | "timestamp without time zone" => Some(1115),
            "date" => Some(1182),
            "time" | "time without time zone" => Some(1183),
            "timestamptz" | "timestamp with time zone" => Some(1185),
            "interval" => Some(1187),
            "numeric" | "decimal" => Some(1231),
            "regclass" => Some(2210),
            "regtype" => Some(2211),
            "uuid" => Some(2951),
            "jsonb" => Some(3807),
            _ => None,
        };
    }
    match lower {
        "bool" | "boolean" => Some(16),
        "bytea" => Some(17),
        "name" => Some(19),
        "int8" | "bigint" => Some(20),
        "int2" | "smallint" => Some(21),
        "int4" | "int" | "integer" => Some(23),
        "text" => Some(25),
        "oid" => Some(26),
        "json" => Some(114),
        "float4" | "real" => Some(700),
        "float8" | "double precision" => Some(701),
        "bpchar" | "char" | "character" => Some(1042),
        "varchar" | "character varying" => Some(1043),
        "date" => Some(1082),
        "time" | "time without time zone" => Some(1083),
        "timestamp" | "timestamp without time zone" => Some(1114),
        "timestamptz" | "timestamp with time zone" => Some(1184),
        "interval" => Some(1186),
        "numeric" | "decimal" => Some(1700),
        "regclass" => Some(2205),
        "regtype" => Some(2206),
        "uuid" => Some(2950),
        "jsonb" => Some(3802),
        "_json" => Some(199),
        "_bool" => Some(1000),
        "_bytea" => Some(1001),
        "_name" => Some(1003),
        "_int2" => Some(1005),
        "_int4" => Some(1007),
        "_text" => Some(1009),
        "_bpchar" => Some(1014),
        "_varchar" => Some(1015),
        "_int8" => Some(1016),
        "_float4" => Some(1021),
        "_float8" => Some(1022),
        "_oid" => Some(1028),
        "_timestamp" => Some(1115),
        "_date" => Some(1182),
        "_time" => Some(1183),
        "_timestamptz" => Some(1185),
        "_interval" => Some(1187),
        "_numeric" => Some(1231),
        "_regclass" => Some(2210),
        "_regtype" => Some(2211),
        "_uuid" => Some(2951),
        "_jsonb" => Some(3807),
        _ => None,
    }
}

/// Formats a built-in PostgreSQL type OID as its canonical `regtype` display string.
pub(in crate::sql) fn builtin_regtype_name(oid: i64) -> Option<&'static str> {
    match oid {
        16 => Some("boolean"),
        17 => Some("bytea"),
        19 => Some("name"),
        20 => Some("bigint"),
        21 => Some("smallint"),
        23 => Some("integer"),
        25 => Some("text"),
        26 => Some("oid"),
        114 => Some("json"),
        199 => Some("json[]"),
        700 => Some("real"),
        701 => Some("double precision"),
        1000 => Some("boolean[]"),
        1001 => Some("bytea[]"),
        1003 => Some("name[]"),
        1005 => Some("smallint[]"),
        1007 => Some("integer[]"),
        1009 => Some("text[]"),
        1014 => Some("character[]"),
        1015 => Some("character varying[]"),
        1016 => Some("bigint[]"),
        1021 => Some("real[]"),
        1022 => Some("double precision[]"),
        1028 => Some("oid[]"),
        1042 => Some("character"),
        1043 => Some("character varying"),
        1082 => Some("date"),
        1083 => Some("time without time zone"),
        1114 => Some("timestamp without time zone"),
        1115 => Some("timestamp without time zone[]"),
        1182 => Some("date[]"),
        1183 => Some("time without time zone[]"),
        1184 => Some("timestamp with time zone"),
        1185 => Some("timestamp with time zone[]"),
        1186 => Some("interval"),
        1187 => Some("interval[]"),
        1231 => Some("numeric[]"),
        1700 => Some("numeric"),
        2205 => Some("regclass"),
        2206 => Some("regtype"),
        2210 => Some("regclass[]"),
        2211 => Some("regtype[]"),
        2950 => Some("uuid"),
        2951 => Some("uuid[]"),
        3802 => Some("jsonb"),
        3807 => Some("jsonb[]"),
        _ => None,
    }
}
