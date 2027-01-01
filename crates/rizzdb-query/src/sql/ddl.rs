//! SQL DDL and transactional/autocommit statement dispatch (`docs/internals/mvcc-and-transactions.md`, `ADR-0062`).

use rizzdb_sql::utility::{
    AlterSequence, CreateIndex, CreateSequence, CreateTable, CreateTableAs, CreateView,
    ParsedForeignKey, SequenceOptions, Utility,
};

use super::alter::exec_alter_table_in_txn;
use super::constraints::{build_table_constraints, resolve_create_table_fks};
use super::*;

fn transaction_control() -> Error {
    Error::InvalidQuery { kind: rizzdb_core::QueryErrorKind::Syntax, message: "transaction control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT) must be executed via Connection::execute or pgwire".to_owned(),
    }
}

/// RAII guard for an internal statement savepoint: rolls back automatically on error or panic
/// unless [`StmtSavepointGuard::commit`] is called.
struct StmtSavepointGuard<'a, 'e> {
    txn: &'a mut Txn<'e>,
    sp: Option<rizzdb_txn::TxnSavepoint>,
}

impl<'a, 'e> StmtSavepointGuard<'a, 'e> {
    fn new(txn: &'a mut Txn<'e>) -> Self {
        let sp = txn.savepoint();
        Self { txn, sp: Some(sp) }
    }

    fn commit(mut self) {
        if let Some(sp) = self.sp.take() {
            self.txn.release_savepoint(sp);
        }
    }
}

impl Drop for StmtSavepointGuard<'_, '_> {
    fn drop(&mut self) {
        if let Some(sp) = self.sp.take() {
            self.txn.rollback_to(sp);
        }
    }
}

pub(super) fn with_stmt_savepoint<T>(
    txn: &mut Txn<'_>,
    f: impl FnOnce(&mut Txn<'_>) -> Result<T>,
) -> Result<T> {
    let guard = StmtSavepointGuard::new(txn);
    let res = f(guard.txn)?;
    guard.commit();
    Ok(res)
}

pub(super) fn active_search_path(txn: &Txn<'_>) -> Vec<String> {
    let shared = txn.statement();
    crate::Statement::of(&shared)
        .map(|s| s.search_path().to_vec())
        .unwrap_or_else(|| vec!["public".to_owned()])
}

fn effective_search_path(txn: &Txn<'_>) -> Vec<String> {
    let mut out = Vec::new();
    for entry in active_search_path(txn) {
        let resolved = if entry == "$user" {
            "rizzdb"
        } else {
            entry.as_str()
        };
        if txn.schema_exists(resolved) {
            let lower = resolved.to_ascii_lowercase();
            if !out.contains(&lower) {
                out.push(lower);
            }
        }
    }
    out
}

pub(super) fn resolve_create_name(txn: &Txn<'_>, raw: &str) -> Result<String> {
    if let Some((sch, bare)) = raw.split_once('.') {
        if !txn.schema_exists(sch) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                message: format!("schema \"{sch}\" does not exist"),
            });
        }
        Ok(rizzdb_core::make_schema_key(sch, bare))
    } else {
        let path = effective_search_path(txn);
        let Some(first) = path.first() else {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InvalidSchemaName,
                message: "no schema has been selected to create in".to_owned(),
            });
        };
        Ok(rizzdb_core::make_schema_key(first, raw))
    }
}

pub(super) fn resolve_table(txn: &Txn<'_>, raw: &str) -> Result<rizzdb_core::TableId> {
    let sp = active_search_path(txn);
    match txn.resolve_catalog_object(raw, &sp) {
        Some(rizzdb_txn::ResolvedCatalogObject::Table { id, .. }) => Ok(id),
        Some(
            rizzdb_txn::ResolvedCatalogObject::View { .. }
            | rizzdb_txn::ResolvedCatalogObject::Sequence { .. },
        ) => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::WrongObjectType,
            message: format!("\"{raw}\" is not a table"),
        }),
        None => Err(Error::UnknownTableName {
            name: raw.to_owned(),
        }),
    }
}

fn resolve_view_key(txn: &Txn<'_>, raw: &str) -> Option<String> {
    let sp = active_search_path(txn);
    match txn.resolve_catalog_object(raw, &sp) {
        Some(rizzdb_txn::ResolvedCatalogObject::View { def, .. }) => Some(def.name.clone()),
        _ => None,
    }
}

fn resolve_sequence_key(txn: &Txn<'_>, raw: &str) -> Option<String> {
    let sp = active_search_path(txn);
    match txn.resolve_catalog_object(raw, &sp) {
        Some(rizzdb_txn::ResolvedCatalogObject::Sequence { name, .. }) => Some(name),
        _ => None,
    }
}

type ResolvedOwner = (
    Option<(String, String)>,
    Option<(rizzdb_core::TableId, ColumnId)>,
);

fn resolve_owned_by(
    txn: &Txn<'_>,
    owned: &Option<Option<(String, String)>>,
) -> Result<ResolvedOwner> {
    match owned {
        None | Some(None) => Ok((None, None)),
        Some(Some((tbl, col))) => {
            let tid = resolve_table(txn, tbl)?;
            let def = txn.table_def(tid)?;
            let cid = live_col_ci(&def, col)
                .ok_or_else(|| Error::UnknownColumnName { name: col.clone() })?;
            Ok((
                Some((def.name.clone(), def.columns[cid.index()].name.clone())),
                Some((tid, cid)),
            ))
        }
    }
}

pub(super) fn build_sequence_def(
    txn: &Txn<'_>,
    canonical_name: String,
    default_type: DataType,
    opts: &SequenceOptions,
    explicit_owner: Option<(String, String)>,
    identity: Option<rizzdb_core::IdentityKind>,
) -> Result<rizzdb_core::SequenceDef> {
    let data_type = opts.data_type.unwrap_or(default_type);
    let increment = opts.increment.unwrap_or(1);
    if increment == 0 {
        return Err(Error::InvalidParameterValue {
            message: "INCREMENT must not be zero".to_owned(),
        });
    }
    let (default_min, default_max) =
        rizzdb_core::SequenceDef::default_bounds(data_type, increment)?;
    let min_value = match opts.min_value {
        Some(Some(v)) => v,
        _ => default_min,
    };
    let max_value = match opts.max_value {
        Some(Some(v)) => v,
        _ => default_max,
    };
    let start_value = opts
        .start_value
        .unwrap_or(if increment > 0 { min_value } else { max_value });
    let cache = opts.cache.unwrap_or(1);
    let cycle = opts.cycle.unwrap_or(false);
    let (owned_by, owned_by_id) = if explicit_owner.is_some() {
        (explicit_owner, None)
    } else {
        resolve_owned_by(txn, &opts.owned_by)?
    };
    let def = rizzdb_core::SequenceDef {
        name: canonical_name,
        data_type,
        increment,
        min_value,
        max_value,
        start_value,
        cache,
        cycle,
        last_value: start_value,
        is_called: false,
        owned_by,
        owned_by_id,
        identity,
    };
    def.validate()?;
    Ok(def)
}

