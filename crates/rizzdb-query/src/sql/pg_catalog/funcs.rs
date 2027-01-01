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
    let (schema, bare) = rizzdb_core::split_schema_name(&def.name);
    let bare_ix = super::bare_index_name(schema, &ix.name);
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
            let (pschema, pbare) = rizzdb_core::split_schema_name(&pdef.name);
            let target = if pschema.eq_ignore_ascii_case("public") {
                rizzdb_sql::quote_sql_ident_if_needed(pbare)
            } else {
                rizzdb_sql::quote_qualified_ident_if_needed(pschema, pbare)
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
    /// Live user-defined enum types: `(schema_lower, local_name, base_oid, array_oid)`.
    enums: Vec<(String, String, i64, i64)>,
    /// Live user-defined enum definitions keyed by stable `EnumTypeId`.
    enum_defs: FxMap<rizzdb_core::EnumTypeId, std::sync::Arc<rizzdb_core::EnumDef>>,
    /// OID -> `(schema_lower, bare_name)` for tables, views, sequences, and indexes (exact bare case).
    rel_schemas: FxMap<i64, (String, String)>,
    /// Live user schemas (excluding implicit `public`).
    schemas: Vec<String>,
    /// Session `search_path` list.
    search_path: Vec<String>,
    /// Effective read-only transaction mode of the active statement.
    read_only: bool,
    /// `(table_key_lower, col_lower)` -> canonical sequence key for `pg_get_serial_sequence`.
    serial_sequences: FxMap<(String, String), String>,
    /// Live sequence keys (lowercased) for name resolution.
    seq_keys: std::collections::BTreeSet<String>,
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
        for def in &tables {
            let oid = table_oid(def.id);
            let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
            snap.rel_schemas
                .insert(oid, (sch.to_ascii_lowercase(), bare.to_owned()));
            if def.has_primary_key() {
                snap.constraint_defs
                    .insert(pk_con_oid(def.id), format_pk_constraintdef(def));
            }
            for ix in reader.indexes_of(def.id) {
                let ix_oid = sec_index_oid(ix.id);
                let bare_ix = super::bare_index_name(sch, &ix.name);
                snap.rel_schemas
                    .insert(ix_oid, (sch.to_ascii_lowercase(), bare_ix.to_owned()));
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
                let def_str = if chk.validated {
                    format!("CHECK ({})", chk.expr)
                } else {
                    format!("CHECK ({}) NOT VALID", chk.expr)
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
            let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
            snap.rel_schemas
                .insert(oid, (sch.to_ascii_lowercase(), bare.to_owned()));
            snap.view_defs.insert(oid, vdef.sql.clone());
        }
        for edef in reader.live_enums() {
            let base_oid = i64::from(rizzdb_core::DataType::Enum(edef.id).pg_oid());
            let arr_oid = i64::from(
                rizzdb_core::DataType::Array(rizzdb_core::ArrayElemType::Enum(edef.id)).pg_oid(),
            );
            snap.enums.push((
                edef.schema_name().to_ascii_lowercase(),
                edef.local_name().to_owned(),
                base_oid,
                arr_oid,
            ));
            snap.enum_defs.insert(edef.id, edef);
        }
        for seq in &sequences {
            let oid = sequence_oid(&seq.name);
            let (sch, bare) = rizzdb_core::split_schema_name(&seq.name);
            snap.rel_schemas
                .insert(oid, (sch.to_ascii_lowercase(), bare.to_owned()));
            snap.seq_keys.insert(seq.name.to_ascii_lowercase());
            let resolved_owner = if let Some((tid, cid)) = seq.owned_by_id {
                tables.iter().find(|t| t.id == tid).and_then(|t| {
                    t.live_columns()
                        .find(|(c, _)| *c == cid)
                        .map(|(_, col)| (t.name.as_str(), col.name.as_str()))
                })
            } else {
                seq.owned_by.as_ref().map(|(t, c)| (t.as_str(), c.as_str()))
            };
            if let Some((tbl, col)) = resolved_owner {
                snap.serial_sequences.insert(
                    (tbl.to_ascii_lowercase(), col.to_ascii_lowercase()),
                    seq.name.clone(),
                );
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
        let (schema_opt, bare) = Self::parse_pg_regname(base_raw);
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
        if let Some(sch) = schema_opt {
            if sch.eq_ignore_ascii_case("pg_catalog") {
                return builtin_regtype_oid_parts(&bare, want_array);
            }
            let sch_lower = sch.to_ascii_lowercase();
            return find_enum(&sch_lower, &bare);
        }
        for sch in self.effective_search_path() {
            if let Some(oid) = find_enum(&sch, &bare) {
                return Some(oid);
            }
        }
        builtin_regtype_oid_parts(&bare, want_array)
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
        if let Some((sch, bare)) = self.rel_schemas.get(&oid) {
            return Some(if self.is_rel_visible(oid) {
                rizzdb_sql::quote_sql_ident_if_needed(bare)
            } else {
                rizzdb_sql::quote_qualified_ident_if_needed(sch, bare)
            });
        }
        super::description::system_catalog_name(oid).map(str::to_owned)
    }

    fn schema_live(&self, schema: &str) -> bool {
        let lower = schema.to_ascii_lowercase();
        lower == "public"
            || lower == "pg_catalog"
            || lower == "information_schema"
            || self.schemas.iter().any(|s| s.eq_ignore_ascii_case(&lower))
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
                let lower = resolved.to_ascii_lowercase();
                if !out.contains(&lower) {
                    out.push(lower);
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
        let lower = name.trim().trim_matches('"').to_ascii_lowercase();
        if self.schema_live(&lower) {
            Some(namespace_oid(&lower))
        } else {
            None
        }
    }

    /// PostgreSQL `pg_table_is_visible(oid)` semantics: `true` iff the relation's schema is in
    /// the effective `search_path` and no earlier schema in `search_path` has a relation with
    /// the same bare name.
    pub(in crate::sql) fn is_rel_visible(&self, oid: i64) -> bool {
        let Some((rel_schema, bare_name)) = self.rel_schemas.get(&oid) else {
            return true;
        };
        for sch in self.effective_search_path() {
            if sch == *rel_schema {
                return true;
            }
            let shadowed = self
                .rel_schemas
                .values()
                .any(|(s, n)| s == &sch && n == bare_name);
            if shadowed {
                return false;
            }
        }
        false
    }

    /// Parses a PostgreSQL object name string (`"s"."t"`, `s.t`, `"t"`, `t`) into
    /// `(optional_schema, object_name)`.
    fn parse_pg_regname(raw: &str) -> (Option<String>, String) {
        let trimmed = raw.trim();
        let mut parts = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        let mut was_quoted = false;
        let mut chars = trimmed.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_quotes {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        let _ = chars.next();
                        cur.push('"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    cur.push(ch);
                }
            } else if ch == '"' {
                in_quotes = true;
                was_quoted = true;
            } else if ch == '.' {
                let piece = if was_quoted {
                    cur.clone()
                } else {
                    cur.trim().to_ascii_lowercase()
                };
                parts.push(piece);
                cur.clear();
                was_quoted = false;
            } else {
                cur.push(ch);
            }
        }
        let last = if was_quoted {
            cur
        } else {
            cur.trim().to_ascii_lowercase()
        };
        parts.push(last);
        if parts.len() >= 2 {
            (Some(parts[0].clone()), parts[1].clone())
        } else {
            (None, parts.into_iter().next().unwrap_or_default())
        }
    }

    /// The OID of the relation `name` (optionally schema-qualified or quoted) names.
    pub(in crate::sql) fn regclass_oid(&self, name: &str) -> Option<i64> {
        let (schema_opt, bare) = Self::parse_pg_regname(name);
        if let Some(sch) = schema_opt {
            if sch.eq_ignore_ascii_case("pg_catalog") {
                return super::description::system_catalog_oid(&bare);
            }
            let sch_lower = sch.to_ascii_lowercase();
            return self
                .rel_schemas
                .iter()
                .find(|(_, (s, n))| *s == sch_lower && *n == bare)
                .map(|(k, _)| *k);
        }
        for sch in self.effective_search_path() {
            if let Some((oid, _)) = self
                .rel_schemas
                .iter()
                .find(|(_, (s, n))| *s == sch && *n == bare)
            {
                return Some(*oid);
            }
        }
        super::description::system_catalog_oid(&bare)
    }

    /// Resolves a sequence OID (from `'seq'::regclass`) directly to its canonical catalog key.
    pub(in crate::sql) fn sequence_key_by_oid(&self, oid: i64) -> Option<String> {
        let (sch, bare) = self.rel_schemas.get(&oid)?;
        let key = rizzdb_core::make_schema_key(sch, bare).to_ascii_lowercase();
        self.seq_keys.contains(&key).then_some(key)
    }

    /// Resolves a sequence name (qualified or via `search_path`) to its canonical catalog key.
    pub(in crate::sql) fn resolve_sequence_key(&self, raw: &str) -> Option<String> {
        let (schema_opt, bare) = Self::parse_pg_regname(raw);
        if let Some(sch) = schema_opt {
            let key = rizzdb_core::make_schema_key(&sch, &bare).to_ascii_lowercase();
            return self.seq_keys.contains(&key).then_some(key);
        }
        for sch in self.effective_search_path() {
            let key = rizzdb_core::make_schema_key(&sch, &bare).to_ascii_lowercase();
            if self.seq_keys.contains(&key) {
                return Some(key);
            }
        }
        None
    }

    /// Implements `pg_get_serial_sequence(table_name, column_name)`.
    pub(in crate::sql) fn serial_sequence(&self, table_raw: &str, col_raw: &str) -> Option<String> {
        let (schema_opt, bare) = Self::parse_pg_regname(table_raw);
        let col = col_raw.trim().trim_matches('"').to_ascii_lowercase();
        let try_tbl = |tbl_key: &str| -> Option<String> {
            let seq_key = self
                .serial_sequences
                .get(&(tbl_key.to_ascii_lowercase(), col.clone()))?;
            let (sch, name) = rizzdb_core::split_schema_name(seq_key);
            Some(format!("{sch}.{name}"))
        };
        if let Some(sch) = schema_opt {
            return try_tbl(&rizzdb_core::make_schema_key(&sch, &bare));
        }
        for sch in self.effective_search_path() {
            if let Some(found) = try_tbl(&rizzdb_core::make_schema_key(&sch, &bare)) {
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

/// Strips a trailing parenthesized type modifier (e.g., `(10)` or `(10, 2)`) from built-in
/// type names that accept typmods in PostgreSQL (`varchar`, `numeric`, `char`, `timestamp`, etc.).
fn strip_builtin_typmod(bare_lower: &str) -> &str {
    let Some(open) = bare_lower.find('(') else {
        return bare_lower;
    };
    if !bare_lower.ends_with(')') {
        return bare_lower;
    }
    let inside = bare_lower[open + 1..bare_lower.len() - 1].trim();
    if inside.is_empty()
        || !inside.bytes().any(|b| b.is_ascii_digit())
        || !inside
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b',' || b.is_ascii_whitespace())
    {
        return bare_lower;
    }
    let base = bare_lower[..open].trim_end();
    if matches!(
        base,
        "varchar"
            | "character varying"
            | "char"
            | "character"
            | "bpchar"
            | "numeric"
            | "decimal"
            | "time"
            | "time without time zone"
            | "timestamp"
            | "timestamp without time zone"
            | "timestamptz"
            | "timestamp with time zone"
            | "interval"
    ) {
        base
    } else {
        bare_lower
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
    let (schema_opt, bare) = CatalogFnSnapshot::parse_pg_regname(base_raw);
    if let Some(sch) = schema_opt
        && !sch.eq_ignore_ascii_case("pg_catalog")
    {
        return None;
    }
    builtin_regtype_oid_parts(&bare, want_array)
}

/// Resolves a parsed built-in PostgreSQL type `(bare, want_array)` to its OID.
fn builtin_regtype_oid_parts(bare: &str, want_array: bool) -> Option<i64> {
    let lower_owned = bare.trim().to_ascii_lowercase();
    let lower = strip_builtin_typmod(&lower_owned);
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
