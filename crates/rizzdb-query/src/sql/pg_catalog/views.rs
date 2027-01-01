//! Virtual `pg_catalog` and `information_schema` row and batch materializers.

use rizzdb_core::FxMap;

use rizzdb_core::{Batch, Column, ColumnId, DataType, Result, RowId, TableDef, TableId, Value};
use rizzdb_exec::fk_display_name;

use crate::reader::Reader;

use super::funcs::{
    attnum_of, format_sec_indexdef, int2_array_val, int2_vector_val, int64_vector_val,
};
use super::reader::CatalogReader;
use super::{
    CatalogView, OID_AM_BTREE, OID_AM_HEAP, OID_COLLATION_DEFAULT, OID_DB_RIZZDB,
    OID_NS_INFO_SCHEMA, OID_NS_PG_CATALOG, OID_NS_PUBLIC, OID_ROLE_RIZZDB, OID_TS_DEFAULT,
    OID_TS_GLOBAL, attrdef_oid, check_con_oid, fk_action_code, fk_action_rule, fk_con_oid,
    namespace_oid, pk_con_oid, sec_index_oid, sequence_oid, table_oid, uniq_con_oid, view_oid,
};

impl<R: Reader> CatalogReader<'_, R> {
    pub(super) fn materialize_rows(&self, view: CatalogView) -> Result<Vec<Vec<Value>>> {
        let stmt = self.inner.statement();
        stmt.check_cancel()?;
        let tables = self.inner.live_tables();
        let views = self.inner.live_views();
        let schemas = self.inner.live_schemas();
        let sequences = self.inner.live_sequences();
        Ok(match view {
            CatalogView::PgNamespace => {
                let mut rows = vec![
                    vec![
                        Value::Int64(OID_NS_PG_CATALOG),
                        Value::text("pg_catalog"),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ],
                    vec![
                        Value::Int64(OID_NS_PUBLIC),
                        Value::text("public"),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ],
                    vec![
                        Value::Int64(OID_NS_INFO_SCHEMA),
                        Value::text("information_schema"),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ],
                ];
                for s in &schemas {
                    rows.push(vec![
                        Value::Int64(namespace_oid(s)),
                        Value::text(s),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ]);
                }
                rows
            }
            CatalogView::PgAm => vec![
                vec![
                    Value::Int64(OID_AM_HEAP),
                    Value::text("heap"),
                    Value::text("t"),
                ],
                vec![
                    Value::Int64(OID_AM_BTREE),
                    Value::text("btree"),
                    Value::text("i"),
                ],
            ],
            CatalogView::PgCollation => vec![vec![
                Value::Int64(OID_COLLATION_DEFAULT),
                Value::text("default"),
                Value::Int64(OID_NS_PG_CATALOG),
            ]],
            CatalogView::PgTablespace => vec![
                vec![
                    Value::Int64(OID_TS_DEFAULT),
                    Value::text("pg_default"),
                    Value::Int64(OID_ROLE_RIZZDB),
                ],
                vec![
                    Value::Int64(OID_TS_GLOBAL),
                    Value::text("pg_global"),
                    Value::Int64(OID_ROLE_RIZZDB),
                ],
            ],
            CatalogView::PgRoles => vec![vec![
                Value::Int64(OID_ROLE_RIZZDB),
                Value::text("rizzdb"),
                Value::Bool(true),
                Value::Bool(true),
            ]],
            CatalogView::PgUser => vec![vec![
                Value::text("rizzdb"),
                Value::Int64(OID_ROLE_RIZZDB),
                Value::Bool(true),
            ]],
            CatalogView::PgDatabase => vec![vec![
                Value::Int64(OID_DB_RIZZDB),
                Value::text("rizzdb"),
                Value::Int64(OID_ROLE_RIZZDB),
                Value::Int64(6),
                Value::text("C.UTF-8"),
                Value::text("C.UTF-8"),
                Value::Bool(false),
                Value::Bool(true),
            ]],
            CatalogView::PgType => pg_type_rows(&self.inner.live_enums()),
            CatalogView::PgClass => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    let ns_oid = namespace_oid(sch);
                    let natts = def.live_columns().count() as i64;
                    let nchecks = def.constraints.checks.len() as i64;
                    let has_fks = !def.constraints.foreign_keys.is_empty()
                        || tables.iter().any(|other| {
                            other
                                .constraints
                                .foreign_keys
                                .iter()
                                .any(|fk| fk.parent_table == def.id)
                        });
                    let est = self.inner.table_rows_estimate(def.id).unwrap_or(0) as f64;
                    // Table entry (`relkind = 'r'`).
                    rows.push(vec![
                        Value::Int64(table_oid(def.id)),
                        Value::text(bare),
                        Value::Int64(ns_oid),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Int64(OID_AM_HEAP),
                        Value::Int64(table_oid(def.id)),
                        Value::Int64(0),
                        Value::Int64(1),
                        Value::float(est),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(true),
                        Value::Bool(false),
                        Value::text("p"),
                        Value::text("r"),
                        Value::Int64(natts),
                        Value::Int64(nchecks),
                        Value::Bool(false),
                        Value::Bool(has_fks),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::text("d"),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                    ]);
                    // Index entries (`relkind = 'i'`), including the primary-key index.
                    for ix in self.inner.indexes_of(def.id) {
                        let natts = match &ix.kind {
                            rizzdb_core::IndexKind::Ordered { keys, .. } => keys.len(),
                            _ => ix.columns().len(),
                        } as i64;
                        rows.push(pg_class_index_row(
                            sec_index_oid(ix.id),
                            &ix.name,
                            ns_oid,
                            natts,
                            est,
                        ));
                    }
                }
                for (i, vdef) in views.iter().enumerate() {
                    let (sch, bare) = (vdef.name.schema(), vdef.name.name());
                    let oid = view_oid(i);
                    rows.push(vec![
                        Value::Int64(oid),
                        Value::text(bare),
                        Value::Int64(namespace_oid(sch)),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::float(0.0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::text("p"),
                        Value::text("v"),
                        Value::Int64(vdef.columns.len() as i64),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::text("n"),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                    ]);
                }
                for seq in &sequences {
                    let (sch, bare) = (seq.name.schema(), seq.name.name());
                    let oid = sequence_oid(&seq.name);
                    rows.push(vec![
                        Value::Int64(oid),
                        Value::text(bare),
                        Value::Int64(namespace_oid(sch)),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(1),
                        Value::float(1.0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::text("p"),
                        Value::text("S"),
                        Value::Int64(3),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::text("n"),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                    ]);
                }
                rows
            }
            CatalogView::PgAttribute => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let attnum = (pos as i64) + 1;
                        let identity_code = sequences
                            .iter()
                            .find_map(|seq| {
                                seq.is_owned_by(def.id, cid, &def.name, &col.name)
                                    .then_some(seq.identity?)
                            })
                            .map_or("", rizzdb_core::IdentityKind::pg_code);
                        let has_def = identity_code.is_empty()
                            && (def.constraints.default_exprs.contains_key(&cid)
                                || def.insert_default_fallback(cid) != &Value::Null);
                        let dt = col.data_type;
                        rows.push(vec![
                            Value::Int64(relid),
                            Value::text(&col.name),
                            Value::Int64(i64::from(dt.pg_oid())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_type_size())),
                            Value::Int64(attnum),
                            Value::Int64(i64::from(dt.is_array())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_typmod())),
                            Value::Bool(dt.pg_byval()),
                            Value::text(dt.pg_storage_code()),
                            Value::text(dt.pg_align_code()),
                            Value::Bool(!col.nullable),
                            Value::Bool(has_def),
                            Value::Bool(false),
                            Value::text(identity_code),
                            Value::text(""),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Int64(if dt == DataType::Text {
                                OID_COLLATION_DEFAULT
                            } else {
                                0
                            }),
                        ]);
                    }
                }
                for (i, vdef) in views.iter().enumerate() {
                    let relid = view_oid(i);
                    for (pos, (col_name, dt)) in vdef.columns.iter().enumerate() {
                        let attnum = (pos as i64) + 1;
                        rows.push(vec![
                            Value::Int64(relid),
                            Value::text(col_name),
                            Value::Int64(i64::from(dt.pg_oid())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_type_size())),
                            Value::Int64(attnum),
                            Value::Int64(i64::from(dt.is_array())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_typmod())),
                            Value::Bool(dt.pg_byval()),
                            Value::text(dt.pg_storage_code()),
                            Value::text(dt.pg_align_code()),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::text(""),
                            Value::text(""),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Int64(if *dt == DataType::Text {
                                OID_COLLATION_DEFAULT
                            } else {
                                0
                            }),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgIndex => {
                let enum_lookup = |id: rizzdb_core::EnumTypeId| self.inner.enum_def(id);
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    for ix in self.inner.indexes_of(def.id) {
                        let (attnums, indoptions, indexprs, indpred) = match &ix.kind {
                            rizzdb_core::IndexKind::Ordered {
                                keys,
                                desc,
                                predicate,
                                ..
                            } => {
                                let attnums: Vec<i64> = keys
                                    .iter()
                                    .map(|k| match k {
                                        rizzdb_core::IndexKey::Column(c) => attnum_of(def, *c),
                                        rizzdb_core::IndexKey::Expr { .. } => 0,
                                    })
                                    .collect();
                                // RizzDB `DESC` keys sort NULLs first (matching PG default `DESC`),
                                // so emit `INDOPTION_DESC | INDOPTION_NULLS_FIRST` (`0x0003`).
                                let indoptions: Vec<i64> = (0..keys.len())
                                    .map(|i| {
                                        if desc.get(i).copied().unwrap_or(false) {
                                            3
                                        } else {
                                            0
                                        }
                                    })
                                    .collect();
                                let exprs: Vec<String> = keys
                                    .iter()
                                    .filter_map(|k| match k {
                                        rizzdb_core::IndexKey::Column(_) => None,
                                        rizzdb_core::IndexKey::Expr { expr, .. } => {
                                            Some(expr.format_sql_with_enums(def, &enum_lookup))
                                        }
                                    })
                                    .collect();
                                let indexprs = (!exprs.is_empty()).then(|| exprs.join(", "));
                                let indpred = predicate
                                    .as_ref()
                                    .map(|p| p.format_sql_with_enums(def, &enum_lookup));
                                (attnums, indoptions, indexprs, indpred)
                            }
                            _ => {
                                let attnums: Vec<i64> =
                                    ix.columns().iter().map(|&c| attnum_of(def, c)).collect();
                                let indoptions = vec![0i64; attnums.len()];
                                (attnums, indoptions, None, None)
                            }
                        };
                        rows.push(pg_index_row(
                            sec_index_oid(ix.id),
                            relid,
                            &attnums,
                            &indoptions,
                            ix.is_unique(),
                            ix.is_primary_key_of(def),
                            indexprs.as_deref(),
                            indpred.as_deref(),
                        ));
                    }
                }
                rows
            }
            CatalogView::PgConstraint => {
                let by_id: FxMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    let sch = def.name.schema();
                    let ns_oid = namespace_oid(sch);
                    if def.has_primary_key() {
                        let pk_attnums: Vec<i64> =
                            def.primary_key.iter().map(|&c| attnum_of(def, c)).collect();
                        let pk_indid = def.primary_key_index.map_or(0, sec_index_oid);
                        let pk_name = self.pk_constraint_name(def);
                        // PRIMARY KEY constraint (`contype = 'p'`).
                        rows.push(vec![
                            Value::Int64(pk_con_oid(def.id)),
                            Value::text(&pk_name),
                            Value::Int64(ns_oid),
                            Value::text("p"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(pk_indid),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::text(" "),
                            Value::text(" "),
                            Value::text(" "),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            int2_array_val(&pk_attnums),
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    // UNIQUE constraints backed by secondary constraint-eligible unique indexes (`contype = 'u'`).
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_constraint_eligible_unique() || ix.is_primary_key_of(def) {
                            continue;
                        }
                        let attnums: Vec<i64> =
                            ix.columns().iter().map(|&c| attnum_of(def, c)).collect();
                        rows.push(vec![
                            Value::Int64(uniq_con_oid(ix.id)),
                            Value::text(&ix.name),
                            Value::Int64(ns_oid),
                            Value::text("u"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(sec_index_oid(ix.id)),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::text(" "),
                            Value::text(" "),
                            Value::text(" "),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            int2_array_val(&attnums),
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    // CHECK constraints (`contype = 'c'`).
                    let enum_lookup = |id: rizzdb_core::EnumTypeId| self.inner.enum_def(id);
                    let seq_lookup = |id: rizzdb_core::SequenceId| self.inner.sequence_by_id(id);
                    let deparse_ctx =
                        rizzdb_core::CatalogDeparseCtx::new(&enum_lookup, &seq_lookup);
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = def.effective_check_name(k);
                        let rendered = chk.expr.format_sql_with_ctx(Some(def), deparse_ctx);
                        rows.push(vec![
                            Value::Int64(check_con_oid(def.id, k)),
                            Value::text(&cname),
                            Value::Int64(ns_oid),
                            Value::text("c"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(chk.validated),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::text(" "),
                            Value::text(" "),
                            Value::text(" "),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Null,
                            Value::Null,
                            Value::text(&rendered),
                        ]);
                    }
                    // FOREIGN KEY constraints (`contype = 'f'`).
                    for (k, fk) in def.constraints.foreign_keys.iter().enumerate() {
                        let c_attnums: Vec<i64> =
                            fk.columns.iter().map(|&c| attnum_of(def, c)).collect();
                        let pdef = by_id.get(&fk.parent_table).copied();
                        let p_attnums: Vec<i64> = match pdef {
                            Some(pdef) => fk
                                .parent_columns
                                .iter()
                                .map(|&c| attnum_of(pdef, c))
                                .collect(),
                            None => fk
                                .parent_columns
                                .iter()
                                .map(|c| i64::from(c.get()) + 1)
                                .collect(),
                        };
                        let fk_indid = {
                            let mut target_sorted = fk.parent_columns.clone();
                            target_sorted.sort_unstable();
                            self.inner
                                .indexes_of(fk.parent_table)
                                .into_iter()
                                .find(|ix| {
                                    if !ix.is_constraint_eligible_unique() {
                                        return false;
                                    }
                                    let Some(mut ix_s) = ix.plain_full_ordered_columns() else {
                                        return false;
                                    };
                                    ix_s.sort_unstable();
                                    ix_s == target_sorted
                                })
                                .map_or(0, |ix| sec_index_oid(ix.id))
                        };
                        rows.push(vec![
                            Value::Int64(fk_con_oid(def.id, k)),
                            Value::text(&fk_display_name(def, fk)),
                            Value::Int64(ns_oid),
                            Value::text("f"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(fk.validated),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(fk_indid),
                            Value::Int64(0),
                            Value::Int64(table_oid(fk.parent_table)),
                            Value::text(fk_action_code(fk.on_update)),
                            Value::text(fk_action_code(fk.on_delete)),
                            Value::text("s"),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            int2_array_val(&c_attnums),
                            int2_array_val(&p_attnums),
                            Value::Null,
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgAttrdef => {
                let enum_lookup = |id: rizzdb_core::EnumTypeId| self.inner.enum_def(id);
                let seq_lookup = |id: rizzdb_core::SequenceId| self.inner.sequence_by_id(id);
                let deparse_ctx = rizzdb_core::CatalogDeparseCtx::new(&enum_lookup, &seq_lookup);
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let is_identity = sequences.iter().any(|seq| {
                            seq.identity.is_some()
                                && seq.is_owned_by(def.id, cid, &def.name, &col.name)
                        });
                        if is_identity {
                            continue;
                        }
                        let attnum = (pos as i64) + 1;
                        let expr_sql = if let Some(expr) = def.constraints.default_exprs.get(&cid) {
                            Some(expr.format_sql_with_ctx(None, deparse_ctx))
                        } else {
                            def.insert_default_fallback(cid)
                                .try_format_text_with_enums(stmt.get().time_zone(), &|id| {
                                    self.inner.enum_def(id)
                                })?
                        };
                        if let Some(sql) = expr_sql {
                            rows.push(vec![
                                Value::Int64(attrdef_oid(def.id, attnum)),
                                Value::Int64(relid),
                                Value::Int64(attnum),
                                Value::text(&sql),
                            ]);
                        }
                    }
                }
                rows
            }
            CatalogView::PgTables => tables
                .iter()
                .map(|def| {
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    vec![
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("rizzdb"),
                        Value::Null,
                        Value::Bool(true),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                    ]
                })
                .collect(),
            CatalogView::PgIndexes => {
                let enum_lookup = |id: rizzdb_core::EnumTypeId| self.inner.enum_def(id);
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    for ix in self.inner.indexes_of(def.id) {
                        rows.push(vec![
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(&ix.name),
                            Value::Null,
                            Value::text(&format_sec_indexdef(def, &ix, &enum_lookup)),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgSettings => vec![
                vec![
                    Value::text("server_version"),
                    Value::text("19.0 (RizzDB)"),
                    Value::Null,
                    Value::text("Preset Options"),
                    Value::text("Shows the server version."),
                ],
                vec![
                    Value::text("server_version_num"),
                    Value::text("190000"),
                    Value::Null,
                    Value::text("Preset Options"),
                    Value::text("Shows the server version as an integer."),
                ],
                vec![
                    Value::text("server_encoding"),
                    Value::text("UTF8"),
                    Value::Null,
                    Value::text("Preset Options"),
                    Value::text("Sets the server (database) character set encoding."),
                ],
                vec![
                    Value::text("client_encoding"),
                    Value::text("UTF8"),
                    Value::Null,
                    Value::text("Client Connection Defaults / Locale and Formatting"),
                    Value::text("Sets the client's character set encoding."),
                ],
                vec![
                    Value::text("standard_conforming_strings"),
                    Value::text("on"),
                    Value::Null,
                    Value::text(
                        "Version and Platform Compatibility / Previous PostgreSQL Versions",
                    ),
                    Value::text("Causes '...' strings to treat backslashes literally."),
                ],
                vec![
                    Value::text("TimeZone"),
                    Value::text(stmt.get().time_zone().name()),
                    Value::Null,
                    Value::text("Client Connection Defaults / Locale and Formatting"),
                    Value::text("Sets the time zone for displaying and interpreting time stamps."),
                ],
                vec![
                    Value::text("transaction_read_only"),
                    Value::text(if stmt.get().is_read_only() {
                        "on"
                    } else {
                        "off"
                    }),
                    Value::Null,
                    Value::text("Client Connection Defaults / Statement Behavior"),
                    Value::text("Sets the current transaction's read-only status."),
                ],
                vec![
                    Value::text("search_path"),
                    Value::text("\"$user\", public"),
                    Value::Null,
                    Value::text("Client Connection Defaults / Statement Behavior"),
                    Value::text(
                        "Sets the schema search order for names that are not schema-qualified.",
                    ),
                ],
                vec![
                    Value::text("default_table_access_method"),
                    Value::text("heap"),
                    Value::Null,
                    Value::text("Client Connection Defaults / Statement Behavior"),
                    Value::text("Sets the default table access method for new tables."),
                ],
            ],
            CatalogView::InfoSchemata => {
                let mut rows = vec![
                    vec![
                        Value::text("rizzdb"),
                        Value::text("public"),
                        Value::text("rizzdb"),
                    ],
                    vec![
                        Value::text("rizzdb"),
                        Value::text("pg_catalog"),
                        Value::text("rizzdb"),
                    ],
                    vec![
                        Value::text("rizzdb"),
                        Value::text("information_schema"),
                        Value::text("rizzdb"),
                    ],
                ];
                for s in &schemas {
                    rows.push(vec![
                        Value::text("rizzdb"),
                        Value::text(s),
                        Value::text("rizzdb"),
                    ]);
                }
                rows
            }
            CatalogView::InfoTables => {
                let mut rows: Vec<Vec<Value>> = tables
                    .iter()
                    .map(|def| {
                        let (sch, bare) = (def.name.schema(), def.name.name());
                        vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("BASE TABLE"),
                        ]
                    })
                    .collect();
                for vdef in &views {
                    let (sch, bare) = (vdef.name.schema(), vdef.name.name());
                    rows.push(vec![
                        Value::text("rizzdb"),
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("VIEW"),
                    ]);
                }
                rows
            }
            CatalogView::InfoColumns => {
                let enum_lookup = |id: rizzdb_core::EnumTypeId| self.inner.enum_def(id);
                let seq_lookup = |id: rizzdb_core::SequenceId| self.inner.sequence_by_id(id);
                let deparse_ctx = rizzdb_core::CatalogDeparseCtx::new(&enum_lookup, &seq_lookup);
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let is_identity = sequences.iter().any(|seq| {
                            seq.identity.is_some()
                                && seq.is_owned_by(def.id, cid, &def.name, &col.name)
                        });
                        let col_default = if is_identity {
                            Value::Null
                        } else if let Some(expr) = def.constraints.default_exprs.get(&cid) {
                            Value::text(&expr.format_sql_with_ctx(None, deparse_ctx))
                        } else {
                            def.insert_default_fallback(cid)
                                .try_format_text_with_enums(stmt.get().time_zone(), &|id| {
                                    self.inner.enum_def(id)
                                })?
                                .map_or(Value::Null, |s| Value::text(&s))
                        };
                        let bound = def.constraints.type_bounds.get(&cid).copied();
                        let (data_type_str, char_max_len, (num_prec, num_scale), udt_name) =
                            match bound {
                                Some(rizzdb_core::ColumnTypeBound::Varchar(n)) => (
                                    "character varying",
                                    Value::Int64(i64::from(n)),
                                    (None, None),
                                    "varchar",
                                ),
                                Some(rizzdb_core::ColumnTypeBound::Char(n)) => (
                                    "character",
                                    Value::Int64(i64::from(n)),
                                    (None, None),
                                    "bpchar",
                                ),
                                None => (
                                    col.data_type.pg_info_schema_type(),
                                    Value::Null,
                                    col.data_type.pg_numeric_precision_scale(),
                                    col.data_type.pg_type_name(),
                                ),
                            };
                        let (udt_schema, udt_name_owned): (String, String) = match col.data_type {
                            DataType::Enum(id) => self.inner.enum_def(id).map_or_else(
                                || ("pg_catalog".to_owned(), udt_name.to_owned()),
                                |d| (d.schema_name().to_owned(), d.local_name().to_owned()),
                            ),
                            DataType::Array(rizzdb_core::ArrayElemType::Enum(id)) => {
                                self.inner.enum_def(id).map_or_else(
                                    || ("pg_catalog".to_owned(), udt_name.to_owned()),
                                    |d| {
                                        (d.schema_name().to_owned(), format!("_{}", d.local_name()))
                                    },
                                )
                            }
                            _ => ("pg_catalog".to_owned(), udt_name.to_owned()),
                        };
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(&col.name),
                            Value::Int64((pos as i64) + 1),
                            col_default,
                            Value::text(if col.nullable { "YES" } else { "NO" }),
                            Value::text(data_type_str),
                            char_max_len,
                            num_prec.map_or(Value::Null, Value::Int64),
                            num_scale.map_or(Value::Null, Value::Int64),
                            Value::text("rizzdb"),
                            Value::text(&udt_schema),
                            Value::text(&udt_name_owned),
                            Value::text(if is_identity { "YES" } else { "NO" }),
                            Value::text("NEVER"),
                        ]);
                    }
                }
                for vdef in &views {
                    let (sch, bare) = (vdef.name.schema(), vdef.name.name());
                    for (pos, (col_name, dt)) in vdef.columns.iter().enumerate() {
                        let (num_prec, num_scale) = dt.pg_numeric_precision_scale();
                        let (udt_schema, udt_name_owned): (String, String) = match *dt {
                            DataType::Enum(id) => self.inner.enum_def(id).map_or_else(
                                || ("pg_catalog".to_owned(), dt.pg_type_name().to_owned()),
                                |d| (d.schema_name().to_owned(), d.local_name().to_owned()),
                            ),
                            DataType::Array(rizzdb_core::ArrayElemType::Enum(id)) => {
                                self.inner.enum_def(id).map_or_else(
                                    || ("pg_catalog".to_owned(), dt.pg_type_name().to_owned()),
                                    |d| {
                                        (d.schema_name().to_owned(), format!("_{}", d.local_name()))
                                    },
                                )
                            }
                            _ => ("pg_catalog".to_owned(), dt.pg_type_name().to_owned()),
                        };
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(col_name),
                            Value::Int64((pos as i64) + 1),
                            Value::Null,
                            Value::text("YES"),
                            Value::text(dt.pg_info_schema_type()),
                            Value::Null,
                            num_prec.map_or(Value::Null, Value::Int64),
                            num_scale.map_or(Value::Null, Value::Int64),
                            Value::text("rizzdb"),
                            Value::text(&udt_schema),
                            Value::text(&udt_name_owned),
                            Value::text("NO"),
                            Value::text("NEVER"),
                        ]);
                    }
                }
                rows
            }
            CatalogView::InfoTableConstraints => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    if def.has_primary_key() {
                        let pk_name = self.pk_constraint_name(def);
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&pk_name),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("PRIMARY KEY"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_constraint_eligible_unique() || ix.is_primary_key_of(def) {
                            continue;
                        }
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&ix.name),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("UNIQUE"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = chk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{bare}_check_{}", k + 1));
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&cname),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("CHECK"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for fk in &def.constraints.foreign_keys {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&fk_display_name(def, fk)),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("FOREIGN KEY"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                }
                rows
            }
            CatalogView::InfoKeyColumnUsage => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    let pk_name = self.pk_constraint_name(def);
                    for (pos, &cid) in def.primary_key.iter().enumerate() {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&pk_name),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(&def.columns[cid.index()].name),
                            Value::Int64((pos as i64) + 1),
                            Value::Null,
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_constraint_eligible_unique() || ix.is_primary_key_of(def) {
                            continue;
                        }
                        for (pos, &cid) in ix.columns().iter().enumerate() {
                            rows.push(vec![
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(&ix.name),
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(bare),
                                Value::text(&def.columns[cid.index()].name),
                                Value::Int64((pos as i64) + 1),
                                Value::Null,
                            ]);
                        }
                    }
                    for fk in &def.constraints.foreign_keys {
                        let fk_name = fk_display_name(def, fk);
                        for (pos, &cid) in fk.columns.iter().enumerate() {
                            rows.push(vec![
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(&fk_name),
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(bare),
                                Value::text(&def.columns[cid.index()].name),
                                Value::Int64((pos as i64) + 1),
                                Value::Int64((pos as i64) + 1),
                            ]);
                        }
                    }
                }
                rows
            }
            CatalogView::InfoReferentialConstraints => {
                let by_id: FxMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let sch = def.name.schema();
                    for fk in &def.constraints.foreign_keys {
                        let mut target_sorted = fk.parent_columns.clone();
                        target_sorted.sort_unstable();
                        let pdef = by_id.get(&fk.parent_table).copied();
                        let parent_sch = pdef.map(|p| p.name.schema()).unwrap_or("public");
                        let matches_pk = pdef.is_some_and(|p| {
                            if !p.has_primary_key() {
                                return false;
                            }
                            let mut pk_s = p.primary_key.clone();
                            pk_s.sort_unstable();
                            pk_s == target_sorted
                        });
                        let parent_con = if matches_pk {
                            pdef.map(|p| self.pk_constraint_name(p))
                                .unwrap_or_else(|| "unknown_pkey".to_owned())
                        } else {
                            self.inner
                                .indexes_of(fk.parent_table)
                                .into_iter()
                                .find(|ix| {
                                    if !ix.is_constraint_eligible_unique() {
                                        return false;
                                    }
                                    let Some(mut ix_s) = ix.plain_full_ordered_columns() else {
                                        return false;
                                    };
                                    ix_s.sort_unstable();
                                    ix_s == target_sorted
                                })
                                .map(|ix| ix.name.clone())
                                .or_else(|| pdef.map(|p| self.pk_constraint_name(p)))
                                .unwrap_or_else(|| "unknown_pkey".to_owned())
                        };
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&fk_display_name(def, fk)),
                            Value::text("rizzdb"),
                            Value::text(parent_sch),
                            Value::text(&parent_con),
                            Value::text("SIMPLE"),
                            Value::text(fk_action_rule(fk.on_update)),
                            Value::text(fk_action_rule(fk.on_delete)),
                        ]);
                    }
                }
                rows
            }
            CatalogView::InfoCheckConstraints => {
                let enum_lookup = |id: rizzdb_core::EnumTypeId| self.inner.enum_def(id);
                let seq_lookup = |id: rizzdb_core::SequenceId| self.inner.sequence_by_id(id);
                let deparse_ctx = rizzdb_core::CatalogDeparseCtx::new(&enum_lookup, &seq_lookup);
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = (def.name.schema(), def.name.name());
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = chk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{bare}_check_{}", k + 1));
                        let rendered = chk.expr.format_sql_with_ctx(Some(def), deparse_ctx);
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&cname),
                            Value::text(&rendered),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgViews => views
                .iter()
                .map(|vdef| {
                    let (sch, bare) = (vdef.name.schema(), vdef.name.name());
                    vec![
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("rizzdb"),
                        Value::text(&vdef.sql),
                    ]
                })
                .collect(),
            CatalogView::InfoViews => views
                .iter()
                .map(|vdef| {
                    let (sch, bare) = (vdef.name.schema(), vdef.name.name());
                    vec![
                        Value::text("rizzdb"),
                        Value::text(sch),
                        Value::text(bare),
                        Value::text(&vdef.sql),
                    ]
                })
                .collect(),
            CatalogView::PgSequences => sequences
                .iter()
                .map(|seq| {
                    let (sch, bare) = (seq.name.schema(), seq.name.name());
                    vec![
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("rizzdb"),
                        Value::text(seq.data_type.pg_info_schema_type()),
                        Value::Int64(seq.start_value),
                        Value::Int64(seq.min_value),
                        Value::Int64(seq.max_value),
                        Value::Int64(seq.increment),
                        Value::Bool(seq.cycle),
                        Value::Int64(seq.cache),
                        if seq.is_called {
                            Value::Int64(seq.last_value)
                        } else {
                            Value::Null
                        },
                    ]
                })
                .collect(),
            CatalogView::PgSequence => sequences
                .iter()
                .map(|seq| {
                    vec![
                        Value::Int64(sequence_oid(&seq.name)),
                        Value::Int64(i64::from(seq.data_type.pg_oid())),
                        Value::Int64(seq.start_value),
                        Value::Int64(seq.increment),
                        Value::Int64(seq.max_value),
                        Value::Int64(seq.min_value),
                        Value::Int64(seq.cache),
                        Value::Bool(seq.cycle),
                    ]
                })
                .collect(),
            CatalogView::PgEnum => {
                let mut rows = Vec::new();
                for def in self.inner.live_enums() {
                    let enum_oid = i64::from(DataType::Enum(def.id).pg_oid());
                    for (idx, lbl) in def.labels.iter().enumerate() {
                        let row_oid = 1_000_000_000i64
                            .saturating_add(i64::from(def.id.get()).saturating_mul(10_000))
                            .saturating_add(idx as i64)
                            .saturating_add(1);
                        let sort_order =
                            (lbl.sort_order as f64) / (rizzdb_core::ENUM_SORT_STEP as f64);
                        rows.push(vec![
                            Value::Int64(row_oid),
                            Value::Int64(enum_oid),
                            Value::float(sort_order),
                            Value::text(&lbl.name),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgDescription => super::description::pg_description_rows(self.inner),
            CatalogView::PgInherits
            | CatalogView::PgRules
            | CatalogView::PgTrigger
            | CatalogView::PgMatviews
            | CatalogView::PgPolicy
            | CatalogView::PgStatisticExt
            | CatalogView::PgPublication
            | CatalogView::PgPublicationRel
            | CatalogView::PgPublicationNamespace
            | CatalogView::PgOpclass => Vec::new(),
        })
    }

    pub(in crate::sql) fn materialize_batch(
        &self,
        view: CatalogView,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let stmt = self.inner.statement();
        let schema = view.schema_cols();
        let rows = self.materialize_rows(view)?;
        let row_ids: Vec<RowId> = (0..rows.len() as u64).map(RowId::new).collect();
        let mut cols: Vec<Column> = columns
            .iter()
            .map(|c| Column::with_capacity(schema[c.index()].1, rows.len()))
            .collect();
        for (idx, row) in rows.iter().enumerate() {
            if idx.is_multiple_of(256) {
                stmt.check_cancel()?;
            }
            for (dst, &cid) in cols.iter_mut().zip(columns) {
                dst.push(&row[cid.index()]);
            }
        }
        Ok(Batch {
            row_ids,
            columns: cols,
        })
    }
}

fn pg_class_index_row(
    oid: i64,
    name: &str,
    relnamespace: i64,
    natts: i64,
    tuples: f64,
) -> Vec<Value> {
    vec![
        Value::Int64(oid),
        Value::text(name),
        Value::Int64(relnamespace),
        Value::Int64(0),
        Value::Int64(0),
        Value::Int64(OID_ROLE_RIZZDB),
        Value::Int64(OID_AM_BTREE),
        Value::Int64(oid),
        Value::Int64(0),
        Value::Int64(1),
        Value::float(tuples),
        Value::Int64(0),
        Value::Int64(0),
        Value::Bool(false),
        Value::Bool(false),
        Value::text("p"),
        Value::text("i"),
        Value::Int64(natts),
        Value::Int64(0),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(true),
        Value::text("n"),
        Value::Bool(false),
        Value::Null,
        Value::Null,
    ]
}

#[allow(clippy::too_many_arguments)]
fn pg_index_row(
    indexrelid: i64,
    indrelid: i64,
    attnums: &[i64],
    indoptions: &[i64],
    is_unique: bool,
    is_primary: bool,
    indexprs: Option<&str>,
    indpred: Option<&str>,
) -> Vec<Value> {
    let n = attnums.len() as i64;
    let zeros = vec![0i64; attnums.len()];
    vec![
        Value::Int64(indexrelid),
        Value::Int64(indrelid),
        Value::Int64(n),
        Value::Int64(n),
        Value::Bool(is_unique),
        Value::Bool(false),
        Value::Bool(is_primary),
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(true),
        Value::Bool(false),
        int2_vector_val(attnums),
        int64_vector_val(&zeros),
        int64_vector_val(&zeros),
        Value::text(
            &indoptions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        indexprs.map_or(Value::Null, Value::text),
        indpred.map_or(Value::Null, Value::text),
    ]
}

fn pg_type_rows(enums: &[std::sync::Arc<rizzdb_core::EnumDef>]) -> Vec<Vec<Value>> {
    // (oid, typname, typlen, typbyval, typcategory, typelem, typarray)
    let types: &[(i64, &str, i64, bool, &str, i64, i64)] = &[
        (16, "bool", 1, true, "B", 0, 1000),
        (17, "bytea", -1, false, "U", 0, 1001),
        (19, "name", 64, false, "S", 0, 1003),
        (20, "int8", 8, true, "N", 0, 1016),
        (21, "int2", 2, true, "N", 0, 1005),
        (23, "int4", 4, true, "N", 0, 1007),
        (25, "text", -1, false, "S", 0, 1009),
        (26, "oid", 4, true, "N", 0, 1028),
        (114, "json", -1, false, "U", 0, 199),
        (700, "float4", 4, true, "N", 0, 1021),
        (701, "float8", 8, true, "N", 0, 1022),
        (1042, "bpchar", -1, false, "S", 0, 1014),
        (1043, "varchar", -1, false, "S", 0, 1015),
        (1082, "date", 4, true, "D", 0, 1182),
        (1083, "time", 8, true, "D", 0, 1183),
        (1114, "timestamp", 8, true, "D", 0, 1115),
        (1184, "timestamptz", 8, true, "D", 0, 1185),
        (1186, "interval", 16, false, "T", 0, 1187),
        (1700, "numeric", -1, false, "N", 0, 1231),
        (2205, "regclass", 4, true, "N", 0, 2210),
        (2206, "regtype", 4, true, "N", 0, 2211),
        (2950, "uuid", 16, false, "U", 0, 2951),
        (3802, "jsonb", -1, false, "U", 0, 3807),
        // Standard array types (`typcategory = 'A'`, `typelem` pointing to base OID).
        (199, "_json", -1, false, "A", 114, 0),
        (1000, "_bool", -1, false, "A", 16, 0),
        (1001, "_bytea", -1, false, "A", 17, 0),
        (1005, "_int2", -1, false, "A", 21, 0),
        (1007, "_int4", -1, false, "A", 23, 0),
        (1009, "_text", -1, false, "A", 25, 0),
        (1014, "_bpchar", -1, false, "A", 1042, 0),
        (1015, "_varchar", -1, false, "A", 1043, 0),
        (1016, "_int8", -1, false, "A", 20, 0),
        (1021, "_float4", -1, false, "A", 700, 0),
        (1022, "_float8", -1, false, "A", 701, 0),
        (1028, "_oid", -1, false, "A", 26, 0),
        (1115, "_timestamp", -1, false, "A", 1114, 0),
        (1182, "_date", -1, false, "A", 1082, 0),
        (1183, "_time", -1, false, "A", 1083, 0),
        (1185, "_timestamptz", -1, false, "A", 1184, 0),
        (1187, "_interval", -1, false, "A", 1186, 0),
        (1231, "_numeric", -1, false, "A", 1700, 0),
        (2951, "_uuid", -1, false, "A", 2950, 0),
        (3807, "_jsonb", -1, false, "A", 3802, 0),
    ];
    let mut rows: Vec<Vec<Value>> = types
        .iter()
        .map(|&(oid, name, typlen, byval, cat, typelem, typarray)| {
            vec![
                Value::Int64(oid),
                Value::text(name),
                Value::Int64(OID_NS_PG_CATALOG),
                Value::Int64(OID_ROLE_RIZZDB),
                Value::Int64(typlen),
                Value::Bool(byval),
                Value::text("b"),
                Value::text(cat),
                Value::Bool(false),
                Value::Bool(true),
                Value::text(","),
                Value::Int64(0),
                Value::Int64(typelem),
                Value::Int64(typarray),
                Value::Int64(0),
                Value::Int64(-1),
                Value::Bool(false),
                Value::Int64(
                    if matches!(oid, 19 | 25 | 1042 | 1043 | 1009 | 1014 | 1015) {
                        OID_COLLATION_DEFAULT
                    } else {
                        0
                    },
                ),
                Value::Null,
            ]
        })
        .collect();
    for def in enums {
        let base_oid = i64::from(DataType::Enum(def.id).pg_oid());
        let arr_oid = i64::from(DataType::Array(rizzdb_core::ArrayElemType::Enum(def.id)).pg_oid());
        let ns_oid = namespace_oid(def.schema_name());
        let local = def.local_name();
        rows.push(vec![
            Value::Int64(base_oid),
            Value::text(local),
            Value::Int64(ns_oid),
            Value::Int64(OID_ROLE_RIZZDB),
            Value::Int64(4),
            Value::Bool(true),
            Value::text("e"),
            Value::text("E"),
            Value::Bool(false),
            Value::Bool(true),
            Value::text(","),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(arr_oid),
            Value::Int64(0),
            Value::Int64(-1),
            Value::Bool(false),
            Value::Int64(0),
            Value::Null,
        ]);
        rows.push(vec![
            Value::Int64(arr_oid),
            Value::text(&format!("_{local}")),
            Value::Int64(ns_oid),
            Value::Int64(OID_ROLE_RIZZDB),
            Value::Int64(-1),
            Value::Bool(false),
            Value::text("b"),
            Value::text("A"),
            Value::Bool(false),
            Value::Bool(true),
            Value::text(","),
            Value::Int64(0),
            Value::Int64(base_oid),
            Value::Int64(0),
            Value::Int64(0),
            Value::Int64(-1),
            Value::Bool(false),
            Value::Int64(0),
            Value::Null,
        ]);
    }
    rows
}