fn exec_create_table_as_in_txn(
    txn: &mut Txn<'_>,
    ctas: &CreateTableAs,
    params: &[Value],
) -> Result<SqlResult> {
    let canonical_name = resolve_create_name(txn, &ctas.name)?;
    if txn.table(&canonical_name).is_ok()
        || txn.view(&canonical_name).is_some()
        || txn.sequence_def(&canonical_name).is_some()
    {
        if ctas.if_not_exists {
            return Ok(SqlResult::Ddl);
        }
        return Err(Error::TableExists {
            name: canonical_name,
        });
    }
    let query_parsed = rizzdb_sql::parse(&ctas.query_sql)?;
    let param_hints = super::routed::param_hints(params);
    let mut output_schema = {
        let cat = pg_catalog::CatalogReader::new(&*txn);
        match rizzdb_sql::bind(&query_parsed, &ReaderCatalog(&cat), &param_hints)? {
            rizzdb_sql::BoundStatement::Query(bq) => bq.columns,
            _ => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "CREATE TABLE AS requires a SELECT query".to_owned(),
                });
            }
        }
    };
    if ctas.columns.len() > output_schema.len() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!(
                "CREATE TABLE AS specifies more column names ({}) than columns ({})",
                ctas.columns.len(),
                output_schema.len()
            ),
        });
    }
    for (dst, name) in output_schema.iter_mut().zip(&ctas.columns) {
        dst.0.clone_from(name);
    }
    let mut seen = rizzdb_core::FxSet::with_capacity(output_schema.len());
    for (cname, _) in &output_schema {
        if !seen.insert(cname.clone()) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::DuplicateColumn,
                message: format!("column {cname:?} specified more than once"),
            });
        }
    }
    let columns: Vec<rizzdb_core::ColumnDef> = output_schema
        .iter()
        .map(|(name, data_type)| rizzdb_core::ColumnDef {
            name: name.clone(),
            data_type: *data_type,
            nullable: true,
        })
        .collect();
    let (input, constraints, resolved_uniques) =
        prepare_create_table_ddl(txn, &canonical_name, &columns, &[], &[], &[], &[], &[], &[])?;
    let Some(table_id) = txn.create_table_with_unique_indexes(
        input,
        ctas.storage,
        constraints,
        resolved_uniques,
        false,
    )?
    else {
        return Ok(SqlResult::Ddl);
    };
    if !ctas.with_data {
        return Ok(SqlResult::Ddl);
    }
    let query_text: std::sync::Arc<str> = std::sync::Arc::from(ctas.query_sql.as_str());
    let rs = super::routed::select(&*txn, None, &query_text, &query_parsed, params, &[])?;
    let stmt_res = txn.statement();
    let res = stmt_res.get();
    let mut inserted = 0usize;
    for batch in rs.batches() {
        for row_view in batch.rows() {
            res.check_cancel()?;
            let row = rizzdb_core::Row::new(row_view.to_vec());
            let _ = txn.insert(table_id, row)?;
            inserted += 1;
        }
    }
    Ok(SqlResult::Affected(inserted))
}

fn exec_create_table_in_txn(txn: &mut Txn<'_>, ct: &CreateTable) -> Result<()> {
    let canonical_name = resolve_create_name(txn, &ct.name)?;
    if txn.table(&canonical_name).is_ok()
        || txn.view(&canonical_name).is_some()
        || txn.sequence_def(&canonical_name).is_some()
    {
        if ct.if_not_exists {
            return Ok(());
        }
        return Err(Error::TableExists {
            name: canonical_name,
        });
    }
    let mut default_exprs = ct.default_exprs.clone();
    let mut auto_seqs: Vec<(String, rizzdb_core::SequenceDef)> =
        Vec::with_capacity(ct.auto_sequences.len());
    if !ct.auto_sequences.is_empty() {
        let (tbl_schema, tbl_bare) = rizzdb_core::split_schema_name(&canonical_name);
        let mut used_keys: rizzdb_core::FxSet<String> = rizzdb_core::FxSet::new();
        for auto in &ct.auto_sequences {
            let base_bare = format!("{tbl_bare}_{}_seq", auto.column);
            let mut cand_bare = base_bare.clone();
            let mut cand_key = rizzdb_core::make_schema_key(tbl_schema, &cand_bare);
            let mut suffix = 1usize;
            while used_keys.contains(&cand_key.to_ascii_lowercase())
                || txn.sequence_def(&cand_key).is_some()
                || txn.table(&cand_key).is_ok()
                || txn.view(&cand_key).is_some()
            {
                cand_bare = format!("{base_bare}_{suffix}");
                cand_key = rizzdb_core::make_schema_key(tbl_schema, &cand_bare);
                suffix += 1;
            }
            used_keys.insert(cand_key.to_ascii_lowercase());
            let seq_def = build_sequence_def(
                txn,
                cand_key.clone(),
                auto.data_type,
                &auto.options,
                Some((canonical_name.clone(), auto.column.clone())),
                auto.identity,
            )?;
            let quoted_seq = rizzdb_core::quote_qualified_ident_if_needed(tbl_schema, &cand_bare);
            let nextval_sql = format!("nextval('{}'::regclass)", quoted_seq.replace('\'', "''"));
            if let Some(existing) = default_exprs.iter_mut().find(|(c, _)| c == &auto.column) {
                existing.1 = nextval_sql;
            } else {
                default_exprs.push((auto.column.clone(), nextval_sql));
            }
            auto_seqs.push((auto.column.clone(), seq_def));
        }
    }
    let resolved_columns: Vec<rizzdb_core::ColumnDef> = ct
        .columns
        .iter()
        .map(|c| super::enums::resolve_parsed_column(txn, c))
        .collect::<Result<_>>()?;
    let (input, constraints, resolved_uniques) = prepare_create_table_ddl(
        txn,
        &canonical_name,
        &resolved_columns,
        &ct.primary_key,
        &default_exprs,
        &ct.checks,
        &ct.unique_constraints,
        &ct.foreign_keys,
        &ct.type_bounds,
    )?;
    let pk_name = ct
        .primary_key_name
        .as_deref()
        .map(|n| super::index_ddl::schema_index_name(&canonical_name, n));
    let created = txn.create_table_with_named_pk_and_unique_indexes(
        input,
        ct.storage,
        constraints,
        pk_name,
        resolved_uniques,
        ct.if_not_exists,
    )?;
    if let Some(table_id) = created {
        let def = txn.table_def(table_id)?;
        for (col_name, mut seq) in auto_seqs {
            if let Some(cid) = live_col_ci(&def, &col_name) {
                seq.owned_by_id = Some((table_id, cid));
            }
            let _ = txn.create_sequence(seq, false)?;
        }
    }
    Ok(())
}

fn exec_create_sequence_in_txn(txn: &mut Txn<'_>, cs: &CreateSequence) -> Result<()> {
    let canonical_name = resolve_create_name(txn, &cs.name)?;
    if txn.sequence_def(&canonical_name).is_some()
        || txn.table(&canonical_name).is_ok()
        || txn.view(&canonical_name).is_some()
    {
        if cs.if_not_exists {
            return Ok(());
        }
        return Err(Error::TableExists {
            name: canonical_name,
        });
    }
    let def = build_sequence_def(
        txn,
        canonical_name,
        DataType::Int64,
        &cs.options,
        None,
        None,
    )?;
    let _ = txn.create_sequence(def, cs.if_not_exists)?;
    Ok(())
}

fn exec_alter_sequence_in_txn(txn: &mut Txn<'_>, alt: &AlterSequence) -> Result<()> {
    let Some(seq_key) = resolve_sequence_key(txn, &alt.name) else {
        if resolve_table(txn, &alt.name).is_ok() || resolve_view_key(txn, &alt.name).is_some() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::WrongObjectType,
                message: format!("\"{}\" is not a sequence", alt.name),
            });
        }
        if alt.if_exists {
            return Ok(());
        }
        return Err(Error::UnknownTableName {
            name: alt.name.clone(),
        });
    };
    let current = txn
        .sequence_def(&seq_key)
        .ok_or_else(|| Error::UnknownTableName {
            name: alt.name.clone(),
        })?;
    let mut next = (*current).clone();
    let opts = &alt.options;
    let old_dt = next.data_type;
    if let Some(new_dt) = opts.data_type {
        next.data_type = new_dt;
    }
    if let Some(inc) = opts.increment {
        if inc == 0 {
            return Err(Error::InvalidParameterValue {
                message: "INCREMENT must not be zero".to_owned(),
            });
        }
        next.increment = inc;
    }
    let (old_min_lim, old_max_lim) = rizzdb_core::SequenceDef::type_limits(old_dt)?;
    let (new_def_min, new_def_max) =
        rizzdb_core::SequenceDef::default_bounds(next.data_type, next.increment)?;
    let (new_min_lim, new_max_lim) = rizzdb_core::SequenceDef::type_limits(next.data_type)?;
    match opts.min_value {
        Some(Some(v)) => next.min_value = v,
        Some(None) => next.min_value = new_def_min,
        None if opts.data_type.is_some()
            && (next.min_value == old_min_lim || next.min_value < new_min_lim) =>
        {
            next.min_value = new_def_min;
        }
        None => {}
    }
    match opts.max_value {
        Some(Some(v)) => next.max_value = v,
        Some(None) => next.max_value = new_def_max,
        None if opts.data_type.is_some()
            && (next.max_value == old_max_lim || next.max_value > new_max_lim) =>
        {
            next.max_value = new_def_max;
        }
        None => {}
    }
    if let Some(sv) = opts.start_value {
        next.start_value = sv;
    }
    if let Some(c) = opts.cache {
        next.cache = c;
    }
    if let Some(cy) = opts.cycle {
        next.cycle = cy;
    }
    if let Some(ref own) = opts.owned_by {
        let (owned_by, owned_by_id) = resolve_owned_by(txn, &Some(own.clone()))?;
        next.owned_by = owned_by;
        next.owned_by_id = owned_by_id;
    }
    match opts.restart {
        Some(None) => {
            next.last_value = next.start_value;
            next.is_called = false;
        }
        Some(Some(v)) => {
            next.last_value = v;
            next.is_called = false;
        }
        None => {}
    }
    txn.alter_sequence(next)
}

fn exec_drop_sequences_in_txn(
    txn: &mut Txn<'_>,
    names: &[String],
    if_exists: bool,
    cascade: bool,
) -> Result<()> {
    for name in names {
        if let Some(key) = resolve_sequence_key(txn, name) {
            let _ = txn.drop_sequence_with_options(&key, if_exists, cascade)?;
        } else if resolve_table(txn, name).is_ok() || resolve_view_key(txn, name).is_some() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::WrongObjectType,
                message: format!("\"{name}\" is not a sequence"),
            });
        } else if !if_exists {
            return Err(Error::UnknownTableName { name: name.clone() });
        }
    }
    Ok(())
}

pub(super) fn exec_stmt_in_txn(
    txn: &mut Txn<'_>,
    stmt: &Parsed,
    text: &std::sync::Arc<str>,
    memo: Option<(&super::routed::Memo, &super::routed::WriteMemo)>,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<SqlResult> {
    let is_read_only =
        txn.kind() == rizzdb_txn::TxnKind::ReadOnly || txn.statement().get().is_read_only();
    if is_read_only && txn.kind() == rizzdb_txn::TxnKind::ReadOnly {
        txn.mark_explicit_read_only();
    }
    let Some(utility) = stmt.utility() else {
        return match stmt.kind() {
            StatementKind::Query => {
                if is_read_only && stmt.is_locking_select() {
                    return Err(Error::ReadOnlyTransaction);
                }
                Ok(SqlResult::Query(super::routed::select(
                    &*txn,
                    memo.map(|m| m.0),
                    text,
                    stmt,
                    params,
                    declared,
                )?))
            }
            StatementKind::Explain => {
                if is_read_only && stmt.is_locking_select() {
                    return Err(Error::ReadOnlyTransaction);
                }
                let (analyze, query) = stmt.explained().expect("an EXPLAIN explains a query");
                Ok(SqlResult::Explain(exec_explain(
                    &*txn, &query, params, declared, analyze,
                )?))
            }
            StatementKind::Insert | StatementKind::Update | StatementKind::Delete => {
                if is_read_only {
                    return Err(Error::ReadOnlyTransaction);
                }
                with_stmt_savepoint(txn, |txn| {
                    super::routed::write(txn, stmt, params, declared, memo.map(|m| m.1))
                })
            }
            _ => Err(transaction_control()),
        };
    };
    if is_read_only && !matches!(utility, Utility::Checkpoint | Utility::CompactTable { .. }) {
        return Err(Error::ReadOnlyTransaction);
    }
    match utility {
        Utility::Truncate {
            tables,
            restart_identity,
            cascade,
        } => {
            let mut table_ids = Vec::with_capacity(tables.len());
            for name in tables {
                table_ids.push(resolve_table(txn, name)?);
            }
            let mut approx_rows = 0u64;
            let mut seen = std::collections::BTreeSet::new();
            for &table_id in &table_ids {
                if !seen.insert(table_id) {
                    continue;
                }
                let est = txn.table_rows_estimate(table_id);
                let rows = if est.is_some_and(|n| n > 4096) {
                    est.unwrap_or(0)
                } else {
                    let mut count = 0u64;
                    for batch in txn.table_columns(table_id, &[], &[])? {
                        count += batch?.len() as u64;
                        if count > 4096 {
                            break;
                        }
                    }
                    if count > 4096 {
                        est.unwrap_or(count)
                    } else {
                        count
                    }
                };
                approx_rows = approx_rows.saturating_add(rows);
            }
            with_stmt_savepoint(txn, |txn| {
                let pairs = txn.truncate_tables(&table_ids, *cascade)?;
                if *restart_identity {
                    for (_, new_tid) in &pairs {
                        txn.restart_owned_sequences_for_table(*new_tid)?;
                    }
                }
                Ok(SqlResult::Affected(
                    usize::try_from(approx_rows).unwrap_or(usize::MAX),
                ))
            })
        }
        Utility::CommentOn { target, comment } => with_stmt_savepoint(txn, |txn| {
            super::comment::exec_comment_on(txn, target, comment.as_deref())
        }),
        Utility::CreateTable(ct) => with_stmt_savepoint(txn, |txn| {
            exec_create_table_in_txn(txn, ct)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::CreateTableAs(ctas) => {
            with_stmt_savepoint(txn, |txn| exec_create_table_as_in_txn(txn, ctas, params))
        }
        Utility::CreateIndex(CreateIndex {
            name,
            if_not_exists,
            table,
            keys,
            desc,
            bands,
            predicate,
            unique,
            bitmap,
            fulltext,
        }) => with_stmt_savepoint(txn, |txn| {
            let table_id = resolve_table(txn, table)?;
            let def = txn.table_def(table_id)?;
            let kind = if *fulltext || *bitmap {
                let mut col_ids = Vec::with_capacity(keys.len());
                for key in keys {
                    let col_name = key.as_column().ok_or_else(|| Error::Unsupported {
                        message: "expression keys are only supported on ORDERED indexes".to_owned(),
                    })?;
                    let id =
                        live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                            name: col_name.to_owned(),
                        })?;
                    col_ids.push(id);
                }
                if *fulltext {
                    rizzdb_core::IndexKind::Fulltext { columns: col_ids }
                } else if col_ids.len() == 1 && bands[0].is_none() {
                    if def.columns[col_ids[0].index()].data_type == rizzdb_core::DataType::Json {
                        rizzdb_core::IndexKind::JsonBitmap { column: col_ids[0] }
                    } else {
                        rizzdb_core::IndexKind::Bitmap {
                            columns: vec![rizzdb_core::BitmapColumn {
                                column: col_ids[0],
                                bands: None,
                            }],
                        }
                    }
                } else {
                    let cols = col_ids
                        .into_iter()
                        .zip(bands)
                        .map(|(column, bounds)| {
                            let bands = bounds
                                .as_ref()
                                .map(|b| {
                                    let ty = def.columns[column.index()].data_type;
                                    let coerced = b
                                        .iter()
                                        .map(|v| v.clone().coerce_numeric_literal(ty))
                                        .collect::<Result<Vec<_>>>()?;
                                    rizzdb_core::Bands::new(ty, coerced)
                                })
                                .transpose()?;
                            Ok(rizzdb_core::BitmapColumn { column, bands })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    rizzdb_core::IndexKind::Bitmap { columns: cols }
                }
            } else {
                let cat = crate::reader::ReaderCatalog(&*txn);
                let mut bound_keys = Vec::with_capacity(keys.len());
                for key in keys {
                    bound_keys.push(rizzdb_sql::index_bind::bind_parsed_index_key(
                        &cat, &def, key,
                    )?);
                }
                let bound_pred = match predicate {
                    Some(sql) => Some(rizzdb_sql::index_bind::bind_index_predicate_sql(
                        &cat, &def, sql,
                    )?),
                    None => None,
                };
                rizzdb_core::IndexKind::Ordered {
                    keys: bound_keys,
                    desc: desc.clone(),
                    unique: *unique,
                    predicate: bound_pred,
                }
            };
            let scoped = super::index_ddl::schema_index_name(&def.name, name);
            let _ = txn.create_index_def(&scoped, table_id, kind, *if_not_exists)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::DropIndex { name, if_exists } => with_stmt_savepoint(txn, |txn| {
            super::index_ddl::exec_drop_index_in_txn(txn, name, *if_exists)
        }),
        Utility::DropTable {
            name,
            if_exists,
            cascade,
        } => with_stmt_savepoint(txn, |txn| {
            let found = resolve_table(txn, name);
            match found {
                Ok(table_id) => {
                    txn.drop_table_with_options(table_id, *cascade)?;
                    Ok(SqlResult::Ddl)
                }
                Err(Error::UnknownTableName { .. }) if *if_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }),
        Utility::AlterTable {
            table,
            if_exists,
            ops,
        } => with_stmt_savepoint(txn, |txn| {
            exec_alter_table_in_txn(txn, table, *if_exists, ops)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::CreateView(cv) => with_stmt_savepoint(txn, |txn| {
            exec_create_view_in_txn(txn, cv)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::DropView {
            names,
            if_exists,
            cascade,
        } => with_stmt_savepoint(txn, |txn| {
            exec_drop_views_in_txn(txn, names, *if_exists, *cascade)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::CreateSchema {
            name,
            if_not_exists,
        } => with_stmt_savepoint(txn, |txn| {
            let _ = txn.create_schema(name, *if_not_exists)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::DropSchema {
            names,
            if_exists,
            cascade,
        } => with_stmt_savepoint(txn, |txn| {
            for name in names {
                let _ = txn.drop_schema(name, *if_exists, *cascade)?;
            }
            Ok(SqlResult::Ddl)
        }),
        Utility::CreateSequence(cs) => with_stmt_savepoint(txn, |txn| {
            exec_create_sequence_in_txn(txn, cs)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::AlterSequence(alt) => with_stmt_savepoint(txn, |txn| {
            exec_alter_sequence_in_txn(txn, alt)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::DropSequence {
            names,
            if_exists,
            cascade,
        } => with_stmt_savepoint(txn, |txn| {
            exec_drop_sequences_in_txn(txn, names, *if_exists, *cascade)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::CreateTypeEnum { name, labels } => with_stmt_savepoint(txn, |txn| {
            super::enums::exec_create_type_enum_in_txn(txn, name, labels)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::AlterType { name, op } => with_stmt_savepoint(txn, |txn| {
            super::enums::exec_alter_type_in_txn(txn, name, op)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::DropType {
            names,
            if_exists,
            cascade,
        } => with_stmt_savepoint(txn, |txn| {
            super::enums::exec_drop_types_in_txn(txn, names, *if_exists, *cascade)?;
            Ok(SqlResult::Ddl)
        }),
        Utility::Checkpoint | Utility::CompactTable { .. } => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
            message: "CHECKPOINT and COMPACT cannot run inside a transaction block".to_owned(),
        }),
        Utility::Analyze { targets } => super::analyze::exec_analyze_in_txn(txn, targets),
    }
}

type PreparedCreateTable = (
    TableDefInput,
    rizzdb_core::TableConstraints,
    Vec<(String, Vec<ColumnId>)>,
);

#[allow(clippy::too_many_arguments)]
fn prepare_create_table_ddl(
    ro: &Txn<'_>,
    name: &str,
    columns: &[rizzdb_core::ColumnDef],
    primary_key: &[String],
    default_exprs: &[(String, String)],
    checks: &[CheckConstraint],
    unique_constraints: &[(Option<String>, Vec<String>)],
    foreign_keys: &[ParsedForeignKey],
    type_bounds: &[(String, rizzdb_core::ColumnTypeBound)],
) -> Result<PreparedCreateTable> {
    rizzdb_sql::Limit::Columns.check(columns.len(), || format!("table {name:?}"))?;
    let col_index: FxMap<&str, ColumnId> = columns
        .iter()
        .enumerate()
        .map(|(pos, c)| {
            let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: format!("table {name:?} has too many columns"),
            })?);
            Ok((c.name.as_str(), cid))
        })
        .collect::<Result<_>>()?;
    let mut pk_ids = Vec::with_capacity(primary_key.len());
    for pk_name in primary_key {
        let &cid = col_index
            .get(pk_name.as_str())
            .ok_or_else(|| Error::UnknownColumnName {
                name: pk_name.clone(),
            })?;
        pk_ids.push(cid);
    }
    // Validate UNIQUE constraints before creating the table so invalid column lists never
    // leave a partial table behind.
    let mut resolved_uniques: Vec<(String, Vec<ColumnId>)> =
        Vec::with_capacity(unique_constraints.len());
    let mut used_unique_names: rizzdb_core::FxSet<String> =
        rizzdb_core::FxSet::with_capacity(unique_constraints.len());
    let mut base_counters: FxMap<String, usize> = FxMap::new();
    for (opt_name, cols) in unique_constraints {
        if cols.is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "UNIQUE constraint must specify at least one column".to_owned(),
            });
        }
        let mut col_ids = Vec::with_capacity(cols.len());
        let mut canonical_names = Vec::with_capacity(cols.len());
        for col_name in cols {
            let &cid =
                col_index
                    .get(col_name.as_str())
                    .ok_or_else(|| Error::UnknownColumnName {
                        name: col_name.clone(),
                    })?;
            if col_ids.contains(&cid) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                    message: format!(
                        "column {col_name:?} specified more than once in UNIQUE constraint"
                    ),
                });
            }
            col_ids.push(cid);
            canonical_names.push(columns[cid.index()].name.as_str());
        }
        let idx_name = if let Some(explicit) = opt_name {
            let scoped = super::index_ddl::schema_index_name(name, explicit);
            used_unique_names.insert(scoped.clone());
            scoped
        } else {
            let base_name = format!("{name}_{}_key", canonical_names.join("_"));
            if used_unique_names.insert(base_name.clone()) {
                base_name
            } else {
                let counter = base_counters.entry(base_name.clone()).or_insert(1);
                loop {
                    let candidate = format!("{base_name}_{}", *counter);
                    *counter += 1;
                    if used_unique_names.insert(candidate.clone()) {
                        break candidate;
                    }
                }
            }
        };
        resolved_uniques.push((idx_name, col_ids));
    }
    let resolved_fks =
        resolve_create_table_fks(ro, name, columns, &pk_ids, &resolved_uniques, foreign_keys)?;
    let stmt_res = ro.statement();
    let cat = ReaderCatalog(ro);
    let constraints = build_table_constraints(
        &cat,
        name,
        columns,
        default_exprs,
        checks,
        resolved_fks,
        type_bounds,
        stmt_res.get(),
    )?;
    let input = TableDefInput {
        name: name.to_owned(),
        columns: columns.to_vec(),
        primary_key: pk_ids,
    };
    Ok((input, constraints, resolved_uniques))
}

pub(super) fn exec_stmt_on_engine(
    engine: &Engine,
    stmt: &Parsed,
    text: &std::sync::Arc<str>,
    memo: Option<(&super::routed::Memo, &super::routed::WriteMemo)>,
    params: &[Value],
    declared: &[Option<DataType>],
    statement: &std::sync::Arc<crate::Statement>,
) -> Result<SqlResult> {
    let is_read_only = statement.is_read_only();
    let Some(utility) = stmt.utility() else {
        return match stmt.kind() {
            StatementKind::Query if stmt.is_locking_select() => {
                if is_read_only {
                    return Err(Error::ReadOnlyTransaction);
                }
                let mut attempt = 0usize;
                loop {
                    let tx = engine.begin();
                    let attempt_stmt = statement.fresh_for_retry();
                    let entered = attempt_stmt.enter(&tx)?;
                    match super::routed::select(
                        &tx,
                        memo.map(|m| m.0),
                        text,
                        stmt,
                        params,
                        declared,
                    ) {
                        Ok(rs) => {
                            drop(entered);
                            match tx.commit() {
                                Ok(_) => {
                                    attempt_stmt.finish()?;
                                    return Ok(SqlResult::Query(rs));
                                }
                                Err(Error::WriteConflict { .. })
                                    if attempt < crate::MAX_LOCK_WAIT_RETRIES =>
                                {
                                    attempt += 1;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Err(Error::WriteConflict { .. })
                            if attempt < crate::MAX_LOCK_WAIT_RETRIES =>
                        {
                            drop(entered);
                            drop(tx);
                            attempt += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            StatementKind::Query => {
                let ro = engine.begin_read_only();
                let _entered = statement.enter_in_txn(&ro);
                Ok(SqlResult::Query(super::routed::select(
                    &ro,
                    memo.map(|m| m.0),
                    text,
                    stmt,
                    params,
                    declared,
                )?))
            }
            StatementKind::Explain if stmt.is_locking_select() => {
                if is_read_only {
                    return Err(Error::ReadOnlyTransaction);
                }
                let (analyze, query) = stmt.explained().expect("an EXPLAIN explains a query");
                let mut attempt = 0usize;
                loop {
                    let tx = engine.begin();
                    let attempt_stmt = statement.fresh_for_retry();
                    let entered = attempt_stmt.enter(&tx)?;
                    match exec_explain(&tx, &query, params, declared, analyze) {
                        Ok(plan) => {
                            drop(entered);
                            match tx.commit() {
                                Ok(_) => {
                                    attempt_stmt.finish()?;
                                    return Ok(SqlResult::Explain(plan));
                                }
                                Err(Error::WriteConflict { .. })
                                    if attempt < crate::MAX_LOCK_WAIT_RETRIES =>
                                {
                                    attempt += 1;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Err(Error::WriteConflict { .. })
                            if attempt < crate::MAX_LOCK_WAIT_RETRIES =>
                        {
                            drop(entered);
                            drop(tx);
                            attempt += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            StatementKind::Explain => {
                let (analyze, query) = stmt.explained().expect("an EXPLAIN explains a query");
                let ro = engine.begin_read_only();
                let _entered = statement.enter_in_txn(&ro);
                Ok(SqlResult::Explain(exec_explain(
                    &ro, &query, params, declared, analyze,
                )?))
            }
            StatementKind::Insert | StatementKind::Update | StatementKind::Delete => {
                if is_read_only {
                    return Err(Error::ReadOnlyTransaction);
                }
                let mut attempt = 0usize;
                loop {
                    let mut tx = engine.begin();
                    let attempt_stmt = statement.fresh_for_retry();
                    let entered = attempt_stmt.enter(&tx)?;
                    match super::routed::write(&mut tx, stmt, params, declared, memo.map(|m| m.1)) {
                        Ok(res) => {
                            drop(entered);
                            match tx.commit() {
                                Ok(_) => {
                                    attempt_stmt.finish()?;
                                    return Ok(res);
                                }
                                Err(Error::WriteConflict { .. })
                                    if attempt < crate::MAX_LOCK_WAIT_RETRIES =>
                                {
                                    attempt += 1;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Err(Error::WriteConflict { .. })
                            if attempt < crate::MAX_LOCK_WAIT_RETRIES =>
                        {
                            drop(entered);
                            drop(tx);
                            attempt += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            _ => Err(transaction_control()),
        };
    };
    if is_read_only {
        return Err(Error::ReadOnlyTransaction);
    }
    match utility {
        Utility::CreateIndex(CreateIndex {
            name,
            if_not_exists,
            table,
            keys,
            desc,
            bands,
            predicate,
            unique,
            bitmap,
            fulltext,
        }) => {
            let ro = engine.begin_read_only();
            let entered = statement.enter_in_txn(&ro);
            let table_id = resolve_table(&ro, table)?;
            let def = ro.table_def(table_id)?;
            let (bound_ordered, plain_col_ids) = if *fulltext || *bitmap {
                let mut col_ids = Vec::with_capacity(keys.len());
                for key in keys {
                    let col_name = key.as_column().ok_or_else(|| Error::Unsupported {
                        message: "expression keys are only supported on ORDERED indexes".to_owned(),
                    })?;
                    let id =
                        live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                            name: col_name.to_owned(),
                        })?;
                    col_ids.push(id);
                }
                (None, col_ids)
            } else {
                let cat = crate::reader::ReaderCatalog(&ro);
                let mut bound_keys = Vec::with_capacity(keys.len());
                for key in keys {
                    bound_keys.push(rizzdb_sql::index_bind::bind_parsed_index_key(
                        &cat, &def, key,
                    )?);
                }
                let bound_pred = match predicate {
                    Some(sql) => Some(rizzdb_sql::index_bind::bind_index_predicate_sql(
                        &cat, &def, sql,
                    )?),
                    None => None,
                };
                (Some((bound_keys, bound_pred)), Vec::new())
            };
            drop(entered);
            drop(ro);
            let scoped = super::index_ddl::schema_index_name(&def.name, name);
            let res = if *fulltext {
                engine.create_fulltext_index(&scoped, table_id, plain_col_ids)
            } else if *bitmap {
                if plain_col_ids.len() == 1 && bands[0].is_none() {
                    if def.columns[plain_col_ids[0].index()].data_type
                        == rizzdb_core::DataType::Json
                    {
                        engine.create_json_bitmap_index(&scoped, table_id, plain_col_ids[0])
                    } else {
                        engine.create_index(&scoped, table_id, plain_col_ids[0])
                    }
                } else {
                    let cols = plain_col_ids
                        .into_iter()
                        .zip(bands)
                        .map(|(column, bounds)| {
                            let bands = bounds
                                .as_ref()
                                .map(|b| {
                                    let ty = def.columns[column.index()].data_type;
                                    let coerced = b
                                        .iter()
                                        .map(|v| v.clone().coerce_numeric_literal(ty))
                                        .collect::<Result<Vec<_>>>()?;
                                    rizzdb_core::Bands::new(ty, coerced)
                                })
                                .transpose()?;
                            Ok(rizzdb_core::BitmapColumn { column, bands })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    engine.create_bitmap_index(&scoped, table_id, &cols)
                }
            } else {
                let (bound_keys, bound_pred) = bound_ordered.expect("ordered index bound");
                let created = engine.create_ordered_index_full(
                    &scoped,
                    table_id,
                    bound_keys,
                    desc.clone(),
                    *unique,
                    bound_pred,
                );
                match created {
                    Ok((idx_id, ts)) => {
                        // Wait synchronously for backfill, uniqueness validation, and `IndexReady`
                        // before returning success to SQL callers (PostgreSQL `CREATE [UNIQUE]
                        // INDEX` semantics; docs/internals/indexes-and-segments.md online engine API remains available below SQL).
                        loop {
                            if let Err(cancel_err) = statement.check_now() {
                                let _ = engine.drop_index(idx_id);
                                return Err(cancel_err);
                            }
                            match engine
                                .wait_index_ready(idx_id, std::time::Duration::from_millis(50))
                            {
                                Ok(_) => break Ok((idx_id, ts)),
                                Err(Error::NotCovered(_)) => continue,
                                Err(e) => {
                                    // Clean up any non-dropped failed index (for `UniqueViolation`
                                    // the builder already dropped it, so `drop_index` is a no-op).
                                    let _ = engine.drop_index(idx_id);
                                    break Err(e);
                                }
                            }
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            match res {
                Ok(_) => Ok(SqlResult::Ddl),
                Err(Error::TableExists { .. }) if *if_not_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }
        // Run all autocommit transactional DDL statements inside a single MVCC transaction with
        // retry on transient `WriteConflict` / `SnapshotTooOld` (e.g. when a concurrent
        // background index build, derived-index publish, or sibling autocommit DDL advances the
        // catalog version). Explicit user transactions still call `exec_stmt_in_txn` directly
        // without retrying.
        Utility::CreateTable(..)
        | Utility::CreateTableAs(..)
        | Utility::DropTable { .. }
        | Utility::DropIndex { .. }
        | Utility::AlterTable { .. }
        | Utility::Truncate { .. }
        | Utility::CreateView(..)
        | Utility::DropView { .. }
        | Utility::CreateSchema { .. }
        | Utility::DropSchema { .. }
        | Utility::CreateSequence(..)
        | Utility::AlterSequence(..)
        | Utility::DropSequence { .. }
        | Utility::CreateTypeEnum { .. }
        | Utility::AlterType { .. }
        | Utility::DropType { .. }
        | Utility::CommentOn { .. } => {
            const MAX_DDL_CONFLICT_RETRIES: usize = 1024;
            let mut conflict_attempts = 0usize;
            let mut snapshot_attempts = 0usize;
            loop {
                statement.check_now()?;
                let mut txn = engine.begin();
                let attempt_stmt = statement.fresh_for_retry();
                let entered = attempt_stmt.enter(&txn)?;
                match exec_stmt_in_txn(&mut txn, stmt, text, memo, params, declared) {
                    Ok(res) => {
                        drop(entered);
                        match txn.commit() {
                            Ok(_) => {
                                attempt_stmt.finish()?;
                                return Ok(res);
                            }
                            Err(Error::WriteConflict { .. })
                                if conflict_attempts < MAX_DDL_CONFLICT_RETRIES =>
                            {
                                conflict_attempts += 1;
                                std::thread::yield_now();
                            }
                            Err(Error::SnapshotTooOld { .. })
                                if snapshot_attempts < crate::MAX_LOCK_WAIT_RETRIES =>
                            {
                                snapshot_attempts += 1;
                                std::thread::yield_now();
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(Error::WriteConflict { .. })
                        if conflict_attempts < MAX_DDL_CONFLICT_RETRIES =>
                    {
                        drop(entered);
                        drop(txn);
                        conflict_attempts += 1;
                        std::thread::yield_now();
                    }
                    Err(Error::SnapshotTooOld { .. })
                        if snapshot_attempts < crate::MAX_LOCK_WAIT_RETRIES =>
                    {
                        drop(entered);
                        drop(txn);
                        snapshot_attempts += 1;
                        std::thread::yield_now();
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Utility::Checkpoint => {
            let cancel = statement.cancel_flag().map(std::sync::Arc::as_ref);
            engine.checkpoint_flushing_cancellable(cancel)?;
            Ok(SqlResult::Ddl)
        }
        Utility::CompactTable { table } => {
            let cancel = statement.cancel_flag().map(std::sync::Arc::as_ref);
            let ro = engine.begin_read_only();
            let entered = statement.enter_in_txn(&ro);
            let table_id = resolve_table(&ro, table)?;
            drop(entered);
            drop(ro);
            engine.checkpoint_flushing_cancellable(cancel)?;
            match engine.lsm_compact_all_cancellable(table_id, cancel) {
                Ok(()) => Ok(SqlResult::Ddl),
                // The internal Reference test authority has no LSM runs; treating COMPACT as a
                // post-checkpoint no-op lets sqllogictest suites run unchanged across Reference,
                // Lsm, and Column (docs/internals/storage-and-wal.md).
                Err(Error::NotAnLsmTable { .. }) => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }
        Utility::Analyze { targets } => super::analyze::exec_analyze(engine, targets, statement),
    }
}

/// Stages `CREATE [OR REPLACE] VIEW` in `txn` and verifies that the resulting view graph is
/// acyclic (catching self-referential or mutually recursive `OR REPLACE` definitions).
fn exec_create_view_in_txn(txn: &mut Txn<'_>, cv: &CreateView) -> Result<()> {
    let def = prepare_create_view_ddl(txn, cv)?;
    let check_sql = format!(
        "SELECT * FROM {}",
        rizzdb_core::quote_sql_table_ref(&def.name)
    );
    txn.create_view(def, cv.or_replace)?;
    if cv.or_replace {
        let parsed = rizzdb_sql::parse(&check_sql)?;
        let cat = pg_catalog::CatalogReader::new(&*txn);
        let _ = rizzdb_sql::bind(&parsed, &crate::reader::ReaderCatalog(&cat), &[])?;
    }
    Ok(())
}

/// Validates `CREATE [OR REPLACE] VIEW` by binding its defining query against the active
/// snapshot, expanding `*` / `qual.*` wildcards into explicit column lists, extracting ID-based
/// [`rizzdb_core::ViewDep`] entries (`docs/internals/mvcc-and-transactions.md`), and checking PostgreSQL `OR REPLACE`
/// column-compatibility rules.
fn prepare_create_view_ddl(txn: &Txn<'_>, cv: &CreateView) -> Result<rizzdb_core::ViewDef> {
    let canonical_name = resolve_create_name(txn, &cv.name)?;
    if txn.table(&canonical_name).is_ok() || txn.sequence_def(&canonical_name).is_some() {
        return Err(Error::TableExists {
            name: canonical_name,
        });
    }
    let existing = txn.view(&canonical_name);
    if !cv.or_replace && existing.is_some() {
        return Err(Error::TableExists {
            name: canonical_name,
        });
    }
    let cat = pg_catalog::CatalogReader::new(txn);
    let (bound_select, expanded_sql, mut deps) =
        rizzdb_sql::bind_view_definition(&cv.query_sql, &crate::reader::ReaderCatalog(&cat))?;
    for dep in &mut deps {
        if let rizzdb_core::ViewDep::Sequence { name } = dep
            && let Some(canon) = resolve_sequence_key(txn, name)
        {
            *name = canon;
        }
    }
    let mut cols: Vec<(String, rizzdb_core::DataType)> = bound_select.output_schema;
    if let Some(explicit_cols) = &cv.columns {
        if explicit_cols.len() > cols.len() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "CREATE VIEW specifies more column names ({}) than columns ({})",
                    explicit_cols.len(),
                    cols.len()
                ),
            });
        }
        for (dst, name) in cols.iter_mut().zip(explicit_cols) {
            dst.0.clone_from(name);
        }
    }
    let mut seen = rizzdb_core::FxSet::with_capacity(cols.len());
    for (cname, _) in &cols {
        if !seen.insert(cname.to_ascii_lowercase()) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                message: format!("column {cname:?} specified more than once"),
            });
        }
    }
    if let Some(old) = existing {
        if cols.len() < old.columns.len() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "cannot drop columns from view".to_owned(),
            });
        }
        for (i, (old_name, old_ty)) in old.columns.iter().enumerate() {
            let (new_name, new_ty) = &cols[i];
            if !old_name.eq_ignore_ascii_case(new_name) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "cannot change name of view column {old_name:?} to {new_name:?}"
                    ),
                });
            }
            if old_ty != new_ty {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "cannot change data type of view column {old_name:?} from {old_ty:?} to {new_ty:?}"
                    ),
                });
            }
        }
    }
    Ok(rizzdb_core::ViewDef {
        name: canonical_name,
        sql: expanded_sql,
        columns: cols,
        deps,
    })
}

/// Drops one or more views inside `txn`, enforcing view-on-view dependency checks (`RESTRICT` vs
/// `CASCADE`) via persisted [`rizzdb_core::ViewDep`] edges without re-parsing unrelated views
/// (`docs/internals/mvcc-and-transactions.md`).
fn exec_drop_views_in_txn(
    txn: &mut Txn<'_>,
    names: &[String],
    if_exists: bool,
    cascade: bool,
) -> Result<()> {
    let mut targets: Vec<String> = Vec::new();
    let mut target_keys: rizzdb_core::FxSet<String> = rizzdb_core::FxSet::new();
    for name in names {
        if let Some(resolved) = resolve_view_key(txn, name) {
            let key = resolved.to_ascii_lowercase();
            if target_keys.insert(key) {
                targets.push(resolved);
            }
        } else if resolve_table(txn, name).is_ok() || resolve_sequence_key(txn, name).is_some() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("\"{name}\" is not a view"),
            });
        } else if !if_exists {
            return Err(Error::UnknownTableName { name: name.clone() });
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let closure = txn.transitive_dependent_views(targets);
    let dependents: Vec<&String> = closure
        .iter()
        .filter(|v| !target_keys.contains(&v.to_ascii_lowercase()))
        .collect();
    if !cascade && let Some(dep) = dependents.first() {
        return Err(Error::DependentObjectsStillExist {
            message: format!(
                "cannot drop view because view {:?} depends on it; use DROP VIEW ... CASCADE",
                dep
            ),
        });
    }
    for vname in closure.into_iter().rev() {
        let _ = txn.drop_view(&vname, true)?;
    }
    Ok(())
}

/// Whether the stored `CHECK` expression `sql` of `def` reads column `cid`, by the binder's
/// name rule.
pub(super) fn check_reads_column<C: rizzdb_sql::CatalogLookup>(
    cat: &C,
    def: &TableDef,
    sql: &str,
    cid: ColumnId,
) -> bool {
    if let Ok(b) = rizzdb_sql::row_bind::BoundRowExpr::bind_sql_with_catalog(
        cat,
        sql,
        rizzdb_sql::row_bind::RowScope::Table(def),
        rizzdb_sql::row_bind::RowClause::ANY,
    ) {
        return b.reads(cid);
    }
    let Some(col) = def.columns.get(cid.index()) else {
        return false;
    };
    // Fallback when a CHECK references a type that has since been renamed: check if the SQL text
    // mentions the column identifier as a whole word.
    let target = col.name.as_bytes();
    let bytes = sql.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for i in 0..=bytes.len().saturating_sub(target.len()) {
        if bytes[i..i + target.len()].eq_ignore_ascii_case(target)
            && (i == 0 || !is_ident(bytes[i - 1]))
            && (i + target.len() == bytes.len() || !is_ident(bytes[i + target.len()]))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_log::SimVfs;
    use rizzdb_txn::EngineConfig;
    use std::sync::Arc;

    #[test]
    fn stmt_savepoint_guard_rolls_back_on_panic() {
        let engine =
            Engine::create(Arc::new(SimVfs::new(0x5a7e)), EngineConfig::default()).expect("create");
        let sess = engine.session();
        let mut txn = sess.begin().expect("begin");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = with_stmt_savepoint(&mut txn, |txn| {
                txn.create_schema("ephemeral_panic_schema", false)?;
                panic!("simulated panic mid-DDL");
            });
        }));
        assert!(
            !txn.schema_exists("ephemeral_panic_schema"),
            "RAII StmtSavepointGuard must roll back uncommitted DDL on unwind"
        );
    }
}
